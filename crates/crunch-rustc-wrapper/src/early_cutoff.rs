//! Portable `rustc` invocation metadata extraction, `.rmeta`/proc-macro artifact
//! discovery, and downstream ABI early-cutoff evaluation/recording for
//! `crunch-rustc-wrapper`.
//!
//! Performs strictly bounded, portable filesystem I/O (zero Unix-only APIs) and
//! delegates all canonical hashing and early-cutoff decisions to
//! [`crunch_rust_cache::early_cutoff`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crunch_rust_cache::RustCache;
pub use crunch_rust_cache::early_cutoff::AbiDependencyKey;
pub use crunch_rust_cache::early_cutoff::AbiInterfaceDigest;
use crunch_rust_cache::early_cutoff::ChangedAbiDependency;
use crunch_rust_cache::early_cutoff::DEFAULT_MAX_ABI_ARTIFACT_BYTES;
use crunch_rust_cache::early_cutoff::DownstreamAbiDependency;
use crunch_rust_cache::early_cutoff::EarlyCutoffDecision;
use crunch_rust_cache::early_cutoff::MAX_DOWNSTREAM_ABI_DEPENDENCIES;
use crunch_rust_cache::early_cutoff::RUST_ABI_CUTOFF_SCHEMA;
use crunch_rust_cache::early_cutoff::RecordedSourceAbiActionMapping;
use crunch_rust_cache::early_cutoff::RustAbiCutoffDigest;
use crunch_rust_cache::early_cutoff::UnitAbiCutoffFiles;
use crunch_rust_cache::early_cutoff::UpstreamAbiArtifactFiles;
pub use crunch_rust_cache::early_cutoff::VerifiedAbiCutoffHit as SourceAbiCutoffWitness;
pub use crunch_rust_cache::early_cutoff::WrapperAbiCutoffCacheKey;
use crunch_rust_cache::early_cutoff::build_downstream_dependency_from_files;
use crunch_rust_cache::early_cutoff::canonical_downstream_abi_frontier_digest;
use crunch_rust_cache::early_cutoff::canonicalize_downstream_dependencies;
pub use crunch_rust_cache::early_cutoff::compute_crate_public_abi_from_dir;
pub use crunch_rust_cache::early_cutoff::compute_public_abi_digest;
use crunch_rust_cache::early_cutoff::compute_unit_abi_cutoff_from_files;
pub use crunch_rust_cache::early_cutoff::plan_wrapper_abi_cutoff_cache_key;
pub use crunch_rust_cache::early_cutoff::verify_abi_cutoff_hit;
pub use crunch_rust_cache::early_cutoff::verify_crate_abi_cutoff_hit;
use crunch_rust_cache_core::BLAKE3_HEX_CHARS;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::RustUnitAction;
use crunch_rust_cache_core::RustUnitActionInput;
use crunch_rust_cache_core::validate_rust_action;
use crunch_rust_cache_core::wrapper::AmbientEffect;
use crunch_rust_cache_core::wrapper::DeclaredInput;
use crunch_rust_cache_core::wrapper::DeclaredInputKind;
use crunch_rust_cache_core::wrapper::FilesystemEffect;
use crunch_rust_cache_core::wrapper::NetworkEffect;
use crunch_rust_cache_core::wrapper::WrapperArtifactKind;
use crunch_rust_cache_core::wrapper::WrapperEffectPolicy;
use crunch_rust_cache_core::wrapper::WrapperOutputContract;
use crunch_rust_cache_core::wrapper::WrapperResourceLimits;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;

use crate::Error;

/// Schema identifier for persisted wrapper `.rmeta` ABI cutoff sidecar records.
pub const WRAPPER_UNIT_ABI_CUTOFF_SIDECAR_SCHEMA: &str = "mantle.rustc-wrapper.abi-cutoff-sidecar.v1";

/// Subdirectory under a wrapper receipt/state directory where unit ABI cutoff
/// sidecars are stored.
pub const UNIT_ABI_CUTOFF_SIDECAR_DIRECTORY: &str = "abi-cutoff-v1";

/// Domain separator for canonical secondary ABI-cutoff action digests.
pub const ABI_CUTOFF_ACTION_DOMAIN: &str = "mantle.wrapper.abi-cutoff-action.v1";

/// Domain separator for canonical output-contract digests in ABI-cutoff index entries.
pub const ABI_CUTOFF_OUTPUT_CONTRACTS_DOMAIN: &str = "mantle.wrapper.abi-cutoff-output-contracts.v1";

/// Schema identifier for persisted secondary ABI-cutoff index pointer sidecars.
pub const WRAPPER_ABI_CUTOFF_INDEX_SCHEMA: &str = "mantle.rustc-wrapper.abi-cutoff-index.v1";

/// Subdirectory under local cache state where secondary ABI-cutoff index entries
/// are stored.
pub const ABI_CUTOFF_INDEX_DIRECTORY: &str = "abi-cutoff-index";

/// Wrapper receipt/response reason code emitted when a downstream compilation
/// is satisfied via verified ABI early-cutoff without invoking `rustc`.
pub const LOCAL_CACHE_ABI_EARLY_CUTOFF_HIT_REASON: &str = "local-cache-abi-early-cutoff-hit";

/// Maximum entries scanned in a single `rustc` output directory during artifact
/// discovery.
pub const MAX_OUT_DIR_SCAN_ENTRIES: usize = 4_096;

/// Maximum serialized byte size of a persisted unit ABI cutoff sidecar record.
pub const MAX_UNIT_ABI_SIDECAR_BYTES: u64 = 1_048_576;

/// Maximum serialized byte size of a persisted secondary ABI-cutoff index entry.
pub const MAX_ABI_CUTOFF_INDEX_BYTES: u64 = 4_194_304;

const DEFAULT_CRATE_TYPE: &str = "lib";
const PROC_MACRO_CRATE_TYPE: &str = "proc-macro";
const RLIB_CRATE_TYPE: &str = "rlib";
const BLAKE3_DIGEST_BYTES: usize = 32;
const FIELD_SEPARATOR: u8 = 0;
const NORMALIZED_EXTERN_PLACEHOLDER: &str = "<abi-cutoff-extern>";
const NORMALIZED_STAGE_PLACEHOLDER: &str = "<abi-cutoff-stage>";

/// One `--extern <name>=<path>` upstream artifact argument extracted from a
/// `rustc` invocation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternArtifactArg {
    pub extern_name: String,
    pub artifact_path: PathBuf,
}

/// Canonical ABI-relevant metadata extracted from `rustc` CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustcAbiMetadata {
    pub crate_name: Option<String>,
    pub crate_type: String,
    pub crate_types: Vec<String>,
    pub target_triple: String,
    pub has_explicit_target: bool,
    pub out_dir: Option<PathBuf>,
    pub output_file: Option<PathBuf>,
    pub extra_filename: Option<String>,
    pub emits_metadata: bool,
    #[serde(default)]
    pub emit_kinds: Vec<String>,
    #[serde(default)]
    pub has_lto_flag: bool,
    #[serde(default)]
    pub has_explicit_embed_bitcode: bool,
    #[serde(default)]
    pub has_unresolved_extern: bool,
    pub externs: Vec<ExternArtifactArg>,
    pub exported_cfg_flags: BTreeMap<String, String>,
    pub raw_cfg_flags: Vec<String>,
}

impl RustcAbiMetadata {
    /// Fill `crate_name` from a manifest fallback when `--crate-name` was not
    /// present in the `rustc` CLI arguments.
    pub fn apply_fallback_crate_name(&mut self, crate_name: &str) {
        if self.crate_name.is_none() && !crate_name.is_empty() {
            self.crate_name = Some(crate_name.to_string());
        }
    }

    /// Fill `target_triple` from a manifest fallback when `--target` was not
    /// present in the `rustc` CLI arguments.
    pub fn apply_fallback_target_triple(&mut self, target_triple: &str) {
        if !self.has_explicit_target && !target_triple.is_empty() {
            self.target_triple = target_triple.to_string();
        }
    }

    /// Resolve relative `--extern` artifact paths against `working_directory`
    /// while leaving absolute paths unchanged.
    pub fn resolve_relative_externs(&mut self, working_directory: &Path) {
        for extern_arg in &mut self.externs {
            if !extern_arg.artifact_path.is_absolute() {
                extern_arg.artifact_path = working_directory.join(&extern_arg.artifact_path);
            }
        }
        self.externs.sort();
    }

    /// Returns `true` when `--emit` explicitly requests metadata (and optional
    /// dep-info) without any codegen/linking output kind.
    #[must_use]
    pub fn is_metadata_only_emit(&self) -> bool {
        self.emits_metadata
            && !self.emit_kinds.is_empty()
            && self.emit_kinds.iter().all(|kind| kind == "metadata" || kind == "dep-info")
    }
}

/// Located `.rmeta`, proc-macro shared library, and `.rlib` artifacts produced
/// by a compiled Rust unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedUnitAbiArtifacts {
    pub rmeta_path: Option<PathBuf>,
    pub proc_macro_dylib_path: Option<PathBuf>,
    pub rlib_path: Option<PathBuf>,
}

/// Structured downstream early-cutoff outcome emitted by `crunch-rustc-wrapper`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WrapperEarlyCutoffOutcome {
    /// First time an ABI frontier was recorded for this downstream unit.
    RecordedInitial {
        dependency_count: usize,
        frontier_digest_hex: String,
    },
    /// Every upstream ABI digest, crate name, and extern edge matched the
    /// previously recorded frontier; downstream rebuild may be cut off.
    ReuseDownstream {
        unchanged_abi_dependencies: usize,
        rlib_body_changed_count: usize,
        frontier_digest_hex: String,
    },
    /// One or more upstream ABI dependencies changed; downstream unit must
    /// rebuild fail-closed and its frontier has been updated.
    RebuildDownstream {
        changed_dependencies: Vec<ChangedAbiDependency>,
        frontier_digest_hex: String,
    },
    /// Invocation does not carry upstream `.rmeta`/proc-macro ABI metadata.
    NotApplicable { reason: String },
}

/// Self-verifying persisted sidecar recording a compiled Rust unit's `.rmeta`
/// ABI early-cutoff digest and downstream early-cutoff verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedUnitAbiCutoffSidecar {
    pub schema: String,
    pub action_digest_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_abi_cutoff: Option<RustAbiCutoffDigest>,
    pub downstream_outcome: WrapperEarlyCutoffOutcome,
}

impl RecordedUnitAbiCutoffSidecar {
    /// Fail closed unless schema, action digest, and optional published ABI
    /// cutoff digest are well-formed.
    pub fn validate(&self) -> Result<(), Error> {
        if self.schema != WRAPPER_UNIT_ABI_CUTOFF_SIDECAR_SCHEMA {
            return Err(Error::Core(format!("early-cutoff-sidecar-schema-unsupported:{}", self.schema)));
        }
        if !is_valid_blake3_hex(&self.action_digest_hex) {
            return Err(Error::Core("early-cutoff-sidecar-action-digest-invalid".to_string()));
        }
        if let Some(published) = &self.published_abi_cutoff {
            if published.schema != RUST_ABI_CUTOFF_SCHEMA {
                return Err(Error::Core(format!("early-cutoff-digest-schema-unsupported:{}", published.schema)));
            }
            if !is_valid_blake3_hex(&published.digest_hex) {
                return Err(Error::Core("early-cutoff-digest-hex-invalid".to_string()));
            }
            let expected_hex = blake3::Hash::from_bytes(published.digest_bytes).to_hex().to_string();
            if published.digest_hex != expected_hex {
                return Err(Error::Core("early-cutoff-digest-bytes-mismatch".to_string()));
            }
        }
        match &self.downstream_outcome {
            WrapperEarlyCutoffOutcome::RecordedInitial {
                frontier_digest_hex, ..
            }
            | WrapperEarlyCutoffOutcome::ReuseDownstream {
                frontier_digest_hex, ..
            }
            | WrapperEarlyCutoffOutcome::RebuildDownstream {
                frontier_digest_hex, ..
            } => {
                if !is_valid_blake3_hex(frontier_digest_hex) {
                    return Err(Error::Core("early-cutoff-sidecar-frontier-digest-invalid".to_string()));
                }
            }
            WrapperEarlyCutoffOutcome::NotApplicable { reason } => {
                if reason.is_empty() {
                    return Err(Error::Core("early-cutoff-sidecar-empty-reason".to_string()));
                }
            }
        }
        Ok(())
    }
}

/// Inputs required when recording early-cutoff metadata for a published compile.
#[derive(Debug, Clone)]
pub struct PublishEarlyCutoffInput<'a> {
    pub action_ref: &'a str,
    pub rustc_version_digest_hex: &'a str,
    pub fallback_crate_name: &'a str,
    pub fallback_target_triple: &'a str,
    pub working_directory: &'a Path,
    pub arguments: &'a [String],
    pub stage_root: &'a Path,
    pub staged_output_paths: &'a [PathBuf],
    pub sidecar_root: &'a Path,
    pub max_artifact_bytes: u64,
}

/// Result of opportunistic early-cutoff recording after local cache publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishEarlyCutoffReport {
    pub published_abi_cutoff: Option<RustAbiCutoffDigest>,
    pub downstream_outcome: WrapperEarlyCutoffOutcome,
    pub sidecar_path: Option<PathBuf>,
}

/// Portable default host target triple used when `rustc` arguments omit `--target`.
#[must_use]
pub fn default_host_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        ("aarch64", "windows") => "aarch64-pc-windows-msvc",
        _ => "unknown-unknown-unknown",
    }
}

/// Extract a canonical lowercase 64-character BLAKE3 hex action digest from
/// either a raw 64-hex string or a typed `mantle-rust-action://blake3/<hex>` ref.
pub fn action_digest_hex_from_ref(action_ref_or_hex: &str) -> Result<&str, Error> {
    let hex = action_ref_or_hex.strip_prefix(RUST_ACTION_REF_PREFIX).unwrap_or(action_ref_or_hex);
    if !is_valid_blake3_hex(hex) {
        return Err(Error::Core("early-cutoff-action-digest-invalid".to_string()));
    }
    assert_eq!(hex.len(), BLAKE3_HEX_CHARS);
    Ok(hex)
}

