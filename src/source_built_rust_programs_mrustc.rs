//! Individual native leaves for the authenticated mrustc 0.12 source route.
//!
//! Preparation reads only original archives. Makefiles select objects and flags;
//! make itself is never an executable action. GCC executes only its specs query,
//! with compilation, assembly, archives and post-link operations kept distinct.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read;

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
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePreparation;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::WordPart;
use crate::source_built_recipe::relative;

const STAGE: &str = "full-source-rust-provider";
const PREFIX: &str = "rust-mrustc";
const TOP: &str = "mrustc-0.12.0";
const GCC_VERSION: &str = "10.5.0";
const GCC_TARGET: &str = "x86_64-unknown-linux-musl";
const BYTES_MAX: u64 = 2 * 1024 * 1024 * 1024;
const MAKE_BYTES_MAX: u64 = 1024 * 1024;
const MAX_ARCHIVE_MEMBERS: usize = 65_536;
const MAX_MAKEFILES: usize = 16;
const MAX_OBJECT_INVENTORY: usize = 4_096;
const MAX_MAKE_FLAGS: usize = 1_024;
const MAX_TOOL_INPUTS: usize = 64;
const MAX_ARCHIVE_OBJECTS: usize = 4_096;
const MAX_PCHS: usize = 32;
const MAX_BUILD_BATCHES: usize = 16;

