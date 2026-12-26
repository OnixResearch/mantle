//! Original gcc-generator-base-v4 installation and relocated compiler smoke.
//! Source scripts are installed as source data. Their assembler/linker behavior
//! is expanded into the actual independent GCC/binutils leaves, never executed
//! by a shell or a process-launching replacement driver.
use std::collections::BTreeMap;

use super::FILE_MAX;
use super::Gcc4LinkSeam;
use super::Gcc4LinkSeamInvocation;
use super::append_gcc4_link_seam;
use super::bounded;
use super::error;
use super::input;
use super::literal;
use super::predecessor;
use super::produced;
use crate::errors::RunError;
use crate::source_built_mantle_programs::output as output_member;
use crate::source_built_mantle_programs::prefixed;
use crate::source_built_mantle_programs::runtime_word as runtime;
use crate::source_built_native_programs::NativeNodeProgram;
use crate::source_built_native_programs::NativeNodeRequest;
use crate::source_built_native_programs::STAGE;
use crate::source_built_native_programs::phases::GccInvocation;
use crate::source_built_native_programs::phases::GccPhase;
use crate::source_built_native_programs::phases::GccResponseInvocation;
use crate::source_built_native_programs::phases::append_gcc_request_invocation;
use crate::source_built_native_programs::phases::append_gcc_response_phases;
use crate::source_built_native_programs::phases::gcc_phase_output;
use crate::source_built_native_programs::phases::referenced_input_names;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeInvocation;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;

const ORIGINAL: &str = include_str!("../bootstrap/gcc-generator-base.ncl");
const GCC_EXEC: &str = "gcc/libexec/gcc/x86_64-unknown-linux-musl/4.0.4";
const GCC_LIB: &str = "gcc/lib/gcc/x86_64-unknown-linux-musl/4.0.4";
type Files = BTreeMap<String, ArtifactRef>;
fn exact() -> RecipeExitPolicy {
    RecipeExitPolicy::Exact { code: 0 }
}
fn out(path: &str) -> RecipeWord {
    output_member("result", path)
}
fn runtime_flag(flag: &str, root: &str, path: &str) -> RecipeWord {
    let mut word = prefixed(flag, runtime(root, path));
    word.parts.push(WordPart::DirectorySeparator {});
    word
}
fn dep<'a>(request: &'a NativeNodeRequest<'_, '_>, name: &str) -> Result<(String, &'a NativeNodeProgram), RunError> {
    let suffix = format!("-{name}.drv");
    let mut candidates = request.dependencies.iter().filter(|(path, _)| path.ends_with(&suffix));
    let (path, program) = candidates
        .next()
        .ok_or_else(|| error(format!("generator bundle lacks original dependency {name}")))?;
    if candidates.next().is_some() {
        return Err(error(format!("ambiguous generator bundle original dependency {name}")));
    }
    let prefix = request
        .logical_outputs
        .get(&format!("{path}:out"))
        .ok_or_else(|| error("generator dependency original output path is missing"))?;
    Ok((prefix.clone(), *program))
}
fn member(program: &NativeNodeProgram, path: &str) -> Result<ArtifactRef, RunError> {
    let reference = program
        .members
        .get("out")
        .and_then(|members| members.get(path))
        .ok_or_else(|| error(format!("original generator dependency lacks installed member {path}")))?;
    if !matches!(reference, ArtifactRef::Produced { .. }) {
        return Err(error("generator dependency installed member is not Produced"));
    }
    Ok(reference.clone())
}
fn source_block(start: &str) -> Result<String, RunError> {
    let (_, tail) = ORIGINAL
        .split_once(start)
        .ok_or_else(|| error("original generator bundle source block is missing"))?;
    if tail.contains(start) {
        return Err(error("ambiguous original generator bundle source block"));
    }
    let (body, _) = tail
        .split_once("\nEOF\n")
        .ok_or_else(|| error("unterminated original generator bundle source block"))?;
    Ok(format!("{body}\n"))
}
fn recipe(program: &mut NativeNodeProgram) -> SourceRecipe {
    SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: STAGE.into(),
        preparation: RecipePreparation {
            tool: "original gcc-generator-base source planner".into(),
            provenance: "original bundle recipe, original GCC4 specs and collect2, source-built dependency members"
                .into(),
        },
        steps: std::mem::take(&mut program.steps),
        timeout_groups: std::mem::take(&mut program.timeout_groups),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
    }
}

