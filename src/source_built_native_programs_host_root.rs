//! Evaluate the selected original shell node with explicit source command leaves.
use std::collections::BTreeMap;

use super::fail;
use super::input;
use super::lit;
use super::output;
use super::produced;
use crate::errors::RunError;
use crate::source_built_native_programs::NativeNodeProgram;
use crate::source_built_native_programs::NativeNodeRequest;
use crate::source_built_native_programs::STAGE;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeTimeoutGroup;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_stagex_programs::controller::ControllerExecutable;
use crate::source_built_stagex_programs::controller::ControllerSlot;
use crate::source_built_stagex_programs::controller::ControllerSpec;
use crate::source_built_stagex_programs::controller::append_controller;

type Files = BTreeMap<String, ArtifactRef>;
/// All tools here are already real, individually Produced original images.
/// Source patches are preparation steps, never a completed original node.
pub(crate) struct OriginalShellNode {
    pub namespace: String,
    pub script: Option<String>,
    pub controller: ArtifactRef,
    pub projector: ArtifactRef,
    pub tools: Vec<(String, ArtifactRef)>,
    pub command_inputs: Files,
    pub runtime_mounts: BTreeMap<String, String>,
    pub source_overrides: BTreeMap<String, ArtifactRef>,
    pub members: BTreeMap<String, BTreeMap<String, ArtifactKind>>,
    /// Capability name -> (original selected output, authentic installed member).
    pub phase_members: BTreeMap<String, (String, String)>,
    pub steps: Vec<RecipeStep>,
    pub timeout_groups: Vec<RecipeTimeoutGroup>,
    pub files: BTreeMap<String, String>,
    pub commands_max: usize,
}
fn netstring(out: &mut String, value: &str) {
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
    out.push(',');
}
fn text(recipe: &mut SourceRecipe, id: String, value: String) -> ArtifactRef {
    recipe.steps.push(RecipeStep {
        id: id.clone(),
        inputs: Files::new(),
        outputs: BTreeMap::from([("result".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        })]),
        operation: RecipeOperation::WriteText {
            output: "result".into(),
            text: value,
        },
    });
    produced(&id, "result")
}
fn tree(recipe: &mut SourceRecipe, id: String, entries: Files, bytes_max: u64) -> ArtifactRef {
    let inputs: Files = entries
        .values()
        .enumerate()
        .map(|(index, reference)| (format!("member-{index}"), reference.clone()))
        .collect();
    let names: BTreeMap<String, String> =
        entries.keys().enumerate().map(|(index, path)| (path.clone(), format!("member-{index}"))).collect();
    recipe.steps.push(RecipeStep {
        id: id.clone(),
        inputs,
        outputs: BTreeMap::from([("result".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "result".into(),
            entries: names,
        },
    });
    produced(&id, "result")
}

struct ProjectSpec<'a> {
    id: String,
    projector: &'a ArtifactRef,
    from: ArtifactRef,
    path: &'a str,
    kind: ArtifactKind,
    bytes_max: u64,
}

fn project(recipe: &mut SourceRecipe, spec: ProjectSpec<'_>) -> ArtifactRef {
    recipe.steps.push(RecipeStep {
        id: spec.id.clone(),
        inputs: Files::from([("tool".into(), spec.projector.clone()), ("tree".into(), spec.from)]),
        outputs: BTreeMap::from([
            ("result".into(), RecipeOutput {
                kind: spec.kind,
                bytes_max: spec.bytes_max,
            }),
            ("stdout".into(), RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: 64 * 1024 * 1024,
            }),
            ("stderr".into(), RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: 64 * 1024 * 1024,
            }),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "tool".into(),
            arguments: vec![lit("copy"), input("tree", spec.path), output("result")],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            stdin_input: None,
            merge_stderr: false,
            invocation_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    produced(&spec.id, "result")
}

struct ExecutableProjectSpec<'a> {
    id: String,
    controller: &'a ArtifactRef,
    from: ArtifactRef,
    catalog: &'a ArtifactRef,
    path: &'a str,
    bytes_max: u64,
}

fn project_executable(recipe: &mut SourceRecipe, spec: ExecutableProjectSpec<'_>) -> ArtifactRef {
    recipe.steps.push(RecipeStep {
        id: spec.id.clone(),
        inputs: Files::from([
            ("tool".into(), spec.controller.clone()),
            ("tree".into(), spec.from),
            ("catalog".into(), spec.catalog.clone()),
        ]),
        outputs: BTreeMap::from([
            ("result".into(), RecipeOutput {
                kind: ArtifactKind::Executable,
                bytes_max: spec.bytes_max,
            }),
            ("stdout".into(), RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: 64 * 1024 * 1024,
            }),
            ("stderr".into(), RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: 64 * 1024 * 1024,
            }),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "tool".into(),
            arguments: vec![
                lit("--mantle-native-installed"),
                input("tree", spec.path),
                input("catalog", ""),
                output("result"),
            ],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            stdin_input: None,
            merge_stderr: false,
            invocation_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    produced(&spec.id, "result")
}

fn build_environment_and_roots(
    request: &NativeNodeRequest<'_, '_>,
) -> Result<(String, String, BTreeMap<String, String>), RunError> {
    let mut environment = String::new();
    for (key, value) in &request.node.derivation.environment {
        if request.node.derivation.outputs.contains_key(key) {
            continue;
        }
        let value = std::str::from_utf8(value.as_ref())
            .map_err(|_| fail(format!("non-UTF8 original shell environment {key}")))?;
        netstring(&mut environment, key);
        netstring(&mut environment, value);
    }
    if !request.node.derivation.environment.contains_key("NIX_STORE") {
        netstring(&mut environment, "NIX_STORE");
        netstring(&mut environment, &request.request.proof.logical_store_prefix);
    }
    // These are interpreter-entry metadata, not replacement configure answers.
    netstring(&mut environment, "MANTLE_CONTROLLER_ROOTS");
    netstring(&mut environment, "source-owned-manifest");
    let mut roots = String::new();
    netstring(&mut roots, "MANTLE-CONTROLLER-ROOTS-1");
    for value in ["mutable", "/tmp", "tmp"] {
        netstring(&mut roots, value);
    }
    let max_outputs = request.node.derivation.outputs.len();
    let mut output_paths = BTreeMap::new();
    let drv = request.node.drv_path.to_absolute_path_with_prefix(&request.request.proof.logical_store_prefix);
    for name in request.node.derivation.outputs.keys() {
        let logical = request
            .logical_outputs
            .get(&format!("{drv}:{name}"))
            .ok_or_else(|| fail(format!("missing exact original output {drv}:{name}")))?;
        netstring(&mut environment, name);
        netstring(&mut environment, logical);
        let relative = format!("outputs/{name}");
        for value in ["mutable", logical.as_str(), relative.as_str()] {
            netstring(&mut roots, value);
        }
        if output_paths.len() >= max_outputs {
            return Err(fail("original output path map exceeded declared outputs"));
        }
        output_paths.insert(name.clone(), relative);
    }
    Ok((environment, roots, output_paths))
}

fn bind_dependency_mounts(
    request: &NativeNodeRequest<'_, '_>,
    plan: &mut OriginalShellNode,
    roots: &mut String,
) -> Result<(Files, BTreeMap<String, String>), RunError> {
    let mut runtime_mounts = std::mem::take(&mut plan.runtime_mounts);
    let mut command_inputs = std::mem::take(&mut plan.command_inputs);
    let mut seen = BTreeMap::<String, ArtifactRef>::new();
    for (dependency, program) in request.dependencies {
        for (name, reference) in &program.outputs {
            let logical = request
                .logical_outputs
                .get(&format!("{dependency}:{name}"))
                .ok_or_else(|| fail(format!("missing exact original dependency output {dependency}:{name}")))?;
            let reference = plan.source_overrides.get(logical).unwrap_or(reference).clone();
            if let Some(old) = seen.insert(logical.clone(), reference.clone())
                && old != reference
            {
                return Err(fail("original runtime root has conflicting source producers"));
            }
            let key = format!("native-runtime-{}", seen.len());
            if command_inputs.insert(key.clone(), reference).is_some() {
                return Err(fail("native command input collides with original dependency"));
            }
            if runtime_mounts.insert(logical.clone(), key).is_some() {
                return Err(fail("native original runtime root declared twice"));
            }
        }
    }
    for logical in plan.source_overrides.keys() {
        if !seen.contains_key(logical) {
            return Err(fail(format!("source override is not an original declared dependency {logical}")));
        }
    }
    for root in runtime_mounts.keys() {
        for value in ["runtime", root.as_str(), root.as_str()] {
            netstring(roots, value);
        }
    }
    Ok((command_inputs, runtime_mounts))
}

struct ShellLaunchBindings {
    inputs: Files,
    start_arguments: Vec<crate::source_built_recipe::RecipeWord>,
    command_inputs: Files,
    runtime_mounts: BTreeMap<String, String>,
    output_paths: BTreeMap<String, String>,
}

fn prepare_shell_launch(
    request: &NativeNodeRequest<'_, '_>,
    recipe: &mut SourceRecipe,
    base: &str,
    plan: &mut OriginalShellNode,
) -> Result<ShellLaunchBindings, RunError> {
    let arguments = &request.node.derivation.arguments;
    let disk = request.request.proof.resource_bounds.disk_bytes_max;
    let script = text(recipe, format!("{base}.script"), plan.script.take().unwrap_or_else(|| arguments[1].clone()));
    let scripts = tree(recipe, format!("{base}.scripts"), Files::from([("recipe.sh".into(), script)]), disk);
    let empty = tree(recipe, format!("{base}.empty-directory"), Files::new(), disk);
    let mut initial_entries = Files::from([("tmp".into(), empty.clone())]);
    for name in request.node.derivation.outputs.keys() {
        initial_entries.insert(format!("outputs/{name}"), empty.clone());
    }
    let initial = tree(recipe, format!("{base}.initial"), initial_entries, disk);
    let initial_cwd = text(recipe, format!("{base}.initial-cwd"), "/tmp".into());
    let original_zero = text(
        recipe,
        format!("{base}.original-zero"),
        arguments.get(2).cloned().unwrap_or_else(|| "/bin/sh".into()),
    );
    let (environment_text, mut roots_text, output_paths) = build_environment_and_roots(request)?;
    let (mut command_inputs, runtime_mounts) = bind_dependency_mounts(request, plan, &mut roots_text)?;
    let roots = text(recipe, format!("{base}.roots"), roots_text);
    if command_inputs.insert("command-roots".into(), roots.clone()).is_some() {
        return Err(fail("reserved command-roots binding collision"));
    }
    let environment = text(recipe, format!("{base}.environment"), environment_text);
    let mut inputs = Files::from([
        ("scripts".into(), scripts),
        ("initial-environment".into(), environment),
        ("initial-workspace".into(), initial),
        ("controller-roots".into(), roots),
        ("initial-cwd".into(), initial_cwd),
        ("original-zero".into(), original_zero),
    ]);
    let mut start_arguments = vec![
        lit("--mantle-source-shell"),
        lit("run"),
        input("scripts", ""),
        lit("recipe.sh"),
        input("initial-environment", ""),
        lit("-"),
        lit("-"),
        input("initial-workspace", ""),
        output("checkpoint"),
    ];
    for (index, arg) in arguments.iter().skip(3).enumerate() {
        let name = format!("original-argument-{index}");
        let value = text(recipe, format!("{base}.{name}"), arg.clone());
        inputs.insert(name.clone(), value);
        start_arguments.push(crate::source_built_recipe::RecipeWord {
            parts: vec![crate::source_built_recipe::WordPart::TextInput { name }],
        });
    }
    Ok(ShellLaunchBindings {
        inputs,
        start_arguments,
        command_inputs,
        runtime_mounts,
        output_paths,
    })
}

struct ProjectedOutputs {
    outputs: Files,
    members: BTreeMap<String, Files>,
}

struct ProjectionContext<'a> {
    base: &'a str,
    workspace: &'a ArtifactRef,
    generated: &'a ArtifactRef,
    disk: u64,
}

fn project_outputs(
    recipe: &mut SourceRecipe,
    plan: &mut OriginalShellNode,
    output_paths: BTreeMap<String, String>,
    ctx: &ProjectionContext<'_>,
) -> Result<ProjectedOutputs, RunError> {
    let max_outputs = output_paths.len();
    let mut outputs = BTreeMap::new();
    let mut members = BTreeMap::new();
    for (name, path) in output_paths {
        let installed = project(recipe, ProjectSpec {
            id: format!("{}.install-{name}", ctx.base),
            projector: &plan.projector,
            from: ctx.workspace.clone(),
            path: &path,
            kind: ArtifactKind::Tree,
            bytes_max: ctx.disk,
        });
        let mut selected = Files::new();
        if let Some(requested) = plan.members.remove(&name) {
            for (index, (member_path, kind)) in requested.into_iter().enumerate() {
                let id = format!("{}.member-{name}-{index}", ctx.base);
                let reference = if matches!(kind, ArtifactKind::Executable) {
                    project_executable(recipe, ExecutableProjectSpec {
                        id,
                        controller: &plan.controller,
                        from: installed.clone(),
                        catalog: ctx.generated,
                        path: &member_path,
                        bytes_max: ctx.disk,
                    })
                } else {
                    project(recipe, ProjectSpec {
                        id,
                        projector: &plan.projector,
                        from: installed.clone(),
                        path: &member_path,
                        kind,
                        bytes_max: ctx.disk,
                    })
                };
                selected.insert(member_path, reference);
            }
        }
        if outputs.len() >= max_outputs {
            return Err(fail("projected outputs exceeded declared output count"));
        }
        if members.len() >= max_outputs {
            return Err(fail("projected member tables exceeded declared output count"));
        }
        outputs.insert(name.clone(), installed);
        members.insert(name, selected);
    }
    if !plan.members.is_empty() {
        return Err(fail("member projection names an absent original output"));
    }
    Ok(ProjectedOutputs { outputs, members })
}

fn project_phase_tools(
    recipe: &mut SourceRecipe,
    plan: &mut OriginalShellNode,
    projected: &mut ProjectedOutputs,
    ctx: &ProjectionContext<'_>,
) -> Result<Files, RunError> {
    let phase_members = std::mem::take(&mut plan.phase_members);
    let max_phases = phase_members.len();
    let mut phase_tools = Files::new();
    for (capability, (name, path)) in phase_members {
        let installed = projected
            .outputs
            .get(&name)
            .ok_or_else(|| fail(format!("phase capability names absent original output {name}")))?
            .clone();
        let reference = if path.is_empty() {
            installed
        } else if let Some(reference) = projected.members.get(&name).and_then(|files| files.get(&path)) {
            reference.clone()
        } else {
            let reference = project_executable(recipe, ExecutableProjectSpec {
                id: format!("{}.capability-{capability}", ctx.base),
                controller: &plan.controller,
                from: installed,
                catalog: ctx.generated,
                path: &path,
                bytes_max: ctx.disk,
            });
            projected
                .members
                .get_mut(&name)
                .ok_or_else(|| fail(format!("missing projected member map for original output {name}")))?
                .insert(path, reference.clone());
            reference
        };
        if phase_tools.len() >= max_phases {
            return Err(fail("projected phase tools exceeded declared capability count"));
        }
        phase_tools.insert(capability, reference);
    }
    Ok(phase_tools)
}

fn build_controller_slots(
    tools: Vec<(String, ArtifactRef)>,
    command_inputs: Files,
    runtime_mounts: BTreeMap<String, String>,
) -> Vec<ControllerSlot> {
    let inventory = "native-tools".to_string();
    vec![
        ControllerSlot {
            id: inventory.clone(),
            executable: ControllerExecutable::Inventory(tools),
            inputs: command_inputs.clone(),
            runtime_mounts: runtime_mounts.clone(),
            exit_policy: RecipeExitPolicy::Normal,
            merge_stderr: false,
            generated_outputs: true,
        },
        ControllerSlot {
            id: "native-generated".into(),
            executable: ControllerExecutable::RequestOutput {
                producer_slots: vec![inventory],
            },
            inputs: command_inputs,
            runtime_mounts,
            exit_policy: RecipeExitPolicy::Normal,
            merge_stderr: false,
            generated_outputs: true,
        },
    ]
}

/// Preserve the evaluated original script, environment, dependency roots and
/// complete installed trees. Every compiler/utility/generator is selected from
/// a finite inventory or earlier isolated actual compiler/link output.
pub(crate) fn lower_original_shell_node(
    request: &NativeNodeRequest<'_, '_>,
    mut plan: OriginalShellNode,
) -> Result<NativeNodeProgram, RunError> {
    if request.node.derivation.builder != "/bin/sh" {
        return Err(fail("original shell author received a non-shell builder"));
    }
    let arguments = &request.node.derivation.arguments;
    if arguments.len() < 2 || arguments[0] != "-c" {
        return Err(fail("original shell builder does not expose its script argument"));
    }
    if plan.tools.is_empty() || plan.commands_max == 0 {
        return Err(fail("original shell node lacks actual source tools or request bound"));
    }
    let disk = request.request.proof.resource_bounds.disk_bytes_max;
    let base = format!("{}.host.original{}", request.id, plan.namespace);
    let mut recipe = SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: STAGE.into(),
        preparation: RecipePreparation {
            tool: "original native source shell author".into(),
            provenance: "evaluated original derivation arguments/environment and exact source/dependency trees".into(),
        },
        steps: std::mem::take(&mut plan.steps),
        timeout_groups: std::mem::take(&mut plan.timeout_groups),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
    };
    let launch = prepare_shell_launch(request, &mut recipe, &base, &mut plan)?;
    let slots = build_controller_slots(std::mem::take(&mut plan.tools), launch.command_inputs, launch.runtime_mounts);
    let controller_environment = BTreeMap::from([
        ("MANTLE_CONTROLLER_ROOTS".into(), input("controller-roots", "")),
        ("MANTLE_CONTROLLER_INITIAL_CWD".into(), input("initial-cwd", "")),
        ("MANTLE_SHELL_ORIGINAL_ZERO".into(), input("original-zero", "")),
        ("MANTLE_NATIVE_SCOPE_ROOT".into(), lit(base.clone())),
    ]);
    let result = append_controller(&mut recipe, ControllerSpec {
        id: format!("{base}.controller"),
        controller: plan.controller.clone(),
        inputs: launch.inputs,
        start_arguments: launch.start_arguments,
        environment: controller_environment,
        controller_runtime_mounts: BTreeMap::new(),
        restart_indices: [5, 6, 8],
        slots,
        commands_max: plan.commands_max,
        exit_policy: RecipeExitPolicy::Exact { code: 0 },
        file_bytes_max: disk.min(64 * 1024 * 1024),
        tree_bytes_max: disk,
    })?;
    let ctx = ProjectionContext {
        base: &base,
        workspace: &result.workspace,
        generated: &result.generated,
        disk,
    };
    let mut projected = project_outputs(&mut recipe, &mut plan, launch.output_paths, &ctx)?;
    let phase_tools = project_phase_tools(&mut recipe, &mut plan, &mut projected, &ctx)?;
    Ok(NativeNodeProgram {
        steps: recipe.steps,
        timeout_groups: recipe.timeout_groups,
        outputs: projected.outputs,
        members: projected.members,
        phase_tools,
        files: plan.files,
    })
}
