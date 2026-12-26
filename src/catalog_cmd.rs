//! Fail-closed `mantle catalog lock` CLI command.
//!
//! Constructs, validates, and renders deterministic pre-admitted binary package
//! catalog locks (`CatalogLock`, `schema_version = 1`) in both Nickel 1.18
//! syntax (directly consumable by `lib/catalog.ncl` and
//! `OnixResearch/onixos:lib/catalog.ncl`) and canonical JSON (round-tripping
//! through `crunch_glue::capabilities::CatalogLock::from_json_str`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use clap::Args;
use clap::Subcommand;
use clap::ValueEnum;
use crunch_glue::capabilities::CATALOG_SCHEMA_VERSION;
use crunch_glue::capabilities::CatalogEntry;
use crunch_glue::capabilities::CatalogLock;
use crunch_glue::capabilities::CatalogSystem;
use crunch_glue::capabilities::MAX_CATALOG_PACKAGES;
use nix_compat::store_path::StorePathRef;
use serde::Deserialize;
use serde::Deserializer;
use serde::de;
use serde::de::MapAccess;
use serde::de::Visitor;

use crate::errors::RunError;

/// Canonical Nix store prefix required for pre-admitted catalog entries.
const NIX_STORE_PREFIX: &str = "/nix/store/";
/// Maximum byte length of a JSON manifest passed to `--from-manifest` (16 MiB).
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of filesystem entries hashed in one materialized store tree.
const MAX_TREE_ENTRIES: u32 = 262_144;
/// Maximum directory nesting depth hashed in one materialized store tree.
const MAX_TREE_DEPTH: u32 = 128;
/// Maximum cumulative payload bytes hashed in one materialized store tree (16 GiB).
const MAX_TREE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Streaming read buffer size for deterministic BLAKE3 file hashing.
const TREE_READ_BUFFER_BYTES: usize = 64 * 1024;
/// Domain prefix for deterministic materialized store-tree BLAKE3 digests.
const CATALOG_TREE_BLAKE3_DOMAIN: &[u8] = b"mantle.catalog.tree.v1";
/// Domain prefix for opt-in synthetic BLAKE3 digests when paths are unmaterialized.
const CATALOG_SYNTHETIC_BLAKE3_DOMAIN: &[u8] = b"mantle.catalog.synthetic.v1";
/// Explicit domain/field separator byte for framed hashing.
const HASH_FIELD_SEPARATOR: u8 = 0x00;

/// Top-level arguments for `mantle catalog`.
#[derive(Args, Debug, Clone)]
pub struct CatalogArgs {
    #[command(subcommand)]
    pub action: CatalogAction,
}

/// Subcommands under `mantle catalog`.
#[derive(Subcommand, Debug, Clone)]
pub enum CatalogAction {
    /// Emit a validated pre-admitted binary package `CatalogLock` (Nickel 1.18 or JSON).
    Lock(CatalogLockArgs),
}

/// Output format for `mantle catalog lock`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatalogFormat {
    /// Deterministic, formatted Nickel 1.18 `CatalogLock` record (default).
    #[default]
    Nickel,
    /// Canonical JSON round-tripping through `CatalogLock::from_json_str`.
    Json,
}

/// Arguments for `mantle catalog lock`.
#[derive(Args, Debug, Clone)]
pub struct CatalogLockArgs {
    /// Target Linux architecture triple (`x86_64-linux` or `aarch64-linux`).
    #[arg(long, value_name = "SYSTEM")]
    pub system: String,

    /// Immutable lowercase hex source revision (40-char SHA-1 or 64-char SHA-256).
    #[arg(long = "source-rev", value_name = "REV")]
    pub source_rev: String,

    /// Pre-admitted package mapping `<name>=<store-path>` (repeatable).
    #[arg(long = "pkg", value_name = "NAME=STORE_PATH")]
    pub pkgs: Vec<String>,

    /// Optional JSON manifest (`{ "<name>": "<store-path>" }` or detailed entry objects).
    #[arg(long = "from-manifest", value_name = "PATH")]
    pub from_manifest: Option<PathBuf>,

    /// Output format (`nickel` or `json`).
    #[arg(long, value_enum, default_value_t = CatalogFormat::Nickel)]
    pub format: CatalogFormat,

    /// Optional output file path (writes to stdout when omitted).
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Allow deterministic synthetic BLAKE3 digests when a store path is not
    /// materialized locally and no explicit `blake3` digest was provided.
    #[arg(long = "allow-synthetic-digest")]
    pub allow_synthetic_digest: bool,
}

#[derive(Debug, Clone)]
struct PendingPackage {
    store_path: String,
    source_rev: String,
    blake3: Option<String>,
    nar_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestPackageDetail {
    store_path: String,
    #[serde(default)]
    source_rev: Option<String>,
    #[serde(default)]
    blake3: Option<String>,
    #[serde(default)]
    nar_hash: Option<String>,
}

#[derive(Debug)]
struct ManifestFile(BTreeMap<String, ManifestPackageDetail>);

impl<'de> Deserialize<'de> for ManifestFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ManifestVisitor;

        impl<'de> Visitor<'de> for ManifestVisitor {
            type Value = ManifestFile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a JSON object mapping package names to store path strings or { store_path, source_rev?, blake3?, nar_hash? } objects",
                )
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    if entries.len() >= MAX_CATALOG_PACKAGES {
                        return Err(de::Error::custom(format!(
                            "manifest package count exceeds maximum of {MAX_CATALOG_PACKAGES}"
                        )));
                    }
                    if entries.contains_key(&name) {
                        return Err(de::Error::custom(format!("duplicate package '{name}' in manifest")));
                    }
                    let raw_value: serde_json::Value = map.next_value()?;
                    let detail = match raw_value {
                        serde_json::Value::String(store_path) => ManifestPackageDetail {
                            store_path,
                            source_rev: None,
                            blake3: None,
                            nar_hash: None,
                        },
                        serde_json::Value::Object(_) => serde_json::from_value::<ManifestPackageDetail>(raw_value)
                            .map_err(|err| de::Error::custom(format!("invalid manifest entry for '{name}': {err}")))?,
                        other => {
                            return Err(de::Error::custom(format!(
                                "invalid manifest entry for '{name}': expected store path string or object, got {other}"
                            )));
                        }
                    };
                    entries.insert(name, detail);
                }
                Ok(ManifestFile(entries))
            }
        }

        deserializer.deserialize_map(ManifestVisitor)
    }
}

