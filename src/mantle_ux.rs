//! Mantle UX helpers: `mantle build --fix-hashes`, `mantle migrate-flake`, source-provenance
//! error diagnostics, and user-store P2P / binary-cache publishing.
//!
//! - [`parse_fod_hash_mismatches`] + [`apply_fod_hash_fixes`]: parse fixed-output-derivation
//!   hash mismatch errors (`specified:`/`expected:`/`wanted:` ... `got:`, SRI `sha256-`,
//!   `sha512-`, `blake3-`, and `sha256:` nix32/hex/base64 forms) and atomically rewrite the
//!   mismatched literal inside `.ncl` / `.nix` sources, preserving formatting, comments, and the
//!   literal's original encoding style.
//! - [`migrate_devshell_to_crunch_ncl`]: convert a resolved `flake.nix` / `devenv.nix`
//!   [`FlakeDevShellLock`] into a self-contained, zero-Nix `crunch.ncl`.
//! - [`ProvenanceSpan`] + [`format_provenance_error`]: attach `(file, line, col, snippet,
//!   fix_hint)` to build/eval failures in human-readable and stable JSON form.
//! - [`publish_user_store_paths_to_cache_dir`]: export user-store paths (and their user-store
//!   closure) as signed `.narinfo` + `.nar.zst` + `.ls` into a shareable LAN / P2P cache dir.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use nix_compat::nixbase32;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::flake_devshell_bridge::FlakeDevShellLock;

/// Stable schema tag for JSON provenance diagnostics.
pub const PROVENANCE_ERROR_SCHEMA: &str = "mantle-provenance-error-v1";
/// Stable schema tag for `--fix-hashes` JSON reports.
pub const FIX_HASHES_REPORT_SCHEMA: &str = "mantle-fix-hashes-report-v1";

const MAX_SOURCE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOG_BYTES: usize = 64 * 1024 * 1024;
const MAX_MISMATCHES: usize = 4096;
const MAX_PUBLISH_PATHS: usize = 65_536;
const MAX_SNIPPET_BYTES: usize = 512;
const PUBLISH_ZSTD_LEVEL: i32 = 3;
const HASH_KEYWORDS_SPECIFIED: &[&str] = &["specified:", "expected:", "wanted:"];
const HASH_KEYWORD_GOT: &str = "got:";
const FAKE_HASH_IDENTIFIERS: &[&str] = &[
    "pkgs.lib.fakeHash",
    "pkgs.lib.fakeSha256",
    "pkgs.lib.fakeSha512",
    "lib.fakeHash",
    "lib.fakeSha256",
    "lib.fakeSha512",
    "fakeHash",
    "fakeSha256",
];
const HASH_ATTR_NAMES: &[&str] = &["hash", "sha256", "sha512", "outputHash", "cargoHash", "vendorHash", "npmDepsHash"];

// ---------------------------------------------------------------------------
// fix-hashes
// ---------------------------------------------------------------------------

/// One fixed-output-derivation hash mismatch parsed from a build log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FodHashMismatch {
    /// Hash declared in the source (`specified:` / `expected:` / `wanted:`).
    pub specified: String,
    /// Hash actually produced by the build (`got:`).
    pub got: String,
    /// Derivation path when the log names one.
    pub drv_path: Option<String>,
}

/// One literal rewrite performed by [`apply_fod_hash_fixes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixHashEdit {
    /// 1-based line of the rewritten literal (in the original file).
    pub line: usize,
    /// 1-based column (in characters) of the first byte of the old literal.
    pub column: usize,
    /// Old text replaced (hash literal or placeholder such as `lib.fakeHash` / `""`).
    pub old: String,
    /// New text written.
    pub new: String,
}

/// Result of [`apply_fod_hash_fixes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixHashesReport {
    /// Schema tag ([`FIX_HASHES_REPORT_SCHEMA`]).
    pub schema: String,
    /// File that was (or would have been) rewritten.
    pub source_file: PathBuf,
    /// Exact edits applied, in file order.
    pub edits: Vec<FixHashEdit>,
    /// Mismatches whose specified hash could not be located in `source_file`.
    pub unresolved: Vec<FodHashMismatch>,
    /// True when `source_file` was rewritten (at least one edit).
    pub rewritten: bool,
}

/// Parse every FOD hash mismatch from a build log. Supports Nix / Mantle layouts:
///
/// ```text
/// error: hash mismatch in fixed-output derivation '/nix/store/...-src.drv':
///          specified: sha256-AAAA...=
///             got:    sha256-BBBB...=
/// expected: sha256:0abc..., got: sha256:1def...
/// output path '/nix/store/...' has r:sha256 hash '0abc...' when '1def...' was expected
/// ```
pub fn parse_fod_hash_mismatches(log: &str) -> Vec<FodHashMismatch> {
    let log = if log.len() > MAX_LOG_BYTES {
        let mut cut = MAX_LOG_BYTES;
        while !log.is_char_boundary(cut) {
            cut -= 1;
        }
        &log[..cut]
    } else {
        log
    };

    let mut out: Vec<FodHashMismatch> = Vec::new();
    let mut drv_path: Option<String> = None;
    let mut pending_specified: Option<String> = None;

    for line in log.lines() {
        if let Some(drv) = extract_quoted_after(line, "fixed-output derivation '") {
            drv_path = Some(drv);
            pending_specified = None;
        }
        if let Some(mismatch) = parse_legacy_output_path_mismatch(line) {
            push_unique(&mut out, mismatch);
            continue;
        }

        let tokens: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter(|t| !t.is_empty())
            .collect();
        let mut want: Option<bool> = None; // Some(true) => specified, Some(false) => got
        for token in tokens {
            let lowered = token.to_ascii_lowercase();
            if HASH_KEYWORDS_SPECIFIED.iter().any(|k| lowered.ends_with(k)) {
                want = Some(true);
                continue;
            }
            if lowered.ends_with(HASH_KEYWORD_GOT) {
                want = Some(false);
                continue;
            }
            let candidate = token.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '(' | ')' | '.' ));
            let candidate = candidate.strip_suffix(':').unwrap_or(candidate);
            if parse_hash_literal(candidate, None).is_none() {
                continue;
            }
            match want.take() {
                Some(true) => pending_specified = Some(candidate.to_string()),
                Some(false) => {
                    if let Some(specified) = pending_specified.take() {
                        push_unique(&mut out, FodHashMismatch {
                            specified,
                            got: candidate.to_string(),
                            drv_path: drv_path.clone(),
                        });
                    }
                }
                None => {}
            }
        }
        if out.len() >= MAX_MISMATCHES {
            break;
        }
    }
    out
}