struct Bundle<'a, 'b, 'c> {
    request: &'a NativeNodeRequest<'b, 'c>,
    program: NativeNodeProgram,
    tree: Option<ArtifactRef>,
    assertions: Vec<ArtifactRef>,
    members: Files,
}
impl Bundle<'_, '_, '_> {
    fn id(&self, suffix: &str) -> String {
        format!("{}.generator-base.{suffix}", self.request.id)
    }
    fn project_compiler(
        &mut self,
        program: &NativeNodeProgram,
        path: &str,
        suffix: &str,
        cp: ArtifactRef,
    ) -> Result<ArtifactRef, RunError> {
        let tree = program
            .outputs
            .get("out")
            .cloned()
            .ok_or_else(|| error("original GCC4 dependency has no complete output tree"))?;
        let id = self.id(suffix);
        let mut inputs = Files::from([("source".into(), tree)]);
        for (index, reference) in self.assertions.drain(..).enumerate() {
            inputs.insert(format!("assertion-{index}"), reference);
        }
        let reference = super::exec(&mut self.program, super::ExecSpec {
            id,
            executable: cp,
            inputs,
            arguments: vec![input("source", path), out("")],
            kind: ArtifactKind::Executable,
        });
        self.members.insert(format!("gcc/{path}"), reference.clone());
        Ok(reference)
    }
    fn change(
        &mut self,
        suffix: &str,
        executable: ArtifactRef,
        mut inputs: Files,
        arguments: Vec<RecipeWord>,
    ) -> ArtifactRef {
        let id = self.id(suffix);
        inputs.insert("executable".into(), executable);
        let seeds = if let Some(tree) = &self.tree {
            inputs.insert("prior".into(), tree.clone());
            BTreeMap::from([("result".into(), "prior".into())])
        } else {
            BTreeMap::new()
        };
        for (index, reference) in self.assertions.drain(..).enumerate() {
            inputs.insert(format!("assertion-{index}"), reference);
        }
        self.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs,
            outputs: BTreeMap::from([
                (
                    "result".into(),
                    bounded(ArtifactKind::Tree, self.request.request.proof.resource_bounds.disk_bytes_max),
                ),
                ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("exit-status".into(), bounded(ArtifactKind::Text, 4)),
            ]),
            operation: RecipeOperation::Exec {
                executable_input: "executable".into(),
                arguments,
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: Some("result".into()),
                output_seeds: seeds,
                guard: None,
                stdin_input: None,
                merge_stderr: false,
                invocation_input: None,
                exit_policy: exact(),
                command_state: None,
            },
        });
        let tree = produced(&id, "result");
        self.tree = Some(tree.clone());
        tree
    }
    fn check(&mut self, suffix: &str, reference: ArtifactRef, path: &str, flag: &str) -> Result<(), RunError> {
        let id = self.id(suffix);
        self.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs: Files::from([
                (
                    "test".into(),
                    predecessor(self.request, "stagex-transition:member:coreutils-stage/runtime/output/bin/test")?,
                ),
                ("file".into(), reference),
            ]),
            outputs: BTreeMap::from([
                ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("exit-status".into(), bounded(ArtifactKind::Text, 4)),
            ]),
            operation: RecipeOperation::Exec {
                executable_input: "test".into(),
                arguments: vec![literal(flag), input("file", path)],
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: None,
                output_seeds: BTreeMap::new(),
                guard: None,
                stdin_input: None,
                merge_stderr: false,
                invocation_input: None,
                exit_policy: exact(),
                command_state: None,
            },
        });
        self.assertions.push(produced(&id, "exit-status"));
        Ok(())
    }
    fn text(&mut self, suffix: &str, text: String) -> ArtifactRef {
        let id = self.id(suffix);
        self.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs: Files::new(),
            outputs: BTreeMap::from([("text".into(), bounded(ArtifactKind::Text, FILE_MAX))]),
            operation: RecipeOperation::WriteText {
                output: "text".into(),
                text,
            },
        });
        produced(&id, "text")
    }
    fn executable_text(&mut self, suffix: &str, text: ArtifactRef, chmod: ArtifactRef) -> ArtifactRef {
        let id = self.id(suffix);
        self.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs: Files::from([("chmod".into(), chmod), ("source".into(), text)]),
            outputs: BTreeMap::from([
                ("result".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
                ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ]),
            operation: RecipeOperation::Exec {
                executable_input: "chmod".into(),
                arguments: vec![literal("755"), out("")],
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: None,
                output_seeds: BTreeMap::from([("result".into(), "source".into())]),
                guard: None,
                stdin_input: None,
                merge_stderr: false,
                invocation_input: None,
                exit_policy: exact(),
                command_state: None,
            },
        });
        produced(&id, "result")
    }
    fn stagex_tree(&mut self, suffix: &str, entries: &[(&str, &str)]) -> Result<ArtifactRef, RunError> {
        let id = self.id(suffix);
        let max_entries = entries.len();
        let mut inputs = Files::new();
        let mut paths = BTreeMap::new();
        for (index, (path, key)) in entries.iter().enumerate() {
            let name = format!("member-{index}");
            let reference = predecessor(self.request, key)?;
            if inputs.len() >= max_entries {
                return Err(error("StageX tree inputs exceeded declared entry count"));
            }
            if paths.len() >= max_entries {
                return Err(error("StageX tree paths exceeded declared entry count"));
            }
            inputs.insert(name.clone(), reference.clone());
            paths.insert((*path).into(), name);
            self.members.insert(format!("{suffix}/{path}"), reference);
        }
        self.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs,
            outputs: BTreeMap::from([(
                "tree".into(),
                bounded(ArtifactKind::Tree, self.request.request.proof.resource_bounds.disk_bytes_max),
            )]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: paths,
            },
        });
        Ok(produced(&id, "tree"))
    }
}

