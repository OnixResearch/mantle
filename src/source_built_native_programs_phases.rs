//! Source-owned GCC specs expansion followed by exact individual native leaves.
//! The GCC driver executes only `-###`; its original specs, not a replacement
//! flag table, choose the phase arguments. No process-launching driver is used
//! to compile, assemble or link an object.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::errors::RunError;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeGuard;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;

pub(crate) const GCC_PHASE_HELPER_SOURCE: &str = include_str!("source_built_native_programs_gcc_phases.c");
const LOG_BYTES_MAX: u64 = 16 * 1024 * 1024;
const RESPONSE_BYTES_MAX: u64 = 1024 * 1024;

/// One original specs-selected phase. `expected_image` is the precise image
/// named by GCC, independently of `executable`, which is its exact Produced
/// executable binding. A tree prefix is never executable authority.
pub(crate) struct GccPhase {
    pub executable: ArtifactRef,
    pub expected_image: RecipeWord,
    pub inputs: BTreeMap<String, ArtifactRef>,
    pub outputs: BTreeMap<String, RecipeOutput>,
    /// Source virtual path prefix -> direct leaf virtual path prefix. Every
    /// destination must name one of this phase's declared inputs or outputs.
    pub path_mappings: BTreeMap<String, String>,
    pub runtime_mounts: BTreeMap<String, String>,
    /// Phase-only environment, such as the original collect2 query mode and
    /// its Produced driver metadata log. These do not affect the specs query.
    pub environment: BTreeMap<String, RecipeWord>,
    /// Fresh OUTPUT LABEL -> exact Produced INPUT LABEL, common immutable
    /// versioning before the unchanged tool executes.
    pub output_seeds: BTreeMap<String, String>,
    pub cwd_output: Option<String>,
    pub guard: Option<RecipeGuard>,
    pub exit_policy: RecipeExitPolicy,
    pub merge_stderr: bool,
    /// Produced canonical invocation for this exact executable. When selected,
    /// it supplies the response-file argument and real source environment;
    /// `environment` must be empty rather than silently inventing defaults.
    pub invocation_input: Option<String>,
}

pub(crate) struct GccInvocation {
    pub id: String,
    pub driver: ArtifactRef,
    pub splitter: ArtifactRef,
    pub inputs: BTreeMap<String, ArtifactRef>,
    /// The original driver arguments. The author adds only `-###`.
    pub arguments: Vec<RecipeWord>,
    pub environment: BTreeMap<String, RecipeWord>,
    pub runtime_mounts: BTreeMap<String, String>,
    pub cwd_input: Option<String>,
    pub phases: Vec<GccPhase>,
}

/// Response-producing original generator phases, such as collect2's guarded
/// non-collecting first-link query, feed this pipeline without inventing argv.
pub(crate) struct GccResponseInvocation {
    /// Input names the authored operands address; every phase response may
    /// reference them even when the phase declares no word of its own.
    pub authored_inputs: BTreeSet<String>,
    pub id: String,
    pub splitter: ArtifactRef,
    pub inputs: BTreeMap<String, ArtifactRef>,
    pub log: ArtifactRef,
    pub environment: BTreeMap<String, RecipeWord>,
    pub cwd_input: Option<String>,
    pub phases: Vec<GccPhase>,
}

pub(crate) struct GccExpansion {
    pub phase_outputs: Vec<BTreeMap<String, ArtifactRef>>,
}

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("native GCC phase authoring: {}", message.into()))
}
fn produced(stage: &str, id: &str, output: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{stage}/{id}"),
        output_id: output.to_string(),
    }
}
fn literal(text: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: text.into() }],
    }
}
fn input(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: name.to_string(),
            path: String::new(),
        }],
    }
}
fn output(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: name.to_string(),
            path: String::new(),
        }],
    }
}
fn text_output(bytes_max: u64) -> RecipeOutput {
    RecipeOutput {
        kind: ArtifactKind::Text,
        bytes_max,
    }
}
fn require_produced(reference: &ArtifactRef) -> Result<(), RunError> {
    if matches!(reference, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("driver, splitter and phase tools must be exact Produced artifacts"))
    }
}
fn insert_input(
    inputs: &mut BTreeMap<String, ArtifactRef>,
    name: String,
    reference: ArtifactRef,
) -> Result<(), RunError> {
    if inputs.insert(name.clone(), reference).is_some() {
        return Err(error(format!("reserved or duplicate input {name}")));
    }
    Ok(())
}

fn inherit_guard_inputs(
    inputs: &mut BTreeMap<String, ArtifactRef>,
    phase: &GccPhase,
    guard: Option<&RecipeGuard>,
) -> Result<(), RunError> {
    let Some(guard) = guard else {
        return Ok(());
    };
    for condition in &guard.conditions {
        let Some(reference) = phase.inputs.get(&condition.status_input) else {
            if !inputs.contains_key(&condition.status_input) {
                return Err(error(format!("unbound guard status {}", condition.status_input)));
            }
            continue;
        };
        match inputs.get(&condition.status_input) {
            Some(existing) if existing != reference => {
                return Err(error("guard status input identity collision"));
            }
            Some(_) => {}
            None => {
                inputs.insert(condition.status_input.clone(), reference.clone());
            }
        }
    }
    Ok(())
}

