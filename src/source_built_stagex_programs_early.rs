//! Expansion of the original early StageX programs into child-free commands.
use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;

use crate::errors::RunError;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::error;
use crate::source_built_stagex_programs::TransitionBuilder;
use crate::source_built_stagex_programs::input;
use crate::source_built_stagex_programs::literal;
use crate::source_built_stagex_programs::output;

const MINI: &str = "stage0-mini-kaem-exec";
const FULL: &str = "stage0-full-kaem-exec";
const MES: &str = "mes-m2-kaem-exec";
const RUNTIME: &str = "mes-runtime-exec";
const LIMIT: u64 = 256 * 1024 * 1024;

type Files = BTreeMap<String, ArtifactRef>;

fn spec(kind: ArtifactKind) -> RecipeOutput {
    RecipeOutput { kind, bytes_max: LIMIT }
}

struct ExecRequest<'a> {
    tool: &'a str,
    id: &'a str,
    executable: ArtifactRef,
    inputs: Files,
    arguments: Vec<RecipeWord>,
    kind: ArtifactKind,
    environment: BTreeMap<String, RecipeWord>,
}

fn definition_header(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    arguments: &mut Vec<RecipeWord>,
) -> Result<Option<ArtifactRef>, RunError> {
    let mut definitions = String::with_capacity(256);
    let mut index = 0;
    while index + 1 < arguments.len() {
        let is_define = matches!(
            arguments[index].parts.as_slice(),
            [crate::source_built_recipe::WordPart::Literal { text }
                | crate::source_built_recipe::WordPart::LiteralData { text }]
                if text == "-D"
        );
        if is_define
            && let [
                crate::source_built_recipe::WordPart::Literal { text }
                | crate::source_built_recipe::WordPart::LiteralData { text },
            ] = arguments[index + 1].parts.as_slice()
            && (text.contains('/') || text.contains('\\'))
        {
            definitions.push_str(text);
            definitions.push('\n');
            arguments.drain(index..index + 2);
            continue;
        }
        index += 1;
    }
    if !definitions.is_empty() {
        let instructions = b.authored(&format!("instructions/{id}-defines.txt"), definitions)?;
        let helper = b.artifact("early-executable-copy")?;
        let header = exec(b, ExecRequest {
            tool,
            id: &format!("{id}-defines"),
            executable: helper,
            inputs: BTreeMap::from([("instructions".into(), instructions)]),
            arguments: vec![literal("defines"), input("instructions", ""), output("result", "")],
            kind: ArtifactKind::Text,
            environment: BTreeMap::new(),
        })?;
        return Ok(Some(header));
    }
    Ok(None)
}

