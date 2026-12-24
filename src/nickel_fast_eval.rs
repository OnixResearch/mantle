#![forbid(unsafe_code)]

//! In-process fast Nickel evaluation with multi-tier BLAKE3 caching, Rayon
//! parallel field projection, fail-closed `--allow-root` import confinement,
//! warm RAM daemon RPC support, and Aspen Iroh QUIC fleet eval caching.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crunch_eval::EvalCacheStatus;
use crunch_eval::EvalTarget;
use crunch_eval::IncrementalEvalCache;
use crunch_eval::eval_cache::EMBEDDED_NICKEL_VERSION;
use crunch_eval::eval_cache::EVAL_CACHE_SCHEMA_VERSION;
use crunch_eval::eval_cache::MAX_CACHE_ENTRY_BYTES;
use crunch_eval::evaluate_attr_to_canonical_json;
use crunch_eval::evaluate_to_canonical_json;
use crunch_eval::stdlib::stdlib_import_path;
use crunch_eval::watch_imports::source_dependencies;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use rayon::prelude::IntoParallelRefIterator;
use rayon::prelude::ParallelIterator;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::rust_cache_cas_cmd::RankedCasSession;
use crate::rust_cache_cas_cmd::fetch_cas_object_with_session;

/// Stable receipt schema emitted by `mantle eval --receipt`.
pub const NICKEL_EVAL_RECEIPT_SCHEMA: &str = "mantle.nickel-eval-receipt.v1";

/// Domain separator and manifest schema for Aspen Iroh QUIC fleet eval cache entries.
pub const NICKEL_EVAL_FLEET_SCHEMA: &str = "mantle.nickel-eval-cas.v1";

const ATTR_KEY_DOMAIN: &[u8] = b"mantle.nickel-eval-attr.v1\0";
const DEFAULT_MAX_PROJECTION_MEMORY_ENTRIES: usize = 256;
const BLAKE3_HEX_LEN: usize = 64;

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Cache tier that satisfied a fast Nickel evaluation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NickelEvalCacheStatus {
    /// Served directly from warm in-memory RAM inside `mantle fast-daemon`.
    HitMemory,
    /// Loaded and BLAKE3-verified from the local persistent disk cache.
    HitDisk,
    /// Fetched and BLAKE3-verified from the Aspen Iroh QUIC fleet eval cache.
    HitFleet,
    /// Fresh in-process Nickel evaluation via `crunch_eval`.
    Miss,
}

impl From<EvalCacheStatus> for NickelEvalCacheStatus {
    fn from(status: EvalCacheStatus) -> Self {
        match status {
            EvalCacheStatus::HitMemory => Self::HitMemory,
            EvalCacheStatus::HitDisk => Self::HitDisk,
            EvalCacheStatus::Miss => Self::Miss,
        }
    }
}

/// Receipt emitted by `mantle eval --receipt` and `mantle-fast eval --receipt`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NickelEvalReceipt {
    pub schema: String,
    pub status: String,
    pub file: String,
    pub cache_status: NickelEvalCacheStatus,
    pub fleet_cache_hit: bool,
    pub closure_blake3: String,
    pub elapsed_ms: f64,
    pub nix_invocations: u32,
    pub nickel_subprocesses: u32,
    pub value: serde_json::Value,
}

/// Structured result of an in-process fast Nickel evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct NickelFastEvalResult {
    pub json: String,
    pub cache_status: NickelEvalCacheStatus,
    pub fleet_cache_hit: bool,
    pub closure_blake3: String,
    pub elapsed_ms: f64,
    pub nix_invocations: u32,
    pub nickel_subprocesses: u32,
}

impl NickelFastEvalResult {
    /// Wrap the canonical JSON result into the stable `mantle.nickel-eval-receipt.v1` schema.
    pub fn into_receipt(self, file: &Path) -> Result<NickelEvalReceipt, RunError> {
        let value: serde_json::Value = serde_json::from_str(&self.json)
            .map_err(|err| RunError::Eval(format!("parsing canonical Nickel JSON output: {err}")))?;
        Ok(NickelEvalReceipt {
            schema: NICKEL_EVAL_RECEIPT_SCHEMA.to_string(),
            status: "ok".to_string(),
            file: file.display().to_string(),
            cache_status: self.cache_status,
            fleet_cache_hit: self.fleet_cache_hit,
            closure_blake3: self.closure_blake3,
            elapsed_ms: self.elapsed_ms,
            nix_invocations: self.nix_invocations,
            nickel_subprocesses: self.nickel_subprocesses,
            value,
        })
    }

    /// Render the stdout payload (`--receipt` JSON envelope or bare canonical JSON value).
    pub fn render_stdout(&self, file: &Path, is_receipt: bool) -> Result<String, RunError> {
        if !is_receipt {
            return Ok(format!("{}\n", self.json));
        }
        let receipt = self.clone().into_receipt(file)?;
        let encoded = serde_json::to_string(&receipt)
            .map_err(|err| RunError::Internal(format!("serializing Nickel eval receipt: {err}")))?;
        Ok(format!("{encoded}\n"))
    }
}

/// Bounded in-memory RAM cache for projected (`--field` / `--fields`) and fleet-mirrored
/// Nickel evaluations inside `mantle fast-daemon`.
#[derive(Debug)]
pub struct ProjectionMemoryCache {
    entries: BTreeMap<String, String>,
    insertion_order: VecDeque<String>,
    max_entries: usize,
}

