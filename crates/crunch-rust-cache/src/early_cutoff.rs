//! Portable filesystem shell for Rust `.rmeta` ABI early-cutoff digesting,
//! atomic frontier persistence, and downstream rebuild-elision evaluation.
//!
//! Performs strictly bounded, portable I/O (zero Unix-only APIs) and delegates
//! all canonical hashing, validation, and decision logic to the pure `#![no_std]`
//! core in [`crunch_rust_cache_core::early_cutoff`].

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crunch_rust_cache_core::BLAKE3_HEX_CHARS;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::RustUnitAction;
pub use crunch_rust_cache_core::abi_cutoff::ABI_INTERFACE_SCHEMA_V1;
pub use crunch_rust_cache_core::abi_cutoff::AbiCutoffError;
pub use crunch_rust_cache_core::abi_cutoff::AbiDependencyKey;
pub use crunch_rust_cache_core::abi_cutoff::AbiInterfaceDigest;
pub use crunch_rust_cache_core::abi_cutoff::AbiInterfaceExtraction;
pub use crunch_rust_cache_core::abi_cutoff::MAX_ABI_CRATE_FILES;
pub use crunch_rust_cache_core::abi_cutoff::MAX_ABI_SOURCE_BYTES;
pub use crunch_rust_cache_core::abi_cutoff::VerifiedAbiCutoffHit;
pub use crunch_rust_cache_core::abi_cutoff::canonical_abi_dependency_frontier_digest;
pub use crunch_rust_cache_core::abi_cutoff::compute_crate_public_abi_digest;
pub use crunch_rust_cache_core::abi_cutoff::compute_public_abi_digest;
pub use crunch_rust_cache_core::abi_cutoff::extract_crate_public_abi_interface;
pub use crunch_rust_cache_core::abi_cutoff::extract_public_abi_interface;
pub use crunch_rust_cache_core::abi_cutoff::verify_abi_cutoff_hit;
pub use crunch_rust_cache_core::abi_cutoff::verify_crate_abi_cutoff_hit;
pub use crunch_rust_cache_core::early_cutoff::AbiChangeKind;
pub use crunch_rust_cache_core::early_cutoff::ChangedAbiDependency;
pub use crunch_rust_cache_core::early_cutoff::DownstreamAbiDependency;
pub use crunch_rust_cache_core::early_cutoff::EarlyCutoffDecision;
pub use crunch_rust_cache_core::early_cutoff::EarlyCutoffError;
pub use crunch_rust_cache_core::early_cutoff::EarlyCutoffEvaluationInput;
pub use crunch_rust_cache_core::early_cutoff::MAX_ABI_IDENTIFIER_BYTES;
pub use crunch_rust_cache_core::early_cutoff::MAX_DOWNSTREAM_ABI_DEPENDENCIES;
pub use crunch_rust_cache_core::early_cutoff::MAX_EXPORTED_CFG_FLAGS;
pub use crunch_rust_cache_core::early_cutoff::RUST_ABI_CUTOFF_REF_PREFIX;
pub use crunch_rust_cache_core::early_cutoff::RUST_ABI_CUTOFF_SCHEMA;
pub use crunch_rust_cache_core::early_cutoff::RUST_DOWNSTREAM_ABI_FRONTIER_SCHEMA;
pub use crunch_rust_cache_core::early_cutoff::RustAbiCutoffDigest;
pub use crunch_rust_cache_core::early_cutoff::RustAbiCutoffInput;
pub use crunch_rust_cache_core::early_cutoff::canonical_downstream_abi_frontier_digest;
pub use crunch_rust_cache_core::early_cutoff::canonicalize_downstream_dependencies;
pub use crunch_rust_cache_core::early_cutoff::compute_abi_cutoff_digest;
pub use crunch_rust_cache_core::early_cutoff::evaluate_early_cutoff;
pub use crunch_rust_cache_core::early_cutoff::validate_downstream_dependency;
use crunch_rust_cache_core::validate_rust_action;
pub use crunch_rust_cache_core::wrapper::WrapperAbiCutoffCacheKey;
pub use crunch_rust_cache_core::wrapper::plan_wrapper_abi_cutoff_cache_key;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;

use super::Error;
use super::MAX_CACHE_JSON_BYTES;
use super::RustCache;

/// Default maximum bytes read when hashing a single `.rmeta`, proc-macro dylib,
/// or `.rlib` artifact for early-cutoff digesting (256 MiB).
pub const DEFAULT_MAX_ABI_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

/// Strict upper bound on serialized downstream ABI frontier JSON files (4 MiB).
pub const MAX_ABI_FRONTIER_JSON_BYTES: u64 = MAX_CACHE_JSON_BYTES;

const ABI_CUTOFF_DIRECTORY: &str = "abi-cutoff-v1";
const SOURCE_ABI_CUTOFF_DIRECTORY: &str = "source-abi-cutoff-v1";
const READ_BUFFER_BYTES: usize = 65_536;
const EXTRA_EOF_READ_ITERATIONS: u64 = 2;

/// Schema identifier for persisted source-level ABI early-cutoff action mappings.
pub const SOURCE_ABI_CUTOFF_MAPPING_SCHEMA: &str = "mantle.rust-source-abi-action-map.v1";

/// Maximum directory recursion depth when scanning a Rust crate's `src/` tree.
pub const MAX_SOURCE_TREE_DEPTH: usize = 64;

/// Filesystem inputs required to compute a compiled upstream Rust unit's
/// canonical [`RustAbiCutoffDigest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitAbiCutoffFiles<'a> {
    pub crate_name: &'a str,
    pub crate_type: &'a str,
    pub target_triple: &'a str,
    pub rustc_version_digest: [u8; 32],
    pub rmeta_path: &'a Path,
    pub proc_macro_dylib_path: Option<&'a Path>,
    pub exported_cfg_flags: BTreeMap<String, String>,
    pub max_artifact_bytes: u64,
}

/// One freshly compiled upstream dependency on disk to evaluate against a
/// downstream crate's previously recorded [`DownstreamAbiDependency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamAbiArtifactFiles<'a> {
    pub extern_name: &'a str,
    pub abi: UnitAbiCutoffFiles<'a>,
    /// Optional path to the upstream `.rlib` (or crate body artifact), used
    /// strictly for private-body early-cutoff accounting (`rlib_body_changed_count`).
    pub rlib_path: Option<&'a Path>,
}

/// Self-verifying persisted downstream ABI dependency frontier written atomically
/// to disk as canonical JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedDownstreamAbiFrontier {
    pub schema: String,
    pub frontier_digest_hex: String,
    pub dependencies: Vec<DownstreamAbiDependency>,
}

