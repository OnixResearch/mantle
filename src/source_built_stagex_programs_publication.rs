//! Producer-preserving normalization and the original eight provider launches.
use super::*;
const STAGE: &str = "stagex-provider-publication";
const MEMBER: &str = "stagex-provider-publication.json";
const FILE_MAX: u64 = 64 * 1024 * 1024;
struct Publication {
    recipe: SourceRecipe,
}
struct ExecSpec<'a> {
    id: &'a str,
    executable: ArtifactRef,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    outputs: BTreeMap<String, RecipeOutput>,
    status: i32,
}
impl Publication {
    fn push(&mut self, step: RecipeStep) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        if self.recipe.steps.iter().any(|s| s.id == step.id) {
            return Err(error("duplicate publication leaf"));
        }
        let refs = step
            .outputs
            .keys()
            .map(|id| {
                (id.clone(), ArtifactRef::Produced {
                    action_id: format!("{STAGE}/{}", step.id),
                    output_id: id.clone(),
                })
            })
            .collect();
        self.recipe.steps.push(step);
        Ok(refs)
    }
    fn exec(&mut self, mut spec: ExecSpec<'_>) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
        spec.inputs.insert("executable".into(), spec.executable);
        spec.outputs.insert("stdout".into(), bounded(ArtifactKind::Text, FILE_MAX));
        spec.outputs.insert("stderr".into(), bounded(ArtifactKind::Text, FILE_MAX));
        spec.outputs.insert("exit-status".into(), bounded(ArtifactKind::Text, 4));
        self.push(RecipeStep {
            id: spec.id.into(),
            inputs: spec.inputs,
            outputs: spec.outputs,
            operation: RecipeOperation::Exec {
                invocation_input: None,
                command_state: None,
                merge_stderr: false,
                executable_input: "executable".into(),
                arguments: spec.arguments,
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                cwd_input: None,
                cwd_output: None,
                stdin_input: None,
                exit_policy: RecipeExitPolicy::Exact { code: spec.status },
                output_seeds: BTreeMap::new(),
                guard: None,
            },
        })
    }
    fn export(&mut self, name: &str, reference: ArtifactRef) {
        self.recipe.exports.insert(name.into(), reference);
    }
}
fn prefixed(prefix: &str, name: &str, path: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: prefix.into() }, WordPart::Input {
            name: name.into(),
            path: path.into(),
        }],
    }
}
fn compile_args(source: &str, destination: &str) -> Vec<RecipeWord> {
    vec![
        prefixed("-B", "runtime", ""),
        literal("-nostdinc"),
        prefixed("-I", "runtime", "include"),
        prefixed("-I", "headers", ""),
        literal("-nostdlib"),
        literal("-static"),
        input("libraries", "crt1.o"),
        input("libraries", "crti.o"),
        input(source, ""),
        input("libraries", "libc.a"),
        input("runtime", "libtcc1.a"),
        input("libraries", "crtn.o"),
        literal("-o"),
        output(destination, ""),
    ]
}
fn compiler_inputs(b: &TransitionBuilder) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    Ok(BTreeMap::from([
        ("runtime".into(), b.artifact("publication-tcc-runtime")?),
        ("headers".into(), b.artifact("publication-musl-headers")?),
        ("libraries".into(), b.artifact("publication-musl-libraries")?),
    ]))
}
struct PublicationContext {
    helper: ArtifactRef,
    transition: ArtifactRef,
    disk_bytes_max: u64,
    is_binutils_admitted: bool,
}
struct PublishedPayload {
    payload: BTreeMap<String, ArtifactRef>,
    tool_exports: BTreeMap<String, ArtifactRef>,
    local_trees: BTreeMap<String, ArtifactRef>,
}
struct AssembledTreeSpec<'a> {
    step_id: &'a str,
    output_name: &'a str,
    input_prefix: &'a str,
    disk_bytes_max: u64,
}
fn build_normalization_helper(b: &mut TransitionBuilder, p: &mut Publication) -> Result<ArtifactRef, RunError> {
    let tcc = b.artifact("tcc-musl-v2")?;
    let mut inputs = compiler_inputs(b)?;
    inputs.insert("source.c".into(), b.helper_source());
    let refs = p.exec(ExecSpec {
        id: "build-normalization-helper",
        executable: tcc,
        inputs,
        arguments: compile_args("source.c", "helper"),
        outputs: BTreeMap::from([("helper".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
        status: 0,
    })?;
    Ok(refs["helper"].clone())
}
type PublishedToolMaps = (BTreeMap<String, ArtifactRef>, BTreeMap<String, ArtifactRef>);

fn publish_tools(
    b: &mut TransitionBuilder,
    p: &mut Publication,
    ctx: &PublicationContext,
) -> Result<PublishedToolMaps, RunError> {
    const MAX_PUBLICATION_TOOLS: usize = 256;
    let mut payload = BTreeMap::<String, ArtifactRef>::new();
    let mut tool_exports = BTreeMap::new();
    let mut tools = Vec::with_capacity(3 + crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS.len());
    tools.extend([
        ("tcc".to_string(), "tcc-musl-v2".to_string()),
        ("tcc-selfhost".into(), "tcc-musl-selfhost".into()),
        ("tcc-0.9.26".into(), "tinycc-0.9.26".into()),
    ]);
    if ctx.is_binutils_admitted {
        tools.extend(
            crate::stagex_binutils::BINUTILS_REQUIRED_TOOLS
                .iter()
                .map(|(tool, _)| (tool.to_string(), format!("binutils-installed-{tool}"))),
        );
    }
    for (role, original) in tools {
        if tool_exports.len() >= MAX_PUBLICATION_TOOLS {
            return Err(error("publication tool export count exceeds bound"));
        }
        if payload.len() >= MAX_PUBLICATION_TOOLS {
            return Err(error("publication payload count exceeds bound"));
        }
        let source = b.artifact(&original)?;
        // Compare against the actual canonical transition member before copying:
        // tree ancestry is consumed, not merely declared as an unused label.
        let refs = p.exec(ExecSpec {
            id: &format!("publish-{role}"),
            executable: ctx.helper.clone(),
            inputs: BTreeMap::from([("source".into(), source), ("transition".into(), ctx.transition.clone())]),
            arguments: vec![
                literal("copy-checked"),
                input("source", ""),
                output("tool", ""),
                input("transition", &format!("original/{original}")),
            ],
            outputs: BTreeMap::from([("tool".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
            status: 0,
        })?;
        p.export(&role, refs["tool"].clone());
        tool_exports.insert(role.clone(), refs["tool"].clone());
        let suffix = if role == "tcc-0.9.26" { "tcc-0.9.26" } else { &role };
        payload.insert(format!("bin/x86_64-linux-musl-{suffix}"), refs["tool"].clone());
    }
    Ok((payload, tool_exports))
}
fn publish_trees(
    b: &mut TransitionBuilder,
    p: &mut Publication,
    ctx: &PublicationContext,
    payload: &mut BTreeMap<String, ArtifactRef>,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    const MAX_PUBLICATION_TREES: usize = 256;
    let mut trees = Vec::with_capacity(6);
    trees.extend([
        ("musl.headers", "publication-musl-headers", "x86_64-linux-musl/include"),
        ("musl.libraries", "publication-musl-libraries", "x86_64-linux-musl/lib"),
        ("tcc.runtime", "publication-tcc-runtime", "lib/tcc"),
        ("tcc.source", "publication-tcc-source", "share/mantle-stagex/tcc-source-patched"),
    ]);
    if ctx.is_binutils_admitted {
        trees.extend([
            ("binutils.headers", "publication-binutils-headers", "x86_64-linux-musl/include-binutils"),
            ("binutils.ldscripts", "publication-binutils-ldscripts", "x86_64-linux-musl/lib/ldscripts"),
        ]);
    }
    let mut local_trees = BTreeMap::new();
    for (role, original, path) in trees {
        if payload.len() >= MAX_PUBLICATION_TREES {
            return Err(error("publication payload count exceeds bound"));
        }
        if local_trees.len() >= MAX_PUBLICATION_TREES {
            return Err(error("publication tree count exceeds bound"));
        }
        let refs = p.exec(ExecSpec {
            id: &format!("publish-{}", role.replace('.', "-")),
            executable: ctx.helper.clone(),
            inputs: BTreeMap::from([("source".into(), b.artifact(original)?)]),
            arguments: vec![literal("tree"), input("source", ""), output("tree", "")],
            outputs: BTreeMap::from([("tree".into(), bounded(ArtifactKind::Tree, ctx.disk_bytes_max))]),
            status: 0,
        })?;
        p.export(role, refs["tree"].clone());
        payload.insert(path.into(), refs["tree"].clone());
        local_trees.insert(role.to_string(), refs["tree"].clone());
    }
    Ok(local_trees)
}
fn transform_runtime_source(
    b: &mut TransitionBuilder,
    p: &mut Publication,
    ctx: &PublicationContext,
) -> Result<ArtifactRef, RunError> {
    let (upstream, bounded_source) = crate::stagex_provider::publication_runtime_source_replacement();
    let original_definition = b.authored("helpers/provider-runtime-upstream.txt", upstream.into())?;
    let replacement_definition = b.authored("helpers/provider-runtime-bounded.txt", bounded_source.into())?;
    let refs = p.exec(ExecSpec {
        id: "transform-runtime-source",
        executable: ctx.helper.clone(),
        inputs: BTreeMap::from([
            ("source".into(), b.artifact("publication-tcc-runtime-source")?),
            ("upstream".into(), original_definition),
            ("bounded".into(), replacement_definition),
        ]),
        arguments: vec![
            literal("replace-files-absent"),
            input("source", ""),
            output("source", ""),
            input("upstream", ""),
            input("bounded", ""),
            literal("1"),
        ],
        outputs: BTreeMap::from([("source".into(), bounded(ArtifactKind::Text, FILE_MAX))]),
        status: 0,
    })?;
    Ok(refs["source"].clone())
}
fn build_runtime_supplement(
    b: &mut TransitionBuilder,
    p: &mut Publication,
    ctx: &PublicationContext,
    tcc: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let transformed = transform_runtime_source(b, p, ctx)?;
    // The original runtime supplement compile remains an independently executed
    // tool command; its object is not a literal or a source bundle member.
    let runtime_object = p.exec(ExecSpec {
        id: "runtime-supplement",
        executable: tcc,
        inputs: BTreeMap::from([("source.c".into(), transformed)]),
        arguments: vec![
            literal("-c"),
            input("source.c", ""),
            literal("-o"),
            output("object", ""),
        ],
        outputs: BTreeMap::from([("object".into(), bounded(ArtifactKind::Object, FILE_MAX))]),
        status: 0,
    })?["object"]
        .clone();
    // The canonicalizer source belongs to the binutils bundle. A StageX-only
    // publication without binutils keeps the deterministic raw supplement; the
    // object identity is still bound by its producing action.
    if ctx.is_binutils_admitted {
        Ok(p.exec(ExecSpec {
            id: "canonicalize-runtime-supplement",
            executable: b.artifact("elf-local-symbol-canonicalizer-copy")?,
            inputs: BTreeMap::from([("object".into(), runtime_object)]),
            arguments: vec![input("object", ""), output("object", "")],
            outputs: BTreeMap::from([("object".into(), bounded(ArtifactKind::Object, FILE_MAX))]),
            status: 0,
        })?["object"]
            .clone())
    } else {
        Ok(runtime_object)
    }
}
fn overlay_tcc_runtime(
    p: &mut Publication,
    ctx: &PublicationContext,
    canonical: ArtifactRef,
    published: &mut PublishedPayload,
) -> Result<(), RunError> {
    let runtime = p.exec(ExecSpec {
        id: "assemble-complete-tcc-runtime",
        executable: ctx.helper.clone(),
        inputs: BTreeMap::from([
            ("tree".into(), published.local_trees["tcc.runtime"].clone()),
            ("supplement".into(), canonical.clone()),
        ]),
        arguments: vec![
            literal("overlay"),
            input("tree", ""),
            output("tree", ""),
            literal("libtcc1-stagex-provider.o"),
            input("supplement", ""),
        ],
        outputs: BTreeMap::from([("tree".into(), bounded(ArtifactKind::Tree, ctx.disk_bytes_max))]),
        status: 0,
    })?["tree"]
        .clone();
    published.payload.insert("lib/tcc".into(), runtime.clone());
    published.local_trees.insert("tcc.runtime".into(), runtime.clone());
    p.export("tcc.runtime", runtime);
    p.export("tcc.runtime-supplement", canonical);
    Ok(())
}
fn load_smoke_sources(b: &mut TransitionBuilder) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    const MAX_SMOKE_SOURCES: usize = 64;
    let mut smoke_sources = BTreeMap::new();
    for (name, bytes) in crate::stagex_provider::publication_validation_sources() {
        if smoke_sources.len() >= MAX_SMOKE_SOURCES {
            return Err(error("publication smoke source count exceeds bound"));
        }
        let text = std::str::from_utf8(bytes).map_err(|e| error(e.to_string()))?.to_string();
        smoke_sources.insert(name.to_string(), b.authored(&format!("validation/{name}"), text)?);
    }
    Ok(smoke_sources)
}
fn run_tcc_validation(
    p: &mut Publication,
    published: &PublishedPayload,
    smoke_sources: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let inputs = BTreeMap::from([
        ("runtime".into(), published.local_trees["tcc.runtime"].clone()),
        ("headers".into(), published.local_trees["musl.headers"].clone()),
        ("libraries".into(), published.local_trees["musl.libraries"].clone()),
        ("source.c".into(), smoke_sources["positive.c"].clone()),
    ]);
    let positive = p.exec(ExecSpec {
        id: "tcc-positive",
        executable: published.tool_exports["tcc"].clone(),
        inputs,
        arguments: compile_args("source.c", "positive"),
        outputs: BTreeMap::from([("positive".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
        status: 0,
    })?["positive"]
        .clone();
    p.exec(ExecSpec {
        id: "tcc-execution",
        executable: positive,
        inputs: BTreeMap::new(),
        arguments: Vec::new(),
        outputs: BTreeMap::new(),
        status: 42,
    })?;
    // Keep the original missing-file negative case, not a substitute malformed
    // source. /work is fresh and contains no missing-source.c or negative.o.
    p.exec(ExecSpec {
        id: "tcc-negative",
        executable: published.tool_exports["tcc"].clone(),
        inputs: BTreeMap::new(),
        arguments: vec![
            literal("-c"),
            literal("missing-source.c"),
            literal("-o"),
            literal("negative.o"),
        ],
        outputs: BTreeMap::new(),
        status: 1,
    })?;
    Ok(())
}
fn run_binutils_validation(
    p: &mut Publication,
    tool_exports: &BTreeMap<String, ArtifactRef>,
    smoke_sources: &BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let object = p.exec(ExecSpec {
        id: "as-positive",
        executable: tool_exports["as"].clone(),
        inputs: BTreeMap::from([("source".into(), smoke_sources["positive.s"].clone())]),
        arguments: vec![input("source", ""), literal("-o"), output("object", "")],
        outputs: BTreeMap::from([("object".into(), bounded(ArtifactKind::Object, FILE_MAX))]),
        status: 0,
    })?["object"]
        .clone();
    let binary = p.exec(ExecSpec {
        id: "ld-positive",
        executable: tool_exports["ld"].clone(),
        inputs: BTreeMap::from([("object".into(), object)]),
        arguments: vec![input("object", ""), literal("-o"), output("positive", "")],
        outputs: BTreeMap::from([("positive".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
        status: 0,
    })?["positive"]
        .clone();
    p.exec(ExecSpec {
        id: "as-negative",
        executable: tool_exports["as"].clone(),
        inputs: BTreeMap::from([("source".into(), smoke_sources["negative.s"].clone())]),
        arguments: vec![input("source", ""), literal("-o"), literal("negative-as.o")],
        outputs: BTreeMap::new(),
        status: 1,
    })?;
    p.exec(ExecSpec {
        id: "positive-execution",
        executable: binary,
        inputs: BTreeMap::new(),
        arguments: Vec::new(),
        outputs: BTreeMap::new(),
        status: 42,
    })?;
    Ok(())
}
fn push_assembled_tree(
    p: &mut Publication,
    spec: AssembledTreeSpec<'_>,
    payload: BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    let entries = payload
        .keys()
        .enumerate()
        .map(|(i, path)| (path.clone(), format!("{}-{i}", spec.input_prefix)))
        .collect();
    let inputs = payload
        .into_values()
        .enumerate()
        .map(|(i, reference)| (format!("{}-{i}", spec.input_prefix), reference))
        .collect();
    let refs = p.push(RecipeStep {
        id: spec.step_id.into(),
        inputs,
        outputs: BTreeMap::from([(spec.output_name.into(), bounded(ArtifactKind::Tree, spec.disk_bytes_max))]),
        operation: RecipeOperation::AssembleTree {
            output: spec.output_name.into(),
            entries,
        },
    })?;
    p.export(spec.output_name, refs[spec.output_name].clone());
    Ok(())
}
fn assemble_provider_trees(
    b: &mut TransitionBuilder,
    p: &mut Publication,
    ctx: &PublicationContext,
    payload: BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    const MAX_PHASE_PAYLOAD: usize = 512;
    // Source-controller consumers need the genuine writer/Make variants, while
    // the normalized provider above remains the unchanged raw tool authority.
    let mut phase_payload = payload.clone();
    push_assembled_tree(
        p,
        AssembledTreeSpec {
            step_id: "canonical-provider",
            output_name: "stagex-provider",
            input_prefix: "payload",
            disk_bytes_max: ctx.disk_bytes_max,
        },
        payload,
    )?;
    let mut phase_tools = Vec::with_capacity(3);
    phase_tools.push(("tcc", "phase-tool:tcc-musl-v2", "bin/x86_64-linux-musl-tcc"));
    if ctx.is_binutils_admitted {
        phase_tools.push(("ld", "phase-tool:binutils-ld", "bin/x86_64-linux-musl-ld"));
    }
    phase_tools.push(("make", "phase-tool:make-3.82", "make-stage/runtime/output/bin/make"));
    for (role, original, path) in phase_tools {
        if phase_payload.len() >= MAX_PHASE_PAYLOAD {
            return Err(error("phase payload count exceeds bound"));
        }
        let value = p.exec(ExecSpec {
            id: &format!("publish-phase-{role}"),
            executable: ctx.helper.clone(),
            inputs: BTreeMap::from([
                ("source".into(), b.artifact(original)?),
                ("transition".into(), ctx.transition.clone()),
            ]),
            arguments: vec![
                literal("copy-checked"),
                input("source", ""),
                output("tool", ""),
                input("transition", &format!("original/{original}")),
            ],
            outputs: BTreeMap::from([("tool".into(), bounded(ArtifactKind::Executable, FILE_MAX))]),
            status: 0,
        })?["tool"]
            .clone();
        phase_payload.insert(path.into(), value);
    }
    push_assembled_tree(
        p,
        AssembledTreeSpec {
            step_id: "canonical-phase-runtime",
            output_name: "phase-runtime",
            input_prefix: "phase",
            disk_bytes_max: ctx.disk_bytes_max,
        },
        phase_payload,
    )
}
fn finalize_publication(
    b: &mut TransitionBuilder,
    mut p: Publication,
    is_binutils_admitted: bool,
    exports: &mut BTreeMap<String, ArtifactRef>,
) -> Result<(), RunError> {
    // All eight launches and their actual status/stream artifacts remain roots,
    // including negative commands whose expected behavior creates no object.
    p.recipe.roots = p
        .recipe
        .steps
        .iter()
        .flat_map(|step| {
            step.outputs.keys().map(|output| ArtifactRef::Produced {
                action_id: format!("{STAGE}/{}", step.id),
                output_id: output.clone(),
            })
        })
        .collect();
    recipe::validate_source_recipe(&p.recipe)?;
    // Only launches this expansion actually authored may be claimed; the
    // binutils smoke and execution launches exist only when that source is
    // admitted by the active transition lineage.
    let validation_commands = crate::stagex_provider::provider_validation_launches()
        .into_iter()
        .filter(|(id, _)| p.recipe.steps.iter().any(|step| step.id == *id))
        .map(|(id, _)| (id, id))
        .collect::<BTreeMap<_, _>>();
    let index = serde_json::json!({
        "schema": INDEX_SCHEMA,
        "recipe_member": MEMBER,
        "binutils_admitted": is_binutils_admitted,
        "validation_commands": validation_commands,
    });
    b.files.insert(
        format!("{MEMBER}.expansion.json"),
        serde_json::to_string_pretty(&index).map_err(|e| error(e.to_string()))?,
    );
    b.files
        .insert(MEMBER.into(), serde_json::to_string_pretty(&p.recipe).map_err(|e| error(e.to_string()))?);
    exports.extend(p.recipe.exports.into_iter().map(|(name, reference)| (format!("{STAGE}:{name}"), reference)));
    Ok(())
}
pub(super) fn extend(
    b: &mut TransitionBuilder,
    request: &AuthoringRequest<'_>,
    exports: &mut BTreeMap<String, ArtifactRef>,
    binutils_admitted: bool,
) -> Result<(), RunError> {
    let mut p = Publication { recipe: program(STAGE) };
    let helper = build_normalization_helper(b, &mut p)?;
    let transition = b
        .recipe
        .exports
        .get(TRANSITION)
        .cloned()
        .ok_or_else(|| error("missing canonical transition export"))?;
    let ctx = PublicationContext {
        helper,
        transition,
        disk_bytes_max: request.proof.resource_bounds.disk_bytes_max,
        is_binutils_admitted: binutils_admitted,
    };
    let (mut payload, tool_exports) = publish_tools(b, &mut p, &ctx)?;
    let local_trees = publish_trees(b, &mut p, &ctx, &mut payload)?;
    let mut published = PublishedPayload {
        payload,
        tool_exports,
        local_trees,
    };
    let canonical = build_runtime_supplement(b, &mut p, &ctx, published.tool_exports["tcc"].clone())?;
    overlay_tcc_runtime(&mut p, &ctx, canonical, &mut published)?;
    let smoke_sources = load_smoke_sources(b)?;
    run_tcc_validation(&mut p, &published, &smoke_sources)?;
    if ctx.is_binutils_admitted {
        run_binutils_validation(&mut p, &published.tool_exports, &smoke_sources)?;
    }
    assemble_provider_trees(b, &mut p, &ctx, published.payload)?;
    finalize_publication(b, p, ctx.is_binutils_admitted, exports)
}