impl Default for ProjectionMemoryCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectionMemoryCache {
    /// Create a bounded in-memory projection cache with the default entry cap.
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            max_entries: DEFAULT_MAX_PROJECTION_MEMORY_ENTRIES,
        }
    }

    /// Look up a cached canonical JSON payload by its 64-char BLAKE3 cache key.
    pub fn get(&self, cache_key: &str) -> Option<String> {
        self.entries.get(cache_key).cloned()
    }

    /// Insert or update a cached canonical JSON payload while enforcing the entry cap.
    pub fn insert(&mut self, cache_key: String, json: String) {
        assert!(self.max_entries >= 1, "projection cache max_entries must be at least 1");
        if let Some(existing) = self.entries.get_mut(&cache_key) {
            *existing = json;
            return;
        }
        while self.entries.len() >= self.max_entries {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.insertion_order.push_back(cache_key.clone());
        self.entries.insert(cache_key, json);
        debug_assert!(self.entries.len() <= self.max_entries);
    }
}

/// Request parameters for [`eval_nickel_fast`] and [`run_cli_eval`].
pub struct NickelFastEvalRequest<'a> {
    pub file: &'a Path,
    pub field: Option<&'a str>,
    pub fields: &'a [String],
    pub import_paths: &'a [PathBuf],
    pub allow_roots: &'a [PathBuf],
    pub cache_dir: Option<&'a Path>,
    pub is_no_cache: bool,
    pub peers: Option<&'a Path>,
    pub host: Option<&'a str>,
    pub is_receipt: bool,
    pub stdlib_dir_override: Option<&'a Path>,
    pub ram_cache: Option<&'a Mutex<IncrementalEvalCache>>,
    pub projection_ram_cache: Option<&'a Mutex<ProjectionMemoryCache>>,
    pub(crate) existing_cas_session: Option<&'a RankedCasSession>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskCacheEnvelope {
    schema_version: String,
    nickel_version: String,
    cache_key: String,
    json_blake3: String,
    json: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FleetEvalManifest {
    schema: String,
    fleet_key: String,
    cache_key: String,
    json_blake3: String,
    bytes: usize,
}

struct EvalOutput {
    json: String,
    cache_status: NickelEvalCacheStatus,
    is_fleet_hit: bool,
    closure_blake3: String,
}

/// Resolve the default persistent BLAKE3 disk cache directory for `mantle eval`.
pub fn default_nickel_eval_cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("mantle").join("nickel-eval-v1");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("nickel-eval-v1");
    }
    PathBuf::from("/tmp/mantle-nickel-eval-cache")
}

/// Compute the deterministic 64-hex BLAKE3 Aspen fleet eval cache key from a local closure key.
pub fn compute_fleet_eval_key(cache_key: &str) -> String {
    assert!(is_valid_blake3_hex(cache_key), "cache_key must be 64-char lowercase BLAKE3 hex");
    let mut hasher = blake3::Hasher::new();
    hasher.update(NICKEL_EVAL_FLEET_SCHEMA.as_bytes());
    hasher.update(&[0]);
    hasher.update(cache_key.as_bytes());
    let key = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(key.len(), BLAKE3_HEX_LEN);
    key
}

/// Verify that the root file and every transitive import discovered by
/// `crunch_eval::watch_imports::source_dependencies` canonicalizes inside one of
/// `allow_roots` or `stdlib_dir`. Fails closed on any escape or unreadable import.
pub fn verify_allow_roots_confinement(
    entry: &Path,
    search_dirs: &[OsString],
    allow_roots: &[PathBuf],
    stdlib_dir: &Path,
) -> Result<Vec<PathBuf>, RunError> {
    assert!(!allow_roots.is_empty(), "allow_roots must be non-empty when checking confinement");
    let mut canonical_roots = Vec::with_capacity(allow_roots.len());
    for root in allow_roots {
        let canonical = std::fs::canonicalize(root).map_err(|err| {
            RunError::Eval(format!("hermetic confinement root '{}' is unreadable: {err}", root.display()))
        })?;
        if !canonical.is_dir() {
            return Err(RunError::Eval(format!(
                "hermetic confinement root '{}' must be a directory",
                canonical.display()
            )));
        }
        canonical_roots.push(canonical);
    }
    let canonical_stdlib = std::fs::canonicalize(stdlib_dir).map_err(|err| {
        RunError::Eval(format!("embedded stdlib directory '{}' is unreadable: {err}", stdlib_dir.display()))
    })?;

    let dependencies = source_dependencies(entry, search_dirs)
        .map_err(|err| RunError::Eval(format!("resolving Nickel import closure for confinement: {err}")))?;
    if dependencies.is_empty() {
        return Err(RunError::Eval("hermetic confinement check yielded an empty dependency closure".to_string()));
    }

    for dep in &dependencies {
        let canonical_dep = std::fs::canonicalize(dep).map_err(|err| {
            RunError::Eval(format!("hermetic confinement failed to resolve '{}': {err}", dep.display()))
        })?;
        let is_allowed = canonical_roots.iter().any(|root| canonical_dep.starts_with(root))
            || canonical_dep.starts_with(&canonical_stdlib);
        if !is_allowed {
            return Err(RunError::Eval(format!(
                "hermetic import confinement violation: '{}' escapes configured --allow-root",
                canonical_dep.display()
            )));
        }
    }

    Ok(dependencies)
}

