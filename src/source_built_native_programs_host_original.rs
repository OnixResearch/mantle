//! Native original-node setup shared by historical GNU and final host authors.
use std::collections::BTreeMap;

use super::ControllerHooks;
use super::fail;
use super::root::OriginalShellNode;
use super::root::lower_original_shell_node;
use crate::errors::RunError;
use crate::source_built_native_programs::NativeNodeProgram;
use crate::source_built_native_programs::NativeNodeRequest;
use crate::source_built_native_programs::STAGE;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeTimeoutGroup;
use crate::source_built_recipe::SourceRecipe;

fn inventory_add(images: &mut Vec<(String, ArtifactRef)>, name: &str, image: &ArtifactRef) {
    if !images.iter().any(|(old, reference)| old == name && reference == image) {
        images.push((name.into(), image.clone()));
    }
}
fn installed_image(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    if path.starts_with("libexec/") {
        return matches!(name, "cc1" | "cc1plus" | "collect2" | "cpp");
    }
    path.starts_with("bin/")
        && !name.ends_with(".h")
        && !name.ends_with(".a")
        && !name.ends_with(".la")
        && !name.ends_with(".pc")
}
#[derive(Default)]
pub(crate) struct OriginalNodeSpec<'a, 'b> {
    pub source_overrides: BTreeMap<String, ArtifactRef>,
    pub additional_tools: BTreeMap<String, ArtifactRef>,
    pub installed_members: BTreeMap<String, BTreeMap<String, ArtifactKind>>,
    pub phase_members: BTreeMap<String, (String, String)>,
    pub extensions: &'a [ControllerHooks<'b>],
    pub steps: Vec<RecipeStep>,
    pub timeout_groups: Vec<RecipeTimeoutGroup>,
    pub source_files: BTreeMap<String, String>,
    pub script: Option<String>,
}

fn collect_tool_inventory(request: &NativeNodeRequest<'_, '_>) -> Vec<(String, ArtifactRef)> {
    let mut tools = Vec::new();
    for role in [
        "tcc",
        "tcc-selfhost",
        "tcc-0.9.26",
        "ar",
        "as",
        "ld",
        "nm",
        "objcopy",
        "objdump",
        "ranlib",
        "readelf",
        "strip",
    ] {
        if let Some(image) = request.request.predecessor_exports.get(&format!("stagex-provider-publication:{role}")) {
            inventory_add(&mut tools, role, image);
            inventory_add(&mut tools, &format!("x86_64-linux-musl-{role}"), image);
        }
    }
    for (key, image) in request.request.predecessor_exports {
        if let Some(path) = key.strip_prefix("stagex-transition:member:")
            && path.contains("/bin/")
        {
            inventory_add(&mut tools, path.rsplit('/').next().unwrap_or(path), image);
        }
    }
    if let Some(image) = request.request.predecessor_exports.get("stagex-transition:phase-tool:tcc-musl-v2") {
        inventory_add(&mut tools, "tcc", image);
        inventory_add(&mut tools, "x86_64-linux-musl-tcc", image);
    }
    if let Some(image) = request.request.predecessor_exports.get("stagex-transition:phase-tool:binutils-ld") {
        inventory_add(&mut tools, "ld", image);
        inventory_add(&mut tools, "x86_64-linux-musl-ld", image);
    }
    for program in request.dependencies.values() {
        for members in program.members.values() {
            for (path, image) in members {
                if installed_image(path) {
                    inventory_add(&mut tools, path.rsplit('/').next().unwrap_or(path), image);
                }
            }
        }
        for (name, image) in &program.phase_tools {
            if !name.ends_with("root")
                && !name.ends_with("catalog")
                && !name.ends_with("source")
                && !name.ends_with("runtime")
            {
                inventory_add(&mut tools, name.rsplit('/').next().unwrap_or(name), image);
            }
        }
    }
    tools
}

type LiteralRuntimeBindings = (BTreeMap<String, ArtifactRef>, BTreeMap<String, String>);

fn bind_literal_runtimes(
    request: &NativeNodeRequest<'_, '_>,
    additional_tools: BTreeMap<String, ArtifactRef>,
    tools: &mut Vec<(String, ArtifactRef)>,
) -> Result<LiteralRuntimeBindings, RunError> {
    let prefix = &request.request.proof.logical_store_prefix;
    let literals = request
        .node
        .derivation
        .input_sources
        .iter()
        .map(|path| path.to_absolute_path_with_prefix(prefix))
        .collect::<std::collections::BTreeSet<_>>();
    let max_additional = additional_tools.len();
    let mut literal_roots = BTreeMap::new();
    for (name, reference) in additional_tools {
        if name.starts_with('/') {
            if !literals.contains(&name) {
                return Err(fail(format!("explicit literal runtime is not an original input source {name}")));
            }
            if literal_roots.len() >= max_additional {
                return Err(fail("literal runtime overrides exceeded additional tool count"));
            }
            literal_roots.insert(name, reference);
        } else {
            inventory_add(tools, &name, &reference);
        }
    }
    let max_literals = literals.len();
    let mut command_inputs = BTreeMap::new();
    let mut runtime_mounts = BTreeMap::new();
    for logical in literals {
        let reference = if let Some(reference) = literal_roots.remove(&logical) {
            reference
        } else if logical.ends_with("-mantle-stagex-intermediate-provider") {
            request
                .request
                .predecessor_exports
                .get("stagex-provider-publication:stagex-provider")
                .cloned()
                .ok_or_else(|| fail("missing exact freshly source-built StageX provider tree"))?
        } else if logical.ends_with("-mantle-stagex-transition") {
            request
                .request
                .predecessor_exports
                .get("stagex-transition:stagex-transition")
                .cloned()
                .ok_or_else(|| fail("missing exact freshly source-built StageX transition tree"))?
        } else {
            return Err(fail(format!(
                "original literal input source requires its exact constructed runtime tree {logical}"
            )));
        };
        let name = format!("literal-runtime-{}", runtime_mounts.len());
        if command_inputs.len() >= max_literals {
            return Err(fail("literal runtime inputs exceeded input source count"));
        }
        if runtime_mounts.len() >= max_literals {
            return Err(fail("literal runtime mounts exceeded input source count"));
        }
        command_inputs.insert(name.clone(), reference);
        runtime_mounts.insert(logical, name);
    }
    Ok((command_inputs, runtime_mounts))
}