struct BundleDeps<'a> {
    gcc: &'a NativeNodeProgram,
    musl: &'a NativeNodeProgram,
    binutils: &'a NativeNodeProgram,
    make: &'a NativeNodeProgram,
    stage0: &'a NativeNodeProgram,
}

struct CoreTools {
    cp: ArtifactRef,
    chmod: ArtifactRef,
    mkdir: ArtifactRef,
}

struct SmokeTools {
    gcc_driver: ArtifactRef,
    gcc_cc1: ArtifactRef,
    collect_tool: ArtifactRef,
}

struct PhaseSpec {
    executable: ArtifactRef,
    expected_image: RecipeWord,
    inputs: Files,
    outputs: BTreeMap<String, RecipeOutput>,
    path_mappings: BTreeMap<String, String>,
}

fn build_gcc_phase(mounts: &BTreeMap<String, String>, spec: PhaseSpec) -> GccPhase {
    GccPhase {
        executable: spec.executable,
        expected_image: spec.expected_image,
        inputs: spec.inputs,
        outputs: spec.outputs,
        path_mappings: spec.path_mappings,
        runtime_mounts: mounts.clone(),
        environment: BTreeMap::new(),
        output_seeds: BTreeMap::new(),
        cwd_output: None,
        guard: None,
        exit_policy: exact(),
        merge_stderr: false,
        invocation_input: None,
    }
}

fn input_path_maps(inputs: &Files, prefix: &str) -> BTreeMap<String, String> {
    let mut maps = inputs
        .keys()
        .map(|name| (format!("/inputs/{name}"), format!("/inputs/{name}")))
        .collect::<BTreeMap<_, _>>();
    maps.insert(prefix.to_string(), prefix.to_string());
    maps
}