fn exec(b: &mut TransitionBuilder, mut req: ExecRequest<'_>) -> Result<ArtifactRef, RunError> {
    if let Some(header) = definition_header(b, req.tool, req.id, &mut req.arguments)? {
        req.inputs.insert("defines.h".into(), header);
        req.arguments.splice(0..0, [literal("-include"), input("defines.h", "")]);
    }
    req.inputs.insert("exe".into(), req.executable);
    let outputs = b.add(req.tool, RecipeStep {
        id: req.id.into(),
        inputs: req.inputs,
        outputs: BTreeMap::from([
            ("result".into(), spec(req.kind)),
            ("stdout".into(), spec(ArtifactKind::Text)),
            ("stderr".into(), spec(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            command_state: None,
            executable_input: "exe".into(),
            arguments: req.arguments,
            environment: req.environment,
            runtime_mounts: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            guard: None,
            merge_stderr: false,
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })?;
    Ok(outputs["result"].clone())
}

fn text(b: &mut TransitionBuilder, tool: &str, id: &str, value: &str) -> Result<ArtifactRef, RunError> {
    Ok(b.add(tool, RecipeStep {
        id: id.into(),
        inputs: Files::new(),
        outputs: BTreeMap::from([("result".into(), spec(ArtifactKind::Text))]),
        operation: RecipeOperation::WriteText {
            output: "result".into(),
            text: value.into(),
        },
    })?["result"]
        .clone())
}

fn tree(b: &mut TransitionBuilder, tool: &str, id: &str, files: &Files) -> Result<ArtifactRef, RunError> {
    let inputs = files
        .values()
        .enumerate()
        .map(|(index, reference)| (format!("file-{index}"), reference.clone()))
        .collect();
    let entries = files.keys().enumerate().map(|(index, path)| (path.clone(), format!("file-{index}"))).collect();
    Ok(b.add(tool, RecipeStep {
        id: id.into(),
        inputs,
        outputs: BTreeMap::from([("result".into(), spec(ArtifactKind::Tree))]),
        operation: RecipeOperation::AssembleTree {
            output: "result".into(),
            entries,
        },
    })?["result"]
        .clone())
}

fn original_files(b: &mut TransitionBuilder, source: &str) -> Result<Files, RunError> {
    const MAX_ORIGINAL_FILES: usize = 65_536;
    let root = b.source_path(source)?;
    let canonical_root = std::fs::canonicalize(&root).map_err(|e| error(e.to_string()))?;
    let mut files = Files::new();
    for member in b.members(source)? {
        if files.len() >= MAX_ORIGINAL_FILES {
            return Err(error("original source file count exceeds bound"));
        }
        let path = root.join(&member);
        let target = std::fs::canonicalize(&path)
            .map_err(|e| error(format!("resolving original member {source}:{member}: {e}")))?;
        let target = target
            .strip_prefix(&canonical_root)
            .map_err(|_| error("original source symlink escapes its authenticated tree"))?;
        if !path.is_file() {
            continue;
        }
        let target = target.to_str().ok_or_else(|| error("non-UTF8 original source path"))?;
        files.insert(member, b.member(source, target)?);
    }
    Ok(files)
}

fn normalize(cwd: &str, value: &str) -> Result<String, RunError> {
    let joined = Path::new(cwd).join(value);
    let mut parts = Vec::with_capacity(joined.components().count());
    for part in joined.components() {
        match part {
            Component::Normal(p) => parts.push(p.to_str().ok_or_else(|| error("non-UTF8 kaem path"))?),
            Component::CurDir => (),
            Component::ParentDir => {
                parts.pop().ok_or_else(|| error("kaem path escapes original closure"))?;
            }
            _ => return Err(error("absolute path in original kaem program")),
        }
    }
    Ok(parts.join("/"))
}

fn read_kaem_var_name(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Result<String, RunError> {
    let mut key = String::with_capacity(32);
    if chars.peek() == Some(&'{') {
        chars.next();
        loop {
            match chars.next() {
                Some('}') => break,
                Some(c) => key.push(c),
                None => return Err(error("unclosed kaem variable")),
            }
        }
    } else {
        while let Some(&next) = chars.peek() {
            if !next.is_ascii_alphanumeric() && next != '_' {
                break;
            }
            if let Some(ch) = chars.next() {
                key.push(ch);
            }
        }
    }
    Ok(key)
}

fn words(line: &str, vars: &BTreeMap<String, String>) -> Result<Vec<String>, RunError> {
    let mut result = Vec::with_capacity(line.len() / 2 + 1);
    let mut word = String::with_capacity(line.len());
    let mut quote = None;
    let mut is_active = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' if quote.is_none() && !is_active => break,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                is_active = true;
            }
            c if Some(c) == quote => quote = None,
            c if c.is_whitespace() && quote.is_none() => {
                if is_active {
                    result.push(std::mem::take(&mut word));
                    is_active = false;
                }
            }
            '$' if quote != Some('\'') => {
                let key = read_kaem_var_name(&mut chars)?;
                word.push_str(vars.get(&key).ok_or_else(|| error(format!("unbound original kaem variable {key}")))?);
                is_active = true;
            }
            '|' | ';' | '`' | '>' | '<' if quote.is_none() => {
                return Err(error("unexpanded shell syntax in original kaem"));
            }
            _ => {
                word.push(c);
                is_active = true;
            }
        }
    }
    if quote.is_some() {
        return Err(error("unclosed original kaem quote"));
    }
    if is_active {
        result.push(word);
    }
    Ok(result)
}

struct KaemState<'a> {
    files: &'a mut Files,
    cwd: &'a mut String,
    vars: &'a mut BTreeMap<String, String>,
    index: &'a mut usize,
}

fn kaem_artifact_kind(name: &str, destination: &str) -> ArtifactKind {
    if name == "mkdir" {
        ArtifactKind::Tree
    } else if name == "cp" {
        ArtifactKind::Object
    } else if destination.ends_with(".M1")
        || destination.ends_with(".hex2")
        || destination.ends_with(".c")
        || destination.ends_with("blood-elf-M1")
    {
        ArtifactKind::Text
    } else {
        ArtifactKind::Executable
    }
}

fn kaem_build_args(
    cwd: &str,
    files: &Files,
    tokens: &[String],
    output_index: usize,
) -> Result<(Files, Vec<RecipeWord>), RunError> {
    const MAX_KAEM_INPUT_FILES: usize = 4096;
    let mut input_files = Files::new();
    let mut arguments = Vec::with_capacity(tokens.len().saturating_sub(1));
    for (position, token) in tokens.iter().enumerate().skip(1) {
        if position == output_index {
            arguments.push(output("result", ""));
            continue;
        }
        let path = normalize(cwd, token)?;
        if let Some(reference) = files.get(&path) {
            if input_files.len() >= MAX_KAEM_INPUT_FILES {
                return Err(error("kaem input file count exceeds bound"));
            }
            input_files.insert(path.clone(), reference.clone());
            arguments.push(input("files", &path));
        } else if token.starts_with("./")
            || token.starts_with("../")
            || token.ends_with(".c")
            || token.ends_with(".M1")
            || token.ends_with(".hex2")
        {
            return Err(error(format!("missing original kaem input {path}")));
        } else {
            arguments.push(literal(token));
        }
    }
    Ok((input_files, arguments))
}

fn kaem_exec_line(
    b: &mut TransitionBuilder,
    tool: &str,
    tokens: &[String],
    state: &mut KaemState<'_>,
) -> Result<(), RunError> {
    let executable_path = normalize(state.cwd, &tokens[0])?;
    let executable = state
        .files
        .get(&executable_path)
        .cloned()
        .ok_or_else(|| error(format!("missing original kaem executable {executable_path}")))?;
    let name = Path::new(&executable_path).file_name().and_then(|p| p.to_str()).unwrap_or("");
    let output_index = if let Some(position) = tokens.iter().position(|t| matches!(t.as_str(), "-o" | "--output")) {
        position + 1
    } else if name == "catm" {
        1
    } else {
        tokens.len() - 1
    };
    let destination = normalize(state.cwd, tokens.get(output_index).ok_or_else(|| error("missing kaem output"))?)?;
    let (input_files, arguments) = kaem_build_args(state.cwd, state.files, tokens, output_index)?;
    let kind = kaem_artifact_kind(name, &destination);
    let id = format!("{tool}-command-{:04}", *state.index);
    *state.index += 1;
    let inputs = if input_files.is_empty() {
        Files::new()
    } else {
        let reference = tree(b, tool, &format!("{id}-inputs"), &input_files)?;
        BTreeMap::from([("files".into(), reference)])
    };
    let reference = exec(b, ExecRequest {
        tool,
        id: &id,
        executable,
        inputs,
        arguments,
        kind,
        environment: BTreeMap::new(),
    })?;
    let reference = if name == "cp" {
        executable_copy(b, tool, &format!("{id}-executable-mode"), reference)?
    } else {
        reference
    };
    state.files.insert(destination, reference);
    Ok(())
}

/// Interpret only authoring-time assignments and paths. Every executable line
/// becomes its own action; neither kaem nor an implicit compiler driver runs.
fn kaem(b: &mut TransitionBuilder, tool: &str, source: &str, state: &mut KaemState<'_>) -> Result<(), RunError> {
    const MAX_KAEM_VARS: usize = 1024;
    for line in source.replace("\\\n", " ").lines() {
        let tokens = words(line, state.vars)?;
        if tokens.is_empty() {
            continue;
        }
        if tokens.len() == 1
            && let Some((key, value)) = tokens[0].split_once('=')
        {
            if state.vars.len() >= MAX_KAEM_VARS {
                return Err(error("kaem variable count exceeds bound"));
            }
            state.vars.insert(key.into(), value.into());
            continue;
        }
        if tokens[0] == "cd" {
            *state.cwd = normalize(state.cwd, &tokens[1])?;
            continue;
        }
        kaem_exec_line(b, tool, &tokens, state)?;
    }
    Ok(())
}

const MAX_STAGE0_FILES: usize = 65_536;

fn stage0_initial_files(b: &mut TransitionBuilder) -> Result<Files, RunError> {
    let mut files = Files::new();
    for (id, prefix) in [
        ("stage0-posix-amd64-source", "AMD64"),
        ("bootstrap-seeds-source", "bootstrap-seeds"),
        ("m2-planet-source", "M2-Planet"),
        ("m2libc-source", "M2libc"),
        ("mescc-tools-source", "mescc-tools"),
        ("mescc-tools-extra-source", "mescc-tools-extra"),
        ("m2-mesoplanet-source", "M2-Mesoplanet"),
    ] {
        for (path, reference) in original_files(b, id)? {
            if files.len() >= MAX_STAGE0_FILES {
                return Err(error("stage0 file count exceeds bound"));
            }
            files.insert(format!("{prefix}/{path}"), reference);
        }
    }
    files.insert("AMD64/artifact/hex0".into(), b.artifact("hex0-reproduced")?);
    Ok(files)
}

fn stage0_run_mini(b: &mut TransitionBuilder, files: &mut Files, index: &mut usize) -> Result<(), RunError> {
    let mini = b.read_source("stage0-posix-amd64-source", "mescc-tools-mini-kaem.kaem")?;
    let mut cwd = String::new();
    let mut vars = BTreeMap::new();
    let mut state = KaemState {
        files,
        cwd: &mut cwd,
        vars: &mut vars,
        index,
    };
    kaem(b, MINI, &mini, &mut state)?;
    // The expansion runs the script's commands directly; the original kaem-0
    // interpreter image that ran the script is not executed.
    b.dispose_input(
        MINI,
        "kaem-0",
        "expansion runs the script commands directly instead of executing the kaem-0 interpreter image",
    );
    for expected in crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES {
        if expected.artifact_id != "stage0-hex0-copy" {
            b.publish(
                MINI,
                expected.artifact_id,
                files
                    .get(expected.relative_path)
                    .cloned()
                    .ok_or_else(|| error(format!("missing mini output {}", expected.artifact_id)))?,
            )?;
        }
    }
    Ok(())
}

fn stage0_run_full(b: &mut TransitionBuilder, files: &mut Files, index: &mut usize) -> Result<(), RunError> {
    let mut vars = BTreeMap::from([
        ("ARCH".into(), "amd64".into()),
        ("ARCH_DIR".into(), "AMD64".into()),
        ("ENDIAN_FLAG".into(), "--little-endian".into()),
        ("BLOOD_FLAG".into(), "--64".into()),
        ("BASE_ADDRESS".into(), "0x00600000".into()),
    ]);
    let full = b.read_source("stage0-posix-amd64-source", "mescc-tools-full-kaem.kaem")?;
    let mut cwd = String::new();
    let mut state = KaemState {
        files,
        cwd: &mut cwd,
        vars: &mut vars,
        index,
    };
    kaem(b, FULL, &full, &mut state)?;
    // The expansion runs the script's commands directly; the stage0 kaem image
    // that interpreted it is not executed.
    b.dispose_input(
        FULL,
        "stage0-kaem",
        "expansion runs the script commands directly instead of executing the stage0 kaem image",
    );
    for expected in crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES {
        if expected.artifact_id.starts_with("stage0-full-")
            && let Some(reference) = files.get(expected.relative_path)
        {
            b.publish(FULL, expected.artifact_id, reference.clone())?;
        }
    }
    Ok(())
}

fn stage0_build_extras(b: &mut TransitionBuilder, files: &mut Files) -> Result<(), RunError> {
    for name in [
        "sha256sum",
        "match",
        "mkdir",
        "untar",
        "ungz",
        "unbz2",
        "unxz",
        "catm",
        "cp",
        "chmod",
        "rm",
        "replace",
        "wrap",
    ] {
        if files.len() >= MAX_STAGE0_FILES {
            return Err(error("stage0 file count exceeds bound"));
        }
        let source = b.member("mescc-tools-extra-source", &format!("{name}.c"))?;
        let executable = m2_program(b, FULL, &format!("stage0-extra-{name}"), source, &format!("{name}.c"))?;
        files.insert(format!("AMD64/bin/{name}"), executable);
    }
    for expected in crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES {
        if expected.artifact_id.starts_with("stage0-full-") && !b.artifacts.contains_key(expected.artifact_id) {
            b.publish(
                FULL,
                expected.artifact_id,
                files
                    .get(expected.relative_path)
                    .cloned()
                    .ok_or_else(|| error(format!("missing full output {}", expected.artifact_id)))?,
            )?;
        }
    }
    Ok(())
}

fn stage0_check_answers(b: &mut TransitionBuilder, files: &Files) -> Result<(), RunError> {
    let binaries = files
        .iter()
        .filter(|(path, _)| path.starts_with("AMD64/bin/"))
        .map(|(path, reference)| (path.clone(), reference.clone()))
        .collect();
    let binaries = tree(b, FULL, "stage0-full-answer-inputs", &binaries)?;
    let executable = b.artifact("stage0-full-sha256sum")?;
    let answers = b.source("stage0-amd64-answers")?;
    let after = b.source("stage0-after-script")?;
    b.add(FULL, RecipeStep {
        id: "stage0-full-check-answers".into(),
        inputs: BTreeMap::from([
            ("exe".into(), executable),
            ("answers".into(), answers),
            ("binaries".into(), binaries),
            ("after".into(), after),
        ]),
        outputs: BTreeMap::from([
            ("stdout".into(), spec(ArtifactKind::Text)),
            ("stderr".into(), spec(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            command_state: None,
            executable_input: "exe".into(),
            arguments: vec![literal("-c"), input("answers", "")],
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            guard: None,
            merge_stderr: false,
            cwd_input: Some("binaries".into()),
            cwd_output: None,
            // The lineage binds an empty Stage0 after-hook to this node. It
            // carries no command and no bytes, so the check consumes it as its
            // standard input: the dependency edge is real and the empty file
            // cannot change the observed command.
            stdin_input: Some("after".into()),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })?;
    Ok(())
}

fn stage0(b: &mut TransitionBuilder) -> Result<(), RunError> {
    let mut files = stage0_initial_files(b)?;
    let mut index = 0;
    stage0_run_mini(b, &mut files, &mut index)?;
    stage0_run_full(b, &mut files, &mut index)?;
    stage0_build_extras(b, &mut files)?;
    stage0_check_answers(b, &files)
}

fn m2_preprocess(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    source: ArtifactRef,
    source_name: &str,
) -> Result<ArtifactRef, RunError> {
    let libc = b.fetcher(tool, "m2libc-source")?;
    let inputs = BTreeMap::from([(source_name.into(), source), ("libc".into(), libc)]);
    let preprocessor = b.artifact("stage0-full-m2-mesoplanet")?;
    exec(b, ExecRequest {
        tool,
        id: &format!("{id}-preprocess"),
        executable: preprocessor,
        inputs,
        arguments: vec![
            literal("--architecture"),
            literal("amd64"),
            literal("--operating-system"),
            literal("Linux"),
            literal("-E"),
            literal("-f"),
            input(source_name, ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::from([("M2LIBC_PATH".into(), input("libc", ""))]),
    })
}

fn m2_compile_and_debug(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    preprocessed: ArtifactRef,
) -> Result<(ArtifactRef, ArtifactRef), RunError> {
    let m2 = b.artifact("stage0-full-m2-planet")?;
    let assembly = exec(b, ExecRequest {
        tool,
        id: &format!("{id}-compile"),
        executable: m2,
        inputs: BTreeMap::from([("source".into(), preprocessed)]),
        arguments: vec![
            literal("--architecture"),
            literal("amd64"),
            literal("--debug"),
            literal("-f"),
            input("source", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::new(),
    })?;
    let blood = b.artifact("stage0-full-blood-elf")?;
    let footer = exec(b, ExecRequest {
        tool,
        id: &format!("{id}-debug"),
        executable: blood,
        inputs: BTreeMap::from([("source".into(), assembly.clone())]),
        arguments: vec![
            literal("--64"),
            literal("--little-endian"),
            literal("-f"),
            input("source", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::new(),
    })?;
    Ok((assembly, footer))
}

fn m2_assemble(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    assembly: ArtifactRef,
    footer: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let definitions = b.member("m2libc-source", "amd64/amd64_defs.M1")?;
    let libc = b.member("m2libc-source", "amd64/libc-full.M1")?;
    let m1 = b.artifact("stage0-m1")?;
    exec(b, ExecRequest {
        tool,
        id: &format!("{id}-assemble"),
        executable: m1,
        inputs: BTreeMap::from([
            ("definitions".into(), definitions),
            ("libc".into(), libc),
            ("source".into(), assembly),
            ("footer".into(), footer),
        ]),
        arguments: vec![
            literal("--architecture"),
            literal("amd64"),
            literal("--little-endian"),
            literal("-f"),
            input("definitions", ""),
            literal("-f"),
            input("libc", ""),
            literal("-f"),
            input("source", ""),
            literal("-f"),
            input("footer", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::new(),
    })
}

fn m2_link(b: &mut TransitionBuilder, tool: &str, id: &str, hex: ArtifactRef) -> Result<ArtifactRef, RunError> {
    let header = b.member("m2libc-source", "amd64/ELF-amd64-debug.hex2")?;
    let hex2 = b.artifact("stage0-hex2")?;
    exec(b, ExecRequest {
        tool,
        id: &format!("{id}-link"),
        executable: hex2,
        inputs: BTreeMap::from([("header".into(), header), ("source".into(), hex)]),
        arguments: vec![
            literal("--architecture"),
            literal("amd64"),
            literal("--little-endian"),
            literal("--base-address"),
            literal("0x00600000"),
            literal("-f"),
            input("header", ""),
            literal("-f"),
            input("source", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Executable,
        environment: BTreeMap::new(),
    })
}

fn m2_program(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    source: ArtifactRef,
    source_name: &str,
) -> Result<ArtifactRef, RunError> {
    let preprocessed = m2_preprocess(b, tool, id, source, source_name)?;
    let (assembly, footer) = m2_compile_and_debug(b, tool, id, preprocessed)?;
    let hex = m2_assemble(b, tool, id, assembly, footer)?;
    m2_link(b, tool, id, hex)
}

struct ReplaceRequest<'a> {
    tool: &'a str,
    id: &'a str,
    source: ArtifactRef,
    old: &'a str,
    new: &'a str,
}

fn replace(b: &mut TransitionBuilder, req: ReplaceRequest<'_>) -> Result<ArtifactRef, RunError> {
    let executable = b.artifact("early-executable-copy")?;
    let old = b.authored(&format!("instructions/{}-match.txt", req.id), req.old.into())?;
    let new = b.authored(&format!("instructions/{}-replacement.txt", req.id), req.new.into())?;
    exec(b, ExecRequest {
        tool: req.tool,
        id: req.id,
        executable,
        inputs: BTreeMap::from([
            ("source".into(), req.source),
            ("match".into(), old),
            ("replacement".into(), new),
        ]),
        arguments: vec![
            literal("replace"),
            input("source", ""),
            output("result", ""),
            input("match", ""),
            input("replacement", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::new(),
    })
}

fn concat(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    references: &[ArtifactRef],
    kind: ArtifactKind,
) -> Result<ArtifactRef, RunError> {
    const MAX_CONCAT_PARTS: usize = 4096;
    let executable = b.artifact("stage0-full-catm")?;
    let mut inputs = Files::new();
    let mut args = Vec::with_capacity(references.len() + 1);
    args.push(output("result", ""));
    for (index, reference) in references.iter().enumerate() {
        if inputs.len() >= MAX_CONCAT_PARTS {
            return Err(error("concat input count exceeds bound"));
        }
        let key = format!("part-{index}");
        inputs.insert(key.clone(), reference.clone());
        args.push(input(&key, ""));
    }
    exec(b, ExecRequest {
        tool,
        id,
        executable,
        inputs,
        arguments: args,
        kind,
        environment: BTreeMap::new(),
    })
}

fn mes_sources(b: &mut TransitionBuilder, tool: &str, source: &str, prefix: &str) -> Result<Files, RunError> {
    const MAX_MES_SOURCE_FILES: usize = 65_536;
    let mut files = original_files(b, source)?;
    let config = text(b, tool, &format!("{prefix}-config"), "#undef SYSTEM_LIBC\n#define MES_VERSION \"0.27.1\"\n")?;
    files.insert("include/mes/config.h".into(), config);
    for name in ["kernel-stat.h", "signal.h", "syscall.h"] {
        if files.len() >= MAX_MES_SOURCE_FILES {
            return Err(error("Mes source file count exceeds bound"));
        }
        let reference = files
            .get(&format!("include/linux/x86_64/{name}"))
            .cloned()
            .ok_or_else(|| error("missing Mes architecture header"))?;
        files.insert(format!("include/arch/{name}"), reference);
    }
    files.remove("mes/module/mes/psyntax.pp");
    files.remove("mes/module/mes/psyntax.pp.header");
    for (old, new) in [
        ("mes/module/srfi/srfi-9-struct.mes", "mes/module/srfi/srfi-9.mes"),
        ("mes/module/srfi/srfi-9/gnu-struct.mes", "mes/module/srfi/srfi-9/gnu.mes"),
    ] {
        if files.len() >= MAX_MES_SOURCE_FILES {
            return Err(error("Mes source file count exceeds bound"));
        }
        let reference = files.get(old).cloned().ok_or_else(|| error(format!("missing Mes bootstrap module {old}")))?;
        files.insert(new.into(), reference);
    }
    Ok(files)
}

fn mes_bootstrap_script(b: &mut TransitionBuilder) -> Result<String, RunError> {
    let script = b.read_source("mes-0.27.1-source", "kaem.run")?;
    let start = script.find("mkdir -p m2").ok_or_else(|| error("original Mes script lacks bootstrap boundary"))?;
    let script = script[start..].replace("0x1000000", "0x8048000");
    Ok(script
        .lines()
        .filter(|line| {
            let line = line.trim();
            !line.starts_with("echo Running")
                && !line.starts_with("GUILE_LOAD_PATH=")
                && !line.starts_with("./bin/mes-m2 -c ")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn mes_bootstrap_smoke(b: &mut TransitionBuilder, files: &Files) -> Result<(), RunError> {
    let includes = files
        .iter()
        .filter_map(|(path, reference)| path.strip_prefix("include/").map(|p| (p.to_string(), reference.clone())))
        .collect();
    let include = tree(b, MES, "mes-bootstrap-includes", &includes)?;
    b.artifacts.insert("mes-include-tree".into(), include);
    let modules = tree(b, MES, "mes-bootstrap-smoke-modules", files)?;
    let mut environment =
        mes_env("modules", path_list(&[input("modules", "mes/module"), input("modules", "module")]), "20000000");
    environment.insert("MES_STACK".into(), literal("6000000"));
    b.add(MES, RecipeStep {
        id: "mes-bootstrap-smoke".into(),
        inputs: BTreeMap::from([("exe".into(), b.artifact("mes-m2")?), ("modules".into(), modules)]),
        outputs: BTreeMap::from([
            ("stdout".into(), spec(ArtifactKind::Text)),
            ("stderr".into(), spec(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            command_state: None,
            executable_input: "exe".into(),
            arguments: vec![literal("-c"), literal("(display 'Hello,M2-mes!) (newline)")],
            environment,
            runtime_mounts: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            guard: None,
            merge_stderr: false,
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })?;
    Ok(())
}

fn mes_bootstrap_stage_files(b: &mut TransitionBuilder) -> Result<Files, RunError> {
    const MAX_MES_BOOTSTRAP_FILES: usize = 65_536;
    let helper = b.authored("helpers/stagex-early-copy.c", EARLY_COPY_SOURCE.into())?;
    let helper = m2_program(b, MES, "early-executable-copy-build", helper, "stagex-early-copy.c")?;
    b.artifacts.insert("early-executable-copy".into(), helper);
    let mut files = mes_sources(b, MES, "mes-0.27.1-source", "mes-bootstrap")?;
    let wait = files.get("lib/linux/wait4.c").cloned().ok_or_else(|| error("missing original wait4.c"))?;
    let wait = replace(b, ReplaceRequest {
        tool: MES,
        id: "mes-wait4-status",
        source: wait,
        old: "  long long_rusage = cast_voidp_to_long (rusage);",
        new: "  long long_rusage = cast_voidp_to_long (rusage);\n  *long_status_ptr = 0;",
    })?;
    files.insert("lib/linux/wait4.c".into(), wait);
    for (name, id) in [
        ("M2-Planet", "stage0-full-m2-planet"),
        ("blood-elf", "stage0-full-blood-elf"),
        ("M1", "stage0-m1"),
        ("hex2", "stage0-hex2"),
        ("mkdir", "stage0-full-mkdir"),
        ("cp", "stage0-full-cp"),
    ] {
        if files.len() >= MAX_MES_BOOTSTRAP_FILES {
            return Err(error("Mes bootstrap file count exceeds bound"));
        }
        files.insert(name.into(), b.artifact(id)?);
    }
    Ok(files)
}

fn mes_bootstrap(b: &mut TransitionBuilder) -> Result<Files, RunError> {
    let mut files = mes_bootstrap_stage_files(b)?;
    let script = mes_bootstrap_script(b)?;
    let mut vars = BTreeMap::from([
        ("cc_cpu".into(), "x86_64".into()),
        ("mes_cpu".into(), "x86_64".into()),
        ("stage0_cpu".into(), "amd64".into()),
        ("blood_elf_flag".into(), "--64".into()),
        ("srcdest".into(), String::new()),
    ]);
    let mut cwd = String::new();
    let mut index = 0usize;
    let mut state = KaemState {
        files: &mut files,
        cwd: &mut cwd,
        vars: &mut vars,
        index: &mut index,
    };
    kaem(b, MES, &script, &mut state)?;
    // The expansion runs the script's commands directly; the stage0 kaem image
    // that interpreted it is not executed.
    b.dispose_input(
        MES,
        "stage0-kaem",
        "expansion runs the kaem.run lines directly instead of executing the stage0 kaem image",
    );
    for (id, path) in [("mes-m2", "bin/mes-m2"), ("mes", "bin/mes")] {
        b.publish(MES, id, files.get(path).cloned().ok_or_else(|| error(format!("missing Mes output {path}")))?)?;
    }
    mes_bootstrap_smoke(b, &files)?;
    Ok(files)
}

struct CopyMemberRequest<'a> {
    tool: &'a str,
    id: &'a str,
    reference: ArtifactRef,
    path: &'a str,
    kind: ArtifactKind,
}

fn copy_member(b: &mut TransitionBuilder, req: CopyMemberRequest<'_>) -> Result<ArtifactRef, RunError> {
    let executable = b.artifact("stage0-full-catm")?;
    exec(b, ExecRequest {
        tool: req.tool,
        id: req.id,
        executable,
        inputs: BTreeMap::from([("source".into(), req.reference)]),
        arguments: vec![output("result", ""), input("source", req.path)],
        kind: req.kind,
        environment: BTreeMap::new(),
    })
}

fn mes_env(prefix: &str, load: RecipeWord, arena: &str) -> BTreeMap<String, RecipeWord> {
    BTreeMap::from([
        ("MES_PREFIX".into(), input(prefix, "")),
        ("GUILE_LOAD_PATH".into(), load),
        ("MES_ARENA".into(), literal(arena)),
        ("MES_MAX_ARENA".into(), literal(arena)),
        ("MES_STACK".into(), literal("15000000")),
    ])
}

fn path_list(parts: &[RecipeWord]) -> RecipeWord {
    let mut word = RecipeWord {
        parts: Vec::with_capacity(parts.len() * 2),
    };
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            word.parts.extend(literal(":").parts);
        }
        word.parts.extend(part.parts.clone());
    }
    word
}

const MAX_MES_INSTALLED_FILES: usize = 65_536;
const MAX_TCC_FILES: usize = 65_536;

struct NyaccGroupSpec<'a> {
    name: &'a str,
    arena: &'a str,
    outputs: &'a [&'a str],
}

struct MesRuntimeBuildContext {
    modules: ArtifactRef,
    source_tree: ArtifactRef,
}

fn mes_runtime_prepare_nyacc(b: &mut TransitionBuilder, files: &mut Files) -> Result<Files, RunError> {
    let mut nyacc = original_files(b, "nyacc-1.00.2-source")?;
    for file in [
        "c99-act.scm",
        "c99-tab.scm",
        "c99cx-act.scm",
        "c99cx-tab.scm",
        "c99x-act.scm",
        "c99x-tab.scm",
        "cpp-act.scm",
        "cpp-tab.scm",
    ] {
        nyacc.remove(&format!("module/nyacc/lang/c99/mach.d/{file}"));
    }
    let util = nyacc
        .get("module/nyacc/lang/util.scm")
        .cloned()
        .ok_or_else(|| error("missing NYACC generator utility"))?;
    let util = replace(b, ReplaceRequest {
        tool: RUNTIME,
        id: "nyacc-output-directory",
        source: util,
        old: "\"/mach.d/\"",
        new: "\"/\"",
    })?;
    nyacc.insert("module/nyacc/lang/util.scm".into(), util);
    // Mes' compatibility modules precede NYACC on the original load path.
    // Redirect an original utility there as well if it defines mach-dir.
    for path in ["mes/module/nyacc/lang/util.scm", "module/nyacc/lang/util.scm"] {
        if let Some(reference) = files.get(path).cloned() {
            let source = b.read_source("mes-0.27.1-source", path)?;
            if source.contains("\"/mach.d/\"") {
                let reference = replace(b, ReplaceRequest {
                    tool: RUNTIME,
                    id: &format!("nyacc-{}-output-directory", path.replace(['/', '.'], "-")),
                    source: reference,
                    old: "\"/mach.d/\"",
                    new: "\"/\"",
                })?;
                files.insert(path.into(), reference);
            }
        }
    }
    Ok(nyacc)
}

fn mes_runtime_copy_nyacc_outputs(
    b: &mut TransitionBuilder,
    group: &NyaccGroupSpec<'_>,
    produced: &ArtifactRef,
    nyacc: &mut Files,
) -> Result<(), RunError> {
    const MAX_NYACC_FILES: usize = 4096;
    for output_name in group.outputs {
        if nyacc.len() >= MAX_NYACC_FILES {
            return Err(error("nyacc file count exceeds bound"));
        }
        let reference = copy_member(b, CopyMemberRequest {
            tool: RUNTIME,
            id: &format!("nyacc-{}-table-{}", group.name, output_name.replace('.', "-")),
            reference: produced.clone(),
            path: output_name,
            kind: ArtifactKind::Text,
        })?;
        nyacc.insert(format!("module/nyacc/lang/c99/mach.d/{output_name}"), reference);
    }
    Ok(())
}

fn mes_runtime_nyacc_env(arena: &str) -> BTreeMap<String, RecipeWord> {
    let mut environment = mes_env(
        "mes-source",
        path_list(&[
            input("mes-source", "mes/module"),
            input("mes-source", "module"),
            input("nyacc", "module"),
        ]),
        arena,
    );
    environment.insert("MES_MAX_ARENA".into(), literal("20000000"));
    environment.insert("MES_STACK".into(), literal("6000000"));
    environment
}

fn mes_runtime_generate_nyacc_group(
    b: &mut TransitionBuilder,
    mes_source_tree: &ArtifactRef,
    nyacc: &mut Files,
    group: &NyaccGroupSpec<'_>,
) -> Result<(), RunError> {
    let source = b.member("nyacc-1.00.2-source", &format!("gen-{}-files.scm", group.name))?;
    let script = replace(b, ReplaceRequest {
        tool: RUNTIME,
        id: &format!("nyacc-{}-output-path", group.name),
        source,
        old: "\"module/nyacc/lang/c99\"",
        new: "\"/outputs/result\"",
    })?;
    let modules = tree(b, RUNTIME, &format!("nyacc-{}-modules", group.name), nyacc)?;
    let produced = b.add(RUNTIME, RecipeStep {
        id: format!("nyacc-{}-generate", group.name),
        inputs: BTreeMap::from([
            ("exe".into(), b.artifact("mes-m2")?),
            ("script".into(), script),
            ("mes-source".into(), mes_source_tree.clone()),
            ("nyacc".into(), modules),
        ]),
        outputs: BTreeMap::from([
            ("result".into(), spec(ArtifactKind::Tree)),
            ("stdout".into(), spec(ArtifactKind::Text)),
            ("stderr".into(), spec(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            command_state: None,
            executable_input: "exe".into(),
            arguments: vec![input("script", "")],
            environment: mes_runtime_nyacc_env(group.arena),
            runtime_mounts: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            guard: None,
            merge_stderr: false,
            cwd_input: None,
            cwd_output: Some("result".into()),
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    })?["result"]
        .clone();
    mes_runtime_copy_nyacc_outputs(b, group, &produced, nyacc)
}

fn mes_runtime_generate_nyacc_tables(
    b: &mut TransitionBuilder,
    mes_source_tree: &ArtifactRef,
    nyacc: &mut Files,
) -> Result<(), RunError> {
    let groups = [
        NyaccGroupSpec {
            name: "cpp",
            arena: "20000000",
            outputs: &["cpp-act.scm", "cpp-tab.scm"],
        },
        NyaccGroupSpec {
            name: "c99",
            arena: "32000000",
            outputs: &["c99-act.scm", "c99-tab.scm", "c99x-act.scm", "c99x-tab.scm"],
        },
        NyaccGroupSpec {
            name: "c99cx",
            arena: "20000000",
            outputs: &["c99cx-act.scm", "c99cx-tab.scm"],
        },
    ];
    for group in &groups {
        mes_runtime_generate_nyacc_group(b, mes_source_tree, nyacc, group)?;
    }
    Ok(())
}

fn mes_runtime_collect_installed(files: &Files, nyacc: Files) -> Result<Files, RunError> {
    let mut installed = Files::new();
    for (path, reference) in files {
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        if path.starts_with("include/") {
            installed.insert(path.replacen("include/", "include/mes-include/", 1), reference.clone());
        } else if path.starts_with("mes/module/") {
            installed.insert(path.clone(), reference.clone());
        } else if let Some(path) = path.strip_prefix("module/mescc") {
            installed.insert(format!("mes/module/mescc{path}"), reference.clone());
        } else if [
            "module/mes/getopt-long.scm",
            "module/mes/misc.scm",
            "module/mes/test.scm",
        ]
        .contains(&path.as_str())
        {
            installed.insert(format!("mes/{path}"), reference.clone());
        }
    }
    for (path, reference) in nyacc {
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        if let Some(path) = path.strip_prefix("module/") {
            installed.insert(format!("mes/module/{path}"), reference);
        }
    }
    for path in [
        "nyacc/compat18.scm",
        "nyacc/lang/c99/pprint.scm",
        "rnrs/arithmetic/bitwise.scm",
        "system/foreign.scm",
    ] {
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        installed.insert(
            format!("mes/module/{path}"),
            files
                .get(&format!("mes/module/{path}"))
                .cloned()
                .ok_or_else(|| error("missing original Mes-safe module"))?,
        );
    }
    Ok(installed)
}

fn mes_runtime_install_entrypoint(b: &mut TransitionBuilder, installed: &mut Files) -> Result<(), RunError> {
    let mut entrypoint = b.member("mes-0.27.1-source", "scripts/mescc.scm.in")?;
    for (index, (old, new)) in [
        ("@prefix@", "/stagex/mes-runtime"),
        ("@VERSION@", "0.27.1"),
        ("@mes_cpu@", "x86_64"),
        ("@mes_kernel@", "linux"),
        ("@guile_site_dir@", "/stagex/mes-runtime/mes/module"),
        ("@guile_site_ccache_dir@", "/stagex/mes-runtime/mes/module"),
        ("@GUILE@", "/stagex/mes-runtime/bin/mes-m2"),
    ]
    .iter()
    .enumerate()
    {
        entrypoint = replace(b, ReplaceRequest {
            tool: RUNTIME,
            id: &format!("mescc-template-{index}"),
            source: entrypoint,
            old,
            new,
        })?;
    }
    b.publish(RUNTIME, "mescc-entrypoint", entrypoint.clone())?;
    installed.insert("bin/mescc.scm".into(), entrypoint);
    installed.insert("bin/mes-m2".into(), b.artifact("mes-m2")?);
    Ok(())
}

fn mes_runtime_finalize_modules(
    b: &mut TransitionBuilder,
    files: &Files,
    installed: &mut Files,
) -> Result<(), RunError> {
    let compile = installed
        .get("mes/module/mescc/compile.scm")
        .cloned()
        .ok_or_else(|| error("missing Mes compiler module"))?;
    let compile = replace(b, ReplaceRequest {
        tool: RUNTIME,
        id: "mescc-array-type",
        source: compile,
        old: "(make-c-array (rank+= type rank) count)",
        new: "(make-c-array (rank+= (ast->type type info) rank) count)",
    })?;
    installed.insert("mes/module/mescc/compile.scm".into(), compile);
    installed.insert(
        "mes/module/ice-9/syncase.scm".into(),
        text(b, RUNTIME, "mes-syncase-module", "(define-module (ice-9 syncase))\n")?,
    );
    mes_runtime_install_entrypoint(b, installed)?;
    for (id, path) in [
        ("mes-x86_64-m1", "lib/x86_64-mes/x86_64.M1"),
        ("mes-elf-header", "lib/linux/x86_64-mes/elf64-header.hex2"),
        ("mes-elf-footer", "lib/linux/x86_64-mes/elf64-footer-single-main.hex2"),
    ] {
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        let source = files.get(path).cloned().ok_or_else(|| error(format!("missing original Mes runtime {path}")))?;
        let reference = concat(b, RUNTIME, id, &[source], ArtifactKind::Text)?;
        b.publish(RUNTIME, id, reference.clone())?;
        installed.insert(path.into(), reference);
    }
    Ok(())
}

fn mes_runtime_library_id(name: &str) -> Result<&'static str, RunError> {
    match name {
        "libc-mini.a" => Ok("mes-libc-mini"),
        "libmes.a" => Ok("mes-libmes"),
        "libmescc.a" => Ok("mes-libmescc"),
        "libc.a" => Ok("mes-libc"),
        "libc+tcc.a" => Ok("mes-libc-tcc"),
        "libtcc1.a" => Ok("mes-libtcc1"),
        "libgetopt.a" => Ok("mes-libgetopt"),
        "crt1.o" => Ok("mes-crt1"),
        _ => Err(error("unrecognized original Mes library")),
    }
}

fn mes_runtime_compile_library(
    b: &mut TransitionBuilder,
    ctx: &MesRuntimeBuildContext,
    source_paths: &[String],
    compiled: &mut BTreeMap<String, (ArtifactRef, ArtifactRef)>,
) -> Result<(Vec<ArtifactRef>, Vec<ArtifactRef>), RunError> {
    const MAX_MES_COMPILED_UNITS: usize = 4096;
    let mut objects = Vec::with_capacity(source_paths.len());
    let mut assemblies = Vec::with_capacity(source_paths.len());
    for source in source_paths {
        let pair = if let Some(pair) = compiled.get(source) {
            pair.clone()
        } else {
            if compiled.len() >= MAX_MES_COMPILED_UNITS {
                return Err(error("compiled Mes runtime unit count exceeds bound"));
            }
            let id = format!("mes-runtime-{}", source.replace(['/', '.'], "-"));
            let flags = vec![
                literal("-D"),
                literal("HAVE_CONFIG_H=1"),
                literal("-I"),
                input("source", "include"),
                literal("-I"),
                input("source", "include/linux/x86_64"),
            ];
            let assembly = mes_compile(b, MesCompileRequest {
                tool: RUNTIME,
                id: &id,
                modules: ctx.modules.clone(),
                source_tree: ctx.source_tree.clone(),
                path: source,
                extra: flags,
            })?;
            let object = mes_assemble(b, RUNTIME, &format!("{id}-assemble"), assembly.clone())?;
            compiled.insert(source.clone(), (object.clone(), assembly.clone()));
            (object, assembly)
        };
        objects.push(pair.0);
        assemblies.push(pair.1);
    }
    Ok((objects, assemblies))
}

fn mes_runtime_build_libraries(
    b: &mut TransitionBuilder,
    ctx: &MesRuntimeBuildContext,
    installed: &mut Files,
) -> Result<(), RunError> {
    let configure = b.read_source("mes-0.27.1-source", "build-aux/configure-lib.sh")?;
    let libraries = crate::stagex_mes_lib::derive_mes_library_sources(&configure).map_err(|e| error(e.to_string()))?;
    let mut compiled = BTreeMap::<String, (ArtifactRef, ArtifactRef)>::new();
    for library in libraries {
        let (objects, assemblies) = mes_runtime_compile_library(b, ctx, &library.source_paths, &mut compiled)?;
        let id = mes_runtime_library_id(library.name)?;
        let kind = if library.name == "crt1.o" {
            ArtifactKind::Object
        } else {
            ArtifactKind::Archive
        };
        let object = concat(b, RUNTIME, id, &objects, kind)?;
        b.publish(RUNTIME, id, object.clone())?;
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        installed.insert(format!("lib/x86_64-mes/{}", library.name), object);
        let assembly = concat(b, RUNTIME, &format!("{id}-assembly"), &assemblies, ArtifactKind::Text)?;
        if installed.len() >= MAX_MES_INSTALLED_FILES {
            return Err(error("installed Mes runtime file count exceeds bound"));
        }
        installed.insert(format!("lib/x86_64-mes/{}", Path::new(library.name).with_extension("s").display()), assembly);
    }
    Ok(())
}

fn mes_runtime(b: &mut TransitionBuilder, mut files: Files) -> Result<ArtifactRef, RunError> {
    let mut nyacc = mes_runtime_prepare_nyacc(b, &mut files)?;
    let mes_source_tree = tree(b, RUNTIME, "mes-nyacc-bootstrap-modules", &files)?;
    mes_runtime_generate_nyacc_tables(b, &mes_source_tree, &mut nyacc)?;
    let mut installed = mes_runtime_collect_installed(&files, nyacc)?;
    mes_runtime_finalize_modules(b, &files, &mut installed)?;
    let ctx = MesRuntimeBuildContext {
        modules: tree(b, RUNTIME, "mes-installed-compiler-modules", &installed)?,
        source_tree: tree(b, RUNTIME, "mes-runtime-original-sources", &files)?,
    };
    mes_runtime_build_libraries(b, &ctx, &mut installed)?;
    let result = tree(b, RUNTIME, "mes-runtime-installed-tree", &installed)?;
    b.artifacts.insert("mes-runtime-tree".into(), result.clone());
    Ok(result)
}

struct MesCompileRequest<'a> {
    tool: &'a str,
    id: &'a str,
    modules: ArtifactRef,
    source_tree: ArtifactRef,
    path: &'a str,
    extra: Vec<RecipeWord>,
}

fn mes_compile(b: &mut TransitionBuilder, mut req: MesCompileRequest<'_>) -> Result<ArtifactRef, RunError> {
    let executable = b.artifact("mes-m2")?;
    let mut inputs = BTreeMap::from([
        ("modules".into(), req.modules),
        ("source".into(), req.source_tree.clone()),
    ]);
    let unit = if let Some(header) = definition_header(b, req.tool, req.id, &mut req.extra)? {
        // MesCC has no -include option. Preserve its original include search
        // tree while prepending the exact logical path definitions to the unit.
        let source = copy_member(b, CopyMemberRequest {
            tool: req.tool,
            id: &format!("{}-original-unit", req.id),
            reference: req.source_tree,
            path: req.path,
            kind: ArtifactKind::Text,
        })?;
        let unit = concat(b, req.tool, &format!("{}-configured-unit", req.id), &[header, source], ArtifactKind::Text)?;
        inputs.insert("unit.c".into(), unit);
        input("unit.c", "")
    } else {
        input("source", req.path)
    };
    let mut arguments = Vec::with_capacity(9 + req.extra.len());
    arguments.extend([
        literal("--no-auto-compile"),
        literal("-e"),
        literal("main"),
        input("modules", "bin/mescc.scm"),
        literal("--"),
        literal("-S"),
        literal("-o"),
        output("result", ""),
    ]);
    arguments.extend(req.extra);
    arguments.push(unit);
    exec(b, ExecRequest {
        tool: req.tool,
        id: &format!("{}-compile", req.id),
        executable,
        inputs,
        arguments,
        kind: ArtifactKind::Text,
        environment: mes_env("modules", input("modules", "mes/module"), "30000000"),
    })
}

fn mes_assemble(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    assembly: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let executable = b.artifact("stage0-m1")?;
    let definitions = b.artifact("mes-x86_64-m1")?;
    exec(b, ExecRequest {
        tool,
        id,
        executable,
        inputs: BTreeMap::from([("definitions".into(), definitions), ("source".into(), assembly)]),
        arguments: vec![
            literal("--little-endian"),
            literal("--architecture"),
            literal("amd64"),
            literal("-f"),
            input("definitions", ""),
            literal("-f"),
            input("source", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Object,
        environment: BTreeMap::new(),
    })
}

const TCC26_PATCHES: &[(&str, &str, &str)] = &[
    (
        "tcctools.c",
        "    if ((fh = fopen(argv[i_lib], \"wb\")) == NULL)\n    {\n        fprintf(stderr, \"tcc: ar: can't open file %s \\n\", argv[i_lib]);\n        goto the_end;\n    }\n\n",
        "",
    ),
    (
        "tcctools.c",
        "    // write header",
        "    if ((fh = fopen(argv[i_lib], \"wb\")) == NULL)\n    {\n        fprintf(stderr, \"tcc: ar: cannot open file %s \\n\", argv[i_lib]);\n        goto the_end;\n    }\n\n    // write header",
    ),
    ("tccelf.c", "const char filename[]", "const char *filename"),
    (
        "x86_64-gen.c",
        "SValue tmp = vtop[0];",
        "SValue tmp;\n            memcpy(&tmp, &vtop[0], sizeof(SValue));",
    ),
    ("x86_64-gen.c", "tmp = vtop[0];", "memcpy(&tmp, &vtop[0], sizeof(SValue));"),
    ("x86_64-gen.c", "vtop[0] = vtop[-i];", "memcpy(&vtop[0], &vtop[-i], sizeof(SValue));"),
    ("x86_64-gen.c", "vtop[-i] = tmp;", "memcpy(&vtop[-i], &tmp, sizeof(SValue));"),
    ("tccpp.c", "size = size * 2;", "size = size + size;"),
    ("tccelf.c", "size = size * 2;", "size = size + size;"),
    ("libtcc.c", "nb_alloc = nb * 2;", "nb_alloc = nb + nb;"),
    ("tccpp.c", "next->size * 2", "next->size + next->size"),
    ("tccelf.c", "rebuild_hash(s, 2 * nbuckets);", "rebuild_hash(s, nbuckets + nbuckets);"),
    ("x86_64-gen.c", "loc = 0;", "loc = 0;\n    ind = cur_text_section->data_offset;"),
    ("x86_64-gen.c", "g(vtop->c.i & (ll ? 63 : 31));", "g(vtop->c.i);"),
    (
        "libtcc.c",
        "        snprintf(buf, sizeof(buf), fmt, paths[i], filename);",
        "        if (fmt[3] == 'l') {\n            strcpy(buf, paths[i]); strcat(buf, \"/lib\"); strcat(buf, filename); strcat(buf, \".a\");\n        } else {\n            strcpy(buf, paths[i]); strcat(buf, \"/\"); strcat(buf, filename);\n        }",
    ),
    (
        "tccpp.c",
        "    sprintf(buf, \"\\\"%s\\\"\", file->filename);",
        "    buf[0] = '\"'; strcpy(buf + 1, file->filename); strcat(buf, \"\\\"\");",
    ),
    (
        "libtcc.c",
        "ST_FUNC int tcc_add_crt(TCCState *s, const char *filename)\n{\n    if (-1 == tcc_add_library_internal(s, \"%s/%s\",\n        filename, 0, s->crt_paths, s->nb_crt_paths))\n        tcc_error_noabort(\"file '%s' not found\", filename);\n    return 0;\n}",
        "ST_FUNC int tcc_add_crt(TCCState *s, const char *filename)\n{\n    char buf[1024];\n    int i;\n    if (!strcmp(filename, \"crti.o\") || !strcmp(filename, \"crtn.o\"))\n        return 0;\n    for (i = 0; i < s->nb_crt_paths; i++) {\n        strcpy(buf, s->crt_paths[i]); strcat(buf, \"/\"); strcat(buf, filename);\n        if (tcc_add_file_internal(s, buf, AFF_TYPE_BIN) == 0)\n            return 0;\n    }\n    tcc_error_noabort(\"file '%s' not found\", filename);\n    return 0;\n}",
    ),
    (
        "tccgen.c",
        "if (!is_compatible_types(&sym->type, type))",
        "if (0 && !is_compatible_types(&sym->type, type))",
    ),
    (
        "tccelf.c",
        "    if (file_type == TCC_OUTPUT_EXE && s1->static_link)\n        fill_got(s1);",
        "    if (file_type == TCC_OUTPUT_EXE && s1->static_link) {\n        if (s1->plt)\n            relocate_plt(s1);\n        fill_got(s1);\n    }",
    ),
];

fn tcc26_sources(b: &mut TransitionBuilder) -> Result<Files, RunError> {
    let tool = "tinycc-mes-exec";
    let mut files = original_files(b, "tinycc-0.9.26-source")?;
    for (index, (path, old, new)) in TCC26_PATCHES.iter().enumerate() {
        if files.len() >= MAX_TCC_FILES {
            return Err(error("TinyCC source file count exceeds bound"));
        }
        let original = files.get(*path).cloned().ok_or_else(|| error("missing original TinyCC patch target"))?;
        let reference = replace(b, ReplaceRequest {
            tool,
            id: &format!("tinycc26-source-patch-{index}"),
            source: original,
            old,
            new,
        })?;
        files.insert((*path).to_string(), reference);
    }
    files.insert("config.h".into(), text(b, tool, "tinycc26-config", "")?);
    Ok(files)
}

fn unified_libc(b: &mut TransitionBuilder, tool: &str, id: &str, files: &Files) -> Result<ArtifactRef, RunError> {
    let configure = b.read_source("tinycc-mes-0.27.1-source", "build-aux/configure-lib.sh")?;
    let sources =
        crate::stagex_mes_lib::derive_mes_unified_libc_sources(&configure).map_err(|e| error(e.to_string()))?;
    let parts = sources
        .iter()
        .map(|path| files.get(path).cloned().ok_or_else(|| error(format!("missing unified libc source {path}"))))
        .collect::<Result<Vec<_>, _>>()?;
    concat(b, tool, id, &parts, ArtifactKind::Text)
}

fn tcc_defines(version: &str, is_boot: bool) -> Vec<RecipeWord> {
    let prefix = format!("/stagex/tinycc-{version}");
    let mut args = Vec::with_capacity(if is_boot { 36 } else { 32 });
    for value in [
        "BOOTSTRAP=1".into(),
        "HAVE_LONG_LONG=1".into(),
        "TCC_TARGET_X86_64=1".into(),
        format!("CONFIG_TCCDIR=\"{prefix}/lib/mes/tcc\""),
        format!("CONFIG_TCC_CRTPREFIX=\"{prefix}/lib/mes\""),
        "CONFIG_TCC_ELFINTERP=\"/mes/loader\"".into(),
        format!("CONFIG_TCC_SYSINCLUDEPATHS=\"{prefix}/include/mes\""),
        format!("TCC_LIBGCC=\"{prefix}/lib/mes/libc.a\""),
        "CONFIG_TCCBOOT=1".into(),
        "CONFIG_TCC_STATIC=1".into(),
        "CONFIG_USE_LIBGCC=1".into(),
        format!("TCC_VERSION=\"{version}\""),
        "ONE_SOURCE=1".into(),
    ] {
        args.push(literal("-D"));
        args.push(literal(&value));
    }
    if is_boot {
        for value in [
            "HAVE_FLOAT=1".to_string(),
            "HAVE_BITFIELD=1".into(),
            "HAVE_SETJMP=1".into(),
            "TCC_LIBTCC1=\"libtcc1.a\"".into(),
            format!("CONFIG_TCC_LIBPATHS=\"{prefix}/lib/mes:{prefix}/lib/mes/tcc\""),
        ] {
            args.push(literal("-D"));
            args.push(literal(&value));
        }
    } else {
        for value in ["inline=", "CONFIG_SYSROOT=\"/\"", "CONFIG_TCC_LIBTCC1_MES=0"] {
            args.push(literal("-D"));
            args.push(literal(value));
        }
    }
    args
}

struct MesTccRequest<'a> {
    tool: &'a str,
    id: &'a str,
    modules: ArtifactRef,
    sources: ArtifactRef,
    libc_tcc: ArtifactRef,
}

fn mes_tcc_link(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    object: ArtifactRef,
    libc_tcc: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    const MAX_LINK_INPUTS: usize = 32;
    let mut inputs = BTreeMap::from([("object".into(), object), ("libc-tcc".into(), libc_tcc)]);
    for (name, artifact) in [
        ("crt1", "mes-crt1"),
        ("libmescc", "mes-libmescc"),
        ("libc", "mes-libc"),
        ("header", "mes-elf-header"),
        ("footer", "mes-elf-footer"),
    ] {
        if inputs.len() >= MAX_LINK_INPUTS {
            return Err(error("Mes TinyCC link input count exceeds bound"));
        }
        inputs.insert(name.into(), b.artifact(artifact)?);
    }
    let executable = b.artifact("stage0-hex2")?;
    exec(b, ExecRequest {
        tool,
        id: &format!("{id}-link"),
        executable,
        inputs,
        arguments: vec![
            literal("--little-endian"),
            literal("--architecture"),
            literal("amd64"),
            literal("--base-address"),
            literal("0x08048000"),
            literal("-f"),
            input("header", ""),
            literal("-f"),
            input("crt1", ""),
            literal("-f"),
            input("object", ""),
            literal("-f"),
            input("libc-tcc", ""),
            literal("-f"),
            input("libmescc", ""),
            literal("-f"),
            input("libc", ""),
            literal("-f"),
            input("footer", ""),
            literal("-o"),
            output("result", ""),
        ],
        kind: ArtifactKind::Executable,
        environment: BTreeMap::new(),
    })
}

fn mes_tcc(b: &mut TransitionBuilder, req: MesTccRequest<'_>) -> Result<ArtifactRef, RunError> {
    let mut extra = tcc_defines("0.9.26", false);
    extra.extend([
        literal("-I"),
        input("source", "include"),
        literal("-I"),
        input("source", ""),
    ]);
    let assembly = mes_compile(b, MesCompileRequest {
        tool: req.tool,
        id: req.id,
        modules: req.modules,
        source_tree: req.sources,
        path: "tcc.c",
        extra,
    })?;
    let object = mes_assemble(b, req.tool, &format!("{}-assemble", req.id), assembly)?;
    mes_tcc_link(b, req.tool, req.id, object, req.libc_tcc)
}

struct CCompileRequest<'a> {
    tool: &'a str,
    id: &'a str,
    compiler: ArtifactRef,
    source: ArtifactRef,
    path: &'a str,
    extra: Vec<RecipeWord>,
}

fn c_compile(b: &mut TransitionBuilder, mut req: CCompileRequest<'_>) -> Result<ArtifactRef, RunError> {
    let mut args = Vec::with_capacity(10 + req.extra.len());
    args.extend([
        literal("-c"),
        literal("-D"),
        literal("HAVE_CONFIG_H=1"),
        literal("-I"),
        input("source", "include"),
        literal("-I"),
        input("source", "include/linux/x86_64"),
    ]);
    args.append(&mut req.extra);
    args.extend([literal("-o"), output("result", ""), input("source", req.path)]);
    exec(b, ExecRequest {
        tool: req.tool,
        id: req.id,
        executable: req.compiler,
        inputs: BTreeMap::from([("source".into(), req.source)]),
        arguments: args,
        kind: ArtifactKind::Object,
        environment: BTreeMap::new(),
    })
}

fn c_archive(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    compiler: ArtifactRef,
    objects: &[(&str, ArtifactRef)],
) -> Result<ArtifactRef, RunError> {
    const MAX_ARCHIVE_OBJECTS: usize = 4096;
    let mut inputs = Files::new();
    let mut args = Vec::with_capacity(objects.len() + 3);
    args.extend([literal("-ar"), literal("cr"), output("result", "")]);
    for (name, object) in objects {
        if inputs.len() >= MAX_ARCHIVE_OBJECTS {
            return Err(error("archive object count exceeds bound"));
        }
        inputs.insert((*name).into(), object.clone());
        args.push(input(name, ""));
    }
    exec(b, ExecRequest {
        tool,
        id,
        executable: compiler,
        inputs,
        arguments: args,
        kind: ArtifactKind::Archive,
        environment: BTreeMap::new(),
    })
}

struct CTccRequest<'a> {
    tool: &'a str,
    id: &'a str,
    compiler: ArtifactRef,
    sources: ArtifactRef,
    version: &'a str,
}

fn c_tcc(b: &mut TransitionBuilder, req: CTccRequest<'_>) -> Result<ArtifactRef, RunError> {
    const MAX_TCC_INPUTS: usize = 32;
    let mut inputs = BTreeMap::from([("source".into(), req.sources)]);
    let mut args = Vec::with_capacity(64);
    args.extend([
        literal("-static"),
        literal("-nostdlib"),
        literal("-I"),
        input("source", ""),
        literal("-I"),
        input("source", "include"),
        literal("-o"),
        output("result", ""),
    ]);
    args.extend(tcc_defines(req.version, true));
    if req.version == "0.9.27" {
        args.extend([literal("-D"), literal("CONFIG_SYSROOT=\"/\"")]);
    }
    args.extend([literal("-B"), input("source", "runtime"), input("source", "tcc.c")]);
    if req.version == "0.9.27" {
        inputs.insert("va-list.o".into(), b.artifact("tinycc27-va-list")?);
        args.push(input("va-list.o", ""));
    }
    for (name, artifact) in [
        ("crt1.o", "tinycc-crt1"),
        (
            "libc.a",
            if req.version == "0.9.27" {
                "tinycc27-libc"
            } else {
                "tinycc-libc"
            },
        ),
        ("libtcc1.a", "tinycc-libtcc1"),
    ] {
        if inputs.len() >= MAX_TCC_INPUTS {
            return Err(error("TinyCC build input count exceeds bound"));
        }
        inputs.insert(name.into(), b.artifact(artifact)?);
        args.push(input(name, ""));
    }
    exec(b, ExecRequest {
        tool: req.tool,
        id: req.id,
        executable: req.compiler,
        inputs,
        arguments: args,
        kind: ArtifactKind::Executable,
        environment: BTreeMap::new(),
    })
}

struct Tinycc26Bootstrap {
    mes: Files,
    mes_tree: ArtifactRef,
    tcc: Files,
    libc_tcc: ArtifactRef,
    compiler: ArtifactRef,
}

fn tinycc26_prepare_mes_sources(b: &mut TransitionBuilder) -> Result<(Files, ArtifactRef), RunError> {
    let mut mes = mes_sources(b, "tinycc-mes-exec", "tinycc-mes-0.27.1-source", "tinycc26-mes")?;
    let lib = mes.get("include/mes/lib.h").cloned().ok_or_else(|| error("missing original Mes lib.h"))?;
    mes.insert(
        "include/mes/lib.h".into(),
        replace(b, ReplaceRequest {
            tool: "tinycc-mes-exec",
            id: "tinycc26-oputs-prototype",
            source: lib,
            old: "int oputs (char const *s);\n",
            new: "",
        })?,
    );
    let unified = unified_libc(b, "tinycc-runtime-exec", "tinycc26-unified-libc", &mes)?;
    mes.insert("unified-libc.c".into(), unified);
    let mes_tree = tree(b, "tinycc-mes-exec", "tinycc26-mes-source-tree", &mes)?;
    Ok((mes, mes_tree))
}

fn tinycc26_build_abort_libc(
    b: &mut TransitionBuilder,
    modules: &ArtifactRef,
    mes_tree: &ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let abort_flags = vec![
        literal("-D"),
        literal("HAVE_CONFIG_H=1"),
        literal("-I"),
        input("source", "include"),
        literal("-I"),
        input("source", "include/linux/x86_64"),
    ];
    let abort = mes_compile(b, MesCompileRequest {
        tool: "tinycc-mes-exec",
        id: "tinycc26-abort",
        modules: modules.clone(),
        source_tree: mes_tree.clone(),
        path: "lib/stdlib/abort.c",
        extra: abort_flags,
    })?;
    let abort = mes_assemble(b, "tinycc-mes-exec", "tinycc26-abort-assemble", abort)?;
    let libc_tcc = b.artifact("mes-libc-tcc")?;
    concat(b, "tinycc-mes-exec", "tinycc26-libc-tcc-abort", &[libc_tcc, abort], ArtifactKind::Archive)
}

fn tinycc26_build_mes_compiler(
    b: &mut TransitionBuilder,
    modules: &ArtifactRef,
) -> Result<Tinycc26Bootstrap, RunError> {
    let (mes, mes_tree) = tinycc26_prepare_mes_sources(b)?;
    let libc_tcc = tinycc26_build_abort_libc(b, modules, &mes_tree)?;
    let mut tcc = tcc26_sources(b)?;
    for (path, reference) in &mes {
        if path.starts_with("include/") {
            if tcc.len() >= MAX_TCC_FILES {
                return Err(error("TinyCC source file count exceeds bound"));
            }
            tcc.insert(path.clone(), reference.clone());
        }
    }
    let tcc_tree = tree(b, "tinycc-mes-exec", "tinycc26-source-tree", &tcc)?;
    let compiler = mes_tcc(b, MesTccRequest {
        tool: "tinycc-mes-exec",
        id: "tcc-mes",
        modules: modules.clone(),
        sources: tcc_tree,
        libc_tcc: libc_tcc.clone(),
    })?;
    b.publish("tinycc-mes-exec", "tcc-mes", compiler.clone())?;
    b.dispose_input(
        "tinycc-mes-exec",
        "mescc-entrypoint",
        "the expansion compiles tcc through the modelled Mes module pipeline instead of executing the original mescc entry-point script",
    );
    observe(b, ObserveRequest {
        tool: "tinycc-mes-exec",
        id: "tcc-mes-version",
        executable: compiler.clone(),
        inputs: Files::new(),
        arguments: vec![literal("-version")],
        expected_exit_code: 0,
    })?;
    Ok(Tinycc26Bootstrap {
        mes,
        mes_tree,
        tcc,
        libc_tcc,
        compiler,
    })
}

struct Tinycc26RuntimeItem<'a> {
    id: &'a str,
    path: &'a str,
    extra: Vec<RecipeWord>,
    is_archive: bool,
}

fn tinycc26_build_runtime_item(
    b: &mut TransitionBuilder,
    mes_tree: &ArtifactRef,
    compiler: &ArtifactRef,
    item: Tinycc26RuntimeItem<'_>,
) -> Result<(), RunError> {
    let object = c_compile(b, CCompileRequest {
        tool: "tinycc-runtime-exec",
        id: &format!("{}-compile", item.id),
        compiler: compiler.clone(),
        source: mes_tree.clone(),
        path: item.path,
        extra: item.extra,
    })?;
    if item.id == "tinycc-libtcc1" {
        b.artifacts.insert("tinycc-libtcc1-object".into(), object.clone());
        let members = tree(
            b,
            "tinycc-runtime-exec",
            "tinycc-libtcc1-objects",
            &BTreeMap::from([("libtcc1.o".into(), object.clone())]),
        )?;
        b.artifacts.insert("tinycc-libtcc1-objects".into(), members);
    }
    let object_name = Path::new(item.path).file_name().ok_or_else(|| error("missing runtime source filename"))?;
    let object_name = Path::new(object_name)
        .with_extension("o")
        .to_str()
        .ok_or_else(|| error("non-UTF8 runtime object filename"))?
        .to_string();
    let result = if item.is_archive {
        c_archive(b, "tinycc-runtime-exec", &format!("{}-archive", item.id), compiler.clone(), &[(
            &object_name,
            object,
        )])?
    } else {
        object
    };
    b.publish("tinycc-runtime-exec", item.id, result)
}

fn tinycc26_build_runtime(
    b: &mut TransitionBuilder,
    mes_tree: &ArtifactRef,
    compiler: &ArtifactRef,
    tcc: &mut Files,
) -> Result<(), RunError> {
    let items = [
        Tinycc26RuntimeItem {
            id: "tinycc-crt1",
            path: "lib/linux/x86_64-mes-gcc/crt1.c",
            extra: vec![],
            is_archive: false,
        },
        Tinycc26RuntimeItem {
            id: "tinycc-libtcc1",
            path: "lib/libtcc1.c",
            extra: vec![
                literal("-D"),
                literal("HAVE_LONG_LONG=1"),
                literal("-D"),
                literal("HAVE_FLOAT=1"),
            ],
            is_archive: true,
        },
        Tinycc26RuntimeItem {
            id: "tinycc-libc",
            path: "unified-libc.c",
            extra: vec![],
            is_archive: true,
        },
        Tinycc26RuntimeItem {
            id: "tinycc-libgetopt",
            path: "lib/posix/getopt.c",
            extra: vec![],
            is_archive: true,
        },
    ];
    for item in items {
        tinycc26_build_runtime_item(b, mes_tree, compiler, item)?;
    }
    for id in ["tinycc-crti", "tinycc-crtn"] {
        let empty = text(b, "tinycc-runtime-exec", id, "")?;
        b.artifacts.insert(id.into(), empty);
    }
    for (path, id) in [
        ("runtime/crt1.o", "tinycc-crt1"),
        ("runtime/crti.o", "tinycc-crti"),
        ("runtime/crtn.o", "tinycc-crtn"),
        ("runtime/libc.a", "tinycc-libc"),
        ("runtime/libtcc1.a", "tinycc-libtcc1"),
    ] {
        if tcc.len() >= MAX_TCC_FILES {
            return Err(error("TinyCC source file count exceeds bound"));
        }
        tcc.insert(path.into(), b.artifact(id)?);
    }
    Ok(())
}

fn tinycc26_build_boot0(b: &mut TransitionBuilder, compiler: ArtifactRef, tcc: &Files) -> Result<(), RunError> {
    let tcc_tree = tree(b, "tinycc-boot0-exec", "tinycc26-boot-source-tree", tcc)?;
    let boot0 = c_tcc(b, CTccRequest {
        tool: "tinycc-boot0-exec",
        id: "tcc-boot0-build",
        compiler,
        sources: tcc_tree,
        version: "0.9.26",
    })?;
    observe(b, ObserveRequest {
        tool: "tinycc-boot0-exec",
        id: "tcc-boot0-version",
        executable: boot0.clone(),
        inputs: Files::new(),
        arguments: vec![literal("-version")],
        expected_exit_code: 0,
    })?;
    b.publish("tinycc-boot0-exec", "tcc-boot0", boot0)?;
    b.dispose_input(
        "tinycc-runtime-exec",
        "mes-crt1",
        "the runtime builds its own crt1 from the tinycc sources; the Mes runtime crt1 is not linked into the tinycc runtime objects",
    );
    b.dispose_input(
        "tinycc-runtime-exec",
        "mes-libc-tcc",
        "the Mes libc+tcc archive is consumed by the tcc-mes node that links that compiler; this runtime node links its own objects",
    );
    Ok(())
}

fn tinycc26_build_final(
    b: &mut TransitionBuilder,
    modules: ArtifactRef,
    boot: Tinycc26Bootstrap,
) -> Result<(), RunError> {
    b.dispose_input(
        "tinycc-final-exec",
        "tcc-boot0",
        "the final tcc is rebuilt from the same 0.9.26 sources through the Mes module pipeline; the boot0 compiler is not run as a driver",
    );
    b.dispose_input(
        "tinycc-final-exec",
        "tcc-mes",
        "the final tcc is rebuilt from the same 0.9.26 sources through the Mes module pipeline; the Mes tcc executable is not run as a driver",
    );
    let tcc_tree = tree(b, "tinycc-final-exec", "tinycc26-final-source-tree", &boot.tcc)?;
    let final_tcc = mes_tcc(b, MesTccRequest {
        tool: "tinycc-final-exec",
        id: "tinycc26-final",
        modules,
        sources: tcc_tree,
        libc_tcc: boot.libc_tcc,
    })?;
    observe(b, ObserveRequest {
        tool: "tinycc-final-exec",
        id: "tinycc26-final-version",
        executable: final_tcc.clone(),
        inputs: Files::new(),
        arguments: vec![literal("-version")],
        expected_exit_code: 0,
    })?;
    b.publish("tinycc-final-exec", "tinycc-0.9.26", final_tcc)?;
    let include_files = boot
        .mes
        .iter()
        .filter_map(|(path, reference)| path.strip_prefix("include/").map(|path| (path.to_string(), reference.clone())))
        .collect();
    let includes = tree(b, "tinycc-final-exec", "tinycc26-includes", &include_files)?;
    b.artifacts.insert("tinycc26-include-tree".into(), includes);
    Ok(())
}

fn tinycc26(b: &mut TransitionBuilder, modules: ArtifactRef) -> Result<(), RunError> {
    let mut boot = tinycc26_build_mes_compiler(b, &modules)?;
    tinycc26_build_runtime(b, &boot.mes_tree, &boot.compiler, &mut boot.tcc)?;
    tinycc26_build_boot0(b, boot.compiler.clone(), &boot.tcc)?;
    tinycc26_build_final(b, modules, boot)
}

struct Patch27Hunk<'a> {
    path: &'a str,
    hunk: usize,
    old: String,
    new: String,
}

fn parse_patch27_hunk(lines: &[&str], index: &mut usize) -> Result<(String, String), RunError> {
    let mut old = String::with_capacity(256);
    let mut new = String::with_capacity(256);
    *index += 1;
    while *index < lines.len() && !lines[*index].starts_with("@@ ") && !lines[*index].starts_with("diff --git ") {
        let line = lines[*index];
        match line.as_bytes().first() {
            Some(b' ') => {
                old.push_str(&line[1..]);
                old.push('\n');
                new.push_str(&line[1..]);
                new.push('\n');
            }
            Some(b'-') => {
                old.push_str(&line[1..]);
                old.push('\n');
            }
            Some(b'+') => {
                new.push_str(&line[1..]);
                new.push('\n');
            }
            Some(b'\\') => {
                return Err(error("non-newline TinyCC patch hunks require explicit source handling"));
            }
            _ => return Err(error("malformed original TinyCC patch hunk")),
        }
        *index += 1;
    }
    Ok((old, new))
}

fn apply_patch27_hunk(b: &mut TransitionBuilder, files: &mut Files, patch: Patch27Hunk<'_>) -> Result<(), RunError> {
    let source = files
        .get(patch.path)
        .cloned()
        .ok_or_else(|| error(format!("missing original patch target {}", patch.path)))?;
    let executable = b.artifact("early-executable-copy")?;
    let patch_source = b.source("tinycc-0.9.27-stagex-patch")?;
    let old = b.authored(&format!("instructions/tinycc27-hunk-{}-old.txt", patch.hunk), patch.old)?;
    let new = b.authored(&format!("instructions/tinycc27-hunk-{}-new.txt", patch.hunk), patch.new)?;
    let patched = exec(b, ExecRequest {
        tool: "tinycc27-build-exec",
        id: &format!("tinycc27-source-patch-{}", patch.hunk),
        executable,
        inputs: BTreeMap::from([
            ("source".into(), source),
            ("patch".into(), patch_source),
            ("match".into(), old),
            ("replacement".into(), new),
        ]),
        arguments: vec![
            literal("replace"),
            input("source", ""),
            output("result", ""),
            input("match", ""),
            input("replacement", ""),
        ],
        kind: ArtifactKind::Text,
        environment: BTreeMap::new(),
    })?;
    // The lineage binds the StageX patch source to this tool. Each leaf
    // command carries one derived hunk, so the patch itself is consumed
    // as the command's standard input: the dependency edge is real and
    // the `replace` helper reads its operands, never stdin.
    if let Some(step) = b.recipe.steps.last_mut()
        && let RecipeOperation::Exec { stdin_input, .. } = &mut step.operation
    {
        *stdin_input = Some("patch".into());
    }
    files.insert(patch.path.into(), patched);
    Ok(())
}

fn patch27(b: &mut TransitionBuilder) -> Result<Files, RunError> {
    let mut files = original_files(b, "tinycc-0.9.27-source")?;
    let patch = b.read_source("tinycc-0.9.27-stagex-patch", "")?;
    let lines = patch.lines().collect::<Vec<_>>();
    let mut index = 0;
    let mut hunk = 0;
    let mut path = String::new();
    while index < lines.len() {
        let line = lines[index];
        if let Some(file) = line.strip_prefix("+++ b/patched/") {
            path = file.into();
        }
        if line.starts_with("@@ ") {
            let (old, new) = parse_patch27_hunk(&lines, &mut index)?;
            apply_patch27_hunk(b, &mut files, Patch27Hunk {
                path: &path,
                hunk,
                old,
                new,
            })?;
            hunk += 1;
            continue;
        }
        index += 1;
    }
    if hunk == 0 {
        return Err(error("original TinyCC patch contains no transformations"));
    }
    files.insert("config.h".into(), text(b, "tinycc27-build-exec", "tinycc27-config", "")?);
    Ok(files)
}

struct ObserveRequest<'a> {
    tool: &'a str,
    id: &'a str,
    executable: ArtifactRef,
    inputs: Files,
    arguments: Vec<RecipeWord>,
    expected_exit_code: i32,
}

fn observe(b: &mut TransitionBuilder, mut req: ObserveRequest<'_>) -> Result<ArtifactRef, RunError> {
    req.inputs.insert("exe".into(), req.executable);
    Ok(b.add(req.tool, RecipeStep {
        id: req.id.into(),
        inputs: req.inputs,
        outputs: BTreeMap::from([
            ("stdout".into(), spec(ArtifactKind::Text)),
            ("stderr".into(), spec(ArtifactKind::Text)),
        ]),
        operation: RecipeOperation::Exec {
            invocation_input: None,
            command_state: None,
            executable_input: "exe".into(),
            arguments: req.arguments,
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
            output_seeds: BTreeMap::new(),
            guard: None,
            merge_stderr: false,
            cwd_input: None,
            cwd_output: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact {
                code: req.expected_exit_code,
            },
        },
    })?["stdout"]
        .clone())
}

fn tinycc27_prepare_mes_sources(b: &mut TransitionBuilder, tool: &str) -> Result<Files, RunError> {
    let mut mes = mes_sources(b, tool, "tinycc-mes-0.27.1-source", "tinycc27-mes")?;
    let header = b.authored(
        "helpers/tinycc27-stdarg.h",
        std::str::from_utf8(crate::stagex_tinycc27::TINYCC27_STDARG_HEADER)
            .map_err(|e| error(e.to_string()))?
            .into(),
    )?;
    let va_list = b.authored(
        "helpers/tinycc27-va-list.c",
        std::str::from_utf8(crate::stagex_tinycc27::TINYCC27_VA_LIST_SOURCE)
            .map_err(|e| error(e.to_string()))?
            .into(),
    )?;
    mes.insert("include/stdarg.h".into(), header);
    mes.insert("va_list.c".into(), va_list);
    let exit = mes
        .get("lib/linux/x86_64-mes-gcc/_exit.c")
        .cloned()
        .ok_or_else(|| error("missing Mes exit source"))?;
    let exit = replace(b, ReplaceRequest {
        tool,
        id: "tinycc27-exit-outputs",
        source: exit,
        old: ": // no outputs \"=\" (r)",
        new: ": // no outputs",
    })?;
    let exit = replace(b, ReplaceRequest {
        tool,
        id: "tinycc27-exit-clobbers",
        source: exit,
        old: ": \"rm\" (code)",
        new: ": \"r\" (code)\n       : \"rax\", \"rdi\"",
    })?;
    mes.insert("lib/linux/x86_64-mes-gcc/_exit.c".into(), exit);
    let unified = unified_libc(b, tool, "tinycc27-unified-libc", &mes)?;
    mes.insert("unified-libc.c".into(), unified);
    Ok(mes)
}

fn tinycc27_build_runtime(b: &mut TransitionBuilder, compiler: &ArtifactRef) -> Result<Files, RunError> {
    let tool = "tinycc27-runtime-exec";
    b.dispose_input(
        tool,
        "tinycc-crt1",
        "the runtime stages crt1 into the source map and the tinycc27-build-exec node consumes it through that source tree",
    );
    b.dispose_input(
        tool,
        "tinycc-libtcc1",
        "the runtime stages libtcc1 into the source map and the tinycc27-build-exec node consumes it through that source tree",
    );
    let mes = tinycc27_prepare_mes_sources(b, tool)?;
    let sources = tree(b, tool, "tinycc27-mes-source-tree", &mes)?;
    let va_list = c_compile(b, CCompileRequest {
        tool,
        id: "tinycc27-va-list-compile",
        compiler: compiler.clone(),
        source: sources.clone(),
        path: "va_list.c",
        extra: Vec::new(),
    })?;
    b.publish(tool, "tinycc27-va-list", va_list.clone())?;
    let libc = c_compile(b, CCompileRequest {
        tool,
        id: "tinycc27-libc-compile",
        compiler: compiler.clone(),
        source: sources,
        path: "unified-libc.c",
        extra: vec![literal("-w")],
    })?;
    let archive = c_archive(b, tool, "tinycc27-libc-archive", compiler.clone(), &[
        ("va_list.o", va_list),
        ("unified-libc.o", libc),
    ])?;
    b.publish(tool, "tinycc27-libc", archive)?;
    Ok(mes)
}

fn tinycc27_build_compiler(
    b: &mut TransitionBuilder,
    compiler: ArtifactRef,
    mes: &Files,
) -> Result<ArtifactRef, RunError> {
    let mut tcc = patch27(b)?;
    for (path, reference) in mes {
        if path.starts_with("include/") {
            if tcc.len() >= MAX_TCC_FILES {
                return Err(error("TinyCC source file count exceeds bound"));
            }
            tcc.insert(path.clone(), reference.clone());
        }
    }
    for (path, id) in [
        ("runtime/crt1.o", "tinycc-crt1"),
        ("runtime/crti.o", "tinycc-crti"),
        ("runtime/crtn.o", "tinycc-crtn"),
        ("runtime/libc.a", "tinycc27-libc"),
        ("runtime/libtcc1.a", "tinycc-libtcc1"),
    ] {
        if tcc.len() >= MAX_TCC_FILES {
            return Err(error("TinyCC source file count exceeds bound"));
        }
        tcc.insert(path.into(), b.artifact(id)?);
    }
    let sources = tree(b, "tinycc27-build-exec", "tinycc27-source-tree", &tcc)?;
    let tcc = c_tcc(b, CTccRequest {
        tool: "tinycc27-build-exec",
        id: "tinycc27-compiler-build",
        compiler,
        sources,
        version: "0.9.27",
    })?;
    b.publish("tinycc27-build-exec", "tinycc-0.9.27", tcc.clone())?;
    let alias = executable_copy(b, "tinycc27-build-exec", "tinycc27-compiler-alias", tcc.clone())?;
    b.publish("tinycc27-build-exec", "tinycc27-alias", alias)?;
    let includes = mes
        .iter()
        .filter_map(|(path, reference)| path.strip_prefix("include/").map(|path| (path.to_string(), reference.clone())))
        .collect();
    let includes = tree(b, "tinycc27-build-exec", "tinycc27-includes", &includes)?;
    b.artifacts.insert("tinycc27-include-tree".into(), includes);
    Ok(tcc)
}

fn tinycc27_smoke_tests(b: &mut TransitionBuilder, tcc: ArtifactRef) -> Result<(), RunError> {
    observe(b, ObserveRequest {
        tool: "tinycc27-smoke-exec",
        id: "tinycc27-version",
        executable: tcc.clone(),
        inputs: Files::new(),
        arguments: vec![literal("-version")],
        expected_exit_code: 0,
    })?;
    let positive = b.authored(
        "helpers/tinycc27-positive.c",
        std::str::from_utf8(crate::stagex_tinycc27::TINYCC27_POSITIVE_SMOKE_SOURCE)
            .map_err(|e| error(e.to_string()))?
            .into(),
    )?;
    let negative = b.authored(
        "helpers/tinycc27-malformed.c",
        std::str::from_utf8(crate::stagex_tinycc27::TINYCC27_MALFORMED_SMOKE_SOURCE)
            .map_err(|e| error(e.to_string()))?
            .into(),
    )?;
    let object = exec(b, ExecRequest {
        tool: "tinycc27-smoke-exec",
        id: "tinycc27-positive-compile",
        executable: tcc.clone(),
        inputs: BTreeMap::from([("source.c".into(), positive)]),
        arguments: vec![
            literal("-c"),
            literal("-o"),
            output("result", ""),
            input("source.c", ""),
        ],
        kind: ArtifactKind::Object,
        environment: BTreeMap::new(),
    })?;
    b.publish("tinycc27-smoke-exec", "tinycc27-positive-object", object)?;
    observe(b, ObserveRequest {
        tool: "tinycc27-smoke-exec",
        id: "tinycc27-negative-compile",
        executable: tcc,
        inputs: BTreeMap::from([("source.c".into(), negative)]),
        arguments: vec![
            literal("-c"),
            input("source.c", ""),
            literal("-o"),
            literal("malformed.o"),
        ],
        expected_exit_code: 1,
    })?;
    Ok(())
}

fn tinycc27(b: &mut TransitionBuilder) -> Result<(), RunError> {
    let compiler = b.artifact("tinycc-0.9.26")?;
    let mes = tinycc27_build_runtime(b, &compiler)?;
    let tcc = tinycc27_build_compiler(b, compiler, &mes)?;
    tinycc27_smoke_tests(b, tcc)
}

pub(super) fn extend(builder: &mut TransitionBuilder, _request: &AuthoringRequest<'_>) -> Result<(), RunError> {
    stage0(builder)?;
    let mes = mes_bootstrap(builder)?;
    let modules = mes_runtime(builder, mes)?;
    tinycc26(builder, modules)?;
    tinycc27(builder)
}

const EARLY_COPY_SOURCE: &str = r###"/* M2-compatible copying and source transformations; never launches a child. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>
#include "M2libc/bootstrappable.h"
char* read_text(char* path)
{
    FILE* file = fopen(path, "r");
    require(file != NULL, "cannot open text operand\n");
    require(fseek(file, 0, SEEK_END) == 0, "cannot seek text operand\n");
    int length = ftell(file);
    require(length >= 0, "invalid text operand size\n");
    char* value = calloc(length + 1, 1);
    require(value != NULL, "cannot allocate text operand\n");
    rewind(file);
    require(fread(value, 1, length, file) == length, "cannot read text operand\n");
    fclose(file);
    return value;
}
int main(int argc, char** argv)
{
    if(argc == 6)
    {
        require(match(argv[1], "replace"), "unknown source operation\n");
        char* source_text = read_text(argv[2]);
        char* pattern = read_text(argv[4]);
        char* replacement = read_text(argv[5]);
        int size = strlen(source_text);
        int pattern_size = strlen(pattern);
        require(pattern_size > 0, "empty source pattern\n");
        FILE* result = fopen(argv[3], "w");
        require(result != NULL, "cannot open transformed source\n");
        int at = 0;
        int found = 0;
        while(at < size)
        {
            if((at + pattern_size <= size) && (strncmp(source_text + at, pattern, pattern_size) == 0))
            {
                fputs(replacement, result);
                at = at + pattern_size;
                found = 1;
            }
            else
            {
                fputc(source_text[at], result);
                at = at + 1;
            }
        }
        require(found, "original source pattern missing\n");
        require(fclose(result) == 0, "cannot close transformed source\n");
        return 0;
    }
    if(argc == 4)
    {
        require(match(argv[1], "defines"), "unknown source operation\n");
        char* definitions = read_text(argv[2]);
        FILE* result = fopen(argv[3], "w");
        require(result != NULL, "cannot open definitions header\n");
        int at = 0;
        while(definitions[at] != 0)
        {
            fputs("#define ", result);
            while((definitions[at] != 0) && (definitions[at] != '='))
            {
                require(definitions[at] != '\n', "definition lacks value\n");
                fputc(definitions[at], result);
                at = at + 1;
            }
            require(definitions[at] == '=', "definition lacks value\n");
            fputc(' ', result);
            at = at + 1;
            while((definitions[at] != 0) && (definitions[at] != '\n'))
            {
                fputc(definitions[at], result);
                at = at + 1;
            }
            fputc('\n', result);
            if(definitions[at] == '\n') at = at + 1;
        }
        require(fclose(result) == 0, "cannot close definitions header\n");
        return 0;
    }
    require(argc == 3, "copy-executable INPUT OUTPUT\n");
    FILE* source = fopen(argv[1], "r");
    require(source != NULL, "cannot open copy source\n");
    FILE* destination = fopen(argv[2], "w");
    require(destination != NULL, "cannot open copy destination\n");
    int c = fgetc(source);
    while(c != EOF)
    {
        fputc(c, destination);
        c = fgetc(source);
    }
    fclose(source);
    fclose(destination);
    require(chmod(argv[2], 0700) == 0, "cannot set executable mode\n");
    return 0;
}
"###;

fn executable_copy(
    b: &mut TransitionBuilder,
    tool: &str,
    id: &str,
    source: ArtifactRef,
) -> Result<ArtifactRef, RunError> {
    let executable = b.artifact("early-executable-copy")?;
    exec(b, ExecRequest {
        tool,
        id,
        executable,
        inputs: BTreeMap::from([("source".into(), source)]),
        arguments: vec![input("source", ""), output("result", "")],
        kind: ArtifactKind::Executable,
        environment: BTreeMap::new(),
    })
}