/// Atomically rewrite every mismatched hash literal in `source_file` (`.ncl` / `.nix`).
///
/// For each mismatch, every quoted literal that decodes to the *specified* digest (in any
/// encoding: SRI, `algo:nix32`, `algo:hex`, `algo:base64`, or a bare digest) is replaced by the
/// *got* hash re-encoded in the literal's original style. When the specified hash is the
/// all-zero placeholder (`lib.fakeHash`, `hash = ""`) and no literal matches, a single
/// unambiguous placeholder is replaced by the SRI form of the got hash. All other bytes
/// (formatting, comments, ordering) are preserved; the file is only touched when at least one
/// edit applies, via temp-file + `rename`.
pub fn apply_fod_hash_fixes(source_file: &Path, mismatches: &[FodHashMismatch]) -> Result<FixHashesReport, RunError> {
    let original = read_source_file(source_file)?;
    let literals = scan_quoted_literals(&original);

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut unresolved = Vec::new();

    for mismatch in mismatches.iter().take(MAX_MISMATCHES) {
        let Some(specified) = parse_hash_literal(&mismatch.specified, None) else {
            unresolved.push(mismatch.clone());
            continue;
        };
        let Some(got) = parse_hash_literal(&mismatch.got, Some(specified.algo())) else {
            unresolved.push(mismatch.clone());
            continue;
        };
        if got.algo() != specified.algo() {
            unresolved.push(mismatch.clone());
            continue;
        }

        let mut matched = false;
        for literal in &literals {
            let text = &original[literal.start..literal.end];
            let Some(style) = detect_literal_style(text, specified.algo()) else {
                continue;
            };
            let Some(parsed) = parse_hash_literal(text, Some(specified.algo())) else {
                continue;
            };
            if parsed != specified || overlaps(&replacements, literal.start, literal.end) {
                continue;
            }
            replacements.push((literal.start, literal.end, encode_hash_in_style(&got, style)));
            matched = true;
        }

        if !matched && specified.digest_as_bytes().iter().all(|&b| b == 0) {
            let placeholders = find_fake_hash_placeholders(&original, &literals);
            let fresh: Vec<_> = placeholders
                .into_iter()
                .filter(|(start, end, _)| !overlaps(&replacements, *start, *end))
                .collect();
            if let [(start, end, quoted)] = fresh.as_slice() {
                let sri = got.to_sri_string();
                let new_text = if *quoted { sri } else { format!("\"{sri}\"") };
                replacements.push((*start, *end, new_text));
                matched = true;
            }
        }

        if !matched {
            unresolved.push(mismatch.clone());
        }
    }

    replacements.sort_by_key(|(start, _, _)| *start);
    let mut edits = Vec::with_capacity(replacements.len());
    let mut rewritten = String::with_capacity(original.len().saturating_add(64));
    let mut cursor = 0usize;
    for (start, end, new_text) in &replacements {
        let (line, column) = line_col_at(&original, *start);
        edits.push(FixHashEdit {
            line,
            column,
            old: original[*start..*end].to_string(),
            new: new_text.clone(),
        });
        rewritten.push_str(&original[cursor..*start]);
        rewritten.push_str(new_text);
        cursor = *end;
    }
    rewritten.push_str(&original[cursor..]);

    let did_rewrite = !edits.is_empty() && rewritten != original;
    if did_rewrite {
        write_atomically_preserving_mode(source_file, rewritten.as_bytes())?;
    }

    Ok(FixHashesReport {
        schema: FIX_HASHES_REPORT_SCHEMA.to_string(),
        source_file: source_file.to_path_buf(),
        edits,
        unresolved,
        rewritten: did_rewrite,
    })
}