impl RecordedDownstreamAbiFrontier {
    /// Canonicalize `dependencies` and seal them with their canonical BLAKE3
    /// frontier digest.
    pub fn from_dependencies(dependencies: Vec<DownstreamAbiDependency>) -> Result<Self, Error> {
        let canonical = canonicalize_downstream_dependencies(dependencies).map_err(core_err)?;
        let frontier_digest_hex = canonical_downstream_abi_frontier_digest(&canonical).map_err(core_err)?;
        let record = Self {
            schema: RUST_DOWNSTREAM_ABI_FRONTIER_SCHEMA.to_string(),
            frontier_digest_hex,
            dependencies: canonical,
        };
        record.validate()?;
        Ok(record)
    }

    /// Fail closed unless schema, canonical dependency ordering, individual
    /// digests, and the sealing `frontier_digest_hex` all match exactly.
    pub fn validate(&self) -> Result<(), Error> {
        if self.schema != RUST_DOWNSTREAM_ABI_FRONTIER_SCHEMA {
            return Err(Error::State(format!("abi-frontier-schema-unsupported:{}", self.schema)));
        }
        let canonical = canonicalize_downstream_dependencies(self.dependencies.clone()).map_err(core_err)?;
        if self.dependencies != canonical {
            return Err(Error::State("abi-frontier-dependencies-non-canonical".to_string()));
        }
        let expected_digest = canonical_downstream_abi_frontier_digest(&self.dependencies).map_err(core_err)?;
        if self.frontier_digest_hex != expected_digest {
            return Err(Error::State("abi-frontier-digest-mismatch".to_string()));
        }
        assert_eq!(self.frontier_digest_hex.len(), BLAKE3_HEX_CHARS);
        Ok(())
    }
}

/// Stream-hash a regular non-symlink file with BLAKE3 under a strict byte bound,
/// returning a lowercase 64-character hexadecimal digest.
pub fn hash_file_blake3_bounded(path: &Path, max_bytes: u64) -> Result<String, Error> {
    let bytes = hash_file_blake3_bytes_bounded(path, max_bytes)?;
    let digest = blake3::Hash::from_bytes(bytes).to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    Ok(digest)
}

/// Compute the canonical [`RustAbiCutoffDigest`] for a compiled upstream Rust
/// unit by reading its `.rmeta` (and proc-macro dylib when `crate_type == "proc-macro"`)
/// using bounded portable I/O and delegating hashing to
/// [`compute_abi_cutoff_digest`].
pub fn compute_unit_abi_cutoff_from_files(files: &UnitAbiCutoffFiles<'_>) -> Result<RustAbiCutoffDigest, Error> {
    let proc_macro_dylib_blake3 = if files.crate_type == "proc-macro" {
        let dylib_path =
            files.proc_macro_dylib_path.ok_or_else(|| core_err(EarlyCutoffError::MissingProcMacroDylibDigest))?;
        Some(hash_file_blake3_bytes_bounded(dylib_path, files.max_artifact_bytes)?)
    } else if files.proc_macro_dylib_path.is_some() {
        return Err(core_err(EarlyCutoffError::UnexpectedProcMacroDylibDigest {
            crate_type: files.crate_type.to_string(),
        }));
    } else {
        None
    };

    let rmeta_blake3 = hash_file_blake3_bytes_bounded(files.rmeta_path, files.max_artifact_bytes)?;
    let input = RustAbiCutoffInput {
        crate_name: files.crate_name.to_string(),
        crate_type: files.crate_type.to_string(),
        target_triple: files.target_triple.to_string(),
        rustc_version_digest: files.rustc_version_digest,
        rmeta_blake3,
        proc_macro_dylib_blake3,
        exported_cfg_flags: files.exported_cfg_flags.clone(),
    };
    compute_abi_cutoff_digest(&input).map_err(core_err)
}

/// Construct a validated [`DownstreamAbiDependency`] from an upstream crate's
/// `.rmeta` (and optional proc-macro dylib / `.rlib`) files on disk.
pub fn build_downstream_dependency_from_files(
    upstream: &UpstreamAbiArtifactFiles<'_>,
) -> Result<DownstreamAbiDependency, Error> {
    let abi_digest = compute_unit_abi_cutoff_from_files(&upstream.abi)?;
    let mut dependency =
        DownstreamAbiDependency::new(upstream.abi.crate_name, upstream.extern_name, abi_digest.as_hex());
    if let Some(rlib_path) = upstream.rlib_path {
        let rlib_hex = hash_file_blake3_bounded(rlib_path, upstream.abi.max_artifact_bytes)?;
        dependency = dependency.with_rlib_artifact_digest(rlib_hex);
    }
    validate_downstream_dependency(&dependency).map_err(core_err)?;
    Ok(dependency)
}

