//! Typed deterministic repository transformations and canonical derivation envelopes.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::DrvcsError;
use crate::tree::MAX_FILE_BYTES;
use crate::tree::MAX_PATH_BYTES;
use crate::tree::MAX_TREE_FILES;
use crate::tree::TreeSnapshot;
use crate::tree::blake3_bytes;
use crate::tree::domain_json_digest;
use crate::tree::path_matches_prefix;
use crate::tree::validate_blake3_digest;
use crate::tree::validate_path_prefix;
use crate::tree::validate_repo_path;

/// Domain separation prefix for canonical transform operation digests.
pub const OP_DIGEST_DOMAIN: &[u8] = b"mantle-drvcs-op-v1\0";

/// Domain separation prefix for canonical transform derivation digests.
pub const DERIVATION_DIGEST_DOMAIN: &[u8] = b"mantle-drvcs-derivation-v1\0";

/// Maximum length in bytes of an identifier or symbol parameter.
pub const MAX_IDENT_BYTES: usize = 256;

/// Maximum length in bytes of a pattern or replacement string parameter.
pub const MAX_PATTERN_BYTES: usize = 4096;

/// Maximum length in bytes of a single-line import statement.
pub const MAX_IMPORT_LINE_BYTES: usize = 1024;

/// Maximum length in bytes of a rule identifier parameter.
pub const MAX_RULE_ID_BYTES: usize = 128;

/// Maximum length in bytes of derivation metadata strings (`derivation_id`, `toolchain_digest`).
pub const MAX_METADATA_BYTES: usize = 256;

/// Maximum number of target paths permitted on a single transform operation.
pub const MAX_TARGET_PATHS: usize = MAX_TREE_FILES;

/// Typed, purely-functional repository tree transformation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransformOp {
    /// Identifier-boundary-aware symbol rename across UTF-8 files beneath `path_prefix`.
    RenameSymbol {
        path_prefix: String,
        from: String,
        to: String,
    },
    /// Deterministic targeted text replacement on validated target paths.
    OctetAutoFix {
        rule_id: String,
        target_paths: Vec<String>,
        pattern: String,
        replacement: String,
    },
    /// Extract a symbol into `target_path` (failing closed on conflicting bytes) and
    /// idempotently insert `import_line` into `source_path`.
    VeinExtract {
        source_path: String,
        target_path: String,
        symbol_name: String,
        extracted_body: Vec<u8>,
        import_line: String,
    },
    /// Identifier-boundary-aware field key migration restricted to `.ncl` files.
    NickelSchemaMigrate {
        target_paths: Vec<String>,
        from_field: String,
        to_field: String,
    },
    /// Explicit content-addressed file creation or replacement.
    RawPatch {
        path: String,
        expected_before_blake3: Option<String>,
        replacement: Vec<u8>,
    },
}

impl TransformOp {
    /// Validate static structural preconditions of this transform operation.
    pub fn validate(&self) -> Result<(), DrvcsError> {
        match self {
            Self::RenameSymbol { path_prefix, from, to } => {
                validate_path_prefix(path_prefix)?;
                validate_unicode_identifier(from, "rename_symbol.from")?;
                validate_unicode_identifier(to, "rename_symbol.to")?;
                Ok(())
            }
            Self::OctetAutoFix {
                rule_id,
                target_paths,
                pattern,
                replacement,
            } => {
                validate_bounded_non_empty(rule_id, MAX_RULE_ID_BYTES, "octet_auto_fix.rule_id")?;
                if pattern.is_empty() {
                    return Err(invalid_op("octet_auto_fix.pattern must not be empty"));
                }
                if pattern.len() > MAX_PATTERN_BYTES {
                    return Err(invalid_op("octet_auto_fix.pattern exceeds MAX_PATTERN_BYTES"));
                }
                if replacement.len() > MAX_PATTERN_BYTES {
                    return Err(invalid_op("octet_auto_fix.replacement exceeds MAX_PATTERN_BYTES"));
                }
                validate_target_path_list(target_paths, "octet_auto_fix.target_paths", None)
            }
            Self::VeinExtract {
                source_path,
                target_path,
                symbol_name,
                extracted_body,
                import_line,
            } => {
                validate_repo_path(source_path)?;
                validate_repo_path(target_path)?;
                if source_path == target_path {
                    return Err(invalid_op("vein_extract.source_path and target_path must differ"));
                }
                validate_bounded_non_empty(symbol_name, MAX_IDENT_BYTES, "vein_extract.symbol_name")?;
                validate_single_import_line(import_line)?;
                if extracted_body.len() > MAX_FILE_BYTES {
                    return Err(DrvcsError::FileTooLarge {
                        path: target_path.clone(),
                        size: extracted_body.len(),
                        max: MAX_FILE_BYTES,
                    });
                }
                Ok(())
            }
            Self::NickelSchemaMigrate {
                target_paths,
                from_field,
                to_field,
            } => {
                validate_nickel_identifier(from_field, "nickel_schema_migrate.from_field")?;
                validate_nickel_identifier(to_field, "nickel_schema_migrate.to_field")?;
                validate_target_path_list(target_paths, "nickel_schema_migrate.target_paths", Some(".ncl"))
            }
            Self::RawPatch {
                path,
                expected_before_blake3,
                replacement,
            } => {
                validate_repo_path(path)?;
                if let Some(expected) = expected_before_blake3
                    && !validate_blake3_digest(expected)
                {
                    return Err(DrvcsError::InvalidDigest {
                        field: "raw_patch.expected_before_blake3".to_string(),
                        value: expected.clone(),
                    });
                }
                if replacement.len() > MAX_FILE_BYTES {
                    return Err(DrvcsError::FileTooLarge {
                        path: path.clone(),
                        size: replacement.len(),
                        max: MAX_FILE_BYTES,
                    });
                }
                Ok(())
            }
        }
    }