/// The stable identity allows a subsequent phase to declare its preceding
/// assembly/object input before appending the complete source-owned pipeline.
pub(crate) fn gcc_phase_output(stage: &str, invocation: &str, phase: usize, output: &str) -> ArtifactRef {
    produced(stage, &format!("{invocation}.phase-{phase}"), output)
}

fn validate_mapping_destination(
    destination: &str,
    inputs: &BTreeMap<String, ArtifactRef>,
    outputs: &BTreeMap<String, RecipeOutput>,
    runtime_mounts: &BTreeMap<String, String>,
) -> Result<(), RunError> {
    let (rest, is_input) = if let Some(rest) = destination.strip_prefix("/inputs/") {
        (rest, true)
    } else if let Some(rest) = destination.strip_prefix("/outputs/") {
        (rest, false)
    } else {
        let tail = runtime_mounts
            .keys()
            .find_map(|root| {
                if destination == root.as_str() {
                    Some("")
                } else {
                    destination.strip_prefix(root.as_str()).and_then(|suffix| suffix.strip_prefix('/'))
                }
            })
            .ok_or_else(|| error("phase path mapping leaves exact declared input/output/runtime roots"))?;
        crate::source_built_recipe::relative(tail, true)?;
        return Ok(());
    };
    crate::source_built_recipe::relative(rest, false)?;
    let name = rest.split('/').next().ok_or_else(|| error("empty mapped artifact"))?;
    if (is_input && !inputs.contains_key(name)) || (!is_input && !outputs.contains_key(name)) {
        return Err(error(format!("path mapping names undeclared artifact {name}")));
    }
    Ok(())
}

struct ExecInputFilter<'a> {
    executable_input: &'a str,
    authored_inputs: &'a BTreeSet<String>,
    arguments: &'a [RecipeWord],
    environment: &'a BTreeMap<String, RecipeWord>,
    runtime_mounts: &'a BTreeMap<String, String>,
    cwd_input: Option<&'a String>,
    invocation_input: Option<&'a String>,
    guard: Option<&'a RecipeGuard>,
}

/// Append an entire specs query -> strict response production -> direct phase
/// pipeline atomically. Callers retain original source/configuration/generator
/// inputs; this function never invents flags, sysroots, objects or runtimes.
///
/// Keep only the inputs this command can actually read: its executable,
/// argument/environment words, runtime mount sources, cwd, authenticated
/// invocation and guard status inputs. Later phases receive their own inputs.
fn retain_referenced_exec_inputs(inputs: &mut BTreeMap<String, ArtifactRef>, filter: ExecInputFilter<'_>) {
    let mut used = std::collections::BTreeSet::new();
    for word in filter.arguments.iter().chain(filter.environment.values()) {
        for part in &word.parts {
            match part {
                crate::source_built_recipe::WordPart::Input { name, .. }
                | crate::source_built_recipe::WordPart::TextInput { name }
                | crate::source_built_recipe::WordPart::TextSlice { name, .. } => {
                    used.insert(name.clone());
                }
                crate::source_built_recipe::WordPart::Runtime { mount, .. } => {
                    if let Some(name) = filter.runtime_mounts.get(mount) {
                        used.insert(name.clone());
                    }
                }
                _ => {}
            }
        }
    }
    used.extend(filter.runtime_mounts.values().cloned());
    if let Some(name) = filter.cwd_input {
        used.insert(name.clone());
    }
    if let Some(name) = filter.invocation_input {
        used.insert(name.clone());
    }
    if let Some(guard) = filter.guard {
        for condition in &guard.conditions {
            used.insert(condition.status_input.clone());
        }
    }
    inputs.retain(|name, _| {
        used.contains(name) || filter.authored_inputs.contains(name) || name == filter.executable_input
    });
}

pub(crate) fn referenced_input_names<'a>(
    words: impl IntoIterator<Item = &'a RecipeWord>,
    runtime_mounts: &BTreeMap<String, String>,
    environment: &'a BTreeMap<String, RecipeWord>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for word in words.into_iter().chain(environment.values()) {
        for part in &word.parts {
            match part {
                WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => {
                    names.insert(name.clone());
                }
                WordPart::Runtime { mount, .. } => {
                    if let Some(name) = runtime_mounts.get(mount) {
                        names.insert(name.clone());
                    }
                }
                _ => {}
            }
        }
    }
    names
}

/// `collect2` is deliberately not accepted as `ld`: if the original driver
/// chooses collect2, its real source-owned phases require separate expansion.
pub(crate) fn append_gcc_invocation(
    program: &mut SourceRecipe,
    invocation: GccInvocation,
) -> Result<GccExpansion, RunError> {
    append_gcc_invocation_inner(program, invocation, None, BTreeSet::new())
}

/// The original source controller emits the specs request with `-###` already
/// appended and the actual environment. Static arguments/environment must be
/// empty; this function cannot silently alter authenticated request bytes.
/// `request_inputs` is the source author's explicit read set for those opaque
/// bytes; empty static words cannot describe or authorize that request's inputs.
pub(crate) fn append_gcc_request_invocation(
    program: &mut SourceRecipe,
    invocation: GccInvocation,
    request_input: String,
    request_inputs: BTreeSet<String>,
) -> Result<GccExpansion, RunError> {
    append_gcc_invocation_inner(program, invocation, Some(request_input), request_inputs)
}

