//! Pure `#![no_std]` + `alloc` Content-Addressed Early-Cutoff ABI/Rmeta digest
//! and downstream rebuild-elision engine for Rust crates.
//!
//! When an upstream crate changes only private implementation details (function
//! bodies, comments, debug symbols, or build timestamps), `rustc` can produce
//! a new `.rlib` while keeping the public `.rmeta` interface identical. By
//! keying downstream crates on [`RustAbiCutoffDigest`] instead of raw `.rlib`
//! bytes, Mantle can safely elide downstream recompilation (`ReuseDownstream`)
//! while failing closed (`RebuildDownstream`) whenever `.rmeta`, proc-macro
//! codegen dylibs, `rustc` versions, target triples, exported cfg flags, or
//! dependency edges change.
//!
//! This module performs no filesystem, environment, clock, or network I/O.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::MAX_STRING_BYTES;

/// Schema identifier for content-addressed Rust ABI early-cutoff digests.
pub const RUST_ABI_CUTOFF_SCHEMA: &str = "mantle.rust-abi-cutoff.v1";

/// Typed content-addressed reference prefix for Rust ABI early-cutoff digests.
pub const RUST_ABI_CUTOFF_REF_PREFIX: &str = "mantle-rust-abi-cutoff://blake3/";

/// Schema identifier for canonical downstream ABI dependency frontier digests.
pub const RUST_DOWNSTREAM_ABI_FRONTIER_SCHEMA: &str = "mantle.rust-abi-frontier.v1";

/// Maximum number of exported cfg flags permitted per crate ABI cutoff input.
pub const MAX_EXPORTED_CFG_FLAGS: usize = 512;

/// Maximum number of upstream ABI dependencies permitted for a downstream crate.
pub const MAX_DOWNSTREAM_ABI_DEPENDENCIES: usize = 4_096;

/// Maximum byte length of crate names, extern names, and target triples.
pub const MAX_ABI_IDENTIFIER_BYTES: usize = 512;

const ABI_CUTOFF_DOMAIN: &[u8] = b"mantle.rust-abi-cutoff.v1";
const DOWNSTREAM_FRONTIER_DOMAIN: &[u8] = b"mantle.rust-abi-frontier.v1";
const FIELD_SEPARATOR: u8 = 0;

/// Fail-closed validation error for Rust ABI early-cutoff digesting and evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyCutoffError {
    InvalidIdentifier { field: &'static str, detail: &'static str },
    UnsupportedCrateType(String),
    MissingProcMacroDylibDigest,
    UnexpectedProcMacroDylibDigest { crate_type: String },
    TooManyCfgFlags { count: usize, max: usize },
    InvalidCfgFlag { key: String, detail: &'static str },
    TooManyDependencies { count: usize, max: usize },
    DuplicateDependency { extern_name: String },
    InvalidBlake3Hex { field: &'static str, value: String },
}

impl EarlyCutoffError {
    /// Machine-readable error code for structured diagnostics and receipts.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidIdentifier { .. } => "rust-abi-cutoff-invalid-identifier",
            Self::UnsupportedCrateType(_) => "rust-abi-cutoff-unsupported-crate-type",
            Self::MissingProcMacroDylibDigest => "rust-abi-cutoff-missing-proc-macro-dylib",
            Self::UnexpectedProcMacroDylibDigest { .. } => "rust-abi-cutoff-unexpected-proc-macro-dylib",
            Self::TooManyCfgFlags { .. } => "rust-abi-cutoff-too-many-cfg-flags",
            Self::InvalidCfgFlag { .. } => "rust-abi-cutoff-invalid-cfg-flag",
            Self::TooManyDependencies { .. } => "rust-abi-cutoff-too-many-dependencies",
            Self::DuplicateDependency { .. } => "rust-abi-cutoff-duplicate-dependency",
            Self::InvalidBlake3Hex { .. } => "rust-abi-cutoff-invalid-blake3-hex",
        }
    }
}

impl fmt::Display for EarlyCutoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentifier { field, detail } => {
                write!(formatter, "{}:{field}:{detail}", self.code())
            }
            Self::UnsupportedCrateType(crate_type) => {
                write!(formatter, "{}:{crate_type}", self.code())
            }
            Self::MissingProcMacroDylibDigest => formatter.write_str(self.code()),
            Self::UnexpectedProcMacroDylibDigest { crate_type } => {
                write!(formatter, "{}:{crate_type}", self.code())
            }
            Self::TooManyCfgFlags { count, max } => {
                write!(formatter, "{}:{count}>{max}", self.code())
            }
            Self::InvalidCfgFlag { key, detail } => {
                write!(formatter, "{}:{key}:{detail}", self.code())
            }
            Self::TooManyDependencies { count, max } => {
                write!(formatter, "{}:{count}>{max}", self.code())
            }
            Self::DuplicateDependency { extern_name } => {
                write!(formatter, "{}:{extern_name}", self.code())
            }
            Self::InvalidBlake3Hex { field, value } => {
                write!(formatter, "{}:{field}:{value}", self.code())
            }
        }
    }
}

