//! Universal Language-Agnostic Polyglot Action DAG & Pluggable Multi-Language
//! Early-Cutoff Engine.
//!
//! Mantle is not limited to Rust or C/C++: this module executes arbitrary
//! polyglot build DAGs (Zig, Go, TypeScript/JavaScript, Python, C/C++, Rust,
//! Protobuf/codegen, SQL/Nickel/config, etc.) with:
//!
//! 1. **Pluggable, zero-dependency, pure-Rust interface surface extractors**:
//!    - [`InterfaceCutoffMode::NativeBinaryAbi`]: ELF64 / Mach-O 64 / PE32+ exported ABI surface
//!      via [`crate::macho_pe_abi_cutoff::extract_native_abi_surface`].
//!    - [`InterfaceCutoffMode::GoExportSurface`]: `mantle.go-api.v1` over `package` + exported
//!      (ASCII uppercase initial) `func`, `type`, `const`, and `var` signatures, skipping
//!      unexported declarations and function bodies.
//!    - [`InterfaceCutoffMode::TypeScriptExportSurface`]: `mantle.ts-api.v1` over `export`
//!      signatures/types/interfaces/enums/public class members, skipping private helpers and
//!      function/method bodies.
//!    - [`InterfaceCutoffMode::PythonStubSurface`]: `mantle.py-api.v1` over top-level public
//!      `def`/`async def` signatures, public `class` headers & public method signatures, and
//!      top-level `ALL_CAPS` constants, skipping comments, docstrings, `_private` helpers, and
//!      indented bodies.
//!    - [`InterfaceCutoffMode::ZigPubSurface`]: `mantle.zig-api.v1` over `pub fn` / `export fn`
//!      signatures (conservatively hashing full bodies when `comptime`, `anytype`, or `inline`
//!      appears) plus `pub const`, `pub var`, and `pub extern` declarations, skipping private
//!      functions and bodies.
//!    - [`InterfaceCutoffMode::OutputBytes`]: raw BLAKE3 of outputs (universal Shake /
//!      Build-Systems-a-la-Carte early cutoff for codegen & formatters).
//!    - [`InterfaceCutoffMode::NormalizedText`]: comment- and whitespace-normalized BLAKE3 for
//!      configs, SQL, Nickel, and schemas.
//!
//! 2. **Critical-Path Parallel Executor + Hardlink `.cas/polyglot/` Cache**:
//!    - Schedules ready actions by descending critical-path height in a `BinaryHeap` across a
//!      scoped worker pool (`std::thread::scope`).
//!    - Keys each action on `(id, language, argv, cwd, env, own inputs BLAKE3, upstream dep
//!      interface_digests)`.
//!    - Restores outputs in `<5 ms` via hardlink (with cross-device copy fallback) from
//!      `<out_dir>/.cas/polyglot/<input_key>/` for instant branch-switch ping-pong across any
//!      language.

#![forbid(unsafe_code)]

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::macho_pe_abi_cutoff::extract_native_abi_surface;

/// Domain tag for Go exported API surface digests.
pub const GO_API_DIGEST_DOMAIN: &str = "mantle.go-api.v1";

/// Domain tag for TypeScript/JavaScript exported API surface digests.
pub const TS_API_DIGEST_DOMAIN: &str = "mantle.ts-api.v1";

/// Domain tag for Python public stub surface digests.
pub const PY_API_DIGEST_DOMAIN: &str = "mantle.py-api.v1";

/// Domain tag for Zig public API surface digests.
pub const ZIG_API_DIGEST_DOMAIN: &str = "mantle.zig-api.v1";

/// Domain tag for normalized text surface digests.
pub const NORM_TEXT_DIGEST_DOMAIN: &str = "mantle.norm-text.v1";

/// Domain tag for raw output-bytes surface digests.
pub const OUTPUT_BYTES_DIGEST_DOMAIN: &str = "mantle.output-bytes.v1";

/// Domain tag for per-action combined interface digests.
pub const POLYGLOT_INTERFACE_DOMAIN: &str = "mantle.polyglot-interface.v1";

/// Domain tag for per-action polyglot input keys.
pub const POLYGLOT_INPUT_KEY_DOMAIN: &str = "mantle.polyglot-input-key.v1";

/// Filename for persisted interface digests inside `out_dir`.
pub const POLYGLOT_INTERFACES_FILE: &str = "polyglot_interfaces.json";

/// Binary name of Mantle's Go 1.24+ `GOCACHEPROG` helper.
pub const MANTLE_GOCACHE_PROG_BIN: &str = "mantle-gocache-prog";

/// Locate `mantle-gocache-prog` alongside the current executable first, then on `PATH`.
pub fn find_mantle_gocache_prog() -> Option<PathBuf> {
    find_mantle_gocache_prog_in(std::env::current_exe().ok().as_deref(), std::env::var_os("PATH").as_deref())
}

fn find_mantle_gocache_prog_in(current_exe: Option<&Path>, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if let Some(exe) = current_exe
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(MANTLE_GOCACHE_PROG_BIN);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(MANTLE_GOCACHE_PROG_BIN);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Configure Go cache environment variables for a Go polyglot action.
///
/// Always sets `GOCACHE` to `cache_dir`, and automatically wires
/// `GOCACHEPROG=<path-to-mantle-gocache-prog>` plus
/// `MANTLE_GOCACHE_DIR=<cache_dir>` whenever `mantle-gocache-prog` is found
/// alongside the current executable or on `PATH`. Falls back cleanly to
/// standard `GOCACHE` if the binary is not installed.
pub fn configure_go_cache_env(env: &mut BTreeMap<String, String>, cache_dir: &Path) {
    configure_go_cache_env_with_prog(env, cache_dir, find_mantle_gocache_prog().as_deref());
}

fn configure_go_cache_env_with_prog(env: &mut BTreeMap<String, String>, cache_dir: &Path, gocache_prog: Option<&Path>) {
    let cache_dir_str = cache_dir.to_string_lossy().into_owned();
    env.insert("GOCACHE".to_string(), cache_dir_str.clone());
    if let Some(prog) = gocache_prog {
        env.insert("GOCACHEPROG".to_string(), prog.to_string_lossy().into_owned());
        env.insert("MANTLE_GOCACHE_DIR".to_string(), cache_dir_str);
    }
}

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Pluggable early-cutoff interface extraction strategy for a polyglot action.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Hash,
    Serialize,
    Deserialize
)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceCutoffMode {
    /// Raw BLAKE3 of outputs (universal early cutoff for codegen/formatters).
    #[default]
    #[serde(alias = "OutputBytes")]
    OutputBytes,
    /// Native ELF64 / Mach-O 64 / PE32+ exported ABI surface.
    #[serde(alias = "NativeBinaryAbi")]
    NativeBinaryAbi,
    /// Go package + exported (uppercase) declaration signatures.
    #[serde(alias = "GoExportSurface")]
    GoExportSurface,
    /// TypeScript / ES module `export` surface signatures.
    #[serde(alias = "TypeScriptExportSurface", alias = "typescript_export_surface")]
    TypeScriptExportSurface,
    /// Python public `def`/`class` stub signatures + `ALL_CAPS` constants.
    #[serde(alias = "PythonStubSurface")]
    PythonStubSurface,
    /// Zig `pub`/`export` signatures (conservatively hashing `comptime`/`anytype` bodies).
    #[serde(alias = "ZigPubSurface")]
    ZigPubSurface,
    /// Comment- and whitespace-normalized text digest.
    #[serde(alias = "NormalizedText")]
    NormalizedText,
}

impl InterfaceCutoffMode {
    fn tag(self) -> &'static str {
        match self {
            Self::OutputBytes => "output_bytes",
            Self::NativeBinaryAbi => "native_binary_abi",
            Self::GoExportSurface => "go_export_surface",
            Self::TypeScriptExportSurface => "typescript_export_surface",
            Self::PythonStubSurface => "python_stub_surface",
            Self::ZigPubSurface => "zig_pub_surface",
            Self::NormalizedText => "normalized_text",
        }
    }

    fn defaults_to_inputs(self) -> bool {
        matches!(
            self,
            Self::GoExportSurface | Self::TypeScriptExportSurface | Self::PythonStubSurface | Self::ZigPubSurface
        )
    }
}

/// Specification of a single language-agnostic action in a polyglot build DAG.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PolyglotActionSpec {
    pub id: String,
    pub language: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub inputs: Vec<PathBuf>,
    #[serde(default)]
    pub outputs: Vec<PathBuf>,
    #[serde(default)]
    pub interface_files: Vec<PathBuf>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub interface_mode: InterfaceCutoffMode,
}

/// Manifest describing a polyglot build DAG.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PolyglotDagManifest {
    #[serde(default)]
    pub actions: Vec<PolyglotActionSpec>,
}

/// Execution summary for one run of [`execute_polyglot_dag`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PolyglotDagReport {
    pub executed_actions: usize,
    pub cas_hits: usize,
    pub skipped_via_early_cutoff: usize,
    pub skipped_unchanged: usize,
    pub executed_ids: Vec<String>,
    pub interface_digests: BTreeMap<String, String>,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActionSidecar {
    input_key: String,
    interface_digest: String,
    output_digests: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CasEntryMeta {
    input_key: String,
    interface_digest: String,
    output_digests: BTreeMap<String, String>,
    output_paths: Vec<String>,
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn feed_str(hasher: &mut blake3::Hasher, text: &str) {
    feed(hasher, text.as_bytes());
}

fn blake3_tag(hasher: &blake3::Hasher) -> String {
    format!("blake3:{}", hasher.finalize().to_hex())
}

fn raw_file_blake3(path: &Path) -> Result<String, RunError> {
    let bytes = fs::read(path).map_err(|err| internal(format!("failed to read {}: {err}", path.display())))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&bytes);
    Ok(blake3_tag(&hasher))
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| internal(format!("failed to create parent dir {}: {err}", parent.display())))?;
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".{}.tmp.{pid}.{seq}", path.file_name().and_then(|n| n.to_str()).unwrap_or("mantle"));
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes).map_err(|err| internal(format!("failed to write {}: {err}", tmp_path.display())))?;
    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        internal(format!("failed to rename {} -> {}: {err}", tmp_path.display(), path.display()))
    })
}

fn link_or_copy_atomic(src: &Path, dst: &Path) -> Result<(), RunError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| internal(format!("failed to create parent dir {}: {err}", parent.display())))?;
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".{}.link.{pid}.{seq}", dst.file_name().and_then(|n| n.to_str()).unwrap_or("artifact"));
    let tmp_path = dst.with_file_name(tmp_name);
    let _ = fs::remove_file(&tmp_path);

    if fs::hard_link(src, &tmp_path).is_err() {
        fs::copy(src, &tmp_path)
            .map_err(|err| internal(format!("failed to copy {} -> {}: {err}", src.display(), tmp_path.display())))?;
    }
    fs::rename(&tmp_path, dst).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        internal(format!("failed to move {} -> {}: {err}", tmp_path.display(), dst.display()))
    })
}

fn sanitize_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len() + 17);
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(id.as_bytes());
    let hex = hasher.finalize().to_hex();
    out.push('_');
    out.push_str(&hex[..16]);
    out
}

