//! Direct native archive leaves and original-cc process continuation support.
//! This module does not synthesize Cargo metadata. The original build script
//! must complete with these products before its stdout can authorize metadata.
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::input;
use super::literal as lit;
use super::output_root as output;
use super::runtime_word;
use crate::errors::RunError;
use crate::source_built_native_programs::phases::GccExpansion;
use crate::source_built_native_programs::phases::GccInvocation;
use crate::source_built_native_programs::phases::GccPhase;
use crate::source_built_native_programs::phases::append_gcc_request_invocation;
use crate::source_built_native_programs::phases::gcc_phase_output;
use crate::source_built_recipe::ArtifactKind;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::RecipeExitPolicy;
use crate::source_built_recipe::RecipeGuard;
use crate::source_built_recipe::RecipeGuardCondition;
use crate::source_built_recipe::RecipeOperation;
use crate::source_built_recipe::RecipeOutput;
use crate::source_built_recipe::RecipePhaseState;
use crate::source_built_recipe::RecipeStep;
use crate::source_built_recipe::RecipeWord;
use crate::source_built_recipe::SourceRecipe;
use crate::source_built_recipe::error;
use crate::source_built_recipe::relative;

const BYTES_MAX: u64 = 512 * 1024 * 1024;

/// All compiler defaults, include directories and runtime mounts are bound by
/// the caller from the original source-owned compiler and cc policies.
/// In particular, there is no ambient GCC search, version query or flag table.
#[derive(Clone)]
pub(crate) struct NativeToolchain {
    pub driver: ArtifactRef,
    pub splitter: ArtifactRef,
    pub cc1: ArtifactRef,
    pub cc1_image: RecipeWord,
    pub assembler: ArtifactRef,
    pub archiver: ArtifactRef,
    pub inputs: BTreeMap<String, ArtifactRef>,
    pub arguments: Vec<RecipeWord>,
    pub environment: BTreeMap<String, RecipeWord>,
    pub runtime_mounts: BTreeMap<String, String>,
    pub assembler_arguments: Vec<RecipeWord>,
}

fn product(stage: &str, step: &str, name: &str) -> ArtifactRef {
    ArtifactRef::Produced {
        action_id: format!("{stage}/{step}"),
        output_id: name.into(),
    }
}
fn produced(reference: &ArtifactRef) -> Result<(), RunError> {
    if matches!(reference, ArtifactRef::Produced { .. }) {
        Ok(())
    } else {
        Err(error("native generator, compiler and object authority must be Produced"))
    }
}
fn outputs(name: &str, kind: ArtifactKind, bytes_max: u64) -> BTreeMap<String, RecipeOutput> {
    BTreeMap::from([
        (name.into(), RecipeOutput { kind, bytes_max }),
        ("stdout".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: BYTES_MAX,
        }),
        ("stderr".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: BYTES_MAX,
        }),
        ("exit-status".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: 4,
        }),
    ])
}
fn merge(inputs: &mut BTreeMap<String, ArtifactRef>, name: &str, value: ArtifactRef) -> Result<(), RunError> {
    if inputs.insert(name.into(), value).is_some() {
        return Err(error(format!("duplicate native input {name}")));
    }
    Ok(())
}