pub(crate) use super::patches::Fragment;

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("mrustc source authoring: {}", message.into()))
}
fn lit(text: impl Into<String>) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Literal { text: text.into() }],
    }
}
fn input(name: &str, path: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Input {
            name: name.into(),
            path: path.into(),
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
fn output(name: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::Output {
            name: name.into(),
            path: String::new(),
        }],
    }
}
fn product(id: &str, name: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{STAGE}/{id}"),
        output_id: name.into(),
    }
}
fn produced(reference: &ArtifactRef) -> Result<(), RunError> {
    if matches!(reference, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("executable and native data references must have exact producers"))
    }
}
fn outputs(name: &str, kind: ArtifactKind) -> BTreeMap<String, RecipeOutput> {
    BTreeMap::from([
        (name.into(), RecipeOutput {
            kind,
            bytes_max: BYTES_MAX,
        }),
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
fn predecessor(request: &AuthoringRequest<'_>, role: &str) -> Result<ArtifactRef, RunError> {
    let reference = request
        .predecessor_exports
        .get(&format!("full-source-native-provider:{role}"))
        .ok_or_else(|| error(format!("missing exact native constituent {role}")))?
        .clone();
    produced(&reference)?;
    Ok(reference)
}

fn makefiles(request: &AuthoringRequest<'_>) -> Result<BTreeMap<String, String>, RunError> {
    let path = crate::source_built_rust_programs::source_archive(request.source_roots, "mrustc-0.12.0")?;
    let file = std::fs::File::open(path).map_err(|e| error(e.to_string()))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let wanted = ["Makefile", "tools/common/Makefile", "tools/minicargo/Makefile"];
    let mut files = BTreeMap::new();
    let mut source_members = BTreeSet::new();
    for entry in archive.entries().map_err(|e| error(e.to_string()))? {
        let mut entry = entry.map_err(|e| error(e.to_string()))?;
        let path = entry.path().map_err(|e| error(e.to_string()))?.into_owned();
        let path = path.to_str().ok_or_else(|| error("non-UTF8 archive member"))?;
        let Some(member) = path.strip_prefix(&format!("{TOP}/")) else {
            continue;
        };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        relative(member, false)?;
        if source_members.len() >= MAX_ARCHIVE_MEMBERS {
            return Err(error("original archive member limit exceeded"));
        }
        if !source_members.insert(member.to_string()) {
            return Err(error("duplicate original archive member"));
        }
        if wanted.contains(&member) {
            if entry.size() > MAKE_BYTES_MAX {
                return Err(error("original Makefile exceeds read bound"));
            }
            if files.len() >= MAX_MAKEFILES {
                return Err(error("original Makefile limit exceeded"));
            }
            let mut text = String::new();
            entry.read_to_string(&mut text).map_err(|e| error(e.to_string()))?;
            files.insert(member.to_string(), text);
        }
    }
    for member in wanted {
        if !files.contains_key(member) {
            return Err(error(format!("missing original {member}")));
        }
    }
    for (makefile, variable, directory) in [
        ("Makefile", "OBJ", "src"),
        ("tools/common/Makefile", "OBJS", "tools/common"),
        ("tools/minicargo/Makefile", "OBJS", "tools/minicargo"),
    ] {
        for object in object_inventory(&files[makefile], variable)? {
            let source =
                format!("{directory}/{}.cpp", object.strip_suffix(".o").ok_or_else(|| error("non-object member"))?);
            if !source_members.contains(&source) {
                return Err(error(format!("Makefile selects absent original source {source}")));
            }
        }
    }
    Ok(files)
}

/// These pinned Makefiles spell the complete inventory with simple assignments,
/// then perform exactly one directory-prefix transformation. Reject a changed
/// expression rather than treating an unevaluated make expression as a source.
fn object_inventory(text: &str, variable: &str) -> Result<Vec<String>, RunError> {
    let mut result = Vec::with_capacity(64);
    let mut is_prefixed = false;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(variable).and_then(|tail| tail.strip_prefix(' ')) else {
            continue;
        };
        let Some((operator, value)) = rest.split_once(' ') else {
            continue;
        };
        if !["=", ":=", "+="].contains(&operator) {
            continue;
        }
        if value.contains("$(") {
            let expected = if variable == "OBJ" {
                "$(addprefix $(OBJDIR),$(OBJ))"
            } else {
                "$(OBJS:%=$(OBJDIR)%)"
            };
            if value != expected || is_prefixed || result.is_empty() {
                return Err(error("unrecognized object-inventory expression"));
            }
            is_prefixed = true;
            continue;
        }
        if is_prefixed {
            return Err(error("object assignment after directory transformation"));
        }
        if operator != "+=" {
            result.clear();
        }
        for object in value.split_whitespace() {
            relative(object, false)?;
            if !object.ends_with(".o") || result.iter().any(|prior| prior == object) {
                return Err(error("invalid or repeated original object"));
            }
            if result.len() >= MAX_OBJECT_INVENTORY {
                return Err(error("original object inventory limit exceeded"));
            }
            result.push(object.to_string());
        }
    }
    if result.is_empty() || !is_prefixed {
        return Err(error("incomplete original object inventory"));
    }
    Ok(result)
}

/// Evaluate the selected ordinary assignment lines, excluding the optional
/// profiling branch. Main/common CXXFLAGS are command-line overrides in the
/// original source owner; minicargo's separate make uses its own assignments.
fn flags(text: &str, variable: &str) -> Result<Vec<String>, RunError> {
    let mut result = Vec::with_capacity(32);
    let mut is_profiling = false;
    for line in text.lines() {
        if line == "ifneq ($(GPROF),)" {
            is_profiling = true;
            continue;
        }
        if is_profiling {
            if line == "endif" {
                is_profiling = false;
            }
            continue;
        }
        let Some(rest) = line.strip_prefix(&format!("{variable} ")) else {
            continue;
        };
        let Some((operator, value)) = rest.split_once(' ') else {
            continue;
        };
        if !["=", ":=", "+="].contains(&operator) {
            continue;
        }
        if operator != "+=" {
            result.clear();
        }
        for word in value.split_whitespace() {
            if word == format!("$({variable}_EXTRA)") {
                continue;
            }
            if word.contains('$') {
                return Err(error(format!("unresolved original {variable} flag {word}")));
            }
            if result.len() >= MAX_MAKE_FLAGS {
                return Err(error("original Makefile flag limit exceeded"));
            }
            result.push(word.to_string());
        }
    }
    Ok(result)
}

struct Tools {
    inputs: BTreeMap<String, ArtifactRef>,
    original_prefixes: BTreeMap<String, String>,
    driver: ArtifactRef,
    splitter: ArtifactRef,
    cc1plus: ArtifactRef,
    assembler: ArtifactRef,
    linker: ArtifactRef,
    collect2: ArtifactRef,
    archiver: ArtifactRef,
    objcopy: ArtifactRef,
    strip: ArtifactRef,
}
fn assemble_phase_tools(
    program: &mut SourceRecipe,
    cc1plus: &ArtifactRef,
    assembler: &ArtifactRef,
    linker: &ArtifactRef,
    collect2: &ArtifactRef,
) -> ArtifactRef {
    let id = format!("{PREFIX}.phase-tools");
    program.steps.push(RecipeStep {
        id: id.clone(),
        inputs: BTreeMap::from([
            ("cc1plus".into(), cc1plus.clone()),
            ("as".into(), assembler.clone()),
            ("ld".into(), linker.clone()),
            ("collect2".into(), collect2.clone()),
        ]),
        outputs: BTreeMap::from([("tree".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([
                ("cc1plus".into(), "cc1plus".into()),
                ("as".into(), "as".into()),
                ("ld".into(), "ld".into()),
                ("collect2".into(), "collect2".into()),
            ]),
        },
    });
    product(&id, "tree")
}

fn collect_tool_inputs(
    request: &AuthoringRequest<'_>,
    phase_tools: ArtifactRef,
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let mut inputs = BTreeMap::new();
    for role in [
        "native.provider",
        "native.sysroot",
        "linux.headers",
        "native.libc",
        "native.libgcc",
        "native.libgcc-eh",
        "native.libstdcxx",
        "host.cmake-root",
    ] {
        if inputs.len() >= MAX_TOOL_INPUTS {
            return Err(error("mrustc tool input limit exceeded"));
        }
        inputs.insert(role.replace('.', "-"), predecessor(request, role)?);
    }
    inputs.insert("phase-tools".into(), phase_tools);
    Ok(inputs)
}

impl Tools {
    fn new(request: &AuthoringRequest<'_>, program: &mut SourceRecipe) -> Result<Self, RunError> {
        let driver = predecessor(request, "native.gxx")?;
        let splitter = predecessor(request, "native.gcc-splitter")?;
        let cc1plus = predecessor(request, "native.cc1plus")?;
        let assembler = predecessor(request, "native.as")?;
        let linker = predecessor(request, "native.ld")?;
        let collect2 = predecessor(request, "native.collect2-query")?;
        let archiver = predecessor(request, "native.ar")?;
        let objcopy = predecessor(request, "native.objcopy")?;
        let strip = predecessor(request, "native.strip")?;
        let phase_tools = assemble_phase_tools(program, &cc1plus, &assembler, &linker, &collect2);
        let inputs = collect_tool_inputs(request, phase_tools)?;
        let prefixes = crate::source_built_native_programs::logical_prefixes(request)?;
        let original_prefixes = BTreeMap::from([
            (prefixes.provider, "/inputs/native-provider".into()),
            (prefixes.gcc, "/inputs/native-provider".into()),
            (prefixes.musl, "/inputs/native-sysroot/x86_64-linux-musl".into()),
            (prefixes.binutils, "/inputs/native-provider".into()),
        ]);
        Ok(Self {
            inputs,
            original_prefixes,
            driver,
            splitter,
            cc1plus,
            assembler,
            linker,
            collect2,
            archiver,
            objcopy,
            strip,
        })
    }
    fn arguments(&self) -> Vec<RecipeWord> {
        // Rebind the original GCC installation and its normalized musl sysroot.
        // These are search roots, not a replacement compiler or linker flag table.
        vec![
            attached("-B", "phase-tools", ""),
            attached("-B", "native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}")),
            attached("--sysroot=", "native-sysroot", "x86_64-linux-musl"),
            attached("-Wl,-dynamic-linker,", "native-sysroot", "x86_64-linux-musl/lib/ld-musl-x86_64.so.1"),
            attached("-Wl,-rpath,", "native-sysroot", "x86_64-linux-musl/lib"),
            lit("-isystem"),
            input("native-provider", &format!("include/c++/{GCC_VERSION}")),
            lit("-isystem"),
            input("native-provider", &format!("include/c++/{GCC_VERSION}/{GCC_TARGET}")),
            lit("-isystem"),
            input("native-provider", &format!("include/c++/{GCC_VERSION}/backward")),
            lit("-isystem"),
            input("native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}/include")),
            attached("-L", "native-provider", &format!("lib/gcc/{GCC_TARGET}/{GCC_VERSION}")),
        ]
    }
    fn environment(&self) -> BTreeMap<String, RecipeWord> {
        // Source semantics of seed-full.ncl write_compiler_wrapper, rebound
        // to declared inputs rather than running its shell/driver wrapper.
        BTreeMap::from([
            ("COMPILER_PATH".into(), input("phase-tools", "")),
            ("MANTLE_GCC_ASSEMBLER".into(), input("phase-tools", "as")),
            ("MANTLE_GCC_LINKER".into(), input("phase-tools", "ld")),
            ("MANTLE_GCC_LINK_LIBC".into(), input("native-sysroot", "x86_64-linux-musl/lib/libc.so")),
            ("MANTLE_GCC_LINK_LIBM".into(), input("native-sysroot", "x86_64-linux-musl/lib/libc.so")),
            ("MANTLE_GCC_LINK_LIBGCC".into(), input("native-sysroot", "x86_64-linux-musl/lib/libgcc.a")),
            ("MANTLE_GCC_LINK_LIBGCC_EH".into(), input("native-sysroot", "x86_64-linux-musl/lib/libgcc_eh.a")),
            ("MANTLE_GCC_LINK_LIBGCC_S".into(), input("native-sysroot", "x86_64-linux-musl/lib/libgcc_s.so.1")),
            ("MANTLE_GCC_LINK_CRT".into(), input("native-sysroot", "x86_64-linux-musl/lib")),
        ])
    }
    fn mappings(&self, inputs: &BTreeMap<String, ArtifactRef>) -> BTreeMap<String, String> {
        let mut map = self.original_prefixes.clone();
        map.extend(inputs.keys().map(|name| {
            let path = format!("/inputs/{name}");
            (path.clone(), path)
        }));
        map
    }
}

struct ExecRequest<'a> {
    id: &'a str,
    tool: ArtifactRef,
    inputs: BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
    output_name: &'a str,
    kind: ArtifactKind,
}

fn exec(program: &mut SourceRecipe, req: ExecRequest<'_>) -> ArtifactRef {
    let mut inputs = req.inputs;
    inputs.insert("tool".into(), req.tool);
    program.steps.push(RecipeStep {
        id: req.id.into(),
        inputs,
        outputs: outputs(req.output_name, req.kind),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            merge_stderr: false,
            executable_input: "tool".into(),
            arguments: req.arguments,
            environment: BTreeMap::new(),
            guard: None,
            runtime_mounts: BTreeMap::new(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            command_state: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    product(req.id, req.output_name)
}

fn include_flags(words: &[String], directory: &str) -> Result<Vec<RecipeWord>, RunError> {
    let mut result = Vec::with_capacity(words.len());
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if result.len() >= MAX_MAKE_FLAGS {
            return Err(error("original include flag limit exceeded"));
        }
        if word == "-I" {
            let path = words.next().ok_or_else(|| error("missing original include operand"))?;
            let path = match path.trim_end_matches('/') {
                "../common" => "tools/common".to_string(),
                path if directory.is_empty() => path.to_string(),
                path => format!("{directory}/{path}"),
            };
            relative(&path, false)?;
            result.extend([lit("-I"), input("source", &format!("{TOP}/{path}"))]);
        } else if word.contains('/') || word.contains('$') {
            return Err(error("unlowered original flag path"));
        } else {
            result.push(lit(word));
        }
    }
    Ok(result)
}

struct CompileRequest<'a> {
    source: ArtifactRef,
    id: &'a str,
    root: &'a str,
    member: &'a str,
    flags: Vec<RecipeWord>,
    is_pch: bool,
}

fn assemble_object(
    program: &mut SourceRecipe,
    tools: &Tools,
    id: &str,
    compiled: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    // Ask the original driver for the assembler options too; target defaults
    // such as --64 are selected by its authenticated specs, never guessed.
    let mut inputs = tools.inputs.clone();
    inputs.insert("assembly".into(), compiled);
    let mut arguments = tools.arguments();
    arguments.extend([
        lit("-x"),
        lit("assembler"),
        lit("-c"),
        input("assembly", ""),
        lit("-o"),
        // The mapped output token belongs to a declared Tree (the phase tool
        // tree), exactly as the C translation assembler phase expresses it; an
        // input subpath into a Text artifact is not an admissible operand.
        input("phase-tools", "mrustc-query-object"),
    ]);
    let mut map = tools.mappings(&inputs);
    map.insert("/inputs/phase-tools/mrustc-query-object".into(), "/outputs/object".into());
    let expansion = append_gcc_invocation(program, GccInvocation {
        id: format!("{id}.assemble"),
        driver: tools.driver.clone(),
        splitter: tools.splitter.clone(),
        inputs,
        arguments,
        environment: tools.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![GccPhase {
            invocation_input: None,
            merge_stderr: false,
            executable: tools.assembler.clone(),
            expected_image: input("phase-tools", "as"),
            inputs: BTreeMap::new(),
            environment: BTreeMap::new(),
            guard: None,
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            outputs: outputs("object", ArtifactKind::Object),
            path_mappings: map,
            runtime_mounts: BTreeMap::new(),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        }],
    })?;
    Ok(expansion.phase_outputs[0]["object"].clone())
}

fn compile_arguments(tools: &Tools, req: &CompileRequest<'_>) -> Vec<RecipeWord> {
    let mut arguments = tools.arguments();
    arguments.extend(req.flags.iter().cloned());
    // -S changes only the stopping point of the source's original -c rule.
    // A PCH invocation already has exactly one compiler phase and no assembler.
    if !req.is_pch {
        arguments.push(lit("-S"));
    }
    arguments.extend([
        lit("-o"),
        input("source", "mrustc-query-output"),
        input("source", &format!("{}/{}", req.root, req.member)),
        lit("-MMD"),
        lit("-MP"),
        lit("-MF"),
        input("source", "mrustc-query-dependency"),
    ]);
    arguments
}

fn compile(
    program: &mut SourceRecipe,
    tools: &Tools,
    req: CompileRequest<'_>,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let arguments = compile_arguments(tools, &req);
    let mut inputs = tools.inputs.clone();
    inputs.insert("source".into(), req.source);
    let mut map = tools.mappings(&inputs);
    map.insert("/inputs/source/mrustc-query-output".into(), "/outputs/compiled".into());
    map.insert("/inputs/source/mrustc-query-dependency".into(), "/outputs/dependencies".into());
    let kind = if req.is_pch {
        ArtifactKind::Object
    } else {
        ArtifactKind::Text
    };
    let mut phase_outputs = outputs("compiled", kind);
    phase_outputs.insert("dependencies".into(), RecipeOutput {
        kind: ArtifactKind::Text,
        bytes_max: MAKE_BYTES_MAX,
    });
    let expansion = append_gcc_invocation(program, GccInvocation {
        id: format!("{}.compile", req.id),
        driver: tools.driver.clone(),
        splitter: tools.splitter.clone(),
        inputs,
        arguments,
        environment: tools.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![GccPhase {
            invocation_input: None,
            merge_stderr: false,
            executable: tools.cc1plus.clone(),
            expected_image: input("phase-tools", "cc1plus"),
            inputs: BTreeMap::new(),
            environment: BTreeMap::new(),
            guard: None,
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            outputs: phase_outputs,
            path_mappings: map,
            runtime_mounts: BTreeMap::new(),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        }],
    })?;
    let compiled = expansion.phase_outputs[0]["compiled"].clone();
    let dependencies = expansion.phase_outputs[0]["dependencies"].clone();
    if req.is_pch {
        return Ok((compiled, dependencies));
    }
    let object = assemble_object(program, tools, req.id, compiled)?;
    Ok((object, dependencies))
}

fn archive(
    program: &mut SourceRecipe,
    tools: &Tools,
    id: &str,
    objects: &[(String, ArtifactRef)],
) -> Result<ArtifactRef, RunError> {
    let mut inputs = BTreeMap::new();
    // Use original object basenames as archive member names (ar takes basename
    // from its operand). Separate individual input names preserve that contract.
    let mut arguments = Vec::with_capacity(objects.len().saturating_add(2));
    arguments.push(lit("crs"));
    arguments.push(output("archive"));
    for (ordinal, (member, object)) in objects.iter().enumerate() {
        let name = format!("object-{ordinal}");
        // Materializing an object beneath its original basename is required:
        // the direct object artifact itself has the generic output id object.
        let tree_id = format!("{id}.member-{ordinal}");
        let basename = member.rsplit('/').next().unwrap_or(member);
        program.steps.push(RecipeStep {
            id: tree_id.clone(),
            inputs: BTreeMap::from([("object".into(), object.clone())]),
            outputs: BTreeMap::from([("tree".into(), RecipeOutput {
                kind: ArtifactKind::Tree,
                bytes_max: BYTES_MAX,
            })]),
            operation: RecipeOperation::AssembleTree {
                output: "tree".into(),
                entries: BTreeMap::from([(basename.into(), "object".into())]),
            },
        });
        if inputs.len() >= MAX_ARCHIVE_OBJECTS {
            return Err(error("archive object limit exceeded"));
        }
        inputs.insert(name.clone(), product(&tree_id, "tree"));
        arguments.push(input(&name, basename));
    }
    Ok(exec(program, ExecRequest {
        id,
        tool: tools.archiver.clone(),
        inputs,
        arguments,
        output_name: "archive",
        kind: ArtifactKind::Archive,
    }))
}

struct LinkRequest<'a> {
    id: &'a str,
    objects: &'a [(String, ArtifactRef)],
    archives: &'a [(&'a str, ArtifactRef)],
    flags: Vec<RecipeWord>,
    is_whole_archive: bool,
}

