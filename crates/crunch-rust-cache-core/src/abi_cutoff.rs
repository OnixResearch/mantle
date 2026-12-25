#![forbid(unsafe_code)]
//! Pure deterministic Source-Level Public-ABI Interface Hashing & Early-Cutoff
//! Witness Engine (`mantle.rust-abi-interface.v1`).
//!
//! When an upstream Rust crate edits only comments, formatting whitespace,
//! unreferenced private items, or non-`const`/non-generic/non-`#[inline]`/
//! non-`async` function bodies, its public compilation interface is unchanged.
//! [`compute_public_abi_digest`] and [`compute_crate_public_abi_digest`] parse
//! Rust source text into a deterministic token tree, canonicalize the public
//! ABI surface (retaining layouts, private fields of `pub struct`/`pub enum`/
//! `pub union`, `#[repr(...)]`, `#[derive(...)]`, `pub trait` items and default
//! bodies, `pub const fn`, generic `pub fn<T>` / `impl Trait` / `where`,
//! `#[inline]`/`#[inline(always)]`, `pub async fn`, `pub macro_rules!` /
//! `#[macro_export]`, `extern` ABI signatures, and transitively referenced
//! private types/consts), and hash the result into a domain-separated 64-hex
//! BLAKE3 [`AbiInterfaceDigest`].
//!
//! Genuine early-cutoff skips are sealed by the linear, non-forgeable
//! [`VerifiedAbiCutoffHit`] witness, which can ONLY be minted inside this
//! module when `before_abi == after_abi` AND
//! `before_source_blake3 != after_source_blake3`.
//!
//! # Unforgeability Invariants (`VerifiedAbiCutoffHit`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use crunch_rust_cache_core::abi_cutoff::{AbiInterfaceDigest, VerifiedAbiCutoffHit};
//! let _forged = VerifiedAbiCutoffHit {
//!     crate_name: "demo".to_string(),
//!     abi_digest: AbiInterfaceDigest {
//!         schema: "mantle.rust-abi-interface.v1".to_string(),
//!         digest_hex: "00".repeat(32),
//!     },
//!     before_source_blake3_hex: "11".repeat(32),
//!     after_source_blake3_hex: "22".repeat(32),
//!     witness_digest_hex: "33".repeat(32),
//! };
//! ```
//!
//! 2. `Default` construction is rejected:
//! ```compile_fail
//! use crunch_rust_cache_core::abi_cutoff::VerifiedAbiCutoffHit;
//! let _forged = VerifiedAbiCutoffHit::default();
//! ```
//!
//! 3. Linear ownership: `Clone` and `Copy` are not implemented:
//! ```compile_fail
//! use crunch_rust_cache_core::abi_cutoff::VerifiedAbiCutoffHit;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedAbiCutoffHit>();
//! ```
//!
//! 4. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use crunch_rust_cache_core::abi_cutoff::VerifiedAbiCutoffHit;
//! let _forged: VerifiedAbiCutoffHit = serde_json::from_str("{}").unwrap();
//! ```
//!
//! 5. No raw `pub fn new` constructor exists:
//! ```compile_fail
//! use crunch_rust_cache_core::abi_cutoff::VerifiedAbiCutoffHit;
//! let _forged = VerifiedAbiCutoffHit::new();
//! ```

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::BLAKE3_HEX_CHARS;
use crate::MAX_STRING_BYTES;

/// Canonical schema identifier for source-level Rust public-ABI interface digests.
pub const ABI_INTERFACE_SCHEMA_V1: &str = "mantle.rust-abi-interface.v1";

/// Domain-separation prefix for single-file and crate-tree public-ABI digests.
pub const ABI_INTERFACE_DOMAIN: &[u8] = b"mantle.rust-abi-interface.v1";

/// Domain-separation prefix for sealed [`VerifiedAbiCutoffHit`] witness digests.
pub const ABI_CUTOFF_HIT_DOMAIN: &[u8] = b"mantle.rust-abi-cutoff-hit.v1";

/// Domain-separation prefix for canonical downstream ABI dependency frontier keys.
pub const ABI_DEPENDENCY_KEY_DOMAIN: &[u8] = b"mantle.rust-abi-dep-key.v1";

/// Domain-separation prefix for multi-file raw source digests.
const SOURCE_TREE_DOMAIN: &[u8] = b"mantle.rust-abi-source-tree.v1";

/// Maximum source bytes accepted for a single Rust source file (8 MiB).
pub const MAX_ABI_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of `.rs` files accepted in a single crate module tree.
pub const MAX_ABI_CRATE_FILES: usize = 4_096;

/// Maximum delimiter nesting depth accepted by the deterministic Rust lexer.
pub const MAX_ABI_TOKEN_DEPTH: usize = 256;

/// Maximum token count accepted per source file.
pub const MAX_ABI_TOKENS: usize = 512_000;

/// Maximum dependency entries accepted in a downstream ABI dependency frontier.
pub const MAX_ABI_DEPENDENCY_KEYS: usize = 4_096;

/// Maximum byte length of crate names and relative module paths.
pub const MAX_ABI_NAME_BYTES: usize = 512;

const FIELD_SEPARATOR: u8 = 0;

/// Fail-closed error returned by public-ABI extraction, digest validation,
/// dependency frontier hashing, and early-cutoff witness verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbiCutoffError {
    EmptySourceSet,
    SourceTooLarge {
        path: String,
        size_bytes: usize,
        max_bytes: usize,
    },
    TooManyFiles {
        count: usize,
        max: usize,
    },
    InvalidModulePath {
        path: String,
        detail: &'static str,
    },
    TooManyTokens {
        count: usize,
        max: usize,
    },
    NestingDepthExceeded {
        depth: usize,
        max: usize,
    },
    SyntaxError {
        path: String,
        byte_offset: usize,
        detail: &'static str,
    },
    InvalidCrateName {
        name: String,
    },
    InvalidSchema {
        schema: String,
    },
    InvalidBlake3Hex {
        field: &'static str,
        value: String,
    },
    TooManyDependencies {
        count: usize,
        max: usize,
    },
    ConflictingDependency {
        crate_name: String,
    },
    AbiInterfaceChanged {
        before_abi: String,
        after_abi: String,
    },
    IdenticalSourceBytes {
        source_blake3: String,
    },
}

impl AbiCutoffError {
    /// Machine-readable error code for structured diagnostics and receipts.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmptySourceSet => "abi-cutoff-empty-source-set",
            Self::SourceTooLarge { .. } => "abi-cutoff-source-too-large",
            Self::TooManyFiles { .. } => "abi-cutoff-too-many-files",
            Self::InvalidModulePath { .. } => "abi-cutoff-invalid-module-path",
            Self::TooManyTokens { .. } => "abi-cutoff-too-many-tokens",
            Self::NestingDepthExceeded { .. } => "abi-cutoff-nesting-depth-exceeded",
            Self::SyntaxError { .. } => "abi-cutoff-syntax-error",
            Self::InvalidCrateName { .. } => "abi-cutoff-invalid-crate-name",
            Self::InvalidSchema { .. } => "abi-cutoff-invalid-schema",
            Self::InvalidBlake3Hex { .. } => "abi-cutoff-invalid-blake3-hex",
            Self::TooManyDependencies { .. } => "abi-cutoff-too-many-dependencies",
            Self::ConflictingDependency { .. } => "abi-cutoff-conflicting-dependency",
            Self::AbiInterfaceChanged { .. } => "abi-cutoff-interface-changed",
            Self::IdenticalSourceBytes { .. } => "abi-cutoff-identical-source-bytes",
        }
    }
}

impl fmt::Display for AbiCutoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySourceSet => f.write_str(self.code()),
            Self::SourceTooLarge {
                path,
                size_bytes,
                max_bytes,
            } => write!(f, "{}:{path}:{size_bytes}>{max_bytes}", self.code()),
            Self::TooManyFiles { count, max } => write!(f, "{}:{count}>{max}", self.code()),
            Self::InvalidModulePath { path, detail } => write!(f, "{}:{path}:{detail}", self.code()),
            Self::TooManyTokens { count, max } => write!(f, "{}:{count}>{max}", self.code()),
            Self::NestingDepthExceeded { depth, max } => write!(f, "{}:{depth}>{max}", self.code()),
            Self::SyntaxError {
                path,
                byte_offset,
                detail,
            } => write!(f, "{}:{path}@{byte_offset}:{detail}", self.code()),
            Self::InvalidCrateName { name } => write!(f, "{}:{name}", self.code()),
            Self::InvalidSchema { schema } => write!(f, "{}:{schema}", self.code()),
            Self::InvalidBlake3Hex { field, value } => write!(f, "{}:{field}:{value}", self.code()),
            Self::TooManyDependencies { count, max } => write!(f, "{}:{count}>{max}", self.code()),
            Self::ConflictingDependency { crate_name } => write!(f, "{}:{crate_name}", self.code()),
            Self::AbiInterfaceChanged { before_abi, after_abi } => {
                write!(f, "{}:{before_abi}!={after_abi}", self.code())
            }
            Self::IdenticalSourceBytes { source_blake3 } => write!(f, "{}:{source_blake3}", self.code()),
        }
    }
}

impl Error for AbiCutoffError {}

/// Domain-separated 64-hex BLAKE3 digest (`mantle.rust-abi-interface.v1`) of a
/// Rust source file or crate module tree's canonical public-ABI interface.
///
/// Two snapshots produce an identical [`AbiInterfaceDigest`] if and only if
/// their canonical public-ABI interface tokens match exactly.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiInterfaceDigest {
    pub schema: String,
    pub digest_hex: String,
}

impl AbiInterfaceDigest {
    /// Canonical lowercase 64-character hexadecimal BLAKE3 digest.
    #[must_use]
    pub fn as_hex(&self) -> &str {
        &self.digest_hex
    }

    /// Schema identifier (`mantle.rust-abi-interface.v1`).
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Fail closed unless schema and 64-char lowercase BLAKE3 hex are valid.
    pub fn validate(&self) -> Result<(), AbiCutoffError> {
        if self.schema != ABI_INTERFACE_SCHEMA_V1 {
            return Err(AbiCutoffError::InvalidSchema {
                schema: self.schema.clone(),
            });
        }
        validate_blake3_hex(&self.digest_hex, "abi_interface_digest")?;
        Ok(())
    }
}

impl fmt::Display for AbiInterfaceDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.digest_hex)
    }
}

/// Detailed result of extracting and hashing a canonical public-ABI interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbiInterfaceExtraction {
    pub abi_digest: AbiInterfaceDigest,
    pub source_blake3_hex: String,
    pub canonical_interface: String,
    pub preserved_body_count: usize,
    pub stripped_body_count: usize,
    pub stripped_private_item_count: usize,
}

/// Dependency key pairing an upstream crate's name with its canonical
/// [`AbiInterfaceDigest`] alongside its optional full artifact BLAKE3 digest.
///
/// Downstream early-cutoff cache-key planning hashes ONLY
/// `(crate_name, abi_interface_digest)` while retaining
/// `full_artifact_digest_blake3` for provenance and cutoff accounting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiDependencyKey {
    pub crate_name: String,
    pub abi_interface_digest: AbiInterfaceDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_artifact_digest_blake3: Option<String>,
}