/// A source-owned, pure-I/O boundary for cc's original Command values. The
/// compiler request is emitted by original cc code; replies contain exclusively
/// actual direct-leaf products. Every replay checks exact argv/environment/cwd.
/// An absent next reply is a phase boundary (75), not successful compilation.
/// This ABI intentionally does not choose a recipe's finite command inventory.
pub(crate) const CC_PROCESS_SOURCE: &str = r###"
use std::{collections::BTreeMap, ffi::OsStr, fs, io, path::Path, process::{Command, Output}, sync::atomic::{AtomicUsize, Ordering}};
use std::os::unix::{ffi::OsStrExt, process::ExitStatusExt};
static RANDOM_NEXT: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn random(original: impl FnOnce() -> u64) -> u64 {
    fn value(ordinal: usize, original: impl FnOnce() -> u64) -> io::Result<u64> {
        let name = ordinal.to_string();
        let previous = std::env::var_os("MANTLE_CC_PHASE_STATE");
        let saved = previous.map(|root| fs::read_to_string(Path::new(&root).join(".mantle-cc-random").join(&name)));
        let value = match saved {
            Some(Ok(text)) => text.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid original cc random state"))?,
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => original(),
        };
        let out = std::env::var_os("OUT_DIR").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing original cc OUT_DIR"))?;
        let state = Path::new(&out).join(".mantle-cc-random");
        fs::create_dir_all(&state)?;
        fs::write(state.join(name), format!("{value}\n"))?;
        Ok(value)
    }
    value(RANDOM_NEXT.fetch_add(1, Ordering::SeqCst), original).unwrap_or_else(|error| panic!("original cc phase random state: {}", error))
}
fn next_command() -> io::Result<usize> {
    let out = std::env::var_os("OUT_DIR").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing original process OUT_DIR"))?;
    let directory = Path::new(&out).join(".mantle-cc-random");
    fs::create_dir_all(&directory)?;
    let path = directory.join(".process-index");
    let ordinal: usize = match fs::read_to_string(&path) {
        Ok(value) => value.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid original process ordinal"))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    let next = ordinal.checked_add(1).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "original process ordinal overflow"))?;
    fs::write(path, format!("{next}\n"))?;
    Ok(ordinal)
}
fn bytes(out: &mut Vec<u8>, word: &OsStr) {
    let word = word.as_bytes(); out.extend_from_slice(&(word.len() as u64).to_le_bytes()); out.extend_from_slice(word);
}
fn request(command: &Command) -> io::Result<Vec<u8>> {
    let mut out = b"mantle-cc-process-v1\0".to_vec();
    bytes(&mut out, command.get_program());
    let args: Vec<_> = command.get_args().collect(); out.extend_from_slice(&(args.len() as u64).to_le_bytes());
    for arg in args { bytes(&mut out, arg); }
    let cwd = match command.get_current_dir() { Some(path) => path.to_path_buf(), None => std::env::current_dir()? };
    bytes(&mut out, cwd.as_os_str());
    let mut env = std::env::vars_os().collect::<BTreeMap<_, _>>();
    for (key, value) in command.get_envs() { if let Some(value) = value { env.insert(key.into(), value.into()); } else { env.remove(key); } }
    env.remove(OsStr::new("MANTLE_CC_REPLIES")); env.remove(OsStr::new("MANTLE_CC_REQUEST"));
    env.remove(OsStr::new("MANTLE_CC_PHASE_STATE"));
    env.remove(OsStr::new("MANTLE_CAIRN_SCRIPT_ENV")); env.remove(OsStr::new("MANTLE_CAIRN_COMPILE_ENV"));
    out.extend_from_slice(&(env.len() as u64).to_le_bytes());
    for (key, value) in env { bytes(&mut out, &key); bytes(&mut out, &value); }
    Ok(out)
}
fn install(source: &Path, destination: &Path, complete: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if complete {
        match fs::symlink_metadata(destination) {
            Ok(prior) if prior.is_dir() != metadata.is_dir() || prior.file_type().is_symlink() => {
                if prior.is_dir() { fs::remove_dir_all(destination)?; } else { fs::remove_file(destination)?; }
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    if metadata.is_dir() {
        fs::create_dir_all(destination)?;
        if complete {
            for entry in fs::read_dir(destination)? {
                let entry = entry?;
                if !source.join(entry.file_name()).try_exists()? {
                    let prior = fs::symlink_metadata(entry.path())?;
                    if prior.is_dir() { fs::remove_dir_all(entry.path())?; } else { fs::remove_file(entry.path())?; }
                }
            }
        }
        let mut entries = fs::read_dir(source)?.collect::<Result<Vec<_>, _>>()?; entries.sort_by_key(|entry| entry.file_name());
        for entry in entries { install(&entry.path(), &destination.join(entry.file_name()), complete)?; }
    } else if metadata.is_file() {
        if let Some(parent) = destination.parent() { fs::create_dir_all(parent)?; }
        fs::copy(source, destination)?;
    } else { return Err(io::Error::new(io::ErrorKind::InvalidData, "non-regular cc replay product")); }
    Ok(())
}
pub(crate) fn output(command: &mut Command) -> io::Result<Output> {
    let ordinal = next_command()?;
    let root = std::env::var_os("MANTLE_CC_REPLIES").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing cc replies input"))?;
    let reply = Path::new(&root).join(ordinal.to_string());
    let actual = request(command)?;
    match fs::read(reply.join("request")) {
        Ok(expected) if expected == actual => (),
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "original cc command does not match source-authored reply")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let destination = std::env::var_os("MANTLE_CC_REQUEST").ok_or(error)?;
            fs::write(destination, actual)?; std::process::exit(75);
        },
        Err(error) => return Err(error),
    }
    let code: i32 = fs::read_to_string(reply.join("status"))?.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid cc reply status"))?;
    if !(0..=255).contains(&code) { return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid cc reply status")); }
    let state = reply.join("state");
    let files = reply.join("files");
    let complete = state.try_exists()?;
    if complete || files.try_exists()? {
        let out = std::env::var_os("OUT_DIR").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing original OUT_DIR"))?;
        install(if complete { &state } else { &files }, Path::new(&out), complete)?;
    }
    Ok(Output { status: std::process::ExitStatus::from_raw(code << 8), stdout: fs::read(reply.join("stdout"))?, stderr: fs::read(reply.join("stderr"))? })
}
"###;

const CC_COMMAND_HELPERS_WAIT_BEFORE: &str =
    "    let mut child = spawn(cmd, cargo_output)?;\n    wait_on_child(cmd, &mut child, cargo_output)";
const CC_COMMAND_HELPERS_WAIT_AFTER: &str = r#"    cargo_output.print_debug(&format_args!("running: {cmd:?}"));
    let result = crate::mantle_process::output(cmd)
        .map_err(|e| Error::new(ErrorKind::ToolExecError, e.to_string()))?;
    if cargo_output.warnings {
        for line in result.stderr.split_inclusive(|byte| *byte == b'\n') {
            write_warning(line.strip_suffix(b"\n").unwrap_or(line));
        }
    }
    if matches!(cargo_output.output, OutputKind::Forward) {
        io::stdout().write_all(&result.stdout)
            .map_err(|e| Error::new(ErrorKind::ToolExecError, e.to_string()))?;
    }
    let status = result.status;
    cargo_output.print_debug(&status);
    if status.success() { Ok(()) } else {
        Err(Error::new(ErrorKind::ToolExecError,
            format!("command did not execute successfully (status code {status}): {cmd:?}")))
    }"#;
const CC_COMMAND_HELPERS_CAPTURE_BEFORE: &str = "    // We specifically need the output to be captured, so override default\n    let mut captured_cargo_output = cargo_output.clone();\n    captured_cargo_output.output = OutputKind::Capture;\n    spawn(cmd, &captured_cargo_output)?\n        .wait_with_output()\n        .map_err(|e| {\n            Error::new(\n                ErrorKind::ToolExecError,\n                format!(\"failed to wait on spawned child process `{cmd:?}`: {e}\"),\n            )\n        })";
const CC_COMMAND_HELPERS_CAPTURE_AFTER: &str = r#"    cargo_output.print_debug(&format_args!("running: {cmd:?}"));
    let mut result = crate::mantle_process::output(cmd)
        .map_err(|e| Error::new(ErrorKind::ToolExecError, e.to_string()))?;
    if !cargo_output.warnings { result.stderr.clear(); }
    Ok(result)"#;

fn cc_overlay_source(
    source: &ArtifactRef,
    compiler_package_path: &str,
    member: &str,
    replacements: Vec<(String, String)>,
    append: Vec<String>,
) -> Result<super::metadata::LibraryOverlaySource, RunError> {
    let join = |root: &str| {
        if root.is_empty() {
            member.to_string()
        } else {
            format!("{}/{member}", root.trim_end_matches('/'))
        }
    };
    let original = match source {
        ArtifactRef::Source { role, path } => ArtifactRef::Source {
            role: *role,
            path: join(path),
        },
        ArtifactRef::ManifestSource {
            role,
            record_identity,
            member: root,
        } => ArtifactRef::ManifestSource {
            role: *role,
            record_identity: record_identity.clone(),
            member: join(root),
        },
        _ => return Err(error("cc process overlay requires the original source package")),
    };
    Ok(super::metadata::LibraryOverlaySource {
        original,
        compiler_path: format!("{}/{member}", compiler_package_path.trim_end_matches('/')),
        replacements,
        append,
    })
}

/// Cut only original process I/O and parallel scheduling boundaries. Every
/// selected feature module, compiler policy and serial compile loop is retained.
/// The loader applies these unique replacements against admitted original files.
pub(crate) fn cc_library_overlays(
    source: &ArtifactRef,
    compiler_package_path: &str,
) -> Result<Vec<super::metadata::LibraryOverlaySource>, RunError> {
    Ok(vec![
        cc_overlay_source(
            source,
            compiler_package_path,
            "src/lib.rs",
            vec![
                (
                    "let output = cmd.current_dir(out_dir).output()?;".into(),
                    "let output = crate::mantle_process::output(cmd.current_dir(out_dir))?;".into(),
                ),
                (
                    "if objs.len() > 1 {".into(),
                    "if objs.len() > 1 && std::env::var_os(\"MANTLE_CC_REPLIES\").is_none() {".into(),
                ),
            ],
            vec![format!("\nmod mantle_process {{\n{CC_PROCESS_SOURCE}\n}}\n")],
        )?,
        cc_overlay_source(
            source,
            compiler_package_path,
            "src/command_helpers.rs",
            vec![
                (CC_COMMAND_HELPERS_WAIT_BEFORE.into(), CC_COMMAND_HELPERS_WAIT_AFTER.into()),
                (CC_COMMAND_HELPERS_CAPTURE_BEFORE.into(), CC_COMMAND_HELPERS_CAPTURE_AFTER.into()),
            ],
            Vec::new(),
        )?,
        cc_overlay_source(
            source,
            compiler_package_path,
            "src/tempfile.rs",
            vec![(
                "    RandomState::new().build_hasher().finish()".into(),
                "    crate::mantle_process::random(|| RandomState::new().build_hasher().finish())".into(),
            )],
            Vec::new(),
        )?,
    ])
}

// This wrapper performs only the source-selected pipe cut. It evaluates
// the admitted original program, not a translation of its algorithm.
const PIPE_SOURCE: &str = r###"
use strict;
use warnings;
my ($authenticated, $source, $raw, $filename) = @ARGV;
open my $input, '<', $authenticated or die "authenticated PerlAsm source: $!";
my $text; { local $/; $text = <$input>; } close $input or die $!;
my $count = 0;
my @lines = split /\n/, $text, -1;
for (my $index = 0; $index < @lines; $index++) {
    my $normalized = $lines[$index];
    $normalized =~ s/^open OUT,\s*/open OUT,/;
    $normalized =~ s/\s+$//;
    if ($normalized eq q{open OUT,"| \"$^X\" \"$xlate\" $flavour \"$output\""}) {
        my $continuation = $lines[$index + 1] // '';
        $continuation =~ s/^\s+//;
        $continuation =~ s/\s+$//;
        die "changed original PerlAsm pipe boundary"
            unless $continuation eq q{or die "can't call $xlate: $!";};
        $lines[$index + 1] = '';
    } elsif ($normalized ne q{open OUT,"| \"$^X\" \"$xlate\" $flavour \"$output\"";}) {
        next;
    }
    $lines[$index] = q{open OUT, '>', $ENV{MANTLE_PERLASM_RAW} or die "raw PerlAsm output: $!";};
    $count++;
}
$text = join "\n", @lines;
die "changed original PerlAsm pipe boundary" unless $count == 1;
$ENV{MANTLE_PERLASM_RAW} = $raw;
@ARGV = ('elf', $filename);
$0 = $source;
my $result = eval "no strict; no warnings;\n" . $text;
die $@ if $@;
"###;

pub(crate) struct PerlAsmSpec<'a> {
    pub(crate) perl: ArtifactRef,
    pub(crate) original_script: (ArtifactRef, &'a str),
    pub(crate) source_tree: ArtifactRef,
    pub(crate) source_path: &'a str,
    pub(crate) output_filename: &'a str,
    pub(crate) environment: BTreeMap<String, RecipeWord>,
    pub(crate) runtime_mounts: BTreeMap<String, String>,
}

/// Split the original x86_64 PerlAsm generator/translator pipe into two
/// genuine Perl leaves. Neither phase runs an assembler, shell or interpreter
/// child. The original filename remains the generator's output argument, so
/// SHA-256/SHA-512 basename-dependent selection remains original behavior.
/// The authenticated source is an exact produced file (empty member) or a
/// selected member of a produced source tree. Its logical pathname stays separate.
pub(crate) fn append_x86_64_perlasm(
    program: &mut SourceRecipe,
    id: &str,
    spec: PerlAsmSpec<'_>,
) -> Result<ArtifactRef, RunError> {
    let (original_script, original_member) = spec.original_script;
    produced(&spec.perl)?;
    produced(&original_script)?;
    relative(original_member, true)?;
    relative(spec.source_path, false)?;
    relative(spec.output_filename, false)?;
    if spec.output_filename.contains('/') || !spec.output_filename.ends_with(".S") {
        return Err(error("PerlAsm output must be the original ELF assembly basename"));
    }
    let helper_id = format!("{id}.pipe-source");
    let generate_id = format!("{id}.generate");
    let translate_id = format!("{id}.translate");
    if program.steps.iter().any(|step| [&helper_id, &generate_id, &translate_id].contains(&&step.id)) {
        return Err(error("PerlAsm phases collide with existing source steps"));
    }
    let pipe_step = build_perlasm_pipe_step(&helper_id);
    let generate_step = build_perlasm_generate_step(
        &program.stage_id,
        (&helper_id, &generate_id),
        (&spec.perl, original_script, &spec.source_tree),
        (original_member, spec.source_path, spec.output_filename),
        (&spec.environment, &spec.runtime_mounts),
    );
    let translate_step = build_perlasm_translate_step(
        &program.stage_id,
        (&generate_id, &translate_id),
        (spec.perl, spec.source_tree),
        (spec.environment, spec.runtime_mounts),
    );
    program.steps.extend([pipe_step, generate_step, translate_step]);
    Ok(product(&program.stage_id, &translate_id, "assembly"))
}

fn build_perlasm_pipe_step(helper_id: &str) -> RecipeStep {
    RecipeStep {
        id: helper_id.into(),
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("source".into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::WriteText {
            output: "source".into(),
            text: PIPE_SOURCE.into(),
        },
    }
}

fn build_perlasm_generate_step(
    stage_id: &str,
    ids: (&str, &str),
    artifacts: (&ArtifactRef, ArtifactRef, &ArtifactRef),
    paths: (&str, &str, &str),
    env: (&BTreeMap<String, RecipeWord>, &BTreeMap<String, String>),
) -> RecipeStep {
    let (helper_id, generate_id) = ids;
    let (perl, original_script, source_tree) = artifacts;
    let (original_member, source_path, output_filename) = paths;
    let (environment, runtime_mounts) = env;
    RecipeStep {
        id: generate_id.into(),
        inputs: BTreeMap::from([
            ("perl".into(), perl.clone()),
            ("original-script".into(), original_script),
            ("source".into(), source_tree.clone()),
            ("pipe-source".into(), product(stage_id, helper_id, "source")),
        ]),
        outputs: outputs("raw", ArtifactKind::Text, BYTES_MAX),
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "perl".into(),
            invocation_input: None,
            arguments: vec![
                input("pipe-source", ""),
                input("original-script", original_member),
                input("source", source_path),
                output("raw"),
                lit(output_filename),
            ],
            environment: environment.clone(),
            runtime_mounts: runtime_mounts.clone(),
            cwd_input: Some("source".into()),
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            guard: None,
        },
    }
}

fn build_perlasm_translate_step(
    stage_id: &str,
    ids: (&str, &str),
    artifacts: (ArtifactRef, ArtifactRef),
    env: (BTreeMap<String, RecipeWord>, BTreeMap<String, String>),
) -> RecipeStep {
    let (generate_id, translate_id) = ids;
    let (perl, source_tree) = artifacts;
    let (environment, runtime_mounts) = env;
    RecipeStep {
        id: translate_id.into(),
        inputs: BTreeMap::from([
            ("perl".into(), perl),
            ("source".into(), source_tree),
            ("raw".into(), product(stage_id, generate_id, "raw")),
        ]),
        outputs: outputs("assembly", ArtifactKind::Text, BYTES_MAX),
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "perl".into(),
            invocation_input: None,
            arguments: vec![
                input("source", "crypto/perlasm/x86_64-xlate.pl"),
                lit("elf"),
                output("assembly"),
            ],
            environment,
            runtime_mounts,
            cwd_input: Some("source".into()),
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            stdin_input: Some("raw".into()),
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
            guard: None,
        },
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NativeCommandPhase {
    DriverProbe,
    Preprocess,
    Compile,
    /// An original compiler capability check: preserve its actual failure.
    CapabilityCompile,
    ArchiveCreate,
    ArchiveIndex,
}

/// Bindings for lowering requests emitted by the original compiled cc crate.
/// `native.inputs` must include every immutable /inputs alias in those original
/// requests. The package and prior actual OUT_DIR are separately versioned.
#[derive(Clone)]
pub(crate) struct NativeRequestTools {
    pub native: NativeToolchain,
    pub helper: ArtifactRef,
    pub phase_helper: ArtifactRef,
    pub package: ArtifactRef,
    pub compiler_program: RecipeWord,
    pub archiver_program: RecipeWord,
    pub assembler_image: RecipeWord,
}

#[derive(Clone)]
pub(crate) struct NativeCommandProducts {
    pub stdout: ArtifactRef,
    pub stderr: ArtifactRef,
    pub status: ArtifactRef,
    pub files: ArtifactRef,
    pub complete_state: bool,
}

fn command_outputs() -> BTreeMap<String, RecipeOutput> {
    outputs("native-files", ArtifactKind::Tree, super::metadata::SCRIPT_OUT_DIR_BYTES_MAX)
}

/// Lower one authenticated original cc process request. The source helper
/// validates its program/cwd/argv, emits a response without launching anything,
/// and prepares only actual previous archive bytes or required parent dirs.
/// GCC -### retains the ORIGINAL -c arguments and selects both original cc1
/// and as phases; no caller-generated compiler/assembler flag table replaces
/// those specs. Original ar q/s runs with its actual immutable archive seed.
///
/// Compile/preprocess phases require their source-selected success branch.
/// A failed capability probe requiring conditional compiler/as effects must be
/// represented by the owning source schedule, not passed off as a successful
/// Compile phase. Driver -? and --version probes retain their real normal exit.
pub(crate) fn append_native_request(
    program: &mut SourceRecipe,
    tools: &NativeRequestTools,
    phase: NativeCommandPhase,
    id: &str,
    artifacts: (ArtifactRef, ArtifactRef),
) -> Result<NativeCommandProducts, RunError> {
    let (request, partial_out_dir) = artifacts;
    produced(&tools.helper)?;
    produced(&request)?;
    produced(&partial_out_dir)?;
    let mut fragment = SourceRecipe {
        schema: program.schema.clone(),
        stage_id: program.stage_id.clone(),
        preparation: program.preparation.clone(),
        steps: Vec::new(),
        roots: Vec::new(),
        exports: BTreeMap::new(),
        semantic_roots: BTreeMap::new(),
        timeout_groups: Vec::new(),
    };
    let decode_id = format!("{id}.request");
    let invoke_id = format!("{id}.invoke");
    let result_id = format!("{id}.result");
    let is_archive = matches!(phase, NativeCommandPhase::ArchiveCreate | NativeCommandPhase::ArchiveIndex);
    let is_capability = matches!(phase, NativeCommandPhase::CapabilityCompile);
    let inputs = append_native_decode_step(
        &mut fragment,
        tools,
        (phase, is_archive),
        (&program.stage_id, &decode_id),
        (request, partial_out_dir),
    )?;
    let results = match phase {
        NativeCommandPhase::DriverProbe | NativeCommandPhase::ArchiveCreate | NativeCommandPhase::ArchiveIndex => {
            append_native_direct_step(&mut fragment, tools, is_archive, (&program.stage_id, &invoke_id), &inputs)?
        }
        NativeCommandPhase::Preprocess | NativeCommandPhase::Compile | NativeCommandPhase::CapabilityCompile => {
            let expansion = append_native_gcc_phases(
                &mut fragment,
                tools,
                (phase, is_capability),
                (&program.stage_id, &invoke_id),
                &inputs,
            )?;
            if is_capability {
                return finish_native_capability_request(
                    program,
                    fragment,
                    tools,
                    (id, &invoke_id, &result_id),
                    (&inputs, &expansion),
                );
            }
            expansion
                .phase_outputs
                .into_iter()
                .map(|products| NativeCommandProducts {
                    stdout: products["stdout"].clone(),
                    stderr: products["stderr"].clone(),
                    status: products["exit-status"].clone(),
                    files: products["native-files"].clone(),
                    complete_state: true,
                })
                .collect()
        }
    };
    finish_native_result_request(program, fragment, tools, &result_id, results)
}

fn append_native_decode_step(
    fragment: &mut SourceRecipe,
    tools: &NativeRequestTools,
    phase_flags: (NativeCommandPhase, bool),
    ids: (&str, &str),
    artifacts: (ArtifactRef, ArtifactRef),
) -> Result<BTreeMap<String, ArtifactRef>, RunError> {
    let (phase, is_archive) = phase_flags;
    let (stage_id, decode_id) = ids;
    let (request, partial_out_dir) = artifacts;
    let phase_name = match phase {
        NativeCommandPhase::DriverProbe => "driver",
        NativeCommandPhase::Preprocess => "preprocess",
        NativeCommandPhase::Compile | NativeCommandPhase::CapabilityCompile => "compile",
        NativeCommandPhase::ArchiveCreate => "ar-create",
        NativeCommandPhase::ArchiveIndex => "ar-index",
    };
    let mut inputs = tools.native.inputs.clone();
    merge(&mut inputs, "package", tools.package.clone())?;
    merge(&mut inputs, "cc-work", partial_out_dir)?;
    let mut decode_inputs = inputs.clone();
    merge(&mut decode_inputs, "native-request", request)?;
    merge(&mut decode_inputs, "native-request-helper", tools.helper.clone())?;
    let mut decode_arguments = vec![
        lit("--native-request"),
        lit(phase_name),
        input("native-request", ""),
        if is_archive {
            tools.archiver_program.clone()
        } else {
            tools.compiler_program.clone()
        },
        output("invocation"),
        input("cc-work", ""),
        input("package", ""),
        output("environment-data"),
    ];
    if !is_archive {
        for argument in &tools.native.arguments {
            decode_arguments.extend([lit("--driver-argument"), argument.clone()]);
        }
    }
    for name in inputs.keys() {
        decode_arguments.extend([lit("--binding"), lit(name), input(name, "")]);
    }
    for (mount, name) in &tools.native.runtime_mounts {
        decode_arguments.extend([lit("--runtime"), runtime_word(mount, ""), lit(name)]);
    }
    let mut decode_outputs = outputs("invocation", ArtifactKind::Text, BYTES_MAX);
    decode_outputs.insert("environment-data".into(), RecipeOutput {
        kind: ArtifactKind::Text,
        bytes_max: BYTES_MAX,
    });
    fragment.steps.push(RecipeStep {
        id: decode_id.into(),
        inputs: decode_inputs,
        outputs: decode_outputs,
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "native-request-helper".into(),
            invocation_input: None,
            arguments: decode_arguments,
            environment: tools.native.environment.clone(),
            runtime_mounts: tools.native.runtime_mounts.clone(),
            cwd_input: Some("package".into()),
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            guard: None,
            stdin_input: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    merge(&mut inputs, "native-request-invocation", product(stage_id, decode_id, "invocation"))?;
    merge(&mut inputs, "native-environment-data", product(stage_id, decode_id, "environment-data"))?;
    Ok(inputs)
}

fn append_native_direct_step(
    fragment: &mut SourceRecipe,
    tools: &NativeRequestTools,
    is_archive: bool,
    ids: (&str, &str),
    inputs: &BTreeMap<String, ArtifactRef>,
) -> Result<Vec<NativeCommandProducts>, RunError> {
    let (stage_id, invoke_id) = ids;
    let executable = if is_archive {
        tools.native.archiver.clone()
    } else {
        tools.native.driver.clone()
    };
    produced(&executable)?;
    let mut direct_inputs = inputs.clone();
    merge(&mut direct_inputs, "native-request-tool", executable)?;
    let seeds = BTreeMap::from([("native-files".into(), "cc-work".into())]);
    fragment.steps.push(RecipeStep {
        id: invoke_id.into(),
        inputs: direct_inputs,
        outputs: command_outputs(),
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "native-request-tool".into(),
            invocation_input: Some("native-request-invocation".into()),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: tools.native.runtime_mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: seeds,
            stdin_input: None,
            guard: None,
            exit_policy: if is_archive {
                RecipeExitPolicy::Exact { code: 0 }
            } else {
                RecipeExitPolicy::OneOf { codes: vec![0, 1] }
            },
        },
    });
    Ok(vec![NativeCommandProducts {
        stdout: product(stage_id, invoke_id, "stdout"),
        stderr: product(stage_id, invoke_id, "stderr"),
        status: product(stage_id, invoke_id, "exit-status"),
        files: if is_archive {
            product(stage_id, invoke_id, "native-files")
        } else {
            inputs["cc-work"].clone()
        },
        complete_state: true,
    }])
}

fn append_native_gcc_phases(
    fragment: &mut SourceRecipe,
    tools: &NativeRequestTools,
    phase_flags: (NativeCommandPhase, bool),
    ids: (&str, &str),
    inputs: &BTreeMap<String, ArtifactRef>,
) -> Result<GccExpansion, RunError> {
    let (phase, is_capability) = phase_flags;
    let (stage_id, invoke_id) = ids;
    let seeds = BTreeMap::from([("native-files".into(), "cc-work".into())]);
    let mut mappings = inputs
        .keys()
        .filter(|name| name.as_str() != "native-request-invocation")
        .map(|name| {
            let path = format!("/inputs/{name}");
            (path.clone(), path)
        })
        .chain([(String::from("/outputs/native-files"), String::from("/outputs/native-files"))])
        .collect::<BTreeMap<_, _>>();
    mappings.insert("/inputs/cc-work".into(), "/outputs/native-files".into());
    for mount in tools.native.runtime_mounts.keys() {
        mappings.insert(mount.clone(), mount.clone());
    }
    let mut compiler_maps = mappings.clone();
    compiler_maps.insert("/tmp".into(), "/outputs/native-temporary".into());
    let mut compiler_outputs = command_outputs();
    compiler_outputs.insert("native-temporary".into(), RecipeOutput {
        kind: ArtifactKind::Tree,
        bytes_max: BYTES_MAX,
    });
    let query_inputs = inputs.clone();
    let request_inputs =
        query_inputs.keys().filter(|name| name.as_str() != "native-request-invocation").cloned().collect();
    let mut phases = vec![GccPhase {
        invocation_input: None,
        merge_stderr: false,
        executable: tools.native.cc1.clone(),
        expected_image: tools.native.cc1_image.clone(),
        inputs: BTreeMap::new(),
        outputs: compiler_outputs,
        path_mappings: compiler_maps,
        environment: BTreeMap::new(),
        runtime_mounts: tools.native.runtime_mounts.clone(),
        output_seeds: seeds,
        cwd_output: None,
        guard: None,
        exit_policy: if is_capability {
            RecipeExitPolicy::OneOf { codes: vec![0, 1] }
        } else {
            RecipeExitPolicy::Exact { code: 0 }
        },
    }];
    if !matches!(phase, NativeCommandPhase::Preprocess) {
        phases.push(build_native_assembler_phase(tools, is_capability, (stage_id, invoke_id), mappings));
    }
    append_gcc_request_invocation(
        fragment,
        GccInvocation {
            id: invoke_id.into(),
            driver: tools.native.driver.clone(),
            splitter: tools.native.splitter.clone(),
            inputs: query_inputs,
            arguments: Vec::new(),
            environment: BTreeMap::new(),
            runtime_mounts: tools.native.runtime_mounts.clone(),
            cwd_input: None,
            phases,
        },
        "native-request-invocation".into(),
        request_inputs,
    )
}

fn build_native_assembler_phase(
    tools: &NativeRequestTools,
    is_capability: bool,
    ids: (&str, &str),
    mut assembler_maps: BTreeMap<String, String>,
) -> GccPhase {
    let (stage_id, invoke_id) = ids;
    assembler_maps.insert("/tmp".into(), "/inputs/native-temporary".into());
    let mut assembler_inputs = BTreeMap::from([
        ("native-temporary".into(), gcc_phase_output(stage_id, invoke_id, 0, "native-temporary")),
        ("native-compiler-files".into(), gcc_phase_output(stage_id, invoke_id, 0, "native-files")),
    ]);
    if is_capability {
        assembler_inputs
            .insert("native-compiler-status".into(), gcc_phase_output(stage_id, invoke_id, 0, "exit-status"));
    }
    GccPhase {
        invocation_input: None,
        merge_stderr: false,
        executable: tools.native.assembler.clone(),
        expected_image: tools.assembler_image.clone(),
        inputs: assembler_inputs,
        outputs: command_outputs(),
        path_mappings: assembler_maps,
        environment: BTreeMap::new(),
        runtime_mounts: tools.native.runtime_mounts.clone(),
        output_seeds: BTreeMap::from([("native-files".into(), "native-compiler-files".into())]),
        cwd_output: None,
        guard: is_capability.then(|| RecipeGuard {
            conditions: vec![RecipeGuardCondition {
                status_input: "native-compiler-status".into(),
                accepted_codes: vec![0],
            }],
        }),
        exit_policy: if is_capability {
            RecipeExitPolicy::OneOf { codes: vec![0, 1] }
        } else {
            RecipeExitPolicy::Exact { code: 0 }
        },
    }
}

fn build_capability_observation_step(observation_id: &str, invoke_id: &str, prior_files: ArtifactRef) -> RecipeStep {
    RecipeStep {
        id: observation_id.into(),
        inputs: BTreeMap::from([("prior-files".into(), prior_files)]),
        outputs: BTreeMap::from([("phase".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX * 2,
        })]),
        operation: RecipeOperation::ObservePhase {
            phase: format!("{invoke_id}.phase-1"),
            output: "phase".into(),
            state: Some(RecipePhaseState {
                output: "native-files".into(),
                skipped_input: "prior-files".into(),
                skipped_path: String::new(),
            }),
        },
    }
}

fn finish_native_capability_request(
    program: &mut SourceRecipe,
    mut fragment: SourceRecipe,
    tools: &NativeRequestTools,
    ids: (&str, &str, &str),
    context: (&BTreeMap<String, ArtifactRef>, &GccExpansion),
) -> Result<NativeCommandProducts, RunError> {
    let (id, invoke_id, result_id) = ids;
    let (inputs, expansion) = context;
    let observation_id = format!("{id}.assembler-observation");
    fragment
        .steps
        .push(build_capability_observation_step(&observation_id, invoke_id, inputs["cc-work"].clone()));
    let compiler = &expansion.phase_outputs[0];
    let mut values = outputs("files", ArtifactKind::Tree, BYTES_MAX);
    for name in ["command-stdout", "command-stderr", "command-status"] {
        values.insert(name.into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: BYTES_MAX,
        });
    }
    fragment.steps.push(RecipeStep {
        id: result_id.into(),
        inputs: BTreeMap::from([
            ("native-phase-helper".into(), tools.phase_helper.clone()),
            ("compiler-stdout".into(), compiler["stdout"].clone()),
            ("compiler-stderr".into(), compiler["stderr"].clone()),
            ("compiler-status".into(), compiler["exit-status"].clone()),
            ("assembler-phase".into(), product(&program.stage_id, &observation_id, "phase")),
        ]),
        outputs: values,
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "native-phase-helper".into(),
            invocation_input: None,
            arguments: vec![
                lit("--capability-result"),
                input("compiler-stdout", ""),
                input("compiler-stderr", ""),
                input("compiler-status", ""),
                input("assembler-phase", ""),
                output("command-stdout"),
                output("command-stderr"),
                output("command-status"),
                output("files"),
            ],
            environment: tools.native.environment.clone(),
            runtime_mounts: tools.native.runtime_mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            stdin_input: None,
            guard: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    commit_native_fragment(program, fragment, "native capability request collides with existing recipe steps")?;
    Ok(NativeCommandProducts {
        stdout: product(&program.stage_id, result_id, "command-stdout"),
        stderr: product(&program.stage_id, result_id, "command-stderr"),
        status: product(&program.stage_id, result_id, "command-status"),
        files: product(&program.stage_id, result_id, "files"),
        complete_state: true,
    })
}

fn finish_native_result_request(
    program: &mut SourceRecipe,
    mut fragment: SourceRecipe,
    tools: &NativeRequestTools,
    result_id: &str,
    results: Vec<NativeCommandProducts>,
) -> Result<NativeCommandProducts, RunError> {
    let mut result_inputs = BTreeMap::from([("native-request-helper".into(), tools.helper.clone())]);
    let mut arguments = vec![
        lit("--native-result"),
        output("command-stdout"),
        output("command-stderr"),
        output("command-status"),
        output("files"),
    ];
    let mut final_files = None;
    for (ordinal, result) in results.into_iter().enumerate() {
        final_files = Some(result.files);
        for (suffix, reference) in [
            ("stdout", result.stdout),
            ("stderr", result.stderr),
            ("status", result.status),
        ] {
            let name = format!("phase-{ordinal}-{suffix}");
            result_inputs.insert(name.clone(), reference);
            arguments.push(input(&name, ""));
        }
    }
    result_inputs
        .insert("final-files".into(), final_files.ok_or_else(|| error("native result has no actual phase state"))?);
    arguments.push(input("final-files", ""));
    let mut result_outputs = outputs("files", ArtifactKind::Tree, BYTES_MAX);
    for name in ["command-stdout", "command-stderr", "command-status"] {
        result_outputs.insert(name.into(), RecipeOutput {
            kind: ArtifactKind::Text,
            bytes_max: BYTES_MAX,
        });
    }
    fragment.steps.push(RecipeStep {
        id: result_id.into(),
        inputs: result_inputs,
        outputs: result_outputs,
        operation: RecipeOperation::Exec {
            command_state: None,
            merge_stderr: false,
            executable_input: "native-request-helper".into(),
            invocation_input: None,
            arguments,
            environment: tools.native.environment.clone(),
            runtime_mounts: tools.native.runtime_mounts.clone(),
            cwd_input: None,
            cwd_output: None,
            output_seeds: BTreeMap::new(),
            stdin_input: None,
            guard: None,
            exit_policy: RecipeExitPolicy::Exact { code: 0 },
        },
    });
    commit_native_fragment(program, fragment, "native command request collides with existing recipe steps")?;
    Ok(NativeCommandProducts {
        stdout: product(&program.stage_id, result_id, "command-stdout"),
        stderr: product(&program.stage_id, result_id, "command-stderr"),
        status: product(&program.stage_id, result_id, "command-status"),
        files: product(&program.stage_id, result_id, "files"),
        complete_state: true,
    })
}

fn commit_native_fragment(program: &mut SourceRecipe, fragment: SourceRecipe, msg: &str) -> Result<(), RunError> {
    let step_ids = fragment.steps.iter().map(|step| step.id.clone()).collect::<BTreeSet<_>>();
    if step_ids.len() != fragment.steps.len() || program.steps.iter().any(|step| step_ids.contains(&step.id)) {
        return Err(error(msg));
    }
    program.steps.extend(fragment.steps);
    program.timeout_groups.extend(fragment.timeout_groups);
    Ok(())
}

pub(crate) fn append_cc_reply_files_tree(
    program: &mut SourceRecipe,
    id: &str,
    request: ArtifactRef,
    products: NativeCommandProducts,
) -> Result<ArtifactRef, RunError> {
    for reference in [
        &request,
        &products.stdout,
        &products.stderr,
        &products.status,
        &products.files,
    ] {
        produced(reference)?;
    }
    let reply_id = format!("{id}.reply");
    if program.steps.iter().any(|step| step.id == reply_id) {
        return Err(error("duplicate native reply tree"));
    }
    program.steps.push(RecipeStep {
        id: reply_id.clone(),
        inputs: BTreeMap::from([
            ("request".into(), request),
            ("stdout".into(), products.stdout),
            ("stderr".into(), products.stderr),
            ("status".into(), products.status),
            ("files".into(), products.files),
        ]),
        outputs: BTreeMap::from([("reply".into(), RecipeOutput {
            kind: ArtifactKind::Tree,
            bytes_max: BYTES_MAX,
        })]),
        operation: RecipeOperation::AssembleTree {
            output: "reply".into(),
            entries: BTreeMap::from([
                ("request".into(), "request".into()),
                ("stdout".into(), "stdout".into()),
                ("stderr".into(), "stderr".into()),
                ("status".into(), "status".into()),
                (if products.complete_state { "state" } else { "files" }.into(), "files".into()),
            ]),
        },
    });
    Ok(product(&program.stage_id, &reply_id, "reply"))
}

#[path = "source_built_mantle_programs_native_schedules.rs"]
mod schedules;
pub(crate) use schedules::NativeSchedule;
pub(crate) use schedules::append_schedule;
pub(crate) use schedules::generation_overlay;
pub(crate) use schedules::library_overlays;
pub(crate) use schedules::script_boundaries;
pub(crate) use schedules::selected_schedule;
pub(crate) use schedules::source_files;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_built_recipe::RecipePreparation;
    use crate::source_built_recipe::SCHEMA;
    use crate::source_built_recipe::validate_source_recipe;

    fn probe_recipe(stage: &str, phase: NativeCommandPhase) -> SourceRecipe {
        let prior = |name: &str| ArtifactRef::Produced {
            action_id: format!("full-source-native-provider/{name}"),
            output_id: "artifact".into(),
        };
        let mut recipe = SourceRecipe {
            schema: SCHEMA.into(),
            stage_id: stage.into(),
            preparation: RecipePreparation {
                tool: "native-probe-authoring-fixture".into(),
                provenance: "graph admission only; no provider execution".into(),
            },
            steps: Vec::new(),
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: Vec::new(),
        };
        let tools = NativeRequestTools {
            native: NativeToolchain {
                driver: prior("driver"),
                splitter: prior("splitter"),
                cc1: prior("cc1"),
                cc1_image: lit("cc1"),
                assembler: prior("assembler"),
                archiver: prior("archiver"),
                inputs: BTreeMap::new(),
                arguments: Vec::new(),
                environment: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
                assembler_arguments: Vec::new(),
            },
            helper: prior("helper"),
            phase_helper: prior("phase-helper"),
            package: prior("package"),
            compiler_program: lit("gcc"),
            archiver_program: lit("ar"),
            assembler_image: lit("as"),
        };
        let original = super::super::metadata::original_script_run(
            stage,
            "original-script",
            prior("build-script"),
            prior("package"),
            super::super::metadata::ScriptFrame {
                environment: BTreeMap::new(),
                extra_inputs: BTreeMap::new(),
                runtime_mounts: BTreeMap::new(),
            },
        )
        .unwrap();
        let work = original.out_dir;
        recipe.steps.push(original.step);
        let products = append_native_request(&mut recipe, &tools, phase, "probe", (prior("request"), work)).unwrap();
        recipe.roots = vec![products.stdout, products.stderr, products.status, products.files];
        recipe
    }

    #[test]
    fn original_script_trees_survive_all_native_seeded_phases() {
        use crate::source_built_recipe::lower_authored_step_for_test;
        for stage in ["mantle-stage1", "mantle-stage2"] {
            for phase in [
                NativeCommandPhase::DriverProbe,
                NativeCommandPhase::ArchiveCreate,
                NativeCommandPhase::ArchiveIndex,
                NativeCommandPhase::Preprocess,
                NativeCommandPhase::Compile,
                NativeCommandPhase::CapabilityCompile,
            ] {
                let recipe = probe_recipe(stage, phase);
                let external = [
                    "driver",
                    "splitter",
                    "cc1",
                    "assembler",
                    "archiver",
                    "helper",
                    "phase-helper",
                    "build-script",
                    "package",
                    "request",
                ]
                .into_iter()
                .map(|name| {
                    let kind = match name {
                        "package" => ArtifactKind::Tree,
                        "request" => ArtifactKind::Text,
                        _ => ArtifactKind::Executable,
                    };
                    (product("full-source-native-provider", name, "artifact"), RecipeOutput {
                        kind,
                        bytes_max: BYTES_MAX,
                    })
                })
                .collect();
                for step in &recipe.steps {
                    let RecipeOperation::Exec { output_seeds, .. } = &step.operation else {
                        continue;
                    };
                    for (output, input) in output_seeds {
                        let ArtifactRef::Produced { action_id, output_id } = &step.inputs[input] else {
                            unreachable!()
                        };
                        let producer = recipe
                            .steps
                            .iter()
                            .find(|producer| format!("{stage}/{}", producer.id) == *action_id)
                            .unwrap();
                        let bound = producer.outputs[output_id].bytes_max;
                        let actions = lower_authored_step_for_test(&recipe, step, &external).unwrap();
                        assert!(actions.iter().any(|action| action.producer_actions.contains(action_id)));
                        let mut undersized = step.clone();
                        undersized.outputs.get_mut(output).unwrap().bytes_max = bound.checked_sub(1).unwrap();
                        let error = lower_authored_step_for_test(&recipe, &undersized, &external).unwrap_err();
                        assert!(error.to_string().contains("output seed"));
                    }
                }
            }
        }
    }

    #[test]
    fn rejected_native_probes_retain_admitted_state_not_optional_outputs() {
        for (phase, consumer, input_name, producer) in [
            (NativeCommandPhase::DriverProbe, "probe.result", "final-files", "probe.invoke"),
            (
                NativeCommandPhase::CapabilityCompile,
                "probe.assembler-observation",
                "prior-files",
                "probe.invoke.phase-0",
            ),
        ] {
            let mut recipe = probe_recipe("mantle-stage1", phase);
            validate_source_recipe(&recipe).unwrap();
            let consumer = recipe.steps.iter_mut().find(|step| step.id == consumer).unwrap();
            consumer.inputs.insert(input_name.into(), product("mantle-stage1", producer, "native-files"));
            assert!(validate_source_recipe(&recipe).is_err());
        }
    }

    fn authenticated_perlasm_recipe(tree_member: bool) -> SourceRecipe {
        let mut recipe = SourceRecipe {
            schema: SCHEMA.into(),
            stage_id: "mantle-stage1".into(),
            preparation: RecipePreparation {
                tool: "authenticated-perlasm-fixture".into(),
                provenance: "source graph admission only; no Perl or provider execution".into(),
            },
            steps: vec![RecipeStep {
                id: "authenticated-script".into(),
                inputs: BTreeMap::new(),
                outputs: BTreeMap::from([("script".into(), RecipeOutput {
                    kind: ArtifactKind::Text,
                    bytes_max: 32,
                })]),
                operation: RecipeOperation::WriteText {
                    output: "script".into(),
                    text: "authenticated source fixture".into(),
                },
            }],
            roots: Vec::new(),
            exports: BTreeMap::new(),
            semantic_roots: BTreeMap::new(),
            timeout_groups: Vec::new(),
        };
        let mut original = product(&recipe.stage_id, "authenticated-script", "script");
        let member = if tree_member {
            recipe.steps.push(RecipeStep {
                id: "authenticated-tree".into(),
                inputs: BTreeMap::from([("script".into(), original)]),
                outputs: BTreeMap::from([("tree".into(), RecipeOutput {
                    kind: ArtifactKind::Tree,
                    bytes_max: BYTES_MAX,
                })]),
                operation: RecipeOperation::AssembleTree {
                    output: "tree".into(),
                    entries: BTreeMap::from([("crypto/test.pl".into(), "script".into())]),
                },
            });
            original = product(&recipe.stage_id, "authenticated-tree", "tree");
            "crypto/test.pl"
        } else {
            ""
        };
        let prior = |name: &str| product("full-source-native-provider", name, "artifact");
        let assembly = append_x86_64_perlasm(&mut recipe, "perlasm", PerlAsmSpec {
            perl: prior("perl"),
            original_script: (original, member),
            source_tree: prior("source"),
            source_path: "crypto/test.pl",
            output_filename: "test.S",
            environment: BTreeMap::new(),
            runtime_mounts: BTreeMap::new(),
        })
        .unwrap();
        recipe.roots.push(assembly);
        recipe
    }

    #[test]
    fn perlasm_authentication_survives_input_pruning_and_rejects_substitution() {
        for tree_member in [false, true] {
            let mut recipe = authenticated_perlasm_recipe(tree_member);
            for step in &mut recipe.steps {
                let used = crate::source_built_fixed_point_stagex_actions::used_inputs(step);
                let unused = step
                    .inputs
                    .iter()
                    .filter(|(_, reference)| !used.contains(reference))
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                for name in unused {
                    step.inputs.remove(&name);
                }
            }
            validate_source_recipe(&recipe).unwrap();
            let generator = recipe.steps.iter_mut().find(|step| step.id == "perlasm.generate").unwrap();
            generator
                .inputs
                .insert("original-script".into(), product("full-source-native-provider", "unrelated", "artifact"));
            assert!(validate_source_recipe(&recipe).is_err());
        }
    }

    const STANDALONE_PIPE: &str = r#"open OUT,"| \"$^X\" \"$xlate\" $flavour \"$output\"";"#;
    const GUARDED_PIPE: &str = r#"open OUT, "| \"$^X\" \"$xlate\" $flavour \"$output\""
  or die "can't call $xlate: $!";"#;
    const GENERATOR_PREFIX: &str = r#"
BEGIN {
    open my $marker, '>', $ENV{MANTLE_TEST_PERLASM_MARKER} or die $!;
    print $marker 'evaluated';
    close $marker or die $!;
}
my ($flavour, $output) = @ARGV;
die 'changed flavour' unless $flavour eq 'elf';
die 'changed logical source' unless $0 eq 'crypto/sha512-x86_64.pl';
my $xlate = 'translator-must-not-run.pl';
"#;
    const GENERATOR_SUFFIX: &str = r#"
print OUT ".text\n.Lsquare_table:\n";
my $rounds = $output =~ /sha256/ ? 2 : 4;
for (my $index = 1; $index <= $rounds; $index++) {
    printf OUT ".long %d\n", $index * $index;
}
close OUT or die $!;
"#;

    fn run_perlasm_pipe_fixture(pipe: &str, filename: &str) -> (tempfile::TempDir, std::process::Output) {
        let root = tempfile::tempdir().unwrap();
        let wrapper = root.path().join("wrapper.pl");
        let source = root.path().join("authenticated.pl");
        let raw = root.path().join("raw");
        let fixture = [GENERATOR_PREFIX, pipe, GENERATOR_SUFFIX].concat();
        std::fs::write(&wrapper, PIPE_SOURCE).unwrap();
        std::fs::write(&source, &fixture).unwrap();
        let output = std::process::Command::new("perl")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("MANTLE_TEST_PERLASM_MARKER", root.path().join("evaluated"))
            .arg(&wrapper)
            .arg(&source)
            .arg("crypto/sha512-x86_64.pl")
            .arg(&raw)
            .arg(filename)
            .current_dir(root.path())
            .output()
            .expect("Perl is a required Nix test input");
        assert!(output.status.code().is_some(), "PerlAsm wrapper must exit normally");
        assert_eq!(std::fs::read(&source).unwrap(), fixture.as_bytes(), "authenticated source must stay immutable");
        (root, output)
    }

    #[test]
    fn perlasm_pipe_cut_executes_standalone_and_guarded_sources() {
        for (pipe, filename, expected) in [
            (
                STANDALONE_PIPE,
                "sha512-x86_64-elf.S",
                ".text\n.Lsquare_table:\n.long 1\n.long 4\n.long 9\n.long 16\n",
            ),
            (GUARDED_PIPE, "sha256-x86_64-elf.S", ".text\n.Lsquare_table:\n.long 1\n.long 4\n"),
        ] {
            let (root, output) = run_perlasm_pipe_fixture(pipe, filename);
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(std::fs::read(root.path().join("raw")).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn perlasm_pipe_cut_rejects_changed_or_duplicate_boundaries_before_eval() {
        for pipe in [
            STANDALONE_PIPE.replace("$xlate", "$other"),
            GUARDED_PIPE.replace("can't call $xlate", "changed handler"),
            [STANDALONE_PIPE, "\n", GUARDED_PIPE].concat(),
        ] {
            let (root, output) = run_perlasm_pipe_fixture(&pipe, "sha256-x86_64-elf.S");
            assert!(!output.status.success());
            assert!(!root.path().join("evaluated").exists(), "rejected source must not be evaluated");
            assert!(!root.path().join("raw").exists(), "rejected source must not publish assembly");
        }
    }
}
