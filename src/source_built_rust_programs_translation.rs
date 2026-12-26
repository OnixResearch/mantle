//! Original mrustc C production, strict deferred-command decoding and native leaves.
//! mrustc's `.rlib` is an empty marker plus sibling `.hir` and `.rlib.o`, NOT
//! an ar archive. Keep those exact original names when assembling dependency trees.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::errors::RunError;
use crate::source_built_native_programs::phases::GccInvocation;
use crate::source_built_native_programs::phases::GccPhase;
use crate::source_built_native_programs::phases::GccResponseInvocation;
use crate::source_built_native_programs::phases::append_gcc_invocation;
use crate::source_built_native_programs::phases::append_gcc_response_phases;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeInvocation;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::RecipeWorkspaceMount;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;
use crate::source_built_recipe::relative;

#[path = "source_built_rust_programs_macros.rs"]
mod macros;

/// Compact declaration capacity is constant; reservations consume command turns,
/// never expanded recipe steps or a prediction of actual source expansions.
pub(crate) fn macro_reservation_slots_max(remaining_steps: usize) -> Result<u32, RunError> {
    if remaining_steps < macros::DECLARATION_STEPS_MAX {
        return Err(error("compact macro controller needs five fixed recipe declarations"));
    }
    let commands_max = crate::source_built_recipe::controller::CONTROLLER_COMMANDS_MAX;
    let slots = commands_max
        .checked_sub(1)
        .map(|count| count / 2)
        .filter(|count| *count != 0)
        .ok_or_else(|| error("no macro continuation fits the protected controller command ceiling"))?;
    Ok(slots)
}

pub(crate) const TRANSLATION_HELPER_SOURCE: &str = include_str!("source_built_rust_programs_translation.c");
const STAGE: &str = "full-source-rust-provider";
const MAX: u64 = 2 * 1024 * 1024 * 1024;
const GCC_TARGET: &str = "x86_64-unknown-linux-musl";
const GCC_VERSION: &str = "10.5.0";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranslationKind {
    Rlib,
    Bin,
    ProcMacro,
    BuildScript,
}
impl TranslationKind {
    fn name(self) -> &'static str {
        match self {
            Self::Rlib => "rlib",
            Self::Bin => "bin",
            Self::ProcMacro => "proc-macro",
            Self::BuildScript => "build-script",
        }
    }
    fn metadata(self) -> bool {
        matches!(self, Self::Rlib | Self::ProcMacro)
    }
}

/// One original crate translation, not a minicargo process or emitted shell.
/// `arguments` are the source-selected mrustc arguments excluding `-o` and
/// `-C emit-build-command=...`; this author adds those exact deferred controls.
/// All dependency trees retain their original `.rlib/.hir/.o` sibling names.
/// `filename` is one basename, including the original crate suffix/extension.
/// `helper` is an exact Produced compilation of TRANSLATION_HELPER_SOURCE.
/// Original compiler flags and link constituents come only from mrustc output.
pub(crate) struct TranslationInvocation {
    pub id: String,
    pub mrustc: ArtifactRef,
    pub helper: ArtifactRef,
    pub native_runtime: ArtifactRef,
    pub native_controller: ArtifactRef,
    pub native_wrapper_path: String,
    pub logical_output: String,
    pub native_commands_max: usize,
    pub inputs: BTreeMap<String, ArtifactRef>,
    pub arguments: Vec<RecipeWord>,
    pub environment: BTreeMap<String, RecipeWord>,
    pub runtime_mounts: BTreeMap<String, String>,
    pub generated: BTreeMap<String, ArtifactRef>,
    pub cwd_input: Option<String>,
    pub filename: String,
    pub kind: TranslationKind,
    /// Frames decoded from actual preceding build-script stdout. The source
    /// compiler loads them at process entry before parsing arguments or env!.
    pub metadata_arguments: Option<RecipeWord>,
    pub metadata_environment: Option<RecipeWord>,
    /// Source-produced I/O controller, required only for actual proc-macro deps.
    pub macro_helper: Option<ArtifactRef>,
    pub proc_macro_executables: BTreeMap<String, ArtifactRef>,
    /// Authored continuation ceiling; exhaustion is an explicit proof failure.
    pub proc_macro_slots: usize,
}
pub(crate) use super::patches::Fragment;
fn error(s: impl Into<String>) -> RunError {
    RunError::Build(format!("mrustc translation authoring: {}", s.into()))
}
fn lit(s: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: s.into() }],
    }
}
fn input(n: &str, p: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: n.into(),
            path: p.into(),
        }],
    }
}
fn output(n: &str, p: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: n.into(),
            path: p.into(),
        }],
    }
}
fn text_input(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::TextInput { name: name.into() }],
    }
}
fn source_data(program: &mut SourceRecipe, id: &str, text: String) -> ArtifactRef {
    program.steps.push(RecipeStep {
        id: id.into(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("data".into(), artifact(ArtifactKind::Text))]),
        operation: RecipeOperation::WriteText {
            output: "data".into(),
            text,
        },
    });
    product(&program.stage_id, id, "data")
}
fn attached(prefix: &str, n: &str, p: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: prefix.into() }, WordPart::Input {
            name: n.into(),
            path: p.into(),
        }],
    }
}
fn product(stage_id: &str, id: &str, n: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{stage_id}/{id}"),
        output_id: n.into(),
    }
}
fn produced(r: &ArtifactRef) -> Result<(), RunError> {
    if matches!(r, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("native tools and generated files must have exact Produced authority"))
    }
}
fn artifact(k: ArtifactKind) -> RecipeOutput {
    RecipeOutput {
        kind: k,
        bytes_max: MAX,
    }
}
fn logs() -> BTreeMap<String, RecipeOutput> {
    BTreeMap::from([
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 16 * 1024 * 1024,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 16 * 1024 * 1024,
        }),
    ])
}
fn outputs(n: &str, k: ArtifactKind) -> BTreeMap<String, RecipeOutput> {
    let mut o = logs();
    o.insert(n.into(), artifact(k));
    o
}
fn insert(m: &mut BTreeMap<String, ArtifactRef>, n: &str, r: ArtifactRef) -> Result<(), RunError> {
    if let Some(prior) = m.get(n) {
        if prior == &r {
            return Ok(());
        }
        return Err(error(format!("reserved input {n}")));
    }
    m.insert(n.into(), r);
    Ok(())
}
fn predecessor(request: &AuthoringRequest<'_>, n: &str) -> Result<ArtifactRef, RunError> {
    let r = request
        .predecessor_exports
        .get(&format!("full-source-native-provider:{n}"))
        .ok_or_else(|| error(format!("missing native export {n}")))?
        .clone();
    produced(&r)?;
    Ok(r)
}
const MAX_CAPTURED_TMP_ENTRIES: usize = 4_096;
const MAX_USED_INPUTS: usize = 4_096;