/// Locate the first quoted literal in `source_file` matching `mismatch.specified`, returning a
/// [`ProvenanceSpan`] with a `--fix-hashes` hint (for diagnostics before any rewrite).
pub fn locate_fod_hash_mismatch(source_file: &Path, mismatch: &FodHashMismatch) -> Option<ProvenanceSpan> {
    let source = read_source_file(source_file).ok()?;
    let specified = parse_hash_literal(&mismatch.specified, None)?;
    let literal = scan_quoted_literals(&source).into_iter().find(|lit| {
        let text = &source[lit.start..lit.end];
        detect_literal_style(text, specified.algo()).is_some()
            && parse_hash_literal(text, Some(specified.algo())).as_ref() == Some(&specified)
    })?;
    let (line, column) = line_col_at(&source, literal.start);
    Some(ProvenanceSpan {
        source_file: source_file.to_path_buf(),
        line,
        column,
        snippet: line_snippet(&source, line),
        fix_hint: Some(format!(
            "hash mismatch: got {}; run `mantle build --fix-hashes` to rewrite it",
            mismatch.got
        )),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteralStyle {
    Sri,
    PrefixedNix32,
    PrefixedHex,
    PrefixedBase64,
    BareNix32,
    BareHex,
    BareBase64,
}

#[derive(Debug, Clone, Copy)]
struct QuotedLiteral {
    /// Byte offset of the first content byte (after the opening quote).
    start: usize,
    /// Byte offset one past the last content byte (at the closing quote).
    end: usize,
}

fn parse_algo(name: &str) -> Option<HashAlgo> {
    match name {
        "md5" => Some(HashAlgo::Md5),
        "sha1" => Some(HashAlgo::Sha1),
        "sha256" => Some(HashAlgo::Sha256),
        "sha512" => Some(HashAlgo::Sha512),
        "blake3" => Some(HashAlgo::Blake3),
        _ => None,
    }
}

/// Parse any supported hash literal. Bare digests need `want_algo`.
fn parse_hash_literal(raw: &str, want_algo: Option<HashAlgo>) -> Option<NixHash> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 256 {
        return None;
    }
    if let Some((algo_name, digest)) = raw.split_once(':') {
        let algo = parse_algo(algo_name)?;
        if want_algo.is_some_and(|want| want != algo) {
            return None;
        }
        return decode_bare_digest(digest, algo);
    }
    if let Some((algo_name, _)) = raw.split_once('-')
        && let Some(algo) = parse_algo(algo_name)
    {
        if want_algo.is_some_and(|want| want != algo) {
            return None;
        }
        return NixHash::from_sri(raw).ok();
    }
    decode_bare_digest(raw, want_algo?)
}

fn decode_bare_digest(digest: &str, algo: HashAlgo) -> Option<NixHash> {
    let len = algo.digest_length();
    let bytes = digest.as_bytes();
    let decoded = if bytes.len() == HEXLOWER.encode_len(len) {
        HEXLOWER.decode(digest.to_ascii_lowercase().as_bytes()).ok()?
    } else if bytes.len() == nixbase32::encode_len(len) {
        nixbase32::decode(bytes).ok()?
    } else if bytes.len() == BASE64.encode_len(len) {
        BASE64.decode(bytes).ok()?
    } else {
        return None;
    };
    NixHash::from_algo_and_digest(algo, &decoded).ok()
}

fn detect_literal_style(text: &str, algo: HashAlgo) -> Option<LiteralStyle> {
    let len = algo.digest_length();
    let classify = |digest: &str, prefixed: bool| -> Option<LiteralStyle> {
        let n = digest.len();
        let style = if n == HEXLOWER.encode_len(len) {
            if prefixed { LiteralStyle::PrefixedHex } else { LiteralStyle::BareHex }
        } else if n == nixbase32::encode_len(len) {
            if prefixed { LiteralStyle::PrefixedNix32 } else { LiteralStyle::BareNix32 }
        } else if n == BASE64.encode_len(len) {
            if prefixed { LiteralStyle::PrefixedBase64 } else { LiteralStyle::BareBase64 }
        } else {
            return None;
        };
        Some(style)
    };
    if let Some((algo_name, digest)) = text.split_once(':') {
        return (parse_algo(algo_name)? == algo).then_some(()).and_then(|()| classify(digest, true));
    }
    if let Some((algo_name, _)) = text.split_once('-')
        && parse_algo(algo_name).is_some()
    {
        return Some(LiteralStyle::Sri);
    }
    classify(text, false)
}

fn encode_hash_in_style(hash: &NixHash, style: LiteralStyle) -> String {
    let algo = hash.algo();
    let digest = hash.digest_as_bytes();
    match style {
        LiteralStyle::Sri => hash.to_sri_string(),
        LiteralStyle::PrefixedNix32 => format!("{algo}:{}", nixbase32::encode(digest)),
        LiteralStyle::PrefixedHex => format!("{algo}:{}", HEXLOWER.encode(digest)),
        LiteralStyle::PrefixedBase64 => format!("{algo}:{}", BASE64.encode(digest)),
        LiteralStyle::BareNix32 => nixbase32::encode(digest),
        LiteralStyle::BareHex => HEXLOWER.encode(digest),
        LiteralStyle::BareBase64 => BASE64.encode(digest),
    }
}

/// Lex `"..."` string literals line by line (handling `\"` escapes and skipping `#` line
/// comments outside strings). Multi-line strings are ignored: hash literals are single-line.
fn scan_quoted_literals(source: &str) -> Vec<QuotedLiteral> {
    let mut out = Vec::new();
    let mut line_start = 0usize;
    for line in source.split_inclusive('\n') {
        let bytes = line.as_bytes();
        let mut idx = 0usize;
        let mut open: Option<usize> = None;
        while idx < bytes.len() {
            let byte = bytes[idx];
            match (open, byte) {
                (None, b'#') => break,
                (None, b'"') => open = Some(idx + 1),
                (Some(_), b'\\') => idx += 1,
                (Some(start), b'"') => {
                    out.push(QuotedLiteral {
                        start: line_start + start,
                        end: line_start + idx,
                    });
                    open = None;
                }
                _ => {}
            }
            idx += 1;
        }
        line_start += line.len();
    }
    out
}

/// Find `lib.fakeHash`-style identifiers and empty `""` strings assigned to hash attributes.
/// Returns `(start, end, is_inside_quotes)` spans.
fn find_fake_hash_placeholders(source: &str, literals: &[QuotedLiteral]) -> Vec<(usize, usize, bool)> {
    let mut out = Vec::new();
    for literal in literals {
        if literal.start == literal.end && assigned_attr_is_hash(source, literal.start.saturating_sub(1)) {
            // Replace the empty content between the quotes.
            out.push((literal.start, literal.end, true));
        }
    }
    let in_literal = |pos: usize| literals.iter().any(|l| pos >= l.start && pos < l.end);
    let mut seen_starts = BTreeSet::new();
    for ident in FAKE_HASH_IDENTIFIERS {
        let mut search_from = 0usize;
        while let Some(rel) = source[search_from..].find(ident) {
            let start = search_from + rel;
            let end = start + ident.len();
            search_from = end;
            let before_ok = start == 0
                || !source.as_bytes()[start - 1].is_ascii_alphanumeric() && source.as_bytes()[start - 1] != b'.';
            let after_ok = source.as_bytes().get(end).is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
            if !before_ok || !after_ok || in_literal(start) || is_in_line_comment(source, start) {
                continue;
            }
            if out.iter().any(|(s, e, _)| start < *e && *s < end) || !seen_starts.insert(start) {
                continue;
            }
            out.push((start, end, false));
        }
    }
    out.sort_by_key(|(start, _, _)| *start);
    out
}

fn assigned_attr_is_hash(source: &str, quote_pos: usize) -> bool {
    let line_start = source[..quote_pos].rfind('\n').map_or(0, |idx| idx + 1);
    let prefix = source[line_start..quote_pos].trim_end();
    let Some(before_eq) = prefix.strip_suffix('=') else {
        return false;
    };
    let name = before_eq.trim_end().rsplit(|c: char| c.is_whitespace() || c == '{' || c == ';' || c == ',').next();
    name.is_some_and(|n| HASH_ATTR_NAMES.contains(&n))
}

fn is_in_line_comment(source: &str, pos: usize) -> bool {
    let line_start = source[..pos].rfind('\n').map_or(0, |idx| idx + 1);
    let mut in_string = false;
    let mut escaped = false;
    for byte in source[line_start..pos].bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'#' if !in_string => return true,
            _ => {}
        }
    }
    false
}

fn overlaps(replacements: &[(usize, usize, String)], start: usize, end: usize) -> bool {
    replacements
        .iter()
        .any(|(s, e, _)| (start < *e && *s < end) || (start == end && start == *s))
}

fn push_unique(out: &mut Vec<FodHashMismatch>, mismatch: FodHashMismatch) {
    if !out.iter().any(|m| m.specified == mismatch.specified && m.got == mismatch.got) {
        out.push(mismatch);
    }
}

fn extract_quoted_after(line: &str, marker: &str) -> Option<String> {
    let start = line.find(marker)? + marker.len();
    let end = line[start..].find('\'')? + start;
    Some(line[start..end].to_string())
}

/// Legacy Nix: `output path '<p>' has r:sha256 hash '<got>' when '<specified>' was expected`.
fn parse_legacy_output_path_mismatch(line: &str) -> Option<FodHashMismatch> {
    let has_idx = line.find(" has ")?;
    let when_idx = line.find(" when '")?;
    if !line.contains("was expected") || when_idx < has_idx {
        return None;
    }
    let algo_part = line[has_idx + 5..].split_whitespace().next()?;
    let algo_name = algo_part.rsplit(':').next()?;
    let algo = parse_algo(algo_name)?;
    let got_raw = extract_quoted_after(&line[has_idx..], "hash '")?;
    let specified_raw = extract_quoted_after(&line[when_idx..], " when '")?;
    let qualify = |raw: &str| -> Option<String> {
        if parse_hash_literal(raw, None).is_some() {
            Some(raw.to_string())
        } else {
            parse_hash_literal(raw, Some(algo)).map(|_| format!("{algo}:{raw}"))
        }
    };
    Some(FodHashMismatch {
        specified: qualify(&specified_raw)?,
        got: qualify(&got_raw)?,
        drv_path: None,
    })
}

// ---------------------------------------------------------------------------
// migrate-flake
// ---------------------------------------------------------------------------