fn build_specs_query_step(
    specs_id: String,
    invocation: &GccInvocation,
    query_inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    request_input: Option<String>,
) -> RecipeStep {
    let query_guard = invocation.phases.first().and_then(|phase| phase.guard.clone());
    RecipeStep {
        id: specs_id,
        inputs: query_inputs,
        outputs: BTreeMap::from([
            ("stdout".into(), text_output(LOG_BYTES_MAX)),
            ("stderr".into(), text_output(LOG_BYTES_MAX)),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "gcc-specs-driver".into(),
            arguments,
            environment: invocation.environment.clone(),
            runtime_mounts: invocation.runtime_mounts.clone(),
            cwd_input: invocation.cwd_input.clone(),
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: query_guard,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            merge_stderr: false,
            invocation_input: request_input,
        },
    }
}

fn append_gcc_invocation_inner(
    program: &mut SourceRecipe,
    invocation: GccInvocation,
    request_input: Option<String>,
    request_inputs: BTreeSet<String>,
) -> Result<GccExpansion, RunError> {
    validate_specs_request(&invocation, request_input.as_deref())?;
    if request_inputs.iter().any(|name| !invocation.inputs.contains_key(name)) {
        return Err(error("authenticated specs request read set contains an unbound input"));
    }
    require_produced(&invocation.driver)?;
    let specs_id = format!("{}.specs", invocation.id);
    let query_guard = invocation.phases.first().and_then(|phase| phase.guard.clone());
    let mut query_inputs = invocation.inputs.clone();
    if let Some(phase) = invocation.phases.first() {
        inherit_guard_inputs(&mut query_inputs, phase, query_guard.as_ref())?;
    }
    insert_input(&mut query_inputs, "gcc-specs-driver".into(), invocation.driver.clone())?;
    // The authored operands are the source of every name the phase response can
    // address; capture them before the query consumes the argument words.
    let mut authored_inputs =
        referenced_input_names(invocation.arguments.iter(), &invocation.runtime_mounts, &invocation.environment);
    authored_inputs.extend(request_inputs);
    let mut arguments = invocation.arguments.clone();
    if request_input.is_none() {
        arguments.push(literal("-###"));
    }
    // Declare only the inputs this query command can actually read; inputs for
    // later phases are declared by those phases.
    retain_referenced_exec_inputs(&mut query_inputs, ExecInputFilter {
        executable_input: "gcc-specs-driver",
        authored_inputs: &authored_inputs,
        arguments: &arguments,
        environment: &invocation.environment,
        runtime_mounts: &invocation.runtime_mounts,
        cwd_input: invocation.cwd_input.as_ref(),
        invocation_input: request_input.as_ref(),
        guard: query_guard.as_ref(),
    });
    let steps = vec![build_specs_query_step(
        specs_id.clone(),
        &invocation,
        query_inputs,
        arguments,
        request_input.clone(),
    )];
    let mut phase_inputs = invocation.inputs;
    let environment_source = request_input.as_ref().map(|name| phase_inputs[name].clone());
    if let Some(request) = &request_input {
        phase_inputs.remove(request);
    }
    let response = GccResponseInvocation {
        authored_inputs,
        id: invocation.id,
        splitter: invocation.splitter,
        inputs: phase_inputs,
        log: produced(&program.stage_id, &specs_id, "stderr"),
        environment: invocation.environment,
        cwd_input: invocation.cwd_input,
        phases: invocation.phases,
    };
    append_response_steps(program, response, steps, environment_source)
}

fn validate_specs_request(invocation: &GccInvocation, request: Option<&str>) -> Result<(), RunError> {
    if let Some(request) = request {
        if !invocation.arguments.is_empty() || !invocation.environment.is_empty() {
            return Err(error("authenticated specs request cannot coexist with static argv/environment"));
        }
        if invocation.cwd_input.is_some() {
            return Err(error(
                "authenticated specs request must carry its actual typed cwd rather than a static cwd input",
            ));
        }
        require_produced(invocation.inputs.get(request).ok_or_else(|| error("unbound specs invocation input"))?)?;
    }
    Ok(())
}

pub(crate) fn append_gcc_response_phases(
    program: &mut SourceRecipe,
    invocation: GccResponseInvocation,
) -> Result<GccExpansion, RunError> {
    append_response_steps(program, invocation, Vec::new(), None)
}

fn append_response_steps(
    program: &mut SourceRecipe,
    invocation: GccResponseInvocation,
    steps: Vec<RecipeStep>,
    environment_source: Option<ArtifactRef>,
) -> Result<GccExpansion, RunError> {
    let split_guard = invocation.phases.first().and_then(|phase| phase.guard.clone());
    append_response_steps_guarded(program, invocation, steps, split_guard, environment_source)
}

const MAX_PHASES: usize = 64;
const MAX_SPLIT_OUTPUTS: usize = MAX_PHASES * 2 + 2;

struct SplitAccumulator {
    stage_id: String,
    invocation_id: String,
    split_id: String,
    is_typed_invocation: bool,
    split_inputs: BTreeMap<String, ArtifactRef>,
    split_outputs: BTreeMap<String, RecipeOutput>,
    split_runtime_mounts: BTreeMap<String, String>,
    split_arguments: Vec<RecipeWord>,
    steps: Vec<RecipeStep>,
}

struct PhaseShared<'a> {
    inputs: &'a BTreeMap<String, ArtifactRef>,
    environment: &'a BTreeMap<String, RecipeWord>,
    cwd_input: Option<&'a String>,
    authored_inputs: &'a BTreeSet<String>,
}