// ============================================================================
// Pure-Rust Lexing & Comment-Stripping Helpers
// ============================================================================

/// Strip C-style `//` and `/* ... */` comments while preserving string literals.
fn strip_c_like_comments(src: &str, support_backtick: bool, support_block: bool) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Double-quoted string literal
        if b == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i] as char);
                    i += 1;
                } else if c == b'"' {
                    break;
                }
            }
            continue;
        }

        // Single-quoted char/string literal
        if b == b'\'' {
            out.push('\'');
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i] as char);
                    i += 1;
                } else if c == b'\'' {
                    break;
                }
            }
            continue;
        }

        // Backtick raw/template string literal
        if support_backtick && b == b'`' {
            out.push('`');
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i] as char);
                    i += 1;
                } else if c == b'`' {
                    break;
                }
            }
            continue;
        }

        // Line comment `//`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            if i < len && bytes[i] == b'\n' {
                out.push('\n');
                i += 1;
            }
            continue;
        }

        // Block comment `/* ... */`
        if support_block && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            out.push(' ');
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                i = len;
            }
            continue;
        }

        // Preserve UTF-8 characters safely
        if let Some(ch) = src[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Tokenize comment-stripped source into identifiers, literals, and punctuation.
fn tokenize_code(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // String / char / backtick literals
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len {
                let c = bytes[i];
                i += 1;
                if c == b'\\' && quote != b'`' && i < len {
                    i += 1;
                } else if c == quote {
                    break;
                }
            }
            tokens.push(src[start..i].to_string());
            continue;
        }

        // Identifier or keyword (including `@builtin` for Zig or `#priv` for TS)
        if b.is_ascii_alphabetic() || b == b'_' || b == b'@' || b == b'#' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(src[start..i].to_string());
            continue;
        }

        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            tokens.push(src[start..i].to_string());
            continue;
        }

        // Multi-character operators common across Go/TS/Zig
        if i + 2 < len {
            let s3 = &src[i..i + 3];
            if matches!(s3, "..." | "===" | "!==" | "<<=" | ">>=") {
                tokens.push(s3.to_string());
                i += 3;
                continue;
            }
        }
        if i + 1 < len {
            let s2 = &src[i..i + 2];
            if matches!(
                s2,
                "=>" | "->" | ":=" | "==" | "!=" | "<=" | ">=" | "&&" | "||" | "<-" | "<<" | ">>" | "?." | "??"
            ) {
                tokens.push(s2.to_string());
                i += 2;
                continue;
            }
        }

        // Single character punctuation
        if let Some(ch) = src[i..].chars().next() {
            tokens.push(ch.to_string());
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    tokens
}

