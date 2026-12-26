//! Preparation-time lowering of the source-only Cargo-free Mantle unit graph.
//! No compiler, Cargo executable, or previously generated build output is read.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crate::errors::RunError;
use crate::rust_plan::CargoFreeUnitTopology;
use crate::rust_plan::RustPlanOptions;
use crate::rust_plan::RustUnitDerivationSummary;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;

#[path = "source_built_mantle_programs_aws.rs"]
pub(super) mod aws;
#[path = "source_built_mantle_programs_compression.rs"]
pub(super) mod compression;
#[path = "source_built_mantle_programs_graph.rs"]
mod graph;
#[path = "source_built_mantle_programs_metadata.rs"]
pub(super) mod metadata;
#[path = "source_built_mantle_programs_native.rs"]
pub(super) mod native;
#[path = "source_built_mantle_programs_rust_probes.rs"]
pub(super) mod rust_probes;

pub(crate) const PROGRAM_RECORD: &str = "source-built-mantle-programs";
pub(crate) const COLD_ROUTE_MEMBER: &str = "bootstrap/source-built-cold-route.json";

pub(crate) fn source_files() -> BTreeMap<String, String> {
    graph::source_files()
}

pub(crate) fn author(
    request: &AuthoringRequest<'_>,
) -> Result<crate::source_built_program_authoring::AuthoredPrograms, RunError> {
    graph::author(request)
}

pub(super) fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("Mantle source authoring: {}", message.into()))
}

pub(crate) fn literal(text: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: text.into() }],
    }
}

pub(crate) fn input(name: impl Into<String>, path: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: name.into(),
            path: path.into(),
        }],
    }
}

pub(crate) fn output(name: impl Into<String>, path: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: name.into(),
            path: path.into(),
        }],
    }
}

pub(crate) fn output_root(name: impl Into<String>) -> RecipeWord {
    output(name, "")
}

pub(crate) fn runtime_word(mount: impl Into<String>, path: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Runtime {
            mount: mount.into(),
            path: path.into(),
        }],
    }
}

pub(crate) fn prefixed(prefix: &str, mut word: RecipeWord) -> RecipeWord {
    word.parts.insert(0, WordPart::Literal { text: prefix.into() });
    word
}

#[derive(Clone)]
pub(super) struct UnitProduct {
    pub reference: ArtifactRef,
    pub member: String,
    pub kind: ArtifactKind,
    /// Preserve the compiler's crate identity in the dependency input basename.
    pub filename: String,
    pub dependencies: BTreeMap<String, ArtifactRef>,
    pub dependency_directories: BTreeSet<String>,
}

pub(super) struct UnitSource {
    pub original: ArtifactRef,
    pub package: ArtifactRef,
    pub compiler_path: String,
    pub package_compiler_path: String,
    pub package_name: String,
}

pub(super) struct Stage<'a> {
    pub request: &'a AuthoringRequest<'a>,
    pub id: String,
    pub runtime_root: PathBuf,
    pub steps: Vec<RecipeStep>,
    pub timeout_groups: Vec<crate::source_built_recipe::RecipeTimeoutGroup>,
    pub products: BTreeMap<String, UnitProduct>,
    /// First target lib producer per package, mirroring the planner's own
    /// `lib_producers` selection when a dependency entry names no producer.
    pub lib_producers: BTreeMap<String, String>,
    pub semantic_roots: BTreeMap<String, Vec<ArtifactRef>>,
    pub runtime_bindings: BTreeMap<String, ArtifactRef>,
    pub runtime_aliases: BTreeMap<String, String>,
    pub metadata_helper: Option<ArtifactRef>,
    pub metadata_resolvers: BTreeMap<ArtifactRef, BTreeMap<String, ArtifactRef>>,
    pub reservations: &'a crate::source_built_program_authoring::ContinuationReservationPolicy,
}

/// Resolve `.` and `..` components lexically. Plan-derived dependency chains
/// can carry `..` segments; normalization happens before an admitted source root
/// is stripped, so a member label stays canonical while an escape past the root
/// still fails that strip.
fn lexically_normalized(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    debug_assert!(normalized.components().count() <= path.components().count());
    normalized
}

/// Execution obligations are selected semantic products, not every authored
/// helper. The consumer still rejects helpers outside their dependency closure.
fn execution_roots(
    semantic_roots: &BTreeMap<String, Vec<ArtifactRef>>,
    binary: &ArtifactRef,
    smoke: &ArtifactRef,
) -> Vec<ArtifactRef> {
    let roots = semantic_roots
        .values()
        .flatten()
        .chain([binary, smoke])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    debug_assert!(roots.contains(binary));
    debug_assert!(roots.contains(smoke));
    debug_assert!(!roots.windows(2).any(|pair| pair[0] == pair[1]));
    roots
}

