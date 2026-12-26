//! Source-only authoring of the original selected Rust provider route.
//! The route is read from the admitted Mantle source, never inferred from the
//! preparation host or from a future compiler's --version/--print output.
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_toolchain_closure::RustSourceProviderBootstrapPlan;

#[path = "source_built_rust_programs_llvm.rs"]
pub(crate) mod llvm;
#[path = "source_built_rust_programs_minicargo.rs"]
mod minicargo;
#[path = "source_built_rust_programs_mrustc.rs"]
mod mrustc;
#[path = "source_built_rust_programs_patches.rs"]
mod patches;
#[path = "source_built_rust_programs_phase.rs"]
mod phase;
#[path = "source_built_rust_resolve.rs"]
pub(crate) mod resolve;
#[path = "source_built_rust_programs_runtime.rs"]
mod runtime;
#[path = "source_built_rust_programs_successors.rs"]
mod successors;
#[path = "source_built_rust_programs_translation.rs"]
pub(crate) mod translation;

pub(crate) const STAGE: &str = "full-source-rust-provider";
pub(crate) const RECORD_IDENTITY: &str = "fixed-point-rust-source-program";
pub(crate) const ROUTE_SOURCE_PATH: &str = "bootstrap/rust-source-musl-host-plan.ncl";
pub(crate) const PACKAGED_ROUTE_PATH: &str = "cairn/rust/rust-source-musl-host-plan.ncl";
pub(crate) const RECIPE_MEMBER: &str = "source-built/rust/program.json";
pub(crate) const INDEX_MEMBER: &str = "source-built/rust/program.json.expansion.json";
const TRANSLATION_SOURCE_PATH: &str = "cairn/rust/mrustc-native-translation.c";

fn source_files(
    request: &crate::source_built_program_authoring::AuthoringRequest<'_>,
) -> Result<BTreeMap<String, String>, RunError> {
    let mut files = phase::source_files();
    files.extend(runtime::source_files(request)?);
    files.extend([
        (patches::HELPER_PATH.into(), patches::HELPER_SOURCE.into()),
        (patches::METADATA_PATH.into(), patches::METADATA_SOURCE.into()),
        (patches::PROC_MACRO_PATH.into(), patches::PROC_MACRO_SOURCE.into()),
        (TRANSLATION_SOURCE_PATH.into(), translation::TRANSLATION_HELPER_SOURCE.into()),
        (minicargo::HELPER_PATH.into(), minicargo::HELPER_SOURCE.into()),
        (minicargo::STD_PROCESS_DESCRIPTOR_PATH.into(), successors::std_process_patch_descriptor()),
        (minicargo::STD_PROCESS_MODULE_PATH.into(), successors::std_process_module_source()),
    ]);
    let source = request
        .source_roots
        .get(&SourceAuthorityRole::MantleSource)
        .ok_or_else(|| error("missing original Mantle source authority"))?;
    files.insert(
        PACKAGED_ROUTE_PATH.into(),
        std::fs::read_to_string(source.join(ROUTE_SOURCE_PATH))
            .map_err(|failure| error(format!("original route source: {failure}")))?,
    );
    Ok(files)
}

pub(super) fn helper_source_ref(path: &str) -> crate::source_built_recipe::ArtifactRef {
    crate::source_built_recipe::ArtifactRef::ManifestSource {
        role: SourceAuthorityRole::NativeSourceBundle,
        record_identity: RECORD_IDENTITY.into(),
        member: path.into(),
    }
}

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("Rust source provider authoring: {}", message.into()))
}

pub(crate) fn source_route(
    source_roots: &BTreeMap<SourceAuthorityRole, PathBuf>,
) -> Result<RustSourceProviderBootstrapPlan, RunError> {
    let source = source_roots
        .get(&SourceAuthorityRole::MantleSource)
        .ok_or_else(|| error("missing admitted original Mantle source authority"))?;
    let path = source.join(ROUTE_SOURCE_PATH);
    let metadata =
        std::fs::symlink_metadata(&path).map_err(|e| error(format!("original route {}: {e}", path.display())))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > 1024 * 1024 {
        return Err(error("original route must be a bounded regular source file"));
    }
    crate::source_built_recipe::validate_source_imports(source, &path, &[])?;
    let route: RustSourceProviderBootstrapPlan = crunch_eval::evaluate_and_deserialize(&path, &[])
        .map_err(|e| error(format!("original route {}: {e}", path.display())))?;
    crate::source_toolchain_closure::validate_rust_source_provider_bootstrap_plan(&route)
        .map_err(|e| error(e.message()))?;
    if route.host_triple != "x86_64-unknown-linux-musl" || route.target_triple != "x86_64-unknown-linux-musl" {
        return Err(error("selected original source route requires the musl compiler host and target"));
    }
    Ok(route)
}