impl AbiDependencyKey {
    /// Construct a dependency key from a crate name and public-ABI digest.
    #[must_use]
    pub fn from_abi_digest(crate_name: impl Into<String>, abi_interface_digest: AbiInterfaceDigest) -> Self {
        Self {
            crate_name: crate_name.into(),
            abi_interface_digest,
            full_artifact_digest_blake3: None,
        }
    }

    /// Attach the full upstream artifact/source BLAKE3 digest alongside the ABI digest.
    #[must_use]
    pub fn with_full_artifact_digest(mut self, full_artifact_digest_blake3: impl Into<String>) -> Self {
        self.full_artifact_digest_blake3 = Some(full_artifact_digest_blake3.into());
        self
    }

    /// Validate crate name, ABI digest, and optional full artifact digest.
    pub fn validate(&self) -> Result<(), AbiCutoffError> {
        validate_crate_name(&self.crate_name)?;
        self.abi_interface_digest.validate()?;
        if let Some(artifact_hex) = &self.full_artifact_digest_blake3 {
            validate_blake3_hex(artifact_hex, "full_artifact_digest_blake3")?;
        }
        Ok(())
    }
}

/// Linear, non-forgeable sealed witness proving a genuine early-cutoff cache
/// hit: the upstream crate's raw source bytes changed
/// (`before_source_blake3 != after_source_blake3`), yet its canonical
/// public-ABI interface remained bit-identical (`before_abi == after_abi`).
///
/// This type intentionally has strictly private fields, no `pub fn new`, and
/// implements NONE of `Clone`, `Copy`, `Default`, or `Deserialize`. It can
/// ONLY be minted by [`verify_abi_cutoff_hit`] or
/// [`verify_crate_abi_cutoff_hit`] inside this module.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedAbiCutoffHit {
    crate_name: String,
    abi_digest: AbiInterfaceDigest,
    before_source_blake3_hex: String,
    after_source_blake3_hex: String,
    witness_digest_hex: String,
}

impl VerifiedAbiCutoffHit {
    /// Upstream crate name whose edit was cut off.
    #[must_use]
    pub fn crate_name(&self) -> &str {
        &self.crate_name
    }

    /// The preserved canonical [`AbiInterfaceDigest`] shared by before & after.
    #[must_use]
    pub fn abi_digest(&self) -> &AbiInterfaceDigest {
        &self.abi_digest
    }

    /// Raw BLAKE3 hex digest of the upstream source prior to the edit.
    #[must_use]
    pub fn before_source_blake3_hex(&self) -> &str {
        &self.before_source_blake3_hex
    }

    /// Raw BLAKE3 hex digest of the upstream source after the edit.
    #[must_use]
    pub fn after_source_blake3_hex(&self) -> &str {
        &self.after_source_blake3_hex
    }

    /// Domain-separated 64-hex BLAKE3 digest sealing this early-cutoff witness.
    #[must_use]
    pub fn witness_digest_hex(&self) -> &str {
        &self.witness_digest_hex
    }
}

/// Compute the canonical domain-separated [`AbiInterfaceDigest`] for a single
/// Rust source file.
pub fn compute_public_abi_digest(source: &str) -> Result<AbiInterfaceDigest, AbiCutoffError> {
    extract_public_abi_interface(source).map(|extraction| extraction.abi_digest)
}

/// Extract the canonical public-ABI interface string, stats, raw source BLAKE3,
/// and [`AbiInterfaceDigest`] for a single Rust source file.
pub fn extract_public_abi_interface(source: &str) -> Result<AbiInterfaceExtraction, AbiCutoffError> {
    if source.len() > MAX_ABI_SOURCE_BYTES {
        return Err(AbiCutoffError::SourceTooLarge {
            path: "<source>".to_string(),
            size_bytes: source.len(),
            max_bytes: MAX_ABI_SOURCE_BYTES,
        });
    }
    let source_blake3_hex = blake3::hash(source.as_bytes()).to_hex().to_string();
    let tokens = tokenize_rust(source, "<source>")?;
    let mut stats = CanonicalStats::default();
    let canonical_tokens = canonicalize_module_tokens(&tokens, &mut stats);
    let canonical_interface = render_tokens(&canonical_tokens);

    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_INTERFACE_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(b"single-file");
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, canonical_interface.len());
    hasher.update(canonical_interface.as_bytes());
    let digest_hex = hasher.finalize().to_hex().to_string();
    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);

    Ok(AbiInterfaceExtraction {
        abi_digest: AbiInterfaceDigest {
            schema: ABI_INTERFACE_SCHEMA_V1.to_string(),
            digest_hex,
        },
        source_blake3_hex,
        canonical_interface,
        preserved_body_count: stats.preserved_body_count,
        stripped_body_count: stats.stripped_body_count,
        stripped_private_item_count: stats.stripped_private_item_count,
    })
}

/// Compute the canonical domain-separated [`AbiInterfaceDigest`] across a
/// multi-file Rust crate module tree (`relative_path -> source_text`).
pub fn compute_crate_public_abi_digest(files: &BTreeMap<String, String>) -> Result<AbiInterfaceDigest, AbiCutoffError> {
    extract_crate_public_abi_interface(files).map(|extraction| extraction.abi_digest)
}

/// Extract the canonical public-ABI interface and [`AbiInterfaceDigest`] across
/// a multi-file Rust crate module tree (`relative_path -> source_text`).
pub fn extract_crate_public_abi_interface(
    files: &BTreeMap<String, String>,
) -> Result<AbiInterfaceExtraction, AbiCutoffError> {
    if files.is_empty() {
        return Err(AbiCutoffError::EmptySourceSet);
    }
    if files.len() > MAX_ABI_CRATE_FILES {
        return Err(AbiCutoffError::TooManyFiles {
            count: files.len(),
            max: MAX_ABI_CRATE_FILES,
        });
    }

    let mut abi_hasher = blake3::Hasher::new();
    abi_hasher.update(ABI_INTERFACE_DOMAIN);
    abi_hasher.update(&[FIELD_SEPARATOR]);
    abi_hasher.update(b"crate-tree");
    abi_hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut abi_hasher, files.len());

    let mut src_hasher = blake3::Hasher::new();
    src_hasher.update(SOURCE_TREE_DOMAIN);
    src_hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut src_hasher, files.len());

    let mut combined_interface = String::new();
    let mut stats = CanonicalStats::default();

    for (rel_path, source) in files {
        validate_module_path(rel_path)?;
        if source.len() > MAX_ABI_SOURCE_BYTES {
            return Err(AbiCutoffError::SourceTooLarge {
                path: rel_path.clone(),
                size_bytes: source.len(),
                max_bytes: MAX_ABI_SOURCE_BYTES,
            });
        }

        hash_len(&mut src_hasher, rel_path.len());
        src_hasher.update(rel_path.as_bytes());
        src_hasher.update(&[FIELD_SEPARATOR]);
        hash_len(&mut src_hasher, source.len());
        src_hasher.update(source.as_bytes());

        let tokens = tokenize_rust(source, rel_path)?;
        let canonical_tokens = canonicalize_module_tokens(&tokens, &mut stats);
        let rendered = render_tokens(&canonical_tokens);

        hash_len(&mut abi_hasher, rel_path.len());
        abi_hasher.update(rel_path.as_bytes());
        abi_hasher.update(&[FIELD_SEPARATOR]);
        hash_len(&mut abi_hasher, rendered.len());
        abi_hasher.update(rendered.as_bytes());

        if !combined_interface.is_empty() {
            combined_interface.push('\n');
        }
        combined_interface.push_str("// mod ");
        combined_interface.push_str(rel_path);
        combined_interface.push('\n');
        combined_interface.push_str(&rendered);
    }

    let digest_hex = abi_hasher.finalize().to_hex().to_string();
    let source_blake3_hex = src_hasher.finalize().to_hex().to_string();
    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);
    assert_eq!(source_blake3_hex.len(), BLAKE3_HEX_CHARS);

    Ok(AbiInterfaceExtraction {
        abi_digest: AbiInterfaceDigest {
            schema: ABI_INTERFACE_SCHEMA_V1.to_string(),
            digest_hex,
        },
        source_blake3_hex,
        canonical_interface: combined_interface,
        preserved_body_count: stats.preserved_body_count,
        stripped_body_count: stats.stripped_body_count,
        stripped_private_item_count: stats.stripped_private_item_count,
    })
}

/// Verify and seal a linear [`VerifiedAbiCutoffHit`] witness for a single-file
/// upstream Rust crate edit.
///
/// Fails closed if:
/// - `crate_name` is invalid,
/// - either source fails parsing or exceeds bounds,
/// - `before_abi != after_abi` (`AbiCutoffError::AbiInterfaceChanged`), or
/// - `before_source_blake3 == after_source_blake3` (`AbiCutoffError::IdenticalSourceBytes`).
pub fn verify_abi_cutoff_hit(
    crate_name: &str,
    before_source: &str,
    after_source: &str,
) -> Result<VerifiedAbiCutoffHit, AbiCutoffError> {
    validate_crate_name(crate_name)?;
    let before = extract_public_abi_interface(before_source)?;
    let after = extract_public_abi_interface(after_source)?;
    seal_cutoff_hit(crate_name, before, after)
}

/// Verify and seal a linear [`VerifiedAbiCutoffHit`] witness for a multi-file
/// upstream Rust crate module tree edit.
pub fn verify_crate_abi_cutoff_hit(
    crate_name: &str,
    before_files: &BTreeMap<String, String>,
    after_files: &BTreeMap<String, String>,
) -> Result<VerifiedAbiCutoffHit, AbiCutoffError> {
    validate_crate_name(crate_name)?;
    let before = extract_crate_public_abi_interface(before_files)?;
    let after = extract_crate_public_abi_interface(after_files)?;
    seal_cutoff_hit(crate_name, before, after)
}

fn seal_cutoff_hit(
    crate_name: &str,
    before: AbiInterfaceExtraction,
    after: AbiInterfaceExtraction,
) -> Result<VerifiedAbiCutoffHit, AbiCutoffError> {
    if before.abi_digest != after.abi_digest {
        return Err(AbiCutoffError::AbiInterfaceChanged {
            before_abi: before.abi_digest.digest_hex,
            after_abi: after.abi_digest.digest_hex,
        });
    }
    if before.source_blake3_hex == after.source_blake3_hex {
        return Err(AbiCutoffError::IdenticalSourceBytes {
            source_blake3: before.source_blake3_hex,
        });
    }
    let witness_digest_hex =
        compute_witness_digest(crate_name, &before.abi_digest, &before.source_blake3_hex, &after.source_blake3_hex);
    assert_eq!(witness_digest_hex.len(), BLAKE3_HEX_CHARS);
    Ok(VerifiedAbiCutoffHit {
        crate_name: crate_name.to_string(),
        abi_digest: before.abi_digest,
        before_source_blake3_hex: before.source_blake3_hex,
        after_source_blake3_hex: after.source_blake3_hex,
        witness_digest_hex,
    })
}