    /// Compute the canonical domain-separated BLAKE3 digest of this operation.
    pub fn op_digest(&self) -> Result<String, DrvcsError> {
        domain_json_digest(OP_DIGEST_DOMAIN, self)
    }

    /// Purely apply this transform to `base`, returning the resulting [`TreeSnapshot`].
    pub fn apply(&self, base: &TreeSnapshot) -> Result<TreeSnapshot, DrvcsError> {
        self.validate()?;
        base.validate()?;
        match self {
            Self::RenameSymbol { path_prefix, from, to } => apply_rename_symbol(base, path_prefix, from, to),
            Self::OctetAutoFix {
                target_paths,
                pattern,
                replacement,
                ..
            } => apply_octet_auto_fix(base, target_paths, pattern, replacement),
            Self::VeinExtract {
                source_path,
                target_path,
                extracted_body,
                import_line,
                ..
            } => apply_vein_extract(base, source_path, target_path, extracted_body, import_line),
            Self::NickelSchemaMigrate {
                target_paths,
                from_field,
                to_field,
            } => apply_nickel_schema_migrate(base, target_paths, from_field, to_field),
            Self::RawPatch {
                path,
                expected_before_blake3,
                replacement,
            } => apply_raw_patch(base, path, expected_before_blake3.as_deref(), replacement),
        }
    }
}

/// Content-addressed derivation describing one reproducible repository transformation step.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransformDerivation {
    pub derivation_id: String,
    pub parent_tree_blake3: String,
    pub op: TransformOp,
    pub toolchain_digest: String,
    pub touched_units: Vec<String>,
}

impl TransformDerivation {
    /// Validate derivation metadata, digest syntax, and embedded operation preconditions.
    pub fn validate(&self) -> Result<(), DrvcsError> {
        validate_bounded_non_empty(&self.derivation_id, MAX_METADATA_BYTES, "derivation_id")?;
        if !validate_blake3_digest(&self.parent_tree_blake3) {
            return Err(DrvcsError::InvalidDigest {
                field: "parent_tree_blake3".to_string(),
                value: self.parent_tree_blake3.clone(),
            });
        }
        validate_bounded_non_empty(&self.toolchain_digest, MAX_METADATA_BYTES, "toolchain_digest")?;
        if self.touched_units.len() > MAX_TREE_FILES {
            return Err(invalid_op("touched_units exceeds MAX_TREE_FILES"));
        }
        for unit in &self.touched_units {
            validate_bounded_non_empty(unit, MAX_PATH_BYTES, "touched_units entry")?;
        }
        self.op.validate()
    }

    /// Compute the canonical domain-separated BLAKE3 digest of this derivation.
    pub fn derivation_blake3(&self) -> Result<String, DrvcsError> {
        domain_json_digest(DERIVATION_DIGEST_DOMAIN, self)
    }

    /// Clone this derivation with an updated `parent_tree_blake3`.
    pub fn retarget_parent(&self, new_parent_tree_blake3: String) -> Self {
        let mut cloned = self.clone();
        cloned.parent_tree_blake3 = new_parent_tree_blake3;
        cloned
    }
}