/// Execute `mantle eval` and write either the canonical JSON value or `--receipt` JSON to stdout.
pub fn run_cli_eval(request: &NickelFastEvalRequest<'_>) -> Result<(), RunError> {
    let result = eval_nickel_fast(request)?;
    let rendered = result.render_stdout(request.file, request.is_receipt)?;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(rendered.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|err| RunError::Internal(format!("writing Nickel eval output: {err}")))?;
    Ok(())
}

/// Evaluate a Nickel file in-process with multi-tier caching, optional projection,
/// fail-closed `--allow-root` confinement, and optional Aspen Iroh QUIC fleet cache.
pub fn eval_nickel_fast(request: &NickelFastEvalRequest<'_>) -> Result<NickelFastEvalResult, RunError> {
    let start = Instant::now();
    if request.field.is_some() && !request.fields.is_empty() {
        return Err(RunError::Eval("--field and --fields cannot be combined".to_string()));
    }
    if request.peers.is_some() != request.host.is_some() {
        return Err(RunError::Eval("--peers and --host must be provided together".to_string()));
    }

    let stdlib_dir = resolve_stdlib_dir(request.stdlib_dir_override)?;
    let search_dirs = assemble_search_dirs(&stdlib_dir, request.import_paths);

    if !request.allow_roots.is_empty() {
        let _confined = verify_allow_roots_confinement(request.file, &search_dirs, request.allow_roots, &stdlib_dir)?;
    }

    let owned_session = if request.existing_cas_session.is_none() {
        request
            .peers
            .zip(request.host)
            .and_then(|(peers, host)| RankedCasSession::open(peers, host, Some("rust-cache")).ok())
    } else {
        None
    };
    let fleet_session = request.existing_cas_session.or(owned_session.as_ref());
    let disk_dir = if request.is_no_cache {
        None
    } else {
        Some(request.cache_dir.map(Path::to_path_buf).unwrap_or_else(default_nickel_eval_cache_dir))
    };

    let output = if let Some(dot_path) = request.field {
        eval_single_field(
            request.file,
            &search_dirs,
            dot_path,
            disk_dir.as_deref(),
            request.is_no_cache,
            request.projection_ram_cache,
            fleet_session,
        )?
    } else if !request.fields.is_empty() {
        eval_multi_fields(
            request.file,
            &search_dirs,
            request.fields,
            disk_dir.as_deref(),
            request.is_no_cache,
            request.projection_ram_cache,
            fleet_session,
        )?
    } else {
        eval_full_file(
            request.file,
            &search_dirs,
            disk_dir.as_deref(),
            request.is_no_cache,
            request.ram_cache,
            request.projection_ram_cache,
            fleet_session,
        )?
    };

    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    debug_assert_eq!(output.closure_blake3.len(), BLAKE3_HEX_LEN);
    Ok(NickelFastEvalResult {
        json: output.json,
        cache_status: output.cache_status,
        fleet_cache_hit: output.is_fleet_hit,
        closure_blake3: output.closure_blake3,
        elapsed_ms,
        nix_invocations: 0,
        nickel_subprocesses: 0,
    })
}

fn resolve_stdlib_dir(override_dir: Option<&Path>) -> Result<PathBuf, RunError> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    stdlib_import_path().map_err(|err| RunError::Internal(format!("resolving embedded Nickel stdlib: {err}")))
}

fn assemble_search_dirs(stdlib_dir: &Path, extra_paths: &[PathBuf]) -> Vec<OsString> {
    let mut dirs = Vec::with_capacity(extra_paths.len().saturating_add(1));
    dirs.push(stdlib_dir.as_os_str().to_owned());
    for extra in extra_paths {
        dirs.push(extra.as_os_str().to_owned());
    }
    dirs
}

fn parse_attr_segments(dot_path: &str) -> Result<Vec<String>, RunError> {
    let trimmed = dot_path.trim();
    if trimmed.is_empty() {
        return Err(RunError::Eval("--field path must not be empty".to_string()));
    }
    let mut segments = Vec::new();
    for raw in trimmed.split('.') {
        let seg = raw.trim();
        if seg.is_empty() {
            return Err(RunError::Eval(format!("invalid --field path '{dot_path}': empty attribute segment")));
        }
        segments.push(seg.to_string());
    }
    assert!(!segments.is_empty());
    Ok(segments)
}

fn normalize_fields_list(fields: &[String]) -> Result<Vec<String>, RunError> {
    let mut normalized = Vec::new();
    for entry in fields {
        for part in entry.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return Err(RunError::Eval("--fields contains an empty field name".to_string()));
            }
            let _ = parse_attr_segments(trimmed)?;
            normalized.push(trimmed.to_string());
        }
    }
    if normalized.is_empty() {
        return Err(RunError::Eval("--fields must specify at least one field".to_string()));
    }
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

fn derive_attr_cache_key(base_closure_key: &str, segments: &[String]) -> String {
    assert!(is_valid_blake3_hex(base_closure_key), "base closure key must be 64-char BLAKE3 hex");
    assert!(!segments.is_empty(), "attribute path segments must not be empty");
    let mut hasher = blake3::Hasher::new();
    hasher.update(ATTR_KEY_DOMAIN);
    hasher.update(base_closure_key.as_bytes());
    for seg in segments {
        let seg_len = u64::try_from(seg.len()).unwrap_or(u64::MAX);
        hasher.update(&seg_len.to_le_bytes());
        hasher.update(seg.as_bytes());
    }
    let digest = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    digest
}