/// Skip a balanced `{ ... }`, `( ... )`, or `[ ... ]` block starting at `idx`.
/// Returns the index immediately after the matching closing token.
fn skip_balanced(tokens: &[String], start: usize, open: &str, close: &str) -> usize {
    if start >= tokens.len() || tokens[start] != open {
        return start;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        if tokens[i] == open {
            depth += 1;
        } else if tokens[i] == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    tokens.len()
}

fn is_ascii_exported_ident(tok: &str) -> bool {
    tok.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
}

fn is_ident_token(tok: &str) -> bool {
    tok.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
}

// ============================================================================
// 1. Go Exported Surface Extractor (`mantle.go-api.v1`)
// ============================================================================

/// Extract canonical Go exported API surface digest (`mantle.go-api.v1`).
///
/// Strips `//` and `/* ... */` comments, hashes `package <name>` and all
/// exported (ASCII uppercase initial) `func`, `type` (including struct fields
/// and interface methods), `const`, and `var` signatures, while skipping
/// unexported (lowercase) declarations and non-const function `{ ... }` bodies.
pub fn extract_go_export_surface(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let cleaned = strip_c_like_comments(&text, true, true);
    let tokens = tokenize_code(&cleaned);

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, GO_API_DIGEST_DOMAIN);

    let mut i = 0usize;
    let n = tokens.len();

    while i < n {
        match tokens[i].as_str() {
            "package" if i + 1 < n => {
                feed_str(&mut hasher, "package");
                feed_str(&mut hasher, &tokens[i + 1]);
                i += 2;
            }
            "import" => {
                i += 1;
                if i < n && tokens[i] == "(" {
                    i = skip_balanced(&tokens, i, "(", ")");
                } else {
                    // optional alias + string literal
                    if i < n && (tokens[i] == "." || tokens[i] == "_" || is_ident_token(&tokens[i])) {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                }
            }
            "func" => {
                let start = i;
                i += 1;
                // Optional method receiver: `func (r *Recv) MethodName(...) ...`
                let mut receiver_exported = true;
                if i < n && tokens[i] == "(" {
                    let recv_end = skip_balanced(&tokens, i, "(", ")");
                    // Check if receiver type is exported (last ident before `)`).
                    let recv_type = tokens[i..recv_end].iter().rev().find(|t| is_ident_token(t));
                    if let Some(rt) = recv_type {
                        receiver_exported = is_ascii_exported_ident(rt);
                    }
                    i = recv_end;
                }
                let func_name = tokens.get(i).map(String::as_str).unwrap_or("");
                let exported = receiver_exported && is_ascii_exported_ident(func_name);

                // Advance until `{` (function body) or next top-level keyword/semicolon.
                let mut sig_end = i;
                let mut paren_depth = 0usize;
                let mut bracket_depth = 0usize;
                while sig_end < n {
                    match tokens[sig_end].as_str() {
                        "(" => paren_depth += 1,
                        ")" => paren_depth = paren_depth.saturating_sub(1),
                        "[" => bracket_depth += 1,
                        "]" => bracket_depth = bracket_depth.saturating_sub(1),
                        "{" if paren_depth == 0 && bracket_depth == 0 => break,
                        ";" if paren_depth == 0 && bracket_depth == 0 => break,
                        "func" | "type" | "const" | "var" | "package" | "import"
                            if paren_depth == 0 && bracket_depth == 0 && sig_end > i =>
                        {
                            break;
                        }
                        _ => {}
                    }
                    sig_end += 1;
                }

                if exported {
                    feed_str(&mut hasher, "func");
                    for tok in &tokens[start..sig_end] {
                        feed_str(&mut hasher, tok);
                    }
                }

                if sig_end < n && tokens[sig_end] == "{" {
                    i = skip_balanced(&tokens, sig_end, "{", "}");
                } else if sig_end < n && tokens[sig_end] == ";" {
                    i = sig_end + 1;
                } else {
                    i = sig_end;
                }
            }
            "type" => {
                i += 1;
                if i < n && tokens[i] == "(" {
                    let end = skip_balanced(&tokens, i, "(", ")");
                    hash_go_type_block(&tokens[i + 1..end.saturating_sub(1)], &mut hasher);
                    i = end;
                } else {
                    let end = find_go_type_spec_end(&tokens, i);
                    hash_go_single_type_spec(&tokens[i..end], &mut hasher);
                    i = end;
                }
            }
            "const" => {
                i += 1;
                if i < n && tokens[i] == "(" {
                    let end = skip_balanced(&tokens, i, "(", ")");
                    hash_go_value_specs_in_group(
                        "const",
                        &cleaned,
                        &tokens[i + 1..end.saturating_sub(1)],
                        true,
                        &mut hasher,
                    );
                    i = end;
                } else {
                    let end = find_go_decl_end(&tokens, i);
                    hash_go_single_value_spec("const", &tokens[i..end], true, &mut hasher);
                    i = end;
                }
            }
            "var" => {
                i += 1;
                if i < n && tokens[i] == "(" {
                    let end = skip_balanced(&tokens, i, "(", ")");
                    hash_go_value_specs_in_group(
                        "var",
                        &cleaned,
                        &tokens[i + 1..end.saturating_sub(1)],
                        false,
                        &mut hasher,
                    );
                    i = end;
                } else {
                    let end = find_go_decl_end(&tokens, i);
                    hash_go_single_value_spec("var", &tokens[i..end], false, &mut hasher);
                    i = end;
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    blake3_tag(&hasher)
}

fn find_go_type_spec_end(tokens: &[String], start: usize) -> usize {
    let mut i = start;
    let n = tokens.len();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while i < n {
        match tokens[i].as_str() {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" if paren == 0 && bracket == 0 => {
                return skip_balanced(tokens, i, "{", "}");
            }
            ";" if paren == 0 && bracket == 0 => return i + 1,
            "func" | "type" | "const" | "var" | "package" | "import" if paren == 0 && bracket == 0 && i > start => {
                return i;
            }
            _ => {}
        }
        i += 1;
    }
    n
}

fn find_go_decl_end(tokens: &[String], start: usize) -> usize {
    let mut i = start;
    let n = tokens.len();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while i < n {
        match tokens[i].as_str() {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" => brace += 1,
            "}" => brace = brace.saturating_sub(1),
            ";" if paren == 0 && bracket == 0 && brace == 0 => return i + 1,
            "func" | "type" | "const" | "var" | "package" | "import"
                if paren == 0 && bracket == 0 && brace == 0 && i > start =>
            {
                return i;
            }
            _ => {}
        }
        i += 1;
    }
    n
}

fn hash_go_single_type_spec(spec: &[String], hasher: &mut blake3::Hasher) {
    let Some(name) = spec.first() else {
        return;
    };
    if !is_ascii_exported_ident(name) {
        return;
    }
    feed_str(hasher, "type");
    for tok in spec {
        if tok != ";" {
            feed_str(hasher, tok);
        }
    }
}

fn hash_go_type_block(block: &[String], hasher: &mut blake3::Hasher) {
    let mut i = 0;
    while i < block.len() {
        if block[i] == ";" {
            i += 1;
            continue;
        }
        let end = find_go_type_spec_end(block, i);
        hash_go_single_type_spec(&block[i..end], hasher);
        i = end.max(i + 1);
    }
}

fn hash_go_single_value_spec(kind: &str, spec: &[String], include_initializer: bool, hasher: &mut blake3::Hasher) {
    let Some(name) = spec.first() else {
        return;
    };
    if !is_ascii_exported_ident(name) {
        return;
    }
    feed_str(hasher, kind);
    if include_initializer {
        for tok in spec {
            if tok != ";" {
                feed_str(hasher, tok);
            }
        }
    } else {
        // For `var Exported Type = expr`, hash `Exported Type`.
        // For `var Exported = expr` (inferred type), hash the full spec so type changes are caught.
        let eq_pos = spec.iter().position(|t| t == "=");
        match eq_pos {
            Some(pos) if pos > 1 => {
                for tok in &spec[..pos] {
                    feed_str(hasher, tok);
                }
            }
            _ => {
                for tok in spec {
                    if tok != ";" {
                        feed_str(hasher, tok);
                    }
                }
            }
        }
    }
}

fn hash_go_value_specs_in_group(
    kind: &str,
    _cleaned: &str,
    block: &[String],
    include_initializer: bool,
    hasher: &mut blake3::Hasher,
) {
    // Split group specs on `;` or when a new top-level identifier starts a new binding.
    let mut i = 0;
    let n = block.len();
    while i < n {
        if block[i] == ";" {
            i += 1;
            continue;
        }
        let start = i;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        let mut seen_eq = false;
        i += 1;
        while i < n {
            match block[i].as_str() {
                "(" => paren += 1,
                ")" => paren = paren.saturating_sub(1),
                "[" => bracket += 1,
                "]" => bracket = bracket.saturating_sub(1),
                "{" => brace += 1,
                "}" => brace = brace.saturating_sub(1),
                "=" if paren == 0 && bracket == 0 && brace == 0 => seen_eq = true,
                ";" if paren == 0 && bracket == 0 && brace == 0 => break,
                _ => {
                    // Heuristic: after `= <expr>`, a bare identifier followed by `=` or type
                    // starts the next spec in a Go `const (...)` / `var (...)` block.
                    if seen_eq
                        && paren == 0
                        && bracket == 0
                        && brace == 0
                        && is_ident_token(&block[i])
                        && block.get(i + 1).is_some_and(|next| {
                            next == "=" || (is_ident_token(next) && block.get(i + 2).is_some_and(|t| t == "="))
                        })
                    {
                        break;
                    }
                }
            }
            i += 1;
        }
        hash_go_single_value_spec(kind, &block[start..i], include_initializer, hasher);
        if i < n && block[i] == ";" {
            i += 1;
        }
    }
}

// ============================================================================
// 2. TypeScript / JS Exported Surface Extractor (`mantle.ts-api.v1`)
// ============================================================================

/// Extract canonical TypeScript / JavaScript exported API surface digest
/// (`mantle.ts-api.v1`).
///
/// Strips `//` and `/* ... */` comments, hashes all `export` declarations
/// (`export function` signature up to `{`, `export class` public signatures and
/// fields, `export interface`, `export type`, `export enum`, `export const`,
/// `export default`, and re-exports), while skipping private/unexported helpers
/// and exported function/method `{ ... }` bodies.
pub fn extract_typescript_export_surface(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let cleaned = strip_c_like_comments(&text, true, true);
    let tokens = tokenize_code(&cleaned);

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, TS_API_DIGEST_DOMAIN);

    let mut i = 0usize;
    let n = tokens.len();

    while i < n {
        if tokens[i] != "export" {
            // Skip balanced blocks cleanly so nested `export` tokens in strings/blocks don't confuse us.
            if tokens[i] == "{" {
                i = skip_balanced(&tokens, i, "{", "}");
            } else {
                i += 1;
            }
            continue;
        }

        // Found top-level `export`!
        let mut cursor = i + 1;
        let mut is_default = false;
        let mut is_declare = false;
        let mut is_async = false;
        let mut is_abstract = false;

        while cursor < n {
            match tokens[cursor].as_str() {
                "default" => {
                    is_default = true;
                    cursor += 1;
                }
                "declare" => {
                    is_declare = true;
                    cursor += 1;
                }
                "async" => {
                    is_async = true;
                    cursor += 1;
                }
                "abstract" => {
                    is_abstract = true;
                    cursor += 1;
                }
                _ => break,
            }
        }

        if cursor >= n {
            break;
        }

        match tokens[cursor].as_str() {
            "function" => {
                feed_str(&mut hasher, "export_function");
                if is_default {
                    feed_str(&mut hasher, "default");
                }
                if is_declare {
                    feed_str(&mut hasher, "declare");
                }
                if is_async {
                    feed_str(&mut hasher, "async");
                }
                let mut j = cursor;
                let mut paren = 0usize;
                let mut angle = 0usize;
                while j < n {
                    match tokens[j].as_str() {
                        "(" => paren += 1,
                        ")" => paren = paren.saturating_sub(1),
                        "<" => angle += 1,
                        ">" => angle = angle.saturating_sub(1),
                        "{" if paren == 0 && angle == 0 => break,
                        ";" if paren == 0 && angle == 0 => break,
                        _ => {}
                    }
                    feed_str(&mut hasher, &tokens[j]);
                    j += 1;
                }
                if j < n && tokens[j] == "{" {
                    i = skip_balanced(&tokens, j, "{", "}");
                } else if j < n && tokens[j] == ";" {
                    i = j + 1;
                } else {
                    i = j;
                }
            }
            "class" => {
                feed_str(&mut hasher, "export_class");
                if is_default {
                    feed_str(&mut hasher, "default");
                }
                if is_abstract {
                    feed_str(&mut hasher, "abstract");
                }
                let mut j = cursor;
                while j < n && tokens[j] != "{" {
                    feed_str(&mut hasher, &tokens[j]);
                    j += 1;
                }
                if j < n && tokens[j] == "{" {
                    let body_end = skip_balanced(&tokens, j, "{", "}");
                    hash_ts_class_public_members(&tokens[j + 1..body_end.saturating_sub(1)], &mut hasher);
                    i = body_end;
                } else {
                    i = j;
                }
            }
            "interface" | "enum" => {
                feed_str(&mut hasher, "export_type_block");
                let mut j = cursor;
                while j < n && tokens[j] != "{" {
                    feed_str(&mut hasher, &tokens[j]);
                    j += 1;
                }
                if j < n && tokens[j] == "{" {
                    let block_end = skip_balanced(&tokens, j, "{", "}");
                    for tok in &tokens[j..block_end] {
                        feed_str(&mut hasher, tok);
                    }
                    i = block_end;
                } else {
                    i = j;
                }
            }
            "const" if tokens.get(cursor + 1).map(String::as_str) == Some("enum") => {
                feed_str(&mut hasher, "export_const_enum");
                let mut j = cursor;
                while j < n && tokens[j] != "{" {
                    feed_str(&mut hasher, &tokens[j]);
                    j += 1;
                }
                if j < n && tokens[j] == "{" {
                    let block_end = skip_balanced(&tokens, j, "{", "}");
                    for tok in &tokens[j..block_end] {
                        feed_str(&mut hasher, tok);
                    }
                    i = block_end;
                } else {
                    i = j;
                }
            }
            "type" => {
                feed_str(&mut hasher, "export_type");
                let end = find_ts_stmt_end(&tokens, cursor);
                for tok in &tokens[cursor..end] {
                    if tok != ";" {
                        feed_str(&mut hasher, tok);
                    }
                }
                i = end;
            }
            "const" | "let" | "var" => {
                feed_str(&mut hasher, "export_binding");
                i = hash_ts_export_binding(&tokens, cursor, &mut hasher);
            }
            "{" | "*" => {
                feed_str(&mut hasher, "export_reexport");
                let end = find_ts_stmt_end(&tokens, cursor);
                for tok in &tokens[cursor..end] {
                    if tok != ";" {
                        feed_str(&mut hasher, tok);
                    }
                }
                i = end;
            }
            _ => {
                feed_str(&mut hasher, "export_other");
                if is_default {
                    feed_str(&mut hasher, "default");
                }
                let end = find_ts_stmt_end(&tokens, cursor);
                for tok in &tokens[cursor..end] {
                    if tok != ";" {
                        feed_str(&mut hasher, tok);
                    }
                }
                i = end;
            }
        }
    }

    blake3_tag(&hasher)
}

fn find_ts_stmt_end(tokens: &[String], start: usize) -> usize {
    let mut i = start;
    let n = tokens.len();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while i < n {
        match tokens[i].as_str() {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" => brace += 1,
            "}" => {
                brace = brace.saturating_sub(1);
                if paren == 0 && bracket == 0 && brace == 0 {
                    // Check if followed by `;`
                    if tokens.get(i + 1).map(String::as_str) == Some(";") {
                        return i + 2;
                    }
                    return i + 1;
                }
            }
            ";" if paren == 0 && bracket == 0 && brace == 0 => return i + 1,
            "export" if paren == 0 && bracket == 0 && brace == 0 && i > start => return i,
            _ => {}
        }
        i += 1;
    }
    n
}

fn hash_ts_export_binding(tokens: &[String], start: usize, hasher: &mut blake3::Hasher) -> usize {
    let n = tokens.len();
    let mut j = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut seen_eq = false;

    while j < n {
        let tok = tokens[j].as_str();
        match tok {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" => {
                // If this `{` immediately follows `=>` (arrow function body) or a `function(...)`
                // initializer, skip the body without hashing it!
                if seen_eq
                    && paren == 0
                    && bracket == 0
                    && brace == 0
                    && j > start
                    && (tokens[j - 1] == "=>" || tokens[j - 1] == ")")
                {
                    let after = skip_balanced(tokens, j, "{", "}");
                    return if tokens.get(after).map(String::as_str) == Some(";") {
                        after + 1
                    } else {
                        after
                    };
                }
                brace += 1;
            }
            "}" => {
                brace = brace.saturating_sub(1);
                feed_str(hasher, tok);
                j += 1;
                if paren == 0 && bracket == 0 && brace == 0 {
                    if tokens.get(j).map(String::as_str) == Some(";") {
                        return j + 1;
                    }
                    return j;
                }
                continue;
            }
            "=" if paren == 0 && bracket == 0 && brace == 0 => {
                seen_eq = true;
            }
            ";" if paren == 0 && bracket == 0 && brace == 0 => return j + 1,
            "export" if paren == 0 && bracket == 0 && brace == 0 && j > start => return j,
            _ => {}
        }
        feed_str(hasher, tok);
        j += 1;
    }
    n
}

fn hash_ts_class_public_members(body: &[String], hasher: &mut blake3::Hasher) {
    let mut i = 0usize;
    let n = body.len();

    while i < n {
        if body[i] == ";" {
            i += 1;
            continue;
        }

        // Collect modifiers
        let member_start = i;
        let mut is_private = false;
        while i < n {
            match body[i].as_str() {
                "private" => {
                    is_private = true;
                    i += 1;
                }
                "public" | "protected" | "readonly" | "static" | "async" | "abstract" | "override" | "get" | "set" => {
                    i += 1;
                }
                _ => break,
            }
        }
        if i >= n {
            break;
        }
        if body[i].starts_with('#') {
            is_private = true;
        }

        // Scan member until `{` (method body) or `;` (field declaration).
        let mut j = i;
        let mut paren = 0usize;
        let mut angle = 0usize;
        let mut bracket = 0usize;
        while j < n {
            match body[j].as_str() {
                "(" => paren += 1,
                ")" => paren = paren.saturating_sub(1),
                "<" => angle += 1,
                ">" => angle = angle.saturating_sub(1),
                "[" => bracket += 1,
                "]" => bracket = bracket.saturating_sub(1),
                "{" if paren == 0 && angle == 0 && bracket == 0 => break,
                ";" if paren == 0 && angle == 0 && bracket == 0 => break,
                _ => {}
            }
            j += 1;
        }

        if !is_private {
            feed_str(hasher, "member");
            for tok in &body[member_start..j] {
                feed_str(hasher, tok);
            }
        }

        if j < n && body[j] == "{" {
            i = skip_balanced(body, j, "{", "}");
        } else if j < n && body[j] == ";" {
            i = j + 1;
        } else {
            i = j.max(i + 1);
        }
    }
}

// ============================================================================
// 3. Python Public Stub Surface Extractor (`mantle.py-api.v1`)
// ============================================================================

/// Extract canonical Python public stub surface digest (`mantle.py-api.v1`).
///
/// Strips `#` comments and triple-quoted docstrings; hashes top-level public
/// `def` / `async def` signatures (name + params + return annotation, skipping
/// indented bodies), public `class` headers + public method signatures (skipping
/// `_private` helpers and method bodies), and top-level `ALL_CAPS` constants.
pub fn extract_python_stub_surface(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let logical_lines = extract_python_logical_lines(&text);

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, PY_API_DIGEST_DOMAIN);

    let mut idx = 0usize;
    let n = logical_lines.len();

    while idx < n {
        let (indent, ref line) = logical_lines[idx];
        if indent != 0 {
            idx += 1;
            continue;
        }

        if let Some((sig, name)) = parse_python_def_signature(line) {
            if is_python_public_name(&name) {
                feed_str(&mut hasher, "def");
                hash_normalized_tokens(&sig, &mut hasher);
            }
            idx = skip_python_indented_block(&logical_lines, idx + 1, indent);
            continue;
        }

        if let Some((header, class_name)) = parse_python_class_header(line) {
            let class_end = skip_python_indented_block(&logical_lines, idx + 1, indent);
            if is_python_public_name(&class_name) {
                feed_str(&mut hasher, "class");
                hash_normalized_tokens(&header, &mut hasher);

                // Determine class body indentation (first non-empty line inside class).
                if let Some((class_body_indent, _)) = logical_lines.get(idx + 1)
                    && *class_body_indent > indent
                {
                    let mut cidx = idx + 1;
                    while cidx < class_end {
                        let (cind, ref cline) = logical_lines[cidx];
                        if cind != *class_body_indent {
                            cidx += 1;
                            continue;
                        }
                        if let Some((msig, mname)) = parse_python_def_signature(cline) {
                            if is_python_public_method_name(&mname) {
                                feed_str(&mut hasher, "method");
                                hash_normalized_tokens(&msig, &mut hasher);
                            }
                            cidx = skip_python_indented_block(&logical_lines, cidx + 1, *class_body_indent);
                            continue;
                        }
                        if is_python_public_class_attr(cline) {
                            feed_str(&mut hasher, "attr");
                            hash_normalized_tokens(cline, &mut hasher);
                        }
                        cidx += 1;
                    }
                }
            }
            idx = class_end;
            continue;
        }

        if is_python_all_caps_constant(line) {
            feed_str(&mut hasher, "const");
            hash_normalized_tokens(line, &mut hasher);
        }

        idx += 1;
    }

    blake3_tag(&hasher)
}

/// Strip `#` comments and triple-quoted docstrings, joining multi-line
/// bracketed statements into `(indent, logical_line)` pairs.
fn extract_python_logical_lines(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_indent = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_triple: Option<&'static str> = None;

    for raw_line in src.lines() {
        let stripped_line = strip_python_line_comments_and_triples(raw_line, &mut in_triple);
        let trimmed = stripped_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let indent = raw_line
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .map(|b| if b == b'\t' { 4 } else { 1 })
            .sum::<usize>();

        if current.is_empty() {
            current_indent = indent;
            current.push_str(trimmed);
        } else {
            current.push(' ');
            current.push_str(trimmed);
        }

        bracket_depth = update_python_bracket_depth(bracket_depth, trimmed);
        if bracket_depth == 0 && !trimmed.ends_with('\\') {
            out.push((current_indent, std::mem::take(&mut current)));
        }
    }

    if !current.is_empty() {
        out.push((current_indent, current));
    }

    out
}

fn strip_python_line_comments_and_triples(line: &str, in_triple: &mut Option<&'static str>) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        if let Some(delim) = *in_triple {
            if line[i..].starts_with(delim) {
                i += 3;
                *in_triple = None;
            } else {
                i += 1;
            }
            continue;
        }

        if line[i..].starts_with("\"\"\"") {
            *in_triple = Some("\"\"\"");
            i += 3;
            continue;
        }
        if line[i..].starts_with("'''") {
            *in_triple = Some("'''");
            i += 3;
            continue;
        }

        let b = bytes[i];
        if b == b'#' {
            break;
        }
        if b == b'"' || b == b'\'' {
            let q = b;
            out.push(q as char);
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i] as char);
                    i += 1;
                } else if c == q {
                    break;
                }
            }
            continue;
        }

        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn update_python_bracket_depth(mut depth: usize, line: &str) -> usize {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    depth
}

