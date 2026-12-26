//! Original early GNU source phases and explicitly bound StageX adapters.
//!
//! Original configure/build scripts expand through the shared source controller;
//! GCC4 specs and collect2 select individual real phase commands. StageX adapters
//! verify raw installed members; Make additionally binds its declared real
//! phase-runtime variant instead of claiming byte identity with raw Make.
use std::collections::BTreeMap;

use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_mantle_programs::input;
use crate::source_built_mantle_programs::output as output_member;
use crate::source_built_mantle_programs::output_root as output;
use crate::source_built_mantle_programs::prefixed;
use crate::source_built_native_programs::NativeNodeProgram;
use crate::source_built_native_programs::NativeNodeRequest;
use crate::source_built_native_programs::RECORD_IDENTITY;
use crate::source_built_native_programs::STAGE;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::WordPart;

#[path = "source_built_native_programs_early_gnu_link_seams.rs"]
mod link_seams;
pub(crate) use link_seams::Gcc4LinkSeam;
pub(crate) use link_seams::Gcc4LinkSeamInvocation;
pub(crate) use link_seams::append_gcc4_link_seam;
#[path = "source_built_native_programs_early_gnu_generator_base.rs"]
mod generator_base;
#[path = "source_built_native_programs_early_gnu_originals.rs"]
mod originals;
#[path = "source_built_native_programs_early_gnu_perl_child.rs"]
mod perl_child;
pub(crate) use perl_child::append_perl_process_source;
#[path = "source_built_native_programs_early_gnu_tcc.rs"]
mod tcc;

const MEMBER_PREFIX: &str = "stagex-transition:member:";
const ADAPTER_MEMBER: &str = "source-built/native/early-gnu-adapter.c";
const FILE_MAX: u64 = 64 * 1024 * 1024;

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("original early native GNU lowering: {}", message.into()))
}
fn literal(text: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::LiteralData { text: text.into() }],
    }
}
fn flag(prefix: &str, name: &str, path: &str) -> RecipeWord {
    prefixed(prefix, input(name, path))
}
fn bounded(kind: ArtifactKind, bytes_max: u64) -> RecipeOutput {
    RecipeOutput { kind, bytes_max }
}
fn produced(id: &str, name: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{STAGE}/{id}"),
        output_id: name.into(),
    }
}
fn predecessor(request: &NativeNodeRequest<'_, '_>, key: &str) -> Result<ArtifactRef, RunError> {
    match request.request.predecessor_exports.get(key) {
        Some(reference @ ArtifactRef::Produced { .. }) => Ok(reference.clone()),
        Some(_) => Err(error(format!("predecessor {key} is not an individual Produced artifact"))),
        None => Err(error(format!("missing exact predecessor export {key}"))),
    }
}
pub(super) struct ExecSpec {
    pub(super) id: String,
    pub(super) executable: ArtifactRef,
    pub(super) inputs: BTreeMap<String, ArtifactRef>,
    pub(super) arguments: Vec<RecipeWord>,
    pub(super) kind: ArtifactKind,
}