fn eval_full_file(
    entry: &Path,
    search_dirs: &[OsString],
    disk_dir: Option<&Path>,
    is_no_cache: bool,
    ram_cache: Option<&Mutex<IncrementalEvalCache>>,
    projection_ram_cache: Option<&Mutex<ProjectionMemoryCache>>,
    fleet_session: Option<&RankedCasSession>,
) -> Result<EvalOutput, RunError> {
    if is_no_cache {
        let snapshot_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &EvalTarget::FullJson)
            .ok()
            .map(|(key, _)| key);
        if let (Some(session), Some(cache_key)) = (fleet_session, snapshot_key.as_deref()) {
            let fleet_key = compute_fleet_eval_key(cache_key);
            if let Some(json) = try_fetch_fleet_eval(session, &fleet_key, cache_key) {
                return Ok(EvalOutput {
                    json,
                    cache_status: NickelEvalCacheStatus::HitFleet,
                    is_fleet_hit: true,
                    closure_blake3: cache_key.to_string(),
                });
            }
        }
        let json = evaluate_to_canonical_json(entry, search_dirs).map_err(|err| RunError::Eval(err.to_string()))?;
        let closure_blake3 = snapshot_key.unwrap_or_else(|| blake3::hash(json.as_bytes()).to_hex().to_string());
        if let Some(session) = fleet_session {
            let fleet_key = compute_fleet_eval_key(&closure_blake3);
            try_publish_fleet_eval(session, &fleet_key, &closure_blake3, &json);
        }
        return Ok(EvalOutput {
            json,
            cache_status: NickelEvalCacheStatus::Miss,
            is_fleet_hit: false,
            closure_blake3,
        });
    }

    let snapshot_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &EvalTarget::FullJson)
        .ok()
        .map(|(key, _)| key);

    // Check daemon warm RAM + disk before probing Aspen fleet cache when fleet caching is enabled.
    if let (Some(session), Some(cache_key)) = (fleet_session, snapshot_key.as_deref()) {
        let has_disk_entry = disk_dir.is_some_and(|dir| dir.join(format!("{cache_key}.json")).is_file());
        let ram_hit = projection_ram_cache.and_then(|rc| rc.lock().ok()).and_then(|guard| guard.get(cache_key));
        if let Some(json) = ram_hit {
            return Ok(EvalOutput {
                json,
                cache_status: NickelEvalCacheStatus::HitMemory,
                is_fleet_hit: false,
                closure_blake3: cache_key.to_string(),
            });
        }
        if !has_disk_entry {
            let fleet_key = compute_fleet_eval_key(cache_key);
            if let Some(json) = try_fetch_fleet_eval(session, &fleet_key, cache_key) {
                if let Some(dir) = disk_dir {
                    let _ = write_disk_cache_envelope(dir, cache_key, &json);
                }
                if let Some(rc) = projection_ram_cache
                    && let Ok(mut guard) = rc.lock()
                {
                    guard.insert(cache_key.to_string(), json.clone());
                }
                return Ok(EvalOutput {
                    json,
                    cache_status: NickelEvalCacheStatus::HitFleet,
                    is_fleet_hit: true,
                    closure_blake3: cache_key.to_string(),
                });
            }
        }
    }

    // Use the persistent daemon `IncrementalEvalCache` whenever its disk directory matches.
    let use_shared_ram =
        ram_cache.is_some_and(|shared| shared.lock().ok().is_some_and(|guard| guard.disk_dir() == disk_dir));

    if use_shared_ram && let Some(shared) = ram_cache {
        let cached = {
            let mut guard =
                shared.lock().map_err(|_| RunError::Internal("nickel eval RAM cache mutex poisoned".to_string()))?;
            guard.eval_file_to_json(entry, search_dirs).map_err(|err| RunError::Eval(err.to_string()))?
        };
        if let Some(rc) = projection_ram_cache
            && let Ok(mut guard) = rc.lock()
        {
            guard.insert(cached.cache_key.clone(), cached.json.clone());
        }
        if cached.status == EvalCacheStatus::Miss
            && let Some(session) = fleet_session
        {
            let fleet_key = compute_fleet_eval_key(&cached.cache_key);
            try_publish_fleet_eval(session, &fleet_key, &cached.cache_key, &cached.json);
        }
        return Ok(EvalOutput {
            json: cached.json,
            cache_status: cached.status.into(),
            is_fleet_hit: false,
            closure_blake3: cached.cache_key,
        });
    }

    // Custom `--cache-dir` inside daemon: consult projection RAM cache first for `<1 ms` warm hits.
    if let (Some(rc), Some(cache_key)) = (projection_ram_cache, snapshot_key.as_deref())
        && let Ok(guard) = rc.lock()
        && let Some(json) = guard.get(cache_key)
    {
        return Ok(EvalOutput {
            json,
            cache_status: NickelEvalCacheStatus::HitMemory,
            is_fleet_hit: false,
            closure_blake3: cache_key.to_string(),
        });
    }

    let mut local_cache = match disk_dir {
        Some(dir) => IncrementalEvalCache::with_disk_dir(dir),
        None => IncrementalEvalCache::new(),
    };
    let cached = local_cache.eval_file_to_json(entry, search_dirs).map_err(|err| RunError::Eval(err.to_string()))?;
    if let Some(rc) = projection_ram_cache
        && let Ok(mut guard) = rc.lock()
    {
        guard.insert(cached.cache_key.clone(), cached.json.clone());
    }
    if cached.status == EvalCacheStatus::Miss
        && let Some(session) = fleet_session
    {
        let fleet_key = compute_fleet_eval_key(&cached.cache_key);
        try_publish_fleet_eval(session, &fleet_key, &cached.cache_key, &cached.json);
    }
    Ok(EvalOutput {
        json: cached.json,
        cache_status: cached.status.into(),
        is_fleet_hit: false,
        closure_blake3: cached.cache_key,
    })
}