fn compute_witness_digest(
    crate_name: &str,
    abi_digest: &AbiInterfaceDigest,
    before_source_blake3_hex: &str,
    after_source_blake3_hex: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_CUTOFF_HIT_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, crate_name.len());
    hasher.update(crate_name.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, abi_digest.digest_hex.len());
    hasher.update(abi_digest.digest_hex.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(before_source_blake3_hex.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(after_source_blake3_hex.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Compute the order-independent canonical 64-hex BLAKE3 frontier digest over
/// downstream dependency keys `(dep_crate_name, dep_abi_interface_digest)`.
///
/// Deliberately excludes `full_artifact_digest_blake3` so upstream private-body
/// edits keep the downstream dependency frontier digest bit-identical while
/// any public-ABI change invalidates it immediately.
pub fn canonical_abi_dependency_frontier_digest(deps: &[AbiDependencyKey]) -> Result<String, AbiCutoffError> {
    if deps.len() > MAX_ABI_DEPENDENCY_KEYS {
        return Err(AbiCutoffError::TooManyDependencies {
            count: deps.len(),
            max: MAX_ABI_DEPENDENCY_KEYS,
        });
    }
    let mut indexed: BTreeMap<&str, &AbiInterfaceDigest> = BTreeMap::new();
    for dep in deps {
        dep.validate()?;
        if let Some(existing) = indexed.insert(dep.crate_name.as_str(), &dep.abi_interface_digest)
            && existing != &dep.abi_interface_digest
        {
            return Err(AbiCutoffError::ConflictingDependency {
                crate_name: dep.crate_name.clone(),
            });
        }
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_DEPENDENCY_KEY_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len(&mut hasher, indexed.len());
    for (crate_name, abi_digest) in indexed {
        hash_len(&mut hasher, crate_name.len());
        hasher.update(crate_name.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
        hash_len(&mut hasher, abi_digest.schema.len());
        hasher.update(abi_digest.schema.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(abi_digest.digest_hex.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
    }
    let digest_hex = hasher.finalize().to_hex().to_string();
    assert_eq!(digest_hex.len(), BLAKE3_HEX_CHARS);
    Ok(digest_hex)
}

// ---------------------------------------------------------------------------
// Deterministic Pure-Rust Lexer & Token-Tree Builder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delim {
    Paren,
    Bracket,
    Brace,
}

impl Delim {
    const fn open_str(self) -> &'static str {
        match self {
            Self::Paren => "(",
            Self::Bracket => "[",
            Self::Brace => "{",
        }
    }

    const fn close_str(self) -> &'static str {
        match self {
            Self::Paren => ")",
            Self::Bracket => "]",
            Self::Brace => "}",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenTree {
    Ident(String),
    Lifetime(String),
    Literal(String),
    Punct(String),
    Group { delim: Delim, tokens: Vec<TokenTree> },
}

fn tokenize_rust(source: &str, path: &str) -> Result<Vec<TokenTree>, AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = 0_usize;
    let mut token_count = 0_usize;
    let mut stack: Vec<(Delim, Vec<TokenTree>)> = Vec::new();
    let mut current: Vec<TokenTree> = Vec::new();

    while pos < len {
        let ch = source[pos..].chars().next().ok_or_else(|| AbiCutoffError::SyntaxError {
            path: path.to_string(),
            byte_offset: pos,
            detail: "unexpected-eof",
        })?;

        // 1. Skip whitespace
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }

        // 2. Line comments (`//`, `///`, `//!`)
        if bytes[pos] == b'/' && pos + 1 < len && bytes[pos + 1] == b'/' {
            pos += 2;
            while pos < len && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }

        // 3. Nested block comments (`/* ... /* ... */ ... */`)
        if bytes[pos] == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
            let start = pos;
            pos += 2;
            let mut depth = 1_usize;
            while pos < len && depth > 0 {
                if bytes[pos] == b'/' && pos + 1 < len && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if bytes[pos] == b'*' && pos + 1 < len && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            if depth != 0 {
                return Err(AbiCutoffError::SyntaxError {
                    path: path.to_string(),
                    byte_offset: start,
                    detail: "unterminated-block-comment",
                });
            }
            continue;
        }

        token_count = token_count.saturating_add(1);
        if token_count > MAX_ABI_TOKENS {
            return Err(AbiCutoffError::TooManyTokens {
                count: token_count,
                max: MAX_ABI_TOKENS,
            });
        }

        // 4. Delimiters
        if let Some(open_delim) = match bytes[pos] {
            b'(' => Some(Delim::Paren),
            b'[' => Some(Delim::Bracket),
            b'{' => Some(Delim::Brace),
            _ => None,
        } {
            if stack.len() >= MAX_ABI_TOKEN_DEPTH {
                return Err(AbiCutoffError::NestingDepthExceeded {
                    depth: stack.len() + 1,
                    max: MAX_ABI_TOKEN_DEPTH,
                });
            }
            stack.push((open_delim, core::mem::take(&mut current)));
            pos += 1;
            continue;
        }

        if let Some(close_delim) = match bytes[pos] {
            b')' => Some(Delim::Paren),
            b']' => Some(Delim::Bracket),
            b'}' => Some(Delim::Brace),
            _ => None,
        } {
            let Some((open_delim, mut parent)) = stack.pop() else {
                return Err(AbiCutoffError::SyntaxError {
                    path: path.to_string(),
                    byte_offset: pos,
                    detail: "unexpected-closing-delimiter",
                });
            };
            if open_delim != close_delim {
                return Err(AbiCutoffError::SyntaxError {
                    path: path.to_string(),
                    byte_offset: pos,
                    detail: "mismatched-delimiter",
                });
            }
            let group_tokens = core::mem::replace(&mut current, Vec::new());
            parent.push(TokenTree::Group {
                delim: open_delim,
                tokens: group_tokens,
            });
            current = parent;
            pos += 1;
            continue;
        }

        // 5. Raw strings (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) & raw idents (`r#ident`)
        if let Some((tok, next_pos)) = try_lex_raw_or_prefixed_literal(source, pos, path)? {
            current.push(tok);
            pos = next_pos;
            continue;
        }

        // 6. Normal string literal (`"..."`)
        if bytes[pos] == b'"' {
            let (lit, next_pos) = lex_quoted_string(source, pos, pos, path)?;
            current.push(TokenTree::Literal(lit));
            pos = next_pos;
            continue;
        }

        // 7. Char literal (`'a'`, `'\n'`) vs lifetime (`'a`, `'static`, `'_`)
        if bytes[pos] == b'\'' {
            let (tok, next_pos) = lex_char_or_lifetime(source, pos, path)?;
            current.push(tok);
            pos = next_pos;
            continue;
        }

        // 8. Numeric literals
        if bytes[pos].is_ascii_digit() {
            let (lit, next_pos) = lex_number(source, pos);
            current.push(TokenTree::Literal(lit));
            pos = next_pos;
            continue;
        }

        // 9. Identifiers & keywords
        if is_ident_start(ch) {
            let start = pos;
            pos += ch.len_utf8();
            while pos < len {
                if let Some(c) = source[pos..].chars().next()
                    && is_ident_continue(c)
                {
                    pos += c.len_utf8();
                } else {
                    break;
                }
            }
            current.push(TokenTree::Ident(source[start..pos].to_string()));
            continue;
        }

        // 10. Multi-char & single-char punctuation
        let (punct, next_pos) = lex_punct(source, pos);
        current.push(TokenTree::Punct(punct));
        pos = next_pos;
    }

    if !stack.is_empty() {
        return Err(AbiCutoffError::SyntaxError {
            path: path.to_string(),
            byte_offset: len,
            detail: "unclosed-delimiter",
        });
    }

    Ok(current)
}

fn try_lex_raw_or_prefixed_literal(
    source: &str,
    pos: usize,
    path: &str,
) -> Result<Option<(TokenTree, usize)>, AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();

    // `b"..."`, `b'...'`, `c"..."`
    if (bytes[pos] == b'b' || bytes[pos] == b'c') && pos + 1 < len {
        if bytes[pos + 1] == b'"' {
            let (lit, next_pos) = lex_quoted_string(source, pos, pos + 1, path)?;
            return Ok(Some((TokenTree::Literal(lit), next_pos)));
        }
        if bytes[pos] == b'b' && bytes[pos + 1] == b'\'' {
            let (lit, next_pos) = lex_byte_char_literal(source, pos, path)?;
            return Ok(Some((TokenTree::Literal(lit), next_pos)));
        }
    }

    // Raw strings: `r"..."`, `r#"..."#`, `br"..."`, `br#"..."#`, `cr"..."`, `cr#"..."#`
    let raw_prefix_len = if bytes[pos] == b'r' {
        Some(1_usize)
    } else if (bytes[pos] == b'b' || bytes[pos] == b'c') && pos + 1 < len && bytes[pos + 1] == b'r' {
        Some(2_usize)
    } else {
        None
    };

    if let Some(prefix_len) = raw_prefix_len {
        let mut cursor = pos + prefix_len;
        let mut hashes = 0_usize;
        while cursor < len && bytes[cursor] == b'#' {
            hashes += 1;
            cursor += 1;
        }
        if cursor < len && bytes[cursor] == b'"' {
            let (lit, next_pos) = lex_raw_string(source, pos, cursor + 1, hashes, path)?;
            return Ok(Some((TokenTree::Literal(lit), next_pos)));
        }
        // Raw identifier `r#ident`
        if prefix_len == 1
            && hashes == 1
            && cursor < len
            && let Some(first_ch) = source[cursor..].chars().next()
            && is_ident_start(first_ch)
        {
            let mut end = cursor + first_ch.len_utf8();
            while end < len {
                if let Some(c) = source[end..].chars().next()
                    && is_ident_continue(c)
                {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            return Ok(Some((TokenTree::Ident(source[pos..end].to_string()), end)));
        }
    }

    Ok(None)
}

fn lex_quoted_string(
    source: &str,
    lit_start: usize,
    quote_pos: usize,
    path: &str,
) -> Result<(String, usize), AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = quote_pos + 1;
    while pos < len {
        if bytes[pos] == b'\\' {
            pos = pos.saturating_add(2);
            continue;
        }
        if bytes[pos] == b'"' {
            pos += 1;
            // Consume optional literal suffix if present.
            pos = consume_ident_suffix(source, pos);
            return Ok((source[lit_start..pos].to_string(), pos));
        }
        pos += 1;
    }
    Err(AbiCutoffError::SyntaxError {
        path: path.to_string(),
        byte_offset: lit_start,
        detail: "unterminated-string-literal",
    })
}

fn lex_raw_string(
    source: &str,
    lit_start: usize,
    body_start: usize,
    hashes: usize,
    path: &str,
) -> Result<(String, usize), AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = body_start;
    while pos < len {
        if bytes[pos] == b'"' {
            let mut matched = 0_usize;
            while matched < hashes && pos + 1 + matched < len && bytes[pos + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                let end = consume_ident_suffix(source, pos + 1 + hashes);
                return Ok((source[lit_start..end].to_string(), end));
            }
        }
        pos += 1;
    }
    Err(AbiCutoffError::SyntaxError {
        path: path.to_string(),
        byte_offset: lit_start,
        detail: "unterminated-raw-string-literal",
    })
}

fn lex_byte_char_literal(source: &str, start: usize, path: &str) -> Result<(String, usize), AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = start + 2; // after `b'`
    if pos >= len {
        return Err(AbiCutoffError::SyntaxError {
            path: path.to_string(),
            byte_offset: start,
            detail: "unterminated-byte-char-literal",
        });
    }
    if bytes[pos] == b'\\' {
        pos += 1;
        while pos < len && bytes[pos] != b'\'' {
            if bytes[pos] == b'\\' {
                pos = pos.saturating_add(2);
            } else {
                pos += 1;
            }
        }
    } else {
        pos += 1;
    }
    if pos < len && bytes[pos] == b'\'' {
        let end = consume_ident_suffix(source, pos + 1);
        return Ok((source[start..end].to_string(), end));
    }
    Err(AbiCutoffError::SyntaxError {
        path: path.to_string(),
        byte_offset: start,
        detail: "unterminated-byte-char-literal",
    })
}

fn lex_char_or_lifetime(source: &str, start: usize, path: &str) -> Result<(TokenTree, usize), AbiCutoffError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let after_quote = start + 1;
    if after_quote >= len {
        return Err(AbiCutoffError::SyntaxError {
            path: path.to_string(),
            byte_offset: start,
            detail: "unterminated-char-or-lifetime",
        });
    }

    // Escaped char literal: `'\n'`, `'\''`, `'\u{...}'`, `'\x7f'`
    if bytes[after_quote] == b'\\' {
        let mut pos = after_quote + 2;
        while pos < len && bytes[pos] != b'\'' {
            if bytes[pos] == b'\n' {
                return Err(AbiCutoffError::SyntaxError {
                    path: path.to_string(),
                    byte_offset: start,
                    detail: "unterminated-char-literal",
                });
            }
            pos += 1;
        }
        if pos < len && bytes[pos] == b'\'' {
            let end = consume_ident_suffix(source, pos + 1);
            return Ok((TokenTree::Literal(source[start..end].to_string()), end));
        }
        return Err(AbiCutoffError::SyntaxError {
            path: path.to_string(),
            byte_offset: start,
            detail: "unterminated-char-literal",
        });
    }

    // Single non-escape char literal: `'x'`
    if let Some(ch) = source[after_quote..].chars().next()
        && ch != '\''
        && ch != '\n'
    {
        let after_ch = after_quote + ch.len_utf8();
        if after_ch < len && bytes[after_ch] == b'\'' {
            let end = consume_ident_suffix(source, after_ch + 1);
            return Ok((TokenTree::Literal(source[start..end].to_string()), end));
        }
    }

    // Lifetime token: `'a`, `'static`, `'_`, `'r#ident`
    if let Some(first_ch) = source[after_quote..].chars().next()
        && is_ident_start(first_ch)
    {
        let mut end = after_quote + first_ch.len_utf8();
        if first_ch == 'r' && end < len && bytes[end] == b'#' {
            end += 1;
        }
        while end < len {
            if let Some(c) = source[end..].chars().next()
                && is_ident_continue(c)
            {
                end += c.len_utf8();
            } else {
                break;
            }
        }
        return Ok((TokenTree::Lifetime(source[start..end].to_string()), end));
    }

    Err(AbiCutoffError::SyntaxError {
        path: path.to_string(),
        byte_offset: start,
        detail: "invalid-char-or-lifetime",
    })
}

fn lex_number(source: &str, start: usize) -> (String, usize) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = start;

    let is_radix =
        bytes[pos] == b'0' && pos + 1 < len && matches!(bytes[pos + 1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B');
    if is_radix {
        pos += 2;
        while pos < len && (bytes[pos].is_ascii_hexdigit() || bytes[pos] == b'_') {
            pos += 1;
        }
        pos = consume_ident_suffix(source, pos);
        return (source[start..pos].to_string(), pos);
    }

    while pos < len && (bytes[pos].is_ascii_digit() || bytes[pos] == b'_') {
        pos += 1;
    }

    // Float decimal part (not `..` range and not `.method()` call)
    if pos < len && bytes[pos] == b'.' {
        let next_is_dot = pos + 1 < len && bytes[pos + 1] == b'.';
        let next_is_ident = pos + 1 < len && source[pos + 1..].chars().next().is_some_and(is_ident_start);
        if !next_is_dot && !next_is_ident {
            pos += 1;
            while pos < len && (bytes[pos].is_ascii_digit() || bytes[pos] == b'_') {
                pos += 1;
            }
        }
    }

    // Exponent part (`e+10`, `E-3`)
    if pos < len && matches!(bytes[pos], b'e' | b'E') {
        let exp_start = pos;
        pos += 1;
        if pos < len && matches!(bytes[pos], b'+' | b'-') {
            pos += 1;
        }
        let digits_start = pos;
        while pos < len && (bytes[pos].is_ascii_digit() || bytes[pos] == b'_') {
            pos += 1;
        }
        if pos == digits_start {
            pos = exp_start;
        }
    }

    pos = consume_ident_suffix(source, pos);
    (source[start..pos].to_string(), pos)
}

fn lex_punct(source: &str, pos: usize) -> (String, usize) {
    let rest = &source[pos..];
    for multi in [
        "..=", "<<=", ">>=", "...", "::", "->", "=>", "..", "<=", ">=", "==", "!=", "&&", "||", "<<", ">>", "+=", "-=",
        "*=", "/=", "%=", "&=", "|=", "^=",
    ] {
        if rest.starts_with(multi) {
            return (multi.to_string(), pos + multi.len());
        }
    }
    let ch = rest.chars().next().unwrap_or('\0');
    let next = pos + ch.len_utf8();
    (source[pos..next].to_string(), next)
}

fn consume_ident_suffix(source: &str, mut pos: usize) -> usize {
    let len = source.len();
    if pos < len
        && let Some(ch) = source[pos..].chars().next()
        && is_ident_start(ch)
    {
        pos += ch.len_utf8();
        while pos < len {
            if let Some(c) = source[pos..].chars().next()
                && is_ident_continue(c)
            {
                pos += c.len_utf8();
            } else {
                break;
            }
        }
    }
    pos
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

// ---------------------------------------------------------------------------
// Public-ABI AST / Token-Tree Canonicalizer
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct CanonicalStats {
    preserved_body_count: usize,
    stripped_body_count: usize,
    stripped_private_item_count: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct AttrFlags {
    is_inline: bool,
    is_macro_export: bool,
    is_symbol_exported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisibilityKind {
    Public,
    Restricted,
    Private,
}

#[derive(Debug, Clone)]
enum ParsedModuleEntry {
    Kept(Vec<TokenTree>),
    CandidatePrivate {
        defined_names: Vec<String>,
        tokens: Vec<TokenTree>,
        is_glob_use: bool,
    },
}

fn canonicalize_module_tokens(tokens: &[TokenTree], stats: &mut CanonicalStats) -> Vec<TokenTree> {
    let mut output = Vec::new();
    let mut index = 0_usize;

    // 1. Leading inner attributes `#![...]`
    while index + 2 < tokens.len()
        && is_punct(&tokens[index], "#")
        && is_punct(&tokens[index + 1], "!")
        && let TokenTree::Group {
            delim: Delim::Bracket,
            tokens: inner,
        } = &tokens[index + 2]
    {
        if !is_doc_attr_tokens(inner) {
            output.push(tokens[index].clone());
            output.push(tokens[index + 1].clone());
            output.push(tokens[index + 2].clone());
        }
        index += 3;
    }

    // 2. Parse all items in the module
    let mut entries = Vec::new();
    while index < tokens.len() {
        let (entry, next_index) = parse_and_canonicalize_item(tokens, index, false, false, stats);
        entries.push(entry);
        index = next_index.max(index + 1);
    }

    // 3. Fixed-point closure: retain private types/consts/uses/macros transitively referenced by kept
    //    public items, strip all unreferenced private items.
    let mut referenced_idents = BTreeSet::new();
    for entry in &entries {
        if let ParsedModuleEntry::Kept(item_tokens) = entry {
            collect_idents(item_tokens, &mut referenced_idents);
        }
    }

    let mut retained_private: Vec<bool> = vec![false; entries.len()];
    let max_passes = entries.len().saturating_add(1);
    for _pass in 0..max_passes {
        let mut changed = false;
        for (idx, entry) in entries.iter().enumerate() {
            if retained_private[idx] {
                continue;
            }
            if let ParsedModuleEntry::CandidatePrivate {
                defined_names,
                tokens: item_tokens,
                is_glob_use,
            } = entry
            {
                let should_retain =
                    *is_glob_use || defined_names.iter().any(|name| referenced_idents.contains(name.as_str()));
                if should_retain {
                    retained_private[idx] = true;
                    collect_idents(item_tokens, &mut referenced_idents);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    for (idx, entry) in entries.into_iter().enumerate() {
        match entry {
            ParsedModuleEntry::Kept(item_tokens) => output.extend(item_tokens),
            ParsedModuleEntry::CandidatePrivate {
                tokens: item_tokens, ..
            } => {
                if retained_private[idx] {
                    output.extend(item_tokens);
                } else {
                    stats.stripped_private_item_count = stats.stripped_private_item_count.saturating_add(1);
                }
            }
        }
    }

    output
}

fn parse_and_canonicalize_item(
    tokens: &[TokenTree],
    start: usize,
    in_trait_or_extern: bool,
    enclosing_is_generic: bool,
    stats: &mut CanonicalStats,
) -> (ParsedModuleEntry, usize) {
    let mut idx = start;
    let mut kept_attrs = Vec::new();
    let mut attr_flags = AttrFlags::default();

    // Collect outer attributes `#[...]`
    while idx + 1 < tokens.len()
        && is_punct(&tokens[idx], "#")
        && let TokenTree::Group {
            delim: Delim::Bracket,
            tokens: inner,
        } = &tokens[idx + 1]
    {
        classify_attr_tokens(inner, &mut attr_flags);
        if !is_doc_attr_tokens(inner) {
            kept_attrs.push(tokens[idx].clone());
            kept_attrs.push(tokens[idx + 1].clone());
        }
        idx += 2;
    }

    if idx >= tokens.len() {
        return (ParsedModuleEntry::Kept(kept_attrs), idx);
    }

    // Parse visibility (`pub`, `pub(...)`, or private)
    let vis_start = idx;
    let visibility = if is_ident(&tokens[idx], "pub") {
        idx += 1;
        if idx < tokens.len()
            && matches!(&tokens[idx], TokenTree::Group {
                delim: Delim::Paren,
                ..
            })
        {
            idx += 1;
            VisibilityKind::Restricted
        } else {
            VisibilityKind::Public
        }
    } else {
        VisibilityKind::Private
    };
    let vis_tokens = &tokens[vis_start..idx];

    if idx >= tokens.len() {
        let mut raw = kept_attrs;
        raw.extend_from_slice(vis_tokens);
        return (ParsedModuleEntry::Kept(raw), idx);
    }

    let is_public = visibility == VisibilityKind::Public || in_trait_or_extern;
    let is_exported = is_public || attr_flags.is_symbol_exported || attr_flags.is_macro_export;

    // Scan leading item modifiers: `default`, `const`, `async`, `auto`, `extern ["ABI"]`, and safety
    // qualifier.
    let body_start = idx;
    let mut scan = idx;
    let mut is_const_mod = false;
    let mut is_async_mod = false;
    let mut saw_extern = false;

    while scan < tokens.len() {
        match &tokens[scan] {
            TokenTree::Ident(kw) if kw == "default" || kw == "auto" || kw == "unsafe" => {
                scan += 1;
            }
            TokenTree::Ident(kw) if kw == "const" => {
                // Distinguish `const fn` from `const FOO: T = ...;`
                if scan + 1 < tokens.len() && is_fn_modifier_or_fn(&tokens[scan + 1]) {
                    is_const_mod = true;
                    scan += 1;
                } else {
                    break;
                }
            }
            TokenTree::Ident(kw) if kw == "async" => {
                is_async_mod = true;
                scan += 1;
            }
            TokenTree::Ident(kw) if kw == "extern" => {
                saw_extern = true;
                scan += 1;
                if scan < tokens.len() && matches!(&tokens[scan], TokenTree::Literal(_)) {
                    scan += 1;
                }
            }
            _ => break,
        }
    }

    // Dispatch based on the item keyword at `scan`
    if saw_extern && scan < tokens.len() && is_ident(&tokens[scan], "crate") {
        let end = find_semicolon_end(tokens, scan);
        let mut out = kept_attrs;
        out.extend_from_slice(vis_tokens);
        out.extend_from_slice(&tokens[body_start..end]);
        let name = extract_extern_crate_name(&tokens[scan..end]);
        return if is_public {
            (ParsedModuleEntry::Kept(out), end)
        } else {
            (
                ParsedModuleEntry::CandidatePrivate {
                    defined_names: name.into_iter().collect(),
                    tokens: out,
                    is_glob_use: false,
                },
                end,
            )
        };
    }

    if saw_extern
        && scan < tokens.len()
        && let TokenTree::Group {
            delim: Delim::Brace,
            tokens: foreign_tokens,
        } = &tokens[scan]
    {
        let end = scan + 1;
        let canonical_foreign = canonicalize_foreign_mod(foreign_tokens, stats);
        if canonical_foreign.is_empty() {
            return (ParsedModuleEntry::Kept(Vec::new()), end);
        }
        let mut out = kept_attrs;
        out.extend_from_slice(vis_tokens);
        out.extend_from_slice(&tokens[body_start..scan]);
        out.push(TokenTree::Group {
            delim: Delim::Brace,
            tokens: canonical_foreign,
        });
        return (ParsedModuleEntry::Kept(out), end);
    }

    if scan < tokens.len() {
        if let TokenTree::Ident(keyword) = &tokens[scan] {
            match keyword.as_str() {
                "fn" => {
                    return canonicalize_fn_item(
                        tokens,
                        FnParseCtx {
                            kept_attrs,
                            vis_tokens,
                            body_start,
                            fn_kw_pos: scan,
                            is_exported,
                            is_const_fn: is_const_mod,
                            is_async_fn: is_async_mod,
                            is_inline: attr_flags.is_inline,
                            enclosing_is_generic,
                            in_trait_default_context: in_trait_or_extern,
                        },
                        stats,
                    );
                }
                "struct" | "enum" | "union" => {
                    let end = find_item_end(tokens, scan);
                    let defined_name = ident_at(tokens, scan + 1).map(str::to_string);
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
                    return if is_public {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: defined_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                "trait" => {
                    let end = find_item_end(tokens, scan);
                    let defined_name = ident_at(tokens, scan + 1).map(str::to_string);
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    // Preserve full trait definition including supertraits, associated items,
                    // and default method bodies (strip only doc attrs).
                    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
                    return if is_public {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: defined_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                "impl" => {
                    return canonicalize_impl_item(tokens, kept_attrs, vis_tokens, body_start, scan, stats);
                }
                "type" | "const" | "static" => {
                    let end = find_semicolon_end(tokens, scan);
                    let defined_name = extract_named_decl_ident(tokens, scan + 1);
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
                    return if is_exported {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: defined_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                "use" => {
                    let end = find_semicolon_end(tokens, scan);
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend_from_slice(&tokens[body_start..end]);
                    return if is_public {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        let (names, is_glob) = extract_use_defined_names(&tokens[scan + 1..end]);
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: names,
                                tokens: out,
                                is_glob_use: is_glob,
                            },
                            end,
                        )
                    };
                }
                "mod" => {
                    let end = find_item_end(tokens, scan);
                    let mod_name = ident_at(tokens, scan + 1).map(str::to_string);
                    // Inline module: `mod name { ... }`
                    if end > scan
                        && let TokenTree::Group {
                            delim: Delim::Brace,
                            tokens: mod_body,
                        } = &tokens[end - 1]
                    {
                        let canonical_body = canonicalize_module_tokens(mod_body, stats);
                        if is_public {
                            let mut out = kept_attrs;
                            out.extend_from_slice(vis_tokens);
                            out.extend_from_slice(&tokens[body_start..end - 1]);
                            out.push(TokenTree::Group {
                                delim: Delim::Brace,
                                tokens: canonical_body,
                            });
                            return (ParsedModuleEntry::Kept(out), end);
                        }
                        if canonical_body.is_empty() {
                            stats.stripped_private_item_count = stats.stripped_private_item_count.saturating_add(1);
                            return (ParsedModuleEntry::Kept(Vec::new()), end);
                        }
                        let mut out = kept_attrs;
                        out.extend_from_slice(vis_tokens);
                        out.extend_from_slice(&tokens[body_start..end - 1]);
                        out.push(TokenTree::Group {
                            delim: Delim::Brace,
                            tokens: canonical_body,
                        });
                        // If a private inline mod contains exported macros, trait impls,
                        // or `pub` items that could be re-exported, keep it if referenced
                        // or if it contains macro_export / trait impls.
                        let has_always_exported = contains_macro_export_or_trait_impl(mod_body);
                        return if has_always_exported {
                            (ParsedModuleEntry::Kept(out), end)
                        } else {
                            (
                                ParsedModuleEntry::CandidatePrivate {
                                    defined_names: mod_name.into_iter().collect(),
                                    tokens: out,
                                    is_glob_use: false,
                                },
                                end,
                            )
                        };
                    }
                    // External module declaration: `mod foo;`
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend_from_slice(&tokens[body_start..end]);
                    return if is_public {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: mod_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                "macro_rules" => {
                    let end = find_macro_end(tokens, scan);
                    let macro_name = if scan + 2 < end && is_punct(&tokens[scan + 1], "!") {
                        ident_at(tokens, scan + 2).map(str::to_string)
                    } else {
                        None
                    };
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
                    return if is_exported {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: macro_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                "macro" => {
                    let end = find_item_end(tokens, scan);
                    let macro_name = ident_at(tokens, scan + 1).map(str::to_string);
                    let mut out = kept_attrs;
                    out.extend_from_slice(vis_tokens);
                    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
                    return if is_exported {
                        (ParsedModuleEntry::Kept(out), end)
                    } else {
                        (
                            ParsedModuleEntry::CandidatePrivate {
                                defined_names: macro_name.into_iter().collect(),
                                tokens: out,
                                is_glob_use: false,
                            },
                            end,
                        )
                    };
                }
                _ => {}
            }
        }
    }

    // Fallback: macro invocation or unrecognized item -> preserve fail-closed
    let end = find_macro_or_item_end(tokens, scan);
    let mut out = kept_attrs;
    out.extend_from_slice(vis_tokens);
    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
    (ParsedModuleEntry::Kept(out), end)
}

struct FnParseCtx<'a> {
    kept_attrs: Vec<TokenTree>,
    vis_tokens: &'a [TokenTree],
    body_start: usize,
    fn_kw_pos: usize,
    is_exported: bool,
    is_const_fn: bool,
    is_async_fn: bool,
    is_inline: bool,
    enclosing_is_generic: bool,
    in_trait_default_context: bool,
}

fn canonicalize_fn_item(
    tokens: &[TokenTree],
    ctx: FnParseCtx<'_>,
    stats: &mut CanonicalStats,
) -> (ParsedModuleEntry, usize) {
    let end = find_item_end(tokens, ctx.fn_kw_pos);
    let fn_name = ident_at(tokens, ctx.fn_kw_pos + 1).map(str::to_string);

    let has_body_brace = end > ctx.fn_kw_pos
        && matches!(&tokens[end - 1], TokenTree::Group {
            delim: Delim::Brace,
            ..
        });

    let sig_end = if has_body_brace { end - 1 } else { end };
    let sig_tokens = &tokens[ctx.fn_kw_pos..sig_end];
    let fn_is_generic = fn_signature_is_generic(sig_tokens);

    let must_preserve_body = ctx.is_const_fn
        || ctx.is_async_fn
        || ctx.is_inline
        || fn_is_generic
        || ctx.enclosing_is_generic
        || ctx.in_trait_default_context;

    let mut out = ctx.kept_attrs;
    out.extend_from_slice(ctx.vis_tokens);
    out.extend(strip_doc_attrs_recursive(&tokens[ctx.body_start..sig_end]));

    if has_body_brace {
        if must_preserve_body {
            if ctx.is_exported {
                stats.preserved_body_count = stats.preserved_body_count.saturating_add(1);
            }
            if let TokenTree::Group {
                delim: Delim::Brace,
                tokens: body_tokens,
            } = &tokens[end - 1]
            {
                out.push(TokenTree::Group {
                    delim: Delim::Brace,
                    tokens: strip_doc_attrs_recursive(body_tokens),
                });
            }
        } else {
            if ctx.is_exported {
                stats.stripped_body_count = stats.stripped_body_count.saturating_add(1);
            }
            out.push(TokenTree::Group {
                delim: Delim::Brace,
                tokens: Vec::new(),
            });
        }
    }

    if ctx.is_exported {
        (ParsedModuleEntry::Kept(out), end)
    } else {
        (
            ParsedModuleEntry::CandidatePrivate {
                defined_names: fn_name.into_iter().collect(),
                tokens: out,
                is_glob_use: false,
            },
            end,
        )
    }
}

fn canonicalize_impl_item(
    tokens: &[TokenTree],
    kept_attrs: Vec<TokenTree>,
    vis_tokens: &[TokenTree],
    body_start: usize,
    impl_kw_pos: usize,
    stats: &mut CanonicalStats,
) -> (ParsedModuleEntry, usize) {
    let end = find_item_end(tokens, impl_kw_pos);
    if end <= impl_kw_pos {
        return (ParsedModuleEntry::Kept(Vec::new()), end);
    }

    let Some(TokenTree::Group {
        delim: Delim::Brace,
        tokens: impl_body,
    }) = tokens.get(end - 1)
    else {
        let mut out = kept_attrs;
        out.extend_from_slice(vis_tokens);
        out.extend(strip_doc_attrs_recursive(&tokens[body_start..end]));
        return (ParsedModuleEntry::Kept(out), end);
    };

    let header = &tokens[impl_kw_pos..end - 1];
    let impl_is_generic = impl_header_is_generic(header);
    let is_trait_impl = impl_header_is_trait_impl(header);

    let mut body_out = Vec::new();
    let mut b_idx = 0_usize;
    let mut kept_entries = Vec::new();
    let mut referenced_idents = BTreeSet::new();

    while b_idx < impl_body.len() {
        let (entry, next_b) = parse_and_canonicalize_item(impl_body, b_idx, is_trait_impl, impl_is_generic, stats);
        if let ParsedModuleEntry::Kept(ref item_toks) = entry {
            collect_idents(item_toks, &mut referenced_idents);
        }
        kept_entries.push(entry);
        b_idx = next_b.max(b_idx + 1);
    }

    // Retain any private associated helper referenced by a kept generic/inline/const
    // method in the same impl block; strip unreferenced private inherent methods.
    let mut retained_private = vec![false; kept_entries.len()];
    let max_passes = kept_entries.len().saturating_add(1);
    for _ in 0..max_passes {
        let mut changed = false;
        for (idx, entry) in kept_entries.iter().enumerate() {
            if retained_private[idx] {
                continue;
            }
            if let ParsedModuleEntry::CandidatePrivate {
                defined_names,
                tokens: item_toks,
                is_glob_use,
            } = entry
            {
                if *is_glob_use || defined_names.iter().any(|n| referenced_idents.contains(n.as_str())) {
                    retained_private[idx] = true;
                    collect_idents(item_toks, &mut referenced_idents);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    for (idx, entry) in kept_entries.into_iter().enumerate() {
        match entry {
            ParsedModuleEntry::Kept(toks) => body_out.extend(toks),
            ParsedModuleEntry::CandidatePrivate { tokens: toks, .. } => {
                if retained_private[idx] {
                    body_out.extend(toks);
                } else {
                    stats.stripped_private_item_count = stats.stripped_private_item_count.saturating_add(1);
                }
            }
        }
    }

    if !is_trait_impl && body_out.is_empty() {
        return (ParsedModuleEntry::Kept(Vec::new()), end);
    }

    let mut out = kept_attrs;
    out.extend_from_slice(vis_tokens);
    out.extend(strip_doc_attrs_recursive(&tokens[body_start..end - 1]));
    out.push(TokenTree::Group {
        delim: Delim::Brace,
        tokens: body_out,
    });
    (ParsedModuleEntry::Kept(out), end)
}

fn canonicalize_foreign_mod(foreign_tokens: &[TokenTree], stats: &mut CanonicalStats) -> Vec<TokenTree> {
    let mut out = Vec::new();
    let mut idx = 0_usize;
    while idx < foreign_tokens.len() {
        let (entry, next_idx) = parse_and_canonicalize_item(foreign_tokens, idx, false, false, stats);
        if let ParsedModuleEntry::Kept(toks) = entry {
            out.extend(toks);
        } else {
            stats.stripped_private_item_count = stats.stripped_private_item_count.saturating_add(1);
        }
        idx = next_idx.max(idx + 1);
    }
    out
}

fn fn_signature_is_generic(sig_tokens: &[TokenTree]) -> bool {
    // Check for `<...>` generics right after `fn <name>`
    let mut idx = 0_usize;
    if idx < sig_tokens.len() && is_ident(&sig_tokens[idx], "fn") {
        idx += 1;
    }
    if idx < sig_tokens.len() && matches!(&sig_tokens[idx], TokenTree::Ident(_)) {
        idx += 1;
    }
    if idx < sig_tokens.len() && is_punct(&sig_tokens[idx], "<") {
        // Any `<...>` generic parameter list (including lifetimes or const/type params)
        // Check whether there is a non-lifetime parameter (type or const generic).
        // Lifetime-only generics (`fn foo<'a>(&'a self)`) do NOT trigger cross-crate
        // monomorphization, whereas type (`<T>`) and const (`<const N: usize>`) generics DO!
        if angle_generics_have_type_or_const_param(&sig_tokens[idx..]) {
            return true;
        }
    }
    // Check for `where` clause or `impl Trait` in parameters / return type
    contains_keyword_in_sig(sig_tokens, "where") || contains_keyword_in_sig(sig_tokens, "impl")
}

fn angle_generics_have_type_or_const_param(tokens: &[TokenTree]) -> bool {
    if tokens.is_empty() || !is_punct(&tokens[0], "<") {
        return false;
    }
    let mut depth = 0_usize;
    let mut idx = 0_usize;
    while idx < tokens.len() {
        if is_punct(&tokens[idx], "<") {
            depth += 1;
        } else if is_punct(&tokens[idx], ">") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
        } else if is_punct(&tokens[idx], ">>") {
            depth = depth.saturating_sub(2);
            if depth == 0 {
                break;
            }
        } else if depth == 1 {
            // Inside top-level `<...>`: any `Ident` (type param or `const N`) indicates
            // monomorphized generic; lifetimes (`'a`) and `,` / `:` / `+` alone do not.
            if matches!(&tokens[idx], TokenTree::Ident(_)) {
                return true;
            }
        }
        idx += 1;
    }
    false
}

fn contains_keyword_in_sig(tokens: &[TokenTree], keyword: &str) -> bool {
    for tok in tokens {
        match tok {
            TokenTree::Ident(id) if id == keyword => return true,
            TokenTree::Group { tokens: inner, .. } => {
                if contains_keyword_in_sig(inner, keyword) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn impl_header_is_generic(header: &[TokenTree]) -> bool {
    if header.len() >= 2 && is_ident(&header[0], "impl") && is_punct(&header[1], "<") {
        if angle_generics_have_type_or_const_param(&header[1..]) {
            return true;
        }
    }
    contains_keyword_in_sig(header, "where")
}

fn impl_header_is_trait_impl(header: &[TokenTree]) -> bool {
    let mut angle_depth = 0_usize;
    for tok in header {
        if is_punct(tok, "<") {
            angle_depth += 1;
        } else if is_punct(tok, ">") {
            angle_depth = angle_depth.saturating_sub(1);
        } else if is_punct(tok, ">>") {
            angle_depth = angle_depth.saturating_sub(2);
        } else if angle_depth == 0 {
            if is_ident(tok, "where") {
                return false;
            }
            if is_ident(tok, "for") {
                return true;
            }
        }
    }
    false
}

fn classify_attr_tokens(inner: &[TokenTree], flags: &mut AttrFlags) {
    let Some(last_ident) = attr_path_last_ident(inner) else {
        return;
    };
    match last_ident {
        "inline" => {
            // `#[inline]`, `#[inline(always)]`, `#[inline(hint)]` -> inline!
            // `#[inline(never)]` -> NOT inline!
            let is_never = inner.iter().any(|tok| {
                matches!(
                    tok,
                    TokenTree::Group {
                        delim: Delim::Paren,
                        tokens
                    } if tokens.len() == 1 && is_ident(&tokens[0], "never")
                )
            });
            if !is_never {
                flags.is_inline = true;
            }
        }
        "macro_export" => {
            flags.is_macro_export = true;
        }
        "no_mangle" | "export_name" | "link_name" => {
            flags.is_symbol_exported = true;
        }
        "cfg_attr" => {
            if let Some(TokenTree::Group {
                delim: Delim::Paren,
                tokens: args,
            }) = inner.last()
            {
                // Split by top-level `,` and skip condition (first element)
                let mut parts = args.split(|tok| is_punct(tok, ","));
                let _cond = parts.next();
                for sub_attr in parts {
                    classify_attr_tokens(sub_attr, flags);
                }
            }
        }
        _ => {}
    }
}

fn attr_path_last_ident(inner: &[TokenTree]) -> Option<&str> {
    let mut idx = 0_usize;
    let mut last = None;
    while idx < inner.len() {
        match &inner[idx] {
            TokenTree::Ident(id) => {
                last = Some(id.as_str());
                idx += 1;
            }
            TokenTree::Punct(p) if p == "::" => {
                idx += 1;
            }
            _ => break,
        }
    }
    last
}

fn is_doc_attr_tokens(inner: &[TokenTree]) -> bool {
    attr_path_last_ident(inner) == Some("doc")
}

fn strip_doc_attrs_recursive(tokens: &[TokenTree]) -> Vec<TokenTree> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut idx = 0_usize;
    while idx < tokens.len() {
        if idx + 1 < tokens.len()
            && is_punct(&tokens[idx], "#")
            && let TokenTree::Group {
                delim: Delim::Bracket,
                tokens: inner,
            } = &tokens[idx + 1]
            && is_doc_attr_tokens(inner)
        {
            idx += 2;
            continue;
        }
        if idx + 2 < tokens.len()
            && is_punct(&tokens[idx], "#")
            && is_punct(&tokens[idx + 1], "!")
            && let TokenTree::Group {
                delim: Delim::Bracket,
                tokens: inner,
            } = &tokens[idx + 2]
            && is_doc_attr_tokens(inner)
        {
            idx += 3;
            continue;
        }
        match &tokens[idx] {
            TokenTree::Group { delim, tokens: inner } => {
                out.push(TokenTree::Group {
                    delim: *delim,
                    tokens: strip_doc_attrs_recursive(inner),
                });
            }
            other => out.push(other.clone()),
        }
        idx += 1;
    }
    out
}

fn contains_macro_export_or_trait_impl(tokens: &[TokenTree]) -> bool {
    for (idx, tok) in tokens.iter().enumerate() {
        if is_ident(tok, "impl") {
            let end = find_item_end(tokens, idx);
            if end > idx + 1 && impl_header_is_trait_impl(&tokens[idx..end - 1]) {
                return true;
            }
        }
        if is_punct(tok, "#")
            && idx + 1 < tokens.len()
            && let TokenTree::Group {
                delim: Delim::Bracket,
                tokens: inner,
            } = &tokens[idx + 1]
        {
            let mut flags = AttrFlags::default();
            classify_attr_tokens(inner, &mut flags);
            if flags.is_macro_export || flags.is_symbol_exported {
                return true;
            }
        }
    }
    false
}

fn is_fn_modifier_or_fn(tok: &TokenTree) -> bool {
    matches!(
        tok,
        TokenTree::Ident(kw) if matches!(kw.as_str(), "fn" | "async" | "extern" | "unsafe")
    )
}

fn find_semicolon_end(tokens: &[TokenTree], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if is_punct(&tokens[idx], ";") {
            return idx + 1;
        }
        idx += 1;
    }
    tokens.len()
}

fn find_item_end(tokens: &[TokenTree], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if is_punct(&tokens[idx], ";") {
            return idx + 1;
        }
        if matches!(&tokens[idx], TokenTree::Group {
            delim: Delim::Brace,
            ..
        }) {
            return idx + 1;
        }
        idx += 1;
    }
    tokens.len()
}

fn find_macro_end(tokens: &[TokenTree], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        match &tokens[idx] {
            TokenTree::Group {
                delim: Delim::Brace, ..
            } => return idx + 1,
            TokenTree::Group {
                delim: Delim::Paren | Delim::Bracket,
                ..
            } => {
                if idx + 1 < tokens.len() && is_punct(&tokens[idx + 1], ";") {
                    return idx + 2;
                }
                return idx + 1;
            }
            TokenTree::Punct(p) if p == ";" => return idx + 1,
            _ => idx += 1,
        }
    }
    tokens.len()
}

fn find_macro_or_item_end(tokens: &[TokenTree], start: usize) -> usize {
    let mut idx = start;
    while idx < tokens.len() {
        if is_punct(&tokens[idx], ";") {
            return idx + 1;
        }
        if matches!(&tokens[idx], TokenTree::Group {
            delim: Delim::Brace,
            ..
        }) {
            return idx + 1;
        }
        idx += 1;
    }
    tokens.len()
}

fn extract_extern_crate_name(tokens: &[TokenTree]) -> Option<String> {
    // `crate foo;` or `crate foo as bar;`
    for (idx, tok) in tokens.iter().enumerate() {
        if is_ident(tok, "as") {
            return ident_at(tokens, idx + 1).map(str::to_string);
        }
    }
    ident_at(tokens, 1).map(str::to_string)
}

fn extract_named_decl_ident(tokens: &[TokenTree], start: usize) -> Option<String> {
    let mut idx = start;
    if idx < tokens.len() && is_ident(&tokens[idx], "mut") {
        idx += 1;
    }
    ident_at(tokens, idx).map(str::to_string)
}

fn extract_use_defined_names(tokens: &[TokenTree]) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut is_glob = false;
    collect_use_tree_names(tokens, &mut names, &mut is_glob);
    (names, is_glob)
}

fn collect_use_tree_names(tokens: &[TokenTree], names: &mut Vec<String>, is_glob: &mut bool) {
    for part in tokens.split(|t| is_punct(t, ",") || is_punct(t, ";")) {
        if part.is_empty() {
            continue;
        }
        if let Some(TokenTree::Group {
            delim: Delim::Brace,
            tokens: group_tokens,
        }) = part.last()
        {
            collect_use_tree_names(group_tokens, names, is_glob);
            continue;
        }
        if part.last().is_some_and(|t| is_punct(t, "*")) {
            *is_glob = true;
            continue;
        }
        if let Some(TokenTree::Ident(last)) = part.last() {
            if last != "self" && last != "_" {
                names.push(last.clone());
            } else if last == "self"
                && part.len() >= 3
                && let Some(TokenTree::Ident(prev)) = part.get(part.len() - 3)
            {
                names.push(prev.clone());
            }
        }
    }
}

fn collect_idents(tokens: &[TokenTree], set: &mut BTreeSet<String>) {
    for tok in tokens {
        match tok {
            TokenTree::Ident(id) => {
                set.insert(id.clone());
            }
            TokenTree::Group { tokens: inner, .. } => collect_idents(inner, set),
            TokenTree::Lifetime(_) | TokenTree::Literal(_) | TokenTree::Punct(_) => {}
        }
    }
}

fn ident_at(tokens: &[TokenTree], idx: usize) -> Option<&str> {
    match tokens.get(idx) {
        Some(TokenTree::Ident(id)) => Some(id.as_str()),
        _ => None,
    }
}

fn is_ident(tok: &TokenTree, expected: &str) -> bool {
    matches!(tok, TokenTree::Ident(id) if id == expected)
}

fn is_punct(tok: &TokenTree, expected: &str) -> bool {
    matches!(tok, TokenTree::Punct(p) if p == expected)
}

fn render_tokens(tokens: &[TokenTree]) -> String {
    let mut out = String::new();
    render_tokens_into(tokens, &mut out);
    out
}

fn render_tokens_into(tokens: &[TokenTree], out: &mut String) {
    for tok in tokens {
        if !out.is_empty() {
            out.push(' ');
        }
        match tok {
            TokenTree::Ident(s) | TokenTree::Lifetime(s) | TokenTree::Literal(s) | TokenTree::Punct(s) => {
                out.push_str(s);
            }
            TokenTree::Group { delim, tokens: inner } => {
                out.push_str(delim.open_str());
                if !inner.is_empty() {
                    let mut inner_buf = String::new();
                    render_tokens_into(inner, &mut inner_buf);
                    out.push(' ');
                    out.push_str(&inner_buf);
                    out.push(' ');
                }
                out.push_str(delim.close_str());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Validation & Hashing Helpers
// ---------------------------------------------------------------------------

fn validate_crate_name(name: &str) -> Result<(), AbiCutoffError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_ABI_NAME_BYTES
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err(AbiCutoffError::InvalidCrateName { name: name.to_string() });
    }
    Ok(())
}

fn validate_module_path(path: &str) -> Result<(), AbiCutoffError> {
    if path.is_empty() {
        return Err(AbiCutoffError::InvalidModulePath {
            path: path.to_string(),
            detail: "empty",
        });
    }
    if path.len() > MAX_STRING_BYTES {
        return Err(AbiCutoffError::InvalidModulePath {
            path: path.to_string(),
            detail: "exceeds-max-bytes",
        });
    }
    if path.starts_with('/') || path.contains('\\') || path.bytes().any(|b| b.is_ascii_control()) {
        return Err(AbiCutoffError::InvalidModulePath {
            path: path.to_string(),
            detail: "invalid-path-characters",
        });
    }
    if path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(AbiCutoffError::InvalidModulePath {
            path: path.to_string(),
            detail: "path-traversal-or-empty-segment",
        });
    }
    Ok(())
}

fn validate_blake3_hex(value: &str, field: &'static str) -> Result<(), AbiCutoffError> {
    let valid =
        value.len() == BLAKE3_HEX_CHARS && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    if !valid {
        return Err(AbiCutoffError::InvalidBlake3Hex {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn hash_len(hasher: &mut blake3::Hasher, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn private_fn_body_edit_preserves_abi_digest_and_mints_witness() {
        let before = r#"
            fn helper(x: u32) -> u32 {
                x + 1
            }

            pub fn compute(x: u32) -> u32 {
                helper(x) * 2
            }
        "#;
        let after = r#"
            // Refactored internal helper algorithm!
            fn helper(x: u32) -> u32 {
                let y = x.wrapping_add(10);
                y.wrapping_sub(9)
            }

            fn brand_new_private_helper() -> usize {
                42
            }

            pub fn compute(x: u32) -> u32 {
                helper(x) * 2
            }
        "#;

        let d1 = compute_public_abi_digest(before).expect("digest before");
        let d2 = compute_public_abi_digest(after).expect("digest after");
        assert_eq!(d1, d2);
        assert_eq!(d1.schema(), ABI_INTERFACE_SCHEMA_V1);
        assert_eq!(d1.as_hex().len(), BLAKE3_HEX_CHARS);

        let witness = verify_abi_cutoff_hit("upstream_core", before, after).expect("mint witness");
        assert_eq!(witness.crate_name(), "upstream_core");
        assert_eq!(witness.abi_digest(), &d1);
        assert_ne!(witness.before_source_blake3_hex(), witness.after_source_blake3_hex());
        assert_eq!(witness.witness_digest_hex().len(), BLAKE3_HEX_CHARS);
    }

    #[test]
    fn comment_and_formatting_edits_preserve_abi_digest_and_mint_witness() {
        let before = r#"
            pub struct Widget {
                pub id: u64,
                secret: [u8; 16],
            }

            pub fn make_widget(id: u64) -> Widget {
                Widget { id, secret: [0; 16] }
            }
        "#;
        let after = r#"
            /// Extensive doc comment added on public struct!
            /* nested /* block */ comment */
            #[doc = "extra doc attribute"]
            pub struct Widget {
                /// field doc
                pub id : u64 ,
                // private field comment
                secret : [ u8 ; 16 ] ,
            }

            /// Function doc comment
            pub fn make_widget( id: u64 ) -> Widget {
                Widget { id, secret: [1; 16] }
            }
        "#;

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_eq!(d1, d2);

        let witness = verify_abi_cutoff_hit("widget_crate", before, after).expect("mint witness");
        assert_eq!(witness.abi_digest(), &d1);
    }

    #[test]
    fn non_generic_non_inline_pub_fn_body_edit_preserves_abi_digest() {
        let before = r#"
            pub fn calculate(a: i64, b: i64) -> i64 {
                a + b
            }

            pub struct Engine {
                scale: i64,
            }

            impl Engine {
                pub fn run(&self, x: i64) -> i64 {
                    x * self.scale
                }

                fn internal_check(&self) -> bool {
                    self.scale > 0
                }
            }
        "#;
        let after = r#"
            pub fn calculate(a: i64, b: i64) -> i64 {
                let sum = a.saturating_add(b);
                sum ^ 0
            }

            pub struct Engine {
                scale: i64,
            }

            impl Engine {
                pub fn run(&self, x: i64) -> i64 {
                    if self.internal_check() {
                        x.saturating_mul(self.scale)
                    } else {
                        0
                    }
                }

                fn internal_check(&self) -> bool {
                    self.scale >= 1
                }
            }
        "#;

        let ext1 = extract_public_abi_interface(before).expect("before");
        let ext2 = extract_public_abi_interface(after).expect("after");
        assert_eq!(ext1.abi_digest, ext2.abi_digest);
        assert!(ext1.stripped_body_count >= 2);
        assert!(verify_abi_cutoff_hit("engine", before, after).is_ok());
    }

    #[test]
    fn pub_fn_signature_change_invalidates_abi_digest_fail_closed() {
        let before = "pub fn compute(x: u32) -> u32 { x + 1 }";
        let after = "pub fn compute(x: u64) -> u64 { x + 1 }";

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);

        let err = verify_abi_cutoff_hit("sig_crate", before, after).expect_err("must reject");
        assert!(matches!(err, AbiCutoffError::AbiInterfaceChanged { .. }));
    }

    #[test]
    fn pub_struct_private_field_layout_change_invalidates_abi_digest() {
        let before = r#"
            pub struct Packet {
                pub header: u32,
                private_pad: u8,
            }
        "#;
        let after = r#"
            pub struct Packet {
                pub header: u32,
                private_pad: u64,
            }
        "#;

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);
        assert!(matches!(
            verify_abi_cutoff_hit("packet", before, after),
            Err(AbiCutoffError::AbiInterfaceChanged { .. })
        ));
    }

    #[test]
    fn repr_c_attribute_change_invalidates_abi_digest() {
        let before = r#"
            pub struct Frame {
                pub a: u16,
                pub b: u32,
            }
        "#;
        let after = r#"
            #[repr(C)]
            pub struct Frame {
                pub a: u16,
                pub b: u32,
            }
        "#;

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);
        assert!(matches!(
            verify_abi_cutoff_hit("frame", before, after),
            Err(AbiCutoffError::AbiInterfaceChanged { .. })
        ));
    }

    #[test]
    fn pub_const_fn_body_change_invalidates_abi_digest() {
        let before = "pub const fn magic() -> usize { 64 }";
        let after = "pub const fn magic() -> usize { 128 }";

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);
        assert!(matches!(
            verify_abi_cutoff_hit("const_crate", before, after),
            Err(AbiCutoffError::AbiInterfaceChanged { .. })
        ));
    }

    #[test]
    fn generic_pub_fn_body_change_invalidates_abi_digest() {
        let before = "pub fn identity<T: Clone>(x: T) -> T { x.clone() }";
        let after = "pub fn identity<T: Clone>(x: T) -> T { let y = x.clone(); y }";

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);
        assert!(matches!(
            verify_abi_cutoff_hit("generic_crate", before, after),
            Err(AbiCutoffError::AbiInterfaceChanged { .. })
        ));
    }

    #[test]
    fn inline_and_inline_always_fn_body_changes_invalidate_abi_digest() {
        let before_inline = "#[inline]\npub fn fast(x: u32) -> u32 { x + 1 }";
        let after_inline = "#[inline]\npub fn fast(x: u32) -> u32 { x + 2 }";
        assert_ne!(
            compute_public_abi_digest(before_inline).expect("before"),
            compute_public_abi_digest(after_inline).expect("after"),
        );

        let before_always = "#[inline(always)]\npub fn turbo(x: u32) -> u32 { x * 2 }";
        let after_always = "#[inline(always)]\npub fn turbo(x: u32) -> u32 { x * 3 }";
        assert_ne!(
            compute_public_abi_digest(before_always).expect("before"),
            compute_public_abi_digest(after_always).expect("after"),
        );

        // Contrast: `#[inline(never)]` MAY safely strip the body!
        let before_never = "#[inline(never)]\npub fn cold(x: u32) -> u32 { x + 1 }";
        let after_never = "#[inline(never)]\npub fn cold(x: u32) -> u32 { x + 99 }";
        assert_eq!(
            compute_public_abi_digest(before_never).expect("before"),
            compute_public_abi_digest(after_never).expect("after"),
        );
    }

    #[test]
    fn macro_export_body_change_invalidates_abi_digest() {
        let before = r#"
            #[macro_export]
            macro_rules! make_val {
                () => { 1_u32 };
            }
        "#;
        let after = r#"
            #[macro_export]
            macro_rules! make_val {
                () => { 2_u32 };
            }
        "#;

        let d1 = compute_public_abi_digest(before).expect("before");
        let d2 = compute_public_abi_digest(after).expect("after");
        assert_ne!(d1, d2);
        assert!(matches!(
            verify_abi_cutoff_hit("macro_crate", before, after),
            Err(AbiCutoffError::AbiInterfaceChanged { .. })
        ));
    }

    #[test]
    fn trait_default_body_and_extern_abi_changes_invalidate_abi_digest() {
        let before_trait = r#"
            pub trait Scorer {
                fn score(&self) -> u32 { 10 }
            }
        "#;
        let after_trait = r#"
            pub trait Scorer {
                fn score(&self) -> u32 { 20 }
            }
        "#;
        assert_ne!(
            compute_public_abi_digest(before_trait).expect("before"),
            compute_public_abi_digest(after_trait).expect("after"),
        );

        let before_extern = r#"pub extern "C" fn c_entry(x: i32) -> i32 { x + 1 }"#;
        let after_extern_body = r#"pub extern "C" fn c_entry(x: i32) -> i32 { x + 9 }"#;
        let after_extern_abi = r#"pub extern "system" fn c_entry(x: i32) -> i32 { x + 1 }"#;

        assert_eq!(
            compute_public_abi_digest(before_extern).expect("before"),
            compute_public_abi_digest(after_extern_body).expect("body edit"),
        );
        assert_ne!(
            compute_public_abi_digest(before_extern).expect("before"),
            compute_public_abi_digest(after_extern_abi).expect("abi edit"),
        );
    }

    #[test]
    fn transitively_referenced_private_layout_type_change_invalidates_abi_digest() {
        let before = r#"
            const INNER_LEN: usize = 8;
            struct Inner([u8; INNER_LEN]);
            struct UnusedPrivate(u32);
            pub struct Outer {
                inner: Inner,
            }
        "#;
        let after_unused = r#"
            const INNER_LEN: usize = 8;
            struct Inner([u8; INNER_LEN]);
            struct UnusedPrivate(u64, u64);
            pub struct Outer {
                inner: Inner,
            }
        "#;
        let after_const_change = r#"
            const INNER_LEN: usize = 16;
            struct Inner([u8; INNER_LEN]);
            struct UnusedPrivate(u32);
            pub struct Outer {
                inner: Inner,
            }
        "#;

        let d_before = compute_public_abi_digest(before).expect("before");
        let d_unused = compute_public_abi_digest(after_unused).expect("unused");
        let d_const = compute_public_abi_digest(after_const_change).expect("const change");

        assert_eq!(d_before, d_unused);
        assert_ne!(d_before, d_const);
    }

    #[test]
    fn identical_source_bytes_refuses_to_mint_cutoff_witness() {
        let src = "pub fn stable(x: u32) -> u32 { x }";
        let err = verify_abi_cutoff_hit("same", src, src).expect_err("must reject identical source");
        assert!(matches!(err, AbiCutoffError::IdenticalSourceBytes { .. }));
    }

    #[test]
    fn crate_module_tree_cutoff_and_dependency_frontier_key_stability() {
        let before_tree = BTreeMap::from([
            ("src/lib.rs".to_string(), "pub mod math;\npub fn top(x: u32) -> u32 { math::add(x, 1) }".to_string()),
            (
                "src/math.rs".to_string(),
                "fn priv_add(a: u32, b: u32) -> u32 { a + b }\npub fn add(a: u32, b: u32) -> u32 { priv_add(a, b) }"
                    .to_string(),
            ),
        ]);
        let after_tree = BTreeMap::from([
            ("src/lib.rs".to_string(), "// doc\npub mod math;\npub fn top(x: u32) -> u32 { math::add(x, 2) }".to_string()),
            ("src/math.rs".to_string(), "fn priv_add(a: u32, b: u32) -> u32 { a.wrapping_add(b) }\npub fn add(a: u32, b: u32) -> u32 { priv_add(a, b) }".to_string()),
        ]);

        let witness = verify_crate_abi_cutoff_hit("math_crate", &before_tree, &after_tree).expect("crate witness");
        let abi_before = compute_crate_public_abi_digest(&before_tree).expect("abi before");
        let abi_after = compute_crate_public_abi_digest(&after_tree).expect("abi after");
        assert_eq!(abi_before, abi_after);
        assert_eq!(witness.abi_digest(), &abi_before);

        let dep_v1 =
            AbiDependencyKey::from_abi_digest("math_crate", abi_before).with_full_artifact_digest("aa".repeat(32));
        let dep_v2 =
            AbiDependencyKey::from_abi_digest("math_crate", abi_after).with_full_artifact_digest("bb".repeat(32));

        let frontier_v1 = canonical_abi_dependency_frontier_digest(&[dep_v1]).expect("frontier v1");
        let frontier_v2 = canonical_abi_dependency_frontier_digest(&[dep_v2]).expect("frontier v2");
        assert_eq!(frontier_v1, frontier_v2);
    }

    #[test]
    fn unbalanced_syntax_fails_closed() {
        let bad = "pub fn broken(x: u32 -> u32 { x }";
        let err = compute_public_abi_digest(bad).expect_err("must fail closed");
        assert!(matches!(err, AbiCutoffError::SyntaxError { .. }));
    }

    #[test]
    fn derive_enum_async_impl_trait_generic_impl_and_cfg_attr_inline_soundness() {
        // 1. #[derive(...)] change MUST invalidate ABI digest.
        let derive_v1 = "#[derive(Debug)]\npub struct Token(u32);";
        let derive_v2 = "#[derive(Debug, Clone, Copy)]\npub struct Token(u32);";
        assert_ne!(
            compute_public_abi_digest(derive_v1).expect("v1"),
            compute_public_abi_digest(derive_v2).expect("v2"),
        );

        // 2. pub enum variant & private field layout change MUST invalidate ABI digest.
        let enum_v1 = "pub enum Msg { Ping(u8), Pong { payload: u16 } }";
        let enum_v2 = "pub enum Msg { Ping(u8), Pong { payload: u64 } }";
        assert_ne!(compute_public_abi_digest(enum_v1).expect("v1"), compute_public_abi_digest(enum_v2).expect("v2"),);

        // 3. pub async fn body change (opaque Future layout/auto-traits) MUST invalidate ABI digest.
        let async_v1 = "pub async fn fetch(x: u32) -> u32 { x + 1 }";
        let async_v2 = "pub async fn fetch(x: u32) -> u32 { let buf = [0_u8; 64]; x + buf.len() as u32 }";
        assert_ne!(compute_public_abi_digest(async_v1).expect("v1"), compute_public_abi_digest(async_v2).expect("v2"),);

        // 4. pub fn returning `impl Trait` body change MUST invalidate ABI digest.
        let rpit_v1 = "pub fn make_iter() -> impl Iterator<Item = u8> { [1_u8].into_iter() }";
        let rpit_v2 = "pub fn make_iter() -> impl Iterator<Item = u8> { [1_u8, 2_u8].into_iter() }";
        assert_ne!(compute_public_abi_digest(rpit_v1).expect("v1"), compute_public_abi_digest(rpit_v2).expect("v2"),);

        // 5. Generic `impl<T>` method body change MUST invalidate ABI digest.
        let gimpl_v1 = "pub struct Boxed<T>(T);\nimpl<T> Boxed<T> { pub fn unwrap(self) -> T { self.0 } }";
        let gimpl_v2 = "pub struct Boxed<T>(T);\nimpl<T> Boxed<T> { pub fn unwrap(self) -> T { let v = self.0; v } }";
        assert_ne!(compute_public_abi_digest(gimpl_v1).expect("v1"), compute_public_abi_digest(gimpl_v2).expect("v2"),);

        // 6. #[cfg_attr(..., inline)] body change MUST invalidate ABI digest.
        let cfg_inline_v1 = "#[cfg_attr(not(debug_assertions), inline)]\npub fn hot(x: u32) -> u32 { x + 1 }";
        let cfg_inline_v2 = "#[cfg_attr(not(debug_assertions), inline)]\npub fn hot(x: u32) -> u32 { x + 2 }";
        assert_ne!(
            compute_public_abi_digest(cfg_inline_v1).expect("v1"),
            compute_public_abi_digest(cfg_inline_v2).expect("v2"),
        );
    }

    #[test]
    fn private_const_fn_called_by_pub_const_fn_invalidates_while_cfg_test_and_lifetime_body_cutoff() {
        // Private const fn transitively called by pub const fn MUST be preserved!
        let const_v1 = "const fn seed() -> usize { 7 }\npub const fn table_len() -> usize { seed() * 2 }";
        let const_v2 = "const fn seed() -> usize { 9 }\npub const fn table_len() -> usize { seed() * 2 }";
        assert_ne!(compute_public_abi_digest(const_v1).expect("v1"), compute_public_abi_digest(const_v2).expect("v2"),);

        // Private #[cfg(test)] mod tests edits + lifetime-only pub fn body edits + raw strings MUST cut
        // off!
        let lt_v1 = r##"
            pub fn first_line<'a>(input: &'a str) -> &'a str {
                let _raw = r#"hello "world""#;
                let _ch = '\'';
                input
            }
            #[cfg(test)]
            mod tests {
                #[test]
                fn t1() { assert_eq!(1, 1); }
            }
        "##;
        let lt_v2 = r##"
            pub fn first_line<'a>(input: &'a str) -> &'a str {
                input.trim()
            }
            #[cfg(test)]
            mod tests {
                #[test]
                fn t1() { assert_eq!(2 + 2, 4); }
                #[test]
                fn t2() { assert!(true); }
            }
        "##;
        assert_eq!(compute_public_abi_digest(lt_v1).expect("lt v1"), compute_public_abi_digest(lt_v2).expect("lt v2"),);
        assert!(verify_abi_cutoff_hit("lt_crate", lt_v1, lt_v2).is_ok());

        // Lifetime signature change MUST invalidate ABI digest.
        let lt_sig_changed = "pub fn first_line<'a, 'b>(input: &'a str, _other: &'b str) -> &'a str { input }";
        assert_ne!(
            compute_public_abi_digest(lt_v1).expect("lt v1"),
            compute_public_abi_digest(lt_sig_changed).expect("lt sig changed"),
        );
    }
}