fn collect_authored_inputs(invocation: &GccResponseInvocation) -> BTreeSet<String> {
    // Phase-authored operands: every phase word, runtime mount source, output
    // seed and path-map source names an input the response may address.
    let mut authored_inputs = invocation.authored_inputs.clone();
    for phase in &invocation.phases {
        authored_inputs.extend(referenced_input_names(
            phase.environment.values(),
            &phase.runtime_mounts,
            &BTreeMap::new(),
        ));
        authored_inputs.extend(phase.runtime_mounts.values().cloned());
        authored_inputs.extend(phase.output_seeds.values().cloned());
        authored_inputs.extend(
            phase
                .path_mappings
                .keys()
                .filter_map(|source| source.strip_prefix("/inputs/"))
                .filter_map(|tail| tail.split('/').next())
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        );
        if let Some(guard) = phase.guard.as_ref() {
            authored_inputs.extend(guard.conditions.iter().map(|c| c.status_input.clone()));
        }
        if let Some(name) = phase.invocation_input.as_ref() {
            authored_inputs.insert(name.clone());
        }
    }
    authored_inputs
}

fn bind_expected_image_operands(
    acc: &mut SplitAccumulator,
    phase: &GccPhase,
    invocation_inputs: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    for part in &phase.expected_image.parts {
        let name = match part {
            WordPart::Runtime { mount, .. } => {
                let name = phase
                    .runtime_mounts
                    .get(mount)
                    .ok_or_else(|| error("expected GCC image runtime is not declared"))?;
                if let Some(previous) = acc.split_runtime_mounts.insert(mount.clone(), name.clone())
                    && previous != *name
                {
                    return Err(error("GCC image runtime alias collision"));
                }
                Some(name)
            }
            WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => {
                Some(name)
            }
            WordPart::Literal { .. } | WordPart::LiteralData { .. } => None,
            WordPart::CwdRelative { path } => {
                if phase.expected_image.parts.len() != 1 {
                    return Err(error("cwd-relative GCC image requires one whole operand"));
                }
                crate::source_built_recipe::relative(path.strip_prefix("./").unwrap_or(path), false)?;
                None
            }
            WordPart::Output { .. } => return Err(error("expected GCC image cannot be a future splitter output")),
            WordPart::DirectorySeparator {} => {
                return Err(error("a GCC phase executable image cannot have a directory suffix"));
            }
            WordPart::Workspace { .. } => {
                return Err(error("expected GCC image cannot depend on a future mutable splitter workspace"));
            }
        };
        if let Some(name) = name {
            let reference = phase
                .inputs
                .get(name)
                .or_else(|| invocation_inputs.get(name))
                .ok_or_else(|| error("unbound expected GCC image operand"))?;
            if let Some(previous) = acc.split_inputs.get(name) {
                if previous != reference {
                    return Err(error("GCC image operand identity collision"));
                }
            } else {
                acc.split_inputs.insert(name.clone(), reference.clone());
            }
        }
    }
    Ok(())
}

fn append_typed_phase_overlay(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    phase: &GccPhase,
    cwd_input: Option<&String>,
    phase_inputs: &mut BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let data_output = format!("data-{ordinal}");
    insert_input(phase_inputs, "gcc-phase-data".into(), produced(&acc.stage_id, &acc.split_id, &data_output))?;
    if acc.split_outputs.len() >= MAX_SPLIT_OUTPUTS {
        return Err(error("splitter output map exceeded phase bound"));
    }
    acc.split_outputs.insert(data_output, text_output(LOG_BYTES_MAX));
    let overlay_id = format!("{}.environment-{ordinal}", acc.invocation_id);
    let overlay_input = format!("gcc-phase-environment-{ordinal}");
    let cwd = phase.cwd_output.as_ref().map(|name| output(name)).or_else(|| cwd_input.map(|name| input(name)));
    let overlay = crate::source_built_recipe::RecipeInvocation {
        arguments: Vec::new(),
        environment: phase.environment.clone(),
        cwd,
        argv0: None,
        executable_path: None,
        workspace_mounts: BTreeMap::new(),
        readonly_input_roots: Vec::new(),
        process_attributes: None,
        descriptors: None,
    };
    acc.steps.push(RecipeStep {
        id: overlay_id.clone(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("environment".into(), text_output(64 * 1024 * 1024))]),
        operation: RecipeOperation::WriteText {
            output: "environment".into(),
            text: serde_json::to_string(&overlay)
                .map_err(|e| error(format!("original phase environment encoding: {e}")))?,
        },
    });
    insert_input(&mut acc.split_inputs, overlay_input, produced(&acc.stage_id, &overlay_id, "environment"))
}