pub(crate) fn captured_tmp(
    program: &mut SourceRecipe,
    id: &str,
    generated: &BTreeMap<String, ArtifactRef>,
    disk: u64,
) -> Result<Option<ArtifactRef>, RunError> {
    if generated.is_empty() {
        return Ok(None);
    }
    let mut inputs = BTreeMap::new();
    let mut entries = BTreeMap::new();
    for (index, (logical, reference)) in generated.iter().enumerate() {
        produced(reference)?;
        let path = logical
            .strip_prefix("/tmp/")
            .ok_or_else(|| error("captured generated output is outside the original tmp workspace"))?;
        relative(path, false)?;
        if inputs.len() >= MAX_CAPTURED_TMP_ENTRIES || entries.len() >= MAX_CAPTURED_TMP_ENTRIES {
            return Err(error("captured tmp entry limit exceeded"));
        }
        let alias = format!("root-{index}");
        inputs.insert(alias.clone(), reference.clone());
        entries.insert(path.to_string(), alias);
    }
    let id = format!("{id}.captured-tmp");
    program.steps.push(RecipeStep {
        id: id.clone(),
        inputs,
        outputs: BTreeMap::from([("tree".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: disk,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries,
        },
    });
    Ok(Some(product(&program.stage_id, &id, "tree")))
}
fn rebind_tmp_workspace(word: &mut RecipeWord) -> Result<(), RunError> {
    for part in &mut word.parts {
        let WordPart::Workspace { mount, path } = part else {
            continue;
        };
        let Some(member) = mount.strip_prefix("/tmp/") else {
            continue;
        };
        relative(member, false)?;
        relative(path, true)?;
        let mut member = std::mem::replace(mount, "/tmp".into());
        drop(member.drain(.."/tmp/".len()));
        if !path.is_empty() {
            member.push('/');
            member.push_str(path);
        }
        *path = member;
        debug_assert_eq!(mount.as_str(), "/tmp");
        debug_assert!(!path.starts_with('/'));
    }
    Ok(())
}

fn append_tmp_invocation_step(
    program: &mut SourceRecipe,
    step_id: &str,
    invocation: &RecipeInvocation,
) -> Result<ArtifactRef, RunError> {
    let frame_id = format!("{step_id}.workspace-invocation");
    let text = serde_json::to_string(invocation).map_err(|e| error(format!("captured tmp invocation: {e}")))?;
    let bytes_max = u64::try_from(text.len()).map_err(|_| error("captured tmp invocation exceeds u64"))?;
    program.steps.push(RecipeStep {
        id: frame_id.clone(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("invocation".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max,
        })]),
        operation: RecipeOperation::WriteText {
            output: "invocation".into(),
            text,
        },
    });
    Ok(product(&program.stage_id, &frame_id, "invocation"))
}

fn retain_used_tmp_inputs(step: &mut RecipeStep, invocation: &RecipeInvocation) -> Result<(), RunError> {
    let RecipeOperation::Exec {
        executable_input,
        runtime_mounts,
        output_seeds,
        command_state,
        guard,
        stdin_input,
        ..
    } = &step.operation
    else {
        return Err(error("captured tmp requires an executable leaf"));
    };
    let mut used = BTreeSet::from([executable_input.clone(), "workspace-invocation".into()]);
    used.extend(runtime_mounts.values().cloned());
    used.extend(output_seeds.values().cloned());
    used.extend(stdin_input.iter().cloned());
    if let Some(state) = command_state {
        used.extend(state.prior_times_input.iter().cloned());
    }
    if let Some(guard) = guard {
        used.extend(guard.conditions.iter().map(|condition| condition.status_input.clone()));
    }
    for word in invocation.arguments.iter().chain(invocation.environment.values()).chain(invocation.cwd.iter()) {
        for part in &word.parts {
            match part {
                WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => {
                    if used.len() >= MAX_USED_INPUTS {
                        return Err(error("captured tmp input reference limit exceeded"));
                    }
                    used.insert(name.clone());
                }
                WordPart::Literal { .. }
                | WordPart::LiteralData { .. }
                | WordPart::Output { .. }
                | WordPart::Runtime { .. }
                | WordPart::Workspace { .. }
                | WordPart::CwdRelative { .. }
                | WordPart::DirectorySeparator {} => {}
            }
        }
    }
    step.inputs.retain(|name, _| used.contains(name));
    Ok(())
}

pub(crate) fn bind_tmp_step(
    program: &mut SourceRecipe,
    mut step: RecipeStep,
    tmp: ArtifactRef,
    disk: u64,
) -> Result<RecipeStep, RunError> {
    produced(&tmp)?;
    let RecipeOperation::Exec {
        arguments,
        environment,
        invocation_input,
        cwd_input,
        cwd_output,
        output_seeds,
        ..
    } = &mut step.operation
    else {
        return Err(error("captured tmp requires an executable leaf"));
    };
    if invocation_input.is_some() {
        return Err(error("captured tmp binding requires the original typed static invocation"));
    }
    let cwd = match (cwd_input.take(), cwd_output.take()) {
        (Some(name), None) => Some(input(&name, "")),
        (None, Some(name)) => Some(output(&name, "")),
        (None, None) => None,
        (Some(_), Some(_)) => return Err(error("captured tmp command has conflicting cwd roots")),
    };
    // Captured descendants share the one writable /tmp Tree. Keep the original
    // virtual pathname while making each typed operand name that exact scope.
    for word in arguments.iter_mut().chain(environment.values_mut()) {
        rebind_tmp_workspace(word)?;
    }
    let invocation = RecipeInvocation {
        arguments: std::mem::take(arguments),
        environment: std::mem::take(environment),
        cwd,
        argv0: None,
        executable_path: None,
        workspace_mounts: BTreeMap::from([("/tmp".into(), RecipeWorkspaceMount {
            output: "generated-tmp".into(),
            path: String::new(),
        })]),
        readonly_input_roots: Vec::new(),
        process_attributes: None,
        descriptors: None,
    };
    insert(&mut step.inputs, "generated-tmp-seed", tmp)?;
    if step
        .outputs
        .insert("generated-tmp".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: disk,
        })
        .is_some()
        || output_seeds.insert("generated-tmp".into(), "generated-tmp-seed".into()).is_some()
    {
        return Err(error("captured tmp output shadows an existing command output"));
    }
    let frame = append_tmp_invocation_step(program, &step.id, &invocation)?;
    insert(&mut step.inputs, "workspace-invocation", frame)?;
    *invocation_input = Some("workspace-invocation".into());
    retain_used_tmp_inputs(&mut step, &invocation)?;
    Ok(step)
}

