#![forbid(unsafe_code)]
//! Pure `#![no_std]` + `alloc` `rustc` argv parser, multi-output contract
//! synthesizer, and `.d` dep-info relocalizer for real Cargo invocations.
//!
//! Performs zero filesystem, process, environment, clock, or network I/O.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::RustCacheError;
use crate::wrapper::DeclaredInput;
use crate::wrapper::MAX_WRAPPER_ARGUMENTS;
use crate::wrapper::MAX_WRAPPER_ARTIFACT_BYTES;
use crate::wrapper::MAX_WRAPPER_OUTPUTS;
use crate::wrapper::MAX_WRAPPER_PATH_BYTES;
use crate::wrapper::WrapperArtifactKind;
use crate::wrapper::WrapperOutputContract;

/// Canonical mount point for the compiler output staging directory inside
/// `bwrap` so cached `.d` dep-info files never embed ephemeral host stage paths.
pub const CANONICAL_SANDBOX_STAGE_ROOT: &str = "/mantle-out";

/// Canonical virtual root substituting host `CARGO_TARGET_DIR` prefixes in
/// synthesized Cargo cache keys so distinct target directories share cache hits.
pub const CANONICAL_CARGO_TARGET_ROOT: &str = "/mantle-target";

/// Supported `rustc --crate-type` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RustcCrateType {
    Lib,
    Rlib,
    Dylib,
    Cdylib,
    Staticlib,
    ProcMacro,
    Bin,
}

impl RustcCrateType {
    /// Parse a single `rustc --crate-type` token.
    pub fn parse(token: &str) -> Result<Self, RustCacheError> {
        match token {
            "lib" => Ok(Self::Lib),
            "rlib" => Ok(Self::Rlib),
            "dylib" => Ok(Self::Dylib),
            "cdylib" => Ok(Self::Cdylib),
            "staticlib" => Ok(Self::Staticlib),
            "proc-macro" => Ok(Self::ProcMacro),
            "bin" => Ok(Self::Bin),
            _ => Err(RustCacheError::new("rustc-argv-crate-type-unsupported")),
        }
    }

    /// Stable CLI spelling for this crate type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Rlib => "rlib",
            Self::Dylib => "dylib",
            Self::Cdylib => "cdylib",
            Self::Staticlib => "staticlib",
            Self::ProcMacro => "proc-macro",
            Self::Bin => "bin",
        }
    }
}

/// Supported `rustc --emit` output kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RustcEmitKind {
    DepInfo,
    Metadata,
    Link,
    Obj,
    Asm,
    LlvmIr,
    LlvmBc,
    Mir,
}

impl RustcEmitKind {
    /// Parse a single `rustc --emit` kind token.
    pub fn parse(token: &str) -> Result<Self, RustCacheError> {
        match token {
            "dep-info" => Ok(Self::DepInfo),
            "metadata" => Ok(Self::Metadata),
            "link" => Ok(Self::Link),
            "obj" => Ok(Self::Obj),
            "asm" => Ok(Self::Asm),
            "llvm-ir" => Ok(Self::LlvmIr),
            "llvm-bc" => Ok(Self::LlvmBc),
            "mir" => Ok(Self::Mir),
            _ => Err(RustCacheError::new("rustc-argv-emit-kind-unsupported")),
        }
    }
}

/// Single `--emit` item (either bare `<kind>` or explicit `<kind>=<path>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RustcEmitSpec {
    pub kind: RustcEmitKind,
    pub explicit_path: Option<String>,
}

/// Parsed `--extern <name>=<path>` dependency entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ParsedExternArg {
    pub crate_name: String,
    pub path: String,
}

/// Pure parsed representation of a `rustc` CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedRustcInvocation {
    pub crate_name: Option<String>,
    pub crate_types: Vec<RustcCrateType>,
    pub extra_filename: String,
    pub out_dir: Option<String>,
    pub output_file: Option<String>,
    pub emits: Vec<RustcEmitSpec>,
    pub target_triple: Option<String>,
    pub source_file: Option<String>,
    pub extern_files: Vec<ParsedExternArg>,
    pub search_paths: Vec<String>,
    pub native_search_paths: Vec<String>,
    pub linker: Option<String>,
    pub sysroot: Option<String>,
    #[serde(default)]
    pub is_test: bool,
}

impl ParsedRustcInvocation {
    /// Returns `true` when this invocation emits a linked executable or shared
    /// library (`bin`, `proc-macro`, `dylib`, `cdylib`) that requires an
    /// external linker.
    #[must_use]
    pub fn invokes_linker(&self) -> bool {
        let emits_link = self.emits.is_empty() || self.emits.iter().any(|emit| emit.kind == RustcEmitKind::Link);
        if !emits_link {
            return false;
        }
        if self.crate_types.is_empty() {
            return true;
        }
        self.crate_types.iter().any(|ct| {
            matches!(
                ct,
                RustcCrateType::Bin | RustcCrateType::ProcMacro | RustcCrateType::Dylib | RustcCrateType::Cdylib
            )
        })
    }
}

/// Parse `rustc` CLI arguments into structured invocation metadata.
pub fn parse_rustc_invocation(arguments: &[String]) -> Result<ParsedRustcInvocation, RustCacheError> {
    if arguments.is_empty() || arguments.len() > MAX_WRAPPER_ARGUMENTS {
        return Err(RustCacheError::new("rustc-argv-count-invalid"));
    }
    let mut state = ParseState::default();
    let mut index = 0usize;
    let mut after_double_dash = false;

    while index < arguments.len() {
        let token = &arguments[index];
        if token.contains('\0') {
            return Err(RustCacheError::new("rustc-argv-nul-byte-rejected"));
        }
        if after_double_dash {
            state.record_positional(token)?;
            index += 1;
            continue;
        }
        if token == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if let Some(consumed) = parse_flag_token(arguments, index, &mut state)? {
            index += consumed;
            continue;
        }
        if !token.starts_with('-') {
            state.record_positional(token)?;
        }
        index += 1;
    }

    Ok(state.finish())
}

#[derive(Default)]
struct ParseState {
    crate_name: Option<String>,
    crate_types: Vec<RustcCrateType>,
    extra_filename: String,
    out_dir: Option<String>,
    output_file: Option<String>,
    emits: Vec<RustcEmitSpec>,
    target_triple: Option<String>,
    source_file: Option<String>,
    extern_files: Vec<ParsedExternArg>,
    search_paths: Vec<String>,
    native_search_paths: Vec<String>,
    linker: Option<String>,
    sysroot: Option<String>,
    is_test: bool,
}

impl ParseState {
    fn record_positional(&mut self, token: &str) -> Result<(), RustCacheError> {
        if self.source_file.is_some() {
            return Err(RustCacheError::new("rustc-argv-multiple-sources-unsupported"));
        }
        self.source_file = Some(token.to_string());
        Ok(())
    }

    fn record_crate_types(&mut self, spec: &str) -> Result<(), RustCacheError> {
        if spec.is_empty() {
            return Err(RustCacheError::new("rustc-argv-crate-type-unsupported"));
        }
        for part in spec.split(',') {
            let crate_type = RustcCrateType::parse(part)?;
            if !self.crate_types.contains(&crate_type) {
                self.crate_types.push(crate_type);
            }
        }
        Ok(())
    }

