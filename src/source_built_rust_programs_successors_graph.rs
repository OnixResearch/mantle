//! Original release crate/build-script topology and the run_rustc/std/compiler
//! cutover. No Cargo or bootstrap executable is an executor in this graph.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::Compiled;
use super::Context;
use super::ExecRequest;
use super::Fragment;
use super::HELPER_PATH;
use super::Package;
use super::STAGE;
use super::ScriptProducts;
use super::TRIPLE;
use super::error;
use super::input;
use super::library;
use super::lit;
use super::output;
use super::outputs;
use super::package_environment;
use super::product;
use super::require;
use super::resolve;
use crate::errors::RunError;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::WordPart;

const MAX_TREE_ENTRIES: usize = 65_536;
const MAX_PACKAGE_FIELDS: usize = 4_096;
const MAX_PACKAGE_DEPENDENCIES: usize = 16_384;
const MAX_SCRIPT_METADATA_ENTRIES: usize = 4_096;
const MAX_GROUP_ITEMS: usize = 16_384;
const MAX_CC_PACKAGES: usize = 256;

/// Declared environment words and their producer inputs for one package.
type PackageEnvironment = (BTreeMap<String, RecipeWord>, BTreeMap<String, ArtifactRef>);
type PackageScriptInputs<'a> = (
    &'a BTreeMap<String, ArtifactRef>,
    &'a BTreeMap<String, ArtifactRef>,
    &'a mut BTreeMap<String, RecipeWord>,
);
type PackageCompileInputs<'a> = (
    &'a [(String, ArtifactRef, String)],
    BTreeMap<String, Compiled>,
    &'a BTreeMap<String, RecipeWord>,
    &'a BTreeMap<String, ArtifactRef>,
    &'a [RecipeWord],
    BTreeMap<String, ArtifactRef>,
);
/// Direct dependency aliases, compiled closure, and generated inputs.
type PackageDependencies =
    (Vec<(String, ArtifactRef, String)>, BTreeMap<String, Compiled>, BTreeMap<String, ArtifactRef>);

#[derive(Clone)]
struct Unit {
    primary: Compiled,
    variants: Vec<Compiled>,
    closure: BTreeMap<String, Compiled>,
    generated: BTreeMap<String, ArtifactRef>,
}
struct Group {
    programs: BTreeMap<String, Compiled>,
    libraries: BTreeMap<String, ArtifactRef>,
}

enum OverlayKind<'a> {
    Script(&'a str),
    Library,
}

struct ScriptMetadataRequest<'a> {
    id: &'a str,
    package_world: ArtifactRef,
    own: Option<&'a ScriptProducts>,
    linked: &'a [(String, &'a ScriptProducts)],
}

struct CompileTargets<'a> {
    inputs: &'a mut BTreeMap<String, ArtifactRef>,
    environment: &'a mut BTreeMap<String, RecipeWord>,
    arguments: &'a mut Vec<RecipeWord>,
}

struct GroupContext<'a> {
    sources: &'a resolve::Sources,
    topology: &'a resolve::Topology,
    name: &'a str,
    binaries: &'a [(&'a str, &'a str)],
    is_profile_debug: bool,
    is_seed_overrides: bool,
}

struct GroupState {
    units: BTreeMap<resolve::Key, Unit>,
    scripts: BTreeMap<resolve::Key, ScriptProducts>,
    programs: BTreeMap<String, Compiled>,
    libraries: BTreeMap<String, ArtifactRef>,
}

struct BuildScriptRequest<'a> {
    unit_id: &'a str,
    package: &'a Package,
    script_path: &'a str,
    sources: &'a resolve::Sources,
    units: &'a BTreeMap<resolve::Key, Unit>,
    linked: &'a [(String, &'a ScriptProducts)],
    generated: &'a BTreeMap<String, ArtifactRef>,
    extra: &'a BTreeMap<String, ArtifactRef>,
}

struct LibraryCompileRequest<'a> {
    unit_id: &'a str,
    key: &'a resolve::Key,
    package: &'a Package,
    package_source: &'a ArtifactRef,
    crate_name: &'a str,
    path: &'a str,
    default_kind: String,
    is_seed_overrides: bool,
    dependencies: &'a [(String, ArtifactRef, String)],
    closure: BTreeMap<String, Compiled>,
    environment: &'a BTreeMap<String, RecipeWord>,
    extra: &'a BTreeMap<String, ArtifactRef>,
    arguments: &'a [RecipeWord],
    generated: BTreeMap<String, ArtifactRef>,
}

struct BinaryCompileRequest<'a> {
    unit_id: &'a str,
    key: &'a resolve::Key,
    package: &'a Package,
    sources: &'a resolve::Sources,
    package_source: &'a ArtifactRef,
    binaries: &'a [(&'a str, &'a str)],
    dependencies: &'a [(String, ArtifactRef, String)],
    units: &'a BTreeMap<resolve::Key, Unit>,
    environment: &'a BTreeMap<String, RecipeWord>,
    extra: &'a BTreeMap<String, ArtifactRef>,
    arguments: &'a [RecipeWord],
    generated: &'a BTreeMap<String, ArtifactRef>,
}

/// Preserve identity bytes without admitting label punctuation or ambiguous
/// escape markers. Original versions and crate-type arguments remain data.
fn label_component(value: &str) -> Result<Cow<'_, str>, RunError> {
    let safe = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
    let bytes = value
        .bytes()
        .try_fold(0usize, |size, byte| size.checked_add(if safe(byte) { 1 } else { 3 }))
        .ok_or_else(|| error("recipe label component size overflow"))?;
    if bytes == value.len() {
        return Ok(Cow::Borrowed(value));
    }
    let mut encoded = String::with_capacity(bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in value.bytes() {
        if safe(byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('_');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    debug_assert_eq!(encoded.len(), bytes);
    debug_assert!(encoded.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte)));
    Ok(Cow::Owned(encoded))
}

fn insert_toolchain_environment(environment: &mut BTreeMap<String, RecipeWord>, top: &str, directory: &str) {
    environment.insert("CARGO_MANIFEST_DIR".into(), input("package", format!("{top}/{directory}")));
    environment.insert("RUSTC".into(), input("package", "target-wrappers/rustc"));
    environment.insert("CC".into(), input("package", "target-wrappers/cc"));
    environment.insert("CXX".into(), input("package", "target-wrappers/c++"));
    environment.insert("AR".into(), input("package", "phase-tools/ar"));
    environment.insert("LLVM_CONFIG".into(), input("package", "llvm/bin/llvm-config"));
    for (key, path) in [
        ("COMPILER_PATH", "phase-tools"),
        ("MANTLE_GCC_ASSEMBLER", "phase-tools/as"),
        ("MANTLE_GCC_LINKER", "phase-tools/ld"),
        ("MANTLE_GCC_LINK_LIBC", "runtime/libc.so"),
        ("MANTLE_GCC_LINK_LIBM", "runtime/libc.so"),
        ("MANTLE_GCC_LINK_LIBGCC", "runtime/libgcc.a"),
        ("MANTLE_GCC_LINK_LIBGCC_EH", "runtime/libgcc_eh.a"),
        ("MANTLE_GCC_LINK_LIBGCC_S", "runtime/libgcc_s.so.1"),
        ("MANTLE_GCC_LINK_CRT", "runtime"),
    ] {
        environment.insert(key.into(), input("package", path));
    }
    environment.insert("MANTLE_TARGET_TOOLCHAIN_ROOT".into(), input("package", "native-provider"));
    let headers = super::attached("-I", "package", "linux-headers/include");
    for key in ["MANTLE_LINUX_HEADERS_CFLAGS", "CFLAGS", "CPPFLAGS", "CXXFLAGS"] {
        environment.insert(key.into(), headers.clone());
    }
    environment.insert("MANTLE_CAIRN_SYSROOT".into(), input("package", "sysroot"));
    environment.insert("LD_LIBRARY_PATH".into(), RecipeWord {
        parts: vec![
            WordPart::Input {
                name: "package".into(),
                path: "sysroot/lib".into(),
            },
            WordPart::Literal { text: ":".into() },
            WordPart::Runtime {
                mount: "/mantle-rust-runtime".into(),
                path: String::new(),
            },
        ],
    });
}