fn build_link_inputs(
    tools: &Tools,
    req: &LinkRequest<'_>,
) -> Result<(BTreeMap<String, ArtifactRef>, Vec<RecipeWord>), RunError> {
    let mut inputs = tools.inputs.clone();
    let mut arguments = tools.arguments();
    arguments.reserve(
        req.objects
            .len()
            .saturating_add(req.archives.len())
            .saturating_add(req.flags.len())
            .saturating_add(6),
    );
    arguments.extend([lit("-o"), input("phase-tools", "mrustc-query-executable")]);
    // The original mrustc rule puts LINKFLAGS before main.o, while minicargo
    // puts them after its common archive. Preserve that ordering exactly.
    if req.is_whole_archive {
        arguments.extend(req.flags.clone());
    }
    for (ordinal, (_, object)) in req.objects.iter().enumerate() {
        if inputs.len() >= MAX_ARCHIVE_OBJECTS {
            return Err(error("link object input limit exceeded"));
        }
        let name = format!("object-{ordinal}");
        inputs.insert(name.clone(), object.clone());
        arguments.push(input(&name, ""));
    }
    for (ordinal, (name, reference)) in req.archives.iter().enumerate() {
        if inputs.len() >= MAX_ARCHIVE_OBJECTS {
            return Err(error("link archive input limit exceeded"));
        }
        inputs.insert((*name).into(), reference.clone());
        if req.is_whole_archive && ordinal == 0 {
            arguments.push(lit("-Wl,--whole-archive"));
        }
        arguments.push(input(name, ""));
        if req.is_whole_archive && ordinal == 0 {
            arguments.push(lit("-Wl,--no-whole-archive"));
        }
    }
    if req.is_whole_archive {
        arguments.push(input("host-cmake-root", "lib/libz.a"));
    } else {
        arguments.extend(req.flags.clone());
    }
    Ok((inputs, arguments))
}