const BUSYBOX_APPLETS: &str = "awk basename cat chmod cmp comm cp cut date dd dirname echo env expr false find grep egrep fgrep head hostname id install ln ls mkdir mktemp mv od paste printenv printf pwd readlink realpath rm rmdir sed sh sleep sort split tail tee test [ [[ touch tr true uname uniq wc which whoami timeout xargs";

fn resolve_bootstrap_busybox(
    request: &NativeNodeRequest<'_, '_>,
    preparation: &mut SourceRecipe,
    bootstrap: super::bootstrap::BootstrapTools<'_>,
    files: &mut BTreeMap<String, String>,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let inherited = request.dependencies.values().find_map(|program| {
        Some((
            program.phase_tools.get("bootstrap.busybox")?.clone(),
            program.phase_tools.get("bootstrap.busybox-root")?.clone(),
        ))
    });
    if let Some(inherited) = inherited {
        return Ok(inherited);
    }
    super::bootstrap::append(request, preparation, bootstrap, files)
}

struct SetupHelpers {
    preparation: SourceRecipe,
    files: BTreeMap<String, String>,
    controller: ArtifactRef,
    projector: ArtifactRef,
}

fn compile_setup_helpers(
    request: &NativeNodeRequest<'_, '_>,
    spec: &mut OriginalNodeSpec<'_, '_>,
) -> Result<SetupHelpers, RunError> {
    let id = format!("{}.host.setup", request.id);
    let mut preparation = SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: STAGE.into(),
        preparation: RecipePreparation {
            tool: "native original node source setup".into(),
            provenance:
                "real predecessor TCC compiling shared original source interpreter and transparent source projector"
                    .into(),
        },
        steps: std::mem::take(&mut spec.steps),
        timeout_groups: std::mem::take(&mut spec.timeout_groups),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
    };
    let controller_member = format!("source-built/native/{id}-controller.c");
    let projector_member = format!("source-built/native/{id}-projector.c");
    let controller_source = super::controller_source(spec.extensions)?;
    let mut files = BTreeMap::from([
        (controller_member.clone(), controller_source),
        (projector_member.clone(), include_str!("source_built_native_programs_host_transform.c").into()),
    ]);
    files.extend(std::mem::take(&mut spec.source_files));
    let controller = crate::source_built_native_programs::append_stagex_c_helper(
        request.request,
        &mut preparation,
        &format!("{id}.controller"),
        &controller_member,
    )?;
    let projector = crate::source_built_native_programs::append_stagex_c_helper(
        request.request,
        &mut preparation,
        &format!("{id}.projector"),
        &projector_member,
    )?;
    Ok(SetupHelpers {
        preparation,
        files,
        controller,
        projector,
    })
}

pub(crate) fn original_node(
    request: &NativeNodeRequest<'_, '_>,
    mut spec: OriginalNodeSpec<'_, '_>,
) -> Result<NativeNodeProgram, RunError> {
    let mut setup = compile_setup_helpers(request, &mut spec)?;
    let mut tools = collect_tool_inventory(request);
    let (mut command_inputs, mut runtime_mounts) = bind_literal_runtimes(request, spec.additional_tools, &mut tools)?;
    if tools.is_empty() {
        return Err(fail("original node has no individually source-built command images"));
    }
    let (bootstrap_image, bootstrap_root) = resolve_bootstrap_busybox(
        request,
        &mut setup.preparation,
        super::bootstrap::BootstrapTools {
            controller: &setup.controller,
            projector: &setup.projector,
            tools: &tools,
        },
        &mut setup.files,
    )?;
    inventory_add(&mut tools, "busybox", &bootstrap_image);
    for name in BUSYBOX_APPLETS.split_whitespace() {
        inventory_add(&mut tools, name, &bootstrap_image);
    }
    command_inputs.insert("bootstrap-busybox-root".into(), bootstrap_root.clone());
    runtime_mounts.insert("/bin".into(), "bootstrap-busybox-root".into());
    let remaining = crate::source_built_recipe::STEP_COUNT_MAX
        .checked_sub(setup.preparation.steps.len())
        .ok_or_else(|| fail("native preparation exceeds admitted declaration capacity"))?;
    let commands_max = crate::source_built_recipe::controller::reserve_native_commands(
        request.reservations,
        &format!("{}.host.original.controller", request.id),
        request.native_source_files,
        remaining,
    )?;
    let mut program = lower_original_shell_node(request, OriginalShellNode {
        namespace: String::new(),
        script: spec.script,
        controller: setup.controller,
        projector: setup.projector,
        tools,
        command_inputs,
        runtime_mounts,
        source_overrides: spec.source_overrides,
        members: spec.installed_members,
        phase_members: spec.phase_members,
        steps: setup.preparation.steps,
        timeout_groups: setup.preparation.timeout_groups,
        files: setup.files,
        commands_max,
    })?;
    program.phase_tools.insert("bootstrap.busybox".into(), bootstrap_image);
    program.phase_tools.insert("bootstrap.busybox-root".into(), bootstrap_root);
    Ok(program)
}