fn rewrite_sdk_flags(flags: &mut [RecipeWord]) {
    for word in flags {
        for part in &mut word.parts {
            if let WordPart::Input { name, path } = part {
                let prefix = match name.as_str() {
                    "phase-tools" => "phase-tools",
                    "native-provider" => "native-provider",
                    "native-sysroot" => "native-sysroot",
                    "rust-runtime" => "runtime",
                    _ => continue,
                };
                *path = if path.is_empty() {
                    prefix.into()
                } else {
                    format!("{prefix}/{path}")
                };
                *name = "package".into();
            }
        }
    }
}

fn resolve_library_kinds(request: &LibraryCompileRequest<'_>) -> Vec<String> {
    let mut kinds = if request.is_seed_overrides {
        vec!["rlib".into()]
    } else if request.default_kind == "proc-macro" {
        vec![request.default_kind.clone()]
    } else {
        let kinds = resolve::strings(request.package.manifest.get("lib").and_then(|lib| lib.get("crate-type")));
        if kinds.is_empty() {
            vec![request.default_kind.clone()]
        } else {
            kinds
        }
    };
    if kinds.len() == 2 && kinds.iter().any(|kind| kind == "rlib") && kinds.iter().any(|kind| kind == "dylib") {
        kinds = vec!["rlib,dylib".into()];
    }
    kinds
}

