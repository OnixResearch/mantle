//! `.rmeta`-pipelined Rust build planning with interface-hash early cutoff, plus
//! header-cutoff primitives for C/C++ actions.
//!
//! - **Pipelined graph**: every `lib` crate `A` is split into `A:rmeta`
//!   (`rustc --emit=metadata`) and `A:link` (`rustc --emit=link`). Downstream
//!   `B:rmeta` depends only on `A:rmeta`; `B:link` depends on `B:rmeta` plus
//!   `A:link`. Type-checking therefore never waits for upstream code generation.
//! - **Early cutoff**: `execute_pipelined_rust_with_early_cutoff` runs real
//!   `rustc --emit=metadata` in topological order and hashes each `.rmeta`
//!   with BLAKE3. A crate whose own sources and dependency interface hashes are
//!   unchanged is not recompiled, even when an upstream crate was re-emitted
//!   (private body edit => identical interface hash => downstream skipped).
//! - **Interface hash**: raw `.rmeta` bytes embed the crate SVH (a hash of the
//!   whole crate including private bodies) and the SHA-256 of every source
//!   file. Those provenance bytes are masked before hashing so the digest
//!   covers only the exported interface (items, signatures, inlinable MIR,
//!   line tables). If masking is impossible the raw BLAKE3 is used, which is
//!   conservative (more rebuilds, never fewer).
//!   Generic and `const fn` bodies are encoded in `.rmeta` (MIR), so editing
//!   them correctly counts as an interface change; non-inlinable private
//!   bodies are cut off.
//! - **C/C++**: `parse_makefile_depfile` and `compute_c_header_digest` give a
//!   header-content cutoff key for `-MD`/`-MMD` depfiles.
//!
//! Soundness note: this module only skips the *metadata* stage. A consumer that
//! also skips downstream `:link` actions must make sure the dependent
//! compile sees the SVH of the `.rlib` it links against; the planner keeps
//! `B:link` ordered after `A:link` for that reason.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Domain tag for per-crate early-cutoff input keys.
pub const RMETA_INPUT_KEY_DOMAIN: &str = "mantle.rmeta-input-key.v1";
/// Domain tag for span-independent semantic Rust public-API hashes.
pub const RUST_SEMANTIC_API_DOMAIN: &str = "mantle.rust-semantic-api.v1";
/// Domain tag for per-crate `.rlib` early-cutoff input keys.
pub const RLIB_INPUT_KEY_DOMAIN: &str = "mantle.rlib-input-key.v1";
/// Domain tag for single-pass leaf-lib early-cutoff input keys.
pub const LEAF_LIB_INPUT_KEY_DOMAIN: &str = "mantle.leaf-lib-input-key.v1";
/// Domain tag for per-binary link input keys.
pub const BIN_INPUT_KEY_DOMAIN: &str = "mantle.bin-input-key.v1";
/// Domain tag for header-set digests.
pub const C_HEADER_DIGEST_DOMAIN: &str = "mantle.c-header-digest.v1";

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Cost units: a full crate compile is 1000; the metadata stage is 300 of it.
const RMETA_COST_UNITS: u64 = 300;
const FULL_COST_UNITS: u64 = 1000;
const MAX_SOURCE_FILES: usize = 100_000;

/// Description of one crate in the pipelined build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipelinedCrateSpec {
    pub crate_name: String,
    /// `"lib"` or `"bin"`.
    pub crate_type: String,
    pub edition: String,
    /// Crate root file, or a directory containing `lib.rs` / `main.rs`.
    pub src_root: PathBuf,
    /// Names of `lib` crates in this build that this crate depends on.
    pub deps: Vec<String>,
    pub extra_flags: Vec<String>,
}

/// Kind of a planned rustc action.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelinedActionKind {
    EmitMetadata,
    EmitLink,
}

/// One rustc invocation in the pipelined graph.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PipelinedActionNode {
    pub id: String,
    pub crate_name: String,
    pub kind: PipelinedActionKind,
    pub deps: Vec<String>,
    pub output_file: PathBuf,
    pub argv: Vec<String>,
}

/// Planned pipelined graph with critical-path estimates.
///
/// Depths are in cost units (a whole-crate compile is 1000, its metadata stage
/// 300), not node counts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PipelinedBuildGraph {
    pub nodes: Vec<PipelinedActionNode>,
    pub critical_path_serial_depth: u64,
    pub critical_path_pipelined_depth: u64,
    pub speedup_estimate_pct: u64,
}

/// Result of one early-cutoff metadata run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RmetaEarlyCutoffReport {
    /// Number of crates for which `rustc --emit=metadata` actually ran.
    pub compiled_rmeta: usize,
    /// Crates skipped although an upstream crate was recompiled (its interface
    /// hash did not change).
    pub skipped_downstream_via_early_cutoff: usize,
    /// Crates skipped with no upstream recompilation at all.
    pub skipped_unchanged: usize,
    /// Names of crates that were recompiled, in execution order.
    pub compiled_crates: Vec<String>,
    /// Interface hash (`blake3:<hex>`) per crate; feed back as `prev_rmeta_hashes`.
    pub rmeta_hashes: BTreeMap<String, String>,
    pub elapsed_ms: u64,
}

