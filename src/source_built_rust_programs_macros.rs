//! Compact protected source-compiler continuations at original proc-macro boundaries.
//! The controller only selects commands; original compiler and plugin images remain
//! separately guarded and observed leaves, including binary protocol and /tmp state.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::error;
use super::input;
use super::lit;
use super::output;
use super::outputs;
use super::produced;
use super::product;
use crate::errors::RunError;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeInvocation;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::RecipeWorkspaceMount;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;
use crate::source_built_stagex_programs::controller::ControllerExecutable;
use crate::source_built_stagex_programs::controller::ControllerSlot;
use crate::source_built_stagex_programs::controller::ControllerSpec;

/// Empty initial tmp, normalized invocation, compact controller, and two extracts.
pub(super) const DECLARATION_STEPS_MAX: usize = 5;
const MAX_MACRO_INPUTS: usize = 4_096;
const MAX_MACRO_PLUGINS: usize = 4_096;

pub(super) struct AppendRequest<'a> {
    pub(super) id: &'a str,
    pub(super) compiler: RecipeStep,
    pub(super) helper: ArtifactRef,
    pub(super) plugins: &'a BTreeMap<String, ArtifactRef>,
    pub(super) slots: usize,
    pub(super) captured_tmp: Option<ArtifactRef>,
    pub(super) disk: u64,
}

struct CommandSpec<'a> {
    id: &'a str,
    helper: ArtifactRef,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    name: &'a str,
    disk: u64,
}

fn commands_max(slots: usize) -> Result<usize, RunError> {
    let commands = slots
        .checked_mul(2)
        .and_then(|count| count.checked_add(1))
        .ok_or_else(|| error("macro command reservation overflow"))?;
    let controller_max = usize::try_from(crate::source_built_recipe::controller::CONTROLLER_COMMANDS_MAX)
        .map_err(|_| error("controller command ceiling exceeds usize"))?;
    if slots == 0 || commands > controller_max {
        return Err(error("macro command reservation exceeds the protected controller ceiling"));
    }
    Ok(commands)
}

fn command(mut spec: CommandSpec<'_>) -> Result<RecipeStep, RunError> {
    spec.inputs.insert("helper".into(), spec.helper);
    let mut declared = outputs(spec.name, ArtifactKind::Tree);
    declared
        .get_mut(spec.name)
        .ok_or_else(|| error("declared macro helper tree output missing"))?
        .bytes_max = spec.disk;
    Ok(RecipeStep {
        id: spec.id.into(),
        inputs: spec.inputs,
        outputs: declared,
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: spec.arguments,
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            stdin_input: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })
}

/// Remap only typed output operands, never source text or user literal data.
fn normalize_word(word: &mut RecipeWord) -> Result<(), RunError> {
    for part in &mut word.parts {
        if let WordPart::Output { name, path } = part {
            if name != "translation" {
                return Err(error("macro compiler refers to an output outside its translation tree"));
            }
            crate::source_built_recipe::relative(path, true)?;
            *name = "workspace".into();
            *path = if path.is_empty() {
                "translation".into()
            } else {
                format!("translation/{path}")
            };
        }
    }
    Ok(())
}

fn references_input(invocation: &RecipeInvocation, alias: &str) -> bool {
    invocation
        .arguments
        .iter()
        .chain(invocation.environment.values())
        .chain(invocation.cwd.iter())
        .any(|word| {
            word.parts.iter().any(|part| match part {
                WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => {
                    name == alias
                }
                WordPart::Literal { .. }
                | WordPart::LiteralData { .. }
                | WordPart::Output { .. }
                | WordPart::Runtime { .. }
                | WordPart::Workspace { .. }
                | WordPart::CwdRelative { .. }
                | WordPart::DirectorySeparator {} => false,
            })
        })
}

struct ValidatedCompilerExec {
    executable_input: String,
    executable: ArtifactRef,
    arguments: Vec<RecipeWord>,
    environment: BTreeMap<String, RecipeWord>,
    runtime_mounts: BTreeMap<String, String>,
    cwd_input: Option<String>,
    cwd_output: Option<String>,
    merge_stderr: bool,
    inputs: BTreeMap<String, ArtifactRef>,
}

fn validate_compiler_step(compiler: RecipeStep) -> Result<ValidatedCompilerExec, RunError> {
    let RecipeOperation::Exec {
        executable_input,
        invocation_input,
        arguments,
        environment,
        runtime_mounts,
        cwd_input,
        cwd_output,
        output_seeds,
        command_state,
        guard,
        stdin_input,
        merge_stderr,
        exit_policy,
    } = compiler.operation
    else {
        return Err(error("macro continuation template is not an original compiler command"));
    };
    if invocation_input.is_some()
        || guard.is_some()
        || !output_seeds.is_empty()
        || command_state.is_some()
        || stdin_input.is_some()
        || runtime_mounts.contains_key("/tmp")
        || exit_policy != (RecipeExitPolicy::Exact { code: 0 })
    {
        return Err(error("macro continuation requires an unbound original static compiler invocation"));
    }
    if environment.contains_key("MRUSTC_CAIRN_MACRO_HISTORY") || environment.contains_key("MRUSTC_CAIRN_MACRO_WORK") {
        return Err(error("macro compiler shadows continuation environment"));
    }
    if !compiler.outputs.get("translation").is_some_and(|spec| spec.kind == ArtifactKind::Tree)
        || compiler.outputs.keys().any(|name| !matches!(name.as_str(), "translation" | "stdout" | "stderr"))
    {
        return Err(error("macro compiler must declare only its original translation tree and streams"));
    }
    let executable = compiler
        .inputs
        .get(&executable_input)
        .ok_or_else(|| error("macro compiler image is not bound"))?
        .clone();
    produced(&executable)?;
    Ok(ValidatedCompilerExec {
        executable_input,
        executable,
        arguments,
        environment,
        runtime_mounts,
        cwd_input,
        cwd_output,
        merge_stderr,
        inputs: compiler.inputs,
    })
}