/// Parse `rustc` invocation CLI arguments into canonical ABI-relevant metadata.
///
/// Extracts `--crate-name`, `--crate-type` (defaulting to `"lib"`, detecting
/// `"proc-macro"` fail-closed), `--target` (defaulting to host target),
/// `--extern <name>=<path>` upstream artifact paths, `--cfg` flags (sorted
/// deterministically while ignoring `--check-cfg`), `--out-dir`, `-o`, `--emit`,
/// and `-C extra-filename`.
#[must_use]
pub fn extract_rustc_abi_metadata_from_args(args: &[String]) -> RustcAbiMetadata {
    let mut crate_name = None;
    let mut crate_types = Vec::new();
    let mut target_triple = default_host_target_triple().to_string();
    let mut has_explicit_target = false;
    let mut out_dir = None;
    let mut output_file = None;
    let mut extra_filename = None;
    let mut emits_metadata = false;
    let mut emit_kind_set = BTreeSet::new();
    let mut has_lto_flag = false;
    let mut has_explicit_embed_bitcode = false;
    let mut has_unresolved_extern = false;
    let mut externs = Vec::new();
    let mut raw_cfg_set = BTreeSet::new();
    let mut grouped_cfgs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    let mut index = 0_usize;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = args.get(index.saturating_add(1)).map(String::as_str);

        if let Some((value, consumed)) = parse_flag_value(arg, next, "--crate-name") {
            if !value.is_empty() {
                crate_name = Some(value.to_string());
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--crate-type") {
            for item in value.split(',').filter(|part| !part.is_empty()) {
                crate_types.push(item.to_string());
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--target") {
            if !value.is_empty() {
                target_triple = value.to_string();
                has_explicit_target = true;
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--extern") {
            if let Some(parsed) = parse_extern_arg(value) {
                externs.push(parsed);
            } else if !is_builtin_pathless_extern(value) {
                has_unresolved_extern = true;
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--cfg") {
            if !value.is_empty() {
                raw_cfg_set.insert(value.to_string());
                insert_cfg_flag(&mut grouped_cfgs, value);
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--out-dir") {
            if !value.is_empty() {
                out_dir = Some(PathBuf::from(value));
            }
            index = index.saturating_add(consumed);
            continue;
        }
        if let Some((value, consumed)) = parse_flag_value(arg, next, "--emit") {
            if emit_arg_includes_metadata(value) {
                emits_metadata = true;
            }
            collect_emit_kinds(value, &mut emit_kind_set);
            index = index.saturating_add(consumed);
            continue;
        }
        if arg == "-o" {
            if let Some(value) = next
                && !value.is_empty()
            {
                output_file = Some(PathBuf::from(value));
                index = index.saturating_add(2);
                continue;
            }
            index = index.saturating_add(1);
            continue;
        }
        if let Some(value) = arg.strip_prefix("-o")
            && !value.is_empty()
        {
            output_file = Some(PathBuf::from(value));
            index = index.saturating_add(1);
            continue;
        }
        if let Some((value, consumed)) = parse_codegen_option(arg, next) {
            if let Some(suffix) = value.strip_prefix("extra-filename=")
                && !suffix.is_empty()
            {
                extra_filename = Some(suffix.to_string());
            }
            if codegen_option_enables_lto(value) {
                has_lto_flag = true;
            }
            if codegen_option_enables_embed_bitcode(value) {
                has_explicit_embed_bitcode = true;
            }
            index = index.saturating_add(consumed);
            continue;
        }

        index = index.saturating_add(1);
    }

    let crate_type = resolve_primary_crate_type(&crate_types);
    externs.sort();

    let mut exported_cfg_flags = BTreeMap::new();
    for (key, values) in grouped_cfgs {
        let joined = values.into_iter().collect::<Vec<_>>().join(",");
        exported_cfg_flags.insert(key, joined);
    }
    let raw_cfg_flags = raw_cfg_set.into_iter().collect::<Vec<_>>();
    let emit_kinds = emit_kind_set.into_iter().collect::<Vec<_>>();

    assert!(!crate_type.is_empty());
    assert!(!target_triple.is_empty());
    RustcAbiMetadata {
        crate_name,
        crate_type,
        crate_types,
        target_triple,
        has_explicit_target,
        out_dir,
        output_file,
        extra_filename,
        emits_metadata,
        emit_kinds,
        has_lto_flag,
        has_explicit_embed_bitcode,
        has_unresolved_extern,
        externs,
        exported_cfg_flags,
        raw_cfg_flags,
    }
}

/// Locate the produced `.rmeta` file (and proc-macro shared library
/// `.so`/`.dylib`/`.dll` when `crate_type == "proc-macro"`, plus optional `.rlib`)
/// among explicit `output_paths` and/or inside `out_dir`.
///
/// Strictly rejects symlinks and bounds directory scanning to
/// [`MAX_OUT_DIR_SCAN_ENTRIES`].
pub fn locate_published_rmeta_and_proc_macro(
    metadata: &RustcAbiMetadata,
    out_dir: Option<&Path>,
    output_paths: &[PathBuf],
) -> Result<LocatedUnitAbiArtifacts, Error> {
    let mut candidates = Vec::new();
    for path in output_paths {
        if let Some(regular_path) = verify_regular_candidate(path)? {
            candidates.push(regular_path);
        }
    }
    if let Some(dir) = out_dir {
        collect_dir_regular_files_bounded(dir, &mut candidates)?;
    }
    candidates.sort();
    candidates.dedup();

    let crate_name = metadata.crate_name.as_deref();
    let extra = metadata.extra_filename.as_deref();

    let rmeta_path = select_matching_artifact(&candidates, crate_name, extra, &["rmeta"]);
    let rlib_path = select_matching_artifact(&candidates, crate_name, extra, &["rlib"]);
    let proc_macro_dylib_path = if metadata.crate_type == PROC_MACRO_CRATE_TYPE {
        select_matching_artifact(&candidates, crate_name, extra, &["so", "dylib", "dll"])
    } else {
        None
    };

    Ok(LocatedUnitAbiArtifacts {
        rmeta_path,
        proc_macro_dylib_path,
        rlib_path,
    })
}

/// Locate the compiled unit's `.rmeta` (and proc-macro dylib when
/// `crate_type == "proc-macro"`) and compute its canonical [`RustAbiCutoffDigest`]
/// via [`compute_unit_abi_cutoff_from_files`].
///
/// Returns `Ok(None)` for non-library crate types (such as `"bin"`) or
/// invocations that did not emit a `.rmeta` file. Fails closed if a `proc-macro`
/// compilation emitted `.rmeta` without its shared library or if any artifact
/// violates bounded hashing invariants.
pub fn compute_published_unit_abi_cutoff(
    metadata: &RustcAbiMetadata,
    rustc_version_digest: [u8; BLAKE3_DIGEST_BYTES],
    out_dir: Option<&Path>,
    output_paths: &[PathBuf],
    max_artifact_bytes: u64,
) -> Result<Option<RustAbiCutoffDigest>, Error> {
    assert!(max_artifact_bytes > 0);
    if !is_library_abi_crate_type(&metadata.crate_type) {
        return Ok(None);
    }
    let located = locate_published_rmeta_and_proc_macro(metadata, out_dir, output_paths)?;
    let Some(rmeta_path) = located.rmeta_path.as_deref() else {
        return Ok(None);
    };
    let crate_name = metadata
        .crate_name
        .as_deref()
        .ok_or_else(|| Error::Core("early-cutoff-missing-crate-name".to_string()))?;
    let digest = compute_unit_abi_cutoff_from_files(&UnitAbiCutoffFiles {
        crate_name,
        crate_type: &metadata.crate_type,
        target_triple: &metadata.target_triple,
        rustc_version_digest,
        rmeta_path,
        proc_macro_dylib_path: located.proc_macro_dylib_path.as_deref(),
        exported_cfg_flags: metadata.exported_cfg_flags.clone(),
        max_artifact_bytes,
    })
    .map_err(|error| Error::Core(format!("early-cutoff-compute:{error}")))?;
    assert_eq!(digest.digest_hex.len(), BLAKE3_HEX_CHARS);
    Ok(Some(digest))
}

/// Compute upstream [`DownstreamAbiDependency`] entries from `--extern` artifact
/// files on disk, evaluate [`RustCache::evaluate_unit_early_cutoff`] against any
/// previously recorded frontier for `action_digest_hex`, and atomically persist
/// the updated frontier via [`RustCache::record_abi_frontier`].
pub fn evaluate_and_record_wrapper_early_cutoff(
    cache: &RustCache,
    action_digest_hex: &str,
    rustc_version_digest_hex: &str,
    metadata: &RustcAbiMetadata,
) -> Result<WrapperEarlyCutoffOutcome, Error> {
    evaluate_and_record_wrapper_early_cutoff_bounded(
        cache,
        action_digest_hex,
        rustc_version_digest_hex,
        metadata,
        DEFAULT_MAX_ABI_ARTIFACT_BYTES,
    )
}

/// Bounded variant of [`evaluate_and_record_wrapper_early_cutoff`] accepting an
/// explicit `max_artifact_bytes` ceiling.
pub fn evaluate_and_record_wrapper_early_cutoff_bounded(
    cache: &RustCache,
    action_digest_hex: &str,
    rustc_version_digest_hex: &str,
    metadata: &RustcAbiMetadata,
    max_artifact_bytes: u64,
) -> Result<WrapperEarlyCutoffOutcome, Error> {
    assert!(max_artifact_bytes > 0);
    let unit_key = action_digest_hex_from_ref(action_digest_hex)?;
    let rustc_version_digest = parse_blake3_hex_32(rustc_version_digest_hex)?;

    if metadata.externs.is_empty() {
        return Ok(WrapperEarlyCutoffOutcome::NotApplicable {
            reason: "no-extern-dependencies".to_string(),
        });
    }
    if metadata.externs.len() > MAX_DOWNSTREAM_ABI_DEPENDENCIES {
        return Err(Error::Bound(format!(
            "early-cutoff-too-many-externs:{}>{MAX_DOWNSTREAM_ABI_DEPENDENCIES}",
            metadata.externs.len()
        )));
    }

    let mut resolved = Vec::with_capacity(metadata.externs.len());
    for extern_arg in &metadata.externs {
        match resolve_upstream_extern(extern_arg)? {
            ResolvedExtern::Applicable(item) => resolved.push(item),
            ResolvedExtern::NotApplicable(reason) => {
                return Ok(WrapperEarlyCutoffOutcome::NotApplicable { reason });
            }
        }
    }

    let mut upstream_files = Vec::with_capacity(resolved.len());
    for item in &resolved {
        upstream_files.push(UpstreamAbiArtifactFiles {
            extern_name: &item.extern_name,
            abi: UnitAbiCutoffFiles {
                crate_name: &item.crate_name,
                crate_type: item.crate_type,
                target_triple: &metadata.target_triple,
                rustc_version_digest,
                rmeta_path: &item.rmeta_path,
                proc_macro_dylib_path: item.proc_macro_dylib_path.as_deref(),
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes,
            },
            rlib_path: item.rlib_path.as_deref(),
        });
    }

    let mut current_dependencies: Vec<DownstreamAbiDependency> = Vec::with_capacity(upstream_files.len());
    for upstream in &upstream_files {
        let dependency = build_downstream_dependency_from_files(upstream)
            .map_err(|error| Error::Core(format!("early-cutoff-upstream-dep:{error}")))?;
        current_dependencies.push(dependency);
    }

    let previous_decision = cache
        .evaluate_unit_early_cutoff(unit_key, &upstream_files)
        .map_err(|error| Error::Core(format!("early-cutoff-evaluate:{error}")))?;

    let dependency_count = current_dependencies.len();
    let recorded = cache
        .record_abi_frontier(unit_key, current_dependencies)
        .map_err(|error| Error::Core(format!("early-cutoff-record-frontier:{error}")))?;
    assert_eq!(recorded.frontier_digest_hex.len(), BLAKE3_HEX_CHARS);

    let outcome = match previous_decision {
        None => WrapperEarlyCutoffOutcome::RecordedInitial {
            dependency_count,
            frontier_digest_hex: recorded.frontier_digest_hex,
        },
        Some(EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies,
            rlib_body_changed_count,
        }) => WrapperEarlyCutoffOutcome::ReuseDownstream {
            unchanged_abi_dependencies,
            rlib_body_changed_count,
            frontier_digest_hex: recorded.frontier_digest_hex,
        },
        Some(EarlyCutoffDecision::RebuildDownstream { changed_dependencies }) => {
            WrapperEarlyCutoffOutcome::RebuildDownstream {
                changed_dependencies,
                frontier_digest_hex: recorded.frontier_digest_hex,
            }
        }
    };
    Ok(outcome)
}

/// Opportunistically compute a compiled unit's `.rmeta` ABI cutoff digest,
/// evaluate/record its downstream ABI frontier in `cache`, and persist a
/// self-verifying sidecar under `input.sidecar_root` when ABI metadata is
/// present.
///
/// Fails closed on corrupted existing frontiers/sidecars, symlinks, or missing
/// proc-macro dylibs while remaining 100% backward-compatible (no-op) for
/// invocations without `.rmeta` outputs or `--extern` dependencies.
pub fn record_published_compile_early_cutoff(
    cache: &RustCache,
    input: &PublishEarlyCutoffInput<'_>,
) -> Result<PublishEarlyCutoffReport, Error> {
    assert!(input.max_artifact_bytes > 0);
    let action_digest_hex = action_digest_hex_from_ref(input.action_ref)?;
    let rustc_version_digest = parse_blake3_hex_32(input.rustc_version_digest_hex)?;

    let mut metadata = extract_rustc_abi_metadata_from_args(input.arguments);
    metadata.apply_fallback_crate_name(input.fallback_crate_name);
    metadata.apply_fallback_target_triple(input.fallback_target_triple);
    metadata.resolve_relative_externs(input.working_directory);

    let artifact_limit = input.max_artifact_bytes.min(DEFAULT_MAX_ABI_ARTIFACT_BYTES);
    let published_abi_cutoff = compute_published_unit_abi_cutoff(
        &metadata,
        rustc_version_digest,
        Some(input.stage_root),
        input.staged_output_paths,
        artifact_limit,
    )?;

    let downstream_outcome = evaluate_and_record_wrapper_early_cutoff_bounded(
        cache,
        action_digest_hex,
        input.rustc_version_digest_hex,
        &metadata,
        artifact_limit,
    )?;

    let has_abi_activity = published_abi_cutoff.is_some()
        || !matches!(downstream_outcome, WrapperEarlyCutoffOutcome::NotApplicable { .. });

    let sidecar_path = if has_abi_activity {
        let path = unit_abi_cutoff_sidecar_path(input.sidecar_root, action_digest_hex)?;
        // Fail closed if an existing sidecar at this path has been tampered with.
        let _existing = read_unit_abi_cutoff_sidecar_optional(&path)?;
        let sidecar = RecordedUnitAbiCutoffSidecar {
            schema: WRAPPER_UNIT_ABI_CUTOFF_SIDECAR_SCHEMA.to_string(),
            action_digest_hex: action_digest_hex.to_string(),
            published_abi_cutoff: published_abi_cutoff.clone(),
            downstream_outcome: downstream_outcome.clone(),
        };
        write_unit_abi_cutoff_sidecar_atomic(&path, &sidecar)?;
        Some(path)
    } else {
        None
    };

    Ok(PublishEarlyCutoffReport {
        published_abi_cutoff,
        downstream_outcome,
        sidecar_path,
    })
}

/// Canonical path of a unit's persisted ABI cutoff sidecar beneath `sidecar_root`.
pub fn unit_abi_cutoff_sidecar_path(sidecar_root: &Path, action_digest_hex: &str) -> Result<PathBuf, Error> {
    let hex = action_digest_hex_from_ref(action_digest_hex)?;
    let path = sidecar_root.join(UNIT_ABI_CUTOFF_SIDECAR_DIRECTORY).join(format!("{hex}.json"));
    assert!(path.starts_with(sidecar_root));
    Ok(path)
}

/// Atomically persist a validated [`RecordedUnitAbiCutoffSidecar`] via
/// `tempfile::Builder` + `sync_all` + `persist`.
pub fn write_unit_abi_cutoff_sidecar_atomic(path: &Path, sidecar: &RecordedUnitAbiCutoffSidecar) -> Result<(), Error> {
    sidecar.validate()?;
    let encoded = serde_json::to_vec(sidecar).map_err(|source| Error::Json {
        context: "encode-early-cutoff-sidecar".to_string(),
        source,
    })?;
    if encoded.is_empty() || encoded.len() as u64 > MAX_UNIT_ABI_SIDECAR_BYTES {
        return Err(Error::Bound(format!(
            "early-cutoff-sidecar-size-invalid:{}>{MAX_UNIT_ABI_SIDECAR_BYTES}",
            encoded.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| Error::Core("early-cutoff-sidecar-parent-missing".to_string()))?;
    fs::create_dir_all(parent).map_err(|source| Error::Io {
        context: format!("create-early-cutoff-sidecar-dir:{}", parent.display()),
        source,
    })?;
    let mut temp = Builder::new().prefix("abi-sidecar-").tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-early-cutoff-sidecar-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|source| Error::Io {
        context: format!("write-early-cutoff-sidecar:{}", path.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-early-cutoff-sidecar:{}", path.display()),
        source,
    })?;
    temp.persist(path).map_err(|error| Error::Io {
        context: format!("persist-early-cutoff-sidecar:{}", path.display()),
        source: error.error,
    })?;
    assert!(path.is_file());
    Ok(())
}

/// Read and strictly validate a persisted [`RecordedUnitAbiCutoffSidecar`] under
/// [`MAX_UNIT_ABI_SIDECAR_BYTES`], failing closed on symlinks, oversize files,
/// malformed JSON, unknown fields, or digest mismatches.
pub fn read_unit_abi_cutoff_sidecar_bounded(path: &Path) -> Result<RecordedUnitAbiCutoffSidecar, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-early-cutoff-sidecar:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::Policy(format!("early-cutoff-sidecar-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_UNIT_ABI_SIDECAR_BYTES {
        return Err(Error::Bound(format!(
            "early-cutoff-sidecar-too-large:{}>{MAX_UNIT_ABI_SIDECAR_BYTES}",
            metadata.len()
        )));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-early-cutoff-sidecar:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_UNIT_ABI_SIDECAR_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-early-cutoff-sidecar:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_UNIT_ABI_SIDECAR_BYTES {
        return Err(Error::Bound(format!(
            "early-cutoff-sidecar-too-large:{}>{MAX_UNIT_ABI_SIDECAR_BYTES}",
            bytes.len()
        )));
    }
    let sidecar: RecordedUnitAbiCutoffSidecar = serde_json::from_slice(&bytes).map_err(|source| Error::Json {
        context: format!("decode-early-cutoff-sidecar:{}", path.display()),
        source,
    })?;
    sidecar.validate()?;
    Ok(sidecar)
}

/// Read an optional [`RecordedUnitAbiCutoffSidecar`], returning `Ok(None)` only
/// when the file does not exist.
pub fn read_unit_abi_cutoff_sidecar_optional(path: &Path) -> Result<Option<RecordedUnitAbiCutoffSidecar>, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_unit_abi_cutoff_sidecar_bounded(path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-early-cutoff-sidecar:{}", path.display()),
            source,
        }),
    }
}

/// Self-verifying persisted secondary index entry mapping a canonical
/// `abi_cutoff_action_digest_hex` to a previously published primary
/// [`RustUnitAction`], its upstream ABI frontier digest, and its output
/// contract digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedAbiCutoffIndexEntry {
    pub schema: String,
    pub abi_cutoff_action_digest_hex: String,
    pub published_action_ref: String,
    pub published_action_digest_hex: String,
    pub published_action: RustUnitAction,
    pub frontier_digest_hex: String,
    pub output_contracts_digest_hex: String,
}

impl RecordedAbiCutoffIndexEntry {
    /// Fail closed unless schema, digests, and embedded [`RustUnitAction`] are
    /// cryptographically well-formed and self-consistent.
    pub fn validate(&self) -> Result<(), Error> {
        if self.schema != WRAPPER_ABI_CUTOFF_INDEX_SCHEMA {
            return Err(Error::Core(format!("abi-cutoff-index-schema-unsupported:{}", self.schema)));
        }
        if !is_valid_blake3_hex(&self.abi_cutoff_action_digest_hex) {
            return Err(Error::Core("abi-cutoff-index-action-digest-invalid".to_string()));
        }
        if !is_valid_blake3_hex(&self.published_action_digest_hex) {
            return Err(Error::Core("abi-cutoff-index-published-digest-invalid".to_string()));
        }
        if !is_valid_blake3_hex(&self.frontier_digest_hex) {
            return Err(Error::Core("abi-cutoff-index-frontier-digest-invalid".to_string()));
        }
        if !is_valid_blake3_hex(&self.output_contracts_digest_hex) {
            return Err(Error::Core("abi-cutoff-index-output-contracts-digest-invalid".to_string()));
        }
        validate_rust_action(&self.published_action).map_err(|error| Error::Core(String::from(error.code())))?;
        if self.published_action_ref != self.published_action.action_ref {
            return Err(Error::Core("abi-cutoff-index-published-action-ref-mismatch".to_string()));
        }
        let derived_hex = action_digest_hex_from_ref(&self.published_action_ref)?;
        if derived_hex != self.published_action_digest_hex {
            return Err(Error::Core("abi-cutoff-index-published-action-digest-mismatch".to_string()));
        }
        Ok(())
    }
}

/// Canonical inputs required to check early-cutoff reuse eligibility and compute
/// the secondary `abi_cutoff_action_digest_hex` for a wrapper invocation.
#[derive(Debug, Clone)]
pub struct AbiCutoffActionContext<'a> {
    pub policy_id: &'a str,
    pub real_compiler_path: &'a str,
    pub working_directory: &'a Path,
    pub arguments: &'a [String],
    pub admitted_environment: &'a BTreeMap<String, String>,
    pub declared_inputs: &'a [DeclaredInput],
    pub output_contracts: &'a [WrapperOutputContract],
    pub effects: &'a WrapperEffectPolicy,
    pub limits: &'a WrapperResourceLimits,
    pub action: &'a RustUnitAction,
    pub max_artifact_bytes: u64,
}

/// Verified secondary ABI-cutoff hit ready to restore from [`RustCache`]
/// without spawning `rustc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAbiCutoffHit {
    pub abi_cutoff_action_digest_hex: String,
    pub published_action: RustUnitAction,
    pub frontier_digest_hex: String,
    pub output_contracts_digest_hex: String,
    pub unchanged_abi_dependencies: usize,
    pub rlib_body_changed_count: usize,
    pub current_dependencies: Vec<DownstreamAbiDependency>,
    pub metadata: RustcAbiMetadata,
}

/// Enforce the strict soundness invariant for zero-compile downstream early-cutoff
/// reuse.
///
/// Only non-linking library compilations (`crate_type` explicitly in
/// `{"lib", "rlib"}` AND `target_kind` in `{"lib", "rlib"}`) with resolved
/// `--extern <name>=<path>` dependencies and NO LTO flags (`-C lto`,
/// `-C linker-plugin-lto`, `-C prefer-dynamic`, or `-C embed-bitcode=yes` when
/// linking) are eligible. Final linking crate types (`bin`, `cdylib`, `dylib`,
/// `staticlib`, `proc-macro`), omitted `--crate-type` (which `rustc` defaults
/// to `bin`), LTO builds, and unresolved `--extern` arguments fail closed.
pub fn check_early_cutoff_reuse_eligibility(
    metadata: &RustcAbiMetadata,
    target_kind: &str,
) -> Result<(), &'static str> {
    if metadata.externs.is_empty() {
        return Err("no-extern-dependencies");
    }
    if metadata.has_unresolved_extern {
        return Err("unresolved-extern-argument");
    }
    if metadata.externs.len() > MAX_DOWNSTREAM_ABI_DEPENDENCIES {
        return Err("too-many-extern-dependencies");
    }
    if !matches!(target_kind, "lib" | "rlib") {
        return Err("linking-or-unsupported-target-kind");
    }
    if metadata.crate_types.is_empty() {
        return Err("missing-explicit-crate-type");
    }
    if !metadata.crate_types.iter().all(|crate_type| matches!(crate_type.as_str(), "lib" | "rlib")) {
        return Err("linking-or-unsupported-crate-type");
    }
    if metadata.has_lto_flag {
        return Err("lto-flag-enabled");
    }
    if metadata.has_explicit_embed_bitcode && !metadata.is_metadata_only_emit() {
        return Err("embed-bitcode-with-link");
    }
    Ok(())
}