fn eval_single_field(
    entry: &Path,
    search_dirs: &[OsString],
    dot_path: &str,
    disk_dir: Option<&Path>,
    is_no_cache: bool,
    projection_ram_cache: Option<&Mutex<ProjectionMemoryCache>>,
    fleet_session: Option<&RankedCasSession>,
) -> Result<EvalOutput, RunError> {
    let segments = parse_attr_segments(dot_path)?;
    let pre_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &EvalTarget::FullJson)
        .ok()
        .map(|(base_key, _)| derive_attr_cache_key(&base_key, &segments));

    if !is_no_cache
        && let Some(cache_key) = pre_key.as_deref()
        && let Some(hit) = lookup_cached_projection(cache_key, disk_dir, projection_ram_cache, fleet_session)
    {
        return Ok(hit);
    }
    if is_no_cache && let (Some(session), Some(cache_key)) = (fleet_session, pre_key.as_deref()) {
        let fleet_key = compute_fleet_eval_key(cache_key);
        if let Some(json) = try_fetch_fleet_eval(session, &fleet_key, cache_key) {
            return Ok(EvalOutput {
                json,
                cache_status: NickelEvalCacheStatus::HitFleet,
                is_fleet_hit: true,
                closure_blake3: cache_key.to_string(),
            });
        }
    }

    let json = evaluate_attr_to_canonical_json(entry, search_dirs, &segments)
        .map_err(|err| RunError::Eval(err.to_string()))?;

    let post_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &EvalTarget::FullJson)
        .ok()
        .map(|(base_key, _)| derive_attr_cache_key(&base_key, &segments));
    let closure_blake3 =
        admit_projection_result(pre_key, post_key, &json, disk_dir, is_no_cache, projection_ram_cache, fleet_session);

    Ok(EvalOutput {
        json,
        cache_status: NickelEvalCacheStatus::Miss,
        is_fleet_hit: false,
        closure_blake3,
    })
}

fn eval_multi_fields(
    entry: &Path,
    search_dirs: &[OsString],
    raw_fields: &[String],
    disk_dir: Option<&Path>,
    is_no_cache: bool,
    projection_ram_cache: Option<&Mutex<ProjectionMemoryCache>>,
    fleet_session: Option<&RankedCasSession>,
) -> Result<EvalOutput, RunError> {
    let fields = normalize_fields_list(raw_fields)?;
    let target = EvalTarget::selected_roots(fields.iter().cloned());
    let pre_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &target).ok().map(|(key, _)| key);

    if !is_no_cache
        && let Some(cache_key) = pre_key.as_deref()
        && let Some(hit) = lookup_cached_projection(cache_key, disk_dir, projection_ram_cache, fleet_session)
    {
        return Ok(hit);
    }
    if is_no_cache && let (Some(session), Some(cache_key)) = (fleet_session, pre_key.as_deref()) {
        let fleet_key = compute_fleet_eval_key(cache_key);
        if let Some(json) = try_fetch_fleet_eval(session, &fleet_key, cache_key) {
            return Ok(EvalOutput {
                json,
                cache_status: NickelEvalCacheStatus::HitFleet,
                is_fleet_hit: true,
                closure_blake3: cache_key.to_string(),
            });
        }
    }

    let json = eval_fields_parallel_uncached(entry, search_dirs, &fields)?;

    let post_key = IncrementalEvalCache::compute_cache_key(entry, search_dirs, &target).ok().map(|(key, _)| key);
    let closure_blake3 =
        admit_projection_result(pre_key, post_key, &json, disk_dir, is_no_cache, projection_ram_cache, fleet_session);

    Ok(EvalOutput {
        json,
        cache_status: NickelEvalCacheStatus::Miss,
        is_fleet_hit: false,
        closure_blake3,
    })
}

fn eval_fields_parallel_uncached(
    entry: &Path,
    search_dirs: &[OsString],
    fields: &[String],
) -> Result<String, RunError> {
    assert!(!fields.is_empty(), "fields must not be empty");
    let evaluated: Result<Vec<(String, serde_json::Value)>, RunError> = fields
        .par_iter()
        .map(|field| {
            let segments = parse_attr_segments(field)?;
            let field_json = evaluate_attr_to_canonical_json(entry, search_dirs, &segments)
                .map_err(|err| RunError::Eval(format!("evaluating field '{field}': {err}")))?;
            let value: serde_json::Value = serde_json::from_str(&field_json)
                .map_err(|err| RunError::Eval(format!("parsing field '{field}' JSON: {err}")))?;
            Ok((field.clone(), value))
        })
        .collect();

    let pairs = evaluated?;
    let mut ordered = BTreeMap::new();
    for (field, value) in pairs {
        ordered.insert(field, value);
    }
    debug_assert_eq!(ordered.len(), fields.len());
    serde_json::to_string(&ordered)
        .map_err(|err| RunError::Internal(format!("serializing parallel Nickel fields JSON: {err}")))
}