fn append_phase_path_map(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    phase: &GccPhase,
    phase_inputs: &BTreeMap<String, ArtifactRef>,
) -> Result<String, RunError> {
    let map_id = format!("{}.paths-{ordinal}", acc.invocation_id);
    let map_input = format!("gcc-phase-map-{ordinal}");
    let mut map_text = String::new();
    for (source, destination) in &phase.path_mappings {
        let source_relative = source
            .strip_prefix('/')
            .ok_or_else(|| error("mapping source must be an exact absolute virtual path"))?;
        crate::source_built_recipe::relative(source_relative, false)?;
        validate_mapping_destination(destination, phase_inputs, &phase.outputs, &phase.runtime_mounts)?;
        map_text.push_str(source);
        map_text.push('\t');
        map_text.push_str(destination);
        if let Some(root) = phase.runtime_mounts.keys().find(|root| {
            destination == root.as_str()
                || destination.strip_prefix(root.as_str()).is_some_and(|suffix| suffix.starts_with('/'))
        }) {
            map_text.push('\t');
            map_text.push_str(root);
        }
        map_text.push('\n');
    }
    let map_len = u64::try_from(map_text.len()).map_err(|_| error("phase path map length overflow"))?;
    if map_len == 0 || map_len > RESPONSE_BYTES_MAX {
        return Err(error("empty or oversized phase path map"));
    }
    acc.steps.push(RecipeStep {
        id: map_id.clone(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("map".into(), text_output(RESPONSE_BYTES_MAX))]),
        operation: RecipeOperation::WriteText {
            output: "map".into(),
            text: map_text,
        },
    });
    insert_input(&mut acc.split_inputs, map_input.clone(), produced(&acc.stage_id, &map_id, "map"))?;
    Ok(map_input)
}

fn static_image_metadata(word: &RecipeWord) -> Option<String> {
    let mut image = String::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { text } => image.push_str(text),
            WordPart::CwdRelative { path } => image.push_str(path),
            _ => return None,
        }
    }
    Some(image)
}

fn append_phase_image_argument(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    expected_image: RecipeWord,
) -> Result<(), RunError> {
    // The splitter compares image spelling without resolving it. Preserve
    // cwd-relative spelling as metadata, not as a path in the splitter's cwd;
    // the phase still executes its exact Produced image in its original cwd.
    if let Some(image) = static_image_metadata(&expected_image) {
        if image.is_empty() || image.len() > 65_536 || image.contains(['\0', '\n', '\r']) {
            return Err(error("invalid exact GCC image metadata"));
        }
        let image_id = format!("{}.image-{ordinal}", acc.invocation_id);
        let image_input = format!("gcc-phase-image-{ordinal}");
        acc.steps.push(RecipeStep {
            id: image_id.clone(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("image".into(), text_output(65_536))]),
            operation: RecipeOperation::WriteText {
                output: "image".into(),
                text: image,
            },
        });
        insert_input(&mut acc.split_inputs, image_input.clone(), produced(&acc.stage_id, &image_id, "image"))?;
        acc.split_arguments.push(RecipeWord {
            parts: vec![WordPart::TextInput { name: image_input }],
        });
    } else {
        acc.split_arguments.push(expected_image);
    }
    Ok(())
}

struct PhaseRetention<'a> {
    shared: &'a PhaseShared<'a>,
    mapped_inputs: Vec<String>,
    declared_phase_inputs: BTreeSet<String>,
    environment_inputs: BTreeSet<String>,
    phase_environment: &'a BTreeMap<String, RecipeWord>,
    runtime_mounts: &'a BTreeMap<String, String>,
    output_seeds: &'a BTreeMap<String, String>,
    guard: Option<&'a RecipeGuard>,
    is_typed_invocation: bool,
}

fn retain_phase_inputs(phase_inputs: &mut BTreeMap<String, ArtifactRef>, retention: PhaseRetention<'_>) {
    // A phase response can only address the operands its authenticated path
    // map and its own words name; every other label would be an unused
    // original-command dependency.
    let mut phase_used = BTreeSet::new();
    phase_used.extend(retention.mapped_inputs);
    phase_used.extend(retention.shared.authored_inputs.iter().cloned());
    // Inputs a phase declares itself are its own operands, including the
    // produced edges that connect it to an earlier phase.
    phase_used.extend(retention.declared_phase_inputs);
    phase_used.extend(retention.environment_inputs);
    phase_used.extend(referenced_input_names(
        retention.phase_environment.values(),
        retention.runtime_mounts,
        &BTreeMap::new(),
    ));
    phase_used.extend(retention.runtime_mounts.values().cloned());
    phase_used.extend(retention.output_seeds.values().cloned());
    if let Some(name) = retention.shared.cwd_input {
        phase_used.insert(name.clone());
    }
    if let Some(guard) = retention.guard {
        phase_used.extend(guard.conditions.iter().map(|c| c.status_input.clone()));
    }
    phase_used.insert("gcc-phase-tool".into());
    phase_used.insert("gcc-phase-response".into());
    if retention.is_typed_invocation {
        phase_used.insert("gcc-phase-data".into());
    }
    phase_inputs.retain(|name, _| phase_used.contains(name));
}