fn apply_rename_symbol(
    base: &TreeSnapshot,
    path_prefix: &str,
    from: &str,
    to: &str,
) -> Result<TreeSnapshot, DrvcsError> {
    let mut next = base.clone();
    if from == to {
        return Ok(next);
    }
    let matching_paths: Vec<String> =
        base.files().keys().filter(|path| path_matches_prefix(path, path_prefix)).cloned().collect();
    for path in matching_paths {
        let Some(bytes) = base.get(&path) else {
            continue;
        };
        let Ok(text) = core::str::from_utf8(bytes) else {
            continue;
        };
        let replaced = replace_identifier_bounded(&path, text, from, to, is_unicode_ident_char)?;
        if replaced.as_bytes() != bytes {
            next.insert(path, replaced.into_bytes())?;
        }
    }
    Ok(next)
}

fn apply_octet_auto_fix(
    base: &TreeSnapshot,
    target_paths: &[String],
    pattern: &str,
    replacement: &str,
) -> Result<TreeSnapshot, DrvcsError> {
    let mut next = base.clone();
    for path in target_paths {
        let bytes = base.get(path).ok_or_else(|| DrvcsError::MissingFile { path: path.clone() })?;
        let text = core::str::from_utf8(bytes).map_err(|_| DrvcsError::NonUtf8File { path: path.clone() })?;
        let replaced = replace_literal_bounded(path, text, pattern, replacement)?;
        if replaced.as_bytes() != bytes {
            next.insert(path.clone(), replaced.into_bytes())?;
        }
    }
    Ok(next)
}

fn apply_vein_extract(
    base: &TreeSnapshot,
    source_path: &str,
    target_path: &str,
    extracted_body: &[u8],
    import_line: &str,
) -> Result<TreeSnapshot, DrvcsError> {
    let source_bytes = base.get(source_path).ok_or_else(|| DrvcsError::MissingFile {
        path: source_path.to_string(),
    })?;
    let source_text = core::str::from_utf8(source_bytes).map_err(|_| DrvcsError::NonUtf8File {
        path: source_path.to_string(),
    })?;

    let mut next = base.clone();
    match base.get(target_path) {
        Some(existing) if existing == extracted_body => {}
        Some(_) => {
            return Err(DrvcsError::FileAlreadyExists {
                path: target_path.to_string(),
            });
        }
        None => {
            next.insert(target_path.to_string(), extracted_body.to_vec())?;
        }
    }

    let updated_source = insert_import_line_idempotent(source_path, source_text, import_line)?;
    if updated_source.as_bytes() != source_bytes {
        next.insert(source_path.to_string(), updated_source.into_bytes())?;
    }
    Ok(next)
}

fn apply_nickel_schema_migrate(
    base: &TreeSnapshot,
    target_paths: &[String],
    from_field: &str,
    to_field: &str,
) -> Result<TreeSnapshot, DrvcsError> {
    let mut next = base.clone();
    for path in target_paths {
        let bytes = base.get(path).ok_or_else(|| DrvcsError::MissingFile { path: path.clone() })?;
        let text = core::str::from_utf8(bytes).map_err(|_| DrvcsError::NonUtf8File { path: path.clone() })?;
        if from_field == to_field {
            continue;
        }
        let replaced = replace_identifier_bounded(path, text, from_field, to_field, is_nickel_ident_char)?;
        if replaced.as_bytes() != bytes {
            next.insert(path.clone(), replaced.into_bytes())?;
        }
    }
    Ok(next)
}

fn apply_raw_patch(
    base: &TreeSnapshot,
    path: &str,
    expected_before_blake3: Option<&str>,
    replacement: &[u8],
) -> Result<TreeSnapshot, DrvcsError> {
    let mut next = base.clone();
    match expected_before_blake3 {
        None => {
            if base.contains_path(path) {
                return Err(DrvcsError::FileAlreadyExists { path: path.to_string() });
            }
            next.insert(path.to_string(), replacement.to_vec())?;
        }
        Some(expected) => {
            let existing = base.get(path).ok_or_else(|| DrvcsError::MissingFile { path: path.to_string() })?;
            let actual = blake3_bytes(existing);
            if actual != expected {
                return Err(DrvcsError::ContentDigestMismatch {
                    path: path.to_string(),
                    expected: expected.to_string(),
                    actual,
                });
            }
            if existing != replacement {
                next.insert(path.to_string(), replacement.to_vec())?;
            }
        }
    }
    Ok(next)
}

