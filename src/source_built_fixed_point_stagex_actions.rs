//! Source-selected StageX programs. Lineage is an independent topology input,
//! not an execution transcript. Admission checks every original node and edge;
//! it does not infer a leaf expansion from legacy reports or shell observations.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;

use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_fixed_point::SourceBuiltFixedPointPlan;
use crate::source_built_fixed_point_action_trust::ActionExecutionEvent;
use crate::source_built_fixed_point_action_trust::StageActionAdapter;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::PreparedRecipe;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipePaths;
use crate::source_built_recipe::RecipeRun;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;
use crate::source_built_recipe::{self as recipe};

const TRANSITION: &str = "stagex-transition";
const PUBLICATION: &str = "stagex-provider-publication";
const INDEX_SCHEMA: &str = "mantle-stagex-source-expansion-v1";
const BINUTILS_FREE_TOOL_EXPORTS: usize = 3;
const BINUTILS_LAUNCHES: [&str; 4] = ["as-positive", "ld-positive", "as-negative", "positive-execution"];
const TOOL_EXPORTS: [&str; 14] = [
    "tcc",
    "tcc-selfhost",
    "tcc-0.9.26",
    "as",
    "ld",
    "ar",
    "ranlib",
    "nm",
    "objcopy",
    "objdump",
    "readelf",
    "size",
    "strings",
    "strip",
];

/// Source-authored ownership of concrete leaf commands, not semantic labels.
/// Outputs retain original upstream identities so edges can be checked against
/// the independently admitted lineage/route rather than this index's claims.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpandedNode {
    pub(crate) step_ids: BTreeSet<String>,
    pub(crate) outputs: BTreeMap<String, ArtifactRef>,
    /// Lineage inputs the authored expansion supersedes, keyed by original
    /// identity with the authored reason.
    #[serde(default = "empty_input_dispositions")]
    pub(crate) input_dispositions: BTreeMap<String, String>,
}

fn empty_input_dispositions() -> BTreeMap<String, String> {
    BTreeMap::new()
}

impl ExpandedNode {
    fn disposes(&self, canonical: &str) -> bool {
        self.input_dispositions.get(canonical).is_some_and(|reason| !reason.trim().is_empty())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransitionIndex {
    schema: String,
    recipe_member: String,
    sources: BTreeMap<String, ArtifactRef>,
    patches: BTreeMap<String, ArtifactRef>,
    tools: BTreeMap<String, ExpandedNode>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationIndex {
    schema: String,
    recipe_member: String,
    /// Whether the active transition lineage admitted the binutils sources and
    /// therefore the assembler/linker smoke and execution launches.
    #[serde(default)]
    binutils_admitted: bool,
    /// The provider launch inventory this expansion authored, mapped to
    /// concrete local steps.
    validation_commands: BTreeMap<String, String>,
}

pub(crate) struct PreparedStagexActions {
    transition: PreparedRecipe,
    publication: PreparedRecipe,
}

impl PreparedStagexActions {
    pub(crate) fn transition_recipe(&self) -> &PreparedRecipe {
        &self.transition
    }
    pub(crate) fn publication_recipe(&self) -> &PreparedRecipe {
        &self.publication
    }
    pub(crate) fn transition_adapter(&self) -> &StageActionAdapter {
        self.transition.adapter()
    }
    pub(crate) fn publication_adapter(&self) -> &StageActionAdapter {
        self.publication.adapter()
    }
}

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("StageX source actions: {}", message.into()))
}

pub(crate) struct StagexPrepareRequest<'a> {
    pub(crate) proof: &'a SourceBuiltFixedPointPlan,
    pub(crate) transition_ref: &'a ArtifactRef,
    pub(crate) publication_ref: &'a ArtifactRef,
    pub(crate) paths: &'a [RecipePaths<'a>; 2],
    pub(crate) prior: &'a [&'a PreparedRecipe],
    pub(crate) host_digest: &'a str,
}

/// Both selectors must name source programs in the admitted StageX bundle.
/// Each has a sibling `<member>.expansion.json` source product. These inputs
/// are currently absent from the legacy transition route: neither its report,
/// plan, nor copied provider binaries can substitute for either source program.
pub(crate) fn prepare_actions(request: StagexPrepareRequest<'_>) -> Result<PreparedStagexActions, RunError> {
    let StagexPrepareRequest {
        proof,
        transition_ref,
        publication_ref,
        paths,
        prior,
        host_digest,
    } = request;
    if paths[0].runtime_root == paths[1].runtime_root {
        return Err(error("transition and publication require distinct runtime roots"));
    }
    let (transition_member, transition_bytes) = index_source(proof, transition_ref, &paths[0])?;
    let (publication_member, publication_bytes) = index_source(proof, publication_ref, &paths[1])?;
    let transition_index: TransitionIndex = serde_json::from_slice(&transition_bytes)
        .map_err(|failure| error(format!("transition expansion source syntax: {failure}")))?;
    let publication_index: PublicationIndex = serde_json::from_slice(&publication_bytes)
        .map_err(|failure| error(format!("publication expansion source syntax: {failure}")))?;
    if transition_index.schema != INDEX_SCHEMA
        || transition_index.recipe_member != transition_member
        || publication_index.schema != INDEX_SCHEMA
        || publication_index.recipe_member != publication_member
    {
        return Err(error("source expansion index selects another schema/program"));
    }
    let lineage = read_lineage(proof, &paths[0])?;
    let transition =
        recipe::prepare_from_reference(proof, (TRANSITION, transition_ref), &paths[0], prior, host_digest)?;
    validate_transition(&lineage, &transition_index, &transition)?;
    require_export(&transition, TRANSITION, ArtifactKind::Tree, Some(TRANSITION))?;
    let mut publication_prior = prior.to_vec();
    publication_prior.push(&transition);
    let publication = recipe::prepare_from_reference(
        proof,
        (PUBLICATION, publication_ref),
        &paths[1],
        &publication_prior,
        host_digest,
    )?;
    validate_publication(&publication_index, &transition, &publication)?;
    Ok(PreparedStagexActions {
        transition,
        publication,
    })
}

