//! Whole-graph lowering of the original Cargo-free Mantle plan.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use super::Stage;
use super::UnitSource;
use super::aws;
use super::compression;
use super::error;
use super::input;
use super::literal;
use super::metadata;
use super::native;
use super::output;
use super::prefixed;
use super::runtime_word as mounted;
use super::rust_probes;
use crate::errors::RunError;
use crate::rust_plan::CargoFreeUnitTopology;
use crate::rust_plan::RustUnitDerivationSummary;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_program_authoring::AuthoredPrograms;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::SourceRecipe;

pub(super) fn source_files() -> BTreeMap<String, String> {
    let mut files = BTreeMap::from([(
        metadata::METADATA_HELPER_PATH.into(),
        metadata::metadata_helper_source_with_native(
            native::CC_PROCESS_SOURCE,
            compression::NATIVE_REQUEST_HELPER_SOURCE,
        ),
    )]);
    files.extend(native::source_files());
    files.extend(aws::source_files());
    files
}

fn mounted_directory(mount: &str, path: &str) -> crate::source_built_recipe::RecipeWord {
    let mut word = mounted(mount, path);
    word.parts.push(crate::source_built_recipe::WordPart::DirectorySeparator {});
    word
}

/// Input mounts and environment authority exported by one runtime stage.
type RuntimeAuthority = (BTreeMap<String, ArtifactRef>, BTreeMap<String, String>);

fn runtime(request: &AuthoringRequest<'_>) -> Result<RuntimeAuthority, RunError> {
    const MAX_RUNTIME_MOUNTS: usize = 32;
    let prefixes = crate::source_built_native_programs::logical_prefixes(request)?;
    let mut inputs = BTreeMap::new();
    let mut mounts = BTreeMap::new();
    for (stage, export, alias, destination) in [
        ("full-source-native-provider", "native.provider", "native-provider-runtime", prefixes.provider),
        ("full-source-native-provider", "native.gcc-tree", "native-gcc-runtime", prefixes.gcc),
        ("full-source-native-provider", "native.musl-tree", "native-musl-runtime", prefixes.musl),
        ("full-source-native-provider", "native.binutils-tree", "native-binutils-runtime", prefixes.binutils),
        ("full-source-rust-provider", "rust-runtime", "rust-runtime", "/mantle-rust-runtime".into()),
    ] {
        if inputs.len() >= MAX_RUNTIME_MOUNTS || mounts.len() >= MAX_RUNTIME_MOUNTS {
            return Err(error("runtime mount table bound exceeded"));
        }
        let reference = request
            .predecessor_exports
            .get(&format!("{stage}:{export}"))
            .ok_or_else(|| error(format!("missing exact original runtime export {stage}:{export}")))?;
        inputs.insert(alias.into(), reference.clone());
        mounts.insert(destination, alias.into());
    }
    Ok((inputs, mounts))
}