/// Canonical path of a secondary ABI-cutoff index entry beneath `index_root`.
pub fn abi_cutoff_index_path(index_root: &Path, abi_cutoff_action_digest_hex: &str) -> Result<PathBuf, Error> {
    if !is_valid_blake3_hex(abi_cutoff_action_digest_hex) {
        return Err(Error::Core("abi-cutoff-index-digest-invalid".to_string()));
    }
    let path = index_root.join(ABI_CUTOFF_INDEX_DIRECTORY).join(format!("{abi_cutoff_action_digest_hex}.json"));
    assert!(path.starts_with(index_root));
    Ok(path)
}

/// Atomically persist a validated [`RecordedAbiCutoffIndexEntry`] via
/// `tempfile::Builder` + `sync_all` + `persist`.
pub fn write_abi_cutoff_index_entry_atomic(path: &Path, entry: &RecordedAbiCutoffIndexEntry) -> Result<(), Error> {
    entry.validate()?;
    let encoded = serde_json::to_vec(entry).map_err(|source| Error::Json {
        context: "encode-abi-cutoff-index".to_string(),
        source,
    })?;
    if encoded.is_empty() || encoded.len() as u64 > MAX_ABI_CUTOFF_INDEX_BYTES {
        return Err(Error::Bound(format!(
            "abi-cutoff-index-size-invalid:{}>{MAX_ABI_CUTOFF_INDEX_BYTES}",
            encoded.len()
        )));
    }
    let parent = path.parent().ok_or_else(|| Error::Core("abi-cutoff-index-parent-missing".to_string()))?;
    fs::create_dir_all(parent).map_err(|source| Error::Io {
        context: format!("create-abi-cutoff-index-dir:{}", parent.display()),
        source,
    })?;
    let mut temp = Builder::new().prefix("abi-index-").tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-abi-cutoff-index-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(&encoded).map_err(|source| Error::Io {
        context: format!("write-abi-cutoff-index:{}", path.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-abi-cutoff-index:{}", path.display()),
        source,
    })?;
    temp.persist(path).map_err(|error| Error::Io {
        context: format!("persist-abi-cutoff-index:{}", path.display()),
        source: error.error,
    })?;
    assert!(path.is_file());
    Ok(())
}

/// Read and strictly validate a persisted [`RecordedAbiCutoffIndexEntry`] under
/// [`MAX_ABI_CUTOFF_INDEX_BYTES`], failing closed on symlinks, non-regular
/// files, oversize payloads, malformed JSON, unknown fields, invalid
/// [`RustUnitAction`], or digest mismatches.
pub fn read_abi_cutoff_index_entry_bounded(path: &Path) -> Result<RecordedAbiCutoffIndexEntry, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-abi-cutoff-index:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::Policy(format!("abi-cutoff-index-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_ABI_CUTOFF_INDEX_BYTES {
        return Err(Error::Bound(format!(
            "abi-cutoff-index-too-large:{}>{MAX_ABI_CUTOFF_INDEX_BYTES}",
            metadata.len()
        )));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-abi-cutoff-index:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_ABI_CUTOFF_INDEX_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-abi-cutoff-index:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_ABI_CUTOFF_INDEX_BYTES {
        return Err(Error::Bound(format!("abi-cutoff-index-too-large:{}>{MAX_ABI_CUTOFF_INDEX_BYTES}", bytes.len())));
    }
    let entry: RecordedAbiCutoffIndexEntry = serde_json::from_slice(&bytes).map_err(|source| Error::Json {
        context: format!("decode-abi-cutoff-index:{}", path.display()),
        source,
    })?;
    entry.validate()?;
    Ok(entry)
}

/// Read an optional [`RecordedAbiCutoffIndexEntry`], returning `Ok(None)` only
/// when the file does not exist.
pub fn read_abi_cutoff_index_entry_optional(path: &Path) -> Result<Option<RecordedAbiCutoffIndexEntry>, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_abi_cutoff_index_entry_bounded(path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-abi-cutoff-index:{}", path.display()),
            source,
        }),
    }
}

/// Verified source-level ABI early-cutoff cache hit resolved by
/// `crunch-rustc-wrapper` using `(dep_crate_name, dep_abi_interface_digest)`
/// dependency keying alongside full artifact digests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAbiCutoffLookupHit {
    pub cache_key: WrapperAbiCutoffCacheKey,
    pub mapping: RecordedSourceAbiActionMapping,
}