fn skip_python_indented_block(lines: &[(usize, String)], mut idx: usize, parent_indent: usize) -> usize {
    while idx < lines.len() && lines[idx].0 > parent_indent {
        idx += 1;
    }
    idx
}

fn find_header_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth = 0usize;
    while i < len {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_python_def_signature(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("async def ").or_else(|| line.strip_prefix("def "))?;
    let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    if name.is_empty() {
        return None;
    }
    let colon = find_header_colon(line)?;
    Some((line[..colon].trim().to_string(), name))
}

fn parse_python_class_header(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("class ")?;
    let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    if name.is_empty() {
        return None;
    }
    let colon = find_header_colon(line)?;
    Some((line[..colon].trim().to_string(), name))
}

fn is_python_public_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('_')
}

fn is_python_public_method_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // Dunder methods (`__init__`, `__repr__`, ...) are part of the public class interface;
    // single-underscore `_helper` and name-mangled `__private` are private.
    if name.starts_with("__") && name.ends_with("__") && name.len() > 4 {
        return true;
    }
    !name.starts_with('_')
}

fn is_python_all_caps_constant(line: &str) -> bool {
    let ident: String = line.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    if ident.is_empty() || ident.starts_with('_') {
        return false;
    }
    let has_upper = ident.bytes().any(|b| b.is_ascii_uppercase());
    let all_caps_chars = ident.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !has_upper || !all_caps_chars {
        return false;
    }
    let rest = line[ident.len()..].trim_start();
    rest.starts_with('=') || rest.starts_with(':')
}

fn is_python_public_class_attr(line: &str) -> bool {
    let ident: String = line.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    if !is_python_public_name(&ident) {
        return false;
    }
    let rest = line[ident.len()..].trim_start();
    rest.starts_with(':') || (is_python_all_caps_constant(line) && rest.starts_with('='))
}

fn hash_normalized_tokens(snippet: &str, hasher: &mut blake3::Hasher) {
    for tok in tokenize_code(snippet) {
        feed_str(hasher, &tok);
    }
}

// ============================================================================
// 4. Zig Public Surface Extractor (`mantle.zig-api.v1`)
// ============================================================================

/// Extract canonical Zig public API surface digest (`mantle.zig-api.v1`).
///
/// Strips `//` comments; hashes all `pub fn` and `export fn` signatures up to
/// `{` (skipping non-`comptime` function bodies, and conservatively hashing the
/// full body if `comptime`, `anytype`, or `inline` appears!), plus `pub const`,
/// `pub var`, and `pub extern` declarations. Private functions and bodies are
/// skipped.
pub fn extract_zig_pub_surface(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let cleaned = strip_c_like_comments(&text, false, false);
    let tokens = tokenize_code(&cleaned);

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, ZIG_API_DIGEST_DOMAIN);

    let mut i = 0usize;
    let n = tokens.len();

    while i < n {
        let is_pub = tokens[i] == "pub";
        let is_bare_export = tokens[i] == "export";

        if !is_pub && !is_bare_export {
            if tokens[i] == "{" {
                i = skip_balanced(&tokens, i, "{", "}");
            } else {
                i += 1;
            }
            continue;
        }

        let decl_start = i;
        let mut cursor = if is_pub { i + 1 } else { i };
        let mut is_inline = false;
        let mut is_extern = false;

        while cursor < n {
            match tokens[cursor].as_str() {
                "export" => cursor += 1,
                "extern" => {
                    is_extern = true;
                    cursor += 1;
                    // Optional ABI string literal like `extern "c"`
                    if cursor < n && tokens[cursor].starts_with('"') {
                        cursor += 1;
                    }
                }
                "inline" => {
                    is_inline = true;
                    cursor += 1;
                }
                "noinline" | "threadlocal" => cursor += 1,
                _ => break,
            }
        }

        if cursor >= n {
            break;
        }

        match tokens[cursor].as_str() {
            "fn" => {
                // Scan signature up to `{` or `;`
                let mut j = cursor;
                let mut paren = 0usize;
                let mut uses_comptime_or_anytype = is_inline;
                while j < n {
                    match tokens[j].as_str() {
                        "(" => paren += 1,
                        ")" => paren = paren.saturating_sub(1),
                        "comptime" | "anytype" => uses_comptime_or_anytype = true,
                        "{" if paren == 0 => break,
                        ";" if paren == 0 => break,
                        _ => {}
                    }
                    j += 1;
                }

                feed_str(&mut hasher, "zig_fn");
                for tok in &tokens[decl_start..j] {
                    feed_str(&mut hasher, tok);
                }

                if j < n && tokens[j] == "{" {
                    let body_end = skip_balanced(&tokens, j, "{", "}");
                    if uses_comptime_or_anytype {
                        feed_str(&mut hasher, "zig_comptime_body");
                        for tok in &tokens[j..body_end] {
                            feed_str(&mut hasher, tok);
                        }
                    }
                    i = body_end;
                } else if j < n && tokens[j] == ";" {
                    i = j + 1;
                } else {
                    i = j;
                }
            }
            "const" | "var" if is_pub => {
                let end = find_zig_decl_end(&tokens, decl_start);
                feed_str(&mut hasher, if is_extern { "zig_extern" } else { "zig_decl" });
                for tok in &tokens[decl_start..end] {
                    feed_str(&mut hasher, tok);
                }
                i = end;
            }
            _ => {
                if is_pub && is_extern {
                    let end = find_zig_decl_end(&tokens, decl_start);
                    feed_str(&mut hasher, "zig_extern");
                    for tok in &tokens[decl_start..end] {
                        feed_str(&mut hasher, tok);
                    }
                    i = end;
                } else {
                    i += 1;
                }
            }
        }
    }

    blake3_tag(&hasher)
}