impl Stage<'_> {
    pub(super) fn image_word(
        &mut self,
        inputs: &mut BTreeMap<String, ArtifactRef>,
        text: &str,
    ) -> Result<crate::source_built_recipe::RecipeWord, RunError> {
        if !text.contains(['/', '\\']) {
            return Ok(literal(text));
        }
        crate::source_built_recipe::validate_text(text)?;
        let id = format!("image-data-{:06}", self.steps.len());
        self.steps.push(RecipeStep {
            id: id.clone(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("text".into(), RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: (text.len() as u64).max(1),
            })]),
            operation: RecipeOperation::WriteText {
                output: "text".into(),
                text: text.into(),
            },
        });
        inputs.insert(id.clone(), self.produced(&id, "text"));
        Ok(crate::source_built_recipe::RecipeWord {
            parts: vec![crate::source_built_recipe::WordPart::TextInput { name: id }],
        })
    }
    pub(super) fn link_product(
        &mut self,
        id: &str,
        mut inputs: BTreeMap<String, ArtifactRef>,
        link_work: ArtifactRef,
        output_name: &str,
        mut readonly_trees: BTreeSet<String>,
    ) -> Result<ArtifactRef, RunError> {
        readonly_trees.extend(
            [
                "mantle-source",
                "vendor-inputs",
                "rust-provider",
                "native-sysroot",
                "package",
            ]
            .into_iter()
            .map(str::to_owned),
        );
        readonly_trees.extend(self.runtime_bindings.keys().cloned());
        // Only actual directory capabilities belong to the native read-only roots;
        // compiler images and source-data framing inputs are not native SDK Trees.
        inputs.retain(|name, _| readonly_trees.contains(name));
        let rust_runtime = self.predecessor("full-source-rust-provider", "rust-runtime")?;
        let native_controller = self.predecessor("full-source-rust-provider", "native-controller")?;
        let native_helper = self.predecessor("full-source-rust-provider", "native-source-boundary")?;
        let commands_max = crate::source_built_recipe::controller::reserve_native_commands(
            self.reservations,
            &format!("{id}.native"),
            1,
            crate::source_built_recipe::STEP_COUNT_MAX,
        )?;
        let runtime_mounts = self.runtime_mounts()?;
        let mut program = self.take_program();
        let product = crate::source_built_rust_programs::translation::append_link_response(
            &mut program,
            crate::source_built_rust_programs::translation::LinkResponseRequest {
                request: self.request,
                id,
                inputs,
                link_work,
                native_runtime: rust_runtime,
                runtime_mounts,
                output_name,
                output_kind: ArtifactKind::Executable,
                generated: &BTreeMap::new(),
                native_cwd: Some(input("mantle-source", "")),
                readonly_input_roots: readonly_trees,
                native_controller,
                native_helper,
                logical_output: &format!("{id}/{output_name}"),
                commands_max,
            },
        )?;
        self.steps = program.steps;
        self.timeout_groups = program.timeout_groups;
        Ok(product)
    }
    pub fn runtime_mounts(&self) -> Result<BTreeMap<String, String>, RunError> {
        Ok(self.runtime_aliases.clone())
    }

    pub(super) fn take_program(&mut self) -> SourceRecipe {
        SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: self.id.clone(),
            preparation: crate::source_built_recipe::RecipePreparation {
                tool: "mantle-source-author".into(),
                provenance: "original source graph".into(),
            },
            steps: std::mem::take(&mut self.steps),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: std::mem::take(&mut self.timeout_groups),
        }
    }

    fn native_tool_inputs(
        &self,
        script_inputs: &BTreeMap<String, ArtifactRef>,
        script_environment: &BTreeMap<String, crate::source_built_recipe::RecipeWord>,
        metadata_bindings: &BTreeMap<String, ArtifactRef>,
    ) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        const MAX_NATIVE_TOOL_INPUTS: usize = 2_048;
        let native = |name| self.predecessor("full-source-native-provider", name);
        let mut inputs = self.runtime_bindings.clone();
        for (name, export) in [("native-gcc", "native.gcc"), ("native-ar", "native.ar")] {
            if inputs.len() >= MAX_NATIVE_TOOL_INPUTS {
                return Err(error("native tool input bound exceeded"));
            }
            inputs.insert(name.into(), native(export)?);
        }
        for (key, word) in script_environment {
            if matches!(key.as_str(), metadata::SCRIPT_ENVIRONMENT_VARIABLE | metadata::COMPILE_ENVIRONMENT_VARIABLE) {
                continue;
            }
            for part in &word.parts {
                let name = match part {
                    crate::source_built_recipe::WordPart::Input { name, .. }
                    | crate::source_built_recipe::WordPart::TextInput { name }
                    | crate::source_built_recipe::WordPart::TextSlice { name, .. } => name,
                    _ => continue,
                };
                if matches!(name.as_str(), "package" | "cc-work") {
                    continue;
                }
                if let Some(reference) = script_inputs.get(name) {
                    if inputs.len() >= MAX_NATIVE_TOOL_INPUTS {
                        return Err(error("native tool input bound exceeded"));
                    }
                    inputs.insert(name.clone(), reference.clone());
                } else if !inputs.contains_key(name) {
                    return Err(error(format!("native inherited environment lacks exact input {name}")));
                }
            }
        }
        inputs.extend(metadata_bindings.clone());
        inputs.insert(
            "rust-provider".into(),
            self.predecessor("full-source-rust-provider", "full-source-rust-provider")?,
        );
        Ok(inputs)
    }

    fn native_tool_environment(
        &self,
        provider_prefix: &str,
        provider_lib: &str,
    ) -> Result<BTreeMap<String, crate::source_built_recipe::RecipeWord>, RunError> {
        let mut environment = BTreeMap::from([
            ("MANTLE_GCC_ASSEMBLER".into(), mounted(provider_prefix, "bin/as")),
            ("MANTLE_GCC_LINKER".into(), mounted(provider_prefix, "bin/ld")),
            ("MANTLE_GCC_LINK_LIBC".into(), mounted(provider_prefix, format!("{provider_lib}/libc.so"))),
            ("MANTLE_GCC_LINK_LIBM".into(), mounted(provider_prefix, format!("{provider_lib}/libc.so"))),
            ("MANTLE_GCC_LINK_LIBGCC".into(), mounted(provider_prefix, format!("{provider_lib}/libgcc.a"))),
            ("MANTLE_GCC_LINK_LIBGCC_EH".into(), mounted(provider_prefix, format!("{provider_lib}/libgcc_eh.a"))),
            ("MANTLE_GCC_LINK_LIBGCC_S".into(), mounted(provider_prefix, format!("{provider_lib}/libgcc_s.so.1"))),
            ("MANTLE_GCC_LINK_CRT".into(), mounted(provider_prefix, provider_lib)),
        ]);
        let mut library_path = mounted("/mantle-rust-runtime", "");
        library_path.parts.push(crate::source_built_recipe::WordPart::Literal { text: ":".into() });
        library_path.parts.extend(mounted(provider_prefix, provider_lib).parts);
        let host = crate::source_built_rust_programs::source_route(self.request.source_roots)?.host_triple;
        for member in ["lib".to_owned(), format!("lib/rustlib/{host}/lib")] {
            library_path.parts.push(crate::source_built_recipe::WordPart::Literal { text: ":".into() });
            library_path.parts.extend(input("rust-provider", &member).parts);
        }
        environment.insert("LD_LIBRARY_PATH".into(), library_path);
        Ok(environment)
    }

    fn native_tools(
        &self,
        helpers: (ArtifactRef, ArtifactRef, ArtifactRef),
        script_inputs: &BTreeMap<String, ArtifactRef>,
        script_environment: &BTreeMap<String, crate::source_built_recipe::RecipeWord>,
        metadata_bindings: &BTreeMap<String, ArtifactRef>,
    ) -> Result<native::NativeRequestTools, RunError> {
        let (helper, phase_helper, package) = helpers;
        let prefixes = crate::source_built_native_programs::logical_prefixes(self.request)?;
        let native = |name| self.predecessor("full-source-native-provider", name);
        let inputs = self.native_tool_inputs(script_inputs, script_environment, metadata_bindings)?;
        let provider_lib = "x86_64-linux-musl/lib";
        let environment = self.native_tool_environment(&prefixes.provider, provider_lib)?;
        Ok(native::NativeRequestTools {
            native: native::NativeToolchain {
                driver: inputs["native-gcc"].clone(),
                splitter: native("native.gcc-splitter")?,
                cc1: native("native.cc1")?,
                cc1_image: mounted(&prefixes.gcc, "libexec/gcc/x86_64-unknown-linux-musl/10.5.0/cc1"),
                assembler: native("native.as")?,
                archiver: inputs["native-ar"].clone(),
                inputs,
                arguments: vec![
                    prefixed("-B", mounted_directory(&prefixes.provider, "bin")),
                    prefixed("-B", mounted_directory(&prefixes.provider, "lib/gcc/x86_64-unknown-linux-musl/10.5.0")),
                    prefixed("--sysroot=", mounted(&prefixes.provider, "x86_64-linux-musl")),
                    prefixed(
                        "-Wl,-dynamic-linker,",
                        mounted(&prefixes.provider, format!("{provider_lib}/ld-musl-x86_64.so.1")),
                    ),
                    prefixed("-Wl,-rpath,", mounted(&prefixes.provider, provider_lib)),
                ],
                environment,
                runtime_mounts: self.runtime_mounts()?,
                assembler_arguments: Vec::new(),
            },
            helper,
            phase_helper,
            package,
            compiler_program: input("native-gcc", ""),
            archiver_program: input("native-ar", ""),
            assembler_image: mounted(&prefixes.provider, "bin/as"),
        })
    }

    fn source_path(&self, reference: &ArtifactRef) -> Result<PathBuf, RunError> {
        let ArtifactRef::Source { role, path } = reference else {
            return Err(error("preparation inspection requires original source tree"));
        };
        Ok(self.request.source_roots.get(role).ok_or_else(|| error("missing original source role"))?.join(path))
    }

    fn metadata_inputs(
        &self,
        unit: &RustUnitDerivationSummary,
        generators: &BTreeMap<String, Generator>,
    ) -> Result<(Vec<metadata::MetadataInput>, BTreeMap<String, ArtifactRef>), RunError> {
        const MAX_METADATA_INPUTS: usize = 4_096;
        let capacity = unit.consumed_host_artifacts.len().saturating_add(unit.metadata_dependencies.len());
        let mut result = Vec::with_capacity(capacity.min(MAX_METADATA_INPUTS));
        let mut resolvers = BTreeMap::new();
        let mut selected = BTreeSet::new();
        for host in &unit.consumed_host_artifacts {
            if host.target_kind != "custom-build" {
                continue;
            }
            let id =
                host.producer_unit_id.as_ref().ok_or_else(|| error("build-script metadata has no exact producer"))?;
            if !selected.insert((id.clone(), None)) {
                continue;
            }
            if result.len() >= MAX_METADATA_INPUTS || resolvers.len() >= MAX_METADATA_INPUTS {
                return Err(error("metadata input table bound exceeded"));
            }
            let generated =
                generators.get(id).ok_or_else(|| error(format!("metadata precedes original generator {id}")))?;
            resolvers.insert(format!("generated-{}", generated.alias), generated.out_dir.clone());
            result.push(generated.metadata(None));
        }
        for dependency in &unit.metadata_dependencies {
            let id =
                dependency.producer_unit_id.as_ref().ok_or_else(|| error("linked metadata has no exact producer"))?;
            if !selected.insert((id.clone(), Some(dependency.links.clone()))) {
                continue;
            }
            if result.len() >= MAX_METADATA_INPUTS || resolvers.len() >= MAX_METADATA_INPUTS {
                return Err(error("linked metadata input table bound exceeded"));
            }
            let generated = generators
                .get(id)
                .ok_or_else(|| error(format!("linked metadata precedes original generator {id}")))?;
            // These original native metadata algorithms publish OUT_DIR paths;
            // ring and mimalloc publish only rustc link directives, not DEP paths.
            if matches!(generated.package_name.as_str(), "aws-lc-sys" | "bzip2-sys" | "lzma-sys" | "zstd-sys") {
                resolvers.insert(format!("generated-{}", generated.alias), generated.out_dir.clone());
            }
            // Unlike AWS and bzip2, these original scripts export include paths
            // in the original source package, not copied OUT_DIR headers.
            if matches!(generated.package_name.as_str(), "lzma-sys" | "zstd-sys") {
                resolvers.insert(format!("source-{}", generated.alias), generated.package.clone());
            }
            result.push(generated.metadata(Some(dependency.links.clone())));
        }
        Ok((result, resolvers))
    }
}