fn push_bounded(output: &mut String, chunk: &str, path: &str) -> Result<(), DrvcsError> {
    let next_len = output.len().checked_add(chunk.len()).ok_or_else(|| DrvcsError::FileTooLarge {
        path: path.to_string(),
        size: usize::MAX,
        max: MAX_FILE_BYTES,
    })?;
    if next_len > MAX_FILE_BYTES {
        return Err(DrvcsError::FileTooLarge {
            path: path.to_string(),
            size: next_len,
            max: MAX_FILE_BYTES,
        });
    }
    output.push_str(chunk);
    Ok(())
}

/// Replace occurrences of `from` with `to` only when neither the immediately
/// preceding nor the immediately following character satisfies `is_boundary_char`,
/// enforcing [`MAX_FILE_BYTES`] incrementally before pushing each chunk.
pub(crate) fn replace_identifier_bounded(
    path: &str,
    text: &str,
    from: &str,
    to: &str,
    is_boundary_char: fn(char) -> bool,
) -> Result<String, DrvcsError> {
    let Some(first_char) = from.chars().next() else {
        return Err(invalid_op("identifier replacement target must not be empty"));
    };
    let first_char_len = first_char.len_utf8();
    let mut output = String::with_capacity(text.len().min(MAX_FILE_BYTES));
    let mut cursor = 0usize;

    while let Some(remaining) = text.get(cursor..) {
        let Some(rel) = remaining.find(from) else {
            break;
        };
        let match_start = cursor.saturating_add(rel);
        let match_end = match_start.saturating_add(from.len());
        let prev_ident =
            text.get(..match_start).and_then(|prefix| prefix.chars().next_back()).is_some_and(is_boundary_char);
        let next_ident = text.get(match_end..).and_then(|suffix| suffix.chars().next()).is_some_and(is_boundary_char);

        if !prev_ident && !next_ident {
            let prefix = text
                .get(cursor..match_start)
                .ok_or_else(|| invalid_op("invalid UTF-8 boundary during identifier replacement"))?;
            push_bounded(&mut output, prefix, path)?;
            push_bounded(&mut output, to, path)?;
            cursor = match_end;
        } else {
            let next_cursor = match_start.saturating_add(first_char_len).min(text.len());
            debug_assert!(next_cursor > cursor);
            let skipped = text
                .get(cursor..next_cursor)
                .ok_or_else(|| invalid_op("invalid UTF-8 boundary during identifier replacement"))?;
            push_bounded(&mut output, skipped, path)?;
            cursor = next_cursor;
        }
    }

    let tail = text.get(cursor..).ok_or_else(|| invalid_op("invalid UTF-8 tail during identifier replacement"))?;
    push_bounded(&mut output, tail, path)?;
    Ok(output)
}

/// Replace all literal occurrences of `pattern` with `replacement` while enforcing
/// [`MAX_FILE_BYTES`] incrementally before pushing each chunk.
pub(crate) fn replace_literal_bounded(
    path: &str,
    text: &str,
    pattern: &str,
    replacement: &str,
) -> Result<String, DrvcsError> {
    if pattern.is_empty() {
        return Err(invalid_op("literal replacement pattern must not be empty"));
    }
    let mut output = String::with_capacity(text.len().min(MAX_FILE_BYTES));
    let mut cursor = 0usize;

    while let Some(remaining) = text.get(cursor..) {
        let Some(rel) = remaining.find(pattern) else {
            break;
        };
        let match_start = cursor.saturating_add(rel);
        let match_end = match_start.saturating_add(pattern.len());
        let prefix = text
            .get(cursor..match_start)
            .ok_or_else(|| invalid_op("invalid UTF-8 boundary during literal replacement"))?;
        push_bounded(&mut output, prefix, path)?;
        push_bounded(&mut output, replacement, path)?;
        cursor = match_end;
    }

    let tail = text.get(cursor..).ok_or_else(|| invalid_op("invalid UTF-8 tail during literal replacement"))?;
    push_bounded(&mut output, tail, path)?;
    Ok(output)
}