impl Stage<'_> {
    pub fn produced(&self, step: &str, output_id: &str) -> ArtifactRef {
        ArtifactRef::Produced {
            action_id: format!("{}/{step}", self.id),
            output_id: output_id.into(),
        }
    }

    pub fn predecessor(&self, stage: &str, export: &str) -> Result<ArtifactRef, RunError> {
        self.request
            .predecessor_exports
            .get(&format!("{stage}:{export}"))
            .cloned()
            .ok_or_else(|| error(format!("missing exact predecessor export {stage}:{export}")))
    }

    pub fn bound(&self, kind: ArtifactKind) -> RecipeOutput {
        RecipeOutput {
            kind,
            bytes_max: self.request.proof.resource_bounds.disk_bytes_max,
        }
    }

    /// Bind complete, separate admitted source trees; no vendor overlay is made.
    pub fn source_inputs(&self) -> BTreeMap<String, ArtifactRef> {
        BTreeMap::from([
            ("mantle-source".into(), ArtifactRef::Source {
                role: SourceAuthorityRole::MantleSource,
                path: String::new(),
            }),
            ("vendor-inputs".into(), ArtifactRef::Source {
                role: SourceAuthorityRole::VendorInputs,
                path: String::new(),
            }),
        ])
    }

    pub fn source_word(&self, value: &str) -> Result<RecipeWord, RunError> {
        let normalized = lexically_normalized(Path::new(value));
        let path = normalized.as_path();
        let absolute;
        let path = if let Ok(member) = path.strip_prefix("/mantle/release/source") {
            absolute = self
                .request
                .source_roots
                .get(&SourceAuthorityRole::MantleSource)
                .ok_or_else(|| error("missing admitted Mantle source"))?
                .join(member);
            &absolute
        } else if path.is_absolute() {
            path
        } else {
            absolute = self
                .request
                .source_roots
                .get(&SourceAuthorityRole::MantleSource)
                .ok_or_else(|| error("missing admitted Mantle source"))?
                .join(path);
            &absolute
        };
        // A separately admitted vendor tree can itself be nested physically in
        // the source directory during preparation. Its role still takes priority.
        for (role, name) in [
            (SourceAuthorityRole::VendorInputs, "vendor-inputs"),
            (SourceAuthorityRole::MantleSource, "mantle-source"),
        ] {
            let root =
                self.request.source_roots.get(&role).ok_or_else(|| error(format!("missing {role:?} source root")))?;
            if let Ok(member) = path.strip_prefix(root) {
                let member = member.to_str().ok_or_else(|| error("non-UTF-8 source operand"))?;
                crate::source_built_recipe::relative(member, true)?;
                return Ok(input(name, member));
            }
        }
        Err(error(format!("source operand is outside both admitted source roles: {value}")))
    }

    /// Resolve an `artifact:<identity>` extern operand against the products this
    /// stage has already produced. The identity appears verbatim in a producer
    /// unit ID, and a producer built for the host-dependency role must not serve
    /// a target consumer (or the reverse).
    fn extern_artifact_producer<'a>(
        &'a self,
        unit: &RustUnitDerivationSummary,
        artifact: &str,
    ) -> Option<&'a UnitProduct> {
        let identity = artifact.strip_prefix("artifact:")?;
        // Unit IDs carry target names (`block-buffer`), while artifact
        // identities carry crate names (`block_buffer`, possibly renamed). Bind
        // on the package identity (`name@version`) after the repository
        // fragment, with hyphens folded.
        let identity_tail = identity.rsplit('#').next().unwrap_or(identity);
        let package_tail = identity_tail.split(':').next().unwrap_or(identity_tail).replace('-', "_");
        let is_host_consumer = unit.unit_id.ends_with(crate::rust_plan::HOST_DEPENDENCY_UNIT_ID_SUFFIX);
        let mut matches = self
            .products
            .iter()
            .filter(|(unit_id, _)| {
                let is_host_producer = unit_id.ends_with(crate::rust_plan::HOST_DEPENDENCY_UNIT_ID_SUFFIX);
                // A package's build script shares its package identity but never
                // produces a linkable dependency artifact.
                let is_artifact_producer = !unit_id.contains(":custom-build");
                let has_matching_tail = unit_id
                    .rsplit('#')
                    .next()
                    .is_some_and(|tail| tail.replace('-', "_").starts_with(package_tail.as_str()));
                is_artifact_producer && is_host_producer == is_host_consumer && has_matching_tail
            })
            .map(|(_, product)| product);
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first)
    }

    pub fn unit_source(&self, unit: &RustUnitDerivationSummary) -> Result<UnitSource, RunError> {
        let primary = unit
            .derivation
            .args
            .iter()
            .find(|argument| !argument.starts_with('-') && argument.ends_with(".rs"))
            .ok_or_else(|| error("unit has no original primary Rust source"))?;
        let primary = self.source_word(primary)?;
        let manifest = unit
            .derivation
            .env
            .get("CARGO_MANIFEST_DIR")
            .ok_or_else(|| error("unit has no source-owned manifest directory"))?;
        let original_manifest;
        let manifest = if let Ok(member) = Path::new(manifest).strip_prefix("/mantle/release/source") {
            original_manifest = self
                .request
                .source_roots
                .get(&SourceAuthorityRole::MantleSource)
                .ok_or_else(|| error("missing admitted Mantle source"))?
                .join(member);
            original_manifest.to_str().ok_or_else(|| error("non-UTF-8 manifest source"))?
        } else {
            manifest
        };
        let manifest = self.source_word(manifest)?;
        let binding = |word: &RecipeWord| -> Result<(ArtifactRef, String), RunError> {
            let [WordPart::Input { name, path }] = word.parts.as_slice() else {
                return Err(error("primary source is not an exact typed source operand"));
            };
            let role = match name.as_str() {
                "mantle-source" => SourceAuthorityRole::MantleSource,
                "vendor-inputs" => SourceAuthorityRole::VendorInputs,
                _ => return Err(error("primary source uses another authority")),
            };
            let sandbox = if path.is_empty() {
                format!("/inputs/{name}")
            } else {
                format!("/inputs/{name}/{path}")
            };
            Ok((
                ArtifactRef::Source {
                    role,
                    path: path.clone(),
                },
                sandbox,
            ))
        };
        let (original, compiler_path) = binding(&primary)?;
        let (package, package_compiler_path) = binding(&manifest)?;
        let package_name = unit
            .derivation
            .env
            .get("CARGO_PKG_NAME")
            .ok_or_else(|| error("unit has no original Cargo package name"))?
            .clone();
        Ok(UnitSource {
            original,
            package,
            compiler_path,
            package_compiler_path,
            package_name,
        })
    }

    pub fn topology(&self) -> Result<CargoFreeUnitTopology, RunError> {
        let root = self
            .request
            .source_roots
            .get(&SourceAuthorityRole::MantleSource)
            .ok_or_else(|| error("missing admitted Mantle source"))?;
        let vendor = self
            .request
            .source_roots
            .get(&SourceAuthorityRole::VendorInputs)
            .ok_or_else(|| error("missing independently admitted vendor inputs"))?;
        let options = RustPlanOptions {
            root: root.clone(),
            cargo: PathBuf::from("cargo-forbidden"),
            // Planning does not inspect this executable. The real compiler
            // capability is bound separately for every compiler action.
            rustc: PathBuf::from("/inputs/rustc"),
            targets: self.request.targets.to_vec(),
            host_triple: crate::source_built_rust_programs::source_route(self.request.source_roots)?.host_triple,
            profile: crate::rust_plan::default_profile(),
            profile_table: crate::rust_plan::load_root_profile_table(root)?,
            workspace_members: BTreeSet::new(),
            features: Vec::new(),
            all_features: false,
            no_default_features: false,
            no_cargo_oracle: true,
            deterministic_release_paths: true,
            path_remaps: crate::rust_plan::deterministic_release_path_remaps(root, Some(&self.runtime_root)),
        };
        crate::rust_plan::plan_cargo_free_unit_topology(&options, std::slice::from_ref(vendor))
    }

    pub fn compiler_inputs(&self) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        let mut inputs = self.source_inputs();
        inputs.insert("rustc".into(), self.predecessor("full-source-rust-provider", "rustc")?);
        inputs.insert(
            "rust-provider".into(),
            self.predecessor("full-source-rust-provider", "full-source-rust-provider")?,
        );
        inputs.insert("package".into(), self.predecessor("full-source-rust-provider", "native-package")?);
        for role in [
            "native.gcc",
            "native.ld",
            "native.sysroot",
            "native.libc",
            "native.libgcc",
            "native.libgcc-eh",
            "native.libstdcxx",
        ] {
            inputs.insert(role.replace('.', "-"), self.predecessor("full-source-native-provider", role)?);
        }
        inputs.extend(self.runtime_bindings.clone());
        Ok(inputs)
    }

    pub fn compile_unit(
        &mut self,
        index: usize,
        unit: &RustUnitDerivationSummary,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
        extras: CompileUnitExtras,
    ) -> Result<UnitProduct, RunError> {
        if unit.unit_id != effect.unit_id.0 || unit.derivation.args != effect.arguments {
            return Err(error("unit/effect identity or native rustc arguments changed"));
        }
        let is_linking = matches!(unit.target_kind.as_str(), "bin" | "proc-macro" | "custom-build")
            || unit.crate_types.iter().any(|kind| matches!(kind.as_str(), "dylib" | "cdylib"));
        let mut extra_tree_inputs = extras.tree_inputs;
        let mut readonly_trees = if is_linking {
            extra_tree_inputs.keys().cloned().collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        let mut inputs = self.compiler_inputs()?;
        inputs.append(&mut extra_tree_inputs);
        let (dependencies, dependency_directories) = self.collect_unit_dependencies(unit, effect)?;
        inputs.extend(dependencies.clone());
        if is_linking {
            readonly_trees.extend(dependency_directories.iter().cloned());
        }
        let mut arguments = self.lower_unit_arguments(unit, effect, &mut inputs, &dependency_directories)?;
        arguments.extend(extras.arguments);
        let mut environment = self.lower_unit_environment(unit, effect, &mut inputs)?;
        environment.extend(extras.environment);
        let product = self.emit_unit_compile_step(index, unit, effect, UnitCompilePayload {
            is_linking,
            inputs,
            arguments,
            environment,
            dependencies,
            dependency_directories,
            readonly_trees,
        })?;
        self.semantic_roots
            .insert(format!("rust-unit:{}", effect.unit_id.0), vec![product.reference.clone()]);
        self.products.insert(effect.unit_id.0.clone(), product.clone());
        Ok(product)
    }

    fn collect_unit_dependencies(
        &self,
        unit: &RustUnitDerivationSummary,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
    ) -> Result<(BTreeMap<String, ArtifactRef>, BTreeSet<String>), RunError> {
        let mut dependencies = BTreeMap::new();
        let mut dependency_directories = BTreeSet::new();
        for dependency in &effect.dependency_unit_ids {
            let product = self
                .products
                .get(&dependency.0)
                .ok_or_else(|| error(format!("unit {} precedes exact dependency {}", unit.unit_id, dependency.0)))?;
            dependency_directories.extend(product.dependency_directories.iter().cloned());
            if product.kind == ArtifactKind::Tree {
                dependency_directories.insert(product.filename.clone());
            }
            for (name, reference) in
                product.dependencies.iter().chain(std::iter::once((&product.filename, &product.reference)))
            {
                if let Some(previous) = dependencies.insert(name.clone(), reference.clone())
                    && previous != *reference
                {
                    return Err(error(format!("compiler dependency basename collision: {name}")));
                }
            }
        }
        Ok((dependencies, dependency_directories))
    }

    fn resolve_extern_producer<'a>(
        &'a self,
        unit: &RustUnitDerivationSummary,
        operand: &str,
        name: &str,
        artifact: &str,
    ) -> Result<&'a UnitProduct, RunError> {
        let matching_artifacts = unit
            .dependency_artifacts
            .iter()
            .filter(|dependency| dependency.name == name && dependency.artifact == artifact)
            .collect::<Vec<_>>();
        let dependency_package = matching_artifacts.first().map(|dependency| &dependency.package_id);
        let dependency_id = matching_artifacts
            .iter()
            .filter_map(|dependency| dependency.producer_unit_id.as_ref())
            .chain(
                unit.consumed_host_artifacts
                    .iter()
                    .filter(|dependency| {
                        dependency.target_name.replace('-', "_") == name
                            || dependency.target_name == name
                            || dependency.artifact == artifact
                    })
                    .filter_map(|dependency| dependency.producer_unit_id.as_ref()),
            )
            .collect::<BTreeSet<_>>();
        let planned_producer = dependency_package.and_then(|package| self.lib_producers.get(package));
        if dependency_id.len() == 1
            && let Some(producer) = dependency_id.first().copied()
        {
            self.products
                .get(producer)
                .ok_or_else(|| error(format!("unlowered exact extern producer {operand}")))
        } else if dependency_id.is_empty()
            && let Some(planned) = planned_producer
            && let Some(product) = self.products.get(planned)
        {
            Ok(product)
        } else if dependency_id.is_empty()
            && let Some(product) = self.extern_artifact_producer(unit, artifact)
        {
            Ok(product)
        } else {
            Err(error(format!("ambiguous exact extern producer {operand}")))
        }
    }

    fn lower_unit_arguments(
        &mut self,
        unit: &RustUnitDerivationSummary,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
        inputs: &mut BTreeMap<String, ArtifactRef>,
        dependency_directories: &BTreeSet<String>,
    ) -> Result<Vec<RecipeWord>, RunError> {
        let capacity = effect.arguments.len().saturating_add(dependency_directories.len()).saturating_add(16);
        let mut arguments = Vec::with_capacity(capacity);
        let mut cursor = 0;
        while cursor < effect.arguments.len() {
            let argument = &effect.arguments[cursor];
            if argument == "--extern" {
                let operand = effect.arguments.get(cursor + 1).ok_or_else(|| error("missing --extern operand"))?;
                arguments.push(literal(argument));
                if operand == "proc_macro" {
                    arguments.push(literal(operand));
                } else {
                    let (name, artifact) =
                        operand.split_once('=').ok_or_else(|| error("malformed --extern operand"))?;
                    let producer = self.resolve_extern_producer(unit, operand, name, artifact)?;
                    arguments.push(prefixed(&format!("{name}="), input(&producer.filename, &producer.member)));
                }
                cursor += 2;
                continue;
            }
            if argument == "--remap-path-prefix" {
                let remap = effect.arguments.get(cursor + 1).ok_or_else(|| error("missing path remap operand"))?;
                arguments.push(literal(argument));
                arguments.push(self.lower_remap_operand(inputs, "", remap)?);
                cursor += 2;
                continue;
            }
            if argument == "-C" && effect.arguments.get(cursor + 1).is_some_and(|value| value.starts_with("linker=")) {
                cursor += 2;
                continue;
            }
            if argument.starts_with("-Clinker=") {
                cursor += 1;
                continue;
            }
            if !argument.starts_with('-') && argument.ends_with(".rs") {
                arguments.push(self.source_word(argument)?);
            } else if let Some(remap) = argument.strip_prefix("--remap-path-prefix=") {
                arguments.push(self.lower_remap_operand(inputs, "--remap-path-prefix=", remap)?);
            } else {
                arguments.push(literal(argument));
            }
            cursor += 1;
        }
        arguments.extend([literal("--sysroot"), input("rust-provider", "")]);
        for name in dependency_directories {
            arguments.push(prefixed("-Ldependency=", input(name, "")));
        }
        if unit.execution_kind == "target" {
            arguments.extend([literal("--target"), literal(&unit.selected_triple)]);
        }
        Ok(arguments)
    }

    fn lower_remap_operand(
        &mut self,
        inputs: &mut BTreeMap<String, ArtifactRef>,
        prefix: &str,
        remap: &str,
    ) -> Result<RecipeWord, RunError> {
        let (source, destination) = remap.rsplit_once('=').ok_or_else(|| error("malformed path remap"))?;
        if Path::new(source) == self.runtime_root {
            self.image_word(inputs, &format!("{prefix}/outputs={destination}"))
        } else {
            let mut word = if prefix.is_empty() {
                self.source_word(source)?
            } else {
                prefixed(prefix, self.source_word(source)?)
            };
            word.parts.push(WordPart::Literal { text: "=".into() });
            word.parts.extend(self.image_word(inputs, destination)?.parts);
            Ok(word)
        }
    }

    fn lower_unit_environment(
        &mut self,
        unit: &RustUnitDerivationSummary,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
        inputs: &mut BTreeMap<String, ArtifactRef>,
    ) -> Result<BTreeMap<String, RecipeWord>, RunError> {
        const MAX_UNIT_ENV_VARS: usize = 4_096;
        let mut environment = BTreeMap::new();
        for (name, value) in &effect.environment {
            if name == "SOURCE_CLOSURE_DIGEST" {
                continue;
            }
            if environment.len() >= MAX_UNIT_ENV_VARS {
                return Err(error("unit environment variable count exceeded"));
            }
            let word = if name == "CARGO_MANIFEST_DIR" {
                if unit.target_kind == "custom-build" {
                    input("source-package", "")
                } else {
                    self.source_word(value)?
                }
            } else {
                self.image_word(inputs, value)?
            };
            environment.insert(name.clone(), word);
        }
        Ok(environment)
    }

    fn emit_linked_unit_compile_step(
        &mut self,
        index: usize,
        unit: &RustUnitDerivationSummary,
        names: (&str, String),
        mut payload: UnitCompilePayload,
    ) -> Result<UnitProduct, RunError> {
        let (step_id, filename) = names;
        payload.arguments.extend([
            literal("-Ctarget-feature=-crt-static"),
            literal("-Csave-temps"),
            literal("-Clinker-flavor=gcc"),
            prefixed("-Clinker=", input("package", "target-wrappers/cc")),
            literal("--out-dir"),
            output("link-work", ""),
            literal("-o"),
            output("link-work", "product"),
        ]);
        payload.environment.insert("MANTLE_CAIRN_LINK_WORK".into(), output("link-work", ""));
        payload
            .environment
            .insert("MANTLE_CAIRN_LINK_RESPONSE".into(), output("link-work", "native-link.argv"));
        payload.environment.insert("MANTLE_CAIRN_TARGET_CC".into(), input("package", "target-wrappers/cc"));
        payload.environment.insert("TMPDIR".into(), output("link-work", ""));
        self.steps.push(RecipeStep {
            id: step_id.into(),
            inputs: payload.inputs.clone(),
            outputs: BTreeMap::from([
                ("link-work".into(), self.bound(ArtifactKind::Tree)),
                ("stdout".into(), self.bound(ArtifactKind::Text)),
                ("stderr".into(), self.bound(ArtifactKind::Text)),
            ]),
            operation: RecipeOperation::Exec {
                command_state: None,
                executable_input: "rustc".into(),
                invocation_input: None,
                merge_stderr: false,
                arguments: payload.arguments,
                environment: payload.environment,
                runtime_mounts: self.runtime_mounts()?,
                cwd_input: Some("mantle-source".into()),
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                guard: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
            },
        });
        let link_id = format!("unit-{index:05}-link");
        let output_id = if unit.target_name == "mantle" && unit.target_kind == "bin" {
            self.id.clone()
        } else {
            "product".into()
        };
        let reference = self.link_product(
            &link_id,
            payload.inputs,
            self.produced(step_id, "link-work"),
            &output_id,
            payload.readonly_trees,
        )?;
        Ok(UnitProduct {
            reference,
            member: String::new(),
            kind: ArtifactKind::Executable,
            filename,
            dependencies: payload.dependencies,
            dependency_directories: payload.dependency_directories,
        })
    }

    fn emit_unit_compile_step(
        &mut self,
        index: usize,
        unit: &RustUnitDerivationSummary,
        effect: &mantle_rust_plan_core::ExistingUnitEffect,
        mut payload: UnitCompilePayload,
    ) -> Result<UnitProduct, RunError> {
        let step_id = format!("unit-{index:05}-compile");
        let crate_name = effect
            .arguments
            .windows(2)
            .find(|pair| pair[0] == "--crate-name")
            .map(|pair| pair[1].clone())
            .ok_or_else(|| error("unit has no original crate name"))?;
        let filename = if unit.target_kind == "proc-macro" {
            format!("lib{crate_name}-{}.so", unit.rustc_metadata_hash)
        } else if payload.is_linking {
            format!("{crate_name}-{}", unit.rustc_metadata_hash)
        } else {
            format!("lib{crate_name}-{}.rlib", unit.rustc_metadata_hash)
        };
        if payload.is_linking {
            return self.emit_linked_unit_compile_step(index, unit, (&step_id, filename), payload);
        }
        payload.arguments.extend([literal("-o"), output("product", &filename)]);
        self.steps.push(RecipeStep {
            id: step_id.clone(),
            inputs: payload.inputs,
            outputs: BTreeMap::from([
                ("product".into(), self.bound(ArtifactKind::Tree)),
                ("stdout".into(), self.bound(ArtifactKind::Text)),
                ("stderr".into(), self.bound(ArtifactKind::Text)),
            ]),
            operation: RecipeOperation::Exec {
                command_state: None,
                executable_input: "rustc".into(),
                invocation_input: None,
                merge_stderr: false,
                arguments: payload.arguments,
                environment: payload.environment,
                runtime_mounts: self.runtime_mounts()?,
                cwd_input: Some("mantle-source".into()),
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                guard: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
            },
        });
        Ok(UnitProduct {
            reference: self.produced(&step_id, "product"),
            member: filename.clone(),
            kind: ArtifactKind::Tree,
            filename,
            dependencies: payload.dependencies,
            dependency_directories: payload.dependency_directories,
        })
    }
}