/// Convert a resolved `flake.nix` / `devenv.nix` [`FlakeDevShellLock`] into a self-contained,
/// zero-Nix `crunch.ncl` at `out_path` (relative paths resolve against `project_dir`).
///
/// The generated file keeps every env var, pinned store path, `PATH` entry (in order), and
/// `shellHook`, with provenance comments naming the source flake/devenv, lock schema,
/// `flake.lock` BLAKE3, and source derivation. An existing file is never overwritten unless
/// `force` is set. Written atomically.
pub fn migrate_devshell_to_crunch_ncl(
    project_dir: &Path,
    lock: &FlakeDevShellLock,
    out_path: &Path,
    force: bool,
) -> Result<PathBuf, RunError> {
    let target = if out_path.is_absolute() {
        out_path.to_path_buf()
    } else {
        project_dir.join(out_path)
    };
    if target.exists() && !force {
        return Err(RunError::Internal(format!(
            "refusing to overwrite existing '{}' (pass --force to replace it)",
            target.display()
        )));
    }
    if lock.name.trim().is_empty() {
        return Err(RunError::Eval("devShell lock has an empty devShell name".to_string()));
    }

    let source_kind = ["flake.nix", "devenv.nix", "devenv.yaml", "shell.nix"]
        .into_iter()
        .find(|name| project_dir.join(name).is_file())
        .unwrap_or("flake devShell lock");

    let mut header = String::new();
    header.push_str("# crunch.ncl generated by `mantle migrate-flake` -- zero-Nix devShell\n");
    header.push_str(&format!("# Migrated from: {}\n", sanitize_comment(source_kind)));
    header.push_str(&format!(
        "# Lock provenance: schema={} devShell={} system={}\n",
        sanitize_comment(&lock.schema),
        sanitize_comment(&lock.name),
        sanitize_comment(&lock.system)
    ));
    if let Some(ref digest) = lock.flake_lock_blake3 {
        header.push_str(&format!("# flake.lock blake3: {}\n", sanitize_comment(digest)));
    }
    if let Some(ref drv) = lock.drv_path {
        header.push_str(&format!("# Source derivation: {}\n", sanitize_comment(drv)));
    }
    header.push_str(&format!(
        "# Pinned store paths: {} | env vars: {} | PATH entries (in order): {} | shellHook: {}\n",
        lock.store_paths.len(),
        lock.sidecar.env.len(),
        lock.sidecar.path_entries.len(),
        if lock.sidecar.hook.is_some() { "yes" } else { "no" }
    ));
    for (idx, entry) in lock.sidecar.path_entries.iter().enumerate() {
        header.push_str(&format!("#   PATH[{idx}] = {}\n", sanitize_comment(&entry.to_string_lossy())));
    }
    header.push_str("# Enter with `mantle shell`; regenerate with `mantle migrate-flake --force`.\n\n");

    let body = crate::flake_devshell_bridge::render_crunch_devshell_ncl(lock);
    let mut content = header;
    content.push_str(&body);
    if !content.ends_with('\n') {
        content.push('\n');
    }

    write_atomically_preserving_mode(&target, content.as_bytes())?;
    Ok(target)
}

fn sanitize_comment(value: &str) -> String {
    value.replace(['\n', '\r'], " ")
}

// ---------------------------------------------------------------------------
// Source-provenance errors
// ---------------------------------------------------------------------------

/// Source location attached to a build / evaluation failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceSpan {
    /// Source file (`crunch.ncl`, `flake.nix`, ...).
    pub source_file: PathBuf,
    /// 1-based line.
    pub line: usize,
    /// 1-based column (characters).
    pub column: usize,
    /// The source line at `line` (trimmed of its newline, bounded).
    pub snippet: Option<String>,
    /// Actionable hint (e.g. "run `mantle build --fix-hashes`").
    pub fix_hint: Option<String>,
}

impl ProvenanceSpan {
    /// Build a span, reading the snippet for `line` from `source_file` when readable.
    pub fn from_source(source_file: &Path, line: usize, column: usize, fix_hint: Option<String>) -> Self {
        let snippet = read_source_file(source_file)
            .ok()
            .and_then(|source| line_snippet(&source, line));
        Self {
            source_file: source_file.to_path_buf(),
            line: line.max(1),
            column: column.max(1),
            snippet,
            fix_hint,
        }
    }
}

/// Output format for [`format_provenance_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceFormat {
    /// rustc-style multi-line diagnostic.
    Human,
    /// Single-line stable JSON (`mantle-provenance-error-v1`).
    Json,
}

#[derive(Serialize)]
struct ProvenanceErrorDoc<'a> {
    schema: &'static str,
    kind: &'a str,
    message: &'a str,
    spans: &'a [ProvenanceSpan],
}

/// Render a build/eval failure with its source provenance.
///
/// Human form:
/// ```text
/// error[build]: hash mismatch in fixed-output derivation
///   --> crunch.ncl:12:15
///    |
/// 12 |   hash = "sha256-AAAA...",
///    |               ^
///    = help: run `mantle build --fix-hashes`
/// ```
/// JSON form: `{"schema":"mantle-provenance-error-v1","kind":..,"message":..,"spans":[..]}`.
pub fn format_provenance_error(kind: &str, message: &str, spans: &[ProvenanceSpan], format: ProvenanceFormat) -> String {
    match format {
        ProvenanceFormat::Json => serde_json::to_string(&ProvenanceErrorDoc {
            schema: PROVENANCE_ERROR_SCHEMA,
            kind,
            message,
            spans,
        })
        .unwrap_or_else(|err| format!("{{\"schema\":\"{PROVENANCE_ERROR_SCHEMA}\",\"serialization_error\":\"{err}\"}}")),
        ProvenanceFormat::Human => {
            let mut out = format!("error[{kind}]: {message}\n");
            for span in spans {
                let line_label = span.line.to_string();
                let gutter = " ".repeat(line_label.len());
                out.push_str(&format!(
                    "{gutter}--> {}:{}:{}\n",
                    span.source_file.display(),
                    span.line,
                    span.column
                ));
                if let Some(ref snippet) = span.snippet {
                    out.push_str(&format!("{gutter} |\n"));
                    out.push_str(&format!("{line_label} | {snippet}\n"));
                    let caret_pad = " ".repeat(span.column.saturating_sub(1));
                    out.push_str(&format!("{gutter} | {caret_pad}^\n"));
                }
                if let Some(ref hint) = span.fix_hint {
                    out.push_str(&format!("{gutter} = help: {hint}\n"));
                }
            }
            out
        }
    }
}

/// Convert `--fix-hashes` edits into provenance spans (for reporting what was rewritten).
pub fn provenance_spans_for_fix_report(report: &FixHashesReport) -> Vec<ProvenanceSpan> {
    report
        .edits
        .iter()
        .map(|edit| {
            ProvenanceSpan::from_source(
                &report.source_file,
                edit.line,
                edit.column,
                Some(format!("rewrote `{}` -> `{}`", edit.old, edit.new)),
            )
        })
        .collect()
}

fn line_snippet(source: &str, line: usize) -> Option<String> {
    let text = source.lines().nth(line.checked_sub(1)?)?;
    let mut snippet = text.trim_end_matches('\r').to_string();
    if snippet.len() > MAX_SNIPPET_BYTES {
        let mut cut = MAX_SNIPPET_BYTES;
        while !snippet.is_char_boundary(cut) {
            cut -= 1;
        }
        snippet.truncate(cut);
        snippet.push('…');
    }
    Some(snippet)
}

fn line_col_at(source: &str, byte_offset: usize) -> (usize, usize) {
    let before = &source[..byte_offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |idx| idx + 1);
    let column = source[line_start..byte_offset].chars().count() + 1;
    (line, column)
}

// ---------------------------------------------------------------------------
// user-store P2P / binary cache publish
// ---------------------------------------------------------------------------