fn lookup_cached_projection(
    cache_key: &str,
    disk_dir: Option<&Path>,
    projection_ram_cache: Option<&Mutex<ProjectionMemoryCache>>,
    fleet_session: Option<&RankedCasSession>,
) -> Option<EvalOutput> {
    if let Some(rc) = projection_ram_cache
        && let Ok(guard) = rc.lock()
        && let Some(json) = guard.get(cache_key)
    {
        return Some(EvalOutput {
            json,
            cache_status: NickelEvalCacheStatus::HitMemory,
            is_fleet_hit: false,
            closure_blake3: cache_key.to_string(),
        });
    }

    if let Some(dir) = disk_dir
        && let Some(json) = read_disk_cache_envelope(dir, cache_key)
    {
        if let Some(rc) = projection_ram_cache
            && let Ok(mut guard) = rc.lock()
        {
            guard.insert(cache_key.to_string(), json.clone());
        }
        return Some(EvalOutput {
            json,
            cache_status: NickelEvalCacheStatus::HitDisk,
            is_fleet_hit: false,
            closure_blake3: cache_key.to_string(),
        });
    }

    if let Some(session) = fleet_session {
        let fleet_key = compute_fleet_eval_key(cache_key);
        if let Some(json) = try_fetch_fleet_eval(session, &fleet_key, cache_key) {
            if let Some(dir) = disk_dir {
                let _ = write_disk_cache_envelope(dir, cache_key, &json);
            }
            if let Some(rc) = projection_ram_cache
                && let Ok(mut guard) = rc.lock()
            {
                guard.insert(cache_key.to_string(), json.clone());
            }
            return Some(EvalOutput {
                json,
                cache_status: NickelEvalCacheStatus::HitFleet,
                is_fleet_hit: true,
                closure_blake3: cache_key.to_string(),
            });
        }
    }

    None
}

fn admit_projection_result(
    pre_key: Option<String>,
    post_key: Option<String>,
    json: &str,
    disk_dir: Option<&Path>,
    is_no_cache: bool,
    projection_ram_cache: Option<&Mutex<ProjectionMemoryCache>>,
    fleet_session: Option<&RankedCasSession>,
) -> String {
    let Some(cache_key) = pre_key else {
        return blake3::hash(json.as_bytes()).to_hex().to_string();
    };
    let is_stable = post_key.as_deref() == Some(cache_key.as_str());
    if is_stable {
        if !is_no_cache {
            if let Some(rc) = projection_ram_cache
                && let Ok(mut guard) = rc.lock()
            {
                guard.insert(cache_key.clone(), json.to_string());
            }
            if let Some(dir) = disk_dir {
                let _ = write_disk_cache_envelope(dir, &cache_key, json);
            }
        }
        if let Some(session) = fleet_session {
            let fleet_key = compute_fleet_eval_key(&cache_key);
            try_publish_fleet_eval(session, &fleet_key, &cache_key, json);
        }
    }
    cache_key
}

fn try_fetch_fleet_eval(session: &RankedCasSession, fleet_key: &str, expected_cache_key: &str) -> Option<String> {
    let (_peer, raw_manifest) = session.get_keyed_json(CasKeyedNamespace::EvalCache, fleet_key)?;
    let manifest: FleetEvalManifest = serde_json::from_slice(&raw_manifest).ok()?;
    if manifest.schema != NICKEL_EVAL_FLEET_SCHEMA
        || manifest.fleet_key != fleet_key
        || manifest.cache_key != expected_cache_key
        || !is_valid_blake3_hex(&manifest.json_blake3)
    {
        return None;
    }

    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_dir = std::env::temp_dir();
    let tmp_path = tmp_dir.join(format!("mantle-fleet-eval-{}-{}-{nonce}.json", &fleet_key[..16], std::process::id()));

    let fetched = fetch_cas_object_with_session(session, &manifest.json_blake3, &tmp_path);
    let bytes = match fetched {
        Ok(_summary) => read_bounded_file(&tmp_path, MAX_CACHE_ENTRY_BYTES),
        Err(_) => None,
    };
    let _ = std::fs::remove_file(&tmp_path);

    let payload = bytes?;
    if payload.len() != manifest.bytes {
        return None;
    }
    let actual_digest = blake3::hash(&payload).to_hex();
    if actual_digest.as_str() != manifest.json_blake3 {
        return None;
    }
    let json = String::from_utf8(payload).ok()?;
    serde_json::from_str::<serde::de::IgnoredAny>(&json).ok()?;
    Some(json)
}

fn try_publish_fleet_eval(session: &RankedCasSession, fleet_key: &str, cache_key: &str, json: &str) {
    let bytes = json.as_bytes();
    if bytes.len() > MAX_CAS_OBJECT_BYTES {
        return;
    }
    let json_blake3 = blake3::hash(bytes).to_hex().to_string();
    let Ok(object_id) = CasObjectId::parse(&json_blake3) else {
        return;
    };
    if session.push_object(&object_id, bytes).is_err() {
        return;
    }
    let manifest = FleetEvalManifest {
        schema: NICKEL_EVAL_FLEET_SCHEMA.to_string(),
        fleet_key: fleet_key.to_string(),
        cache_key: cache_key.to_string(),
        json_blake3,
        bytes: bytes.len(),
    };
    if let Ok(encoded) = serde_json::to_vec(&manifest) {
        let _ = session.put_keyed_json(CasKeyedNamespace::EvalCache, fleet_key, &encoded);
    }
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    let read_len = u64::try_from(bytes.len()).ok()?;
    if read_len == 0 || read_len > max_bytes {
        return None;
    }
    Some(bytes)
}