impl Error for EarlyCutoffError {}

/// Canonical public compilation interface of an upstream Rust crate.
///
/// Deliberately excludes private `.rlib` object/debug bytes and build
/// timestamps. For `proc-macro` crates, `proc_macro_dylib_blake3` MUST be
/// provided because the proc-macro codegen dylib body executes at downstream
/// compile time and therefore IS part of the public ABI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustAbiCutoffInput {
    pub crate_name: String,
    pub crate_type: String,
    pub target_triple: String,
    pub rustc_version_digest: [u8; 32],
    pub rmeta_blake3: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_macro_dylib_blake3: Option<[u8; 32]>,
    #[serde(default)]
    pub exported_cfg_flags: BTreeMap<String, String>,
}

/// Deterministic domain-separated BLAKE3 digest of an upstream crate's public ABI.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustAbiCutoffDigest {
    pub schema: String,
    pub crate_name: String,
    pub crate_type: String,
    pub target_triple: String,
    pub digest_bytes: [u8; 32],
    pub digest_hex: String,
}

impl RustAbiCutoffDigest {
    /// Raw 32-byte BLAKE3 digest.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.digest_bytes
    }

    /// Canonical 64-character lowercase hexadecimal BLAKE3 digest.
    #[must_use]
    pub fn as_hex(&self) -> &str {
        &self.digest_hex
    }

    /// Typed content-addressed reference (`mantle-rust-abi-cutoff://blake3/<hex>`).
    #[must_use]
    pub fn typed_ref(&self) -> String {
        format!("{RUST_ABI_CUTOFF_REF_PREFIX}{}", self.digest_hex)
    }
}

/// One upstream ABI dependency edge observed by a downstream Rust crate.
///
/// `rlib_artifact_digest_hex` is optional metadata recording the raw upstream
/// `.rlib` artifact digest; it is excluded from ABI frontier hashing and used
/// only to count private-body changes that were cut off without rebuilding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownstreamAbiDependency {
    pub crate_name: String,
    pub extern_name: String,
    pub abi_cutoff_digest_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlib_artifact_digest_hex: Option<String>,
}

impl DownstreamAbiDependency {
    /// Construct a downstream ABI dependency without raw `.rlib` body metadata.
    #[must_use]
    pub fn new(
        crate_name: impl Into<String>,
        extern_name: impl Into<String>,
        abi_cutoff_digest_hex: impl Into<String>,
    ) -> Self {
        Self {
            crate_name: crate_name.into(),
            extern_name: extern_name.into(),
            abi_cutoff_digest_hex: abi_cutoff_digest_hex.into(),
            rlib_artifact_digest_hex: None,
        }
    }

    /// Attach the observed raw `.rlib` artifact BLAKE3 hex digest for private-body cutoff
    /// accounting.
    #[must_use]
    pub fn with_rlib_artifact_digest(mut self, rlib_artifact_digest_hex: impl Into<String>) -> Self {
        self.rlib_artifact_digest_hex = Some(rlib_artifact_digest_hex.into());
        self
    }
}

/// Classification of why an upstream dependency invalidated downstream reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AbiChangeKind {
    Added,
    Removed,
    CrateRenamed,
    DigestChanged,
}

/// One upstream dependency difference that forces downstream recompilation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedAbiDependency {
    pub extern_name: String,
    pub kind: AbiChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_crate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_crate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_abi_digest_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_abi_digest_hex: Option<String>,
}

/// Previous vs. current upstream ABI dependency sets for a downstream crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EarlyCutoffEvaluationInput {
    pub previous_dependencies: Vec<DownstreamAbiDependency>,
    pub current_dependencies: Vec<DownstreamAbiDependency>,
}

/// Deterministic early-cutoff decision for a downstream Rust crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "kebab-case", deny_unknown_fields)]
pub enum EarlyCutoffDecision {
    /// Every upstream ABI digest, crate name, and extern edge matches; downstream
    /// artifacts may be safely reused without recompilation.
    ReuseDownstream {
        unchanged_abi_dependencies: usize,
        rlib_body_changed_count: usize,
    },
    /// One or more upstream ABI dependencies changed, were added, removed, or
    /// renamed; downstream crate MUST rebuild fail-closed.
    RebuildDownstream {
        changed_dependencies: Vec<ChangedAbiDependency>,
    },
}