/// Return the canonical telemetry label for a `CatalogArgs` invocation.
pub fn command_label(args: &CatalogArgs) -> &'static str {
    match &args.action {
        CatalogAction::Lock(_) => "catalog.lock",
    }
}

/// Execute `mantle catalog ...` against the given physical store directory.
pub fn run(args: &CatalogArgs, physical_store_dir: &Path) -> Result<(), RunError> {
    assert!(!physical_store_dir.as_os_str().is_empty(), "physical_store_dir must not be empty");
    match &args.action {
        CatalogAction::Lock(lock_args) => {
            let lock = build_catalog_lock_in_store(lock_args, physical_store_dir)?;
            let rendered = render_catalog_lock(&lock, lock_args.format)?;
            assert!(!rendered.is_empty(), "rendered catalog lock must be non-empty");
            match &lock_args.out {
                Some(out_path) => write_atomic_output(out_path, rendered.as_bytes()),
                None => write_stdout_output(rendered.as_bytes()),
            }
        }
    }
}

/// Parse a canonical Nix/Mantle target system triple (`x86_64-linux` or `aarch64-linux`).
pub fn parse_catalog_system_triple(raw: &str) -> Result<CatalogSystem, RunError> {
    match raw {
        "x86_64-linux" => {
            let parsed = CatalogSystem::X86_64Linux;
            debug_assert_eq!(parsed.as_triple(), raw);
            debug_assert_eq!(parsed.as_tag(), "X86_64Linux");
            Ok(parsed)
        }
        "aarch64-linux" => {
            let parsed = CatalogSystem::Aarch64Linux;
            debug_assert_eq!(parsed.as_triple(), raw);
            debug_assert_eq!(parsed.as_tag(), "Aarch64Linux");
            Ok(parsed)
        }
        other => Err(RunError::Eval(format!(
            "unsupported --system '{other}': expected 'x86_64-linux' or 'aarch64-linux'"
        ))),
    }
}

/// Construct and validate a `CatalogLock` reading local store paths from `/nix/store`.
pub fn build_catalog_lock(args: &CatalogLockArgs) -> Result<CatalogLock, RunError> {
    let lock = build_catalog_lock_in_store(args, Path::new("/nix/store"))?;
    debug_assert_eq!(lock.schema_version, CATALOG_SCHEMA_VERSION);
    debug_assert!(!lock.packages.is_empty());
    Ok(lock)
}

/// Construct and validate a `CatalogLock` resolving `/nix/store/<basename>` against
/// `physical_store_dir` when local BLAKE3 hashing is required.
pub fn build_catalog_lock_in_store(args: &CatalogLockArgs, physical_store_dir: &Path) -> Result<CatalogLock, RunError> {
    assert!(!physical_store_dir.as_os_str().is_empty(), "physical_store_dir must not be empty");
    let system = parse_catalog_system_triple(&args.system)?;
    validate_source_rev_arg(&args.source_rev)?;

    let mut pending: BTreeMap<String, PendingPackage> = BTreeMap::new();
    if let Some(manifest_path) = &args.from_manifest {
        load_manifest_entries(manifest_path, &args.source_rev, &mut pending)?;
    }
    load_cli_pkg_entries(&args.pkgs, &args.source_rev, &mut pending)?;

    if pending.is_empty() {
        return Err(RunError::Eval(
            "catalog lock requires at least one package via --pkg or --from-manifest".to_string(),
        ));
    }
    if pending.len() > MAX_CATALOG_PACKAGES {
        return Err(RunError::Eval(format!(
            "catalog package count {} exceeds maximum of {MAX_CATALOG_PACKAGES}",
            pending.len()
        )));
    }

    let mut packages = BTreeMap::new();
    for (name, spec) in pending {
        let blake3_raw = resolve_entry_blake3(&name, &spec, system, physical_store_dir, args.allow_synthetic_digest)?;
        let blake3 = crunch_store::Blake3Hex::parse_owned(blake3_raw)
            .map_err(|err| RunError::Eval(format!("invalid catalog blake3 digest for '{name}': {err}")))?;
        let entry = CatalogEntry {
            store_path: spec.store_path,
            blake3,
            system,
            source_rev: spec.source_rev,
            nar_hash: spec.nar_hash,
            outputs: Vec::new(),
        };
        packages.insert(name, entry);
    }

    let lock = CatalogLock {
        schema_version: CATALOG_SCHEMA_VERSION,
        system,
        packages,
    };
    lock.validate().map_err(|err| RunError::Eval(format!("catalog lock validation failed: {err}")))?;
    assert_eq!(lock.schema_version, CATALOG_SCHEMA_VERSION);
    assert!(!lock.packages.is_empty());
    Ok(lock)
}

/// Validate a `CatalogLock` and render it in the requested output format.
pub fn render_catalog_lock(lock: &CatalogLock, format: CatalogFormat) -> Result<String, RunError> {
    lock.validate().map_err(|err| RunError::Eval(format!("catalog lock validation failed: {err}")))?;
    let rendered = match format {
        CatalogFormat::Nickel => render_catalog_lock_nickel(lock)?,
        CatalogFormat::Json => render_catalog_lock_json(lock)?,
    };
    debug_assert!(rendered.ends_with('\n'));
    debug_assert!(!rendered.is_empty());
    Ok(rendered)
}

/// Validate and serialize a `CatalogLock` as canonical pretty-printed JSON.
pub fn render_catalog_lock_json(lock: &CatalogLock) -> Result<String, RunError> {
    lock.validate().map_err(|err| RunError::Eval(format!("catalog lock validation failed: {err}")))?;
    let mut rendered = serde_json::to_string_pretty(lock)
        .map_err(|err| RunError::Internal(format!("serializing catalog lock JSON: {err}")))?;
    rendered.push('\n');
    debug_assert!(rendered.starts_with('{'));
    debug_assert!(rendered.ends_with('\n'));
    Ok(rendered)
}