fn find_zig_decl_end(tokens: &[String], start: usize) -> usize {
    let mut i = start;
    let n = tokens.len();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while i < n {
        match tokens[i].as_str() {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" => brace += 1,
            "}" => brace = brace.saturating_sub(1),
            ";" if paren == 0 && bracket == 0 && brace == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    n
}

// ============================================================================
// 5. Normalized Text & Raw Output-Bytes Extractors
// ============================================================================

/// Extract comment- and whitespace-normalized text digest (`mantle.norm-text.v1`).
pub fn extract_normalized_text_surface(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let no_c_comments = strip_c_like_comments(&text, false, true);

    // Strip `#` line comments outside quotes as well (for Nickel, TOML, YAML, shell, SQL-ish).
    let mut stripped = String::with_capacity(no_c_comments.len());
    for line in no_c_comments.lines() {
        let mut in_quote: Option<u8> = None;
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if let Some(q) = in_quote {
                if b[i] == b'\\' && i + 1 < b.len() {
                    stripped.push(b[i] as char);
                    stripped.push(b[i + 1] as char);
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    in_quote = None;
                }
                stripped.push(b[i] as char);
                i += 1;
            } else if b[i] == b'"' || b[i] == b'\'' {
                in_quote = Some(b[i]);
                stripped.push(b[i] as char);
                i += 1;
            } else if b[i] == b'#' {
                break;
            } else if let Some(ch) = line[i..].chars().next() {
                stripped.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        stripped.push('\n');
    }

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, NORM_TEXT_DIGEST_DOMAIN);
    for word in stripped.split_whitespace() {
        feed_str(&mut hasher, word);
    }
    blake3_tag(&hasher)
}

/// Extract raw output-bytes surface digest (`mantle.output-bytes.v1`).
pub fn extract_output_bytes_surface(bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, OUTPUT_BYTES_DIGEST_DOMAIN);
    feed(&mut hasher, bytes);
    blake3_tag(&hasher)
}

/// Compute the combined interface digest for one action given its mode and files.
fn compute_action_interface_digest(spec: &PolyglotActionSpec) -> Result<String, RunError> {
    let files: &[PathBuf] = if !spec.interface_files.is_empty() {
        &spec.interface_files
    } else if spec.interface_mode.defaults_to_inputs() {
        if !spec.inputs.is_empty() {
            &spec.inputs
        } else {
            &spec.outputs
        }
    } else if !spec.outputs.is_empty() {
        &spec.outputs
    } else {
        &spec.inputs
    };

    let mut sorted_files: Vec<&PathBuf> = files.iter().collect();
    sorted_files.sort();

    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, POLYGLOT_INTERFACE_DOMAIN);
    feed_str(&mut hasher, spec.interface_mode.tag());
    let count = u64::try_from(sorted_files.len()).unwrap_or(u64::MAX);
    hasher.update(&count.to_le_bytes());

    for path in sorted_files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_else(|| path.to_str().unwrap_or(""));
        feed_str(&mut hasher, name);

        let digest = match spec.interface_mode {
            InterfaceCutoffMode::NativeBinaryAbi => {
                let surface = extract_native_abi_surface(path)?;
                surface.abi_digest
            }
            InterfaceCutoffMode::OutputBytes => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!("action '{}': failed to read interface file {}: {err}", spec.id, path.display()))
                })?;
                extract_output_bytes_surface(&bytes)
            }
            InterfaceCutoffMode::GoExportSurface => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!(
                        "action '{}': failed to read Go interface file {}: {err}",
                        spec.id,
                        path.display()
                    ))
                })?;
                extract_go_export_surface(&bytes)
            }
            InterfaceCutoffMode::TypeScriptExportSurface => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!(
                        "action '{}': failed to read TS interface file {}: {err}",
                        spec.id,
                        path.display()
                    ))
                })?;
                extract_typescript_export_surface(&bytes)
            }
            InterfaceCutoffMode::PythonStubSurface => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!(
                        "action '{}': failed to read Python interface file {}: {err}",
                        spec.id,
                        path.display()
                    ))
                })?;
                extract_python_stub_surface(&bytes)
            }
            InterfaceCutoffMode::ZigPubSurface => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!(
                        "action '{}': failed to read Zig interface file {}: {err}",
                        spec.id,
                        path.display()
                    ))
                })?;
                extract_zig_pub_surface(&bytes)
            }
            InterfaceCutoffMode::NormalizedText => {
                let bytes = fs::read(path).map_err(|err| {
                    internal(format!(
                        "action '{}': failed to read text interface file {}: {err}",
                        spec.id,
                        path.display()
                    ))
                })?;
                extract_normalized_text_surface(&bytes)
            }
        };
        feed_str(&mut hasher, &digest);
    }

    Ok(blake3_tag(&hasher))
}

// ============================================================================
// DAG Validation, Critical-Path Heights, Input Keys & CAS
// ============================================================================

struct ValidatedDag<'a> {
    by_id: HashMap<String, &'a PolyglotActionSpec>,
    dependents: HashMap<String, Vec<String>>,
    in_degree: HashMap<String, usize>,
    cp_height: HashMap<String, usize>,
}

fn validate_dag(manifest: &PolyglotDagManifest) -> Result<ValidatedDag<'_>, RunError> {
    let mut by_id: HashMap<String, &PolyglotActionSpec> = HashMap::new();
    for action in &manifest.actions {
        if action.id.is_empty() {
            return Err(internal("polyglot DAG action id must not be empty"));
        }
        if action.argv.is_empty() {
            return Err(internal(format!("polyglot DAG action '{}' must have a non-empty argv", action.id)));
        }
        if by_id.insert(action.id.clone(), action).is_some() {
            return Err(internal(format!("duplicate polyglot DAG action id '{}'", action.id)));
        }
    }

    let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
    let mut in_degree: HashMap<String, usize> = HashMap::new();

    for action in &manifest.actions {
        let mut unique_deps = BTreeSet::new();
        for dep in &action.deps {
            if !by_id.contains_key(dep) {
                return Err(internal(format!(
                    "polyglot DAG action '{}' depends on unknown action '{}'",
                    action.id, dep
                )));
            }
            if dep == &action.id {
                return Err(internal(format!("polyglot DAG action '{}' cannot depend on itself", action.id)));
            }
            unique_deps.insert(dep.clone());
        }
        in_degree.insert(action.id.clone(), unique_deps.len());
        for dep in unique_deps {
            dependents.entry(dep).or_default().push(action.id.clone());
        }
    }

    // Kahn's algorithm to detect cycles and compute topological order.
    let mut work_in_deg = in_degree.clone();
    let mut queue: Vec<String> = work_in_deg.iter().filter(|&(_, &deg)| deg == 0).map(|(id, _)| id.clone()).collect();
    queue.sort();

    let mut topo = Vec::with_capacity(manifest.actions.len());
    let mut q_idx = 0;
    while q_idx < queue.len() {
        let id = queue[q_idx].clone();
        q_idx += 1;
        topo.push(id.clone());
        if let Some(children) = dependents.get(&id) {
            for child in children {
                if let Some(deg) = work_in_deg.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push(child.clone());
                    }
                }
            }
        }
    }

    if topo.len() != manifest.actions.len() {
        return Err(internal("polyglot DAG contains a dependency cycle; cannot execute"));
    }

    // Compute critical-path height bottom-up (reverse topological order).
    let mut cp_height: HashMap<String, usize> = HashMap::new();
    for id in topo.iter().rev() {
        let max_child = dependents
            .get(id)
            .map(|children| children.iter().filter_map(|c| cp_height.get(c).copied()).max().unwrap_or(0))
            .unwrap_or(0);
        cp_height.insert(id.clone(), max_child + 1);
    }

    Ok(ValidatedDag {
        by_id,
        dependents,
        in_degree,
        cp_height,
    })
}

fn compute_action_input_key(
    spec: &PolyglotActionSpec,
    dep_interfaces: &BTreeMap<String, String>,
) -> Result<String, RunError> {
    let mut hasher = blake3::Hasher::new();
    feed_str(&mut hasher, POLYGLOT_INPUT_KEY_DOMAIN);
    feed_str(&mut hasher, &spec.id);
    feed_str(&mut hasher, &spec.language);
    feed_str(&mut hasher, spec.interface_mode.tag());

    feed_str(&mut hasher, "argv");
    for arg in &spec.argv {
        feed_str(&mut hasher, arg);
    }

    feed_str(&mut hasher, "cwd");
    if let Some(cwd) = &spec.cwd {
        feed_str(&mut hasher, &cwd.to_string_lossy());
    }

    feed_str(&mut hasher, "env");
    for (k, v) in &spec.env {
        feed_str(&mut hasher, k);
        feed_str(&mut hasher, v);
    }

    feed_str(&mut hasher, "inputs");
    let mut sorted_inputs: Vec<&PathBuf> = spec.inputs.iter().collect();
    sorted_inputs.sort();
    for inp in sorted_inputs {
        feed_str(&mut hasher, &inp.to_string_lossy());
        let digest = raw_file_blake3(inp)?;
        feed_str(&mut hasher, &digest);
    }

    feed_str(&mut hasher, "outputs");
    for out in &spec.outputs {
        feed_str(&mut hasher, &out.to_string_lossy());
    }

    feed_str(&mut hasher, "deps");
    let mut sorted_deps: Vec<&String> = spec.deps.iter().collect();
    sorted_deps.sort();
    sorted_deps.dedup();
    for dep in sorted_deps {
        feed_str(&mut hasher, dep);
        let dep_digest = dep_interfaces.get(dep).ok_or_else(|| {
            internal(format!("missing interface digest for completed dependency '{dep}' of '{}'", spec.id))
        })?;
        feed_str(&mut hasher, dep_digest);
    }

    Ok(blake3_tag(&hasher))
}

fn sidecar_path(out_dir: &Path, action_id: &str) -> PathBuf {
    out_dir.join(".state").join(format!("{}.json", sanitize_id(action_id)))
}

fn cas_entry_dir(out_dir: &Path, input_key: &str) -> PathBuf {
    let hex = input_key.strip_prefix("blake3:").unwrap_or(input_key);
    out_dir.join(".cas").join("polyglot").join(hex)
}