/// Compute the canonical domain-separated BLAKE3 [`RustAbiCutoffDigest`] for an
/// upstream crate's public compilation interface.
pub fn compute_abi_cutoff_digest(input: &RustAbiCutoffInput) -> Result<RustAbiCutoffDigest, EarlyCutoffError> {
    validate_abi_cutoff_input(input)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_CUTOFF_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_str_field(&mut hasher, b"crate_name", &input.crate_name);
    hash_str_field(&mut hasher, b"crate_type", &input.crate_type);
    hash_str_field(&mut hasher, b"target_triple", &input.target_triple);
    hash_bytes32_field(&mut hasher, b"rustc_version_digest", &input.rustc_version_digest);
    hash_bytes32_field(&mut hasher, b"rmeta_blake3", &input.rmeta_blake3);

    hasher.update(b"proc_macro_dylib_blake3");
    hasher.update(&[FIELD_SEPARATOR]);
    match &input.proc_macro_dylib_blake3 {
        Some(dylib_digest) => {
            hasher.update(&[1]);
            hasher.update(dylib_digest);
        }
        None => {
            hasher.update(&[0]);
        }
    }

    hasher.update(b"exported_cfg_flags");
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, input.exported_cfg_flags.len());
    for (flag_name, flag_value) in &input.exported_cfg_flags {
        hash_len(&mut hasher, flag_name.len());
        hasher.update(flag_name.as_bytes());
        hash_len(&mut hasher, flag_value.len());
        hasher.update(flag_value.as_bytes());
    }

    let hash = hasher.finalize();
    let digest_bytes = *hash.as_bytes();
    let digest_hex = hash.to_hex().to_string();

    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);
    assert!(digest_hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));

    Ok(RustAbiCutoffDigest {
        schema: RUST_ABI_CUTOFF_SCHEMA.to_string(),
        crate_name: input.crate_name.clone(),
        crate_type: input.crate_type.clone(),
        target_triple: input.target_triple.clone(),
        digest_bytes,
        digest_hex,
    })
}

/// Strictly validate a single [`DownstreamAbiDependency`].
pub fn validate_downstream_dependency(dependency: &DownstreamAbiDependency) -> Result<(), EarlyCutoffError> {
    validate_identifier(&dependency.crate_name, "crate_name")?;
    validate_identifier(&dependency.extern_name, "extern_name")?;
    validate_blake3_hex(&dependency.abi_cutoff_digest_hex, "abi_cutoff_digest_hex")?;
    if let Some(rlib_hex) = &dependency.rlib_artifact_digest_hex {
        validate_blake3_hex(rlib_hex, "rlib_artifact_digest_hex")?;
    }
    assert_eq!(dependency.abi_cutoff_digest_hex.len(), BLAKE3_HEX_CHARS);
    Ok(())
}

/// Validate and sort downstream ABI dependencies into canonical order by
/// `(extern_name, crate_name, abi_cutoff_digest_hex)`, rejecting duplicates.
pub fn canonicalize_downstream_dependencies(
    dependencies: Vec<DownstreamAbiDependency>,
) -> Result<Vec<DownstreamAbiDependency>, EarlyCutoffError> {
    let indexed = index_dependencies(&dependencies)?;
    let canonical: Vec<DownstreamAbiDependency> = indexed.into_values().cloned().collect();
    assert_eq!(canonical.len(), dependencies.len());
    assert!(canonical.windows(2).all(|pair| pair[0].extern_name < pair[1].extern_name));
    Ok(canonical)
}

/// Compute the order-independent canonical BLAKE3 hex digest over a downstream
/// crate's entire upstream ABI dependency frontier.
///
/// Deliberately excludes optional `rlib_artifact_digest_hex` fields so private
/// upstream body edits do not alter the downstream ABI frontier digest.
pub fn canonical_downstream_abi_frontier_digest(
    dependencies: &[DownstreamAbiDependency],
) -> Result<String, EarlyCutoffError> {
    let indexed = index_dependencies(dependencies)?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(DOWNSTREAM_FRONTIER_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, indexed.len());
    for dependency in indexed.values() {
        hash_str_field(&mut hasher, b"extern_name", &dependency.extern_name);
        hash_str_field(&mut hasher, b"crate_name", &dependency.crate_name);
        hash_str_field(&mut hasher, b"abi_cutoff_digest_hex", &dependency.abi_cutoff_digest_hex);
    }

    let digest_hex = hasher.finalize().to_hex().to_string();
    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);
    assert!(digest_hex.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    Ok(digest_hex)
}