struct PreparedPhase {
    phase_id: String,
    phase_inputs: BTreeMap<String, ArtifactRef>,
    phase_environment: BTreeMap<String, RecipeWord>,
    declared_phase_inputs: BTreeSet<String>,
    environment_inputs: BTreeSet<String>,
    mapped_inputs: Vec<String>,
}

fn register_phase_split_outputs(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    phase: &mut GccPhase,
    phase_inputs: &BTreeMap<String, ArtifactRef>,
    response_output: String,
) -> Result<(), RunError> {
    let map_input = append_phase_path_map(acc, ordinal, phase, phase_inputs)?;
    let expected_image = std::mem::replace(&mut phase.expected_image, RecipeWord { parts: Vec::new() });
    append_phase_image_argument(acc, ordinal, expected_image)?;
    acc.split_arguments.push(input(&map_input));
    acc.split_arguments.push(output(&response_output));
    if acc.split_outputs.len() >= MAX_SPLIT_OUTPUTS {
        return Err(error("splitter output map exceeded phase bound"));
    }
    acc.split_outputs.insert(
        response_output,
        text_output(if acc.is_typed_invocation {
            64 * 1024 * 1024
        } else {
            RESPONSE_BYTES_MAX
        }),
    );
    if acc.is_typed_invocation {
        acc.split_arguments.push(output(&format!("data-{ordinal}")));
        acc.split_arguments.push(input(&format!("gcc-phase-environment-{ordinal}")));
    }
    Ok(())
}

fn prepare_phase_for_split(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    phase: &mut GccPhase,
    shared: &PhaseShared<'_>,
) -> Result<PreparedPhase, RunError> {
    if acc.is_typed_invocation {
        for root in phase.runtime_mounts.keys() {
            phase.path_mappings.entry(root.clone()).or_insert_with(|| root.clone());
        }
    }
    if phase.cwd_output.is_some() && shared.cwd_input.is_some() {
        return Err(error("phase writable cwd conflicts with original input cwd"));
    }
    require_produced(&phase.executable)?;
    bind_expected_image_operands(acc, phase, shared.inputs)?;
    let phase_id = format!("{}.phase-{ordinal}", acc.invocation_id);
    let response_output = format!("response-{ordinal}");
    let mut phase_inputs = shared.inputs.clone();
    let declared_phase_inputs = phase.inputs.keys().cloned().collect::<BTreeSet<_>>();
    for (name, reference) in std::mem::take(&mut phase.inputs) {
        insert_input(&mut phase_inputs, name, reference)?;
    }
    insert_input(&mut phase_inputs, "gcc-phase-tool".into(), phase.executable.clone())?;
    insert_input(
        &mut phase_inputs,
        "gcc-phase-response".into(),
        produced(&acc.stage_id, &acc.split_id, &response_output),
    )?;
    if acc.is_typed_invocation && phase.invocation_input.is_some() {
        return Err(error("source specs phases already derive their exact invocation from the source request"));
    }
    if acc.is_typed_invocation {
        append_typed_phase_overlay(acc, ordinal, phase, shared.cwd_input, &mut phase_inputs)?;
    }
    let mut phase_environment = shared.environment.clone();
    for (name, word) in std::mem::take(&mut phase.environment) {
        if phase_environment.insert(name.clone(), word).is_some() {
            return Err(error(format!("phase environment shadows original driver policy {name}")));
        }
    }
    // Typed phases publish this environment through the splitter overlay, so
    // the phase leaf must still bind every input those words name.
    let environment_inputs =
        referenced_input_names(phase_environment.values(), &phase.runtime_mounts, &BTreeMap::new());
    let mapped_inputs = phase
        .path_mappings
        .keys()
        .filter_map(|source| source.strip_prefix("/inputs/"))
        .filter_map(|tail| tail.split('/').next())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    register_phase_split_outputs(acc, ordinal, phase, &phase_inputs, response_output)?;
    Ok(PreparedPhase {
        phase_id,
        phase_inputs,
        phase_environment,
        declared_phase_inputs,
        environment_inputs,
        mapped_inputs,
    })
}

fn resolve_phase_arguments(
    is_typed_invocation: bool,
    phase_invocation_input: Option<String>,
    phase_environment: &mut BTreeMap<String, RecipeWord>,
) -> Result<(Option<String>, Vec<RecipeWord>), RunError> {
    let invocation_input = if is_typed_invocation {
        Some("gcc-phase-response".into())
    } else {
        phase_invocation_input
    };
    let arguments = if invocation_input.is_some() {
        if is_typed_invocation {
            phase_environment.clear();
        } else if !phase_environment.is_empty() {
            return Err(error("authenticated phase request cannot coexist with static environment"));
        }
        Vec::new()
    } else {
        vec![RecipeWord {
            parts: vec![WordPart::Literal { text: "@".into() }, WordPart::Input {
                name: "gcc-phase-response".into(),
                path: String::new(),
            }],
        }]
    };
    Ok((invocation_input, arguments))
}