pub(crate) fn run_transition(
    actions: &PreparedStagexActions,
    emit: &mut dyn FnMut(ActionExecutionEvent) -> Result<(), RunError>,
) -> Result<RecipeRun, RunError> {
    recipe::run(&actions.transition, emit)
}

pub(crate) fn run_publication(
    actions: &PreparedStagexActions,
    emit: &mut dyn FnMut(ActionExecutionEvent) -> Result<(), RunError>,
) -> Result<RecipeRun, RunError> {
    recipe::run(&actions.publication, emit)
}

fn index_source(
    proof: &SourceBuiltFixedPointPlan,
    reference: &ArtifactRef,
    paths: &RecipePaths<'_>,
) -> Result<(String, Vec<u8>), RunError> {
    // Authored StageX program records are carried by the native source-authority
    // closure; the canonical StageX closure keeps the identity its lineage pins.
    let ArtifactRef::ManifestSource {
        role: SourceAuthorityRole::NativeSourceBundle,
        record_identity,
        member,
    } = reference
    else {
        return Err(error("source program selector must be ManifestSource NativeSourceBundle"));
    };
    validate_program_record(proof, paths, record_identity)?;
    let index_member = format!("{member}.expansion.json");
    let bytes = recipe::read_manifest_source_member(proof, SourceAuthorityRole::NativeSourceBundle, record_identity, &index_member, paths)
        .map_err(|failure| error(format!("missing authenticated leaf source-program input {record_identity}:{index_member}; retain all original generators as individually produced tools, not transition reports or imported binaries: {failure}")))?;
    Ok((member.clone(), bytes))
}

fn validate_program_record(
    proof: &SourceBuiltFixedPointPlan,
    paths: &RecipePaths<'_>,
    identity: &str,
) -> Result<(), RunError> {
    let manifest_path = paths
        .source_roots
        .get(&SourceAuthorityRole::NativeSourceBundle)
        .ok_or_else(|| error("missing native source authority path"))?;
    let authority = proof
        .source_inputs
        .iter()
        .find(|input| input.role == SourceAuthorityRole::NativeSourceBundle)
        .ok_or_else(|| error("missing native source authority"))?;
    if recipe::digest(manifest_path)?.1 != authority.digest_blake3 {
        return Err(error("native source authority identity drift"));
    }
    let manifest = crate::source_bundle::read_source_bundle(manifest_path)?;
    let mut records = manifest.records.iter().filter(|record| record.identity == identity);
    let record = records.next().ok_or_else(|| error(format!("missing source program record {identity}")))?;
    if records.next().is_some()
        || !crate::source_bundle::source_record_is_fetcher_input(record)
        || record.files.is_empty()
        || record.payload_bytes > 64 * 1024 * 1024
        || record
            .files
            .iter()
            .any(|file| file.file_type != crate::source_bundle::SourceFileType::Regular || file.executable)
    {
        return Err(error("StageX source program record must contain bounded inert fetch-source text only"));
    }
    let temporary = tempfile::tempdir().map_err(|failure| error(failure.to_string()))?;
    let destination = temporary.path().join("program");
    crate::source_bundle::materialize_source_record_exact_payload(record, &destination)?;
    for file in &record.files {
        recipe::relative(&file.path, false)?;
        let bytes = std::fs::read(destination.join(&file.path)).map_err(|failure| error(failure.to_string()))?;
        let text = std::str::from_utf8(&bytes).map_err(|_| error("binary payload in StageX source-program record"))?;
        recipe::validate_text(text)?;
    }
    Ok(())
}

fn read_lineage(
    proof: &SourceBuiltFixedPointPlan,
    paths: &RecipePaths<'_>,
) -> Result<crunch_bootstrap_core::LineageManifest, RunError> {
    let path = paths
        .source_roots
        .get(&SourceAuthorityRole::StagexLineage)
        .ok_or_else(|| error("missing StageX lineage source path"))?;
    let authority = proof
        .source_inputs
        .iter()
        .find(|input| input.role == SourceAuthorityRole::StagexLineage)
        .ok_or_else(|| error("missing StageX lineage authority"))?;
    if recipe::digest(path)?.1 != authority.digest_blake3 {
        return Err(error("lineage source differs from authenticated proof input"));
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|failure| error(failure.to_string()))?;
    if !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
        return Err(error("lineage must be bounded regular source data"));
    }
    let bytes = std::fs::read(path).map_err(|failure| error(failure.to_string()))?;
    let lineage: crunch_bootstrap_core::LineageManifest =
        serde_json::from_slice(&bytes).map_err(|failure| error(format!("lineage source syntax: {failure}")))?;
    crunch_bootstrap_core::admit_lineage_manifest(&lineage).map_err(|failure| error(failure.to_string()))?;
    if !crunch_bootstrap_core::validate_provider_boundary(&lineage, &[]).is_valid() {
        return Err(error("original lineage lacks the complete normalized provider role inventory"));
    }
    let seed = proof
        .source_inputs
        .iter()
        .find(|input| input.role == SourceAuthorityRole::StagexSeed)
        .ok_or_else(|| error("missing seed authority"))?;
    if lineage.seed.seed_digest.algorithm != "blake3" || lineage.seed.seed_digest.hex_value != seed.digest_blake3 {
        return Err(error("lineage seed differs from admitted seed"));
    }
    Ok(lineage)
}