/// Decide deterministically whether a downstream crate may safely reuse its
/// cached artifacts (`ReuseDownstream`) or must rebuild fail-closed
/// (`RebuildDownstream`).
pub fn evaluate_early_cutoff(input: &EarlyCutoffEvaluationInput) -> Result<EarlyCutoffDecision, EarlyCutoffError> {
    let previous = index_dependencies(&input.previous_dependencies)?;
    let current = index_dependencies(&input.current_dependencies)?;

    let mut all_extern_names = BTreeSet::new();
    for extern_name in previous.keys().chain(current.keys()) {
        all_extern_names.insert(*extern_name);
    }

    let mut unchanged_abi_dependencies = 0_usize;
    let mut rlib_body_changed_count = 0_usize;
    let mut changed_dependencies = Vec::new();

    for extern_name in all_extern_names {
        match (previous.get(extern_name), current.get(extern_name)) {
            (None, Some(curr)) => {
                changed_dependencies.push(ChangedAbiDependency {
                    extern_name: curr.extern_name.clone(),
                    kind: AbiChangeKind::Added,
                    previous_crate_name: None,
                    current_crate_name: Some(curr.crate_name.clone()),
                    previous_abi_digest_hex: None,
                    current_abi_digest_hex: Some(curr.abi_cutoff_digest_hex.clone()),
                });
            }
            (Some(prev), None) => {
                changed_dependencies.push(ChangedAbiDependency {
                    extern_name: prev.extern_name.clone(),
                    kind: AbiChangeKind::Removed,
                    previous_crate_name: Some(prev.crate_name.clone()),
                    current_crate_name: None,
                    previous_abi_digest_hex: Some(prev.abi_cutoff_digest_hex.clone()),
                    current_abi_digest_hex: None,
                });
            }
            (Some(prev), Some(curr)) => {
                if prev.crate_name != curr.crate_name {
                    changed_dependencies.push(ChangedAbiDependency {
                        extern_name: curr.extern_name.clone(),
                        kind: AbiChangeKind::CrateRenamed,
                        previous_crate_name: Some(prev.crate_name.clone()),
                        current_crate_name: Some(curr.crate_name.clone()),
                        previous_abi_digest_hex: Some(prev.abi_cutoff_digest_hex.clone()),
                        current_abi_digest_hex: Some(curr.abi_cutoff_digest_hex.clone()),
                    });
                } else if prev.abi_cutoff_digest_hex != curr.abi_cutoff_digest_hex {
                    changed_dependencies.push(ChangedAbiDependency {
                        extern_name: curr.extern_name.clone(),
                        kind: AbiChangeKind::DigestChanged,
                        previous_crate_name: Some(prev.crate_name.clone()),
                        current_crate_name: Some(curr.crate_name.clone()),
                        previous_abi_digest_hex: Some(prev.abi_cutoff_digest_hex.clone()),
                        current_abi_digest_hex: Some(curr.abi_cutoff_digest_hex.clone()),
                    });
                } else {
                    unchanged_abi_dependencies = unchanged_abi_dependencies.saturating_add(1);
                    if let (Some(prev_rlib), Some(curr_rlib)) =
                        (&prev.rlib_artifact_digest_hex, &curr.rlib_artifact_digest_hex)
                        && prev_rlib != curr_rlib
                    {
                        rlib_body_changed_count = rlib_body_changed_count.saturating_add(1);
                    }
                }
            }
            (None, None) => {}
        }
    }

    if changed_dependencies.is_empty() {
        assert_eq!(unchanged_abi_dependencies, current.len());
        assert!(rlib_body_changed_count <= unchanged_abi_dependencies);
        Ok(EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies,
            rlib_body_changed_count,
        })
    } else {
        assert!(changed_dependencies.windows(2).all(|pair| pair[0].extern_name < pair[1].extern_name));
        Ok(EarlyCutoffDecision::RebuildDownstream { changed_dependencies })
    }
}