/// Idempotently insert a single-line `import_line` into the leading matching-keyword
/// import block in canonical lexicographical order so independent extractions on the
/// same file commute, enforcing [`MAX_FILE_BYTES`] before constructing the output.
fn insert_import_line_idempotent(path: &str, source_text: &str, import_line: &str) -> Result<String, DrvcsError> {
    let trimmed = strip_single_trailing_newline(import_line);
    if source_text.lines().any(|line| line == trimmed) {
        return Ok(source_text.to_string());
    }
    if source_text.is_empty() {
        let mut out = String::with_capacity(trimmed.len().saturating_add(1).min(MAX_FILE_BYTES));
        push_bounded(&mut out, trimmed, path)?;
        push_bounded(&mut out, "\n", path)?;
        return Ok(out);
    }

    let had_trailing_newline = source_text.ends_with('\n');
    let mut lines: Vec<&str> = source_text.lines().collect();
    let keyword = trimmed.split_whitespace().next().unwrap_or("");
    let mut insert_idx = 0usize;
    while let Some(&line) = lines.get(insert_idx) {
        let line_keyword = line.split_whitespace().next().unwrap_or("");
        if line_keyword != keyword || line > trimmed {
            break;
        }
        insert_idx = insert_idx.saturating_add(1);
    }

    lines.insert(insert_idx, trimmed);
    let estimated_bytes = source_text.len().saturating_add(trimmed.len()).saturating_add(1).min(MAX_FILE_BYTES);
    let mut out = String::with_capacity(estimated_bytes);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            push_bounded(&mut out, "\n", path)?;
        }
        push_bounded(&mut out, line, path)?;
    }
    if had_trailing_newline {
        push_bounded(&mut out, "\n", path)?;
    }
    Ok(out)
}

fn strip_single_trailing_newline(line: &str) -> &str {
    line.strip_suffix("\r\n").or_else(|| line.strip_suffix('\n')).unwrap_or(line)
}

fn validate_single_import_line(import_line: &str) -> Result<(), DrvcsError> {
    if import_line.len() > MAX_IMPORT_LINE_BYTES {
        return Err(invalid_op("vein_extract.import_line exceeds MAX_IMPORT_LINE_BYTES"));
    }
    let normalized = strip_single_trailing_newline(import_line);
    if normalized.trim().is_empty() {
        return Err(invalid_op("vein_extract.import_line must not be empty"));
    }
    if normalized.as_bytes().contains(&0) {
        return Err(invalid_op("vein_extract.import_line must not contain NUL"));
    }
    if normalized.contains('\n') || normalized.contains('\r') {
        return Err(invalid_op("vein_extract.import_line must be a single line without embedded newlines"));
    }
    Ok(())
}

fn is_unicode_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_nickel_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '\'')
}

fn validate_bounded_non_empty(value: &str, max_bytes: usize, field: &str) -> Result<(), DrvcsError> {
    if value.trim().is_empty() {
        return Err(invalid_op(&format!("{field} must not be empty")));
    }
    if value.len() > max_bytes {
        return Err(invalid_op(&format!("{field} exceeds max length of {max_bytes} bytes")));
    }
    Ok(())
}

fn validate_unicode_identifier(value: &str, field: &str) -> Result<(), DrvcsError> {
    if value.is_empty() {
        return Err(invalid_op(&format!("{field} must not be empty")));
    }
    if value.len() > MAX_IDENT_BYTES {
        return Err(invalid_op(&format!("{field} exceeds MAX_IDENT_BYTES")));
    }
    if !value.chars().all(is_unicode_ident_char) {
        return Err(invalid_op(&format!("{field} must contain only Unicode alphanumeric or `_` characters")));
    }
    Ok(())
}

fn validate_nickel_identifier(value: &str, field: &str) -> Result<(), DrvcsError> {
    let Some(first) = value.chars().next() else {
        return Err(invalid_op(&format!("{field} must not be empty")));
    };
    if value.len() > MAX_IDENT_BYTES {
        return Err(invalid_op(&format!("{field} exceeds MAX_IDENT_BYTES")));
    }
    if !(first.is_alphabetic() || first == '_') {
        return Err(invalid_op(&format!("{field} must start with an alphabetic character or `_`")));
    }
    if !value.chars().all(is_nickel_ident_char) {
        return Err(invalid_op(&format!("{field} must contain only alphanumeric, `_`, `-`, or `'` characters")));
    }
    Ok(())
}

fn validate_target_path_list(paths: &[String], field: &str, required_suffix: Option<&str>) -> Result<(), DrvcsError> {
    if paths.is_empty() {
        return Err(invalid_op(&format!("{field} must not be empty")));
    }
    if paths.len() > MAX_TARGET_PATHS {
        return Err(invalid_op(&format!("{field} exceeds MAX_TARGET_PATHS")));
    }
    let mut seen = BTreeSet::new();
    for path in paths {
        validate_repo_path(path)?;
        if let Some(suffix) = required_suffix
            && !path.ends_with(suffix)
        {
            return Err(invalid_op(&format!("{field} entry `{path}` must end with `{suffix}`")));
        }
        if !seen.insert(path.as_str()) {
            return Err(invalid_op(&format!("{field} contains duplicate path `{path}`")));
        }
    }
    Ok(())
}

fn invalid_op(reason: &str) -> DrvcsError {
    DrvcsError::InvalidOperation {
        reason: reason.to_string(),
    }
}