/// Plan and record a downstream crate's source-level Public-ABI early-cutoff
/// cache key mapping `(dep_crate_name, dep_abi_interface_digest)` ->
/// `published_action` in `cache`.
pub fn record_downstream_source_abi_cutoff_entry(
    cache: &RustCache,
    downstream_action_input: &RustUnitActionInput,
    arguments_blake3: &str,
    dependency_keys: &[AbiDependencyKey],
    output_contracts: &[WrapperOutputContract],
    published_action: &RustUnitAction,
) -> Result<WrapperAbiCutoffCacheKey, Error> {
    let cache_key =
        plan_wrapper_abi_cutoff_cache_key(downstream_action_input, arguments_blake3, dependency_keys, output_contracts)
            .map_err(|error| Error::Core(error.code().to_string()))?;
    let _mapping = cache
        .record_source_abi_action_mapping(&cache_key, published_action)
        .map_err(|error| Error::Core(format!("source-abi-record:{error}")))?;
    Ok(cache_key)
}

/// Resolve a downstream crate's source-level Public-ABI early-cutoff cache hit
/// against `cache`, returning `Ok(Some(SourceAbiCutoffLookupHit))` when every
/// upstream dependency's `(dep_crate_name, dep_abi_interface_digest)` matches
/// a previously cached downstream build (even when upstream full `.rlib`
/// artifact digests changed due to private-body edits).
pub fn resolve_downstream_source_abi_cutoff_hit(
    cache: &RustCache,
    downstream_action_input: &RustUnitActionInput,
    arguments_blake3: &str,
    dependency_keys: &[AbiDependencyKey],
    output_contracts: &[WrapperOutputContract],
) -> Result<Option<SourceAbiCutoffLookupHit>, Error> {
    let cache_key =
        plan_wrapper_abi_cutoff_cache_key(downstream_action_input, arguments_blake3, dependency_keys, output_contracts)
            .map_err(|error| Error::Core(error.code().to_string()))?;
    let Some(mapping) = cache
        .lookup_source_abi_action_mapping(&cache_key)
        .map_err(|error| Error::Core(format!("source-abi-lookup:{error}")))?
    else {
        return Ok(None);
    };
    Ok(Some(SourceAbiCutoffLookupHit { cache_key, mapping }))
}

/// Compute a canonical domain-separated BLAKE3 hex digest over the expected
/// staged output contracts (`staged_relative_path`, `kind`, `max_bytes`,
/// `executable`).
pub fn compute_output_contracts_digest(contracts: &[WrapperOutputContract]) -> Result<String, Error> {
    let mut canonical = contracts.to_vec();
    canonical.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_CUTOFF_OUTPUT_CONTRACTS_DOMAIN.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len_u64(&mut hasher, canonical.len())?;
    for contract in &canonical {
        hash_str_tagged(&mut hasher, b"staged_relative_path", &contract.staged_relative_path)?;
        let kind_tag = match contract.kind {
            WrapperArtifactKind::File => 0_u8,
        };
        hasher.update(&[kind_tag]);
        hasher.update(&contract.max_bytes.to_be_bytes());
        hasher.update(&[u8::from(contract.executable)]);
    }
    let digest = hasher.finalize().to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    Ok(digest)
}

/// Compute the canonical secondary `abi_cutoff_action_digest_hex` if the
/// invocation is soundly eligible for early-cutoff reuse and all `--extern`
/// upstream `.rmeta`/proc-macro digests resolve cleanly.
pub fn compute_eligible_abi_cutoff_action_digest(ctx: &AbiCutoffActionContext<'_>) -> Result<Option<String>, Error> {
    let Some(prepared) = prepare_abi_cutoff_evaluation(ctx)? else {
        return Ok(None);
    };
    Ok(Some(prepared.abi_cutoff_action_digest_hex))
}

/// Atomically persist the secondary ABI-cutoff index pointer for a freshly
/// compiled and published sound non-linking downstream unit.
///
/// Returns `Ok(None)` without writing anything when the unit is not eligible
/// (e.g., `bin`/`cdylib`/`dylib`/`staticlib`/`proc-macro`, LTO, no `--extern`,
/// or missing upstream `.rmeta`).
pub fn record_abi_cutoff_index_for_published_compile(
    index_root: &Path,
    ctx: &AbiCutoffActionContext<'_>,
) -> Result<Option<PathBuf>, Error> {
    let Some(prepared) = prepare_abi_cutoff_evaluation(ctx)? else {
        return Ok(None);
    };
    let published_action_digest_hex = action_digest_hex_from_ref(&ctx.action.action_ref)?.to_string();
    let index_path = abi_cutoff_index_path(index_root, &prepared.abi_cutoff_action_digest_hex)?;
    let entry = RecordedAbiCutoffIndexEntry {
        schema: WRAPPER_ABI_CUTOFF_INDEX_SCHEMA.to_string(),
        abi_cutoff_action_digest_hex: prepared.abi_cutoff_action_digest_hex,
        published_action_ref: ctx.action.action_ref.clone(),
        published_action_digest_hex,
        published_action: ctx.action.clone(),
        frontier_digest_hex: prepared.frontier_digest_hex,
        output_contracts_digest_hex: prepared.output_contracts_digest_hex,
    };
    write_abi_cutoff_index_entry_atomic(&index_path, &entry)?;
    Ok(Some(index_path))
}

/// Fail-closed lookup of a verified secondary ABI-cutoff hit when the primary
/// `action_digest` misses local cache.
///
/// Returns `Some(VerifiedAbiCutoffHit)` ONLY when:
/// 1. The invocation passes [`check_early_cutoff_reuse_eligibility`],
/// 2. All `--extern` upstream `.rmeta`/proc-macro artifacts resolve and hash cleanly,
/// 3. The bounded index entry exists, parses cleanly, and passes full validation,
/// 4. `abi_cutoff_action_digest_hex`, `frontier_digest_hex`, and `output_contracts_digest_hex` all
///    match 100%, AND
/// 5. [`RustCache::evaluate_unit_early_cutoff`] returns [`EarlyCutoffDecision::ReuseDownstream`].
///
/// On ANY mismatch, corruption, missing `.rmeta`, LTO flag, linking crate type,
/// or changed `.rmeta`/proc-macro digest, returns `None` so the caller falls
/// through cleanly to a normal `rustc` compile.
#[must_use]
pub fn lookup_verified_abi_cutoff_hit(
    cache: &RustCache,
    index_root: &Path,
    ctx: &AbiCutoffActionContext<'_>,
) -> Option<VerifiedAbiCutoffHit> {
    let prepared = prepare_abi_cutoff_evaluation(ctx).ok()??;
    let index_path = abi_cutoff_index_path(index_root, &prepared.abi_cutoff_action_digest_hex).ok()?;
    let entry = read_abi_cutoff_index_entry_optional(&index_path).ok()??;

    if entry.abi_cutoff_action_digest_hex != prepared.abi_cutoff_action_digest_hex {
        return None;
    }
    if entry.frontier_digest_hex != prepared.frontier_digest_hex {
        return None;
    }
    if entry.output_contracts_digest_hex != prepared.output_contracts_digest_hex {
        return None;
    }

    let upstream_files = prepared.upstream_files();
    let decision = cache.evaluate_unit_early_cutoff(&entry.published_action_digest_hex, &upstream_files).ok()??;

    match decision {
        EarlyCutoffDecision::ReuseDownstream {
            unchanged_abi_dependencies,
            rlib_body_changed_count,
        } => Some(VerifiedAbiCutoffHit {
            abi_cutoff_action_digest_hex: prepared.abi_cutoff_action_digest_hex,
            published_action: entry.published_action,
            frontier_digest_hex: prepared.frontier_digest_hex,
            output_contracts_digest_hex: prepared.output_contracts_digest_hex,
            unchanged_abi_dependencies,
            rlib_body_changed_count,
            current_dependencies: prepared.current_dependencies,
            metadata: prepared.metadata,
        }),
        EarlyCutoffDecision::RebuildDownstream { .. } => None,
    }
}

/// Inputs for recording updated ABI frontier and unit sidecar metadata after a
/// verified zero-compile early-cutoff cache hit.
#[derive(Debug, Clone)]
pub struct RecordAbiCutoffHitInput<'a> {
    pub action_ref: &'a str,
    pub rustc_version_digest_hex: &'a str,
    pub stage_root: &'a Path,
    pub staged_output_paths: &'a [PathBuf],
    pub sidecar_root: &'a Path,
    pub max_artifact_bytes: u64,
    pub write_frontier: bool,
}

/// Persist updated ABI frontier (when `write_frontier` is enabled) and a
/// self-verifying unit ABI sidecar recording `WrapperEarlyCutoffOutcome::ReuseDownstream`
/// after a verified early-cutoff hit restores staged outputs.
pub fn record_abi_cutoff_reuse_hit(
    cache: &RustCache,
    input: &RecordAbiCutoffHitInput<'_>,
    hit: &VerifiedAbiCutoffHit,
) -> Result<Option<PathBuf>, Error> {
    assert!(input.max_artifact_bytes > 0);
    let action_digest_hex = action_digest_hex_from_ref(input.action_ref)?;
    let rustc_version_digest = parse_blake3_hex_32(input.rustc_version_digest_hex)?;
    let artifact_limit = input.max_artifact_bytes.min(DEFAULT_MAX_ABI_ARTIFACT_BYTES);

    let published_abi_cutoff = compute_published_unit_abi_cutoff(
        &hit.metadata,
        rustc_version_digest,
        Some(input.stage_root),
        input.staged_output_paths,
        artifact_limit,
    )?;

    if input.write_frontier {
        let recorded = cache
            .record_abi_frontier(action_digest_hex, hit.current_dependencies.clone())
            .map_err(|error| Error::Core(format!("early-cutoff-record-hit-frontier:{error}")))?;
        assert_eq!(recorded.frontier_digest_hex, hit.frontier_digest_hex);
    }

    let sidecar_path = unit_abi_cutoff_sidecar_path(input.sidecar_root, action_digest_hex)?;
    let sidecar = RecordedUnitAbiCutoffSidecar {
        schema: WRAPPER_UNIT_ABI_CUTOFF_SIDECAR_SCHEMA.to_string(),
        action_digest_hex: action_digest_hex.to_string(),
        published_abi_cutoff,
        downstream_outcome: WrapperEarlyCutoffOutcome::ReuseDownstream {
            unchanged_abi_dependencies: hit.unchanged_abi_dependencies,
            rlib_body_changed_count: hit.rlib_body_changed_count,
            frontier_digest_hex: hit.frontier_digest_hex.clone(),
        },
    };
    write_unit_abi_cutoff_sidecar_atomic(&sidecar_path, &sidecar)?;
    Ok(Some(sidecar_path))
}

struct PreparedAbiCutoffEvaluation {
    metadata: RustcAbiMetadata,
    resolved: Vec<ResolvedUpstreamArtifact>,
    rustc_version_digest: [u8; BLAKE3_DIGEST_BYTES],
    artifact_limit: u64,
    current_dependencies: Vec<DownstreamAbiDependency>,
    frontier_digest_hex: String,
    output_contracts_digest_hex: String,
    abi_cutoff_action_digest_hex: String,
}

impl PreparedAbiCutoffEvaluation {
    fn upstream_files(&self) -> Vec<UpstreamAbiArtifactFiles<'_>> {
        let mut upstream_files = Vec::with_capacity(self.resolved.len());
        for item in &self.resolved {
            upstream_files.push(UpstreamAbiArtifactFiles {
                extern_name: &item.extern_name,
                abi: UnitAbiCutoffFiles {
                    crate_name: &item.crate_name,
                    crate_type: item.crate_type,
                    target_triple: &self.metadata.target_triple,
                    rustc_version_digest: self.rustc_version_digest,
                    rmeta_path: &item.rmeta_path,
                    proc_macro_dylib_path: item.proc_macro_dylib_path.as_deref(),
                    exported_cfg_flags: BTreeMap::new(),
                    max_artifact_bytes: self.artifact_limit,
                },
                rlib_path: item.rlib_path.as_deref(),
            });
        }
        upstream_files
    }
}

fn prepare_abi_cutoff_evaluation(
    ctx: &AbiCutoffActionContext<'_>,
) -> Result<Option<PreparedAbiCutoffEvaluation>, Error> {
    assert!(ctx.max_artifact_bytes > 0);
    let mut metadata = extract_rustc_abi_metadata_from_args(ctx.arguments);
    metadata.apply_fallback_crate_name(&ctx.action.input.crate_name);
    metadata.apply_fallback_target_triple(&ctx.action.input.target_triple);
    metadata.resolve_relative_externs(ctx.working_directory);

    if check_early_cutoff_reuse_eligibility(&metadata, &ctx.action.input.target_kind).is_err() {
        return Ok(None);
    }

    let mut resolved = Vec::with_capacity(metadata.externs.len());
    for extern_arg in &metadata.externs {
        match resolve_upstream_extern(extern_arg)? {
            ResolvedExtern::Applicable(item) => resolved.push(item),
            ResolvedExtern::NotApplicable(_) => return Ok(None),
        }
    }

    let rustc_version_digest = parse_blake3_hex_32(&ctx.action.input.compiler_version_digest_blake3)?;
    let artifact_limit = ctx.max_artifact_bytes.min(DEFAULT_MAX_ABI_ARTIFACT_BYTES);

    let mut current_dependencies = Vec::with_capacity(resolved.len());
    for item in &resolved {
        let upstream = UpstreamAbiArtifactFiles {
            extern_name: &item.extern_name,
            abi: UnitAbiCutoffFiles {
                crate_name: &item.crate_name,
                crate_type: item.crate_type,
                target_triple: &metadata.target_triple,
                rustc_version_digest,
                rmeta_path: &item.rmeta_path,
                proc_macro_dylib_path: item.proc_macro_dylib_path.as_deref(),
                exported_cfg_flags: BTreeMap::new(),
                max_artifact_bytes: artifact_limit,
            },
            rlib_path: item.rlib_path.as_deref(),
        };
        let dependency = build_downstream_dependency_from_files(&upstream)
            .map_err(|error| Error::Core(format!("early-cutoff-upstream-dep:{error}")))?;
        current_dependencies.push(dependency);
    }
    let current_dependencies = canonicalize_downstream_dependencies(current_dependencies)
        .map_err(|error| Error::Core(format!("early-cutoff-canonicalize-deps:{error}")))?;
    let frontier_digest_hex = canonical_downstream_abi_frontier_digest(&current_dependencies)
        .map_err(|error| Error::Core(format!("early-cutoff-frontier-digest:{error}")))?;
    let output_contracts_digest_hex = compute_output_contracts_digest(ctx.output_contracts)?;
    let abi_cutoff_action_digest_hex = compute_abi_cutoff_action_digest_internal(
        ctx,
        &metadata,
        &resolved,
        &frontier_digest_hex,
        &output_contracts_digest_hex,
    )?;

    Ok(Some(PreparedAbiCutoffEvaluation {
        metadata,
        resolved,
        rustc_version_digest,
        artifact_limit,
        current_dependencies,
        frontier_digest_hex,
        output_contracts_digest_hex,
        abi_cutoff_action_digest_hex,
    }))
}

