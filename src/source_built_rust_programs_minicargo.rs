//! Source-selected mrustc 0.12 minicargo graph. minicargo is a product and an
//! ancestry input, never a process. Every crate goes through deferred mrustc C
//! translation; every genuine generator is separately compiled and executed.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read;

use super::translation::TranslationInvocation;
use super::translation::TranslationKind;
use super::translation::{self};
use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_program_authoring::ContinuationReservationPolicy;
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
#[path = "source_built_rust_programs_minicargo_resolve.rs"]
mod resolve;
use resolve::Key;
use resolve::Package;
use resolve::Sources;
use resolve::Topology;
const STAGE: &str = "full-source-rust-provider";
const TRIPLE: &str = "x86_64-unknown-linux-musl";
/// Bounded actual stream capture for cold helper commands that publish files.
const COMMAND_LOG_BYTES_MAX: u64 = 64 * 1024 * 1024;
pub(crate) const HELPER_PATH: &str = "mantle-source-authoring/rust-minicargo.c";
pub(crate) const HELPER_SOURCE: &str = include_str!("source_built_rust_programs_minicargo_helper.c");
pub(crate) const STD_PROCESS_DESCRIPTOR_PATH: &str = "mantle-source-authoring/rust-minicargo-std-process.patch";
pub(crate) const STD_PROCESS_MODULE_PATH: &str = "mantle-source-authoring/rust-minicargo-std-process.rs";
pub(crate) use super::patches::Fragment;
fn error(s: impl Into<String>) -> RunError {
    RunError::Build(format!("original minicargo author: {}", s.into()))
}
fn lit(s: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: s.into() }],
    }
}
fn input(n: &str, p: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: n.into(),
            path: p.into(),
        }],
    }
}
fn output(n: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: n.into(),
            path: String::new(),
        }],
    }
}
fn attached(prefix: &str, n: &str, p: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: prefix.into() }, WordPart::Input {
            name: n.into(),
            path: p.into(),
        }],
    }
}
fn product(id: &str, n: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{STAGE}/{id}"),
        output_id: n.into(),
    }
}
fn spec(kind: ArtifactKind) -> RecipeOutput {
    RecipeOutput {
        kind,
        bytes_max: 16 * 1024 * 1024 * 1024,
    }
}
fn outputs(name: &str, kind: ArtifactKind) -> BTreeMap<String, RecipeOutput> {
    BTreeMap::from([
        (name.into(), spec(kind)),
        ("stdout".into(), spec(ArtifactKind::Text)),
        ("stderr".into(), spec(ArtifactKind::Text)),
        ("exit-status".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 4,
        }),
    ])
}
fn require(r: &ArtifactRef) -> Result<(), RunError> {
    if matches!(r, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("executable/source-stage inputs require Produced ancestry"))
    }
}

const MAX_PACKAGE_FIELDS: usize = 64;
const MAX_PACKAGE_FIELD_INPUTS: usize = 256;
const MAX_MERGE_BUNDLES: usize = 4_096;
const MAX_WORLD_MEMBERS: usize = 8_192;
const MAX_SCRIPT_DEPS: usize = 4_096;
const MAX_COMPILE_DEPS: usize = 4_096;
const MAX_PACKAGE_FEATURES: usize = 4_096;
const MAX_GRAPH_PACKAGES: usize = 4_096;
const MAX_BOOTSTRAP_BINARIES: usize = 64;

pub(crate) struct PackageFieldsRequest<'a> {
    pub(crate) id: &'a str,
    pub(crate) source: ArtifactRef,
    pub(crate) manifest: &'a str,
    pub(crate) workspace: Option<&'a str>,
    pub(crate) helper: ArtifactRef,
    pub(crate) runtime_inputs: BTreeMap<String, ArtifactRef>,
    pub(crate) runtime_mounts: BTreeMap<String, String>,
}

const PACKAGE_FIELD_NAMES: [(&str, &str); 9] = [
    ("AUTHORS", "authors"),
    ("DESCRIPTION", "description"),
    ("HOMEPAGE", "homepage"),
    ("LICENSE", "license"),
    ("LICENSE_FILE", "license-file"),
    ("REPOSITORY", "repository"),
    ("README", "readme"),
    ("RUST_VERSION", "rust-version"),
    ("VERSION", "version"),
];

/// Read package metadata in a cold source leaf. URLs, authors and licenses are
/// text products, never preparation-generated source or untyped path operands.
pub(crate) fn package_fields(
    mut request: PackageFieldsRequest<'_>,
) -> Result<(RecipeStep, BTreeMap<String, ArtifactRef>), RunError> {
    require(&request.source)?;
    require(&request.helper)?;
    crate::source_built_recipe::relative(request.manifest, false)?;
    if let Some(path) = request.workspace {
        crate::source_built_recipe::relative(path, false)?;
    }
    request.runtime_inputs.insert("source".into(), request.source);
    request.runtime_inputs.insert("executable".into(), request.helper);
    let mut arguments = Vec::with_capacity(3usize.saturating_add(PACKAGE_FIELD_NAMES.len()));
    arguments.extend([
        lit("package-fields"),
        input("source", request.manifest),
        request.workspace.map_or_else(|| lit("-"), |p| input("source", p)),
    ]);
    let mut declared = BTreeMap::from([
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: COMMAND_LOG_BYTES_MAX,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: COMMAND_LOG_BYTES_MAX,
        }),
    ]);
    let mut exports = BTreeMap::new();
    for (env, name) in PACKAGE_FIELD_NAMES {
        if exports.len() >= MAX_PACKAGE_FIELDS {
            return Err(error("package metadata field limit exceeded"));
        }
        declared.insert(name.into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 65536,
        });
        arguments.push(output(name));
        exports.insert(format!("CARGO_PKG_{env}"), product(request.id, name));
    }
    Ok((
        RecipeStep {
            id: request.id.into(),
            inputs: request.runtime_inputs,
            outputs: declared,
            operation: RecipeOperation::Exec {
                executable_input: "executable".into(),
                arguments,
                environment: BTreeMap::new(),
                invocation_input: None,
                runtime_mounts: request.runtime_mounts,
                merge_stderr: false,
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
                guard: None,
                output_seeds: BTreeMap::new(),
                command_state: None,
            },
        },
        exports,
    ))
}
#[derive(Clone)]
struct Compiled {
    bundle: ArtifactRef,
    artifact: ArtifactRef,
    filename: String,
    name: String,
    searches: BTreeSet<ArtifactRef>,
    proc_macros: BTreeMap<String, ArtifactRef>,
    generated: BTreeMap<String, ArtifactRef>,
}
#[derive(Clone)]
struct Script {
    stdout: ArtifactRef,
    out_dir: ArtifactRef,
    package: ArtifactRef,
    logical_out: String,
    generated: BTreeMap<String, ArtifactRef>,
}
struct Metadata {
    world: ArtifactRef,
    arguments: ArtifactRef,
    environment: ArtifactRef,
    generated: BTreeMap<String, ArtifactRef>,
}
fn merge_generated(target: &mut BTreeMap<String, ArtifactRef>, source: &BTreeMap<String, ArtifactRef>) {
    for (path, r) in source {
        if !target.contains_key(path) {
            target.insert(path.clone(), r.clone());
        }
    }
}
fn logical_output(path: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Workspace {
            mount: path.into(),
            path: String::new(),
        }],
    }
}
fn target_tool_path() -> RecipeWord {
    RecipeWord {
        parts: vec![
            WordPart::Input {
                name: "package".into(),
                path: "target-wrappers".into(),
            },
            WordPart::Literal { text: ":".into() },
            WordPart::Input {
                name: "package".into(),
                path: "phase-tools".into(),
            },
        ],
    }
}
struct MinicargoCompileRequest<'a> {
    id: &'a str,
    package: ArtifactRef,
    path: &'a str,
    name: &'a str,
    filename: String,
    kind: TranslationKind,
    edition: &'a str,
    tag: Option<&'a str>,
    features: &'a BTreeSet<String>,
    dependencies: &'a [(String, Compiled)],
    search: Option<&'a ArtifactRef>,
    env: BTreeMap<String, RecipeWord>,
    metadata: Option<(ArtifactRef, ArtifactRef)>,
    extra: BTreeMap<String, ArtifactRef>,
    generated: BTreeMap<String, ArtifactRef>,
    output_directory: &'a str,
}

struct Context<'a, 'b> {
    request: &'a AuthoringRequest<'b>,
    source: ArtifactRef,
    source_root: Option<(ArtifactRef, ArtifactRef)>,
    world_members: BTreeMap<ArtifactRef, BTreeMap<String, ArtifactRef>>,
    standard_generated: BTreeMap<ArtifactRef, BTreeMap<String, ArtifactRef>>,
    generated_current: BTreeMap<String, ArtifactRef>,
    mrustc_source: ArtifactRef,
    mrustc: ArtifactRef,
    translator: ArtifactRef,
    helper: ArtifactRef,
    native_helper: Option<ArtifactRef>,
    native_members: Option<BTreeMap<String, ArtifactRef>>,
    cfg: Option<ArtifactRef>,
    reservation_policy: &'a ContinuationReservationPolicy,
    reservation_hints: BTreeMap<String, resolve::ReservationHints>,
    llvm: BTreeMap<String, ArtifactRef>,
    steps: Vec<RecipeStep>,
    files: BTreeMap<String, String>,
    exports: BTreeMap<String, ArtifactRef>,
    package_metadata: BTreeMap<String, BTreeMap<String, ArtifactRef>>,
    runtime: BTreeMap<String, ArtifactRef>,
    native_runtime: ArtifactRef,
    mounts: BTreeMap<String, String>,
}
/// Declared environment words and their producer inputs for one package.
type PackageEnvironment = (BTreeMap<String, RecipeWord>, BTreeMap<String, ArtifactRef>);
/// Compiled objects and generated scripts keyed by resolved package.
type CompiledScripts = (BTreeMap<Key, Compiled>, BTreeMap<Key, Script>);