struct Generator {
    stdout: ArtifactRef,
    out_dir: ArtifactRef,
    package: ArtifactRef,
    package_name: String,
    alias: String,
}
impl Generator {
    fn metadata(&self, links: Option<String>) -> metadata::MetadataInput {
        metadata::MetadataInput {
            stdout: self.stdout.clone(),
            out_dir: self.out_dir.clone(),
            consumer_out_dir: format!("generated-{}", self.alias),
            source_package: self.package.clone(),
            consumer_package: format!("source-{}", self.alias),
            links,
        }
    }
}

fn source_overlay(source: &UnitSource) -> metadata::LibraryOverlaySource {
    metadata::LibraryOverlaySource {
        original: source.original.clone(),
        compiler_path: source.compiler_path.clone(),
        replacements: Vec::new(),
        append: Vec::new(),
    }
}

#[derive(serde::Serialize)]
struct SourceUnitPlan<'a> {
    schema: &'static str,
    stage_id: &'a str,
    source_roots: &'a BTreeMap<SourceAuthorityRole, PathBuf>,
    unit_graph: &'a crate::rust_plan::UnitDerivationGraphSummary,
    non_claim: &'static str,
}

pub(super) fn author(request: &AuthoringRequest<'_>) -> Result<AuthoredPrograms, RunError> {
    const MAX_AUTHORED_FILES: usize = 64;
    let mut files = BTreeMap::new();
    let mut exports = BTreeMap::new();
    let source_root = request
        .source_roots
        .get(&SourceAuthorityRole::MantleSource)
        .ok_or_else(|| error("missing continuation policy source"))?;
    let reservations = crate::source_built_program_authoring::read_continuation_policy(source_root)?;
    for (ordinal, id) in [("stage1", "mantle-stage1"), ("stage2", "mantle-stage2")] {
        let (runtime_bindings, runtime_aliases) = runtime(request)?;
        let mut stage = Stage {
            request,
            id: id.into(),
            runtime_root: request.scratch_root.join("cargo-free-fixed-point").join(ordinal).join("recipe"),
            steps: Vec::new(),
            products: BTreeMap::new(),
            lib_producers: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            runtime_bindings,
            runtime_aliases,
            metadata_helper: None,
            metadata_resolvers: BTreeMap::new(),
            reservations: &reservations,
            timeout_groups: Vec::new(),
        };
        let topology = stage.topology()?;
        debug_assert!(topology.graph.ready);
        debug_assert!(!topology.graph.derivations.is_empty());
        let unit_plan = SourceUnitPlan {
            schema: "mantle-source-unit-derivation-plan-v1",
            stage_id: id,
            source_roots: request.source_roots,
            unit_graph: &topology.graph,
            non_claim: "inert source-only planner facts; no recipe execution, compiler correctness, fixed-point proof or release eligibility",
        };
        if files.len() >= MAX_AUTHORED_FILES {
            return Err(error("authored file table bound exceeded"));
        }
        files.insert(
            format!("bootstrap/source-built/{id}.unit-plan.json"),
            serde_json::to_string_pretty(&unit_plan).map_err(|e| error(e.to_string()))?,
        );
        lower(&mut stage, &topology)?;
        const MAX_AUTHORED_EXPORTS: usize = 256;
        let recipe = stage.finish(&topology)?;
        for (name, reference) in &recipe.exports {
            if exports.len() >= MAX_AUTHORED_EXPORTS {
                return Err(error("authored export table bound exceeded"));
            }
            exports.insert(format!("{id}:{name}"), reference.clone());
        }
        if files.len() >= MAX_AUTHORED_FILES {
            return Err(error("authored file table bound exceeded"));
        }
        files.insert(
            format!("bootstrap/source-built/{id}.json"),
            serde_json::to_string_pretty(&recipe).map_err(|e| error(e.to_string()))?,
        );
    }
    Ok(AuthoredPrograms { files, exports })
}