impl Context<'_, '_> {
    fn tree(&mut self, id: &str, entries: BTreeMap<String, ArtifactRef>) -> Result<ArtifactRef, RunError> {
        if entries.is_empty() {
            self.exec(ExecRequest {
                id,
                executable: self.helper.clone(),
                inputs: BTreeMap::new(),
                arguments: vec![lit("--empty"), output("tree")],
                environment: BTreeMap::new(),
                declared: outputs("tree", ArtifactKind::Tree),
            });
            return Ok(product(id, "tree"));
        }
        let mut inputs = BTreeMap::new();
        let mut paths = BTreeMap::new();
        for (index, (path, artifact)) in entries.into_iter().enumerate() {
            if inputs.len() >= MAX_TREE_ENTRIES || paths.len() >= MAX_TREE_ENTRIES {
                return Err(error("assembled tree entry count exceeds limit"));
            }
            let alias = format!("member-{index}");
            inputs.insert(alias.clone(), artifact);
            paths.insert(path, alias);
        }
        self.steps.push(RecipeStep {
            id: id.into(),
            inputs,
            outputs: BTreeMap::from([("tree".into(), super::spec(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: paths,
            },
        });
        Ok(product(id, "tree"))
    }
    fn world_base_entries(&mut self, id: &str, source: ArtifactRef) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        let tools = self.tree(
            &format!("{id}.tools"),
            [
                ("cc", "native.gcc"),
                ("c++", "native.gxx"),
                ("ar", "native.ar"),
                ("cc1", "native.cc1"),
                ("cc1plus", "native.cc1plus"),
                ("as", "native.as"),
                ("ld", "native.ld"),
                ("collect2", "native.collect2-query"),
            ]
            .into_iter()
            .map(|(name, role)| Ok((name.into(), self.native(role)?)))
            .collect::<Result<_, RunError>>()?,
        )?;
        let llvm_root = self
            .llvm
            .get("llvm-root")
            .ok_or_else(|| error("missing same-release LLVM product llvm-root"))?
            .clone();
        require(&llvm_root)?;
        let llvm_config = self
            .llvm
            .get("llvm-config")
            .ok_or_else(|| error("missing same-release LLVM product llvm-config"))?
            .clone();
        require(&llvm_config)?;
        let mut entries = BTreeMap::from([
            ("source".into(), source),
            ("rustc".into(), self.compiler.clone()),
            ("sysroot".into(), self.provider.clone()),
            ("runtime".into(), self.runtime["tree"].clone()),
            ("native-provider".into(), self.native("native.provider")?),
            ("native-sysroot".into(), self.native("native.sysroot")?),
            ("phase-tools".into(), tools),
            ("llvm".into(), llvm_root),
            ("llvm-config".into(), llvm_config),
            ("linux-headers".into(), self.native("linux.headers")?),
        ]);
        super::native::extend_world(self.request, &mut entries)?;
        Ok(entries)
    }
    fn populate_sdk_cache(&mut self, id: &str, entries: &BTreeMap<String, ArtifactRef>) -> Result<(), RunError> {
        if !self.sdk_cache.is_empty() {
            return Ok(());
        }
        let base = self.tree(&format!("{id}.sdk-world"), entries.clone())?;
        for (is_cxx, name) in [(false, "native-sdk-cc"), (true, "native-sdk-cxx")] {
            let mut flags = super::super::translation::sdk_arguments(is_cxx, true);
            rewrite_sdk_flags(&mut flags);
            let producer = format!("{id}.{name}");
            let mut arguments = Vec::with_capacity(flags.len().saturating_add(2));
            arguments.extend([lit("--native-sdk"), output("response")]);
            arguments.extend(flags);
            self.exec(ExecRequest {
                id: &producer,
                executable: self.helper.clone(),
                inputs: BTreeMap::from([("package".into(), base.clone())]),
                arguments,
                environment: BTreeMap::new(),
                declared: outputs("response", ArtifactKind::Text),
            });
            self.sdk_cache.insert(name.into(), product(&producer, "response"));
        }
        Ok(())
    }
    fn populate_target_wrappers(
        &mut self,
        id: &str,
        entries: &mut BTreeMap<String, ArtifactRef>,
    ) -> Result<(), RunError> {
        if self.sdk_cache.contains_key("target-wrappers") {
            return Ok(());
        }
        let package = self.tree(&format!("{id}.wrapper-world"), entries.clone())?;
        let empty = format!("{id}.wrapper-empty");
        self.exec(ExecRequest {
            id: &empty,
            executable: self.helper.clone(),
            inputs: BTreeMap::new(),
            arguments: vec![lit("--empty"), output("tree")],
            environment: BTreeMap::new(),
            declared: outputs("tree", ArtifactKind::Tree),
        });
        let initial =
            self.tree(&format!("{id}.wrapper-initial"), BTreeMap::from([("tmp".into(), product(&empty, "tree"))]))?;
        let mut recipe = crate::source_built_recipe::SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: STAGE.into(),
            preparation: crate::source_built_recipe::RecipePreparation {
                tool: "original-rust-target-wrapper-generator".into(),
                provenance: "Unchanged admitted Rust source-provider target CC generator and original CXX companion algorithm; original SDK response remains a source-produced input.".into(),
            },
            steps: Vec::new(),
            timeout_groups: Vec::new(),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
        };
        let controller = self
            .llvm
            .get("llvm-native-controller")
            .ok_or_else(|| error("original wrapper source-shell controller absent"))?
            .clone();
        let workspace = super::append_target_wrappers(&mut recipe, super::TargetWrappersRequest {
            request: self.request,
            id: &format!("{id}.target-wrappers"),
            package,
            controller,
            runtime_tree: self.runtime["tree"].clone(),
            first: false,
            cc_path: "phase-tools/cc",
            cxx_path: "phase-tools/c++",
            initial_workspace: initial,
        })?;
        self.steps.extend(recipe.steps);
        let wrappers =
            self.select(&format!("{id}.wrapper-directory"), workspace, "tmp/target-wrappers", ArtifactKind::Tree);
        self.sdk_cache.insert("target-wrappers".into(), wrappers.clone());
        entries.insert("target-wrappers".into(), wrappers);
        Ok(())
    }
    fn world(&mut self, source: ArtifactRef) -> Result<(), RunError> {
        self.world_generation += 1;
        let id = self.id(&format!("world-{}", self.world_generation));
        let mut entries = self.world_base_entries(&id, source)?;
        self.populate_sdk_cache(&id, &entries)?;
        entries.extend(self.sdk_cache.clone());
        self.populate_target_wrappers(&id, &mut entries)?;
        self.source = self.tree(&id, entries)?;
        Ok(())
    }
    fn package_env(
        &mut self,
        package: &Package,
        sources: &resolve::Sources,
        unit: &str,
    ) -> Result<PackageEnvironment, RunError> {
        let mut environment = package_environment(package, &self.version)?;
        let manifest = format!("{}/{}", self.top, package.key.manifest);
        let workspace = sources.workspace(&package.key.manifest).map(|(directory, _)| {
            if directory.is_empty() {
                format!("{}/Cargo.toml", self.top)
            } else {
                format!("{}/{directory}/Cargo.toml", self.top)
            }
        });
        let id = format!("{unit}.package-fields");
        let runtime = BTreeMap::from([("rust-runtime".into(), self.runtime["tree"].clone())]);
        let (step, fields) = super::super::minicargo::package_fields(super::super::minicargo::PackageFieldsRequest {
            id: &id,
            source: self.source.clone(),
            manifest: &manifest,
            workspace: workspace.as_deref(),
            helper: self.source_utility.clone(),
            runtime_inputs: runtime,
            runtime_mounts: BTreeMap::from([("/mantle-rust-runtime".into(), "rust-runtime".into())]),
        })?;
        self.steps.push(step);
        let mut inputs = BTreeMap::new();
        for (key, reference) in fields {
            if inputs.len() >= MAX_PACKAGE_FIELDS {
                return Err(error("package field input count exceeds limit"));
            }
            let alias = format!("package-field-{}", key.to_ascii_lowercase().replace('_', "-"));
            inputs.insert(alias.clone(), reference);
            environment.insert(key, RecipeWord {
                parts: vec![WordPart::TextInput { name: alias }],
            });
        }
        insert_toolchain_environment(&mut environment, &self.top, &package.directory);
        super::native::extend_environment(self.request, &mut environment)?;
        Ok((environment, inputs))
    }
    fn dependencies(
        &self,
        edges: &[resolve::Edge],
        units: &BTreeMap<resolve::Key, Unit>,
    ) -> Result<PackageDependencies, RunError> {
        if edges.len() > MAX_PACKAGE_DEPENDENCIES {
            return Err(error("direct dependency edge count exceeds limit"));
        }
        let mut direct = Vec::with_capacity(edges.len());
        let mut closure = BTreeMap::new();
        let mut generated = BTreeMap::new();
        for edge in edges {
            let unit = units
                .get(&edge.key)
                .ok_or_else(|| error(format!("original dependency compiled out of order: {}", edge.key.manifest)))?;
            if direct.len() >= MAX_PACKAGE_DEPENDENCIES {
                return Err(error("direct dependency count exceeds limit"));
            }
            direct.push((edge.name.clone(), unit.primary.directory.clone(), unit.primary.filename.clone()));
            if closure.len() >= MAX_PACKAGE_DEPENDENCIES {
                return Err(error("dependency closure exceeds limit"));
            }
            closure.extend(unit.closure.clone());
            if generated.len() >= MAX_PACKAGE_DEPENDENCIES {
                return Err(error("generated dependency state exceeds limit"));
            }
            generated.extend(unit.generated.clone());
            for variant in &unit.variants {
                if closure.len() >= MAX_PACKAGE_DEPENDENCIES {
                    return Err(error("dependency closure exceeds limit"));
                }
                closure.insert(variant.filename.clone(), variant.clone());
            }
        }
        Ok((direct, closure, generated))
    }
    fn search_inputs(
        &self,
        closure: &BTreeMap<String, Compiled>,
        inputs: &mut BTreeMap<String, ArtifactRef>,
        arguments: &mut Vec<RecipeWord>,
    ) {
        for (index, unit) in closure.values().enumerate() {
            let alias = format!("search-{index}");
            inputs.insert(alias.clone(), unit.directory.clone());
            arguments.extend([lit("-L"), super::attached("dependency=", &alias, "")]);
        }
    }
    fn append_script_metadata_entries(
        &mut self,
        request: &ScriptMetadataRequest<'_>,
        helper_inputs: &mut BTreeMap<String, ArtifactRef>,
        words: &mut Vec<RecipeWord>,
    ) -> Result<(), RunError> {
        for (index, (links, script)) in request
            .own
            .map(|script| (None, script))
            .into_iter()
            .chain(request.linked.iter().map(|(links, script)| (Some(links.as_str()), *script)))
            .enumerate()
        {
            if helper_inputs.len() >= MAX_SCRIPT_METADATA_ENTRIES {
                return Err(error("script metadata input count exceeds limit"));
            }
            let stdout = format!("script-stdout-{index}");
            helper_inputs.insert(stdout.clone(), script.stdout.clone());
            let logical = format!("{}.metadata-root-{index}", request.id);
            self.steps.push(RecipeStep {
                id: logical.clone(),
                inputs: BTreeMap::new(),
                outputs: BTreeMap::from([("root".into(), super::spec(ArtifactKind::Text))]),
                operation: RecipeOperation::WriteText {
                    output: "root".into(),
                    text: script.logical_out.clone(),
                },
            });
            let root = format!("script-root-{index}");
            helper_inputs.insert(root.clone(), product(&logical, "root"));
            if let Some(links) = links {
                words.extend([lit("--dependency"), lit(links)]);
            } else {
                words.push(lit("--own"));
            }
            words.extend([
                input(&stdout, ""),
                RecipeWord {
                    parts: vec![WordPart::TextInput { name: root }],
                },
                input("package", ""),
            ]);
        }
        Ok(())
    }
    fn script_metadata(
        &mut self,
        request: ScriptMetadataRequest<'_>,
        targets: CompileTargets<'_>,
    ) -> Result<(), RunError> {
        let (cfg, cfg_environment) = self.cfg_cache[&self.compiler].clone();
        if request.own.is_none() && request.linked.is_empty() {
            targets.inputs.insert("metadata".into(), cfg_environment);
            targets.environment.insert("MANTLE_CAIRN_COMPILE_ENV".into(), input("metadata", "compiler.env"));
            return Ok(());
        }
        let mut helper_inputs = BTreeMap::from([("package".into(), request.package_world.clone())]);
        let entry_count = usize::from(request.own.is_some()).saturating_add(request.linked.len());
        let mut words = Vec::with_capacity(entry_count.saturating_mul(5).saturating_add(1));
        words.push(output("metadata"));
        self.append_script_metadata_entries(&request, &mut helper_inputs, &mut words)?;
        let metadata = format!("{}.metadata", request.id);
        self.exec(ExecRequest {
            id: &metadata,
            executable: self.metadata_helper.clone(),
            inputs: helper_inputs,
            arguments: words,
            environment: BTreeMap::new(),
            declared: outputs("metadata", ArtifactKind::Tree),
        });
        let combined = format!("{}.cargo-environment", request.id);
        self.exec(ExecRequest {
            id: &combined,
            executable: self.helper.clone(),
            inputs: BTreeMap::from([("cfg".into(), cfg), ("base".into(), product(&metadata, "metadata"))]),
            arguments: vec![
                lit("--cargo-metadata"),
                input("cfg", ""),
                output("metadata"),
                input("base", ""),
            ],
            environment: BTreeMap::new(),
            declared: outputs("metadata", ArtifactKind::Tree),
        });
        targets.inputs.insert("metadata".into(), product(&combined, "metadata"));
        targets.environment.insert("MANTLE_CAIRN_COMPILE_ENV".into(), input("metadata", "compiler.env"));
        targets.arguments.push(super::attached("@", "metadata", "compiler.rsp"));
        Ok(())
    }
    fn overlay(&mut self, id: &str, package: &Package, kind: OverlayKind<'_>) -> ArtifactRef {
        let words = match kind {
            OverlayKind::Script(script_path) => {
                let source = format!("{}/{script_path}", self.top);
                vec![
                    lit("--original-script-overlay"),
                    input("package", &source),
                    input("package", &source),
                    output("source-overlay"),
                ]
            }
            OverlayKind::Library => vec![
                lit("--process-library"),
                input("package", ""),
                input("package", format!("{}/{}", self.top, package.directory)),
                lit(&package.name),
                output("source-overlay"),
            ],
        };
        self.exec(ExecRequest {
            id,
            executable: self.helper.clone(),
            inputs: BTreeMap::from([("package".into(), self.source.clone())]),
            arguments: words,
            environment: BTreeMap::new(),
            declared: outputs("source-overlay", ArtifactKind::Tree),
        });
        product(id, "source-overlay")
    }
    fn ensure_target_cfg(&mut self) {
        if self.cfg_cache.contains_key(&self.compiler) {
            return;
        }
        let query = self.id("target-cfg");
        self.exec(ExecRequest {
            id: &query,
            executable: self.compiler.clone(),
            inputs: BTreeMap::from([("provider".into(), self.provider.clone())]),
            arguments: vec![
                lit("--target"),
                lit(TRIPLE),
                lit("--print"),
                lit("cfg"),
                lit("-Ctarget-feature=-crt-static"),
                lit("--sysroot"),
                input("provider", ""),
            ],
            environment: BTreeMap::new(),
            declared: outputs("cfg", ArtifactKind::Text),
        });
        let cfg = product(&query, "stdout");
        let metadata = self.id("target-environment");
        self.exec(ExecRequest {
            id: &metadata,
            executable: self.helper.clone(),
            inputs: BTreeMap::from([("cfg".into(), cfg.clone())]),
            arguments: vec![lit("--cargo-metadata"), input("cfg", ""), output("metadata")],
            environment: BTreeMap::new(),
            declared: outputs("metadata", ArtifactKind::Tree),
        });
        self.cfg_cache.insert(self.compiler.clone(), (cfg, product(&metadata, "metadata")));
    }
    fn compile_build_script(
        &mut self,
        request: &BuildScriptRequest<'_>,
        package_source: &ArtifactRef,
        environment: &BTreeMap<String, RecipeWord>,
    ) -> Result<Compiled, RunError> {
        let script_id = format!("{}.build-script", request.unit_id);
        let (script_dependencies, script_closure, build_generated) =
            self.dependencies(&request.package.build_dependencies, request.units)?;
        let mut script_generated = request.generated.clone();
        script_generated.extend(build_generated);
        let mut script_inputs = request.extra.clone();
        let mut script_arguments = Vec::with_capacity(script_closure.len().saturating_mul(2));
        let mut script_environment = environment.clone();
        self.search_inputs(&script_closure, &mut script_inputs, &mut script_arguments);
        let overlay = self.overlay(
            &format!("{script_id}.source-overlay"),
            request.package,
            OverlayKind::Script(request.script_path),
        );
        script_inputs.insert("source-overlay".into(), overlay);
        script_environment.insert("MANTLE_CAIRN_SOURCE_OVERLAY".into(), input("source-overlay", "overlay.frame"));
        let old = self.provider.clone();
        self.provider = self.host_provider.clone();
        let is_previous_override = self.build_override;
        self.build_override = true;
        let executable = self.compile_program(super::CompileProgramRequest {
            id: &script_id,
            tree: package_source.clone(),
            source_path: &format!("{}/{}", self.top, request.script_path),
            crate_name: "build_script_build",
            crate_type: "bin",
            edition: &request.package.edition,
            dependencies: &script_dependencies,
            environment: script_environment,
            extra_inputs: script_inputs,
            extra_args: script_arguments,
            generated: &script_generated,
        })?;
        self.build_override = is_previous_override;
        self.provider = old;
        Ok(executable)
    }
    fn run_package_build_script(
        &mut self,
        request: BuildScriptRequest<'_>,
        environment: &mut BTreeMap<String, RecipeWord>,
    ) -> Result<ScriptProducts, RunError> {
        let script_id = format!("{}.build-script", request.unit_id);
        let package_source = self.source.clone();
        let executable = self.compile_build_script(&request, &package_source, environment)?;
        let script_generated = executable.generated.clone();
        let mut runtime_inputs = request.extra.clone();
        runtime_inputs.insert("rust-runtime".into(), self.runtime["tree"].clone());
        for name in ["llvm-config", "llvm-native-controller"] {
            runtime_inputs.insert(
                name.into(),
                self.llvm.get(name).ok_or_else(|| error(format!("missing exact LLVM export {name}")))?.clone(),
            );
        }
        let mut runtime_arguments = Vec::new();
        self.script_metadata(
            ScriptMetadataRequest {
                id: &format!("{script_id}.runtime"),
                package_world: package_source.clone(),
                own: None,
                linked: request.linked,
            },
            CompileTargets {
                inputs: &mut runtime_inputs,
                environment,
                arguments: &mut runtime_arguments,
            },
        )?;
        environment.remove("MANTLE_CAIRN_COMPILE_ENV");
        environment.insert("MANTLE_CAIRN_SCRIPT_ENV".into(), input("metadata", "compiler.env"));
        let slots =
            source_schedule_bound(self.reservations, &format!("{script_id}.run"), request.sources, request.package)?;
        let run = super::native::schedule(super::native::NativeScheduleRequest {
            request: self.request,
            id: &format!("{script_id}.run"),
            executable: executable.artifact,
            package: package_source,
            compiler: self.compiler.clone(),
            helper: self.helper.clone(),
            environment: environment.clone(),
            inputs: runtime_inputs,
            slots,
            generated: &script_generated,
        })?;
        self.steps.extend(run.steps);
        let mut roots = script_generated;
        roots.insert(run.logical_out.clone(), run.out_dir.clone());
        self.project_generated(&format!("{script_id}.run"), run.generated_tmp, &roots)?;
        Ok(ScriptProducts {
            stdout: run.stdout,
            out_dir: run.out_dir,
            logical_out: run.logical_out,
        })
    }
    fn compile_package_libraries(
        &mut self,
        request: LibraryCompileRequest<'_>,
        libraries: &mut BTreeMap<String, ArtifactRef>,
    ) -> Result<(Unit, BTreeMap<String, ArtifactRef>), RunError> {
        let kinds = resolve_library_kinds(&request);
        let mut generated = request.generated;
        let mut variants = Vec::with_capacity(kinds.len().saturating_mul(2));
        for kind in kinds {
            let old = self.provider.clone();
            if request.key.host {
                self.provider = self.host_provider.clone();
            }
            let is_previous_override = self.build_override;
            self.build_override = request.key.host;
            let compiled = self.compile_program(super::CompileProgramRequest {
                id: &format!("{}.lib.{}", request.unit_id, label_component(&kind)?),
                tree: request.package_source.clone(),
                source_path: &format!("{}/{}/{}", self.top, request.package.directory, request.path),
                crate_name: request.crate_name,
                crate_type: &kind,
                edition: &request.package.edition,
                dependencies: request.dependencies,
                environment: request.environment.clone(),
                extra_inputs: request.extra.clone(),
                extra_args: request.arguments.to_vec(),
                generated: &generated,
            })?;
            self.build_override = is_previous_override;
            self.provider = old;
            if !request.key.host {
                if libraries.len() >= MAX_GROUP_ITEMS {
                    return Err(error("group library count exceeds limit"));
                }
                libraries.insert(compiled.filename.clone(), compiled.artifact.clone());
                libraries.extend(compiled.companions.clone());
            }
            generated = compiled.generated.clone();
            for (filename, artifact) in &compiled.companions {
                if variants.len() >= MAX_GROUP_ITEMS {
                    return Err(error("library variant count exceeds limit"));
                }
                variants.push(Compiled {
                    artifact: artifact.clone(),
                    filename: filename.clone(),
                    directory: compiled.directory.clone(),
                    companions: BTreeMap::new(),
                    generated: compiled.generated.clone(),
                });
            }
            if variants.len() >= MAX_GROUP_ITEMS {
                return Err(error("library variant count exceeds limit"));
            }
            variants.push(compiled);
        }
        let primary = variants.iter().find(|unit| unit.filename.ends_with(".rlib")).unwrap_or(&variants[0]).clone();
        Ok((
            Unit {
                primary,
                variants,
                closure: request.closure,
                generated: generated.clone(),
            },
            generated,
        ))
    }
    fn compile_package_binaries(
        &mut self,
        request: BinaryCompileRequest<'_>,
        programs: &mut BTreeMap<String, Compiled>,
    ) -> Result<(), RunError> {
        for (manifest, binary) in request
            .binaries
            .iter()
            .filter(|(manifest, _)| *manifest == request.key.manifest && !request.key.host)
        {
            let target = request.package.manifest.get("bin").and_then(toml::Value::as_array).and_then(|bins| {
                bins.iter().find(|target| target.get("name").and_then(toml::Value::as_str) == Some(*binary))
            });
            let default_path = if *binary == request.package.name {
                "src/main.rs".to_owned()
            } else {
                format!("src/bin/{binary}.rs")
            };
            let path =
                target.and_then(|target| target.get("path")).and_then(toml::Value::as_str).unwrap_or(&default_path);
            let mut direct = request.dependencies.to_vec();
            let mut inputs = request.extra.clone();
            let mut args = request.arguments.to_vec();
            if let Some(unit) = request.units.get(request.key) {
                let (lib_name, _, _) = library(request.package, request.sources).ok_or_else(|| {
                    error(format!("compiled unit {} lacks its own library metadata", request.package.name))
                })?;
                direct.push((lib_name, unit.primary.directory.clone(), unit.primary.filename.clone()));
                let mut own = unit.closure.clone();
                for variant in &unit.variants {
                    if own.len() >= MAX_GROUP_ITEMS {
                        return Err(error("binary dependency closure exceeds limit"));
                    }
                    own.insert(variant.filename.clone(), variant.clone());
                }
                self.search_inputs(&own, &mut inputs, &mut args);
            }
            let compiled = self.compile_program(super::CompileProgramRequest {
                id: &format!("{}.bin.{binary}", request.unit_id),
                tree: request.package_source.clone(),
                source_path: &format!("{}/{}/{path}", self.top, request.package.directory),
                crate_name: &binary.replace('-', "_"),
                crate_type: "bin",
                edition: &request.package.edition,
                dependencies: &direct,
                environment: request.environment.clone(),
                extra_inputs: inputs,
                extra_args: args,
                generated: request.generated,
            })?;
            if programs.len() >= MAX_GROUP_ITEMS {
                return Err(error("compiled program count exceeds limit"));
            }
            programs.insert(format!("{manifest}:{binary}"), compiled);
        }
        Ok(())
    }
    fn resolve_seed_script_override(
        &mut self,
        ctx: &GroupContext<'_>,
        unit_id: &str,
        package: &Package,
    ) -> Result<Option<ScriptProducts>, RunError> {
        if !ctx.is_seed_overrides {
            return Ok(None);
        }
        let stdout = self.select(
            &format!("{unit_id}.original-script-override"),
            self.mrustc_source.clone(),
            &format!("mrustc-0.12.0/script-overrides/stable-1.90.0-linux/build_{}.txt", package.name),
            ArtifactKind::Text,
        );
        let out_dir = self.tree(&format!("{unit_id}.initial-out-dir"), BTreeMap::new())?;
        Ok(Some(ScriptProducts {
            stdout,
            out_dir,
            logical_out: super::native::out_directory(&format!("{unit_id}.build-script.run")),
        }))
    }
    fn execute_package_script(
        &mut self,
        ctx: &GroupContext<'_>,
        state: &GroupState,
        target: (&str, &resolve::Key),
        inputs: PackageScriptInputs<'_>,
    ) -> Result<Option<ScriptProducts>, RunError> {
        let (unit_id, key) = target;
        let package = &ctx.topology.packages[key];
        let Some(script_path) = &package.script else {
            return Ok(None);
        };
        if let Some(override_products) = self.resolve_seed_script_override(ctx, unit_id, package)? {
            return Ok(Some(override_products));
        }
        let (extra, generated, environment) = inputs;
        let linked = package
            .dependencies
            .iter()
            .filter_map(|edge| {
                ctx.topology.packages[&edge.key]
                    .links
                    .as_ref()
                    .and_then(|links| state.scripts.get(&edge.key).map(|script| (links.clone(), script)))
            })
            .collect::<Vec<_>>();
        self.run_package_build_script(
            BuildScriptRequest {
                unit_id,
                package,
                script_path,
                sources: ctx.sources,
                units: &state.units,
                linked: &linked,
                generated,
                extra,
            },
            environment,
        )
        .map(Some)
    }
    fn prepare_package_compile_args(
        &mut self,
        unit_id: &str,
        package: &Package,
        context: (Option<&ScriptProducts>, &BTreeMap<String, Compiled>),
        targets: (&mut BTreeMap<String, ArtifactRef>, &mut BTreeMap<String, RecipeWord>),
    ) -> Result<(ArtifactRef, Vec<RecipeWord>), RunError> {
        let (own_script, closure) = context;
        let (extra, environment) = targets;
        let arg_capacity = closure
            .len()
            .saturating_mul(2)
            .saturating_add(package.features.len().saturating_mul(2))
            .saturating_add(4);
        let mut arguments = Vec::with_capacity(arg_capacity);
        self.search_inputs(closure, extra, &mut arguments);
        environment.remove("MANTLE_CAIRN_SCRIPT_ENV");
        let package_source = self.source.clone();
        self.script_metadata(
            ScriptMetadataRequest {
                id: unit_id,
                package_world: package_source.clone(),
                own: own_script,
                linked: &[],
            },
            CompileTargets {
                inputs: extra,
                environment,
                arguments: &mut arguments,
            },
        )?;
        if package.name == "autocfg" {
            let overlay = self.overlay(&format!("{unit_id}.source-overlay"), package, OverlayKind::Library);
            extra.insert("source-overlay".into(), overlay);
            environment.insert("MANTLE_CAIRN_SOURCE_OVERLAY".into(), input("source-overlay", "overlay.frame"));
        }
        for feature in &package.features {
            if arguments.len() >= MAX_GROUP_ITEMS {
                return Err(error("package compiler arguments exceed limit"));
            }
            arguments.extend([lit("--cfg"), lit(format!("feature={feature:?}"))]);
        }
        Ok((package_source, arguments))
    }
    fn compile_package_targets(
        &mut self,
        ctx: &GroupContext<'_>,
        state: &mut GroupState,
        target: (&str, &resolve::Key, &ArtifactRef),
        compile: PackageCompileInputs<'_>,
    ) -> Result<(), RunError> {
        let (unit_id, key, package_source) = target;
        let (dependencies, closure, environment, extra, arguments, mut generated) = compile;
        let package = &ctx.topology.packages[key];
        if let Some((crate_name, path, default_kind)) = library(package, ctx.sources) {
            let (unit, updated_generated) = self.compile_package_libraries(
                LibraryCompileRequest {
                    unit_id,
                    key,
                    package,
                    package_source,
                    crate_name: &crate_name,
                    path: &path,
                    default_kind,
                    is_seed_overrides: ctx.is_seed_overrides,
                    dependencies,
                    closure,
                    environment,
                    extra,
                    arguments,
                    generated,
                },
                &mut state.libraries,
            )?;
            generated = updated_generated;
            if state.units.len() >= MAX_GROUP_ITEMS {
                return Err(error("compiled unit count exceeds limit"));
            }
            state.units.insert(key.clone(), unit);
        }
        self.compile_package_binaries(
            BinaryCompileRequest {
                unit_id,
                key,
                package,
                sources: ctx.sources,
                package_source,
                binaries: ctx.binaries,
                dependencies,
                units: &state.units,
                environment,
                extra,
                arguments,
                generated: &generated,
            },
            &mut state.programs,
        )
    }
    fn compile_group_package(
        &mut self,
        ctx: &GroupContext<'_>,
        key: &resolve::Key,
        state: &mut GroupState,
    ) -> Result<(), RunError> {
        let package = &ctx.topology.packages[key];
        let unit_id = self.id(&format!(
            "{}.{}.{}.{}",
            ctx.name,
            label_component(&package.name)?,
            label_component(&package.version)?,
            if key.host { "host" } else { "target" }
        ));
        let (mut environment, mut extra) = self.package_env(package, ctx.sources, &unit_id)?;
        environment.insert("DEBUG".into(), lit(if ctx.is_profile_debug { "true" } else { "false" }));
        let (dependencies, closure, mut generated) = self.dependencies(&package.dependencies, &state.units)?;
        if let Some(script_products) =
            self.execute_package_script(ctx, state, (&unit_id, key), (&extra, &generated, &mut environment))?
        {
            if state.scripts.len() >= MAX_GROUP_ITEMS {
                return Err(error("build script count exceeds limit"));
            }
            state.scripts.insert(key.clone(), script_products);
        }
        if let Some(script) = state.scripts.get(key) {
            generated.insert(script.logical_out.clone(), script.out_dir.clone());
        }
        let (package_source, arguments) = self.prepare_package_compile_args(
            &unit_id,
            package,
            (state.scripts.get(key), &closure),
            (&mut extra, &mut environment),
        )?;
        self.compile_package_targets(
            ctx,
            state,
            (&unit_id, key, &package_source),
            (&dependencies, closure, &environment, &extra, &arguments, generated),
        )
    }
    fn group(
        &mut self,
        sources: &resolve::Sources,
        name: &str,
        goals: &[(&str, &[&str])],
        binaries: &[(&str, &str)],
    ) -> Result<Group, RunError> {
        self.ensure_target_cfg();
        let profile = super::profile::select(sources, &self.version, name, self.stage_zero)?;
        self.profile_arguments = profile.arguments;
        self.incremental = profile.incremental;
        let is_seed_overrides = self.version == "1.90.0" && name == "std-initial";
        let topology = resolve::resolve_with_scripts(sources, goals, !is_seed_overrides)?;
        let ctx = GroupContext {
            sources,
            topology: &topology,
            name,
            binaries,
            is_profile_debug: profile.debug,
            is_seed_overrides,
        };
        let mut state = GroupState {
            units: BTreeMap::new(),
            scripts: BTreeMap::new(),
            programs: BTreeMap::new(),
            libraries: BTreeMap::new(),
        };
        for key in &topology.order {
            self.compile_group_package(&ctx, key, &mut state)?;
        }
        Ok(Group {
            programs: state.programs,
            libraries: state.libraries,
        })
    }
}

/// Source-authored resource reservation, not a claimed generator command count.
/// Every slot is guarded by actual suspended source execution; exhaustion fails.
fn source_schedule_bound(
    policy: &crate::source_built_program_authoring::ContinuationReservationPolicy,
    phase: &str,
    sources: &resolve::Sources,
    package: &Package,
) -> Result<usize, RunError> {
    let prefix = format!("{}/", package.directory);
    let files = sources
        .members
        .iter()
        .filter(|member| {
            member.starts_with(&prefix)
                && matches!(member.rsplit('.').next(), Some("c" | "cc" | "cpp" | "cxx" | "S" | "s"))
        })
        .count();
    let files = u32::try_from(files).map_err(|_| error("selected source file reservation hint exceeds u32"))?;
    let step_ceiling = u32::try_from(crate::source_built_recipe::STEP_COUNT_MAX)
        .map_err(|_| error("source recipe step ceiling exceeds u32"))?;
    policy.native_slots(phase, files, step_ceiling)
}

pub(crate) struct AuthorVersionRequest<'a> {
    pub(crate) request: &'a AuthoringRequest<'a>,
    pub(crate) version: &'a str,
    pub(crate) source_tree: ArtifactRef,
    pub(crate) bootstrap_compiler: ArtifactRef,
    pub(crate) bootstrap_provider: ArtifactRef,
    pub(crate) llvm_exports: &'a BTreeMap<String, ArtifactRef>,
    pub(crate) runtime_members: &'a BTreeMap<String, ArtifactRef>,
    pub(crate) source_utility: ArtifactRef,
    pub(crate) bootstrap_helper: ArtifactRef,
    pub(crate) mrustc_source: ArtifactRef,
    pub(crate) reservations: &'a crate::source_built_program_authoring::ContinuationReservationPolicy,
    pub(crate) translator: ArtifactRef,
}