fn validate_transition(
    lineage: &crunch_bootstrap_core::LineageManifest,
    index: &TransitionIndex,
    prepared: &PreparedRecipe,
) -> Result<(), RunError> {
    let program = prepared.source_recipe();
    let dependencies = RecipeDependencyIndex::new(program);
    validate_partition(&dependencies, index.tools.values())?;
    if index.tools.keys().ne(lineage
        .transition_tools
        .iter()
        .map(|tool| tool.id.clone())
        .collect::<BTreeSet<_>>()
        .iter())
        || index.sources.keys().ne(lineage
            .source_artifacts
            .iter()
            .map(|source| source.id.clone())
            .collect::<BTreeSet<_>>()
            .iter())
        || index
            .patches
            .keys()
            .ne(lineage.patches.iter().map(|patch| patch.id.clone()).collect::<BTreeSet<_>>().iter())
    {
        return Err(error("expansion omits or invents original lineage tools, sources, or patches"));
    }
    let mut artifacts = index.sources.clone();
    artifacts.extend(index.patches.clone());
    artifacts.insert("seed".to_string(), ArtifactRef::Source {
        role: SourceAuthorityRole::StagexSeed,
        path: String::new(),
    });
    for source in &lineage.source_artifacts {
        require_source_digest(prepared, &index.sources[&source.id], &source.digest)?;
    }
    for patch in &lineage.patches {
        require_source_digest(prepared, &index.patches[&patch.id], &patch.digest)?;
    }
    for tool in &lineage.transition_tools {
        let expanded = &index.tools[&tool.id];
        if expanded.outputs.keys().ne(tool.output_artifact_ids.iter().cloned().collect::<BTreeSet<_>>().iter()) {
            return Err(error(format!("original output inventory changed for {}", tool.id)));
        }
        for (id, reference) in &expanded.outputs {
            if artifacts.insert(id.clone(), reference.clone()).is_some() {
                return Err(error("ambiguous original artifact identity"));
            }
        }
    }
    for generated in &lineage.generated_artifacts {
        if index
            .tools
            .get(&generated.producing_tool_id)
            .and_then(|node| node.outputs.get(&generated.id))
            .is_none()
        {
            return Err(error(format!("missing original generated artifact {}", generated.id)));
        }
    }
    validate_transition_inputs_and_graph(lineage, index, prepared, &dependencies, &artifacts)
}

fn validate_transition_inputs_and_graph(
    lineage: &crunch_bootstrap_core::LineageManifest,
    index: &TransitionIndex,
    prepared: &PreparedRecipe,
    dependencies: &RecipeDependencyIndex<'_>,
    artifacts: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    const MAX_OMITTED_PREVIEW: usize = 8;
    let mut omitted = Vec::with_capacity(MAX_OMITTED_PREVIEW);
    let mut omitted_count = 0usize;
    for tool in &lineage.transition_tools {
        let node = &index.tools[&tool.id];
        for id in tool.source_artifact_ids.iter().chain(&tool.input_artifact_ids) {
            let canonical = crate::source_built_stagex_programs::canonical_original_source_id(id);
            let input =
                artifacts.get(canonical).ok_or_else(|| error(format!("unknown original input {}", canonical)))?;
            if node.disposes(canonical) {
                continue;
            }
            if !node_uses_input(dependencies, node, input) {
                omitted_count = omitted_count.saturating_add(1);
                if omitted.len() < MAX_OMITTED_PREVIEW {
                    omitted.push(format!("{}:{}", tool.id, canonical));
                }
            }
        }
    }
    if omitted_count > 0 {
        return Err(error(format!(
            "expanded commands omit {omitted_count} original source/bootstrap dependencies {omitted:?} without an authored disposition"
        )));
    }
    // Preserve graph edges independently of the tool input lists. Tool nodes
    // expand to their concrete outputs, never success labels or report digests.
    for edge in &lineage.stage_graph {
        // Edges into authenticated source/patch nodes describe admission, not
        // production by the seed. Do not invent an execution dependency for
        // source bytes that pre-exist the transition.
        if index.sources.contains_key(&edge.to_node_id) || index.patches.contains_key(&edge.to_node_id) {
            continue;
        }
        let from = node_references(&edge.from_node_id, artifacts, &index.tools)?;
        let to = node_references(&edge.to_node_id, artifacts, &index.tools)?;
        for input in from {
            if !to.iter().any(|output| depends_on(dependencies, output, input)) {
                return Err(error(format!(
                    "expanded program drops lineage edge {} -> {}",
                    edge.from_node_id, edge.to_node_id
                )));
            }
        }
    }
    for output in &lineage.provider_outputs {
        let reference = artifacts
            .get(&output.producing_artifact_id)
            .ok_or_else(|| error("provider output lacks original producer"))?;
        if !depends_on(dependencies, &prepared.export(TRANSITION)?.reference, reference) {
            return Err(error("canonical transition tree omits an original provider product"));
        }
    }
    Ok(())
}

fn node_references<'a>(
    id: &str,
    artifacts: &'a BTreeMap<String, ArtifactRef>,
    tools: &'a BTreeMap<String, ExpandedNode>,
) -> Result<Vec<&'a ArtifactRef>, RunError> {
    if let Some(reference) = artifacts.get(id) {
        return Ok(vec![reference]);
    }
    if let Some(node) = tools.get(id) {
        return Ok(node.outputs.values().collect());
    }
    Err(error(format!("unmapped original lineage node {id}")))
}

