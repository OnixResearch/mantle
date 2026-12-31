//! Native CycloneDX 1.6 + PURL Provenance SBOM Generator (`src/sbom_receipt.rs`).
//!
//! Solves Nix's SBOM blind spot for Grype, Syft, and Dependency-Track by inspecting an
//! immutable Mantle/Nix store entry directly in pure Rust (`#![forbid(unsafe_code)]`) and
//! emitting a deterministic, standards-compliant **CycloneDX 1.6 JSON** document:
//!
//! - Canonical Mantle PURLs (`pkg:mantle/<name>@<version>?blake3=<hex>`).
//! - Cryptographic **BLAKE3** + **SHA-256** NAR digests on root and referenced store entries.
//! - Structural component classification (`application`, `library`, `firmware`, `data`) derived
//!   from entry layout (`bin/`, `lib/`, `lib/firmware/`, etc.).
//! - Direct store reference scanning across files and symlinks into `components[]` and
//!   `dependencies[]`.
//! - Vendored ecosystem sub-dependency extraction from embedded `Cargo.lock` (`pkg:cargo/...`),
//!   `package-lock.json` (`pkg:npm/...`), and Python `*.dist-info/METADATA` / `*.egg-info/PKG-INFO`
//!   (`pkg:pypi/...`) manifests.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use crunch_nar::observe_path;
use crunch_store::MAX_INGEST_NAR_BYTES;
use crunch_store::validate_nix_store_name;
use data_encoding::HEXLOWER;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// CycloneDX format identifier.
pub const CYCLONEDX_BOM_FORMAT: &str = "CycloneDX";

/// CycloneDX specification version emitted by [`generate_store_entry_sbom`].
pub const CYCLONEDX_SPEC_VERSION: &str = "1.6";

const STORE_HASH_CHARS: usize = 32;
const MAX_STORE_NAME_CHARS: usize = 211;
const MAX_WALK_DEPTH: usize = 64;
const MAX_ENTRY_NODES: usize = 250_000;
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_NPM_LOCK_DEPTH: usize = 32;

/// Request parameters for [`generate_store_entry_sbom`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SbomGenerationRequest {
    /// Concrete store entry path to inspect (e.g. `/mantle/store/<hash>-app-1.0`).
    pub entry_path: PathBuf,
    /// Optional explicit package name override (otherwise parsed from store basename).
    pub package_name: Option<String>,
    /// Optional explicit package version override (otherwise parsed from store basename).
    pub package_version: Option<String>,
    /// Store prefixes to scan for direct store references.
    /// Defaults to `["/mantle/store", "/nix/store"]` (and always includes `entry_path.parent()`).
    pub store_prefixes: Vec<String>,
    /// When `true` (default), referenced store entries that exist on disk are also hashed
    /// (NAR BLAKE3 + SHA-256) and structurally classified
    /// (`application`/`library`/`firmware`/`data`).
    pub inspect_referenced_entries: bool,
    /// Optional deterministic RFC 3339 UTC timestamp for `metadata.timestamp`.
    /// Omitted by default (`None`) for 100% bit-for-bit reproducible SBOM output.
    pub timestamp_rfc3339: Option<String>,
}

impl SbomGenerationRequest {
    /// Creates a default [`SbomGenerationRequest`] for `entry_path`.
    pub fn new(entry_path: impl Into<PathBuf>) -> Self {
        Self {
            entry_path: entry_path.into(),
            package_name: None,
            package_version: None,
            store_prefixes: vec!["/mantle/store".to_string(), "/nix/store".to_string()],
            inspect_referenced_entries: true,
            timestamp_rfc3339: None,
        }
    }
}

/// CycloneDX 1.6 component classification derived from store-entry structure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentType {
    Application,
    Library,
    Firmware,
    Data,
}

impl ComponentType {
    /// Canonical lowercase CycloneDX 1.6 `type` string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Application => "application",
            Self::Library => "library",
            Self::Firmware => "firmware",
            Self::Data => "data",
        }
    }
}

/// CycloneDX 1.6 cryptographic hash entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CycloneDxHash {
    pub alg: String,
    pub content: String,
}

/// CycloneDX 1.6 key/value provenance property.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CycloneDxProperty {
    pub name: String,
    pub value: String,
}

/// CycloneDX 1.6 component object (root entry, direct store reference, or vendored sub-dependency).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxComponent {
    #[serde(rename = "type")]
    pub component_type: ComponentType,
    #[serde(rename = "bom-ref")]
    pub bom_ref: String,
    pub name: String,
    pub version: String,
    pub purl: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<CycloneDxHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<CycloneDxProperty>,
}

/// CycloneDX 1.6 tool descriptor inside `metadata.tools.components`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxToolComponent {
    #[serde(rename = "type")]
    pub component_type: ComponentType,
    pub name: String,
    pub version: String,
}

/// CycloneDX 1.6 `metadata.tools` wrapper object.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxTools {
    pub components: Vec<CycloneDxToolComponent>,
}

/// CycloneDX 1.6 `metadata` section.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub tools: CycloneDxTools,
    pub component: CycloneDxComponent,
}

/// CycloneDX 1.6 `dependencies[]` graph node.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxDependency {
    #[serde(rename = "ref")]
    pub bom_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// Standards-compliant CycloneDX 1.6 JSON Software Bill of Materials.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycloneDxBom {
    pub bom_format: String,
    pub spec_version: String,
    pub serial_number: String,
    pub version: u32,
    pub metadata: CycloneDxMetadata,
    pub components: Vec<CycloneDxComponent>,
    pub dependencies: Vec<CycloneDxDependency>,
}

impl CycloneDxBom {
    /// Serializes this SBOM as deterministic pretty-printed CycloneDX 1.6 JSON.
    pub fn to_json_pretty(&self) -> Result<String, SbomError> {
        serde_json::to_string_pretty(self).map_err(|err| SbomError::SerializationFailed(err.to_string()))
    }

    /// Serializes this SBOM as compact CycloneDX 1.6 JSON.
    pub fn to_json_compact(&self) -> Result<String, SbomError> {
        serde_json::to_string(self).map_err(|err| SbomError::SerializationFailed(err.to_string()))
    }
}

/// Fail-closed error returned by [`generate_store_entry_sbom`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SbomError {
    /// Store entry path is missing, contains traversal, or is an unsupported file type.
    InvalidEntryPath(String),
    /// Store entry basename is not a valid `<32-char-hash>-<name>` store entry name.
    InvalidStoreEntryName(String),
    /// Tree walk exceeded bounded depth or node limits.
    InvalidTreeStructure(String),
    /// Canonical NAR BLAKE3/SHA-256 hashing failed.
    NarHashFailed(String),
    /// Embedded `Cargo.lock`, `package-lock.json`, or `METADATA` manifest was malformed.
    ManifestParseFailed { path: String, detail: String },
    /// JSON serialization failed.
    SerializationFailed(String),
    /// Filesystem I/O failure.
    Io { path: String, detail: String },
}

impl fmt::Display for SbomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEntryPath(msg) => write!(f, "invalid store entry path: {msg}"),
            Self::InvalidStoreEntryName(msg) => write!(f, "invalid store entry name: {msg}"),
            Self::InvalidTreeStructure(msg) => write!(f, "invalid store entry tree: {msg}"),
            Self::NarHashFailed(msg) => write!(f, "canonical NAR hashing failed: {msg}"),
            Self::ManifestParseFailed { path, detail } => {
                write!(f, "failed to parse vendored manifest '{path}': {detail}")
            }
            Self::SerializationFailed(msg) => write!(f, "SBOM JSON serialization failed: {msg}"),
            Self::Io { path, detail } => write!(f, "filesystem error at {path}: {detail}"),
        }
    }
}