fn validate_abi_cutoff_input(input: &RustAbiCutoffInput) -> Result<(), EarlyCutoffError> {
    validate_identifier(&input.crate_name, "crate_name")?;
    validate_crate_type(&input.crate_type)?;
    validate_identifier(&input.target_triple, "target_triple")?;

    if input.crate_type == "proc-macro" {
        if input.proc_macro_dylib_blake3.is_none() {
            return Err(EarlyCutoffError::MissingProcMacroDylibDigest);
        }
    } else if input.proc_macro_dylib_blake3.is_some() {
        return Err(EarlyCutoffError::UnexpectedProcMacroDylibDigest {
            crate_type: input.crate_type.clone(),
        });
    }

    if input.exported_cfg_flags.len() > MAX_EXPORTED_CFG_FLAGS {
        return Err(EarlyCutoffError::TooManyCfgFlags {
            count: input.exported_cfg_flags.len(),
            max: MAX_EXPORTED_CFG_FLAGS,
        });
    }
    for (flag_name, flag_value) in &input.exported_cfg_flags {
        validate_cfg_flag(flag_name, flag_value)?;
    }

    assert!(input.exported_cfg_flags.len() <= MAX_EXPORTED_CFG_FLAGS);
    Ok(())
}

fn validate_crate_type(crate_type: &str) -> Result<(), EarlyCutoffError> {
    if matches!(crate_type, "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro") {
        Ok(())
    } else {
        Err(EarlyCutoffError::UnsupportedCrateType(crate_type.to_string()))
    }
}

fn validate_identifier(value: &str, field: &'static str) -> Result<(), EarlyCutoffError> {
    if value.is_empty() {
        return Err(EarlyCutoffError::InvalidIdentifier { field, detail: "empty" });
    }
    if value.len() > MAX_ABI_IDENTIFIER_BYTES {
        return Err(EarlyCutoffError::InvalidIdentifier {
            field,
            detail: "exceeds-max-bytes",
        });
    }
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b'/' || byte == b'\\')
    {
        return Err(EarlyCutoffError::InvalidIdentifier {
            field,
            detail: "disallowed-character",
        });
    }
    Ok(())
}

fn validate_cfg_flag(key: &str, value: &str) -> Result<(), EarlyCutoffError> {
    if key.is_empty() {
        return Err(EarlyCutoffError::InvalidCfgFlag {
            key: key.to_string(),
            detail: "empty-key",
        });
    }
    if key.len() > MAX_ABI_IDENTIFIER_BYTES {
        return Err(EarlyCutoffError::InvalidCfgFlag {
            key: key.to_string(),
            detail: "key-exceeds-max-bytes",
        });
    }
    if key.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(EarlyCutoffError::InvalidCfgFlag {
            key: key.to_string(),
            detail: "key-disallowed-character",
        });
    }
    if value.len() > MAX_STRING_BYTES {
        return Err(EarlyCutoffError::InvalidCfgFlag {
            key: key.to_string(),
            detail: "value-exceeds-max-bytes",
        });
    }
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(EarlyCutoffError::InvalidCfgFlag {
            key: key.to_string(),
            detail: "value-control-character",
        });
    }
    Ok(())
}