fn require_source_digest(
    prepared: &PreparedRecipe,
    reference: &ArtifactRef,
    digest: &crunch_bootstrap_core::DigestEntry,
) -> Result<(), RunError> {
    if matches!(reference, ArtifactRef::Produced { .. }) || digest.algorithm != "blake3" {
        return Err(error("lineage source/patch must retain authenticated source BLAKE3 identity"));
    }
    let binding = prepared.bindings.get(reference).ok_or_else(|| error("unused/unbound original source input"))?;
    // Original archive lineage pins the canonical source RECORD content, not
    // the different runtime tree hash after authenticated archive hydration.
    if let ArtifactRef::ManifestSource {
        role,
        record_identity,
        member,
    } = reference
        && member.is_empty()
    {
        let manifest_path = prepared.sources.get(role).ok_or_else(|| error("unbound original source manifest"))?;
        let manifest = crate::source_bundle::read_source_bundle(manifest_path)?;
        let mut records = manifest.records.iter().filter(|record| record.identity == *record_identity);
        let record = records.next().ok_or_else(|| error("original source record missing"))?;
        if records.next().is_some()
            || !crate::source_bundle::source_record_is_fetcher_input(record)
            || record.content_blake3 != digest.hex_value
        {
            return Err(error("original source record identity drift"));
        }
        return Ok(());
    }
    // The lineage pins the canonical StageX closure by its manifest identity, and
    // its provenance says that identity is loaded and validated before Stage0
    // execution. Comparing the closure file's byte hash would name a different
    // value, so the manifest identity is the authenticated fact here.
    if let ArtifactRef::Source {
        role: SourceAuthorityRole::StagexSourceBundle,
        path,
    } = reference
        && path.is_empty()
    {
        let manifest = crate::source_bundle::read_source_bundle(&binding.path)?;
        if manifest.manifest_blake3 != digest.hex_value {
            return Err(error("original StageX source closure manifest identity drift"));
        }
        return Ok(());
    }
    if recipe::digest(&binding.path)?.1 != digest.hex_value {
        return Err(error("original source/patch identity drift"));
    }
    Ok(())
}

fn validate_publication(
    index: &PublicationIndex,
    transition: &PreparedRecipe,
    prepared: &PreparedRecipe,
) -> Result<(), RunError> {
    require_export(prepared, "stagex-provider", ArtifactKind::Tree, Some("stagex-provider"))?;
    let dependencies = RecipeDependencyIndex::new(prepared.source_recipe());
    let tool_exports: &[&str] = if index.binutils_admitted {
        &TOOL_EXPORTS
    } else {
        &TOOL_EXPORTS[..BINUTILS_FREE_TOOL_EXPORTS]
    };
    for role in tool_exports {
        require_export(prepared, role, ArtifactKind::Executable, None)?;
    }
    for role in ["musl.headers", "musl.libraries"] {
        require_export(prepared, role, ArtifactKind::Tree, None)?;
    }
    let launches = crate::stagex_provider::provider_validation_launches()
        .into_iter()
        .filter(|(id, _)| index.binutils_admitted || !BINUTILS_LAUNCHES.contains(id))
        .collect::<Vec<_>>();
    let expected = launches.iter().map(|(id, _)| id.to_string()).collect::<BTreeSet<_>>();
    if index.validation_commands.keys().ne(expected.iter()) {
        return Err(error("publication omits original runtime supplement/positive/negative validation commands"));
    }
    let mut commands = BTreeSet::new();
    for (id, executable_path) in launches {
        validate_publication_launch(index, prepared, id, executable_path, &mut commands)?;
    }
    let product = &prepared.export("stagex-provider")?.reference;
    if !depends_on(&dependencies, product, &transition.export(TRANSITION)?.reference) {
        return Err(error("publication canonical tree drops its actual transition producer"));
    }
    for role in tool_exports {
        if !depends_on(&dependencies, product, &prepared.export(role)?.reference) {
            return Err(error(format!("provider tree omits individual tool {role}")));
        }
    }
    Ok(())
}

fn validate_publication_launch<'a>(
    index: &'a PublicationIndex,
    prepared: &PreparedRecipe,
    id: &str,
    executable_path: &str,
    commands: &mut BTreeSet<&'a String>,
) -> Result<(), RunError> {
    let step_id = &index.validation_commands[id];
    if !commands.insert(step_id) {
        return Err(error("distinct publication launches share one leaf command"));
    }
    let step = prepared
        .source_recipe()
        .steps
        .iter()
        .find(|step| step.id == *step_id)
        .ok_or_else(|| error("unknown publication validation command"))?;
    let RecipeOperation::Exec {
        executable_input,
        exit_policy,
        ..
    } = &step.operation
    else {
        return Err(error("publication validation must execute an individual tool"));
    };
    let recipe::RecipeExitPolicy::Exact {
        code: expected_exit_code,
    } = exit_policy
    else {
        return Err(error("publication validation requires one exact original exit status"));
    };
    let expected = match id {
        "tcc-execution" | "positive-execution" => Some(42),
        "tcc-negative" | "as-negative" => None,
        _ => Some(0),
    };
    if expected.is_some_and(|code| *expected_exit_code != code) || (expected.is_none() && *expected_exit_code == 0) {
        return Err(error("original positive/negative provider validation status contract changed"));
    }
    let role = match executable_path {
        "bin/x86_64-linux-musl-tcc" => "tcc",
        "bin/x86_64-linux-musl-as" => "as",
        "bin/x86_64-linux-musl-ld" => "ld",
        ".validation/tcc-positive" | ".validation/binutils-positive" => {
            let executable = &step.inputs[executable_input];
            let compiler_command = if id == "tcc-execution" {
                "tcc-positive"
            } else {
                "ld-positive"
            };
            let producer = &index.validation_commands[compiler_command];
            if !matches!(executable, ArtifactRef::Produced { action_id, .. } if action_id == &format!("{PUBLICATION}/{producer}"))
            {
                return Err(error("provider smoke does not execute its actual positive-build output"));
            }
            return Ok(());
        }
        _ => return Err(error(format!("unrecognized upstream publication executable {executable_path}"))),
    };
    // Runtime-smoke executables are local generated leaves; provider tools
    // retain the exact produced executable export, not a tree subpath.
    if step.inputs.get(executable_input) != Some(&prepared.export(role)?.reference) {
        return Err(error("publication command selects a different produced tool"));
    }
    Ok(())
}

