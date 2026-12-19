//! Sharded Semver Multi-Version Catalog, Sub-5 ms Search/Impact Analysis, and
//! `nixpkgs` `pkgs/by-name` -> Typed Nickel Contract Importer for `mantlepkgs`.
//!
//! Partitions package metadata into compact BLAKE3-addressed per-domain shards
//! so clients fetch only the domain shards they need rather than a monolithic
//! repository checkout.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Current schema version for serialized sharded catalog manifests and shards.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Domain-separation prefix for catalog shard BLAKE3 digests.
const SHARD_DIGEST_DOMAIN: &str = "mantlepkgs.catalog-shard.v1";

/// Domain-separation prefix for root index BLAKE3 digests.
const INDEX_DIGEST_DOMAIN: &str = "mantlepkgs.catalog-index.v1";

/// Error type for catalog indexing, sharding, semver resolution, and Nix import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// Underlying filesystem I/O failure.
    Io { path: PathBuf, detail: String },
    /// JSON serialization or deserialization failure.
    Codec { context: String, detail: String },
    /// Domain shard was not present in the sharded index manifest.
    ShardNotFound { domain: String },
    /// Loaded shard bytes did not match the manifest BLAKE3 digest.
    ShardDigestMismatch {
        domain: String,
        expected: String,
        actual: String,
    },
    /// Invalid semantic version string.
    InvalidSemver { input: String, reason: String },
    /// Invalid package specification or version constraint.
    InvalidSpec { spec: String, reason: String },
    /// Package name was not found in the catalog.
    PackageNotFound { name: String },
    /// Package exists in the catalog, but no version satisfies the constraint.
    NoMatchingVersion { name: String, constraint: String },
    /// Failed to parse a `nixpkgs` `pkgs/by-name` Nix expression.
    NixImportError { attr: String, reason: String },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, detail } => write!(f, "catalog I/O error at {}: {detail}", path.display()),
            Self::Codec { context, detail } => write!(f, "catalog codec error ({context}): {detail}"),
            Self::ShardNotFound { domain } => write!(f, "catalog domain shard not found: {domain}"),
            Self::ShardDigestMismatch {
                domain,
                expected,
                actual,
            } => write!(
                f,
                "catalog shard '{domain}' digest mismatch: expected {expected}, got {actual}"
            ),
            Self::InvalidSemver { input, reason } => {
                write!(f, "invalid semver '{input}': {reason}")
            }
            Self::InvalidSpec { spec, reason } => {
                write!(f, "invalid package spec '{spec}': {reason}")
            }
            Self::PackageNotFound { name } => write!(f, "package not found in catalog: {name}"),
            Self::NoMatchingVersion { name, constraint } => {
                write!(f, "no version of '{name}' matches constraint '{constraint}'")
            }
            Self::NixImportError { attr, reason } => {
                write!(f, "failed to import nixpkgs attr '{attr}': {reason}")
            }
        }
    }
}

impl std::error::Error for CatalogError {}

/// Severity classification for a CVE security advisory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CveSeverity {
    Low,
    Medium,
    High,
    Critical,
}

/// Security advisory attached to a catalog package entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CveAdvisory {
    pub id: String,
    pub severity: CveSeverity,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_in: Option<String>,
}

/// Origin tier for a package in `mantlepkgs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum PackageSourceTier {
    /// First-class native `mantlepkgs` Nickel package contract.
    NativeMantlepkgs,
    /// Transparent fallback bridged from `nixpkgs`.
    NixpkgsFallback { attr: String },
}

/// Single versioned package record in the `mantlepkgs` sharded catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPackageEntry {
    pub name: String,
    pub version: String,
    pub domain: String,
    pub description: String,
    pub license: String,
    pub closure_bytes: u64,
    pub deps: Vec<String>,
    pub cves: Vec<CveAdvisory>,
    pub source_tier: PackageSourceTier,
    pub abi_cutoff_enabled: bool,
}

impl CatalogPackageEntry {
    /// Parses the entry's semantic version (`major.minor.patch`).
    pub fn parsed_version(&self) -> Result<SemverVersion, CatalogError> {
        SemverVersion::parse(&self.version)
    }
}

/// Strict `major.minor.patch` semantic version with total ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SemverVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemverVersion {
    /// Creates a new `SemverVersion`.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parses a strict `major.minor.patch` semver string (ignoring optional leading `v`).
    pub fn parse(input: &str) -> Result<Self, CatalogError> {
        let trimmed = input.trim();
        let raw = trimmed.strip_prefix('v').unwrap_or(trimmed);
        // Strip optional build metadata (`+...`) if present.
        let core = raw.split('+').next().unwrap_or(raw);
        let mut parts = core.split('.');
        let major_str = parts.next().ok_or_else(|| CatalogError::InvalidSemver {
            input: input.to_string(),
            reason: "missing major version".to_string(),
        })?;
        let minor_str = parts.next().ok_or_else(|| CatalogError::InvalidSemver {
            input: input.to_string(),
            reason: "missing minor version".to_string(),
        })?;
        let patch_str = parts.next().ok_or_else(|| CatalogError::InvalidSemver {
            input: input.to_string(),
            reason: "missing patch version".to_string(),
        })?;
        if parts.next().is_some() {
            return Err(CatalogError::InvalidSemver {
                input: input.to_string(),
                reason: "expected exactly major.minor.patch".to_string(),
            });
        }
        let major = parse_u64_component(major_str, input)?;
        let minor = parse_u64_component(minor_str, input)?;
        let patch = parse_u64_component(patch_str, input)?;
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for SemverVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for SemverVersion {
    type Err = CatalogError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn parse_u64_component(component: &str, full_input: &str) -> Result<u64, CatalogError> {
    if component.is_empty() || !component.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CatalogError::InvalidSemver {
            input: full_input.to_string(),
            reason: format!("non-numeric version component '{component}'"),
        });
    }
    component.parse::<u64>().map_err(|_| CatalogError::InvalidSemver {
        input: full_input.to_string(),
        reason: format!("version component overflow '{component}'"),
    })
}

/// Parsed partial version used in semver constraints (`17`, `3.13`, `1.2.3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PartialVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
}