struct CompilerProducts {
    compiler_image: ArtifactRef,
    rustlib: ArtifactRef,
    compiler_libraries: BTreeMap<String, ArtifactRef>,
}

const COMPILER_GOALS: [(&str, &[&str]); 1] = [("compiler/rustc/Cargo.toml", &["llvm"])];
const STANDARD_GOALS: [(&str, &[&str]); 1] = [("library/sysroot/Cargo.toml", &["panic-unwind"])];
const CARGO_GOALS: [(&str, &[&str]); 1] = [("src/tools/cargo/Cargo.toml", &["vendored-openssl", "all-static"])];

fn validate_author_request(params: &AuthorVersionRequest<'_>) -> Result<String, RunError> {
    let route = crate::source_built_rust_programs::source_route(params.request.source_roots)?;
    if !route.stages.iter().any(|stage| stage.rust_version == params.version) {
        return Err(error(format!("release {} is outside admitted original route", params.version)));
    }
    for reference in [
        &params.source_tree,
        &params.bootstrap_compiler,
        &params.bootstrap_provider,
        &params.source_utility,
        &params.bootstrap_helper,
        &params.mrustc_source,
        &params.translator,
    ] {
        require(reference)?;
    }
    for reference in params.runtime_members.values() {
        require(reference)?;
    }
    if !params.runtime_members.contains_key("tree") {
        return Err(error("original Rust runtime tree is absent"));
    }
    Ok(route.final_version)
}