fn run_collect2_query(
    program: &mut SourceRecipe,
    tools: &Tools,
    id: &str,
    inputs: &BTreeMap<String, ArtifactRef>,
    arguments: Vec<RecipeWord>,
) -> Result<ArtifactRef, RunError> {
    let query_id = format!("{id}.collect2");
    let query = append_gcc_invocation(program, GccInvocation {
        id: query_id.clone(),
        driver: tools.driver.clone(),
        splitter: tools.splitter.clone(),
        inputs: inputs.clone(),
        arguments,
        environment: tools.environment(),
        runtime_mounts: BTreeMap::new(),
        cwd_input: None,
        phases: vec![GccPhase {
            invocation_input: None,
            merge_stderr: false,
            executable: tools.collect2.clone(),
            expected_image: input("phase-tools", "collect2"),
            guard: None,
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            inputs: BTreeMap::from([("query-driver-log".into(), product(&format!("{query_id}.specs"), "stderr"))]),
            environment: BTreeMap::from([
                ("MANTLE_COLLECT2_PHASE_QUERY".into(), lit("1")),
                ("MANTLE_COLLECT2_PHASE_LINKER".into(), input("phase-tools", "ld")),
                ("MANTLE_COLLECT2_PHASE_DRIVER_LOG".into(), input("query-driver-log", "")),
            ]),
            outputs: BTreeMap::from([
                ("stdout".into(), RecipeOutput {
                    kind: ArtifactKind::Text,
                    bytes_max: 16 * 1024 * 1024,
                }),
                ("stderr".into(), RecipeOutput {
                    kind: ArtifactKind::Text,
                    bytes_max: 16 * 1024 * 1024,
                }),
            ]),
            path_mappings: tools.mappings(inputs),
            runtime_mounts: BTreeMap::new(),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        }],
    })?;
    Ok(query.phase_outputs[0]["stdout"].clone())
}