impl PartialVersion {
    fn parse(raw: &str, spec: &str) -> Result<Self, CatalogError> {
        let trimmed = raw.trim();
        let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
        if trimmed.is_empty() {
            return Err(CatalogError::InvalidSpec {
                spec: spec.to_string(),
                reason: "empty version in comparator".to_string(),
            });
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(CatalogError::InvalidSpec {
                spec: spec.to_string(),
                reason: format!("invalid version '{raw}'"),
            });
        }
        let major = parse_u64_component(parts[0], spec).map_err(|e| CatalogError::InvalidSpec {
            spec: spec.to_string(),
            reason: e.to_string(),
        })?;
        let minor = if parts.len() >= 2 {
            Some(parse_u64_component(parts[1], spec).map_err(|e| CatalogError::InvalidSpec {
                spec: spec.to_string(),
                reason: e.to_string(),
            })?)
        } else {
            None
        };
        let patch = if parts.len() == 3 {
            Some(parse_u64_component(parts[2], spec).map_err(|e| CatalogError::InvalidSpec {
                spec: spec.to_string(),
                reason: e.to_string(),
            })?)
        } else {
            None
        };
        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    fn lower_bound(self) -> SemverVersion {
        SemverVersion::new(self.major, self.minor.unwrap_or(0), self.patch.unwrap_or(0))
    }
}

/// Individual semver comparator predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemverComparator {
    Exact(SemverVersion),
    Greater(SemverVersion),
    GreaterEq(SemverVersion),
    Less(SemverVersion),
    LessEq(SemverVersion),
    Range {
        min_inclusive: SemverVersion,
        max_exclusive: SemverVersion,
    },
}

impl SemverComparator {
    fn matches(self, version: SemverVersion) -> bool {
        match self {
            Self::Exact(target) => version == target,
            Self::Greater(target) => version > target,
            Self::GreaterEq(target) => version >= target,
            Self::Less(target) => version < target,
            Self::LessEq(target) => version <= target,
            Self::Range {
                min_inclusive,
                max_exclusive,
            } => version >= min_inclusive && version < max_exclusive,
        }
    }
}

/// Conjunction of semver comparators (empty means any valid semver matches).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemverConstraint {
    raw: String,
    comparators: Vec<SemverComparator>,
}

impl SemverConstraint {
    /// Parses a semver constraint string such as `1.2.3`, `^3.13`, `~1.4`,
    /// `>=3.0,<3.5`, or major shorthand `17`.
    pub fn parse(constraint: &str, full_spec: &str) -> Result<Self, CatalogError> {
        let trimmed = constraint.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return Ok(Self {
                raw: "*".to_string(),
                comparators: Vec::new(),
            });
        }

        let mut comparators = Vec::new();
        for clause in trimmed.split(',') {
            let clause = clause.trim();
            if clause.is_empty() {
                return Err(CatalogError::InvalidSpec {
                    spec: full_spec.to_string(),
                    reason: "empty comparator clause".to_string(),
                });
            }
            comparators.push(parse_comparator(clause, full_spec)?);
        }

        Ok(Self {
            raw: trimmed.to_string(),
            comparators,
        })
    }

    /// Returns `true` if `version` satisfies all comparators in this constraint.
    pub fn matches(&self, version: SemverVersion) -> bool {
        self.comparators.iter().all(|cmp| cmp.matches(version))
    }

    /// Returns the raw constraint text.
    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

fn parse_comparator(clause: &str, full_spec: &str) -> Result<SemverComparator, CatalogError> {
    if let Some(rest) = clause.strip_prefix(">=") {
        let v = PartialVersion::parse(rest, full_spec)?.lower_bound();
        return Ok(SemverComparator::GreaterEq(v));
    }
    if let Some(rest) = clause.strip_prefix("<=") {
        let partial = PartialVersion::parse(rest, full_spec)?;
        return Ok(match (partial.minor, partial.patch) {
            (Some(minor), Some(patch)) => {
                SemverComparator::LessEq(SemverVersion::new(partial.major, minor, patch))
            }
            (Some(minor), None) => SemverComparator::Less(SemverVersion::new(
                partial.major,
                minor.saturating_add(1),
                0,
            )),
            (None, _) => SemverComparator::Less(SemverVersion::new(
                partial.major.saturating_add(1),
                0,
                0,
            )),
        });
    }
    if let Some(rest) = clause.strip_prefix('>') {
        let v = PartialVersion::parse(rest, full_spec)?.lower_bound();
        return Ok(SemverComparator::Greater(v));
    }
    if let Some(rest) = clause.strip_prefix('<') {
        let v = PartialVersion::parse(rest, full_spec)?.lower_bound();
        return Ok(SemverComparator::Less(v));
    }
    if let Some(rest) = clause.strip_prefix('^') {
        let partial = PartialVersion::parse(rest, full_spec)?;
        let min_inclusive = partial.lower_bound();
        let max_exclusive = if partial.major > 0 {
            SemverVersion::new(partial.major.saturating_add(1), 0, 0)
        } else if let Some(minor) = partial.minor {
            if minor > 0 {
                SemverVersion::new(0, minor.saturating_add(1), 0)
            } else if let Some(patch) = partial.patch {
                SemverVersion::new(0, 0, patch.saturating_add(1))
            } else {
                SemverVersion::new(0, 1, 0)
            }
        } else {
            SemverVersion::new(1, 0, 0)
        };
        return Ok(SemverComparator::Range {
            min_inclusive,
            max_exclusive,
        });
    }
    if let Some(rest) = clause.strip_prefix('~') {
        let partial = PartialVersion::parse(rest, full_spec)?;
        let min_inclusive = partial.lower_bound();
        let max_exclusive = match partial.minor {
            Some(minor) => SemverVersion::new(partial.major, minor.saturating_add(1), 0),
            None => SemverVersion::new(partial.major.saturating_add(1), 0, 0),
        };
        return Ok(SemverComparator::Range {
            min_inclusive,
            max_exclusive,
        });
    }
    if let Some(rest) = clause.strip_prefix('=') {
        let partial = PartialVersion::parse(rest, full_spec)?;
        return Ok(match (partial.minor, partial.patch) {
            (Some(minor), Some(patch)) => {
                SemverComparator::Exact(SemverVersion::new(partial.major, minor, patch))
            }
            (Some(minor), None) => SemverComparator::Range {
                min_inclusive: SemverVersion::new(partial.major, minor, 0),
                max_exclusive: SemverVersion::new(partial.major, minor.saturating_add(1), 0),
            },
            (None, _) => SemverComparator::Range {
                min_inclusive: SemverVersion::new(partial.major, 0, 0),
                max_exclusive: SemverVersion::new(partial.major.saturating_add(1), 0, 0),
            },
        });
    }

    // Bare version: `1.2.3` is exact, `17.2` is minor shorthand, `17` is major shorthand.
    let partial = PartialVersion::parse(clause, full_spec)?;
    Ok(match (partial.minor, partial.patch) {
        (Some(minor), Some(patch)) => {
            SemverComparator::Exact(SemverVersion::new(partial.major, minor, patch))
        }
        (Some(minor), None) => SemverComparator::Range {
            min_inclusive: SemverVersion::new(partial.major, minor, 0),
            max_exclusive: SemverVersion::new(partial.major, minor.saturating_add(1), 0),
        },
        (None, _) => SemverComparator::Range {
            min_inclusive: SemverVersion::new(partial.major, 0, 0),
            max_exclusive: SemverVersion::new(partial.major.saturating_add(1), 0, 0),
        },
    })
}