fn compiler_slot(compiler: RecipeStep) -> Result<(ControllerSlot, RecipeInvocation, String), RunError> {
    let mut validated = validate_compiler_step(compiler)?;
    let mut readonly = BTreeSet::from(["package".into()]);
    readonly.extend(validated.runtime_mounts.values().cloned());
    let mut cwd = match (validated.cwd_input, validated.cwd_output) {
        (Some(name), None) => {
            readonly.insert(name.clone());
            Some(input(&name, ""))
        }
        (None, Some(name)) => Some(output(&name, "")),
        (None, None) => None,
        (Some(_), Some(_)) => return Err(error("macro compiler has conflicting cwd roots")),
    };
    for word in validated.arguments.iter_mut().chain(validated.environment.values_mut()).chain(cwd.iter_mut()) {
        normalize_word(word)?;
    }
    validated
        .environment
        .insert("MRUSTC_CAIRN_MACRO_HISTORY".into(), input("workspace-seed", "history"));
    validated.environment.insert("MRUSTC_CAIRN_MACRO_WORK".into(), output("workspace", "translation"));
    let argv0 = format!("/inputs/{}", validated.executable_input);
    let argv0_bytes = u64::try_from(argv0.len()).map_err(|_| error("macro compiler argv0 length exceeds u64"))?;
    let invocation = RecipeInvocation {
        arguments: validated.arguments,
        environment: validated.environment,
        cwd,
        argv0: Some(RecipeWord {
            parts: vec![WordPart::TextSlice {
                name: "data".into(),
                offset_bytes: 0,
                length_bytes: argv0_bytes,
            }],
        }),
        executable_path: None,
        workspace_mounts: BTreeMap::from([("/tmp".into(), RecipeWorkspaceMount {
            output: "workspace".into(),
            path: "tmp".into(),
        })]),
        readonly_input_roots: readonly.into_iter().collect(),
        process_attributes: None,
        descriptors: None,
    };
    let mut inputs = validated.inputs;
    if !references_input(&invocation, &validated.executable_input)
        && !validated.runtime_mounts.values().any(|name| name == &validated.executable_input)
    {
        inputs.remove(&validated.executable_input);
    }
    for name in &invocation.readonly_input_roots {
        let reference =
            inputs.get(name).ok_or_else(|| error(format!("macro compiler lacks readonly input root {name}")))?;
        produced(reference)?;
    }
    Ok((
        ControllerSlot {
            id: "compiler".into(),
            executable: ControllerExecutable::Fixed(validated.executable),
            inputs,
            runtime_mounts: validated.runtime_mounts,
            exit_policy: RecipeExitPolicy::OneOf { codes: vec![0, 75] },
            merge_stderr: validated.merge_stderr,
            generated_outputs: false,
        },
        invocation,
        argv0,
    ))
}

struct MacroControllerInputs {
    macro_inputs: BTreeMap<String, ArtifactRef>,
    inputs: BTreeMap<String, ArtifactRef>,
    start_arguments: Vec<RecipeWord>,
}

fn build_macro_inputs(
    compiler: &ControllerSlot,
    plugins: &BTreeMap<String, ArtifactRef>,
    slots: usize,
) -> Result<MacroControllerInputs, RunError> {
    let mut macro_inputs = BTreeMap::new();
    for name in std::iter::once("package").chain(compiler.runtime_mounts.values().map(String::as_str)) {
        if macro_inputs.len() >= MAX_MACRO_INPUTS {
            return Err(error("macro runtime input limit exceeded"));
        }
        let reference =
            compiler.inputs.get(name).ok_or_else(|| error(format!("macro runtime input {name} is not bound")))?;
        macro_inputs.insert(name.into(), reference.clone());
    }
    let mut inputs = BTreeMap::new();
    let mut start_arguments = Vec::with_capacity(7usize.saturating_add(plugins.len().saturating_mul(2)));
    start_arguments.extend([
        lit("--macro-control"),
        lit("-"),
        lit("-"),
        output("checkpoint", ""),
        input("compiler-config", ""),
        input("initial-tmp", ""),
        lit(slots.to_string()),
    ]);
    for (index, (name, image)) in plugins.iter().enumerate() {
        produced(image)?;
        crate::source_built_recipe::relative(name, false)?;
        if name.contains('/') {
            return Err(error("macro inventory keys must retain exact original executable basenames"));
        }
        if inputs.len() >= MAX_MACRO_PLUGINS {
            return Err(error("macro plugin inventory limit exceeded"));
        }
        let alias = format!("plugin-{index}");
        inputs.insert(alias.clone(), image.clone());
        start_arguments.extend([lit(name), input(&alias, "")]);
    }
    for name in inputs.keys().map(String::as_str).chain(["compiler-config", "initial-tmp"]) {
        if compiler.inputs.contains_key(name) || macro_inputs.contains_key(name) {
            return Err(error(format!("macro controller source/command input name collision {name}")));
        }
    }
    Ok(MacroControllerInputs {
        macro_inputs,
        inputs,
        start_arguments,
    })
}