fn create_source_context<'a>(params: AuthorVersionRequest<'a>, original_top: &str) -> (Context<'a, 'a>, ArtifactRef) {
    let AuthorVersionRequest {
        request,
        version,
        source_tree,
        bootstrap_compiler,
        bootstrap_provider,
        llvm_exports,
        runtime_members,
        source_utility,
        bootstrap_helper,
        mrustc_source,
        reservations,
        translator,
    } = params;
    let prefix = format!("successor-{version}");
    let context = Context {
        request,
        source: source_tree.clone(),
        compiler: bootstrap_compiler,
        provider: bootstrap_provider.clone(),
        host_provider: bootstrap_provider,
        source_utility,
        mrustc_source,
        helper: bootstrap_helper.clone(),
        metadata_helper: bootstrap_helper,
        llvm: llvm_exports.clone(),
        translator,
        version: version.into(),
        prefix,
        top: format!("source/{original_top}"),
        steps: Vec::new(),
        files: BTreeMap::from([(HELPER_PATH.into(), super::helper_source())]),
        runtime: runtime_members.clone(),
        bootstrap: false,
        build_override: false,
        force_unstable: false,
        reservations,
        world_generation: 0,
        profile_arguments: Vec::new(),
        incremental: false,
        stage_zero: true,
        generated_current: BTreeMap::new(),
        cfg_cache: BTreeMap::new(),
        sdk_cache: BTreeMap::new(),
    };
    (context, source_tree)
}

