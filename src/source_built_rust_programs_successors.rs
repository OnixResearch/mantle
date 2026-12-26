//! Source-only release-to-release Rust bootstrap. Cargo is a product, never an
//! oracle or executor. Compiler/native phases remain separate producer actions.
use std::collections::BTreeMap;

use crate::errors::RunError;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::WordPart;
type DirectLinkStageResult = (String, Option<RecipeWord>, BTreeMap<String, ArtifactRef>);

#[path = "source_built_rust_programs_successors_graph.rs"]
mod graph;
#[path = "source_built_rust_programs_successors_helper.rs"]
mod helper;
#[path = "source_built_rust_programs_successors_native.rs"]
pub(crate) mod native;
#[path = "source_built_rust_programs_successors_profile.rs"]
mod profile;
pub(crate) use crate::source_built_rust_programs::resolve;
#[path = "source_built_rust_programs_successors_std_process.rs"]
mod std_process;
#[path = "source_built_rust_programs_successors_wrappers.rs"]
mod wrappers;
pub(crate) use graph::AuthorVersionRequest;
pub(crate) use graph::author_version;
pub(super) use wrappers::TargetWrappersRequest;
pub(super) use wrappers::append_target_wrappers;
pub(crate) fn helper_source() -> String {
    helper::source()
}
pub(crate) fn std_process_module_source() -> String {
    std_process::module_source()
}
pub(crate) fn std_process_patch_descriptor() -> String {
    let mut words = vec![
        "MANTLE-STD-PROCESS-PATCH-1".to_string(),
        "library/std/src/process.rs".into(),
        "library/std/src/mantle_cairn_std_process.rs".into(),
        "2".into(),
    ];
    for (before, after) in std_process::replacements() {
        words.extend([before, after]);
    }
    words.push("\ninclude!(\"mantle_cairn_std_process.rs\");\n".into());
    words.into_iter().map(|word| format!("{}:{word},", word.len())).collect()
}
pub(super) use resolve::Package;

const STAGE: &str = "full-source-rust-provider";
const TRIPLE: &str = "x86_64-unknown-linux-musl";
const HELPER_PATH: &str = "cairn/rust/successors/helper.rs";
const MAX_GENERATED_ROOTS: usize = 4_096;
const MAX_CRATE_DEPENDENCIES: usize = 4_096;
const MAX_PACKAGE_ENV_VARS: usize = 4_096;

pub(super) struct ExecRequest<'a> {
    pub(super) id: &'a str,
    pub(super) executable: ArtifactRef,
    pub(super) inputs: BTreeMap<String, ArtifactRef>,
    pub(super) arguments: Vec<RecipeWord>,
    pub(super) environment: BTreeMap<String, RecipeWord>,
    pub(super) declared: BTreeMap<String, RecipeOutput>,
}

struct CompilerExecRequest<'a> {
    id: &'a str,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    environment: BTreeMap<String, RecipeWord>,
    declared: BTreeMap<String, RecipeOutput>,
    generated: &'a BTreeMap<String, ArtifactRef>,
    readonly_input_roots: &'a [String],
}

struct PreparedCompile<'a> {
    id: &'a str,
    crate_name: &'a str,
    crate_type: &'a str,
    filename: String,
    hash: String,
    is_incremental: bool,
    args: Vec<RecipeWord>,
    environment: BTreeMap<String, RecipeWord>,
    extra_inputs: BTreeMap<String, ArtifactRef>,
    readonly_input_roots: Vec<String>,
}

struct DirectLinkOutputMeta<'a> {
    id: &'a str,
    crate_name: &'a str,
    crate_type: &'a str,
    hash: String,
    filename: String,
    compile_id: String,
}
// Pending wiring in the source-only preparation path (Cairn prove-source-built-mantle-fixed-point
// I3).
pub(super) struct CompileProgramRequest<'a> {
    pub(super) id: &'a str,
    pub(super) tree: ArtifactRef,
    pub(super) source_path: &'a str,
    pub(super) crate_name: &'a str,
    pub(super) crate_type: &'a str,
    pub(super) edition: &'a str,
    pub(super) dependencies: &'a [(String, ArtifactRef, String)],
    pub(super) environment: BTreeMap<String, RecipeWord>,
    pub(super) extra_inputs: BTreeMap<String, ArtifactRef>,
    pub(super) extra_args: Vec<RecipeWord>,
    pub(super) generated: &'a BTreeMap<String, ArtifactRef>,
}