struct ExecRequest<'a> {
    id: &'a str,
    exe: ArtifactRef,
    inputs: BTreeMap<String, ArtifactRef>,
    args: Vec<RecipeWord>,
    env: BTreeMap<String, RecipeWord>,
    declared: BTreeMap<String, RecipeOutput>,
}

struct CompileDependencies {
    used: BTreeSet<ArtifactRef>,
    proc_macros: BTreeMap<String, ArtifactRef>,
    additions: BTreeMap<String, ArtifactRef>,
    paths: BTreeMap<ArtifactRef, String>,
}

struct TranslationCall<'a> {
    request: &'a MinicargoCompileRequest<'a>,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    env: BTreeMap<String, RecipeWord>,
    deps: &'a CompileDependencies,
}

fn rewrite_sdk_flags_for_package(flags: &mut [RecipeWord]) -> Result<(), RunError> {
    for word in flags {
        for part in &mut word.parts {
            if let WordPart::Input { name, path } = part {
                let prefix = match name.as_str() {
                    "phase-tools" => "phase-tools",
                    "native-provider" => "native-provider",
                    "native-sysroot" => "native-sysroot",
                    "rust-runtime" => "runtime",
                    _ => return Err(error(format!("unbound original native SDK input {name}"))),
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
    Ok(())
}

impl Context<'_, '_> {
    fn remaining_steps(&self) -> Result<usize, RunError> {
        crate::source_built_recipe::STEP_COUNT_MAX
            .checked_sub(self.steps.len())
            .ok_or_else(|| error("recipe action capacity exhausted before continuation reservation"))
    }
    // Logical roots identify original directories; snapshots advance in recipe
    // execution order and may differ even when no source path identity changes.
    fn refresh_generated(&self, generated: &mut BTreeMap<String, ArtifactRef>) {
        for (root, snapshot) in generated {
            if let Some(current) = self.generated_current.get(root)
                && *snapshot != *current
            {
                *snapshot = current.clone();
            }
        }
    }
    fn capture_generated(
        &mut self,
        id: &str,
        tmp: ArtifactRef,
        generated: &mut BTreeMap<String, ArtifactRef>,
    ) -> Result<(), RunError> {
        for (index, (root, snapshot)) in generated.iter_mut().enumerate() {
            let path = root.strip_prefix("/tmp/").ok_or_else(|| error("captured generated root is outside /tmp"))?;
            crate::source_built_recipe::relative(path, false)?;
            let actual = self.select(&format!("{id}.generated-{index}"), tmp.clone(), path, ArtifactKind::Tree);
            *snapshot = actual.clone();
            self.generated_current.insert(root.clone(), actual);
        }
        Ok(())
    }
    fn macro_source_sites(&self, path: &str) -> Result<u32, RunError> {
        let Some(path) = path.strip_prefix("rustc-1.90.0-src/") else {
            return Ok(0);
        };
        let mut dir = resolve::directory(path);
        loop {
            let key = if dir.is_empty() {
                "Cargo.toml".to_string()
            } else {
                format!("{dir}/Cargo.toml")
            };
            if let Some(hint) = self.reservation_hints.get(&key) {
                return u32::try_from(hint.macro_sites)
                    .map_err(|_| error("macro source-site reservation hint exceeds u32"));
            }
            if dir.is_empty() {
                return Ok(0);
            }
            dir = resolve::directory(dir);
        }
    }
    fn environment(&mut self, p: &Package, sources: &Sources) -> Result<PackageEnvironment, RunError> {
        if !self.package_metadata.contains_key(&p.key.manifest) {
            let id = format!("minicargo.package-metadata.{}", self.package_metadata.len());
            let manifest = format!("rustc-1.90.0-src/{}", p.key.manifest);
            let workspace = sources.workspace(&p.key.manifest).map(|(dir, _)| {
                if dir.is_empty() {
                    "rustc-1.90.0-src/Cargo.toml".into()
                } else {
                    format!("rustc-1.90.0-src/{dir}/Cargo.toml")
                }
            });
            let (step, fields) = package_fields(PackageFieldsRequest {
                id: &id,
                source: self.source.clone(),
                manifest: &manifest,
                workspace: workspace.as_deref(),
                helper: self.helper.clone(),
                runtime_inputs: self.runtime.clone(),
                runtime_mounts: self.mounts.clone(),
            })?;
            self.steps.push(step);
            self.package_metadata.insert(p.key.manifest.clone(), fields);
        }
        let mut env = environment(p, &format!("rustc-1.90.0-src/{}", p.directory))?;
        let mut inputs = BTreeMap::new();
        for (name, r) in &self.package_metadata[&p.key.manifest] {
            if inputs.len() >= MAX_PACKAGE_FIELD_INPUTS {
                return Err(error("package field input limit exceeded"));
            }
            let alias = format!("package-field-{}", name.to_lowercase().replace('_', "-"));
            inputs.insert(alias.clone(), r.clone());
            env.insert(name.clone(), RecipeWord {
                parts: vec![WordPart::TextInput { name: alias }],
            });
        }
        Ok((env, inputs))
    }
    fn exec(&mut self, mut request: ExecRequest<'_>) {
        request.inputs.extend(self.runtime.clone());
        request.inputs.insert("executable".into(), request.exe);
        self.steps.push(RecipeStep {
            id: request.id.into(),
            inputs: request.inputs,
            outputs: request.declared,
            operation: RecipeOperation::Exec {
                executable_input: "executable".into(),
                arguments: request.args,
                environment: request.env,
                invocation_input: None,
                runtime_mounts: self.mounts.clone(),
                merge_stderr: false,
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                exit_policy: RecipeExitPolicy::Exact { code: 0 },
                guard: None,
                output_seeds: BTreeMap::new(),
                command_state: None,
            },
        });
    }
    fn select(&mut self, id: &str, tree: ArtifactRef, path: &str, kind: ArtifactKind) -> ArtifactRef {
        self.exec(ExecRequest {
            id,
            exe: self.helper.clone(),
            inputs: BTreeMap::from([("source".into(), tree)]),
            args: vec![lit("select"), input("source", path), output("selected")],
            env: BTreeMap::new(),
            declared: outputs("selected", kind),
        });
        product(id, "selected")
    }
    fn merge(&mut self, id: &str, bundles: impl IntoIterator<Item = ArtifactRef>) -> Result<ArtifactRef, RunError> {
        let mut inputs = BTreeMap::new();
        let mut args = vec![lit("merge"), output("tree")];
        for (i, r) in bundles.into_iter().enumerate() {
            if inputs.len() >= MAX_MERGE_BUNDLES {
                return Err(error("minicargo merge bundle limit exceeded"));
            }
            let n = format!("member-{i}");
            inputs.insert(n.clone(), r);
            args.push(input(&n, ""));
        }
        self.exec(ExecRequest {
            id,
            exe: self.helper.clone(),
            inputs,
            args,
            env: BTreeMap::new(),
            declared: outputs("tree", ArtifactKind::Tree),
        });
        Ok(product(id, "tree"))
    }
    // Source/SDK package paths keep the original input namespace. Captured script
    // outputs are carried separately as logical workspace roots; stdout, metadata
    // and generated source contents never undergo producer-path replacement.
    fn source_members(&mut self) -> BTreeMap<String, ArtifactRef> {
        let root = match &self.source_root {
            Some((source, root)) if source == &self.source => root.clone(),
            Some(_) | None => {
                let id = format!("minicargo.package-world.source-{}", self.steps.len());
                let root = self.select(&id, self.source.clone(), "rustc-1.90.0-src", ArtifactKind::Tree);
                self.source_root = Some((self.source.clone(), root.clone()));
                root
            }
        };
        BTreeMap::from([("rustc-1.90.0-src".into(), root)])
    }
    fn emit_world(&mut self, id: &str, members: BTreeMap<String, ArtifactRef>) -> Result<ArtifactRef, RunError> {
        let mut inputs = BTreeMap::new();
        let mut entries = BTreeMap::new();
        for (index, (path, r)) in members.iter().enumerate() {
            if inputs.len() >= MAX_WORLD_MEMBERS || entries.len() >= MAX_WORLD_MEMBERS {
                return Err(error("compiler world member limit exceeded"));
            }
            let name = format!("member-{index}");
            inputs.insert(name.clone(), r.clone());
            entries.insert(path.clone(), name);
        }
        self.steps.push(RecipeStep {
            id: id.into(),
            inputs,
            outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries,
            },
        });
        let world = product(id, "tree");
        self.world_members.insert(world.clone(), members);
        Ok(world)
    }
    fn extend_world(
        &mut self,
        id: &str,
        base: ArtifactRef,
        additions: BTreeMap<String, ArtifactRef>,
    ) -> Result<ArtifactRef, RunError> {
        if additions.is_empty() {
            return Ok(base);
        }
        let members = if base == self.source {
            Some(self.source_members())
        } else {
            self.world_members.get(&base).cloned()
        };
        if let Some(mut members) = members {
            for (path, r) in additions {
                if let Some(previous) = members.insert(path.clone(), r.clone())
                    && previous != r
                {
                    return Err(error(format!("compiler world member authority collision at {path}")));
                }
            }
            self.emit_world(id, members)
        } else {
            let extra = self.emit_world(&format!("{id}.members"), additions)?;
            self.merge(id, [base, extra])
        }
    }
    fn collect_native_tool_members(&self) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        let mut members = BTreeMap::from([
            ("phase-tools/rustc".into(), self.mrustc.clone()),
            ("runtime".into(), self.native_runtime.clone()),
        ]);
        for (path, role) in [
            ("phase-tools/cc", "native.gcc"),
            ("phase-tools/c++", "native.gxx"),
            ("phase-tools/ar", "native.ar"),
            ("phase-tools/ranlib", "native.ranlib"),
            ("phase-tools/cc1", "native.cc1"),
            ("phase-tools/cc1plus", "native.cc1plus"),
            ("phase-tools/as", "native.as"),
            ("phase-tools/ld", "native.ld"),
            ("phase-tools/collect2", "native.collect2-query"),
            ("native-provider", "native.provider"),
            ("native-sysroot", "native.sysroot"),
            ("linux-headers", "linux.headers"),
        ] {
            let r = self
                .request
                .predecessor_exports
                .get(&format!("full-source-native-provider:{role}"))
                .ok_or_else(|| error(format!("missing native package-world tool {role}")))?
                .clone();
            require(&r)?;
            members.insert(path.into(), r);
        }
        if let Some(root) = self.llvm.get("llvm-root") {
            members.insert("llvm".into(), root.clone());
        }
        super::successors::native::extend_world(self.request, &mut members)?;
        Ok(members)
    }
    fn append_native_sdk_responses(&mut self, members: &mut BTreeMap<String, ArtifactRef>) -> Result<(), RunError> {
        let base = self.emit_world("minicargo.native-sdk.world", members.clone())?;
        for (is_cxx, name) in [(false, "cc"), (true, "cxx")] {
            let mut flags = translation::sdk_arguments(is_cxx, true);
            rewrite_sdk_flags_for_package(&mut flags)?;
            let id = format!("minicargo.native-sdk.{name}");
            let mut arguments = Vec::with_capacity(2usize.saturating_add(flags.len()));
            arguments.extend([lit("--native-sdk"), output("response")]);
            arguments.extend(flags);
            self.exec(ExecRequest {
                id: &id,
                exe: self.helper.clone(),
                inputs: BTreeMap::from([("package".into(), base.clone())]),
                args: arguments,
                env: BTreeMap::new(),
                declared: outputs("response", ArtifactKind::Text),
            });
            members.insert(format!("native-sdk-{name}"), product(&id, "response"));
        }
        Ok(())
    }
    fn append_native_target_wrappers(&mut self, members: &mut BTreeMap<String, ArtifactRef>) -> Result<(), RunError> {
        let package = self.emit_world("minicargo.target-wrappers.world", members.clone())?;
        let mut recipe = SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: STAGE.into(),
            preparation: RecipePreparation {
                tool: "original first-stage target wrappers".into(),
                provenance: "authenticated original source-provider wrapper generators".into(),
            },
            steps: Vec::new(),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: Vec::new(),
        };
        let empty = self.merge("minicargo.target-wrappers.empty", std::iter::empty::<ArtifactRef>())?;
        let initial = "minicargo.target-wrappers.initial";
        self.steps.push(RecipeStep {
            id: initial.into(),
            inputs: BTreeMap::from([("empty".into(), empty)]),
            outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: BTreeMap::from([("tmp".into(), "empty".into())]),
            },
        });
        let controller = self
            .llvm
            .get("llvm-native-controller")
            .ok_or_else(|| error("missing original wrapper source controller"))?
            .clone();
        let workspace =
            super::successors::append_target_wrappers(&mut recipe, super::successors::TargetWrappersRequest {
                request: self.request,
                id: "minicargo.target-wrappers",
                package,
                controller,
                runtime_tree: self.native_runtime.clone(),
                first: true,
                cc_path: "phase-tools/cc",
                cxx_path: "phase-tools/c++",
                initial_workspace: product(initial, "tree"),
            })?;
        self.steps.extend(recipe.steps);
        self.exports.extend(recipe.exports);
        let wrappers =
            self.select("minicargo.target-wrappers.select", workspace, "tmp/target-wrappers", ArtifactKind::Tree);
        members.insert("target-wrappers".into(), wrappers);
        Ok(())
    }
    // SDK responses and original wrapper scripts have no Rust-std dependency.
    // Cache only the invariant native namespace, never source/package state.
    fn native_members(&mut self) -> Result<&BTreeMap<String, ArtifactRef>, RunError> {
        if self.native_members.is_none() {
            let mut members = self.collect_native_tool_members()?;
            self.append_native_sdk_responses(&mut members)?;
            self.append_native_target_wrappers(&mut members)?;
            self.native_members = Some(members);
        }
        self.native_members.as_ref().ok_or_else(|| error("native world not initialized"))
    }
    fn script_world(
        &mut self,
        id: &str,
        stdlib: Option<&ArtifactRef>,
        metadata: Option<ArtifactRef>,
    ) -> Result<ArtifactRef, RunError> {
        let mut members = self.source_members();
        members.extend(self.native_members()?.iter().map(|(path, r)| (path.clone(), r.clone())));
        if let Some(stdlib) = stdlib {
            members.insert("stdlib".into(), stdlib.clone());
        }
        if let Some(metadata) = metadata {
            members.insert("metadata/script-environment".into(), metadata);
        }
        self.emit_world(id, members)
    }
    fn script_metadata(&mut self, id: &str, deps: &[(String, Script)]) -> Result<ArtifactRef, RunError> {
        let cfg = self.cfg.clone().ok_or_else(|| error("native script metadata lacks actual mrustc cfg query"))?;
        let mut inputs = BTreeMap::from([("cfg".into(), cfg)]);
        let mut args = Vec::with_capacity(4usize.saturating_add(deps.len().saturating_mul(3)));
        args.extend([
            lit("metadata"),
            output("arguments"),
            output("environment"),
            input("cfg", ""),
        ]);
        for (index, (links, script)) in deps.iter().enumerate() {
            if inputs.len() >= MAX_SCRIPT_DEPS {
                return Err(error("script metadata dependency limit exceeded"));
            }
            let stdout = format!("dep-stdout-{index}");
            inputs.insert(stdout.clone(), script.stdout.clone());
            args.extend([
                lit(links),
                input(&stdout, ""),
                lit(format!("DEP_{}", links.replace('-', "_"))),
            ]);
        }
        let mut declared = outputs("arguments", ArtifactKind::Object);
        declared.insert("environment".into(), spec(ArtifactKind::Object));
        self.exec(ExecRequest {
            id,
            exe: self.helper.clone(),
            inputs,
            args,
            env: BTreeMap::new(),
            declared,
        });
        Ok(product(id, "environment"))
    }
    fn metadata(
        &mut self,
        id: &str,
        base: ArtifactRef,
        own: Option<&Script>,
        deps: &[(&str, &Script)],
    ) -> Result<Metadata, RunError> {
        let mut additions = BTreeMap::new();
        let mut generated = BTreeMap::new();
        for script in own.into_iter().chain(deps.iter().map(|(_, script)| *script)) {
            merge_generated(&mut generated, &script.generated);
            if let Some(members) = self.world_members.get(&script.package) {
                for (path, r) in members {
                    if path == "metadata/script-environment" {
                        continue;
                    }
                    if let Some(previous) = additions.insert(path.clone(), r.clone())
                        && previous != *r
                    {
                        return Err(error(format!("metadata source-path authority collision {path}")));
                    }
                }
            }
        }
        let base = own.map(|script| script.package.clone()).unwrap_or(base);
        let world = self.extend_world(&format!("{id}.world"), base, additions)?;
        let mut inputs = BTreeMap::new();
        let mut args = Vec::with_capacity(7usize.saturating_add(deps.len().saturating_mul(3)));
        args.extend([lit("metadata"), output("arguments"), output("environment"), lit("-")]);
        if let Some(script) = own {
            inputs.insert("own-stdout".into(), script.stdout.clone());
            args.extend([lit("-"), input("own-stdout", ""), lit("-")]);
        }
        for (index, (links, script)) in deps.iter().enumerate() {
            if inputs.len() >= MAX_SCRIPT_DEPS {
                return Err(error("compile metadata dependency limit exceeded"));
            }
            let stdout = format!("dep-stdout-{index}");
            inputs.insert(stdout.clone(), script.stdout.clone());
            args.extend([
                lit(*links),
                input(&stdout, ""),
                lit(format!("DEP_{}", links.replace('-', "_"))),
            ]);
        }
        let mut declared = outputs("arguments", ArtifactKind::Object);
        declared.insert("environment".into(), spec(ArtifactKind::Object));
        self.exec(ExecRequest {
            id,
            exe: self.helper.clone(),
            inputs,
            args,
            env: BTreeMap::new(),
            declared,
        });
        Ok(Metadata {
            world,
            arguments: product(id, "arguments"),
            environment: product(id, "environment"),
            generated,
        })
    }
    fn collect_compile_dependencies(
        &mut self,
        package: &ArtifactRef,
        dependencies: &[(String, Compiled)],
        search: Option<&ArtifactRef>,
    ) -> Result<CompileDependencies, RunError> {
        let mut used = BTreeSet::new();
        let mut proc_macros = BTreeMap::new();
        for (_, c) in dependencies {
            if used.len() >= MAX_COMPILE_DEPS || proc_macros.len() >= MAX_COMPILE_DEPS {
                return Err(error("compile dependency limit exceeded"));
            }
            used.insert(c.bundle.clone());
            used.extend(c.searches.iter().cloned());
            for (name, exe) in &c.proc_macros {
                if proc_macros.len() >= MAX_COMPILE_DEPS {
                    return Err(error("proc macro dependency limit exceeded"));
                }
                if let Some(previous) = proc_macros.insert(name.clone(), exe.clone())
                    && previous != *exe
                {
                    return Err(error(format!("proc macro basename authority collision: {name}")));
                }
            }
        }
        let mut additions = self.native_members()?.clone();
        let mut paths = self
            .world_members
            .get(package)
            .into_iter()
            .flat_map(|members| members.iter().map(|(path, r)| (r.clone(), path.clone())))
            .collect::<BTreeMap<_, _>>();
        for bundle in used.iter().chain(search) {
            if !paths.contains_key(bundle) {
                if paths.len() >= MAX_COMPILE_DEPS || additions.len() >= MAX_WORLD_MEMBERS {
                    return Err(error("compile dependency bundle path limit exceeded"));
                }
                let path = format!("compiler-dependencies/bundle-{}", paths.len());
                paths.insert(bundle.clone(), path.clone());
                additions.insert(path, bundle.clone());
            }
        }
        Ok(CompileDependencies {
            used,
            proc_macros,
            additions,
            paths,
        })
    }
    fn build_compile_arguments(
        request: &MinicargoCompileRequest<'_>,
        deps: &CompileDependencies,
    ) -> Result<Vec<RecipeWord>, RunError> {
        let crate_type = match request.kind {
            TranslationKind::Rlib => "rlib",
            TranslationKind::Bin | TranslationKind::BuildScript => "bin",
            TranslationKind::ProcMacro => "proc-macro",
        };
        let mut arguments = Vec::with_capacity(
            16usize
                .saturating_add(request.features.len().saturating_mul(2))
                .saturating_add(request.dependencies.len().saturating_mul(2))
                .saturating_add(deps.used.len().saturating_mul(2)),
        );
        arguments.extend([
            input("package", super::resolve::normalize("", request.path)?),
            lit("--crate-name"),
            lit(request.name),
            lit("--crate-type"),
            lit(crate_type),
            lit("--edition"),
            lit(request.edition),
            lit("--cfg"),
            lit("debug_assertions"),
            lit("-O"),
        ]);
        if request.kind != TranslationKind::BuildScript {
            arguments.extend([lit("--target"), lit(TRIPLE)]);
            if let Some(tag) = request.tag {
                arguments.extend([lit("--crate-tag"), lit(tag)]);
            }
        }
        for feature in request.features {
            arguments.extend([lit("--cfg"), RecipeWord {
                parts: vec![WordPart::LiteralData {
                    text: format!("feature=\"{feature}\""),
                }],
            }]);
        }
        for (alias, c) in request.dependencies {
            let path = format!(
                "{}/{}",
                deps.paths.get(&c.bundle).ok_or_else(|| error("missing unique dependency bundle path"))?,
                c.filename
            );
            arguments.extend([lit("--extern"), attached(&format!("{alias}="), "package", &path)]);
        }
        for bundle in &deps.used {
            let path = deps.paths.get(bundle).ok_or_else(|| error("missing transitive dependency bundle path"))?;
            arguments.extend([lit("-L"), input("package", path)]);
        }
        if let Some(search) = request.search {
            let path = deps.paths.get(search).ok_or_else(|| error("missing standard library bundle path"))?;
            arguments.extend([lit("-L"), input("package", path)]);
        }
        Ok(arguments)
    }
    fn invoke_translation(&mut self, call: TranslationCall<'_>) -> Result<Fragment, RunError> {
        let TranslationCall {
            request,
            inputs,
            arguments,
            env,
            deps,
        } = call;
        let (metadata_arguments, metadata_environment) = request.metadata.as_ref().map_or((None, None), |_| {
            (
                Some(input("package", "metadata/compiler-arguments")),
                Some(input("package", "metadata/compiler-environment")),
            )
        });
        let proc_macro_slots = if deps.proc_macros.is_empty() {
            0
        } else {
            let slots_max = translation::macro_reservation_slots_max(self.remaining_steps()?)?;
            self.reservation_policy.macro_slots(
                &format!("{}.macro", request.id),
                self.macro_source_sites(request.path)?,
                slots_max,
            )?
        };
        let native_commands_max = crate::source_built_recipe::controller::reserve_native_commands(
            self.reservation_policy,
            &format!("{}.native", request.id),
            1,
            self.remaining_steps()?,
        )?;
        let native_controller = self
            .llvm
            .get("llvm-native-controller")
            .ok_or_else(|| error("missing deferred native source controller"))?
            .clone();
        let logical_output = format!("{}/{}", request.output_directory, request.filename);
        crate::source_built_recipe::relative(&logical_output, false)?;
        translation::author(self.request, TranslationInvocation {
            id: request.id.into(),
            mrustc: self.mrustc.clone(),
            helper: self.translator.clone(),
            native_runtime: self.native_runtime.clone(),
            native_controller,
            native_wrapper_path: "/inputs/package/target-wrappers/cc".into(),
            logical_output,
            native_commands_max,
            macro_helper: self.native_helper.clone(),
            proc_macro_executables: deps.proc_macros.clone(),
            proc_macro_slots,
            generated: request.generated.clone(),
            inputs,
            arguments,
            environment: env,
            runtime_mounts: self.mounts.clone(),
            cwd_input: Some("package".into()),
            filename: request.filename.clone(),
            kind: request.kind,
            metadata_arguments,
            metadata_environment,
        })
    }
    fn finish_compile(
        &mut self,
        request: MinicargoCompileRequest<'_>,
        mut deps: CompileDependencies,
        f: Fragment,
    ) -> Result<Compiled, RunError> {
        let bundle = f
            .exports
            .get(&format!("{}.bundle", request.id))
            .ok_or_else(|| error("translation omitted exact bundle"))?
            .clone();
        let artifact = f
            .exports
            .get(&format!("{}.artifact", request.id))
            .ok_or_else(|| error("translation omitted artifact"))?
            .clone();
        let generated_tmp = if request.generated.is_empty() {
            None
        } else {
            Some(
                f.exports
                    .get(&format!("{}.generated-tmp", request.id))
                    .ok_or_else(|| error("translation omitted actual generated workspace"))?
                    .clone(),
            )
        };
        let mut generated = request.generated;
        self.steps.extend(f.steps);
        self.files.extend(f.files);
        self.exports.extend(f.exports);
        if let Some(tmp) = generated_tmp {
            self.capture_generated(request.id, tmp, &mut generated)?;
        }
        if request.kind == TranslationKind::ProcMacro {
            deps.proc_macros.insert(request.filename.clone(), artifact.clone());
        }
        Ok(Compiled {
            bundle,
            artifact,
            filename: request.filename,
            name: request.name.into(),
            searches: deps.used,
            proc_macros: deps.proc_macros,
            generated,
        })
    }
    fn compile(&mut self, mut request: MinicargoCompileRequest<'_>) -> Result<Compiled, RunError> {
        let mut inputs = self.runtime.clone();
        inputs.extend(std::mem::take(&mut request.extra));
        let mut env = std::mem::take(&mut request.env);
        env.insert("CARGO_CRATE_NAME".into(), lit(request.name));
        env.insert("PATH".into(), target_tool_path());
        super::successors::native::extend_environment(self.request, &mut env)?;
        for (_, dependency) in request.dependencies {
            merge_generated(&mut request.generated, &dependency.generated);
        }
        if let Some(standard) = request.search.and_then(|search| self.standard_generated.get(search)) {
            merge_generated(&mut request.generated, standard);
        }
        self.refresh_generated(&mut request.generated);
        let mut deps = self.collect_compile_dependencies(&request.package, request.dependencies, request.search)?;
        let arguments = Self::build_compile_arguments(&request, &deps)?;
        if let Some((a, e)) = &request.metadata {
            deps.additions.insert("metadata/compiler-arguments".into(), a.clone());
            deps.additions.insert("metadata/compiler-environment".into(), e.clone());
        }
        let world = self.extend_world(
            &format!("{}.world", request.id),
            request.package.clone(),
            std::mem::take(&mut deps.additions),
        )?;
        inputs.insert("package".into(), world);
        let f = self.invoke_translation(TranslationCall {
            request: &request,
            inputs,
            arguments,
            env,
            deps: &deps,
        })?;
        self.finish_compile(request, deps, f)
    }
}
fn environment(package: &Package, manifest_path: &str) -> Result<BTreeMap<String, RecipeWord>, RunError> {
    let numbers = package.version.split(['.', '-', '+']).collect::<Vec<_>>();
    let mut e = BTreeMap::from([
        ("CARGO_PKG_NAME".into(), lit(package.name.as_str())),
        ("CARGO_PKG_VERSION".into(), lit(package.version.as_str())),
        ("HOST".into(), lit(TRIPLE)),
        ("TARGET".into(), lit(TRIPLE)),
        ("NUM_JOBS".into(), lit("1")),
        ("OPT_LEVEL".into(), lit("2")),
        ("DEBUG".into(), lit("0")),
        ("PROFILE".into(), lit("release")),
        ("RUSTC_BOOTSTRAP".into(), lit("1")),
        ("CFG_COMPILER_HOST_TRIPLE".into(), lit(TRIPLE)),
        ("CFG_RELEASE".into(), lit("1.90.0")),
        ("CFG_RELEASE_CHANNEL".into(), lit("stable")),
        ("CFG_VERSION".into(), lit("1.90.0-stable-mrustc")),
        ("CFG_PREFIX".into(), lit("mrustc")),
        ("CFG_LIBDIR_RELATIVE".into(), lit("lib")),
        ("REAL_LIBRARY_PATH_VAR".into(), lit("LD_LIBRARY_PATH")),
        ("RUSTC_INSTALL_BINDIR".into(), lit("bin")),
        ("CARGO_PKG_VERSION_MAJOR".into(), lit(numbers.first().copied().unwrap_or("0"))),
        ("CARGO_PKG_VERSION_MINOR".into(), lit(numbers.get(1).copied().unwrap_or("0"))),
        ("CARGO_PKG_VERSION_PATCH".into(), lit(numbers.get(2).copied().unwrap_or("0"))),
        ("CARGO_MANIFEST_DIR".into(), input("package", manifest_path)),
    ]);
    for feature in &package.features {
        if e.len() >= MAX_PACKAGE_FEATURES {
            return Err(error("package feature environment limit exceeded"));
        }
        e.insert(format!("CARGO_FEATURE_{}", feature.replace('-', "_").to_uppercase()), lit("1"));
    }
    Ok(e)
}
fn library(p: &Package, s: &Sources) -> Option<(String, String, TranslationKind)> {
    let lib = p.manifest.get("lib");
    let path = lib.and_then(|l| l.get("path")).and_then(toml::Value::as_str).unwrap_or("src/lib.rs");
    if lib.is_none() && !s.members.contains(&format!("{}/{path}", p.directory)) {
        return None;
    }
    let name = lib.and_then(|v| v.get("name")).and_then(toml::Value::as_str).unwrap_or(&p.name).replace('-', "_");
    let kind = if lib.and_then(|v| v.get("proc-macro")).and_then(toml::Value::as_bool) == Some(true) {
        TranslationKind::ProcMacro
    } else {
        TranslationKind::Rlib
    };
    Some((name, path.into(), kind))
}
fn transitive(
    key: &Key,
    topology: &Topology,
    compiled: &BTreeMap<Key, Compiled>,
    build: bool,
) -> Vec<(String, Compiled)> {
    let edges = if build {
        &topology.packages[key].build_dependencies
    } else {
        &topology.packages[key].dependencies
    };
    edges
        .iter()
        .filter_map(|edge| {
            compiled.get(&edge.key).cloned().map(|c| {
                let alias = if build || edge.name == topology.packages[&edge.key].name.replace('-', "_") {
                    c.name.clone()
                } else {
                    edge.name.clone()
                };
                (alias, c)
            })
        })
        .collect()
}
struct GraphRequest<'a> {
    sources: &'a Sources,
    topology: &'a Topology,
    prefix: &'a str,
    output_directory: &'a str,
    stdlib: Option<&'a ArtifactRef>,
    is_seed: bool,
}