fn apply_source_overlays(
    context: &mut Context<'_, '_>,
    sources: &resolve::Sources,
    source_tree: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let prefix = context.prefix.clone();
    let mut cc = BTreeSet::new();
    for goals in [&COMPILER_GOALS[..], &STANDARD_GOALS[..], &CARGO_GOALS[..]] {
        for package in resolve::resolve(sources, goals)?.packages.values() {
            if package.name == "cc" {
                if cc.len() >= MAX_CC_PACKAGES {
                    return Err(error("cc overlay package count exceeds limit"));
                }
                cc.insert(package.directory.clone());
            }
        }
    }
    let overlay = format!("{prefix}.native-source-overlay");
    let mut args = Vec::with_capacity(cc.len().saturating_add(3));
    args.extend([lit("--cc-overlay"), input("source", ""), output("tree")]);
    for package in cc {
        args.push(input("source", format!("{}/{package}", sources.top)));
    }
    context.exec(ExecRequest {
        id: &overlay,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([("source".into(), source_tree)]),
        arguments: args,
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    let std_overlay = format!("{prefix}.std-process-overlay");
    context.exec(ExecRequest {
        id: &std_overlay,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([
            ("source".into(), product(&overlay, "tree")),
            (
                "descriptor".into(),
                super::super::helper_source_ref(super::super::minicargo::STD_PROCESS_DESCRIPTOR_PATH),
            ),
            ("module".into(), super::super::helper_source_ref(super::super::minicargo::STD_PROCESS_MODULE_PATH)),
        ]),
        arguments: vec![
            lit("--std-process-overlay"),
            input("source", ""),
            output("tree"),
            input("descriptor", ""),
            input("module", ""),
        ],
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    Ok(product(&std_overlay, "tree"))
}

fn author_bootstrap_std(
    context: &mut Context<'_, '_>,
    sources: &resolve::Sources,
    original: &ArtifactRef,
    prefix: &str,
) -> Result<ArtifactRef, RunError> {
    context.world(original.clone())?;
    context.bootstrap = true;
    context.force_unstable = true;
    let std_initial = context.group(sources, "std-initial", &STANDARD_GOALS, &[])?;
    let initial_libs = context.tree(&format!("{prefix}.std-initial.rustlib"), std_initial.libraries)?;
    let old_bin = context
        .tree(&format!("{prefix}.bootstrap-bin"), BTreeMap::from([("rustc".into(), context.compiler.clone())]))?;
    context.provider = install_provider(
        context,
        &format!("{prefix}.std-initial.provider"),
        old_bin.clone(),
        initial_libs.clone(),
        BTreeMap::new(),
    )?;
    context.host_provider = context.provider.clone();
    if context.version == "1.90.0" {
        context.world(original.clone())?;
        let proper = context.group(sources, "std-bootstrap", &STANDARD_GOALS, &[])?;
        let libs = context.tree(&format!("{prefix}.std-bootstrap.rustlib"), proper.libraries)?;
        context.provider = install_provider(
            context,
            &format!("{prefix}.std-bootstrap.provider"),
            old_bin,
            libs.clone(),
            BTreeMap::new(),
        )?;
        context.host_provider = context.provider.clone();
        Ok(libs)
    } else {
        Ok(initial_libs)
    }
}

fn author_source_helper(context: &mut Context<'_, '_>, prefix: &str) -> Result<(), RunError> {
    let helper_source = super::super::helper_source_ref(HELPER_PATH);
    let helper_tree =
        context.tree(&format!("{prefix}.source-helper.file"), BTreeMap::from([("helper.rs".into(), helper_source)]))?;
    let helper_world = format!("{prefix}.source-helper.package");
    context.exec(ExecRequest {
        id: &helper_world,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([
            ("native-world".into(), context.source.clone()),
            ("helper-source".into(), helper_tree),
        ]),
        arguments: vec![
            lit("--merge-trees"),
            output("tree"),
            input("native-world", ""),
            input("helper-source", ""),
        ],
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    // Cairn's pure-I/O helper is not a standard-library or compiler Cargo
    // product: do not inherit std's prefer-dynamic/incremental profile.
    let previous_profile = std::mem::take(&mut context.profile_arguments);
    let is_previous_incremental = context.incremental;
    context.incremental = false;
    let helper = context.compile_program(super::CompileProgramRequest {
        id: &format!("{prefix}.source-helper"),
        tree: product(&helper_world, "tree"),
        source_path: "helper.rs",
        crate_name: "mantle_rust_source_helper",
        crate_type: "bin",
        edition: "2021",
        dependencies: &[],
        environment: BTreeMap::from([("CARGO_MANIFEST_DIR".into(), input("package", ""))]),
        extra_inputs: BTreeMap::new(),
        extra_args: Vec::new(),
        generated: &BTreeMap::new(),
    })?;
    context.profile_arguments = previous_profile;
    context.incremental = is_previous_incremental;
    context.helper = helper.artifact.clone();
    context.metadata_helper = helper.artifact;
    Ok(())
}

fn author_compiler_and_final_std(
    context: &mut Context<'_, '_>,
    sources: &resolve::Sources,
    original: &ArtifactRef,
    initial_libs: ArtifactRef,
    prefix: &str,
) -> Result<CompilerProducts, RunError> {
    context.prefix = format!("{prefix}.compiler");
    context.world(original.clone())?;
    let compiler =
        context.group(sources, "compiler", &COMPILER_GOALS, &[("compiler/rustc/Cargo.toml", "rustc-main")])?;
    let compiler_image = compiler
        .programs
        .get("compiler/rustc/Cargo.toml:rustc-main")
        .ok_or_else(|| error("original compiler binary target absent"))?
        .artifact
        .clone();
    let compiler_libraries = compiler.libraries;
    let compiler_bin = context
        .tree(&format!("{prefix}.intermediate-bin"), BTreeMap::from([("rustc".into(), compiler_image.clone())]))?;
    context.provider = install_provider(
        context,
        &format!("{prefix}.intermediate-provider"),
        compiler_bin,
        initial_libs,
        compiler_libraries.clone(),
    )?;
    context.compiler = compiler_image.clone();
    context.host_provider = context.provider.clone();
    context.bootstrap = false;
    context.prefix = format!("{prefix}.final-std");
    context.world(original.clone())?;
    context.stage_zero = false;
    let std_final = context.group(sources, "std-final", &STANDARD_GOALS, &[])?;
    let rustlib = context.tree(&format!("{prefix}.rustlib"), std_final.libraries)?;
    let compiler_bin =
        context.tree(&format!("{prefix}.compiler-bin"), BTreeMap::from([("rustc".into(), compiler_image.clone())]))?;
    context.provider = install_provider(
        context,
        &format!("{prefix}.compiler-provider"),
        compiler_bin,
        rustlib.clone(),
        compiler_libraries.clone(),
    )?;
    context.host_provider = context.provider.clone();
    Ok(CompilerProducts {
        compiler_image,
        rustlib,
        compiler_libraries,
    })
}

fn author_tools_and_bin(
    context: &mut Context<'_, '_>,
    sources: &resolve::Sources,
    original: ArtifactRef,
    products: &CompilerProducts,
    final_version: &str,
) -> Result<(ArtifactRef, BTreeMap<String, ArtifactRef>), RunError> {
    let prefix = format!("successor-{}", context.version);
    context.force_unstable = context.version == "1.90.0";
    context.prefix = format!("{prefix}.tools");
    context.world(original)?;
    let cargo = context.group(sources, "cargo", &CARGO_GOALS, &[("src/tools/cargo/Cargo.toml", "cargo")])?;
    let cargo = cargo.programs["src/tools/cargo/Cargo.toml:cargo"].artifact.clone();
    let mut binaries = BTreeMap::from([
        ("rustc".into(), products.compiler_image.clone()),
        ("cargo".into(), cargo.clone()),
    ]);
    let mut exports = BTreeMap::from([
        ("rustc".into(), products.compiler_image.clone()),
        ("cargo".into(), cargo),
        ("host-rustlib".into(), products.rustlib.clone()),
        ("target-rustlib".into(), products.rustlib.clone()),
        ("source-utility".into(), context.source_utility.clone()),
    ]);
    if context.version == final_version {
        let rustdoc = context.group(sources, "rustdoc", &[("src/tools/rustdoc/Cargo.toml", &[])], &[(
            "src/tools/rustdoc/Cargo.toml",
            "rustdoc",
        )])?;
        let image = rustdoc.programs["src/tools/rustdoc/Cargo.toml:rustdoc"].artifact.clone();
        binaries.insert("rustdoc".into(), image.clone());
        exports.insert("rustdoc".into(), image);
    }
    let bin = context.tree(&format!("{prefix}.bin"), binaries)?;
    Ok((bin, exports))
}

fn author_provider_receipt(
    context: &mut Context<'_, '_>,
    rustc: ArtifactRef,
    provider: &ArtifactRef,
    prefix: &str,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let probe = format!("{prefix}.version");
    context.exec(ExecRequest {
        id: &probe,
        executable: rustc,
        inputs: BTreeMap::from([("provider".into(), provider.clone())]),
        arguments: vec![lit("-vV"), lit("--sysroot"), input("provider", "")],
        environment: BTreeMap::new(),
        declared: outputs("observed", ArtifactKind::Text),
    });
    // stdout is the actual compiler observation. The receipt helper also reads
    // the original version source, never a frozen successful build summary.
    let receipt = format!("{prefix}.receipt");
    context.exec(ExecRequest {
        id: &receipt,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([
            ("version".into(), product(&probe, "stdout")),
            ("source".into(), context.source.clone()),
        ]),
        arguments: vec![
            lit("--provider-receipt"),
            input("version", ""),
            input("source", format!("{}/src/version", context.top)),
            lit(context.version.as_str()),
            output("receipt"),
        ],
        environment: BTreeMap::new(),
        declared: outputs("receipt", ArtifactKind::Text),
    });
    let receipt = product(&receipt, "receipt");
    let installed_receipt =
        context.tree(&format!("{prefix}.receipt-tree"), BTreeMap::from([("build.json".into(), receipt.clone())]))?;
    let share = context.tree(
        &format!("{prefix}.receipt-share"),
        BTreeMap::from([("mantle-rust-provider/receipts".into(), installed_receipt)]),
    )?;
    Ok((receipt, share))
}

fn publish_provider_exports(
    context: &mut Context<'_, '_>,
    bin: ArtifactRef,
    products: CompilerProducts,
    exports: &mut BTreeMap<String, ArtifactRef>,
    prefix: &str,
) -> Result<(), RunError> {
    let provider = install_provider(
        context,
        &format!("{prefix}.provider-unreceipted"),
        bin.clone(),
        products.rustlib,
        products.compiler_libraries,
    )?;
    let (receipt, share) = author_provider_receipt(context, exports["rustc"].clone(), &provider, prefix)?;
    exports.insert("provider-receipt".into(), receipt);
    let provider_libs = context.select(&format!("{prefix}.provider-libs"), provider, "lib", ArtifactKind::Tree);
    let publication = format!("{prefix}.provider");
    context.steps.push(RecipeStep {
        id: publication.clone(),
        inputs: BTreeMap::from([
            ("bin".into(), bin),
            ("lib".into(), provider_libs),
            ("share".into(), share),
        ]),
        outputs: BTreeMap::from([(STAGE.into(), super::spec(ArtifactKind::Tree))]),
        operation: RecipeOperation::AssembleTree {
            output: STAGE.into(),
            entries: BTreeMap::from([
                ("bin".into(), "bin".into()),
                ("lib".into(), "lib".into()),
                ("share".into(), "share".into()),
            ]),
        },
    });
    exports.insert("provider".into(), product(&publication, STAGE));
    exports.insert(
        "native-controller".into(),
        context
            .llvm
            .get("llvm-native-controller")
            .ok_or_else(|| error("final source world lacks its actual native controller"))?
            .clone(),
    );
    exports.insert("native-source-boundary".into(), context.translator.clone());
    exports.insert(
        "native-target-wrappers".into(),
        context
            .sdk_cache
            .get("target-wrappers")
            .ok_or_else(|| error("final source world lacks its consumed target wrappers"))?
            .clone(),
    );
    exports.insert("native-package".into(), context.source.clone());
    Ok(())
}

pub(crate) fn author_version(params: AuthorVersionRequest<'_>) -> Result<Fragment, RunError> {
    let final_version = validate_author_request(&params)?;
    let sources = resolve::load(params.request, params.version)?;
    let prefix = format!("successor-{}", params.version);
    let (mut context, source_tree) = create_source_context(params, &sources.top);
    let original = apply_source_overlays(&mut context, &sources, source_tree)?;
    let initial_libs = author_bootstrap_std(&mut context, &sources, &original, &prefix)?;
    author_source_helper(&mut context, &prefix)?;
    let products = author_compiler_and_final_std(&mut context, &sources, &original, initial_libs, &prefix)?;
    let (bin, mut exports) = author_tools_and_bin(&mut context, &sources, original, &products, &final_version)?;
    publish_provider_exports(&mut context, bin, products, &mut exports, &prefix)?;
    Ok(Fragment {
        steps: context.steps,
        files: context.files,
        exports,
    })
}

fn install_provider(
    context: &mut Context<'_, '_>,
    id: &str,
    bin: ArtifactRef,
    rustlib: ArtifactRef,
    compiler_libraries: BTreeMap<String, ArtifactRef>,
) -> Result<ArtifactRef, RunError> {
    let compiler = context.tree(&format!("{id}.compiler-crates"), compiler_libraries)?;
    let merged = format!("{id}.combined-rustlib");
    context.exec(ExecRequest {
        id: &merged,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([("standard".into(), rustlib), ("compiler".into(), compiler)]),
        arguments: vec![
            lit("--merge-trees"),
            output("tree"),
            input("standard", ""),
            input("compiler", ""),
        ],
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    let combined = product(&merged, "tree");
    let runtime = format!("{id}.runtime");
    context.exec(ExecRequest {
        id: &runtime,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([("rustlib".into(), combined.clone())]),
        arguments: vec![lit("--runtime-libraries"), input("rustlib", ""), output("tree")],
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    let triple = context.tree(&format!("{id}.triple"), BTreeMap::from([("lib".into(), combined)]))?;
    let rustlibs = context.tree(&format!("{id}.rustlib"), BTreeMap::from([(TRIPLE.into(), triple)]))?;
    let skeleton = context.tree(&format!("{id}.lib-skeleton"), BTreeMap::from([("rustlib".into(), rustlibs)]))?;
    let lib = format!("{id}.lib");
    context.exec(ExecRequest {
        id: &lib,
        executable: context.helper.clone(),
        inputs: BTreeMap::from([
            ("skeleton".into(), skeleton),
            ("runtime".into(), product(&runtime, "tree")),
        ]),
        arguments: vec![
            lit("--merge-trees"),
            output("tree"),
            input("skeleton", ""),
            input("runtime", ""),
        ],
        environment: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    context.tree(id, BTreeMap::from([("bin".into(), bin), ("lib".into(), product(&lib, "tree"))]))
}

#[cfg(test)]
#[path = "source_built_rust_programs_successors_graph_tests.rs"]
mod tests;