/// Compare a downstream crate's previously recorded upstream ABI dependencies
/// against freshly compiled upstream `.rmeta` (and optional proc-macro dylib / `.rlib`)
/// artifacts on disk, deciding deterministically between
/// [`EarlyCutoffDecision::ReuseDownstream`] and [`EarlyCutoffDecision::RebuildDownstream`].
pub fn evaluate_downstream_early_cutoff_from_files(
    previous_dependencies: &[DownstreamAbiDependency],
    current_upstreams: &[UpstreamAbiArtifactFiles<'_>],
) -> Result<EarlyCutoffDecision, Error> {
    if current_upstreams.len() > MAX_DOWNSTREAM_ABI_DEPENDENCIES {
        return Err(core_err(EarlyCutoffError::TooManyDependencies {
            count: current_upstreams.len(),
            max: MAX_DOWNSTREAM_ABI_DEPENDENCIES,
        }));
    }
    let mut current_dependencies = Vec::with_capacity(current_upstreams.len());
    for upstream in current_upstreams {
        current_dependencies.push(build_downstream_dependency_from_files(upstream)?);
    }
    evaluate_early_cutoff(&EarlyCutoffEvaluationInput {
        previous_dependencies: previous_dependencies.to_vec(),
        current_dependencies,
    })
    .map_err(core_err)
}

/// Atomically write a canonical, self-verifying [`RecordedDownstreamAbiFrontier`]
/// JSON file via `tempfile::Builder` + `sync_all` + `persist`.
pub fn write_abi_frontier_atomic(
    path: &Path,
    dependencies: Vec<DownstreamAbiDependency>,
) -> Result<RecordedDownstreamAbiFrontier, Error> {
    let frontier = RecordedDownstreamAbiFrontier::from_dependencies(dependencies)?;
    let encoded = serde_json::to_vec(&frontier).map_err(|error| Error::Json(format!("abi-frontier-encode:{error}")))?;
    if encoded.is_empty() || encoded.len() as u64 > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!(
            "abi-frontier-json-size-invalid:{}>{MAX_ABI_FRONTIER_JSON_BYTES}",
            encoded.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| Error::State("abi-frontier-parent-missing".to_string()))?;
    fs::create_dir_all(parent).map_err(|source| Error::Io {
        context: format!("create-abi-frontier-parent:{}", parent.display()),
        source,
    })?;
    let mut temp = Builder::new().prefix("abi-frontier-").tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-abi-frontier-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|source| Error::Io {
        context: format!("write-abi-frontier:{}", path.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-abi-frontier:{}", path.display()),
        source,
    })?;
    temp.persist(path).map_err(|error| Error::Io {
        context: format!("persist-abi-frontier:{}", path.display()),
        source: error.error,
    })?;
    assert!(path.is_file());
    Ok(frontier)
}

/// Read and strictly verify a persisted [`RecordedDownstreamAbiFrontier`] JSON
/// file under [`MAX_ABI_FRONTIER_JSON_BYTES`], failing closed on symlinks,
/// oversize files, malformed JSON, unknown fields, or tampered digests.
pub fn read_abi_frontier_bounded(path: &Path) -> Result<RecordedDownstreamAbiFrontier, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-abi-frontier:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::State(format!("abi-frontier-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!(
            "abi-frontier-json-too-large:{}>{MAX_ABI_FRONTIER_JSON_BYTES}",
            metadata.len()
        )));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-abi-frontier:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_ABI_FRONTIER_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-abi-frontier:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!("abi-frontier-json-too-large:{}>{MAX_ABI_FRONTIER_JSON_BYTES}", bytes.len())));
    }
    let frontier: RecordedDownstreamAbiFrontier =
        serde_json::from_slice(&bytes).map_err(|error| Error::Json(format!("abi-frontier-decode:{error}")))?;
    frontier.validate()?;
    Ok(frontier)
}

/// Read and strictly verify an optional persisted [`RecordedDownstreamAbiFrontier`],
/// returning `Ok(None)` only when the file does not exist.
pub fn read_abi_frontier_optional(path: &Path) -> Result<Option<RecordedDownstreamAbiFrontier>, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_abi_frontier_bounded(path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-abi-frontier:{}", path.display()),
            source,
        }),
    }
}

impl RustCache {
    /// Persist a verified downstream ABI dependency frontier for `unit_key`
    /// (lowercase 64-char BLAKE3 hex) inside the local cache state directory.
    pub fn record_abi_frontier(
        &self,
        unit_key: &str,
        dependencies: Vec<DownstreamAbiDependency>,
    ) -> Result<RecordedDownstreamAbiFrontier, Error> {
        let path = self.abi_frontier_path(unit_key)?;
        write_abi_frontier_atomic(&path, dependencies)
    }

    /// Look up and verify a previously persisted downstream ABI frontier for `unit_key`.
    pub fn lookup_abi_frontier(&self, unit_key: &str) -> Result<Option<RecordedDownstreamAbiFrontier>, Error> {
        let path = self.abi_frontier_path(unit_key)?;
        read_abi_frontier_optional(&path)
    }

    /// Evaluate whether cached downstream unit `unit_key` may skip recompilation
    /// against freshly built upstream `.rmeta` artifacts on disk.
    ///
    /// Returns `Ok(None)` if no prior ABI frontier has been recorded for `unit_key`.
    pub fn evaluate_unit_early_cutoff(
        &self,
        unit_key: &str,
        current_upstreams: &[UpstreamAbiArtifactFiles<'_>],
    ) -> Result<Option<EarlyCutoffDecision>, Error> {
        let Some(recorded) = self.lookup_abi_frontier(unit_key)? else {
            return Ok(None);
        };
        let decision = evaluate_downstream_early_cutoff_from_files(&recorded.dependencies, current_upstreams)?;
        Ok(Some(decision))
    }

    fn abi_frontier_path(&self, unit_key: &str) -> Result<PathBuf, Error> {
        if !is_valid_blake3_hex(unit_key) {
            return Err(Error::State("abi-frontier-unit-key-invalid".to_string()));
        }
        let path = self.cache_dir.join(ABI_CUTOFF_DIRECTORY).join(format!("{unit_key}.json"));
        assert!(path.starts_with(&self.cache_dir));
        Ok(path)
    }

    /// Atomically persist a self-verifying mapping from a source-level
    /// [`WrapperAbiCutoffCacheKey`] (keyed on `(dep_crate_name, dep_abi_interface_digest)`)
    /// to its published [`RustUnitAction`].
    pub fn record_source_abi_action_mapping(
        &self,
        key: &WrapperAbiCutoffCacheKey,
        published_action: &RustUnitAction,
    ) -> Result<RecordedSourceAbiActionMapping, Error> {
        let mapping = RecordedSourceAbiActionMapping::build(key, published_action)?;
        let path = self.source_abi_mapping_path(&mapping.action_abi_ref)?;
        write_source_abi_mapping_atomic(&path, &mapping)?;
        Ok(mapping)
    }

    /// Look up and strictly verify a previously recorded source-level ABI
    /// early-cutoff action mapping for `key`.
    pub fn lookup_source_abi_action_mapping(
        &self,
        key: &WrapperAbiCutoffCacheKey,
    ) -> Result<Option<RecordedSourceAbiActionMapping>, Error> {
        let path = self.source_abi_mapping_path(&key.action_abi_ref)?;
        let Some(mapping) = read_source_abi_mapping_optional(&path)? else {
            return Ok(None);
        };
        if mapping.action_abi_ref != key.action_abi_ref
            || mapping.abi_dependency_frontier_blake3 != key.abi_dependency_frontier_blake3
        {
            return Err(Error::State("source-abi-mapping-key-mismatch".to_string()));
        }
        Ok(Some(mapping))
    }

    fn source_abi_mapping_path(&self, action_abi_ref: &str) -> Result<PathBuf, Error> {
        let hex = action_abi_ref
            .strip_prefix(RUST_ACTION_REF_PREFIX)
            .ok_or_else(|| Error::State("source-abi-action-ref-prefix-invalid".to_string()))?;
        if !is_valid_blake3_hex(hex) {
            return Err(Error::State("source-abi-action-ref-digest-invalid".to_string()));
        }
        let path = self.cache_dir.join(SOURCE_ABI_CUTOFF_DIRECTORY).join(format!("{hex}.json"));
        assert!(path.starts_with(&self.cache_dir));
        Ok(path)
    }
}

/// Self-verifying persisted mapping from a downstream crate's
/// `(dep_crate_name, dep_abi_interface_digest)` early-cutoff cache key to its
/// previously published [`RustUnitAction`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedSourceAbiActionMapping {
    pub schema: String,
    pub action_abi_ref: String,
    pub abi_dependency_frontier_blake3: String,
    pub dependency_keys: Vec<AbiDependencyKey>,
    pub published_action: RustUnitAction,
}