pub(super) struct CompileUnitExtras {
    pub(super) tree_inputs: BTreeMap<String, ArtifactRef>,
    pub(super) arguments: Vec<RecipeWord>,
    pub(super) environment: BTreeMap<String, RecipeWord>,
}

struct UnitCompilePayload {
    is_linking: bool,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    environment: BTreeMap<String, RecipeWord>,
    dependencies: BTreeMap<String, ArtifactRef>,
    dependency_directories: BTreeSet<String>,
    readonly_trees: BTreeSet<String>,
}

impl Stage<'_> {
    /// Helpers are ordinary admitted source programs compiled by the exact same
    /// produced Rust compiler. They do not stand in for Cargo semantic units.
    pub fn compile_helper(&mut self, id: &str, source_path: &str) -> Result<ArtifactRef, RunError> {
        crate::source_built_recipe::relative(id, false)?;
        crate::source_built_recipe::relative(source_path, false)?;
        let mut inputs = self.compiler_inputs()?;
        inputs.insert("helper-source".into(), ArtifactRef::ManifestSource {
            role: SourceAuthorityRole::NativeSourceBundle,
            record_identity: PROGRAM_RECORD.into(),
            member: source_path.into(),
        });
        let compile_id = format!("helper-{id}-compile");
        let arguments = vec![
            literal("--crate-name"),
            literal(id.replace('-', "_")),
            literal("--edition=2024"),
            input("helper-source", ""),
            literal("--crate-type=bin"),
            literal("--emit=link"),
            literal("-Copt-level=2"),
            literal("-Cdebuginfo=0"),
            literal("-Csave-temps"),
            literal("-Ctarget-feature=-crt-static"),
            literal("-Clinker-flavor=gcc"),
            prefixed("-Clinker=", input("package", "target-wrappers/cc")),
            literal("--sysroot"),
            input("rust-provider", ""),
            literal("--out-dir"),
            output("link-work", ""),
            literal("-o"),
            output("link-work", "product"),
            self.image_word(&mut inputs, "--remap-path-prefix=/inputs=/mantle/release/source")?,
            self.image_word(&mut inputs, "--remap-path-prefix=/outputs=/mantle/release/execution")?,
        ];
        let environment = BTreeMap::from([
            ("MANTLE_CAIRN_LINK_WORK".into(), output("link-work", "")),
            ("MANTLE_CAIRN_LINK_RESPONSE".into(), output("link-work", "native-link.argv")),
            ("MANTLE_CAIRN_TARGET_CC".into(), input("package", "target-wrappers/cc")),
            ("TMPDIR".into(), output("link-work", "")),
        ]);
        self.steps.push(RecipeStep {
            id: compile_id.clone(),
            inputs: inputs.clone(),
            outputs: BTreeMap::from([
                ("link-work".into(), self.bound(ArtifactKind::Tree)),
                ("stdout".into(), self.bound(ArtifactKind::Text)),
                ("stderr".into(), self.bound(ArtifactKind::Text)),
            ]),
            operation: RecipeOperation::Exec {
                command_state: None,
                executable_input: "rustc".into(),
                invocation_input: None,
                merge_stderr: false,
                arguments,
                environment,
                runtime_mounts: self.runtime_mounts()?,
                cwd_input: Some("mantle-source".into()),
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                guard: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
            },
        });
        self.link_product(
            &format!("helper-{id}-link"),
            inputs,
            self.produced(&compile_id, "link-work"),
            "helper",
            BTreeSet::new(),
        )
    }

    pub fn finish(mut self, topology: &CargoFreeUnitTopology) -> Result<SourceRecipe, RunError> {
        let binary = self.verify_and_select_mantle_binary(topology)?;
        let smoke = self.append_mantle_smoke_step(&binary)?;
        let host = crate::source_built_rust_programs::source_route(self.request.source_roots)?.host_triple;
        let stage_inputs = self.compiler_inputs()?;
        let mut program = self.take_program();
        let steps = std::mem::take(&mut program.steps);
        for step in steps {
            self.finalize_stage_step(&mut program, step, &stage_inputs, &host)?;
        }
        self.steps = program.steps;
        Ok(SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: self.id.clone(),
            preparation: RecipePreparation {
                tool: "mantle-source-author".into(),
                provenance: "source-only Cargo-free topology and original generator phases".into(),
            },
            steps: self.steps,
            roots: execution_roots(&self.semantic_roots, &binary, &smoke),
            timeout_groups: program.timeout_groups,
            exports: BTreeMap::from([(self.id, binary), ("mantle-smoke".into(), smoke)]),
            semantic_roots: self.semantic_roots,
        })
    }

    fn verify_and_select_mantle_binary(&self, topology: &CargoFreeUnitTopology) -> Result<ArtifactRef, RunError> {
        let expected = topology
            .effects
            .iter()
            .flat_map(|effect| {
                std::iter::once(format!("rust-unit:{}", effect.unit_id.0))
                    .chain((effect.target_kind == "custom-build").then(|| format!("build-script:{}", effect.unit_id.0)))
            })
            .collect::<BTreeSet<_>>();
        if self.semantic_roots.keys().cloned().collect::<BTreeSet<_>>() != expected {
            return Err(error("incomplete exact Cargo-free unit/build-script inventory"));
        }
        let main = topology
            .effects
            .iter()
            .filter(|effect| effect.target_name == "mantle" && effect.target_kind == "bin")
            .collect::<Vec<_>>();
        if main.len() != 1 {
            return Err(error("Cargo-free inventory needs one exact Mantle binary"));
        }
        Ok(self
            .products
            .get(&main[0].unit_id.0)
            .ok_or_else(|| error("Mantle binary has no unit producer"))?
            .reference
            .clone())
    }

    fn append_mantle_smoke_step(&mut self, binary: &ArtifactRef) -> Result<ArtifactRef, RunError> {
        let smoke = self.produced("mantle-help", "stdout");
        self.steps.push(RecipeStep {
            id: "mantle-help".into(),
            inputs: self
                .runtime_bindings
                .iter()
                .map(|(name, reference)| (name.clone(), reference.clone()))
                .chain(std::iter::once(("mantle".into(), binary.clone())))
                .collect(),
            outputs: BTreeMap::from([
                ("stdout".into(), self.bound(ArtifactKind::Text)),
                ("stderr".into(), self.bound(ArtifactKind::Text)),
            ]),
            operation: RecipeOperation::Exec {
                command_state: None,
                executable_input: "mantle".into(),
                invocation_input: None,
                merge_stderr: false,
                arguments: vec![literal("--help")],
                environment: BTreeMap::new(),
                runtime_mounts: self.runtime_mounts()?,
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                output_seeds: BTreeMap::new(),
                guard: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
            },
        });
        Ok(smoke)
    }

    fn finalize_stage_step(
        &self,
        program: &mut SourceRecipe,
        mut step: RecipeStep,
        stage_inputs: &BTreeMap<String, ArtifactRef>,
        host: &str,
    ) -> Result<(), RunError> {
        let referenced = crate::source_built_fixed_point_stagex_actions::referenced_input_names(&step)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for name in referenced {
            if let std::collections::btree_map::Entry::Vacant(slot) = step.inputs.entry(name.clone())
                && let Some(reference) = stage_inputs.get(&name)
            {
                slot.insert(reference.clone());
            }
        }
        self.rewrite_exec_runtime_and_env(program, &mut step, host)?;
        if let Some(actual) = extract_step_metadata_ref(&step)? {
            let helper = self
                .metadata_helper
                .clone()
                .ok_or_else(|| error("actual metadata has no source-built invocation helper"))?;
            let resolvers = self
                .metadata_resolvers
                .get(&actual)
                .ok_or_else(|| error("actual metadata has no original source resolver policy"))?;
            metadata::append_metadata_invocation(program, &mut step, helper, actual, resolvers)?;
        }
        let used = crate::source_built_fixed_point_stagex_actions::used_inputs(&step);
        let unused = step
            .inputs
            .iter()
            .filter(|(_, reference)| !used.contains(reference))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in unused {
            step.inputs.remove(&name);
        }
        program.steps.push(step);
        Ok(())
    }

    fn rewrite_exec_runtime_and_env(
        &self,
        program: &mut SourceRecipe,
        step: &mut RecipeStep,
        host: &str,
    ) -> Result<(), RunError> {
        let RecipeOperation::Exec {
            environment,
            runtime_mounts,
            invocation_input,
            ..
        } = &mut step.operation
        else {
            return Ok(());
        };
        step.inputs.extend(self.runtime_bindings.clone());
        for (path, alias) in &self.runtime_aliases {
            if let Some(previous) = runtime_mounts.insert(path.clone(), alias.clone())
                && previous != *alias
            {
                return Err(error("inconsistent original runtime mount"));
            }
        }
        if invocation_input.is_none() && !environment.contains_key("LD_LIBRARY_PATH") {
            let mut path = runtime_word("/mantle-rust-runtime", "");
            if step.inputs.contains_key("rust-provider") {
                for member in ["lib".to_owned(), format!("lib/rustlib/{host}/lib")] {
                    path.parts.push(WordPart::Literal { text: ":".into() });
                    path.parts.extend(input("rust-provider", &member).parts);
                }
            }
            environment.insert("LD_LIBRARY_PATH".into(), path);
        }
        for (key, word) in environment.iter_mut().filter(|(key, _)| key.starts_with("CARGO_PKG_")) {
            program.steps.extend(metadata::lower_source_data(
                &self.id,
                &format!("{}-source-env-{key}", step.id),
                &mut step.inputs,
                std::slice::from_mut(word),
            )?);
        }
        Ok(())
    }
}