fn compute_abi_cutoff_action_digest_internal(
    ctx: &AbiCutoffActionContext<'_>,
    metadata: &RustcAbiMetadata,
    resolved: &[ResolvedUpstreamArtifact],
    frontier_digest_hex: &str,
    output_contracts_digest_hex: &str,
) -> Result<String, Error> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ABI_CUTOFF_ACTION_DOMAIN.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);

    // 1. Policy & wrapper execution envelope.
    hash_str_tagged(&mut hasher, b"policy_id", ctx.policy_id)?;
    hash_str_tagged(&mut hasher, b"real_compiler_path", ctx.real_compiler_path)?;
    let working_dir_text = ctx
        .working_directory
        .to_str()
        .ok_or_else(|| Error::Policy("abi-cutoff-working-dir-not-utf8".to_string()))?;
    hash_str_tagged(&mut hasher, b"working_directory", working_dir_text)?;
    hash_effects(&mut hasher, ctx.effects);
    hash_limits(&mut hasher, ctx.limits);

    // 2. Non-volatile RustUnitActionInput identity (excluding volatile .rlib digests of covered
    //    --extern dependencies, which are bound via frontier_digest_hex below).
    let action_in = &ctx.action.input;
    hash_str_tagged(&mut hasher, b"unit_id", &action_in.unit_id)?;
    hash_str_tagged(&mut hasher, b"package_id", &action_in.package_id)?;
    hash_str_tagged(&mut hasher, b"crate_name", &action_in.crate_name)?;
    hash_str_tagged(&mut hasher, b"target_kind", &action_in.target_kind)?;
    hash_str_tagged(&mut hasher, b"execution_kind", &action_in.execution_kind)?;
    hash_str_tagged(&mut hasher, b"host_triple", &action_in.host_triple)?;
    hash_str_tagged(&mut hasher, b"target_triple", &action_in.target_triple)?;
    hash_str_tagged(&mut hasher, b"profile", &action_in.profile)?;
    hash_str_tagged(&mut hasher, b"mode", &action_in.mode)?;
    hash_len_u64(&mut hasher, action_in.features.len())?;
    for feature in &action_in.features {
        hash_str_tagged(&mut hasher, b"feature", feature)?;
    }
    hash_str_tagged(&mut hasher, b"source_digest_blake3", &action_in.source_digest_blake3)?;
    hash_str_tagged(&mut hasher, b"compiler_digest_blake3", &action_in.compiler_digest_blake3)?;
    hash_str_tagged(&mut hasher, b"compiler_version_digest_blake3", &action_in.compiler_version_digest_blake3)?;
    hash_str_tagged(&mut hasher, b"toolchain_closure_digest_blake3", &action_in.toolchain_closure_digest_blake3)?;
    hash_str_tagged(&mut hasher, b"execution_platform_digest_blake3", &action_in.execution_platform_digest_blake3)?;
    hash_str_tagged(&mut hasher, b"compiler_policy_digest_blake3", &action_in.compiler_policy_digest_blake3)?;

    hash_len_u64(&mut hasher, action_in.semantic_arguments.len())?;
    for sem_arg in &action_in.semantic_arguments {
        hash_str_tagged(&mut hasher, b"semantic_arg", &sem_arg.value)?;
        hasher.update(&[
            u8::from(sem_arg.contains_absolute_path),
            u8::from(sem_arg.absolute_paths_classified),
        ]);
    }

    hash_env_map(&mut hasher, b"action_env", &action_in.admitted_environment)?;
    hash_env_map(&mut hasher, b"request_env", ctx.admitted_environment)?;

    hash_len_u64(&mut hasher, action_in.host_artifacts.len())?;
    for artifact in &action_in.host_artifacts {
        hash_str_tagged(&mut hasher, b"host_role", &artifact.role)?;
        hash_str_tagged(&mut hasher, b"host_name", &artifact.name)?;
        hash_str_tagged(&mut hasher, b"host_digest", &artifact.digest_blake3)?;
    }

    let non_volatile_build_facts: Vec<_> = action_in
        .build_script_facts
        .iter()
        .filter(|fact| {
            !matches!(
                fact.name.as_str(),
                crunch_rust_cache_core::wrapper::MANIFEST_ARGUMENTS_BINDING_FACT
                    | crunch_rust_cache_core::wrapper::MANIFEST_INPUTS_BINDING_FACT
                    | crunch_rust_cache_core::wrapper::MANIFEST_OUTPUTS_BINDING_FACT
            )
        })
        .collect();
    hash_len_u64(&mut hasher, non_volatile_build_facts.len())?;
    for fact in non_volatile_build_facts {
        hash_str_tagged(&mut hasher, b"build_fact_name", &fact.name)?;
        hash_str_tagged(&mut hasher, b"build_fact_digest", &fact.value_digest_blake3)?;
    }

    hash_len_u64(&mut hasher, action_in.native_link_facts.len())?;
    for fact in &action_in.native_link_facts {
        hash_str_tagged(&mut hasher, b"native_fact_name", &fact.name)?;
        hash_str_tagged(&mut hasher, b"native_fact_digest", &fact.value_digest_blake3)?;
    }

    let covered_extern_names: BTreeSet<&str> =
        resolved.iter().flat_map(|item| [item.extern_name.as_str(), item.crate_name.as_str()]).collect();
    hash_len_u64(&mut hasher, action_in.dependency_artifacts.len())?;
    for dep in &action_in.dependency_artifacts {
        let covered_by_frontier = matches!(dep.role.as_str(), "rlib" | "rmeta" | "extern" | "proc-macro")
            && covered_extern_names.contains(dep.name.as_str());
        if covered_by_frontier {
            hasher.update(&[1_u8]);
            hash_str_tagged(&mut hasher, b"dep_role", &dep.role)?;
            hash_str_tagged(&mut hasher, b"dep_name", &dep.name)?;
        } else {
            hasher.update(&[0_u8]);
            hash_str_tagged(&mut hasher, b"dep_role", &dep.role)?;
            hash_str_tagged(&mut hasher, b"dep_name", &dep.name)?;
            hash_str_tagged(&mut hasher, b"dep_digest", &dep.digest_blake3)?;
        }
    }

    // 3. Normalized CLI arguments (--extern paths and staged output destinations normalized).
    let normalized_args = normalize_arguments_for_abi_cutoff(ctx.arguments, ctx.output_contracts);
    hash_len_u64(&mut hasher, normalized_args.len())?;
    for arg in &normalized_args {
        hash_str_tagged(&mut hasher, b"arg", arg)?;
    }

    // 4. All non-extern declared inputs (sources, compiler, sysroot, directories, etc.).
    let extern_covered_paths = collect_extern_covered_paths(metadata, resolved);
    let mut non_extern_inputs: Vec<&DeclaredInput> = Vec::with_capacity(ctx.declared_inputs.len());
    for input in ctx.declared_inputs {
        if !is_extern_covered_declared_input(input, ctx.working_directory, &extern_covered_paths) {
            non_extern_inputs.push(input);
        }
    }
    non_extern_inputs.sort();
    hash_len_u64(&mut hasher, non_extern_inputs.len())?;
    for input in non_extern_inputs {
        hash_str_tagged(&mut hasher, b"input_role", &input.role)?;
        hash_str_tagged(&mut hasher, b"input_path", &input.path)?;
        let kind_tag = match input.kind {
            DeclaredInputKind::File => 0_u8,
            DeclaredInputKind::Directory => 1_u8,
        };
        hasher.update(&[kind_tag]);
        hash_str_tagged(&mut hasher, b"input_digest", &input.digest_blake3)?;
    }

    // 5. Expected output contracts digest + canonical upstream ABI frontier digest.
    hash_str_tagged(&mut hasher, b"output_contracts_digest", output_contracts_digest_hex)?;
    hash_str_tagged(&mut hasher, b"frontier_digest", frontier_digest_hex)?;

    let digest = hasher.finalize().to_hex().to_string();
    assert_eq!(digest.len(), BLAKE3_HEX_CHARS);
    Ok(digest)
}

fn collect_extern_covered_paths(
    metadata: &RustcAbiMetadata,
    resolved: &[ResolvedUpstreamArtifact],
) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    let mut record_path = |path: &Path| {
        paths.insert(path.to_path_buf());
        if let Ok(canonical) = fs::canonicalize(path) {
            paths.insert(canonical);
        }
    };
    for extern_arg in &metadata.externs {
        record_path(&extern_arg.artifact_path);
    }
    for item in resolved {
        record_path(&item.rmeta_path);
        if let Some(rlib) = &item.rlib_path {
            record_path(rlib);
        }
        if let Some(dylib) = &item.proc_macro_dylib_path {
            record_path(dylib);
        }
    }
    paths
}

fn is_extern_covered_declared_input(
    input: &DeclaredInput,
    working_directory: &Path,
    extern_covered_paths: &BTreeSet<PathBuf>,
) -> bool {
    if input.kind != DeclaredInputKind::File {
        return false;
    }
    if matches!(input.role.as_str(), "compiler" | "source" | "sysroot") {
        return false;
    }
    let raw_path = Path::new(&input.path);
    if extern_covered_paths.contains(raw_path) {
        return true;
    }
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        working_directory.join(raw_path)
    };
    if extern_covered_paths.contains(&resolved) {
        return true;
    }
    if let Ok(canonical) = fs::canonicalize(&resolved)
        && extern_covered_paths.contains(&canonical)
    {
        return true;
    }
    false
}

fn normalize_arguments_for_abi_cutoff(args: &[String], contracts: &[WrapperOutputContract]) -> Vec<String> {
    let common_parent_text = common_contract_parent_text(contracts);
    let mut normalized = Vec::with_capacity(args.len());
    let mut index = 0_usize;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = args.get(index.saturating_add(1)).map(String::as_str);

        if arg == "--extern"
            && let Some(spec) = next
            && let Some((lhs, path)) = spec.split_once('=')
            && !lhs.is_empty()
            && !path.is_empty()
        {
            normalized.push("--extern".to_string());
            normalized.push(format!("{lhs}={NORMALIZED_EXTERN_PLACEHOLDER}"));
            index = index.saturating_add(2);
            continue;
        }
        if let Some(spec) = arg.strip_prefix("--extern=")
            && let Some((lhs, path)) = spec.split_once('=')
            && !lhs.is_empty()
            && !path.is_empty()
        {
            normalized.push(format!("--extern={lhs}={NORMALIZED_EXTERN_PLACEHOLDER}"));
            index = index.saturating_add(1);
            continue;
        }

        let mut value = if let Some(parent_text) = common_parent_text.as_deref() {
            let out_dir_assignment = format!("--out-dir={parent_text}");
            if arg == parent_text {
                NORMALIZED_STAGE_PLACEHOLDER.to_string()
            } else if arg == out_dir_assignment {
                format!("--out-dir={NORMALIZED_STAGE_PLACEHOLDER}")
            } else {
                arg.to_string()
            }
        } else {
            arg.to_string()
        };
        for contract in contracts {
            let staged_placeholder = format!("{NORMALIZED_STAGE_PLACEHOLDER}/{}", contract.staged_relative_path);
            value = value.replace(&contract.destination_path, &staged_placeholder);
        }
        normalized.push(value);
        index = index.saturating_add(1);
    }
    normalized
}

fn common_contract_parent_text(contracts: &[WrapperOutputContract]) -> Option<String> {
    let first = contracts.first()?;
    let parent = Path::new(&first.destination_path).parent()?;
    if contracts
        .iter()
        .skip(1)
        .any(|contract| Path::new(&contract.destination_path).parent() != Some(parent))
    {
        return None;
    }
    parent.to_str().map(str::to_string)
}

fn hash_effects(hasher: &mut blake3::Hasher, effects: &WrapperEffectPolicy) {
    let fs_tag = match effects.filesystem {
        FilesystemEffect::DeclaredRoots => 0_u8,
    };
    let net_tag = match effects.network {
        NetworkEffect::Deny => 0_u8,
    };
    let clock_tag = match effects.clock {
        AmbientEffect::Allow => 1_u8,
        AmbientEffect::Deny => 0_u8,
    };
    let rand_tag = match effects.randomness {
        AmbientEffect::Allow => 1_u8,
        AmbientEffect::Deny => 0_u8,
    };
    hasher.update(&[fs_tag, net_tag, clock_tag, rand_tag]);
}

fn hash_limits(hasher: &mut blake3::Hasher, limits: &WrapperResourceLimits) {
    hasher.update(&limits.elapsed_millis.to_be_bytes());
    hasher.update(&limits.stdout_bytes.to_be_bytes());
    hasher.update(&limits.stderr_bytes.to_be_bytes());
    hasher.update(&limits.artifact_bytes.to_be_bytes());
}

fn hash_env_map(hasher: &mut blake3::Hasher, label: &[u8], env: &BTreeMap<String, String>) -> Result<(), Error> {
    hasher.update(label);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len_u64(hasher, env.len())?;
    for (key, value) in env {
        hash_str_tagged(hasher, b"env_k", key)?;
        hash_str_tagged(hasher, b"env_v", value)?;
    }
    Ok(())
}

fn hash_len_u64(hasher: &mut blake3::Hasher, len: usize) -> Result<(), Error> {
    let len_u64 = u64::try_from(len).map_err(|_| Error::Bound("abi-cutoff-hash-len-unrepresentable".to_string()))?;
    hasher.update(&len_u64.to_be_bytes());
    Ok(())
}

fn hash_str_tagged(hasher: &mut blake3::Hasher, tag: &[u8], value: &str) -> Result<(), Error> {
    hasher.update(tag);
    hasher.update(&[FIELD_SEPARATOR]);
    hash_len_u64(hasher, value.len())?;
    hasher.update(value.as_bytes());
    Ok(())
}

struct ResolvedUpstreamArtifact {
    extern_name: String,
    crate_name: String,
    crate_type: &'static str,
    rmeta_path: PathBuf,
    proc_macro_dylib_path: Option<PathBuf>,
    rlib_path: Option<PathBuf>,
}

enum ResolvedExtern {
    Applicable(ResolvedUpstreamArtifact),
    NotApplicable(String),
}