fn resolve_deps<'a>(request: &'a NativeNodeRequest<'_, '_>) -> Result<BundleDeps<'a>, RunError> {
    Ok(BundleDeps {
        gcc: dep(request, "gcc-4.0.4-musl-pass4-v7")?.1,
        musl: dep(request, "musl-1.1.24-gcc-pass4-v2")?.1,
        binutils: dep(request, "binutils-2.30-gcc-pass4-v17")?.1,
        make: dep(request, "make-3.82-tcc")?.1,
        stage0: dep(request, "stage0-posix")?.1,
    })
}

fn verify_prerequisites(
    b: &mut Bundle<'_, '_, '_>,
    deps: &BundleDeps<'_>,
    sed: &ArtifactRef,
    diffutils: &ArtifactRef,
) -> Result<(ArtifactRef, &'static str), RunError> {
    let gcc_tree = deps
        .gcc
        .outputs
        .get("out")
        .cloned()
        .ok_or_else(|| error("original GCC4 dependency has no output tree"))?;
    b.check("require-gcc", gcc_tree.clone(), "bin/gcc", "-x")?;
    b.check("require-cc1", gcc_tree, "libexec/gcc/x86_64-unknown-linux-musl/4.0.4/cc1", "-x")?;
    for (label, reference, flag) in [
        ("libc", member(deps.musl, "lib/libc.a")?, "-s"),
        ("make", member(deps.make, "bin/make")?, "-x"),
    ] {
        b.check(&format!("require-{label}"), reference, "", flag)?;
    }
    for tool in ["as", "ld", "ar", "ranlib", "readelf"] {
        b.check(&format!("require-{tool}"), member(deps.binutils, &format!("bin/{tool}"))?, "", "-x")?;
    }
    b.check("require-sed", sed.clone(), "bin/sed", "-x")?;
    b.check("require-diff", diffutils.clone(), "bin/diff", "-x")?;
    let mut archives = b
        .request
        .sources
        .values()
        .filter(|source| source.original_output.ends_with("-automake-1.15.1-config-sub-src"));
    let archive = archives
        .next()
        .ok_or_else(|| error("generator bundle requires original automake-1.15.1-config-sub-src"))?;
    if archives.next().is_some() {
        return Err(error("ambiguous original Automake config.sub source"));
    }
    let config_sub = ["lib/config.sub", "automake-1.15.1/lib/config.sub"]
        .into_iter()
        .find(|path| archive.preparation_path.join(path).is_file())
        .ok_or_else(|| error("missing original Automake 1.15.1 lib/config.sub"))?;
    let artifact = archive.artifact.clone();
    b.check("require-config-sub", artifact.clone(), config_sub, "-s")?;
    Ok((artifact, config_sub))
}

fn copy_bundle_trees(
    b: &mut Bundle<'_, '_, '_>,
    deps: &BundleDeps<'_>,
    tools: &CoreTools,
    extras: [(&str, ArtifactRef); 2],
    prefix: &str,
) -> Result<ArtifactRef, RunError> {
    for (destination, dependency) in [
        ("gcc", deps.gcc),
        ("musl", deps.musl),
        ("binutils", deps.binutils),
        ("make", deps.make),
        ("stage0", deps.stage0),
    ] {
        let tree = dependency
            .outputs
            .get("out")
            .cloned()
            .ok_or_else(|| error("original generator dependency has no out tree"))?;
        b.change(&format!("copy-{destination}"), tools.cp.clone(), Files::from([("source".into(), tree)]), vec![
            literal("-R"),
            input("source", ""),
            out(destination),
        ]);
        if let Some(members) = dependency.members.get("out") {
            for (path, reference) in members {
                b.members.entry(format!("{destination}/{path}")).or_insert_with(|| reference.clone());
            }
        }
    }
    for (destination, tree) in extras {
        b.change(&format!("copy-{destination}"), tools.cp.clone(), Files::from([("source".into(), tree)]), vec![
            literal("-R"),
            input("source", ""),
            out(destination),
        ]);
    }
    b.change("gcc-writable", tools.chmod.clone(), Files::new(), vec![literal("-R"), literal("u+w"), out("gcc")]);
    for name in ["as", "ld"] {
        let template = source_block(&format!("      $BB cat > \"$out/gcc/bin/{name}\" <<EOF\n"))?;
        let text = template
            .replace("$out", prefix)
            .replace("$TARGET", "x86_64-unknown-linux-musl")
            .replace("$GCC_VERSION", "4.0.4")
            .replace("\\$", "$");
        let text = b.text(&format!("{name}-source"), text);
        let text = b.executable_text(&format!("{name}-mode"), text, tools.chmod.clone());
        b.change(
            &format!("install-{name}-source"),
            tools.cp.clone(),
            Files::from([("source".into(), text.clone())]),
            vec![input("source", ""), out(&format!("gcc/bin/{name}"))],
        );
        b.members.insert(format!("gcc/bin/{name}"), text);
    }
    let tree = b.tree.clone().ok_or_else(|| error("generator bundle installation produced no tree"))?;
    for (suffix, path, flag) in [
        ("gcc", "gcc/bin/gcc", "-x"),
        ("libc", "musl/lib/libc.a", "-s"),
        ("ld", "binutils/bin/ld", "-x"),
        ("make", "make/bin/make", "-x"),
    ] {
        b.check(&format!("installed-{suffix}"), tree.clone(), path, flag)?;
    }
    Ok(tree)
}