struct BuildScriptCall<'a> {
    id: &'a str,
    key: &'a Key,
    package: &'a Package,
    script_path: &'a str,
    package_tree: ArtifactRef,
    package_env: &'a BTreeMap<String, RecipeWord>,
    package_inputs: &'a BTreeMap<String, ArtifactRef>,
    linked: &'a [(String, Script)],
    compiled: &'a BTreeMap<Key, Compiled>,
    topology: &'a Topology,
    stdlib: Option<&'a ArtifactRef>,
    output_directory: &'a str,
}

fn build_script_environment(
    c: &Context<'_, '_>,
    p: &Package,
    mut env: BTreeMap<String, RecipeWord>,
    stdlib: Option<&ArtifactRef>,
) -> Result<BTreeMap<String, RecipeWord>, RunError> {
    env.insert("MRUSTC_CAIRN_SCRIPT_ENV".into(), input("package", "metadata/script-environment"));
    env.insert("MRUSTC_CAIRN_MANIFEST_DIR".into(), input("package", format!("rustc-1.90.0-src/{}", p.directory)));
    for (key, path) in [
        ("CC", "target-wrappers/cc"),
        ("CXX", "target-wrappers/c++"),
        ("AR", "phase-tools/ar"),
        ("RANLIB", "phase-tools/ranlib"),
        ("RUSTC", "phase-tools/rustc"),
        ("MANTLE_GCC_LINK_LIBC", "runtime/libc.so"),
        ("MANTLE_GCC_LINK_LIBM", "runtime/libc.so"),
        ("MANTLE_GCC_LINK_LIBGCC", "runtime/libgcc.a"),
        ("MANTLE_GCC_LINK_LIBGCC_EH", "runtime/libgcc_eh.a"),
        ("MANTLE_GCC_LINK_LIBGCC_S", "runtime/libgcc_s.so.1"),
        ("MANTLE_GCC_LINK_CRT", "runtime"),
    ] {
        env.insert(key.into(), input("package", path));
    }
    if stdlib.is_some() {
        env.insert("MRUSTC_LIBDIR".into(), input("package", "stdlib"));
    }
    if c.llvm.contains_key("llvm-config") {
        env.insert("LLVM_CONFIG".into(), input("package", "llvm/bin/llvm-config"));
    }
    env.insert("COMPILER_PATH".into(), input("package", "phase-tools"));
    env.insert("MANTLE_GCC_ASSEMBLER".into(), input("package", "phase-tools/as"));
    env.insert("MANTLE_GCC_LINKER".into(), input("package", "phase-tools/ld"));
    env.insert("PATH".into(), target_tool_path());
    super::successors::native::extend_environment(c.request, &mut env)?;
    Ok(env)
}