/// Validate and render a `CatalogLock` as deterministic Nickel 1.18 syntax
/// compatible with both `lib/catalog.ncl` and `OnixResearch/onixos:lib/catalog.ncl`.
pub fn render_catalog_lock_nickel(lock: &CatalogLock) -> Result<String, RunError> {
    lock.validate().map_err(|err| RunError::Eval(format!("catalog lock validation failed: {err}")))?;
    let mut out = String::new();
    let system_tag = lock.system.as_tag();
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  schema_version = {},", lock.schema_version);
    let _ = writeln!(out, "  system = '{system_tag},");
    if lock.packages.is_empty() {
        let _ = writeln!(out, "  packages = {{}},");
    } else {
        let _ = writeln!(out, "  packages = {{");
        for (name, entry) in &lock.packages {
            write_nickel_package_entry(&mut out, name, entry);
        }
        let _ = writeln!(out, "  }},");
    }
    let _ = writeln!(out, "}}");
    debug_assert!(out.starts_with("{\n"));
    debug_assert!(out.ends_with("}\n"));
    Ok(out)
}

fn write_nickel_package_entry(out: &mut String, name: &str, entry: &CatalogEntry) {
    debug_assert!(!name.is_empty());
    debug_assert!(entry.store_path.starts_with(NIX_STORE_PREFIX));
    let escaped_name = escape_nickel_string(name);
    let escaped_store_path = escape_nickel_string(&entry.store_path);
    let escaped_blake3 = escape_nickel_string(&entry.blake3);
    let escaped_source_rev = escape_nickel_string(&entry.source_rev);
    let entry_system_tag = entry.system.as_tag();

    let _ = writeln!(out, "    \"{escaped_name}\" = {{");
    let _ = writeln!(out, "      store_path = \"{escaped_store_path}\",");
    let _ = writeln!(out, "      blake3 = \"{escaped_blake3}\",");
    let _ = writeln!(out, "      system = '{entry_system_tag},");
    let _ = writeln!(out, "      source_rev = \"{escaped_source_rev}\",");
    if let Some(nar_hash) = &entry.nar_hash {
        let escaped_nar = escape_nickel_string(nar_hash);
        let _ = writeln!(out, "      nar_hash = \"{escaped_nar}\",");
    }
    let _ = writeln!(out, "    }},");
}

fn escape_nickel_string(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '%' if matches!(chars.peek(), Some('{')) => escaped.push_str("\\%"),
            other => escaped.push(other),
        }
    }
    debug_assert!(escaped.len() >= raw.len());
    debug_assert!(!escaped.contains('\n'));
    escaped
}

fn validate_source_rev_arg(rev: &str) -> Result<(), RunError> {
    let is_valid_len = rev.len() == 40 || rev.len() == 64;
    let is_lower_hex = rev.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !is_valid_len || !is_lower_hex {
        return Err(RunError::Eval(format!(
            "invalid --source-rev '{rev}': expected 40-char SHA-1 or 64-char SHA-256 lowercase hex"
        )));
    }
    debug_assert!(rev.len() == 40 || rev.len() == 64);
    debug_assert!(!rev.is_empty());
    Ok(())
}

fn validate_blake3_arg(package: &str, digest: &str) -> Result<(), RunError> {
    let is_lower_hex = digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if digest.len() != 64 || !is_lower_hex {
        return Err(RunError::Eval(format!(
            "invalid blake3 digest '{digest}' for package '{package}': expected 64-char lowercase hex"
        )));
    }
    debug_assert_eq!(digest.len(), 64);
    debug_assert!(is_lower_hex);
    Ok(())
}

fn validate_store_path_and_basename(package: &str, store_path: &str) -> Result<String, RunError> {
    if store_path.contains("..") {
        return Err(RunError::Eval(format!(
            "invalid store path '{store_path}' for package '{package}': path traversal '..' is forbidden"
        )));
    }
    StorePathRef::from_absolute_path(store_path.as_bytes()).map_err(|err| {
        RunError::Eval(format!(
            "invalid store path '{store_path}' for package '{package}': {err} (expected /nix/store/<32-nixbase32>-<name>)"
        ))
    })?;
    let Some(basename) = store_path.strip_prefix(NIX_STORE_PREFIX) else {
        return Err(RunError::Eval(format!(
            "invalid store path '{store_path}' for package '{package}': expected '/nix/store/' prefix"
        )));
    };
    if basename.is_empty() || basename.contains('/') || basename.contains('\\') {
        return Err(RunError::Eval(format!(
            "invalid store path '{store_path}' for package '{package}': expected canonical top-level /nix/store/<32>-<name>"
        )));
    }
    debug_assert!(store_path.starts_with(NIX_STORE_PREFIX));
    debug_assert!(!basename.contains('/'));
    Ok(basename.to_string())
}