/// Content-addressed domain shard stored on disk or fetched over the network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainShard {
    pub domain: String,
    pub shard_blake3: String,
    pub entries: Vec<CatalogPackageEntry>,
}

/// Compact manifest descriptor for a single domain shard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardDescriptor {
    pub domain: String,
    pub file_name: String,
    pub shard_blake3: String,
    pub package_count: usize,
    pub byte_len: u64,
}

/// On-disk root manifest for a sharded `mantlepkgs` catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ShardedIndexManifest {
    schema_version: u32,
    index_blake3: String,
    shards: BTreeMap<String, ShardDescriptor>,
}

/// In-memory + manifest representation of the sharded `mantlepkgs` catalog.
///
/// Maintains pre-lowercased search keys and a sorted name lookup map so
/// `search_catalog` completes in sub-millisecond time even across 10,000+ entries.
#[derive(Debug, Clone)]
pub struct MantlepkgsShardedIndex {
    pub schema_version: u32,
    pub index_blake3: String,
    pub shards: BTreeMap<String, ShardDescriptor>,
    entries: Vec<CatalogPackageEntry>,
    /// Lowercased package name -> indices into `entries`.
    name_index: BTreeMap<String, Vec<usize>>,
    /// Pre-lowercased `(name, description)` parallel to `entries` for zero-alloc scans.
    lower_cache: Vec<(String, String)>,
}

impl MantlepkgsShardedIndex {
    /// Builds an in-memory sharded index from a list of package entries.
    pub fn from_entries(mut entries: Vec<CatalogPackageEntry>) -> Self {
        entries.sort_by(|a, b| {
            a.domain
                .cmp(&b.domain)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.version.cmp(&b.version))
        });

        let mut by_domain: BTreeMap<String, Vec<&CatalogPackageEntry>> = BTreeMap::new();
        for entry in &entries {
            by_domain
                .entry(entry.domain.clone())
                .or_default()
                .push(entry);
        }

        let mut shards = BTreeMap::new();
        for (domain, domain_entries) in by_domain {
            let owned_entries: Vec<CatalogPackageEntry> =
                domain_entries.into_iter().cloned().collect();
            let payload_bytes = serde_json::to_vec(&owned_entries).unwrap_or_default();
            let shard_blake3 = compute_domain_digest(SHARD_DIGEST_DOMAIN, &domain, &payload_bytes);
            let file_name = shard_file_name(&domain, &shard_blake3);
            shards.insert(
                domain.clone(),
                ShardDescriptor {
                    domain,
                    file_name,
                    shard_blake3,
                    package_count: owned_entries.len(),
                    byte_len: payload_bytes.len() as u64,
                },
            );
        }

        let index_blake3 = compute_index_digest(&shards);
        let mut index = Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            index_blake3,
            shards,
            entries,
            name_index: BTreeMap::new(),
            lower_cache: Vec::new(),
        };
        index.rebuild_search_structures();
        index
    }

    /// Returns all currently loaded catalog entries.
    pub fn entries(&self) -> &[CatalogPackageEntry] {
        &self.entries
    }

    /// Merges a loaded `DomainShard` into this index's in-memory view.
    pub fn merge_shard(&mut self, shard: DomainShard) {
        self.entries.retain(|e| e.domain != shard.domain);
        self.entries.extend(shard.entries);
        self.rebuild_search_structures();
    }

    fn rebuild_search_structures(&mut self) {
        self.name_index.clear();
        self.lower_cache.clear();
        self.lower_cache.reserve(self.entries.len());
        for (idx, entry) in self.entries.iter().enumerate() {
            let name_lower = entry.name.to_ascii_lowercase();
            let desc_lower = entry.description.to_ascii_lowercase();
            self.name_index
                .entry(name_lower.clone())
                .or_default()
                .push(idx);
            self.lower_cache.push((name_lower, desc_lower));
        }
    }
}

fn compute_domain_digest(domain_tag: &str, label: &str, payload: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain_tag.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&(label.len() as u64).to_le_bytes());
    hasher.update(label.as_bytes());
    hasher.update(&(payload.len() as u64).to_le_bytes());
    hasher.update(payload);
    hasher.finalize().to_hex().to_string()
}