fn run_seed_override_script(
    c: &mut Context<'_, '_>,
    id: &str,
    p: &Package,
    package: ArtifactRef,
) -> Result<Script, RunError> {
    let override_path = format!("mrustc-0.12.0/script-overrides/stable-1.90.0-linux/build_{}.txt", p.name);
    let stdout =
        c.select(&format!("{id}.original-override"), c.mrustc_source.clone(), &override_path, ArtifactKind::Text);
    let empty = c.merge(&format!("{id}.empty-out-dir"), Vec::<ArtifactRef>::new())?;
    let logical_out = super::successors::native::out_directory(&format!("{id}.original-override"));
    Ok(Script {
        stdout,
        out_dir: empty.clone(),
        package,
        logical_out: logical_out.clone(),
        generated: BTreeMap::from([(logical_out, empty)]),
    })
}

fn compile_build_script_binary(c: &mut Context<'_, '_>, call: &BuildScriptCall<'_>) -> Result<Compiled, RunError> {
    let source_path = format!("rustc-1.90.0-src/{}", call.script_path);
    let deps = transitive(call.key, call.topology, call.compiled, true);
    c.compile(MinicargoCompileRequest {
        id: &format!("{}.build-script", call.id),
        package: call.package_tree.clone(),
        path: &source_path,
        name: "build",
        filename: format!("build_{}_run", call.package.name),
        kind: TranslationKind::BuildScript,
        edition: &call.package.edition,
        tag: None,
        features: &call.package.features,
        dependencies: &deps,
        search: call.stdlib,
        env: call.package_env.clone(),
        metadata: None,
        extra: call.package_inputs.clone(),
        generated: BTreeMap::new(),
        output_directory: call.output_directory,
    })
}