fn read_disk_cache_envelope(dir: &Path, expected_cache_key: &str) -> Option<String> {
    if !is_valid_blake3_hex(expected_cache_key) {
        return None;
    }
    let path = dir.join(format!("{expected_cache_key}.json"));
    let bytes = read_bounded_file(&path, MAX_CACHE_ENTRY_BYTES)?;
    let entry: DiskCacheEnvelope = serde_json::from_slice(&bytes).ok()?;
    if entry.schema_version != EVAL_CACHE_SCHEMA_VERSION
        || entry.nickel_version != EMBEDDED_NICKEL_VERSION
        || entry.cache_key != expected_cache_key
        || !is_valid_blake3_hex(&entry.json_blake3)
    {
        return None;
    }
    let actual_digest = blake3::hash(entry.json.as_bytes()).to_hex();
    if actual_digest.as_str() != entry.json_blake3 {
        return None;
    }
    Some(entry.json)
}

fn write_disk_cache_envelope(dir: &Path, cache_key: &str, json: &str) -> std::io::Result<()> {
    assert!(is_valid_blake3_hex(cache_key), "disk cache key must be 64-char BLAKE3 hex");
    std::fs::create_dir_all(dir)?;
    let envelope = DiskCacheEnvelope {
        schema_version: EVAL_CACHE_SCHEMA_VERSION.to_string(),
        nickel_version: EMBEDDED_NICKEL_VERSION.to_string(),
        cache_key: cache_key.to_string(),
        json_blake3: blake3::hash(json.as_bytes()).to_hex().to_string(),
        json: json.to_string(),
    };
    let serialized = serde_json::to_vec(&envelope).map_err(std::io::Error::other)?;
    let serialized_len = u64::try_from(serialized.len()).map_err(std::io::Error::other)?;
    if serialized_len > MAX_CACHE_ENTRY_BYTES {
        return Ok(());
    }

    let final_path = dir.join(format!("{cache_key}.json"));
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp-{}-{}-{nonce}.json", &cache_key[..16], std::process::id()));
    let write_outcome = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        file.write_all(&serialized)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if write_outcome.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_outcome
}