fn run_ld_link(
    program: &mut SourceRecipe,
    tools: &Tools,
    id: &str,
    inputs: BTreeMap<String, ArtifactRef>,
    collect2_stdout: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    // Only the actual original collect2 source may select this ld argv. Its
    // guarded source seam emits ld1_argv before do_link and rejects routes
    // needing collection, LTO, plugins or any additional child phase.
    let mut map = tools.mappings(&inputs);
    map.insert("/inputs/phase-tools/mrustc-query-executable".into(), "/outputs/executable".into());
    let expansion = append_gcc_response_phases(program, GccResponseInvocation {
        authored_inputs: std::collections::BTreeSet::new(),
        id: format!("{id}.link"),
        splitter: tools.splitter.clone(),
        inputs,
        log: collect2_stdout,
        environment: tools.environment(),
        cwd_input: None,
        phases: vec![GccPhase {
            invocation_input: None,
            merge_stderr: false,
            executable: tools.linker.clone(),
            expected_image: input("phase-tools", "ld"),
            inputs: BTreeMap::new(),
            environment: BTreeMap::new(),
            guard: None,
            output_seeds: BTreeMap::new(),
            cwd_output: None,
            outputs: outputs("executable", ArtifactKind::Executable),
            path_mappings: map,
            runtime_mounts: BTreeMap::new(),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        }],
    })?;
    Ok(expansion.phase_outputs[0]["executable"].clone())
}