struct LowerHelpers {
    metadata: ArtifactRef,
    phase: ArtifactRef,
    aws: ArtifactRef,
    original_aws: Option<ArtifactRef>,
}

struct UnitSchedules {
    probe: Option<rust_probes::ProbeSchedule>,
    native: Option<native::NativeSchedule>,
    compression: Option<compression::CompressionSchedule>,
    aws: Option<aws::AwsSchedule>,
}

struct UnitFrameState {
    compiler_inputs: BTreeMap<String, ArtifactRef>,
    compiler_arguments: Vec<crate::source_built_recipe::RecipeWord>,
    compiler_environment: BTreeMap<String, crate::source_built_recipe::RecipeWord>,
    script_inputs: BTreeMap<String, ArtifactRef>,
    script_environment: BTreeMap<String, crate::source_built_recipe::RecipeWord>,
    metadata_bindings: BTreeMap<String, ArtifactRef>,
}

fn package_key_for_source(source: &UnitSource) -> &str {
    match &source.package {
        ArtifactRef::Source { path, .. } => std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&source.package_name),
        _ => &source.package_name,
    }
}

fn extract_unit_features(unit: &RustUnitDerivationSummary) -> BTreeSet<String> {
    unit.derivation
        .args
        .iter()
        .enumerate()
        .filter_map(|(i, argument)| {
            let cfg = if argument == "--cfg" {
                unit.derivation.args.get(i + 1).map(String::as_str)
            } else {
                argument.strip_prefix("--cfg=")
            }?;
            serde_json::from_str::<String>(cfg.strip_prefix("feature=")?).ok()
        })
        .collect()
}