impl std::error::Error for SbomError {}

impl From<SbomError> for RunError {
    fn from(err: SbomError) -> Self {
        Self::Build(err.to_string())
    }
}

/// Generates a deterministic CycloneDX 1.6 JSON SBOM with canonical Mantle PURLs,
/// BLAKE3 + SHA-256 hashes, structural component classification, direct store
/// references, and vendored Cargo/npm/PyPI sub-dependencies.
pub fn generate_store_entry_sbom(req: &SbomGenerationRequest) -> Result<CycloneDxBom, SbomError> {
    let cleaned_entry = strip_trailing_slashes(&req.entry_path);
    let entry_meta = validate_entry_path(&cleaned_entry)?;
    let (entry_basename, raw_pkg_suffix) = parse_store_basename(&cleaned_entry)?;
    let (parsed_name, parsed_version) = split_package_name_version(&raw_pkg_suffix);

    let root_name = req
        .package_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed_name)
        .to_string();
    let root_version = req
        .package_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&parsed_version)
        .to_string();

    let root_nar = observe_nar_blake3_and_sha256(&cleaned_entry)?;
    let root_blake3_hex = HEXLOWER.encode(&root_nar.blake3);
    let root_sha256_hex = HEXLOWER.encode(&root_nar.sha256);

    let scan_prefixes = build_scan_prefixes(&cleaned_entry, &req.store_prefixes);
    let mut scan = EntryScanState::default();

    if entry_meta.is_dir() {
        scan_entry_dir(&cleaned_entry, Path::new(""), 0, &entry_basename, &scan_prefixes, &mut scan)?;
    } else if entry_meta.is_file() {
        scan_regular_file(&cleaned_entry, &entry_basename, &entry_meta, &entry_basename, &scan_prefixes, &mut scan)?;
    }

    let root_type = classify_component_type(&scan.structure);
    let root_purl = format_mantle_purl(&root_name, &root_version, Some(&root_blake3_hex), None);
    let root_component = CycloneDxComponent {
        component_type: root_type,
        bom_ref: root_purl.clone(),
        name: root_name,
        version: root_version,
        purl: root_purl.clone(),
        hashes: vec![
            CycloneDxHash {
                alg: "BLAKE3".to_string(),
                content: root_blake3_hex.clone(),
            },
            CycloneDxHash {
                alg: "SHA-256".to_string(),
                content: root_sha256_hex,
            },
        ],
        scope: Some("required".to_string()),
        properties: vec![
            CycloneDxProperty {
                name: "mantle:ecosystem".to_string(),
                value: "mantle".to_string(),
            },
            CycloneDxProperty {
                name: "mantle:storePath".to_string(),
                value: cleaned_entry.display().to_string(),
            },
            CycloneDxProperty {
                name: "mantle:narSize".to_string(),
                value: root_nar.nar_size.to_string(),
            },
        ],
    };

    let mut components_by_ref: BTreeMap<String, CycloneDxComponent> = BTreeMap::new();
    let mut dep_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    dep_edges.entry(root_purl.clone()).or_default();

    // 1. Direct store references -> components[] + root dependencies[].
    for store_ref in &scan.direct_store_refs {
        let ref_comp = build_store_reference_component(store_ref, req.inspect_referenced_entries)?;
        let ref_id = ref_comp.bom_ref.clone();
        dep_edges.entry(root_purl.clone()).or_default().insert(ref_id.clone());
        dep_edges.entry(ref_id.clone()).or_default();
        components_by_ref.entry(ref_id).or_insert(ref_comp);
    }

    // 2. Extracted vendored sub-dependencies (Cargo.lock, package-lock.json, Python METADATA).
    for sub in scan.vendored_components {
        let sub_id = sub.bom_ref.clone();
        dep_edges.entry(root_purl.clone()).or_default().insert(sub_id.clone());
        dep_edges.entry(sub_id.clone()).or_default();
        components_by_ref.entry(sub_id).or_insert(sub);
    }
    for (from_ref, to_refs) in scan.vendored_edges {
        if components_by_ref.contains_key(&from_ref) {
            let entry = dep_edges.entry(from_ref).or_default();
            for to_ref in to_refs {
                if components_by_ref.contains_key(&to_ref) {
                    entry.insert(to_ref);
                }
            }
        }
    }

    // Wire Python Requires-Dist edges once all dist-info components in the entry are collected.
    let pypi_by_norm_name: BTreeMap<String, Vec<String>> = {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (bom_ref, comp) in &components_by_ref {
            if bom_ref.starts_with("pkg:pypi/") {
                map.entry(normalize_pypi_name(&comp.name)).or_default().push(bom_ref.clone());
            }
        }
        map
    };
    for (from_ref, req_names) in &scan.pending_pypi_requires {
        if !components_by_ref.contains_key(from_ref) {
            continue;
        }
        let entry = dep_edges.entry(from_ref.clone()).or_default();
        for norm_dep in req_names {
            if let Some(targets) = pypi_by_norm_name.get(norm_dep) {
                for target in targets {
                    if target != from_ref {
                        entry.insert(target.clone());
                    }
                }
            }
        }
    }

    let components: Vec<CycloneDxComponent> = components_by_ref.into_values().collect();
    let dependencies: Vec<CycloneDxDependency> = dep_edges
        .into_iter()
        .map(|(bom_ref, deps)| CycloneDxDependency {
            bom_ref,
            depends_on: deps.into_iter().collect(),
        })
        .collect();

    Ok(CycloneDxBom {
        bom_format: CYCLONEDX_BOM_FORMAT.to_string(),
        spec_version: CYCLONEDX_SPEC_VERSION.to_string(),
        serial_number: deterministic_urn_uuid(&root_nar.blake3),
        version: 1,
        metadata: CycloneDxMetadata {
            timestamp: req.timestamp_rfc3339.clone(),
            tools: CycloneDxTools {
                components: vec![CycloneDxToolComponent {
                    component_type: ComponentType::Application,
                    name: "mantle".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                }],
            },
            component: root_component,
        },
        components,
        dependencies,
    })
}