fn build_phase_step(
    acc: &mut SplitAccumulator,
    ordinal: usize,
    mut phase: GccPhase,
    shared: &PhaseShared<'_>,
) -> Result<(RecipeStep, BTreeMap<String, ArtifactRef>), RunError> {
    let mut prepared = prepare_phase_for_split(acc, ordinal, &mut phase, shared)?;
    // These identities are available to guarded consumers only when the
    // common validator proves ordered producer-success domination. Keeping
    // them here does not assert that the original phase actually executed.
    let exported = phase
        .outputs
        .keys()
        .map(|name| (name.clone(), produced(&acc.stage_id, &prepared.phase_id, name)))
        .collect();
    let (invocation_input, arguments) =
        resolve_phase_arguments(acc.is_typed_invocation, phase.invocation_input, &mut prepared.phase_environment)?;
    let mut phase_outputs_map = phase.outputs;
    phase_outputs_map.entry("stdout".into()).or_insert_with(|| text_output(LOG_BYTES_MAX));
    phase_outputs_map.entry("stderr".into()).or_insert_with(|| text_output(LOG_BYTES_MAX));
    retain_phase_inputs(&mut prepared.phase_inputs, PhaseRetention {
        shared,
        mapped_inputs: prepared.mapped_inputs,
        declared_phase_inputs: prepared.declared_phase_inputs,
        environment_inputs: prepared.environment_inputs,
        phase_environment: &prepared.phase_environment,
        runtime_mounts: &phase.runtime_mounts,
        output_seeds: &phase.output_seeds,
        guard: phase.guard.as_ref(),
        is_typed_invocation: acc.is_typed_invocation,
    });
    let step = RecipeStep {
        id: prepared.phase_id,
        inputs: prepared.phase_inputs,
        outputs: phase_outputs_map,
        operation: RecipeOperation::Exec {
            executable_input: "gcc-phase-tool".into(),
            arguments,
            environment: prepared.phase_environment,
            runtime_mounts: phase.runtime_mounts,
            cwd_input: if acc.is_typed_invocation {
                None
            } else {
                shared.cwd_input.cloned()
            },
            cwd_output: if acc.is_typed_invocation {
                None
            } else {
                phase.cwd_output
            },
            output_seeds: phase.output_seeds,
            command_state: None,
            guard: phase.guard,
            stdin_input: None,
            exit_policy: phase.exit_policy,
            merge_stderr: phase.merge_stderr,
            invocation_input,
        },
    };
    Ok((step, exported))
}

fn finalize_split_steps(
    program: &mut SourceRecipe,
    mut acc: SplitAccumulator,
    split_guard: Option<RecipeGuard>,
    phase_steps: Vec<RecipeStep>,
) -> Result<(), RunError> {
    acc.split_outputs.insert("stdout".into(), text_output(LOG_BYTES_MAX));
    acc.split_outputs.insert("stderr".into(), text_output(LOG_BYTES_MAX));
    // The splitter only reads the captured log, the optional source request,
    // the per-phase maps/images/environments and its own mounts. Phase operands
    // stay declared on the phase leaves that execute them.
    retain_referenced_exec_inputs(&mut acc.split_inputs, ExecInputFilter {
        executable_input: "gcc-phase-splitter",
        authored_inputs: &BTreeSet::new(),
        arguments: &acc.split_arguments,
        environment: &BTreeMap::new(),
        runtime_mounts: &acc.split_runtime_mounts,
        cwd_input: None,
        invocation_input: None,
        guard: split_guard.as_ref(),
    });
    acc.steps.push(RecipeStep {
        id: acc.split_id,
        inputs: acc.split_inputs,
        outputs: acc.split_outputs,
        operation: RecipeOperation::Exec {
            executable_input: "gcc-phase-splitter".into(),
            arguments: acc.split_arguments,
            environment: BTreeMap::new(),
            runtime_mounts: acc.split_runtime_mounts,
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: split_guard,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            merge_stderr: false,
            invocation_input: None,
        },
    });
    acc.steps.extend(phase_steps);
    let step_ids = acc.steps.iter().map(|step| step.id.clone()).collect::<BTreeSet<_>>();
    if step_ids.len() != acc.steps.len() || program.steps.iter().any(|step| step_ids.contains(&step.id)) {
        return Err(error("GCC invocation collides with an existing step identity"));
    }
    program.steps.extend(acc.steps);
    Ok(())
}