fn run_package_build_script(c: &mut Context<'_, '_>, call: BuildScriptCall<'_>) -> Result<Script, RunError> {
    let exe = compile_build_script_binary(c, &call)?;
    let mut generated = exe.generated;
    for edge in &call.package.dependencies {
        if let Some(dependency) = call.compiled.get(&edge.key) {
            merge_generated(&mut generated, &dependency.generated);
        }
    }
    for (_, script) in call.linked {
        merge_generated(&mut generated, &script.generated);
    }
    c.refresh_generated(&mut generated);
    let dep_env = c.script_metadata(&format!("{}.script-metadata", call.id), call.linked)?;
    let script_tree = c.script_world(&format!("{}.script-world", call.id), call.stdlib, Some(dep_env))?;
    let mut inputs = call.package_inputs.clone();
    inputs.extend(c.runtime.clone());
    for name in ["llvm-config", "llvm-native-controller"] {
        inputs.insert(
            name.into(),
            c.llvm.get(name).ok_or_else(|| error(format!("missing exact LLVM export {name}")))?.clone(),
        );
    }
    let env = build_script_environment(c, call.package, call.package_env.clone(), call.stdlib)?;
    let source_files =
        u32::try_from(c.reservation_hints.get(&call.package.key.manifest).map(|h| h.native_files).unwrap_or(0))
            .map_err(|_| error("native source-file reservation hint exceeds u32"))?;
    let slots_max = super::successors::native::reservation_slots_max(c.remaining_steps()?)?;
    let slots = c.reservation_policy.native_slots(&format!("{}.run-script", call.id), source_files, slots_max)?;
    let run = super::successors::native::schedule(super::successors::native::NativeScheduleRequest {
        request: c.request,
        id: &format!("{}.run-script", call.id),
        executable: exe.artifact,
        package: script_tree.clone(),
        compiler: c.mrustc.clone(),
        helper: c.native_helper.clone().ok_or_else(|| error("native helper not compiled after seed std"))?,
        environment: env,
        inputs,
        slots,
        generated: &generated,
    })?;
    c.steps.extend(run.steps);
    c.capture_generated(&format!("{}.run-script", call.id), run.generated_tmp, &mut generated)?;
    if generated.insert(run.logical_out.clone(), run.out_dir.clone()).is_some() {
        return Err(error(format!("native script overwrites captured output authority at {}", run.logical_out)));
    }
    c.generated_current.insert(run.logical_out.clone(), run.out_dir.clone());
    Ok(Script {
        stdout: run.stdout,
        out_dir: run.out_dir,
        package: script_tree,
        logical_out: run.logical_out,
        generated,
    })
}