fn extract_step_metadata_ref(step: &RecipeStep) -> Result<Option<ArtifactRef>, RunError> {
    let RecipeOperation::Exec { environment, .. } = &step.operation else {
        return Ok(None);
    };
    environment
        .get(metadata::COMPILE_ENVIRONMENT_VARIABLE)
        .or_else(|| environment.get(metadata::SCRIPT_ENVIRONMENT_VARIABLE))
        .map(|word| {
            let [WordPart::Input { name, path }] = word.parts.as_slice() else {
                return Err(error("actual metadata environment is not an exact typed input"));
            };
            if path != "compiler.env" {
                return Err(error("actual metadata environment names another member"));
            }
            step.inputs.get(name).cloned().ok_or_else(|| error("actual metadata environment binding is absent"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_derived_source_operands_normalize_lexically() {
        assert_eq!(
            lexically_normalized(Path::new("crates/crunch-pipeline/../crunch-build/../../vendor/snix-build/build.rs")),
            PathBuf::from("vendor/snix-build/build.rs")
        );
        assert_eq!(lexically_normalized(Path::new("./vendor/./a/../b.rs")), PathBuf::from("vendor/b.rs"));
        // An escape beyond the root keeps its leading parent components, so the
        // following admitted-root strip still rejects it.
        assert_eq!(lexically_normalized(Path::new("../outside.rs")), PathBuf::from("../outside.rs"));
        assert_eq!(
            lexically_normalized(Path::new("/mantle/release/source/./src/../src/lib.rs")),
            PathBuf::from("/mantle/release/source/src/lib.rs")
        );
    }

    fn selected_obligation_recipe() -> (SourceRecipe, ArtifactRef) {
        let reference = |id: &str| ArtifactRef::Produced {
            action_id: format!("mantle-stage1/{id}"),
            output_id: "data".into(),
        };
        let binary = reference("binary");
        let smoke = reference("smoke");
        let library = reference("library");
        let semantic_roots = BTreeMap::from([
            ("rust-unit:mantle".into(), vec![binary.clone()]),
            ("rust-unit:library".into(), vec![library.clone()]),
            ("build-script:library".into(), vec![reference("build-script")]),
        ]);
        let recipe = SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: "mantle-stage1".into(),
            preparation: RecipePreparation {
                tool: "selected-obligation-fixture".into(),
                provenance: "source graph admission only; no compiler or provider execution".into(),
            },
            steps: ["binary", "smoke", "library", "build-script"]
                .into_iter()
                .map(|id| RecipeStep {
                    id: id.into(),
                    inputs: BTreeMap::new(),
                    outputs: BTreeMap::from([("data".into(), RecipeOutput {
                        kind: ArtifactKind::Text,
                        bytes_max: 32,
                    })]),
                    operation: RecipeOperation::WriteText {
                        output: "data".into(),
                        text: "selected source product".into(),
                    },
                })
                .collect(),
            roots: execution_roots(&semantic_roots, &binary, &smoke),
            timeout_groups: Vec::new(),
            exports: BTreeMap::from([("mantle-stage1".into(), binary)]),
            semantic_roots,
        };
        (recipe, library)
    }

    #[test]
    fn selected_semantic_products_remain_execution_obligations() {
        let (mut recipe, library) = selected_obligation_recipe();
        crate::source_built_recipe::validate_source_recipe(&recipe).unwrap();
        recipe.roots.retain(|reference| reference != &library);
        assert!(crate::source_built_recipe::validate_source_recipe(&recipe).is_err());
    }

    #[test]
    fn unselected_helpers_do_not_become_dummy_execution_roots() {
        let (mut recipe, _) = selected_obligation_recipe();
        let mut helper = recipe.steps[0].clone();
        helper.id = "unselected-helper".into();
        recipe.steps.push(helper);
        assert!(crate::source_built_recipe::validate_source_recipe(&recipe).is_err());
    }
}