fn append_response_steps_guarded(
    program: &mut SourceRecipe,
    invocation: GccResponseInvocation,
    mut steps: Vec<RecipeStep>,
    split_guard: Option<RecipeGuard>,
    environment_source: Option<ArtifactRef>,
) -> Result<GccExpansion, RunError> {
    let authored_inputs = collect_authored_inputs(&invocation);
    require_produced(&invocation.splitter)?;
    require_produced(&invocation.log)?;
    if invocation.phases.is_empty() || invocation.phases.len() > MAX_PHASES {
        return Err(error("GCC phase count must be 1..=64"));
    }
    steps.reserve(1 + 2 * invocation.phases.len());
    let split_id = format!("{}.split", invocation.id);
    let mut split_inputs = invocation.inputs.clone();
    inherit_guard_inputs(&mut split_inputs, &invocation.phases[0], split_guard.as_ref())?;
    insert_input(&mut split_inputs, "gcc-phase-splitter".into(), invocation.splitter)?;
    insert_input(&mut split_inputs, "gcc-phase-log".into(), invocation.log)?;
    let mut split_arguments = vec![input("gcc-phase-log")];
    if let Some(source) = &environment_source {
        insert_input(&mut split_inputs, "gcc-source-invocation".into(), source.clone())?;
        split_arguments.push(literal("--invocations"));
        split_arguments.push(input("gcc-source-invocation"));
    }
    let mut acc = SplitAccumulator {
        stage_id: program.stage_id.clone(),
        invocation_id: invocation.id,
        split_id,
        is_typed_invocation: environment_source.is_some(),
        split_inputs,
        split_outputs: BTreeMap::new(),
        split_runtime_mounts: BTreeMap::new(),
        split_arguments,
        steps,
    };
    let shared = PhaseShared {
        inputs: &invocation.inputs,
        environment: &invocation.environment,
        cwd_input: invocation.cwd_input.as_ref(),
        authored_inputs: &authored_inputs,
    };
    let mut phase_steps = Vec::with_capacity(invocation.phases.len());
    let mut phase_outputs = Vec::with_capacity(invocation.phases.len());
    for (ordinal, phase) in invocation.phases.into_iter().enumerate() {
        let (step, outputs) = build_phase_step(&mut acc, ordinal, phase, &shared)?;
        phase_steps.push(step);
        phase_outputs.push(outputs);
    }
    finalize_split_steps(program, acc, split_guard, phase_steps)?;
    Ok(GccExpansion { phase_outputs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_built_recipe::ArtifactBinding;
    use crate::source_built_recipe::RecipeInvocation;
    use crate::source_built_recipe::RecipePreparation;

    fn reference(id: &str) -> ArtifactRef {
        ArtifactRef::Produced {
            action_id: "full-source-native-provider/producer".into(),
            output_id: id.into(),
        }
    }

    fn request_program() -> SourceRecipe {
        SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: "full-source-native-provider".into(),
            preparation: RecipePreparation {
                tool: "source-owned GCC request fixture".into(),
                provenance: "canonical request input admission".into(),
            },
            steps: Vec::new(),
            timeout_groups: Vec::new(),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
        }
    }

    fn request_phase() -> GccPhase {
        GccPhase {
            executable: reference("cc1"),
            expected_image: RecipeWord {
                parts: vec![WordPart::Runtime {
                    mount: "/compiler".into(),
                    path: "bin/cc1".into(),
                }],
            },
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("result".into(), text_output(LOG_BYTES_MAX))]),
            path_mappings: BTreeMap::from([
                ("/inputs/unit.c".into(), "/inputs/unit.c".into()),
                ("/inputs/target".into(), "/outputs/result".into()),
            ]),
            runtime_mounts: BTreeMap::from([("/compiler".into(), "bundle".into())]),
            environment: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            guard: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            merge_stderr: false,
            invocation_input: None,
        }
    }

    fn request_fixture() -> (GccInvocation, BTreeMap<ArtifactRef, ArtifactBinding>, RecipeInvocation) {
        let inputs = ["bundle", "unit.c", "target", "request", "phase-only"]
            .into_iter()
            .map(|name| (name.to_string(), reference(name)))
            .collect::<BTreeMap<_, _>>();
        let bindings = inputs
            .iter()
            .map(|(name, reference)| {
                (reference.clone(), ArtifactBinding {
                    reference: reference.clone(),
                    path: std::path::PathBuf::from(name),
                    kind: if name == "bundle" {
                        ArtifactKind::Tree
                    } else {
                        ArtifactKind::Text
                    },
                    bytes_max: LOG_BYTES_MAX,
                })
            })
            .collect();
        let invocation = GccInvocation {
            id: "compile".into(),
            driver: reference("driver"),
            splitter: reference("splitter"),
            inputs,
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::from([("/compiler".into(), "bundle".into())]),
            cwd_input: None,
            phases: vec![request_phase()],
        };
        let request = RecipeInvocation {
            arguments: vec![input("unit.c"), literal("-o"), input("target"), literal("-###")],
            environment: BTreeMap::new(),
            cwd: None,
            argv0: None,
            executable_path: None,
            workspace_mounts: BTreeMap::new(),
            readonly_input_roots: Vec::new(),
            process_attributes: None,
            descriptors: None,
        };
        (invocation, bindings, request)
    }

    #[test]
    fn authenticated_specs_request_retains_operands_and_rejects_missing_or_unused_authority() {
        let mut program = request_program();
        let (invocation, bindings, request) = request_fixture();
        let request_inputs =
            referenced_input_names(request.arguments.iter(), &invocation.runtime_mounts, &request.environment);
        append_gcc_request_invocation(&mut program, invocation, "request".into(), request_inputs).unwrap();
        let query = &program.steps[0];
        let bytes = serde_json::to_vec(&request).unwrap();
        assert_eq!(crate::source_built_recipe::decode_invocation(query, &bytes, &bindings).unwrap(), request);
        for name in ["unit.c", "target"] {
            let mut missing = query.clone();
            missing.inputs.remove(name);
            assert!(crate::source_built_recipe::decode_invocation(&missing, &bytes, &bindings).is_err());
        }
        let mut unused = query.clone();
        unused.inputs.insert("phase-only".into(), reference("phase-only"));
        assert!(crate::source_built_recipe::decode_invocation(&unused, &bytes, &bindings).is_err());
    }
}