fn prepare_unit_frame(
    stage: &mut Stage<'_>,
    index: usize,
    unit: &RustUnitDerivationSummary,
    source: &UnitSource,
    metadata_args: (&ArtifactRef, &BTreeMap<String, Generator>),
) -> Result<UnitFrameState, RunError> {
    let (helper, generators) = metadata_args;
    let (metadata_inputs, metadata_bindings) = stage.metadata_inputs(unit, generators)?;
    let mut compiler_inputs = BTreeMap::new();
    if unit.target_kind == "custom-build" {
        compiler_inputs.insert("source-package".into(), source.package.clone());
    }
    let mut compiler_arguments = Vec::new();
    let mut compiler_environment = BTreeMap::new();
    let mut script_inputs = stage.compiler_inputs()?;
    let host = crate::source_built_rust_programs::source_route(stage.request.source_roots)?.host_triple;
    let mut script_environment = metadata::build_script_environment(unit, &host, input("rustc", ""))?;
    if !metadata_inputs.is_empty() {
        let produced = metadata::metadata_response(
            &stage.id,
            &format!("unit-{index:05}-metadata"),
            helper.clone(),
            &metadata_inputs,
            (stage.runtime_bindings.clone(), stage.runtime_mounts()?),
        )?;
        stage.metadata_resolvers.insert(produced.metadata.clone(), metadata_bindings.clone());
        compiler_inputs.extend(produced.generated_inputs.clone());
        script_inputs.extend(produced.generated_inputs);
        compiler_inputs.insert("metadata".into(), produced.metadata.clone());
        script_inputs.insert("metadata".into(), produced.metadata);
        compiler_arguments.push(prefixed("@", input("metadata", "compiler.rsp")));
        compiler_environment.insert(metadata::COMPILE_ENVIRONMENT_VARIABLE.into(), input("metadata", "compiler.env"));
        script_environment.insert(metadata::SCRIPT_ENVIRONMENT_VARIABLE.into(), input("metadata", "compiler.env"));
        stage.steps.push(produced.step);
    }
    Ok(UnitFrameState {
        compiler_inputs,
        compiler_arguments,
        compiler_environment,
        script_inputs,
        script_environment,
        metadata_bindings,
    })
}

fn select_unit_schedules(
    stage: &Stage<'_>,
    unit: &RustUnitDerivationSummary,
    source: &UnitSource,
    package_key: &str,
    script_environment: &BTreeMap<String, crate::source_built_recipe::RecipeWord>,
) -> Result<UnitSchedules, RunError> {
    if unit.target_kind != "custom-build" {
        return Ok(UnitSchedules {
            probe: None,
            native: None,
            compression: None,
            aws: None,
        });
    }
    let probe = rust_probes::selected_schedule(package_key, unit, script_environment)?;
    let target = unit.derivation.env.get("TARGET").map(String::as_str).unwrap_or(&unit.selected_triple);
    let features = extract_unit_features(unit);
    let native = native::selected_schedule(package_key, &features, target)?;
    let compression = if native.is_none() {
        compression::selected_schedule(package_key, &features, target)?
    } else {
        None
    };
    let aws = aws::selected_schedule(package_key, &features, target, &stage.source_path(&source.package)?)?;
    Ok(UnitSchedules {
        probe,
        native,
        compression,
        aws,
    })
}