fn is_valid_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_LEN && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_request<'a>(file: &'a Path, cache_dir: Option<&'a Path>) -> NickelFastEvalRequest<'a> {
        NickelFastEvalRequest {
            file,
            field: None,
            fields: &[],
            import_paths: &[],
            allow_roots: &[],
            cache_dir,
            is_no_cache: cache_dir.is_none(),
            peers: None,
            host: None,
            is_receipt: false,
            stdlib_dir_override: None,
            ram_cache: None,
            projection_ram_cache: None,
            existing_cas_session: None,
        }
    }

    #[test]
    fn in_process_eval_exports_canonical_json_with_zero_subprocesses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entry = dir.path().join("sample.ncl");
        std::fs::write(&entry, "{ name = \"mantle-fast\", version = 2, enabled = true, items = [1, 2, 3] }\n")
            .expect("write sample.ncl");

        let req = base_request(&entry, None);
        let result = eval_nickel_fast(&req).expect("in-process eval must succeed");
        assert_eq!(result.nickel_subprocesses, 0);
        assert_eq!(result.nix_invocations, 0);
        assert!(!result.fleet_cache_hit);
        assert_eq!(result.closure_blake3.len(), 64);

        let value: serde_json::Value = serde_json::from_str(&result.json).expect("valid JSON");
        assert_eq!(
            value,
            serde_json::json!({
                "enabled": true,
                "items": [1, 2, 3],
                "name": "mantle-fast",
                "version": 2,
            })
        );

        let receipt = result.into_receipt(&entry).expect("receipt conversion");
        assert_eq!(receipt.schema, NICKEL_EVAL_RECEIPT_SCHEMA);
        assert_eq!(receipt.status, "ok");
        assert_eq!(receipt.nickel_subprocesses, 0);
        assert_eq!(receipt.nix_invocations, 0);
        assert_eq!(receipt.value, value);
    }

    #[test]
    fn field_projects_single_nested_attribute_lazily() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entry = dir.path().join("lazy.ncl");
        std::fs::write(
            &entry,
            "{\n\
               packages = { mantle = { version = \"1.0\", fast = true } },\n\
               broken_sibling = std.fail_with \"must not be forced\",\n\
             }\n",
        )
        .expect("write lazy.ncl");

        let mut req = base_request(&entry, None);
        req.field = Some("packages.mantle");
        let result = eval_nickel_fast(&req).expect("lazy --field projection must succeed");
        assert_eq!(result.nickel_subprocesses, 0);
        let value: serde_json::Value = serde_json::from_str(&result.json).expect("valid JSON");
        assert_eq!(value, serde_json::json!({ "fast": true, "version": "1.0" }));
    }

    #[test]
    fn fields_evaluates_concurrently_via_rayon_and_returns_deterministic_sorted_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let entry = dir.path().join("multi.ncl");
        std::fs::write(
            &entry,
            "{\n\
               c = 30,\n\
               a = 10,\n\
               b = 20,\n\
               unrequested_boom = std.fail_with \"must not be evaluated\",\n\
             }\n",
        )
        .expect("write multi.ncl");

        let fields = vec!["c".to_string(), "a".to_string(), "b".to_string()];
        let mut req = base_request(&entry, None);
        req.fields = &fields;
        let first = eval_nickel_fast(&req).expect("parallel --fields eval must succeed");
        assert_eq!(first.nickel_subprocesses, 0);
        assert_eq!(first.json, r#"{"a":10,"b":20,"c":30}"#);

        // Permuted field order must yield byte-identical sorted JSON and identical closure key.
        let permuted = vec!["b,c".to_string(), "a".to_string()];
        let mut req_permuted = base_request(&entry, None);
        req_permuted.fields = &permuted;
        let second = eval_nickel_fast(&req_permuted).expect("permuted --fields eval must succeed");
        assert_eq!(second.json, first.json);
        assert_eq!(second.closure_blake3, first.closure_blake3);
    }

    #[test]
    fn allow_root_blocks_escaping_relative_import_fail_closed() {
        let outer = tempfile::tempdir().expect("outer tempdir");
        let sandbox = outer.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("create sandbox dir");

        let outside = outer.path().join("outside.ncl");
        std::fs::write(&outside, "{ secret = \"escaped\" }\n").expect("write outside.ncl");

        let inside = sandbox.join("inside.ncl");
        std::fs::write(&inside, "{ ok = 7 }\n").expect("write inside.ncl");

        let escaping = sandbox.join("escape.ncl");
        std::fs::write(&escaping, "let s = import \"../outside.ncl\" in { leaked = s.secret }\n")
            .expect("write escape.ncl");

        let confined = sandbox.join("confined.ncl");
        std::fs::write(&confined, "let i = import \"inside.ncl\" in { value = i.ok + 1 }\n")
            .expect("write confined.ncl");

        let allow_roots = vec![sandbox.clone()];

        let mut escaping_req = base_request(&escaping, None);
        escaping_req.allow_roots = &allow_roots;
        let err = eval_nickel_fast(&escaping_req).expect_err("escaping import must fail closed");
        assert!(err.to_string().contains("confinement"), "error must report confinement violation, got: {err}");

        let mut confined_req = base_request(&confined, None);
        confined_req.allow_roots = &allow_roots;
        let ok = eval_nickel_fast(&confined_req).expect("confined import must succeed");
        let parsed: serde_json::Value = serde_json::from_str(&ok.json).expect("valid JSON");
        assert_eq!(parsed, serde_json::json!({ "value": 8 }));
    }

    #[test]
    fn disk_cache_hits_on_second_invocation_and_invalidates_on_one_byte_edit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("cache");
        let helper = dir.path().join("helper.ncl");
        let entry = dir.path().join("entry.ncl");

        std::fs::write(&helper, "{ n = 41 }\n").expect("write helper.ncl");
        std::fs::write(&entry, "let h = import \"helper.ncl\" in { answer = h.n + 1 }\n").expect("write entry.ncl");

        let req = base_request(&entry, Some(&cache_dir));

        let first = eval_nickel_fast(&req).expect("first cold eval");
        assert_eq!(first.cache_status, NickelEvalCacheStatus::Miss);
        assert_eq!(first.json, r#"{"answer":42}"#);

        let second = eval_nickel_fast(&req).expect("second warm disk eval");
        assert_eq!(second.cache_status, NickelEvalCacheStatus::HitDisk);
        assert_eq!(second.closure_blake3, first.closure_blake3);
        assert_eq!(second.json, first.json);

        // Mutate imported file by 1 byte ('1' -> '2') -> must fail closed into Miss.
        std::fs::write(&helper, "{ n = 42 }\n").expect("mutate helper.ncl by 1 byte");
        let third = eval_nickel_fast(&req).expect("third eval after 1-byte edit");
        assert_eq!(third.cache_status, NickelEvalCacheStatus::Miss);
        assert_ne!(third.closure_blake3, first.closure_blake3);
        assert_eq!(third.json, r#"{"answer":43}"#);
    }

    #[test]
    fn warm_ram_daemon_cache_returns_hit_memory_and_fleet_key_is_deterministic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("cache");
        let entry = dir.path().join("warm.ncl");
        std::fs::write(&entry, "{ greeting = \"hello\", count = 99 }\n").expect("write warm.ncl");

        let ram_cache = Mutex::new(IncrementalEvalCache::with_disk_dir(&cache_dir));
        let proj_cache = Mutex::new(ProjectionMemoryCache::new());

        let mut req = base_request(&entry, Some(&cache_dir));
        req.ram_cache = Some(&ram_cache);
        req.projection_ram_cache = Some(&proj_cache);

        let first = eval_nickel_fast(&req).expect("first warm-daemon eval");
        assert_eq!(first.cache_status, NickelEvalCacheStatus::Miss);

        let second = eval_nickel_fast(&req).expect("second warm-daemon eval");
        assert_eq!(second.cache_status, NickelEvalCacheStatus::HitMemory);
        assert_eq!(second.json, first.json);
        assert_eq!(second.closure_blake3, first.closure_blake3);

        // Projected `--field` also hits warm RAM on second invocation.
        let mut field_req = base_request(&entry, Some(&cache_dir));
        field_req.field = Some("count");
        field_req.ram_cache = Some(&ram_cache);
        field_req.projection_ram_cache = Some(&proj_cache);

        let f1 = eval_nickel_fast(&field_req).expect("first field eval");
        assert_eq!(f1.cache_status, NickelEvalCacheStatus::Miss);
        assert_eq!(f1.json, "99");

        let f2 = eval_nickel_fast(&field_req).expect("second field eval");
        assert_eq!(f2.cache_status, NickelEvalCacheStatus::HitMemory);
        assert_eq!(f2.json, "99");

        // Fleet key derivation is deterministic and distinct from local closure key.
        let fk1 = compute_fleet_eval_key(&first.closure_blake3);
        let fk2 = compute_fleet_eval_key(&second.closure_blake3);
        assert_eq!(fk1, fk2);
        assert_eq!(fk1.len(), 64);
        assert_ne!(fk1, first.closure_blake3);
    }
}