/// Export user-store `paths` (absolute logical `<store_prefix>/<hash>-<name>` paths) plus every
/// transitive reference that also lives in the user store into `cache_dir` as a flat Nix binary
/// cache (`nix-cache-info`, `<hash>.narinfo`, `nar/<filehash>.nar.zst`, `<hash>.ls`), optionally
/// signing each `.narinfo` with the Nix-format secret key at `signing_key`
/// (`<name>:<base64 secret+public>`), so LAN peers can substitute them.
///
/// The user-store `crunch_store` state is opened through
/// [`crate::nixpkgs_adhoc::run_with_store_handle_blocking`], so the `redb` databases are
/// closed cleanly before returning. Returns the number of store paths present in `cache_dir`
/// for this request (newly uploaded + already present). Idempotent.
pub fn publish_user_store_paths_to_cache_dir(
    user_store: &Path,
    paths: &[String],
    cache_dir: &Path,
    signing_key: Option<&Path>,
) -> Result<usize, RunError> {
    if paths.is_empty() {
        return Ok(0);
    }
    if paths.len() > MAX_PUBLISH_PATHS {
        return Err(RunError::Internal(format!(
            "refusing to publish {} paths (limit {MAX_PUBLISH_PATHS})",
            paths.len()
        )));
    }
    if !user_store.is_dir() {
        return Err(RunError::Internal(format!(
            "user store '{}' does not exist",
            user_store.display()
        )));
    }

    let mut store_prefix: Option<String> = None;
    let mut roots = Vec::with_capacity(paths.len());
    for raw in paths {
        let path = Path::new(raw.trim());
        let (Some(parent), Some(_)) = (path.parent(), path.file_name()) else {
            return Err(RunError::Eval(format!("invalid store path '{raw}'")));
        };
        let prefix = parent.to_string_lossy().trim_end_matches('/').to_string();
        if !path.is_absolute() || prefix.is_empty() {
            return Err(RunError::Eval(format!(
                "store path '{raw}' must be an absolute <store_prefix>/<hash>-<name> path"
            )));
        }
        match store_prefix {
            Some(ref existing) if *existing != prefix => {
                return Err(RunError::Eval(format!(
                    "store paths span multiple store prefixes ('{existing}' and '{prefix}')"
                )));
            }
            Some(_) => {}
            None => store_prefix = Some(prefix.clone()),
        }
        let store_path =
            nix_compat::store_path::StorePath::<String>::from_absolute_path_with_prefix(raw.trim().as_bytes(), &prefix)
                .map_err(|err| RunError::Eval(format!("invalid store path '{raw}': {err}")))?;
        roots.push(store_path);
    }
    let store_prefix = store_prefix.unwrap_or_else(|| "/nix/store".to_string());

    let state_dir = crate::nixpkgs_adhoc::user_store_state_dir(&store_prefix, user_store);
    if !state_dir.join("pathinfo.redb").is_file() {
        return Err(RunError::Internal(format!(
            "user store '{}' has no crunch_store state at '{}' (materialise paths with `mantle run`/`mantle shell -p` first)",
            user_store.display(),
            state_dir.display()
        )));
    }

    let parsed_key = match signing_key {
        Some(key_path) => Some(load_nix_signing_key(key_path)?),
        None => None,
    };

    fs::create_dir_all(cache_dir)
        .map_err(|err| RunError::Internal(format!("creating cache dir '{}': {err}", cache_dir.display())))?;

    let config = crunch_store::StoreConfig::new(
        crunch_store::StoreBackend::Snix,
        state_dir,
        user_store.to_path_buf(),
        store_prefix,
    );
    let cache_dir_owned = cache_dir.to_path_buf();
    crate::nixpkgs_adhoc::run_with_store_handle_blocking(config, move |handle| async move {
        use snix_store::pathinfoservice::PathInfoService;

        let pathinfo = handle.pathinfo_service();
        let mut infos = Vec::new();
        let mut missing = Vec::new();
        let mut visited: BTreeSet<[u8; 20]> = BTreeSet::new();
        let mut queue: VecDeque<(nix_compat::store_path::StorePath<String>, bool)> =
            roots.into_iter().map(|sp| (sp, true)).collect();
        while let Some((sp, is_root)) = queue.pop_front() {
            if visited.len() >= MAX_PUBLISH_PATHS || !visited.insert(*sp.digest()) {
                continue;
            }
            match pathinfo
                .get(*sp.digest())
                .await
                .map_err(|err| RunError::Internal(format!("reading path info for '{sp}': {err}")))?
            {
                Some(info) => {
                    for reference in &info.references {
                        queue.push_back((reference.clone(), false));
                    }
                    infos.push(info);
                }
                None if is_root => missing.push(sp.to_string()),
                None => {}
            }
        }
        drop(pathinfo);
        if !missing.is_empty() {
            return Err(RunError::Internal(format!(
                "store path(s) not present in the user store: {}",
                missing.join(", ")
            )));
        }

        let options = crunch_store::HttpPushOptions {
            trust_unsigned: true,
            compression: crunch_store::PushCompression::Zstd {
                level: PUBLISH_ZSTD_LEVEL,
            },
            emit_listings: true,
            signing_key: parsed_key,
            ..crunch_store::HttpPushOptions::default()
        };
        let summary = crunch_store::export_paths_to_cache_dir_with_options(&handle, &infos, &cache_dir_owned, &options)
            .await
            .map_err(|err| RunError::Build(format!("publishing user-store paths: {err}")))?;
        let published = usize::try_from(summary.uploaded.saturating_add(summary.skipped_present)).unwrap_or(usize::MAX);
        Ok(published)
    })
}

fn load_nix_signing_key(
    key_path: &Path,
) -> Result<nix_compat::narinfo::SigningKey<ed25519_dalek::SigningKey>, RunError> {
    let raw = zeroize::Zeroizing::new(
        fs::read_to_string(key_path)
            .map_err(|err| RunError::Internal(format!("reading signing key '{}': {err}", key_path.display())))?,
    );
    let (signing, _verifying) = nix_compat::narinfo::parse_keypair(raw.trim())
        .map_err(|err| RunError::Internal(format!("parsing signing key '{}': {err}", key_path.display())))?;
    Ok(signing)
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

fn read_source_file(path: &Path) -> Result<String, RunError> {
    let meta = fs::metadata(path).map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;
    if meta.len() > MAX_SOURCE_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "source file '{}' exceeds {MAX_SOURCE_FILE_BYTES} bytes",
            path.display()
        )));
    }
    fs::read_to_string(path).map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))
}

