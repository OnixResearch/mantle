//! Bounded source-controller request slots. A controller computes data; every
//! selected original command remains a separately guarded, observed action.
use std::collections::BTreeMap;

use super::error;
use super::input;
use super::literal;
use super::output;
use crate::errors::RunError;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeGuard;
use crate::source_built_recipe::RecipeGuardCondition;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum ControllerExecutable {
    Fixed(ArtifactRef),
    Adapted {
        executable: ArtifactRef,
        original_image: ArtifactRef,
    },
    /// Finite individually Produced images, selected by exact original request
    /// name and bytes. This is not a runtime-directory executable grant.
    Inventory(Vec<(String, ArtifactRef)>),
    /// Only the isolated products of these earlier actual compiler/link slots
    /// may supply a generated executable. Source/workspace ELF is not authority.
    RequestOutput {
        producer_slots: Vec<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControllerSlot {
    pub id: String,
    pub executable: ControllerExecutable,
    pub inputs: BTreeMap<String, ArtifactRef>,
    pub runtime_mounts: BTreeMap<String, String>,
    pub exit_policy: RecipeExitPolicy,
    pub merge_stderr: bool,
    /// The source compiler/link entry publishes a dedicated, initially empty
    /// product tree, populated only by its actual original output callbacks.
    pub generated_outputs: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ControllerSpec {
    pub id: String,
    pub controller: ArtifactRef,
    pub inputs: BTreeMap<String, ArtifactRef>,
    /// Exact original source/dependency roots needed by the evaluator itself.
    /// Values name this controller's source inputs, never executable grants.
    pub controller_runtime_mounts: BTreeMap<String, String>,
    /// Initial source-controller CLI; its checkpoint output is named checkpoint.
    pub start_arguments: Vec<RecipeWord>,
    pub environment: BTreeMap<String, RecipeWord>,
    /// Indices in start_arguments of previous checkpoint, acknowledged result,
    /// and new checkpoint. These are source-controller CLI positions, not argv
    /// inferred from a tool's command line.
    pub restart_indices: [usize; 3],
    pub slots: Vec<ControllerSlot>,
    pub commands_max: usize,
    pub exit_policy: RecipeExitPolicy,
    pub file_bytes_max: u64,
    pub tree_bytes_max: u64,
}
pub(crate) struct ControllerResult {
    pub checkpoint: ArtifactRef,
    pub workspace: ArtifactRef,
    pub generated: ArtifactRef,
}
fn spec(kind: ArtifactKind, bytes_max: u64) -> RecipeOutput {
    RecipeOutput { kind, bytes_max }
}
fn push(recipe: &mut SourceRecipe, step: RecipeStep) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    if recipe.steps.len() >= crate::source_built_recipe::STEP_COUNT_MAX {
        return Err(error("source controller template count exceeds recipe declaration bound"));
    }
    let refs = step
        .outputs
        .keys()
        .map(|id| {
            (id.clone(), ArtifactRef::Produced {
                action_id: format!("{}/{}", recipe.stage_id, step.id),
                output_id: id.clone(),
            })
        })
        .collect();
    recipe.steps.push(step);
    Ok(refs)
}
fn streams(outputs: &mut BTreeMap<String, RecipeOutput>, limit: u64) {
    outputs.insert("stdout".into(), spec(ArtifactKind::Object, limit));
    outputs.insert("stderr".into(), spec(ArtifactKind::Text, limit));
    outputs.insert("exit-status".into(), spec(ArtifactKind::Text, 4));
}
struct ControllerRuntime {
    inputs: BTreeMap<String, ArtifactRef>,
    mounts: BTreeMap<String, String>,
}
impl ControllerRuntime {
    fn new(
        source_inputs: &BTreeMap<String, ArtifactRef>,
        source_mounts: &BTreeMap<String, String>,
        slots: &[ControllerSlot],
    ) -> Result<Self, RunError> {
        let mut runtime = Self {
            inputs: BTreeMap::new(),
            mounts: BTreeMap::new(),
        };
        for inputs in std::iter::once(source_inputs).chain(slots.iter().map(|slot| &slot.inputs)) {
            for (name, reference) in inputs {
                if let Some(old) = runtime.inputs.get(name) {
                    if old != reference {
                        return Err(error(format!("controller input root {name} has conflicting original producers")));
                    }
                } else {
                    runtime.inputs.insert(name.clone(), reference.clone());
                }
            }
        }
        for (inputs, mounts) in std::iter::once((source_inputs, source_mounts))
            .chain(slots.iter().map(|slot| (&slot.inputs, &slot.runtime_mounts)))
        {
            for (mount, input_name) in mounts {
                let reference = inputs
                    .get(input_name)
                    .ok_or_else(|| error(format!("controller runtime mount {mount} lacks input {input_name}")))?;
                if let Some(name) = runtime.mounts.get(mount) {
                    if runtime.inputs.get(name) != Some(reference) {
                        return Err(error(format!(
                            "controller runtime root {mount} has conflicting original producers"
                        )));
                    }
                    continue;
                }
                let name = format!("controller-runtime-{}", runtime.inputs.len());
                runtime.inputs.insert(name.clone(), reference.clone());
                runtime.mounts.insert(mount.clone(), name);
            }
        }
        Ok(runtime)
    }
    fn bind(&self, inputs: &mut BTreeMap<String, ArtifactRef>) -> Result<(), RunError> {
        for (name, reference) in &self.inputs {
            if let Some(old) = inputs.get(name) {
                if old != reference {
                    return Err(error(format!("conflicting controller input root {name}")));
                }
            } else {
                inputs.insert(name.clone(), reference.clone());
            }
        }
        Ok(())
    }
}
struct ControllerCommand {
    id: String,
    executable: ArtifactRef,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    environment: BTreeMap<String, RecipeWord>,
    outputs: BTreeMap<String, RecipeOutput>,
    policy: RecipeExitPolicy,
    limit: u64,
}
fn command(
    recipe: &mut SourceRecipe,
    runtime: &ControllerRuntime,
    mut request: ControllerCommand,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    runtime.bind(&mut request.inputs)?;
    request.inputs.insert("executable".into(), request.executable);
    streams(&mut request.outputs, request.limit);
    push(recipe, RecipeStep {
        id: request.id,
        inputs: request.inputs,
        outputs: request.outputs,
        operation: RecipeOperation::Exec {
            command_state: None,
            executable_input: "executable".into(),
            arguments: request.arguments,
            environment: request.environment,
            runtime_mounts: runtime.mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            merge_stderr: false,
            invocation_input: None,
            exit_policy: request.policy,
            guard: None,
            output_seeds: BTreeMap::new(),
        },
    })
}
/// Construct only one immutable turn. The generic source runtime instantiates
/// exact admitted positions lazily and stops at the first genuine done result.
pub(crate) fn template_recipe(
    stage: &str,
    specification: &ControllerSpec,
    template_id: Option<&str>,
) -> Result<SourceRecipe, RunError> {
    let mut recipe = SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: stage.into(),
        preparation: crate::source_built_recipe::RecipePreparation {
            tool: "source-controller".into(),
            provenance: "immutable source controller templates".into(),
        },
        steps: Vec::new(),
        timeout_groups: Vec::new(),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
    };
    let mut specification = specification.clone();
    if let Some(id) = template_id {
        specification.id = id.into();
    }
    build_templates(&mut recipe, specification)?;
    Ok(recipe)
}
struct TurnContext<'a> {
    runtime: &'a ControllerRuntime,
    spec: &'a ControllerSpec,
    checkpoint: &'a ArtifactRef,
}
struct CopyExecutableStep<'a> {
    base: &'a str,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    guard: Vec<RecipeGuardCondition>,
}
struct SlotExecutableRequest<'a> {
    base: &'a str,
    slot: &'a ControllerSlot,
    prepare_status: &'a ArtifactRef,
    inputs: &'a mut BTreeMap<String, ArtifactRef>,
    guard: &'a mut Vec<RecipeGuardCondition>,
}
struct SlotCommandStep<'a> {
    phase: String,
    slot: &'a ControllerSlot,
    inputs: BTreeMap<String, ArtifactRef>,
    guard: Vec<RecipeGuardCondition>,
}
fn validate_controller_slots(slots: &[ControllerSlot]) -> Result<(), RunError> {
    let by_id = slots.iter().map(|slot| (slot.id.as_str(), slot)).collect::<BTreeMap<_, _>>();
    if by_id.len() != slots.len() {
        return Err(error("duplicate original controller command slot"));
    }
    for slot in slots {
        if let ControllerExecutable::RequestOutput { producer_slots } = &slot.executable
            && (producer_slots.is_empty()
                || producer_slots
                    .iter()
                    .any(|key| !by_id.get(key.as_str()).is_some_and(|candidate| candidate.generated_outputs)))
        {
            return Err(error("generated command lacks exact original compiler/link producer slots"));
        }
        for reserved in [
            "executable",
            "invocation",
            "workspace-seed",
            "descriptor-files-seed",
            "stdin",
            "times",
            "data",
            "prepare-status",
            "copy-status",
        ] {
            if slot.inputs.contains_key(reserved) {
                return Err(error(format!("reserved controller input {reserved}")));
            }
        }
    }
    Ok(())
}
fn validate_controller_spec(s: &ControllerSpec) -> Result<(), RunError> {
    if s.commands_max == 0 || s.file_bytes_max < 4 || s.tree_bytes_max == 0 || s.slots.is_empty() {
        return Err(error("invalid original controller resource bound or empty command catalog"));
    }
    let templates_count = s
        .slots
        .iter()
        .try_fold(3usize, |count, slot| {
            count.checked_add(
                if matches!(
                    slot.executable,
                    ControllerExecutable::Inventory(_) | ControllerExecutable::RequestOutput { .. }
                ) {
                    4
                } else {
                    3
                },
            )
        })
        .ok_or_else(|| error("controller template count overflow"))?;
    if templates_count > crate::source_built_recipe::STEP_COUNT_MAX {
        return Err(error("source controller template count exceeds recipe declaration bound"));
    }
    validate_controller_slots(&s.slots)?;
    if s.restart_indices.iter().any(|index| *index >= s.start_arguments.len())
        || s.restart_indices[0] == s.restart_indices[1]
        || s.restart_indices[0] == s.restart_indices[2]
        || s.restart_indices[1] == s.restart_indices[2]
    {
        return Err(error("invalid source controller restart positions"));
    }
    Ok(())
}
fn start_controller(
    recipe: &mut SourceRecipe,
    runtime: &ControllerRuntime,
    s: &ControllerSpec,
) -> Result<ArtifactRef, RunError> {
    let mut start_arguments = Vec::with_capacity(3 + s.start_arguments.len());
    start_arguments.extend([
        literal("--mantle-controller-start"),
        output("checkpoint", ""),
        literal("--"),
    ]);
    start_arguments.extend(s.start_arguments.clone());
    let started = command(recipe, runtime, ControllerCommand {
        id: format!("{}-start", s.id),
        executable: s.controller.clone(),
        inputs: s.inputs.clone(),
        arguments: start_arguments,
        environment: s.environment.clone(),
        outputs: BTreeMap::from([("checkpoint".into(), spec(ArtifactKind::Tree, s.tree_bytes_max))]),
        policy: RecipeExitPolicy::OneOf { codes: vec![0, 1] },
        limit: s.file_bytes_max,
    })?;
    Ok(started["checkpoint"].clone())
}
fn append_selector_args(
    inputs: &mut BTreeMap<String, ArtifactRef>,
    arguments: &mut Vec<RecipeWord>,
    slot: &ControllerSlot,
) -> Result<(), RunError> {
    const MAX_INVENTORY_IMAGES: usize = 4096;
    match &slot.executable {
        ControllerExecutable::Fixed(image)
        | ControllerExecutable::Adapted {
            original_image: image, ..
        } => {
            let name = "selector-image";
            inputs.insert(name.into(), image.clone());
            arguments.extend([literal("fixed-image"), literal(&slot.id), input(name, "")]);
        }
        ControllerExecutable::Inventory(images) => {
            if images.is_empty() {
                return Err(error("empty source command image inventory"));
            }
            arguments.reserve(2 + images.len() * 2);
            arguments.extend([literal("inventory"), literal(&images.len().to_string())]);
            for (index, (key, image)) in images.iter().enumerate() {
                if inputs.len() >= MAX_INVENTORY_IMAGES {
                    return Err(error("controller inventory image count exceeds bound"));
                }
                let name = format!("selector-image-{index}");
                inputs.insert(name.clone(), image.clone());
                arguments.extend([literal(key), input(&name, "")]);
            }
        }
        ControllerExecutable::RequestOutput { producer_slots } => {
            arguments.extend([literal("generated"), literal(&producer_slots.len().to_string())]);
            arguments.extend(producer_slots.iter().map(|key| literal(key)));
        }
    }
    Ok(())
}
fn prepare_slot_inputs_and_args(
    ctx: &TurnContext<'_>,
    slot: &ControllerSlot,
) -> Result<(BTreeMap<String, ArtifactRef>, Vec<RecipeWord>), RunError> {
    const MAX_SLOT_INPUTS: usize = 4096;
    let mut inputs = ctx.spec.inputs.clone();
    for (name, reference) in &slot.inputs {
        if inputs.len() >= MAX_SLOT_INPUTS {
            return Err(error("controller slot input count exceeds bound"));
        }
        if inputs.insert(name.clone(), reference.clone()).is_some() {
            return Err(error(format!("controller source/command input name collision {name}")));
        }
    }
    inputs.insert("checkpoint".into(), ctx.checkpoint.clone());
    let mut arguments =
        Vec::with_capacity(16 + ctx.spec.inputs.len() * 2 + slot.inputs.len() * 2 + slot.runtime_mounts.len());
    arguments.extend([
        literal("--mantle-controller-prepare"),
        input("checkpoint", ""),
        literal(&slot.id),
        output("invocation", ""),
        output("workspace", ""),
        output("stdin", ""),
        output("times", ""),
        output("data", ""),
        output("descriptor-files", ""),
    ]);
    for name in ctx.spec.inputs.keys() {
        arguments.extend([literal(name), input(name, "")]);
    }
    arguments.push(literal("--command-inputs"));
    for name in slot.inputs.keys() {
        arguments.extend([literal(name), input(name, "")]);
    }
    let runtime_inputs = slot.runtime_mounts.values().collect::<std::collections::BTreeSet<_>>();
    arguments.extend([literal("--runtime-inputs"), literal(&runtime_inputs.len().to_string())]);
    arguments.extend(runtime_inputs.into_iter().map(|name| literal(name)));
    arguments.push(literal("--"));
    append_selector_args(&mut inputs, &mut arguments, slot)?;
    Ok((inputs, arguments))
}
fn prepare_slot(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    base: &str,
    slot: &ControllerSlot,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let (inputs, arguments) = prepare_slot_inputs_and_args(ctx, slot)?;
    let s = ctx.spec;
    command(recipe, ctx.runtime, ControllerCommand {
        id: format!("{base}-prepare"),
        executable: s.controller.clone(),
        inputs,
        arguments,
        environment: s.environment.clone(),
        outputs: BTreeMap::from([
            ("invocation".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
            ("workspace".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
            ("stdin".into(), spec(ArtifactKind::Object, s.file_bytes_max)),
            ("times".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
            ("data".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
            ("descriptor-files".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
        ]),
        policy: RecipeExitPolicy::OneOf { codes: vec![0, 1] },
        limit: s.file_bytes_max,
    })
}
fn push_copy_executable_step(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    mut step: CopyExecutableStep<'_>,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    ctx.runtime.bind(&mut step.inputs)?;
    let mut outputs = BTreeMap::from([("program".into(), spec(ArtifactKind::Executable, ctx.spec.file_bytes_max))]);
    streams(&mut outputs, ctx.spec.file_bytes_max);
    push(recipe, RecipeStep {
        id: format!("{}-executable", step.base),
        inputs: step.inputs,
        outputs,
        operation: RecipeOperation::Exec {
            command_state: None,
            executable_input: "executable".into(),
            arguments: step.arguments,
            environment: BTreeMap::new(),
            runtime_mounts: ctx.runtime.mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            merge_stderr: false,
            invocation_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            guard: Some(RecipeGuard { conditions: step.guard }),
            output_seeds: BTreeMap::new(),
        },
    })
}
fn record_copy_executable(req: &mut SlotExecutableRequest<'_>, copied: &BTreeMap<String, ArtifactRef>) -> ArtifactRef {
    req.inputs.insert("copy-status".into(), copied["exit-status"].clone());
    req.guard.push(RecipeGuardCondition {
        status_input: "copy-status".into(),
        accepted_codes: vec![0],
    });
    copied["program"].clone()
}
fn copy_inventory_executable(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    req: &mut SlotExecutableRequest<'_>,
    images: &[(String, ArtifactRef)],
) -> Result<ArtifactRef, RunError> {
    const MAX_INVENTORY_IMAGES: usize = 4096;
    let mut copy_inputs = BTreeMap::from([
        ("checkpoint".into(), ctx.checkpoint.clone()),
        ("prepare-status".into(), req.prepare_status.clone()),
        ("executable".into(), ctx.spec.controller.clone()),
    ]);
    let mut args = Vec::with_capacity(6 + images.len() * 2);
    args.extend([
        literal("--mantle-controller-executable"),
        input("checkpoint", ""),
        literal(&req.slot.id),
        output("program", ""),
        literal("inventory"),
        literal(&images.len().to_string()),
    ]);
    for (index, (key, image)) in images.iter().enumerate() {
        if copy_inputs.len() >= MAX_INVENTORY_IMAGES {
            return Err(error("controller inventory image count exceeds bound"));
        }
        let name = format!("image-{index}");
        copy_inputs.insert(name.clone(), image.clone());
        args.extend([literal(key), input(&name, "")]);
    }
    let copied = push_copy_executable_step(recipe, ctx, CopyExecutableStep {
        base: req.base,
        inputs: copy_inputs,
        arguments: args,
        guard: req.guard.clone(),
    })?;
    Ok(record_copy_executable(req, &copied))
}
fn copy_generated_executable(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    req: &mut SlotExecutableRequest<'_>,
    producer_slots: &[String],
) -> Result<ArtifactRef, RunError> {
    let copy_inputs = BTreeMap::from([
        ("checkpoint".into(), ctx.checkpoint.clone()),
        ("prepare-status".into(), req.prepare_status.clone()),
        ("executable".into(), ctx.spec.controller.clone()),
    ]);
    let mut args = Vec::with_capacity(6 + producer_slots.len());
    args.extend([
        literal("--mantle-controller-executable"),
        input("checkpoint", ""),
        literal(&req.slot.id),
        output("program", ""),
        literal("generated"),
        literal(&producer_slots.len().to_string()),
    ]);
    for producer in producer_slots {
        args.push(literal(producer));
    }
    let copied = push_copy_executable_step(recipe, ctx, CopyExecutableStep {
        base: req.base,
        inputs: copy_inputs,
        arguments: args,
        guard: req.guard.clone(),
    })?;
    Ok(record_copy_executable(req, &copied))
}
fn resolve_slot_executable(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    mut req: SlotExecutableRequest<'_>,
) -> Result<ArtifactRef, RunError> {
    match &req.slot.executable {
        ControllerExecutable::Fixed(reference) => Ok(reference.clone()),
        ControllerExecutable::Adapted { executable, .. } => Ok(executable.clone()),
        ControllerExecutable::Inventory(images) => copy_inventory_executable(recipe, ctx, &mut req, images),
        ControllerExecutable::RequestOutput { producer_slots } => {
            copy_generated_executable(recipe, ctx, &mut req, producer_slots)
        }
    }
}
fn push_slot_command_step(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    step: SlotCommandStep<'_>,
) -> Result<(), RunError> {
    let s = ctx.spec;
    let mut outputs = BTreeMap::from([
        ("workspace".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
        ("times".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
        ("descriptors".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
        ("descriptor-files".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
    ]);
    if step.slot.generated_outputs {
        outputs.insert("generated".into(), spec(ArtifactKind::Tree, s.tree_bytes_max));
    }
    streams(&mut outputs, s.file_bytes_max);
    push(recipe, RecipeStep {
        id: step.phase,
        inputs: step.inputs,
        outputs,
        operation: RecipeOperation::Exec {
            command_state: Some(crate::source_built_recipe::RecipeCommandState {
                workspace_output: "workspace".into(),
                prior_times_input: Some("times".into()),
                times_output: "times".into(),
                descriptors_output: "descriptors".into(),
                descriptor_files_output: Some("descriptor-files".into()),
            }),
            executable_input: "executable".into(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: step.slot.runtime_mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: Some("stdin".into()),
            merge_stderr: step.slot.merge_stderr,
            invocation_input: Some("invocation".into()),
            exit_policy: step.slot.exit_policy.clone(),
            guard: Some(RecipeGuard { conditions: step.guard }),
            output_seeds: BTreeMap::from([
                ("workspace".into(), "workspace-seed".into()),
                ("descriptor-files".into(), "descriptor-files-seed".into()),
            ]),
        },
    })?;
    Ok(())
}
fn build_slot_turn(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    slot: &ControllerSlot,
) -> Result<(String, bool, ArtifactRef), RunError> {
    let ordinal = 0usize;
    let base = format!("{}-{ordinal:06}-{}", ctx.spec.id, slot.id);
    let prepared = prepare_slot(recipe, ctx, &base, slot)?;
    let mut inputs = slot.inputs.clone();
    let mut guard = vec![RecipeGuardCondition {
        status_input: "prepare-status".into(),
        accepted_codes: vec![0],
    }];
    inputs.extend([
        ("prepare-status".into(), prepared["exit-status"].clone()),
        ("invocation".into(), prepared["invocation"].clone()),
        ("workspace-seed".into(), prepared["workspace"].clone()),
        ("descriptor-files-seed".into(), prepared["descriptor-files"].clone()),
        ("stdin".into(), prepared["stdin"].clone()),
        ("times".into(), prepared["times"].clone()),
        ("data".into(), prepared["data"].clone()),
    ]);
    let executable = resolve_slot_executable(recipe, ctx, SlotExecutableRequest {
        base: &base,
        slot,
        prepare_status: &prepared["exit-status"],
        inputs: &mut inputs,
        guard: &mut guard,
    })?;
    inputs.insert("executable".into(), executable);
    let phase = format!("{base}-command");
    push_slot_command_step(recipe, ctx, SlotCommandStep {
        phase: phase.clone(),
        slot,
        inputs,
        guard,
    })?;
    let observed = push(recipe, RecipeStep {
        id: format!("{base}-observation"),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("phase".into(), spec(ArtifactKind::Tree, ctx.spec.tree_bytes_max))]),
        operation: RecipeOperation::ObservePhase {
            phase,
            output: "phase".into(),
            state: None,
        },
    })?;
    Ok((slot.id.clone(), slot.generated_outputs, observed["phase"].clone()))
}
fn resume_controller(
    recipe: &mut SourceRecipe,
    ctx: &TurnContext<'_>,
    observations: Vec<(String, bool, ArtifactRef)>,
) -> Result<(), RunError> {
    const MAX_CONTROLLER_OBSERVATIONS: usize = 4096;
    let s = ctx.spec;
    let ordinal = 0usize;
    let mut inputs = s.inputs.clone();
    inputs.insert("checkpoint".into(), ctx.checkpoint.clone());
    let mut arguments = Vec::with_capacity(8 + observations.len() * 3 + s.start_arguments.len());
    arguments.extend([
        literal("--mantle-controller-resume"),
        input("checkpoint", ""),
        output("checkpoint", ""),
        literal(&s.restart_indices[0].to_string()),
        literal(&s.restart_indices[1].to_string()),
        literal(&s.restart_indices[2].to_string()),
        literal(&observations.len().to_string()),
    ]);
    for (index, (key, is_generated, reference)) in observations.into_iter().enumerate() {
        if inputs.len() >= MAX_CONTROLLER_OBSERVATIONS {
            return Err(error("controller observation count exceeds bound"));
        }
        let name = format!("phase-{index}");
        inputs.insert(name.clone(), reference);
        arguments.extend([
            literal(&key),
            literal(if is_generated { "1" } else { "0" }),
            input(&name, ""),
        ]);
    }
    arguments.push(literal("--"));
    arguments.extend(s.start_arguments.clone());
    command(recipe, ctx.runtime, ControllerCommand {
        id: format!("{}-{ordinal:06}-resume", s.id),
        executable: s.controller.clone(),
        inputs,
        arguments,
        environment: s.environment.clone(),
        outputs: BTreeMap::from([("checkpoint".into(), spec(ArtifactKind::Tree, s.tree_bytes_max))]),
        policy: RecipeExitPolicy::OneOf { codes: vec![0, 1] },
        limit: s.file_bytes_max,
    })?;
    Ok(())
}
fn finish_controller(
    recipe: &mut SourceRecipe,
    runtime: &ControllerRuntime,
    s: ControllerSpec,
    checkpoint: ArtifactRef,
) -> Result<ControllerResult, RunError> {
    let done = command(recipe, runtime, ControllerCommand {
        id: format!("{}-finish", s.id),
        executable: s.controller,
        inputs: BTreeMap::from([("checkpoint".into(), checkpoint)]),
        arguments: vec![
            literal("--mantle-controller-finish"),
            input("checkpoint", ""),
            output("workspace", ""),
            output("times", ""),
            output("generated", ""),
            output("checkpoint", ""),
        ],
        environment: BTreeMap::new(),
        outputs: BTreeMap::from([
            ("workspace".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
            ("times".into(), spec(ArtifactKind::Text, s.file_bytes_max)),
            ("generated".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
            ("checkpoint".into(), spec(ArtifactKind::Tree, s.tree_bytes_max)),
        ]),
        policy: s.exit_policy,
        limit: s.file_bytes_max,
    })?;
    Ok(ControllerResult {
        checkpoint: done["checkpoint"].clone(),
        workspace: done["workspace"].clone(),
        generated: done["generated"].clone(),
    })
}
fn build_templates(recipe: &mut SourceRecipe, specification: ControllerSpec) -> Result<ControllerResult, RunError> {
    validate_controller_spec(&specification)?;
    let runtime =
        ControllerRuntime::new(&specification.inputs, &specification.controller_runtime_mounts, &specification.slots)?;
    let checkpoint = start_controller(recipe, &runtime, &specification)?;
    let ctx = TurnContext {
        runtime: &runtime,
        spec: &specification,
        checkpoint: &checkpoint,
    };
    let mut observations = Vec::with_capacity(specification.slots.len());
    for slot in &specification.slots {
        observations.push(build_slot_turn(recipe, &ctx, slot)?);
    }
    resume_controller(recipe, &ctx, observations)?;
    finish_controller(recipe, &runtime, specification, checkpoint)
}

/// A persisted controller is one declaration, not commands_max × catalog slots.
pub(crate) fn append_controller(
    recipe: &mut SourceRecipe,
    specification: ControllerSpec,
) -> Result<ControllerResult, RunError> {
    crate::source_built_recipe::controller::append(recipe, specification)
}