type UnitOverlaySet = (Vec<metadata::LibraryOverlaySource>, BTreeMap<String, Vec<metadata::ScriptProcessBoundary>>);

fn build_unit_overlays(
    unit: &RustUnitDerivationSummary,
    source: &UnitSource,
    package_key: &str,
    schedules: &UnitSchedules,
) -> Result<UnitOverlaySet, RunError> {
    let mut overlays =
        rust_probes::library_sources(package_key, &source.package, &source.package_compiler_path)?.unwrap_or_default();
    if package_key == "pkg-config" {
        overlays.push(metadata::pkg_config_library_overlay(&source.package, &source.package_compiler_path)?);
    }
    overlays.extend(native::library_overlays(package_key, &source.package, &source.package_compiler_path)?);
    let mut boundaries = BTreeMap::new();
    if unit.target_kind == "custom-build" {
        let mut original = source_overlay(source);
        if let Some(schedule) = &schedules.probe {
            original.replacements.extend(schedule.script_replacements.clone());
            original.append.extend(schedule.script_append.clone());
            boundaries.insert(source.compiler_path.clone(), schedule.boundaries.clone());
            for (member, module_boundaries) in &schedule.module_boundaries {
                let compiler_path = format!("{}/{member}", source.package_compiler_path);
                let module_source = match &source.package {
                    ArtifactRef::Source { role, path } => ArtifactRef::Source {
                        role: *role,
                        path: format!("{path}/{member}"),
                    },
                    _ => return Err(error("original script module is not admitted source")),
                };
                overlays.push(metadata::LibraryOverlaySource {
                    original: module_source,
                    compiler_path: compiler_path.clone(),
                    replacements: Vec::new(),
                    append: Vec::new(),
                });
                boundaries.insert(compiler_path, module_boundaries.clone());
            }
        } else {
            let script_boundaries = if schedules.aws.is_some() {
                aws::script_boundaries()
            } else if package_key == "cranelift-codegen" {
                vec![metadata::ScriptProcessBoundary {
                    receiver: "cmd".into(),
                    kind: metadata::ScriptProcessKind::AbsentSpawn,
                }]
            } else {
                native::script_boundaries(package_key)
            };
            boundaries.insert(source.compiler_path.clone(), script_boundaries);
        }
        overlays.push(original);
    }
    Ok((overlays, boundaries))
}

fn apply_generation_overlay(
    stage: &mut Stage<'_>,
    unit_info: (usize, usize, &RustUnitDerivationSummary, &mantle_rust_plan_core::ExistingUnitEffect),
    source: (&UnitSource, &str, bool),
    overlay_ctx: (&ArtifactRef, &BTreeMap<String, Vec<metadata::ScriptProcessBoundary>>),
    frame: &mut UnitFrameState,
) -> Result<(), RunError> {
    let (index, effects_len, unit, effect) = unit_info;
    let (unit_source, package_key, is_aws) = source;
    let (helper, boundaries) = overlay_ctx;
    let generation = if is_aws {
        Some(aws::bootstrap_overlay(unit_source.original.clone(), &unit_source.compiler_path))
    } else if unit.target_kind == "custom-build" {
        native::generation_overlay(package_key, &unit_source.package, &unit_source.package_compiler_path)?
    } else {
        None
    };
    let Some(generation) = generation else {
        return Ok(());
    };
    let generator_overlay = metadata::script_and_library_overlays(
        &stage.id,
        &format!("unit-{index:05}-generation-overlay"),
        metadata::ScriptOverlaySpec {
            executable: helper.clone(),
            sources: &[generation],
            entry_path: Some(&unit_source.compiler_path),
            boundaries,
            runtime_inputs: stage.runtime_bindings.clone(),
            runtime_mounts: stage.runtime_mounts()?,
        },
    )?;
    let mut generator_inputs = frame.compiler_inputs.clone();
    generator_inputs.insert("source-overlay".into(), generator_overlay.tree);
    let mut generator_environment = frame.compiler_environment.clone();
    generator_environment.insert(metadata::SOURCE_OVERLAY_VARIABLE.into(), input("source-overlay", "overlay.frame"));
    stage.steps.extend(generator_overlay.preparation);
    stage.steps.push(generator_overlay.step);
    let generator = stage.compile_unit(effects_len + index, unit, effect, super::CompileUnitExtras {
        tree_inputs: generator_inputs,
        arguments: frame.compiler_arguments.clone(),
        environment: generator_environment,
    })?;
    let generator_key = if is_aws {
        "aws-symbol-bootstrap"
    } else {
        "ring-generator"
    };
    frame.script_inputs.insert(generator_key.into(), generator.reference);
    frame
        .script_inputs
        .insert("native-perl".into(), stage.predecessor("full-source-native-provider", "host.perl")?);
    Ok(())
}