fn load_manifest_entries(
    manifest_path: &Path,
    default_source_rev: &str,
    pending: &mut BTreeMap<String, PendingPackage>,
) -> Result<(), RunError> {
    assert!(!default_source_rev.is_empty());
    let metadata = fs::metadata(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading catalog manifest {}: {err}", manifest_path.display())))?;
    if !metadata.is_file() {
        return Err(RunError::Eval(format!("catalog manifest {} must be a regular file", manifest_path.display())));
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(RunError::Eval(format!(
            "catalog manifest {} ({} bytes) exceeds maximum of {MAX_MANIFEST_BYTES} bytes",
            manifest_path.display(),
            metadata.len()
        )));
    }
    let raw = fs::read_to_string(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading catalog manifest {}: {err}", manifest_path.display())))?;
    let parsed: ManifestFile = serde_json::from_str(&raw)
        .map_err(|err| RunError::Eval(format!("parsing catalog manifest {}: {err}", manifest_path.display())))?;

    for (name, detail) in parsed.0 {
        let _ = validate_store_path_and_basename(&name, &detail.store_path)?;
        let source_rev = detail.source_rev.unwrap_or_else(|| default_source_rev.to_string());
        insert_pending_package(pending, name, PendingPackage {
            store_path: detail.store_path,
            source_rev,
            blake3: detail.blake3,
            nar_hash: detail.nar_hash,
        })?;
    }
    debug_assert!(pending.len() <= MAX_CATALOG_PACKAGES);
    Ok(())
}

fn load_cli_pkg_entries(
    pkgs: &[String],
    default_source_rev: &str,
    pending: &mut BTreeMap<String, PendingPackage>,
) -> Result<(), RunError> {
    assert!(!default_source_rev.is_empty());
    for raw in pkgs {
        let Some((name, store_path)) = raw.split_once('=') else {
            return Err(RunError::Eval(format!("invalid --pkg '{raw}': expected '<name>=<store-path>'")));
        };
        if name.is_empty() {
            return Err(RunError::Eval(format!("invalid --pkg '{raw}': package name before '=' must not be empty")));
        }
        let _ = validate_store_path_and_basename(name, store_path)?;
        insert_pending_package(pending, name.to_string(), PendingPackage {
            store_path: store_path.to_string(),
            source_rev: default_source_rev.to_string(),
            blake3: None,
            nar_hash: None,
        })?;
    }
    debug_assert!(pending.len() <= MAX_CATALOG_PACKAGES);
    Ok(())
}

fn insert_pending_package(
    pending: &mut BTreeMap<String, PendingPackage>,
    name: String,
    spec: PendingPackage,
) -> Result<(), RunError> {
    assert!(!spec.store_path.is_empty());
    if pending.contains_key(&name) {
        return Err(RunError::Eval(format!("duplicate catalog package name '{name}'")));
    }
    if pending.len() >= MAX_CATALOG_PACKAGES {
        return Err(RunError::Eval(format!("catalog package count exceeds maximum of {MAX_CATALOG_PACKAGES}")));
    }
    pending.insert(name, spec);
    debug_assert!(pending.len() <= MAX_CATALOG_PACKAGES);
    Ok(())
}

fn resolve_entry_blake3(
    package: &str,
    spec: &PendingPackage,
    system: CatalogSystem,
    physical_store_dir: &Path,
    allow_synthetic_digest: bool,
) -> Result<String, RunError> {
    assert!(!package.is_empty());
    if let Some(pre_supplied) = &spec.blake3 {
        validate_blake3_arg(package, pre_supplied)?;
        return Ok(pre_supplied.clone());
    }

    let basename = validate_store_path_and_basename(package, &spec.store_path)?;
    let local_path = physical_store_dir.join(basename);
    match fs::symlink_metadata(&local_path) {
        Ok(_) => compute_tree_blake3(&local_path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if allow_synthetic_digest {
                Ok(compute_synthetic_blake3(system, package, &spec.store_path, &spec.source_rev))
            } else {
                Err(RunError::Eval(format!(
                    "store path '{}' for package '{package}' is not materialized locally at '{}'; \
                     provide a pre-computed 'blake3' digest in --from-manifest or pass --allow-synthetic-digest",
                    spec.store_path,
                    local_path.display()
                )))
            }
        }
        Err(err) => Err(RunError::Internal(format!(
            "inspecting store path '{}' for package '{package}' at '{}': {err}",
            spec.store_path,
            local_path.display()
        ))),
    }
}

fn compute_synthetic_blake3(system: CatalogSystem, package: &str, store_path: &str, source_rev: &str) -> String {
    debug_assert!(!package.is_empty());
    debug_assert!(!store_path.is_empty());
    let mut hasher = blake3::Hasher::new();
    hasher.update(CATALOG_SYNTHETIC_BLAKE3_DOMAIN);
    hasher.update(&[HASH_FIELD_SEPARATOR]);
    update_framed_bytes(&mut hasher, b"system", system.as_triple().as_bytes());
    update_framed_bytes(&mut hasher, b"package", package.as_bytes());
    update_framed_bytes(&mut hasher, b"store_path", store_path.as_bytes());
    update_framed_bytes(&mut hasher, b"source_rev", source_rev.as_bytes());
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(digest.len(), 64);
    digest
}

/// Compute a deterministic canonical BLAKE3 digest over a materialized file,
/// symlink, or directory tree (sorted relative paths, file mode bits, symlink
/// targets, and streamed file contents).
pub fn compute_tree_blake3(root: &Path) -> Result<String, RunError> {
    assert!(!root.as_os_str().is_empty(), "hash root path must not be empty");
    let root_meta = fs::symlink_metadata(root)
        .map_err(|err| RunError::Internal(format!("reading store path {}: {err}", root.display())))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(CATALOG_TREE_BLAKE3_DOMAIN);
    hasher.update(&[HASH_FIELD_SEPARATOR]);

    let mut total_bytes: u64 = 0;
    if root_meta.file_type().is_symlink() {
        hash_symlink_entry(&mut hasher, b"", root, &mut total_bytes)?;
    } else if root_meta.is_file() {
        hash_file_entry(&mut hasher, b"", root, &root_meta, &mut total_bytes)?;
    } else if root_meta.is_dir() {
        update_framed_bytes(&mut hasher, b"root", b"dir");
        let entries = collect_sorted_tree_entries(root)?;
        for (rel_path, full_path) in &entries {
            hash_tree_member(&mut hasher, rel_path, full_path, &mut total_bytes)?;
        }
    } else {
        return Err(RunError::Eval(format!("unsupported special file at store path {}", root.display())));
    }

    let digest = hasher.finalize().to_hex().to_string();
    assert_eq!(digest.len(), 64);
    assert!(total_bytes <= MAX_TREE_BYTES);
    Ok(digest)
}

fn collect_sorted_tree_entries(root: &Path) -> Result<Vec<(Vec<u8>, PathBuf)>, RunError> {
    assert!(root.is_dir());
    let mut collected: Vec<(Vec<u8>, PathBuf)> = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<u8>, u32)> = vec![(root.to_path_buf(), Vec::new(), 0)];

    while let Some((dir_path, rel_prefix, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(RunError::Eval(format!(
                "store path {} exceeds maximum directory nesting depth of {MAX_TREE_DEPTH}",
                root.display()
            )));
        }
        let mut children: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        let read_dir = fs::read_dir(&dir_path)
            .map_err(|err| RunError::Internal(format!("reading directory {}: {err}", dir_path.display())))?;
        for item in read_dir {
            let entry =
                item.map_err(|err| RunError::Internal(format!("reading entry in {}: {err}", dir_path.display())))?;
            let child_name = entry.file_name();
            let name_bytes = child_name.as_encoded_bytes();
            let mut rel_bytes = Vec::with_capacity(rel_prefix.len().saturating_add(name_bytes.len()).saturating_add(1));
            if !rel_prefix.is_empty() {
                rel_bytes.extend_from_slice(&rel_prefix);
                rel_bytes.push(b'/');
            }
            rel_bytes.extend_from_slice(name_bytes);
            children.push((rel_bytes, entry.path()));
        }
        children.sort_by(|left, right| left.0.cmp(&right.0));

        for (rel_bytes, child_path) in children {
            let count_u32 = u32::try_from(collected.len()).unwrap_or(u32::MAX);
            if count_u32 >= MAX_TREE_ENTRIES {
                return Err(RunError::Eval(format!(
                    "store path {} exceeds maximum entry count of {MAX_TREE_ENTRIES}",
                    root.display()
                )));
            }
            let meta = fs::symlink_metadata(&child_path)
                .map_err(|err| RunError::Internal(format!("reading metadata for {}: {err}", child_path.display())))?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let next_depth = depth
                    .checked_add(1)
                    .ok_or_else(|| RunError::Eval("directory depth counter overflow".to_string()))?;
                stack.push((child_path.clone(), rel_bytes.clone(), next_depth));
            }
            collected.push((rel_bytes, child_path));
        }
    }

    collected.sort_by(|left, right| left.0.cmp(&right.0));
    debug_assert!(u32::try_from(collected.len()).unwrap_or(u32::MAX) <= MAX_TREE_ENTRIES);
    Ok(collected)
}