fn compute_index_digest(shards: &BTreeMap<String, ShardDescriptor>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(INDEX_DIGEST_DOMAIN.as_bytes());
    hasher.update(&[0u8]);
    for (domain, desc) in shards {
        hasher.update(&(domain.len() as u64).to_le_bytes());
        hasher.update(domain.as_bytes());
        hasher.update(desc.shard_blake3.as_bytes());
        hasher.update(&(desc.package_count as u64).to_le_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn shard_file_name(domain: &str, blake3_hex: &str) -> String {
    let safe_domain: String = domain
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let short_hash = &blake3_hex[..blake3_hex.len().min(16)];
    format!("{safe_domain}-{short_hash}.shard.json")
}

/// Partitions `entries` into BLAKE3-addressed per-domain shard files under
/// `<dir>/shards/` and writes the compact `<dir>/index.json` manifest.
pub fn write_sharded_catalog(
    dir: &Path,
    entries: &[CatalogPackageEntry],
) -> Result<MantlepkgsShardedIndex, CatalogError> {
    let shards_dir = dir.join("shards");
    fs::create_dir_all(&shards_dir).map_err(|e| CatalogError::Io {
        path: shards_dir.clone(),
        detail: e.to_string(),
    })?;

    let mut grouped: BTreeMap<String, Vec<CatalogPackageEntry>> = BTreeMap::new();
    for entry in entries {
        grouped
            .entry(entry.domain.clone())
            .or_default()
            .push(entry.clone());
    }

    let mut descriptors = BTreeMap::new();
    let mut all_sorted_entries = Vec::with_capacity(entries.len());

    for (domain, mut domain_entries) in grouped {
        domain_entries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.version.cmp(&b.version)));
        let entries_bytes =
            serde_json::to_vec(&domain_entries).map_err(|e| CatalogError::Codec {
                context: format!("encoding shard '{domain}' entries"),
                detail: e.to_string(),
            })?;
        let shard_blake3 = compute_domain_digest(SHARD_DIGEST_DOMAIN, &domain, &entries_bytes);
        let file_name = shard_file_name(&domain, &shard_blake3);
        let shard = DomainShard {
            domain: domain.clone(),
            shard_blake3: shard_blake3.clone(),
            entries: domain_entries.clone(),
        };
        let shard_bytes = serde_json::to_vec(&shard).map_err(|e| CatalogError::Codec {
            context: format!("encoding shard '{domain}'"),
            detail: e.to_string(),
        })?;
        let shard_path = shards_dir.join(&file_name);
        fs::write(&shard_path, &shard_bytes).map_err(|e| CatalogError::Io {
            path: shard_path,
            detail: e.to_string(),
        })?;

        descriptors.insert(
            domain.clone(),
            ShardDescriptor {
                domain,
                file_name,
                shard_blake3,
                package_count: domain_entries.len(),
                byte_len: shard_bytes.len() as u64,
            },
        );
        all_sorted_entries.extend(domain_entries);
    }

    let index_blake3 = compute_index_digest(&descriptors);
    let manifest = ShardedIndexManifest {
        schema_version: CATALOG_SCHEMA_VERSION,
        index_blake3: index_blake3.clone(),
        shards: descriptors.clone(),
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| CatalogError::Codec {
            context: "encoding sharded index manifest".to_string(),
            detail: e.to_string(),
        })?;
    let manifest_path = dir.join("index.json");
    fs::write(&manifest_path, manifest_bytes).map_err(|e| CatalogError::Io {
        path: manifest_path,
        detail: e.to_string(),
    })?;

    let mut index = MantlepkgsShardedIndex {
        schema_version: CATALOG_SCHEMA_VERSION,
        index_blake3,
        shards: descriptors,
        entries: all_sorted_entries,
        name_index: BTreeMap::new(),
        lower_cache: Vec::new(),
    };
    index.rebuild_search_structures();
    Ok(index)
}

/// Loads ONLY the lightweight `<dir>/index.json` shard manifest without reading
/// any domain shard payloads.
pub fn load_shard_index(dir: &Path) -> Result<MantlepkgsShardedIndex, CatalogError> {
    let manifest_path = dir.join("index.json");
    let raw = fs::read(&manifest_path).map_err(|e| CatalogError::Io {
        path: manifest_path,
        detail: e.to_string(),
    })?;
    let manifest: ShardedIndexManifest =
        serde_json::from_slice(&raw).map_err(|e| CatalogError::Codec {
            context: "decoding sharded index manifest".to_string(),
            detail: e.to_string(),
        })?;
    Ok(MantlepkgsShardedIndex {
        schema_version: manifest.schema_version,
        index_blake3: manifest.index_blake3,
        shards: manifest.shards,
        entries: Vec::new(),
        name_index: BTreeMap::new(),
        lower_cache: Vec::new(),
    })
}

/// Loads and BLAKE3-verifies a single `DomainShard` from `<dir>/shards/`.
pub fn load_domain_shard(
    dir: &Path,
    index: &MantlepkgsShardedIndex,
    domain: &str,
) -> Result<DomainShard, CatalogError> {
    let descriptor = index
        .shards
        .get(domain)
        .ok_or_else(|| CatalogError::ShardNotFound {
            domain: domain.to_string(),
        })?;
    let shard_path = dir.join("shards").join(&descriptor.file_name);
    let raw = fs::read(&shard_path).map_err(|e| CatalogError::Io {
        path: shard_path,
        detail: e.to_string(),
    })?;
    let shard: DomainShard = serde_json::from_slice(&raw).map_err(|e| CatalogError::Codec {
        context: format!("decoding shard '{domain}'"),
        detail: e.to_string(),
    })?;
    let entries_bytes = serde_json::to_vec(&shard.entries).map_err(|e| CatalogError::Codec {
        context: format!("re-encoding shard '{domain}' entries for BLAKE3 check"),
        detail: e.to_string(),
    })?;
    let computed_digest = compute_domain_digest(SHARD_DIGEST_DOMAIN, &shard.domain, &entries_bytes);
    if computed_digest != descriptor.shard_blake3 || shard.shard_blake3 != descriptor.shard_blake3 {
        return Err(CatalogError::ShardDigestMismatch {
            domain: domain.to_string(),
            expected: descriptor.shard_blake3.clone(),
            actual: computed_digest,
        });
    }
    Ok(shard)
}

/// Parses a package spec (`name`, `name@1.2.3`, `name@^3.13`, `name@~1.4`,
/// `name@>=3.0,<3.5`, `name@17`) into `(name, SemverConstraint)`.
pub fn parse_package_spec(spec: &str) -> Result<(String, SemverConstraint), CatalogError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::InvalidSpec {
            spec: spec.to_string(),
            reason: "empty package spec".to_string(),
        });
    }
    if let Some((name_part, constraint_part)) = trimmed.split_once('@') {
        let name = name_part.trim();
        if name.is_empty() {
            return Err(CatalogError::InvalidSpec {
                spec: spec.to_string(),
                reason: "missing package name before '@'".to_string(),
            });
        }
        let constraint = SemverConstraint::parse(constraint_part, spec)?;
        Ok((name.to_string(), constraint))
    } else {
        Ok((
            trimmed.to_string(),
            SemverConstraint::parse("*", spec)?,
        ))
    }
}

/// Resolves the highest matching `CatalogPackageEntry` for a semver spec such as
/// `postgres@16`, `python@^3.13`, `ripgrep@14.1.1`, or `openssl@>=3.0,<3.5`.
pub fn resolve_package_spec<'a>(
    index: &'a MantlepkgsShardedIndex,
    spec: &str,
) -> Result<&'a CatalogPackageEntry, CatalogError> {
    let (name, constraint) = parse_package_spec(spec)?;
    let name_lower = name.to_ascii_lowercase();
    let candidate_indices =
        index
            .name_index
            .get(&name_lower)
            .ok_or_else(|| CatalogError::PackageNotFound {
                name: name.clone(),
            })?;

    let mut best: Option<(SemverVersion, &'a CatalogPackageEntry)> = None;
    for &idx in candidate_indices {
        let entry = &index.entries[idx];
        if entry.name != name {
            continue;
        }
        let version = entry.parsed_version()?;
        if constraint.matches(version) {
            match best {
                Some((best_ver, _)) if version <= best_ver => {}
                _ => best = Some((version, entry)),
            }
        }
    }

    best.map(|(_, entry)| entry)
        .ok_or_else(|| CatalogError::NoMatchingVersion {
            name,
            constraint: constraint.as_str().to_string(),
        })
}

/// A resolved package bound to a non-conflicting side-by-side multi-version slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackageSlot<'a> {
    pub spec: String,
    pub slot_id: String,
    pub entry: &'a CatalogPackageEntry,
}