/// Resolve an original archive by the admitted route's content pin, not by
/// names in a preparation-machine directory or provider-generated metadata.
pub(crate) fn source_archive(
    source_roots: &BTreeMap<SourceAuthorityRole, PathBuf>,
    id: &str,
) -> Result<PathBuf, RunError> {
    let route = source_route(source_roots)?;
    let expected = route
        .sources
        .iter()
        .find(|source| source.id == id)
        .ok_or_else(|| error(format!("original route lacks source {id}")))?;
    let root = source_roots
        .get(&SourceAuthorityRole::RustSourceArchiveSet)
        .ok_or_else(|| error("missing original Rust source archive authority"))?;
    let mut pending = vec![root.clone()];
    let mut found = None;
    let mut entries = 0u32;
    let mut buffer = [0u8; 65536];
    while let Some(path) = pending.pop() {
        entries = entries.checked_add(1).ok_or_else(|| error("archive entry count overflow"))?;
        if entries > 4096 {
            return Err(error("original archive authority exceeds entry bound"));
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| error(e.to_string()))?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).map_err(|e| error(e.to_string()))? {
                pending.push(entry.map_err(|e| error(e.to_string()))?.path());
            }
        } else if metadata.is_file() {
            let mut source = std::fs::File::open(&path).map_err(|e| error(e.to_string()))?;
            let mut digest = Sha256::new();
            loop {
                let bytes = source.read(&mut buffer).map_err(|e| error(e.to_string()))?;
                if bytes == 0 {
                    break;
                }
                digest.update(&buffer[..bytes]);
            }
            if format!("{:x}", digest.finalize()) == expected.sha256_hex && found.replace(path).is_some() {
                return Err(error(format!("duplicate original archive identity {id}")));
            }
        }
    }
    found.ok_or_else(|| error(format!("original archive authority lacks {id} SHA256 {}", expected.sha256_hex)))
}

use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeArchiveFormat;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;
use crate::source_toolchain_closure::RustProviderRole;
use crate::source_toolchain_closure::RustSourceProviderBootstrapStage;

const MAX_ROUTE_ARCHIVES: usize = 256;
const MAX_STAGE_PRODUCTS: usize = 256;
const MAX_ROUTE_STAGES: usize = 64;

fn produced_ref(id: &str, output: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{STAGE}/{id}"),
        output_id: output.into(),
    }
}

fn tree_spec(disk_bytes_max: u64) -> RecipeOutput {
    RecipeOutput {
        kind: ArtifactKind::Tree,
        bytes_max: disk_bytes_max,
    }
}

fn input_word(name: &str, path: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: name.into(),
            path: path.into(),
        }],
    }
}

fn output_word(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: name.into(),
            path: String::new(),
        }],
    }
}

struct StageZeroTools {
    original_mrustc: ArtifactRef,
    first_compilers: BTreeMap<String, ArtifactRef>,
    runtime_members: BTreeMap<String, ArtifactRef>,
    source_utility: ArtifactRef,
    patcher: ArtifactRef,
    phase_helper: ArtifactRef,
    translation_helper: ArtifactRef,
}

struct AuthorState<'a> {
    request: &'a crate::source_built_program_authoring::AuthoringRequest<'a>,
    reservations: &'a crate::source_built_program_authoring::ContinuationReservationPolicy,
    route: RustSourceProviderBootstrapPlan,
    program: SourceRecipe,
    files: BTreeMap<String, String>,
    stages: BTreeMap<String, serde_json::Value>,
    tools: Option<StageZeroTools>,
    native_helper: Option<ArtifactRef>,
    previous: BTreeMap<String, ArtifactRef>,
    previous_provider: Option<ArtifactRef>,
    native_context: BTreeMap<String, ArtifactRef>,
    cmake_phase: ArtifactRef,
    cmake_phase_root: ArtifactRef,
}