fn prepare_script_package(
    stage: &Stage<'_>,
    program: &mut SourceRecipe,
    id: &str,
    package_key: &str,
    assets: (&ArtifactRef, &ArtifactRef),
) -> Result<ArtifactRef, RunError> {
    let (helper, source_package) = assets;
    if package_key != "nickel-lang-parser" {
        return Ok(source_package.clone());
    }
    let prepare = format!("{id}-original-package");
    program.steps.push(RecipeStep {
        id: prepare.clone(),
        inputs: BTreeMap::from([
            ("metadata-helper".into(), helper.clone()),
            ("original-package".into(), source_package.clone()),
        ]),
        outputs: BTreeMap::from([
            ("package".into(), stage.bound(ArtifactKind::Tree)),
            ("stdout".into(), stage.bound(ArtifactKind::Text)),
            ("stderr".into(), stage.bound(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            command_state: None,
            executable_input: "metadata-helper".into(),
            arguments: vec![
                literal("--source-package"),
                input("original-package", ""),
                output("package", ""),
                input("original-package", "src/grammar.rs"),
            ],
            environment: BTreeMap::new(),
            runtime_mounts: stage.runtime_mounts()?,
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            guard: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            merge_stderr: false,
            invocation_input: None,
        },
    });
    Ok(stage.produced(&prepare, "package"))
}

fn lower_native_script_run(
    stage: &Stage<'_>,
    program: &mut SourceRecipe,
    helpers: &mut LowerHelpers,
    script: (&str, ArtifactRef, ArtifactRef),
    payload: (UnitSchedules, UnitFrameState),
) -> Result<metadata::ScriptRun, RunError> {
    let (id, compiled_ref, script_package) = script;
    let (schedules, mut frame) = payload;
    frame.script_environment.insert("CC".into(), input("native-gcc", ""));
    frame.script_environment.insert("AR".into(), input("native-ar", ""));
    let tools = stage.native_tools(
        (helpers.metadata.clone(), helpers.phase.clone(), script_package),
        &frame.script_inputs,
        &frame.script_environment,
        &frame.metadata_bindings,
    )?;
    for (key, value) in &tools.native.environment {
        frame.script_environment.entry(key.clone()).or_insert_with(|| value.clone());
    }
    let invocation = compression::ScheduleInvocation {
        id,
        script: compiled_ref,
        environment: frame.script_environment,
        extra_inputs: frame.script_inputs,
        runtime_mounts: stage.runtime_mounts()?,
    };
    if let Some(schedule) = schedules.aws {
        let original = match helpers.original_aws.clone() {
            Some(original) => original,
            None => {
                let original = aws::append_original_source(program, stage, helpers.aws.clone())?;
                helpers.original_aws = Some(original.clone());
                original
            }
        };
        aws::append_schedule(program, &tools, &schedule, invocation, &aws::AwsTools {
            helper: helpers.aws.clone(),
            original_aws: original,
            perl: stage.predecessor("full-source-native-provider", "host.perl")?,
            nm: stage.predecessor("full-source-native-provider", "native.nm")?,
        })
    } else if let Some(schedule) = schedules.native {
        native::append_schedule(program, &tools, &schedule, invocation)
    } else if let Some(schedule) = schedules.compression {
        compression::append_schedule(program, &tools, &schedule, invocation)
    } else {
        Err(error("missing selected compression schedule"))
    }
}

fn lower_build_script(
    stage: &mut Stage<'_>,
    helpers: &mut LowerHelpers,
    unit_ctx: (usize, &RustUnitDerivationSummary, UnitSource, ArtifactRef),
    payload: (UnitSchedules, UnitFrameState),
    generators: &mut BTreeMap<String, Generator>,
) -> Result<(), RunError> {
    const MAX_GENERATORS: usize = 4_096;
    let (index, unit, source, compiled_ref) = unit_ctx;
    let (schedules, mut frame) = payload;
    let id = format!("unit-{index:05}-script");
    let package_key = package_key_for_source(&source).to_owned();
    let mut program = stage.take_program();
    let script_package =
        prepare_script_package(stage, &mut program, &id, &package_key, (&helpers.metadata, &source.package))?;
    let run = if let Some(schedule) = &schedules.probe {
        rust_probes::append_probe_script(
            &mut program,
            rust_probes::ProbeScript {
                id: &id,
                helper: helpers.metadata.clone(),
                compiler: stage.predecessor("full-source-rust-provider", "rustc")?,
                script: compiled_ref,
                package: script_package,
                environment: frame.script_environment,
                runtime_inputs: frame.script_inputs,
                runtime_mounts: stage.runtime_mounts()?,
                generated_inputs: frame.metadata_bindings,
            },
            schedule,
        )?
    } else if schedules.native.is_some() || schedules.compression.is_some() || schedules.aws.is_some() {
        lower_native_script_run(stage, &mut program, helpers, (&id, compiled_ref, script_package), (schedules, frame))?
    } else {
        // The metadata leaf binds the unit's own package tree as `package`;
        // the compiler's provider package entry is not part of that frame.
        frame.script_inputs.remove("package");
        metadata::original_script_run(&stage.id, &id, compiled_ref, script_package, metadata::ScriptFrame {
            environment: frame.script_environment,
            extra_inputs: frame.script_inputs,
            runtime_mounts: stage.runtime_mounts()?,
        })?
    };
    let generator = Generator {
        stdout: run.stdout.clone(),
        out_dir: run.out_dir.clone(),
        package: source.package,
        package_name: source.package_name,
        alias: format!("{index:05}"),
    };
    program.steps.push(run.step);
    stage.steps = program.steps;
    stage.timeout_groups = program.timeout_groups;
    stage
        .semantic_roots
        .insert(format!("build-script:{}", unit.unit_id), vec![generator.stdout.clone(), generator.out_dir.clone()]);
    if generators.len() >= MAX_GENERATORS {
        return Err(error("build-script generator table bound exceeded"));
    }
    generators.insert(unit.unit_id.clone(), generator);
    Ok(())
}

fn lower_unit(
    stage: &mut Stage<'_>,
    helpers: &mut LowerHelpers,
    unit_ctx: (usize, usize, &RustUnitDerivationSummary, &mantle_rust_plan_core::ExistingUnitEffect),
    generators: &mut BTreeMap<String, Generator>,
) -> Result<(), RunError> {
    let (index, effects_len, unit, effect) = unit_ctx;
    let source = stage.unit_source(unit)?;
    let package_key = package_key_for_source(&source).to_owned();
    if unit.target_kind == "lib" && !unit.unit_id.ends_with(crate::rust_plan::HOST_DEPENDENCY_UNIT_ID_SUFFIX) {
        stage.lib_producers.entry(unit.package_id.clone()).or_insert_with(|| unit.unit_id.clone());
    }
    let mut frame = prepare_unit_frame(stage, index, unit, &source, (&helpers.metadata, generators))?;
    let schedules = select_unit_schedules(stage, unit, &source, &package_key, &frame.script_environment)?;
    let (overlays, boundaries) = build_unit_overlays(unit, &source, &package_key, &schedules)?;
    apply_generation_overlay(
        stage,
        (index, effects_len, unit, effect),
        (&source, &package_key, schedules.aws.is_some()),
        (&helpers.metadata, &boundaries),
        &mut frame,
    )?;
    if !overlays.is_empty() {
        let overlay = metadata::script_and_library_overlays(
            &stage.id,
            &format!("unit-{index:05}-source-overlay"),
            metadata::ScriptOverlaySpec {
                executable: helpers.metadata.clone(),
                sources: &overlays,
                entry_path: (unit.target_kind == "custom-build").then_some(source.compiler_path.as_str()),
                boundaries: &boundaries,
                runtime_inputs: stage.runtime_bindings.clone(),
                runtime_mounts: stage.runtime_mounts()?,
            },
        )?;
        frame.compiler_inputs.insert("source-overlay".into(), overlay.tree);
        frame
            .compiler_environment
            .insert(metadata::SOURCE_OVERLAY_VARIABLE.into(), input("source-overlay", "overlay.frame"));
        stage.steps.extend(overlay.preparation);
        stage.steps.push(overlay.step);
    }
    let compiled = stage.compile_unit(index, unit, effect, super::CompileUnitExtras {
        tree_inputs: std::mem::take(&mut frame.compiler_inputs),
        arguments: std::mem::take(&mut frame.compiler_arguments),
        environment: std::mem::take(&mut frame.compiler_environment),
    })?;
    if unit.target_kind == "custom-build" {
        lower_build_script(stage, helpers, (index, unit, source, compiled.reference), (schedules, frame), generators)?;
    }
    Ok(())
}

fn lower(stage: &mut Stage<'_>, topology: &CargoFreeUnitTopology) -> Result<(), RunError> {
    let helper = stage.compile_helper("metadata", metadata::METADATA_HELPER_PATH)?;
    stage.metadata_helper = Some(helper.clone());
    let mut helpers = LowerHelpers {
        metadata: helper,
        phase: stage.compile_helper("native-phase", "source_built_mantle_native_helper.rs")?,
        aws: stage.compile_helper("aws-source", "aws-source-helper.rs")?,
        original_aws: None,
    };
    let mut generators = BTreeMap::new();
    let units = topology
        .graph
        .derivations
        .iter()
        .map(|unit| (unit.unit_id.as_str(), unit))
        .collect::<BTreeMap<_, _>>();
    let effects_len = topology.effects.len();
    for (index, effect) in topology.effects.iter().enumerate() {
        let unit = units
            .get(effect.unit_id.0.as_str())
            .ok_or_else(|| error("original effect has no exact derivation"))?;
        lower_unit(stage, &mut helpers, (index, effects_len, unit, effect), &mut generators)?;
    }
    Ok(())
}
