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
use crunch_rust_cache::early_cutoff::ChangedAbiDependency;
use crunch_rust_cache::early_cutoff::DEFAULT_MAX_ABI_ARTIFACT_BYTES;
use crunch_rust_cache::early_cutoff::DownstreamAbiDependency;
use crunch_rust_cache::early_cutoff::EarlyCutoffDecision;
use crunch_rust_cache::early_cutoff::MAX_DOWNSTREAM_ABI_DEPENDENCIES;
use crunch_rust_cache::early_cutoff::RUST_ABI_CUTOFF_SCHEMA;
use crunch_rust_cache::early_cutoff::RustAbiCutoffDigest;
use crunch_rust_cache::early_cutoff::UnitAbiCutoffFiles;
use crunch_rust_cache::early_cutoff::UpstreamAbiArtifactFiles;
use crunch_rust_cache::early_cutoff::build_downstream_dependency_from_files;
use crunch_rust_cache::early_cutoff::compute_unit_abi_cutoff_from_files;
use crunch_rust_cache_core::BLAKE3_HEX_CHARS;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;

use crate::Error;

/// Schema identifier for persisted wrapper `.rmeta` ABI cutoff sidecar records.
pub const WRAPPER_UNIT_ABI_CUTOFF_SIDECAR_SCHEMA: &str = "mantle.rustc-wrapper.abi-cutoff-sidecar.v1";

/// Subdirectory under a wrapper receipt/state directory where unit ABI cutoff
/// sidecars are stored.
pub const UNIT_ABI_CUTOFF_SIDECAR_DIRECTORY: &str = "abi-cutoff-v1";

/// Maximum entries scanned in a single `rustc` output directory during artifact
/// discovery.
pub const MAX_OUT_DIR_SCAN_ENTRIES: usize = 4_096;

/// Maximum serialized byte size of a persisted unit ABI cutoff sidecar record.
pub const MAX_UNIT_ABI_SIDECAR_BYTES: u64 = 1_048_576;

const DEFAULT_CRATE_TYPE: &str = "lib";
const PROC_MACRO_CRATE_TYPE: &str = "proc-macro";
const RLIB_CRATE_TYPE: &str = "rlib";
const BLAKE3_DIGEST_BYTES: usize = 32;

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
    if arg == "-C" {
        return next.map(|value| (value, 2));
    }
    let value = arg.strip_prefix("-C")?;
    if value.is_empty() {
        return None;
    }
    Some((value, 1))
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
}