/// Resolves multiple package specs side-by-side (e.g. `postgres@16`, `postgres@17`,
/// `python@^3.13`) without version conflict, assigning each resolved version a
/// distinct `name@version` slot identifier.
pub fn resolve_multi_version_set<'a>(
    index: &'a MantlepkgsShardedIndex,
    specs: &[&str],
) -> Result<Vec<ResolvedPackageSlot<'a>>, CatalogError> {
    let mut resolved = Vec::with_capacity(specs.len());
    let mut seen_slots = BTreeSet::new();

    for &spec in specs {
        let entry = resolve_package_spec(index, spec)?;
        let slot_id = format!("{}@{}", entry.name, entry.version);
        if seen_slots.insert(slot_id.clone()) {
            resolved.push(ResolvedPackageSlot {
                spec: spec.to_string(),
                slot_id,
                entry,
            });
        }
    }

    Ok(resolved)
}

/// Match quality rank for `search_catalog`, ordered from strongest to weakest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SearchMatchRank {
    ExactName = 0,
    PrefixName = 1,
    SubstringName = 2,
    DescriptionMatch = 3,
}

/// Ranked search hit returned by `search_catalog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult<'a> {
    pub entry: &'a CatalogPackageEntry,
    pub rank: SearchMatchRank,
}

/// Fast ranked search across the catalog (`exact > prefix > substring > description`).
///
/// Uses the pre-built sorted `name_index` for exact and prefix lookups in
/// O(log N + K) time, falling back to a zero-allocation scan over pre-lowercased
/// strings only when needed to fill `limit`.
pub fn search_catalog<'a>(
    index: &'a MantlepkgsShardedIndex,
    query: &str,
    limit: usize,
) -> Vec<SearchResult<'a>> {
    if limit == 0 {
        return Vec::new();
    }
    let query_lower = query.trim().to_ascii_lowercase();
    if query_lower.is_empty() {
        return index
            .entries
            .iter()
            .take(limit)
            .map(|entry| SearchResult {
                entry,
                rank: SearchMatchRank::PrefixName,
            })
            .collect();
    }

    let mut ranked: Vec<(SearchMatchRank, usize)> = Vec::with_capacity(limit.min(64));
    let mut seen_indices: BTreeSet<usize> = BTreeSet::new();

    // 1. Exact name matches via O(log N) BTreeMap lookup.
    if let Some(indices) = index.name_index.get(&query_lower) {
        for &idx in indices {
            if seen_indices.insert(idx) {
                ranked.push((SearchMatchRank::ExactName, idx));
            }
        }
    }

    // 2. Prefix name matches via BTreeMap range scan starting at `query_lower`.
    for (name_key, indices) in index.name_index.range(query_lower.clone()..) {
        if !name_key.starts_with(&query_lower) {
            break;
        }
        if name_key == &query_lower {
            continue;
        }
        for &idx in indices {
            if seen_indices.insert(idx) {
                ranked.push((SearchMatchRank::PrefixName, idx));
            }
        }
        if ranked.len() >= limit.saturating_mul(4) {
            break;
        }
    }

    // 3 & 4. Substring name + description matches (only if exact + prefix did not saturate `limit`).
    if ranked.len() < limit {
        for (idx, (name_lower, desc_lower)) in index.lower_cache.iter().enumerate() {
            if seen_indices.contains(&idx) {
                continue;
            }
            if name_lower.contains(&query_lower) {
                seen_indices.insert(idx);
                ranked.push((SearchMatchRank::SubstringName, idx));
            } else if desc_lower.contains(&query_lower) {
                seen_indices.insert(idx);
                ranked.push((SearchMatchRank::DescriptionMatch, idx));
            }
        }
    }

    ranked.sort_by(|&(rank_a, idx_a), &(rank_b, idx_b)| {
        let entry_a = &index.entries[idx_a];
        let entry_b = &index.entries[idx_b];
        rank_a
            .cmp(&rank_b)
            .then_with(|| entry_a.name.len().cmp(&entry_b.name.len()))
            .then_with(|| entry_a.name.cmp(&entry_b.name))
            .then_with(|| {
                let ver_a = entry_a.parsed_version().ok();
                let ver_b = entry_b.parsed_version().ok();
                ver_b.cmp(&ver_a)
            })
    });

    ranked
        .into_iter()
        .take(limit)
        .map(|(rank, idx)| SearchResult {
            entry: &index.entries[idx],
            rank,
        })
        .collect()
}

/// Impact analysis report returned by `why_package`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhyPackageReport {
    pub target: String,
    /// Packages that directly list `target` in `deps`.
    pub direct_dependents: Vec<String>,
    /// All packages that directly or transitively depend on `target`.
    pub transitive_dependents: Vec<String>,
    /// Total number of unique reverse dependents (`transitive_dependents.len()`).
    pub total_blast_radius: usize,
    /// Closure size (in bytes) of the target package itself.
    pub closure_bytes: u64,
    /// Combined closure size (in bytes) of the target plus all reverse dependents.
    pub affected_closure_bytes: u64,
}

/// Computes exact direct and transitive reverse dependents, total blast radius,
/// and closure size for `pkg_name`.
pub fn why_package(
    index: &MantlepkgsShardedIndex,
    pkg_name: &str,
) -> Result<WhyPackageReport, CatalogError> {
    let target_name = strip_version_qualifier(pkg_name);
    let target_lower = target_name.to_ascii_lowercase();
    let target_indices =
        index
            .name_index
            .get(&target_lower)
            .ok_or_else(|| CatalogError::PackageNotFound {
                name: target_name.to_string(),
            })?;

    // Canonical closure size of the target package (highest version if multi-version).
    let target_closure_bytes = target_indices
        .iter()
        .map(|&idx| &index.entries[idx])
        .max_by_key(|e| e.parsed_version().ok())
        .map(|e| e.closure_bytes)
        .unwrap_or(0);

    // Build reverse dependency graph: dep_name -> set of dependent package names,
    // and track canonical closure_bytes per package name.
    let mut rev_graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut closure_by_name: BTreeMap<String, u64> = BTreeMap::new();

    for entry in &index.entries {
        closure_by_name
            .entry(entry.name.clone())
            .and_modify(|bytes| *bytes = (*bytes).max(entry.closure_bytes))
            .or_insert(entry.closure_bytes);

        for dep in &entry.deps {
            let dep_base = strip_version_qualifier(dep);
            if dep_base != entry.name {
                rev_graph
                    .entry(dep_base.to_string())
                    .or_default()
                    .insert(entry.name.clone());
            }
        }
    }

    let direct_set = rev_graph
        .get(target_name)
        .cloned()
        .unwrap_or_default();
    let direct_dependents: Vec<String> = direct_set.iter().cloned().collect();

    // BFS over reverse edges for transitive blast radius.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for dep in &direct_dependents {
        if visited.insert(dep.clone()) {
            queue.push_back(dep.clone());
        }
    }

    while let Some(current) = queue.pop_front() {
        if let Some(parents) = rev_graph.get(&current) {
            for parent in parents {
                if parent != target_name && visited.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }
    }

    let transitive_dependents: Vec<String> = visited.into_iter().collect();
    let total_blast_radius = transitive_dependents.len();
    let mut affected_closure_bytes = target_closure_bytes;
    for dependent in &transitive_dependents {
        if let Some(&bytes) = closure_by_name.get(dependent) {
            affected_closure_bytes = affected_closure_bytes.saturating_add(bytes);
        }
    }

    Ok(WhyPackageReport {
        target: target_name.to_string(),
        direct_dependents,
        transitive_dependents,
        total_blast_radius,
        closure_bytes: target_closure_bytes,
        affected_closure_bytes,
    })
}