fn load_sidecar(out_dir: &Path, action_id: &str) -> Option<ActionSidecar> {
    let bytes = fs::read(sidecar_path(out_dir, action_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_sidecar(out_dir: &Path, action_id: &str, sidecar: &ActionSidecar) -> Result<(), RunError> {
    let bytes = serde_json::to_vec_pretty(sidecar)
        .map_err(|err| internal(format!("failed to serialize sidecar for '{action_id}': {err}")))?;
    write_atomic_bytes(&sidecar_path(out_dir, action_id), &bytes)
}

fn outputs_match_digests(spec: &PolyglotActionSpec, recorded: &BTreeMap<String, String>) -> bool {
    if spec.outputs.len() != recorded.len() {
        return false;
    }
    for out in &spec.outputs {
        let key = out.to_string_lossy().into_owned();
        let Some(expected) = recorded.get(&key) else {
            return false;
        };
        let Ok(actual) = raw_file_blake3(out) else {
            return false;
        };
        if &actual != expected {
            return false;
        }
    }
    true
}

type CasRestoredEntry = (String, BTreeMap<String, String>);

fn try_restore_from_cas(
    out_dir: &Path,
    spec: &PolyglotActionSpec,
    input_key: &str,
) -> Result<Option<CasRestoredEntry>, RunError> {
    let dir = cas_entry_dir(out_dir, input_key);
    let meta_path = dir.join("meta.json");
    let Ok(meta_bytes) = fs::read(&meta_path) else {
        return Ok(None);
    };
    let Ok(meta) = serde_json::from_slice::<CasEntryMeta>(&meta_bytes) else {
        return Ok(None);
    };
    if meta.input_key != input_key || meta.output_paths.len() != spec.outputs.len() {
        return Ok(None);
    }

    let files_dir = dir.join("files");
    for (idx, out_path) in spec.outputs.iter().enumerate() {
        let cached = files_dir.join(format!("{idx}"));
        if !cached.exists() {
            return Ok(None);
        }
        let expected_key = out_path.to_string_lossy().into_owned();
        if meta.output_paths.get(idx).map(String::as_str) != Some(expected_key.as_str()) {
            return Ok(None);
        }
    }

    for (idx, out_path) in spec.outputs.iter().enumerate() {
        let cached = files_dir.join(format!("{idx}"));
        link_or_copy_atomic(&cached, out_path)?;
    }

    // Verify restored files match recorded digests
    if !outputs_match_digests(spec, &meta.output_digests) {
        return Ok(None);
    }

    Ok(Some((meta.interface_digest, meta.output_digests)))
}

fn store_in_cas(
    out_dir: &Path,
    spec: &PolyglotActionSpec,
    input_key: &str,
    interface_digest: &str,
    output_digests: &BTreeMap<String, String>,
) -> Result<(), RunError> {
    let dir = cas_entry_dir(out_dir, input_key);
    if dir.join("meta.json").exists() {
        return Ok(());
    }

    let files_dir = dir.join("files");
    fs::create_dir_all(&files_dir)
        .map_err(|err| internal(format!("failed to create CAS files dir {}: {err}", files_dir.display())))?;

    let mut output_paths = Vec::with_capacity(spec.outputs.len());
    for (idx, out_path) in spec.outputs.iter().enumerate() {
        let dst = files_dir.join(format!("{idx}"));
        link_or_copy_atomic(out_path, &dst)?;
        output_paths.push(out_path.to_string_lossy().into_owned());
    }

    let meta = CasEntryMeta {
        input_key: input_key.to_string(),
        interface_digest: interface_digest.to_string(),
        output_digests: output_digests.clone(),
        output_paths,
    };
    let meta_bytes =
        serde_json::to_vec_pretty(&meta).map_err(|err| internal(format!("failed to serialize CAS metadata: {err}")))?;
    write_atomic_bytes(&dir.join("meta.json"), &meta_bytes)
}

enum ActionOutcome {
    Executed { interface_digest: String },
    CasHit { interface_digest: String },
    SkippedEarlyCutoff { interface_digest: String },
    SkippedUnchanged { interface_digest: String },
}

fn run_single_action(
    spec: &PolyglotActionSpec,
    out_dir: &Path,
    dep_interfaces: &BTreeMap<String, String>,
    upstream_mutated: bool,
) -> Result<ActionOutcome, RunError> {
    let input_key = compute_action_input_key(spec, dep_interfaces)?;

    // 1. Check local sidecar: already materialized & up to date?
    if let Some(sidecar) = load_sidecar(out_dir, &spec.id)
        && sidecar.input_key == input_key
        && outputs_match_digests(spec, &sidecar.output_digests)
    {
        if upstream_mutated {
            return Ok(ActionOutcome::SkippedEarlyCutoff {
                interface_digest: sidecar.interface_digest,
            });
        }
        return Ok(ActionOutcome::SkippedUnchanged {
            interface_digest: sidecar.interface_digest,
        });
    }

    // 2. Check local hardlink `.cas/polyglot/<input_key>/` cache!
    if let Some((interface_digest, output_digests)) = try_restore_from_cas(out_dir, spec, &input_key)? {
        save_sidecar(out_dir, &spec.id, &ActionSidecar {
            input_key,
            interface_digest: interface_digest.clone(),
            output_digests,
        })?;
        return Ok(ActionOutcome::CasHit { interface_digest });
    }

    // 3. Cache miss: execute the action command.
    for out_path in &spec.outputs {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                internal(format!("action '{}': failed to create output dir {}: {err}", spec.id, parent.display()))
            })?;
        }
    }

    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    let mut action_env = spec.env.clone();
    if spec.language.eq_ignore_ascii_case("go") && !action_env.contains_key("GOCACHEPROG") {
        let go_cache_dir = action_env.get("GOCACHE").map(PathBuf::from).unwrap_or_else(|| out_dir.join(".gocache"));
        configure_go_cache_env(&mut action_env, &go_cache_dir);
    }
    for (k, v) in &action_env {
        cmd.env(k, v);
    }

    let output = cmd.output().map_err(|err| {
        RunError::Build(format!(
            "polyglot action '{}' ({}) failed to spawn '{}': {err}",
            spec.id, spec.language, spec.argv[0]
        ))
    })?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RunError::Build(format!(
            "polyglot action '{}' ({}) exited with {:?}\ncmd: {:?}\nstdout:\n{}\nstderr:\n{}",
            spec.id,
            spec.language,
            output.status.code(),
            spec.argv,
            stdout.trim(),
            stderr.trim()
        )));
    }

    let mut output_digests = BTreeMap::new();
    for out_path in &spec.outputs {
        if !out_path.exists() {
            return Err(RunError::Build(format!(
                "polyglot action '{}' completed but declared output {} does not exist",
                spec.id,
                out_path.display()
            )));
        }
        let digest = raw_file_blake3(out_path)?;
        output_digests.insert(out_path.to_string_lossy().into_owned(), digest);
    }

    let interface_digest = compute_action_interface_digest(spec)?;
    store_in_cas(out_dir, spec, &input_key, &interface_digest, &output_digests)?;
    save_sidecar(out_dir, &spec.id, &ActionSidecar {
        input_key,
        interface_digest: interface_digest.clone(),
        output_digests,
    })?;

    Ok(ActionOutcome::Executed { interface_digest })
}

struct SchedulerState {
    ready: BinaryHeap<(usize, Reverse<String>)>,
    in_degree: HashMap<String, usize>,
    completed_interfaces: BTreeMap<String, String>,
    mutated_ancestors: HashSet<String>,
    executed_ids: Vec<String>,
    executed_actions: usize,
    cas_hits: usize,
    skipped_via_early_cutoff: usize,
    skipped_unchanged: usize,
    completed_count: usize,
    total_actions: usize,
    failed: Option<RunError>,
}