pub(crate) fn sdk_arguments(cxx: bool, runtime: bool) -> Vec<RecipeWord> {
    let mut arguments = vec![
        attached("-B", "phase-tools", ""),
        attached("-B", "native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}")),
        attached("--sysroot=", "native-sysroot", "x86_64-linux-musl"),
        lit("-isystem"),
        input("native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}/include")),
        attached("-L", "native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}")),
    ];
    if runtime {
        arguments.extend([
            attached("-B", "rust-runtime", ""),
            attached("-L", "rust-runtime", ""),
            RecipeWord {
                parts: vec![
                    WordPart::Literal {
                        text: "-Wl,-dynamic-linker,".into(),
                    },
                    WordPart::Runtime {
                        mount: "/mantle-rust-runtime".into(),
                        path: "libc.so".into(),
                    },
                ],
            },
            RecipeWord {
                parts: vec![
                    WordPart::Literal {
                        text: "-Wl,-rpath,".into(),
                    },
                    WordPart::Runtime {
                        mount: "/mantle-rust-runtime".into(),
                        path: String::new(),
                    },
                ],
            },
        ]);
    } else {
        arguments.extend([
            attached("-Wl,-dynamic-linker,", "native-sysroot", "x86_64-linux-musl/lib/libc.so"),
            attached("-Wl,-rpath,", "native-sysroot", "x86_64-linux-musl/lib"),
        ]);
    }
    if cxx {
        for path in [
            format!("include/c++/{GCC_VERSION}"),
            format!("include/c++/{GCC_VERSION}/{GCC_TARGET}"),
            format!("include/c++/{GCC_VERSION}/backward"),
        ] {
            arguments.extend([lit("-isystem"), input("native-provider", &path)]);
        }
    }
    arguments
}