fn write_atomically_preserving_mode(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating directory '{}': {err}", parent.display())))?;
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let mut temp = tempfile::Builder::new()
        .prefix(".mantle-ux-")
        .tempfile_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temp file in '{}': {err}", parent.display())))?;
    temp.as_file_mut()
        .write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", path.display())))?;
    if let Some(perms) = existing_perms {
        fs::set_permissions(temp.path(), perms)
            .map_err(|err| RunError::Internal(format!("preserving permissions on '{}': {err}", path.display())))?;
    }
    temp.persist(path)
        .map_err(|err| RunError::Internal(format!("atomically persisting '{}': {}", path.display(), err.error)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::process::Command;

    use crunch_shell::ShellSidecar;

    use super::*;

    fn sha256_of(data: &[u8]) -> NixHash {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(data).into();
        NixHash::Sha256(digest)
    }

    #[test]
    fn parses_modern_legacy_and_inline_mismatch_logs() {
        let a = sha256_of(b"a");
        let b = sha256_of(b"b");
        let c = sha256_of(b"c");
        let d = sha256_of(b"d");
        let log = format!(
            "building '/nix/store/x-src.drv'...\n\
             error: hash mismatch in fixed-output derivation '/nix/store/abc-src.drv':\n\
             \x20        specified: {}\n\
             \x20           got:    {}\n\
             expected: {}, got: {}\n\
             output path '/nix/store/zzz-foo' has r:sha256 hash '{}' when '{}' was expected\n\
             output path '/nix/store/zzz-foo' has r:sha256 hash '{}' when '{}' was expected\n\
             noise: sha256-notahash got: nothing\n",
            a.to_sri_string(),
            b.to_sri_string(),
            a.to_nix_nixbase32(),
            b.to_nix_nixbase32(),
            nixbase32::encode(d.digest_as_bytes()),
            nixbase32::encode(c.digest_as_bytes()),
            nixbase32::encode(d.digest_as_bytes()),
            nixbase32::encode(c.digest_as_bytes()),
        );
        let parsed = parse_fod_hash_mismatches(&log);
        assert_eq!(parsed.len(), 3, "{parsed:#?}");
        assert_eq!(parsed[0].specified, a.to_sri_string());
        assert_eq!(parsed[0].got, b.to_sri_string());
        assert_eq!(parsed[0].drv_path.as_deref(), Some("/nix/store/abc-src.drv"));
        assert_eq!(parsed[1].specified, a.to_nix_nixbase32());
        assert_eq!(parsed[1].got, b.to_nix_nixbase32());
        assert_eq!(parsed[2].specified, c.to_nix_nixbase32());
        assert_eq!(parsed[2].got, d.to_nix_nixbase32());

        // sha512 / blake3 SRI and wanted:/got: on one line.
        let s512a = NixHash::Sha512(Box::new([1u8; 64]));
        let s512b = NixHash::Sha512(Box::new([2u8; 64]));
        let b3a = NixHash::Blake3([3u8; 32]);
        let b3b = NixHash::Blake3([4u8; 32]);
        let log2 = format!(
            "wanted: {} got: {}\nspecified: {}\ngot: {}\n",
            s512a.to_sri_string(),
            s512b.to_sri_string(),
            b3a.to_sri_string(),
            b3b.to_sri_string()
        );
        let parsed2 = parse_fod_hash_mismatches(&log2);
        assert_eq!(parsed2.len(), 2);
        assert_eq!(parsed2[0].got, s512b.to_sri_string());
        assert_eq!(parsed2[1].specified, b3a.to_sri_string());
    }

    #[test]
    fn fix_hashes_rewrites_ncl_preserving_formatting_and_style() {
        let tmp = tempfile::tempdir().unwrap();
        let old = sha256_of(b"old");
        let new = sha256_of(b"new");
        let other = sha256_of(b"other");
        let ncl = tmp.path().join("crunch.ncl");
        let original = format!(
            "# top comment {old_sri}\n\
             {{\n\
             \x20 src = {{\n\
             \x20   url = \"https://example.org/src.tar.gz\",\n\
             \x20   hash = \"{old_sri}\", # keep this comment\n\
             \x20 }},\n\
             \x20 legacy = {{ sha256 = \"{old_nix32}\" }},\n\
             \x20 colon = \"{old_colon}\",\n\
             \x20 hex = \"{old_hex}\",\n\
             \x20 untouched = \"{other_sri}\",\n\
             }}\n",
            old_sri = old.to_sri_string(),
            old_nix32 = nixbase32::encode(old.digest_as_bytes()),
            old_colon = old.to_nix_nixbase32(),
            old_hex = HEXLOWER.encode(old.digest_as_bytes()),
            other_sri = other.to_sri_string(),
        );
        fs::write(&ncl, &original).unwrap();

        let mismatch = FodHashMismatch {
            specified: old.to_sri_string(),
            got: new.to_nix_nixbase32(),
            drv_path: None,
        };
        let report = apply_fod_hash_fixes(&ncl, std::slice::from_ref(&mismatch)).unwrap();
        assert!(report.rewritten);
        assert!(report.unresolved.is_empty());
        assert_eq!(report.edits.len(), 4, "{:#?}", report.edits);
        assert_eq!(report.edits[0].line, 5);
        assert_eq!(report.edits[0].column, 13);
        assert_eq!(report.edits[0].new, new.to_sri_string());

        let rewritten = fs::read_to_string(&ncl).unwrap();
        let expected = original
            .replacen(
                &format!("hash = \"{}\"", old.to_sri_string()),
                &format!("hash = \"{}\"", new.to_sri_string()),
                1,
            )
            .replace(&nixbase32::encode(old.digest_as_bytes()), &nixbase32::encode(new.digest_as_bytes()))
            .replace(&HEXLOWER.encode(old.digest_as_bytes()), &HEXLOWER.encode(new.digest_as_bytes()));
        assert_eq!(rewritten, expected);
        assert!(rewritten.starts_with(&format!("# top comment {}", old.to_sri_string())), "comments untouched");
        assert!(rewritten.contains("# keep this comment"));
        assert!(rewritten.contains(&other.to_sri_string()));

        // Idempotent: a second run finds nothing to rewrite and leaves the file alone.
        let again = apply_fod_hash_fixes(&ncl, &[mismatch.clone()]).unwrap();
        assert!(!again.rewritten);
        assert_eq!(again.unresolved, vec![mismatch]);
        assert_eq!(fs::read_to_string(&ncl).unwrap(), rewritten);

        if let Ok(out) = Command::new("nickel").arg("typecheck").arg(&ncl).output() {
            assert!(out.status.success(), "nickel typecheck: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn fix_hashes_rewrites_nix_and_fake_hash_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let got = sha256_of(b"fetched");
        let zero = NixHash::Sha256([0u8; 32]);
        let nix = tmp.path().join("default.nix");
        fs::write(
            &nix,
            "{ lib, fetchurl }:\nfetchurl {\n  url = \"https://e.org/x\";\n  # hash = lib.fakeHash; (comment)\n  hash = lib.fakeHash;\n}\n",
        )
        .unwrap();
        let mismatch = FodHashMismatch {
            specified: zero.to_sri_string(),
            got: got.to_sri_string(),
            drv_path: None,
        };
        let report = apply_fod_hash_fixes(&nix, &[mismatch.clone()]).unwrap();
        assert!(report.rewritten, "{report:#?}");
        assert_eq!(report.edits.len(), 1);
        assert_eq!(report.edits[0].line, 5);
        assert_eq!(report.edits[0].old, "lib.fakeHash");
        let text = fs::read_to_string(&nix).unwrap();
        assert!(text.contains(&format!("  hash = \"{}\";\n", got.to_sri_string())));
        assert!(text.contains("# hash = lib.fakeHash; (comment)"));

        // Empty-string placeholder in Nickel.
        let ncl = tmp.path().join("pkg.ncl");
        fs::write(&ncl, "{\n  hash = \"\",\n  name = \"\",\n}\n").unwrap();
        let report = apply_fod_hash_fixes(&ncl, &[mismatch.clone()]).unwrap();
        assert_eq!(report.edits.len(), 1);
        assert_eq!(
            fs::read_to_string(&ncl).unwrap(),
            format!("{{\n  hash = \"{}\",\n  name = \"\",\n}}\n", got.to_sri_string())
        );

        // Ambiguous placeholders are left alone and reported unresolved.
        let ambiguous = tmp.path().join("two.nix");
        let body = "{ a = { hash = lib.fakeHash; }; b = { hash = lib.fakeHash; }; }\n";
        fs::write(&ambiguous, body).unwrap();
        let report = apply_fod_hash_fixes(&ambiguous, &[mismatch.clone()]).unwrap();
        assert!(!report.rewritten);
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(fs::read_to_string(&ambiguous).unwrap(), body);

        // Algorithm mismatches are rejected.
        let bad = FodHashMismatch {
            specified: zero.to_sri_string(),
            got: NixHash::Sha512(Box::new([9u8; 64])).to_sri_string(),
            drv_path: None,
        };
        let report = apply_fod_hash_fixes(&ambiguous, &[bad]).unwrap();
        assert_eq!(report.unresolved.len(), 1);
    }

    #[test]
    fn locate_mismatch_and_format_provenance_error_human_and_json() {
        let tmp = tempfile::tempdir().unwrap();
        let old = sha256_of(b"old");
        let file = tmp.path().join("crunch.ncl");
        fs::write(&file, format!("{{\n  src = {{\n    hash = \"{}\",\n  }},\n}}\n", old.to_sri_string())).unwrap();
        let mismatch = FodHashMismatch {
            specified: old.to_sri_string(),
            got: sha256_of(b"new").to_sri_string(),
            drv_path: Some("/nix/store/abc-src.drv".to_string()),
        };
        let span = locate_fod_hash_mismatch(&file, &mismatch).unwrap();
        assert_eq!((span.line, span.column), (3, 13));
        assert_eq!(span.snippet.as_deref(), Some(format!("    hash = \"{}\",", old.to_sri_string()).as_str()));

        let human = format_provenance_error(
            "build",
            "hash mismatch in fixed-output derivation",
            std::slice::from_ref(&span),
            ProvenanceFormat::Human,
        );
        let lines: Vec<&str> = human.lines().collect();
        assert_eq!(lines[0], "error[build]: hash mismatch in fixed-output derivation");
        assert_eq!(lines[1], format!(" --> {}:3:13", file.display()));
        assert_eq!(lines[2], "  |");
        assert_eq!(lines[3], format!("3 |     hash = \"{}\",", old.to_sri_string()));
        assert_eq!(lines[4], format!("  | {}^", " ".repeat(12)));
        assert!(lines[5].starts_with("  = help: hash mismatch: got sha256-"));
        assert!(lines[5].ends_with("run `mantle build --fix-hashes` to rewrite it"));

        let json = format_provenance_error("build", "boom \"quoted\"", &[span.clone()], ProvenanceFormat::Json);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema"], PROVENANCE_ERROR_SCHEMA);
        assert_eq!(value["kind"], "build");
        assert_eq!(value["message"], "boom \"quoted\"");
        assert_eq!(value["spans"][0]["line"], 3);
        assert_eq!(value["spans"][0]["column"], 13);
        assert_eq!(value["spans"][0]["source_file"], file.to_string_lossy().as_ref());
        // Stable field order: schema, kind, message, spans.
        assert!(json.starts_with("{\"schema\":\"mantle-provenance-error-v1\",\"kind\":\"build\""));

        let round_trip: ProvenanceSpan = serde_json::from_value(value["spans"][0].clone()).unwrap();
        assert_eq!(round_trip, span);

        // Spans without snippet / hint render compactly; fix reports convert to spans.
        let bare = ProvenanceSpan::from_source(&tmp.path().join("missing.ncl"), 0, 0, None);
        assert_eq!((bare.line, bare.column, bare.snippet.clone()), (1, 1, None));
        let human = format_provenance_error("eval", "x", &[bare], ProvenanceFormat::Human);
        assert_eq!(human.lines().count(), 2);

        let report = apply_fod_hash_fixes(&file, &[mismatch]).unwrap();
        let spans = provenance_spans_for_fix_report(&report);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].line, 3);
        assert!(spans[0].fix_hint.as_deref().unwrap().starts_with("rewrote `sha256-"));
    }

    fn sample_lock() -> FlakeDevShellLock {
        let mut env = BTreeMap::new();
        env.insert("RUST_LOG".to_string(), "debug".to_string());
        env.insert("QUOTED".to_string(), "a \"b\" %{c}".to_string());
        FlakeDevShellLock {
            schema: "mantle.flake-devshell-lock.v1".to_string(),
            name: "default".to_string(),
            system: "x86_64-linux".to_string(),
            flake_lock_blake3: Some("ab".repeat(32)),
            drv_path: Some("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-devshell.drv".to_string()),
            store_paths: vec![
                "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-ripgrep-14.1.0".to_string(),
                "/nix/store/cccccccccccccccccccccccccccccccc-jq-1.7".to_string(),
            ],
            sidecar: ShellSidecar {
                version: 1,
                env,
                path_entries: vec![
                    PathBuf::from("/nix/store/cccccccccccccccccccccccccccccccc-jq-1.7/bin"),
                    PathBuf::from("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-ripgrep-14.1.0/bin"),
                ],
                hook: Some("echo \"welcome\"\nexport FOO=1".to_string()),
            },
        }
    }

    #[test]
    fn migrate_flake_writes_self_contained_crunch_ncl_and_respects_force() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        let lock = sample_lock();

        let written = migrate_devshell_to_crunch_ncl(tmp.path(), &lock, Path::new("crunch.ncl"), false).unwrap();
        assert_eq!(written, tmp.path().join("crunch.ncl"));
        let text = fs::read_to_string(&written).unwrap();
        assert!(text.starts_with("# crunch.ncl generated by `mantle migrate-flake`"));
        assert!(text.contains("# Migrated from: flake.nix"));
        assert!(text.contains(&format!("# flake.lock blake3: {}", "ab".repeat(32))));
        assert!(text.contains("# Source derivation: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-devshell.drv"));
        assert!(text.contains("RUST_LOG"));
        assert!(text.contains("echo \\\"welcome\\\"\\nexport FOO=1"));
        // PATH ordering preserved (jq before ripgrep).
        let jq_idx = text.find("cccccccccccccccccccccccccccccccc-jq-1.7/bin\"").unwrap();
        let rg_idx = text.find("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-ripgrep-14.1.0/bin\"").unwrap();
        assert!(jq_idx < rg_idx);
        assert!(!text.contains("import "), "must be self-contained");

        // Refuses to overwrite without force; overwrites with force.
        let err = migrate_devshell_to_crunch_ncl(tmp.path(), &lock, Path::new("crunch.ncl"), false).unwrap_err();
        assert!(err.message().contains("refusing to overwrite"));
        let mut changed = lock.clone();
        changed.sidecar.env.insert("NEW_VAR".to_string(), "1".to_string());
        migrate_devshell_to_crunch_ncl(tmp.path(), &changed, Path::new("crunch.ncl"), true).unwrap();
        assert!(fs::read_to_string(&written).unwrap().contains("NEW_VAR"));

        if let Ok(out) = Command::new("nickel").arg("typecheck").arg(&written).output() {
            assert!(out.status.success(), "nickel typecheck: {}", String::from_utf8_lossy(&out.stderr));
            let export = Command::new("nickel").arg("export").arg(&written).output().unwrap();
            assert!(export.status.success(), "nickel export: {}", String::from_utf8_lossy(&export.stderr));
            let value: serde_json::Value = serde_json::from_slice(&export.stdout).unwrap();
            let sidecar: serde_json::Value = serde_json::from_str(
                value["devShells"]["default"]["env"]["MANTLE_SHELL_SIDECAR"].as_str().unwrap(),
            )
            .unwrap();
            assert_eq!(sidecar["env"]["QUOTED"], "a \"b\" %{c}");
            assert_eq!(sidecar["hook"], "echo \"welcome\"\nexport FOO=1");
            assert_eq!(
                sidecar["path_entries"][0],
                "/nix/store/cccccccccccccccccccccccccccccccc-jq-1.7/bin"
            );
            assert_eq!(value["default"]["shell"], "default");
        }
    }

    async fn put_user_store_path(
        handle: &crunch_store::StoreHandle,
        name: &str,
        seed: u8,
        contents: &[u8],
        references: Vec<nix_compat::store_path::StorePath<String>>,
    ) -> nix_compat::store_path::StorePath<String> {
        use snix_castore::Node;
        use snix_castore::blobservice::BlobService;
        use snix_store::path_info::PathInfo;
        use snix_store::pathinfoservice::PathInfoService;
        use tokio::io::AsyncWriteExt;

        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(contents).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = Node::File {
            digest,
            size: contents.len() as u64,
            executable: true,
        };
        let (mut nar_reader, nar_writer) = tokio::io::duplex(64 * 1024);
        let node_clone = node.clone();
        let bs = handle.blob_service();
        let ds = handle.directory_service();
        let task = tokio::spawn(async move { snix_store::nar::write_nar(nar_writer, &node_clone, bs, ds).await });
        let mut nar = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut nar_reader, &mut nar).await.unwrap();
        task.await.unwrap().unwrap();
        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar).into()
        };
        let sp = nix_compat::store_path::StorePath::<String>::from_name_and_digest_fixed(name, [seed; 20]).unwrap();
        handle
            .pathinfo_service()
            .put(PathInfo {
                store_path: sp.clone(),
                node,
                references,
                nar_sha256,
                nar_size: nar.len() as u64,
                signatures: Vec::new(),
                deriver: None,
                ca: None,
            })
            .await
            .unwrap();
        sp
    }

    #[test]
    fn publish_user_store_paths_exports_signed_zstd_cache_with_listings_and_closure() {
        let tmp = tempfile::tempdir().unwrap();
        let user_store = tmp.path().join("user-store");
        fs::create_dir_all(&user_store).unwrap();
        let store_prefix = "/nix/store".to_string();
        let state_dir = crate::nixpkgs_adhoc::user_store_state_dir(&store_prefix, &user_store);
        fs::create_dir_all(&state_dir).unwrap();

        let config = crunch_store::StoreConfig::new(
            crunch_store::StoreBackend::Snix,
            state_dir.clone(),
            user_store.clone(),
            store_prefix.clone(),
        );
        let (root, dep) = crate::nixpkgs_adhoc::run_with_store_handle_blocking(config, |handle| async move {
            let dep = put_user_store_path(&handle, "libdep-1.0", 61, b"dep-bytes", Vec::new()).await;
            let root = put_user_store_path(&handle, "app-1.0", 62, b"#!/bin/sh\necho app\n", vec![dep.clone()]).await;
            Ok((root, dep))
        })
        .unwrap();
        assert!(crate::nixpkgs_adhoc::redb_files_needing_repair(&state_dir).is_empty());

        // Nix-format secret key file: `<name>:<base64(secret || public)>`.
        let secret = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let public = ed25519_dalek::VerifyingKey::from(&secret);
        let mut key_bytes = secret.to_bytes().to_vec();
        key_bytes.extend_from_slice(public.as_bytes());
        let key_file = tmp.path().join("lan-cache.sec");
        fs::write(&key_file, format!("aspen-lan-1:{}\n", BASE64.encode(&key_bytes))).unwrap();
        let verifying = nix_compat::narinfo::VerifyingKey::new("aspen-lan-1".to_string(), public);

        let cache = tmp.path().join("lan-cache");
        let root_abs = root.to_absolute_path_with_prefix(&store_prefix);
        let published =
            publish_user_store_paths_to_cache_dir(&user_store, std::slice::from_ref(&root_abs), &cache, Some(&key_file))
                .unwrap();
        assert_eq!(published, 2, "root + user-store dependency");
        assert!(crate::nixpkgs_adhoc::redb_files_needing_repair(&state_dir).is_empty());

        assert!(cache.join("nix-cache-info").is_file());
        for sp in [&root, &dep] {
            let hash = nixbase32::encode(sp.digest());
            let narinfo_text = fs::read_to_string(cache.join(format!("{hash}.narinfo"))).unwrap();
            assert!(narinfo_text.contains("Compression: zstd"), "{narinfo_text}");
            let narinfo = nix_compat::narinfo::NarInfo::parse(&narinfo_text).unwrap();
            assert!(
                narinfo.signatures.iter().any(|sig| verifying.verify(&narinfo.fingerprint(), sig)),
                "narinfo must carry a valid aspen-lan-1 signature: {narinfo_text}"
            );
            assert!(narinfo.url.ends_with(".nar.zst"));
            assert!(cache.join(narinfo.url).is_file());
            assert!(cache.join(format!("{hash}.ls")).is_file());
        }
        let root_narinfo = fs::read_to_string(cache.join(format!("{}.narinfo", nixbase32::encode(root.digest())))).unwrap();
        assert!(root_narinfo.contains(&format!("References: {dep}")));

        // Idempotent re-publish; unknown paths and bad keys are rejected.
        assert_eq!(
            publish_user_store_paths_to_cache_dir(&user_store, std::slice::from_ref(&root_abs), &cache, None).unwrap(),
            2
        );
        let unknown = format!("/nix/store/{}-ghost-1.0", nixbase32::encode(&[9u8; 20]));
        assert!(publish_user_store_paths_to_cache_dir(&user_store, &[unknown], &cache, None).is_err());
        let bad_key = tmp.path().join("bad.sec");
        fs::write(&bad_key, "not-a-key").unwrap();
        assert!(publish_user_store_paths_to_cache_dir(&user_store, &[root_abs.clone()], &cache, Some(&bad_key)).is_err());
        assert_eq!(publish_user_store_paths_to_cache_dir(&user_store, &[], &cache, None).unwrap(), 0);
        assert!(publish_user_store_paths_to_cache_dir(&user_store, &["relative".to_string()], &cache, None).is_err());
        assert!(crate::nixpkgs_adhoc::redb_files_needing_repair(&state_dir).is_empty());
    }
}