pub(crate) use super::patches::Fragment;
pub(super) fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("Rust successor source authoring: {}", message.into()))
}
pub(super) fn lit(text: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: text.into() }],
    }
}
pub(super) fn input(name: &str, path: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: name.into(),
            path: path.into(),
        }],
    }
}
pub(super) fn output(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: name.into(),
            path: String::new(),
        }],
    }
}
fn attached(prefix: &str, name: &str, path: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: prefix.into() }, WordPart::Input {
            name: name.into(),
            path: path.into(),
        }],
    }
}
pub(super) fn product(id: &str, name: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{STAGE}/{id}"),
        output_id: name.into(),
    }
}
pub(super) fn spec(kind: ArtifactKind) -> RecipeOutput {
    RecipeOutput {
        kind,
        bytes_max: 8 * 1024 * 1024 * 1024,
    }
}
pub(super) fn outputs(name: &str, kind: ArtifactKind) -> BTreeMap<String, RecipeOutput> {
    BTreeMap::from([
        (name.into(), spec(kind)),
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
        ("exit-status".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 4,
        }),
    ])
}
fn require(reference: &ArtifactRef) -> Result<(), RunError> {
    if matches!(reference, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("compiler, sysroot and LLVM inputs must have individual producers"))
    }
}
#[derive(Clone)]
pub(super) struct Compiled {
    pub artifact: ArtifactRef,
    pub filename: String,
    pub directory: ArtifactRef,
    pub companions: BTreeMap<String, ArtifactRef>,
    pub generated: BTreeMap<String, ArtifactRef>,
}
pub(super) struct ScriptProducts {
    pub stdout: ArtifactRef,
    pub out_dir: ArtifactRef,
    pub logical_out: String,
}
pub(super) struct Context<'a, 'b> {
    pub request: &'a AuthoringRequest<'b>,
    pub source: ArtifactRef,
    pub compiler: ArtifactRef,
    pub provider: ArtifactRef,
    pub helper: ArtifactRef,
    pub metadata_helper: ArtifactRef,
    pub llvm: BTreeMap<String, ArtifactRef>,
    pub translator: ArtifactRef,
    pub version: String,
    pub prefix: String,
    pub top: String,
    pub steps: Vec<RecipeStep>,
    pub files: BTreeMap<String, String>,
    pub runtime: BTreeMap<String, ArtifactRef>,
    pub bootstrap: bool,
    pub host_provider: ArtifactRef,
    pub source_utility: ArtifactRef,
    pub mrustc_source: ArtifactRef,
    pub build_override: bool,
    pub force_unstable: bool,
    pub reservations: &'a crate::source_built_program_authoring::ContinuationReservationPolicy,
    pub world_generation: usize,
    pub profile_arguments: Vec<RecipeWord>,
    pub incremental: bool,
    pub stage_zero: bool,
    pub generated_current: BTreeMap<String, ArtifactRef>,
    pub cfg_cache: BTreeMap<ArtifactRef, (ArtifactRef, ArtifactRef)>,
    pub sdk_cache: BTreeMap<String, ArtifactRef>,
}
impl Context<'_, '_> {
    pub(super) fn id(&self, suffix: &str) -> String {
        format!("{}.{suffix}", self.prefix)
    }
    pub(super) fn native(&self, role: &str) -> Result<ArtifactRef, RunError> {
        let value = self
            .request
            .predecessor_exports
            .get(&format!("full-source-native-provider:{role}"))
            .ok_or_else(|| error(format!("missing exact native dependency {role}")))?
            .clone();
        require(&value)?;
        Ok(value)
    }
    pub(super) fn exec(&mut self, request: ExecRequest<'_>) {
        let ExecRequest {
            id,
            executable,
            mut inputs,
            arguments,
            mut environment,
            declared,
        } = request;
        inputs.insert("executable".into(), executable);
        inputs.insert("rust-runtime".into(), self.runtime["tree"].clone());
        environment.entry("LD_LIBRARY_PATH".into()).or_insert_with(|| RecipeWord {
            parts: vec![WordPart::Runtime {
                mount: "/mantle-rust-runtime".into(),
                path: String::new(),
            }],
        });
        self.steps.push(RecipeStep {
            id: id.into(),
            inputs,
            outputs: declared,
            operation: RecipeOperation::Exec {
                executable_input: "executable".into(),
                arguments,
                environment,
                runtime_mounts: BTreeMap::from([("/mantle-rust-runtime".into(), "rust-runtime".into())]),
                cwd_input: None,
                cwd_output: None,
                output_seeds: BTreeMap::new(),
                command_state: None,
                guard: None,
                stdin_input: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
                merge_stderr: false,
                invocation_input: None,
            },
        });
    }
    pub(super) fn select(&mut self, id: &str, tree: ArtifactRef, path: &str, kind: ArtifactKind) -> ArtifactRef {
        self.exec(ExecRequest {
            id,
            executable: self.helper.clone(),
            inputs: BTreeMap::from([("source".into(), tree)]),
            arguments: vec![lit("--select"), input("source", path), output("selected")],
            environment: BTreeMap::new(),
            declared: outputs("selected", kind),
        });
        product(id, "selected")
    }
    pub(super) fn current_generated(&self, roots: &BTreeMap<String, ArtifactRef>) -> BTreeMap<String, ArtifactRef> {
        roots
            .iter()
            .map(|(root, reference)| (root.clone(), self.generated_current.get(root).unwrap_or(reference).clone()))
            .collect()
    }
    pub(super) fn project_generated(
        &mut self,
        id: &str,
        tmp: ArtifactRef,
        roots: &BTreeMap<String, ArtifactRef>,
    ) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        let mut result = BTreeMap::new();
        for (index, root) in roots.keys().enumerate() {
            if result.len() >= MAX_GENERATED_ROOTS {
                return Err(error("captured compiler roots exceed limit"));
            }
            let path = root
                .strip_prefix("/tmp/")
                .ok_or_else(|| error("captured compiler root is outside original tmp workspace"))?;
            crate::source_built_recipe::relative(path, false)?;
            let selected = self.select(&format!("{id}.captured-root-{index}"), tmp.clone(), path, ArtifactKind::Tree);
            self.generated_current.insert(root.clone(), selected.clone());
            result.insert(root.clone(), selected);
        }
        Ok(result)
    }
    fn base_compile_args(
        &self,
        request: &CompileProgramRequest<'_>,
        hash: &str,
    ) -> Result<(Vec<RecipeWord>, bool), RunError> {
        let capacity = 32usize
            .saturating_add(request.dependencies.len().saturating_mul(2))
            .saturating_add(request.extra_args.len());
        let mut args = Vec::with_capacity(capacity);
        args.extend([
            input("package", resolve::normalize("", request.source_path)?),
            lit("--crate-name"),
            lit(request.crate_name),
            lit("--crate-type"),
            lit(request.crate_type),
            lit(format!("--edition={}", request.edition)),
            lit("--target"),
            lit(TRIPLE),
            lit("--sysroot"),
            input("sysroot", ""),
            lit("--cap-lints"),
            lit("allow"),
            lit(if self.build_override {
                "-Copt-level=0"
            } else {
                "-Copt-level=3"
            }),
            lit(format!("-Cmetadata={hash}")),
            lit("-Ctarget-feature=-crt-static"),
            lit("-L"),
            input("native-sysroot", "x86_64-linux-musl/lib"),
        ]);
        if self.bootstrap {
            args.extend([lit("--cfg"), lit("bootstrap")]);
        }
        if self.force_unstable {
            args.extend([lit("-Z"), lit("force-unstable-if-unmarked")]);
        }
        if self.build_override {
            args.extend([
                lit("-Cdebug-assertions=off"),
                lit("-Coverflow-checks=off"),
                lit("-Cdebuginfo=0"),
                lit("-Ccodegen-units=256"),
            ]);
        } else {
            args.extend(self.profile_arguments.clone());
        }
        let is_incremental = self.incremental && !self.build_override;
        if is_incremental {
            args.extend([lit("-C"), RecipeWord {
                parts: vec![
                    WordPart::Literal {
                        text: "incremental=".into(),
                    },
                    WordPart::Output {
                        name: "incremental".into(),
                        path: String::new(),
                    },
                ],
            }]);
        }
        if request.extra_inputs.contains_key("dependencies") {
            args.extend([lit("-L"), attached("dependency=", "dependencies", "")]);
        }
        Ok((args, is_incremental))
    }
    fn prepare_compile_inputs<'a>(&self, request: CompileProgramRequest<'a>) -> Result<PreparedCompile<'a>, RunError> {
        let metadata_id = request.id.rsplit_once(".lib.").map_or(request.id, |(unit, _)| unit);
        let hash = blake3::hash(metadata_id.as_bytes()).to_hex()[..16].to_owned();
        let filename = crate_artifact_filename(request.crate_name, request.crate_type, &hash)?;
        let (mut args, is_incremental) = self.base_compile_args(&request, &hash)?;
        let CompileProgramRequest {
            id,
            tree,
            crate_name,
            crate_type,
            dependencies,
            mut environment,
            mut extra_inputs,
            extra_args,
            ..
        } = request;
        extra_inputs.insert("sysroot".into(), self.provider.clone());
        extra_inputs.insert("package".into(), tree);
        extra_inputs.insert("native-sysroot".into(), self.native("native.sysroot")?);
        environment.insert("RUSTC_BOOTSTRAP".into(), lit("1"));
        environment.insert("LD_LIBRARY_PATH".into(), RecipeWord {
            parts: vec![
                WordPart::Input {
                    name: "sysroot".into(),
                    path: "lib".into(),
                },
                WordPart::Literal { text: ":".into() },
                WordPart::Runtime {
                    mount: "/mantle-rust-runtime".into(),
                    path: String::new(),
                },
            ],
        });
        for (index, (name, reference, path)) in dependencies.iter().enumerate() {
            if extra_inputs.len() >= MAX_CRATE_DEPENDENCIES || args.len() >= MAX_CRATE_DEPENDENCIES.saturating_mul(2) {
                return Err(error("crate dependency count exceeds limit"));
            }
            let alias = format!("dependency-{index}");
            extra_inputs.insert(alias.clone(), reference.clone());
            args.push(lit("--extern"));
            args.push(attached(&format!("{name}="), &alias, path));
        }
        args.extend(extra_args);
        let readonly_input_roots = collect_readonly_input_roots(&extra_inputs);
        Ok(PreparedCompile {
            id,
            crate_name,
            crate_type,
            filename,
            hash,
            is_incremental,
            args,
            environment,
            extra_inputs,
            readonly_input_roots,
        })
    }
    fn compile_direct_link_stage(
        &mut self,
        prepared: &mut PreparedCompile<'_>,
        generated: &BTreeMap<String, ArtifactRef>,
    ) -> Result<DirectLinkStageResult, RunError> {
        prepared.args.extend([
            lit("-Csave-temps"),
            lit("-Clinker-flavor=gcc"),
            attached("-Clinker=", "package", "target-wrappers/cc"),
        ]);
        if prepared.crate_type == "rlib,dylib" {
            prepared.args.extend([
                lit("--out-dir"),
                output("link-work"),
                lit(format!("-Cextra-filename=-{}", prepared.hash)),
            ]);
        } else {
            prepared.args.extend([lit("-o"), RecipeWord {
                parts: vec![WordPart::Output {
                    name: "link-work".into(),
                    path: prepared.filename.clone(),
                }],
            }]);
        }
        prepared.environment.insert("MANTLE_CAIRN_LINK_RESPONSE".into(), RecipeWord {
            parts: vec![WordPart::Output {
                name: "link-work".into(),
                path: "native-link.argv".into(),
            }],
        });
        prepared.environment.insert("MANTLE_CAIRN_LINK_WORK".into(), output("link-work"));
        prepared.environment.insert("MANTLE_CAIRN_TARGET_CC".into(), input("package", "target-wrappers/cc"));
        prepared.environment.insert("TMPDIR".into(), output("link-work"));
        let compile_id = format!("{}.rustc", prepared.id);
        let mut declared = outputs("link-work", ArtifactKind::Tree);
        if prepared.is_incremental {
            declared.insert("incremental".into(), spec(ArtifactKind::Tree));
        }
        let native_cwd = prepared.environment.get("CARGO_MANIFEST_DIR").cloned();
        let compile_args = std::mem::take(&mut prepared.args);
        let compile_env = std::mem::take(&mut prepared.environment);
        self.compiler_exec(CompilerExecRequest {
            id: &compile_id,
            inputs: prepared.extra_inputs.clone(),
            arguments: compile_args,
            environment: compile_env,
            declared,
            generated,
            readonly_input_roots: &prepared.readonly_input_roots,
        })?;
        let compiled_generated = self.project_generated(
            &format!("{}.compiled", prepared.id),
            product(&compile_id, "generated-tmp"),
            generated,
        )?;
        prepared.extra_inputs.remove("rustc");
        prepared.extra_inputs.retain(|name, _| !name.starts_with("package-field-"));
        prepared.extra_inputs.insert("rust-runtime".into(), self.runtime["tree"].clone());
        Ok((compile_id, native_cwd, compiled_generated))
    }
    fn link_direct_artifact(
        &mut self,
        prepared: PreparedCompile<'_>,
        compile_id: &str,
        native_cwd: Option<RecipeWord>,
        compiled_generated: &BTreeMap<String, ArtifactRef>,
    ) -> Result<(ArtifactRef, BTreeMap<String, ArtifactRef>), RunError> {
        let mut recipe = empty_link_recipe();
        let link_id = format!("{}.link", prepared.id);
        let controller = self
            .llvm
            .get("llvm-native-controller")
            .ok_or_else(|| error("source linker lacks original native controller"))?
            .clone();
        let commands_max = crate::source_built_recipe::controller::reserve_native_commands(
            self.reservations,
            &format!("{link_id}.native"),
            1,
            crate::source_built_recipe::STEP_COUNT_MAX,
        )?;
        // Original compile::Assemble installs the selected stage-1 compiler
        // in sysroot(compiler)/bin/rustc. The genuine target wrapper uses
        // that logical path to choose its dynamic-compiler branch.
        let logical_output = if prepared.crate_type == "bin" && prepared.crate_name == "rustc_main" {
            "stage1/bin/rustc".to_owned()
        } else {
            prepared.filename.clone()
        };
        let artifact =
            super::translation::append_link_response(&mut recipe, super::translation::LinkResponseRequest {
                request: self.request,
                id: &link_id,
                inputs: prepared.extra_inputs,
                link_work: product(compile_id, "link-work"),
                native_runtime: self.runtime["tree"].clone(),
                runtime_mounts: BTreeMap::from([("/mantle-rust-runtime".into(), "rust-runtime".into())]),
                output_name: "artifact",
                output_kind: if prepared.crate_type == "bin" {
                    ArtifactKind::Executable
                } else {
                    ArtifactKind::Object
                },
                generated: compiled_generated,
                native_cwd,
                readonly_input_roots: prepared.readonly_input_roots.into_iter().collect(),
                native_controller: controller,
                native_helper: self.translator.clone(),
                logical_output: &logical_output,
                commands_max,
            })?;
        self.steps.extend(recipe.steps);
        let generated = if compiled_generated.is_empty() {
            BTreeMap::new()
        } else {
            let tmp = recipe
                .exports
                .get(&format!("{}.link.generated-tmp", prepared.id))
                .ok_or_else(|| error("original linker omitted its actual temporary workspace"))?
                .clone();
            self.project_generated(&format!("{}.linked", prepared.id), tmp, compiled_generated)?
        };
        Ok((artifact, generated))
    }
    fn package_direct_link_output(
        &mut self,
        meta: DirectLinkOutputMeta<'_>,
        artifact: ArtifactRef,
        generated: BTreeMap<String, ArtifactRef>,
    ) -> Compiled {
        if meta.crate_type == "rlib,dylib" {
            let rlib_name = format!("lib{}-{}.rlib", meta.crate_name, meta.hash);
            let rlib = self.select(
                &format!("{}.rlib", meta.id),
                product(&meta.compile_id, "link-work"),
                &rlib_name,
                ArtifactKind::Archive,
            );
            let directory_id = format!("{}.crate-directory", meta.id);
            self.steps.push(RecipeStep {
                id: directory_id.clone(),
                inputs: BTreeMap::from([("rlib".into(), rlib.clone()), ("dylib".into(), artifact.clone())]),
                outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
                operation: RecipeOperation::AssembleTree {
                    output: "tree".into(),
                    entries: BTreeMap::from([
                        (rlib_name.clone(), "rlib".into()),
                        (meta.filename.clone(), "dylib".into()),
                    ]),
                },
            });
            Compiled {
                artifact: rlib,
                filename: rlib_name,
                directory: product(&directory_id, "tree"),
                companions: BTreeMap::from([(meta.filename, artifact)]),
                generated,
            }
        } else {
            let directory = self.artifact_directory(meta.id, &meta.filename, artifact.clone());
            Compiled {
                artifact,
                filename: meta.filename,
                directory,
                companions: BTreeMap::new(),
                generated,
            }
        }
    }
    fn compile_direct_link(
        &mut self,
        mut prepared: PreparedCompile<'_>,
        generated: &BTreeMap<String, ArtifactRef>,
    ) -> Result<Compiled, RunError> {
        let (compile_id, native_cwd, compiled_generated) = self.compile_direct_link_stage(&mut prepared, generated)?;
        let meta = DirectLinkOutputMeta {
            id: prepared.id,
            crate_name: prepared.crate_name,
            crate_type: prepared.crate_type,
            hash: prepared.hash.clone(),
            filename: prepared.filename.clone(),
            compile_id: compile_id.clone(),
        };
        let (artifact, linked_generated) =
            self.link_direct_artifact(prepared, &compile_id, native_cwd, &compiled_generated)?;
        Ok(self.package_direct_link_output(meta, artifact, linked_generated))
    }
    pub(super) fn compile_program(&mut self, request: CompileProgramRequest<'_>) -> Result<Compiled, RunError> {
        let generated = self.current_generated(request.generated);
        let mut prepared = self.prepare_compile_inputs(request)?;
        let is_direct_link = matches!(prepared.crate_type, "bin" | "proc-macro" | "dylib" | "rlib,dylib");
        if is_direct_link {
            return self.compile_direct_link(prepared, &generated);
        }
        prepared.args.extend([lit("-o"), output("artifact")]);
        let mut declared = outputs("artifact", ArtifactKind::Archive);
        if prepared.is_incremental {
            declared.insert("incremental".into(), spec(ArtifactKind::Tree));
        }
        let id = prepared.id;
        let filename = prepared.filename;
        self.compiler_exec(CompilerExecRequest {
            id,
            inputs: prepared.extra_inputs,
            arguments: prepared.args,
            environment: prepared.environment,
            declared,
            generated: &generated,
            readonly_input_roots: &prepared.readonly_input_roots,
        })?;
        let artifact = product(id, "artifact");
        let directory = self.artifact_directory(id, &filename, artifact.clone());
        let generated = self.project_generated(id, product(id, "generated-tmp"), &generated)?;
        Ok(Compiled {
            artifact,
            filename,
            directory,
            companions: BTreeMap::new(),
            generated,
        })
    }
    fn artifact_directory(&mut self, id: &str, filename: &str, artifact: ArtifactRef) -> ArtifactRef {
        let id = format!("{id}.crate-directory");
        self.steps.push(RecipeStep {
            id: id.clone(),
            inputs: BTreeMap::from([("artifact".into(), artifact)]),
            outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: BTreeMap::from([(filename.into(), "artifact".into())]),
            },
        });
        product(&id, "tree")
    }
    fn stage_generated_tmp(
        &mut self,
        id: &str,
        generated: &BTreeMap<String, ArtifactRef>,
    ) -> Result<ArtifactRef, RunError> {
        let mut seed_inputs = BTreeMap::new();
        let mut entries = BTreeMap::new();
        for (index, (root, tree)) in generated.iter().enumerate() {
            if seed_inputs.len() >= MAX_GENERATED_ROOTS || entries.len() >= MAX_GENERATED_ROOTS {
                return Err(error("captured source output root count exceeds limit"));
            }
            require(tree)?;
            let path = root
                .strip_prefix("/tmp/")
                .ok_or_else(|| error("captured source output is outside original temporary workspace"))?;
            crate::source_built_recipe::relative(path, false)?;
            let alias = format!("root-{index}");
            seed_inputs.insert(alias.clone(), tree.clone());
            entries.insert(path.into(), alias);
        }
        let seed = format!("{id}.generated-tmp");
        self.steps.push(RecipeStep {
            id: seed.clone(),
            inputs: seed_inputs,
            outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries,
            },
        });
        Ok(product(&seed, "tree"))
    }
    fn write_invocation_step(
        &mut self,
        id: &str,
        invocation: &crate::source_built_recipe::RecipeInvocation,
    ) -> Result<ArtifactRef, RunError> {
        let text = serde_json::to_string(invocation)
            .map_err(|reason| error(format!("source compiler invocation: {reason}")))?;
        let frame = format!("{id}.invocation");
        let bytes_max = u64::try_from(text.len()).map_err(|_| error("source compiler invocation exceeds u64"))?;
        self.steps.push(RecipeStep {
            id: frame.clone(),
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
        Ok(product(&frame, "invocation"))
    }
    fn compiler_exec(&mut self, request: CompilerExecRequest<'_>) -> Result<(), RunError> {
        let CompilerExecRequest {
            id,
            mut inputs,
            arguments,
            environment,
            mut declared,
            generated,
            readonly_input_roots,
        } = request;
        let cwd = environment.get("CARGO_MANIFEST_DIR").cloned();
        let mut workspace_mounts = BTreeMap::new();
        let mut output_seeds = BTreeMap::new();
        if !generated.is_empty() {
            let seed_tree = self.stage_generated_tmp(id, generated)?;
            inputs.insert("generated-tmp-seed".into(), seed_tree);
            declared.insert("generated-tmp".into(), spec(ArtifactKind::Tree));
            output_seeds.insert("generated-tmp".into(), "generated-tmp-seed".into());
            workspace_mounts.insert("/tmp".into(), crate::source_built_recipe::RecipeWorkspaceMount {
                output: "generated-tmp".into(),
                path: String::new(),
            });
        }
        let invocation = crate::source_built_recipe::RecipeInvocation {
            arguments,
            environment,
            cwd,
            argv0: None,
            executable_path: None,
            workspace_mounts,
            readonly_input_roots: readonly_input_roots.to_vec(),
            process_attributes: None,
            descriptors: None,
        };
        let invocation_ref = self.write_invocation_step(id, &invocation)?;
        inputs.insert("invocation".into(), invocation_ref);
        inputs.insert("executable".into(), self.compiler.clone());
        inputs.insert("rust-runtime".into(), self.runtime["tree"].clone());
        self.steps.push(RecipeStep {
            id: id.into(),
            inputs,
            outputs: declared,
            operation: RecipeOperation::Exec {
                executable_input: "executable".into(),
                invocation_input: Some("invocation".into()),
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::from([("/mantle-rust-runtime".into(), "rust-runtime".into())]),
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                merge_stderr: false,
                output_seeds,
                command_state: None,
                guard: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
            },
        });
        Ok(())
    }
}

fn collect_readonly_input_roots(extra_inputs: &BTreeMap<String, ArtifactRef>) -> Vec<String> {
    // Crate and Cairn-helper sources are all genuine package Trees.
    extra_inputs
        .keys()
        .filter(|name| {
            matches!(
                name.as_str(),
                "package" | "sysroot" | "native-sysroot" | "metadata" | "source-overlay" | "dependencies"
            ) || name.starts_with("dependency-")
                || name.starts_with("search-")
        })
        .cloned()
        .collect()
}

fn empty_link_recipe() -> crate::source_built_recipe::SourceRecipe {
    crate::source_built_recipe::SourceRecipe {
        schema: crate::source_built_recipe::SCHEMA.into(),
        stage_id: STAGE.into(),
        preparation: crate::source_built_recipe::RecipePreparation {
            tool: "original-rust-successor".into(),
            provenance: "original release crate graph".into(),
        },
        steps: Vec::new(),
        timeout_groups: Vec::new(),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
    }
}

fn crate_artifact_filename(crate_name: &str, crate_type: &str, hash: &str) -> Result<String, RunError> {
    match crate_type {
        "rlib" | "lib" => Ok(format!("lib{crate_name}-{hash}.rlib")),
        "proc-macro" | "dylib" | "rlib,dylib" => Ok(format!("lib{crate_name}-{hash}.so")),
        "bin" => Ok(crate_name.into()),
        _ => Err(error(format!("unlowered source crate type {crate_type}"))),
    }
}

fn package_environment(package: &Package, version: &str) -> Result<BTreeMap<String, RecipeWord>, RunError> {
    let mut parts = package.version.splitn(2, '-');
    let numbers = parts.next().unwrap_or("").split('.').collect::<Vec<_>>();
    let pre = parts.next().unwrap_or("");
    let mut env = BTreeMap::from([
        ("CARGO_PKG_NAME".into(), lit(package.name.as_str())),
        ("CARGO_PKG_VERSION".into(), lit(package.version.as_str())),
        ("HOST".into(), lit(TRIPLE)),
        ("TARGET".into(), lit(TRIPLE)),
        ("PROFILE".into(), lit("release")),
        ("OPT_LEVEL".into(), lit("3")),
        ("DEBUG".into(), lit("false")),
        ("NUM_JOBS".into(), lit("1")),
        ("RUSTC_BOOTSTRAP".into(), lit("1")),
        ("CFG_RELEASE".into(), lit(version)),
        ("CFG_RELEASE_CHANNEL".into(), lit("stable")),
        ("CFG_VERSION".into(), lit(version)),
        ("CFG_RELEASE_NUM".into(), lit(version)),
        ("CFG_LIBDIR_RELATIVE".into(), lit("lib")),
        ("CFG_DEFAULT_CODEGEN_BACKEND".into(), lit("llvm")),
        ("CFG_DISABLE_UNSTABLE_FEATURES".into(), lit("1")),
        ("CFG_COMPILER_HOST_TRIPLE".into(), lit(TRIPLE)),
        ("DOC_RUST_LANG_ORG_CHANNEL".into(), lit("stable")),
        ("LZMA_API_STATIC".into(), lit("1")),
        ("LIBZ_SYS_STATIC".into(), lit("1")),
        ("CARGO_PKG_VERSION_MAJOR".into(), lit(numbers.first().copied().unwrap_or("0"))),
        ("CARGO_PKG_VERSION_MINOR".into(), lit(numbers.get(1).copied().unwrap_or("0"))),
        ("CARGO_PKG_VERSION_PATCH".into(), lit(numbers.get(2).copied().unwrap_or("0"))),
        ("CARGO_PKG_VERSION_PRE".into(), lit(pre)),
        ("CARGO_MANIFEST_DIR".into(), input("package", "")),
    ]);
    for feature in &package.features {
        if env.len() >= MAX_PACKAGE_ENV_VARS {
            return Err(error("package environment variable count exceeds limit"));
        }
        env.insert(format!("CARGO_FEATURE_{}", feature.replace('-', "_").to_uppercase()), lit("1"));
    }
    if let Some(links) = &package.links {
        env.insert("CARGO_MANIFEST_LINKS".into(), lit(links));
    }
    Ok(env)
}
fn library(package: &Package, sources: &resolve::Sources) -> Option<(String, String, String)> {
    let lib = package.manifest.get("lib");
    let path = lib.and_then(|v| v.get("path")).and_then(toml::Value::as_str).unwrap_or("src/lib.rs");
    if lib.is_none() && !sources.members.contains(&format!("{}/{path}", package.directory)) {
        return None;
    }
    let name = lib
        .and_then(|v| v.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or(&package.name)
        .replace('-', "_");
    let kind = if lib.and_then(|v| v.get("proc-macro")).and_then(toml::Value::as_bool) == Some(true) {
        "proc-macro"
    } else {
        "rlib"
    };
    Some((name, path.into(), kind.into()))
}