fn validate_blake3_hex(value: &str, field: &'static str) -> Result<(), EarlyCutoffError> {
    let is_valid = value.len() == BLAKE3_HEX_CHARS
        && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !is_valid {
        return Err(EarlyCutoffError::InvalidBlake3Hex {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn index_dependencies(
    dependencies: &[DownstreamAbiDependency],
) -> Result<BTreeMap<&str, &DownstreamAbiDependency>, EarlyCutoffError> {
    if dependencies.len() > MAX_DOWNSTREAM_ABI_DEPENDENCIES {
        return Err(EarlyCutoffError::TooManyDependencies {
            count: dependencies.len(),
            max: MAX_DOWNSTREAM_ABI_DEPENDENCIES,
        });
    }
    let mut indexed = BTreeMap::new();
    for dependency in dependencies {
        validate_downstream_dependency(dependency)?;
        if indexed.insert(dependency.extern_name.as_str(), dependency).is_some() {
            return Err(EarlyCutoffError::DuplicateDependency {
                extern_name: dependency.extern_name.clone(),
            });
        }
    }
    assert_eq!(indexed.len(), dependencies.len());
    Ok(indexed)
}

fn hash_len(hasher: &mut blake3::Hasher, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());
}

fn hash_str_field(hasher: &mut blake3::Hasher, tag: &[u8], value: &str) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn hash_bytes32_field(hasher: &mut blake3::Hasher, tag: &[u8], bytes: &[u8; 32]) {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use pretty_assertions::assert_eq;

    use super::*;

    fn hash_bytes(label: &[u8]) -> [u8; 32] {
        *blake3::hash(label).as_bytes()
    }

    fn hash_hex(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn sample_lib_input() -> RustAbiCutoffInput {
        RustAbiCutoffInput {
            crate_name: "mantle_core".to_string(),
            crate_type: "rlib".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_version_digest: hash_bytes(b"rustc-1.90.0"),
            rmeta_blake3: hash_bytes(b"rmeta-public-api-v1"),
            proc_macro_dylib_blake3: None,
            exported_cfg_flags: BTreeMap::from([
                ("feature".to_string(), "fast".to_string()),
                ("has_simd".to_string(), String::new()),
            ]),
        }
    }

    fn sample_proc_macro_input() -> RustAbiCutoffInput {
        RustAbiCutoffInput {
            crate_name: "mantle_derive".to_string(),
            crate_type: "proc-macro".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_version_digest: hash_bytes(b"rustc-1.90.0"),
            rmeta_blake3: hash_bytes(b"proc-macro-rmeta-v1"),
            proc_macro_dylib_blake3: Some(hash_bytes(b"proc-macro-dylib-v1")),
            exported_cfg_flags: BTreeMap::new(),
        }
    }

    #[test]
    fn private_rlib_body_edit_with_identical_rmeta_cuts_off_downstream_rebuild() {
        // Upstream crate edits a private function body / comment / debug info:
        // .rlib bytes change, but .rmeta and ABI inputs remain identical.
        let abi_before = compute_abi_cutoff_digest(&sample_lib_input()).expect("abi before");
        let abi_after = compute_abi_cutoff_digest(&sample_lib_input()).expect("abi after");
        assert_eq!(abi_before, abi_after);
        assert_eq!(abi_before.schema, RUST_ABI_CUTOFF_SCHEMA);
        assert_eq!(abi_before.as_hex().len(), BLAKE3_HEX_CHARS);
        assert!(abi_before.typed_ref().starts_with(RUST_ABI_CUTOFF_REF_PREFIX));

        let proc_macro_abi = compute_abi_cutoff_digest(&sample_proc_macro_input()).expect("proc-macro abi");

        let prev_deps = vec![
            DownstreamAbiDependency::new("mantle_core", "mantle_core", abi_before.as_hex())
                .with_rlib_artifact_digest(hash_hex(b"rlib-body-v1")),
            DownstreamAbiDependency::new("mantle_derive", "mantle_derive", proc_macro_abi.as_hex())
                .with_rlib_artifact_digest(hash_hex(b"proc-macro-artifact-v1")),
        ];
        let curr_deps = vec![
            DownstreamAbiDependency::new("mantle_core", "mantle_core", abi_after.as_hex())
                .with_rlib_artifact_digest(hash_hex(b"rlib-body-v2-private-refactor")),
            DownstreamAbiDependency::new("mantle_derive", "mantle_derive", proc_macro_abi.as_hex())
                .with_rlib_artifact_digest(hash_hex(b"proc-macro-artifact-v1")),
        ];

        // Downstream ABI frontier digest is completely unchanged despite new .rlib bytes!
        let frontier_before = canonical_downstream_abi_frontier_digest(&prev_deps).expect("frontier before");
        let frontier_after = canonical_downstream_abi_frontier_digest(&curr_deps).expect("frontier after");
        assert_eq!(frontier_before, frontier_after);

        let decision = evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
            previous_dependencies: prev_deps,
            current_dependencies: curr_deps,
        })
        .expect("early cutoff decision");

        assert_eq!(decision, EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies: 2,
            rlib_body_changed_count: 1,
        });
    }

    #[test]
    fn public_rmeta_proc_macro_rustc_target_and_cfg_changes_all_fail_closed_to_rebuild() {
        let base_input = sample_lib_input();
        let base_digest = compute_abi_cutoff_digest(&base_input).expect("base digest");

        // 1. Public .rmeta change -> new ABI digest -> RebuildDownstream.
        let mut rmeta_changed = base_input.clone();
        rmeta_changed.rmeta_blake3 = hash_bytes(b"rmeta-public-api-v2");
        let rmeta_digest = compute_abi_cutoff_digest(&rmeta_changed).expect("rmeta digest");
        assert_ne!(base_digest.as_hex(), rmeta_digest.as_hex());

        let decision = evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
            previous_dependencies: vec![DownstreamAbiDependency::new(
                "mantle_core",
                "mantle_core",
                base_digest.as_hex(),
            )],
            current_dependencies: vec![DownstreamAbiDependency::new(
                "mantle_core",
                "mantle_core",
                rmeta_digest.as_hex(),
            )],
        })
        .expect("rmeta change decision");
        assert_eq!(decision, EarlyCutoffDecision::RebuildDownstream {
            changed_dependencies: vec![ChangedAbiDependency {
                extern_name: "mantle_core".to_string(),
                kind: AbiChangeKind::DigestChanged,
                previous_crate_name: Some("mantle_core".to_string()),
                current_crate_name: Some("mantle_core".to_string()),
                previous_abi_digest_hex: Some(base_digest.as_hex().to_string()),
                current_abi_digest_hex: Some(rmeta_digest.as_hex().to_string()),
            }],
        });

        // 2. Proc-macro dylib change (even with identical .rmeta!) -> new ABI digest -> RebuildDownstream.
        let pm_v1 = compute_abi_cutoff_digest(&sample_proc_macro_input()).expect("pm v1");
        let mut pm_v2_input = sample_proc_macro_input();
        pm_v2_input.proc_macro_dylib_blake3 = Some(hash_bytes(b"proc-macro-dylib-v2"));
        let pm_v2 = compute_abi_cutoff_digest(&pm_v2_input).expect("pm v2");
        assert_ne!(pm_v1.as_hex(), pm_v2.as_hex());

        let pm_decision = evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
            previous_dependencies: vec![DownstreamAbiDependency::new(
                "mantle_derive",
                "mantle_derive",
                pm_v1.as_hex(),
            )],
            current_dependencies: vec![DownstreamAbiDependency::new(
                "mantle_derive",
                "mantle_derive",
                pm_v2.as_hex(),
            )],
        })
        .expect("proc-macro decision");
        assert!(matches!(pm_decision, EarlyCutoffDecision::RebuildDownstream { .. }));

        // 3. rustc version change -> new ABI digest.
        let mut rustc_changed = base_input.clone();
        rustc_changed.rustc_version_digest = hash_bytes(b"rustc-1.91.0");
        assert_ne!(compute_abi_cutoff_digest(&rustc_changed).expect("rustc").as_hex(), base_digest.as_hex());

        // 4. target_triple change -> new ABI digest.
        let mut target_changed = base_input.clone();
        target_changed.target_triple = "aarch64-unknown-linux-gnu".to_string();
        assert_ne!(compute_abi_cutoff_digest(&target_changed).expect("target").as_hex(), base_digest.as_hex());

        // 5. exported_cfg_flags change -> new ABI digest.
        let mut cfg_changed = base_input;
        cfg_changed.exported_cfg_flags.insert("feature".to_string(), "slow".to_string());
        assert_ne!(compute_abi_cutoff_digest(&cfg_changed).expect("cfg").as_hex(), base_digest.as_hex());
    }

    #[test]
    fn added_removed_and_renamed_dependencies_force_rebuild_in_canonical_order() {
        let abi_a = compute_abi_cutoff_digest(&sample_lib_input()).expect("abi_a");
        let abi_b = compute_abi_cutoff_digest(&sample_proc_macro_input()).expect("abi_b");
        let abi_c = hash_hex(b"abi-c");

        let decision = evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
            previous_dependencies: vec![
                DownstreamAbiDependency::new("removed_crate", "dep_removed", abi_a.as_hex()),
                DownstreamAbiDependency::new("old_name", "dep_renamed", abi_b.as_hex()),
            ],
            current_dependencies: vec![
                DownstreamAbiDependency::new("new_name", "dep_renamed", abi_b.as_hex()),
                DownstreamAbiDependency::new("added_crate", "dep_added", &abi_c),
            ],
        })
        .expect("edge changes");

        assert_eq!(decision, EarlyCutoffDecision::RebuildDownstream {
            changed_dependencies: vec![
                ChangedAbiDependency {
                    extern_name: "dep_added".to_string(),
                    kind: AbiChangeKind::Added,
                    previous_crate_name: None,
                    current_crate_name: Some("added_crate".to_string()),
                    previous_abi_digest_hex: None,
                    current_abi_digest_hex: Some(abi_c),
                },
                ChangedAbiDependency {
                    extern_name: "dep_removed".to_string(),
                    kind: AbiChangeKind::Removed,
                    previous_crate_name: Some("removed_crate".to_string()),
                    current_crate_name: None,
                    previous_abi_digest_hex: Some(abi_a.as_hex().to_string()),
                    current_abi_digest_hex: None,
                },
                ChangedAbiDependency {
                    extern_name: "dep_renamed".to_string(),
                    kind: AbiChangeKind::CrateRenamed,
                    previous_crate_name: Some("old_name".to_string()),
                    current_crate_name: Some("new_name".to_string()),
                    previous_abi_digest_hex: Some(abi_b.as_hex().to_string()),
                    current_abi_digest_hex: Some(abi_b.as_hex().to_string()),
                },
            ],
        });
    }

    #[test]
    fn canonical_ordering_independence_and_deterministic_blake3_hex() {
        let d1 = DownstreamAbiDependency::new("zeta", "z_dep", hash_hex(b"z"));
        let d2 = DownstreamAbiDependency::new("alpha", "a_dep", hash_hex(b"a"));
        let d3 = DownstreamAbiDependency::new("mid", "m_dep", hash_hex(b"m"));

        let order_a = vec![d1.clone(), d2.clone(), d3.clone()];
        let order_b = vec![d2.clone(), d3.clone(), d1.clone()];

        let digest_a = canonical_downstream_abi_frontier_digest(&order_a).expect("digest a");
        let digest_b = canonical_downstream_abi_frontier_digest(&order_b).expect("digest b");
        assert_eq!(digest_a, digest_b);
        assert_eq!(digest_a.len(), BLAKE3_HEX_CHARS);
        assert!(digest_a.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        let canonical_a = canonicalize_downstream_dependencies(order_a.clone()).expect("canonical a");
        let canonical_b = canonicalize_downstream_dependencies(order_b.clone()).expect("canonical b");
        assert_eq!(canonical_a, canonical_b);
        assert_eq!(canonical_a.iter().map(|d| d.extern_name.as_str()).collect::<Vec<_>>(), vec![
            "a_dep", "m_dep", "z_dep"
        ]);

        let decision = evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
            previous_dependencies: order_a,
            current_dependencies: order_b,
        })
        .expect("reordered reuse");
        assert_eq!(decision, EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies: 3,
            rlib_body_changed_count: 0,
        });
    }

    #[test]
    fn strict_validation_fails_closed_on_malformed_inputs_and_duplicates() {
        // Proc-macro missing dylib digest fails closed.
        let mut missing_pm = sample_proc_macro_input();
        missing_pm.proc_macro_dylib_blake3 = None;
        assert_eq!(compute_abi_cutoff_digest(&missing_pm), Err(EarlyCutoffError::MissingProcMacroDylibDigest));

        // Non-proc-macro with unexpected dylib digest fails closed.
        let mut unexpected_pm = sample_lib_input();
        unexpected_pm.proc_macro_dylib_blake3 = Some(hash_bytes(b"unexpected"));
        assert!(matches!(
            compute_abi_cutoff_digest(&unexpected_pm),
            Err(EarlyCutoffError::UnexpectedProcMacroDylibDigest { .. })
        ));

        // Unsupported crate type fails closed.
        let mut bad_type = sample_lib_input();
        bad_type.crate_type = "bin".to_string();
        assert!(matches!(compute_abi_cutoff_digest(&bad_type), Err(EarlyCutoffError::UnsupportedCrateType(_))));

        // Uppercase or short BLAKE3 hex fails closed.
        let bad_dep_upper = DownstreamAbiDependency::new("foo", "foo", "AA".repeat(32));
        assert!(matches!(
            validate_downstream_dependency(&bad_dep_upper),
            Err(EarlyCutoffError::InvalidBlake3Hex {
                field: "abi_cutoff_digest_hex",
                ..
            })
        ));
        let bad_dep_rlib =
            DownstreamAbiDependency::new("foo", "foo", hash_hex(b"ok")).with_rlib_artifact_digest("not-hex");
        assert!(matches!(
            validate_downstream_dependency(&bad_dep_rlib),
            Err(EarlyCutoffError::InvalidBlake3Hex {
                field: "rlib_artifact_digest_hex",
                ..
            })
        ));

        // Duplicate extern_name fails closed in frontier and evaluation.
        let dup_deps = vec![
            DownstreamAbiDependency::new("crate_a", "same_extern", hash_hex(b"1")),
            DownstreamAbiDependency::new("crate_b", "same_extern", hash_hex(b"2")),
        ];
        assert_eq!(
            canonical_downstream_abi_frontier_digest(&dup_deps),
            Err(EarlyCutoffError::DuplicateDependency {
                extern_name: "same_extern".to_string()
            })
        );
        assert_eq!(
            evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
                previous_dependencies: dup_deps,
                current_dependencies: Vec::new(),
            }),
            Err(EarlyCutoffError::DuplicateDependency {
                extern_name: "same_extern".to_string()
            })
        );

        // Path-traversal / control characters in identifiers fail closed.
        let mut bad_ident = sample_lib_input();
        bad_ident.crate_name = "../evil".to_string();
        assert!(matches!(
            compute_abi_cutoff_digest(&bad_ident),
            Err(EarlyCutoffError::InvalidIdentifier {
                field: "crate_name",
                ..
            })
        ));
    }
}