fn resolve_route_archives(
    request: &crate::source_built_program_authoring::AuthoringRequest<'_>,
    route: &RustSourceProviderBootstrapPlan,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let raw_root = request
        .source_roots
        .get(&SourceAuthorityRole::RustSourceArchiveSet)
        .ok_or_else(|| error("missing original raw Rust archive authority"))?;
    let mut archives = BTreeMap::new();
    for source in &route.sources {
        if archives.len() >= MAX_ROUTE_ARCHIVES {
            return Err(error("original route archive count exceeds limit"));
        }
        let path = source_archive(request.source_roots, &source.id)?;
        let path = path.strip_prefix(raw_root).map_err(|_| error("original archive escaped raw authority"))?;
        let path = path.to_str().ok_or_else(|| error("original archive path is not UTF-8"))?.to_string();
        crate::source_built_recipe::relative(&path, false)?;
        archives.insert(source.id.clone(), ArtifactRef::Source {
            role: SourceAuthorityRole::RustSourceArchiveSet,
            path,
        });
    }
    Ok(archives)
}

fn archive_format_for_url(url: &str) -> Result<RecipeArchiveFormat, RunError> {
    if url.ends_with(".tar.gz") || url.ends_with(".tgz") {
        Ok(RecipeArchiveFormat::TarGz)
    } else if url.ends_with(".tar.xz") {
        Ok(RecipeArchiveFormat::TarXz)
    } else if url.ends_with(".tar.bz2") {
        Ok(RecipeArchiveFormat::TarBz2)
    } else if url.ends_with(".tar.zst") {
        Ok(RecipeArchiveFormat::TarZst)
    } else if url.ends_with(".tar.lzma") {
        Ok(RecipeArchiveFormat::TarLzma)
    } else if url.ends_with(".tar") {
        Ok(RecipeArchiveFormat::Tar)
    } else {
        Err(error(format!("unsupported original archive format: {url}")))
    }
}

fn extract_stage_archives(
    state: &mut AuthorState<'_>,
    stage: &RustSourceProviderBootstrapStage,
    archives: &BTreeMap<String, ArtifactRef>,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let disk = state.request.proof.resource_bounds.disk_bytes_max;
    let mut extracted = BTreeMap::new();
    for source_id in &stage.source_ids {
        if extracted.len() >= MAX_ROUTE_ARCHIVES {
            return Err(error("stage extracted archive count exceeds limit"));
        }
        let source = state
            .route
            .sources
            .iter()
            .find(|source| &source.id == source_id)
            .ok_or_else(|| error("original stage names an absent archive"))?;
        let format = archive_format_for_url(&source.url)?;
        let id = format!("archive-{source_id}");
        state.program.steps.push(RecipeStep {
            id: id.clone(),
            inputs: BTreeMap::from([("archive".into(), archives[source_id].clone())]),
            outputs: BTreeMap::from([("source".into(), tree_spec(disk))]),
            operation: RecipeOperation::ExtractArchive {
                input: "archive".into(),
                output: "source".into(),
                format,
            },
        });
        extracted.insert(source_id.clone(), produced_ref(&id, "source"));
    }
    Ok(extracted)
}

fn init_stage_zero_tools(
    state: &mut AuthorState<'_>,
    extracted: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let selector = translation::append_c_helper(
        state.request,
        &mut state.program,
        "rust-source-phase-helper",
        helper_source_ref(phase::TRANSFORMER_PATH),
        BTreeMap::new(),
    )?;
    let runtime_members = runtime::append(state.request, &mut state.program, selector.clone())?;
    let source_patcher = translation::append_c_helper(
        state.request,
        &mut state.program,
        "rust-source-patch-helper",
        helper_source_ref(patches::HELPER_PATH),
        BTreeMap::new(),
    )?;
    let translator = translation::append_c_helper(
        state.request,
        &mut state.program,
        "rust-native-translation-helper",
        helper_source_ref(TRANSLATION_SOURCE_PATH),
        BTreeMap::new(),
    )?;
    let graph_helper = translation::append_c_helper(
        state.request,
        &mut state.program,
        "rust-minicargo-graph-helper",
        helper_source_ref(minicargo::HELPER_PATH),
        BTreeMap::new(),
    )?;
    let original = extracted
        .get("mrustc-0.12.0")
        .ok_or_else(|| error("original first stage omits mrustc source"))?
        .clone();
    let patched =
        patches::author(state.request, original.clone(), source_patcher.clone(), patches::PatchSelection::Mrustc012 {
            runtime: runtime_members["tree"].clone(),
        })?;
    let source = patched.exports["patched.source"].clone();
    state.program.steps.extend(patched.steps);
    state.files.extend(patched.files);
    let compilers = mrustc::author(state.request, source)?;
    state.program.steps.extend(compilers.steps);
    state.files.extend(compilers.files);
    state.tools = Some(StageZeroTools {
        original_mrustc: original,
        first_compilers: compilers.exports,
        runtime_members,
        source_utility: graph_helper,
        patcher: source_patcher,
        phase_helper: selector,
        translation_helper: translator,
    });
    Ok(())
}