    fn record_codegen(&mut self, opt: &str) {
        if let Some(suffix) = opt.strip_prefix("extra-filename=") {
            self.extra_filename = suffix.to_string();
        } else if let Some(linker) = opt.strip_prefix("linker=")
            && !linker.is_empty()
        {
            self.linker = Some(linker.to_string());
        }
    }

    fn record_emit(&mut self, spec: &str) -> Result<(), RustCacheError> {
        if spec.is_empty() {
            return Err(RustCacheError::new("rustc-argv-emit-kind-unsupported"));
        }
        for item in spec.split(',') {
            let (kind_str, explicit_path) = match item.split_once('=') {
                Some((k, p)) => {
                    if p.is_empty() {
                        return Err(RustCacheError::new("rustc-argv-emit-path-invalid"));
                    }
                    (k, Some(p.to_string()))
                }
                None => (item, None),
            };
            let kind = RustcEmitKind::parse(kind_str)?;
            self.emits.push(RustcEmitSpec { kind, explicit_path });
        }
        Ok(())
    }

    fn record_extern(&mut self, spec: &str) {
        if let Some((raw_name, path)) = spec.split_once('=')
            && !path.is_empty()
        {
            let crate_name = raw_name.rsplit(':').next().unwrap_or(raw_name);
            if !crate_name.is_empty() {
                self.extern_files.push(ParsedExternArg {
                    crate_name: crate_name.to_string(),
                    path: path.to_string(),
                });
            }
        }
    }

    fn record_search_path(&mut self, spec: &str) {
        let (is_native, raw_dir) = match spec.split_once('=') {
            Some(("native", dir)) => (true, dir),
            Some(("dependency" | "crate" | "framework" | "all", dir)) => (false, dir),
            _ => (false, spec),
        };
        if !raw_dir.is_empty() {
            if is_native {
                self.native_search_paths.push(raw_dir.to_string());
            } else {
                self.search_paths.push(raw_dir.to_string());
            }
        }
    }

    fn finish(mut self) -> ParsedRustcInvocation {
        self.extern_files.sort();
        self.extern_files.dedup();
        self.search_paths.sort();
        self.search_paths.dedup();
        self.native_search_paths.sort();
        self.native_search_paths.dedup();
        ParsedRustcInvocation {
            crate_name: self.crate_name,
            crate_types: self.crate_types,
            extra_filename: self.extra_filename,
            out_dir: self.out_dir,
            output_file: self.output_file,
            emits: self.emits,
            target_triple: self.target_triple,
            source_file: self.source_file,
            extern_files: self.extern_files,
            search_paths: self.search_paths,
            native_search_paths: self.native_search_paths,
            linker: self.linker,
            sysroot: self.sysroot,
            is_test: self.is_test,
        }
    }
}

fn require_next_arg<'a>(arguments: &'a [String], index: usize, code: &str) -> Result<&'a str, RustCacheError> {
    arguments.get(index + 1).map(String::as_str).ok_or_else(|| RustCacheError::new(code))
}