fn build_smoke_phases(
    request: &NativeNodeRequest<'_, '_>,
    id: &str,
    prefix: &str,
    inputs: &Files,
    smoke: &(&BundleDeps<'_>, &SmokeTools),
) -> Result<(Vec<GccPhase>, ArtifactRef), RunError> {
    let (deps, tools) = *smoke;
    let mounts = BTreeMap::from([(prefix.to_string(), "bundle".into())]);
    let disk = request.request.proof.resource_bounds.disk_bytes_max;
    let mut cc_map = input_path_maps(inputs, prefix);
    cc_map.insert("/tmp".into(), "/outputs/temps".into());
    let mut cc1 = build_gcc_phase(&mounts, PhaseSpec {
        executable: tools.gcc_cc1.clone(),
        expected_image: runtime(prefix, format!("{GCC_EXEC}/cc1")),
        inputs: Files::new(),
        outputs: BTreeMap::from([("temps".into(), bounded(ArtifactKind::Tree, disk))]),
        path_mappings: cc_map,
    });
    cc1.cwd_output = Some("temps".into());
    let mut as_map = input_path_maps(inputs, prefix);
    as_map.insert("/tmp".into(), "/outputs/temps".into());
    let mut assembler = build_gcc_phase(&mounts, PhaseSpec {
        executable: member(deps.binutils, "bin/as")?,
        expected_image: runtime(prefix, "gcc/bin/as"),
        inputs: Files::from([("assembly".into(), gcc_phase_output(STAGE, id, 0, "temps"))]),
        outputs: BTreeMap::from([("temps".into(), bounded(ArtifactKind::Tree, disk))]),
        path_mappings: as_map,
    });
    assembler.cwd_output = Some("temps".into());
    assembler.output_seeds.insert("temps".into(), "assembly".into());
    let mut collect_map = input_path_maps(inputs, prefix);
    collect_map.insert("/tmp".into(), "/inputs/objects".into());
    // The original bundle explicitly normalizes absolute predecessor libgcc
    // archives. Bind that file-only policy before collect2's query; no prior
    // compiler prefix or unbound executable becomes authority.
    for (identity, original_prefix) in request.logical_outputs {
        if !identity.contains("-gcc-4.0.4-") {
            continue;
        }
        for archive in ["libgcc.a", "libgcc_eh.a"] {
            collect_map.insert(
                format!("{original_prefix}/lib/gcc/x86_64-unknown-linux-musl/4.0.4/{archive}"),
                format!("{prefix}/{GCC_LIB}/libgcc.a"),
            );
        }
    }
    let objects = gcc_phase_output(STAGE, id, 1, "temps");
    let mut collect = build_gcc_phase(&mounts, PhaseSpec {
        executable: tools.collect_tool.clone(),
        expected_image: runtime(prefix, format!("{GCC_EXEC}/collect2")),
        inputs: Files::from([("objects".into(), objects.clone())]),
        outputs: BTreeMap::from([("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX))]),
        path_mappings: collect_map,
    });
    collect.environment.insert("MANTLE_COLLECT2_PHASE_QUERY".into(), literal("1"));
    collect.environment.insert("MANTLE_COLLECT2_PHASE_LINKER".into(), runtime(prefix, "gcc/bin/ld"));
    Ok((vec![cc1, assembler, collect], objects))
}

struct SmokeLinkSpec<'a> {
    id: &'a str,
    prefix: &'a str,
    binutils: &'a NativeNodeProgram,
    query_stdout: ArtifactRef,
    inputs: Files,
    environment: BTreeMap<String, RecipeWord>,
}

fn append_smoke_run_step(b: &mut Bundle<'_, '_, '_>, executable: ArtifactRef, outcome: ArtifactRef) {
    let run_id = b.id("relocated-smoke-run");
    b.program.steps.push(RecipeStep {
        id: run_id.clone(),
        inputs: Files::from([("executable".into(), executable)]),
        outputs: BTreeMap::from([
            ("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX)),
            ("exit-status".into(), bounded(ArtifactKind::Text, 4)),
        ]),
        operation: RecipeOperation::Exec {
            executable_input: "executable".into(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            guard: None,
            stdin_input: None,
            merge_stderr: false,
            invocation_input: None,
            exit_policy: exact(),
            command_state: None,
        },
    });
    b.assertions.extend([produced(&run_id, "exit-status"), outcome]);
}

fn append_smoke_link_and_run(b: &mut Bundle<'_, '_, '_>, spec: SmokeLinkSpec<'_>) -> Result<(), RunError> {
    let mounts = BTreeMap::from([(spec.prefix.to_string(), "bundle".into())]);
    let adapted = append_gcc4_link_seam(b.request, &mut b.program, Gcc4LinkSeamInvocation {
        id: format!("{}.linker-seam", spec.id),
        query: spec.query_stdout,
        seam: Gcc4LinkSeam::GeneratorBase,
        inputs: spec.inputs.clone(),
        expected_image: runtime(spec.prefix, "gcc/bin/ld"),
        linker_image: runtime(spec.prefix, "binutils/bin/ld"),
        crt_directory: runtime(spec.prefix, "musl/lib"),
        libc: runtime(spec.prefix, "musl/lib/libc.a"),
        libm: runtime(spec.prefix, "musl/lib/libm.a"),
        libgcc: runtime(spec.prefix, format!("{GCC_LIB}/libgcc.a")),
        runtime_supplement: literal(""),
        compatibility_object: literal(""),
        runtime_mounts: mounts.clone(),
        guard: None,
        exit_policy: exact(),
    })?;
    let mut ld_map = input_path_maps(&spec.inputs, spec.prefix);
    ld_map.insert("/inputs/target".into(), "/outputs/result".into());
    let linker = build_gcc_phase(&mounts, PhaseSpec {
        executable: member(spec.binutils, "bin/ld")?,
        expected_image: runtime(spec.prefix, "binutils/bin/ld"),
        inputs: Files::new(),
        outputs: BTreeMap::from([("result".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
        path_mappings: ld_map,
    });
    let mut r = recipe(&mut b.program);
    let linked = append_gcc_response_phases(&mut r, GccResponseInvocation {
        authored_inputs: std::collections::BTreeSet::new(),
        id: format!("{}.ld", spec.id),
        splitter: b.request.gcc_splitter.clone(),
        inputs: spec.inputs,
        log: adapted.query,
        environment: spec.environment,
        cwd_input: None,
        phases: vec![linker],
    })?;
    b.program.steps = r.steps;
    b.program.timeout_groups = r.timeout_groups;
    append_smoke_run_step(b, linked.phase_outputs[0]["result"].clone(), adapted.outcome);
    Ok(())
}

fn build_smoke_request_invocation(
    b: &mut Bundle<'_, '_, '_>,
    prefix: &str,
    mounts: &BTreeMap<String, String>,
    environment: &BTreeMap<String, RecipeWord>,
) -> Result<(ArtifactRef, std::collections::BTreeSet<String>), RunError> {
    let args = vec![
        runtime_flag("-B", prefix, "gcc/bin"),
        runtime_flag("-B", prefix, GCC_EXEC),
        runtime_flag("-B", prefix, GCC_LIB),
        prefixed("-I", runtime(prefix, "musl/include")),
        literal("-static"),
        input("unit.c", ""),
        literal("-o"),
        input("target", ""),
        literal("-###"),
    ];
    let request_inputs = referenced_input_names(args.iter(), mounts, environment);
    let command = b.text(
        "relocated-smoke-request",
        serde_json::to_string(&RecipeInvocation {
            arguments: args,
            environment: environment.clone(),
            cwd: None,
            argv0: Some(runtime(prefix, "gcc/bin/gcc")),
            executable_path: None,
            workspace_mounts: BTreeMap::new(),
            readonly_input_roots: Vec::new(),
            process_attributes: None,
            descriptors: None,
        })
        .map_err(|cause| error(format!("original generator smoke request: {cause}")))?,
    );
    Ok((command, request_inputs))
}

fn run_relocated_smoke(
    b: &mut Bundle<'_, '_, '_>,
    deps: &BundleDeps<'_>,
    tools: &SmokeTools,
    prefix: &str,
    tree: ArtifactRef,
) -> Result<(), RunError> {
    let smoke =
        b.text("relocated-smoke-source", source_block("      $BB cat > \"$WORK/relocated-smoke.c\" <<'EOF'\n")?);
    let target = b.text(
        "relocated-smoke-target",
        "Original specs-query output pathname; the actual linker owns its executable output.\n".into(),
    );
    let mounts = BTreeMap::from([(prefix.to_string(), "bundle".into())]);
    let mut inputs = Files::from([
        ("bundle".into(), tree),
        ("unit.c".into(), smoke),
        ("target".into(), target),
    ]);
    for (index, reference) in b.assertions.drain(..).enumerate() {
        inputs.insert(format!("assertion-{index}"), reference);
    }
    let environment = BTreeMap::from([
        ("MANTLE_GCC_ASSEMBLER".into(), runtime(prefix, "binutils/bin/as")),
        ("MANTLE_GCC_LINKER".into(), runtime(prefix, "binutils/bin/ld")),
        ("MANTLE_GCC_LINK_LIBC".into(), runtime(prefix, "musl/lib/libc.a")),
        ("MANTLE_GCC_LINK_LIBM".into(), runtime(prefix, "musl/lib/libm.a")),
        ("MANTLE_GCC_LINK_CRT".into(), runtime(prefix, "musl/lib")),
    ]);
    let id = b.id("relocated-smoke");
    let (phases, objects) = build_smoke_phases(b.request, &id, prefix, &inputs, &(deps, tools))?;
    let (command, request_inputs) = build_smoke_request_invocation(b, prefix, &mounts, &environment)?;
    let mut query_inputs = inputs.clone();
    query_inputs.insert("original-invocation".into(), command);
    let mut r = recipe(&mut b.program);
    let query = append_gcc_request_invocation(
        &mut r,
        GccInvocation {
            id: id.clone(),
            driver: tools.gcc_driver.clone(),
            splitter: b.request.gcc_splitter.clone(),
            inputs: query_inputs,
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: mounts,
            cwd_input: None,
            phases,
        },
        "original-invocation".into(),
        request_inputs,
    )?;
    b.program.steps = r.steps;
    b.program.timeout_groups = r.timeout_groups;
    inputs.insert("objects".into(), objects);
    append_smoke_link_and_run(b, SmokeLinkSpec {
        id: &id,
        prefix,
        binutils: deps.binutils,
        query_stdout: query.phase_outputs[2]["stdout"].clone(),
        inputs,
        environment,
    })
}

fn install_config_sub(
    b: &mut Bundle<'_, '_, '_>,
    archive_artifact: ArtifactRef,
    config_sub: &str,
    tools: CoreTools,
) -> ArtifactRef {
    b.change("config-sub-directory", tools.mkdir, Files::new(), vec![literal("-p"), out("share/automake")]);
    let config_id = b.id("config-sub-copy");
    let config = super::exec(&mut b.program, super::ExecSpec {
        id: config_id,
        executable: tools.cp.clone(),
        inputs: Files::from([("source".into(), archive_artifact)]),
        arguments: vec![input("source", config_sub), out("")],
        kind: ArtifactKind::Text,
    });
    let config = b.executable_text("config-sub-mode", config, tools.chmod);
    let tree = b.change("install-config-sub", tools.cp, Files::from([("source".into(), config.clone())]), vec![
        input("source", ""),
        out("share/automake/config.sub"),
    ]);
    b.members.insert("share/automake/config.sub".into(), config);
    tree
}

pub(crate) fn lower(request: &NativeNodeRequest<'_, '_>) -> Result<NativeNodeProgram, RunError> {
    let deps = resolve_deps(request)?;
    let own_drv = request.node.drv_path.to_absolute_path_with_prefix(&request.request.proof.logical_store_prefix);
    let prefix = request
        .logical_outputs
        .get(&format!("{own_drv}:out"))
        .ok_or_else(|| error("generator bundle original output path is missing"))?;
    let mut b = Bundle {
        request,
        program: NativeNodeProgram {
            steps: Vec::new(),
            timeout_groups: Vec::new(),
            outputs: BTreeMap::new(),
            members: BTreeMap::new(),
            phase_tools: BTreeMap::new(),
            files: BTreeMap::new(),
        },
        tree: None,
        assertions: Vec::new(),
        members: Files::new(),
    };
    let tools = CoreTools {
        cp: predecessor(request, "stagex-transition:member:coreutils-stage/runtime/output/bin/cp")?,
        chmod: predecessor(request, "stagex-transition:member:coreutils-stage/runtime/output/bin/chmod")?,
        mkdir: predecessor(request, "stagex-transition:member:coreutils-stage/runtime/output/bin/mkdir")?,
    };
    let sed = b.stagex_tree("sed", &[("bin/sed", "stagex-transition:sed-4.0.9")])?;
    let diffutils = b.stagex_tree("diffutils", &[
        ("bin/cmp", "stagex-transition:diffutils-cmp-2.7"),
        ("bin/diff", "stagex-transition:diffutils-diff-2.7"),
    ])?;
    let (archive_artifact, config_sub) = verify_prerequisites(&mut b, &deps, &sed, &diffutils)?;
    let smoke_tools = SmokeTools {
        gcc_driver: b.project_compiler(deps.gcc, "bin/gcc", "select-gcc", tools.cp.clone())?,
        gcc_cc1: b.project_compiler(
            deps.gcc,
            "libexec/gcc/x86_64-unknown-linux-musl/4.0.4/cc1",
            "select-cc1",
            tools.cp.clone(),
        )?,
        collect_tool: b.project_compiler(
            deps.gcc,
            "libexec/gcc/x86_64-unknown-linux-musl/4.0.4/collect2",
            "select-collect2",
            tools.cp.clone(),
        )?,
    };
    let tree = copy_bundle_trees(&mut b, &deps, &tools, [("sed", sed), ("diffutils", diffutils)], prefix)?;
    run_relocated_smoke(&mut b, &deps, &smoke_tools, prefix, tree)?;
    let tree = install_config_sub(&mut b, archive_artifact, config_sub, tools);
    b.program.outputs.insert("out".into(), tree);
    b.program.members.insert("out".into(), b.members);
    b.program.phase_tools.insert("gcc".into(), smoke_tools.gcc_driver);
    b.program.phase_tools.insert("collect2".into(), smoke_tools.collect_tool);
    if let Some(tool) = deps.make.phase_tools.get("make") {
        b.program.phase_tools.insert("make".into(), tool.clone());
    }
    Ok(b.program)
}