fn exec(program: &mut NativeNodeProgram, spec: ExecSpec) -> ArtifactRef {
    let mut inputs = spec.inputs;
    inputs.insert("executable".into(), spec.executable);
    let result = produced(&spec.id, "result");
    program.steps.push(RecipeStep {
        id: spec.id,
        inputs,
        outputs: BTreeMap::from([
            ("result".into(), bounded(spec.kind, FILE_MAX)),
            ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "executable".into(),
            arguments: spec.arguments,
            environment: BTreeMap::new(),
            invocation_input: None,
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            guard: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
        },
    });
    result
}
fn c_helper(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    member: &str,
    source: &str,
    suffix: &str,
) -> Result<ArtifactRef, RunError> {
    program.files.insert(member.into(), source.into());
    let source = ArtifactRef::ManifestSource {
        role: SourceAuthorityRole::NativeSourceBundle,
        record_identity: RECORD_IDENTITY.into(),
        member: member.into(),
    };
    let inputs = BTreeMap::from([
        ("source".into(), source),
        ("headers".into(), predecessor(request, "stagex-provider-publication:musl.headers")?),
        ("libraries".into(), predecessor(request, "stagex-provider-publication:musl.libraries")?),
        ("runtime".into(), predecessor(request, "stagex-provider-publication:tcc.runtime")?),
    ]);
    let args = vec![
        flag("-B", "runtime", ""),
        literal("-nostdinc"),
        flag("-I", "runtime", "include"),
        flag("-I", "headers", ""),
        literal("-nostdlib"),
        literal("-static"),
        input("libraries", "crt1.o"),
        input("libraries", "crti.o"),
        input("source", ""),
        input("libraries", "libc.a"),
        input("runtime", "libtcc1.a"),
        input("libraries", "crtn.o"),
        literal("-o"),
        output("result"),
    ];
    Ok(exec(program, ExecSpec {
        id: format!("{}.{suffix}", request.id),
        executable: predecessor(request, "stagex-provider-publication:tcc")?,
        inputs,
        arguments: args,
        kind: ArtifactKind::Executable,
    }))
}

/// Transform the authenticated original collect2 source. This is only source
/// authoring: the caller must still compile the real collect2 translation unit,
/// link its original dependencies and use its query output for the linker phase.
pub(crate) fn append_collect2_phase_source(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    phase: &str,
    original: ArtifactRef,
    member: &str,
) -> Result<ArtifactRef, RunError> {
    crate::source_built_recipe::relative(phase, false)?;
    crate::source_built_recipe::relative(member, true)?;
    if !matches!(original, ArtifactRef::Produced { .. }) {
        return Err(error("original GCC4 collect2 must come from its authenticated source-materialization producer"));
    }
    const PATCH_MEMBER: &str = "source-built/native/early-gnu-collect2-patch.c";
    const HEADER_MEMBER: &str = "source-built/native/early-gnu-collect2-phase.inc";
    program.files.insert(
        HEADER_MEMBER.into(),
        include_str!("source_built_native_programs_early_gnu_collect2_phase.inc").into(),
    );
    let manifest = |member: &str| ArtifactRef::ManifestSource {
        role: SourceAuthorityRole::NativeSourceBundle,
        record_identity: RECORD_IDENTITY.into(),
        member: member.into(),
    };
    const KEY: &str = "gcc4-collect2-source-tool";
    let helper = if let Some(reference) = program.phase_tools.get(KEY) {
        reference.clone()
    } else {
        let helper = c_helper(
            request,
            program,
            PATCH_MEMBER,
            include_str!("source_built_native_programs_early_gnu_collect2_patch.c"),
            "gcc4-collect2-source-tool",
        )?;
        program.phase_tools.insert(KEY.into(), helper.clone());
        helper
    };
    Ok(exec(program, ExecSpec {
        id: format!("{}.gcc4-{phase}-collect2-source", request.id),
        executable: helper,
        inputs: BTreeMap::from([
            ("original".into(), original),
            ("phase-source".into(), manifest(HEADER_MEMBER)),
        ]),
        arguments: vec![input("original", member), input("phase-source", ""), output("result")],
        kind: ArtifactKind::Text,
    }))
}

/// GCC4 does not print its derived child environment under -###. Observe the
/// actual original build_search_list/set_collect_gcc_options results only in
/// that existing no-child mode, so the common phase scheduler can transfer
/// ordered metadata rather than invent compiler search paths or option flags.
pub(crate) fn append_gcc4_query_source(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    phase: &str,
    original: ArtifactRef,
    member: &str,
) -> Result<ArtifactRef, RunError> {
    crate::source_built_recipe::relative(phase, false)?;
    crate::source_built_recipe::relative(member, true)?;
    if !matches!(original, ArtifactRef::Produced { .. }) {
        return Err(error("original GCC4 query driver must come from its actual source producer"));
    }
    const KEY: &str = "gcc4-query-source-tool";
    const MEMBER: &str = "source-built/native/early-gnu-gcc4-query-patch.c";
    let helper = if let Some(reference) = program.phase_tools.get(KEY) {
        reference.clone()
    } else {
        let helper = c_helper(
            request,
            program,
            MEMBER,
            include_str!("source_built_native_programs_early_gnu_gcc4_query_patch.c"),
            "gcc4-query-source-tool",
        )?;
        program.phase_tools.insert(KEY.into(), helper.clone());
        helper
    };
    Ok(exec(program, ExecSpec {
        id: format!("{}.gcc4-{phase}-query-source", request.id),
        executable: helper,
        inputs: BTreeMap::from([("original".into(), original)]),
        arguments: vec![input("original", member), output("result")],
        kind: ArtifactKind::Text,
    }))
}

/// Retain the complete authenticated original source tree while installing
/// both query-only source seams. Original configure/Make/recipe preparation
/// still runs over this tree; no generated provider output is substituted.
pub(crate) fn append_gcc4_phase_ready_source(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    phase: &str,
    original: ArtifactRef,
    root: &str,
) -> Result<ArtifactRef, RunError> {
    crate::source_built_recipe::relative(root, true)?;
    let member = |path: &str| {
        if root.is_empty() {
            path.into()
        } else {
            format!("{root}/{path}")
        }
    };
    let driver_member = member("gcc/gcc.c");
    let collect_member = member("gcc/collect2.c");
    let driver = append_gcc4_query_source(request, program, phase, original.clone(), &driver_member)?;
    let collect = append_collect2_phase_source(request, program, phase, original.clone(), &collect_member)?;
    let cp = predecessor(request, "stagex-transition:member:coreutils-stage/runtime/output/bin/cp")?;
    let mut state = original;
    for (name, data, path) in [("driver", driver, driver_member), ("collect2", collect, collect_member)] {
        let id = format!("{}.gcc4-{phase}-install-{name}-query-source", request.id);
        program.steps.push(RecipeStep {
            id: id.clone(),
            inputs: BTreeMap::from([
                ("cp".into(), cp.clone()),
                ("source".into(), data),
                ("prior".into(), state),
            ]),
            outputs: BTreeMap::from([
                ("result".into(), bounded(ArtifactKind::Tree, request.request.proof.resource_bounds.disk_bytes_max)),
                ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ]),
            operation: RecipeOperation::Exec {
                executable_input: "cp".into(),
                arguments: vec![input("source", ""), output_member("result", path)],
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: Some("result".into()),
                output_seeds: BTreeMap::from([("result".into(), "prior".into())]),
                guard: None,
                stdin_input: None,
                merge_stderr: false,
                invocation_input: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
                command_state: None,
            },
        });
        state = produced(&id, "result");
    }
    Ok(state)
}

fn append_canonical_provider_copy(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
) -> Result<(), RunError> {
    // The shell-stage contract names the normalized provider tree
    // `full-source-native-provider`, not the derivation's generic `out`.
    let out = program.outputs.get("out").cloned().ok_or_else(|| error("provider out is absent"))?;
    let copy = predecessor(request, "stagex-transition:member:coreutils-stage/runtime/output/bin/cp")?;
    let id = format!("{}.canonical-provider", request.id);
    program.steps.push(RecipeStep {
        id: id.clone(),
        inputs: BTreeMap::from([("copy".into(), copy), ("source".into(), out)]),
        outputs: BTreeMap::from([
            (STAGE.into(), bounded(ArtifactKind::Tree, request.request.proof.resource_bounds.disk_bytes_max)),
            ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "copy".into(),
            arguments: vec![literal("-R"), literal("."), output(STAGE)],
            environment: BTreeMap::new(),
            invocation_input: None,
            runtime_mounts: BTreeMap::new(),
            cwd_input: Some("source".into()),
            cwd_output: None,
            stdin_input: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            guard: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
        },
    });
    program.outputs.insert("out".into(), produced(&id, STAGE));
    Ok(())
}

/// Author the normalized full-source seed provider from its original shell
/// recipe. Consumers require the raw compiler, assembler, linker and runtime
/// members; the recipe itself copies and normalizes them under `$out`.
fn provider(request: &NativeNodeRequest<'_, '_>) -> Result<NativeNodeProgram, RunError> {
    const EXECUTABLES: &[&str] = &[
        "bin/gcc.real",
        "bin/g++.real",
        "bin/as",
        "bin/ld",
        "bin/ar",
        "bin/nm",
        "bin/ranlib",
        "bin/objcopy",
        "bin/strip",
        "bin/readelf",
        "libexec/gcc/x86_64-unknown-linux-musl/10.5.0/cc1",
        "libexec/gcc/x86_64-unknown-linux-musl/10.5.0/cc1plus",
        "libexec/gcc/x86_64-unknown-linux-musl/10.5.0/collect2",
        "x86_64-linux-musl/lib/ld-musl-x86_64.so.1",
        "x86_64-linux-musl/lib/libgcc_s.so.1",
    ];
    const ARCHIVES: &[&str] = &[
        "x86_64-linux-musl/lib/libc.a",
        "x86_64-linux-musl/lib/libgcc.a",
        "x86_64-linux-musl/lib/libgcc_eh.a",
        "x86_64-linux-musl/lib/libstdc++.a",
    ];
    let callbacks = crate::source_built_native_programs::final_gnu::controller_source(request)?;
    let mut installed: BTreeMap<String, ArtifactKind> = EXECUTABLES
        .iter()
        .map(|path| ((*path).to_string(), ArtifactKind::Executable))
        .chain(ARCHIVES.iter().map(|path| ((*path).to_string(), ArtifactKind::Archive)))
        .collect();
    installed.insert("x86_64-linux-musl/lib/libc.so".to_string(), ArtifactKind::Text);
    let members = BTreeMap::from([("out".to_string(), installed)]);
    let hooks = [crate::source_built_native_programs::final_gnu::controller_hooks(
        &callbacks,
    )];
    let mut program = crate::source_built_native_programs::host::original_node(
        request,
        crate::source_built_native_programs::host::OriginalNodeSpec {
            installed_members: members,
            extensions: &hooks,
            ..crate::source_built_native_programs::host::OriginalNodeSpec::default()
        },
    )?;
    append_canonical_provider_copy(request, &mut program)?;
    Ok(program)
}

fn verify_transition_adapter_edge(request: &NativeNodeRequest<'_, '_>) -> Result<(), RunError> {
    // A literal StorePath imports an Input::Source, not a native derivation.
    // Bind the freshly executed transition export only after matching that
    // original source edge; the logical path itself authorizes no bytes.
    let mut originals = include_str!("../bootstrap/stagex-transition-proof-input.ncl")
        .lines()
        .filter(|line| line.starts_with('"'));
    let original = originals
        .next()
        .and_then(|line| line.split('"').nth(1))
        .ok_or_else(|| error("original transition proof input has no literal StorePath"))?;
    if originals.next().is_some() {
        return Err(error("original transition proof input has ambiguous literal StorePaths"));
    }
    let basename = original.rsplit('/').next().ok_or_else(|| error("invalid original transition StorePath"))?;
    let expected = format!("{}/{basename}", request.request.proof.logical_store_prefix.trim_end_matches('/'));
    if !request.dependencies.is_empty()
        || !request.node.derivation.input_derivations.is_empty()
        || request.node.derivation.input_sources.len() != 1
        || request
            .node
            .derivation
            .input_sources
            .iter()
            .next()
            .map(|path| path.to_absolute_path_with_prefix(&request.request.proof.logical_store_prefix))
            .as_deref()
            != Some(expected.as_str())
    {
        return Err(error("StageX compatibility adapter must retain exactly its original transition source edge"));
    }
    Ok(())
}

fn select_adapter_members(
    request: &NativeNodeRequest<'_, '_>,
    is_stage0: bool,
) -> Result<BTreeMap<String, (String, ArtifactRef)>, RunError> {
    let runtime_prefix = if is_stage0 {
        "coreutils-stage/runtime/output/bin/"
    } else {
        "make-stage/runtime/output/"
    };
    let max_selected = request.request.predecessor_exports.len();
    let mut selected = BTreeMap::<String, (String, ArtifactRef)>::new();
    for (key, reference) in request.request.predecessor_exports {
        let Some(path) = key.strip_prefix(MEMBER_PREFIX) else {
            continue;
        };
        let Some(relative) = path.strip_prefix(runtime_prefix) else {
            continue;
        };
        crate::source_built_recipe::relative(relative, false)?;
        if is_stage0 && relative.contains('/') {
            return Err(error("unexpected nested executable in original coreutils bin"));
        }
        if !matches!(reference, ArtifactRef::Produced { .. }) {
            return Err(error(format!("non-Produced installed transition member {path}")));
        }
        let installed = if is_stage0 {
            format!("bin/{relative}")
        } else {
            relative.into()
        };
        if selected.len() >= max_selected {
            return Err(error("selected adapter members exceeded predecessor export bound"));
        }
        selected.insert(installed, (path.into(), reference.clone()));
    }
    if is_stage0 {
        let path = "bash-full-stage/runtime/output/bin/bash-full";
        let bash = predecessor(request, &format!("{MEMBER_PREFIX}{path}"))?;
        selected.insert("bin/sh".into(), (path.into(), bash.clone()));
        selected.insert("bin/bash".into(), (path.into(), bash));
    }
    let required = if is_stage0 { "bin/cp" } else { "bin/make" };
    if !selected.contains_key(required) {
        return Err(error(format!("missing original installed member {required}")));
    }
    Ok(selected)
}

fn install_adapter_members(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    helper: &ArtifactRef,
    selected: BTreeMap<String, (String, ArtifactRef)>,
    is_stage0: bool,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let transition = predecessor(request, "stagex-transition:stagex-transition")?;
    let max_installed = selected.len();
    let mut installed = BTreeMap::new();
    for (ordinal, (destination, (source_path, reference))) in selected.into_iter().enumerate() {
        let is_executable = is_stage0 || destination.starts_with("bin/");
        let (inputs, args) = if !is_stage0 && destination == "bin/make" {
            let inputs = BTreeMap::from([
                ("member".into(), program.phase_tools["make"].clone()),
                ("phase-runtime".into(), predecessor(request, "stagex-provider-publication:phase-runtime")?),
                ("raw-member".into(), reference),
                ("transition".into(), transition.clone()),
            ]);
            let args = vec![
                input("member", ""),
                input("phase-runtime", "make-stage/runtime/output/bin/make"),
                output("result"),
                literal("phase-executable"),
                input("raw-member", ""),
                input("transition", &source_path),
            ];
            (inputs, args)
        } else {
            (BTreeMap::from([("member".into(), reference), ("transition".into(), transition.clone())]), vec![
                input("member", ""),
                input("transition", &source_path),
                output("result"),
                literal(if is_executable { "executable" } else { "data" }),
            ])
        };
        let result = exec(program, ExecSpec {
            id: format!("{}.install-{ordinal}", request.id),
            executable: helper.clone(),
            inputs,
            arguments: args,
            kind: if is_executable {
                ArtifactKind::Executable
            } else {
                ArtifactKind::Object
            },
        });
        if installed.len() >= max_installed {
            return Err(error("installed adapter members exceeded selection bound"));
        }
        installed.insert(destination, result);
    }
    Ok(installed)
}

fn assemble_adapter_tree(
    request: &NativeNodeRequest<'_, '_>,
    program: &mut NativeNodeProgram,
    installed: BTreeMap<String, ArtifactRef>,
) {
    let id = format!("{}.installed", request.id);
    let inputs: BTreeMap<String, ArtifactRef> = installed
        .values()
        .enumerate()
        .map(|(ordinal, reference)| (format!("member-{ordinal}"), reference.clone()))
        .collect();
    let entries: BTreeMap<String, String> = installed
        .keys()
        .enumerate()
        .map(|(ordinal, path)| (path.clone(), format!("member-{ordinal}")))
        .collect();
    program.steps.push(RecipeStep {
        id: id.clone(),
        inputs,
        outputs: BTreeMap::from([(
            "out".into(),
            bounded(ArtifactKind::Tree, request.request.proof.resource_bounds.disk_bytes_max),
        )]),
        operation: RecipeOperation::AssembleTree {
            output: "out".into(),
            entries,
        },
    });
    program.outputs.insert("out".into(), produced(&id, "out"));
    program.members.insert("out".into(), installed);
}

/// Expand original early GNU configure/build nodes, the generator bundle and
/// POSIX/Make adapters. Selection uses the evaluated original derivation name.
pub(crate) fn lower(request: &NativeNodeRequest<'_, '_>) -> Result<Option<NativeNodeProgram>, RunError> {
    if let Some(program) = originals::lower(request)? {
        return Ok(Some(program));
    }
    let name: Option<&[u8]> = request.node.derivation.environment.get("name").map(|value| value.as_ref());
    if name == Some(b"gcc-generator-base-v4".as_slice()) {
        return generator_base::lower(request).map(Some);
    }
    if name == Some(b"full-source-seed-toolchain".as_slice()) {
        return provider(request).map(Some);
    }
    let is_stage0 = match name {
        Some(b"stage0-posix") => true,
        Some(b"make-3.82-tcc") => false,
        _ => return Ok(None),
    };
    verify_transition_adapter_edge(request)?;
    let mut program = NativeNodeProgram {
        steps: Vec::new(),
        timeout_groups: Vec::new(),
        outputs: BTreeMap::new(),
        members: BTreeMap::new(),
        phase_tools: BTreeMap::new(),
        files: BTreeMap::new(),
    };
    if !is_stage0 {
        program
            .phase_tools
            .insert("make".into(), predecessor(request, "stagex-transition:phase-tool:make-3.82")?);
    }
    let helper = c_helper(
        request,
        &mut program,
        ADAPTER_MEMBER,
        include_str!("source_built_native_programs_early_gnu_adapter.c"),
        "adapter-build",
    )?;
    let selected = select_adapter_members(request, is_stage0)?;
    let installed = install_adapter_members(request, &mut program, &helper, selected, is_stage0)?;
    assemble_adapter_tree(request, &mut program, installed);
    Ok(Some(program))
}