impl RecordedSourceAbiActionMapping {
    /// Construct and validate a source-ABI action mapping.
    pub fn build(key: &WrapperAbiCutoffCacheKey, published_action: &RustUnitAction) -> Result<Self, Error> {
        let record = Self {
            schema: SOURCE_ABI_CUTOFF_MAPPING_SCHEMA.to_string(),
            action_abi_ref: key.action_abi_ref.clone(),
            abi_dependency_frontier_blake3: key.abi_dependency_frontier_blake3.clone(),
            dependency_keys: key.dependency_keys.clone(),
            published_action: published_action.clone(),
        };
        record.validate()?;
        Ok(record)
    }

    /// Fail closed unless schema, action refs, dependency frontier digest, and
    /// embedded [`RustUnitAction`] are cryptographically valid and consistent.
    pub fn validate(&self) -> Result<(), Error> {
        if self.schema != SOURCE_ABI_CUTOFF_MAPPING_SCHEMA {
            return Err(Error::State(format!("source-abi-mapping-schema-unsupported:{}", self.schema)));
        }
        let hex = self
            .action_abi_ref
            .strip_prefix(RUST_ACTION_REF_PREFIX)
            .ok_or_else(|| Error::State("source-abi-mapping-ref-invalid".to_string()))?;
        if !is_valid_blake3_hex(hex) {
            return Err(Error::State("source-abi-mapping-ref-digest-invalid".to_string()));
        }
        let expected_frontier = canonical_abi_dependency_frontier_digest(&self.dependency_keys)
            .map_err(|error| Error::Core(error.to_string()))?;
        if self.abi_dependency_frontier_blake3 != expected_frontier {
            return Err(Error::State("source-abi-mapping-frontier-mismatch".to_string()));
        }
        validate_rust_action(&self.published_action).map_err(|error| Error::Core(error.code().to_string()))?;
        Ok(())
    }
}

/// Collect a Rust crate's `.rs` source tree beneath `src_root` under strict
/// file-count, depth, and byte bounds, rejecting symlinks fail-closed.
pub fn collect_crate_rust_sources_bounded(
    src_root: &Path,
    max_file_bytes: usize,
) -> Result<BTreeMap<String, String>, Error> {
    let effective_max = max_file_bytes.min(MAX_ABI_SOURCE_BYTES);
    let root_meta = fs::symlink_metadata(src_root).map_err(|source| Error::Io {
        context: format!("stat-rust-src-root:{}", src_root.display()),
        source,
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(Error::State(format!("rust-src-root-not-directory:{}", src_root.display())));
    }
    let mut files = BTreeMap::new();
    collect_rust_sources_recursive(src_root, src_root, 0, effective_max, &mut files)?;
    Ok(files)
}

fn collect_rust_sources_recursive(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_file_bytes: usize,
    out: &mut BTreeMap<String, String>,
) -> Result<(), Error> {
    if depth > MAX_SOURCE_TREE_DEPTH {
        return Err(Error::Bound(format!("rust-src-tree-depth-exceeded:{depth}>{MAX_SOURCE_TREE_DEPTH}")));
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| Error::Io {
        context: format!("read-rust-src-dir:{}", dir.display()),
        source,
    })? {
        let entry = entry.map_err(|source| Error::Io {
            context: format!("read-rust-src-entry:{}", dir.display()),
            source,
        })?;
        entries.push(entry.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path).map_err(|source| Error::Io {
            context: format!("stat-rust-src-entry:{}", path.display()),
            source,
        })?;
        if meta.file_type().is_symlink() {
            return Err(Error::State(format!("rust-src-symlink-rejected:{}", path.display())));
        }
        if meta.is_dir() {
            collect_rust_sources_recursive(root, &path, depth.saturating_add(1), max_file_bytes, out)?;
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            if out.len() >= MAX_ABI_CRATE_FILES {
                return Err(Error::Bound(format!("rust-src-file-count-exceeded:{}>={MAX_ABI_CRATE_FILES}", out.len())));
            }
            if meta.len() > max_file_bytes as u64 {
                return Err(Error::Bound(format!(
                    "rust-src-file-too-large:{}>{max_file_bytes}:{}",
                    meta.len(),
                    path.display()
                )));
            }
            let file = File::open(&path).map_err(|source| Error::Io {
                context: format!("open-rust-src-file:{}", path.display()),
                source,
            })?;
            let mut bytes = Vec::new();
            file.take((max_file_bytes as u64).saturating_add(1)).read_to_end(&mut bytes).map_err(|source| {
                Error::Io {
                    context: format!("read-rust-src-file:{}", path.display()),
                    source,
                }
            })?;
            if bytes.len() > max_file_bytes {
                return Err(Error::Bound(format!(
                    "rust-src-file-too-large:{}>{max_file_bytes}:{}",
                    bytes.len(),
                    path.display()
                )));
            }
            let text = String::from_utf8(bytes)
                .map_err(|_| Error::State(format!("rust-src-file-non-utf8:{}", path.display())))?;
            let rel = path
                .strip_prefix(root)
                .map_err(|_| Error::State(format!("rust-src-rel-path-failed:{}", path.display())))?;
            let rel_key =
                rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
            out.insert(rel_key, text);
        }
    }
    Ok(())
}

/// Compute a Rust crate's canonical source-level [`AbiInterfaceDigest`] from
/// all `.rs` files under `src_root`.
pub fn compute_crate_public_abi_from_dir(src_root: &Path, max_file_bytes: usize) -> Result<AbiInterfaceDigest, Error> {
    let sources = collect_crate_rust_sources_bounded(src_root, max_file_bytes)?;
    compute_crate_public_abi_digest(&sources).map_err(|error| Error::Core(error.to_string()))
}

/// Verify and mint a linear, non-forgeable [`VerifiedAbiCutoffHit`] witness
/// comparing a previously captured crate source map against an updated `src_root`
/// directory on disk.
pub fn verify_crate_dir_abi_cutoff_hit(
    crate_name: &str,
    before_sources: &BTreeMap<String, String>,
    after_src_root: &Path,
    max_file_bytes: usize,
) -> Result<VerifiedAbiCutoffHit, Error> {
    let after_sources = collect_crate_rust_sources_bounded(after_src_root, max_file_bytes)?;
    verify_crate_abi_cutoff_hit(crate_name, before_sources, &after_sources)
        .map_err(|error| Error::Core(error.to_string()))
}

fn write_source_abi_mapping_atomic(path: &Path, mapping: &RecordedSourceAbiActionMapping) -> Result<(), Error> {
    mapping.validate()?;
    let encoded =
        serde_json::to_vec(mapping).map_err(|error| Error::Json(format!("source-abi-mapping-encode:{error}")))?;
    if encoded.is_empty() || encoded.len() as u64 > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!(
            "source-abi-mapping-size-invalid:{}>{MAX_ABI_FRONTIER_JSON_BYTES}",
            encoded.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| Error::State("source-abi-mapping-parent-missing".to_string()))?;
    fs::create_dir_all(parent).map_err(|source| Error::Io {
        context: format!("create-source-abi-mapping-parent:{}", parent.display()),
        source,
    })?;
    let mut temp = Builder::new().prefix("source-abi-map-").tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-source-abi-mapping-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|source| Error::Io {
        context: format!("write-source-abi-mapping:{}", path.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-source-abi-mapping:{}", path.display()),
        source,
    })?;
    temp.persist(path).map_err(|error| Error::Io {
        context: format!("persist-source-abi-mapping:{}", path.display()),
        source: error.error,
    })?;
    Ok(())
}

fn read_source_abi_mapping_bounded(path: &Path) -> Result<RecordedSourceAbiActionMapping, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-source-abi-mapping:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::State(format!("source-abi-mapping-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!(
            "source-abi-mapping-too-large:{}>{MAX_ABI_FRONTIER_JSON_BYTES}",
            metadata.len()
        )));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-source-abi-mapping:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_ABI_FRONTIER_JSON_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-source-abi-mapping:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_ABI_FRONTIER_JSON_BYTES {
        return Err(Error::Bound(format!(
            "source-abi-mapping-too-large:{}>{MAX_ABI_FRONTIER_JSON_BYTES}",
            bytes.len()
        )));
    }
    let mapping: RecordedSourceAbiActionMapping =
        serde_json::from_slice(&bytes).map_err(|error| Error::Json(format!("source-abi-mapping-decode:{error}")))?;
    mapping.validate()?;
    Ok(mapping)
}