fn strip_version_qualifier(name: &str) -> &str {
    name.split('@').next().unwrap_or(name).trim()
}

/// Extracted metadata from a `nixpkgs` `pkgs/by-name/<xx>/<pkg>/package.nix` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NixpkgsByNameMetadata {
    pub pname: String,
    pub version: String,
    pub src_url: Option<String>,
    pub src_rev: Option<String>,
    pub src_hash: Option<String>,
    pub build_inputs: Vec<String>,
    pub native_build_inputs: Vec<String>,
    pub description: Option<String>,
    pub license: Option<String>,
    pub nixpkgs_attr: String,
}

/// Parses common `nixpkgs` `pkgs/by-name/<xx>/<pkg>/package.nix` fields.
pub fn parse_nixpkgs_by_name_nix(
    nix_source: &str,
    nixpkgs_attr: &str,
) -> Result<NixpkgsByNameMetadata, CatalogError> {
    let stripped = strip_nix_line_comments(nix_source);
    let pname = extract_nix_string_attr(&stripped, "pname")
        .or_else(|| {
            if !nixpkgs_attr.trim().is_empty() {
                Some(nixpkgs_attr.trim().to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| CatalogError::NixImportError {
            attr: nixpkgs_attr.to_string(),
            reason: "missing 'pname' attribute".to_string(),
        })?;

    let version = extract_nix_string_attr(&stripped, "version").ok_or_else(|| {
        CatalogError::NixImportError {
            attr: nixpkgs_attr.to_string(),
            reason: "missing 'version' attribute".to_string(),
        }
    })?;

    let src_block = extract_nix_brace_block(&stripped, "src");
    let raw_rev = src_block
        .as_deref()
        .and_then(|b| extract_nix_string_attr(b, "rev"))
        .or_else(|| extract_nix_string_attr(&stripped, "rev"));
    let src_rev = raw_rev.map(|v| expand_nix_interpolations(&v, &pname, &version));

    let src_hash = src_block
        .as_deref()
        .and_then(|b| {
            extract_nix_string_attr(b, "hash").or_else(|| extract_nix_string_attr(b, "sha256"))
        })
        .or_else(|| extract_nix_string_attr(&stripped, "hash"));

    let raw_url = src_block
        .as_deref()
        .and_then(|b| extract_nix_string_attr(b, "url"))
        .or_else(|| {
            let block = src_block.as_deref()?;
            let owner = extract_nix_string_attr(block, "owner")?;
            let repo = extract_nix_string_attr(block, "repo")?;
            let rev_ref = src_rev.as_deref().unwrap_or(&version);
            Some(format!(
                "https://github.com/{owner}/{repo}/archive/{rev_ref}.tar.gz"
            ))
        });
    let src_url = raw_url.map(|u| expand_nix_interpolations(&u, &pname, &version));

    let build_inputs = extract_nix_list_attr(&stripped, "buildInputs");
    let native_build_inputs = extract_nix_list_attr(&stripped, "nativeBuildInputs");

    let meta_block = extract_nix_brace_block(&stripped, "meta");
    let description = meta_block
        .as_deref()
        .and_then(|b| extract_nix_string_attr(b, "description"))
        .or_else(|| extract_nix_string_attr(&stripped, "description"));
    let license = meta_block
        .as_deref()
        .and_then(extract_nix_license)
        .or_else(|| extract_nix_license(&stripped));

    Ok(NixpkgsByNameMetadata {
        pname,
        version,
        src_url,
        src_rev,
        src_hash,
        build_inputs,
        native_build_inputs,
        description,
        license,
        nixpkgs_attr: nixpkgs_attr.to_string(),
    })
}

/// Imports a `nixpkgs` `pkgs/by-name/<xx>/<pkg>/package.nix` expression into a
/// typed `mantlepkgs` Nickel contract (`*.ncl`) with `abi_cutoff = true`,
/// `microarch_tiers`, and transparent `nixpkgs_fallback` metadata.
pub fn import_nixpkgs_by_name_to_nickel(
    nix_source: &str,
    nixpkgs_attr: &str,
) -> Result<String, CatalogError> {
    let meta = parse_nixpkgs_by_name_nix(nix_source, nixpkgs_attr)?;
    let desc = meta
        .description
        .as_deref()
        .unwrap_or("Imported from nixpkgs pkgs/by-name");
    let license = meta.license.as_deref().unwrap_or("UNSPECIFIED");
    let src_url = meta.src_url.as_deref().unwrap_or("");
    let src_rev = meta.src_rev.as_deref().unwrap_or("");
    let src_hash = meta.src_hash.as_deref().unwrap_or("");

    let format_ncl_list = |items: &[String]| -> String {
        if items.is_empty() {
            "[]".to_string()
        } else {
            let quoted: Vec<String> = items
                .iter()
                .map(|item| format!("\"{}\"", escape_nickel_string(item)))
                .collect();
            format!("[{}]", quoted.join(", "))
        }
    };

    let build_deps_ncl = format_ncl_list(&meta.build_inputs);
    let native_deps_ncl = format_ncl_list(&meta.native_build_inputs);

    let contract = format!(
        r#"let MantlepkgsPackage = {{
  name | String,
  version | String,
  description | String,
  license | String,
  abi_cutoff | Bool,
  microarch_tiers | Array String,
  source | {{
    url | String,
    rev | String,
    hash | String,
  }},
  deps | {{
    build | Array String,
    native_build | Array String,
  }},
  nixpkgs_fallback | {{
    enabled | Bool,
    attr | String,
  }},
}}
in
{{
  name = "{name}",
  version = "{version}",
  description = "{desc}",
  license = "{license}",
  abi_cutoff = true,
  microarch_tiers = ["x86-64-v1", "x86-64-v3", "native"],
  source = {{
    url = "{src_url}",
    rev = "{src_rev}",
    hash = "{src_hash}",
  }},
  deps = {{
    build = {build_deps_ncl},
    native_build = {native_deps_ncl},
  }},
  nixpkgs_fallback = {{
    enabled = true,
    attr = "{attr}",
  }},
}} | MantlepkgsPackage
"#,
        name = escape_nickel_string(&meta.pname),
        version = escape_nickel_string(&meta.version),
        desc = escape_nickel_string(desc),
        license = escape_nickel_string(license),
        src_url = escape_nickel_string(src_url),
        src_rev = escape_nickel_string(src_rev),
        src_hash = escape_nickel_string(src_hash),
        attr = escape_nickel_string(&meta.nixpkgs_attr),
    );

    Ok(contract)
}

fn escape_nickel_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn strip_nix_line_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let mut in_string = false;
        let mut escaped = false;
        let mut cut = line.len();
        for (idx, ch) in line.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_string => escaped = true,
                '"' => in_string = !in_string,
                '#' if !in_string => {
                    cut = idx;
                    break;
                }
                _ => {}
            }
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