fn hash_tree_member(
    hasher: &mut blake3::Hasher,
    rel_path: &[u8],
    full_path: &Path,
    total_bytes: &mut u64,
) -> Result<(), RunError> {
    assert!(!rel_path.is_empty());
    let meta = fs::symlink_metadata(full_path)
        .map_err(|err| RunError::Internal(format!("reading metadata for {}: {err}", full_path.display())))?;
    if meta.file_type().is_symlink() {
        hash_symlink_entry(hasher, rel_path, full_path, total_bytes)?;
    } else if meta.is_file() {
        hash_file_entry(hasher, rel_path, full_path, &meta, total_bytes)?;
    } else if meta.is_dir() {
        update_framed_bytes(hasher, b"path", rel_path);
        update_framed_bytes(hasher, b"kind", b"dir");
    } else {
        return Err(RunError::Eval(format!("unsupported special file in store path: {}", full_path.display())));
    }
    debug_assert!(*total_bytes <= MAX_TREE_BYTES);
    Ok(())
}

fn hash_symlink_entry(
    hasher: &mut blake3::Hasher,
    rel_path: &[u8],
    path: &Path,
    total_bytes: &mut u64,
) -> Result<(), RunError> {
    let target =
        fs::read_link(path).map_err(|err| RunError::Internal(format!("reading symlink {}: {err}", path.display())))?;
    let target_bytes = target.as_os_str().as_encoded_bytes();
    let target_len =
        u64::try_from(target_bytes.len()).map_err(|_| RunError::Eval("symlink target length overflow".to_string()))?;
    add_bounded_tree_bytes(total_bytes, target_len, path)?;
    update_framed_bytes(hasher, b"path", rel_path);
    update_framed_bytes(hasher, b"kind", b"symlink");
    update_framed_bytes(hasher, b"target", target_bytes);
    debug_assert!(*total_bytes <= MAX_TREE_BYTES);
    debug_assert!(!target_bytes.is_empty());
    Ok(())
}

fn hash_file_entry(
    hasher: &mut blake3::Hasher,
    rel_path: &[u8],
    path: &Path,
    meta: &fs::Metadata,
    total_bytes: &mut u64,
) -> Result<(), RunError> {
    assert!(meta.is_file());
    let expected_size = meta.len();
    add_bounded_tree_bytes(total_bytes, expected_size, path)?;

    update_framed_bytes(hasher, b"path", rel_path);
    update_framed_bytes(hasher, b"kind", b"file");
    let mode_bits = file_mode_bits(meta);
    update_framed_bytes(hasher, b"mode", &mode_bits.to_le_bytes());

    let mut file =
        fs::File::open(path).map_err(|err| RunError::Internal(format!("opening file {}: {err}", path.display())))?;
    hasher.update(b"content");
    hasher.update(&[HASH_FIELD_SEPARATOR]);
    hasher.update(&expected_size.to_le_bytes());

    let mut buffer = [0_u8; TREE_READ_BUFFER_BYTES];
    let mut observed: u64 = 0;
    loop {
        let read_count = file
            .read(&mut buffer)
            .map_err(|err| RunError::Internal(format!("reading file {}: {err}", path.display())))?;
        if read_count == 0 {
            break;
        }
        let chunk_len =
            u64::try_from(read_count).map_err(|_| RunError::Internal("file read chunk length overflow".to_string()))?;
        observed = observed
            .checked_add(chunk_len)
            .ok_or_else(|| RunError::Eval(format!("file size overflow while hashing {}", path.display())))?;
        hasher.update(&buffer[..read_count]);
    }

    if observed != expected_size {
        return Err(RunError::Eval(format!(
            "file {} changed size during BLAKE3 hashing (expected {expected_size} bytes, read {observed} bytes)",
            path.display()
        )));
    }
    assert_eq!(observed, expected_size);
    Ok(())
}

fn add_bounded_tree_bytes(total_bytes: &mut u64, added: u64, path: &Path) -> Result<(), RunError> {
    let next = total_bytes
        .checked_add(added)
        .ok_or_else(|| RunError::Eval(format!("byte count overflow while hashing {}", path.display())))?;
    if next > MAX_TREE_BYTES {
        return Err(RunError::Eval(format!(
            "store tree exceeds maximum hashed size of {MAX_TREE_BYTES} bytes at {}",
            path.display()
        )));
    }
    *total_bytes = next;
    debug_assert!(*total_bytes <= MAX_TREE_BYTES);
    debug_assert!(*total_bytes >= added);
    Ok(())
}

fn update_framed_bytes(hasher: &mut blake3::Hasher, label: &[u8], value: &[u8]) {
    debug_assert!(!label.is_empty());
    let len_u64 = u64::try_from(value.len()).unwrap_or(u64::MAX);
    debug_assert_eq!(len_u64 as usize, value.len());
    hasher.update(label);
    hasher.update(&[HASH_FIELD_SEPARATOR]);
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(value);
}