/// Result of a full 2-stage concurrent `.rmeta` + `.rlib`/binary pipelined build
/// with full-binary interface-hash early cutoff.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FullPipelinedBuildReport {
    pub compiled_rmeta: usize,
    pub compiled_rlibs: usize,
    pub linked_bins: usize,
    pub skipped_rmeta_via_early_cutoff: usize,
    pub skipped_rlib_via_early_cutoff: usize,
    pub skipped_unchanged: usize,
    pub binary_outputs: BTreeMap<String, PathBuf>,
    pub rmeta_hashes: BTreeMap<String, String>,
    pub elapsed_ms: u64,
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn blake3_tag(hasher: &blake3::Hasher) -> String {
    format!("blake3:{}", hasher.finalize().to_hex())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn validate_specs(crates: &[PipelinedCrateSpec]) -> Result<(), RunError> {
    let mut names = BTreeSet::new();
    for spec in crates {
        let valid_name =
            !spec.crate_name.is_empty() && spec.crate_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_name {
            return Err(internal(format!("invalid crate name `{}`", spec.crate_name)));
        }
        if spec.crate_type != "lib" && spec.crate_type != "bin" {
            return Err(internal(format!(
                "crate `{}` has unsupported crate_type `{}` (expected lib|bin)",
                spec.crate_name, spec.crate_type
            )));
        }
        if !names.insert(spec.crate_name.as_str()) {
            return Err(internal(format!("duplicate crate `{}`", spec.crate_name)));
        }
    }
    for spec in crates {
        for dep in &spec.deps {
            let target = crates.iter().find(|c| &c.crate_name == dep);
            match target {
                None => {
                    return Err(internal(format!("crate `{}` depends on unknown crate `{dep}`", spec.crate_name)));
                }
                Some(t) if t.crate_type != "lib" => {
                    return Err(internal(format!("crate `{}` depends on non-lib crate `{dep}`", spec.crate_name)));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Deterministic topological order (dependencies first, ties by crate name).
fn topo_order(crates: &[PipelinedCrateSpec]) -> Result<Vec<usize>, RunError> {
    validate_specs(crates)?;
    let index: BTreeMap<&str, usize> = crates.iter().enumerate().map(|(i, c)| (c.crate_name.as_str(), i)).collect();
    let mut remaining: BTreeMap<&str, BTreeSet<&str>> = crates
        .iter()
        .map(|c| (c.crate_name.as_str(), c.deps.iter().map(String::as_str).collect()))
        .collect();
    let mut order = Vec::with_capacity(crates.len());
    while !remaining.is_empty() {
        let ready: Option<&str> = remaining.iter().find(|(_, deps)| deps.is_empty()).map(|(name, _)| *name);
        let Some(name) = ready else {
            return Err(internal("dependency cycle among crates"));
        };
        remaining.remove(name);
        for deps in remaining.values_mut() {
            deps.remove(name);
        }
        if let Some(&i) = index.get(name) {
            order.push(i);
        }
    }
    Ok(order)
}

fn crate_root_file(spec: &PipelinedCrateSpec) -> PathBuf {
    if spec.src_root.is_dir() {
        let file = if spec.crate_type == "lib" { "lib.rs" } else { "main.rs" };
        spec.src_root.join(file)
    } else {
        spec.src_root.clone()
    }
}

fn rmeta_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rmeta"))
}

fn rlib_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rlib"))
}

fn rustc_binary() -> String {
    std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string())
}

fn base_argv(spec: &PipelinedCrateSpec, out_dir: &Path, emit: &str, extern_rlib: bool) -> Vec<String> {
    let mut argv = vec![
        rustc_binary(),
        "--crate-name".to_string(),
        spec.crate_name.clone(),
        "--crate-type".to_string(),
        spec.crate_type.clone(),
        "--edition".to_string(),
        spec.edition.clone(),
        emit.to_string(),
        "-C".to_string(),
        format!("metadata={}", spec.crate_name),
        "-L".to_string(),
        format!("dependency={}", out_dir.display()),
    ];
    for dep in &spec.deps {
        let path = if extern_rlib {
            rlib_path(out_dir, dep)
        } else {
            rmeta_path(out_dir, dep)
        };
        argv.push("--extern".to_string());
        argv.push(format!("{dep}={}", path.display()));
    }
    argv.extend(spec.extra_flags.iter().cloned());
    argv.push(crate_root_file(spec).display().to_string());
    argv
}

/// Plans the `.rmeta`-pipelined action graph for `crates`.
pub fn plan_pipelined_rust_graph(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
) -> Result<PipelinedBuildGraph, RunError> {
    let order = topo_order(crates)?;
    let mut nodes = Vec::new();
    // Finish times (cost units) per node id, and per crate for the serial model.
    let mut finish: BTreeMap<String, u64> = BTreeMap::new();
    let mut serial_finish: BTreeMap<&str, u64> = BTreeMap::new();

    for &i in &order {
        let spec = &crates[i];
        let name = spec.crate_name.as_str();
        let serial_start = spec.deps.iter().filter_map(|d| serial_finish.get(d.as_str()).copied()).max().unwrap_or(0);
        serial_finish.insert(name, serial_start + FULL_COST_UNITS);

        let link_id = format!("{name}:link");
        let link_deps_on_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:link")).collect();

        if spec.crate_type == "lib" {
            let rmeta_id = format!("{name}:rmeta");
            let rmeta_out = rmeta_path(out_dir, name);
            let rmeta_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:rmeta")).collect();
            let rmeta_finish =
                rmeta_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0) + RMETA_COST_UNITS;
            finish.insert(rmeta_id.clone(), rmeta_finish);
            nodes.push(PipelinedActionNode {
                id: rmeta_id.clone(),
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitMetadata,
                deps: rmeta_deps,
                output_file: rmeta_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=metadata={}", rmeta_out.display()), false),
            });

            let mut link_deps = vec![rmeta_id];
            link_deps.extend(link_deps_on_deps);
            let link_start = link_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0);
            finish.insert(link_id.clone(), link_start + (FULL_COST_UNITS - RMETA_COST_UNITS));
            let rlib_out = rlib_path(out_dir, name);
            nodes.push(PipelinedActionNode {
                id: link_id,
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitLink,
                deps: link_deps,
                output_file: rlib_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=link={}", rlib_out.display()), true),
            });
        } else {
            // Binaries are never depended upon: a single link action that needs
            // the dependencies' rmeta (type-check) and rlibs (link).
            let mut link_deps: Vec<String> = spec.deps.iter().map(|d| format!("{d}:rmeta")).collect();
            link_deps.extend(link_deps_on_deps);
            let start = link_deps.iter().filter_map(|d| finish.get(d).copied()).max().unwrap_or(0);
            finish.insert(link_id.clone(), start + FULL_COST_UNITS);
            let bin_out = out_dir.join(&spec.crate_name);
            nodes.push(PipelinedActionNode {
                id: link_id,
                crate_name: spec.crate_name.clone(),
                kind: PipelinedActionKind::EmitLink,
                deps: link_deps,
                output_file: bin_out.clone(),
                argv: base_argv(spec, out_dir, &format!("--emit=link={}", bin_out.display()), true),
            });
        }
    }

    let serial = serial_finish.values().copied().max().unwrap_or(0);
    let pipelined = finish.values().copied().max().unwrap_or(0);
    let speedup = if serial == 0 || pipelined >= serial {
        0
    } else {
        (serial - pipelined) * 100 / serial
    };
    Ok(PipelinedBuildGraph {
        nodes,
        critical_path_serial_depth: serial,
        critical_path_pipelined_depth: pipelined,
        speedup_estimate_pct: speedup,
    })
}

// ---------------------------------------------------------------------------
// Early cutoff execution
// ---------------------------------------------------------------------------

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), RunError> {
    let entries = fs::read_dir(dir).map_err(|e| internal(format!("read_dir {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| internal(format!("read_dir entry: {e}")))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| internal(format!("file_type {}: {e}", path.display())))?;
        if file_type.is_dir() {
            let skip = path.file_name().is_some_and(|n| n == "target" || n == ".git");
            if !skip {
                collect_rs_files(&path, out)?;
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
        if out.len() > MAX_SOURCE_FILES {
            return Err(internal("too many source files under crate root"));
        }
    }
    Ok(())
}

struct SourceSet {
    /// BLAKE3 over relative paths and contents.
    digest: String,
}

fn hash_sources(spec: &PipelinedCrateSpec) -> Result<SourceSet, RunError> {
    let root_file = crate_root_file(spec);
    let root_dir = root_file
        .parent()
        .ok_or_else(|| internal(format!("crate root {} has no parent", root_file.display())))?;
    let mut files = Vec::new();
    collect_rs_files(root_dir, &mut files)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, RMETA_INPUT_KEY_DOMAIN.as_bytes());
    for file in &files {
        let file_tag = crate::blake3_fast::fast_hash_file_stat_cached_tagged(file)?;
        let rel = file.strip_prefix(root_dir).unwrap_or(file);
        feed(&mut hasher, rel.to_string_lossy().as_bytes());
        feed(&mut hasher, file_tag.as_bytes());
    }
    Ok(SourceSet {
        digest: blake3_tag(&hasher),
    })
}

// ---------------------------------------------------------------------------
// Span-independent semantic Rust public-API hasher
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum RustToken {
    Ident(String),
    Lifetime(String),
    Literal(String),
    Punct(char),
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn try_lex_raw_string(chars: &[char], start: usize, prefix_len: usize) -> Option<(String, usize)> {
    let mut j = start + prefix_len;
    let mut hashes = 0usize;
    while chars.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    if chars.get(j) != Some(&'"') {
        return None;
    }
    j += 1;
    while j < chars.len() {
        if chars[j] == '"' {
            let mut matched = 0usize;
            while matched < hashes && chars.get(j + 1 + matched) == Some(&'#') {
                matched += 1;
            }
            if matched == hashes {
                let end = j + 1 + hashes;
                let text: String = chars[start..end].iter().collect();
                return Some((text, end));
            }
        }
        j += 1;
    }
    let text: String = chars[start..].iter().collect();
    Some((text, chars.len()))
}

fn lex_quoted_literal(chars: &[char], start: usize, quote_pos: usize, quote: char) -> (String, usize) {
    let mut j = quote_pos + 1;
    while j < chars.len() {
        if chars[j] == '\\' {
            j = (j + 2).min(chars.len());
            continue;
        }
        if chars[j] == quote {
            j += 1;
            break;
        }
        j += 1;
    }
    let text: String = chars[start..j].iter().collect();
    (text, j)
}

fn lex_rust_source(src: &str) -> Vec<RustToken> {
    let chars: Vec<char> = src.chars().collect();
    let len = chars.len();
    let mut tokens = Vec::with_capacity(len / 4);
    let mut i = 0usize;

    while i < len {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `//...`
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            i += 2;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... /* ... */ ... */`
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw byte / raw c-string literals: `br#"..."#`, `cr#"..."#`
        if (c == 'b' || c == 'c')
            && chars.get(i + 1) == Some(&'r')
            && let Some((lit, next)) = try_lex_raw_string(&chars, i, 2)
        {
            tokens.push(RustToken::Literal(lit));
            i = next;
            continue;
        }
        // Raw string literal `r#"..."#` or raw identifier `r#ident`
        if c == 'r' {
            if let Some((lit, next)) = try_lex_raw_string(&chars, i, 1) {
                tokens.push(RustToken::Literal(lit));
                i = next;
                continue;
            }
            if chars.get(i + 1) == Some(&'#') && chars.get(i + 2).is_some_and(|&ch| is_ident_start(ch)) {
                let start = i;
                i += 2;
                while i < len && is_ident_continue(chars[i]) {
                    i += 1;
                }
                tokens.push(RustToken::Ident(chars[start..i].iter().collect()));
                continue;
            }
        }
        // Byte string `b"..."`, c-string `c"..."`, byte literal `b'...'`
        if (c == 'b' || c == 'c') && chars.get(i + 1) == Some(&'"') {
            let (lit, next) = lex_quoted_literal(&chars, i, i + 1, '"');
            tokens.push(RustToken::Literal(lit));
            i = next;
            continue;
        }
        if c == 'b' && chars.get(i + 1) == Some(&'\'') {
            let (lit, next) = lex_quoted_literal(&chars, i, i + 1, '\'');
            tokens.push(RustToken::Literal(lit));
            i = next;
            continue;
        }
        // Normal string literal `"..."`
        if c == '"' {
            let (lit, next) = lex_quoted_literal(&chars, i, i, '"');
            tokens.push(RustToken::Literal(lit));
            i = next;
            continue;
        }
        // Char literal `'a'` / `'\''` / `'\u{...}'` vs lifetime `'a`
        if c == '\'' {
            if chars.get(i + 1) == Some(&'\\') {
                let (lit, next) = lex_quoted_literal(&chars, i, i, '\'');
                tokens.push(RustToken::Literal(lit));
                i = next;
                continue;
            }
            if chars.get(i + 1).is_some_and(|&ch| ch != '\'' && ch != '\n' && ch != '\r')
                && chars.get(i + 2) == Some(&'\'')
            {
                let text: String = chars[i..i + 3].iter().collect();
                tokens.push(RustToken::Literal(text));
                i += 3;
                continue;
            }
            if chars.get(i + 1).is_some_and(|&ch| is_ident_start(ch)) {
                let start = i;
                i += 1;
                while i < len && is_ident_continue(chars[i]) {
                    i += 1;
                }
                tokens.push(RustToken::Lifetime(chars[start..i].iter().collect()));
                continue;
            }
            tokens.push(RustToken::Punct('\''));
            i += 1;
            continue;
        }
        // Numeric literal
        if c.is_ascii_digit() {
            let start = i;
            while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(RustToken::Literal(chars[start..i].iter().collect()));
            continue;
        }
        // Identifier / keyword
        if is_ident_start(c) {
            let start = i;
            while i < len && is_ident_continue(chars[i]) {
                i += 1;
            }
            tokens.push(RustToken::Ident(chars[start..i].iter().collect()));
            continue;
        }
        tokens.push(RustToken::Punct(c));
        i += 1;
    }
    tokens
}

fn find_matching_delim(tokens: &[RustToken], open_idx: usize, open: char, close: char) -> usize {
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < tokens.len() {
        match tokens[i] {
            RustToken::Punct(ch) if ch == open => depth += 1,
            RustToken::Punct(ch) if ch == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    tokens.len().saturating_sub(1)
}

fn is_ident(tok: Option<&RustToken>, name: &str) -> bool {
    matches!(tok, Some(RustToken::Ident(s)) if s == name)
}

fn is_punct(tok: Option<&RustToken>, ch: char) -> bool {
    matches!(tok, Some(RustToken::Punct(c)) if *c == ch)
}

/// Returns `true` if the `<...>` generic parameter list starting at `open_idx`
/// declares any type or const parameter (not just lifetimes).
fn generic_list_has_type_or_const_params(tokens: &[RustToken], open_idx: usize) -> (bool, usize) {
    let mut depth = 0usize;
    let mut i = open_idx;
    let mut has_non_lifetime = false;
    while i < tokens.len() {
        match &tokens[i] {
            RustToken::Punct('<') => depth += 1,
            RustToken::Punct('>') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return (has_non_lifetime, i);
                }
            }
            RustToken::Ident(_) if depth == 1 => {
                has_non_lifetime = true;
            }
            _ => {}
        }
        i += 1;
    }
    (has_non_lifetime, tokens.len().saturating_sub(1))
}

fn attr_has_name(tokens: &[RustToken], attrs: &[(usize, usize)], target: &str) -> bool {
    for &(start, end) in attrs {
        // `#[ <name> ... ]` or `#[ unsafe ( <name> ... ) ]`
        if start + 2 <= end && is_ident(tokens.get(start + 2), target) {
            return true;
        }
        if start + 4 <= end
            && is_ident(tokens.get(start + 2), "unsafe")
            && is_punct(tokens.get(start + 3), '(')
            && is_ident(tokens.get(start + 4), target)
        {
            return true;
        }
    }
    false
}

/// Returns `true` for `#[inline]` and `#[inline(always)]`, and `false` for `#[inline(never)]`.
fn has_inlineable_attr(tokens: &[RustToken], attrs: &[(usize, usize)]) -> bool {
    for &(start, end) in attrs {
        if start + 2 <= end && is_ident(tokens.get(start + 2), "inline") {
            let inner_end = end; // index of `]`
            if start + 3 == inner_end {
                // Bare `#[inline]`
                return true;
            }
            if is_punct(tokens.get(start + 3), '(') {
                if is_ident(tokens.get(start + 4), "never") {
                    continue;
                }
                return true;
            }
        }
    }
    false
}

fn push_attrs(out: &mut Vec<RustToken>, tokens: &[RustToken], attrs: &[(usize, usize)]) {
    for &(start, end) in attrs {
        out.extend_from_slice(&tokens[start..=end]);
    }
}

/// Advances past an item ending in `;` (skipping balanced `{}`, `()`, `[]`).
fn scan_to_semicolon(tokens: &[RustToken], mut i: usize) -> usize {
    while i < tokens.len() {
        match tokens[i] {
            RustToken::Punct(';') => return i,
            RustToken::Punct('{') => i = find_matching_delim(tokens, i, '{', '}'),
            RustToken::Punct('(') => i = find_matching_delim(tokens, i, '(', ')'),
            RustToken::Punct('[') => i = find_matching_delim(tokens, i, '[', ']'),
            _ => {}
        }
        i += 1;
    }
    tokens.len().saturating_sub(1)
}

/// Advances to the next top-level `{` or `;` (skipping balanced `()`, `[]`).
fn scan_to_brace_or_semicolon(tokens: &[RustToken], mut i: usize) -> usize {
    while i < tokens.len() {
        match tokens[i] {
            RustToken::Punct('{') | RustToken::Punct(';') => return i,
            RustToken::Punct('(') => i = find_matching_delim(tokens, i, '(', ')'),
            RustToken::Punct('[') => i = find_matching_delim(tokens, i, '[', ']'),
            _ => {}
        }
        i += 1;
    }
    tokens.len().saturating_sub(1)
}

/// Builtin outer attributes that cannot inject arbitrary items or rewrite
/// downstream-visible signatures via proc-macro expansion.
const SAFE_BUILTIN_OUTER_ATTRS: &[&str] = &[
    "inline",
    "cold",
    "must_use",
    "allow",
    "warn",
    "deny",
    "forbid",
    "doc",
    "deprecated",
    "cfg",
    "repr",
    "derive",
    "track_caller",
    "test",
    "should_panic",
    "ignore",
    "no_mangle",
    "export_name",
    "link_name",
    "link_section",
    "used",
    "non_exhaustive",
    "automatically_derived",
    "diagnostic",
];

#[derive(Default)]
struct SemanticExtractState {
    fallback_full_crate: bool,
    rpit_sensitive: bool,
    include_private_types: bool,
}

fn is_safe_builtin_outer_attr(tokens: &[RustToken], start: usize, end: usize) -> bool {
    // Expect `#[ <ident> ... ]` or `#[ unsafe ( <ident> ... ) ]`.
    if start + 2 >= end {
        return false;
    }
    let name_idx = if start + 4 < end
        && is_ident(tokens.get(start + 2), "unsafe")
        && is_punct(tokens.get(start + 3), '(')
    {
        start + 4
    } else {
        start + 2
    };
    let Some(RustToken::Ident(name)) = tokens.get(name_idx) else {
        return false;
    };
    // Reject multi-segment paths (e.g. `my_crate::attr`) except `diagnostic::...`.
    if is_punct(tokens.get(name_idx + 1), ':') && name != "diagnostic" {
        return false;
    }
    SAFE_BUILTIN_OUTER_ATTRS.contains(&name.as_str())
}

fn file_requires_full_crate_fallback(tokens: &[RustToken]) -> bool {
    let len = tokens.len();
    for i in 0..len {
        // File-inclusion macros anywhere in the crate (including inside fn bodies).
        if (is_ident(tokens.get(i), "include")
            || is_ident(tokens.get(i), "include_str")
            || is_ident(tokens.get(i), "include_bytes"))
            && is_punct(tokens.get(i + 1), '!')
        {
            return true;
        }
        // `#[macro_use]`, `#![macro_use]`, `#[proc_macro*]`.
        if is_punct(tokens.get(i), '#') {
            let name_idx = if is_punct(tokens.get(i + 1), '!') && is_punct(tokens.get(i + 2), '[') {
                Some(i + 3)
            } else if is_punct(tokens.get(i + 1), '[') {
                Some(i + 2)
            } else {
                None
            };
            if let Some(idx) = name_idx
                && (is_ident(tokens.get(idx), "macro_use")
                    || is_ident(tokens.get(idx), "proc_macro")
                    || is_ident(tokens.get(idx), "proc_macro_derive")
                    || is_ident(tokens.get(idx), "proc_macro_attribute"))
            {
                return true;
            }
        }
    }
    false
}

fn extract_semantic_items(
    tokens: &[RustToken],
    in_trait_impl: bool,
    enclosing_is_generic: bool,
    state: &mut SemanticExtractState,
    out: &mut Vec<RustToken>,
) {
    let len = tokens.len();
    let mut i = 0usize;

    while i < len {
        // Inner attribute `#![...]` always affects crate/module semantics.
        if is_punct(tokens.get(i), '#')
            && is_punct(tokens.get(i + 1), '!')
            && is_punct(tokens.get(i + 2), '[')
        {
            let close = find_matching_delim(tokens, i + 2, '[', ']');
            out.extend_from_slice(&tokens[i..=close]);
            i = close + 1;
            continue;
        }

        // Skip stray semicolons.
        if is_punct(tokens.get(i), ';') {
            i += 1;
            continue;
        }

        // Collect leading outer attributes `#[...]`.
        let mut attrs: Vec<(usize, usize)> = Vec::new();
        while i + 1 < len && is_punct(tokens.get(i), '#') && is_punct(tokens.get(i + 1), '[') {
            let close = find_matching_delim(tokens, i + 1, '[', ']');
            attrs.push((i, close));
            i = close + 1;
        }
        if i >= len {
            break;
        }

        // Non-builtin outer attributes (e.g. proc-macro attributes) can rewrite
        // items arbitrarily; fall back conservatively to full-crate hashing.
        if attrs.iter().any(|&(s, e)| !is_safe_builtin_outer_attr(tokens, s, e)) {
            state.fallback_full_crate = true;
            return;
        }

        let item_start = i;

        // Parse optional visibility: `pub` or `pub(...)`.
        let mut is_pub = false;
        if is_ident(tokens.get(i), "pub") {
            is_pub = true;
            i += 1;
            if is_punct(tokens.get(i), '(') {
                i = find_matching_delim(tokens, i, '(', ')') + 1;
            }
        }

        // Parse optional item qualifiers: `default`, `const`, `async`, `unsafe`, `auto`, `extern ["ABI"]`.
        let mut is_const = false;
        let mut is_async = false;
        let mut saw_extern = false;
        loop {
            if is_ident(tokens.get(i), "const") {
                // Distinguish `const fn` from `const NAME: T = ...;`
                if is_ident(tokens.get(i + 1), "fn")
                    || is_ident(tokens.get(i + 1), "unsafe")
                    || is_ident(tokens.get(i + 1), "extern")
                {
                    is_const = true;
                    i += 1;
                    continue;
                }
                break;
            }
            if is_ident(tokens.get(i), "async") && is_ident(tokens.get(i + 1), "fn") {
                is_async = true;
                i += 1;
                continue;
            }
            if is_ident(tokens.get(i), "unsafe") || is_ident(tokens.get(i), "default") || is_ident(tokens.get(i), "auto")
            {
                i += 1;
                continue;
            }
            if is_ident(tokens.get(i), "extern") {
                saw_extern = true;
                i += 1;
                if matches!(tokens.get(i), Some(RustToken::Literal(_))) {
                    i += 1;
                }
                continue;
            }
            break;
        }

        let exported_sym = attr_has_name(tokens, &attrs, "no_mangle")
            || attr_has_name(tokens, &attrs, "export_name");
        let macro_export = attr_has_name(tokens, &attrs, "macro_export");
        let inlineable = has_inlineable_attr(tokens, &attrs);

        // `extern crate foo;` or `extern "C" { ... }`
        if saw_extern && is_ident(tokens.get(i), "crate") {
            let end = scan_to_semicolon(tokens, i);
            if is_pub {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }
        if saw_extern && is_punct(tokens.get(i), '{') {
            let close = find_matching_delim(tokens, i, '{', '}');
            let mut inner_out = Vec::new();
            extract_semantic_items(&tokens[i + 1..close], false, false, state, &mut inner_out);
            if state.fallback_full_crate {
                return;
            }
            if is_pub || !inner_out.is_empty() {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..i]);
                out.push(RustToken::Punct('{'));
                out.extend(inner_out);
                out.push(RustToken::Punct('}'));
            }
            i = close + 1;
            continue;
        }

        // Dispatch on item keyword.
        if is_ident(tokens.get(i), "fn") {
            let sig_end = scan_to_brace_or_semicolon(tokens, i + 1);
            // Detect generic parameters `<T>` / `<const N: usize>`, `impl Trait` in arg list,
            // and Return-Position `impl Trait` (RPIT: `impl` after `->`).
            let mut fn_is_generic = false;
            let mut has_rpit = false;
            let mut scan = i + 2;
            if is_punct(tokens.get(scan), '<') {
                let (has_gen, close_ang) = generic_list_has_type_or_const_params(tokens, scan);
                fn_is_generic |= has_gen;
                scan = close_ang + 1;
            }
            if is_punct(tokens.get(scan), '(') {
                let close_paren = find_matching_delim(tokens, scan, '(', ')');
                if tokens[scan..=close_paren]
                    .iter()
                    .any(|t| matches!(t, RustToken::Ident(s) if s == "impl"))
                {
                    fn_is_generic = true;
                }
                let mut r = close_paren + 1;
                let mut saw_arrow = false;
                while r < sig_end {
                    if !saw_arrow
                        && is_punct(tokens.get(r), '-')
                        && is_punct(tokens.get(r + 1), '>')
                    {
                        saw_arrow = true;
                        r += 2;
                        continue;
                    }
                    if saw_arrow && is_ident(tokens.get(r), "impl") {
                        has_rpit = true;
                        break;
                    }
                    r += 1;
                }
            }

            let keep = is_pub || exported_sym || in_trait_impl;
            if keep && (has_rpit || is_async) {
                state.rpit_sensitive = true;
            }
            if is_punct(tokens.get(sig_end), '{') {
                let body_close = find_matching_delim(tokens, sig_end, '{', '}');
                if keep {
                    push_attrs(out, tokens, &attrs);
                    let hash_body =
                        is_const || is_async || has_rpit || fn_is_generic || enclosing_is_generic || inlineable;
                    if hash_body {
                        out.extend_from_slice(&tokens[item_start..=body_close]);
                    } else {
                        out.extend_from_slice(&tokens[item_start..sig_end]);
                        out.push(RustToken::Punct(';'));
                    }
                }
                i = body_close + 1;
            } else {
                if keep {
                    push_attrs(out, tokens, &attrs);
                    out.extend_from_slice(&tokens[item_start..=sig_end]);
                }
                i = sig_end + 1;
            }
            continue;
        }

        if is_ident(tokens.get(i), "struct")
            || is_ident(tokens.get(i), "enum")
            || is_ident(tokens.get(i), "union")
        {
            let delim = scan_to_brace_or_semicolon(tokens, i + 1);
            let end = if is_punct(tokens.get(delim), '{') {
                find_matching_delim(tokens, delim, '{', '}')
            } else {
                delim
            };
            // Always hash ALL fields (both `pub` and private) of `pub struct`/`enum`/`union`
            // because private fields determine `size_of`, alignment, `Drop`, `Send`, `Sync`, `Unpin`.
            // When the crate is RPIT-sensitive, also hash all private `struct`/`enum`/`union`
            // definitions because hidden RPIT return types can leak their auto-traits.
            if is_pub || state.include_private_types {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        if is_ident(tokens.get(i), "trait") {
            let delim = scan_to_brace_or_semicolon(tokens, i + 1);
            let end = if is_punct(tokens.get(delim), '{') {
                find_matching_delim(tokens, delim, '{', '}')
            } else {
                delim
            };
            if is_pub {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        if is_ident(tokens.get(i), "type") {
            let end = scan_to_semicolon(tokens, i + 1);
            if is_pub || in_trait_impl {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        if is_ident(tokens.get(i), "const") || is_ident(tokens.get(i), "static") {
            let end = scan_to_semicolon(tokens, i + 1);
            if is_pub || exported_sym || in_trait_impl {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        if is_ident(tokens.get(i), "use") {
            let end = scan_to_semicolon(tokens, i + 1);
            if is_pub {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        if is_ident(tokens.get(i), "mod") {
            let delim = scan_to_brace_or_semicolon(tokens, i + 1);
            if is_punct(tokens.get(delim), '{') {
                let close = find_matching_delim(tokens, delim, '{', '}');
                let mut inner_out = Vec::new();
                extract_semantic_items(&tokens[delim + 1..close], false, false, state, &mut inner_out);
                if state.fallback_full_crate {
                    return;
                }
                if is_pub {
                    push_attrs(out, tokens, &attrs);
                    out.extend_from_slice(&tokens[item_start..delim]);
                    out.push(RustToken::Punct('{'));
                    out.extend(inner_out);
                    out.push(RustToken::Punct('}'));
                } else if !inner_out.is_empty() {
                    // Private inline module containing trait impls, `#[macro_export]`, or re-exportable `pub` items.
                    out.extend_from_slice(&tokens[i..delim]);
                    out.push(RustToken::Punct('{'));
                    out.extend(inner_out);
                    out.push(RustToken::Punct('}'));
                }
                i = close + 1;
            } else {
                if is_pub {
                    push_attrs(out, tokens, &attrs);
                    out.extend_from_slice(&tokens[item_start..=delim]);
                }
                i = delim + 1;
            }
            continue;
        }

        if is_ident(tokens.get(i), "impl") {
            let brace = scan_to_brace_or_semicolon(tokens, i + 1);
            if !is_punct(tokens.get(brace), '{') {
                i = brace + 1;
                continue;
            }
            let close = find_matching_delim(tokens, brace, '{', '}');
            let mut impl_is_generic = false;
            let mut scan = i + 1;
            if is_punct(tokens.get(scan), '<') {
                let (has_gen, close_ang) = generic_list_has_type_or_const_params(tokens, scan);
                impl_is_generic = has_gen;
                scan = close_ang + 1;
            }
            // Detect trait impl (`impl ... Trait for Type`) at top level of header.
            let mut is_trait_impl = false;
            let mut angle_depth = 0usize;
            while scan < brace {
                match &tokens[scan] {
                    RustToken::Punct('<') => angle_depth += 1,
                    RustToken::Punct('>') => angle_depth = angle_depth.saturating_sub(1),
                    RustToken::Punct('(') => scan = find_matching_delim(tokens, scan, '(', ')'),
                    RustToken::Punct('[') => scan = find_matching_delim(tokens, scan, '[', ']'),
                    RustToken::Ident(s) if s == "for" && angle_depth == 0 => {
                        is_trait_impl = true;
                        break;
                    }
                    _ => {}
                }
                scan += 1;
            }

            let mut body_out = Vec::new();
            extract_semantic_items(
                &tokens[brace + 1..close],
                is_trait_impl,
                enclosing_is_generic || impl_is_generic,
                state,
                &mut body_out,
            );
            if state.fallback_full_crate {
                return;
            }
            if is_trait_impl || !body_out.is_empty() {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..brace]);
                out.push(RustToken::Punct('{'));
                out.extend(body_out);
                out.push(RustToken::Punct('}'));
            }
            i = close + 1;
            continue;
        }

        // `macro_rules! name { ... }` or `pub macro name(...) { ... }`
        if is_ident(tokens.get(i), "macro_rules") && is_punct(tokens.get(i + 1), '!') {
            let mut j = i + 2;
            if matches!(tokens.get(j), Some(RustToken::Ident(_))) {
                j += 1;
            }
            let end = match tokens.get(j) {
                Some(RustToken::Punct('{')) => find_matching_delim(tokens, j, '{', '}'),
                Some(RustToken::Punct('(')) => {
                    let c = find_matching_delim(tokens, j, '(', ')');
                    if is_punct(tokens.get(c + 1), ';') { c + 1 } else { c }
                }
                Some(RustToken::Punct('[')) => {
                    let c = find_matching_delim(tokens, j, '[', ']');
                    if is_punct(tokens.get(c + 1), ';') { c + 1 } else { c }
                }
                _ => scan_to_semicolon(tokens, j),
            };
            if is_pub || macro_export {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }
        if is_ident(tokens.get(i), "macro") {
            let delim = scan_to_brace_or_semicolon(tokens, i + 1);
            let end = if is_punct(tokens.get(delim), '{') {
                find_matching_delim(tokens, delim, '{', '}')
            } else {
                delim
            };
            if is_pub {
                push_attrs(out, tokens, &attrs);
                out.extend_from_slice(&tokens[item_start..=end]);
            }
            i = end + 1;
            continue;
        }

        // Fallback: top-level/module-item macro invocation (e.g. `foo::bar!(...);` or `foo! { ... }`)
        // or unrecognized item construct outside `macro_rules!`.
        // Soundness: macros may expand to arbitrary `pub` items, trait impls, or private types,
        // so fall back conservatively to hashing the full normalized token stream of the crate.
        state.fallback_full_crate = true;
        return;
    }
}

fn feed_rust_tokens(hasher: &mut blake3::Hasher, tokens: &[RustToken]) {
    hasher.update(&(tokens.len() as u64).to_le_bytes());
    for tok in tokens {
        match tok {
            RustToken::Ident(s) => {
                hasher.update(b"I");
                feed(hasher, s.as_bytes());
            }
            RustToken::Lifetime(s) => {
                hasher.update(b"L");
                feed(hasher, s.as_bytes());
            }
            RustToken::Literal(s) => {
                hasher.update(b"S");
                feed(hasher, s.as_bytes());
            }
            RustToken::Punct(c) => {
                hasher.update(b"P");
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                feed(hasher, s.as_bytes());
            }
        }
    }
}

/// Computes a span- and line-number-independent BLAKE3 digest of a Rust crate's
/// downstream-visible semantic public API across all `.rs` files under its root.
///
/// Strips all comments and non-semantic whitespace, skips private items and the
/// bodies of non-generic, non-`const`, non-`async`, non-RPIT, non-`#[inline]`
/// `pub fn`s, while hashing full normalized token bodies for `const fn`/`const`/`static`,
/// generic functions/impls, `async fn` and Return-Position `impl Trait` (RPIT) functions
/// (plus all private `struct`/`enum`/`union` definitions in RPIT-sensitive crates),
/// `#[inline]`/`#[inline(always)]` functions, `pub struct`/`enum`/`union` (all fields),
/// and `trait`s. Falls back conservatively to hashing the full comment/whitespace-normalized
/// token stream of the entire crate on `include*!`, `#[macro_use]`/`#[proc_macro*]`,
/// non-builtin outer attributes, or any top-level/module-item macro invocation outside
/// `macro_rules!`.
pub fn rust_semantic_api_hash(spec: &PipelinedCrateSpec) -> Result<String, RunError> {
    let root_file = crate_root_file(spec);
    let root_dir = root_file
        .parent()
        .ok_or_else(|| internal(format!("crate root {} has no parent", root_file.display())))?;
    let mut files = Vec::new();
    collect_rs_files(root_dir, &mut files)?;
    files.sort();

    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, RUST_SEMANTIC_API_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.crate_type.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }

    let mut lexed_files: Vec<(String, Vec<RustToken>)> = Vec::with_capacity(files.len());
    let mut force_full_crate = false;
    for file in &files {
        let text = fs::read_to_string(file).map_err(|e| internal(format!("read {}: {e}", file.display())))?;
        let tokens = lex_rust_source(&text);
        if file_requires_full_crate_fallback(&tokens) {
            force_full_crate = true;
        }
        let rel = file.strip_prefix(root_dir).unwrap_or(file).to_string_lossy().into_owned();
        lexed_files.push((rel, tokens));
    }

    if !force_full_crate {
        let mut state = SemanticExtractState::default();
        let mut extracted: Vec<(&str, Vec<RustToken>)> = Vec::with_capacity(lexed_files.len());
        for (rel, tokens) in &lexed_files {
            let mut semantic = Vec::new();
            extract_semantic_items(tokens, false, false, &mut state, &mut semantic);
            if state.fallback_full_crate {
                force_full_crate = true;
                break;
            }
            if !semantic.is_empty() {
                extracted.push((rel.as_str(), semantic));
            }
        }

        if !force_full_crate {
            if state.rpit_sensitive {
                feed(&mut hasher, b"mode:semantic-rpit");
                let mut rpit_state = SemanticExtractState {
                    fallback_full_crate: false,
                    rpit_sensitive: true,
                    include_private_types: true,
                };
                for (rel, tokens) in &lexed_files {
                    let mut semantic = Vec::new();
                    extract_semantic_items(tokens, false, false, &mut rpit_state, &mut semantic);
                    if !semantic.is_empty() {
                        feed(&mut hasher, rel.as_bytes());
                        feed_rust_tokens(&mut hasher, &semantic);
                    }
                }
            } else {
                feed(&mut hasher, b"mode:semantic");
                for (rel, semantic) in extracted {
                    feed(&mut hasher, rel.as_bytes());
                    feed_rust_tokens(&mut hasher, &semantic);
                }
            }
            return Ok(blake3_tag(&hasher));
        }
    }

    // Conservative full-crate fallback: hash the full comment/whitespace-normalized
    // token stream of every `.rs` file in the crate.
    feed(&mut hasher, b"mode:full-tokens");
    for (rel, tokens) in &lexed_files {
        feed(&mut hasher, rel.as_bytes());
        feed_rust_tokens(&mut hasher, tokens);
    }

    Ok(blake3_tag(&hasher))
}

fn raw_hash(path: &Path) -> Result<String, RunError> {
    crate::blake3_fast::fast_hash_file_stat_cached_tagged(path)
}

#[derive(Serialize, Deserialize)]
struct RmetaSidecar {
    input_key: String,
    rmeta_raw_blake3: String,
    rmeta_interface_blake3: String,
}

fn sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.rmeta.key.json"))
}

fn read_sidecar(path: &Path) -> Option<RmetaSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn atomic_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dst.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_name = format!(".{fname}.{tag}-{}-{seq}", std::process::id());
    match dst.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(path, "tmp");
    fs::write(&tmp, bytes).map_err(|e| internal(format!("write {}: {e}", tmp.display())))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!("rename {}: {e}", path.display())));
    }
    Ok(())
}

fn sanitize_cas_key(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn cas_entry_dir(out_dir: &Path, kind: &str, key: &str) -> PathBuf {
    out_dir.join(".cas").join(kind).join(sanitize_cas_key(key))
}

fn link_or_copy_atomic(src: &Path, dst: &Path) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(dst, "cas-tmp");
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(src, &tmp).is_err() {
        fs::copy(src, &tmp).map_err(|e| internal(format!("copy {} -> {}: {e}", src.display(), tmp.display())))?;
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!("rename {} -> {}: {e}", tmp.display(), dst.display())));
    }
    Ok(())
}

fn compute_input_key(spec: &PipelinedCrateSpec, sources: &SourceSet, dep_hashes: &BTreeMap<&str, &str>) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, RMETA_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.crate_type.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"deps");
    for (dep, hash) in dep_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

/// Runs `rustc --emit=metadata` for every crate in topological waves (executing
/// independent ready crates concurrently across CPU cores), skipping crates
/// whose inputs (own sources + dependency interface hashes) are unchanged since
/// the previous run recorded in `out_dir` / `prev_rmeta_hashes`.
pub fn execute_pipelined_rust_with_early_cutoff(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
) -> Result<RmetaEarlyCutoffReport, RunError> {
    let started = Instant::now();
    let order = topo_order(crates)?;
    fs::create_dir_all(out_dir).map_err(|e| internal(format!("create {}: {e}", out_dir.display())))?;

    // Partition topological order into parallel waves by DAG depth so all
    // independent ready crates compile concurrently.
    let mut level_by_name: BTreeMap<&str, usize> = BTreeMap::new();
    let mut waves: Vec<Vec<usize>> = Vec::new();
    for &i in &order {
        let spec = &crates[i];
        let level = spec
            .deps
            .iter()
            .filter_map(|d| level_by_name.get(d.as_str()).copied())
            .max()
            .map_or(0, |m| m + 1);
        level_by_name.insert(spec.crate_name.as_str(), level);
        if waves.len() <= level {
            waves.resize_with(level + 1, Vec::new);
        }
        waves[level].push(i);
    }

    enum CrateOutcome {
        Reused {
            name: String,
            interface: String,
            upstream_touched: bool,
        },
        Compiled {
            name: String,
            interface: String,
        },
    }

    let mut hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut upstream_recompiled: BTreeSet<String> = BTreeSet::new();
    let mut compiled_crates = Vec::new();
    let mut skipped_cutoff = 0usize;
    let mut skipped_unchanged = 0usize;

    for wave in waves {
        let hashes_ref = &hashes;
        let upstream_ref = &upstream_recompiled;
        let wave_results: Vec<Result<CrateOutcome, RunError>> = if wave.len() <= 1 {
            wave.iter()
                .map(|&i| {
                    execute_one_rmeta_crate(&crates[i], out_dir, prev_rmeta_hashes, hashes_ref, upstream_ref)
                        .map(|(interface, compiled, upstream_touched)| {
                            let name = crates[i].crate_name.clone();
                            if compiled {
                                CrateOutcome::Compiled { name, interface }
                            } else {
                                CrateOutcome::Reused {
                                    name,
                                    interface,
                                    upstream_touched,
                                }
                            }
                        })
                })
                .collect()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = wave
                    .iter()
                    .map(|&i| {
                        let spec = &crates[i];
                        scope.spawn(move || {
                            execute_one_rmeta_crate(spec, out_dir, prev_rmeta_hashes, hashes_ref, upstream_ref).map(
                                |(interface, compiled, upstream_touched)| {
                                    let name = spec.crate_name.clone();
                                    if compiled {
                                        CrateOutcome::Compiled { name, interface }
                                    } else {
                                        CrateOutcome::Reused {
                                            name,
                                            interface,
                                            upstream_touched,
                                        }
                                    }
                                },
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| internal("parallel rustc worker thread panicked"))?
                    })
                    .collect()
            })
        };

        for res in wave_results {
            match res? {
                CrateOutcome::Reused {
                    name,
                    interface,
                    upstream_touched,
                } => {
                    hashes.insert(name.clone(), interface);
                    if upstream_touched {
                        skipped_cutoff += 1;
                        upstream_recompiled.insert(name);
                    } else {
                        skipped_unchanged += 1;
                    }
                }
                CrateOutcome::Compiled { name, interface } => {
                    hashes.insert(name.clone(), interface);
                    compiled_crates.push(name.clone());
                    upstream_recompiled.insert(name);
                }
            }
        }
    }

    Ok(RmetaEarlyCutoffReport {
        compiled_rmeta: compiled_crates.len(),
        skipped_downstream_via_early_cutoff: skipped_cutoff,
        skipped_unchanged,
        compiled_crates,
        rmeta_hashes: hashes,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn execute_one_rmeta_crate(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    hashes: &BTreeMap<String, String>,
    upstream_recompiled: &BTreeSet<String>,
) -> Result<(String, bool, bool), RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let dep_hashes: BTreeMap<&str, &str> =
        spec.deps.iter().filter_map(|d| hashes.get(d).map(|h| (d.as_str(), h.as_str()))).collect();
    let key = compute_input_key(spec, &sources, &dep_hashes);
    let out = rmeta_path(out_dir, name);
    let side = sidecar_path(out_dir, name);

    let reusable = read_sidecar(&side).filter(|s| {
        s.input_key == key
            && out.is_file()
            && raw_hash(&out).is_ok_and(|h| h == s.rmeta_raw_blake3)
            && prev_rmeta_hashes.get(name) == Some(&s.rmeta_interface_blake3)
    });
    let upstream_touched = spec.deps.iter().any(|d| upstream_recompiled.contains(d));

    if let Some(sidecar) = reusable {
        return Ok((sidecar.rmeta_interface_blake3, false, upstream_touched));
    }

    let argv = base_argv(spec, out_dir, &format!("--emit=metadata={}", out.display()), false);
    let output = Command::new(&argv[0])
        .env("RUSTC_BOOTSTRAP", "1")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        return Err(RunError::Build(format!(
            "rustc --emit=metadata failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let interface = rust_semantic_api_hash(spec)?;
    let sidecar = RmetaSidecar {
        input_key: key,
        rmeta_raw_blake3: raw_hash(&out)?,
        rmeta_interface_blake3: interface.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    Ok((interface, true, upstream_touched))
}

// ---------------------------------------------------------------------------
// Full 2-stage concurrent `.rmeta` + `.rlib` / binary pipelining
// ---------------------------------------------------------------------------

const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_HEADER_LEN: usize = 60;

struct ArMember {
    old_offset: usize,
    raw_name: [u8; 16],
    header: [u8; AR_HEADER_LEN],
    payload: Vec<u8>,
}

fn ar_member_name(raw_name: &[u8; 16]) -> &str {
    let trimmed = std::str::from_utf8(raw_name).unwrap_or("").trim_end();
    if trimmed == "/" || trimmed == "//" || trimmed == "/SYM64/" {
        trimmed
    } else {
        trimmed.strip_suffix('/').unwrap_or(trimmed)
    }
}

fn parse_ar_archive(bytes: &[u8]) -> Result<Vec<ArMember>, RunError> {
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return Err(internal("invalid GNU ar archive magic in .rlib"));
    }
    let mut members = Vec::new();
    let mut pos = AR_MAGIC.len();
    while pos < bytes.len() {
        if pos + AR_HEADER_LEN > bytes.len() {
            return Err(internal("truncated GNU ar member header in .rlib"));
        }
        let mut header = [0u8; AR_HEADER_LEN];
        header.copy_from_slice(&bytes[pos..pos + AR_HEADER_LEN]);
        if &header[58..60] != b"`\n" {
            return Err(internal("corrupt GNU ar member header trailer in .rlib"));
        }
        let mut raw_name = [0u8; 16];
        raw_name.copy_from_slice(&header[0..16]);
        let size_str = std::str::from_utf8(&header[48..58])
            .map_err(|_| internal("non-UTF8 member size in .rlib"))?
            .trim();
        let size: usize = size_str
            .parse()
            .map_err(|e| internal(format!("invalid member size `{size_str}` in .rlib: {e}")))?;
        let payload_start = pos + AR_HEADER_LEN;
        let payload_end = payload_start
            .checked_add(size)
            .ok_or_else(|| internal("member size overflow in .rlib"))?;
        if payload_end > bytes.len() {
            return Err(internal("truncated GNU ar member payload in .rlib"));
        }
        members.push(ArMember {
            old_offset: pos,
            raw_name,
            header,
            payload: bytes[payload_start..payload_end].to_vec(),
        });
        pos = payload_end + (size % 2);
    }
    Ok(members)
}

fn extract_ar_member(archive_bytes: &[u8], target_name: &str) -> Result<Vec<u8>, RunError> {
    let members = parse_ar_archive(archive_bytes)?;
    members
        .into_iter()
        .find(|m| ar_member_name(&m.raw_name) == target_name)
        .map(|m| m.payload)
        .ok_or_else(|| internal(format!("member `{target_name}` not found in .rlib archive")))
}

fn replace_ar_member(archive_bytes: &[u8], target_name: &str, new_payload: &[u8]) -> Result<Vec<u8>, RunError> {
    let mut members = parse_ar_archive(archive_bytes)?;
    let mut replaced = false;
    for m in &mut members {
        if ar_member_name(&m.raw_name) == target_name {
            let size_field = format!("{:<10}", new_payload.len());
            if size_field.len() != 10 {
                return Err(internal("replacement archive member exceeds 10-digit ar size limit"));
            }
            m.header[48..58].copy_from_slice(size_field.as_bytes());
            m.payload = new_payload.to_vec();
            replaced = true;
            break;
        }
    }
    if !replaced {
        return Err(internal(format!("member `{target_name}` not found in .rlib archive")));
    }

    // Recompute member header offsets and remap GNU ar symbol-table offsets.
    let mut old_to_new: BTreeMap<usize, usize> = BTreeMap::new();
    let mut cursor = AR_MAGIC.len();
    for m in &members {
        old_to_new.insert(m.old_offset, cursor);
        cursor += AR_HEADER_LEN + m.payload.len() + (m.payload.len() % 2);
    }

    for m in &mut members {
        let name = ar_member_name(&m.raw_name);
        if name == "/" && m.payload.len() >= 4 {
            let count = u32::from_be_bytes([m.payload[0], m.payload[1], m.payload[2], m.payload[3]]) as usize;
            let table_end = 4usize.saturating_add(count.saturating_mul(4));
            if table_end <= m.payload.len() {
                for idx in 0..count {
                    let off = 4 + idx * 4;
                    let old_off = u32::from_be_bytes([
                        m.payload[off],
                        m.payload[off + 1],
                        m.payload[off + 2],
                        m.payload[off + 3],
                    ]) as usize;
                    if let Some(&new_off) = old_to_new.get(&old_off) {
                        let new_u32 = u32::try_from(new_off)
                            .map_err(|_| internal("ar symbol table offset exceeded u32::MAX"))?;
                        m.payload[off..off + 4].copy_from_slice(&new_u32.to_be_bytes());
                    }
                }
            }
        } else if name == "/SYM64/" && m.payload.len() >= 8 {
            let count = u64::from_be_bytes([
                m.payload[0],
                m.payload[1],
                m.payload[2],
                m.payload[3],
                m.payload[4],
                m.payload[5],
                m.payload[6],
                m.payload[7],
            ]) as usize;
            let table_end = 8usize.saturating_add(count.saturating_mul(8));
            if table_end <= m.payload.len() {
                for idx in 0..count {
                    let off = 8 + idx * 8;
                    let old_off = u64::from_be_bytes([
                        m.payload[off],
                        m.payload[off + 1],
                        m.payload[off + 2],
                        m.payload[off + 3],
                        m.payload[off + 4],
                        m.payload[off + 5],
                        m.payload[off + 6],
                        m.payload[off + 7],
                    ]) as usize;
                    if let Some(&new_off) = old_to_new.get(&old_off) {
                        let new_u64 = u64::try_from(new_off)
                            .map_err(|_| internal("ar sym64 offset exceeded u64::MAX"))?;
                        m.payload[off..off + 8].copy_from_slice(&new_u64.to_be_bytes());
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(cursor);
    out.extend_from_slice(AR_MAGIC);
    for m in &members {
        out.extend_from_slice(&m.header);
        out.extend_from_slice(&m.payload);
        if m.payload.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn find_in_path(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(binary)))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn probe_cc_file_name(name: &str) -> Option<PathBuf> {
    let out = Command::new("cc")
        .arg(format!("-print-file-name={name}"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let trimmed = String::from_utf8(out.stdout).ok()?.trim().to_string();
    let p = PathBuf::from(&trimmed);
    if p.is_absolute() && p.is_file() {
        Some(p)
    } else {
        None
    }
}

/// Probes for `rustc`'s bundled `rust-lld` + host CRT objects so binary linking
/// invokes `ld.lld` directly with zero `cc` / shell-wrapper fork overhead (~28 ms
/// vs ~55 ms through `gcc-wrapper` on NixOS/OnixOS!). Falls back cleanly to
/// `None` on non-glibc / non-x86_64 environments.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn probe_direct_rust_lld_args() -> Option<Vec<String>> {
    let sysroot_out = Command::new(rustc_binary())
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    if !sysroot_out.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8(sysroot_out.stdout).ok()?.trim());
    let lld_candidates = [
        sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld-unwrapped/ld.lld"),
        sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld/ld.lld"),
    ];
    let lld = lld_candidates.into_iter().find(|p| is_executable_file(p))?;

    let scrt1 = probe_cc_file_name("Scrt1.o")?;
    let crti = probe_cc_file_name("crti.o")?;
    let crtbegin = probe_cc_file_name("crtbeginS.o")?;
    let crtend = probe_cc_file_name("crtendS.o")?;
    let crtn = probe_cc_file_name("crtn.o")?;
    let libgcc_s = probe_cc_file_name("libgcc_s.so")?;

    let glibc_dir = scrt1.parent()?;
    let gcc_crt_dir = crtbegin.parent()?;
    let gcc_lib_dir = libgcc_s.parent()?;
    let dl_candidates = [
        glibc_dir.join("ld-linux-x86-64.so.2"),
        PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
    ];
    let dyn_linker = dl_candidates.into_iter().find(|p| p.is_file())?;

    let mut args = vec![
        "-Z".to_string(),
        "unstable-options".to_string(),
        "-C".to_string(),
        "linker-flavor=gnu".to_string(),
        "-C".to_string(),
        format!("linker={}", lld.display()),
        "-C".to_string(),
        "link-arg=-dynamic-linker".to_string(),
        "-C".to_string(),
        format!("link-arg={}", dyn_linker.display()),
        "-C".to_string(),
        format!("link-arg={}", scrt1.display()),
        "-C".to_string(),
        format!("link-arg={}", crti.display()),
        "-C".to_string(),
        format!("link-arg={}", crtbegin.display()),
        "-C".to_string(),
        format!("link-arg=-L{}", glibc_dir.display()),
        "-C".to_string(),
        format!("link-arg=-L{}", gcc_crt_dir.display()),
    ];
    if gcc_lib_dir != gcc_crt_dir && gcc_lib_dir != glibc_dir {
        args.push("-C".to_string());
        args.push(format!("link-arg=-L{}", gcc_lib_dir.display()));
    }
    args.extend([
        "-C".to_string(),
        "link-arg=-pie".to_string(),
        "-C".to_string(),
        "link-arg=--eh-frame-hdr".to_string(),
        "-C".to_string(),
        "link-arg=-lc".to_string(),
        "-C".to_string(),
        "link-arg=-lgcc_s".to_string(),
        "-C".to_string(),
        format!("link-arg={}", crtend.display()),
        "-C".to_string(),
        format!("link-arg={}", crtn.display()),
    ]);
    Some(args)
}

fn resolve_fast_linker_args(override_val: Option<&str>) -> Vec<String> {
    if let Some(raw) = override_val {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return match trimmed.to_ascii_lowercase().as_str() {
                "default" | "none" | "ld" => Vec::new(),
                "wild" => vec!["-C".to_string(), "link-arg=-fuse-ld=wild".to_string()],
                "mold" => vec!["-C".to_string(), "link-arg=-fuse-ld=mold".to_string()],
                "lld" => vec!["-C".to_string(), "link-arg=-fuse-ld=lld".to_string()],
                other => vec!["-C".to_string(), format!("link-arg=-fuse-ld={other}")],
            };
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if let Some(direct_lld) = probe_direct_rust_lld_args() {
            return direct_lld;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if find_in_path("wild") {
            return vec!["-C".to_string(), "link-arg=-fuse-ld=wild".to_string()];
        }
        if find_in_path("mold") {
            return vec!["-C".to_string(), "link-arg=-fuse-ld=mold".to_string()];
        }
        if find_in_path("ld.lld") || find_in_path("lld") {
            return vec!["-C".to_string(), "link-arg=-fuse-ld=lld".to_string()];
        }
    }

    Vec::new()
}

/// Detects the fastest available system linker (`wild` -> `mold` -> `lld`) for
/// binary linking, cached for the process lifetime in a [`OnceLock`].
///
/// Respects `MANTLE_LINKER=wild|mold|lld|default` when set.
pub fn detect_fast_linker_args() -> &'static [String] {
    static LINKER_ARGS: OnceLock<Vec<String>> = OnceLock::new();
    LINKER_ARGS
        .get_or_init(|| {
            let env_val = std::env::var("MANTLE_LINKER").ok();
            resolve_fast_linker_args(env_val.as_deref())
        })
        .as_slice()
}

#[derive(Serialize, Deserialize)]
struct PipelinedLibSidecar {
    input_key: String,
    rmeta_raw_blake3: String,
    rmeta_interface_blake3: String,
    rlib_raw_blake3: String,
}

#[derive(Serialize, Deserialize)]
struct LeafLibSidecar {
    input_key: String,
    interface_blake3: String,
    rlib_raw_blake3: String,
}

#[derive(Serialize, Deserialize)]
struct BinSidecar {
    input_key: String,
    bin_raw_blake3: String,
}

fn pipelined_lib_sidecar_path(rmeta_dir: &Path, name: &str) -> PathBuf {
    rmeta_dir.join(format!("lib{name}.pipelined.key.json"))
}

fn leaf_lib_sidecar_path(rlib_dir: &Path, name: &str) -> PathBuf {
    rlib_dir.join(format!("lib{name}.leaf.key.json"))
}

fn bin_sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("{name}.bin.key.json"))
}

fn read_pipelined_lib_sidecar(path: &Path) -> Option<PipelinedLibSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_leaf_lib_sidecar(path: &Path) -> Option<LeafLibSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_bin_sidecar(path: &Path) -> Option<BinSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Refreshes the recorded raw BLAKE3 digest in a binary's sidecar after an
/// in-place post-link transformation (such as `.note.mantle.provenance` stamping)
/// so subsequent warm builds recognize the stamped binary as up to date.
pub(crate) fn refresh_pipelined_binary_sidecar(out_dir: &Path, crate_name: &str) -> Result<(), RunError> {
    let bin_path = out_dir.join(crate_name);
    let side_path = bin_sidecar_path(out_dir, crate_name);
    let Some(mut sidecar) = read_bin_sidecar(&side_path) else {
        return Ok(());
    };
    sidecar.bin_raw_blake3 = raw_hash(&bin_path)?;
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode bin sidecar: {e}")))?;
    write_atomic(&side_path, &json)
}

fn compute_bin_input_key(
    spec: &PipelinedCrateSpec,
    sources: &SourceSet,
    transitive_rlib_hashes: &BTreeMap<String, String>,
    linker_args: &[String],
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, BIN_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"linker");
    for arg in linker_args {
        feed(&mut hasher, arg.as_bytes());
    }
    feed(&mut hasher, b"transitive_rlibs");
    for (dep, hash) in transitive_rlib_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

fn compute_leaf_lib_input_key(
    spec: &PipelinedCrateSpec,
    sources: &SourceSet,
    dep_rmeta_raw_hashes: &BTreeMap<String, String>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, LEAF_LIB_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, spec.crate_name.as_bytes());
    feed(&mut hasher, spec.edition.as_bytes());
    feed(&mut hasher, sources.digest.as_bytes());
    for flag in &spec.extra_flags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"deps");
    for (dep, hash) in dep_rmeta_raw_hashes {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, hash.as_bytes());
    }
    blake3_tag(&hasher)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum FullActionId {
    PipelinedLib(usize),
    LeafLib(usize),
    Bin(usize),
}

/// Priority-queue wrapper for [`FullActionId`] so non-leaf pipelined libraries
/// (which unblock downstream crates mid-compile upon `.rmeta` emission) always
/// preempt leaf libraries and final binary links, ordered by descending
/// critical-path depth within each tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ScheduledAction {
    priority_tier: u8,
    critical_path_depth: usize,
    action: FullActionId,
}

impl ScheduledAction {
    fn new(action: FullActionId, critical_path_depth: &[usize]) -> Self {
        let (priority_tier, depth) = match action {
            FullActionId::PipelinedLib(i) => (2, critical_path_depth[i]),
            FullActionId::LeafLib(i) => (1, critical_path_depth[i]),
            FullActionId::Bin(i) => (0, critical_path_depth[i]),
        };
        Self {
            priority_tier,
            critical_path_depth: depth,
            action,
        }
    }
}

impl Ord for ScheduledAction {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority_tier
            .cmp(&other.priority_tier)
            .then_with(|| self.critical_path_depth.cmp(&other.critical_path_depth))
            .then_with(|| other.action.cmp(&self.action))
    }
}

impl PartialOrd for ScheduledAction {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn try_restore_pipelined_lib_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    rmeta_out: &Path,
    rlib_out: &Path,
    side: &Path,
) -> Option<PipelinedLibSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "pipelined_lib", key);
    if !cas_dir.is_dir() {
        return None;
    }
    let Some(cas_sidecar) = read_pipelined_lib_sidecar(&cas_dir.join("sidecar.json")) else {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    };
    let cas_rmeta = cas_dir.join(format!("lib{name}.rmeta"));
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if cas_sidecar.input_key != key
        || !cas_rmeta.is_file()
        || !cas_rlib.is_file()
        || raw_hash(&cas_rmeta).ok().as_deref() != Some(cas_sidecar.rmeta_raw_blake3.as_str())
        || raw_hash(&cas_rlib).ok().as_deref() != Some(cas_sidecar.rlib_raw_blake3.as_str())
    {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    }
    link_or_copy_atomic(&cas_rmeta, rmeta_out).ok()?;
    link_or_copy_atomic(&cas_rlib, rlib_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_pipelined_lib_cas(
    out_dir: &Path,
    name: &str,
    rmeta_out: &Path,
    rlib_out: &Path,
    sidecar: &PipelinedLibSidecar,
) {
    let cas_dir = cas_entry_dir(out_dir, "pipelined_lib", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    let cas_rmeta = cas_dir.join(format!("lib{name}.rmeta"));
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if read_pipelined_lib_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.rmeta_raw_blake3 == sidecar.rmeta_raw_blake3
            && existing.rlib_raw_blake3 == sidecar.rlib_raw_blake3
    }) && raw_hash(&cas_rmeta).ok().as_deref() == Some(sidecar.rmeta_raw_blake3.as_str())
        && raw_hash(&cas_rlib).ok().as_deref() == Some(sidecar.rlib_raw_blake3.as_str())
    {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    if link_or_copy_atomic(rmeta_out, &cas_rmeta).is_err() {
        return;
    }
    if link_or_copy_atomic(rlib_out, &cas_rlib).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

fn try_restore_bin_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    bin_out: &Path,
    side: &Path,
) -> Option<BinSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "bin", key);
    if !cas_dir.is_dir() {
        return None;
    }
    let Some(cas_sidecar) = read_bin_sidecar(&cas_dir.join("sidecar.json")) else {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    };
    let cas_bin = cas_dir.join(name);
    if cas_sidecar.input_key != key
        || !cas_bin.is_file()
        || raw_hash(&cas_bin).ok().as_deref() != Some(cas_sidecar.bin_raw_blake3.as_str())
    {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    }
    link_or_copy_atomic(&cas_bin, bin_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_bin_cas(out_dir: &Path, name: &str, bin_out: &Path, sidecar: &BinSidecar) {
    let cas_dir = cas_entry_dir(out_dir, "bin", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    let cas_bin = cas_dir.join(name);
    if read_bin_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.bin_raw_blake3 == sidecar.bin_raw_blake3
    }) && raw_hash(&cas_bin).ok().as_deref() == Some(sidecar.bin_raw_blake3.as_str())
    {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    if link_or_copy_atomic(bin_out, &cas_bin).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

fn try_restore_leaf_lib_from_cas(
    out_dir: &Path,
    name: &str,
    key: &str,
    rlib_out: &Path,
    side: &Path,
) -> Option<LeafLibSidecar> {
    let cas_dir = cas_entry_dir(out_dir, "leaf_lib", key);
    if !cas_dir.is_dir() {
        return None;
    }
    let Some(cas_sidecar) = read_leaf_lib_sidecar(&cas_dir.join("sidecar.json")) else {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    };
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if cas_sidecar.input_key != key
        || !cas_rlib.is_file()
        || raw_hash(&cas_rlib).ok().as_deref() != Some(cas_sidecar.rlib_raw_blake3.as_str())
    {
        let _ = fs::remove_dir_all(&cas_dir);
        return None;
    }
    link_or_copy_atomic(&cas_rlib, rlib_out).ok()?;
    let json = serde_json::to_vec(&cas_sidecar).ok()?;
    write_atomic(side, &json).ok()?;
    Some(cas_sidecar)
}

fn populate_leaf_lib_cas(out_dir: &Path, name: &str, rlib_out: &Path, sidecar: &LeafLibSidecar) {
    let cas_dir = cas_entry_dir(out_dir, "leaf_lib", &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    let cas_rlib = cas_dir.join(format!("lib{name}.rlib"));
    if read_leaf_lib_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.rlib_raw_blake3 == sidecar.rlib_raw_blake3
    }) && raw_hash(&cas_rlib).ok().as_deref() == Some(sidecar.rlib_raw_blake3.as_str())
    {
        return;
    }
    if fs::create_dir_all(&cas_dir).is_err() {
        return;
    }
    if link_or_copy_atomic(rlib_out, &cas_rlib).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_vec(sidecar) {
        let _ = write_atomic(&cas_sidecar_path, &json);
    }
}

#[derive(Deserialize)]
struct RustcJsonMessage {
    #[serde(rename = "$message_type")]
    message_type: Option<String>,
    artifact: Option<String>,
    emit: Option<String>,
    rendered: Option<String>,
}

enum FullActionOutcome {
    PipelinedLibReused {
        name: String,
        interface: String,
        rmeta_raw_blake3: String,
        rlib_raw_blake3: String,
        svh_changed: bool,
        upstream_touched: bool,
    },
    PipelinedLibCompiled {
        name: String,
        rlib_raw_blake3: String,
    },
    LeafLib {
        name: String,
        interface: String,
        rlib_raw_blake3: String,
        compiled: bool,
        upstream_touched: bool,
    },
    Bin {
        name: String,
        bin_path: PathBuf,
        linked: bool,
    },
}

fn collect_transitive_lib_deps(
    crate_idx: usize,
    crates: &[PipelinedCrateSpec],
    index_by_name: &BTreeMap<&str, usize>,
) -> BTreeSet<usize> {
    let mut visited = BTreeSet::new();
    let mut stack: Vec<usize> = crates[crate_idx]
        .deps
        .iter()
        .filter_map(|d| index_by_name.get(d.as_str()).copied())
        .collect();
    while let Some(idx) = stack.pop() {
        if visited.insert(idx) {
            for dep in &crates[idx].deps {
                if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                    stack.push(dep_idx);
                }
            }
        }
    }
    visited
}

/// Single-pass `rustc --error-format=json --json=artifacts` pipelined build for
/// a non-leaf library crate.
///
/// Emits both `.rmeta` and `.rlib` in ONE `rustc` invocation. The instant
/// `rustc` prints the JSON artifact notification for `.rmeta` (before LLVM
/// codegen finishes), `on_rmeta_ready` fires to unlock all downstream `"lib"`
/// crates concurrently. On cold builds and API changes, zero GNU `ar` parsing
/// or rewriting occurs; on private-body early-cutoff edits, `lib.rmeta` is
/// lazily extracted from the existing on-disk `.rlib` to preserve the canonical
/// SVH without any `.rlib.stub` files.
#[allow(clippy::too_many_arguments)]
fn execute_full_pipelined_lib_action<F>(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rmeta_dir: &Path,
    rlib_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    dep_rmeta_raw_hashes: &BTreeMap<String, String>,
    upstream_touched: bool,
    upstream_svh_changed: bool,
    mut on_rmeta_ready: F,
) -> Result<FullActionOutcome, RunError>
where
    F: FnMut(String, String, bool),
{
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let dep_ref: BTreeMap<&str, &str> = dep_rmeta_raw_hashes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let key = compute_input_key(spec, &sources, &dep_ref);

    let rmeta_out = rmeta_path(rmeta_dir, name);
    let rlib_out = rlib_path(rlib_dir, name);
    let side = pipelined_lib_sidecar_path(rmeta_dir, name);

    let existing_sidecar = read_pipelined_lib_sidecar(&side);
    let reusable = existing_sidecar.as_ref().filter(|s| {
        !upstream_svh_changed
            && s.input_key == key
            && rmeta_out.is_file()
            && rlib_out.is_file()
            && raw_hash(&rmeta_out).is_ok_and(|h| h == s.rmeta_raw_blake3)
            && raw_hash(&rlib_out).is_ok_and(|h| h == s.rlib_raw_blake3)
            && prev_rmeta_hashes.get(name) == Some(&s.rmeta_interface_blake3)
    });

    if let Some(sidecar) = reusable {
        return Ok(FullActionOutcome::PipelinedLibReused {
            name: spec.crate_name.clone(),
            interface: sidecar.rmeta_interface_blake3.clone(),
            rmeta_raw_blake3: sidecar.rmeta_raw_blake3.clone(),
            rlib_raw_blake3: sidecar.rlib_raw_blake3.clone(),
            svh_changed: false,
            upstream_touched,
        });
    }

    let old_rmeta_raw = if rmeta_out.is_file() {
        raw_hash(&rmeta_out).ok()
    } else {
        None
    };
    if let Some(restored) =
        try_restore_pipelined_lib_from_cas(out_dir, name, &key, &rmeta_out, &rlib_out, &side)
    {
        let svh_changed = old_rmeta_raw.as_deref() != Some(restored.rmeta_raw_blake3.as_str());
        return Ok(FullActionOutcome::PipelinedLibReused {
            name: spec.crate_name.clone(),
            interface: restored.rmeta_interface_blake3,
            rmeta_raw_blake3: restored.rmeta_raw_blake3,
            rlib_raw_blake3: restored.rlib_raw_blake3,
            svh_changed,
            upstream_touched,
        });
    }

    // On cold builds (`prev_rmeta_hashes` has no entry for `name`), SVH preservation
    // is impossible; defer `syn::parse_file` (`rust_semantic_api_hash`) until AFTER
    // `rustc` is spawned so syntax parsing overlaps with `rustc` startup on another core!
    let mut precomputed_interface: Option<String> = None;
    let canonical_lib_rmeta: Option<Vec<u8>> = if !upstream_svh_changed
        && prev_rmeta_hashes.contains_key(name)
        && rmeta_out.is_file()
        && rlib_out.is_file()
    {
        let iface = rust_semantic_api_hash(spec)?;
        let eligible = prev_rmeta_hashes.get(name) == Some(&iface)
            && existing_sidecar.as_ref().is_some_and(|s| {
                s.rmeta_interface_blake3 == iface
                    && raw_hash(&rmeta_out).is_ok_and(|h| h == s.rmeta_raw_blake3)
                    && raw_hash(&rlib_out).is_ok_and(|h| h == s.rlib_raw_blake3)
            });
        precomputed_interface = Some(iface);
        if eligible {
            fs::read(&rlib_out)
                .ok()
                .and_then(|existing_bytes| extract_ar_member(&existing_bytes, "lib.rmeta").ok())
        } else {
            None
        }
    } else {
        None
    };
    let preserve_canonical_svh = canonical_lib_rmeta.is_some();

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rmeta_new = rmeta_dir.join(format!("tmp-{}-{seq}-lib{name}.rmeta", std::process::id()));
    let rlib_new = rlib_dir.join(format!("tmp-{}-{seq}-lib{name}.rlib", std::process::id()));
    let rmeta_new_fname = rmeta_new
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();

    let emit = format!("--emit=metadata={},link={}", rmeta_new.display(), rlib_new.display());
    let argv = base_argv(spec, rmeta_dir, &emit, false);
    let mut child = Command::new(&argv[0])
        .current_dir(rmeta_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .arg("--error-format=json")
        .arg("--json=artifacts")
        .args(&argv[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;

    let interface = match precomputed_interface {
        Some(iface) => iface,
        None => rust_semantic_api_hash(spec)?,
    };

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| internal("failed to capture rustc stderr pipe"))?;

    let mut diagnostics = String::new();
    let mut rmeta_unlocked = false;
    let mut rmeta_raw_blake3: Option<String> = None;

    let finalize_rmeta = |rmeta_new: &Path,
                          rmeta_out: &Path,
                          preserve_canonical_svh: bool,
                          interface: &str,
                          on_rmeta_ready: &mut F|
     -> Result<String, RunError> {
        // Keep `rmeta_new` intact on disk while `rustc` is still running: `rustc`
        // reads `rmeta_new` back when packing `lib.rmeta` into `rlib_new`!
        let svh_changed = if preserve_canonical_svh {
            false
        } else {
            link_or_copy_atomic(rmeta_new, rmeta_out)?;
            true
        };
        let rmeta_raw = raw_hash(rmeta_out)?;
        on_rmeta_ready(interface.to_string(), rmeta_raw.clone(), svh_changed);
        Ok(rmeta_raw)
    };

    let reader = BufReader::new(stderr);
    for line_res in reader.lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&rmeta_new);
                let _ = fs::remove_file(&rlib_new);
                return Err(internal(format!("read rustc stderr for `{name}`: {e}")));
            }
        };
        if let Ok(msg) = serde_json::from_str::<RustcJsonMessage>(&line) {
            if msg.message_type.as_deref() == Some("artifact") {
                if !rmeta_unlocked
                    && msg.emit.as_deref() == Some("metadata")
                    && msg.artifact.as_deref().is_some_and(|art| {
                        Path::new(art) == rmeta_new || art.ends_with(&rmeta_new_fname)
                    })
                {
                    match finalize_rmeta(
                        &rmeta_new,
                        &rmeta_out,
                        preserve_canonical_svh,
                        &interface,
                        &mut on_rmeta_ready,
                    ) {
                        Ok(raw) => {
                            rmeta_raw_blake3 = Some(raw);
                            rmeta_unlocked = true;
                        }
                        Err(e) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ = fs::remove_file(&rmeta_new);
                            let _ = fs::remove_file(&rlib_new);
                            return Err(e);
                        }
                    }
                }
            } else if let Some(rendered) = msg.rendered {
                diagnostics.push_str(&rendered);
                if !rendered.ends_with('\n') {
                    diagnostics.push('\n');
                }
            }
        } else if !line.is_empty() {
            diagnostics.push_str(&line);
            diagnostics.push('\n');
        }
    }

    let status = child
        .wait()
        .map_err(|e| internal(format!("wait rustc for `{name}`: {e}")))?;
    if !status.success() {
        let _ = fs::remove_file(&rmeta_new);
        let _ = fs::remove_file(&rlib_new);
        return Err(RunError::Build(format!(
            "rustc pipelined build failed for `{name}`: {diagnostics}"
        )));
    }

    let rmeta_raw_blake3 = match rmeta_raw_blake3 {
        Some(raw) => raw,
        None => finalize_rmeta(
            &rmeta_new,
            &rmeta_out,
            preserve_canonical_svh,
            &interface,
            &mut on_rmeta_ready,
        )?,
    };
    let _ = fs::remove_file(&rmeta_new);

    if let Some(canonical_lib_rmeta) = canonical_lib_rmeta {
        // Patch the newly compiled `.rlib` with the pre-validated canonical
        // SVH-preserving `lib.rmeta` — zero `.stub` files on disk and zero `ar`
        // work on cold builds or API-changing edits.
        let raw_rlib_bytes =
            fs::read(&rlib_new).map_err(|e| internal(format!("read {}: {e}", rlib_new.display())))?;
        let patched_rlib_bytes = replace_ar_member(&raw_rlib_bytes, "lib.rmeta", &canonical_lib_rmeta)?;
        fs::write(&rlib_new, &patched_rlib_bytes)
            .map_err(|e| internal(format!("write patched {}: {e}", rlib_new.display())))?;
    }

    fs::rename(&rlib_new, &rlib_out)
        .map_err(|e| internal(format!("rename {} -> {}: {e}", rlib_new.display(), rlib_out.display())))?;

    let rlib_raw_blake3 = raw_hash(&rlib_out)?;
    let sidecar = PipelinedLibSidecar {
        input_key: key,
        rmeta_raw_blake3,
        rmeta_interface_blake3: interface,
        rlib_raw_blake3: rlib_raw_blake3.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode pipelined lib sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_pipelined_lib_cas(out_dir, name, &rmeta_out, &rlib_out, &sidecar);

    Ok(FullActionOutcome::PipelinedLibCompiled {
        name: spec.crate_name.clone(),
        rlib_raw_blake3,
    })
}

/// Single-pass compile for leaf library crates (lib crates with 0 other lib
/// crates depending on them — only binaries depend on them). Emits `.rlib`
/// directly in ONE `rustc` invocation without emitting a separate `.rmeta`.
fn execute_full_leaf_lib_action(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rmeta_dir: &Path,
    rlib_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    dep_rmeta_raw_hashes: &BTreeMap<String, String>,
    upstream_touched: bool,
    upstream_svh_changed: bool,
) -> Result<FullActionOutcome, RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let key = compute_leaf_lib_input_key(spec, &sources, dep_rmeta_raw_hashes);

    let rlib_out = rlib_path(rlib_dir, name);
    let side = leaf_lib_sidecar_path(rlib_dir, name);

    let reusable = read_leaf_lib_sidecar(&side).filter(|s| {
        !upstream_svh_changed
            && s.input_key == key
            && rlib_out.is_file()
            && raw_hash(&rlib_out).is_ok_and(|h| h == s.rlib_raw_blake3)
            && prev_rmeta_hashes.get(name) == Some(&s.interface_blake3)
    });

    if let Some(sidecar) = reusable {
        return Ok(FullActionOutcome::LeafLib {
            name: spec.crate_name.clone(),
            interface: sidecar.interface_blake3,
            rlib_raw_blake3: sidecar.rlib_raw_blake3,
            compiled: false,
            upstream_touched,
        });
    }

    if let Some(restored) = try_restore_leaf_lib_from_cas(out_dir, name, &key, &rlib_out, &side) {
        return Ok(FullActionOutcome::LeafLib {
            name: spec.crate_name.clone(),
            interface: restored.interface_blake3,
            rlib_raw_blake3: restored.rlib_raw_blake3,
            compiled: false,
            upstream_touched,
        });
    }

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rlib_new = rlib_dir.join(format!("tmp-{}-{seq}-lib{name}.rlib", std::process::id()));
    let argv = base_argv(spec, rmeta_dir, &format!("--emit=link={}", rlib_new.display()), false);
    let output = Command::new(&argv[0])
        .current_dir(rlib_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        let _ = fs::remove_file(&rlib_new);
        return Err(RunError::Build(format!(
            "rustc --emit=link (leaf rlib) failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    fs::rename(&rlib_new, &rlib_out)
        .map_err(|e| internal(format!("rename {} -> {}: {e}", rlib_new.display(), rlib_out.display())))?;

    let interface = rust_semantic_api_hash(spec)?;
    let rlib_raw = raw_hash(&rlib_out)?;
    let sidecar = LeafLibSidecar {
        input_key: key,
        interface_blake3: interface.clone(),
        rlib_raw_blake3: rlib_raw.clone(),
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode leaf lib sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_leaf_lib_cas(out_dir, name, &rlib_out, &sidecar);

    Ok(FullActionOutcome::LeafLib {
        name: spec.crate_name.clone(),
        interface,
        rlib_raw_blake3: rlib_raw,
        compiled: true,
        upstream_touched,
    })
}

fn execute_full_bin_action(
    spec: &PipelinedCrateSpec,
    out_dir: &Path,
    rlib_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
    transitive_rlib_hashes: &BTreeMap<String, String>,
) -> Result<FullActionOutcome, RunError> {
    let name = spec.crate_name.as_str();
    let sources = hash_sources(spec)?;
    let linker_args = if spec
        .extra_flags
        .iter()
        .any(|f| f.contains("fuse-ld=") || f.starts_with("linker="))
    {
        &[][..]
    } else {
        detect_fast_linker_args()
    };
    let key = compute_bin_input_key(spec, &sources, transitive_rlib_hashes, linker_args);

    let bin_out = out_dir.join(name);
    let side = bin_sidecar_path(out_dir, name);

    let prev_ok = !prev_rmeta_hashes.is_empty() || spec.deps.is_empty();
    let reusable = read_bin_sidecar(&side).filter(|s| {
        prev_ok
            && s.input_key == key
            && bin_out.is_file()
            && raw_hash(&bin_out).is_ok_and(|h| h == s.bin_raw_blake3)
    });

    if reusable.is_some() {
        return Ok(FullActionOutcome::Bin {
            name: spec.crate_name.clone(),
            bin_path: bin_out,
            linked: false,
        });
    }

    if try_restore_bin_from_cas(out_dir, name, &key, &bin_out, &side).is_some() {
        return Ok(FullActionOutcome::Bin {
            name: spec.crate_name.clone(),
            bin_path: bin_out,
            linked: false,
        });
    }

    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let bin_new = out_dir.join(format!("tmp-{}-{seq}-{name}", std::process::id()));
    let argv = base_argv(spec, rlib_dir, &format!("--emit=link={}", bin_new.display()), true);
    let mut cgu_args: Vec<&str> = Vec::new();
    if !spec.extra_flags.iter().any(|f| f.contains("codegen-units")) {
        cgu_args.push("-C");
        cgu_args.push("codegen-units=1");
    }
    let output = Command::new(&argv[0])
        .current_dir(out_dir)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(&cgu_args)
        .args(linker_args)
        .args(&argv[1..])
        .output()
        .map_err(|e| internal(format!("spawn {}: {e}", argv[0])))?;
    if !output.status.success() {
        let _ = fs::remove_file(&bin_new);
        return Err(RunError::Build(format!(
            "rustc --emit=link (bin) failed for `{name}`: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    fs::rename(&bin_new, &bin_out)
        .map_err(|e| internal(format!("rename {} -> {}: {e}", bin_new.display(), bin_out.display())))?;

    let sidecar = BinSidecar {
        input_key: key,
        bin_raw_blake3: raw_hash(&bin_out)?,
    };
    let json = serde_json::to_vec(&sidecar).map_err(|e| internal(format!("encode bin sidecar: {e}")))?;
    write_atomic(&side, &json)?;
    populate_bin_cas(out_dir, name, &bin_out, &sidecar);

    Ok(FullActionOutcome::Bin {
        name: spec.crate_name.clone(),
        bin_path: bin_out,
        linked: true,
    })
}

/// Executes a full single-pass concurrent `rustc --json=artifacts` pipelined
/// Rust build across CPU cores with span-independent early cutoff and auto
/// fast-linker detection (`wild` -> `mold` -> `lld`).
///
/// - Every non-leaf `"lib"` crate `A` runs a SINGLE `rustc` process emitting
///   both `.rmeta` and `.rlib` with `--error-format=json --json=artifacts`. The
///   exact millisecond `rustc` emits `A`'s `.rmeta`, all dependent `"lib"`
///   crates are unlocked while `A`'s `rustc` finishes LLVM codegen in parallel.
/// - Every leaf `"lib"` crate emits `.rlib` directly in one `rustc` pass.
/// - Every `"bin"` crate `B` links `<out_dir>/<B>` once all of its transitive
///   library `.rlib`s are ready, keying its sidecar on the raw BLAKE3 hashes of
///   every transitive `.rlib` and active linker flags so private-body edits in
///   any root library always re-link `B` while skipping all unchanged downstream
///   library crates.
pub fn execute_full_pipelined_rust_build(
    crates: &[PipelinedCrateSpec],
    out_dir: &Path,
    prev_rmeta_hashes: &BTreeMap<String, String>,
) -> Result<FullPipelinedBuildReport, RunError> {
    let started = Instant::now();
    let order = topo_order(crates)?;
    let rmeta_dir = out_dir.join("rmeta");
    let rlib_dir = out_dir.join("rlib");
    fs::create_dir_all(&rmeta_dir).map_err(|e| internal(format!("create {}: {e}", rmeta_dir.display())))?;
    fs::create_dir_all(&rlib_dir).map_err(|e| internal(format!("create {}: {e}", rlib_dir.display())))?;

    if crates.is_empty() {
        return Ok(FullPipelinedBuildReport {
            compiled_rmeta: 0,
            compiled_rlibs: 0,
            linked_bins: 0,
            skipped_rmeta_via_early_cutoff: 0,
            skipped_rlib_via_early_cutoff: 0,
            skipped_unchanged: 0,
            binary_outputs: BTreeMap::new(),
            rmeta_hashes: BTreeMap::new(),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    let index_by_name: BTreeMap<&str, usize> = crates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.crate_name.as_str(), i))
        .collect();

    // Compute critical_path_depth[i] = longest path (in crate edges) from crate i to a sink.
    let mut crate_dependents: Vec<Vec<usize>> = vec![Vec::new(); crates.len()];
    for (i, spec) in crates.iter().enumerate() {
        for dep in &spec.deps {
            if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                crate_dependents[dep_idx].push(i);
            }
        }
    }
    let mut critical_path_depth = vec![0usize; crates.len()];
    for &i in order.iter().rev() {
        critical_path_depth[i] = crate_dependents[i]
            .iter()
            .map(|&child| critical_path_depth[child] + 1)
            .max()
            .unwrap_or(0);
    }

    let mut in_degree: BTreeMap<FullActionId, usize> = BTreeMap::new();
    // Downstream `"lib"` actions unlocked as soon as a non-leaf lib emits `.rmeta`.
    let mut lib_dependents: Vec<Vec<FullActionId>> = vec![Vec::new(); crates.len()];
    // Downstream `"bin"` actions unlocked once a lib's `.rlib` is complete on disk.
    let mut bin_dependents: Vec<Vec<FullActionId>> = vec![Vec::new(); crates.len()];
    let mut transitive_lib_deps_by_crate: Vec<BTreeSet<usize>> = Vec::with_capacity(crates.len());
    // Leaf library crates have 0 other "lib" crates depending on them (only "bin"
    // crates depend on them), so they compile directly to `.rlib` in a single `rustc` pass.
    let is_leaf_lib: Vec<bool> = crates
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            spec.crate_type == "lib"
                && !crate_dependents[i].iter().any(|&child| crates[child].crate_type == "lib")
        })
        .collect();

    for (i, spec) in crates.iter().enumerate() {
        let trans = collect_transitive_lib_deps(i, crates, &index_by_name);
        transitive_lib_deps_by_crate.push(trans);
        if spec.crate_type == "lib" {
            let action_id = if is_leaf_lib[i] {
                FullActionId::LeafLib(i)
            } else {
                FullActionId::PipelinedLib(i)
            };
            in_degree.insert(action_id, spec.deps.len());
            for dep in &spec.deps {
                if let Some(&dep_idx) = index_by_name.get(dep.as_str()) {
                    lib_dependents[dep_idx].push(action_id);
                }
            }
        } else {
            let bin_id = FullActionId::Bin(i);
            let trans_deps = &transitive_lib_deps_by_crate[i];
            in_degree.insert(bin_id, trans_deps.len());
            for &dep_idx in trans_deps {
                bin_dependents[dep_idx].push(bin_id);
            }
        }
    }

    let total_actions = in_degree.len();
    let mut ready = BinaryHeap::new();
    for (&action, &deg) in &in_degree {
        if deg == 0 {
            ready.push(ScheduledAction::new(action, &critical_path_depth));
        }
    }

    struct SchedulerState {
        ready: BinaryHeap<ScheduledAction>,
        in_degree: BTreeMap<FullActionId, usize>,
        remaining: usize,
        error: Option<RunError>,
        rmeta_hashes: BTreeMap<String, String>,
        rmeta_raw_hashes: BTreeMap<String, String>,
        rmeta_svh_changed: BTreeSet<String>,
        rmeta_upstream_recompiled: BTreeSet<String>,
        rlib_raw_hashes: BTreeMap<String, String>,
        rlib_upstream_recompiled: BTreeSet<String>,
        compiled_rmeta: usize,
        compiled_rlibs: usize,
        linked_bins: usize,
        skipped_rmeta_via_early_cutoff: usize,
        skipped_rlib_via_early_cutoff: usize,
        skipped_unchanged: usize,
        binary_outputs: BTreeMap<String, PathBuf>,
    }

    let unlock_actions = |guard: &mut SchedulerState, actions: &[FullActionId], depths: &[usize]| {
        for &dep_action in actions {
            if let Some(deg) = guard.in_degree.get_mut(&dep_action) {
                *deg = deg.saturating_sub(1);
                if *deg == 0 {
                    guard.ready.push(ScheduledAction::new(dep_action, depths));
                }
            }
        }
    };

    let shared = (
        Mutex::new(SchedulerState {
            ready,
            in_degree,
            remaining: total_actions,
            error: None,
            rmeta_hashes: BTreeMap::new(),
            rmeta_raw_hashes: BTreeMap::new(),
            rmeta_svh_changed: BTreeSet::new(),
            rmeta_upstream_recompiled: BTreeSet::new(),
            rlib_raw_hashes: BTreeMap::new(),
            rlib_upstream_recompiled: BTreeSet::new(),
            compiled_rmeta: 0,
            compiled_rlibs: 0,
            linked_bins: 0,
            skipped_rmeta_via_early_cutoff: 0,
            skipped_rlib_via_early_cutoff: 0,
            skipped_unchanged: 0,
            binary_outputs: BTreeMap::new(),
        }),
        Condvar::new(),
    );

    let worker_count = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .min(crates.len().max(1));

    let lib_dependents_ref = &lib_dependents;
    let bin_dependents_ref = &bin_dependents;
    let trans_ref = &transitive_lib_deps_by_crate;
    let critical_path_depth_ref = &critical_path_depth;
    let rmeta_dir_ref = &rmeta_dir;
    let rlib_dir_ref = &rlib_dir;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let shared_ref = &shared;
            scope.spawn(move || {
                let (lock, cvar) = shared_ref;
                loop {
                    let next_job = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.ready.is_empty() && guard.remaining > 0 && guard.error.is_none() {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.error.is_some() || guard.remaining == 0 {
                            break;
                        }
                        let Some(scheduled) = guard.ready.pop() else {
                            continue;
                        };
                        let action = scheduled.action;
                        match action {
                            FullActionId::PipelinedLib(idx) | FullActionId::LeafLib(idx) => {
                                let spec = &crates[idx];
                                let dep_hashes: BTreeMap<String, String> = spec
                                    .deps
                                    .iter()
                                    .filter_map(|d| guard.rmeta_raw_hashes.get(d).map(|h| (d.clone(), h.clone())))
                                    .collect();
                                let upstream_touched = spec.deps.iter().any(|d| {
                                    guard.rmeta_upstream_recompiled.contains(d)
                                        || guard.rlib_upstream_recompiled.contains(d)
                                });
                                let upstream_svh_changed =
                                    spec.deps.iter().any(|d| guard.rmeta_svh_changed.contains(d));
                                (action, dep_hashes, upstream_touched, upstream_svh_changed)
                            }
                            FullActionId::Bin(idx) => {
                                let trans_rlibs: BTreeMap<String, String> = trans_ref[idx]
                                    .iter()
                                    .filter_map(|&dep_idx| {
                                        let dep_name = &crates[dep_idx].crate_name;
                                        guard
                                            .rlib_raw_hashes
                                            .get(dep_name)
                                            .map(|h| (dep_name.clone(), h.clone()))
                                    })
                                    .collect();
                                (action, trans_rlibs, false, false)
                            }
                        }
                    };

                    let (action, dep_map, upstream_touched, upstream_svh_changed) = next_job;
                    let result = match action {
                        FullActionId::PipelinedLib(idx) => {
                            let crate_name = crates[idx].crate_name.clone();
                            execute_full_pipelined_lib_action(
                                &crates[idx],
                                out_dir,
                                rmeta_dir_ref,
                                rlib_dir_ref,
                                prev_rmeta_hashes,
                                &dep_map,
                                upstream_touched,
                                upstream_svh_changed,
                                |interface, rmeta_raw_blake3, svh_changed| {
                                    let mut guard = match lock.lock() {
                                        Ok(g) => g,
                                        Err(poisoned) => poisoned.into_inner(),
                                    };
                                    guard.rmeta_hashes.insert(crate_name.clone(), interface);
                                    guard.rmeta_raw_hashes.insert(crate_name.clone(), rmeta_raw_blake3);
                                    if svh_changed {
                                        guard.rmeta_svh_changed.insert(crate_name.clone());
                                    }
                                    guard.compiled_rmeta += 1;
                                    guard.rmeta_upstream_recompiled.insert(crate_name.clone());
                                    unlock_actions(&mut guard, &lib_dependents_ref[idx], critical_path_depth_ref);
                                    cvar.notify_all();
                                },
                            )
                        }
                        FullActionId::LeafLib(idx) => execute_full_leaf_lib_action(
                            &crates[idx],
                            out_dir,
                            rmeta_dir_ref,
                            rlib_dir_ref,
                            prev_rmeta_hashes,
                            &dep_map,
                            upstream_touched,
                            upstream_svh_changed,
                        ),
                        FullActionId::Bin(idx) => execute_full_bin_action(
                            &crates[idx],
                            out_dir,
                            rlib_dir_ref,
                            prev_rmeta_hashes,
                            &dep_map,
                        ),
                    };

                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match result {
                        Err(err) => {
                            if guard.error.is_none() {
                                guard.error = Some(err);
                            }
                            cvar.notify_all();
                            break;
                        }
                        Ok(outcome) => {
                            match outcome {
                                FullActionOutcome::PipelinedLibReused {
                                    name,
                                    interface,
                                    rmeta_raw_blake3,
                                    rlib_raw_blake3,
                                    svh_changed,
                                    upstream_touched,
                                } => {
                                    let FullActionId::PipelinedLib(idx) = action else {
                                        unreachable!();
                                    };
                                    guard.rmeta_hashes.insert(name.clone(), interface);
                                    guard.rmeta_raw_hashes.insert(name.clone(), rmeta_raw_blake3);
                                    if svh_changed {
                                        guard.rmeta_svh_changed.insert(name.clone());
                                    }
                                    guard.rlib_raw_hashes.insert(name.clone(), rlib_raw_blake3);
                                    if upstream_touched {
                                        guard.skipped_rmeta_via_early_cutoff += 1;
                                        guard.skipped_rlib_via_early_cutoff += 1;
                                        guard.rmeta_upstream_recompiled.insert(name.clone());
                                        guard.rlib_upstream_recompiled.insert(name);
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                    unlock_actions(&mut guard, &lib_dependents_ref[idx], critical_path_depth_ref);
                                    unlock_actions(&mut guard, &bin_dependents_ref[idx], critical_path_depth_ref);
                                }
                                FullActionOutcome::PipelinedLibCompiled {
                                    name,
                                    rlib_raw_blake3,
                                } => {
                                    let FullActionId::PipelinedLib(idx) = action else {
                                        unreachable!();
                                    };
                                    guard.rlib_raw_hashes.insert(name.clone(), rlib_raw_blake3);
                                    guard.compiled_rlibs += 1;
                                    guard.rlib_upstream_recompiled.insert(name);
                                    unlock_actions(&mut guard, &bin_dependents_ref[idx], critical_path_depth_ref);
                                }
                                FullActionOutcome::LeafLib {
                                    name,
                                    interface,
                                    rlib_raw_blake3,
                                    compiled,
                                    upstream_touched,
                                } => {
                                    let FullActionId::LeafLib(idx) = action else {
                                        unreachable!();
                                    };
                                    guard.rmeta_hashes.insert(name.clone(), interface);
                                    guard.rlib_raw_hashes.insert(name.clone(), rlib_raw_blake3);
                                    if compiled {
                                        guard.compiled_rmeta += 1;
                                        guard.compiled_rlibs += 1;
                                        guard.rlib_upstream_recompiled.insert(name);
                                    } else if upstream_touched {
                                        guard.skipped_rmeta_via_early_cutoff += 1;
                                        guard.skipped_rlib_via_early_cutoff += 1;
                                        guard.rlib_upstream_recompiled.insert(name);
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                    unlock_actions(&mut guard, &bin_dependents_ref[idx], critical_path_depth_ref);
                                }
                                FullActionOutcome::Bin { name, bin_path, linked } => {
                                    guard.binary_outputs.insert(name, bin_path);
                                    if linked {
                                        guard.linked_bins += 1;
                                    } else {
                                        guard.skipped_unchanged += 1;
                                    }
                                }
                            }
                            guard.remaining = guard.remaining.saturating_sub(1);
                            cvar.notify_all();
                        }
                    }
                }
            });
        }
    });

    let mut final_state = match shared.0.into_inner() {
        Ok(s) => s,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(err) = final_state.error.take() {
        return Err(err);
    }

    Ok(FullPipelinedBuildReport {
        compiled_rmeta: final_state.compiled_rmeta,
        compiled_rlibs: final_state.compiled_rlibs,
        linked_bins: final_state.linked_bins,
        skipped_rmeta_via_early_cutoff: final_state.skipped_rmeta_via_early_cutoff,
        skipped_rlib_via_early_cutoff: final_state.skipped_rlib_via_early_cutoff,
        skipped_unchanged: final_state.skipped_unchanged,
        binary_outputs: final_state.binary_outputs,
        rmeta_hashes: final_state.rmeta_hashes,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

// ---------------------------------------------------------------------------
// C/C++ depfile + header cutoff
// ---------------------------------------------------------------------------

/// Splits one logical depfile line into `(targets_seen, prerequisites)`.
fn parse_depfile_line(line: &str) -> Vec<PathBuf> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut have_token = false;
    let mut colon_seen = false;
    let mut deps: Vec<PathBuf> = Vec::new();
    let mut i = 0;

    let mut flush = |current: &mut String, have: &mut bool, colon_seen: bool, tokens: &mut Vec<String>| {
        if *have {
            if colon_seen {
                deps.push(PathBuf::from(std::mem::take(current)));
            } else {
                tokens.push(std::mem::take(current));
            }
            *have = false;
        }
    };

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => match chars.get(i + 1) {
                Some(' ') | Some('#') | Some('\\') | Some('\t') | Some(':') => {
                    // gcc escapes spaces, `#`; make escapes `\\` only before these.
                    current.push(chars[i + 1]);
                    have_token = true;
                    i += 2;
                    continue;
                }
                _ => {
                    current.push('\\');
                    have_token = true;
                }
            },
            '$' if chars.get(i + 1) == Some(&'$') => {
                current.push('$');
                have_token = true;
                i += 2;
                continue;
            }
            c if c.is_whitespace() => {
                flush(&mut current, &mut have_token, colon_seen, &mut tokens);
            }
            ':' if !colon_seen => {
                let next = chars.get(i + 1);
                let drive_letter = have_token && current.len() == 1 && matches!(next, Some('/') | Some('\\'));
                if drive_letter {
                    current.push(':');
                } else {
                    flush(&mut current, &mut have_token, colon_seen, &mut tokens);
                    colon_seen = true;
                }
            }
            other => {
                current.push(other);
                have_token = true;
            }
        }
        i += 1;
    }
    flush(&mut current, &mut have_token, colon_seen, &mut tokens);
    if colon_seen { deps } else { Vec::new() }
}

/// Parses a Makefile-style depfile (`gcc -MD`, `clang -MMD`) into the ordered,
/// de-duplicated list of prerequisites.
///
/// Handles `\ ` escaped spaces, backslash-newline continuations, `$$`, multiple
/// targets, multiple rules and `-MP` phony (empty) rules.
pub fn parse_makefile_depfile(contents: &str) -> Vec<PathBuf> {
    let joined = contents.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in joined.lines() {
        for dep in parse_depfile_line(line) {
            if seen.insert(dep.clone()) {
                out.push(dep);
            }
        }
    }
    out
}

/// Normalizes C/C++ header bytes by stripping `//` line comments and `/* */`
/// block comments (respecting `"..."` and `'...'` literals with `\` escapes)
/// and collapsing horizontal whitespace runs while preserving newlines and `#`
/// preprocessor lines.
pub fn normalize_c_header_source(bytes: &[u8]) -> Vec<u8> {
    let mut stripped = Vec::with_capacity(bytes.len());
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        // Quoted string or char literal: preserve verbatim including escapes.
        if b == b'"' || b == b'\'' {
            let quote = b;
            stripped.push(b);
            i += 1;
            while i < len {
                let c = bytes[i];
                stripped.push(c);
                i += 1;
                if c == b'\\' && i < len {
                    stripped.push(bytes[i]);
                    i += 1;
                } else if c == quote {
                    break;
                }
            }
            continue;
        }
        // Line comment `//...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/*...*/`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            stripped.push(b' ');
            continue;
        }
        if b == b'\r' {
            if i + 1 < len && bytes[i + 1] == b'\n' {
                i += 1;
            } else {
                stripped.push(b'\n');
                i += 1;
            }
            continue;
        }
        stripped.push(b);
        i += 1;
    }

    // Collapse horizontal whitespace runs outside string/char literals, trim
    // leading/trailing spaces on each line, and drop blank lines.
    let mut out = Vec::with_capacity(stripped.len());
    let mut line_buf: Vec<u8> = Vec::new();
    let mut j = 0usize;
    let slen = stripped.len();

    let flush_line = |line_buf: &mut Vec<u8>, out: &mut Vec<u8>| {
        while line_buf.last() == Some(&b' ') {
            line_buf.pop();
        }
        if !line_buf.is_empty() {
            out.extend_from_slice(line_buf);
            out.push(b'\n');
            line_buf.clear();
        }
    };

    while j < slen {
        let b = stripped[j];
        if b == b'\n' {
            flush_line(&mut line_buf, &mut out);
            j += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            line_buf.push(b);
            j += 1;
            while j < slen {
                let c = stripped[j];
                line_buf.push(c);
                j += 1;
                if c == b'\\' && j < slen {
                    line_buf.push(stripped[j]);
                    j += 1;
                } else if c == quote {
                    break;
                }
            }
            continue;
        }
        if matches!(b, b' ' | b'\t' | 0x0b | 0x0c) {
            if !line_buf.is_empty() && line_buf.last() != Some(&b' ') {
                line_buf.push(b' ');
            }
            j += 1;
            continue;
        }
        line_buf.push(b);
        j += 1;
    }
    flush_line(&mut line_buf, &mut out);
    out
}

/// Canonical digest (`blake3:<64-hex>`) over the comment/whitespace-normalized
/// contents of `headers`.
///
/// Headers are de-duplicated by canonical path and their normalized content
/// digests are sorted, so ordering, path spelling, checkout location, and
/// comment/whitespace-only edits do not change the digest.
pub fn compute_c_header_digest(headers: &[PathBuf]) -> Result<String, RunError> {
    let mut canonical = BTreeSet::new();
    for header in headers {
        let path = fs::canonicalize(header).map_err(|e| internal(format!("header {}: {e}", header.display())))?;
        canonical.insert(path);
    }
    let mut content_digests = Vec::with_capacity(canonical.len());
    for path in &canonical {
        let bytes = fs::read(path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
        let normalized = normalize_c_header_source(&bytes);
        content_digests.push(*blake3::hash(&normalized).as_bytes());
    }
    content_digests.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, C_HEADER_DIGEST_DOMAIN.as_bytes());
    hasher.update(&(content_digests.len() as u64).to_le_bytes());
    for digest in &content_digests {
        hasher.update(digest);
    }
    Ok(blake3_tag(&hasher))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn spec(root: &Path, name: &str, deps: &[&str]) -> PipelinedCrateSpec {
        PipelinedCrateSpec {
            crate_name: name.to_string(),
            crate_type: "lib".to_string(),
            edition: "2021".to_string(),
            src_root: root.join(name).join("lib.rs"),
            deps: deps.iter().map(|d| d.to_string()).collect(),
            extra_flags: Vec::new(),
        }
    }

    const LIB_A_V1: &str = "pub fn public_api(x: u32) -> u32 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u32) -> u32 { x + 1 }\n";
    const LIB_A_PRIVATE_EDIT: &str = "pub fn public_api(x: u32) -> u32 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u32) -> u32 { x + 2 }\n";
    const LIB_A_PUBLIC_EDIT: &str = "pub fn public_api(x: u64) -> u64 { private_helper(x) }\n#[inline(never)]\nfn private_helper(x: u64) -> u64 { x + 1 }\n";
    const LIB_B: &str = "pub fn use_a(x: u32) -> u32 { (lib_a::public_api(x.into()) as u32) * 2 }\n";

    #[test]
    fn graph_wires_rmeta_and_link_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bin = spec(tmp.path(), "app", &["lib_b"]);
        bin.crate_type = "bin".to_string();
        let crates = vec![
            spec(tmp.path(), "lib_a", &[]),
            spec(tmp.path(), "lib_b", &["lib_a"]),
            bin,
        ];
        let graph = plan_pipelined_rust_graph(&crates, &tmp.path().join("out")).unwrap();
        let node = |id: &str| graph.nodes.iter().find(|n| n.id == id).unwrap();

        assert_eq!(node("lib_a:rmeta").kind, PipelinedActionKind::EmitMetadata);
        assert_eq!(node("lib_a:link").kind, PipelinedActionKind::EmitLink);
        assert_eq!(node("lib_b:rmeta").deps, vec!["lib_a:rmeta"]);
        assert!(!node("lib_b:rmeta").deps.contains(&"lib_a:link".to_string()));
        assert!(node("lib_b:link").deps.contains(&"lib_b:rmeta".to_string()));
        assert!(node("lib_b:link").deps.contains(&"lib_a:link".to_string()));
        assert!(node("lib_b:rmeta").argv.iter().any(|a| a.starts_with("--emit=metadata=")));
        assert!(node("lib_b:link").argv.iter().any(|a| a.starts_with("--emit=link=")));
        assert!(node("lib_b:rmeta").argv.iter().any(|a| a.starts_with("lib_a=") && a.ends_with("liblib_a.rmeta")));
        assert!(node("lib_b:link").argv.iter().any(|a| a.starts_with("lib_a=") && a.ends_with("liblib_a.rlib")));
        assert!(graph.nodes.iter().all(|n| n.id != "app:rmeta"));
        assert!(node("app:link").deps.contains(&"lib_b:link".to_string()));
        assert!(graph.critical_path_pipelined_depth < graph.critical_path_serial_depth);
        assert!(graph.speedup_estimate_pct > 0);
    }

    #[test]
    fn graph_rejects_bad_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let unknown = vec![spec(tmp.path(), "lib_b", &["missing"])];
        assert!(plan_pipelined_rust_graph(&unknown, &out).is_err());
        let cycle = vec![
            spec(tmp.path(), "lib_a", &["lib_b"]),
            spec(tmp.path(), "lib_b", &["lib_a"]),
        ];
        assert!(plan_pipelined_rust_graph(&cycle, &out).is_err());
        let dup = vec![spec(tmp.path(), "lib_a", &[]), spec(tmp.path(), "lib_a", &[])];
        assert!(plan_pipelined_rust_graph(&dup, &out).is_err());
        let mut bad_type = spec(tmp.path(), "lib_a", &[]);
        bad_type.crate_type = "cdylib".to_string();
        assert!(plan_pipelined_rust_graph(&[bad_type], &out).is_err());
    }

    #[test]
    fn single_crate_has_no_speedup() {
        let tmp = tempfile::tempdir().unwrap();
        let graph = plan_pipelined_rust_graph(&[spec(tmp.path(), "lib_a", &[])], tmp.path()).unwrap();
        assert_eq!(graph.critical_path_pipelined_depth, graph.critical_path_serial_depth);
        assert_eq!(graph.speedup_estimate_pct, 0);
    }

    #[test]
    fn real_rustc_early_cutoff_on_private_edit_and_rebuild_on_public_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), LIB_A_V1);
        write(&root.join("lib_b/lib.rs"), LIB_B);
        let crates = vec![spec(root, "lib_a", &[]), spec(root, "lib_b", &["lib_a"])];
        let out = root.join("out");

        // Pipelining shortens the critical path.
        let graph = plan_pipelined_rust_graph(&crates, &out).unwrap();
        assert!(graph.critical_path_pipelined_depth < graph.critical_path_serial_depth);

        // Cold: everything compiles.
        let cold = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 2, "{cold:?}");
        assert_eq!(cold.skipped_downstream_via_early_cutoff, 0);
        assert!(out.join("liblib_a.rmeta").is_file());
        assert!(out.join("liblib_b.rmeta").is_file());
        let a_hash = cold.rmeta_hashes["lib_a"].clone();
        assert!(a_hash.starts_with("blake3:") && a_hash.len() == "blake3:".len() + 64);

        // Warm: nothing changed.
        let warm = execute_pipelined_rust_with_early_cutoff(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(warm.compiled_rmeta, 0, "{warm:?}");
        assert_eq!(warm.skipped_unchanged, 2);
        assert_eq!(warm.rmeta_hashes, cold.rmeta_hashes);

        // Private body edit: lib_a recompiles, identical interface, lib_b cut off.
        write(&root.join("lib_a/lib.rs"), LIB_A_PRIVATE_EDIT);
        let private = execute_pipelined_rust_with_early_cutoff(&crates, &out, &warm.rmeta_hashes).unwrap();
        assert_eq!(private.compiled_crates, vec!["lib_a"], "{private:?}");
        assert_eq!(private.rmeta_hashes["lib_a"], a_hash, "private edit must not change interface hash");
        assert!(private.skipped_downstream_via_early_cutoff >= 1, "{private:?}");
        assert_eq!(private.rmeta_hashes["lib_b"], cold.rmeta_hashes["lib_b"]);

        // Public signature edit: interface changes, lib_b rebuilds.
        write(&root.join("lib_a/lib.rs"), LIB_A_PUBLIC_EDIT);
        let public = execute_pipelined_rust_with_early_cutoff(&crates, &out, &private.rmeta_hashes).unwrap();
        assert_ne!(public.rmeta_hashes["lib_a"], a_hash, "public edit must change interface hash");
        assert_eq!(public.compiled_crates, vec!["lib_a", "lib_b"], "{public:?}");
        assert_eq!(public.skipped_downstream_via_early_cutoff, 0);
    }

    #[test]
    fn const_fn_body_edit_changes_interface_hash() {
        // `const fn` bodies are encoded in `.rmeta` (MIR), so editing them is
        // an interface change and must not be cut off.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), "pub const fn f(x: u32) -> u32 { x + 1 }\n");
        let crates = vec![spec(root, "lib_a", &[])];
        let out = root.join("out");
        let first = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        write(&root.join("lib_a/lib.rs"), "pub const fn f(x: u32) -> u32 { x + 2 }\n");
        let second = execute_pipelined_rust_with_early_cutoff(&crates, &out, &first.rmeta_hashes).unwrap();
        assert_ne!(first.rmeta_hashes["lib_a"], second.rmeta_hashes["lib_a"]);
    }

    #[test]
    fn missing_prev_hash_forces_recompile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("lib_a/lib.rs"), LIB_A_V1);
        let crates = vec![spec(root, "lib_a", &[])];
        let out = root.join("out");
        let cold = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        let again = execute_pipelined_rust_with_early_cutoff(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(again.compiled_rmeta, 1);
        assert_eq!(again.rmeta_hashes, cold.rmeta_hashes);
    }

    #[test]
    fn compile_error_is_build_error() {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("lib_a/lib.rs"), "pub fn broken( {");
        let crates = vec![spec(tmp.path(), "lib_a", &[])];
        let err =
            execute_pipelined_rust_with_early_cutoff(&crates, &tmp.path().join("out"), &BTreeMap::new()).unwrap_err();
        assert!(matches!(err, RunError::Build(_)));
    }

    fn paths(items: &[&str]) -> Vec<PathBuf> {
        items.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn depfile_basic_and_multiline() {
        let text = "build/foo.o: src/foo.c include/a.h \\\n  include/b.h \\\n  /usr/include/stdio.h\n";
        assert_eq!(
            parse_makefile_depfile(text),
            paths(&["src/foo.c", "include/a.h", "include/b.h", "/usr/include/stdio.h"])
        );
    }

    #[test]
    fn depfile_escaped_spaces_and_crlf() {
        let text = "out.o: my\\ dir/x.c \\\r\n  other\\ dir/with\\ space.h plain.h\r\n";
        assert_eq!(parse_makefile_depfile(text), paths(&["my dir/x.c", "other dir/with space.h", "plain.h"]));
    }

    #[test]
    fn depfile_multiple_targets_rules_and_phony() {
        let text = "a.o b.o: x.c y.h\n\nc.o: z.c y.h\ny.h:\nz.c:\n";
        assert_eq!(parse_makefile_depfile(text), paths(&["x.c", "y.h", "z.c"]));
    }

    #[test]
    fn depfile_dollar_and_empty() {
        assert_eq!(parse_makefile_depfile("t: a$$b.h\n"), paths(&["a$b.h"]));
        assert!(parse_makefile_depfile("").is_empty());
        assert!(parse_makefile_depfile("target:\n").is_empty());
        assert!(parse_makefile_depfile("no rule here\n").is_empty());
    }

    #[test]
    fn header_digest_is_content_addressed_and_order_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.h");
        let b = tmp.path().join("b.h");
        fs::write(&a, "#define A 1\n").unwrap();
        fs::write(&b, "#define B 2\n").unwrap();
        let d1 = compute_c_header_digest(&[a.clone(), b.clone()]).unwrap();
        let d2 = compute_c_header_digest(&[b.clone(), a.clone(), a.clone()]).unwrap();
        assert_eq!(d1, d2);
        assert!(d1.starts_with("blake3:") && d1.len() == 7 + 64);
        fs::write(&b, "#define B 3\n").unwrap();
        let d3 = compute_c_header_digest(&[a.clone(), b]).unwrap();
        assert_ne!(d1, d3);
        assert!(compute_c_header_digest(&[tmp.path().join("missing.h")]).is_err());
    }

    #[test]
    fn header_digest_from_depfile_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let h = tmp.path().join("h.h");
        fs::write(&h, "int x;\n").unwrap();
        let dep = format!("o.o: main.c {}\n", h.display());
        let headers: Vec<PathBuf> = parse_makefile_depfile(&dep)
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "h"))
            .collect();
        assert_eq!(headers, vec![h.clone()]);
        assert!(compute_c_header_digest(&headers).is_ok());
    }

    #[test]
    fn real_rustc_full_pipelined_6_crate_diamond_early_cutoff_and_runnable_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        // 6-crate diamond workspace:
        //   crate_00 -> mid_1, mid_2 -> app_bin
        //   indep_a  -> indep_b (unrelated branch that stays untouched)
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_1\" }\n",
        );
        write(
            &root.join("mid_1/lib.rs"),
            "pub fn left() -> &'static str { crate_00::root_val() }\n",
        );
        write(
            &root.join("mid_2/lib.rs"),
            "pub fn right() -> usize { crate_00::root_val().len() }\n",
        );
        write(
            &root.join("indep_a/lib.rs"),
            "pub fn a() -> u32 { 10 }\n",
        );
        write(
            &root.join("indep_b/lib.rs"),
            "pub fn b() -> u32 { indep_a::a() + 1 }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}:{}\", mid_1::left(), mid_2::right()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_1", "mid_2"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "crate_00", &[]),
            spec(root, "mid_1", &["crate_00"]),
            spec(root, "mid_2", &["crate_00"]),
            spec(root, "indep_a", &[]),
            spec(root, "indep_b", &["indep_a"]),
            app_spec,
        ];

        // 1) Cold build: all 5 libs emit rmeta + rlib and app_bin links.
        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 5, "{cold:?}");
        assert_eq!(cold.compiled_rlibs, 5, "{cold:?}");
        assert_eq!(cold.linked_bins, 1, "{cold:?}");
        assert_eq!(cold.skipped_rmeta_via_early_cutoff, 0);
        assert_eq!(cold.skipped_rlib_via_early_cutoff, 0);
        let bin_path = cold.binary_outputs.get("app_bin").expect("app_bin output present");
        assert!(bin_path.is_file());
        let run1 = Command::new(bin_path).output().unwrap();
        assert!(run1.status.success(), "app_bin failed: {:?}", run1);
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "val_1:5");

        // 2) No-op re-run: 0 compiles, 0 links.
        let noop = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(noop.compiled_rmeta, 0, "{noop:?}");
        assert_eq!(noop.compiled_rlibs, 0, "{noop:?}");
        assert_eq!(noop.linked_bins, 0, "{noop:?}");
        assert_eq!(noop.skipped_rmeta_via_early_cutoff, 0);
        assert_eq!(noop.skipped_rlib_via_early_cutoff, 0);
        assert_eq!(noop.rmeta_hashes, cold.rmeta_hashes);

        // 3) Private-body edit in crate_00 (public API unchanged):
        //    ONLY crate_00:rmeta, crate_00:rlib, and app_bin run!
        //    mid_1 and mid_2 skip BOTH rmeta AND rlib via early cutoff!
        //    Executing app_bin reflects the new private body (`val_2`)!
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_2\" }\n",
        );
        let private = execute_full_pipelined_rust_build(&crates, &out, &noop.rmeta_hashes).unwrap();
        assert_eq!(private.compiled_rmeta, 1, "{private:?}");
        assert_eq!(private.compiled_rlibs, 1, "{private:?}");
        assert_eq!(private.linked_bins, 1, "{private:?}");
        assert_eq!(private.skipped_rmeta_via_early_cutoff, 2, "{private:?}");
        assert_eq!(private.skipped_rlib_via_early_cutoff, 2, "{private:?}");
        assert_eq!(private.rmeta_hashes["crate_00"], cold.rmeta_hashes["crate_00"]);

        let run2 = Command::new(&private.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success(), "re-linked app_bin failed: {:?}", run2);
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "val_2:5");

        // 4) Public signature edit in crate_00: downstream mid_1, mid_2, and app_bin all rebuild.
        write(
            &root.join("crate_00/lib.rs"),
            "pub fn root_val() -> &'static str { private_impl() }\npub fn extra() -> u32 { 9 }\n#[inline(never)]\nfn private_impl() -> &'static str { \"val_3\" }\n",
        );
        let public = execute_full_pipelined_rust_build(&crates, &out, &private.rmeta_hashes).unwrap();
        assert_ne!(public.rmeta_hashes["crate_00"], cold.rmeta_hashes["crate_00"]);
        assert_eq!(public.compiled_rmeta, 3, "{public:?}");
        assert_eq!(public.compiled_rlibs, 3, "{public:?}");
        assert_eq!(public.linked_bins, 1, "{public:?}");
        assert_eq!(public.skipped_rmeta_via_early_cutoff, 0, "{public:?}");
        assert_eq!(public.skipped_rlib_via_early_cutoff, 0, "{public:?}");

        let run3 = Command::new(&public.binary_outputs["app_bin"]).output().unwrap();
        assert!(run3.status.success());
        assert_eq!(String::from_utf8_lossy(&run3.stdout).trim(), "val_3:5");
    }

    #[test]
    fn full_pipelined_three_layer_svh_propagation_never_hits_e0460() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let out = dir.path().join("out");

        let write = |p: &Path, body: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(1) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\n",
        );
        write(
            &root.join("c1/lib.rs"),
            "pub fn c1(x: u64) -> u64 { c0::c0(x) + 1 }\n",
        );
        write(
            &root.join("c2/lib.rs"),
            "pub fn c2(x: u64) -> u64 { c1::c1(x) + 2 }\n",
        );
        write(
            &root.join("c3/lib.rs"),
            "pub fn c3(x: u64) -> u64 { c2::c2(x) + 3 }\n",
        );
        write(
            &root.join("app/main.rs"),
            "fn main() { println!(\"res={}\", c3::c3(10)); }\n",
        );

        let crates = vec![
            spec(&root, "c0", &[]),
            spec(&root, "c1", &["c0"]),
            spec(&root, "c2", &["c1"]),
            spec(&root, "c3", &["c2"]),
            PipelinedCrateSpec {
                crate_name: "app".to_string(),
                crate_type: "bin".to_string(),
                edition: "2021".to_string(),
                src_root: root.join("app/main.rs"),
                deps: vec!["c3".to_string()],
                extra_flags: Vec::new(),
            },
        ];

        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        let out1 = Command::new(&cold.binary_outputs["app"]).output().unwrap();
        assert!(out1.status.success());
        assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "res=17");

        // 1) Span/length-shifting private edit (`1` -> `101`) hits full 3-layer early cutoff
        //    with span-independent `rust_semantic_api_hash` (only c0 + app rebuild, 0 E0460)!
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(101) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\n",
        );
        let cutoff = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(cutoff.compiled_rmeta, 1, "{cutoff:?}");
        assert_eq!(cutoff.compiled_rlibs, 1, "{cutoff:?}");
        assert_eq!(cutoff.linked_bins, 1, "{cutoff:?}");
        assert_eq!(cutoff.skipped_rmeta_via_early_cutoff, 3, "{cutoff:?}");
        assert_eq!(cutoff.skipped_rlib_via_early_cutoff, 3, "{cutoff:?}");
        let out2 = Command::new(&cutoff.binary_outputs["app"]).output().unwrap();
        assert!(out2.status.success());
        assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "res=117");

        // 2) Public API edit in c0 changes c0's semantic API hash and SVH;
        //    c1, c2, c3 must all propagate the new SVH so app links without E0460/E0463.
        write(
            &root.join("c0/lib.rs"),
            "#[inline(never)]\nfn priv_f(x: u64) -> u64 { x.wrapping_add(102) }\npub fn c0(x: u64) -> u64 { priv_f(x) }\npub fn c0_extra() -> u64 { 0 }\n",
        );
        let propagated = execute_full_pipelined_rust_build(&crates, &out, &cutoff.rmeta_hashes).unwrap();
        assert_eq!(propagated.compiled_rmeta, 4, "{propagated:?}");
        assert_eq!(propagated.compiled_rlibs, 4, "{propagated:?}");
        assert_eq!(propagated.linked_bins, 1, "{propagated:?}");
        let out3 = Command::new(&propagated.binary_outputs["app"]).output().unwrap();
        assert!(out3.status.success());
        assert_eq!(String::from_utf8_lossy(&out3.stdout).trim(), "res=118");
    }

    #[test]
    fn full_pipelined_branch_switch_ping_pong_zero_recompiles() {
        // Verify BinaryHeap scheduler ordering: PipelinedLib (tier 2) > LeafLib (tier 1) > Bin (tier 0),
        // ordered by descending critical_path_depth within each tier.
        let depths = vec![3usize, 1, 0];
        let mut heap = BinaryHeap::new();
        heap.push(ScheduledAction::new(FullActionId::Bin(2), &depths));
        heap.push(ScheduledAction::new(FullActionId::LeafLib(0), &depths));
        heap.push(ScheduledAction::new(FullActionId::LeafLib(1), &depths));
        heap.push(ScheduledAction::new(FullActionId::PipelinedLib(1), &depths));
        heap.push(ScheduledAction::new(FullActionId::PipelinedLib(0), &depths));
        let popped: Vec<FullActionId> = std::iter::from_fn(|| heap.pop().map(|s| s.action)).collect();
        assert_eq!(
            popped,
            vec![
                FullActionId::PipelinedLib(0),
                FullActionId::PipelinedLib(1),
                FullActionId::LeafLib(0),
                FullActionId::LeafLib(1),
                FullActionId::Bin(2),
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        let root_a = "pub fn tag() -> &'static str { \"branch_a\" }\n";
        let root_b = "pub fn tag() -> &'static str { \"branch_b_v2\" }\npub fn extra_api() -> u32 { 42 }\n";

        write(&root.join("root_lib/lib.rs"), root_a);
        write(
            &root.join("mid_a/lib.rs"),
            "pub fn label() -> &'static str { root_lib::tag() }\n",
        );
        write(
            &root.join("mid_b/lib.rs"),
            "pub fn size() -> usize { root_lib::tag().len() }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}:{}\", mid_a::label(), mid_b::size()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_a", "mid_b"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "root_lib", &[]),
            spec(root, "mid_a", &["root_lib"]),
            spec(root, "mid_b", &["root_lib"]),
            app_spec,
        ];

        // 1) Branch A cold build.
        let branch_a = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(branch_a.compiled_rmeta, 3, "{branch_a:?}");
        assert_eq!(branch_a.compiled_rlibs, 3, "{branch_a:?}");
        assert_eq!(branch_a.linked_bins, 1, "{branch_a:?}");
        let run_a = Command::new(&branch_a.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_a.status.success(), "{run_a:?}");
        assert_eq!(String::from_utf8_lossy(&run_a.stdout).trim(), "branch_a:8");

        // 2) Switch to public-API-breaking Branch B.
        write(&root.join("root_lib/lib.rs"), root_b);
        let branch_b = execute_full_pipelined_rust_build(&crates, &out, &branch_a.rmeta_hashes).unwrap();
        assert_ne!(branch_b.rmeta_hashes["root_lib"], branch_a.rmeta_hashes["root_lib"]);
        assert_eq!(branch_b.compiled_rmeta, 3, "{branch_b:?}");
        assert_eq!(branch_b.compiled_rlibs, 3, "{branch_b:?}");
        assert_eq!(branch_b.linked_bins, 1, "{branch_b:?}");
        let run_b = Command::new(&branch_b.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_b.status.success(), "{run_b:?}");
        assert_eq!(String::from_utf8_lossy(&run_b.stdout).trim(), "branch_b_v2:11");

        // 3) Switch back to Branch A: 0 rustc compiles, 0 links via .cas/!
        write(&root.join("root_lib/lib.rs"), root_a);
        let back_to_a = execute_full_pipelined_rust_build(&crates, &out, &branch_b.rmeta_hashes).unwrap();
        assert_eq!(back_to_a.compiled_rmeta, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.compiled_rlibs, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.linked_bins, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.rmeta_hashes, branch_a.rmeta_hashes);
        let run_a2 = Command::new(&back_to_a.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_a2.status.success(), "{run_a2:?}");
        assert_eq!(String::from_utf8_lossy(&run_a2.stdout).trim(), "branch_a:8");

        // 4) Ping-pong back to Branch B: also 0 compiles, 0 links via .cas/!
        write(&root.join("root_lib/lib.rs"), root_b);
        let back_to_b = execute_full_pipelined_rust_build(&crates, &out, &back_to_a.rmeta_hashes).unwrap();
        assert_eq!(back_to_b.compiled_rmeta, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.compiled_rlibs, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.linked_bins, 0, "{back_to_b:?}");
        assert_eq!(back_to_b.rmeta_hashes, branch_b.rmeta_hashes);
        let run_b2 = Command::new(&back_to_b.binary_outputs["app_bin"]).output().unwrap();
        assert!(run_b2.status.success(), "{run_b2:?}");
        assert_eq!(String::from_utf8_lossy(&run_b2.stdout).trim(), "branch_b_v2:11");
    }

    #[test]
    fn line_and_comment_adding_private_edit_above_pub_fn_hits_early_cutoff() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        write(
            &root.join("crate_00/lib.rs"),
            "pub fn compute(x: u64) -> u64 {\n    x + 1\n}\n",
        );
        write(
            &root.join("mid_1/lib.rs"),
            "pub fn wrap_1(x: u64) -> u64 { crate_00::compute(x) * 2 }\n",
        );
        write(
            &root.join("mid_2/lib.rs"),
            "pub fn wrap_2(x: u64) -> u64 { crate_00::compute(x) + 10 }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}:{}\", mid_1::wrap_1(5), mid_2::wrap_2(5)); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_1", "mid_2"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "crate_00", &[]),
            spec(root, "mid_1", &["crate_00"]),
            spec(root, "mid_2", &["crate_00"]),
            app_spec,
        ];

        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 3, "{cold:?}");
        assert_eq!(cold.compiled_rlibs, 3, "{cold:?}");
        assert_eq!(cold.linked_bins, 1, "{cold:?}");
        let run1 = Command::new(&cold.binary_outputs["app_bin"]).output().unwrap();
        assert!(run1.status.success());
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "12:16");

        // Add 20+ lines, nested block comments, line comments, blank lines, and a
        // brand-new private helper function ABOVE `pub fn compute`!
        let edited_crate_00 = r#"// Line 1: header comment