fn expand_nix_interpolations(raw: &str, pname: &str, version: &str) -> String {
    raw.replace("${finalAttrs.version}", version)
        .replace("${version}", version)
        .replace("${finalAttrs.pname}", pname)
        .replace("${pname}", pname)
}

fn find_nix_attr_assignment<'a>(source: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = source.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut pos = 0;

    while let Some(rel) = source[pos..].find(attr) {
        let start = pos + rel;
        let end = start + attr_bytes.len();
        let prev_ok = start == 0 || !is_nix_ident_char(bytes[start - 1]);
        let next_ok = end == bytes.len() || !is_nix_ident_char(bytes[end]);
        if prev_ok && next_ok {
            let after_attr = source[end..].trim_start();
            if let Some(after_eq) = after_attr.strip_prefix('=') {
                // Avoid matching `==`.
                if !after_eq.starts_with('=') {
                    return Some(after_eq.trim_start());
                }
            }
        }
        pos = end;
    }
    None
}

fn is_nix_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn extract_nix_string_attr(source: &str, attr: &str) -> Option<String> {
    let rest = find_nix_attr_assignment(source, attr)?;
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    match escaped {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => out.push(other),
                    }
                }
            }
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

fn extract_nix_brace_block(source: &str, attr: &str) -> Option<String> {
    let rest = find_nix_attr_assignment(source, attr)?;
    let brace_start = rest.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in rest[brace_start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '{' if !in_string => depth += 1,
            '}' if !in_string => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(rest[brace_start + 1..brace_start + idx].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_nix_list_attr(source: &str, attr: &str) -> Vec<String> {
    let Some(rest) = find_nix_attr_assignment(source, attr) else {
        return Vec::new();
    };
    let Some(bracket_start) = rest.find('[') else {
        return Vec::new();
    };
    let mut depth = 0usize;
    let mut end_idx = None;
    for (idx, ch) in rest[bracket_start..].char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end_idx = Some(bracket_start + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end_idx) = end_idx else {
        return Vec::new();
    };
    let inner = &rest[bracket_start + 1..end_idx];
    inner
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c| c == '(' || c == ')' || c == ';'))
        .filter(|tok| !tok.is_empty() && !matches!(*tok, "with" | "pkgs" | "lib"))
        .map(ToString::to_string)
        .collect()
}

fn extract_nix_license(source: &str) -> Option<String> {
    let mut rest = find_nix_attr_assignment(source, "license")?;
    while let Some(after_with) = rest.strip_prefix("with ") {
        let semi = after_with.find(';')?;
        rest = after_with[semi + 1..].trim_start();
    }
    let stmt = rest.split(';').next()?.trim();
    if stmt.starts_with('"') {
        return extract_nix_string_attr(source, "license");
    }
    if let Some(bracket_start) = stmt.find('[') {
        let bracket_end = stmt.find(']')?;
        let tokens: Vec<String> = stmt[bracket_start + 1..bracket_end]
            .split_whitespace()
            .map(|tok| tok.rsplit('.').next().unwrap_or(tok).to_uppercase())
            .collect();
        if !tokens.is_empty() {
            return Some(tokens.join(" OR "));
        }
    }
    let single = stmt.rsplit('.').next()?.trim();
    if single.is_empty() {
        None
    } else {
        Some(single.to_uppercase())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn sample_entry(
        name: &str,
        version: &str,
        domain: &str,
        description: &str,
        closure_bytes: u64,
        deps: Vec<&str>,
    ) -> CatalogPackageEntry {
        CatalogPackageEntry {
            name: name.to_string(),
            version: version.to_string(),
            domain: domain.to_string(),
            description: description.to_string(),
            license: "MIT".to_string(),
            closure_bytes,
            deps: deps.into_iter().map(ToString::to_string).collect(),
            cves: Vec::new(),
            source_tier: PackageSourceTier::NativeMantlepkgs,
            abi_cutoff_enabled: true,
        }
    }

    #[test]
    fn sharded_catalog_10k_packages_search_under_5ms_and_multi_version_resolution() {
        let domains = [
            "core",
            "compilers",
            "languages",
            "crypto",
            "cli",
            "web",
            "databases",
            "networking",
            "media",
            "devtools",
        ];

        let mut entries = Vec::with_capacity(10_012);
        // Core multi-version + dependency graph fixtures.
        entries.push(sample_entry(
            "openssl",
            "3.3.1",
            "crypto",
            "TLS/SSL and cryptography library",
            12_000_000,
            vec![],
        ));
        entries.push(sample_entry(
            "openssl",
            "3.4.0",
            "crypto",
            "TLS/SSL and cryptography library",
            12_500_000,
            vec![],
        ));
        entries.push(sample_entry(
            "curl",
            "8.10.1",
            "networking",
            "Command line tool for transferring data with URLs",
            8_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "git",
            "2.47.0",
            "devtools",
            "Distributed version control system",
            45_000_000,
            vec!["curl", "openssl"],
        ));
        entries.push(sample_entry(
            "cargo-audit",
            "0.21.0",
            "devtools",
            "Audit Cargo.lock files for security advisories",
            15_000_000,
            vec!["git"],
        ));
        entries.push(sample_entry(
            "postgres",
            "16.4.0",
            "databases",
            "PostgreSQL relational database server 16",
            95_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "postgres",
            "16.6.0",
            "databases",
            "PostgreSQL relational database server 16",
            96_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "postgres",
            "17.2.0",
            "databases",
            "PostgreSQL relational database server 17",
            102_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "python",
            "3.12.7",
            "languages",
            "Python programming language interpreter",
            60_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "python",
            "3.13.1",
            "languages",
            "Python programming language interpreter",
            62_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "python",
            "3.13.4",
            "languages",
            "Python programming language interpreter",
            63_000_000,
            vec!["openssl"],
        ));
        entries.push(sample_entry(
            "ripgrep",
            "14.1.1",
            "cli",
            "Fast line-oriented regex search tool",
            6_500_000,
            vec![],
        ));

        // Fill up to 10,000+ entries across 10 domain shards.
        for i in 0..10_000usize {
            let domain = domains[i % domains.len()];
            entries.push(CatalogPackageEntry {
                name: format!("pkg-{domain}-{i:05}"),
                version: format!("{}.{}.{}", (i % 5) + 1, i % 20, i % 10),
                domain: domain.to_string(),
                description: format!("Synthetic {domain} package number {i} for catalog scaling"),
                license: "Apache-2.0".to_string(),
                closure_bytes: 1_000_000 + (i as u64 * 1024),
                deps: Vec::new(),
                cves: Vec::new(),
                source_tier: if i % 4 == 0 {
                    PackageSourceTier::NixpkgsFallback {
                        attr: format!("pkg-{i:05}"),
                    }
                } else {
                    PackageSourceTier::NativeMantlepkgs
                },
                abi_cutoff_enabled: true,
            });
        }

        let tmp = tempfile::tempdir().expect("create tempdir");
        let full_index = write_sharded_catalog(tmp.path(), &entries).expect("write shards");
        assert_eq!(full_index.shards.len(), 10);
        assert!(full_index.entries().len() >= 10_012);

        // Verify selective shard loading fetches ONLY the requested shard and verifies BLAKE3.
        let manifest_only = load_shard_index(tmp.path()).expect("load manifest");
        assert!(manifest_only.entries().is_empty());
        assert_eq!(manifest_only.shards.len(), 10);
        let crypto_shard =
            load_domain_shard(tmp.path(), &manifest_only, "crypto").expect("load crypto shard");
        assert_eq!(crypto_shard.domain, "crypto");
        assert!(crypto_shard.entries.iter().any(|e| e.name == "openssl"));

        // Verify search_catalog < 5 ms across 10,000+ entries with exact > prefix > substring rank.
        let start = Instant::now();
        let hits = search_catalog(&full_index, "postgres", 10);
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 5,
            "search_catalog took {} ms (budget < 5 ms)",
            elapsed.as_millis()
        );
        assert!(!hits.is_empty());
        assert_eq!(hits[0].rank, SearchMatchRank::ExactName);
        assert_eq!(hits[0].entry.name, "postgres");
        assert_eq!(hits[0].entry.version, "17.2.0");

        // Verify multi-version resolution side-by-side without conflict.
        let resolved = resolve_multi_version_set(
            &full_index,
            &["postgres@16", "postgres@17", "python@^3.13"],
        )
        .expect("resolve multi-version set");
        assert_eq!(resolved.len(), 3);
        assert_eq!(resolved[0].slot_id, "postgres@16.6.0");
        assert_eq!(resolved[1].slot_id, "postgres@17.2.0");
        assert_eq!(resolved[2].slot_id, "python@3.13.4");

        // Verify range and tilde comparators.
        let tilde_hit =
            resolve_package_spec(&full_index, "openssl@~3.3").expect("tilde constraint");
        assert_eq!(tilde_hit.version, "3.3.1");
        let range_hit = resolve_package_spec(&full_index, "openssl@>=3.0,<3.4")
            .expect("range constraint");
        assert_eq!(range_hit.version, "3.3.1");

        // Verify exact direct + transitive reverse dependents and blast radius.
        let report = why_package(&full_index, "openssl").expect("why_package openssl");
        assert_eq!(
            report.direct_dependents,
            vec!["curl", "git", "postgres", "python"]
        );
        assert_eq!(
            report.transitive_dependents,
            vec!["cargo-audit", "curl", "git", "postgres", "python"]
        );
        assert_eq!(report.total_blast_radius, 5);
        assert_eq!(report.closure_bytes, 12_500_000);
        assert!(report.affected_closure_bytes > report.closure_bytes);
    }

    #[test]
    fn import_nixpkgs_by_name_emits_typed_nickel_contract() {
        let ripgrep_nix = r#"
{ lib, rustPlatform, fetchFromGitHub, pkg-config, installShellFiles, pcre2 }:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "ripgrep";
  version = "14.1.1";

  src = fetchFromGitHub {
    owner = "BurntSushi";
    repo = "ripgrep";
    rev = "${finalAttrs.version}";
    hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
  };

  nativeBuildInputs = [ pkg-config installShellFiles ];
  buildInputs = [ pcre2 ];

  meta = {
    description = "Utility that combines the usability of The Silver Searcher with the raw speed of grep";
    license = with lib.licenses; [ unlicense mit ];
  };
})
"#;

        let ncl = import_nixpkgs_by_name_to_nickel(ripgrep_nix, "ripgrep")
            .expect("import ripgrep package.nix");
        assert!(ncl.contains("let MantlepkgsPackage = {"));
        assert!(ncl.contains("name = \"ripgrep\","));
        assert!(ncl.contains("version = \"14.1.1\","));
        assert!(ncl.contains("abi_cutoff = true,"));
        assert!(ncl.contains("microarch_tiers = [\"x86-64-v1\", \"x86-64-v3\", \"native\"],"));
        assert!(ncl.contains("url = \"https://github.com/BurntSushi/ripgrep/archive/14.1.1.tar.gz\""));
        assert!(ncl.contains("build = [\"pcre2\"],"));
        assert!(ncl.contains("native_build = [\"pkg-config\", \"installShellFiles\"],"));
        assert!(ncl.contains("license = \"UNLICENSE OR MIT\","));
        assert!(ncl.contains("attr = \"ripgrep\","));
        assert!(ncl.contains("} | MantlepkgsPackage"));

        let jq_nix = r#"
{ lib, stdenv, fetchurl, oniguruma, autoreconfHook }:
stdenv.mkDerivation rec {
  pname = "jq";
  version = "1.7.1";
  src = fetchurl {
    url = "https://github.com/jqlang/jq/releases/download/jq-${version}/jq-${version}.tar.gz";
    hash = "sha256-0000000000000000000000000000000000000000000=";
  };
  nativeBuildInputs = [ autoreconfHook ];
  buildInputs = [ oniguruma ];
  meta = {
    description = "Lightweight and flexible command-line JSON processor";
    license = lib.licenses.mit;
  };
}
"#;

        let jq_ncl =
            import_nixpkgs_by_name_to_nickel(jq_nix, "jq").expect("import jq package.nix");
        assert!(jq_ncl.contains("name = \"jq\","));
        assert!(jq_ncl.contains("version = \"1.7.1\","));
        assert!(jq_ncl.contains(
            "url = \"https://github.com/jqlang/jq/releases/download/jq-1.7.1/jq-1.7.1.tar.gz\""
        ));
        assert!(jq_ncl.contains("license = \"MIT\","));
    }
}