#[cfg(unix)]
fn file_mode_bits(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode_bits(metadata: &fs::Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}

fn write_stdout_output(content: &[u8]) -> Result<(), RunError> {
    assert!(!content.is_empty());
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(content)
        .map_err(|err| RunError::Internal(format!("writing catalog lock to stdout: {err}")))?;
    handle.flush().map_err(|err| RunError::Internal(format!("flushing catalog lock stdout: {err}")))?;
    debug_assert!(content.ends_with(b"\n"));
    Ok(())
}

fn write_atomic_output(out_path: &Path, content: &[u8]) -> Result<(), RunError> {
    assert!(!out_path.as_os_str().is_empty());
    assert!(!content.is_empty());
    let parent = match out_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("creating parent directory {} for catalog lock output: {err}", parent.display()))
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|err| {
        RunError::Internal(format!("creating temporary catalog lock file in {}: {err}", parent.display()))
    })?;
    temp.write_all(content)
        .map_err(|err| RunError::Internal(format!("writing catalog lock output {}: {err}", out_path.display())))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| RunError::Internal(format!("syncing catalog lock output {}: {err}", out_path.display())))?;
    temp.persist(out_path)
        .map_err(|err| RunError::Internal(format!("persisting catalog lock output {}: {err}", out_path.display())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command as ProcessCommand;

    use super::*;

    const SAMPLE_REV_SHA1: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_REV_SHA256: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const SAMPLE_BLAKE3_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_BLAKE3_B: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    const SAMPLE_NAR_SHA256: &str = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
    const BASH_STORE_PATH: &str = "/nix/store/00000000000000000000000000000000-bash-5.2";
    const COREUTILS_STORE_PATH: &str = "/nix/store/11111111111111111111111111111111-coreutils-9.5";
    const GCC_STORE_PATH: &str = "/nix/store/22222222222222222222222222222222-gcc-13.2";

    fn base_args(system: &str, source_rev: &str) -> CatalogLockArgs {
        CatalogLockArgs {
            system: system.to_string(),
            source_rev: source_rev.to_string(),
            pkgs: Vec::new(),
            from_manifest: None,
            format: CatalogFormat::Nickel,
            out: None,
            allow_synthetic_digest: false,
        }
    }

    fn materialize_store_fixture(store_root: &Path, store_path: &str, files: &[(&str, &[u8], bool)]) -> PathBuf {
        let basename = store_path.strip_prefix(NIX_STORE_PREFIX).unwrap();
        let pkg_dir = store_root.join(basename);
        fs::create_dir_all(&pkg_dir).unwrap();
        for (rel, bytes, is_exec) in files {
            let file_path = pkg_dir.join(rel);
            if let Some(parent) = file_path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&file_path, bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if *is_exec { 0o755 } else { 0o644 };
                fs::set_permissions(&file_path, fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = is_exec;
        }
        pkg_dir
    }

    #[test]
    fn json_output_roundtrips_through_crunch_glue_catalog_lock() {
        let temp = tempfile::tempdir().unwrap();
        let manifest_path = temp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            format!(
                r#"{{
                    "coreutils": {{
                        "store_path": "{COREUTILS_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3_B}",
                        "source_rev": "{SAMPLE_REV_SHA256}",
                        "nar_hash": "{SAMPLE_NAR_SHA256}"
                    }},
                    "bash": {{
                        "store_path": "{BASH_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3_A}"
                    }}
                }}"#
            ),
        )
        .unwrap();

        let mut args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        args.from_manifest = Some(manifest_path);
        args.format = CatalogFormat::Json;

        let lock = build_catalog_lock(&args).expect("manifest with pre-supplied blake3 builds without local store");
        let rendered = render_catalog_lock(&lock, CatalogFormat::Json).unwrap();
        let parsed = CatalogLock::from_json_str(&rendered).expect("rendered JSON must round-trip via crunch-glue");
        assert_eq!(parsed, lock);
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.system, CatalogSystem::X86_64Linux);
        assert_eq!(parsed.resolve("bash").unwrap().source_rev, SAMPLE_REV_SHA1);
        assert_eq!(parsed.resolve("coreutils").unwrap().source_rev, SAMPLE_REV_SHA256);
        assert_eq!(parsed.resolve("coreutils").unwrap().nar_hash.as_deref(), Some(SAMPLE_NAR_SHA256));
    }

    #[test]
    fn nickel_output_is_deterministic_sorted_and_hashes_real_tempdir_fixture() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();

        let bash_dir = materialize_store_fixture(&store_dir, BASH_STORE_PATH, &[
            ("bin/bash", b"#!/bin/sh\necho bash\n", true),
            ("share/doc/README", b"bash fixture\n", false),
        ]);
        #[cfg(unix)]
        std::os::unix::fs::symlink("bash", bash_dir.join("bin/sh")).unwrap();

        let coreutils_dir = materialize_store_fixture(&store_dir, COREUTILS_STORE_PATH, &[
            ("bin/cp", b"cp-binary", true),
            ("bin/ls", b"ls-binary", true),
        ]);

        let expected_bash_blake3 = compute_tree_blake3(&bash_dir).unwrap();
        let expected_coreutils_blake3 = compute_tree_blake3(&coreutils_dir).unwrap();
        assert_eq!(expected_bash_blake3.len(), 64);
        assert_eq!(expected_coreutils_blake3.len(), 64);
        assert_ne!(expected_bash_blake3, expected_coreutils_blake3);

        // Pass packages in reverse order to verify deterministic lexicographical sorting.
        let mut args = base_args("aarch64-linux", SAMPLE_REV_SHA256);
        args.pkgs = vec![
            format!("coreutils={COREUTILS_STORE_PATH}"),
            format!("bash={BASH_STORE_PATH}"),
        ];

        let lock = build_catalog_lock_in_store(&args, &store_dir).unwrap();
        let nickel_a = render_catalog_lock(&lock, CatalogFormat::Nickel).unwrap();
        let nickel_b = render_catalog_lock(&lock, CatalogFormat::Nickel).unwrap();
        assert_eq!(nickel_a, nickel_b, "Nickel rendering must be byte-for-byte deterministic");

        assert!(nickel_a.contains("schema_version = 1,"));
        assert!(nickel_a.contains("system = 'Aarch64Linux,"));
        let bash_pos = nickel_a.find("\"bash\" = {").expect("bash entry present");
        let coreutils_pos = nickel_a.find("\"coreutils\" = {").expect("coreutils entry present");
        assert!(bash_pos < coreutils_pos, "packages must be lexicographically sorted");
        assert!(nickel_a.contains(&format!("blake3 = \"{expected_bash_blake3}\",")));
        assert!(nickel_a.contains(&format!("blake3 = \"{expected_coreutils_blake3}\",")));

        // Verify mode sensitivity: changing executable bit changes the BLAKE3 digest.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(coreutils_dir.join("bin/cp"), fs::Permissions::from_mode(0o644)).unwrap();
            let modified_blake3 = compute_tree_blake3(&coreutils_dir).unwrap();
            assert_ne!(modified_blake3, expected_coreutils_blake3);
        }
    }

    #[test]
    fn tree_blake3_is_order_independent_and_supports_single_file_store_paths() {
        let temp = tempfile::tempdir().unwrap();
        let dir_a = temp.path().join("a");
        let dir_b = temp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        fs::write(dir_a.join("z.txt"), b"zeta").unwrap();
        fs::write(dir_a.join("a.txt"), b"alpha").unwrap();

        fs::write(dir_b.join("a.txt"), b"alpha").unwrap();
        fs::write(dir_b.join("z.txt"), b"zeta").unwrap();

        assert_eq!(compute_tree_blake3(&dir_a).unwrap(), compute_tree_blake3(&dir_b).unwrap());

        let single_file = temp.path().join("single-script");
        fs::write(&single_file, b"hello single store file").unwrap();
        let digest = compute_tree_blake3(&single_file).unwrap();
        assert_eq!(digest.len(), 64);
        assert_eq!(digest, compute_tree_blake3(&single_file).unwrap());
    }

    #[test]
    fn out_flag_writes_file_atomically_and_manifest_supports_short_string_entries() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        materialize_store_fixture(&store_dir, BASH_STORE_PATH, &[("bin/bash", b"bash", true)]);

        let manifest_path = temp.path().join("short-manifest.json");
        fs::write(&manifest_path, format!(r#"{{ "bash": "{BASH_STORE_PATH}" }}"#)).unwrap();

        let out_path = temp.path().join("nested/dir/catalog.lock.ncl");
        let mut args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        args.from_manifest = Some(manifest_path);
        args.out = Some(out_path.clone());

        run(
            &CatalogArgs {
                action: CatalogAction::Lock(args),
            },
            &store_dir,
        )
        .unwrap();
        let written = fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("schema_version = 1,"));
        assert!(written.contains("system = 'X86_64Linux,"));
        assert!(written.contains("\"bash\" = {"));
    }

    #[test]
    fn allow_synthetic_digest_enables_deterministic_unmaterialized_lock() {
        let temp = tempfile::tempdir().unwrap();
        let empty_store = temp.path().join("empty-store");
        fs::create_dir_all(&empty_store).unwrap();

        let mut args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        args.pkgs = vec![format!("bash={BASH_STORE_PATH}")];
        args.allow_synthetic_digest = true;

        let lock_a = build_catalog_lock_in_store(&args, &empty_store).unwrap();
        let lock_b = build_catalog_lock_in_store(&args, &empty_store).unwrap();
        assert_eq!(lock_a, lock_b);
        assert_eq!(lock_a.resolve("bash").unwrap().blake3.len(), 64);
    }

    #[test]
    fn negative_controls_reject_invalid_inputs_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        materialize_store_fixture(&store_dir, BASH_STORE_PATH, &[("bin/bash", b"bash", true)]);

        // 1. Empty package set.
        let empty_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        let err = build_catalog_lock_in_store(&empty_args, &store_dir).unwrap_err();
        assert!(err.message().contains("at least one package"), "{err}");

        // 2. Duplicate --pkg name.
        let mut dup_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        dup_args.pkgs = vec![
            format!("bash={BASH_STORE_PATH}"),
            format!("bash={COREUTILS_STORE_PATH}"),
        ];
        let err = build_catalog_lock_in_store(&dup_args, &store_dir).unwrap_err();
        assert!(err.message().contains("duplicate catalog package name 'bash'"), "{err}");

        // 3. Invalid store paths (bad prefix, bad hash length, traversal '..').
        for bad_path in [
            "/usr/bin/bash",
            "/nix/store/short-bash",
            "/nix/store/00000000000000000000000000000000-../evil",
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-bad-base32",
        ] {
            let mut bad_path_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
            bad_path_args.pkgs = vec![format!("bash={bad_path}")];
            let err = build_catalog_lock_in_store(&bad_path_args, &store_dir).unwrap_err();
            assert!(err.message().contains("invalid store path"), "expected error for {bad_path}, got: {err}");
        }

        // 4. Bad --system triple.
        for bad_sys in ["armv7-linux", "X86_64Linux", "x86_64-darwin", ""] {
            let mut bad_sys_args = base_args(bad_sys, SAMPLE_REV_SHA1);
            bad_sys_args.pkgs = vec![format!("bash={BASH_STORE_PATH}")];
            let err = build_catalog_lock_in_store(&bad_sys_args, &store_dir).unwrap_err();
            assert!(err.message().contains("unsupported --system"), "expected error for {bad_sys}, got: {err}");
        }

        // 5. Bad --source-rev.
        let mut bad_rev_args = base_args("x86_64-linux", "main");
        bad_rev_args.pkgs = vec![format!("bash={BASH_STORE_PATH}")];
        let err = build_catalog_lock_in_store(&bad_rev_args, &store_dir).unwrap_err();
        assert!(err.message().contains("invalid --source-rev"), "{err}");

        // 6. Non-hex blake3 in --from-manifest.
        let bad_hex_manifest = temp.path().join("bad-hex.json");
        fs::write(
            &bad_hex_manifest,
            format!(
                r#"{{ "bash": {{ "store_path": "{BASH_STORE_PATH}", "blake3": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz" }} }}"#
            ),
        )
        .unwrap();
        let mut bad_hex_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        bad_hex_args.from_manifest = Some(bad_hex_manifest);
        let err = build_catalog_lock_in_store(&bad_hex_args, &store_dir).unwrap_err();
        assert!(err.message().contains("invalid blake3 digest"), "{err}");

        // 7. Missing local path without pre-supplied blake3 digest and without --allow-synthetic-digest.
        let mut missing_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        missing_args.pkgs = vec![format!("gcc={GCC_STORE_PATH}")];
        let err = build_catalog_lock_in_store(&missing_args, &store_dir).unwrap_err();
        assert!(err.message().contains("not materialized locally"), "{err}");

        // 8. Duplicate package across --from-manifest and --pkg.
        let dup_manifest = temp.path().join("dup-manifest.json");
        fs::write(&dup_manifest, format!(r#"{{ "bash": "{BASH_STORE_PATH}" }}"#)).unwrap();
        let mut cross_dup = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        cross_dup.from_manifest = Some(dup_manifest);
        cross_dup.pkgs = vec![format!("bash={BASH_STORE_PATH}")];
        let err = build_catalog_lock_in_store(&cross_dup, &store_dir).unwrap_err();
        assert!(err.message().contains("duplicate catalog package name 'bash'"), "{err}");

        // 9. Duplicate key inside manifest JSON itself.
        let dup_json_manifest = temp.path().join("dup-json.json");
        fs::write(
            &dup_json_manifest,
            format!(r#"{{ "bash": "{BASH_STORE_PATH}", "bash": "{COREUTILS_STORE_PATH}" }}"#),
        )
        .unwrap();
        let mut dup_json_args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        dup_json_args.from_manifest = Some(dup_json_manifest);
        let err = build_catalog_lock_in_store(&dup_json_args, &store_dir).unwrap_err();
        assert!(err.message().contains("duplicate package 'bash'"), "{err}");
    }

    #[test]
    fn emitted_nickel_evaluates_cleanly_under_nickel_118_catalog_contract() {
        let Some(nickel_bin) = find_cached_nickel_118() else {
            eprintln!("skipping: no cached /nix/store/*-nickel-1.18*/bin/nickel found");
            return;
        };

        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        materialize_store_fixture(&store_dir, BASH_STORE_PATH, &[("bin/bash", b"bash-bin", true)]);

        let manifest_path = temp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            format!(
                r#"{{
                    "coreutils": {{
                        "store_path": "{COREUTILS_STORE_PATH}",
                        "blake3": "{SAMPLE_BLAKE3_B}",
                        "source_rev": "{SAMPLE_REV_SHA256}",
                        "nar_hash": "{SAMPLE_NAR_SHA256}"
                    }}
                }}"#
            ),
        )
        .unwrap();

        let mut args = base_args("x86_64-linux", SAMPLE_REV_SHA1);
        args.from_manifest = Some(manifest_path);
        args.pkgs = vec![format!("bash={BASH_STORE_PATH}")];

        let lock = build_catalog_lock_in_store(&args, &store_dir).unwrap();
        let nickel_lock = render_catalog_lock(&lock, CatalogFormat::Nickel).unwrap();
        let lock_file = temp.path().join("catalog.lock.ncl");
        fs::write(&lock_file, &nickel_lock).unwrap();

        let check_file = temp.path().join("check.ncl");
        fs::write(
            &check_file,
            format!(
                "let catalog = import \"catalog.ncl\" in\n\
                 let raw = import \"{}\" in\n\
                 let checked | catalog.CatalogLock = raw in\n\
                 {{\n\
                   lock = checked,\n\
                   bash_bin = catalog.bin checked \"bash\" \"bash\",\n\
                   roots = catalog.store_roots checked,\n\
                 }}\n",
                lock_file.display()
            ),
        )
        .unwrap();

        let lib_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("lib");
        let output = ProcessCommand::new(&nickel_bin)
            .args(["export", "--format", "json", "-I"])
            .arg(&lib_dir)
            .arg(&check_file)
            .output()
            .expect("invoke cached nickel 1.18");
        assert!(
            output.status.success(),
            "nickel 1.18 evaluation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let exported: serde_json::Value = serde_json::from_slice(&output.stdout).expect("parse nickel JSON output");
        assert_eq!(exported["bash_bin"], format!("{BASH_STORE_PATH}/bin/bash"));
        assert_eq!(exported["roots"], serde_json::json!([BASH_STORE_PATH, COREUTILS_STORE_PATH]));
        let roundtripped = CatalogLock::from_json_str(&exported["lock"].to_string()).unwrap();
        assert_eq!(roundtripped, lock);
    }

    #[test]
    fn cli_clap_parses_mantle_catalog_lock_flags_and_dispatches_end_to_end() {
        use clap::Parser as _;

        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("store");
        fs::create_dir_all(&store_dir).unwrap();
        materialize_store_fixture(&store_dir, BASH_STORE_PATH, &[("bin/bash", b"bash", true)]);

        let out_file = temp.path().join("out.json");
        let argv = vec![
            "mantle".to_string(),
            "--store".to_string(),
            store_dir.to_str().unwrap().to_string(),
            "catalog".to_string(),
            "lock".to_string(),
            "--system".to_string(),
            "x86_64-linux".to_string(),
            "--source-rev".to_string(),
            SAMPLE_REV_SHA1.to_string(),
            "--pkg".to_string(),
            format!("bash={BASH_STORE_PATH}"),
            "--format".to_string(),
            "json".to_string(),
            "--out".to_string(),
            out_file.to_str().unwrap().to_string(),
        ];
        let parsed = std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(move || crate::Args::try_parse_from(argv))
            .expect("spawn CLI parser test thread")
            .join()
            .expect("join CLI parser test thread")
            .expect("clap must parse mantle catalog lock");

        match &parsed.command {
            crate::Command::Catalog(catalog_args) => {
                assert_eq!(command_label(catalog_args), "catalog.lock");
                run(catalog_args, &parsed.store).expect("catalog lock command must succeed");
            }
            other => panic!("expected Command::Catalog, got {other:?}"),
        }

        let json = fs::read_to_string(&out_file).unwrap();
        let roundtripped = CatalogLock::from_json_str(&json).unwrap();
        assert_eq!(roundtripped.system, CatalogSystem::X86_64Linux);
        assert_eq!(roundtripped.resolve("bash").unwrap().store_path, BASH_STORE_PATH);
    }

    fn find_cached_nickel_118() -> Option<PathBuf> {
        let store = fs::read_dir("/nix/store").ok()?;
        let mut candidates: Vec<PathBuf> = store
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name_str = name.to_str()?;
                if name_str.contains("-nickel-1.18") {
                    let bin = entry.path().join("bin/nickel");
                    if bin.is_file() {
                        return Some(bin);
                    }
                }
                None
            })
            .collect();
        candidates.sort();
        candidates.into_iter().next()
    }
}