fn resolve_upstream_extern(extern_arg: &ExternArtifactArg) -> Result<ResolvedExtern, Error> {
    let path = &extern_arg.artifact_path;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ResolvedExtern::NotApplicable(format!("extern-artifact-missing:{}", extern_arg.extern_name)));
        }
        Err(source) => {
            return Err(Error::Io {
                context: format!("stat-extern-artifact:{}", path.display()),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Error::Policy(format!("extern-artifact-not-regular-file:{}", path.display())));
    }

    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let crate_name = derive_crate_name_from_artifact_path(path, &extern_arg.extern_name);

    match extension {
        "rmeta" => {
            let sibling_rlib = regular_sibling_with_extension(path, "rlib")?;
            let sibling_dylib = find_regular_sibling_dylib(path)?;
            if sibling_rlib.is_none()
                && let Some(dylib_path) = sibling_dylib
            {
                Ok(ResolvedExtern::Applicable(ResolvedUpstreamArtifact {
                    extern_name: extern_arg.extern_name.clone(),
                    crate_name,
                    crate_type: PROC_MACRO_CRATE_TYPE,
                    rmeta_path: path.clone(),
                    proc_macro_dylib_path: Some(dylib_path),
                    rlib_path: None,
                }))
            } else {
                Ok(ResolvedExtern::Applicable(ResolvedUpstreamArtifact {
                    extern_name: extern_arg.extern_name.clone(),
                    crate_name,
                    crate_type: RLIB_CRATE_TYPE,
                    rmeta_path: path.clone(),
                    proc_macro_dylib_path: None,
                    rlib_path: sibling_rlib,
                }))
            }
        }
        "rlib" => {
            let Some(sibling_rmeta) = regular_sibling_with_extension(path, "rmeta")? else {
                return Ok(ResolvedExtern::NotApplicable(format!("extern-rmeta-absent:{}", extern_arg.extern_name)));
            };
            Ok(ResolvedExtern::Applicable(ResolvedUpstreamArtifact {
                extern_name: extern_arg.extern_name.clone(),
                crate_name,
                crate_type: RLIB_CRATE_TYPE,
                rmeta_path: sibling_rmeta,
                proc_macro_dylib_path: None,
                rlib_path: Some(path.clone()),
            }))
        }
        "so" | "dylib" | "dll" => {
            let rmeta_path = regular_sibling_with_extension(path, "rmeta")?.unwrap_or_else(|| path.clone());
            Ok(ResolvedExtern::Applicable(ResolvedUpstreamArtifact {
                extern_name: extern_arg.extern_name.clone(),
                crate_name,
                crate_type: PROC_MACRO_CRATE_TYPE,
                rmeta_path,
                proc_macro_dylib_path: Some(path.clone()),
                rlib_path: None,
            }))
        }
        _ => Ok(ResolvedExtern::NotApplicable(format!("extern-extension-unsupported:{}", extern_arg.extern_name))),
    }
}

fn regular_sibling_with_extension(path: &Path, extension: &str) -> Result<Option<PathBuf>, Error> {
    let candidate = path.with_extension(extension);
    match fs::symlink_metadata(&candidate) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(Error::Policy(format!("extern-sibling-not-regular-file:{}", candidate.display())));
            }
            Ok(Some(candidate))
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-extern-sibling:{}", candidate.display()),
            source,
        }),
    }
}

fn find_regular_sibling_dylib(path: &Path) -> Result<Option<PathBuf>, Error> {
    for extension in ["so", "dylib", "dll"] {
        if let Some(found) = regular_sibling_with_extension(path, extension)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn derive_crate_name_from_artifact_path(path: &Path, fallback_extern_name: &str) -> String {
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return fallback_extern_name.to_string();
    };
    let unprefixed = stem.strip_prefix("lib").unwrap_or(stem);
    let candidate = unprefixed.split('-').next().unwrap_or("");
    if candidate.is_empty()
        || candidate
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b'/' || byte == b'\\')
    {
        fallback_extern_name.to_string()
    } else {
        candidate.to_string()
    }
}

fn parse_flag_value<'a>(arg: &'a str, next: Option<&'a str>, flag: &str) -> Option<(&'a str, usize)> {
    if arg == flag {
        return next.map(|value| (value, 2));
    }
    let remainder = arg.strip_prefix(flag)?;
    let value = remainder.strip_prefix('=')?;
    Some((value, 1))
}

fn parse_codegen_option<'a>(arg: &'a str, next: Option<&'a str>) -> Option<(&'a str, usize)> {
    if arg == "-C" || arg == "--codegen" {
        return next.map(|value| (value, 2));
    }
    if let Some(value) = arg.strip_prefix("--codegen=") {
        if value.is_empty() {
            return None;
        }
        return Some((value, 1));
    }
    let value = arg.strip_prefix("-C")?;
    if value.is_empty() {
        return None;
    }
    Some((value, 1))
}

fn is_disabled_codegen_bool(value: &str) -> bool {
    matches!(value, "no" | "n" | "false" | "off")
}

fn codegen_option_enables_lto(option: &str) -> bool {
    if matches!(option, "lto" | "linker-plugin-lto" | "prefer-dynamic") {
        return true;
    }
    if let Some(value) = option.strip_prefix("lto=") {
        return !is_disabled_codegen_bool(value);
    }
    if let Some(value) = option.strip_prefix("linker-plugin-lto=") {
        return !is_disabled_codegen_bool(value);
    }
    if let Some(value) = option.strip_prefix("prefer-dynamic=") {
        return !is_disabled_codegen_bool(value);
    }
    false
}

fn codegen_option_enables_embed_bitcode(option: &str) -> bool {
    if option == "embed-bitcode" {
        return true;
    }
    if let Some(value) = option.strip_prefix("embed-bitcode=") {
        return !is_disabled_codegen_bool(value);
    }
    false
}

fn is_builtin_pathless_extern(spec: &str) -> bool {
    if spec.contains('=') {
        return false;
    }
    let extern_name = spec.rsplit(':').next().unwrap_or("");
    matches!(extern_name, "proc_macro" | "std" | "core" | "alloc")
}

fn parse_extern_arg(spec: &str) -> Option<ExternArtifactArg> {
    let (lhs, path_str) = spec.split_once('=')?;
    if path_str.is_empty() {
        return None;
    }
    let extern_name = lhs.rsplit(':').next().unwrap_or("");
    if extern_name.is_empty() {
        return None;
    }
    Some(ExternArtifactArg {
        extern_name: extern_name.to_string(),
        artifact_path: PathBuf::from(path_str),
    })
}

fn insert_cfg_flag(grouped: &mut BTreeMap<String, BTreeSet<String>>, raw: &str) {
    let (key, value) = match raw.split_once('=') {
        Some((raw_key, raw_value)) => {
            let trimmed_value = strip_matching_quotes(raw_value);
            (raw_key, trimmed_value)
        }
        None => (raw, ""),
    };
    if key.is_empty() {
        return;
    }
    grouped.entry(key.to_string()).or_default().insert(value.to_string());
}

fn strip_matching_quotes(value: &str) -> &str {
    if let Some(inner) = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        inner
    } else {
        value
    }
}

fn emit_arg_includes_metadata(value: &str) -> bool {
    value.split(',').any(|item| item == "metadata" || item.starts_with("metadata="))
}

fn collect_emit_kinds(value: &str, out: &mut BTreeSet<String>) {
    for item in value.split(',') {
        let kind = item.split_once('=').map_or(item, |(name, _path)| name);
        if !kind.is_empty() {
            out.insert(kind.to_string());
        }
    }
}

fn resolve_primary_crate_type(crate_types: &[String]) -> String {
    if crate_types.iter().any(|item| item == PROC_MACRO_CRATE_TYPE) {
        return PROC_MACRO_CRATE_TYPE.to_string();
    }
    if let Some(first) = crate_types.first() {
        return first.clone();
    }
    DEFAULT_CRATE_TYPE.to_string()
}

fn is_library_abi_crate_type(crate_type: &str) -> bool {
    matches!(crate_type, "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
}

fn verify_regular_candidate(path: &Path) -> Result<Option<PathBuf>, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(Error::Policy(format!("early-cutoff-output-symlink-rejected:{}", path.display())));
            }
            if metadata.is_file() {
                Ok(Some(path.to_path_buf()))
            } else {
                Ok(None)
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-early-cutoff-output:{}", path.display()),
            source,
        }),
    }
}