pub(crate) struct Native {
    pub(crate) inputs: BTreeMap<String, ArtifactRef>,
    prefixes: BTreeMap<String, String>,
    pub(crate) gcc: ArtifactRef,
    pub(crate) splitter: ArtifactRef,
    pub(crate) cc1: ArtifactRef,
    pub(crate) assembler: ArtifactRef,
    pub(crate) collect2: ArtifactRef,
    pub(crate) ld: ArtifactRef,
    pub(crate) runtime_mounts: BTreeMap<String, String>,
}
impl Native {
    pub(crate) fn new(
        request: &AuthoringRequest<'_>,
        p: &mut SourceRecipe,
        id: &str,
        mut runtime_mounts: BTreeMap<String, String>,
        runtime: Option<ArtifactRef>,
    ) -> Result<Self, RunError> {
        let gcc = predecessor(request, "native.gcc")?;
        let splitter = predecessor(request, "native.gcc-splitter")?;
        let cc1 = predecessor(request, "native.cc1")?;
        let _gxx = predecessor(request, "native.gxx")?;
        let cc1plus = predecessor(request, "native.cc1plus")?;
        let assembler = predecessor(request, "native.as")?;
        let collect2 = predecessor(request, "native.collect2-query")?;
        let ld = predecessor(request, "native.ld")?;
        let tree_id = format!("{id}.native-tools");
        p.steps.push(RecipeStep {
            id: tree_id.clone(),
            inputs: BTreeMap::from([
                ("cc1".into(), cc1.clone()),
                ("cc1plus".into(), cc1plus.clone()),
                ("as".into(), assembler.clone()),
                ("collect2".into(), collect2.clone()),
                ("ld".into(), ld.clone()),
            ]),
            outputs: BTreeMap::from([("tree".into(), artifact(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: BTreeMap::from([
                    ("cc1".into(), "cc1".into()),
                    ("cc1plus".into(), "cc1plus".into()),
                    ("as".into(), "as".into()),
                    ("collect2".into(), "collect2".into()),
                    ("ld".into(), "ld".into()),
                ]),
            },
        });
        let mut inputs = BTreeMap::from([("phase-tools".into(), ArtifactRef::Produced {
            action_id: format!("{}/{}", p.stage_id, tree_id),
            output_id: "tree".into(),
        })]);
        for n in ["native.provider", "native.sysroot", "linux.headers"] {
            insert(&mut inputs, &n.replace('.', "-"), predecessor(request, n)?)?;
        }
        if let Some(runtime) = runtime {
            produced(&runtime)?;
            insert(&mut inputs, "rust-runtime", runtime)?;
            if runtime_mounts.get("/mantle-rust-runtime").is_some_and(|name| name != "rust-runtime") {
                return Err(error("runtime mount alias shadows the original Rust runtime"));
            }
            runtime_mounts.insert("/mantle-rust-runtime".into(), "rust-runtime".into());
        }
        let logical = crate::source_built_native_programs::logical_prefixes(request)?;
        let prefixes = BTreeMap::from([
            (logical.provider, "/inputs/native-provider".into()),
            (logical.gcc, "/inputs/native-provider".into()),
            (logical.binutils, "/inputs/native-provider".into()),
            (logical.musl, "/inputs/native-sysroot/x86_64-linux-musl".into()),
        ]);
        Ok(Self {
            inputs,
            prefixes,
            gcc,
            splitter,
            cc1,
            assembler,
            collect2,
            ld,
            runtime_mounts,
        })
    }
    pub(crate) fn environment(&self) -> BTreeMap<String, RecipeWord> {
        let runtime = |path: &str| {
            if self.inputs.contains_key("rust-runtime") {
                input("rust-runtime", path)
            } else if path.is_empty() {
                input("native-sysroot", "x86_64-linux-musl/lib")
            } else {
                input("native-sysroot", &format!("x86_64-linux-musl/lib/{path}"))
            }
        };
        BTreeMap::from([
            ("COMPILER_PATH".into(), input("phase-tools", "")),
            ("MANTLE_GCC_ASSEMBLER".into(), input("phase-tools", "as")),
            ("MANTLE_GCC_LINKER".into(), input("phase-tools", "ld")),
            ("MANTLE_GCC_LINK_LIBC".into(), runtime("libc.so")),
            ("MANTLE_GCC_LINK_LIBM".into(), runtime("libc.so")),
            ("MANTLE_GCC_LINK_LIBGCC".into(), runtime("libgcc.a")),
            ("MANTLE_GCC_LINK_LIBGCC_EH".into(), runtime("libgcc_eh.a")),
            ("MANTLE_GCC_LINK_LIBGCC_S".into(), runtime("libgcc_s.so.1")),
            ("MANTLE_GCC_LINK_CRT".into(), runtime("")),
        ])
    }
    pub(crate) fn arguments(&self) -> Vec<RecipeWord> {
        sdk_arguments(false, self.inputs.contains_key("rust-runtime"))
    }
    pub(crate) fn cxx_arguments(&self) -> Vec<RecipeWord> {
        sdk_arguments(true, self.inputs.contains_key("rust-runtime"))
    }
    pub(crate) fn mappings(&self, inputs: &BTreeMap<String, ArtifactRef>) -> BTreeMap<String, String> {
        let mut m = self.prefixes.clone();
        m.extend(inputs.keys().map(|n| {
            let p = format!("/inputs/{n}");
            (p.clone(), p)
        }));
        m
    }
    pub(crate) fn phase(
        &self,
        executable: ArtifactRef,
        image: &str,
        outputs: BTreeMap<String, RecipeOutput>,
        map: BTreeMap<String, String>,
    ) -> GccPhase {
        GccPhase {
            invocation_input: None,
            merge_stderr: false,
            executable,
            expected_image: input("phase-tools", image),
            inputs: BTreeMap::new(),
            outputs,
            path_mappings: map,
            runtime_mounts: self.runtime_mounts.clone(),
            environment: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            guard: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        }
    }
}

fn validate_translation_invocation(invocation: &TranslationInvocation) -> Result<String, RunError> {
    produced(&invocation.mrustc)?;
    produced(&invocation.helper)?;
    produced(&invocation.native_controller)?;
    relative(&invocation.id, false)?;
    relative(&invocation.filename, false)?;
    relative(&invocation.logical_output, false)?;
    if invocation.filename.contains('/')
        || invocation.filename.contains("..")
        || invocation.logical_output.rsplit('/').next() != Some(invocation.filename.as_str())
        || !invocation.logical_output.contains('/')
    {
        return Err(error("crate output must retain its original directory and exact basename"));
    }
    let wrapper = invocation
        .native_wrapper_path
        .strip_prefix("/inputs/package/")
        .ok_or_else(|| error("deferred CC wrapper must belong to the genuine package world"))?;
    relative(wrapper, false)?;
    for word in &invocation.arguments {
        for part in &word.parts {
            if let WordPart::Literal { text } = part
                && (text == "-o" || text.contains("emit-build-command=") || text.starts_with('@'))
            {
                return Err(error("caller shadows deferred translation controls"));
            }
        }
    }
    if invocation
        .environment
        .keys()
        .any(|n| n == "CC" || n.starts_with("CC_") || n == "MRUSTC_CCACHE" || n.starts_with("MRUSTC_CAIRN_"))
    {
        return Err(error("caller shadows the original deferred compiler selection"));
    }
    Ok(wrapper.to_string())
}

fn ensure_seeded_tmp(
    program: &mut SourceRecipe,
    id: &str,
    helper: &ArtifactRef,
    captured: Option<ArtifactRef>,
) -> ArtifactRef {
    if let Some(captured) = captured {
        return captured;
    }
    let empty_id = format!("{id}.empty-tmp");
    program.steps.push(RecipeStep {
        id: empty_id.clone(),
        inputs: BTreeMap::from([("helper".into(), helper.clone())]),
        outputs: outputs("tree", ArtifactKind::Tree),
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: vec![lit("empty"), output("tree", "")],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    product(&program.stage_id, &empty_id, "tree")
}

fn build_translate_compiler_step(
    tid: &str,
    invocation: &mut TranslationInvocation,
    wrapper: &str,
) -> Result<RecipeStep, RunError> {
    let mut inputs = std::mem::take(&mut invocation.inputs);
    insert(&mut inputs, "mrustc", invocation.mrustc.clone())?;
    let mut arguments = std::mem::take(&mut invocation.arguments);
    arguments.extend([
        lit("-o"),
        output("translation", &invocation.filename),
        lit("-C"),
        RecipeWord {
            parts: vec![
                WordPart::Literal {
                    text: "emit-build-command=".into(),
                },
                WordPart::Output {
                    name: "translation".into(),
                    path: format!("{}-codegen.sh", invocation.filename),
                },
            ],
        },
    ]);
    let mut environment = std::mem::take(&mut invocation.environment);
    for (variable, frame) in [
        ("MRUSTC_CAIRN_ARGUMENTS", invocation.metadata_arguments.take()),
        ("MRUSTC_CAIRN_COMPILE_ENV", invocation.metadata_environment.take()),
    ] {
        if let Some(frame) = frame {
            environment.insert(variable.into(), frame);
        }
    }
    for name in ["CC", "CC_x86_64_linux_musl", "CC_x86_64_unknown_linux_musl"] {
        environment.insert(name.into(), input("package", wrapper));
    }
    Ok(RecipeStep {
        id: tid.into(),
        inputs,
        outputs: outputs("translation", ArtifactKind::Tree),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            merge_stderr: false,
            executable_input: "mrustc".into(),
            arguments,
            environment,
            runtime_mounts: invocation.runtime_mounts.clone(),
            cwd_input: invocation.cwd_input.take(),
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })
}

fn append_translate_step(
    program: &mut SourceRecipe,
    invocation: &mut TranslationInvocation,
    wrapper: &str,
    captured: ArtifactRef,
    disk: u64,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let tid = format!("{}.translate", invocation.id);
    let compiler = build_translate_compiler_step(&tid, invocation, wrapper)?;
    if invocation.proc_macro_executables.is_empty() {
        let compiler = bind_tmp_step(program, compiler, captured, disk)?;
        program.steps.push(compiler);
        Ok((product(&program.stage_id, &tid, "translation"), product(&program.stage_id, &tid, "generated-tmp")))
    } else {
        let macro_helper = invocation
            .macro_helper
            .take()
            .ok_or_else(|| error("proc-macro dependencies require the source continuation helper"))?;
        macros::append(program, macros::AppendRequest {
            id: &invocation.id,
            compiler,
            helper: macro_helper,
            plugins: &invocation.proc_macro_executables,
            slots: invocation.proc_macro_slots,
            captured_tmp: Some(captured),
            disk,
        })
    }
}

struct NativePrepareContext<'a> {
    invocation: &'a TranslationInvocation,
    wrapper: &'a str,
    package: ArtifactRef,
    translation: ArtifactRef,
    native_tmp: ArtifactRef,
    disk: u64,
}

fn build_native_prepare_outputs_and_args(
    ctx: &NativePrepareContext<'_>,
) -> Result<(BTreeMap<String, RecipeOutput>, Vec<RecipeWord>), RunError> {
    let mut declared = outputs("workspace", ArtifactKind::Tree);
    declared.get_mut("workspace").ok_or_else(|| error("declared workspace output missing"))?.bytes_max = ctx.disk;
    for name in ["environment", "generated-c", "command", "native-command"] {
        declared.insert(name.into(), artifact(ArtifactKind::Text));
    }
    let mut args = vec![
        lit("prepare"),
        input("translation", ""),
        lit(&ctx.invocation.filename),
        lit(ctx.invocation.kind.name()),
        input("package", ctx.wrapper),
        text_input("logical-output"),
        input("prior-tmp", ""),
        output("workspace", ""),
        output("environment", ""),
        output("generated-c", ""),
        output("command", ""),
        output("native-command", ""),
    ];
    if ctx.invocation.kind.metadata() {
        declared.insert("metadata".into(), artifact(ArtifactKind::Object));
        args.push(output("metadata", ""));
    }
    if ctx.invocation.kind == TranslationKind::Rlib {
        declared.insert("marker".into(), artifact(ArtifactKind::Text));
        args.push(output("marker", ""));
    }
    // Comparison data, not a path opened by the decoder. Bind the compiler's
    // actual namespace explicitly; never infer it from generated command text.
    args.push(RecipeWord {
        parts: vec![WordPart::LiteralData {
            text: if ctx.invocation.proc_macro_executables.is_empty() {
                "/outputs/translation"
            } else {
                "/outputs/workspace/translation"
            }
            .into(),
        }],
    });
    Ok((declared, args))
}

fn append_native_prepare_step(
    program: &mut SourceRecipe,
    ctx: NativePrepareContext<'_>,
) -> Result<(String, ArtifactRef), RunError> {
    let prepare = format!("{}.native-entry", ctx.invocation.id);
    let logical_data = source_data(
        program,
        &format!("{}.native-output-path", ctx.invocation.id),
        ctx.invocation.logical_output.clone(),
    );
    let (declared, args) = build_native_prepare_outputs_and_args(&ctx)?;
    program.steps.push(RecipeStep {
        id: prepare.clone(),
        inputs: BTreeMap::from([
            ("helper".into(), ctx.invocation.helper.clone()),
            ("package".into(), ctx.package),
            ("logical-output".into(), logical_data.clone()),
            ("translation".into(), ctx.translation),
            ("prior-tmp".into(), ctx.native_tmp),
        ]),
        outputs: declared,
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: args,
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    Ok((prepare, logical_data))
}

struct NativeCollectContext<'a> {
    invocation: &'a TranslationInvocation,
    prepare_id: &'a str,
    workspace: ArtifactRef,
    logical_data: ArtifactRef,
    translation: ArtifactRef,
    disk: u64,
}

fn append_native_collect_step(program: &mut SourceRecipe, ctx: NativeCollectContext<'_>) {
    let collect = format!("{}.native-products", ctx.invocation.id);
    let artifact_kind = if ctx.invocation.kind == TranslationKind::Rlib {
        ArtifactKind::Text
    } else {
        ArtifactKind::Executable
    };
    let mut declared = outputs("artifact", artifact_kind);
    for name in ["bundle", "generated-tmp"] {
        declared.insert(name.into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: ctx.disk,
        });
    }
    program.steps.push(RecipeStep {
        id: collect.clone(),
        inputs: BTreeMap::from([
            ("helper".into(), ctx.invocation.helper.clone()),
            ("workspace".into(), ctx.workspace),
            ("logical-output".into(), ctx.logical_data),
        ]),
        outputs: declared,
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: vec![
                lit("collect"),
                input("workspace", ""),
                text_input("logical-output"),
                lit(&ctx.invocation.filename),
                lit(ctx.invocation.kind.name()),
                output("artifact", ""),
                output("bundle", ""),
                output("generated-tmp", ""),
            ],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    for (name, reference) in [
        ("artifact", product(&program.stage_id, &collect, "artifact")),
        ("bundle", product(&program.stage_id, &collect, "bundle")),
        ("generated-tmp", product(&program.stage_id, &collect, "generated-tmp")),
        ("translation", ctx.translation),
        ("c", product(&program.stage_id, ctx.prepare_id, "generated-c")),
        ("command", product(&program.stage_id, ctx.prepare_id, "command")),
        ("native-command", product(&program.stage_id, ctx.prepare_id, "native-command")),
    ] {
        program.exports.insert(format!("{}.{name}", ctx.invocation.id), reference);
    }
    if ctx.invocation.kind.metadata() {
        program
            .exports
            .insert(format!("{}.metadata", ctx.invocation.id), product(&program.stage_id, ctx.prepare_id, "metadata"));
    }
    program.exports.insert(
        format!("{}.{}", ctx.invocation.id, ctx.invocation.kind.name()),
        product(&program.stage_id, &collect, "artifact"),
    );
}

struct NativeRunContext<'a> {
    invocation: &'a TranslationInvocation,
    prepare_id: &'a str,
    package: ArtifactRef,
    runtime: ArtifactRef,
    cwd_name: &'a str,
    cwd_tree: ArtifactRef,
}

fn append_translation_native_script(
    request: &AuthoringRequest<'_>,
    program: &mut SourceRecipe,
    ctx: NativeRunContext<'_>,
) -> Result<ArtifactRef, RunError> {
    const MAX_RUNTIME_MOUNTS: usize = 256;
    let world = super::llvm::native_command_world(request)?;
    let mut command_inputs = world.inputs;
    insert(&mut command_inputs, "package", ctx.package)?;
    insert(&mut command_inputs, "rust-runtime", ctx.runtime)?;
    insert(&mut command_inputs, ctx.cwd_name, ctx.cwd_tree)?;
    let readonly_inputs = command_inputs.keys().cloned().collect();
    let mut runtime_mounts = world.runtime_mounts;
    for (root, name) in &ctx.invocation.runtime_mounts {
        if runtime_mounts.len() >= MAX_RUNTIME_MOUNTS {
            return Err(error("native runtime mount limit exceeded"));
        }
        if runtime_mounts.insert(root.clone(), name.clone()).is_some_and(|prior| prior != *name) {
            return Err(error("native runtime alias collision"));
        }
    }
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let response = format!("/tmp/{}_cmd.txt", ctx.invocation.logical_output);
    let script = super::llvm::NativeSourceScript {
        id: format!("{}.native", ctx.invocation.id),
        script: format!("exec {} @{}\n", quote(&ctx.invocation.native_wrapper_path), quote(&response)),
        initial_workspace: product(&program.stage_id, ctx.prepare_id, "workspace"),
        initial_cwd: format!("/inputs/{}", ctx.cwd_name),
        initial_cwd_input: None,
        original_zero: format!("/tmp/{}-codegen.sh", ctx.invocation.logical_output),
        environment: BTreeMap::new(),
        environment_input: Some((product(&program.stage_id, ctx.prepare_id, "environment"), String::new())),
        inputs: command_inputs,
        readonly_inputs,
        runtime_mounts,
        inventory: world.inventory,
        commands_max: ctx.invocation.native_commands_max,
    };
    Ok(
        super::llvm::append_native_source_script(request, program, ctx.invocation.native_controller.clone(), script)?
            .workspace,
    )
}

pub(crate) fn author(
    request: &AuthoringRequest<'_>,
    mut invocation: TranslationInvocation,
) -> Result<Fragment, RunError> {
    let wrapper = validate_translation_invocation(&invocation)?;
    let mut p = SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: STAGE.into(),
        preparation: RecipePreparation {
            tool: "mrustc-original-deferred-command".into(),
            provenance: "Original mrustc command, original target CC wrapper and original SDK/GCC algorithms".into(),
        },
        steps: Vec::new(),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
        timeout_groups: Vec::new(),
    };
    let disk = request.proof.resource_bounds.disk_bytes_max;
    let package = invocation
        .inputs
        .get("package")
        .ok_or_else(|| error("deferred compiler lacks its original package world"))?
        .clone();
    let cwd_name = invocation
        .cwd_input
        .clone()
        .ok_or_else(|| error("deferred compiler requires its actual source cwd"))?;
    let cwd_tree = invocation.inputs.get(&cwd_name).ok_or_else(|| error("deferred compiler cwd is not bound"))?.clone();
    let runtime = invocation.native_runtime.clone();
    let captured = captured_tmp(&mut p, &invocation.id, &invocation.generated, disk)?;
    let captured = ensure_seeded_tmp(&mut p, &invocation.id, &invocation.helper, captured);
    let (translation, native_tmp) = append_translate_step(&mut p, &mut invocation, &wrapper, captured, disk)?;
    let (prepare_id, logical_data) = append_native_prepare_step(&mut p, NativePrepareContext {
        invocation: &invocation,
        wrapper: &wrapper,
        package: package.clone(),
        translation: translation.clone(),
        native_tmp,
        disk,
    })?;
    let workspace = append_translation_native_script(request, &mut p, NativeRunContext {
        invocation: &invocation,
        prepare_id: &prepare_id,
        package,
        runtime,
        cwd_name: &cwd_name,
        cwd_tree,
    })?;
    append_native_collect_step(&mut p, NativeCollectContext {
        invocation: &invocation,
        prepare_id: &prepare_id,
        workspace,
        logical_data,
        translation,
        disk,
    });
    Ok(Fragment {
        steps: p.steps,
        files: BTreeMap::new(),
        exports: p.exports,
    })
}

struct CompileCRequest<'a> {
    id: &'a str,
    source: ArtifactRef,
    include_trees: BTreeMap<String, ArtifactRef>,
    flags: Vec<RecipeWord>,
}

fn compile_c(program: &mut SourceRecipe, n: &Native, request: CompileCRequest<'_>) -> Result<ArtifactRef, RunError> {
    let mut inputs = n.inputs.clone();
    insert(&mut inputs, "helper-source", request.source)?;
    let mut arguments = n.arguments();
    arguments.extend(request.flags);
    arguments.extend([
        lit("-x"),
        lit("c"),
        lit("-S"),
        input("helper-source", ""),
        lit("-o"),
        input("phase-tools", "helper-query-assembly"),
    ]);
    for (name, tree) in request.include_trees {
        relative(&name, false)?;
        insert(&mut inputs, &name, tree)?;
        arguments.extend([lit("-I"), input(&name, "")]);
    }
    let mut mappings = n.mappings(&inputs);
    mappings.insert("/inputs/phase-tools/helper-query-assembly".into(), "/outputs/assembly".into());
    let expansion = append_gcc_invocation(program, GccInvocation {
        id: format!("{}.compile", request.id),
        driver: n.gcc.clone(),
        splitter: n.splitter.clone(),
        inputs,
        arguments,
        environment: n.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![n.phase(n.cc1.clone(), "cc1", outputs("assembly", ArtifactKind::Text), mappings)],
    })?;
    let mut inputs = n.inputs.clone();
    insert(&mut inputs, "assembly", expansion.phase_outputs[0]["assembly"].clone())?;
    let mut arguments = n.arguments();
    arguments.extend([
        lit("-x"),
        lit("assembler"),
        lit("-c"),
        input("assembly", ""),
        lit("-o"),
        input("phase-tools", "helper-query-object"),
    ]);
    let mut mappings = n.mappings(&inputs);
    mappings.insert("/inputs/phase-tools/helper-query-object".into(), "/outputs/object".into());
    let expansion = append_gcc_invocation(program, GccInvocation {
        id: format!("{}.assemble", request.id),
        driver: n.gcc.clone(),
        splitter: n.splitter.clone(),
        inputs,
        arguments,
        environment: n.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![n.phase(n.assembler.clone(), "as", outputs("object", ArtifactKind::Object), mappings)],
    })?;
    Ok(expansion.phase_outputs[0]["object"].clone())
}

pub(crate) fn append_c_object(
    request: &AuthoringRequest<'_>,
    program: &mut SourceRecipe,
    id: &str,
    source: ArtifactRef,
    flags: Vec<RecipeWord>,
) -> Result<ArtifactRef, RunError> {
    relative(id, false)?;
    let n = Native::new(request, program, id, BTreeMap::new(), None)?;
    compile_c(program, &n, CompileCRequest {
        id,
        source,
        include_trees: BTreeMap::new(),
        flags,
    })
}

/// Compile an inert admitted helper source with the original native GCC specs.
/// Driver queries, cc1, assembler, collect2 query and ld remain distinct leaves.
pub(crate) fn append_c_helper(
    request: &AuthoringRequest<'_>,
    program: &mut SourceRecipe,
    id: &str,
    source: ArtifactRef,
    include_trees: BTreeMap<String, ArtifactRef>,
) -> Result<ArtifactRef, RunError> {
    relative(id, false)?;
    let n = Native::new(request, program, id, BTreeMap::new(), None)?;
    let object = compile_c(program, &n, CompileCRequest {
        id,
        source,
        include_trees,
        flags: vec![lit("-std=c99"), lit("-O2"), lit("-static")],
    })?;
    let mut inputs = n.inputs.clone();
    insert(&mut inputs, "object", object)?;
    let mut arguments = n.arguments();
    arguments.extend([
        lit("-static"),
        input("object", ""),
        lit("-o"),
        input("phase-tools", "helper-query-executable"),
    ]);
    let query_id = format!("{id}.collect2");
    let mut phase = n.phase(n.collect2.clone(), "collect2", logs(), n.mappings(&inputs));
    phase.inputs.insert("query-driver-log".into(), ArtifactRef::Produced {
        action_id: format!("{}/{query_id}.specs", program.stage_id),
        output_id: "stderr".into(),
    });
    phase.environment = BTreeMap::from([
        ("MANTLE_COLLECT2_PHASE_QUERY".into(), lit("1")),
        ("MANTLE_COLLECT2_PHASE_LINKER".into(), input("phase-tools", "ld")),
        ("MANTLE_COLLECT2_PHASE_DRIVER_LOG".into(), input("query-driver-log", "")),
    ]);
    let query = append_gcc_invocation(program, GccInvocation {
        id: query_id,
        driver: n.gcc.clone(),
        splitter: n.splitter.clone(),
        inputs: inputs.clone(),
        arguments,
        environment: n.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![phase],
    })?;
    let mut mappings = n.mappings(&inputs);
    mappings.insert("/inputs/phase-tools/helper-query-executable".into(), "/outputs/executable".into());
    let expansion = append_gcc_response_phases(program, GccResponseInvocation {
        authored_inputs: std::collections::BTreeSet::new(),
        id: format!("{id}.link"),
        splitter: n.splitter.clone(),
        inputs,
        log: query.phase_outputs[0]["stdout"].clone(),
        environment: n.environment(),
        cwd_input: None,
        phases: vec![n.phase(n.ld.clone(), "ld", outputs("executable", ArtifactKind::Executable), mappings)],
    })?;
    Ok(expansion.phase_outputs[0]["executable"].clone())
}

pub(crate) struct LinkResponseRequest<'a> {
    pub(crate) request: &'a AuthoringRequest<'a>,
    pub(crate) id: &'a str,
    pub(crate) inputs: BTreeMap<String, ArtifactRef>,
    pub(crate) link_work: ArtifactRef,
    pub(crate) native_runtime: ArtifactRef,
    pub(crate) runtime_mounts: BTreeMap<String, String>,
    pub(crate) output_name: &'a str,
    pub(crate) output_kind: ArtifactKind,
    pub(crate) generated: &'a BTreeMap<String, ArtifactRef>,
    pub(crate) native_cwd: Option<RecipeWord>,
    pub(crate) readonly_input_roots: BTreeSet<String>,
    pub(crate) native_controller: ArtifactRef,
    pub(crate) native_helper: ArtifactRef,
    pub(crate) logical_output: &'a str,
    pub(crate) commands_max: usize,
}

struct LinkPrepareSpec<'a> {
    id: &'a str,
    inputs: &'a BTreeMap<String, ArtifactRef>,
    native_helper: ArtifactRef,
    package: ArtifactRef,
    link_work: ArtifactRef,
    prior: ArtifactRef,
    logical_data: ArtifactRef,
    cwd: RecipeWord,
    disk: u64,
}

fn collect_link_prepare_inputs(spec: &LinkPrepareSpec<'_>) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    const MAX_PREPARE_INPUTS: usize = 4_096;
    // The prepare leaf receives the compiler's authenticated cwd as an operand;
    // every input that operand names must be bound on the leaf itself.
    let mut prepare_inputs = BTreeMap::from([
        ("helper".into(), spec.native_helper.clone()),
        ("package".into(), spec.package.clone()),
        ("link-work".into(), spec.link_work.clone()),
        ("prior-tmp".into(), spec.prior.clone()),
        ("logical-output".into(), spec.logical_data.clone()),
    ]);
    for part in &spec.cwd.parts {
        let name = match part {
            WordPart::Input { name, .. } | WordPart::TextInput { name } | WordPart::TextSlice { name, .. } => name,
            WordPart::Literal { .. }
            | WordPart::LiteralData { .. }
            | WordPart::Output { .. }
            | WordPart::Runtime { .. }
            | WordPart::Workspace { .. }
            | WordPart::CwdRelative { .. }
            | WordPart::DirectorySeparator {} => continue,
        };
        if prepare_inputs.len() >= MAX_PREPARE_INPUTS {
            return Err(error("native linker prepare input limit exceeded"));
        }
        let reference = spec
            .inputs
            .get(name)
            .ok_or_else(|| error(format!("native linker cwd names unbound input {name}")))?;
        prepare_inputs.entry(name.clone()).or_insert_with(|| reference.clone());
    }
    Ok(prepare_inputs)
}

fn append_link_prepare_step(program: &mut SourceRecipe, spec: LinkPrepareSpec<'_>) -> Result<String, RunError> {
    let prepare = format!("{}.native-entry", spec.id);
    let prepare_inputs = collect_link_prepare_inputs(&spec)?;
    program.steps.push(RecipeStep {
        id: prepare.clone(),
        inputs: prepare_inputs,
        outputs: BTreeMap::from([
            ("workspace".into(), RecipeOutput {
                kind: ArtifactKind::Tree,
                bytes_max: spec.disk,
            }),
            ("entry".into(), artifact(ArtifactKind::Tree)),
            ("stdout".into(), artifact(ArtifactKind::Text)),
            ("stderr".into(), artifact(ArtifactKind::Text)),
            ("exit-status".into(), artifact(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: vec![
                lit("link-prepare"),
                input("link-work", ""),
                input("prior-tmp", ""),
                text_input("logical-output"),
                input("package", "target-wrappers/cc"),
                output("workspace", ""),
                output("entry", ""),
                spec.cwd,
            ],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    Ok(prepare)
}

struct LinkNativeScriptSpec<'a> {
    request: &'a AuthoringRequest<'a>,
    id: &'a str,
    prepare: &'a str,
    logical_output: &'a str,
    inputs: BTreeMap<String, ArtifactRef>,
    readonly_input_roots: BTreeSet<String>,
    native_runtime: ArtifactRef,
    runtime_mounts: BTreeMap<String, String>,
    native_controller: ArtifactRef,
    commands_max: usize,
}

fn append_link_native_script(
    program: &mut SourceRecipe,
    mut spec: LinkNativeScriptSpec<'_>,
) -> Result<ArtifactRef, RunError> {
    const MAX_LINK_WORLD_ITEMS: usize = 4_096;
    for name in &spec.readonly_input_roots {
        if !spec.inputs.contains_key(name) {
            return Err(error(format!("native source root {name} lacks its actual input")));
        }
    }
    let world = super::llvm::native_command_world(spec.request)?;
    for (name, reference) in world.inputs {
        if spec.readonly_input_roots.len() >= MAX_LINK_WORLD_ITEMS {
            return Err(error("native link readonly root limit exceeded"));
        }
        insert(&mut spec.inputs, &name, reference)?;
        spec.readonly_input_roots.insert(name);
    }
    insert(&mut spec.inputs, "rust-runtime", spec.native_runtime)?;
    spec.readonly_input_roots.insert("rust-runtime".into());
    insert(&mut spec.inputs, "native-entry", product(&program.stage_id, spec.prepare, "entry"))?;
    spec.readonly_input_roots.insert("native-entry".into());
    for (root, name) in world.runtime_mounts {
        if spec.runtime_mounts.len() >= MAX_LINK_WORLD_ITEMS {
            return Err(error("native link runtime mount limit exceeded"));
        }
        if spec.runtime_mounts.insert(root, name.clone()).is_some_and(|previous| previous != name) {
            return Err(error("native original runtime root collision"));
        }
    }
    let script = super::llvm::NativeSourceScript {
        id: format!("{}.native", spec.id),
        script: ". /inputs/native-entry/command.sh\n".into(),
        initial_workspace: product(&program.stage_id, spec.prepare, "workspace"),
        initial_cwd: String::new(),
        initial_cwd_input: Some((product(&program.stage_id, spec.prepare, "entry"), "cwd".into())),
        original_zero: format!("/tmp/{}", spec.logical_output),
        environment: BTreeMap::new(),
        environment_input: Some((product(&program.stage_id, spec.prepare, "entry"), "environment".into())),
        inputs: spec.inputs,
        readonly_inputs: spec.readonly_input_roots,
        runtime_mounts: spec.runtime_mounts,
        inventory: world.inventory,
        commands_max: spec.commands_max,
    };
    Ok(super::llvm::append_native_source_script(spec.request, program, spec.native_controller, script)?.workspace)
}

struct LinkCollectSpec<'a> {
    id: &'a str,
    output_name: &'a str,
    output_kind: ArtifactKind,
    native_helper: ArtifactRef,
    workspace: ArtifactRef,
    logical_data: ArtifactRef,
    disk: u64,
}

fn append_link_collect_step(program: &mut SourceRecipe, spec: LinkCollectSpec<'_>) -> ArtifactRef {
    let finish = format!("{}.native-products", spec.id);
    let mut declared = outputs(spec.output_name, spec.output_kind);
    declared.insert("generated-tmp".into(), RecipeOutput {
        kind: ArtifactKind::Tree,
        bytes_max: spec.disk,
    });
    program.steps.push(RecipeStep {
        id: finish.clone(),
        inputs: BTreeMap::from([
            ("helper".into(), spec.native_helper),
            ("workspace".into(), spec.workspace),
            ("logical-output".into(), spec.logical_data),
        ]),
        outputs: declared,
        operation: RecipeOperation::Exec {
            executable_input: "helper".into(),
            invocation_input: None,
            arguments: vec![
                lit("link-collect"),
                input("workspace", ""),
                text_input("logical-output"),
                output(spec.output_name, ""),
                output("generated-tmp", ""),
            ],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            guard: None,
            merge_stderr: false,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    program
        .exports
        .insert(format!("{}.generated-tmp", spec.id), product(&program.stage_id, &finish, "generated-tmp"));
    product(&program.stage_id, &finish, spec.output_name)
}

/// Interpret the untouched compiler command through its original target wrapper.
pub(crate) fn append_link_response(
    program: &mut SourceRecipe,
    params: LinkResponseRequest<'_>,
) -> Result<ArtifactRef, RunError> {
    for reference in [
        &params.link_work,
        &params.native_runtime,
        &params.native_controller,
        &params.native_helper,
    ] {
        produced(reference)?;
    }
    relative(params.id, false)?;
    relative(params.output_name, false)?;
    relative(params.logical_output, false)?;
    let cwd = params
        .native_cwd
        .ok_or_else(|| error("original compiler native command lacks an authenticated source cwd"))?;
    let package = params
        .inputs
        .get("package")
        .ok_or_else(|| error("native linker lacks its original target wrapper package"))?
        .clone();
    let disk = params.request.proof.resource_bounds.disk_bytes_max;
    let captured = captured_tmp(program, params.id, params.generated, disk)?;
    let prior = ensure_seeded_tmp(program, params.id, &params.native_helper, captured);
    let logical_data = source_data(program, &format!("{}.logical-output", params.id), params.logical_output.into());
    let prepare = append_link_prepare_step(program, LinkPrepareSpec {
        id: params.id,
        inputs: &params.inputs,
        native_helper: params.native_helper.clone(),
        package,
        link_work: params.link_work,
        prior,
        logical_data: logical_data.clone(),
        cwd,
        disk,
    })?;
    let workspace = append_link_native_script(program, LinkNativeScriptSpec {
        request: params.request,
        id: params.id,
        prepare: &prepare,
        logical_output: params.logical_output,
        inputs: params.inputs,
        readonly_input_roots: params.readonly_input_roots,
        native_runtime: params.native_runtime,
        runtime_mounts: params.runtime_mounts,
        native_controller: params.native_controller,
        commands_max: params.commands_max,
    })?;
    Ok(append_link_collect_step(program, LinkCollectSpec {
        id: params.id,
        output_name: params.output_name,
        output_kind: params.output_kind,
        native_helper: params.native_helper,
        workspace,
        logical_data,
        disk,
    }))
}

#[cfg(test)]
#[path = "source_built_rust_programs_macro_smoke_tests.rs"]
mod smoke_tests;

#[cfg(test)]
#[path = "source_built_rust_programs_native_smoke_tests.rs"]
mod native_smoke_tests;

#[cfg(test)]
#[path = "source_built_rust_programs_translation_tests.rs"]
mod tests;