fn split_debug_and_strip(
    program: &mut SourceRecipe,
    tools: &Tools,
    id: &str,
    unstripped: ArtifactRef,
    basename: &str,
) -> ArtifactRef {
    let debug_name = format!("{basename}.debug");
    let debug = exec(program, ExecRequest {
        id: &format!("{id}.keep-debug"),
        tool: tools.objcopy.clone(),
        inputs: BTreeMap::from([("binary".into(), unstripped.clone())]),
        arguments: vec![lit("--only-keep-debug"), input("binary", ""), output(&debug_name)],
        output_name: &debug_name,
        kind: ArtifactKind::Object,
    });
    // A named tree gives --add-gnu-debuglink its original filename, not a
    // generic artifact id. Objcopy's optional output operand avoids mutation.
    let debug_tree_id = format!("{id}.debug-file");
    program.steps.push(RecipeStep {
        id: debug_tree_id.clone(),
        inputs: BTreeMap::from([("debug".into(), debug.clone())]),
        outputs: BTreeMap::from([("tree".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([(debug_name.clone(), "debug".into())]),
        },
    });
    let linked = exec(program, ExecRequest {
        id: &format!("{id}.debuglink"),
        tool: tools.objcopy.clone(),
        inputs: BTreeMap::from([
            ("binary".into(), unstripped),
            ("debug-files".into(), product(&debug_tree_id, "tree")),
        ]),
        arguments: vec![
            attached("--add-gnu-debuglink=", "debug-files", &debug_name),
            input("binary", ""),
            output("binary"),
        ],
        output_name: "binary",
        kind: ArtifactKind::Executable,
    });
    program.exports.insert(format!("{basename}.debug"), debug);
    program.exports.insert(format!("{basename}.debuglinked"), linked.clone());
    exec(program, ExecRequest {
        id: &format!("{id}.strip"),
        tool: tools.strip.clone(),
        inputs: BTreeMap::from([("binary".into(), linked)]),
        arguments: vec![lit("-o"), output("executable"), input("binary", "")],
        output_name: "executable",
        kind: ArtifactKind::Executable,
    })
}

fn link(program: &mut SourceRecipe, tools: &Tools, req: LinkRequest<'_>) -> Result<ArtifactRef, RunError> {
    let (inputs, arguments) = build_link_inputs(tools, &req)?;
    let collect2_stdout = run_collect2_query(program, tools, req.id, &inputs, arguments)?;
    let unstripped = run_ld_link(program, tools, req.id, inputs, collect2_stdout)?;
    program.exports.insert(format!("{}.unstripped", req.id), unstripped.clone());
    let basename = if req.is_whole_archive { "mrustc" } else { "minicargo" };
    Ok(split_debug_and_strip(program, tools, req.id, unstripped, basename))
}

fn prefix_source_inputs(words: &mut [RecipeWord]) {
    for word in words {
        for part in &mut word.parts {
            if let WordPart::Input { name, path } = part
                && name == "source"
            {
                *path = format!("source/{path}");
            }
        }
    }
}

fn build_pch_tree(
    program: &mut SourceRecipe,
    tools: &Tools,
    source_tree: &ArtifactRef,
    main_make: &str,
    cpp: &[RecipeWord],
) -> Result<String, RunError> {
    let mut pch_flags = Vec::with_capacity(cpp.len().saturating_add(1));
    pch_flags.push(lit("-std=c++14"));
    pch_flags.extend(cpp.iter().cloned());
    prefix_source_inputs(&mut pch_flags);
    // The PCH and its consumer must see identical virtual source paths. Keep
    // the original archive root under the same source/ prefix in both trees.
    let pch_original_id = format!("{PREFIX}.pch-original");
    program.steps.push(RecipeStep {
        id: pch_original_id.clone(),
        inputs: BTreeMap::from([("original".into(), source_tree.clone())]),
        outputs: BTreeMap::from([("tree".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: BTreeMap::from([("source".into(), "original".into())]),
        },
    });
    let pchs = main_make
        .lines()
        .find_map(|line| line.strip_prefix("PCHS := "))
        .ok_or_else(|| error("missing original PCH inventory"))?;
    let mut pch_inputs = BTreeMap::from([("original".into(), source_tree.clone())]);
    let mut pch_entries = BTreeMap::from([("source".into(), "original".into())]);
    for (ordinal, header) in pchs.split_whitespace().enumerate() {
        relative(header, false)?;
        let id = format!("{PREFIX}.pch-{ordinal}");
        let (pch, dependency) = compile(program, tools, CompileRequest {
            source: product(&pch_original_id, "tree"),
            id: &id,
            root: &format!("source/{TOP}"),
            member: &format!("src/{header}"),
            flags: pch_flags.clone(),
            is_pch: true,
        })?;
        if pch_inputs.len() >= MAX_PCHS || pch_entries.len() >= MAX_PCHS {
            return Err(error("mrustc PCH inventory limit exceeded"));
        }
        let name = format!("pch-{ordinal}");
        pch_inputs.insert(name.clone(), pch.clone());
        pch_entries.insert(format!("source/{TOP}/src/{header}.gch"), name);
        program.exports.insert(format!("pch.{header}"), pch);
        program.exports.insert(format!("pch.{header}.dependencies"), dependency);
    }
    let pch_tree_id = format!("{PREFIX}.pch-source");
    program.steps.push(RecipeStep {
        id: pch_tree_id.clone(),
        inputs: pch_inputs,
        outputs: BTreeMap::from([("tree".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "tree".into(),
            entries: pch_entries,
        },
    });
    Ok(pch_tree_id)
}

fn original_override_flags() -> Vec<RecipeWord> {
    vec![
        lit("-g0"),
        lit("-O2"),
        lit("-D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_NONE"),
        lit("-static-libstdc++"),
        lit("-static-libgcc"),
        lit("-I"),
        input("host-cmake-root", "include"),
        lit("-I"),
        input("linux-headers", "include"),
    ]
}

fn version_metadata_flags() -> Vec<RecipeWord> {
    // Exact normalization owned by rust_source_provider.rs's
    // push_first_stage_authenticated_version_metadata; no Git/date.
    vec![
        lit("-D"),
        lit("VERSION_GIT_FULLHASH=\"authenticated-mrustc-0.12.0\""),
        lit("-D"),
        lit("VERSION_GIT_BRANCH=\"v0.12.0\""),
        lit("-D"),
        lit("VERSION_GIT_SHORTHASH=\"v0.12.0\""),
        lit("-D"),
        lit("VERSION_BUILDTIME=\"1970-01-01T00:00:00Z\""),
        lit("-D"),
        lit("VERSION_GIT_ISDIRTY=0"),
    ]
}

struct BatchSpec<'a> {
    batch: &'a str,
    makefile: &'a str,
    variable: &'a str,
    directory: &'a str,
    pch_tree_id: &'a str,
}

fn compile_batch(
    program: &mut SourceRecipe,
    tools: &Tools,
    source_tree: &ArtifactRef,
    cpp: &[RecipeWord],
    spec: &BatchSpec<'_>,
) -> Result<Vec<(String, ArtifactRef)>, RunError> {
    let original_override = original_override_flags();
    let inventory = object_inventory(spec.makefile, spec.variable)?;
    let mut objects = Vec::with_capacity(inventory.len());
    for (ordinal, member) in inventory.into_iter().enumerate() {
        let id = format!("{PREFIX}.{}.unit-{ordinal}", spec.batch);
        let mut unit_flags = if spec.batch == "minicargo" {
            include_flags(&flags(spec.makefile, "CXXFLAGS")?, spec.directory)?
        } else {
            original_override.clone()
        };
        if spec.batch == "compiler" {
            unit_flags.extend(cpp.iter().cloned());
        }
        if spec.batch == "compiler" && member == "version.o" {
            unit_flags.extend(version_metadata_flags());
        }
        let stem = member.strip_suffix(".o").ok_or_else(|| error("invalid object suffix"))?;
        let source_member = format!("{}/{stem}.cpp", spec.directory);
        let (unit_source, unit_root) = if spec.batch == "compiler" && member == "main.o" {
            prefix_source_inputs(&mut unit_flags);
            (product(spec.pch_tree_id, "tree"), format!("source/{TOP}"))
        } else {
            (source_tree.clone(), TOP.to_string())
        };
        let (object, dependency) = compile(program, tools, CompileRequest {
            source: unit_source,
            id: &id,
            root: &unit_root,
            member: &source_member,
            flags: unit_flags,
            is_pch: false,
        })?;
        program.exports.insert(format!("object.{}.{member}", spec.batch), object.clone());
        program.exports.insert(format!("dependencies.{}.{member}", spec.batch), dependency);
        if objects.len() >= MAX_OBJECT_INVENTORY {
            return Err(error("compiled batch object limit exceeded"));
        }
        objects.push((member, object));
    }
    Ok(objects)
}

fn link_mrustc_and_minicargo(
    program: &mut SourceRecipe,
    tools: &Tools,
    batches: &BTreeMap<&str, Vec<(String, ArtifactRef)>>,
    makefiles: &BTreeMap<String, String>,
) -> Result<(), RunError> {
    let common = archive(program, tools, &format!("{PREFIX}.common.archive"), &batches["common"])?;
    let compiler_members = batches["compiler"].iter().filter(|(name, _)| name != "main.o").cloned().collect::<Vec<_>>();
    let compiler = archive(program, tools, &format!("{PREFIX}.compiler.archive"), &compiler_members)?;
    let main = batches["compiler"].iter().filter(|(name, _)| name == "main.o").cloned().collect::<Vec<_>>();
    if main.len() != 1 {
        return Err(error("original compiler inventory must select exactly one main.o"));
    }
    let mrustc = link(program, tools, LinkRequest {
        id: &format!("{PREFIX}.compiler"),
        objects: &main,
        archives: &[("mrustc-archive", compiler.clone()), ("common-archive", common.clone())],
        flags: flags(&makefiles["Makefile"], "LINKFLAGS")?.into_iter().map(lit).collect(),
        is_whole_archive: true,
    })?;
    let minicargo = link(program, tools, LinkRequest {
        id: &format!("{PREFIX}.minicargo"),
        objects: &batches["minicargo"],
        archives: &[("common-archive", common.clone())],
        flags: flags(&makefiles["tools/minicargo/Makefile"], "LINKFLAGS")?.into_iter().map(lit).collect(),
        is_whole_archive: false,
    })?;
    program.exports.insert("mrustc".into(), mrustc);
    program.exports.insert("minicargo".into(), minicargo);
    program.exports.insert("mrustc.archive".into(), compiler);
    program.exports.insert("common.archive".into(), common);
    Ok(())
}

pub(crate) fn author(request: &AuthoringRequest<'_>, source_tree: ArtifactRef) -> Result<Fragment, RunError> {
    produced(&source_tree)?;
    let makefiles = makefiles(request)?;
    let main_make = &makefiles["Makefile"];
    let common_make = &makefiles["tools/common/Makefile"];
    let mini_make = &makefiles["tools/minicargo/Makefile"];
    let mut program = SourceRecipe {
        schema: "mantle-source-recipe-v1".into(),
        stage_id: STAGE.into(),
        preparation: RecipePreparation {
            tool: "original-mrustc-makefile-source-expansion".into(),
            provenance: "bootstrap/rust-source-musl-host-plan.ncl".into(),
        },
        steps: Vec::new(),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
        timeout_groups: Vec::new(),
    };
    let tools = Tools::new(request, &mut program)?;
    let cpp = include_flags(&flags(main_make, "CPPFLAGS")?, "")?;
    // Retain the PCH as a real preceding artifact without rewriting its source.
    // Its separate overlay is used below by the main translation unit.
    let pch_tree_id = build_pch_tree(&mut program, &tools, &source_tree, main_make, &cpp)?;
    let mut batches = BTreeMap::new();
    for (batch, makefile, variable, directory) in [
        ("common", common_make, "OBJS", "tools/common"),
        ("compiler", main_make, "OBJ", "src"),
        ("minicargo", mini_make, "OBJS", "tools/minicargo"),
    ] {
        let spec = BatchSpec {
            batch,
            makefile,
            variable,
            directory,
            pch_tree_id: &pch_tree_id,
        };
        let objects = compile_batch(&mut program, &tools, &source_tree, &cpp, &spec)?;
        if batches.len() >= MAX_BUILD_BATCHES {
            return Err(error("mrustc build batch limit exceeded"));
        }
        batches.insert(batch, objects);
    }
    link_mrustc_and_minicargo(&mut program, &tools, &batches, &makefiles)?;
    program.exports.insert("mrustc.pch-source".into(), product(&pch_tree_id, "tree"));
    Ok(Fragment {
        steps: program.steps,
        files: BTreeMap::new(),
        exports: program.exports,
    })
}