fn prepare_macro_tmp_and_config(
    program: &mut SourceRecipe,
    request: &AppendRequest<'_>,
    invocation: &RecipeInvocation,
    argv0: &str,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    // One canonical JSON line followed by the original argv[0] data frame.
    let config = format!(
        "{}\n{argv0}",
        serde_json::to_string(invocation).map_err(|e| error(format!("macro compiler invocation: {e}")))?
    );
    let tmp = if let Some(tmp) = request.captured_tmp.clone() {
        tmp
    } else {
        let empty = format!("{}.macro-empty", request.id);
        program.steps.push(command(CommandSpec {
            id: &empty,
            helper: request.helper.clone(),
            inputs: BTreeMap::new(),
            arguments: vec![lit("--empty"), output("tree", "")],
            name: "tree",
            disk: request.disk,
        })?);
        product(&program.stage_id, &empty, "tree")
    };
    let config_id = format!("{}.macro-compiler-config", request.id);
    let config_bytes = u64::try_from(config.len()).map_err(|_| error("macro compiler config length exceeds u64"))?;
    program.steps.push(RecipeStep {
        id: config_id.clone(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("invocation".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: config_bytes,
        })]),
        operation: RecipeOperation::WriteText {
            output: "invocation".into(),
            text: config,
        },
    });
    Ok((tmp, product(&program.stage_id, &config_id, "invocation")))
}

pub(super) fn append(
    program: &mut SourceRecipe,
    request: AppendRequest<'_>,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    produced(&request.helper)?;
    let commands_max = commands_max(request.slots)?;
    if request.plugins.is_empty() {
        return Err(error("macro continuations require a nonempty exact original plugin inventory"));
    }
    let declarations = DECLARATION_STEPS_MAX - usize::from(request.captured_tmp.is_some());
    if program
        .steps
        .len()
        .checked_add(declarations)
        .is_none_or(|count| count > crate::source_built_recipe::STEP_COUNT_MAX)
    {
        return Err(error("compact macro controller exceeds remaining recipe declaration capacity"));
    }
    if let Some(tmp) = &request.captured_tmp {
        produced(tmp)?;
    }
    let (compiler, invocation, argv0) = compiler_slot(request.compiler.clone())?;
    let mut built = build_macro_inputs(&compiler, request.plugins, request.slots)?;
    let (tmp, config_ref) = prepare_macro_tmp_and_config(program, &request, &invocation, &argv0)?;
    built.inputs.insert("compiler-config".into(), config_ref);
    built.inputs.insert("initial-tmp".into(), tmp);
    let macro_slot = ControllerSlot {
        id: "macro".into(),
        executable: ControllerExecutable::Inventory(
            request.plugins.iter().map(|(name, image)| (name.clone(), image.clone())).collect(),
        ),
        inputs: built.macro_inputs,
        runtime_mounts: compiler.runtime_mounts.clone(),
        exit_policy: RecipeExitPolicy::Exact { code: 0 },
        merge_stderr: false,
        generated_outputs: false,
    };
    let result = crate::source_built_recipe::controller::append(program, ControllerSpec {
        id: format!("{}.macro-controller", request.id),
        controller: request.helper.clone(),
        inputs: built.inputs,
        controller_runtime_mounts: BTreeMap::new(),
        start_arguments: built.start_arguments,
        environment: BTreeMap::new(),
        restart_indices: [1, 2, 3],
        slots: vec![compiler, macro_slot],
        commands_max,
        exit_policy: RecipeExitPolicy::Exact { code: 0 },
        file_bytes_max: super::MAX,
        tree_bytes_max: request.disk,
    })?;
    for member in ["translation", "tmp"] {
        let select = format!("{}.macro-{member}", request.id);
        program.steps.push(command(CommandSpec {
            id: &select,
            helper: request.helper.clone(),
            inputs: BTreeMap::from([("workspace".into(), result.workspace.clone())]),
            arguments: vec![lit("--select"), input("workspace", member), output("tree", "")],
            name: "tree",
            disk: request.disk,
        })?);
    }
    Ok((
        product(&program.stage_id, &format!("{}.macro-translation", request.id), "tree"),
        product(&program.stage_id, &format!("{}.macro-tmp", request.id), "tree"),
    ))
}

#[cfg(test)]
#[path = "source_built_rust_programs_macros_tests.rs"]
mod tests;