struct GraphLibraryCall<'a> {
    id: &'a str,
    key: &'a Key,
    package: &'a Package,
    package_tree: ArtifactRef,
    package_env: BTreeMap<String, RecipeWord>,
    package_inputs: BTreeMap<String, ArtifactRef>,
    own: Option<&'a Script>,
    linked: &'a [(String, Script)],
    compiled: &'a BTreeMap<Key, Compiled>,
    topology: &'a Topology,
    sources: &'a Sources,
    stdlib: Option<&'a ArtifactRef>,
    output_directory: &'a str,
}

fn compile_graph_library(c: &mut Context<'_, '_>, call: GraphLibraryCall<'_>) -> Result<Option<Compiled>, RunError> {
    let Some((name, path, kind)) = library(call.package, call.sources) else {
        return Ok(None);
    };
    let deps = transitive(call.key, call.topology, call.compiled, false);
    let linked_refs = call.linked.iter().map(|(a, b)| (a.as_str(), b)).collect::<Vec<_>>();
    let metadata = c.metadata(&format!("{}.compile-metadata", call.id), call.package_tree, call.own, &linked_refs)?;
    let mut env = call.package_env;
    if let Some(script) = call.own {
        env.insert("OUT_DIR".into(), logical_output(&script.logical_out));
    }
    let suffix = if call.package.version == "0.0.0" {
        String::new()
    } else {
        resolve::suffix(call.package)
    };
    let filename = if kind == TranslationKind::ProcMacro {
        format!("lib{name}{suffix}-plugin")
    } else {
        format!("lib{name}{suffix}.rlib")
    };
    let source_path = format!("rustc-1.90.0-src/{}/{path}", call.package.directory);
    let result = c.compile(MinicargoCompileRequest {
        id: &format!("{}.library", call.id),
        package: metadata.world,
        path: &source_path,
        name: &name,
        filename,
        kind,
        edition: &call.package.edition,
        tag: Some(resolve::suffix(call.package).trim_start_matches('-')),
        features: &call.package.features,
        dependencies: &deps,
        search: call.stdlib,
        env,
        metadata: Some((metadata.arguments, metadata.environment)),
        extra: call.package_inputs,
        generated: metadata.generated,
        output_directory: call.output_directory,
    })?;
    Ok(Some(result))
}

fn collect_linked_scripts(p: &Package, sources: &Sources, scripts: &BTreeMap<Key, Script>) -> Vec<(String, Script)> {
    p.dependencies
        .iter()
        .filter_map(|edge| {
            sources
                .package(&edge.key)
                .ok()
                .and_then(|dependency| dependency.links.zip(scripts.get(&edge.key).cloned()))
        })
        .collect()
}

fn graph(c: &mut Context<'_, '_>, request: GraphRequest<'_>) -> Result<CompiledScripts, RunError> {
    let mut compiled = BTreeMap::new();
    let mut scripts = BTreeMap::new();
    for (key_index, key) in request.topology.order.iter().enumerate() {
        let p = &request.topology.packages[key];
        let id = format!("minicargo.{}.{key_index}.{}", request.prefix, p.name);
        let package = c.source.clone();
        let (package_env, package_inputs) = c.environment(p, request.sources)?;
        let linked = collect_linked_scripts(p, request.sources, &scripts);
        let own = match request.sources.package(key)?.script {
            Some(_) if request.is_seed => Some(run_seed_override_script(c, &id, p, package.clone())?),
            Some(path) => Some(run_package_build_script(c, BuildScriptCall {
                id: &id,
                key,
                package: p,
                script_path: &path,
                package_tree: package.clone(),
                package_env: &package_env,
                package_inputs: &package_inputs,
                linked: &linked,
                compiled: &compiled,
                topology: request.topology,
                stdlib: request.stdlib,
                output_directory: request.output_directory,
            })?),
            None => None,
        };
        if let Some(result) = compile_graph_library(c, GraphLibraryCall {
            id: &id,
            key,
            package: p,
            package_tree: package,
            package_env,
            package_inputs,
            own: own.as_ref(),
            linked: &linked,
            compiled: &compiled,
            topology: request.topology,
            sources: request.sources,
            stdlib: request.stdlib,
            output_directory: request.output_directory,
        })? {
            if compiled.len() >= MAX_GRAPH_PACKAGES {
                return Err(error("minicargo compiled package limit exceeded"));
            }
            compiled.insert(key.clone(), result);
        }
        if let Some(script) = own {
            let authority = if request.is_seed {
                "original-source-override"
            } else {
                "observed-script"
            };
            c.exports.insert(format!("{id}.{authority}.stdout"), script.stdout.clone());
            c.exports.insert(format!("{id}.{authority}.out-dir"), script.out_dir.clone());
            if scripts.len() >= MAX_GRAPH_PACKAGES {
                return Err(error("minicargo build-script limit exceeded"));
            }
            scripts.insert(key.clone(), script);
        }
    }
    Ok((compiled, scripts))
}
fn mrustc_proc_manifest(request: &AuthoringRequest<'_>) -> Result<(toml::Value, BTreeSet<String>), RunError> {
    use sha2::Digest;
    use sha2::Sha256;
    let root = request
        .source_roots
        .get(&SourceAuthorityRole::RustSourceArchiveSet)
        .ok_or_else(|| error("missing original archive authority"))?;
    let mut pending = vec![root.clone()];
    let mut found = None;
    let mut buffer = [0; 65536];
    while let Some(path) = pending.pop() {
        let m = std::fs::symlink_metadata(&path).map_err(|e| error(e.to_string()))?;
        if m.is_dir() {
            for e in std::fs::read_dir(path).map_err(|e| error(e.to_string()))? {
                pending.push(e.map_err(|e| error(e.to_string()))?.path());
            }
        } else if m.is_file() {
            let mut file = std::fs::File::open(&path).map_err(|e| error(e.to_string()))?;
            let mut hash = Sha256::new();
            loop {
                let n = file.read(&mut buffer).map_err(|e| error(e.to_string()))?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if format!("{:x}", hash.finalize()) == "c1ba35f5fc5c4ca2952d9f5526e900dcb6632ea7fd4d71fa58029b3bb563ae56"
                && found.replace(path).is_some()
            {
                return Err(error("duplicate original mrustc archive"));
            }
        }
    }
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(found.ok_or_else(|| error("original mrustc archive missing"))?)
            .map_err(|e| error(e.to_string()))?,
    ));
    let mut manifest = None;
    let mut members = BTreeSet::new();
    for entry in archive.entries().map_err(|e| error(e.to_string()))? {
        let mut entry = entry.map_err(|e| error(e.to_string()))?;
        let path = entry.path().map_err(|e| error(e.to_string()))?.to_string_lossy().into_owned();
        if let Some(path) = path.strip_prefix("mrustc-0.12.0/lib/libproc_macro/") {
            members.insert(path.into());
            if path == "Cargo.toml" {
                let mut text = String::new();
                entry.read_to_string(&mut text).map_err(|e| error(e.to_string()))?;
                manifest = Some(text.parse().map_err(|e| error(format!("original proc_macro manifest: {e}")))?);
            }
        }
    }
    Ok((manifest.ok_or_else(|| error("missing original proc_macro manifest"))?, members))
}
pub(crate) struct MinicargoAuthorRequest<'a> {
    pub(crate) request: &'a AuthoringRequest<'a>,
    pub(crate) source_tree: ArtifactRef,
    pub(crate) mrustc_source: ArtifactRef,
    pub(crate) mrustc: ArtifactRef,
    pub(crate) minicargo: ArtifactRef,
    pub(crate) translation_helper: ArtifactRef,
    pub(crate) graph_helper: ArtifactRef,
    pub(crate) llvm_exports: &'a BTreeMap<String, ArtifactRef>,
    pub(crate) runtime_members: &'a BTreeMap<String, ArtifactRef>,
    pub(crate) reservation_policy: &'a ContinuationReservationPolicy,
}

struct AuthorTopologies {
    seed: Topology,
    std: Topology,
    compiler: Topology,
    cargo: Topology,
}