// ---------------------------------------------------------------------------
// Entry scanning, structural classification & store reference discovery
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EntryStructureFlags {
    has_bin: bool,
    has_lib: bool,
    has_firmware: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct DiscoveredStoreRef {
    full_path: String,
    hash_part: String,
    pkg_suffix: String,
}

#[derive(Default)]
struct EntryScanState {
    node_count: usize,
    structure: EntryStructureFlags,
    direct_store_refs: BTreeSet<DiscoveredStoreRef>,
    vendored_components: Vec<CycloneDxComponent>,
    vendored_edges: BTreeMap<String, BTreeSet<String>>,
    pending_pypi_requires: BTreeMap<String, BTreeSet<String>>,
}

fn classify_component_type(flags: &EntryStructureFlags) -> ComponentType {
    if flags.has_firmware && !flags.has_bin {
        ComponentType::Firmware
    } else if flags.has_bin {
        ComponentType::Application
    } else if flags.has_lib {
        ComponentType::Library
    } else {
        ComponentType::Data
    }
}

fn update_structure_flags(flags: &mut EntryStructureFlags, rel_posix: &str) {
    if rel_posix.starts_with("lib/firmware/")
        || rel_posix.starts_with("usr/lib/firmware/")
        || rel_posix.starts_with("firmware/")
    {
        flags.has_firmware = true;
        return;
    }
    if rel_posix.starts_with("bin/")
        || rel_posix.starts_with("sbin/")
        || rel_posix.starts_with("usr/bin/")
        || rel_posix.starts_with("usr/sbin/")
        || rel_posix.starts_with("libexec/")
    {
        flags.has_bin = true;
        return;
    }
    let is_lib_dir = rel_posix.starts_with("lib/")
        || rel_posix.starts_with("lib64/")
        || rel_posix.starts_with("lib32/")
        || rel_posix.starts_with("usr/lib/")
        || rel_posix.starts_with("usr/lib64/")
        || rel_posix.starts_with("include/");
    let is_lib_artifact = rel_posix.ends_with(".so")
        || rel_posix.contains(".so.")
        || rel_posix.ends_with(".a")
        || rel_posix.ends_with(".rlib")
        || rel_posix.ends_with(".pc")
        || rel_posix.contains("/site-packages/")
        || rel_posix.contains("/node_modules/");
    if is_lib_dir || is_lib_artifact {
        flags.has_lib = true;
    }
}

fn scan_entry_dir(
    dir: &Path,
    rel_dir: &Path,
    depth: usize,
    self_basename: &str,
    scan_prefixes: &[String],
    state: &mut EntryScanState,
) -> Result<(), SbomError> {
    if depth > MAX_WALK_DEPTH {
        return Err(SbomError::InvalidTreeStructure(format!(
            "directory nesting exceeded maximum depth ({MAX_WALK_DEPTH}) at {}",
            dir.display()
        )));
    }
    let mut names = Vec::new();
    for entry_res in fs::read_dir(dir).map_err(|err| SbomError::Io {
        path: dir.display().to_string(),
        detail: err.to_string(),
    })? {
        let entry = entry_res.map_err(|err| SbomError::Io {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        names.push(entry.file_name());
    }
    names.sort();

    for name in names {
        state.node_count = state.node_count.saturating_add(1);
        if state.node_count > MAX_ENTRY_NODES {
            return Err(SbomError::InvalidTreeStructure(format!(
                "store entry exceeded maximum node limit ({MAX_ENTRY_NODES})"
            )));
        }
        let child_path = dir.join(&name);
        let rel_child = rel_dir.join(&name);
        let meta = fs::symlink_metadata(&child_path).map_err(|err| SbomError::Io {
            path: child_path.display().to_string(),
            detail: err.to_string(),
        })?;
        let ft = meta.file_type();
        let rel_posix = path_to_posix_string(&rel_child)?;

        if ft.is_symlink() {
            update_structure_flags(&mut state.structure, &rel_posix);
            let raw_target = fs::read_link(&child_path).map_err(|err| SbomError::Io {
                path: child_path.display().to_string(),
                detail: err.to_string(),
            })?;
            if let Some(target_str) = raw_target.to_str() {
                scan_bytes_for_store_refs(
                    target_str.as_bytes(),
                    self_basename,
                    scan_prefixes,
                    &mut state.direct_store_refs,
                );
            }
        } else if ft.is_dir() {
            scan_entry_dir(&child_path, &rel_child, depth.saturating_add(1), self_basename, scan_prefixes, state)?;
        } else if ft.is_file() {
            scan_regular_file(&child_path, &rel_posix, &meta, self_basename, scan_prefixes, state)?;
        }
    }

    Ok(())
}

fn scan_regular_file(
    file_path: &Path,
    rel_posix: &str,
    meta: &fs::Metadata,
    self_basename: &str,
    scan_prefixes: &[String],
    state: &mut EntryScanState,
) -> Result<(), SbomError> {
    update_structure_flags(&mut state.structure, rel_posix);
    scan_file_for_store_refs(file_path, self_basename, scan_prefixes, &mut state.direct_store_refs)?;

    let file_name = file_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parent_name = file_path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");

    if meta.len() <= MAX_MANIFEST_BYTES {
        if file_name == "Cargo.lock" {
            extract_cargo_lock_components(file_path, rel_posix, state)?;
        } else if file_name == "package-lock.json" {
            extract_npm_lock_components(file_path, rel_posix, state)?;
        } else if (file_name == "METADATA" && parent_name.ends_with(".dist-info"))
            || (file_name == "PKG-INFO" && parent_name.ends_with(".egg-info"))
        {
            extract_python_dist_info_component(file_path, rel_posix, state)?;
        }
    }

    Ok(())
}

fn build_scan_prefixes(entry_path: &Path, configured: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for prefix in configured {
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.starts_with('/') && trimmed.len() > 1 {
            set.insert(trimmed.to_string());
        }
    }
    if let Some(parent) = entry_path.parent().and_then(|p| p.to_str()) {
        let trimmed = parent.trim_end_matches('/');
        if trimmed.starts_with('/') && trimmed.len() > 1 {
            set.insert(trimmed.to_string());
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out
}

fn scan_file_for_store_refs(
    path: &Path,
    self_basename: &str,
    scan_prefixes: &[String],
    out: &mut BTreeSet<DiscoveredStoreRef>,
) -> Result<(), SbomError> {
    if scan_prefixes.is_empty() {
        return Ok(());
    }
    let max_prefix = scan_prefixes.iter().map(|p| p.len()).max().unwrap_or(0);
    let overlap_len = max_prefix + 1 + STORE_HASH_CHARS + 1 + MAX_STORE_NAME_CHARS;
    let mut file = fs::File::open(path).map_err(|err| SbomError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut buf = vec![0u8; SCAN_CHUNK_BYTES + overlap_len];
    let mut carry = 0usize;

    loop {
        let n = file.read(&mut buf[carry..carry + SCAN_CHUNK_BYTES]).map_err(|err| SbomError::Io {
            path: path.display().to_string(),
            detail: err.to_string(),
        })?;
        if n == 0 {
            break;
        }
        let total = carry + n;
        scan_bytes_for_store_refs(&buf[..total], self_basename, scan_prefixes, out);
        let keep = overlap_len.min(total);
        buf.copy_within(total - keep..total, 0);
        carry = keep;
    }

    Ok(())
}

fn scan_bytes_for_store_refs(
    bytes: &[u8],
    self_basename: &str,
    scan_prefixes: &[String],
    out: &mut BTreeSet<DiscoveredStoreRef>,
) {
    for prefix in scan_prefixes {
        let needle = format!("{prefix}/");
        let needle_bytes = needle.as_bytes();
        if bytes.len() < needle_bytes.len() + STORE_HASH_CHARS + 2 {
            continue;
        }
        let mut idx = 0usize;
        while idx + needle_bytes.len() + STORE_HASH_CHARS + 2 <= bytes.len() {
            let Some(pos) = find_subslice(&bytes[idx..], needle_bytes) else {
                break;
            };
            let abs_start = idx + pos;
            let entry_start = abs_start + needle_bytes.len();
            let hash_end = entry_start + STORE_HASH_CHARS;
            if hash_end + 1 < bytes.len()
                && bytes[hash_end] == b'-'
                && bytes[entry_start..hash_end].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            {
                let name_start = hash_end + 1;
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (name_end - name_start) < MAX_STORE_NAME_CHARS
                    && is_store_name_byte(bytes[name_end])
                {
                    name_end += 1;
                }
                if name_end > name_start
                    && let (Ok(hash_str), Ok(name_str)) = (
                        std::str::from_utf8(&bytes[entry_start..hash_end]),
                        std::str::from_utf8(&bytes[name_start..name_end]),
                    )
                    && validate_nix_store_name(name_str).is_ok()
                {
                    let basename = format!("{hash_str}-{name_str}");
                    if basename != self_basename {
                        out.insert(DiscoveredStoreRef {
                            full_path: format!("{prefix}/{basename}"),
                            hash_part: hash_str.to_string(),
                            pkg_suffix: name_str.to_string(),
                        });
                    }
                }
            }
            idx = entry_start;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0usize;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_store_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

fn build_store_reference_component(
    store_ref: &DiscoveredStoreRef,
    inspect_on_disk: bool,
) -> Result<CycloneDxComponent, SbomError> {
    let (name, version) = split_package_name_version(&store_ref.pkg_suffix);
    let ref_path = Path::new(&store_ref.full_path);

    let mut properties = vec![
        CycloneDxProperty {
            name: "mantle:ecosystem".to_string(),
            value: "mantle".to_string(),
        },
        CycloneDxProperty {
            name: "mantle:storePath".to_string(),
            value: store_ref.full_path.clone(),
        },
    ];

    if inspect_on_disk
        && let Ok(meta) = fs::symlink_metadata(ref_path)
        && (meta.is_dir() || meta.is_file())
    {
        let nar = observe_nar_blake3_and_sha256(ref_path)?;
        let blake3_hex = HEXLOWER.encode(&nar.blake3);
        let sha256_hex = HEXLOWER.encode(&nar.sha256);
        let mut flags = EntryStructureFlags::default();
        if meta.is_dir() {
            let mut nodes = 0usize;
            classify_dir_lightweight(ref_path, Path::new(""), 0, &mut nodes, &mut flags)?;
        }
        let comp_type = classify_component_type(&flags);
        let purl = format_mantle_purl(&name, &version, Some(&blake3_hex), None);
        properties.push(CycloneDxProperty {
            name: "mantle:narSize".to_string(),
            value: nar.nar_size.to_string(),
        });
        return Ok(CycloneDxComponent {
            component_type: comp_type,
            bom_ref: purl.clone(),
            name,
            version,
            purl,
            hashes: vec![
                CycloneDxHash {
                    alg: "BLAKE3".to_string(),
                    content: blake3_hex,
                },
                CycloneDxHash {
                    alg: "SHA-256".to_string(),
                    content: sha256_hex,
                },
            ],
            scope: Some("required".to_string()),
            properties,
        });
    }

    let purl = format_mantle_purl(&name, &version, None, Some(&store_ref.hash_part));
    Ok(CycloneDxComponent {
        component_type: ComponentType::Library,
        bom_ref: purl.clone(),
        name,
        version,
        purl,
        hashes: Vec::new(),
        scope: Some("required".to_string()),
        properties,
    })
}

fn classify_dir_lightweight(
    dir: &Path,
    rel_dir: &Path,
    depth: usize,
    node_count: &mut usize,
    flags: &mut EntryStructureFlags,
) -> Result<(), SbomError> {
    if depth > MAX_WALK_DEPTH {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    let mut names = Vec::new();
    for entry_res in entries.flatten() {
        names.push(entry_res.file_name());
    }
    names.sort();
    for name in names {
        *node_count = node_count.saturating_add(1);
        if *node_count > MAX_ENTRY_NODES {
            return Ok(());
        }
        let child = dir.join(&name);
        let rel_child = rel_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(&child) else {
            continue;
        };
        let Ok(rel_posix) = path_to_posix_string(&rel_child) else {
            continue;
        };
        if meta.file_type().is_dir() {
            classify_dir_lightweight(&child, &rel_child, depth.saturating_add(1), node_count, flags)?;
        } else {
            update_structure_flags(flags, &rel_posix);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Vendored manifest extractors: Cargo.lock, package-lock.json, Python METADATA
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CargoLockFile {
    #[serde(default)]
    package: Vec<CargoLockPackage>,
}

#[derive(Deserialize)]
struct CargoLockPackage {
    name: String,
    version: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

fn extract_cargo_lock_components(path: &Path, rel_posix: &str, state: &mut EntryScanState) -> Result<(), SbomError> {
    let raw = fs::read_to_string(path).map_err(|err| SbomError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let lock: CargoLockFile = toml::from_str(&raw).map_err(|err| SbomError::ManifestParseFailed {
        path: rel_posix.to_string(),
        detail: err.to_string(),
    })?;

    let mut by_name: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut pkg_refs: Vec<(String, Vec<String>)> = Vec::with_capacity(lock.package.len());

    for pkg in lock.package {
        if pkg.name.is_empty() || pkg.version.is_empty() {
            continue;
        }
        let purl = format!("pkg:cargo/{}@{}", purl_encode_segment(&pkg.name), purl_encode_segment(&pkg.version));
        let mut hashes = Vec::new();
        if let Some(ref csum) = pkg.checksum {
            let trimmed = csum.trim().to_ascii_lowercase();
            if trimmed.len() == 64 && trimmed.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                hashes.push(CycloneDxHash {
                    alg: "SHA-256".to_string(),
                    content: trimmed,
                });
            }
        }
        let mut properties = vec![
            CycloneDxProperty {
                name: "mantle:ecosystem".to_string(),
                value: "cargo".to_string(),
            },
            CycloneDxProperty {
                name: "mantle:sourceArtifact".to_string(),
                value: rel_posix.to_string(),
            },
        ];
        if let Some(source) = pkg.source {
            properties.push(CycloneDxProperty {
                name: "mantle:source".to_string(),
                value: source,
            });
        }
        by_name.entry(pkg.name.clone()).or_default().push((pkg.version.clone(), purl.clone()));
        pkg_refs.push((purl.clone(), pkg.dependencies));
        state.vendored_components.push(CycloneDxComponent {
            component_type: ComponentType::Library,
            bom_ref: purl.clone(),
            name: pkg.name,
            version: pkg.version,
            purl,
            hashes,
            scope: Some("required".to_string()),
            properties,
        });
    }

    for (from_ref, deps) in pkg_refs {
        let edge_set = state.vendored_edges.entry(from_ref).or_default();
        for dep_spec in deps {
            let mut parts = dep_spec.split_whitespace();
            let Some(dep_name) = parts.next() else {
                continue;
            };
            let dep_ver = parts.next().filter(|s| !s.starts_with('('));
            if let Some(candidates) = by_name.get(dep_name) {
                for (ver, target_ref) in candidates {
                    if dep_ver.is_none() || dep_ver == Some(ver.as_str()) {
                        edge_set.insert(target_ref.clone());
                    }
                }
            }
        }
    }

    Ok(())
}

fn extract_npm_lock_components(path: &Path, rel_posix: &str, state: &mut EntryScanState) -> Result<(), SbomError> {
    let raw = fs::read_to_string(path).map_err(|err| SbomError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let json: serde_json::Value = serde_json::from_str(&raw).map_err(|err| SbomError::ManifestParseFailed {
        path: rel_posix.to_string(),
        detail: err.to_string(),
    })?;

    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending_deps: Vec<(String, Vec<String>)> = Vec::new();

    if let Some(packages) = json.get("packages").and_then(|v| v.as_object()) {
        for (pkg_key, pkg_val) in packages {
            if pkg_key.is_empty() {
                continue;
            }
            let Some(pkg_name) = extract_npm_name_from_packages_key(pkg_key) else {
                continue;
            };
            let Some(version) = pkg_val.get("version").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let purl = format_npm_purl(&pkg_name, version);
            let hashes = pkg_val
                .get("integrity")
                .and_then(|v| v.as_str())
                .and_then(parse_sri_integrity_hash)
                .into_iter()
                .collect();

            let mut dep_names = Vec::new();
            if let Some(deps_obj) = pkg_val.get("dependencies").and_then(|v| v.as_object()) {
                dep_names.extend(deps_obj.keys().cloned());
            }
            by_name.entry(pkg_name.clone()).or_default().push(purl.clone());
            pending_deps.push((purl.clone(), dep_names));

            state.vendored_components.push(CycloneDxComponent {
                component_type: ComponentType::Library,
                bom_ref: purl.clone(),
                name: pkg_name,
                version: version.to_string(),
                purl,
                hashes,
                scope: Some("required".to_string()),
                properties: vec![
                    CycloneDxProperty {
                        name: "mantle:ecosystem".to_string(),
                        value: "npm".to_string(),
                    },
                    CycloneDxProperty {
                        name: "mantle:sourceArtifact".to_string(),
                        value: rel_posix.to_string(),
                    },
                ],
            });
        }
    } else if let Some(deps) = json.get("dependencies").and_then(|v| v.as_object()) {
        collect_npm_v1_dependencies(deps, 0, rel_posix, &mut by_name, &mut pending_deps, state);
    }

    for (from_ref, dep_names) in pending_deps {
        let edge_set = state.vendored_edges.entry(from_ref).or_default();
        for dep_name in dep_names {
            if let Some(targets) = by_name.get(&dep_name) {
                for target in targets {
                    edge_set.insert(target.clone());
                }
            }
        }
    }

    Ok(())
}

fn collect_npm_v1_dependencies(
    deps: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
    rel_posix: &str,
    by_name: &mut BTreeMap<String, Vec<String>>,
    pending_deps: &mut Vec<(String, Vec<String>)>,
    state: &mut EntryScanState,
) {
    if depth > MAX_NPM_LOCK_DEPTH {
        return;
    }
    for (pkg_name, pkg_val) in deps {
        let Some(version) = pkg_val.get("version").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let purl = format_npm_purl(pkg_name, version);
        let hashes = pkg_val
            .get("integrity")
            .and_then(|v| v.as_str())
            .and_then(parse_sri_integrity_hash)
            .into_iter()
            .collect();
        let mut req_names = Vec::new();
        if let Some(reqs) = pkg_val.get("requires").and_then(|v| v.as_object()) {
            req_names.extend(reqs.keys().cloned());
        }
        by_name.entry(pkg_name.clone()).or_default().push(purl.clone());
        pending_deps.push((purl.clone(), req_names));
        state.vendored_components.push(CycloneDxComponent {
            component_type: ComponentType::Library,
            bom_ref: purl.clone(),
            name: pkg_name.clone(),
            version: version.to_string(),
            purl,
            hashes,
            scope: Some("required".to_string()),
            properties: vec![
                CycloneDxProperty {
                    name: "mantle:ecosystem".to_string(),
                    value: "npm".to_string(),
                },
                CycloneDxProperty {
                    name: "mantle:sourceArtifact".to_string(),
                    value: rel_posix.to_string(),
                },
            ],
        });
        if let Some(nested) = pkg_val.get("dependencies").and_then(|v| v.as_object()) {
            collect_npm_v1_dependencies(nested, depth + 1, rel_posix, by_name, pending_deps, state);
        }
    }
}

fn extract_npm_name_from_packages_key(key: &str) -> Option<String> {
    let after = key.rsplit("node_modules/").next()?;
    let trimmed = after.trim_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn format_npm_purl(pkg_name: &str, version: &str) -> String {
    if let Some((scope, name)) = pkg_name.split_once('/')
        && scope.starts_with('@')
    {
        return format!(
            "pkg:npm/%40{}/{}@{}",
            purl_encode_segment(&scope[1..]),
            purl_encode_segment(name),
            purl_encode_segment(version)
        );
    }
    format!("pkg:npm/{}@{}", purl_encode_segment(pkg_name), purl_encode_segment(version))
}

fn parse_sri_integrity_hash(sri: &str) -> Option<CycloneDxHash> {
    // SRI may list multiple whitespace-separated digests; prefer strongest supported digest.
    for token in sri.split_whitespace() {
        let Some((algo_raw, b64)) = token.split_once('-') else {
            continue;
        };
        let alg = match algo_raw.to_ascii_lowercase().as_str() {
            "sha512" => "SHA-512",
            "sha384" => "SHA-384",
            "sha256" => "SHA-256",
            "sha1" => "SHA-1",
            _ => continue,
        };
        if let Ok(decoded) = BASE64_STANDARD.decode(b64.trim()) {
            return Some(CycloneDxHash {
                alg: alg.to_string(),
                content: HEXLOWER.encode(&decoded),
            });
        }
    }
    None
}

fn extract_python_dist_info_component(
    path: &Path,
    rel_posix: &str,
    state: &mut EntryScanState,
) -> Result<(), SbomError> {
    let raw = fs::read_to_string(path).map_err(|err| SbomError::Io {
        path: path.display().to_string(),
        detail: err.to_string(),
    })?;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut license: Option<String> = None;
    let mut requires_dist: BTreeSet<String> = BTreeSet::new();
    let mut current_key: Option<String> = None;
    let mut current_val = String::new();

    let flush = |key: Option<String>,
                 val: &mut String,
                 name: &mut Option<String>,
                 version: &mut Option<String>,
                 license: &mut Option<String>,
                 requires_dist: &mut BTreeSet<String>| {
        if let Some(k) = key {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                if k.eq_ignore_ascii_case("Name") && name.is_none() {
                    *name = Some(trimmed.to_string());
                } else if k.eq_ignore_ascii_case("Version") && version.is_none() {
                    *version = Some(trimmed.to_string());
                } else if (k.eq_ignore_ascii_case("License") || k.eq_ignore_ascii_case("License-Expression"))
                    && license.is_none()
                {
                    *license = Some(trimmed.to_string());
                } else if k.eq_ignore_ascii_case("Requires-Dist")
                    && let Some(req_name) = parse_requires_dist_name(trimmed)
                {
                    requires_dist.insert(normalize_pypi_name(&req_name));
                }
            }
        }
        val.clear();
    };

    for line in raw.lines() {
        if line.is_empty() {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if current_key.is_some() {
                current_val.push(' ');
                current_val.push_str(line.trim());
            }
            continue;
        }
        flush(current_key.take(), &mut current_val, &mut name, &mut version, &mut license, &mut requires_dist);
        if let Some((k, v)) = line.split_once(':') {
            current_key = Some(k.trim().to_string());
            current_val.push_str(v.trim());
        }
    }
    flush(current_key.take(), &mut current_val, &mut name, &mut version, &mut license, &mut requires_dist);

    let (Some(raw_name), Some(ver)) = (name, version) else {
        return Err(SbomError::ManifestParseFailed {
            path: rel_posix.to_string(),
            detail: "Python METADATA missing required Name or Version header".to_string(),
        });
    };

    let norm_name = normalize_pypi_name(&raw_name);
    let purl = format!("pkg:pypi/{}@{}", purl_encode_segment(&norm_name), purl_encode_segment(&ver));
    let mut properties = vec![
        CycloneDxProperty {
            name: "mantle:ecosystem".to_string(),
            value: "pypi".to_string(),
        },
        CycloneDxProperty {
            name: "mantle:sourceArtifact".to_string(),
            value: rel_posix.to_string(),
        },
    ];
    if let Some(lic) = license {
        properties.push(CycloneDxProperty {
            name: "mantle:license".to_string(),
            value: lic,
        });
    }

    if !requires_dist.is_empty() {
        state.pending_pypi_requires.entry(purl.clone()).or_default().extend(requires_dist);
    }

    state.vendored_components.push(CycloneDxComponent {
        component_type: ComponentType::Library,
        bom_ref: purl.clone(),
        name: norm_name,
        version: ver,
        purl,
        hashes: Vec::new(),
        scope: Some("required".to_string()),
        properties,
    });

    Ok(())
}

fn parse_requires_dist_name(spec: &str) -> Option<String> {
    let head = spec.split(';').next()?.trim();
    let end = head
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | '[' | '<' | '>' | '=' | '!' | '~' | ',' | '@'))
        .unwrap_or(head.len());
    let name = head[..end].trim();
    if name.is_empty() { None } else { Some(name.to_string()) }
}

/// Normalizes a Python package name per PEP 503 (lowercase, runs of `[-_.]` collapsed to `-`).
fn normalize_pypi_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_sep && !out.is_empty() {
                out.push('-');
                prev_sep = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        }
    }
    out.trim_end_matches('-').to_string()
}

// ---------------------------------------------------------------------------
// PURL formatting, name/version parsing, deterministic UUIDv5 & NAR hashing
// ---------------------------------------------------------------------------

fn format_mantle_purl(name: &str, version: &str, blake3_hex: Option<&str>, store_hash: Option<&str>) -> String {
    let encoded_name = purl_encode_segment(name);
    let encoded_ver = purl_encode_segment(version);
    if let Some(b3) = blake3_hex {
        format!("pkg:mantle/{encoded_name}@{encoded_ver}?blake3={b3}")
    } else if let Some(sh) = store_hash {
        format!("pkg:mantle/{encoded_name}@{encoded_ver}?store_hash={sh}")
    } else {
        format!("pkg:mantle/{encoded_name}@{encoded_ver}")
    }
}

fn purl_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            out.push(hex_upper_nibble(hi));
            out.push(hex_upper_nibble(lo));
        }
    }
    out
}

const fn hex_upper_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

/// Splits a Nix/Mantle store package suffix (`<name>-<version>`) into `(name, version)`
/// following Nix's `parseDrvName` rule: split at the first `'-'` immediately followed by
/// an ASCII digit. Falls back to `(raw, "0.0.0")` when no version segment exists.
pub fn split_package_name_version(pkg_suffix: &str) -> (String, String) {
    let bytes = pkg_suffix.as_bytes();
    for i in 1..bytes.len().saturating_sub(1) {
        if bytes[i] == b'-' && bytes[i + 1].is_ascii_digit() {
            return (pkg_suffix[..i].to_string(), pkg_suffix[i + 1..].to_string());
        }
    }
    (pkg_suffix.to_string(), "0.0.0".to_string())
}

/// Derives a deterministic RFC 4122 UUIDv5-formatted URN (`urn:uuid:...`) from a 32-byte BLAKE3
/// digest.
fn deterministic_urn_uuid(blake3_bytes: &[u8; 32]) -> String {
    let mut u = [0u8; 16];
    u.copy_from_slice(&blake3_bytes[..16]);
    u[6] = (u[6] & 0x0f) | 0x50; // version 5
    u[8] = (u[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
    )
}

struct ObservedNarDigests {
    nar_size: u64,
    blake3: [u8; 32],
    sha256: [u8; 32],
}

fn observe_nar_blake3_and_sha256(path: &Path) -> Result<ObservedNarDigests, SbomError> {
    let blake3_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Blake3, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| SbomError::NarHashFailed(err.to_string()))?;
    let sha256_obs =
        observe_path(path, FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::Disabled, MAX_INGEST_NAR_BYTES))
            .map_err(|err| SbomError::NarHashFailed(err.to_string()))?;
    let NixHash::Blake3(blake3) = blake3_obs.digest else {
        return Err(SbomError::NarHashFailed("expected BLAKE3 NAR digest".to_string()));
    };
    let NixHash::Sha256(sha256) = sha256_obs.digest else {
        return Err(SbomError::NarHashFailed("expected SHA-256 NAR digest".to_string()));
    };
    assert_eq!(blake3_obs.nar_size, sha256_obs.nar_size);
    Ok(ObservedNarDigests {
        nar_size: blake3_obs.nar_size,
        blake3,
        sha256,
    })
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        path.to_path_buf()
    } else {
        PathBuf::from(trimmed)
    }
}

fn validate_entry_path(entry_path: &Path) -> Result<fs::Metadata, SbomError> {
    if entry_path.as_os_str().is_empty() {
        return Err(SbomError::InvalidEntryPath("entry path must not be empty".to_string()));
    }
    for comp in entry_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(SbomError::InvalidEntryPath(format!(
                "entry path must not contain '..': {}",
                entry_path.display()
            )));
        }
    }
    let meta = fs::symlink_metadata(entry_path)
        .map_err(|err| SbomError::InvalidEntryPath(format!("cannot stat '{}': {err}", entry_path.display())))?;
    if !meta.is_dir() && !meta.is_file() {
        return Err(SbomError::InvalidEntryPath(format!(
            "entry path '{}' must be a directory or regular file",
            entry_path.display()
        )));
    }
    Ok(meta)
}

fn parse_store_basename(entry_path: &Path) -> Result<(String, String), SbomError> {
    let basename = entry_path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        SbomError::InvalidStoreEntryName(format!("entry path '{}' has no valid UTF-8 basename", entry_path.display()))
    })?;
    let Some((hash_part, name_part)) = basename.split_once('-') else {
        return Err(SbomError::InvalidStoreEntryName(format!(
            "store entry basename '{basename}' must match <32-char-hash>-<name>"
        )));
    };
    if hash_part.len() != STORE_HASH_CHARS || !hash_part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(SbomError::InvalidStoreEntryName(format!(
            "store entry basename '{basename}' must start with a 32-char lowercase alphanumeric hash"
        )));
    }
    validate_nix_store_name(name_part).map_err(|err| SbomError::InvalidStoreEntryName(err.to_string()))?;
    Ok((basename.to_string(), name_part.to_string()))
}

fn path_to_posix_string(rel_path: &Path) -> Result<String, SbomError> {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    SbomError::InvalidTreeStructure(format!("non-UTF-8 component in {}", rel_path.display()))
                })?;
                parts.push(text);
            }
            _ => {
                return Err(SbomError::InvalidTreeStructure(format!(
                    "non-normalized relative path {}",
                    rel_path.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(SbomError::InvalidTreeStructure("empty relative path".to_string()));
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_cyclonedx_1_6_with_purl_blake3_sha256_store_refs_and_vendored_ecosystems() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        // Create a referenced store library entry on disk.
        let ssl_entry = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-openssl-3.0.15");
        fs::create_dir_all(ssl_entry.join("lib")).expect("mkdir ssl lib");
        fs::write(ssl_entry.join("lib/libssl.so.3"), b"openssl-lib-bytes").expect("write libssl");

        // Create the root application store entry with Cargo.lock, package-lock.json, and Python dist-info.
        let app_entry = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-mantle-demo-1.4.2");
        fs::create_dir_all(app_entry.join("bin")).expect("mkdir bin");
        fs::create_dir_all(app_entry.join("share/cargo")).expect("mkdir cargo");
        fs::create_dir_all(app_entry.join("share/web")).expect("mkdir web");
        fs::create_dir_all(app_entry.join("lib/python3.12/site-packages/requests-2.32.3.dist-info"))
            .expect("mkdir requests dist-info");
        fs::create_dir_all(app_entry.join("lib/python3.12/site-packages/urllib3-2.2.3.dist-info"))
            .expect("mkdir urllib3 dist-info");

        // Wrapper referencing the openssl store entry.
        fs::write(
            app_entry.join("bin/mantle-demo"),
            format!("#!/bin/sh\nexport LD_LIBRARY_PATH={}/lib\n", ssl_entry.display()),
        )
        .expect("write bin");

        // Embedded Cargo.lock
        let cargo_lock = r#"
version = 3

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c8e3592472072e6e22e0a54d5904d9febf8508f65fb8552499a1abc7d1078c3a"
dependencies = [
 "serde_derive",
]

[[package]]
name = "serde_derive"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "243902eda00fad750862fc144cea25caca5e20d615af0a81bee94ca738f1df1f"
"#;
        fs::write(app_entry.join("share/cargo/Cargo.lock"), cargo_lock).expect("write Cargo.lock");

        // Embedded package-lock.json (v3 with scoped @types/node and sha256 SRI)
        let sha256_b64 = BASE64_STANDARD.encode([0xab_u8; 32]);
        let npm_lock = format!(
            r#"{{
  "name": "demo-ui",
  "lockfileVersion": 3,
  "packages": {{
    "": {{ "name": "demo-ui", "version": "1.0.0" }},
    "node_modules/chalk": {{
      "version": "5.3.0",
      "integrity": "sha256-{sha256_b64}",
      "dependencies": {{ "@types/node": "^22.0.0" }}
    }},
    "node_modules/@types/node": {{
      "version": "22.5.0"
    }}
  }}
}}"#
        );
        fs::write(app_entry.join("share/web/package-lock.json"), npm_lock).expect("write package-lock.json");

        // Embedded Python *.dist-info/METADATA
        let requests_meta = "\
Metadata-Version: 2.1
Name: Requests
Version: 2.32.3
License: Apache-2.0
Requires-Dist: urllib3 (<3,>=1.21.1)
Requires-Dist: certifi (>=2017.4.17); python_version >= \"3.8\"

HTTP for Humans.
";
        let urllib3_meta = "\
Metadata-Version: 2.1
Name: urllib3
Version: 2.2.3
License: MIT
";
        fs::write(app_entry.join("lib/python3.12/site-packages/requests-2.32.3.dist-info/METADATA"), requests_meta)
            .expect("write requests METADATA");
        fs::write(app_entry.join("lib/python3.12/site-packages/urllib3-2.2.3.dist-info/METADATA"), urllib3_meta)
            .expect("write urllib3 METADATA");

        let req = SbomGenerationRequest::new(&app_entry);
        let bom = generate_store_entry_sbom(&req).expect("generate_store_entry_sbom");

        // 1. Validate CycloneDX 1.6 top-level envelope & schema fields.
        assert_eq!(bom.bom_format, "CycloneDX");
        assert_eq!(bom.spec_version, "1.6");
        assert_eq!(bom.version, 1);
        assert!(bom.serial_number.starts_with("urn:uuid:"));
        assert_eq!(bom.serial_number.len(), "urn:uuid:00000000-0000-0000-0000-000000000000".len());

        // 2. Validate root component classification, PURL, and BLAKE3 + SHA-256 hashes.
        let root = &bom.metadata.component;
        assert_eq!(root.component_type, ComponentType::Application);
        assert_eq!(root.name, "mantle-demo");
        assert_eq!(root.version, "1.4.2");
        let b3 = root.hashes.iter().find(|h| h.alg == "BLAKE3").expect("root BLAKE3 hash");
        let s256 = root.hashes.iter().find(|h| h.alg == "SHA-256").expect("root SHA-256 hash");
        assert_eq!(b3.content.len(), 64);
        assert_eq!(s256.content.len(), 64);
        assert_eq!(root.purl, format!("pkg:mantle/mantle-demo@1.4.2?blake3={}", b3.content));

        // 3. Validate direct store reference (openssl-3.0.15) classified as Library with BLAKE3 PURL.
        let ssl_comp = bom
            .components
            .iter()
            .find(|c| c.name == "openssl" && c.version == "3.0.15")
            .expect("openssl direct store ref");
        assert_eq!(ssl_comp.component_type, ComponentType::Library);
        assert!(ssl_comp.purl.starts_with("pkg:mantle/openssl@3.0.15?blake3="));
        assert_eq!(ssl_comp.hashes.len(), 2);

        // 4. Validate Cargo.lock sub-components + inter-crate dependency edge.
        let serde_comp =
            bom.components.iter().find(|c| c.purl == "pkg:cargo/serde@1.0.210").expect("serde cargo component");
        assert_eq!(serde_comp.hashes.len(), 1);
        assert_eq!(serde_comp.hashes[0].alg, "SHA-256");
        let serde_dep =
            bom.dependencies.iter().find(|d| d.bom_ref == "pkg:cargo/serde@1.0.210").expect("serde dep node");
        assert_eq!(serde_dep.depends_on, vec!["pkg:cargo/serde_derive@1.0.210".to_string()]);

        // 5. Validate package-lock.json sub-components (scoped npm PURL + SRI SHA-256 decode + edge).
        let chalk_comp = bom.components.iter().find(|c| c.purl == "pkg:npm/chalk@5.3.0").expect("chalk npm component");
        assert_eq!(chalk_comp.hashes.len(), 1);
        assert_eq!(chalk_comp.hashes[0].alg, "SHA-256");
        assert_eq!(chalk_comp.hashes[0].content, "ab".repeat(32));
        assert!(bom.components.iter().any(|c| c.purl == "pkg:npm/%40types/node@22.5.0"));
        let chalk_dep = bom.dependencies.iter().find(|d| d.bom_ref == "pkg:npm/chalk@5.3.0").expect("chalk dep node");
        assert_eq!(chalk_dep.depends_on, vec!["pkg:npm/%40types/node@22.5.0".to_string()]);

        // 6. Validate Python dist-info sub-components (PEP 503 normalization + Requires-Dist edge).
        assert!(bom.components.iter().any(|c| c.purl == "pkg:pypi/requests@2.32.3"));
        assert!(bom.components.iter().any(|c| c.purl == "pkg:pypi/urllib3@2.2.3"));
        let req_dep = bom
            .dependencies
            .iter()
            .find(|d| d.bom_ref == "pkg:pypi/requests@2.32.3")
            .expect("requests dep node");
        assert_eq!(req_dep.depends_on, vec!["pkg:pypi/urllib3@2.2.3".to_string()]);

        // 7. Validate JSON round-trip and exact CycloneDX 1.6 camelCase keys.
        let json_str = bom.to_json_pretty().expect("to_json_pretty");
        let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid JSON");
        assert_eq!(parsed["bomFormat"], "CycloneDX");
        assert_eq!(parsed["specVersion"], "1.6");
        assert!(parsed["metadata"]["component"]["bom-ref"].is_string());

        // 8. Bit-for-bit determinism across repeated invocations.
        let bom2 = generate_store_entry_sbom(&req).expect("second generate");
        assert_eq!(bom.to_json_pretty().expect("j1"), bom2.to_json_pretty().expect("j2"));
    }

    #[test]
    fn classifies_application_library_firmware_and_data_entries_accurately() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        fs::create_dir_all(&store).expect("mkdir store");

        let app_dir = store.join("11111111111111111111111111111111-curl-8.10.0");
        fs::create_dir_all(app_dir.join("bin")).expect("mkdir");
        fs::create_dir_all(app_dir.join("lib")).expect("mkdir");
        fs::write(app_dir.join("bin/curl"), b"bin").expect("write");
        fs::write(app_dir.join("lib/libcurl.so.4"), b"lib").expect("write");

        let lib_dir = store.join("22222222222222222222222222222222-zlib-1.3.1");
        fs::create_dir_all(lib_dir.join("lib")).expect("mkdir");
        fs::write(lib_dir.join("lib/libz.so.1"), b"lib").expect("write");

        let fw_dir = store.join("33333333333333333333333333333333-linux-firmware-20250101");
        fs::create_dir_all(fw_dir.join("lib/firmware/iwlwifi")).expect("mkdir");
        fs::write(fw_dir.join("lib/firmware/iwlwifi/iwlwifi-ty.ucode"), b"fw").expect("write");

        let data_dir = store.join("44444444444444444444444444444444-tzdata-2025a");
        fs::create_dir_all(data_dir.join("share/zoneinfo")).expect("mkdir");
        fs::write(data_dir.join("share/zoneinfo/UTC"), b"TZif2").expect("write");

        let cases = [
            (&app_dir, ComponentType::Application),
            (&lib_dir, ComponentType::Library),
            (&fw_dir, ComponentType::Firmware),
            (&data_dir, ComponentType::Data),
        ];
        for (path, expected) in cases {
            let bom = generate_store_entry_sbom(&SbomGenerationRequest::new(path)).expect("sbom");
            assert_eq!(bom.metadata.component.component_type, expected, "wrong classification for {}", path.display());
        }
    }

    #[test]
    fn scans_offline_missing_store_references_gracefully_and_excludes_self() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let entry = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-wrapper-0.1.0");
        fs::create_dir_all(entry.join("bin")).expect("mkdir");

        // Contains both a self-reference and an unmaterialized /mantle/store reference.
        let script = format!(
            "#!/bin/sh\nSELF={}\nDEP=/mantle/store/ffff9999ffff9999ffff9999ffff9999-glibc-2.40/lib/libc.so.6\n",
            entry.display()
        );
        fs::write(entry.join("bin/run"), script).expect("write");

        let bom = generate_store_entry_sbom(&SbomGenerationRequest::new(&entry)).expect("sbom");
        assert_eq!(bom.components.len(), 1);
        assert_eq!(bom.components[0].name, "glibc");
        assert_eq!(bom.components[0].version, "2.40");
        assert_eq!(bom.components[0].purl, "pkg:mantle/glibc@2.40?store_hash=ffff9999ffff9999ffff9999ffff9999");
        let root_deps = bom
            .dependencies
            .iter()
            .find(|d| d.bom_ref == bom.metadata.component.bom_ref)
            .expect("root dep node");
        assert_eq!(root_deps.depends_on, vec![bom.components[0].bom_ref.clone()]);
    }

    #[test]
    fn splits_package_name_version_and_normalizes_pypi_names() {
        assert_eq!(split_package_name_version("openssl-3.0.15"), ("openssl".to_string(), "3.0.15".to_string()));
        assert_eq!(
            split_package_name_version("my-cool-app-2.1.0-rc1"),
            ("my-cool-app".to_string(), "2.1.0-rc1".to_string())
        );
        assert_eq!(split_package_name_version("no-version-tool"), ("no-version-tool".to_string(), "0.0.0".to_string()));
        assert_eq!(normalize_pypi_name("Typing_Extensions"), "typing-extensions");
        assert_eq!(normalize_pypi_name("zope..interface"), "zope-interface");
    }

    #[test]
    fn fails_closed_on_invalid_store_basename_or_malformed_cargo_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bad_name = tmp.path().join("not-a-store-entry");
        fs::create_dir_all(&bad_name).expect("mkdir");
        let err = generate_store_entry_sbom(&SbomGenerationRequest::new(&bad_name)).expect_err("must reject");
        assert!(matches!(err, SbomError::InvalidStoreEntryName(_)));

        let bad_lock_entry = tmp.path().join("aaaa1111aaaa1111aaaa1111aaaa1111-broken-1.0");
        fs::create_dir_all(&bad_lock_entry).expect("mkdir");
        fs::write(bad_lock_entry.join("Cargo.lock"), "[[package]\nnot valid toml").expect("write");
        let err = generate_store_entry_sbom(&SbomGenerationRequest::new(&bad_lock_entry)).expect_err("must reject");
        assert!(matches!(err, SbomError::ManifestParseFailed { .. }));
    }

    #[test]
    fn extracts_npm_v1_lockfile_python_egg_info_and_symlink_store_refs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let dep_entry = store.join("bbbb2222bbbb2222bbbb2222bbbb2222-libfoo-1.2");
        fs::create_dir_all(dep_entry.join("lib")).expect("mkdir dep");
        fs::write(dep_entry.join("lib/libfoo.so.1"), b"libfoo").expect("write dep");

        let entry = store.join("aaaa1111aaaa1111aaaa1111aaaa1111-polyglot-2.0");
        fs::create_dir_all(entry.join("lib")).expect("mkdir lib");
        fs::create_dir_all(entry.join("lib/python3.12/site-packages/demo.egg-info")).expect("mkdir egg-info");
        fs::create_dir_all(entry.join("share/node")).expect("mkdir node");

        #[cfg(unix)]
        std::os::unix::fs::symlink(dep_entry.join("lib/libfoo.so.1"), entry.join("lib/libfoo.so.1")).expect("symlink");

        let sha512_b64 = BASE64_STANDARD.encode([0x42_u8; 64]);
        let npm_v1 = format!(
            r#"{{
  "name": "legacy-app",
  "lockfileVersion": 1,
  "dependencies": {{
    "express": {{
      "version": "4.19.2",
      "integrity": "sha512-{sha512_b64}",
      "requires": {{ "cookie": "0.6.0" }},
      "dependencies": {{
        "cookie": {{ "version": "0.6.0" }}
      }}
    }}
  }}
}}"#
        );
        fs::write(entry.join("share/node/package-lock.json"), npm_v1).expect("write v1 lock");
        fs::write(
            entry.join("lib/python3.12/site-packages/demo.egg-info/PKG-INFO"),
            "Metadata-Version: 1.2\nName: Demo_Egg\nVersion: 0.9.1\n",
        )
        .expect("write PKG-INFO");

        let bom = generate_store_entry_sbom(&SbomGenerationRequest::new(&entry)).expect("sbom");
        assert_eq!(bom.metadata.component.component_type, ComponentType::Library);

        let express = bom.components.iter().find(|c| c.purl == "pkg:npm/express@4.19.2").expect("express v1");
        assert_eq!(express.hashes.len(), 1);
        assert_eq!(express.hashes[0].alg, "SHA-512");
        assert_eq!(express.hashes[0].content, "42".repeat(64));
        assert!(bom.components.iter().any(|c| c.purl == "pkg:npm/cookie@0.6.0"));
        assert!(bom.components.iter().any(|c| c.purl == "pkg:pypi/demo-egg@0.9.1"));

        #[cfg(unix)]
        assert!(
            bom.components.iter().any(|c| c.name == "libfoo"
                && c.version == "1.2"
                && c.purl.starts_with("pkg:mantle/libfoo@1.2?blake3=")),
            "expected symlink-discovered libfoo store reference"
        );
    }

    #[test]
    fn respects_explicit_name_version_and_timestamp_overrides_with_compact_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let entry = tmp.path().join("aaaa1111aaaa1111aaaa1111aaaa1111-rawdata");
        fs::create_dir_all(entry.join("share")).expect("mkdir");
        fs::write(entry.join("share/info.txt"), b"hello").expect("write");

        let mut req = SbomGenerationRequest::new(&entry);
        req.package_name = Some("custom-pkg".to_string());
        req.package_version = Some("9.8.7".to_string());
        req.timestamp_rfc3339 = Some("2026-12-31T00:00:00Z".to_string());

        let bom = generate_store_entry_sbom(&req).expect("sbom");
        assert_eq!(bom.metadata.timestamp.as_deref(), Some("2026-12-31T00:00:00Z"));
        assert_eq!(bom.metadata.component.name, "custom-pkg");
        assert_eq!(bom.metadata.component.version, "9.8.7");
        assert_eq!(bom.metadata.component.component_type, ComponentType::Data);
        assert!(bom.metadata.component.purl.starts_with("pkg:mantle/custom-pkg@9.8.7?blake3="));

        let compact = bom.to_json_compact().expect("compact");
        let roundtrip: CycloneDxBom = serde_json::from_str(&compact).expect("roundtrip");
        assert_eq!(roundtrip, bom);
    }
}