pub(crate) fn require_export(
    prepared: &PreparedRecipe,
    role: &str,
    kind: ArtifactKind,
    canonical: Option<&str>,
) -> Result<(), RunError> {
    let binding = prepared.export(role)?;
    let ArtifactRef::Produced { action_id, output_id } = &binding.reference else {
        return Err(error("export must be individually produced"));
    };
    if binding.kind != kind
        || !action_id.starts_with(&format!("{}/", prepared.adapter().stage_id))
        || canonical.is_some_and(|id| output_id != id)
    {
        return Err(error(format!("invalid source-produced export {role}")));
    }
    Ok(())
}

/// Check actual operand references, not merely declared-but-unused input labels.
/// Declared input names an operation addresses by name. Authoring uses this to
/// bind stage-wide exact artifacts where a shared environment word references
/// them; `used_inputs` resolves the same names to their references.
pub(crate) fn referenced_input_names(step: &RecipeStep) -> BTreeSet<&str> {
    let mut names = BTreeSet::<&str>::new();
    match &step.operation {
        RecipeOperation::Controller { .. }
        | RecipeOperation::CopyText { .. }
        | RecipeOperation::ExtractArchive { .. }
        | RecipeOperation::AssembleTree { .. }
        | RecipeOperation::MaterializeFetcher { .. }
        | RecipeOperation::ObservePhase { .. }
        | RecipeOperation::WriteText { .. }
        | RecipeOperation::MaterializeRecord { .. } => {}
        RecipeOperation::Exec {
            executable_input,
            arguments,
            environment,
            runtime_mounts,
            cwd_input,
            stdin_input,
            guard,
            output_seeds,
            invocation_input,
            ..
        } => {
            names.insert(executable_input);
            names.extend(cwd_input.iter().map(String::as_str));
            names.extend(stdin_input.iter().map(String::as_str));
            names.extend(runtime_mounts.values().map(String::as_str));
            names.extend(output_seeds.values().map(String::as_str));
            names.extend(invocation_input.iter().map(String::as_str));
            if let Some(guard) = guard {
                names.extend(guard.conditions.iter().map(|condition| condition.status_input.as_str()));
            }
            for word in arguments.iter().chain(environment.values()) {
                for part in &word.parts {
                    match part {
                        WordPart::Input { name, .. }
                        | WordPart::TextInput { name }
                        | WordPart::TextSlice { name, .. } => {
                            names.insert(name);
                        }
                        WordPart::Runtime { mount, .. } => {
                            if let Some(name) = runtime_mounts.get(mount) {
                                names.insert(name);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    names
}

fn used_controller_inputs<'a>(
    step: &'a RecipeStep,
    specification: &'a crate::source_built_stagex_programs::controller::ControllerSpec,
    guard: Option<&'a recipe::RecipeGuard>,
) -> BTreeSet<&'a ArtifactRef> {
    use crate::source_built_stagex_programs::controller::ControllerExecutable;

    // The compact catalog is consumed by the shared controller
    // templates: source roots, command roots and exact image selectors.
    // Unrelated step input labels are not dependency authority.
    let mut references = BTreeSet::from([&specification.controller]);
    references.extend(specification.inputs.values());
    for slot in &specification.slots {
        references.extend(slot.inputs.values());
        match &slot.executable {
            ControllerExecutable::Fixed(image) => {
                references.insert(image);
            }
            ControllerExecutable::Adapted {
                executable,
                original_image,
            } => {
                references.insert(executable);
                references.insert(original_image);
            }
            ControllerExecutable::Inventory(images) => {
                references.extend(images.iter().map(|(_, image)| image));
            }
            // Generated images depend on the controller's own earlier
            // producer slots, not a new external executable grant.
            ControllerExecutable::RequestOutput { .. } => {}
        }
    }
    if let Some(guard) = guard {
        references.extend(guard.conditions.iter().filter_map(|condition| step.inputs.get(&condition.status_input)));
    }
    references
}

fn collect_exec_input_names<'a>(step: &'a RecipeStep, names: &mut BTreeSet<&'a str>) {
    let RecipeOperation::Exec {
        executable_input,
        arguments,
        environment,
        runtime_mounts,
        cwd_input,
        stdin_input,
        guard,
        output_seeds,
        invocation_input,
        ..
    } = &step.operation
    else {
        return;
    };
    names.insert(executable_input);
    names.extend(cwd_input.iter().map(String::as_str));
    names.extend(stdin_input.iter().map(String::as_str));
    names.extend(runtime_mounts.values().map(String::as_str));
    names.extend(output_seeds.values().map(String::as_str));
    names.extend(invocation_input.iter().map(String::as_str));
    let has_response_argument = arguments.iter().any(|word| {
        word.parts.len() == 2
            && matches!(&word.parts[0], WordPart::Literal { text } if text == "@")
            && matches!(&word.parts[1], WordPart::Input { .. })
    });
    if invocation_input.is_some() || has_response_argument {
        names.extend(step.inputs.keys().map(String::as_str));
    }
    if let Some(guard) = guard {
        names.extend(guard.conditions.iter().map(|condition| condition.status_input.as_str()));
    }
    for word in arguments.iter().chain(environment.values()) {
        for part in &word.parts {
            match part {
                WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => {
                    names.insert(name);
                }
                WordPart::Runtime { mount, .. } => {
                    if let Some(name) = runtime_mounts.get(mount) {
                        names.insert(name);
                    }
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn used_inputs(step: &RecipeStep) -> BTreeSet<&ArtifactRef> {
    let mut names = BTreeSet::<&str>::new();
    match &step.operation {
        RecipeOperation::Controller { specification, guard } => {
            return used_controller_inputs(step, specification, guard.as_ref());
        }
        RecipeOperation::Exec { .. } => collect_exec_input_names(step, &mut names),
        RecipeOperation::CopyText { input, .. } | RecipeOperation::ExtractArchive { input, .. } => {
            names.insert(input);
        }
        RecipeOperation::AssembleTree { entries, .. } => {
            names.extend(entries.values().map(String::as_str));
        }
        RecipeOperation::MaterializeFetcher {
            role, record_identity, ..
        } => {
            // Hydration consumes the exact manifest root it authenticates and
            // the selected record root, never arbitrary labels or submembers.
            names.extend(step.inputs.iter().filter_map(|(name, reference)| match reference {
                ArtifactRef::ManifestSource {
                    role: input_role,
                    record_identity: input_identity,
                    member,
                } if input_role == role && input_identity == record_identity && member.is_empty() => {
                    Some(name.as_str())
                }
                ArtifactRef::Source { role: input_role, path } if input_role == role && path.is_empty() => {
                    Some(name.as_str())
                }
                _ => None,
            }));
        }
        RecipeOperation::ObservePhase { state, .. } => {
            if let Some(state) = state {
                names.insert(&state.skipped_input);
            }
        }
        RecipeOperation::WriteText { .. } | RecipeOperation::MaterializeRecord { .. } => {}
    }
    names.into_iter().filter_map(|name| step.inputs.get(name)).collect()
}

struct IndexedStep<'a> {
    step: &'a RecipeStep,
    used_inputs: BTreeSet<&'a ArtifactRef>,
}

/// Borrowed for one validation pass; actual operands are resolved only once.
pub(crate) struct RecipeDependencyIndex<'a> {
    stage_id: &'a str,
    steps: BTreeMap<&'a str, IndexedStep<'a>>,
}

impl<'a> RecipeDependencyIndex<'a> {
    pub(crate) fn new(program: &'a SourceRecipe) -> Self {
        Self {
            stage_id: &program.stage_id,
            steps: program
                .steps
                .iter()
                .map(|step| {
                    (step.id.as_str(), IndexedStep {
                        step,
                        used_inputs: used_inputs(step),
                    })
                })
                .collect(),
        }
    }

    fn local_step_id<'b>(&self, action_id: &'b str) -> Option<&'b str> {
        action_id.strip_prefix(self.stage_id)?.strip_prefix('/')
    }

    fn producer(&self, reference: &ArtifactRef) -> Option<&IndexedStep<'a>> {
        let ArtifactRef::Produced { action_id, .. } = reference else {
            return None;
        };
        self.steps.get(self.local_step_id(action_id)?)
    }

    pub(crate) fn step(&self, id: &str) -> Option<&'a RecipeStep> {
        self.steps.get(id).map(|entry| entry.step)
    }

    pub(crate) fn uses_input(&self, input: &ArtifactRef) -> bool {
        self.steps.values().any(|entry| entry.used_inputs.contains(input))
    }
}

pub(crate) fn depends_on(index: &RecipeDependencyIndex<'_>, output: &ArtifactRef, input: &ArtifactRef) -> bool {
    if output == input {
        return true;
    }
    let mut pending = index.producer(output).into_iter().collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    while let Some(entry) = pending.pop() {
        let step = entry.step;
        if !seen.insert(step.id.as_str()) {
            continue;
        }
        for reference in &entry.used_inputs {
            if *reference == input {
                return true;
            }
            pending.extend(index.producer(reference));
        }
        if let RecipeOperation::ObservePhase { phase, state, .. } = &step.operation
            && let Some(observed) = index.steps.get(phase.as_str())
        {
            // The typed outcome depends on the actual phase, not on an
            // invented output that would be absent when the phase is skipped.
            if let Some(state) = state
                && let ArtifactRef::Produced { action_id, output_id } = input
                && index.local_step_id(action_id) == Some(phase.as_str())
                && output_id == &state.output
                && observed.step.outputs.contains_key(output_id)
            {
                return true;
            }
            pending.push(observed);
        }
    }
    false
}

pub(crate) fn node_uses_input(index: &RecipeDependencyIndex<'_>, node: &ExpandedNode, input: &ArtifactRef) -> bool {
    node.step_ids
        .iter()
        .filter_map(|id| index.steps.get(id.as_str()))
        .any(|entry| entry.used_inputs.contains(input))
}

pub(crate) fn require_node_input(
    index: &RecipeDependencyIndex<'_>,
    node: &ExpandedNode,
    input: &ArtifactRef,
) -> Result<(), RunError> {
    if !node_uses_input(index, node, input) {
        let described = match input {
            ArtifactRef::Source { role, path } => format!("Source {{ role: {role:?}, path: {path:?} }}"),
            ArtifactRef::ManifestSource {
                role,
                record_identity,
                member,
            } => format!("ManifestSource {{ role: {role:?}, record: {record_identity}, member: {member:?} }}"),
            ArtifactRef::Produced { action_id, output_id } => {
                format!("Produced {{ action: {action_id}, output: {output_id} }}")
            }
        };
        let steps = node.step_ids.iter().filter_map(|id| index.step(id)).collect::<Vec<_>>();
        let bound = steps.iter().flat_map(|step| step.inputs.values()).collect::<BTreeSet<_>>().len();
        return Err(error(format!(
            "expanded commands omit an original source/bootstrap dependency: no step among {} uses {described}; {} distinct inputs are bound",
            steps.len(),
            bound
        )));
    }
    Ok(())
}

pub(crate) fn validate_partition<'a>(
    index: &RecipeDependencyIndex<'_>,
    nodes: impl Iterator<Item = &'a ExpandedNode>,
) -> Result<(), RunError> {
    let mut assigned = BTreeSet::new();
    for node in nodes {
        if node.step_ids.is_empty() || node.outputs.is_empty() {
            return Err(error("missing concrete original-node expansion"));
        }
        for id in &node.step_ids {
            if !index.steps.contains_key(id.as_str()) || !assigned.insert(id.as_str()) {
                return Err(error("unknown or multiply assigned leaf step"));
            }
        }
        if !node
            .step_ids
            .iter()
            .any(|id| matches!(index.steps[id.as_str()].step.operation, RecipeOperation::Exec { .. }))
        {
            return Err(error("original build/generator node lacks an actual command"));
        }
        for reference in node.outputs.values() {
            let ArtifactRef::Produced { action_id, output_id } = reference else {
                return Err(error("original build output is imported source"));
            };
            let id =
                index.local_step_id(action_id).ok_or_else(|| error("original output has another stage producer"))?;
            if !node.step_ids.contains(id) || !index.step(id).is_some_and(|step| step.outputs.contains_key(output_id)) {
                return Err(error("original output lacks its exact owned leaf producer"));
            }
        }
    }
    if assigned.len() != index.steps.len() {
        return Err(error("unclassified source/generator/command leaf steps"));
    }
    for entry in index.steps.values() {
        let step = entry.step;
        let used = &entry.used_inputs;
        if used.len() != step.inputs.values().collect::<BTreeSet<_>>().len() {
            let mut unused = step
                .inputs
                .iter()
                .filter(|(_, reference)| !used.contains(*reference))
                .map(|(name, _)| name.as_str())
                .take(6)
                .collect::<Vec<_>>();
            unused.sort_unstable();
            return Err(error(format!(
                "step {} binds unused inputs {unused:?} that cannot stand in for original command dependencies",
                step.id
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_built_recipe::RecipeWord;

    fn source(path: &str) -> ArtifactRef {
        ArtifactRef::Source {
            role: SourceAuthorityRole::StagexSourceBundle,
            path: path.into(),
        }
    }

    fn product(step: &str, output: &str) -> ArtifactRef {
        ArtifactRef::Produced {
            action_id: format!("stagex-transition/{step}"),
            output_id: output.into(),
        }
    }

    fn phase() -> RecipeStep {
        RecipeStep {
            id: "phase".into(),
            inputs: BTreeMap::from([
                ("tool".into(), source("tool.c")),
                ("status".into(), product("probe", "exit-status")),
                ("previous".into(), product("prepare", "state")),
            ]),
            outputs: BTreeMap::from([("state".into(), recipe::RecipeOutput {
                kind: ArtifactKind::Tree,
                bytes_max: 4096,
            })]),
            operation: RecipeOperation::Exec {
                command_state: None,
                executable_input: "tool".into(),
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                merge_stderr: false,
                invocation_input: None,
                exit_policy: recipe::RecipeExitPolicy::Exact { code: 0 },
                guard: Some(recipe::RecipeGuard {
                    conditions: vec![recipe::RecipeGuardCondition {
                        status_input: "status".into(),
                        accepted_codes: vec![0],
                    }],
                }),
                output_seeds: BTreeMap::from([("state".into(), "previous".into())]),
            },
        }
    }

    fn program(steps: Vec<RecipeStep>) -> SourceRecipe {
        SourceRecipe {
            schema: recipe::SCHEMA.into(),
            stage_id: "stagex-transition".into(),
            preparation: recipe::RecipePreparation {
                tool: "dependency-fixture".into(),
                provenance: "inert source graph".into(),
            },
            steps,
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: Vec::new(),
        }
    }

    #[test]
    fn phase_observation_retains_guard_seed_and_both_real_state_dependencies() {
        let phase = phase();
        let observer = RecipeStep {
            id: "observe".into(),
            inputs: BTreeMap::from([("previous".into(), product("prepare", "state"))]),
            outputs: BTreeMap::from([("state".into(), recipe::RecipeOutput {
                kind: ArtifactKind::Tree,
                bytes_max: 4096,
            })]),
            operation: RecipeOperation::ObservePhase {
                phase: "phase".into(),
                output: "outcome".into(),
                state: Some(recipe::RecipePhaseState {
                    output: "state".into(),
                    skipped_input: "previous".into(),
                    skipped_path: String::new(),
                }),
            },
        };
        let graph = program(vec![phase, observer]);
        let dependencies = RecipeDependencyIndex::new(&graph);
        let result = product("observe", "state");
        for dependency in [
            source("tool.c"),
            product("probe", "exit-status"),
            product("prepare", "state"),
            product("phase", "state"),
        ] {
            assert!(depends_on(&dependencies, &result, &dependency), "lost actual phase dependency {dependency:?}");
        }
        assert!(!depends_on(&dependencies, &result, &source("unrelated.c")));
        assert!(!depends_on(&dependencies, &result, &product("phase", "invented-output")));
        for action_id in [
            "other-stage/phase",
            "stagex-transition-extra/phase",
            "stagex-transition/phase-extra",
        ] {
            let foreign_state = ArtifactRef::Produced {
                action_id: action_id.into(),
                output_id: "state".into(),
            };
            assert!(!depends_on(&dependencies, &result, &foreign_state));
        }
    }

    #[test]
    fn producer_lookup_requires_exact_local_stage_and_step() {
        let copied = RecipeStep {
            id: "copy".into(),
            inputs: BTreeMap::from([("state".into(), product("phase", "state"))]),
            outputs: BTreeMap::from([("tree".into(), recipe::RecipeOutput {
                kind: ArtifactKind::Tree,
                bytes_max: 4096,
            })]),
            operation: RecipeOperation::AssembleTree {
                entries: BTreeMap::from([("state".into(), "state".into())]),
                output: "tree".into(),
            },
        };
        let graph = program(vec![phase(), copied]);
        let dependencies = RecipeDependencyIndex::new(&graph);
        let result = product("copy", "tree");
        assert!(depends_on(&dependencies, &result, &source("tool.c")));
        assert!(depends_on(&dependencies, &result, &result));
        for action_id in [
            "other-stage/phase",
            "stagex-transition-extra/phase",
            "stagex-transition/phase-extra",
            "stagex-transitionphase",
            "stagex-transition//phase",
        ] {
            let foreign = ArtifactRef::Produced {
                action_id: action_id.into(),
                output_id: "state".into(),
            };
            assert!(!depends_on(&dependencies, &foreign, &source("tool.c")), "resolved {action_id} locally");
            assert!(!depends_on(&dependencies, &result, &foreign), "substituted {action_id} for the actual input");
            let node = ExpandedNode {
                step_ids: BTreeSet::from(["phase".into(), "copy".into()]),
                outputs: BTreeMap::from([("state".into(), foreign)]),
                ..ExpandedNode::default()
            };
            assert!(validate_partition(&dependencies, std::iter::once(&node)).is_err());
        }
    }

    #[test]
    fn superseding_a_lineage_input_requires_an_authored_reason() {
        let declared = ExpandedNode {
            input_dispositions: BTreeMap::from([(
                "kaem-0".into(),
                "expansion runs the script commands directly".into(),
            )]),
            ..ExpandedNode::default()
        };
        assert!(declared.disposes("kaem-0"));
        assert!(!declared.disposes("stage0-kaem"));
        let blank = ExpandedNode {
            input_dispositions: BTreeMap::from([("kaem-0".into(), "   ".into())]),
            ..ExpandedNode::default()
        };
        assert!(!blank.disposes("kaem-0"));
    }

    #[test]
    fn response_file_leaves_keep_every_declared_input() {
        let mut response = phase();
        response.id = "response".into();
        response.inputs.insert("addressable".into(), source("addressable.c"));
        let RecipeOperation::Exec { arguments, .. } = &mut response.operation else {
            unreachable!()
        };
        *arguments = vec![RecipeWord {
            parts: vec![WordPart::Literal { text: "@".into() }, WordPart::Input {
                name: "tool".into(),
                path: String::new(),
            }],
        }];
        let used = used_inputs(&response);
        assert!(used.contains(&source("addressable.c")), "response-file operands stay addressable");
        assert!(used.contains(&response.inputs["status"]));

        let mut static_step = response.clone();
        static_step.id = "static".into();
        let RecipeOperation::Exec { arguments, .. } = &mut static_step.operation else {
            unreachable!()
        };
        *arguments = Vec::new();
        assert!(!used_inputs(&static_step).contains(&source("addressable.c")));
    }

    #[test]
    fn unused_labels_cannot_satisfy_original_node_dependencies() {
        let mut phase = phase();
        let unused = source("unread.c");
        phase.inputs.insert("unused".into(), unused.clone());
        let graph = program(vec![phase]);
        let dependencies = RecipeDependencyIndex::new(&graph);
        let node = ExpandedNode {
            step_ids: BTreeSet::from(["phase".into()]),
            outputs: BTreeMap::from([("state".into(), product("phase", "state"))]),
            ..ExpandedNode::default()
        };
        let error = validate_partition(&dependencies, std::iter::once(&node)).unwrap_err();
        assert!(error.to_string().contains("unused inputs"));
        assert!(require_node_input(&dependencies, &node, &unused).unwrap_err().to_string().contains("omit"));
        assert!(!depends_on(&dependencies, &product("phase", "state"), &unused));
    }

    #[test]
    fn referenced_names_cover_shared_environment_words_only() {
        let step = RecipeStep {
            id: "script".into(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            operation: RecipeOperation::Exec {
                executable_input: "helper".into(),
                invocation_input: None,
                arguments: vec![RecipeWord {
                    parts: vec![WordPart::Literal { text: "--plain".into() }],
                }],
                environment: BTreeMap::from([("MANTLE_RUST_PROVIDER".into(), RecipeWord {
                    parts: vec![WordPart::Input {
                        name: "rust-provider".into(),
                        path: String::new(),
                    }],
                })]),
                runtime_mounts: BTreeMap::new(),
                cwd_input: Some("source-package".into()),
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                command_state: None,
                guard: None,
                merge_stderr: false,
                exit_policy: recipe::RecipeExitPolicy::Exact { code: 0 },
            },
        };
        let names = referenced_input_names(&step);
        assert!(names.contains("helper"));
        assert!(names.contains("rust-provider"));
        assert!(names.contains("source-package"));
        assert!(!names.contains("unbound"));
        let literal_only = RecipeStep {
            operation: RecipeOperation::Exec {
                executable_input: "helper".into(),
                invocation_input: None,
                arguments: vec![RecipeWord {
                    parts: vec![WordPart::Literal { text: "--plain".into() }],
                }],
                environment: BTreeMap::from([("LITERAL".into(), RecipeWord {
                    parts: vec![WordPart::Literal { text: "value".into() }],
                })]),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                command_state: None,
                guard: None,
                merge_stderr: false,
                exit_policy: recipe::RecipeExitPolicy::Exact { code: 0 },
            },
            ..step
        };
        assert_eq!(referenced_input_names(&literal_only), BTreeSet::from(["helper"]));
    }

    #[test]
    fn fetcher_hydration_consumes_only_exact_manifest_and_selected_record_roots() {
        let selected = ArtifactRef::ManifestSource {
            role: SourceAuthorityRole::StagexSourceBundle,
            record_identity: "original".into(),
            member: String::new(),
        };
        let wrong = ArtifactRef::ManifestSource {
            role: SourceAuthorityRole::StagexSourceBundle,
            record_identity: "other".into(),
            member: String::new(),
        };
        let step = RecipeStep {
            id: "hydrate".into(),
            inputs: BTreeMap::from([
                ("manifest".into(), source("")),
                ("source".into(), selected.clone()),
                ("wrong".into(), wrong.clone()),
                ("member".into(), source("subtree")),
            ]),
            outputs: BTreeMap::new(),
            operation: RecipeOperation::MaterializeFetcher {
                role: SourceAuthorityRole::StagexSourceBundle,
                record_identity: "original".into(),
                output: "tree".into(),
            },
        };
        let consumed = used_inputs(&step);
        assert!(consumed.contains(&selected));
        assert!(consumed.contains(&source("")));
        assert!(!consumed.contains(&wrong));
        assert!(!consumed.contains(&source("subtree")));
    }
}