fn init_minicargo_context<'a>(params: MinicargoAuthorRequest<'a>) -> Result<Context<'a, 'a>, RunError> {
    for r in [
        &params.source_tree,
        &params.mrustc_source,
        &params.mrustc,
        &params.minicargo,
        &params.translation_helper,
        &params.graph_helper,
    ] {
        require(r)?;
    }
    for name in ["llvm-config", "llvm-root", "llvm-native-controller"] {
        require(params.llvm_exports.get(name).ok_or_else(|| error(format!("missing exact LLVM export {name}")))?)?;
    }
    let native_runtime =
        params.runtime_members.get("tree").ok_or_else(|| error("missing source runtime tree"))?.clone();
    require(&native_runtime)?;
    let runtime = BTreeMap::from([("rust-runtime".into(), native_runtime.clone())]);
    let mounts = BTreeMap::from([("/mantle-rust-runtime".into(), "rust-runtime".into())]);
    let mut c = Context {
        request: params.request,
        source: params.source_tree,
        source_root: None,
        world_members: BTreeMap::new(),
        standard_generated: BTreeMap::new(),
        generated_current: BTreeMap::new(),
        mrustc_source: params.mrustc_source,
        mrustc: params.mrustc,
        translator: params.translation_helper,
        helper: params.graph_helper,
        native_helper: None,
        native_members: None,
        cfg: None,
        reservation_policy: params.reservation_policy,
        reservation_hints: BTreeMap::new(),
        llvm: params.llvm_exports.clone(),
        steps: Vec::new(),
        files: BTreeMap::from([(HELPER_PATH.into(), HELPER_SOURCE.into())]),
        exports: BTreeMap::new(),
        package_metadata: BTreeMap::new(),
        runtime,
        native_runtime,
        mounts,
    };
    c.exports.insert("bootstrap.source-utility".into(), c.helper.clone());
    let cfg_id = "minicargo.target-cfg";
    c.exec(ExecRequest {
        id: cfg_id,
        exe: c.mrustc.clone(),
        inputs: BTreeMap::new(),
        args: vec![lit("--target"), lit(TRIPLE), lit("-Z"), lit("print-cfgs")],
        env: BTreeMap::new(),
        declared: outputs("stdout", ArtifactKind::Text),
    });
    let cfg = product(cfg_id, "stdout");
    c.exports.insert("observed.mrustc-target-cfg".into(), cfg.clone());
    c.cfg = Some(cfg);
    Ok(c)
}

fn resolve_author_topologies(c: &mut Context<'_, '_>, sources: &Sources) -> Result<AuthorTopologies, RunError> {
    let std_goals = [
        ("library/std/Cargo.toml", &[][..]),
        ("library/panic_unwind/Cargo.toml", &[][..]),
        ("library/test/Cargo.toml", &[][..]),
        ("library/rustc-std-workspace-core/Cargo.toml", &[][..]),
        ("library/rustc-std-workspace-alloc/Cargo.toml", &[][..]),
        ("library/rustc-std-workspace-std/Cargo.toml", &[][..]),
    ];
    let seed = resolve::resolve(sources, &std_goals, false)?;
    let std = resolve::resolve(sources, &std_goals, true)?;
    let compiler = resolve::resolve(sources, &[("compiler/rustc/Cargo.toml", &["llvm"])], true)?;
    let cargo =
        resolve::resolve(sources, &[("src/tools/cargo/Cargo.toml", &["vendored-openssl", "all-static"])], true)?;
    let selected = [&seed, &std, &compiler, &cargo]
        .into_iter()
        .flat_map(|topology| topology.packages.keys().map(|key| key.manifest.clone()))
        .collect();
    c.reservation_hints = resolve::reservation_hints(c.request, sources, &selected)?;
    Ok(AuthorTopologies {
        seed,
        std,
        compiler,
        cargo,
    })
}

fn compile_bootstrap_native_helper(c: &mut Context<'_, '_>, seed_tree: &ArtifactRef) -> Result<ArtifactRef, RunError> {
    // Bootstrap the pure-I/O native continuation helper using the source-selected
    // std seed, before any real generator or source boundary overlay is executed.
    let helper_source = super::successors::helper_source();
    let helper_path = "mantle-source-authoring/rust-minicargo-native-helper.rs";
    c.files.insert(helper_path.into(), helper_source);
    let source_ref = super::helper_source_ref(helper_path);
    let source_id = "minicargo.native-helper.source";
    c.steps.push(RecipeStep {
        id: source_id.into(),
        inputs: BTreeMap::from([("source".into(), source_ref)]),
        outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([("helper.rs".into(), "source".into())]),
        },
    });
    let helper = c.compile(MinicargoCompileRequest {
        id: "minicargo.native-helper",
        package: product(source_id, "tree"),
        path: "helper.rs",
        name: "minicargo_native_helper",
        filename: "minicargo-native-helper".into(),
        kind: TranslationKind::Bin,
        edition: "2021",
        tag: None,
        features: &BTreeSet::new(),
        dependencies: &[],
        search: Some(seed_tree),
        env: BTreeMap::new(),
        metadata: None,
        extra: BTreeMap::new(),
        generated: BTreeMap::new(),
        output_directory: "output",
    })?;
    c.native_helper = Some(helper.artifact.clone());
    Ok(helper.artifact)
}