fn read_source_abi_mapping_optional(path: &Path) -> Result<Option<RecordedSourceAbiActionMapping>, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_source_abi_mapping_bounded(path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-source-abi-mapping:{}", path.display()),
            source,
        }),
    }
}

fn hash_file_blake3_bytes_bounded(path: &Path, max_bytes: u64) -> Result<[u8; 32], Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-abi-artifact:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::State(format!("abi-artifact-not-regular-file:{}", path.display())));
    }
    let declared_bytes = metadata.len();
    if declared_bytes > max_bytes {
        return Err(Error::Bound(format!(
            "abi-artifact-exceeds-max-bytes:{declared_bytes}>{max_bytes}:{}",
            path.display()
        )));
    }
    let max_read_iterations = bounded_read_iterations(declared_bytes, READ_BUFFER_BYTES)?;
    let mut file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-abi-artifact:{}", path.display()),
        source,
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    let mut total_bytes = 0_u64;
    for _read_index in 0..max_read_iterations {
        let read_bytes = file.read(&mut buffer).map_err(|source| Error::Io {
            context: format!("read-abi-artifact:{}", path.display()),
            source,
        })?;
        if read_bytes == 0 {
            break;
        }
        let read_bytes_u64 = u64::try_from(read_bytes)
            .map_err(|_| Error::Bound("abi-artifact-read-size-unrepresentable".to_string()))?;
        total_bytes = total_bytes
            .checked_add(read_bytes_u64)
            .ok_or_else(|| Error::Bound("abi-artifact-bytes-overflow".to_string()))?;
        if total_bytes > max_bytes {
            return Err(Error::Bound(format!(
                "abi-artifact-exceeds-max-bytes:{total_bytes}>{max_bytes}:{}",
                path.display()
            )));
        }
        hasher.update(&buffer[..read_bytes]);
    }
    if total_bytes != declared_bytes {
        return Err(Error::State(format!("abi-artifact-size-changed-during-read:{}", path.display())));
    }
    Ok(*hasher.finalize().as_bytes())
}

fn bounded_read_iterations(byte_count: u64, buffer_bytes: usize) -> Result<u64, Error> {
    let buffer_bytes =
        u64::try_from(buffer_bytes).map_err(|_| Error::Bound("read-buffer-size-unrepresentable".to_string()))?;
    if buffer_bytes == 0 {
        return Err(Error::Bound("read-buffer-size-zero".to_string()));
    }
    byte_count
        .checked_div(buffer_bytes)
        .and_then(|count| count.checked_add(EXTRA_EOF_READ_ITERATIONS))
        .ok_or_else(|| Error::Bound("read-iteration-limit-overflow".to_string()))
}