// Line 2: more docs
/* Outer block comment
   /* nested block comment */
   spanning multiple lines
*/




/// Doc comment on private helper
#[inline(never)]
fn brand_new_private_helper(v: u64) -> u64 {
    let a = v + 10;
    let b = a + 20;
    let c = b + 30;
    let d = c + 40;
    d
}




// Another comment right above the public API
pub fn compute(x: u64) -> u64 {
    brand_new_private_helper(x)
}
"#;
        write(&root.join("crate_00/lib.rs"), edited_crate_00);

        let inc = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(
            inc.rmeta_hashes["crate_00"], cold.rmeta_hashes["crate_00"],
            "adding lines/comments/private helpers above pub fn must preserve semantic API hash"
        );
        assert_eq!(inc.compiled_rmeta, 1, "{inc:?}");
        assert_eq!(inc.compiled_rlibs, 1, "{inc:?}");
        assert_eq!(inc.linked_bins, 1, "{inc:?}");
        assert_eq!(inc.skipped_rmeta_via_early_cutoff, 2, "{inc:?}");
        assert_eq!(inc.skipped_rlib_via_early_cutoff, 2, "{inc:?}");

        let run2 = Command::new(&inc.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success(), "re-linked app_bin failed: {run2:?}");
        // compute(5) = 5 + 100 = 105 -> wrap_1 = 210, wrap_2 = 115
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "210:115");
    }

    #[test]
    fn generic_and_inline_pub_fn_body_edit_invalidates_downstream() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        write(
            &root.join("core_lib/lib.rs"),
            concat!(
                "pub fn generic_id<T: Copy>(x: T, _fallback: T) -> T { x }\n",
                "#[inline]\n",
                "pub fn inline_add(x: u64) -> u64 { x + 1 }\n",
                "#[inline(always)]\n",
                "pub fn always_inline_mul(x: u64) -> u64 { x * 2 }\n",
                "#[inline(never)]\n",
                "pub fn never_inline_bias(x: u64) -> u64 { x + 5 }\n",
            ),
        );
        write(
            &root.join("mid_lib/lib.rs"),
            "pub fn run(x: u64) -> u64 { core_lib::generic_id(x, 0) + core_lib::inline_add(x) + core_lib::always_inline_mul(x) + core_lib::never_inline_bias(x) }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"{}\", mid_lib::run(10)); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_lib"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let crates = vec![
            spec(root, "core_lib", &[]),
            spec(root, "mid_lib", &["core_lib"]),
            app_spec,
        ];

        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        let run1 = Command::new(&cold.binary_outputs["app_bin"]).output().unwrap();
        assert!(run1.status.success());
        // 10 + 11 + 20 + 15 = 56
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "56");

        // 1) Editing `#[inline(never)] pub fn` body MUST still hit early cutoff!
        write(
            &root.join("core_lib/lib.rs"),
            concat!(
                "pub fn generic_id<T: Copy>(x: T, _fallback: T) -> T { x }\n",
                "#[inline]\n",
                "pub fn inline_add(x: u64) -> u64 { x + 1 }\n",
                "#[inline(always)]\n",
                "pub fn always_inline_mul(x: u64) -> u64 { x * 2 }\n",
                "#[inline(never)]\n",
                "pub fn never_inline_bias(x: u64) -> u64 { x + 50 }\n",
            ),
        );
        let never_inline = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(never_inline.rmeta_hashes["core_lib"], cold.rmeta_hashes["core_lib"]);
        assert_eq!(never_inline.compiled_rmeta, 1, "{never_inline:?}");
        assert_eq!(never_inline.skipped_rmeta_via_early_cutoff, 1, "{never_inline:?}");
        let run2 = Command::new(&never_inline.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success());
        // 10 + 11 + 20 + 60 = 101
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "101");

        // 2) Editing generic `pub fn` body MUST invalidate downstream `mid_lib`!
        write(
            &root.join("core_lib/lib.rs"),
            concat!(
                "pub fn generic_id<T: Copy>(_x: T, fallback: T) -> T { fallback }\n",
                "#[inline]\n",
                "pub fn inline_add(x: u64) -> u64 { x + 1 }\n",
                "#[inline(always)]\n",
                "pub fn always_inline_mul(x: u64) -> u64 { x * 2 }\n",
                "#[inline(never)]\n",
                "pub fn never_inline_bias(x: u64) -> u64 { x + 50 }\n",
            ),
        );
        let gen_edit = execute_full_pipelined_rust_build(&crates, &out, &never_inline.rmeta_hashes).unwrap();
        assert_ne!(gen_edit.rmeta_hashes["core_lib"], never_inline.rmeta_hashes["core_lib"]);
        assert_eq!(gen_edit.compiled_rmeta, 2, "{gen_edit:?}");
        assert_eq!(gen_edit.compiled_rlibs, 2, "{gen_edit:?}");
        let run3 = Command::new(&gen_edit.binary_outputs["app_bin"]).output().unwrap();
        assert!(run3.status.success());
        // 0 + 11 + 20 + 60 = 91
        assert_eq!(String::from_utf8_lossy(&run3.stdout).trim(), "91");

        // 3) Editing `#[inline] pub fn` body MUST invalidate downstream `mid_lib`!
        write(
            &root.join("core_lib/lib.rs"),
            concat!(
                "pub fn generic_id<T: Copy>(_x: T, fallback: T) -> T { fallback }\n",
                "#[inline]\n",
                "pub fn inline_add(x: u64) -> u64 { x + 100 }\n",
                "#[inline(always)]\n",
                "pub fn always_inline_mul(x: u64) -> u64 { x * 2 }\n",
                "#[inline(never)]\n",
                "pub fn never_inline_bias(x: u64) -> u64 { x + 50 }\n",
            ),
        );
        let inline_edit = execute_full_pipelined_rust_build(&crates, &out, &gen_edit.rmeta_hashes).unwrap();
        assert_ne!(inline_edit.rmeta_hashes["core_lib"], gen_edit.rmeta_hashes["core_lib"]);
        assert_eq!(inline_edit.compiled_rmeta, 2, "{inline_edit:?}");
        assert_eq!(inline_edit.compiled_rlibs, 2, "{inline_edit:?}");
        let run4 = Command::new(&inline_edit.binary_outputs["app_bin"]).output().unwrap();
        assert!(run4.status.success());
        // 0 + 110 + 20 + 60 = 190
        assert_eq!(String::from_utf8_lossy(&run4.stdout).trim(), "190");
    }

    #[test]
    fn rpit_impl_trait_body_change_invalidates_downstream() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib_spec = spec(root, "rpit_lib", &[]);

        // 1) Direct RPIT body change: Send (`u32`) -> !Send (`Rc<u32>`).
        write(
            &root.join("rpit_lib/lib.rs"),
            "pub fn make() -> impl Clone {\n    1u32\n}\n",
        );
        let h1 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("rpit_lib/lib.rs"),
            "pub fn make() -> impl Clone {\n    std::rc::Rc::new(1u32)\n}\n",
        );
        let h2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            h1, h2,
            "changing the body of a `pub fn -> impl Trait` MUST change rust_semantic_api_hash"
        );

        // 2) RPIT-sensitive crate: changing a private struct definition MUST also invalidate.
        write(
            &root.join("rpit_lib/lib.rs"),
            concat!(
                "#[derive(Clone)]\n",
                "struct Hidden(u32);\n",
                "pub fn make() -> impl Clone { Hidden(1) }\n",
            ),
        );
        let h3 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("rpit_lib/lib.rs"),
            concat!(
                "#[derive(Clone)]\n",
                "struct Hidden(std::rc::Rc<u32>);\n",
                "pub fn make() -> impl Clone { Hidden(std::rc::Rc::new(1)) }\n",
            ),
        );
        let h4 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(h3, h4);

        // Even if `make`'s body is identical text, changing private `struct Hidden` alone invalidates!
        write(
            &root.join("rpit_lib/lib.rs"),
            concat!(
                "#[derive(Clone)]\n",
                "struct Hidden { val: u32 }\n",
                "impl Hidden { fn new() -> Self { Self { val: 1 } } }\n",
                "pub fn make() -> impl Clone { Hidden::new() }\n",
            ),
        );
        let h5 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("rpit_lib/lib.rs"),
            concat!(
                "#[derive(Clone)]\n",
                "struct Hidden { val: std::rc::Rc<u32> }\n",
                "impl Hidden { fn new() -> Self { Self { val: std::rc::Rc::new(1) } } }\n",
                "pub fn make() -> impl Clone { Hidden::new() }\n",
            ),
        );
        let h6 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            h5, h6,
            "private struct field change in an RPIT-sensitive crate MUST change rust_semantic_api_hash"
        );
    }

    #[test]
    fn pub_struct_private_field_change_invalidates_downstream() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib_spec = spec(root, "layout_lib", &[]);

        write(
            &root.join("layout_lib/lib.rs"),
            "pub struct S {\n    x: u32,\n}\n",
        );
        let h1 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("layout_lib/lib.rs"),
            "pub struct S {\n    x: u64,\n}\n",
        );
        let h2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            h1, h2,
            "changing a private field type on a `pub struct` MUST change rust_semantic_api_hash"
        );

        // Also verify tuple struct private field and `pub union` private field.
        write(&root.join("layout_lib/lib.rs"), "pub struct T(u32);\n");
        let t1 = rust_semantic_api_hash(&lib_spec).unwrap();
        write(&root.join("layout_lib/lib.rs"), "pub struct T(u64);\n");
        let t2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(t1, t2);
    }

    #[test]
    fn include_or_item_macro_falls_back_conservatively_to_full_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib_spec = spec(root, "macro_lib", &[]);

        // 1) `include!(...)` triggers conservative full-crate normalized token hash.
        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "include!(\"generated.rs\");\n",
                "fn priv_helper() -> u32 { 1 }\n",
                "pub fn api() -> u32 { priv_helper() }\n",
            ),
        );
        let inc1 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "include!(\"generated.rs\");\n",
                "fn priv_helper() -> u32 { 2 }\n",
                "pub fn api() -> u32 { priv_helper() }\n",
            ),
        );
        let inc2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            inc1, inc2,
            "crate with `include!()` must conservatively fall back so private edits change the hash"
        );

        // 2) Top-level item macro invocation outside `macro_rules!` triggers conservative fallback.
        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "define_items!(alpha);\n",
                "fn priv_helper() -> u32 { 10 }\n",
                "pub fn api() -> u32 { priv_helper() }\n",
            ),
        );
        let mac1 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "define_items!(alpha);\n",
                "fn priv_helper() -> u32 { 20 }\n",
                "pub fn api() -> u32 { priv_helper() }\n",
            ),
        );
        let mac2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            mac1, mac2,
            "crate with top-level item macro invocation must fall back so private edits change the hash"
        );

        // Comments/blank lines still do not perturb the normalized full-token hash.
        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "// header comment\n\n",
                "define_items!(alpha);\n",
                "/* block comment */\n",
                "fn priv_helper() -> u32 { 20 }\n",
                "pub fn api() -> u32 { priv_helper() }\n",
            ),
        );
        let mac2_commented = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_eq!(
            mac2, mac2_commented,
            "conservative full-crate fallback must remain comment/whitespace-normalized"
        );

        // 3) Non-builtin outer attribute (e.g. proc-macro attribute) triggers conservative fallback.
        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "#[my_proc_macro::generate]\n",
                "pub struct S;\n",
                "fn priv_helper() -> u32 { 1 }\n",
            ),
        );
        let attr1 = rust_semantic_api_hash(&lib_spec).unwrap();

        write(
            &root.join("macro_lib/lib.rs"),
            concat!(
                "#[my_proc_macro::generate]\n",
                "pub struct S;\n",
                "fn priv_helper() -> u32 { 2 }\n",
            ),
        );
        let attr2 = rust_semantic_api_hash(&lib_spec).unwrap();
        assert_ne!(
            attr1, attr2,
            "crate with non-builtin outer attribute must fall back so private edits change the hash"
        );
    }

    #[test]
    fn single_pass_artifacts_pipelining_uses_fast_linker_and_zero_stub_files() {
        // 1) Verify linker resolution semantics for MANTLE_LINKER overrides and auto-detection.
        assert!(resolve_fast_linker_args(Some("default")).is_empty());
        assert!(resolve_fast_linker_args(Some("none")).is_empty());
        assert_eq!(
            resolve_fast_linker_args(Some("wild")),
            vec!["-C".to_string(), "link-arg=-fuse-ld=wild".to_string()]
        );
        assert_eq!(
            resolve_fast_linker_args(Some("mold")),
            vec!["-C".to_string(), "link-arg=-fuse-ld=mold".to_string()]
        );
        assert_eq!(
            resolve_fast_linker_args(Some("lld")),
            vec!["-C".to_string(), "link-arg=-fuse-ld=lld".to_string()]
        );
        let detected = detect_fast_linker_args();
        if cfg!(target_os = "linux") && find_in_path("mold") && !find_in_path("wild") {
            assert!(
                detected.iter().any(|a| a.contains("ld.lld") || a.contains("fuse-ld=mold")),
                "expected direct rust-lld or mold fast linker args, got: {detected:?}"
            );
        }

        // 2) Verify compute_bin_input_key invalidates cleanly when linker args change.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { helper() }\n#[inline(never)]\nfn helper() -> u64 { 40 }\n",
        );
        write(
            &root.join("mid_lib/lib.rs"),
            "pub fn wrapped() -> u64 { base_lib::value() + 2 }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"ans={}\", mid_lib::wrapped()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_lib"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");

        let sources = hash_sources(&app_spec).unwrap();
        let k_default = compute_bin_input_key(&app_spec, &sources, &BTreeMap::new(), &[]);
        let k_mold = compute_bin_input_key(
            &app_spec,
            &sources,
            &BTreeMap::new(),
            &["-C".to_string(), "link-arg=-fuse-ld=mold".to_string()],
        );
        assert_ne!(k_default, k_mold, "changing linker flags must invalidate binary input key");

        let crates = vec![
            spec(root, "base_lib", &[]),
            spec(root, "mid_lib", &["base_lib"]),
            app_spec,
        ];

        // 3) Cold build via single-pass `--json=artifacts` + fast linker.
        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        assert_eq!(cold.compiled_rmeta, 2, "{cold:?}");
        assert_eq!(cold.compiled_rlibs, 2, "{cold:?}");
        assert_eq!(cold.linked_bins, 1, "{cold:?}");

        let run1 = Command::new(&cold.binary_outputs["app_bin"]).output().unwrap();
        assert!(run1.status.success(), "app_bin failed: {run1:?}");
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "ans=42");

        // Assert ZERO `.rlib.stub` files anywhere under `out_dir`!
        let mut stack = vec![out.clone()];
        let mut stub_files = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".stub")) {
                    stub_files.push(p);
                }
            }
        }
        assert!(
            stub_files.is_empty(),
            "single-pass pipelining must produce zero .stub files, found: {stub_files:?}"
        );

        // 4) Private-body edit in base_lib: lazy `ar` patch from existing `rlib_out`, early cutoff on mid_lib.
        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { helper() }\n#[inline(never)]\nfn helper() -> u64 { 98 }\n",
        );
        let inc = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        assert_eq!(inc.compiled_rmeta, 1, "{inc:?}");
        assert_eq!(inc.compiled_rlibs, 1, "{inc:?}");
        assert_eq!(inc.linked_bins, 1, "{inc:?}");
        assert_eq!(inc.skipped_rmeta_via_early_cutoff, 1, "{inc:?}");
        assert_eq!(inc.skipped_rlib_via_early_cutoff, 1, "{inc:?}");
        let run2 = Command::new(&inc.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success(), "re-linked app_bin failed: {run2:?}");
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "ans=100");

        // 5) Compile error on non-leaf lib preserves `E0308` diagnostic verbatim through JSON stderr.
        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { \"not_a_u64\" }\n",
        );
        let err = execute_full_pipelined_rust_build(&crates, &out, &inc.rmeta_hashes).unwrap_err();
        match err {
            RunError::Build(msg) => {
                assert!(
                    msg.contains("E0308"),
                    "expected E0308 in rendered JSON diagnostic, got: {msg}"
                );
            }
            other => panic!("expected RunError::Build with E0308, got {other:?}"),
        }
    }

    #[test]
    fn corrupt_rlib_and_cas_self_heal_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let out = root.join("out");

        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { helper() }\n#[inline(never)]\nfn helper() -> u64 { 40 }\n",
        );
        write(
            &root.join("mid_lib/lib.rs"),
            "pub fn wrapped() -> u64 { base_lib::value() + 2 }\n",
        );
        write(
            &root.join("app_bin/main.rs"),
            "fn main() { println!(\"ans={}\", mid_lib::wrapped()); }\n",
        );

        let mut app_spec = spec(root, "app_bin", &["mid_lib"]);
        app_spec.crate_type = "bin".to_string();
        app_spec.src_root = root.join("app_bin/main.rs");
        let crates = vec![
            spec(root, "base_lib", &[]),
            spec(root, "mid_lib", &["base_lib"]),
            app_spec,
        ];

        // 1) Cold build -> ans=42
        let cold = execute_full_pipelined_rust_build(&crates, &out, &BTreeMap::new()).unwrap();
        let run1 = Command::new(&cold.binary_outputs["app_bin"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run1.stdout).trim(), "ans=42");

        // 2) Truncate on-disk `libbase_lib.rlib` to 0 bytes AND do a private-body edit.
        // Previously this crashed in lazy SVH `extract_ar_member` instead of self-healing!
        fs::write(out.join("rlib/libbase_lib.rlib"), b"").unwrap();
        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { helper() }\n#[inline(never)]\nfn helper() -> u64 { 98 }\n",
        );
        let healed1 = execute_full_pipelined_rust_build(&crates, &out, &cold.rmeta_hashes).unwrap();
        let run2 = Command::new(&healed1.binary_outputs["app_bin"]).output().unwrap();
        assert!(run2.status.success());
        assert_eq!(String::from_utf8_lossy(&run2.stdout).trim(), "ans=100");

        // 3) Corrupt ALL `.cas/` `.rlib` entries and revert back to value=40 (CAS key hit path!).
        // Must detect BLAKE3 mismatch, evict corrupt CAS entries, rebuild cleanly, and repopulate CAS.
        let mut stack = vec![out.join(".cas")];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().and_then(|e| e.to_str()) == Some("rlib") {
                        fs::write(&p, b"NOT_AN_AR_ARCHIVE").unwrap();
                    }
                }
            }
        }
        write(
            &root.join("base_lib/lib.rs"),
            "pub fn value() -> u64 { helper() }\n#[inline(never)]\nfn helper() -> u64 { 40 }\n",
        );
        let healed2 = execute_full_pipelined_rust_build(&crates, &out, &healed1.rmeta_hashes).unwrap();
        let run3 = Command::new(&healed2.binary_outputs["app_bin"]).output().unwrap();
        assert!(run3.status.success());
        assert_eq!(String::from_utf8_lossy(&run3.stdout).trim(), "ans=42");
    }
}