fn apply_stage_patches(
    state: &mut AuthorState<'_>,
    stage_index: usize,
    stage: &RustSourceProviderBootstrapStage,
    extracted: &BTreeMap<String, ArtifactRef>,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let tools = state.tools.as_ref().ok_or_else(|| error("stage tools were not initialized in stage 0"))?;
    let rust_id = format!("rust-{}", stage.rust_version);
    let original = extracted
        .get(&rust_id)
        .ok_or_else(|| error(format!("original stage {} omits {rust_id}", stage.id)))?
        .clone();
    let selection = if stage_index == 0 {
        patches::PatchSelection::FirstRust190 {
            mrustc_source: tools.original_mrustc.clone(),
        }
    } else {
        patches::PatchSelection::Successor {
            version: &stage.rust_version,
        }
    };
    let patched = patches::author(state.request, original, tools.patcher.clone(), selection)?;
    let patched_source = patched.exports["patched.source"].clone();
    let phase_helper = tools.phase_helper.clone();
    state.program.steps.extend(patched.steps);
    state.files.extend(patched.files);
    Ok((patched_source, phase_helper))
}

fn append_stage_source_phase(
    state: &mut AuthorState<'_>,
    stage_index: usize,
    stage: &RustSourceProviderBootstrapStage,
    extracted: &BTreeMap<String, ArtifactRef>,
) -> Result<ArtifactRef, RunError> {
    let (patched_source, phase_helper) = apply_stage_patches(state, stage_index, stage, extracted)?;
    let disk = state.request.proof.resource_bounds.disk_bytes_max;
    let top = format!("rustc-{}-src", stage.rust_version);
    let phase_id = format!("compiler-source-phase-{}", stage.rust_version);
    let declared = BTreeMap::from([
        ("source".into(), tree_spec(disk)),
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
    ]);
    state.program.steps.push(RecipeStep {
        id: phase_id.clone(),
        inputs: BTreeMap::from([
            ("executable".into(), phase_helper),
            ("original".into(), patched_source),
            ("link-module".into(), helper_source_ref(phase::LINK_MODULE_PATH)),
            ("env-module".into(), helper_source_ref(phase::ENV_MODULE_PATH)),
            ("overlay-module".into(), helper_source_ref(phase::OVERLAY_MODULE_PATH)),
        ]),
        outputs: declared,
        operation: RecipeOperation::Exec {
            executable_input: "executable".into(),
            invocation_input: None,
            arguments: vec![
                input_word("original", &top),
                input_word("link-module", ""),
                input_word("env-module", ""),
                output_word("source"),
                input_word("overlay-module", ""),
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
    let wrapped = format!("{phase_id}.archive-root");
    state.program.steps.push(RecipeStep {
        id: wrapped.clone(),
        inputs: BTreeMap::from([("source".into(), produced_ref(&phase_id, "source"))]),
        outputs: BTreeMap::from([("tree".into(), tree_spec(disk))]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([(top, "source".into())]),
        },
    });
    Ok(produced_ref(&wrapped, "tree"))
}

fn author_stage_zero_bootstrap(
    state: &mut AuthorState<'_>,
    source_tree: &ArtifactRef,
    llvm_exports: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let tools = state.tools.as_ref().ok_or_else(|| error("stage tools missing for bootstrap"))?;
    let bootstrap = minicargo::author(minicargo::MinicargoAuthorRequest {
        request: state.request,
        source_tree: source_tree.clone(),
        mrustc_source: tools.original_mrustc.clone(),
        mrustc: tools.first_compilers["mrustc"].clone(),
        minicargo: tools.first_compilers["minicargo"].clone(),
        translation_helper: tools.translation_helper.clone(),
        graph_helper: tools.source_utility.clone(),
        llvm_exports,
        runtime_members: &tools.runtime_members,
        reservation_policy: state.reservations,
    })?;
    state.native_helper = Some(bootstrap.exports["minicargo.native-helper.artifact"].clone());
    state.previous_provider = Some(bootstrap.exports["bootstrap.provider"].clone());
    if state.previous.len() >= MAX_STAGE_PRODUCTS {
        return Err(error("bootstrap stage product limit exceeded"));
    }
    state.previous.insert("rustc".into(), bootstrap.exports["bootstrap.rustc"].clone());
    state.program.steps.extend(bootstrap.steps);
    state.files.extend(bootstrap.files);
    Ok(())
}

fn assemble_previous_bootstrap_tree(
    state: &mut AuthorState<'_>,
    bootstrap_id: &str,
    disk: u64,
) -> Result<(), RunError> {
    let mut inputs = BTreeMap::new();
    let mut entries = BTreeMap::new();
    for (name, reference) in &state.previous {
        let path = match name.as_str() {
            "rustc" | "cargo" | "rustdoc" => format!("bin/{name}"),
            "host-rustlib" => format!("lib/rustlib/{}/lib", state.route.host_triple),
            "target-rustlib" if state.route.target_triple == state.route.host_triple => {
                if state.previous.get("host-rustlib") != Some(reference) {
                    return Err(error("identical original host/target triple must share its actual library product"));
                }
                continue;
            }
            "target-rustlib" => format!("lib/rustlib/{}/lib", state.route.target_triple),
            other => return Err(error(format!("unexpected original bootstrap product {other}"))),
        };
        if inputs.len() >= MAX_STAGE_PRODUCTS || entries.len() >= MAX_STAGE_PRODUCTS {
            return Err(error("bootstrap product entry limit exceeded"));
        }
        inputs.insert(name.clone(), reference.clone());
        entries.insert(path, name.clone());
    }
    state.program.steps.push(RecipeStep {
        id: bootstrap_id.into(),
        inputs,
        outputs: BTreeMap::from([("tree".into(), tree_spec(disk))]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries,
        },
    });
    Ok(())
}

fn merge_previous_bootstrap_products(
    state: &mut AuthorState<'_>,
    stage: &RustSourceProviderBootstrapStage,
) -> Result<(), RunError> {
    let disk = state.request.proof.resource_bounds.disk_bytes_max;
    let bootstrap_id = format!("bootstrap-products-{}", stage.rust_version);
    assemble_previous_bootstrap_tree(state, &bootstrap_id, disk)?;
    let native_helper = state.native_helper.clone().ok_or_else(|| error("missing stage-0 native helper"))?;
    let previous_provider = state.previous_provider.clone().ok_or_else(|| error("missing previous stage provider"))?;
    let runtime_tree =
        state.tools.as_ref().ok_or_else(|| error("missing stage tools"))?.runtime_members["tree"].clone();
    let merge = format!("{bootstrap_id}.merge");
    let outputs = BTreeMap::from([
        ("tree".into(), tree_spec(disk)),
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 64 * 1024 * 1024,
        }),
    ]);
    state.program.steps.push(RecipeStep {
        id: merge.clone(),
        inputs: BTreeMap::from([
            ("executable".into(), native_helper),
            ("original".into(), previous_provider),
            ("products".into(), produced_ref(&bootstrap_id, "tree")),
            ("runtime".into(), runtime_tree),
        ]),
        outputs,
        operation: RecipeOperation::Exec {
            executable_input: "executable".into(),
            invocation_input: None,
            arguments: vec![
                RecipeWord {
                    parts: vec![WordPart::Literal {
                        text: "--merge-trees".into(),
                    }],
                },
                output_word("tree"),
                input_word("original", ""),
                input_word("products", ""),
            ],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::from([("/mantle-rust-runtime".into(), "runtime".into())]),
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
    state.previous_provider = Some(produced_ref(&merge, "tree"));
    Ok(())
}

fn author_single_stage(
    state: &mut AuthorState<'_>,
    stage_index: usize,
    stage: &RustSourceProviderBootstrapStage,
    archives: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let first_step = state.program.steps.len();
    let extracted = extract_stage_archives(state, stage, archives)?;
    if stage_index == 0 {
        init_stage_zero_tools(state, &extracted)?;
    }
    let source_tree = append_stage_source_phase(state, stage_index, stage, &extracted)?;
    let llvm_capacity = crate::source_built_recipe::STEP_COUNT_MAX
        .checked_sub(state.program.steps.len())
        .ok_or_else(|| error("source recipe capacity exhausted before original LLVM graph"))?;
    let llvm = {
        let tools = state.tools.as_ref().ok_or_else(|| error("missing stage tools for LLVM authoring"))?;
        llvm::author(llvm::LlvmAuthorRequest {
            request: state.request,
            version: &stage.rust_version,
            source_tree: source_tree.clone(),
            original_mrustc: tools.original_mrustc.clone(),
            runtime_members: &tools.runtime_members,
            reservations: state.reservations,
            cmake_phase: state.cmake_phase.clone(),
            cmake_phase_root: state.cmake_phase_root.clone(),
            remaining_steps: llvm_capacity,
        })?
    };
    state.program.steps.extend(llvm.steps);
    state.files.extend(llvm.files);
    if stage_index == 0 {
        author_stage_zero_bootstrap(state, &source_tree, &llvm.exports)?;
    } else {
        // Reassemble actual original installed products, consumed by the
        // next source compiler, without executing predecessor Cargo.
        merge_previous_bootstrap_products(state, stage)?;
    }
    let built = {
        let tools = state.tools.as_ref().ok_or_else(|| error("missing stage tools for successor authoring"))?;
        let bootstrap_provider = state.previous_provider.clone().ok_or_else(|| error("missing bootstrap provider"))?;
        let bootstrap_helper = state.native_helper.clone().ok_or_else(|| error("missing bootstrap native helper"))?;
        successors::author_version(successors::AuthorVersionRequest {
            request: state.request,
            version: &stage.rust_version,
            source_tree,
            bootstrap_compiler: state.previous["rustc"].clone(),
            bootstrap_provider,
            llvm_exports: &llvm.exports,
            runtime_members: &tools.runtime_members,
            source_utility: tools.source_utility.clone(),
            bootstrap_helper,
            mrustc_source: tools.original_mrustc.clone(),
            reservations: state.reservations,
            translator: tools.translation_helper.clone(),
        })?
    };
    record_stage_outputs(state, stage, first_step, built)
}

fn record_stage_outputs(
    state: &mut AuthorState<'_>,
    stage: &RustSourceProviderBootstrapStage,
    first_step: usize,
    built: patches::Fragment,
) -> Result<(), RunError> {
    let outputs = stage
        .outputs
        .iter()
        .map(|role| {
            let name = match role {
                RustProviderRole::Rustc => "rustc",
                RustProviderRole::Cargo => "cargo",
                RustProviderRole::Rustdoc => "rustdoc",
                RustProviderRole::HostRustlib => "host-rustlib",
                RustProviderRole::TargetRustlib => "target-rustlib",
                RustProviderRole::ProviderReceipt => "provider-receipt",
            };
            built
                .exports
                .get(name)
                .cloned()
                .map(|reference| (name.to_string(), reference))
                .ok_or_else(|| error(format!("complete original stage {} omitted {name}", stage.id)))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    state.previous_provider = Some(built.exports["provider"].clone());
    if let Some(helper) = built.exports.get("source-utility")
        && let Some(tools) = state.tools.as_mut()
    {
        tools.source_utility = helper.clone();
    }
    for name in [
        "native-controller",
        "native-source-boundary",
        "native-target-wrappers",
        "native-package",
    ] {
        if state.native_context.len() >= MAX_STAGE_PRODUCTS {
            return Err(error("native context export limit exceeded"));
        }
        state.native_context.insert(
            name.to_string(),
            built
                .exports
                .get(name)
                .ok_or_else(|| error(format!("original stage {} omitted its actual {name}", stage.id)))?
                .clone(),
        );
    }
    state.program.steps.extend(built.steps);
    state.files.extend(built.files);
    if state.stages.len() >= MAX_ROUTE_STAGES {
        return Err(error("route stage index limit exceeded"));
    }
    let step_ids = state.program.steps[first_step..].iter().map(|step| &step.id).collect::<Vec<_>>();
    state
        .stages
        .insert(stage.id.clone(), serde_json::json!({ "step_ids": step_ids, "outputs": outputs }));
    state.previous = outputs;
    Ok(())
}

fn finalize_authored_program(
    mut state: AuthorState<'_>,
    archives: BTreeMap<String, ArtifactRef>,
) -> Result<crate::source_built_program_authoring::AuthoredPrograms, RunError> {
    let final_provider = state.previous_provider.ok_or_else(|| error("original route produced no provider"))?;
    let runtime_tree =
        state.tools.as_ref().ok_or_else(|| error("missing stage tools"))?.runtime_members["tree"].clone();
    state.program.exports = state.previous;
    state.program.exports.extend(state.native_context);
    state.program.exports.insert(STAGE.into(), final_provider.clone());
    let receipt = state
        .program
        .exports
        .get("provider-receipt")
        .ok_or_else(|| error("final original provider lacks its actual compiler receipt"))?
        .clone();
    state.program.exports.insert("toolchain-closure".into(), receipt);
    state.program.exports.insert("rust-runtime".into(), runtime_tree);
    for step in &mut state.program.steps {
        if matches!(step.operation, RecipeOperation::Exec { .. }) {
            step.outputs.entry("exit-status".into()).or_insert(RecipeOutput {
                kind: ArtifactKind::Text,
                bytes_max: 4,
            });
        }
    }
    // Every authored action output is an execution obligation, matching the
    // StageX transition and native-provider authors. Crate directories, package
    // worlds, controller protocol leaves, and LLVM tool trees must not become
    // unreachable merely because no requested compiler product names them.
    state.program.roots = state
        .program
        .steps
        .iter()
        .flat_map(|step| step.outputs.keys().map(|output| produced_ref(&step.id, output)))
        .collect();
    state.program.semantic_roots.insert(STAGE.into(), vec![final_provider]);
    crate::source_built_recipe::validate_source_recipe(&state.program)?;
    let index = serde_json::json!({
        "schema": "mantle-rust-source-expansion-v1",
        "recipe_path": RECIPE_MEMBER,
        "route_path": PACKAGED_ROUTE_PATH,
        "archives": archives,
        "stages": state.stages,
    });
    state.files.insert(
        RECIPE_MEMBER.into(),
        serde_json::to_string(&state.program).map_err(|failure| error(failure.to_string()))?,
    );
    state
        .files
        .insert(INDEX_MEMBER.into(), serde_json::to_string(&index).map_err(|failure| error(failure.to_string()))?);
    let exports = state
        .program
        .exports
        .into_iter()
        .map(|(name, reference)| (format!("{STAGE}:{name}"), reference))
        .collect();
    Ok(crate::source_built_program_authoring::AuthoredPrograms {
        files: state.files,
        exports,
    })
}

/// Expand the complete selected route into immutable source-owned leaf recipes.
/// Reservations are authenticated policy, not predicted successful outcomes.
pub(crate) fn author(
    request: &crate::source_built_program_authoring::AuthoringRequest<'_>,
    reservations: &crate::source_built_program_authoring::ContinuationReservationPolicy,
) -> Result<crate::source_built_program_authoring::AuthoredPrograms, RunError> {
    let route = source_route(request.source_roots)?;
    let files = source_files(request)?;
    let archives = resolve_route_archives(request, &route)?;
    let cmake_phase = request
        .predecessor_exports
        .get("full-source-native-provider:host.cmake-phase")
        .ok_or_else(|| error("missing original source-built CMake phase executable"))?
        .clone();
    let cmake_phase_root = request
        .predecessor_exports
        .get("full-source-native-provider:host.cmake-phase-root")
        .ok_or_else(|| error("missing original source-built CMake installed context"))?
        .clone();
    let stage_plans = route.stages.clone();
    let mut state = AuthorState {
        request,
        reservations,
        route,
        program: SourceRecipe {
            schema: crate::source_built_recipe::SCHEMA.into(),
            stage_id: STAGE.into(),
            preparation: RecipePreparation {
                tool: "original-rust-provider-source-author".into(),
                provenance: ROUTE_SOURCE_PATH.into(),
            },
            steps: Vec::new(),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: Vec::new(),
        },
        files,
        stages: BTreeMap::new(),
        tools: None,
        native_helper: None,
        previous: BTreeMap::new(),
        previous_provider: None,
        native_context: BTreeMap::new(),
        cmake_phase,
        cmake_phase_root,
    };
    for (stage_index, stage) in stage_plans.iter().enumerate() {
        author_single_stage(&mut state, stage_index, stage, &archives)?;
    }
    finalize_authored_program(state, archives)
}