fn is_valid_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_CHARS && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn core_err(error: EarlyCutoffError) -> Error {
    Error::Core(error.to_string())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn rustc_digest(label: &[u8]) -> [u8; 32] {
        *blake3::hash(label).as_bytes()
    }

    #[test]
    fn rlib_body_change_with_identical_rmeta_cuts_off_downstream_rebuild() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let rmeta_path = dir.path().join("libupstream.rmeta");
        let rlib_path = dir.path().join("libupstream.rlib");

        fs::write(&rmeta_path, b"RMETA-PUBLIC-ABI-HEADER-V1\x00\x01\x02").expect("write rmeta");
        fs::write(&rlib_path, b"RLIB-PRIVATE-BODY-V1-ORIGINAL-CODEGEN").expect("write rlib v1");

        let upstream_v1 = UpstreamAbiArtifactFiles {
            extern_name: "upstream",
            abi: UnitAbiCutoffFiles {
                crate_name: "upstream",
                crate_type: "rlib",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_path,
                proc_macro_dylib_path: None,
                exported_cfg_flags: BTreeMap::from([("feature".to_string(), "fast".to_string())]),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: Some(&rlib_path),
        };

        let recorded_dep = build_downstream_dependency_from_files(&upstream_v1).expect("build v1 dep");

        // Rewrite ONLY the private .rlib body while keeping .rmeta bytes bit-identical.
        fs::write(&rlib_path, b"RLIB-PRIVATE-BODY-V2-REFACTORED-INTERNALS-DIFFERENT-LENGTH").expect("write rlib v2");

        let decision = evaluate_downstream_early_cutoff_from_files(&[recorded_dep], &[upstream_v1])
            .expect("evaluate early cutoff");

        assert_eq!(decision, EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies: 1,
            rlib_body_changed_count: 1,
        });
    }

    #[test]
    fn rmeta_one_byte_change_forces_downstream_rebuild_fail_closed() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let rmeta_path = dir.path().join("libcore_api.rmeta");
        let rlib_path = dir.path().join("libcore_api.rlib");

        let mut rmeta_bytes = b"RMETA-PUBLIC-ABI-V1-SIGNATURE".to_vec();
        fs::write(&rmeta_path, &rmeta_bytes).expect("write rmeta v1");
        fs::write(&rlib_path, b"RLIB-BYTES-V1").expect("write rlib");

        let upstream = UpstreamAbiArtifactFiles {
            extern_name: "core_api",
            abi: UnitAbiCutoffFiles {
                crate_name: "core_api",
                crate_type: "rlib",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_path,
                proc_macro_dylib_path: None,
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: Some(&rlib_path),
        };

        let prev_dep = build_downstream_dependency_from_files(&upstream).expect("build prev dep");

        // Flip exactly 1 byte in .rmeta.
        rmeta_bytes[10] ^= 0x01;
        fs::write(&rmeta_path, &rmeta_bytes).expect("write mutated rmeta");

        let decision = evaluate_downstream_early_cutoff_from_files(std::slice::from_ref(&prev_dep), &[upstream])
            .expect("evaluate cutoff");
        let new_abi = compute_unit_abi_cutoff_from_files(&UnitAbiCutoffFiles {
            crate_name: "core_api",
            crate_type: "rlib",
            target_triple: "x86_64-unknown-linux-gnu",
            rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
            rmeta_path: &rmeta_path,
            proc_macro_dylib_path: None,
            exported_cfg_flags: BTreeMap::new(),
            max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        })
        .expect("compute mutated abi");

        assert_eq!(decision, EarlyCutoffDecision::RebuildDownstream {
            changed_dependencies: vec![ChangedAbiDependency {
                extern_name: "core_api".to_string(),
                kind: AbiChangeKind::DigestChanged,
                previous_crate_name: Some("core_api".to_string()),
                current_crate_name: Some("core_api".to_string()),
                previous_abi_digest_hex: Some(prev_dep.abi_cutoff_digest_hex),
                current_abi_digest_hex: Some(new_abi.digest_hex),
            }],
        });
    }

    #[test]
    fn proc_macro_dylib_change_forces_downstream_rebuild_even_with_identical_rmeta() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let rmeta_path = dir.path().join("libderive_macro.rmeta");
        let dylib_path = dir.path().join("libderive_macro.so");

        fs::write(&rmeta_path, b"PROC-MACRO-RMETA-CONSTANT").expect("write rmeta");
        fs::write(&dylib_path, b"ELF-PROC-MACRO-CODEGEN-V1").expect("write dylib v1");

        let upstream = UpstreamAbiArtifactFiles {
            extern_name: "derive_macro",
            abi: UnitAbiCutoffFiles {
                crate_name: "derive_macro",
                crate_type: "proc-macro",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_path,
                proc_macro_dylib_path: Some(&dylib_path),
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: None,
        };

        let prev_dep = build_downstream_dependency_from_files(&upstream).expect("build proc-macro dep");

        // Missing proc-macro dylib path must fail closed.
        let missing_dylib_err = compute_unit_abi_cutoff_from_files(&UnitAbiCutoffFiles {
            crate_name: "derive_macro",
            crate_type: "proc-macro",
            target_triple: "x86_64-unknown-linux-gnu",
            rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
            rmeta_path: &rmeta_path,
            proc_macro_dylib_path: None,
            exported_cfg_flags: BTreeMap::new(),
            max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        })
        .expect_err("proc-macro without dylib must fail closed");
        assert!(missing_dylib_err.to_string().contains("rust-abi-cutoff-missing-proc-macro-dylib"));

        // Mutate the proc-macro dylib while keeping .rmeta completely unchanged.
        fs::write(&dylib_path, b"ELF-PROC-MACRO-CODEGEN-V2-EMITS-NEW-TOKENS").expect("write dylib v2");

        let decision = evaluate_downstream_early_cutoff_from_files(&[prev_dep], &[upstream]).expect("evaluate pm");
        match decision {
            EarlyCutoffDecision::RebuildDownstream { changed_dependencies } => {
                assert_eq!(changed_dependencies.len(), 1);
                assert_eq!(changed_dependencies[0].extern_name, "derive_macro");
                assert_eq!(changed_dependencies[0].kind, AbiChangeKind::DigestChanged);
            }
            other => panic!("expected RebuildDownstream on proc-macro dylib change, got {other:?}"),
        }
    }

    #[test]
    fn frontier_json_atomic_round_trip_and_fail_closed_tamper_malformed_oversize_checks() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let rmeta_a = dir.path().join("libalpha.rmeta");
        let rmeta_b = dir.path().join("libbeta.rmeta");
        let rlib_a = dir.path().join("libalpha.rlib");
        fs::write(&rmeta_a, b"ALPHA-RMETA-V1").expect("write rmeta_a");
        fs::write(&rmeta_b, b"BETA-RMETA-V1").expect("write rmeta_b");
        fs::write(&rlib_a, b"ALPHA-RLIB-V1").expect("write rlib_a");

        // Bounded file hash enforces exact byte cap and produces lowercase 64-hex BLAKE3.
        let alpha_hash = hash_file_blake3_bounded(&rmeta_a, 64).expect("hash within bound");
        assert_eq!(alpha_hash, blake3::hash(b"ALPHA-RMETA-V1").to_hex().to_string());
        let oversize_hash_err =
            hash_file_blake3_bounded(&rmeta_a, 4).expect_err("file larger than max_bytes must fail closed");
        assert!(matches!(oversize_hash_err, Error::Bound(_)));

        let dep_b = build_downstream_dependency_from_files(&UpstreamAbiArtifactFiles {
            extern_name: "beta",
            abi: UnitAbiCutoffFiles {
                crate_name: "beta",
                crate_type: "rlib",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_b,
                proc_macro_dylib_path: None,
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: None,
        })
        .expect("dep_b");
        let dep_a = build_downstream_dependency_from_files(&UpstreamAbiArtifactFiles {
            extern_name: "alpha",
            abi: UnitAbiCutoffFiles {
                crate_name: "alpha",
                crate_type: "rlib",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_a,
                proc_macro_dylib_path: None,
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: Some(&rlib_a),
        })
        .expect("dep_a");

        // Atomic write canonicalizes order (beta, alpha -> alpha, beta) and seals frontier digest.
        let frontier_path = dir.path().join("state").join("downstream.abi-frontier.json");
        assert_eq!(read_abi_frontier_optional(&frontier_path).expect("missing optional"), None);

        let written = write_abi_frontier_atomic(&frontier_path, vec![dep_b, dep_a]).expect("atomic write");
        assert_eq!(written.schema, RUST_DOWNSTREAM_ABI_FRONTIER_SCHEMA);
        assert_eq!(written.dependencies[0].extern_name, "alpha");
        assert_eq!(written.dependencies[1].extern_name, "beta");

        let loaded = read_abi_frontier_bounded(&frontier_path).expect("read back valid frontier");
        assert_eq!(loaded, written);

        // 1. Tampered frontier_digest_hex fails closed.
        let tampered_path = dir.path().join("tampered.json");
        let mut tampered = written.clone();
        tampered.frontier_digest_hex = "0".repeat(BLAKE3_HEX_CHARS);
        fs::write(&tampered_path, serde_json::to_vec(&tampered).expect("encode tampered")).expect("write tampered");
        let tamper_err = read_abi_frontier_bounded(&tampered_path).expect_err("tampered digest must fail closed");
        assert!(tamper_err.to_string().contains("abi-frontier-digest-mismatch"));

        // 2. Malformed JSON fails closed.
        let malformed_path = dir.path().join("malformed.json");
        fs::write(&malformed_path, b"{not valid json").expect("write malformed");
        let malformed_err = read_abi_frontier_bounded(&malformed_path).expect_err("malformed JSON must fail closed");
        assert!(matches!(malformed_err, Error::Json(_)));

        // 3. Unknown JSON field fails closed (#[serde(deny_unknown_fields)]).
        let unknown_field_path = dir.path().join("unknown_field.json");
        let mut raw_val = serde_json::to_value(&written).expect("to_value");
        raw_val.as_object_mut().expect("object").insert("injected".to_string(), serde_json::json!(true));
        fs::write(&unknown_field_path, serde_json::to_vec(&raw_val).expect("encode unknown")).expect("write unknown");
        let unknown_err = read_abi_frontier_bounded(&unknown_field_path).expect_err("unknown field must fail closed");
        assert!(matches!(unknown_err, Error::Json(_)));

        // 4. Oversize JSON file (> MAX_ABI_FRONTIER_JSON_BYTES) fails closed before parsing.
        let oversize_path = dir.path().join("oversize.json");
        let oversize_len = usize::try_from(MAX_ABI_FRONTIER_JSON_BYTES + 16).expect("fits usize");
        fs::write(&oversize_path, vec![b' '; oversize_len]).expect("write oversize");
        let oversize_err = read_abi_frontier_bounded(&oversize_path).expect_err("oversize JSON must fail closed");
        assert!(matches!(oversize_err, Error::Bound(_)));
    }

    #[tokio::test]
    async fn rust_cache_records_looks_up_and_evaluates_unit_early_cutoff() {
        use std::sync::Arc;

        use snix_castore::blobservice::MemoryBlobService;
        use snix_castore::directoryservice::RedbDirectoryService;
        use snix_castore::directoryservice::RedbDirectoryServiceConfig;

        let dir = tempfile::tempdir().expect("create tempdir");
        let state_dir = dir.path().join("state");
        let directories = RedbDirectoryService::new("early-cutoff-test".to_string(), RedbDirectoryServiceConfig {
            path: None,
            read_only: false,
            cache_size: None,
        })
        .await
        .expect("memory directory service");
        let cache =
            RustCache::new(state_dir, Arc::new(MemoryBlobService::default()), Arc::new(directories)).expect("cache");

        let unit_key = blake3::hash(b"downstream-unit-v1").to_hex().to_string();
        assert_eq!(cache.lookup_abi_frontier(&unit_key).expect("missing lookup"), None);
        assert!(cache.lookup_abi_frontier("../escape").is_err());

        let rmeta_path = dir.path().join("libdep.rmeta");
        let rlib_path = dir.path().join("libdep.rlib");
        fs::write(&rmeta_path, b"DEP-RMETA-V1").expect("write rmeta");
        fs::write(&rlib_path, b"DEP-RLIB-V1").expect("write rlib");

        let upstream = UpstreamAbiArtifactFiles {
            extern_name: "dep",
            abi: UnitAbiCutoffFiles {
                crate_name: "dep",
                crate_type: "rlib",
                target_triple: "x86_64-unknown-linux-gnu",
                rustc_version_digest: rustc_digest(b"rustc-1.90.0"),
                rmeta_path: &rmeta_path,
                proc_macro_dylib_path: None,
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
            },
            rlib_path: Some(&rlib_path),
        };
        assert_eq!(
            cache
                .evaluate_unit_early_cutoff(&unit_key, std::slice::from_ref(&upstream))
                .expect("none before record"),
            None
        );

        let dep = build_downstream_dependency_from_files(&upstream).expect("dep");
        let recorded = cache.record_abi_frontier(&unit_key, vec![dep]).expect("record frontier");
        assert_eq!(cache.lookup_abi_frontier(&unit_key).expect("lookup"), Some(recorded));

        // Private .rlib edit -> ReuseDownstream!
        fs::write(&rlib_path, b"DEP-RLIB-V2-PRIVATE-EDIT").expect("rewrite rlib");
        let reuse = cache
            .evaluate_unit_early_cutoff(&unit_key, std::slice::from_ref(&upstream))
            .expect("evaluate reuse")
            .expect("recorded frontier exists");
        assert_eq!(reuse, EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies: 1,
            rlib_body_changed_count: 1,
        });

        // Public .rmeta edit -> RebuildDownstream!
        fs::write(&rmeta_path, b"DEP-RMETA-V2-PUBLIC-EDIT").expect("rewrite rmeta");
        let rebuild = cache
            .evaluate_unit_early_cutoff(&unit_key, &[upstream])
            .expect("evaluate rebuild")
            .expect("recorded frontier exists");
        assert!(matches!(rebuild, EarlyCutoffDecision::RebuildDownstream { .. }));
    }

    #[tokio::test]
    async fn source_abi_early_cutoff_mapping_hits_on_private_edit_and_misses_on_layout_change() {
        use std::sync::Arc;

        use crunch_rust_cache_core::RustArtifactIdentity;
        use crunch_rust_cache_core::RustUnitActionInput;
        use crunch_rust_cache_core::canonical_rust_action;
        use crunch_rust_cache_core::wrapper::WrapperArtifactKind;
        use crunch_rust_cache_core::wrapper::WrapperOutputContract;
        use snix_castore::blobservice::MemoryBlobService;
        use snix_castore::directoryservice::RedbDirectoryService;
        use snix_castore::directoryservice::RedbDirectoryServiceConfig;

        let dir = tempfile::tempdir().expect("create tempdir");
        let state_dir = dir.path().join("state");
        let upstream_src = dir.path().join("upstream_crate/src");
        fs::create_dir_all(&upstream_src).expect("create upstream src");

        let lib_v1 = "pub mod detail;\npub struct Handle { pub id: u32, tag: u8 }\npub fn api(x: u32) -> u32 { detail::calc(x) }\n";
        let detail_v1 =
            "fn private_step(x: u32) -> u32 { x + 1 }\npub fn calc(x: u32) -> u32 { private_step(x) * 2 }\n";
        fs::write(upstream_src.join("lib.rs"), lib_v1).expect("write lib v1");
        fs::write(upstream_src.join("detail.rs"), detail_v1).expect("write detail v1");

        let before_sources =
            collect_crate_rust_sources_bounded(&upstream_src, MAX_ABI_SOURCE_BYTES).expect("collect before sources");
        let abi_v1 = compute_crate_public_abi_from_dir(&upstream_src, MAX_ABI_SOURCE_BYTES).expect("abi v1");

        let directories = RedbDirectoryService::new("source-abi-cutoff-test".to_string(), RedbDirectoryServiceConfig {
            path: None,
            read_only: false,
            cache_size: None,
        })
        .await
        .expect("memory directory service");
        let cache =
            RustCache::new(state_dir, Arc::new(MemoryBlobService::default()), Arc::new(directories)).expect("cache");

        let d_a = "aa".repeat(32);
        let d_b = "bb".repeat(32);
        let mut downstream_input_v1 = RustUnitActionInput {
            unit_id: "downstream-unit".to_string(),
            package_id: "downstream-0.1.0".to_string(),
            crate_name: "downstream".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            profile: "dev".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: d_a.clone(),
            compiler_digest_blake3: d_a.clone(),
            compiler_version_digest_blake3: d_a.clone(),
            toolchain_closure_digest_blake3: d_a.clone(),
            execution_platform_digest_blake3: d_a.clone(),
            semantic_arguments: Vec::new(),
            admitted_environment: BTreeMap::new(),
            dependency_artifacts: vec![RustArtifactIdentity {
                role: "rlib".to_string(),
                name: "upstream_crate".to_string(),
                digest_blake3: d_a.clone(),
            }],
            host_artifacts: Vec::new(),
            build_script_facts: Vec::new(),
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: d_a.clone(),
        };
        let published_action = canonical_rust_action(downstream_input_v1.clone()).expect("canonical action");
        let outputs = vec![WrapperOutputContract {
            staged_relative_path: "libdownstream.rlib".to_string(),
            destination_path: "/workspace/target/libdownstream.rlib".to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 1_048_576,
            executable: false,
        }];

        let key_v1 = plan_wrapper_abi_cutoff_cache_key(
            &downstream_input_v1,
            &d_a,
            &[AbiDependencyKey::from_abi_digest("upstream_crate", abi_v1.clone()).with_full_artifact_digest(&d_a)],
            &outputs,
        )
        .expect("plan key v1");
        cache.record_source_abi_action_mapping(&key_v1, &published_action).expect("record mapping");

        // Edit upstream private fn body, comments, and non-generic non-inline pub fn body!
        let detail_v2 = "// faster internal impl\nfn private_step(x: u32) -> u32 { x.wrapping_add(1) }\npub fn calc(x: u32) -> u32 { private_step(x).saturating_mul(2) }\n";
        fs::write(upstream_src.join("detail.rs"), detail_v2).expect("write detail v2");

        let witness =
            verify_crate_dir_abi_cutoff_hit("upstream_crate", &before_sources, &upstream_src, MAX_ABI_SOURCE_BYTES)
                .expect("private body edit must mint VerifiedAbiCutoffHit");
        assert_eq!(witness.abi_digest(), &abi_v1);

        let abi_v2 = compute_crate_public_abi_from_dir(&upstream_src, MAX_ABI_SOURCE_BYTES).expect("abi v2");
        assert_eq!(abi_v1, abi_v2);

        // Full upstream .rlib digest changed from d_a -> d_b, yet downstream key hits!
        downstream_input_v1.dependency_artifacts[0].digest_blake3 = d_b.clone();
        let key_v2 = plan_wrapper_abi_cutoff_cache_key(
            &downstream_input_v1,
            &d_a,
            &[AbiDependencyKey::from_abi_digest("upstream_crate", abi_v2).with_full_artifact_digest(&d_b)],
            &outputs,
        )
        .expect("plan key v2");
        assert_eq!(key_v1.action_abi_ref, key_v2.action_abi_ref);

        let hit = cache
            .lookup_source_abi_action_mapping(&key_v2)
            .expect("lookup v2")
            .expect("must hit cached downstream action via ABI early-cutoff");
        assert_eq!(hit.published_action, published_action);

        // Edit private field of `pub struct Handle` (changes struct layout size/align!) -> MISS!
        let lib_v3 = "pub mod detail;\npub struct Handle { pub id: u32, tag: u64 }\npub fn api(x: u32) -> u32 { detail::calc(x) }\n";
        fs::write(upstream_src.join("lib.rs"), lib_v3).expect("write lib v3");
        assert!(
            verify_crate_dir_abi_cutoff_hit("upstream_crate", &before_sources, &upstream_src, MAX_ABI_SOURCE_BYTES)
                .is_err()
        );
        let abi_v3 = compute_crate_public_abi_from_dir(&upstream_src, MAX_ABI_SOURCE_BYTES).expect("abi v3");
        assert_ne!(abi_v1, abi_v3);
        let key_v3 = plan_wrapper_abi_cutoff_cache_key(
            &downstream_input_v1,
            &d_a,
            &[AbiDependencyKey::from_abi_digest("upstream_crate", abi_v3).with_full_artifact_digest(&d_b)],
            &outputs,
        )
        .expect("plan key v3");
        assert_eq!(cache.lookup_source_abi_action_mapping(&key_v3).expect("lookup v3"), None);
    }
}