fn bootstrap_seed_and_helper(
    c: &mut Context<'_, '_>,
    sources: &Sources,
    seed_topology: &Topology,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    // The C source helper is already Produced before any std-dependent Rust
    // helper exists. Apply the admitted exact original-source patch to the seed
    // too, so genuine build-script Command::output/status use the shared seam.
    let process_overlay = "minicargo.std-process-overlay";
    c.exec(ExecRequest {
        id: process_overlay,
        exe: c.helper.clone(),
        inputs: BTreeMap::from([
            ("source".into(), c.source.clone()),
            ("descriptor".into(), super::helper_source_ref(STD_PROCESS_DESCRIPTOR_PATH)),
            ("module".into(), super::helper_source_ref(STD_PROCESS_MODULE_PATH)),
        ]),
        args: vec![
            lit("std-process-overlay"),
            input("source", ""),
            output("tree"),
            input("descriptor", ""),
            input("module", ""),
        ],
        env: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    c.source = product(process_overlay, "tree");
    let (seed, _) = graph(c, GraphRequest {
        sources,
        topology: seed_topology,
        prefix: "stdlib-seed",
        output_directory: "output",
        stdlib: None,
        is_seed: true,
    })?;
    let seed_tree = c.merge("minicargo.stdlib-seed", seed.values().map(|v| v.bundle.clone()))?;
    let mut seed_generated = BTreeMap::new();
    for crate_ in seed.values() {
        merge_generated(&mut seed_generated, &crate_.generated);
    }
    c.standard_generated.insert(seed_tree.clone(), seed_generated);
    c.exports.insert("seed.std-override-provider".into(), seed_tree.clone());
    let helper = compile_bootstrap_native_helper(c, &seed_tree)?;
    Ok((seed_tree, helper))
}

fn apply_source_overlays(
    c: &mut Context<'_, '_>,
    topologies: &AuthorTopologies,
    helper_artifact: ArtifactRef,
) -> Result<(), RunError> {
    let mut cc_sources = BTreeSet::new();
    let mut script_sources = BTreeSet::new();
    for topology in [&topologies.std, &topologies.compiler, &topologies.cargo] {
        for p in topology.packages.values() {
            if p.name == "cc" {
                if cc_sources.len() >= MAX_GRAPH_PACKAGES {
                    return Err(error("cc overlay source limit exceeded"));
                }
                cc_sources.insert(format!("rustc-1.90.0-src/{}", p.directory));
            }
            if let Some(script) = &p.script {
                if script_sources.len() >= MAX_GRAPH_PACKAGES {
                    return Err(error("script overlay source limit exceeded"));
                }
                script_sources.insert(format!("rustc-1.90.0-src/{script}"));
            }
        }
    }
    let overlay_id = "minicargo.cc-overlay";
    let mut args = Vec::with_capacity(3usize.saturating_add(cc_sources.len()));
    args.extend([lit("--cc-overlay"), input("source", ""), output("tree")]);
    for path in cc_sources {
        args.push(input("source", path));
    }
    c.exec(ExecRequest {
        id: overlay_id,
        exe: helper_artifact,
        inputs: BTreeMap::from([("source".into(), c.source.clone())]),
        args,
        env: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    c.source = product(overlay_id, "tree");
    let scripts_id = "minicargo.script-entry-overlay";
    let mut args = Vec::with_capacity(3usize.saturating_add(script_sources.len()));
    args.extend([lit("scripts"), input("source", ""), output("tree")]);
    for path in script_sources {
        args.push(input("source", path));
    }
    c.exec(ExecRequest {
        id: scripts_id,
        exe: c.helper.clone(),
        inputs: BTreeMap::from([("source".into(), c.source.clone())]),
        args,
        env: BTreeMap::new(),
        declared: outputs("tree", ArtifactKind::Tree),
    });
    c.source = product(scripts_id, "tree");
    Ok(())
}

fn compile_stdlib_provider(
    c: &mut Context<'_, '_>,
    sources: &Sources,
    std_topology: &Topology,
    seed_tree: &ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let (standard, _) = graph(c, GraphRequest {
        sources,
        topology: std_topology,
        prefix: "stdlib",
        output_directory: "output",
        stdlib: Some(seed_tree),
        is_seed: false,
    })?;
    let mut std_bundles = standard.values().map(|v| v.bundle.clone()).collect::<Vec<_>>();
    let mut standard_generated = BTreeMap::new();
    for compiled in standard.values() {
        merge_generated(&mut standard_generated, &compiled.generated);
    }
    let (proc_manifest, proc_members) = mrustc_proc_manifest(c.request)?;
    let proc_sources = Sources {
        top: "mrustc-0.12.0".into(),
        manifests: BTreeMap::from([("lib/libproc_macro/Cargo.toml".into(), proc_manifest)]),
        locks: BTreeMap::new(),
        members: proc_members.into_iter().map(|m| format!("lib/libproc_macro/{m}")).collect(),
        policy: BTreeMap::new(),
    };
    let proc_topology = resolve::resolve(&proc_sources, &[("lib/libproc_macro/Cargo.toml", &[])], true)?;
    let p = &proc_topology.packages[&proc_topology.roots[0]];
    let package = c.select(
        "minicargo.proc-macro.source",
        c.mrustc_source.clone(),
        "mrustc-0.12.0/lib/libproc_macro",
        ArtifactKind::Tree,
    );
    let (name, path, kind) = library(p, &proc_sources).ok_or_else(|| error("original proc_macro has no library"))?;
    let proc = c.compile(MinicargoCompileRequest {
        id: "minicargo.proc-macro",
        package,
        path: &path,
        name: &name,
        filename: "libproc_macro.rlib".into(),
        kind,
        edition: &p.edition,
        tag: Some(resolve::suffix(p).trim_start_matches('-')),
        features: &p.features,
        dependencies: &[],
        search: Some(seed_tree),
        env: environment(p, "")?,
        metadata: None,
        extra: BTreeMap::new(),
        generated: BTreeMap::new(),
        output_directory: "output",
    })?;
    merge_generated(&mut standard_generated, &proc.generated);
    std_bundles.push(proc.bundle);
    let stdlib = c.merge("minicargo.stdlib-provider", std_bundles)?;
    c.standard_generated.insert(stdlib.clone(), standard_generated);
    c.exports.insert("mrustc.std".into(), stdlib.clone());
    Ok(stdlib)
}

fn collect_binary_targets(p: &Package, sources: &Sources) -> Result<Vec<(String, String, Vec<String>)>, RunError> {
    let mut targets = Vec::with_capacity(8);
    if let Some(bins) = p.manifest.get("bin").and_then(toml::Value::as_array) {
        for bin in bins {
            if targets.len() >= MAX_BOOTSTRAP_BINARIES {
                return Err(error("bootstrap package binary target limit exceeded"));
            }
            let name = bin.get("name").and_then(toml::Value::as_str).unwrap_or(&p.name);
            let path = bin.get("path").and_then(toml::Value::as_str).map(str::to_string).unwrap_or_else(|| {
                if sources.members.contains(&format!("{}/src/bin/{name}.rs", p.directory)) {
                    format!("src/bin/{name}.rs")
                } else {
                    "src/main.rs".into()
                }
            });
            targets.push((name.replace('-', "_"), path, resolve::strings(bin.get("required-features"))));
        }
    }
    if targets.is_empty() && sources.members.contains(&format!("{}/src/main.rs", p.directory)) {
        targets.push((p.name.replace('-', "_"), "src/main.rs".into(), Vec::new()));
    }
    Ok(targets)
}

struct BootstrapBinaryCall<'a> {
    label: &'a str,
    output_dir: &'a str,
    name: &'a str,
    path: &'a str,
    root: &'a Key,
    package: &'a Package,
    package_tree: ArtifactRef,
    topology: &'a Topology,
    compiled: &'a BTreeMap<Key, Compiled>,
    scripts: &'a BTreeMap<Key, Script>,
    sources: &'a Sources,
    stdlib: &'a ArtifactRef,
}

fn compile_single_bootstrap_binary(
    c: &mut Context<'_, '_>,
    call: BootstrapBinaryCall<'_>,
) -> Result<Compiled, RunError> {
    let id = format!("minicargo.{}.binary.{}", call.label, call.name);
    let mut deps = transitive(call.root, call.topology, call.compiled, false);
    if let Some(own) = call.compiled.get(call.root) {
        deps.push((own.name.clone(), own.clone()));
    }
    let linked = call
        .package
        .dependencies
        .iter()
        .filter_map(|edge| {
            call.topology.packages[&edge.key]
                .links
                .as_ref()
                .and_then(|links| call.scripts.get(&edge.key).map(|script| (links.as_str(), script)))
        })
        .collect::<Vec<_>>();
    let metadata = c.metadata(&format!("{id}.metadata"), call.package_tree, call.scripts.get(call.root), &linked)?;
    let (mut env, field_inputs) = c.environment(call.package, call.sources)?;
    if let Some(script) = call.scripts.get(call.root) {
        env.insert("OUT_DIR".into(), logical_output(&script.logical_out));
    }
    let source_path = format!("rustc-1.90.0-src/{}/{}", call.package.directory, call.path);
    c.compile(MinicargoCompileRequest {
        id: &id,
        package: metadata.world,
        path: &source_path,
        name: call.name,
        filename: call.name.to_string(),
        kind: TranslationKind::Bin,
        edition: &call.package.edition,
        tag: Some(resolve::suffix(call.package).trim_start_matches('-')),
        features: &call.package.features,
        dependencies: &deps,
        search: Some(call.stdlib),
        env,
        metadata: Some((metadata.arguments, metadata.environment)),
        extra: field_inputs,
        generated: metadata.generated,
        output_directory: call.output_dir,
    })
}

fn compile_bootstrap_binaries(
    c: &mut Context<'_, '_>,
    sources: &Sources,
    topologies: [(&str, Topology); 2],
    stdlib: &ArtifactRef,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let mut binaries = BTreeMap::new();
    for (label, topology) in topologies {
        let output_dir = format!("output/{label}-build");
        let (compiled, scripts) = graph(c, GraphRequest {
            sources,
            topology: &topology,
            prefix: label,
            output_directory: &output_dir,
            stdlib: Some(stdlib),
            is_seed: false,
        })?;
        let root = &topology.roots[0];
        let p = &topology.packages[root];
        let package = c.source.clone();
        for (name, path, required) in collect_binary_targets(p, sources)? {
            if !required.iter().all(|f| p.features.contains(f)) {
                continue;
            }
            let binary = compile_single_bootstrap_binary(c, BootstrapBinaryCall {
                label,
                output_dir: &output_dir,
                name: &name,
                path: &path,
                root,
                package: p,
                package_tree: package.clone(),
                topology: &topology,
                compiled: &compiled,
                scripts: &scripts,
                sources,
                stdlib,
            })?;
            if (label == "rustc" && name == "rustc_main") || (label == "cargo" && name == "cargo") {
                if binaries.len() >= MAX_BOOTSTRAP_BINARIES {
                    return Err(error("bootstrap binary export limit exceeded"));
                }
                binaries.insert(label.to_string(), binary.artifact);
            }
        }
    }
    Ok(binaries)
}

fn publish_bootstrap_provider(
    c: &mut Context<'_, '_>,
    binaries: BTreeMap<String, ArtifactRef>,
    stdlib: &ArtifactRef,
) -> Result<(), RunError> {
    for name in ["rustc", "cargo"] {
        let r = binaries
            .get(name)
            .ok_or_else(|| error(format!("selected source graph omitted final {name} binary")))?
            .clone();
        c.exports.insert(name.into(), r.clone());
        c.exports.insert(format!("bootstrap.{name}"), r);
    }
    let provider_id = "minicargo.bootstrap-provider";
    let mut provider_inputs = binaries;
    provider_inputs.insert("mrustc-stdlib".into(), stdlib.clone());
    c.steps.push(RecipeStep {
        id: provider_id.into(),
        inputs: provider_inputs,
        outputs: BTreeMap::from([("tree".into(), spec(ArtifactKind::Tree))]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([
                ("bin/rustc".into(), "rustc".into()),
                ("bin/cargo".into(), "cargo".into()),
                ("lib/mrustc".into(), "mrustc-stdlib".into()),
            ]),
        },
    });
    let provider = product(provider_id, "tree");
    c.exports.insert("bootstrap.provider".into(), provider.clone());
    c.exports.insert("provider".into(), provider);
    Ok(())
}

/// `source_tree` is the cold patched full-top Rust tree. `mrustc_source` is the
/// cold patched full-top mrustc tree, preserving original overrides/proc_macro.
/// LLVM exports: llvm-config and llvm-native-controller
/// executables; llvm-root is the installed bin/include/lib prefix.
/// The authenticated policy reserves resources, not claimed command counts or
/// expansion bounds. Exact overrides use `{translation_id}.macro` and
/// `{package_phase_id}.run-script`; exhaustion remains an explicit failure.
pub(crate) fn author(params: MinicargoAuthorRequest<'_>) -> Result<Fragment, RunError> {
    let mut c = init_minicargo_context(params)?;
    let sources = resolve::load(c.request)?;
    let topologies = resolve_author_topologies(&mut c, &sources)?;
    let (seed_tree, helper_artifact) = bootstrap_seed_and_helper(&mut c, &sources, &topologies.seed)?;
    apply_source_overlays(&mut c, &topologies, helper_artifact)?;
    let stdlib = compile_stdlib_provider(&mut c, &sources, &topologies.std, &seed_tree)?;
    let binaries = compile_bootstrap_binaries(
        &mut c,
        &sources,
        [("rustc", topologies.compiler), ("cargo", topologies.cargo)],
        &stdlib,
    )?;
    publish_bootstrap_provider(&mut c, binaries, &stdlib)?;
    Ok(Fragment {
        steps: c.steps,
        files: c.files,
        exports: c.exports,
    })
}