fn collect_dir_regular_files_bounded(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(Error::Io {
                context: format!("read-early-cutoff-out-dir:{}", dir.display()),
                source,
            });
        }
    };
    let mut scanned = 0_usize;
    for entry in entries {
        scanned = scanned
            .checked_add(1)
            .ok_or_else(|| Error::Bound("early-cutoff-out-dir-scan-overflow".to_string()))?;
        if scanned > MAX_OUT_DIR_SCAN_ENTRIES {
            return Err(Error::Bound(format!(
                "early-cutoff-out-dir-entry-limit-exceeded:{scanned}>{MAX_OUT_DIR_SCAN_ENTRIES}"
            )));
        }
        let entry = entry.map_err(|source| Error::Io {
            context: format!("iterate-early-cutoff-out-dir:{}", dir.display()),
            source,
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| Error::Io {
            context: format!("stat-early-cutoff-out-dir-entry:{}", path.display()),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn select_matching_artifact(
    candidates: &[PathBuf],
    crate_name: Option<&str>,
    extra_filename: Option<&str>,
    extensions: &[&str],
) -> Option<PathBuf> {
    if let (Some(name), Some(extra)) = (crate_name, extra_filename)
        && !extra.is_empty()
    {
        let exact_stem = format!("{name}{extra}");
        for path in candidates {
            if path_matches_extension_and_stem(path, extensions, |stem| stem == exact_stem) {
                return Some(path.clone());
            }
        }
    }
    if let Some(name) = crate_name {
        for path in candidates {
            if path_matches_extension_and_stem(path, extensions, |stem| stem == name) {
                return Some(path.clone());
            }
        }
        let prefixed = format!("{name}-");
        for path in candidates {
            if path_matches_extension_and_stem(path, extensions, |stem| stem.starts_with(&prefixed)) {
                return Some(path.clone());
            }
        }
        return None;
    }
    candidates
        .iter()
        .find(|path| path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| extensions.contains(&ext)))
        .cloned()
}

fn path_matches_extension_and_stem(path: &Path, extensions: &[&str], matcher: impl Fn(&str) -> bool) -> bool {
    let Some(ext) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if !extensions.contains(&ext) {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let unprefixed = stem.strip_prefix("lib").unwrap_or(stem);
    matcher(unprefixed)
}

fn parse_blake3_hex_32(hex: &str) -> Result<[u8; BLAKE3_DIGEST_BYTES], Error> {
    if !is_valid_blake3_hex(hex) {
        return Err(Error::Core("early-cutoff-blake3-hex-invalid".to_string()));
    }
    let decoded = data_encoding::HEXLOWER
        .decode(hex.as_bytes())
        .map_err(|_| Error::Core("early-cutoff-blake3-hex-decode-failed".to_string()))?;
    let bytes: [u8; BLAKE3_DIGEST_BYTES] =
        decoded.try_into().map_err(|_| Error::Core("early-cutoff-blake3-byte-length-invalid".to_string()))?;
    Ok(bytes)
}

fn is_valid_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_CHARS && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use crunch_rust_cache::early_cutoff::AbiChangeKind;
    use crunch_store::StoreBackend;
    use crunch_store::StoreConfig;

    use super::*;

    fn test_cache(root: &Path) -> RustCache {
        let state_dir = root.join("state");
        let store_output_dir = root.join("store");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::create_dir_all(&store_output_dir).expect("create store dir");
        RustCache::open(StoreConfig::new(StoreBackend::Snix, state_dir, store_output_dir, "/mantle/store".to_string()))
            .expect("open test RustCache")
    }

    fn hex_digest(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn find_rustc() -> PathBuf {
        if let Some(rustc) = std::env::var_os("RUSTC") {
            let candidate = PathBuf::from(rustc);
            if candidate.is_file() {
                return candidate;
            }
        }
        let path_var = std::env::var_os("PATH").expect("PATH must be set");
        for directory in std::env::split_paths(&path_var) {
            let candidate = directory.join("rustc");
            if candidate.is_file() {
                return candidate;
            }
        }
        panic!("rustc executable not found in RUSTC or PATH");
    }

    fn run_rustc(rustc: &Path, args: &[String]) {
        let output = Command::new(rustc).args(args).output().expect("spawn rustc");
        assert!(
            output.status.success(),
            "rustc failed ({:?}):\nargs: {:?}\nstdout: {}\nstderr: {}",
            output.status,
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn extract_rustc_abi_metadata_parses_all_flags_and_defaults() {
        // Defaults when optional flags are omitted.
        let minimal = extract_rustc_abi_metadata_from_args(&["src/lib.rs".to_string()]);
        assert_eq!(minimal.crate_name, None);
        assert_eq!(minimal.crate_type, "lib");
        assert_eq!(minimal.target_triple, default_host_target_triple());
        assert!(!minimal.has_explicit_target);
        assert!(!minimal.emits_metadata);
        assert!(minimal.externs.is_empty());
        assert!(minimal.exported_cfg_flags.is_empty());

        // Full realistic rustc invocation including proc-macro, --extern forms,
        // --cfg forms, and --check-cfg (which must be ignored).
        let args: Vec<String> = [
            "--crate-name",
            "my_macro",
            "--edition=2024",
            "src/lib.rs",
            "--crate-type=lib",
            "--crate-type",
            "proc-macro",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--emit=dep-info,metadata,link",
            "--out-dir=/tmp/out",
            "-C",
            "extra-filename=-abcd1234",
            "--extern",
            "zeta=/tmp/deps/libzeta.rmeta",
            "--extern=priv:alpha=/tmp/deps/libalpha_real-9999.rlib",
            "--extern",
            "proc_macro",
            "--cfg",
            "feature=\"zstd\"",
            "--cfg=feature=\"async\"",
            "--cfg",
            "has_simd",
            "--check-cfg",
            "cfg(feature, values(\"zstd\", \"async\"))",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let parsed = extract_rustc_abi_metadata_from_args(&args);
        assert_eq!(parsed.crate_name.as_deref(), Some("my_macro"));
        assert_eq!(parsed.crate_type, "proc-macro");
        assert_eq!(parsed.crate_types, vec!["lib".to_string(), "proc-macro".to_string()]);
        assert_eq!(parsed.target_triple, "aarch64-unknown-linux-gnu");
        assert!(parsed.has_explicit_target);
        assert_eq!(parsed.out_dir, Some(PathBuf::from("/tmp/out")));
        assert_eq!(parsed.extra_filename.as_deref(), Some("-abcd1234"));
        assert!(parsed.emits_metadata);
        assert_eq!(parsed.externs, vec![
            ExternArtifactArg {
                extern_name: "alpha".to_string(),
                artifact_path: PathBuf::from("/tmp/deps/libalpha_real-9999.rlib"),
            },
            ExternArtifactArg {
                extern_name: "zeta".to_string(),
                artifact_path: PathBuf::from("/tmp/deps/libzeta.rmeta"),
            },
        ]);
        assert_eq!(
            parsed.exported_cfg_flags,
            BTreeMap::from([
                ("feature".to_string(), "async,zstd".to_string()),
                ("has_simd".to_string(), String::new()),
            ]),
        );
        assert_eq!(parsed.raw_cfg_flags, vec![
            "feature=\"async\"".to_string(),
            "feature=\"zstd\"".to_string(),
            "has_simd".to_string(),
        ]);
    }

    #[test]
    fn locate_and_compute_published_rmeta_and_proc_macro_enforces_fail_closed_invariants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).expect("create out_dir");

        let rmeta_path = out_dir.join("libderive_x-1122.rmeta");
        let dylib_path = out_dir.join("libderive_x-1122.so");
        fs::write(&rmeta_path, b"PROC-MACRO-RMETA-V1").expect("write rmeta");
        fs::write(&dylib_path, b"PROC-MACRO-DYLIB-V1").expect("write dylib");

        let args: Vec<String> = [
            "--crate-name=derive_x",
            "--crate-type=proc-macro",
            "--target=x86_64-unknown-linux-gnu",
            "-Cextra-filename=-1122",
            "--cfg",
            "feature=\"strict\"",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let meta = extract_rustc_abi_metadata_from_args(&args);

        let located = locate_published_rmeta_and_proc_macro(&meta, Some(&out_dir), &[]).expect("locate proc-macro");
        assert_eq!(located.rmeta_path.as_deref(), Some(rmeta_path.as_path()));
        assert_eq!(located.proc_macro_dylib_path.as_deref(), Some(dylib_path.as_path()));

        let rustc_ver = *blake3::hash(b"rustc-1.96.0").as_bytes();
        let digest =
            compute_published_unit_abi_cutoff(&meta, rustc_ver, Some(&out_dir), &[], DEFAULT_MAX_ABI_ARTIFACT_BYTES)
                .expect("compute proc-macro digest")
                .expect("proc-macro produces digest");
        assert_eq!(digest.crate_name, "derive_x");
        assert_eq!(digest.crate_type, "proc-macro");
        assert_eq!(digest.digest_hex.len(), BLAKE3_HEX_CHARS);

        // Removing the proc-macro dylib while .rmeta remains MUST fail closed.
        fs::remove_file(&dylib_path).expect("remove dylib");
        let err =
            compute_published_unit_abi_cutoff(&meta, rustc_ver, Some(&out_dir), &[], DEFAULT_MAX_ABI_ARTIFACT_BYTES)
                .expect_err("missing proc-macro dylib must fail closed");
        assert!(err.to_string().contains("rust-abi-cutoff-missing-proc-macro-dylib"));

        // Binary crate returns Ok(None) cleanly even if a .rmeta is present.
        let bin_meta =
            extract_rustc_abi_metadata_from_args(&["--crate-name=app".to_string(), "--crate-type=bin".to_string()]);
        let bin_digest = compute_published_unit_abi_cutoff(
            &bin_meta,
            rustc_ver,
            Some(&out_dir),
            &[],
            DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        )
        .expect("bin crate is non-applicable");
        assert_eq!(bin_digest, None);
    }

    #[test]
    fn end_to_end_real_rustc_and_early_cutoff_reuse_rebuild_and_proc_macro_invalidation() {
        let root = tempfile::tempdir().expect("tempdir");
        let cache = test_cache(root.path());
        let rustc = find_rustc();

        let dep_src = root.path().join("dep.rs");
        let app_src = root.path().join("app.rs");
        let dep_out = root.path().join("dep_out");
        let app_out = root.path().join("app_out");
        let pm_out = root.path().join("pm_out");
        fs::create_dir_all(&dep_out).expect("create dep_out");
        fs::create_dir_all(&app_out).expect("create app_out");
        fs::create_dir_all(&pm_out).expect("create pm_out");

        // 1. Compile real upstream crate `dep` emitting BOTH `.rmeta` and `.rlib`.
        fs::write(
            &dep_src,
            "pub fn compute(x: i32) -> i32 {\n    private_helper(x)\n}\nfn private_helper(x: i32) -> i32 {\n    x + 1\n}\n",
        )
        .expect("write dep.rs v1");
        let dep_args = vec![
            "--crate-name".to_string(),
            "dep".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=metadata,link".to_string(),
            "--out-dir".to_string(),
            dep_out.display().to_string(),
            dep_src.display().to_string(),
        ];
        run_rustc(&rustc, &dep_args);

        let dep_rmeta = dep_out.join("libdep.rmeta");
        let dep_rlib = dep_out.join("libdep.rlib");
        assert!(dep_rmeta.is_file());
        assert!(dep_rlib.is_file());

        // Compute `dep`'s published ABI cutoff digest using the wrapper helpers.
        let rustc_version_hex = hex_digest(b"rustc-e2e-v1");
        let rustc_version_bytes = parse_blake3_hex_32(&rustc_version_hex).expect("parse rustc ver");
        let dep_meta = extract_rustc_abi_metadata_from_args(&dep_args);
        let dep_abi_v1 = compute_published_unit_abi_cutoff(
            &dep_meta,
            rustc_version_bytes,
            Some(&dep_out),
            &[],
            DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        )
        .expect("compute dep abi v1")
        .expect("dep produces abi digest");
        assert_eq!(dep_abi_v1.crate_name, "dep");
        assert_eq!(dep_abi_v1.crate_type, "rlib");

        // Compile real downstream crate `app` against `dep` via `--extern dep=...`.
        fs::write(&app_src, "pub fn entry() -> i32 {\n    dep::compute(41)\n}\n").expect("write app.rs");
        let app_args = vec![
            "--crate-name".to_string(),
            "app".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=metadata,link".to_string(),
            "--extern".to_string(),
            format!("dep={}", dep_rmeta.display()),
            "--out-dir".to_string(),
            app_out.display().to_string(),
            app_src.display().to_string(),
        ];
        run_rustc(&rustc, &app_args);

        let app_meta = extract_rustc_abi_metadata_from_args(&app_args);
        let app_unit_key = hex_digest(b"downstream-unit:app");

        // Step 1: Initial recording -> RecordedInitial.
        let initial = evaluate_and_record_wrapper_early_cutoff(&cache, &app_unit_key, &rustc_version_hex, &app_meta)
            .expect("initial evaluation");
        let initial_frontier = match initial {
            WrapperEarlyCutoffOutcome::RecordedInitial {
                dependency_count,
                frontier_digest_hex,
            } => {
                assert_eq!(dependency_count, 1);
                assert_eq!(frontier_digest_hex.len(), BLAKE3_HEX_CHARS);
                frontier_digest_hex
            }
            other => panic!("expected RecordedInitial, got {other:?}"),
        };

        // Step 2: Simulate private function body / codegen edit inside `dep` where
        // `libdep.rlib` changes while `libdep.rmeta` stays bit-identical ->
        // ReuseDownstream { unchanged_abi_dependencies: 1, rlib_body_changed_count: 1 }!
        let mut mutated_rlib = fs::read(&dep_rlib).expect("read original rlib");
        mutated_rlib.extend_from_slice(b"PRIVATE-BODY-CODEGEN-V2");
        fs::write(&dep_rlib, &mutated_rlib).expect("write mutated rlib");

        let reuse = evaluate_and_record_wrapper_early_cutoff(&cache, &app_unit_key, &rustc_version_hex, &app_meta)
            .expect("reuse evaluation");
        assert_eq!(reuse, WrapperEarlyCutoffOutcome::ReuseDownstream {
            unchanged_abi_dependencies: 1,
            rlib_body_changed_count: 1,
            frontier_digest_hex: initial_frontier.clone(),
        });

        // Step 3: Edit a PUBLIC function signature inside `dep` and recompile with real
        // `rustc` so `libdep.rmeta` changes -> RebuildDownstream!
        fs::write(&dep_src, "pub fn compute(x: i64, scale: i64) -> i64 {\n    x.saturating_mul(scale)\n}\n")
            .expect("write dep.rs public signature change");
        run_rustc(&rustc, &dep_args);

        let dep_abi_v2 = compute_published_unit_abi_cutoff(
            &dep_meta,
            rustc_version_bytes,
            Some(&dep_out),
            &[],
            DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        )
        .expect("compute dep abi v2")
        .expect("dep v2 produces abi digest");
        assert_ne!(dep_abi_v1.digest_hex, dep_abi_v2.digest_hex);

        let rebuild = evaluate_and_record_wrapper_early_cutoff(&cache, &app_unit_key, &rustc_version_hex, &app_meta)
            .expect("rebuild evaluation");
        match rebuild {
            WrapperEarlyCutoffOutcome::RebuildDownstream {
                changed_dependencies,
                frontier_digest_hex,
            } => {
                assert_ne!(frontier_digest_hex, initial_frontier);
                assert_eq!(changed_dependencies.len(), 1);
                assert_eq!(changed_dependencies[0].extern_name, "dep");
                assert_eq!(changed_dependencies[0].kind, AbiChangeKind::DigestChanged);
                assert_eq!(changed_dependencies[0].previous_abi_digest_hex.as_deref(), Some(dep_abi_v1.as_hex()));
                assert_eq!(changed_dependencies[0].current_abi_digest_hex.as_deref(), Some(dep_abi_v2.as_hex()));
            }
            other => panic!("expected RebuildDownstream after public signature edit, got {other:?}"),
        }

        // Step 4: Proc-macro dylib edit (even with identical `.rmeta`!) -> RebuildDownstream!
        let pm_rmeta = pm_out.join("libmy_macro.rmeta");
        let pm_dylib = pm_out.join("libmy_macro.so");
        fs::write(&pm_rmeta, b"PROC-MACRO-RMETA-CONSTANT").expect("write pm rmeta");
        fs::write(&pm_dylib, b"PROC-MACRO-SO-CODEGEN-V1").expect("write pm dylib v1");

        let pm_consumer_args = vec![
            "--crate-name=consumer".to_string(),
            "--crate-type=rlib".to_string(),
            format!("--extern=my_macro={}", pm_dylib.display()),
        ];
        let pm_consumer_meta = extract_rustc_abi_metadata_from_args(&pm_consumer_args);
        let pm_unit_key = hex_digest(b"downstream-unit:pm-consumer");

        let pm_initial =
            evaluate_and_record_wrapper_early_cutoff(&cache, &pm_unit_key, &rustc_version_hex, &pm_consumer_meta)
                .expect("pm initial");
        assert!(matches!(pm_initial, WrapperEarlyCutoffOutcome::RecordedInitial {
            dependency_count: 1,
            ..
        }));

        // Mutate ONLY the proc-macro dylib while keeping `.rmeta` byte-identical.
        fs::write(&pm_dylib, b"PROC-MACRO-SO-CODEGEN-V2-NEW-EXPANSION").expect("write pm dylib v2");
        let pm_rebuild =
            evaluate_and_record_wrapper_early_cutoff(&cache, &pm_unit_key, &rustc_version_hex, &pm_consumer_meta)
                .expect("pm rebuild");
        match pm_rebuild {
            WrapperEarlyCutoffOutcome::RebuildDownstream {
                changed_dependencies, ..
            } => {
                assert_eq!(changed_dependencies.len(), 1);
                assert_eq!(changed_dependencies[0].extern_name, "my_macro");
                assert_eq!(changed_dependencies[0].kind, AbiChangeKind::DigestChanged);
            }
            other => panic!("expected RebuildDownstream on proc-macro dylib edit, got {other:?}"),
        }
    }

    #[test]
    fn publish_hook_records_sidecar_and_fails_closed_on_corruption() {
        let root = tempfile::tempdir().expect("tempdir");
        let cache = test_cache(root.path());
        let sidecar_root = root.path().join("receipts");
        let stage_root = root.path().join("stage");
        let deps_dir = root.path().join("deps");
        fs::create_dir_all(&sidecar_root).expect("create receipts");
        fs::create_dir_all(&stage_root).expect("create stage");
        fs::create_dir_all(&deps_dir).expect("create deps");

        let dep_rmeta = deps_dir.join("libupstream.rmeta");
        let dep_rlib = deps_dir.join("libupstream.rlib");
        fs::write(&dep_rmeta, b"UPSTREAM-RMETA-V1").expect("write upstream rmeta");
        fs::write(&dep_rlib, b"UPSTREAM-RLIB-V1").expect("write upstream rlib");

        let unit_rmeta = stage_root.join("libdownstream.rmeta");
        let unit_rlib = stage_root.join("libdownstream.rlib");
        fs::write(&unit_rmeta, b"DOWNSTREAM-RMETA-V1").expect("write downstream rmeta");
        fs::write(&unit_rlib, b"DOWNSTREAM-RLIB-V1").expect("write downstream rlib");

        let action_hex = hex_digest(b"publish-action-v1");
        let action_ref = format!("{RUST_ACTION_REF_PREFIX}{action_hex}");
        let rustc_ver_hex = hex_digest(b"rustc-1.96.0");
        let arguments = vec![
            "--crate-name".to_string(),
            "downstream".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=metadata,link".to_string(),
            "--extern".to_string(),
            format!("upstream={}", dep_rlib.display()),
        ];

        let report = record_published_compile_early_cutoff(&cache, &PublishEarlyCutoffInput {
            action_ref: &action_ref,
            rustc_version_digest_hex: &rustc_ver_hex,
            fallback_crate_name: "downstream",
            fallback_target_triple: "x86_64-unknown-linux-gnu",
            working_directory: root.path(),
            arguments: &arguments,
            stage_root: &stage_root,
            staged_output_paths: &[unit_rmeta.clone(), unit_rlib.clone()],
            sidecar_root: &sidecar_root,
            max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        })
        .expect("record published compile");

        assert!(report.published_abi_cutoff.is_some());
        assert!(matches!(report.downstream_outcome, WrapperEarlyCutoffOutcome::RecordedInitial {
            dependency_count: 1,
            ..
        }));
        let sidecar_path = report.sidecar_path.expect("sidecar written");
        let loaded = read_unit_abi_cutoff_sidecar_bounded(&sidecar_path).expect("read sidecar");
        assert_eq!(loaded.published_abi_cutoff, report.published_abi_cutoff);
        assert_eq!(loaded.downstream_outcome, report.downstream_outcome);

        // Tampering with the persisted sidecar MUST fail closed on subsequent publish.
        fs::write(&sidecar_path, b"{\"schema\":\"corrupted\"}").expect("tamper sidecar");
        let err = record_published_compile_early_cutoff(&cache, &PublishEarlyCutoffInput {
            action_ref: &action_ref,
            rustc_version_digest_hex: &rustc_ver_hex,
            fallback_crate_name: "downstream",
            fallback_target_triple: "x86_64-unknown-linux-gnu",
            working_directory: root.path(),
            arguments: &arguments,
            stage_root: &stage_root,
            staged_output_paths: &[unit_rmeta, unit_rlib],
            sidecar_root: &sidecar_root,
            max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        })
        .expect_err("corrupted sidecar must fail closed");
        assert!(matches!(err, Error::Json { .. } | Error::Core(_)));

        // Non-Rust / non-rmeta invocation without --extern stays 100% no-op.
        let plain_action_ref = format!("{RUST_ACTION_REF_PREFIX}{}", hex_digest(b"plain-cp-action"));
        let plain_stage = root.path().join("plain-stage");
        fs::create_dir_all(&plain_stage).expect("create plain stage");
        let plain_out = plain_stage.join("output.bin");
        fs::write(&plain_out, b"opaque-bytes").expect("write plain output");

        let plain_report = record_published_compile_early_cutoff(&cache, &PublishEarlyCutoffInput {
            action_ref: &plain_action_ref,
            rustc_version_digest_hex: &rustc_ver_hex,
            fallback_crate_name: "plain",
            fallback_target_triple: "x86_64-unknown-linux-gnu",
            working_directory: root.path(),
            arguments: &["input.bin".to_string(), plain_out.display().to_string()],
            stage_root: &plain_stage,
            staged_output_paths: &[plain_out],
            sidecar_root: &sidecar_root,
            max_artifact_bytes: DEFAULT_MAX_ABI_ARTIFACT_BYTES,
        })
        .expect("plain non-rmeta publish stays no-op");
        assert_eq!(plain_report.published_abi_cutoff, None);
        assert!(matches!(plain_report.downstream_outcome, WrapperEarlyCutoffOutcome::NotApplicable { .. }));
        assert_eq!(plain_report.sidecar_path, None);
    }

    #[test]
    fn early_cutoff_reuse_eligibility_enforces_strict_soundness_matrix() {
        let parse = |raw: &[&str]| {
            let args = raw.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
            extract_rustc_abi_metadata_from_args(&args)
        };

        // Eligible: non-linking lib/rlib with explicit --extern and no LTO.
        let lib_meta = parse(&["--crate-type=lib", "--emit=link", "--extern", "dep=/tmp/libdep.rlib"]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&lib_meta, "lib"), Ok(()));

        let rlib_meta = parse(&[
            "--crate-type",
            "rlib",
            "--emit=metadata,link",
            "-C",
            "lto=no",
            "-Cembed-bitcode=no",
            "--extern",
            "proc_macro",
            "--extern=dep=/tmp/libdep.rlib",
        ]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&rlib_meta, "rlib"), Ok(()));

        // Metadata-only lib with explicit embed-bitcode=yes is still non-linking.
        let meta_only = parse(&[
            "--crate-type=rlib",
            "--emit=dep-info,metadata",
            "-C",
            "embed-bitcode=yes",
            "--extern=dep=/tmp/libdep.rmeta",
        ]);
        assert!(meta_only.is_metadata_only_emit());
        assert_eq!(check_early_cutoff_reuse_eligibility(&meta_only, "lib"), Ok(()));

        // Rejected: explicit embed-bitcode=yes when linking.
        let link_bitcode = parse(&[
            "--crate-type=rlib",
            "--emit=link",
            "-C",
            "embed-bitcode=yes",
            "--extern=dep=/tmp/libdep.rlib",
        ]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&link_bitcode, "lib"), Err("embed-bitcode-with-link"));

        // Rejected: linking / non-lib crate types (even with --emit=metadata!).
        for forbidden_crate_type in ["bin", "cdylib", "dylib", "staticlib", "proc-macro"] {
            let meta = parse(&[
                "--crate-type",
                forbidden_crate_type,
                "--emit=metadata",
                "--extern=dep=/tmp/libdep.rlib",
            ]);
            assert_eq!(
                check_early_cutoff_reuse_eligibility(&meta, "lib"),
                Err("linking-or-unsupported-crate-type"),
                "crate_type={forbidden_crate_type} must fail closed"
            );
        }

        // Rejected: mixed crate types including a linking type.
        let mixed = parse(&["--crate-type=rlib,cdylib", "--extern=dep=/tmp/libdep.rlib"]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&mixed, "lib"), Err("linking-or-unsupported-crate-type"));

        // Rejected: omitted --crate-type (defaults to bin in rustc).
        let omitted_type = parse(&["--emit=link", "--extern=dep=/tmp/libdep.rlib"]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&omitted_type, "lib"), Err("missing-explicit-crate-type"));

        // Rejected: linking target_kind.
        assert_eq!(check_early_cutoff_reuse_eligibility(&lib_meta, "bin"), Err("linking-or-unsupported-target-kind"));
        assert_eq!(
            check_early_cutoff_reuse_eligibility(&lib_meta, "proc-macro"),
            Err("linking-or-unsupported-target-kind")
        );

        // Rejected: all LTO / linker-plugin-lto / prefer-dynamic flag forms.
        for lto_args in [
            vec!["--crate-type=rlib", "-C", "lto", "--extern=dep=/tmp/libdep.rlib"],
            vec!["--crate-type=rlib", "-Clto=thin", "--extern=dep=/tmp/libdep.rlib"],
            vec![
                "--crate-type=rlib",
                "--codegen",
                "lto=fat",
                "--extern=dep=/tmp/libdep.rlib",
            ],
            vec![
                "--crate-type=rlib",
                "--codegen=lto=yes",
                "--extern=dep=/tmp/libdep.rlib",
            ],
            vec![
                "--crate-type=rlib",
                "-C",
                "linker-plugin-lto",
                "--extern=dep=/tmp/libdep.rlib",
            ],
            vec![
                "--crate-type=rlib",
                "-C",
                "prefer-dynamic=yes",
                "--extern=dep=/tmp/libdep.rlib",
            ],
        ] {
            let meta = parse(&lto_args);
            assert!(meta.has_lto_flag, "expected LTO flag detection for {lto_args:?}");
            assert_eq!(check_early_cutoff_reuse_eligibility(&meta, "lib"), Err("lto-flag-enabled"));
        }

        // Rejected: no externs or unresolved pathless extern.
        let no_externs = parse(&["--crate-type=rlib", "--emit=link"]);
        assert_eq!(check_early_cutoff_reuse_eligibility(&no_externs, "lib"), Err("no-extern-dependencies"));

        let unresolved = parse(&[
            "--crate-type=rlib",
            "--extern",
            "dep",
            "--extern=other=/tmp/libother.rlib",
        ]);
        assert!(unresolved.has_unresolved_extern);
        assert_eq!(check_early_cutoff_reuse_eligibility(&unresolved, "lib"), Err("unresolved-extern-argument"));
    }

    #[test]
    fn abi_cutoff_index_io_validates_and_rejects_non_regular_and_oversize_entries() {
        let root = tempfile::tempdir().expect("tempdir");
        let digest_hex = hex_digest(b"abi-cutoff-index-test");
        let index_path = abi_cutoff_index_path(root.path(), &digest_hex).expect("index path");

        // Missing file returns Ok(None).
        assert_eq!(read_abi_cutoff_index_entry_optional(&index_path).expect("missing optional"), None);

        // Directory at index path MUST be rejected as non-regular file.
        fs::create_dir_all(&index_path).expect("create dir at index path");
        let dir_err = read_abi_cutoff_index_entry_bounded(&index_path).expect_err("dir must fail closed");
        assert!(matches!(dir_err, Error::Policy(_)));
        fs::remove_dir_all(&index_path).expect("remove dir");

        // Oversize file (> MAX_ABI_CUTOFF_INDEX_BYTES) MUST be rejected.
        fs::create_dir_all(index_path.parent().expect("parent")).expect("create parent");
        let oversize = vec![b' '; usize::try_from(MAX_ABI_CUTOFF_INDEX_BYTES).expect("usize") + 8];
        fs::write(&index_path, &oversize).expect("write oversize");
        let bound_err = read_abi_cutoff_index_entry_bounded(&index_path).expect_err("oversize must fail closed");
        assert!(matches!(bound_err, Error::Bound(_)));
    }

    #[test]
    fn wrapper_source_abi_early_cutoff_end_to_end_hit_across_private_edit_and_miss_on_public_change() {
        use crunch_rust_cache_core::RustArtifactIdentity;
        use crunch_rust_cache_core::canonical_rust_action;

        let dir = tempfile::tempdir().expect("tempdir");
        let cache = test_cache(dir.path());

        let upstream_v1 = r#"
            fn helper(n: u32) -> u32 { n + 1 }
            pub struct Config { pub timeout_ms: u32, secret_tag: u16 }
            pub fn compute(cfg: &Config) -> u32 { helper(cfg.timeout_ms) }
            pub const fn version() -> u32 { 1 }
        "#;
        let upstream_v2_private_edit = r#"
            /// Added documentation and rewrote private body + non-inline pub fn body!
            fn helper(n: u32) -> u32 { n.wrapping_add(2).wrapping_sub(1) }
            fn unused_private_helper() -> bool { true }
            pub struct Config { pub timeout_ms: u32, secret_tag: u16 }
            pub fn compute(cfg: &Config) -> u32 {
                let base = helper(cfg.timeout_ms);
                base.saturating_add(0)
            }
            pub const fn version() -> u32 { 1 }
        "#;
        let upstream_v3_const_fn_edit = r#"
            fn helper(n: u32) -> u32 { n + 1 }
            pub struct Config { pub timeout_ms: u32, secret_tag: u16 }
            pub fn compute(cfg: &Config) -> u32 { helper(cfg.timeout_ms) }
            pub const fn version() -> u32 { 2 }
        "#;

        let witness = verify_abi_cutoff_hit("upstream_core", upstream_v1, upstream_v2_private_edit)
            .expect("private body edit must mint linear VerifiedAbiCutoffHit witness");
        assert!(verify_abi_cutoff_hit("upstream_core", upstream_v1, upstream_v3_const_fn_edit).is_err());

        let abi_v1 = compute_public_abi_digest(upstream_v1).expect("abi v1");
        let abi_v2 = compute_public_abi_digest(upstream_v2_private_edit).expect("abi v2");
        let abi_v3 = compute_public_abi_digest(upstream_v3_const_fn_edit).expect("abi v3");
        assert_eq!(abi_v1, abi_v2);
        assert_eq!(witness.abi_digest(), &abi_v1);
        assert_ne!(abi_v1, abi_v3);

        let args_blake3 = hex_digest(b"rustc-downstream-args");
        let rlib_v1_hex = hex_digest(b"upstream-rlib-v1");
        let rlib_v2_hex = hex_digest(b"upstream-rlib-v2-different-body");
        let d_src = hex_digest(b"downstream-src");

        let mut downstream_input = RustUnitActionInput {
            unit_id: "downstream-app".to_string(),
            package_id: "downstream-app-0.1.0".to_string(),
            crate_name: "downstream_app".to_string(),
            target_kind: "lib".to_string(),
            execution_kind: "target".to_string(),
            host_triple: "x86_64-unknown-linux-gnu".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            profile: "dev".to_string(),
            mode: "build".to_string(),
            features: Vec::new(),
            source_digest_blake3: d_src.clone(),
            compiler_digest_blake3: d_src.clone(),
            compiler_version_digest_blake3: d_src.clone(),
            toolchain_closure_digest_blake3: d_src.clone(),
            execution_platform_digest_blake3: d_src.clone(),
            semantic_arguments: Vec::new(),
            admitted_environment: BTreeMap::new(),
            dependency_artifacts: vec![RustArtifactIdentity {
                role: "rlib".to_string(),
                name: "upstream_core".to_string(),
                digest_blake3: rlib_v1_hex.clone(),
            }],
            host_artifacts: Vec::new(),
            build_script_facts: Vec::new(),
            native_link_facts: Vec::new(),
            compiler_policy_digest_blake3: d_src,
        };
        let published_action = canonical_rust_action(downstream_input.clone()).expect("canonical action");
        let outputs = vec![WrapperOutputContract {
            staged_relative_path: "libdownstream_app.rlib".to_string(),
            destination_path: "/workspace/target/libdownstream_app.rlib".to_string(),
            kind: WrapperArtifactKind::File,
            max_bytes: 2_097_152,
            executable: false,
        }];

        let recorded_key = record_downstream_source_abi_cutoff_entry(
            &cache,
            &downstream_input,
            &args_blake3,
            &[AbiDependencyKey::from_abi_digest("upstream_core", abi_v1).with_full_artifact_digest(&rlib_v1_hex)],
            &outputs,
            &published_action,
        )
        .expect("record v1 entry");

        // Upstream private body changed -> full rlib digest changed, yet downstream gets HIT!
        downstream_input.dependency_artifacts[0].digest_blake3 = rlib_v2_hex.clone();
        let hit = resolve_downstream_source_abi_cutoff_hit(
            &cache,
            &downstream_input,
            &args_blake3,
            &[AbiDependencyKey::from_abi_digest("upstream_core", abi_v2).with_full_artifact_digest(&rlib_v2_hex)],
            &outputs,
        )
        .expect("resolve v2")
        .expect("must hit cached downstream action across private body edit");
        assert_eq!(hit.cache_key.action_abi_ref, recorded_key.action_abi_ref);
        assert_eq!(hit.mapping.published_action, published_action);

        // Upstream `pub const fn` body changed -> ABI digest changed -> MISS (forces rebuild)!
        let miss = resolve_downstream_source_abi_cutoff_hit(
            &cache,
            &downstream_input,
            &args_blake3,
            &[AbiDependencyKey::from_abi_digest("upstream_core", abi_v3).with_full_artifact_digest(&rlib_v2_hex)],
            &outputs,
        )
        .expect("resolve v3");
        assert_eq!(miss, None);
    }
}