/// Execute a polyglot build DAG in parallel using critical-path scheduling,
/// hardlink `.cas/polyglot/` caching, and pluggable multi-language early cutoff.
pub fn execute_polyglot_dag(
    manifest: &PolyglotDagManifest,
    out_dir: &Path,
    prev_interfaces: &BTreeMap<String, String>,
) -> Result<PolyglotDagReport, RunError> {
    let t0 = Instant::now();
    fs::create_dir_all(out_dir)
        .map_err(|err| internal(format!("failed to create polyglot out_dir {}: {err}", out_dir.display())))?;

    if manifest.actions.is_empty() {
        return Ok(PolyglotDagReport {
            executed_actions: 0,
            cas_hits: 0,
            skipped_via_early_cutoff: 0,
            skipped_unchanged: 0,
            executed_ids: Vec::new(),
            interface_digests: BTreeMap::new(),
            elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    let dag = validate_dag(manifest)?;

    let mut initial_ready = BinaryHeap::new();
    for (id, &deg) in &dag.in_degree {
        if deg == 0 {
            let height = dag.cp_height.get(id).copied().unwrap_or(1);
            initial_ready.push((height, Reverse(id.clone())));
        }
    }

    let max_parallel = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(4);
    let worker_count = max_parallel.min(manifest.actions.len()).max(1);

    let shared = Mutex::new(SchedulerState {
        ready: initial_ready,
        in_degree: dag.in_degree,
        completed_interfaces: BTreeMap::new(),
        mutated_ancestors: HashSet::new(),
        executed_ids: Vec::new(),
        executed_actions: 0,
        cas_hits: 0,
        skipped_via_early_cutoff: 0,
        skipped_unchanged: 0,
        completed_count: 0,
        total_actions: manifest.actions.len(),
        failed: None,
    });
    let cv = Condvar::new();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let next_task = {
                        let mut state = match shared.lock() {
                            Ok(guard) => guard,
                            Err(_) => return,
                        };
                        loop {
                            if state.failed.is_some() || state.completed_count >= state.total_actions {
                                return;
                            }
                            if let Some((_, Reverse(id))) = state.ready.pop() {
                                let spec = dag.by_id[&id];
                                let mut dep_ifaces = BTreeMap::new();
                                let mut upstream_mutated = false;
                                for dep in &spec.deps {
                                    if let Some(d) = state.completed_interfaces.get(dep) {
                                        dep_ifaces.insert(dep.clone(), d.clone());
                                    }
                                    if state.mutated_ancestors.contains(dep) {
                                        upstream_mutated = true;
                                    }
                                }
                                break (id, spec, dep_ifaces, upstream_mutated);
                            }
                            state = match cv.wait(state) {
                                Ok(guard) => guard,
                                Err(_) => return,
                            };
                        }
                    };

                    let (id, spec, dep_ifaces, upstream_mutated) = next_task;
                    let res = run_single_action(spec, out_dir, &dep_ifaces, upstream_mutated);

                    let mut state = match shared.lock() {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };

                    match res {
                        Ok(outcome) => {
                            let (iface_digest, propagate_mutated) = match outcome {
                                ActionOutcome::Executed { interface_digest } => {
                                    state.executed_actions += 1;
                                    state.executed_ids.push(id.clone());
                                    // Upstream executed; if its interface matched prev_interfaces,
                                    // downstream actions will experience early cutoff!
                                    let _same_as_prev =
                                        prev_interfaces.get(&id).is_some_and(|prev| prev == &interface_digest);
                                    (interface_digest, true)
                                }
                                ActionOutcome::CasHit { interface_digest } => {
                                    state.cas_hits += 1;
                                    (interface_digest, upstream_mutated)
                                }
                                ActionOutcome::SkippedEarlyCutoff { interface_digest } => {
                                    state.skipped_via_early_cutoff += 1;
                                    (interface_digest, true)
                                }
                                ActionOutcome::SkippedUnchanged { interface_digest } => {
                                    state.skipped_unchanged += 1;
                                    (interface_digest, false)
                                }
                            };

                            if propagate_mutated {
                                state.mutated_ancestors.insert(id.clone());
                            }
                            state.completed_interfaces.insert(id.clone(), iface_digest);
                            state.completed_count += 1;

                            if let Some(children) = dag.dependents.get(&id) {
                                for child in children {
                                    if let Some(deg) = state.in_degree.get_mut(child) {
                                        *deg = deg.saturating_sub(1);
                                        if *deg == 0 {
                                            let h = dag.cp_height.get(child).copied().unwrap_or(1);
                                            state.ready.push((h, Reverse(child.clone())));
                                        }
                                    }
                                }
                            }
                            cv.notify_all();
                        }
                        Err(err) => {
                            if state.failed.is_none() {
                                state.failed = Some(err);
                            }
                            cv.notify_all();
                            return;
                        }
                    }
                }
            });
        }
    });

    let mut state = shared.into_inner().map_err(|_| internal("polyglot scheduler mutex poisoned"))?;
    if let Some(err) = state.failed.take() {
        return Err(err);
    }

    state.executed_ids.sort();
    Ok(PolyglotDagReport {
        executed_actions: state.executed_actions,
        cas_hits: state.cas_hits,
        skipped_via_early_cutoff: state.skipped_via_early_cutoff,
        skipped_unchanged: state.skipped_unchanged,
        executed_ids: state.executed_ids,
        interface_digests: state.completed_interfaces,
        elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Load a [`PolyglotDagManifest`] JSON file, auto-load/persist
/// `<out_dir>/polyglot_interfaces.json`, and execute the polyglot DAG.
pub fn execute_polyglot_dag_manifest_file(manifest_path: &Path, out_dir: &Path) -> Result<PolyglotDagReport, RunError> {
    let manifest_bytes = fs::read(manifest_path)
        .map_err(|err| internal(format!("failed to read polyglot DAG manifest {}: {err}", manifest_path.display())))?;
    let manifest: PolyglotDagManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|err| internal(format!("failed to parse polyglot DAG manifest {}: {err}", manifest_path.display())))?;

    let ifaces_path = out_dir.join(POLYGLOT_INTERFACES_FILE);
    let prev_interfaces: BTreeMap<String, String> =
        fs::read(&ifaces_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();

    let report = execute_polyglot_dag(&manifest, out_dir, &prev_interfaces)?;

    let out_bytes = serde_json::to_vec_pretty(&report.interface_digests)
        .map_err(|err| internal(format!("failed to serialize polyglot interface digests: {err}")))?;
    write_atomic_bytes(&ifaces_path, &out_bytes)?;

    Ok(report)
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Go Extractor Tests ----

    #[test]
    fn go_export_surface_ignores_comments_private_helpers_and_func_bodies() {
        let v1 = br#"
package mathcore

import "fmt"

// Exported constant
const ApiVersion = 1

var GlobalSeed int = 42

type Calculator interface {
    Compute(x uint64) uint64
}

type Stats struct {
    Count uint64
    Sum   uint64
}

func Compute(x uint64) uint64 {
    return helper(x) + 10
}

func helper(x uint64) uint64 {
    return x * 2
}
"#;
        let v2_private_and_comment_edit = br#"
package mathcore

import (
    "fmt"
    "math"
)

/* Block comment added */
const ApiVersion = 1

var GlobalSeed int = 999 // initializer change on typed var does not change ABI signature

type Calculator interface {
    Compute(x uint64) uint64
}

type Stats struct {
    Count uint64
    Sum   uint64
}

func Compute(x uint64) uint64 {
    // Totally rewritten body + new private helper call!
    _ = fmt.Sprint(math.Abs(1.0))
    return helper(x) + extraPrivate(x) + 777
}

func helper(x uint64) uint64 {
    return x * 3 + 5
}

func extraPrivate(x uint64) uint64 {
    return x ^ 0xff
}

type privateCache struct {
    entries map[string]int
}
"#;
        let v3_api_change = br#"
package mathcore

const ApiVersion = 1

var GlobalSeed int = 42

type Calculator interface {
    Compute(x uint64, extra uint64) uint64
}

type Stats struct {
    Count uint64
    Sum   uint64
}

func Compute(x uint64) uint64 {
    return x
}
"#;

        let d1 = extract_go_export_surface(v1);
        let d2 = extract_go_export_surface(v2_private_and_comment_edit);
        let d3 = extract_go_export_surface(v3_api_change);

        assert_eq!(d1, d2, "Go private helper, comment, and function body edits must preserve export surface");
        assert_ne!(d1, d3, "Go exported interface signature change must invalidate export surface");
    }

    // ---- TypeScript Extractor Tests ----

    #[test]
    fn ts_export_surface_ignores_comments_private_helpers_and_bodies() {
        let v1 = br#"
// Internal helper
function privateScale(n: number): number {
    return n * 2;
}

export interface Payload {
    id: number;
    value: number;
}

export type Score = number;

export enum Mode {
    Fast = 1,
    Safe = 2,
}

export function computeScore(p: Payload): Score {
    return privateScale(p.value) + 10;
}

export class Engine {
    public readonly version: number = 1;
    private cache: number = 0;

    public run(x: number): number {
        return this.cache + x;
    }

    private reset(): void {
        this.cache = 0;
    }
}
"#;
        let v2_private_edit = br#"
/* Rewritten internal implementation */
function privateScale(n: number): number {
    return n * 9 + 123;
}
function brandNewPrivateHelper(k: number): number {
    return k + 42;
}

export interface Payload {
    id: number;
    value: number;
}

export type Score = number;

export enum Mode {
    Fast = 1,
    Safe = 2,
}

export function computeScore(p: Payload): Score {
    return privateScale(p.value) + brandNewPrivateHelper(p.id);
}

export class Engine {
    public readonly version: number = 1;
    private cache: number = 999;
    #secret: string = "hidden";

    public run(x: number): number {
        return x * 100;
    }

    private reset(): void {
        this.cache = 42;
        this.#secret = "changed";
    }
}
"#;
        let v3_api_change = br#"
export interface Payload {
    id: number;
    value: number;
    tag: string;
}

export type Score = number;

export enum Mode {
    Fast = 1,
    Safe = 2,
}

export function computeScore(p: Payload): Score {
    return p.value;
}

export class Engine {
    public readonly version: number = 1;
    public run(x: number): number {
        return x;
    }
}
"#;

        let d1 = extract_typescript_export_surface(v1);
        let d2 = extract_typescript_export_surface(v2_private_edit);
        let d3 = extract_typescript_export_surface(v3_api_change);

        assert_eq!(
            d1, d2,
            "TypeScript private helpers, comments, private class fields, and bodies must preserve digest"
        );
        assert_ne!(d1, d3, "TypeScript exported interface change must invalidate digest");
    }

    // ---- Python Extractor Tests ----

    #[test]
    fn python_stub_surface_ignores_docstrings_private_helpers_and_bodies() {
        let v1 = br#"
# Module comment
API_SCALE = 7

def _private_helper(x: int) -> int:
    return x * 2

def compute_value(x: int, bias: int = 0) -> int:
    """Compute the score."""
    return _private_helper(x) + bias + API_SCALE

class Processor:
    """Processor docstring."""
    VERSION: int = 1

    def __init__(self, seed: int) -> None:
        self._seed = seed

    def _internal_step(self, n: int) -> int:
        return n + self._seed

    def run(self, n: int) -> int:
        return self._internal_step(n)
"#;
        let v2_private_edit = br#"
# Updated comment
API_SCALE = 7

def _private_helper(x: int) -> int:
    return (x * 13) ^ 0x55

def _another_private(y: int) -> int:
    return y + 999

def compute_value(x: int, bias: int = 0) -> int:
    """Completely updated docstring with extra details."""
    temp = _private_helper(x) + _another_private(bias)
    return temp + API_SCALE

class Processor:
    """New class docstring."""
    VERSION: int = 1

    def __init__(self, seed: int) -> None:
        self._seed = seed * 2

    def _internal_step(self, n: int) -> int:
        return n * 42 + self._seed

    def run(self, n: int) -> int:
        return self._internal_step(n) + 100
"#;
        let v3_api_change = br#"
API_SCALE = 7

def compute_value(x: int, bias: int = 0, extra: int = 1) -> int:
    return x + bias + extra

class Processor:
    VERSION: int = 1

    def __init__(self, seed: int) -> None:
        self._seed = seed

    def run(self, n: int) -> int:
        return n
"#;

        let d1 = extract_python_stub_surface(v1);
        let d2 = extract_python_stub_surface(v2_private_edit);
        let d3 = extract_python_stub_surface(v3_api_change);

        assert_eq!(d1, d2, "Python comments, docstrings, _private helpers, and bodies must preserve stub digest");
        assert_ne!(d1, d3, "Python public signature change must invalidate stub digest");
    }

    // ---- Zig Extractor Tests ----

    #[test]
    fn zig_pub_surface_skips_regular_bodies_but_hashes_comptime_bodies() {
        let v1 = br#"
// Zig core
pub const MAGIC: u64 = 1337;

fn privateMix(x: u64) u64 {
    return x * 3 + 1;
}

pub export fn zig_compute(x: u64) u64 {
    return privateMix(x) + MAGIC;
}

pub fn genericDouble(comptime T: type, x: T) T {
    return x + x;
}
"#;
        let v2_private_edit = br#"
// Updated comment
pub const MAGIC: u64 = 1337;

fn privateMix(x: u64) u64 {
    return (x * 7) ^ 0xdeadbeef;
}

fn brandNewPrivate(y: u64) u64 {
    return y + 99;
}

pub export fn zig_compute(x: u64) u64 {
    return privateMix(x) + brandNewPrivate(x) + MAGIC;
}

pub fn genericDouble(comptime T: type, x: T) T {
    return x + x;
}
"#;
        let v3_comptime_body_edit = br#"
pub const MAGIC: u64 = 1337;

pub export fn zig_compute(x: u64) u64 {
    return x + MAGIC;
}

pub fn genericDouble(comptime T: type, x: T) T {
    return x * 2 + 1;
}
"#;
        let v4_anytype_body_edit = br#"
pub const MAGIC: u64 = 1337;
pub fn apply(x: anytype) u64 {
    return @intCast(x + 1);
}
"#;
        let v5_anytype_body_edit_2 = br#"
pub const MAGIC: u64 = 1337;
pub fn apply(x: anytype) u64 {
    return @intCast(x + 2);
}
"#;

        let d1 = extract_zig_pub_surface(v1);
        let d2 = extract_zig_pub_surface(v2_private_edit);
        let d3 = extract_zig_pub_surface(v3_comptime_body_edit);
        let d4 = extract_zig_pub_surface(v4_anytype_body_edit);
        let d5 = extract_zig_pub_surface(v5_anytype_body_edit_2);

        assert_eq!(d1, d2, "Zig private helpers, comments, and non-comptime pub fn bodies must preserve digest");
        assert_ne!(d1, d3, "Zig comptime fn body edit must conservatively invalidate digest");
        assert_ne!(d4, d5, "Zig anytype fn body edit must conservatively invalidate digest");
    }

    // ---- Live Multi-Language End-to-End DAG Execution Test ----

    fn find_host_tool(name: &str, nix_glob_prefix: &str) -> Option<PathBuf> {
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        let entries = fs::read_dir("/nix/store").ok()?;
        let mut matches: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|entry| {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if s.contains(nix_glob_prefix) && !s.contains("source") && !s.contains("bootstrap") {
                    let bin = entry.path().join("bin").join(name);
                    if bin.is_file() {
                        return Some(bin);
                    }
                }
                None
            })
            .collect();
        matches.sort();
        matches.pop()
    }

    #[test]
    fn live_polyglot_dag_end_to_end_early_cutoff_and_cas_branch_switch() {
        let python = find_host_tool("python3", "-python3-3.");
        let node = find_host_tool("node", "-nodejs-");
        let zig = find_host_tool("zig", "-zig-0.");
        let go = find_host_tool("go", "-go-1.");

        // We need at least one real language toolchain on the host (in practice all 4 exist in /nix/store).
        if python.is_none() && node.is_none() && zig.is_none() && go.is_none() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path();
        let src_dir = ws.join("src");
        let out_dir = ws.join("out");
        let manifest_path = ws.join("polyglot_manifest.json");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&out_dir).expect("mkdir out");

        let mut actions = Vec::new();
        let mut upstream_ids = Vec::new();
        let mut editable_py_path: Option<PathBuf> = None;

        // 1. Python action
        if let Some(py_bin) = &python {
            let py_src = src_dir.join("py_lib.py");
            let py_out = out_dir.join("py_lib.stamp");
            fs::write(
                &py_src,
                "def _priv(x: int) -> int:\n    return x + 10\n\ndef compute(x: int) -> int:\n    return _priv(x)\n",
            )
            .expect("write py_lib.py");
            editable_py_path = Some(py_src.clone());

            actions.push(PolyglotActionSpec {
                id: "py_lib".into(),
                language: "python".into(),
                argv: vec![
                    py_bin.to_string_lossy().into_owned(),
                    "-c".into(),
                    format!(
                        "import py_compile, pathlib; py_compile.compile(r'{}', doraise=True); pathlib.Path(r'{}').write_text('ok')",
                        py_src.display(),
                        py_out.display()
                    ),
                ],
                cwd: Some(ws.to_path_buf()),
                env: BTreeMap::new(),
                inputs: vec![py_src.clone()],
                outputs: vec![py_out],
                interface_files: vec![py_src],
                deps: vec![],
                interface_mode: InterfaceCutoffMode::PythonStubSurface,
            });
            upstream_ids.push("py_lib".to_string());
        }

        // 2. Node / TypeScript action
        if let Some(node_bin) = &node {
            let ts_src = src_dir.join("ts_lib.mjs");
            let ts_out = out_dir.join("ts_lib.stamp");
            fs::write(&ts_src, "function priv(x) { return x * 2; }\nexport function compute(x) { return priv(x); }\n")
                .expect("write ts_lib.mjs");

            actions.push(PolyglotActionSpec {
                id: "ts_lib".into(),
                language: "typescript".into(),
                argv: vec![
                    node_bin.to_string_lossy().into_owned(),
                    "-e".into(),
                    format!("const fs = require('fs'); fs.writeFileSync('{}', 'ok');", ts_out.display()),
                ],
                cwd: Some(ws.to_path_buf()),
                env: BTreeMap::new(),
                inputs: vec![ts_src.clone()],
                outputs: vec![ts_out],
                interface_files: vec![ts_src],
                deps: vec![],
                interface_mode: InterfaceCutoffMode::TypeScriptExportSurface,
            });
            upstream_ids.push("ts_lib".to_string());
        }

        // 3. Zig shared library action (`NativeBinaryAbi`!)
        if let Some(zig_bin) = &zig {
            let zig_src = src_dir.join("zig_core.zig");
            let zig_so = out_dir.join("libzigcore.so");
            let zig_cache = ws.join(".zig-cache");
            fs::write(
                &zig_src,
                "fn privAdd(x: u64) u64 { return x + 7; }\nexport fn zig_compute(x: u64) u64 { return privAdd(x); }\n",
            )
            .expect("write zig_core.zig");

            let mut env = BTreeMap::new();
            env.insert("ZIG_LOCAL_CACHE_DIR".into(), zig_cache.to_string_lossy().into_owned());
            env.insert("ZIG_GLOBAL_CACHE_DIR".into(), zig_cache.to_string_lossy().into_owned());

            actions.push(PolyglotActionSpec {
                id: "zig_core".into(),
                language: "zig".into(),
                argv: vec![
                    zig_bin.to_string_lossy().into_owned(),
                    "build-lib".into(),
                    "-dynamic".into(),
                    "-OReleaseFast".into(),
                    format!("-femit-bin={}", zig_so.display()),
                    zig_src.to_string_lossy().into_owned(),
                ],
                cwd: Some(ws.to_path_buf()),
                env,
                inputs: vec![zig_src],
                outputs: vec![zig_so.clone()],
                interface_files: vec![zig_so],
                deps: vec![],
                interface_mode: InterfaceCutoffMode::NativeBinaryAbi,
            });
            upstream_ids.push("zig_core".to_string());
        }

        // 4. Go package action
        if let Some(go_bin) = &go {
            let go_dir = src_dir.join("gocore");
            fs::create_dir_all(&go_dir).expect("mkdir gocore");
            let go_mod = go_dir.join("go.mod");
            let go_src = go_dir.join("main.go");
            let go_bin_out = out_dir.join("go_svc");
            let go_cache = ws.join(".gocache");
            fs::write(&go_mod, "module example.com/gocore\n\ngo 1.22\n").expect("write go.mod");
            fs::write(
                &go_src,
                "package main\nimport \"fmt\"\nfunc privVal() uint64 { return 11 }\nfunc Compute(x uint64) uint64 { return x + privVal() }\nfunc main() { fmt.Println(Compute(10)) }\n",
            )
            .expect("write main.go");

            let mut env = BTreeMap::new();
            configure_go_cache_env(&mut env, &go_cache);
            env.insert("GOPATH".into(), ws.join(".gopath").to_string_lossy().into_owned());
            env.insert("HOME".into(), ws.to_string_lossy().into_owned());

            actions.push(PolyglotActionSpec {
                id: "go_svc".into(),
                language: "go".into(),
                argv: vec![
                    go_bin.to_string_lossy().into_owned(),
                    "build".into(),
                    "-o".into(),
                    go_bin_out.to_string_lossy().into_owned(),
                    ".".into(),
                ],
                cwd: Some(go_dir),
                env,
                inputs: vec![go_mod, go_src.clone()],
                outputs: vec![go_bin_out],
                interface_files: vec![go_src],
                deps: vec![],
                interface_mode: InterfaceCutoffMode::GoExportSurface,
            });
            upstream_ids.push("go_svc".to_string());
        }

        // 5. Downstream aggregator depending on all active languages
        let agg_out = out_dir.join("agg.stamp");
        let agg_runner = python
            .as_ref()
            .map(|p| {
                vec![
                    p.to_string_lossy().into_owned(),
                    "-c".into(),
                    format!("import pathlib; pathlib.Path(r'{}').write_text('agg-ok')", agg_out.display()),
                ]
            })
            .unwrap_or_else(|| {
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("printf agg-ok > '{}'", agg_out.display()),
                ]
            });

        actions.push(PolyglotActionSpec {
            id: "aggregator".into(),
            language: "polyglot".into(),
            argv: agg_runner,
            cwd: Some(ws.to_path_buf()),
            env: BTreeMap::new(),
            inputs: vec![],
            outputs: vec![agg_out],
            interface_files: vec![],
            deps: upstream_ids.clone(),
            interface_mode: InterfaceCutoffMode::OutputBytes,
        });

        let total = actions.len();
        let manifest = PolyglotDagManifest { actions };
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).expect("serialize manifest"))
            .expect("write manifest");

        // Stage 1: Cold build
        let r1 = execute_polyglot_dag_manifest_file(&manifest_path, &out_dir).expect("cold build");
        assert_eq!(r1.executed_actions, total);
        assert_eq!(r1.cas_hits, 0);
        assert_eq!(r1.skipped_via_early_cutoff, 0);
        assert_eq!(r1.skipped_unchanged, 0);

        // Stage 2: 0-action no-op
        let r2 = execute_polyglot_dag_manifest_file(&manifest_path, &out_dir).expect("noop");
        assert_eq!(r2.executed_actions, 0);
        assert_eq!(r2.cas_hits, 0);
        assert_eq!(r2.skipped_unchanged, total);

        // Stage 3: Private-body early cutoff (edit Python private helper, public signature unchanged)
        if let Some(py_src) = &editable_py_path {
            let branch_a_code = fs::read_to_string(py_src).expect("read branch A");
            fs::write(
                py_src,
                "def _priv(x: int) -> int:\n    return x + 999\n\ndef compute(x: int) -> int:\n    return _priv(x) + 1\n",
            )
            .expect("write private edit");

            let r3 = execute_polyglot_dag_manifest_file(&manifest_path, &out_dir).expect("private edit");
            assert_eq!(r3.executed_actions, 1);
            assert_eq!(r3.executed_ids, vec!["py_lib".to_string()]);
            assert_eq!(r3.skipped_via_early_cutoff, 1, "aggregator must be skipped via PythonStubSurface early cutoff");

            // Stage 4: Public-API cascade (Branch B adds a new parameter to `compute`)
            fs::write(
                py_src,
                "def _priv(x: int) -> int:\n    return x + 10\n\ndef compute(x: int, extra: int = 2) -> int:\n    return _priv(x) + extra\n",
            )
            .expect("write public API change");

            let r4 = execute_polyglot_dag_manifest_file(&manifest_path, &out_dir).expect("public API cascade");
            assert_eq!(r4.executed_actions, 2);
            assert_eq!(r4.executed_ids, vec!["aggregator".to_string(), "py_lib".to_string()]);

            // Stage 5: Branch-switch restoration back to Branch A -> 0 executions, CAS hits!
            fs::write(py_src, branch_a_code).expect("restore branch A");
            let r5 = execute_polyglot_dag_manifest_file(&manifest_path, &out_dir).expect("branch switch restore");
            assert_eq!(r5.executed_actions, 0, "branch-switch restoration must execute 0 actions via .cas/polyglot/");
            assert!(r5.cas_hits >= 2, "expected >= 2 CAS hits on branch-switch restore, got {}", r5.cas_hits);
        }
    }

    #[test]
    fn configure_go_cache_env_wires_gocacheprog_and_mantle_gocache_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache_dir = tmp.path().join("go-cache");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let fake_prog = bin_dir.join(MANTLE_GOCACHE_PROG_BIN);
        fs::write(&fake_prog, b"#!/bin/sh\nexit 0\n").expect("write fake gocache prog");

        let mut env = BTreeMap::new();
        configure_go_cache_env_with_prog(&mut env, &cache_dir, Some(&fake_prog));

        assert_eq!(env.get("GOCACHE").map(String::as_str), Some(cache_dir.to_string_lossy().as_ref()));
        assert_eq!(env.get("GOCACHEPROG").map(String::as_str), Some(fake_prog.to_string_lossy().as_ref()));
        assert_eq!(env.get("MANTLE_GOCACHE_DIR").map(String::as_str), Some(cache_dir.to_string_lossy().as_ref()));
    }

    #[test]
    fn configure_go_cache_env_falls_back_when_prog_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache_dir = tmp.path().join("go-cache");

        let mut env = BTreeMap::new();
        configure_go_cache_env_with_prog(&mut env, &cache_dir, None);

        assert_eq!(env.get("GOCACHE").map(String::as_str), Some(cache_dir.to_string_lossy().as_ref()));
        assert!(!env.contains_key("GOCACHEPROG"));
        assert!(!env.contains_key("MANTLE_GOCACHE_DIR"));
    }

    #[test]
    fn configure_go_cache_env_discovers_sibling_and_path_binary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sibling_dir = tmp.path().join("sibling");
        let path_dir = tmp.path().join("path-bin");
        fs::create_dir_all(&sibling_dir).expect("mkdir sibling");
        fs::create_dir_all(&path_dir).expect("mkdir path-bin");

        let fake_exe = sibling_dir.join("mantle");
        fs::write(&fake_exe, b"").expect("write fake exe");
        let sibling_prog = sibling_dir.join(MANTLE_GOCACHE_PROG_BIN);
        let path_prog = path_dir.join(MANTLE_GOCACHE_PROG_BIN);
        fs::write(&path_prog, b"").expect("write path prog");

        let path_os = std::env::join_paths([&path_dir]).expect("join PATH");

        // When not next to exe, discovers on PATH.
        assert_eq!(find_mantle_gocache_prog_in(Some(&fake_exe), Some(path_os.as_os_str())), Some(path_prog.clone()));

        // When installed alongside current exe, prefers sibling over PATH.
        fs::write(&sibling_prog, b"").expect("write sibling prog");
        assert_eq!(find_mantle_gocache_prog_in(Some(&fake_exe), Some(path_os.as_os_str())), Some(sibling_prog.clone()));

        // Public helper always populates GOCACHE even in environments without the binary.
        let cache_dir = tmp.path().join("cache");
        let mut env = BTreeMap::new();
        configure_go_cache_env(&mut env, &cache_dir);
        assert_eq!(env.get("GOCACHE").map(String::as_str), Some(cache_dir.to_string_lossy().as_ref()));
    }
}