fn parse_flag_token(
    arguments: &[String],
    index: usize,
    state: &mut ParseState,
) -> Result<Option<usize>, RustCacheError> {
    let token = arguments[index].as_str();
    match token {
        "--crate-name" => {
            state.crate_name = Some(require_next_arg(arguments, index, "rustc-argv-crate-name-missing")?.to_string());
            return Ok(Some(2));
        }
        "--crate-type" => {
            state.record_crate_types(require_next_arg(arguments, index, "rustc-argv-crate-type-missing")?)?;
            return Ok(Some(2));
        }
        "-C" | "--codegen" => {
            state.record_codegen(require_next_arg(arguments, index, "rustc-argv-codegen-missing")?);
            return Ok(Some(2));
        }
        "--out-dir" => {
            state.out_dir = Some(require_next_arg(arguments, index, "rustc-argv-out-dir-missing")?.to_string());
            return Ok(Some(2));
        }
        "-o" => {
            state.output_file = Some(require_next_arg(arguments, index, "rustc-argv-output-file-missing")?.to_string());
            return Ok(Some(2));
        }
        "--emit" => {
            state.record_emit(require_next_arg(arguments, index, "rustc-argv-emit-missing")?)?;
            return Ok(Some(2));
        }
        "--target" => {
            state.target_triple = Some(require_next_arg(arguments, index, "rustc-argv-target-missing")?.to_string());
            return Ok(Some(2));
        }
        "--extern" => {
            state.record_extern(require_next_arg(arguments, index, "rustc-argv-extern-missing")?);
            return Ok(Some(2));
        }
        "-L" => {
            state.record_search_path(require_next_arg(arguments, index, "rustc-argv-search-path-missing")?);
            return Ok(Some(2));
        }
        "--sysroot" => {
            state.sysroot = Some(require_next_arg(arguments, index, "rustc-argv-sysroot-missing")?.to_string());
            return Ok(Some(2));
        }
        "--test" => {
            state.is_test = true;
            return Ok(Some(1));
        }
        "--edition"
        | "--cfg"
        | "--check-cfg"
        | "--cap-lints"
        | "--error-format"
        | "--json"
        | "--diagnostic-width"
        | "--color"
        | "--remap-path-prefix"
        | "--remap-path-scope"
        | "--print"
        | "--explain"
        | "--extern-html-root-url"
        | "--allow"
        | "--warn"
        | "--force-warn"
        | "--deny"
        | "--forbid"
        | "-A"
        | "-W"
        | "-D"
        | "-F"
        | "-Z"
        | "-l" => {
            let _ = require_next_arg(arguments, index, "rustc-argv-flag-value-missing")?;
            return Ok(Some(2));
        }
        _ => {}
    }

    if let Some(value) = token.strip_prefix("--crate-name=") {
        if value.is_empty() {
            return Err(RustCacheError::new("rustc-argv-crate-name-missing"));
        }
        state.crate_name = Some(value.to_string());
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--crate-type=") {
        state.record_crate_types(value)?;
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("-C")
        && !value.is_empty()
    {
        state.record_codegen(value);
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--codegen=") {
        state.record_codegen(value);
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--out-dir=") {
        if value.is_empty() {
            return Err(RustCacheError::new("rustc-argv-out-dir-missing"));
        }
        state.out_dir = Some(value.to_string());
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("-o")
        && !value.is_empty()
        && !token.starts_with("--")
    {
        state.output_file = Some(value.to_string());
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--emit=") {
        state.record_emit(value)?;
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--target=") {
        if value.is_empty() {
            return Err(RustCacheError::new("rustc-argv-target-missing"));
        }
        state.target_triple = Some(value.to_string());
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--extern=") {
        state.record_extern(value);
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("-L")
        && !value.is_empty()
        && !token.starts_with("--")
    {
        state.record_search_path(value);
        return Ok(Some(1));
    }
    if let Some(value) = token.strip_prefix("--sysroot=") {
        if value.is_empty() {
            return Err(RustCacheError::new("rustc-argv-sysroot-missing"));
        }
        state.sysroot = Some(value.to_string());
        return Ok(Some(1));
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetNaming {
    Linux,
    Darwin,
    WindowsGnu,
    WindowsMsvc,
    Wasm,
}

impl TargetNaming {
    fn from_triple(triple: Option<&str>) -> Self {
        let Some(triple) = triple else {
            return Self::Linux;
        };
        if triple.contains("-apple-") {
            Self::Darwin
        } else if triple.contains("-windows-msvc") {
            Self::WindowsMsvc
        } else if triple.contains("-windows-") {
            Self::WindowsGnu
        } else if triple.starts_with("wasm32-") || triple.starts_with("wasm64-") {
            Self::Wasm
        } else {
            Self::Linux
        }
    }

    fn link_filename(self, crate_name: &str, extra: &str, crate_type: RustcCrateType) -> (String, bool) {
        match crate_type {
            RustcCrateType::Lib | RustcCrateType::Rlib => (format!("lib{crate_name}{extra}.rlib"), false),
            RustcCrateType::Staticlib => match self {
                Self::WindowsMsvc => (format!("{crate_name}{extra}.lib"), false),
                Self::Linux | Self::Darwin | Self::WindowsGnu | Self::Wasm => {
                    (format!("lib{crate_name}{extra}.a"), false)
                }
            },
            RustcCrateType::Dylib | RustcCrateType::Cdylib | RustcCrateType::ProcMacro => match self {
                Self::Darwin => (format!("lib{crate_name}{extra}.dylib"), true),
                Self::WindowsGnu | Self::WindowsMsvc => (format!("{crate_name}{extra}.dll"), true),
                Self::Wasm => (format!("{crate_name}{extra}.wasm"), false),
                Self::Linux => (format!("lib{crate_name}{extra}.so"), true),
            },
            RustcCrateType::Bin => match self {
                Self::WindowsGnu | Self::WindowsMsvc => (format!("{crate_name}{extra}.exe"), true),
                Self::Wasm => (format!("{crate_name}{extra}.wasm"), false),
                Self::Linux | Self::Darwin => (format!("{crate_name}{extra}"), true),
            },
        }
    }
}

/// Synthesize deterministic `WrapperOutputContract` entries (`1..=MAX_WRAPPER_OUTPUTS`)
/// for a parsed `rustc` invocation.
pub fn synthesize_rustc_output_contracts(
    parsed: &ParsedRustcInvocation,
    working_directory: &str,
    max_bytes_per_output: u64,
) -> Result<Vec<WrapperOutputContract>, RustCacheError> {
    if max_bytes_per_output == 0 || max_bytes_per_output > MAX_WRAPPER_ARTIFACT_BYTES {
        return Err(RustCacheError::new("rustc-argv-output-limit-invalid"));
    }
    if parsed.source_file.is_none() {
        return Err(RustCacheError::new("rustc-argv-source-missing"));
    }
    let work_dir = normalize_absolute_path(working_directory)?;
    let crate_name = resolve_crate_name(parsed)?;
    let crate_types = if parsed.is_test || parsed.crate_types.is_empty() {
        vec![RustcCrateType::Bin]
    } else {
        parsed.crate_types.clone()
    };
    let emits = if parsed.emits.is_empty() {
        vec![RustcEmitSpec {
            kind: RustcEmitKind::Link,
            explicit_path: None,
        }]
    } else {
        parsed.emits.clone()
    };
    let naming = TargetNaming::from_triple(parsed.target_triple.as_deref());
    let extra = parsed.extra_filename.as_str();

    let single_output_file = parsed.output_file.as_deref().filter(|_| {
        parsed.out_dir.is_none()
            && emits.len() == 1
            && emits[0].explicit_path.is_none()
            && (emits[0].kind != RustcEmitKind::Link || crate_types.len() == 1)
    });

    if let Some(explicit_output) = single_output_file {
        let resolved = resolve_path(&work_dir, explicit_output)?;
        let filename = path_basename(&resolved)?;
        let executable = if emits[0].kind == RustcEmitKind::Link {
            naming.link_filename(&crate_name, extra, crate_types[0]).1
        } else {
            false
        };
        return Ok(vec![WrapperOutputContract {
            staged_relative_path: filename.to_string(),
            destination_path: resolved,
            kind: WrapperArtifactKind::File,
            max_bytes: max_bytes_per_output,
            executable,
        }]);
    }

    if parsed.out_dir.is_none() && parsed.output_file.is_some() && crate_types.len() > 1 {
        return Err(RustCacheError::new("rustc-argv-output-file-multiple-crate-types-unsupported"));
    }

    let (base_dir, output_stem_override, output_link_basename_override) = if let Some(out_dir) = &parsed.out_dir {
        (resolve_path(&work_dir, out_dir)?, None, None)
    } else if let Some(out_file) = &parsed.output_file {
        let resolved = resolve_path(&work_dir, out_file)?;
        let parent = path_parent(&resolved)?;
        let basename = path_basename(&resolved)?;
        let stem = basename.rsplit_once('.').map_or(basename, |(s, _)| s).to_string();
        (parent.to_string(), Some(stem), Some(basename.to_string()))
    } else {
        (work_dir.clone(), None, None)
    };

    let mut contracts = BTreeSet::new();
    for emit in &emits {
        if let Some(explicit_path) = &emit.explicit_path {
            let resolved = resolve_path(&work_dir, explicit_path)?;
            let filename = path_basename(&resolved)?;
            let executable = emit.kind == RustcEmitKind::Link
                && crate_types.iter().any(|ct| naming.link_filename(&crate_name, extra, *ct).1);
            contracts.insert(WrapperOutputContract {
                staged_relative_path: filename.to_string(),
                destination_path: resolved,
                kind: WrapperArtifactKind::File,
                max_bytes: max_bytes_per_output,
                executable,
            });
            continue;
        }
        let stem = output_stem_override.as_deref().unwrap_or(&crate_name);
        let stem_extra = if output_stem_override.is_some() { "" } else { extra };
        match emit.kind {
            RustcEmitKind::DepInfo => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.d"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::Metadata => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("lib{crate_name}{extra}.rmeta"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::Obj => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.o"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::Asm => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.s"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::LlvmIr => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.ll"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::LlvmBc => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.bc"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::Mir => {
                insert_dir_contract(
                    &mut contracts,
                    &base_dir,
                    format!("{stem}{stem_extra}.mir"),
                    max_bytes_per_output,
                    false,
                )?;
            }
            RustcEmitKind::Link => {
                if let Some(link_basename) = &output_link_basename_override {
                    let (_, executable) = naming.link_filename(&crate_name, extra, crate_types[0]);
                    insert_dir_contract(
                        &mut contracts,
                        &base_dir,
                        link_basename.clone(),
                        max_bytes_per_output,
                        executable,
                    )?;
                } else {
                    for &crate_type in &crate_types {
                        let (filename, executable) = naming.link_filename(&crate_name, extra, crate_type);
                        insert_dir_contract(&mut contracts, &base_dir, filename, max_bytes_per_output, executable)?;
                    }
                }
            }
        }
    }

    if contracts.is_empty() || contracts.len() > MAX_WRAPPER_OUTPUTS {
        return Err(RustCacheError::new("rustc-argv-output-count-invalid"));
    }
    Ok(contracts.into_iter().collect())
}

/// Convenience helper: parse `rustc` argv and synthesize deterministic
/// `WrapperOutputContract` entries in one call.
pub fn synthesize_cargo_output_contracts(
    arguments: &[String],
    working_directory: &str,
    max_bytes_per_output: u64,
) -> Result<Vec<WrapperOutputContract>, RustCacheError> {
    let parsed = parse_rustc_invocation(arguments)?;
    synthesize_rustc_output_contracts(&parsed, working_directory, max_bytes_per_output)
}

/// Normalize ephemeral host staging directory paths in a `.d` dep-info payload
/// into the canonical `/mantle-out/` prefix before cache publication.
///
/// Only matches prefixes at leading Makefile token boundaries so interior path
/// components of user source files are never corrupted.
#[must_use]
pub fn canonicalize_dep_info_bytes(bytes: &[u8], host_stage_root: &str) -> Vec<u8> {
    let trimmed = host_stage_root.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == CANONICAL_SANDBOX_STAGE_ROOT {
        return bytes.to_vec();
    }
    let escaped_from = format!("{}/", escape_makefile_path(trimmed));
    let canonical_to = format!("{CANONICAL_SANDBOX_STAGE_ROOT}/");
    replace_prefix_at_token_boundary(bytes, escaped_from.as_bytes(), canonical_to.as_bytes())
}

/// Relocalize canonical `/mantle-out/` prefixes in a `.d` dep-info payload to
/// the host destination output directory `<real_out_dir>/` during commit/restore.
///
/// Only matches prefixes at leading Makefile token boundaries so a source path
/// such as `/home/user/mantle-out/src/lib.rs` is never corrupted.
#[must_use]
pub fn relocalize_dep_info_bytes(bytes: &[u8], real_out_dir: &str) -> Vec<u8> {
    let trimmed = real_out_dir.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == CANONICAL_SANDBOX_STAGE_ROOT {
        return bytes.to_vec();
    }
    let canonical_from = format!("{CANONICAL_SANDBOX_STAGE_ROOT}/");
    let escaped_to = format!("{}/", escape_makefile_path(trimmed));
    replace_prefix_at_token_boundary(bytes, canonical_from.as_bytes(), escaped_to.as_bytes())
}

/// Resolve and lexically normalize a path against `working_directory`,
/// rejecting NUL bytes and any `..` traversal component fail-closed.
pub fn resolve_normalized_path(working_directory: &str, raw: &str) -> Result<String, RustCacheError> {
    let work_dir = normalize_absolute_path(working_directory)?;
    resolve_path(&work_dir, raw)
}

/// Infer the host `CARGO_TARGET_DIR` root from a normalized Cargo `--out-dir`
/// path (e.g. `/tmp/build/x86_64-unknown-linux-musl/release/deps` ->
/// `/tmp/build`, `/tmp/build/release/build/serde-abc123` -> `/tmp/build`).
///
/// Falls back to the normalized `out_dir` itself when it does not match a
/// standard Cargo profile/target layout. Never returns `/`.
#[must_use]
pub fn infer_cargo_target_root(out_dir: &str) -> Option<String> {
    let normalized = normalize_absolute_path(out_dir).ok()?;
    if normalized == "/" {
        return None;
    }
    let segments: Vec<&str> = normalized.split('/').skip(1).collect();
    if segments.is_empty() {
        return None;
    }
    let strip_count = cargo_out_dir_suffix_segments(&segments);
    let keep = segments.len().saturating_sub(strip_count);
    if keep == 0 {
        return Some(normalized);
    }
    Some(format!("/{}", segments[..keep].join("/")))
}

fn looks_like_target_triple(segment: &str) -> bool {
    segment.bytes().filter(|&b| b == b'-').count() >= 2
        && (segment.contains("-unknown-")
            || segment.contains("-pc-")
            || segment.contains("-apple-")
            || segment.contains("-linux-")
            || segment.contains("-windows-")
            || segment.contains("-freebsd")
            || segment.contains("-netbsd")
            || segment.contains("-none")
            || segment.contains("-wasi"))
}

fn cargo_out_dir_suffix_segments(segments: &[&str]) -> usize {
    let len = segments.len();
    // .../<target>[/<triple>]/<profile>/build/<pkg>
    if len >= 4 && segments[len - 2] == "build" {
        if len >= 5 && looks_like_target_triple(segments[len - 4]) {
            return 4;
        }
        return 3;
    }
    // .../<target>[/<triple>]/<profile>/(deps|examples)
    if len >= 3 && matches!(segments[len - 1], "deps" | "examples") {
        if len >= 4 && looks_like_target_triple(segments[len - 3]) {
            return 3;
        }
        return 2;
    }
    0
}

/// Replace an exact or ancestor `target_root` prefix with
/// [`CANONICAL_CARGO_TARGET_ROOT`] (`/mantle-target`), preserving any trailing
/// relative path components.
#[must_use]
pub fn canonicalize_cargo_target_path(path: &str, target_root: &str) -> String {
    let root = target_root.trim_end_matches('/');
    if root.is_empty() {
        return path.to_string();
    }
    if path == root {
        return CANONICAL_CARGO_TARGET_ROOT.to_string();
    }
    if let Some(rest) = path.strip_prefix(root)
        && rest.starts_with('/')
    {
        return format!("{CANONICAL_CARGO_TARGET_ROOT}{rest}");
    }
    path.to_string()
}

fn canonicalize_resolved_path(working_directory: &str, raw: &str, target_root: &str) -> String {
    let resolved = resolve_normalized_path(working_directory, raw).unwrap_or_else(|_| raw.to_string());
    canonicalize_cargo_target_path(&resolved, target_root)
}

fn canonicalize_search_path_spec(spec: &str, working_directory: &str, target_root: &str) -> String {
    if let Some((kind, dir)) = spec.split_once('=')
        && matches!(kind, "dependency" | "crate" | "native" | "framework" | "all")
    {
        let canonical = canonicalize_resolved_path(working_directory, dir, target_root);
        return format!("{kind}={canonical}");
    }
    canonicalize_resolved_path(working_directory, spec, target_root)
}

fn canonicalize_extern_spec(spec: &str, working_directory: &str, target_root: &str) -> String {
    if let Some((lhs, path)) = spec.split_once('=')
        && !path.is_empty()
    {
        let canonical = canonicalize_resolved_path(working_directory, path, target_root);
        return format!("{lhs}={canonical}");
    }
    spec.to_string()
}

fn canonicalize_emit_spec(spec: &str, working_directory: &str, target_root: &str) -> String {
    let mut parts = Vec::new();
    for item in spec.split(',') {
        if let Some((kind, raw_path)) = item.split_once('=') {
            let canonical = canonicalize_resolved_path(working_directory, raw_path, target_root);
            parts.push(format!("{kind}={canonical}"));
        } else {
            parts.push(item.to_string());
        }
    }
    parts.join(",")
}

fn canonicalize_remap_spec(spec: &str, target_root: &str) -> String {
    if let Some((from, to)) = spec.rsplit_once('=') {
        let canonical_from = canonicalize_cargo_target_path(from, target_root);
        return format!("{canonical_from}={to}");
    }
    spec.to_string()
}

/// Produce a target-directory-independent copy of `rustc` CLI arguments for
/// synthesized Cargo cache key computation so identical builds into distinct
/// `CARGO_TARGET_DIR` paths share the exact same `action_ref`.
#[must_use]
pub fn canonicalize_cargo_arguments_for_cache_key(
    arguments: &[String],
    working_directory: &str,
    target_root: &str,
    resolved_linker: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(arguments.len());
    let mut index = 0usize;
    let mut saw_linker_flag = false;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if arg == "--out-dir"
            && let Some(_next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(CANONICAL_SANDBOX_STAGE_ROOT.to_string());
            index += 2;
            continue;
        }
        if arg.starts_with("--out-dir=") {
            out.push(format!("--out-dir={CANONICAL_SANDBOX_STAGE_ROOT}"));
            index += 1;
            continue;
        }
        if arg == "-o"
            && let Some(next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(canonicalize_resolved_path(working_directory, next, target_root));
            index += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-o")
            && !val.is_empty()
            && !arg.starts_with("--")
        {
            out.push(format!("-o{}", canonicalize_resolved_path(working_directory, val, target_root)));
            index += 1;
            continue;
        }
        if arg == "-L"
            && let Some(next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(canonicalize_search_path_spec(next, working_directory, target_root));
            index += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-L")
            && !val.is_empty()
            && !arg.starts_with("--")
        {
            out.push(format!("-L{}", canonicalize_search_path_spec(val, working_directory, target_root)));
            index += 1;
            continue;
        }
        if arg == "--extern"
            && let Some(next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(canonicalize_extern_spec(next, working_directory, target_root));
            index += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--extern=") {
            out.push(format!("--extern={}", canonicalize_extern_spec(val, working_directory, target_root)));
            index += 1;
            continue;
        }
        if arg == "--emit"
            && let Some(next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(canonicalize_emit_spec(next, working_directory, target_root));
            index += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--emit=") {
            out.push(format!("--emit={}", canonicalize_emit_spec(val, working_directory, target_root)));
            index += 1;
            continue;
        }
        if arg == "--remap-path-prefix"
            && let Some(next) = arguments.get(index + 1)
        {
            out.push(arg.to_string());
            out.push(canonicalize_remap_spec(next, target_root));
            index += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--remap-path-prefix=") {
            out.push(format!("--remap-path-prefix={}", canonicalize_remap_spec(val, target_root)));
            index += 1;
            continue;
        }
        if let Some(linker_path) = resolved_linker {
            if matches!(arg, "-C" | "--codegen")
                && let Some(next) = arguments.get(index + 1)
                && next.starts_with("linker=")
            {
                saw_linker_flag = true;
                out.push(arg.to_string());
                out.push(format!("linker={linker_path}"));
                index += 2;
                continue;
            }
            if arg.starts_with("-Clinker=") {
                saw_linker_flag = true;
                out.push(format!("-Clinker={linker_path}"));
                index += 1;
                continue;
            }
            if arg.starts_with("--codegen=linker=") {
                saw_linker_flag = true;
                out.push(format!("--codegen=linker={linker_path}"));
                index += 1;
                continue;
            }
        }
        out.push(arg.to_string());
        index += 1;
    }
    if let Some(linker_path) = resolved_linker
        && !saw_linker_flag
    {
        out.push("-C".to_string());
        out.push(format!("linker={linker_path}"));
    }
    out
}

/// Rewrite `-C linker=...` arguments (or append `-C linker=<resolved_linker>`
/// when absent) so sandboxed `rustc` invokes the canonical resolved linker
/// inside `bwrap` rather than searching an unmounted host profile `PATH`.
#[must_use]
pub fn rewrite_linker_arguments(arguments: &[String], resolved_linker: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(arguments.len().saturating_add(2));
    let mut index = 0usize;
    let mut saw_linker_flag = false;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if matches!(arg, "-C" | "--codegen")
            && let Some(next) = arguments.get(index + 1)
            && next.starts_with("linker=")
        {
            saw_linker_flag = true;
            out.push(arg.to_string());
            out.push(format!("linker={resolved_linker}"));
            index += 2;
            continue;
        }
        if arg.starts_with("-Clinker=") {
            saw_linker_flag = true;
            out.push(format!("-Clinker={resolved_linker}"));
            index += 1;
            continue;
        }
        if arg.starts_with("--codegen=linker=") {
            saw_linker_flag = true;
            out.push(format!("--codegen=linker={resolved_linker}"));
            index += 1;
            continue;
        }
        out.push(arg.to_string());
        index += 1;
    }
    if !saw_linker_flag {
        out.push("-C".to_string());
        out.push(format!("linker={resolved_linker}"));
    }
    out
}

/// Canonicalize target-directory-dependent Cargo environment variables
/// (`OUT_DIR`, `CARGO_TARGET_TMPDIR`) for cache key computation.
#[must_use]
pub fn canonicalize_cargo_environment_for_cache_key(
    env: &BTreeMap<String, String>,
    target_root: &str,
) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            let canonical_v = if matches!(k.as_str(), "OUT_DIR" | "CARGO_TARGET_TMPDIR") {
                canonicalize_cargo_target_path(v, target_root)
            } else {
                v.clone()
            };
            (k.clone(), canonical_v)
        })
        .collect()
}

/// Canonicalize declared inputs for synthesized Cargo cache keys by replacing
/// host `target_root` prefixes with [`CANONICAL_CARGO_TARGET_ROOT`] and
/// dropping non-deterministic shared-deps `search-*` entries.
#[must_use]
pub fn canonicalize_cargo_inputs_for_cache_key(inputs: &[DeclaredInput], target_root: &str) -> Vec<DeclaredInput> {
    let mut normalized = inputs
        .iter()
        .filter(|input| !input.role.starts_with("search-"))
        .map(|input| DeclaredInput {
            role: input.role.clone(),
            path: canonicalize_cargo_target_path(&input.path, target_root),
            kind: input.kind,
            digest_blake3: input.digest_blake3.clone(),
        })
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// Canonicalize output contracts for synthesized Cargo cache keys by anchoring
/// each `destination_path` under [`CANONICAL_SANDBOX_STAGE_ROOT`].
#[must_use]
pub fn canonicalize_cargo_outputs_for_cache_key(outputs: &[WrapperOutputContract]) -> Vec<WrapperOutputContract> {
    let mut normalized = outputs
        .iter()
        .map(|contract| WrapperOutputContract {
            staged_relative_path: contract.staged_relative_path.clone(),
            destination_path: format!("{CANONICAL_SANDBOX_STAGE_ROOT}/{}", contract.staged_relative_path),
            kind: contract.kind,
            max_bytes: contract.max_bytes,
            executable: contract.executable,
        })
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

fn escape_makefile_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        if ch == ' ' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_leading_token_boundary(input: &[u8], cursor: usize) -> bool {
    if cursor == 0 {
        return true;
    }
    match input[cursor - 1] {
        b'\n' | b'\r' | b'\t' => true,
        b' ' => {
            let mut backslashes = 0usize;
            let mut idx = cursor - 1;
            while idx > 0 && input[idx - 1] == b'\\' {
                backslashes += 1;
                idx -= 1;
            }
            backslashes.is_multiple_of(2)
        }
        _ => false,
    }
}

fn replace_prefix_at_token_boundary(input: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() || input.len() < from.len() {
        return input.to_vec();
    }
    let mut output = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        if cursor + from.len() <= input.len()
            && is_leading_token_boundary(input, cursor)
            && &input[cursor..cursor + from.len()] == from
        {
            output.extend_from_slice(to);
            cursor += from.len();
        } else {
            output.push(input[cursor]);
            cursor += 1;
        }
    }
    output
}

fn insert_dir_contract(
    contracts: &mut BTreeSet<WrapperOutputContract>,
    base_dir: &str,
    filename: String,
    max_bytes: u64,
    executable: bool,
) -> Result<(), RustCacheError> {
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\0')
        || matches!(filename.as_str(), "." | "..")
    {
        return Err(RustCacheError::new("rustc-argv-output-filename-invalid"));
    }
    let destination_path = if base_dir == "/" {
        format!("/{filename}")
    } else {
        format!("{base_dir}/{filename}")
    };
    if destination_path.len() > MAX_WRAPPER_PATH_BYTES {
        return Err(RustCacheError::new("rustc-argv-output-path-too-long"));
    }
    contracts.insert(WrapperOutputContract {
        staged_relative_path: filename,
        destination_path,
        kind: WrapperArtifactKind::File,
        max_bytes,
        executable,
    });
    Ok(())
}

fn resolve_crate_name(parsed: &ParsedRustcInvocation) -> Result<String, RustCacheError> {
    if let Some(name) = &parsed.crate_name {
        validate_crate_name(name)?;
        return Ok(name.clone());
    }
    let Some(source) = &parsed.source_file else {
        return Err(RustCacheError::new("rustc-argv-crate-name-missing"));
    };
    let basename = source.rsplit('/').next().unwrap_or(source);
    let stem = basename.strip_suffix(".rs").unwrap_or(basename);
    let normalized = stem.replace('-', "_");
    validate_crate_name(&normalized)?;
    Ok(normalized)
}

fn validate_crate_name(name: &str) -> Result<(), RustCacheError> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || matches!(name, "." | "..") {
        return Err(RustCacheError::new("rustc-argv-crate-name-invalid"));
    }
    Ok(())
}

fn normalize_absolute_path(path: &str) -> Result<String, RustCacheError> {
    if !path.starts_with('/') || path.contains('\0') || path.len() > MAX_WRAPPER_PATH_BYTES {
        return Err(RustCacheError::new("rustc-argv-path-invalid"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/').skip(1) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(RustCacheError::new("rustc-argv-path-traversal-rejected"));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Ok("/".to_string());
    }
    Ok(format!("/{}", parts.join("/")))
}

fn resolve_path(work_dir: &str, raw: &str) -> Result<String, RustCacheError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(RustCacheError::new("rustc-argv-path-invalid"));
    }
    if raw.starts_with('/') {
        normalize_absolute_path(raw)
    } else {
        let joined = if work_dir == "/" {
            format!("/{raw}")
        } else {
            format!("{work_dir}/{raw}")
        };
        normalize_absolute_path(&joined)
    }
}

fn path_basename(path: &str) -> Result<&str, RustCacheError> {
    let name = path.rsplit('/').next().unwrap_or("");
    if name.is_empty() || matches!(name, "." | "..") {
        return Err(RustCacheError::new("rustc-argv-path-basename-invalid"));
    }
    Ok(name)
}

fn path_parent(path: &str) -> Result<&str, RustCacheError> {
    let Some((parent, _)) = path.rsplit_once('/') else {
        return Err(RustCacheError::new("rustc-argv-path-parent-missing"));
    };
    if parent.is_empty() { Ok("/") } else { Ok(parent) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_cargo_multi_emit_lib_and_synthesizes_three_contracts() {
        let args = strs(&[
            "--crate-name",
            "demo_lib",
            "--edition=2024",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=2",
            "-C",
            "extra-filename=-abc123",
            "--out-dir",
            "/work/target/debug/deps",
            "-L",
            "dependency=/work/target/debug/deps",
            "--extern",
            "foo=/work/target/debug/deps/libfoo-999.rlib",
        ]);
        let parsed = parse_rustc_invocation(&args).unwrap();
        assert_eq!(parsed.crate_name.as_deref(), Some("demo_lib"));
        assert_eq!(parsed.crate_types, vec![RustcCrateType::Lib]);
        assert_eq!(parsed.extra_filename, "-abc123");
        assert_eq!(parsed.out_dir.as_deref(), Some("/work/target/debug/deps"));
        assert_eq!(parsed.source_file.as_deref(), Some("src/lib.rs"));
        assert_eq!(parsed.search_paths, vec!["/work/target/debug/deps".to_string()]);
        assert_eq!(parsed.extern_files, vec![ParsedExternArg {
            crate_name: "foo".to_string(),
            path: "/work/target/debug/deps/libfoo-999.rlib".to_string(),
        }]);

        let contracts = synthesize_rustc_output_contracts(&parsed, "/work", 16_777_216).unwrap();
        assert_eq!(contracts.len(), 3);
        let rels: Vec<&str> = contracts.iter().map(|c| c.staged_relative_path.as_str()).collect();
        assert_eq!(rels, vec![
            "demo_lib-abc123.d",
            "libdemo_lib-abc123.rlib",
            "libdemo_lib-abc123.rmeta"
        ]);
        assert!(contracts.iter().all(|c| !c.executable));
        assert!(contracts.iter().all(|c| c.destination_path.starts_with("/work/target/debug/deps/")));
    }

    #[test]
    fn synthesizes_executable_flags_and_platform_suffixes_for_all_crate_types() {
        let linux_args = strs(&[
            "--crate-name=multi",
            "--crate-type=rlib,dylib,cdylib,staticlib,proc-macro,bin",
            "--emit=dep-info,metadata,link,obj,asm,llvm-ir,llvm-bc,mir",
            "--out-dir=/out",
            "src/lib.rs",
        ]);
        let linux = synthesize_cargo_output_contracts(&linux_args, "/work", 1_048_576).unwrap();
        let names: Vec<(&str, bool)> = linux.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(names, vec![
            ("libmulti.a", false),
            ("libmulti.rlib", false),
            ("libmulti.rmeta", false),
            ("libmulti.so", true),
            ("multi", true),
            ("multi.bc", false),
            ("multi.d", false),
            ("multi.ll", false),
            ("multi.mir", false),
            ("multi.o", false),
            ("multi.s", false),
        ]);

        let darwin_args = strs(&[
            "--crate-name=mac",
            "--crate-type=cdylib",
            "--target=aarch64-apple-darwin",
            "--out-dir=/out",
            "src/lib.rs",
        ]);
        let darwin = synthesize_cargo_output_contracts(&darwin_args, "/work", 1_048_576).unwrap();
        assert_eq!(darwin[0].staged_relative_path, "libmac.dylib");
        assert!(darwin[0].executable);

        let win_args = strs(&[
            "--crate-name=winapp",
            "--crate-type=bin",
            "--target=x86_64-pc-windows-msvc",
            "--out-dir=/out",
            "src/main.rs",
        ]);
        let win = synthesize_cargo_output_contracts(&win_args, "/work", 1_048_576).unwrap();
        assert_eq!(win[0].staged_relative_path, "winapp.exe");
        assert!(win[0].executable);
    }

    #[test]
    fn supports_emit_explicit_path_override_and_dash_o() {
        let args = strs(&[
            "--crate-name=custom",
            "--crate-type=lib",
            "--emit=dep-info=/out/custom.d,metadata,link",
            "--out-dir=/out",
            "src/lib.rs",
        ]);
        let contracts = synthesize_cargo_output_contracts(&args, "/work", 1_048_576).unwrap();
        let rels: Vec<&str> = contracts.iter().map(|c| c.staged_relative_path.as_str()).collect();
        assert_eq!(rels, vec!["custom.d", "libcustom.rlib", "libcustom.rmeta"]);

        let dash_o = strs(&[
            "--crate-name=single",
            "--crate-type=bin",
            "-o",
            "/out/mybin",
            "src/main.rs",
        ]);
        let single = synthesize_cargo_output_contracts(&dash_o, "/work", 1_048_576).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].staged_relative_path, "mybin");
        assert_eq!(single[0].destination_path, "/out/mybin");
        assert!(single[0].executable);

        // Multi-emit with `-o /out/mybin --emit=dep-info,link` uses `mybin` for link and `mybin.d` for
        // dep-info.
        let dash_o_multi = strs(&[
            "--crate-name=app",
            "--crate-type=bin",
            "--emit=dep-info,link",
            "-o",
            "/out/mybin",
            "src/main.rs",
        ]);
        let multi = synthesize_cargo_output_contracts(&dash_o_multi, "/work", 1_048_576).unwrap();
        assert_eq!(multi.len(), 2);
        assert_eq!(multi[0].staged_relative_path, "mybin");
        assert_eq!(multi[0].destination_path, "/out/mybin");
        assert!(multi[0].executable);
        assert_eq!(multi[1].staged_relative_path, "mybin.d");
        assert_eq!(multi[1].destination_path, "/out/mybin.d");
        assert!(!multi[1].executable);

        // `-o` with multiple crate types fails closed.
        let dash_o_multi_ct = strs(&[
            "--crate-name=app",
            "--crate-type=bin,lib",
            "--emit=dep-info,link",
            "-o",
            "/out/mybin",
            "src/lib.rs",
        ]);
        assert_eq!(
            synthesize_cargo_output_contracts(&dash_o_multi_ct, "/work", 1_048_576),
            Err(RustCacheError::new("rustc-argv-output-file-multiple-crate-types-unsupported"))
        );
    }

    #[test]
    fn canonicalizes_and_relocalizes_dep_info_paths_cleanly() {
        let raw = concat!(
            "/tmp/target/deps/.mantle-rustc-abc.stage/demo.d: ",
            "/home/user/mantle-out/src/lib.rs /dir/with\\ /mantle-out/a.rs\n\n",
            "/tmp/target/deps/.mantle-rustc-abc.stage/libdemo.rlib: ",
            "/home/user/mantle-out/src/lib.rs\n",
        )
        .as_bytes();
        let canonical = canonicalize_dep_info_bytes(raw, "/tmp/target/deps/.mantle-rustc-abc.stage");
        let canonical_str = core::str::from_utf8(&canonical).unwrap();
        assert!(canonical_str.contains("/mantle-out/demo.d: /home/user/mantle-out/src/lib.rs"));
        assert!(canonical_str.contains("/mantle-out/libdemo.rlib: /home/user/mantle-out/src/lib.rs"));
        assert!(!canonical_str.contains(".stage"));

        let relocalized = relocalize_dep_info_bytes(&canonical, "/host/build/target/debug/deps");
        let reloc_str = core::str::from_utf8(&relocalized).unwrap();
        assert!(
            reloc_str.contains(
                "/host/build/target/debug/deps/demo.d: /home/user/mantle-out/src/lib.rs /dir/with\\ /mantle-out/a.rs"
            ),
            "interior `/mantle-out/` or escaped-space paths must never be corrupted:\n{reloc_str}"
        );
        assert!(
            reloc_str.contains("/host/build/target/debug/deps/libdemo.rlib: /home/user/mantle-out/src/lib.rs"),
            "{reloc_str}"
        );
        assert!(!reloc_str.starts_with("/mantle-out/"));
    }

    #[test]
    fn synthesizes_real_cargo_lib_bin_proc_macro_build_script_and_test_harness_contracts() {
        // 1. Real Cargo library (`--emit=dep-info,metadata,link`) with realistic workspace flags.
        let lib_args = strs(&[
            "--crate-name",
            "vein_core",
            "--edition=2024",
            "crates/vein-core/src/lib.rs",
            "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
            "--diagnostic-width=120",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "debuginfo=2",
            "--cfg",
            "feature=\"default\"",
            "--check-cfg",
            "cfg(docsrs,test)",
            "--force-warn",
            "clippy::all",
            "--allow",
            "dead_code",
            "--remap-path-scope",
            "diagnostics,debuginfo",
            "-C",
            "metadata=11223344",
            "-C",
            "extra-filename=-a1b2c3d4",
            "--out-dir",
            "/work/target/debug/deps",
            "-L",
            "dependency=/work/target/debug/deps",
            "--extern",
            "serde=/work/target/debug/deps/libserde-9988.rmeta",
            "--cap-lints",
            "allow",
        ]);
        let lib_contracts = synthesize_cargo_output_contracts(&lib_args, "/work", 16_777_216).unwrap();
        let lib_names: Vec<(&str, bool)> =
            lib_contracts.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(lib_names, vec![
            ("libvein_core-a1b2c3d4.rlib", false),
            ("libvein_core-a1b2c3d4.rmeta", false),
            ("vein_core-a1b2c3d4.d", false),
        ]);

        // 2. Real Cargo binary (`--emit=dep-info,link`).
        let bin_args = strs(&[
            "--crate-name",
            "vein_cli",
            "--edition=2024",
            "crates/vein-cli/src/main.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "extra-filename=-beef01",
            "--out-dir",
            "/work/target/debug/deps",
        ]);
        let bin_contracts = synthesize_cargo_output_contracts(&bin_args, "/work", 16_777_216).unwrap();
        let bin_names: Vec<(&str, bool)> =
            bin_contracts.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(bin_names, vec![("vein_cli-beef01", true), ("vein_cli-beef01.d", false)]);

        // 3. Real Cargo proc-macro (`.so` on Linux, `--extern proc_macro` without `=`).
        let pm_args = strs(&[
            "--crate-name",
            "serde_derive",
            "--edition=2021",
            "/cargo/registry/serde_derive/src/lib.rs",
            "--crate-type",
            "proc-macro",
            "--emit=dep-info,link",
            "-C",
            "prefer-dynamic",
            "-C",
            "embed-bitcode=no",
            "-C",
            "metadata=778899",
            "-C",
            "extra-filename=-778899",
            "--out-dir",
            "/work/target/debug/deps",
            "-L",
            "dependency=/work/target/debug/deps",
            "--extern",
            "proc_macro",
            "--extern",
            "syn=/work/target/debug/deps/libsyn-1234.rlib",
        ]);
        let pm_contracts = synthesize_cargo_output_contracts(&pm_args, "/work", 16_777_216).unwrap();
        let pm_names: Vec<(&str, bool)> =
            pm_contracts.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(pm_names, vec![("libserde_derive-778899.so", true), ("serde_derive-778899.d", false),]);

        // 4. Real Cargo build script (`build.rs`, `--emit=dep-info,link`).
        let build_script_args = strs(&[
            "--crate-name",
            "build_script_build",
            "--edition=2021",
            "/cargo/registry/serde/build.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "metadata=556677",
            "-C",
            "extra-filename=-556677",
            "--out-dir",
            "/work/target/debug/build/serde-556677",
            "-C",
            "strip=debuginfo",
            "-L",
            "dependency=/work/target/debug/deps",
        ]);
        let bs_contracts = synthesize_cargo_output_contracts(&build_script_args, "/work", 16_777_216).unwrap();
        let bs_names: Vec<(&str, bool)> =
            bs_contracts.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(bs_names, vec![
            ("build_script_build-556677", true),
            ("build_script_build-556677.d", false),
        ]);

        // 5. Real Cargo `--test` harness (even when `--crate-type lib` is also passed, rustc emits a bin
        //    executable).
        let test_args = strs(&[
            "--crate-name",
            "vein_core",
            "--edition=2024",
            "crates/vein-core/src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,link",
            "--test",
            "-C",
            "extra-filename=-99aabb",
            "--out-dir",
            "/work/target/debug/deps",
        ]);
        let test_contracts = synthesize_cargo_output_contracts(&test_args, "/work", 16_777_216).unwrap();
        let test_names: Vec<(&str, bool)> =
            test_contracts.iter().map(|c| (c.staged_relative_path.as_str(), c.executable)).collect();
        assert_eq!(test_names, vec![("vein_core-99aabb", true), ("vein_core-99aabb.d", false)]);
    }

    #[test]
    fn rejects_unsupported_crate_types_emits_and_traversal_paths() {
        assert!(parse_rustc_invocation(&strs(&["--crate-type=unknown", "lib.rs"])).is_err());
        assert!(parse_rustc_invocation(&strs(&["--emit=bogus", "lib.rs"])).is_err());
        assert_eq!(
            synthesize_cargo_output_contracts(&strs(&["--crate-name=x", "--out-dir=/out"]), "/work", 1024),
            Err(RustCacheError::new("rustc-argv-source-missing"))
        );
        assert_eq!(
            synthesize_cargo_output_contracts(&strs(&["--crate-name=x", "--out-dir=/out", "-"]), "/work", 1024),
            Err(RustCacheError::new("rustc-argv-source-missing"))
        );
        assert!(
            synthesize_cargo_output_contracts(
                &strs(&[
                    "--crate-name=x",
                    "-C",
                    "extra-filename=/escape",
                    "--out-dir=/out",
                    "lib.rs"
                ]),
                "/work",
                1024
            )
            .is_err()
        );
        assert!(
            synthesize_cargo_output_contracts(&strs(&["--crate-name=x", "--out-dir=/a/../b", "lib.rs"]), "/work", 1024)
                .is_err()
        );
    }

    #[test]
    fn musl_static_pie_distinct_target_dirs_canonicalize_to_identical_cache_key_inputs() {
        let cold_args = strs(&[
            "--crate-name",
            "kiln2",
            "--edition=2024",
            "crates/kiln-cli/src/main.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "opt-level=3",
            "-C",
            "extra-filename=-deadbeef",
            "--out-dir",
            "/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/deps",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=/nix/store/musl-gcc/bin/x86_64-unknown-linux-musl-gcc",
            "-L",
            "dependency=/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/deps",
            "-L",
            "native=/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/build/aws-lc-sys-123/out",
            "--extern",
            "kiln_domain=/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/deps/libkiln_domain-111.rlib",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=pie",
        ]);
        let warm_args = strs(&[
            "--crate-name",
            "kiln2",
            "--edition=2024",
            "crates/kiln-cli/src/main.rs",
            "--crate-type",
            "bin",
            "--emit=dep-info,link",
            "-C",
            "opt-level=3",
            "-C",
            "extra-filename=-deadbeef",
            "--out-dir",
            "/tmp/w58-rc-warm/x86_64-unknown-linux-musl/release/deps",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=/nix/store/musl-gcc/bin/x86_64-unknown-linux-musl-gcc",
            "-L",
            "dependency=/tmp/w58-rc-warm/x86_64-unknown-linux-musl/release/deps",
            "-L",
            "native=/tmp/w58-rc-warm/x86_64-unknown-linux-musl/release/build/aws-lc-sys-123/out",
            "--extern",
            "kiln_domain=/tmp/w58-rc-warm/x86_64-unknown-linux-musl/release/deps/libkiln_domain-111.rlib",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=pie",
        ]);

        let parsed_cold = parse_rustc_invocation(&cold_args).unwrap();
        assert!(parsed_cold.invokes_linker());
        assert_eq!(parsed_cold.linker.as_deref(), Some("/nix/store/musl-gcc/bin/x86_64-unknown-linux-musl-gcc"));
        assert_eq!(parsed_cold.native_search_paths, vec![
            "/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/build/aws-lc-sys-123/out".to_string()
        ]);
        assert_eq!(
            infer_cargo_target_root(parsed_cold.out_dir.as_deref().unwrap()).as_deref(),
            Some("/tmp/w58-rc-cold")
        );
        assert_eq!(
            infer_cargo_target_root("/tmp/w58-rc-warm/release/build/serde-abc123").as_deref(),
            Some("/tmp/w58-rc-warm")
        );

        let canon_cold = canonicalize_cargo_arguments_for_cache_key(
            &cold_args,
            "/work",
            "/tmp/w58-rc-cold",
            Some("/nix/store/musl-gcc/bin/x86_64-unknown-linux-musl-gcc"),
        );
        let canon_warm = canonicalize_cargo_arguments_for_cache_key(
            &warm_args,
            "/work",
            "/tmp/w58-rc-warm",
            Some("/nix/store/musl-gcc/bin/x86_64-unknown-linux-musl-gcc"),
        );
        assert_eq!(canon_cold, canon_warm);

        let cold_outputs = synthesize_cargo_output_contracts(&cold_args, "/work", 16_777_216).unwrap();
        let warm_outputs = synthesize_cargo_output_contracts(&warm_args, "/work", 16_777_216).unwrap();
        assert_ne!(cold_outputs, warm_outputs);
        assert_eq!(
            canonicalize_cargo_outputs_for_cache_key(&cold_outputs),
            canonicalize_cargo_outputs_for_cache_key(&warm_outputs)
        );

        let cold_env = BTreeMap::from([
            ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
            (
                "OUT_DIR".to_string(),
                "/tmp/w58-rc-cold/x86_64-unknown-linux-musl/release/build/k-1/out".to_string(),
            ),
        ]);
        let warm_env = BTreeMap::from([
            ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
            (
                "OUT_DIR".to_string(),
                "/tmp/w58-rc-warm/x86_64-unknown-linux-musl/release/build/k-1/out".to_string(),
            ),
        ]);
        assert_eq!(
            canonicalize_cargo_environment_for_cache_key(&cold_env, "/tmp/w58-rc-cold"),
            canonicalize_cargo_environment_for_cache_key(&warm_env, "/tmp/w58-rc-warm")
        );

        let rewritten = rewrite_linker_arguments(
            &strs(&["--crate-type=bin", "-C", "linker=cc", "build.rs"]),
            "/nix/store/gcc/bin/gcc",
        );
        assert_eq!(rewritten, strs(&["--crate-type=bin", "-C", "linker=/nix/store/gcc/bin/gcc", "build.rs"]));

        let appended = rewrite_linker_arguments(&strs(&["--crate-type=bin", "build.rs"]), "/nix/store/gcc/bin/gcc");
        assert_eq!(appended, strs(&["--crate-type=bin", "build.rs", "-C", "linker=/nix/store/gcc/bin/gcc"]));
    }
}
