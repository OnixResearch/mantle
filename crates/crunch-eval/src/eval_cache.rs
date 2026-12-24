//! Content-addressed incremental Nickel evaluation cache.
//!
//! [`IncrementalEvalCache`] caches Nickel JSON exports in two tiers:
//! 1. A bounded in-memory tier for zero-filesystem-overhead repeated evaluations within a session
//!    or daemon.
//! 2. An optional persistent on-disk tier using atomic temp-file + rename writes and BLAKE3 payload
//!    integrity verification.
//!
//! Every lookup hashes the full transitive import closure discovered by
//! [`crate::watch_imports::source_dependencies`] together with evaluator,
//! stdlib, path, and target metadata. Any single-byte edit, deletion,
//! unreadable transitive import, or corrupt on-disk cache file fails closed
//! into a cache miss and fresh evaluation.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use nickel_lang_core::cache::normalize_path;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::EVALUATOR_ID;
use crate::EVALUATOR_VERSION;
use crate::Error;
use crate::Expr;
use crate::backend::EvalBackend;
use crate::backend::EvalRequest;
use crate::backend::default_backend;
use crate::evaluate;
use crate::import_paths_for_file;
use crate::stdlib;
use crate::watch_imports;

/// Domain separator and on-disk schema version for [`IncrementalEvalCache`].
pub const EVAL_CACHE_SCHEMA_VERSION: &str = "mantle-eval-cache-v1";

/// Embedded `nickel-lang-core` version folded into every cache key.
pub const EMBEDDED_NICKEL_VERSION: &str = "0.18.0";

/// Default maximum number of entries retained in the in-memory tier.
pub const DEFAULT_MAX_MEMORY_ENTRIES: u32 = 256;

/// Maximum bytes read from any single tracked source file while computing a key.
pub const MAX_CACHE_FILE_BYTES: u64 = 2_097_152;

/// Maximum cumulative bytes read across all tracked source files for one key.
pub const MAX_CACHE_TOTAL_SOURCE_BYTES: u64 = 16_777_216;

/// Maximum bytes accepted from a single on-disk cache entry file.
pub const MAX_CACHE_ENTRY_BYTES: u64 = 33_554_432;

const MAX_JSON_EXPORT_DEPTH: usize = 128;
const MAX_JSON_EXPORT_NODES: usize = 65_536;
const BLAKE3_HEX_LEN: usize = 64;
static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Cache outcome returned alongside an evaluated JSON payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvalCacheStatus {
    /// Served directly from the in-memory tier without reading disk or running Nickel.
    HitMemory,
    /// Loaded and BLAKE3-verified from the persistent on-disk cache tier.
    HitDisk,
    /// Cache miss (or fail-closed invalidation/corruption); freshly evaluated by Nickel.
    Miss,
}

/// Evaluation target mode included in the canonical cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvalTarget {
    /// Full JSON export of the entry `.ncl` file.
    FullJson,
    /// Evaluate and export only the selected top-level record fields as a JSON object.
    SelectedRoots { roots: Vec<String> },
    /// Evaluate and export a single dot-separated attribute path lazily.
    AttrPath { segments: Vec<String> },
}

impl EvalTarget {
    /// Construct a full-file JSON export target.
    pub fn full_json() -> Self {
        Self::FullJson
    }

    /// Construct a canonicalized selected-roots target (sorted and deduplicated).
    pub fn selected_roots<I, S>(roots: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut normalized: Vec<String> = roots.into_iter().map(Into::into).collect();
        normalized.sort();
        normalized.dedup();
        Self::SelectedRoots { roots: normalized }
    }

    /// Construct a single attribute-path projection target.
    pub fn attr_path<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::AttrPath {
            segments: segments.into_iter().map(Into::into).collect(),
        }
    }

    fn canonical_selected_roots(&self) -> Option<Vec<String>> {
        match self {
            Self::FullJson | Self::AttrPath { .. } => None,
            Self::SelectedRoots { roots } => {
                let mut normalized = roots.clone();
                normalized.sort();
                normalized.dedup();
                Some(normalized)
            }
        }
    }
}

/// Result of a cached Nickel evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedEvalResult {
    /// Evaluated JSON output string.
    pub json: String,
    /// Cache tier that satisfied the request.
    pub status: EvalCacheStatus,
    /// Canonical 64-character hex BLAKE3 cache key covering all inputs.
    pub cache_key: String,
    /// Sorted list of all transitively tracked files hashed into `cache_key`.
    pub tracked_files: Vec<PathBuf>,
}

/// Counters tracking cache hit, miss, and fail-closed corruption events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvalCacheStats {
    /// Requests served from the in-memory tier.
    pub memory_hits: u64,
    /// Requests served from the persistent on-disk tier.
    pub disk_hits: u64,
    /// Requests that triggered a fresh Nickel evaluation.
    pub misses: u64,
    /// Corrupt, truncated, mismatched, or invalid on-disk cache entries rejected.
    pub corrupt_disk_entries: u64,
    /// Persistent disk write attempts that failed and were bypassed cleanly.
    pub disk_write_errors: u64,
}

#[derive(Debug)]
#[derive(Serialize)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskCacheEntry {
    schema_version: String,
    nickel_version: String,
    cache_key: String,
    json_blake3: String,
    json: String,
}

struct InputSnapshot {
    cache_key: String,
    tracked_files: Vec<PathBuf>,
}

enum DiskReadOutcome {
    Hit(String),
    NotFound,
    Corrupt,
}

enum JsonFrame {
    EnumVariant {
        tag: String,
    },
    Array {
        items: Vec<serde_json::Value>,
        remaining: Vec<Expr>,
    },
    Record {
        object: serde_json::Map<String, serde_json::Value>,
        current_key: String,
        remaining: Vec<(String, Expr)>,
    },
}

enum StepOutcome {
    Value(serde_json::Value),
    Descend(Expr),
}

/// Content-addressed two-tier incremental Nickel evaluation cache.
#[derive(Debug)]
pub struct IncrementalEvalCache {
    memory: BTreeMap<String, String>,
    insertion_order: VecDeque<String>,
    max_memory_entries: u32,
    disk_dir: Option<PathBuf>,
    stats: EvalCacheStats,
}

impl Default for IncrementalEvalCache {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalEvalCache {
    /// Create an in-memory-only evaluation cache with the default entry bound.
    pub fn new() -> Self {
        Self {
            memory: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            max_memory_entries: DEFAULT_MAX_MEMORY_ENTRIES,
            disk_dir: None,
            stats: EvalCacheStats::default(),
        }
    }

    /// Create a two-tier cache backed by an in-memory map and a persistent disk directory.
    pub fn with_disk_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            disk_dir: Some(dir.into()),
            ..Self::new()
        }
    }

    /// Override the maximum number of entries held in the in-memory tier.
    pub fn with_max_memory_entries(mut self, max_entries: u32) -> Self {
        assert!(max_entries >= 1, "max_memory_entries must be at least 1");
        self.max_memory_entries = max_entries;
        self
    }

    /// Return the configured persistent disk cache directory, if any.
    pub fn disk_dir(&self) -> Option<&Path> {
        self.disk_dir.as_deref()
    }

    /// Return the number of entries currently cached in memory.
    pub fn memory_len(&self) -> u32 {
        u32::try_from(self.memory.len()).unwrap_or(self.max_memory_entries)
    }

    /// Return cache statistics collected by this instance.
    pub fn stats(&self) -> EvalCacheStats {
        self.stats
    }

    /// Evict all entries from the in-memory tier (leaves any disk cache intact).
    pub fn clear_memory(&mut self) {
        self.memory.clear();
        self.insertion_order.clear();
    }

    /// Return the on-disk cache file path for a valid 64-char hex BLAKE3 `cache_key`.
    pub fn cache_entry_path(&self, cache_key: &str) -> Option<PathBuf> {
        let dir = self.disk_dir.as_deref()?;
        if !is_valid_blake3_hex(cache_key) {
            return None;
        }
        Some(dir.join(format!("{cache_key}.json")))
    }

    /// Compute the canonical BLAKE3 cache key and sorted tracked file list without evaluating.
    pub fn compute_cache_key(
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
    ) -> Result<(String, Vec<PathBuf>), Error> {
        let snapshot = capture_input_snapshot(entry, import_paths, target)?;
        Ok((snapshot.cache_key, snapshot.tracked_files))
    }

    /// Evaluate `entry` to JSON using full-file mode, consulting memory and disk tiers first.
    pub fn eval_file_to_json(&mut self, entry: &Path, import_paths: &[OsString]) -> Result<CachedEvalResult, Error> {
        self.eval_file_with_target(entry, import_paths, &EvalTarget::FullJson)
    }

    /// Evaluate only the selected top-level root names from `entry` as a JSON object.
    pub fn eval_file_selected_roots(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        roots: &[String],
    ) -> Result<CachedEvalResult, Error> {
        let target = EvalTarget::selected_roots(roots.iter().cloned());
        self.eval_file_with_target(entry, import_paths, &target)
    }

    /// Evaluate a single dot-separated attribute path from `entry` lazily.
    pub fn eval_file_attr_path(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        segments: &[String],
    ) -> Result<CachedEvalResult, Error> {
        let target = EvalTarget::attr_path(segments.iter().cloned());
        self.eval_file_with_target(entry, import_paths, &target)
    }

    /// Lock-free read-only lookup across in-memory and disk tiers for a precomputed cache key.
    pub(crate) fn lookup_readonly(&self, cache_key: &str) -> Option<(String, EvalCacheStatus)> {
        if let Some(json) = self.memory.get(cache_key) {
            return Some((json.clone(), EvalCacheStatus::HitMemory));
        }
        let path = self.cache_entry_path(cache_key)?;
        match read_and_verify_disk_entry(&path, cache_key) {
            DiskReadOutcome::Hit(json) => Some((json, EvalCacheStatus::HitDisk)),
            DiskReadOutcome::NotFound | DiskReadOutcome::Corrupt => None,
        }
    }

    /// Best-effort atomic disk persistence safe for concurrent callers sharing `&self`.
    pub(crate) fn persist_disk_if_configured(&self, cache_key: &str, json: &str) {
        let _ = self.write_disk_entry(cache_key, json);
    }

    /// Evaluate `entry` to JSON and deserialize into `T`, returning both value and cache metadata.
    pub fn eval_file_and_deserialize<T: DeserializeOwned>(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
    ) -> Result<(T, CachedEvalResult), Error> {
        let result = self.eval_file_to_json(entry, import_paths)?;
        let value = serde_json::from_str(&result.json).map_err(|err| Error::Serde(err.to_string()))?;
        Ok((value, result))
    }

    /// Evaluate `entry` under `target`, returning a memory hit, disk hit, or fresh evaluation.
    pub fn eval_file_with_target(
        &mut self,
        entry: &Path,
        import_paths: &[OsString],
        target: &EvalTarget,
    ) -> Result<CachedEvalResult, Error> {
        let Ok(snapshot) = capture_input_snapshot(entry, import_paths, target) else {
            // Fail closed on any dependency discovery or file-read error: bypass both
            // cache tiers and let Nickel produce the genuine eval or IO error (or
            // evaluate uncached if the dependency closure is outside watch bounds).
            let json = eval_uncached(entry, import_paths, target)?;
            self.stats.misses = self.stats.misses.saturating_add(1);
            let uncached_key = blake3::hash(json.as_bytes()).to_hex().to_string();
            return Ok(CachedEvalResult {
                json,
                status: EvalCacheStatus::Miss,
                cache_key: uncached_key,
                tracked_files: Vec::new(),
            });
        };

        if let Some(json) = self.memory.get(&snapshot.cache_key).cloned() {
            self.stats.memory_hits = self.stats.memory_hits.saturating_add(1);
            return Ok(CachedEvalResult {
                json,
                status: EvalCacheStatus::HitMemory,
                cache_key: snapshot.cache_key,
                tracked_files: snapshot.tracked_files,
            });
        }

        if let Some(disk_hit) = self.try_read_disk(&snapshot.cache_key) {
            self.insert_memory(snapshot.cache_key.clone(), disk_hit.clone());
            self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
            return Ok(CachedEvalResult {
                json: disk_hit,
                status: EvalCacheStatus::HitDisk,
                cache_key: snapshot.cache_key,
                tracked_files: snapshot.tracked_files,
            });
        }

        let json = eval_uncached(entry, import_paths, target)?;
        self.stats.misses = self.stats.misses.saturating_add(1);

        // Guard against concurrent edits during evaluation: only admit the result
        // into memory and disk if the input snapshot still matches pre-eval.
        if let Ok(post_snapshot) = capture_input_snapshot(entry, import_paths, target)
            && post_snapshot.cache_key == snapshot.cache_key
        {
            self.insert_memory(snapshot.cache_key.clone(), json.clone());
            if self.write_disk_entry(&snapshot.cache_key, &json).is_err() {
                self.stats.disk_write_errors = self.stats.disk_write_errors.saturating_add(1);
            }
        }

        Ok(CachedEvalResult {
            json,
            status: EvalCacheStatus::Miss,
            cache_key: snapshot.cache_key,
            tracked_files: snapshot.tracked_files,
        })
    }

    fn insert_memory(&mut self, cache_key: String, json: String) {
        let max_entries = usize::try_from(self.max_memory_entries).unwrap_or(1);
        assert!(max_entries >= 1, "max_memory_entries must be at least 1");

        if let Some(existing) = self.memory.get_mut(&cache_key) {
            *existing = json;
            return;
        }
        while self.memory.len() >= max_entries {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.memory.remove(&oldest);
        }
        self.insertion_order.push_back(cache_key.clone());
        self.memory.insert(cache_key, json);
        debug_assert!(self.memory.len() <= max_entries);
    }

    fn try_read_disk(&mut self, cache_key: &str) -> Option<String> {
        let path = self.cache_entry_path(cache_key)?;
        match read_and_verify_disk_entry(&path, cache_key) {
            DiskReadOutcome::Hit(json) => Some(json),
            DiskReadOutcome::NotFound => None,
            DiskReadOutcome::Corrupt => {
                self.stats.corrupt_disk_entries = self.stats.corrupt_disk_entries.saturating_add(1);
                None
            }
        }
    }

    fn write_disk_entry(&self, cache_key: &str, json: &str) -> std::io::Result<()> {
        assert!(is_valid_blake3_hex(cache_key), "disk cache key must be valid BLAKE3 hex");
        let Some(dir) = self.disk_dir.as_deref() else {
            return Ok(());
        };
        let Some(final_path) = self.cache_entry_path(cache_key) else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;

        let payload = DiskCacheEntry {
            schema_version: EVAL_CACHE_SCHEMA_VERSION.to_string(),
            nickel_version: EMBEDDED_NICKEL_VERSION.to_string(),
            cache_key: cache_key.to_string(),
            json_blake3: blake3::hash(json.as_bytes()).to_hex().to_string(),
            json: json.to_string(),
        };
        let serialized = serde_json::to_vec(&payload).map_err(std::io::Error::other)?;
        let Ok(serialized_bytes) = u64::try_from(serialized.len()) else {
            return Ok(());
        };
        if serialized_bytes > MAX_CACHE_ENTRY_BYTES {
            return Ok(());
        }

        let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
        let prefix = &cache_key[..16];
        let tmp_name = format!(".tmp-{prefix}-{}-{nonce}.json", std::process::id());
        let tmp_path = dir.join(tmp_name);
        debug_assert!(tmp_path.parent() == final_path.parent(), "temp file must share target dir");

        let write_result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
            file.write_all(&serialized)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, &final_path)?;
            Ok(())
        })();

        if let Err(write_err) = write_result {
            if let Err(cleanup_err) = std::fs::remove_file(&tmp_path)
                && cleanup_err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(write_err);
            }
            return Err(write_err);
        }
        Ok(())
    }
}

fn disk_entry_header_matches(entry: &DiskCacheEntry, expected_cache_key: &str) -> bool {
    if entry.schema_version != EVAL_CACHE_SCHEMA_VERSION {
        return false;
    }
    if entry.nickel_version != EMBEDDED_NICKEL_VERSION {
        return false;
    }
    if entry.cache_key != expected_cache_key {
        return false;
    }
    is_valid_blake3_hex(&entry.json_blake3)
}

fn read_and_verify_disk_entry(path: &Path, expected_cache_key: &str) -> DiskReadOutcome {
    assert!(is_valid_blake3_hex(expected_cache_key), "expected cache key must be valid BLAKE3 hex");

    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DiskReadOutcome::NotFound,
        Err(_) => return DiskReadOutcome::Corrupt,
    };

    let mut bytes = Vec::new();
    if file.take(MAX_CACHE_ENTRY_BYTES.saturating_add(1)).read_to_end(&mut bytes).is_err() {
        return DiskReadOutcome::Corrupt;
    }
    let Ok(read_bytes) = u64::try_from(bytes.len()) else {
        return DiskReadOutcome::Corrupt;
    };
    if read_bytes == 0 || read_bytes > MAX_CACHE_ENTRY_BYTES {
        return DiskReadOutcome::Corrupt;
    }
    debug_assert!(read_bytes <= MAX_CACHE_ENTRY_BYTES, "disk cache entry read exceeded byte bound");

    let entry: DiskCacheEntry = match serde_json::from_slice(&bytes) {
        Ok(entry) => entry,
        Err(_) => return DiskReadOutcome::Corrupt,
    };

    if !disk_entry_header_matches(&entry, expected_cache_key) {
        return DiskReadOutcome::Corrupt;
    }

    let actual_json_digest = blake3::hash(entry.json.as_bytes()).to_hex();
    if actual_json_digest.as_str() != entry.json_blake3 {
        return DiskReadOutcome::Corrupt;
    }

    DiskReadOutcome::Hit(entry.json)
}

fn eval_uncached(entry: &Path, import_paths: &[OsString], target: &EvalTarget) -> Result<String, Error> {
    let expr = match target {
        EvalTarget::FullJson => evaluate(entry, import_paths)?,
        EvalTarget::SelectedRoots { .. } => {
            let roots = target
                .canonical_selected_roots()
                .ok_or_else(|| boundary("selected roots target missing root list"))?;
            eval_selected_roots_expr(entry, import_paths, &roots)?
        }
        EvalTarget::AttrPath { segments } => {
            return evaluate_attr_to_canonical_json(entry, import_paths, segments);
        }
    };
    expr_to_canonical_json(&expr)
}

fn eval_selected_roots_expr(entry: &Path, import_paths: &[OsString], roots: &[String]) -> Result<Expr, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    if roots.is_empty() {
        return Err(boundary("selected roots target must contain at least one root name"));
    }

    let source = std::fs::read_to_string(entry)?;
    let mut projection = String::with_capacity(source.len().saturating_add(128));
    projection.push_str("let __mantle_eval_cache_root = (\n");
    projection.push_str(&source);
    projection.push_str("\n) in {\n");
    for root in roots {
        let quoted = nickel_lang_core::pretty::ident_quoted(root.as_str());
        projection.push_str("  ");
        projection.push_str(&quoted);
        projection.push_str(" = __mantle_eval_cache_root.");
        projection.push_str(&quoted);
        projection.push_str(",\n");
    }
    projection.push('}');
    debug_assert!(!projection.is_empty(), "root projection source must not be empty");

    let request = EvalRequest {
        source: &projection,
        import_paths: import_paths_for_file(entry, import_paths),
        source_name: entry.display().to_string(),
    };
    default_backend().eval(request)
}

/// Evaluate `entry` and serialize the reduced Nickel value to canonical JSON,
/// preserving Nickel 1.18 enum variants with payloads.
pub fn evaluate_to_canonical_json(entry: &Path, import_paths: &[OsString]) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    let expr = evaluate(entry, import_paths)?;
    expr_to_canonical_json(&expr)
}

/// Evaluate a projected attribute path (`attr_segments`) from `entry` lazily
/// and serialize the reduced value to canonical JSON.
pub fn evaluate_attr_to_canonical_json(
    entry: &Path,
    import_paths: &[OsString],
    attr_segments: &[String],
) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    let source = std::fs::read_to_string(entry)?;
    eval_attr_source_to_canonical_json(entry, &source, import_paths, attr_segments)
}

/// Evaluate a projected attribute path from already-loaded `source` bytes.
pub(crate) fn eval_attr_source_to_canonical_json(
    entry: &Path,
    source: &str,
    import_paths: &[OsString],
    attr_segments: &[String],
) -> Result<String, Error> {
    assert!(!entry.as_os_str().is_empty(), "entry path must not be empty");
    if attr_segments.is_empty() {
        return Err(boundary("attribute projection path must contain at least one segment"));
    }
    for segment in attr_segments {
        if segment.is_empty() {
            return Err(boundary("attribute projection path segment must not be empty"));
        }
    }

    let mut projection = String::with_capacity(source.len().saturating_add(64));
    projection.push_str("(\n");
    projection.push_str(source);
    projection.push_str("\n)");
    for segment in attr_segments {
        let quoted = nickel_lang_core::pretty::ident_quoted(segment.as_str());
        projection.push('.');
        projection.push_str(&quoted);
    }
    debug_assert!(!projection.is_empty(), "attribute projection source must not be empty");

    let request = EvalRequest {
        source: &projection,
        import_paths: import_paths_for_file(entry, import_paths),
        source_name: entry.display().to_string(),
    };
    let expr = default_backend().eval(request)?;
    expr_to_canonical_json(&expr)
}

/// Serialize a deeply evaluated Nickel [`Expr`] to deterministic JSON.
///
/// Unlike Nickel's built-in `Context::expr_to_json`, this preserves Nickel 1.18
/// enum variants with payloads (`'Drv dep`, `'Output { ... }`, `'Url { ... }`)
/// using externally-tagged single-key JSON objects (`{"Drv": ...}`), matching
/// `crunch-glue`'s ADT deserializer.
pub fn expr_to_canonical_json(expr: &Expr) -> Result<String, Error> {
    let value = expr_to_json_value(expr)?;
    serde_json::to_string(&value).map_err(|err| Error::Serde(err.to_string()))
}

pub(crate) fn expr_to_json_value(root: &Expr) -> Result<serde_json::Value, Error> {
    let mut stack: Vec<JsonFrame> = Vec::with_capacity(MAX_JSON_EXPORT_DEPTH);
    let mut current = root.clone();

    for visited_nodes in 1..=MAX_JSON_EXPORT_NODES {
        debug_assert!(stack.len() <= MAX_JSON_EXPORT_DEPTH, "JSON export stack exceeded depth bound");

        let produced = match step_expr(&current, &mut stack)? {
            StepOutcome::Descend(next) => {
                current = next;
                continue;
            }
            StepOutcome::Value(value) => value,
        };

        match unwind_stack(produced, &mut stack) {
            StepOutcome::Descend(next) => current = next,
            StepOutcome::Value(value) => {
                assert!(visited_nodes <= MAX_JSON_EXPORT_NODES, "JSON export visited count within bound");
                return Ok(value);
            }
        }
    }

    Err(boundary("evaluated Nickel expression exceeds maximum JSON node budget"))
}

fn unwind_stack(mut produced: serde_json::Value, stack: &mut Vec<JsonFrame>) -> StepOutcome {
    while let Some(frame) = stack.pop() {
        match unwind_frame(frame, produced, stack) {
            StepOutcome::Descend(next) => return StepOutcome::Descend(next),
            StepOutcome::Value(value) => produced = value,
        }
    }
    StepOutcome::Value(produced)
}

fn step_expr(expr: &Expr, stack: &mut Vec<JsonFrame>) -> Result<StepOutcome, Error> {
    if expr.is_null() {
        return Ok(StepOutcome::Value(serde_json::Value::Null));
    }
    if let Some(boolean) = expr.as_bool() {
        return Ok(StepOutcome::Value(serde_json::Value::Bool(boolean)));
    }
    if let Some(number) = expr.as_number() {
        return Ok(StepOutcome::Value(convert_number(&number)?));
    }
    if let Some(text) = expr.as_str() {
        return Ok(StepOutcome::Value(serde_json::Value::String(text.to_owned())));
    }
    if let Some(tag) = expr.as_enum_tag() {
        return Ok(StepOutcome::Value(serde_json::Value::String(tag.to_owned())));
    }
    step_compound_expr(expr, stack)
}

fn convert_number(number: &nickel_lang::Number<'_>) -> Result<serde_json::Value, Error> {
    if let Some(int) = number.as_i64() {
        return Ok(serde_json::Value::Number(int.into()));
    }
    let float = number.as_f64();
    let json_num = serde_json::Number::from_f64(float)
        .ok_or_else(|| boundary("non-finite Nickel number cannot be exported to JSON"))?;
    Ok(serde_json::Value::Number(json_num))
}

fn step_compound_expr(expr: &Expr, stack: &mut Vec<JsonFrame>) -> Result<StepOutcome, Error> {
    assert!(stack.len() <= MAX_JSON_EXPORT_DEPTH, "JSON export depth invariant violated");

    if let Some((tag, payload)) = expr.as_enum_variant() {
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        stack.push(JsonFrame::EnumVariant { tag: tag.to_owned() });
        return Ok(StepOutcome::Descend(payload));
    }
    if let Some(array) = expr.as_array() {
        if array.is_empty() {
            return Ok(StepOutcome::Value(serde_json::Value::Array(Vec::new())));
        }
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        let mut remaining: Vec<Expr> = Vec::with_capacity(array.len());
        for item in array.iter() {
            remaining.push(item);
        }
        remaining.reverse();
        let first = remaining.pop().ok_or_else(|| boundary("non-empty Nickel array yielded no first element"))?;
        let items = Vec::with_capacity(array.len());
        stack.push(JsonFrame::Array { items, remaining });
        return Ok(StepOutcome::Descend(first));
    }
    if let Some(record) = expr.as_record() {
        let mut remaining: Vec<(String, Expr)> = Vec::with_capacity(record.len());
        for (key, value) in record.iter() {
            if let Some(field_expr) = value {
                remaining.push((key.to_owned(), field_expr));
            }
        }
        if remaining.is_empty() {
            return Ok(StepOutcome::Value(serde_json::Value::Object(serde_json::Map::new())));
        }
        if stack.len() >= MAX_JSON_EXPORT_DEPTH {
            return Err(boundary("evaluated Nickel expression exceeds maximum JSON nesting depth"));
        }
        remaining.reverse();
        let (first_key, first_expr) =
            remaining.pop().ok_or_else(|| boundary("non-empty Nickel record yielded no first field"))?;
        let object = serde_json::Map::with_capacity(record.len());
        stack.push(JsonFrame::Record {
            object,
            current_key: first_key,
            remaining,
        });
        return Ok(StepOutcome::Descend(first_expr));
    }

    debug_assert!(!expr.is_record() && !expr.is_array(), "compound cases handled above");
    Err(boundary("evaluated Nickel expression cannot be serialized to JSON"))
}

fn unwind_frame(frame: JsonFrame, value: serde_json::Value, stack: &mut Vec<JsonFrame>) -> StepOutcome {
    match frame {
        JsonFrame::EnumVariant { tag } => {
            let mut object = serde_json::Map::with_capacity(1);
            object.insert(tag, value);
            StepOutcome::Value(serde_json::Value::Object(object))
        }
        JsonFrame::Array {
            mut items,
            mut remaining,
        } => {
            items.push(value);
            if let Some(next) = remaining.pop() {
                stack.push(JsonFrame::Array { items, remaining });
                StepOutcome::Descend(next)
            } else {
                StepOutcome::Value(serde_json::Value::Array(items))
            }
        }
        JsonFrame::Record {
            mut object,
            current_key,
            mut remaining,
        } => {
            object.insert(current_key, value);
            if let Some((next_key, next_expr)) = remaining.pop() {
                stack.push(JsonFrame::Record {
                    object,
                    current_key: next_key,
                    remaining,
                });
                StepOutcome::Descend(next_expr)
            } else {
                StepOutcome::Value(serde_json::Value::Object(object))
            }
        }
    }
}

pub(crate) fn capture_base_key_hasher(
    entry: &Path,
    import_paths: &[OsString],
) -> Result<(blake3::Hasher, Vec<PathBuf>), Error> {
    let canonical_entry = std::fs::canonicalize(entry)?;
    let discovered = watch_imports::source_dependencies(entry, import_paths)?;
    let file_digests = hash_discovered_files(&discovered)?;
    debug_assert!(!file_digests.is_empty(), "tracked file set must include entry file");

    let mut hasher = blake3::Hasher::new();
    hash_domain_and_stdlib(&mut hasher)?;
    hash_paths(&mut hasher, &canonical_entry, import_paths)?;
    hash_file_digests(&mut hasher, &file_digests)?;

    let tracked_files = file_digests.into_keys().collect();
    Ok((hasher, tracked_files))
}

pub(crate) fn finalize_key_for_target(mut hasher: blake3::Hasher, target: &EvalTarget) -> Result<String, Error> {
    hash_target(&mut hasher, target)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn capture_input_snapshot(
    entry: &Path,
    import_paths: &[OsString],
    target: &EvalTarget,
) -> Result<InputSnapshot, Error> {
    let (hasher, tracked_files) = capture_base_key_hasher(entry, import_paths)?;
    let cache_key = finalize_key_for_target(hasher, target)?;
    Ok(InputSnapshot {
        cache_key,
        tracked_files,
    })
}

fn hash_discovered_files(paths: &[PathBuf]) -> Result<BTreeMap<PathBuf, [u8; 32]>, Error> {
    assert!(!paths.is_empty(), "discovered dependency set must include the entry file");
    let mut entries = Vec::with_capacity(paths.len());
    let mut remaining_bytes = MAX_CACHE_TOTAL_SOURCE_BYTES;

    for path in paths {
        let file_read_limit_bytes = remaining_bytes.min(MAX_CACHE_FILE_BYTES);
        let mut bytes = Vec::new();
        File::open(path)?.take(file_read_limit_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
        let read_bytes = u64::try_from(bytes.len()).map_err(|_| boundary("tracked source length overflow"))?;
        if read_bytes > file_read_limit_bytes {
            return Err(boundary("tracked Nickel sources exceed incremental cache byte limit"));
        }
        remaining_bytes = remaining_bytes.saturating_sub(read_bytes);

        let canonical_path = std::fs::canonicalize(path)?;
        let digest = *blake3::hash(&bytes).as_bytes();
        entries.push((canonical_path, digest));
    }

    debug_assert_eq!(entries.len(), paths.len(), "each discovered dependency produces one digest");
    Ok(entries.into_iter().collect())
}

fn hash_domain_and_stdlib(hasher: &mut blake3::Hasher) -> Result<(), Error> {
    assert!(!EVAL_CACHE_SCHEMA_VERSION.is_empty(), "cache schema version must not be empty");
    assert!(!EMBEDDED_NICKEL_VERSION.is_empty(), "embedded Nickel version must not be empty");

    hash_part(hasher, EVAL_CACHE_SCHEMA_VERSION.as_bytes())?;
    hash_part(hasher, EVALUATOR_ID.as_bytes())?;
    hash_part(hasher, EVALUATOR_VERSION.as_bytes())?;
    hash_part(hasher, EMBEDDED_NICKEL_VERSION.as_bytes())?;

    let forced_tag: &[u8] = if stdlib::is_embedded_stdlib_forced() {
        b"stdlib-forced-embedded"
    } else {
        b"stdlib-auto"
    };
    hash_part(hasher, forced_tag)?;

    match stdlib::source_stdlib_dir() {
        Some(source_dir) => {
            hash_part(hasher, b"stdlib-source-dir")?;
            hash_part(hasher, source_dir.as_os_str().as_encoded_bytes())?;
        }
        None => {
            hash_part(hasher, b"stdlib-embedded-only")?;
        }
    }

    let embedded_digest = stdlib::embedded_stdlib_blake3();
    debug_assert!(is_valid_blake3_hex(&embedded_digest), "embedded stdlib digest must be valid BLAKE3 hex");
    hash_part(hasher, embedded_digest.as_bytes())?;
    Ok(())
}

fn hash_paths(hasher: &mut blake3::Hasher, canonical_entry: &Path, import_paths: &[OsString]) -> Result<(), Error> {
    assert!(!canonical_entry.as_os_str().is_empty(), "canonical entry path must not be empty");
    assert!(canonical_entry.is_absolute(), "canonical entry path must be absolute");

    hash_part(hasher, b"entry-path")?;
    hash_part(hasher, canonical_entry.as_os_str().as_encoded_bytes())?;

    hash_part(hasher, b"import-paths")?;
    hash_count(hasher, import_paths.len())?;
    for raw_path in import_paths {
        let path = Path::new(raw_path);
        match std::fs::canonicalize(path) {
            Ok(canonical) => {
                hash_part(hasher, b"existing")?;
                hash_part(hasher, canonical.as_os_str().as_encoded_bytes())?;
            }
            Err(_) => {
                let normalized = normalize_path(path).map_err(Error::Io)?;
                hash_part(hasher, b"missing")?;
                hash_part(hasher, normalized.as_os_str().as_encoded_bytes())?;
            }
        }
    }
    Ok(())
}

fn hash_file_digests(hasher: &mut blake3::Hasher, digests: &BTreeMap<PathBuf, [u8; 32]>) -> Result<(), Error> {
    hash_part(hasher, b"tracked-files")?;
    hash_count(hasher, digests.len())?;
    for (path, digest) in digests {
        hash_part(hasher, path.as_os_str().as_encoded_bytes())?;
        hash_part(hasher, digest)?;
    }
    Ok(())
}

fn hash_target(hasher: &mut blake3::Hasher, target: &EvalTarget) -> Result<(), Error> {
    hash_part(hasher, b"target")?;
    match target {
        EvalTarget::FullJson => {
            hash_part(hasher, b"full-json")?;
        }
        EvalTarget::SelectedRoots { .. } => {
            let roots = target
                .canonical_selected_roots()
                .ok_or_else(|| boundary("selected roots target missing root list"))?;
            hash_part(hasher, b"selected-roots")?;
            hash_count(hasher, roots.len())?;
            for root in roots {
                hash_part(hasher, root.as_bytes())?;
            }
        }
        EvalTarget::AttrPath { segments } => {
            hash_part(hasher, b"attr-path")?;
            hash_count(hasher, segments.len())?;
            for segment in segments {
                hash_part(hasher, segment.as_bytes())?;
            }
        }
    }
    Ok(())
}

fn hash_part(hasher: &mut blake3::Hasher, bytes: &[u8]) -> Result<(), Error> {
    hash_count(hasher, bytes.len())?;
    hasher.update(bytes);
    Ok(())
}

fn hash_count(hasher: &mut blake3::Hasher, count: usize) -> Result<(), Error> {
    let count_u64 = u64::try_from(count).map_err(|_| boundary("cache key component length overflow"))?;
    hasher.update(&count_u64.to_le_bytes());
    Ok(())
}

fn is_valid_blake3_hex(value: &str) -> bool {
    value.len() == BLAKE3_HEX_LEN && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn boundary(message: &str) -> Error {
    Error::Boundary(message.to_string())
}

#[cfg(test)]
mod tests {
    use crunch_glue::CrunchDerivation;

    use super::*;

    fn test_stdlib_paths() -> Vec<OsString> {
        vec![stdlib::stdlib_import_path().unwrap().into_os_string()]
    }

    #[test]
    fn cold_miss_then_warm_memory_hit_tracks_transitive_imports() {
        let src_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ value = 7 }"#).unwrap();
        std::fs::write(&mid, r#"let l = import "leaf.ncl" in { doubled = l.value * 2 }"#).unwrap();
        std::fs::write(&main, r#"let m = import "mid.ncl" in { result = m.doubled + 1 }"#).unwrap();

        let mut cache = IncrementalEvalCache::new();
        let first = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(first.status, EvalCacheStatus::Miss);
        assert_eq!(first.tracked_files.len(), 3);
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&leaf).unwrap()));
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&mid).unwrap()));
        assert!(first.tracked_files.contains(&std::fs::canonicalize(&main).unwrap()));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&first.json).unwrap()["result"], 15);

        let second = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(second.status, EvalCacheStatus::HitMemory);
        assert_eq!(second.json, first.json);
        assert_eq!(second.cache_key, first.cache_key);
        assert_eq!(second.tracked_files, first.tracked_files);
        assert_eq!(cache.stats(), EvalCacheStats {
            memory_hits: 1,
            disk_hits: 0,
            misses: 1,
            corrupt_disk_entries: 0,
            disk_write_errors: 0,
        });
    }

    #[test]
    fn fresh_cache_instance_hits_persistent_disk_tier() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("main.ncl");
        std::fs::write(&main, r#"{ name = "disk-hit-test", count = 42 }"#).unwrap();

        let mut writer = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let cold = writer.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(cold.status, EvalCacheStatus::Miss);
        let entry_path = writer.cache_entry_path(&cold.cache_key).unwrap();
        assert!(entry_path.exists(), "cache file must be persisted at {}", entry_path.display());

        let mut reader = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let from_disk = reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(from_disk.status, EvalCacheStatus::HitDisk);
        assert_eq!(from_disk.json, cold.json);
        assert_eq!(from_disk.cache_key, cold.cache_key);

        let promoted = reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(promoted.status, EvalCacheStatus::HitMemory);
        assert_eq!(promoted.json, cold.json);
        assert_eq!(reader.stats().disk_hits, 1);
        assert_eq!(reader.stats().memory_hits, 1);
        assert_eq!(reader.stats().misses, 0);
    }

    #[test]
    fn editing_transitive_import_two_hops_deep_by_one_byte_invalidates_cache() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ tag = "v1" }"#).unwrap();
        std::fs::write(&mid, r#"let l = import "leaf.ncl" in { wrapped = l.tag }"#).unwrap();
        std::fs::write(&main, r#"let m = import "mid.ncl" in { out = m.wrapped }"#).unwrap();

        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let v1 = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v1.status, EvalCacheStatus::Miss);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&v1.json).unwrap()["out"], "v1");

        let v1_warm = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v1_warm.status, EvalCacheStatus::HitMemory);

        // Single-byte edit two hops deep: "v1" -> "v2".
        std::fs::write(&leaf, r#"{ tag = "v2" }"#).unwrap();

        let v2 = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v2.status, EvalCacheStatus::Miss);
        assert_ne!(v2.cache_key, v1.cache_key);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&v2.json).unwrap()["out"], "v2");

        let v2_warm = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(v2_warm.status, EvalCacheStatus::HitMemory);
        assert_eq!(v2_warm.json, v2.json);
    }

    #[test]
    fn deleting_transitive_import_fails_closed_with_real_eval_error() {
        let src_dir = tempfile::tempdir().unwrap();
        let leaf = src_dir.path().join("leaf.ncl");
        let mid = src_dir.path().join("mid.ncl");
        let main = src_dir.path().join("main.ncl");

        std::fs::write(&leaf, r#"{ ok = true }"#).unwrap();
        std::fs::write(&mid, r#"import "leaf.ncl""#).unwrap();
        std::fs::write(&main, r#"import "mid.ncl""#).unwrap();

        let mut cache = IncrementalEvalCache::new();
        let initial = cache.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(initial.status, EvalCacheStatus::Miss);

        std::fs::remove_file(&leaf).unwrap();
        let err = cache
            .eval_file_to_json(&main, &[])
            .expect_err("deleted transitive import must never return stale cached output");
        assert!(matches!(err, Error::Eval(_)), "expected real Nickel eval error, got: {err}");
    }

    #[test]
    fn corrupt_and_truncated_disk_cache_entries_fail_closed_and_self_heal() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("main.ncl");
        std::fs::write(&main, r#"{ status = "healthy", n = 99 }"#).unwrap();

        let mut initial = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let expected = initial.eval_file_to_json(&main, &[]).unwrap();
        let cache_file = initial.cache_entry_path(&expected.cache_key).unwrap();

        // Case 1: Truncated JSON file.
        std::fs::write(&cache_file, b"{\"schema_version\":\"mantle").unwrap();
        let mut after_truncate = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed = after_truncate.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed.status, EvalCacheStatus::Miss);
        assert_eq!(healed.json, expected.json);
        assert_eq!(after_truncate.stats().corrupt_disk_entries, 1);

        // Verify self-healing: a fresh instance now gets HitDisk!
        let mut verified = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let disk_hit = verified.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(disk_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(disk_hit.json, expected.json);

        // Case 2: Valid JSON with tampered payload (BLAKE3 mismatch).
        let mut tampered: serde_json::Value = serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        tampered["json"] = serde_json::Value::String(r#"{"status":"poisoned","n":0}"#.to_string());
        std::fs::write(&cache_file, serde_json::to_vec(&tampered).unwrap()).unwrap();

        let mut after_tamper = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed_tamper = after_tamper.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed_tamper.status, EvalCacheStatus::Miss);
        assert_eq!(healed_tamper.json, expected.json);
        assert_eq!(after_tamper.stats().corrupt_disk_entries, 1);

        // Case 3: Unknown field rejected by #[serde(deny_unknown_fields)].
        let mut unknown_field: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
        unknown_field["unexpected_extra"] = serde_json::Value::Bool(true);
        std::fs::write(&cache_file, serde_json::to_vec(&unknown_field).unwrap()).unwrap();

        let mut after_unknown = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let healed_unknown = after_unknown.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(healed_unknown.status, EvalCacheStatus::Miss);
        assert_eq!(healed_unknown.json, expected.json);
        assert_eq!(after_unknown.stats().corrupt_disk_entries, 1);

        // Final verification that self-healing restored a valid disk entry.
        let mut final_reader = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let final_hit = final_reader.eval_file_to_json(&main, &[]).unwrap();
        assert_eq!(final_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(final_hit.json, expected.json);
    }

    #[test]
    fn selected_roots_target_is_canonical_lazy_and_isolated_from_full_json() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("roots.ncl");
        std::fs::write(
            &main,
            r#"{
              alpha = { name = "alpha", count = 1 },
              beta = { name = "beta", count = 2 },
              broken = std.fail_with "unselected root must stay lazy",
            }"#,
        )
        .unwrap();

        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let first = cache.eval_file_selected_roots(&main, &[], &["beta".to_string(), "alpha".to_string()]).unwrap();
        assert_eq!(first.status, EvalCacheStatus::Miss);
        let parsed: serde_json::Value = serde_json::from_str(&first.json).unwrap();
        assert_eq!(parsed["alpha"]["count"], 1);
        assert_eq!(parsed["beta"]["count"], 2);
        assert!(parsed.get("broken").is_none());

        // Different input ordering with duplicate root canonicalizes to the exact same cache key.
        let second = cache
            .eval_file_selected_roots(&main, &[], &["alpha".to_string(), "beta".to_string(), "alpha".to_string()])
            .unwrap();
        assert_eq!(second.status, EvalCacheStatus::HitMemory);
        assert_eq!(second.cache_key, first.cache_key);
        assert_eq!(second.json, first.json);

        // Different root selection uses a distinct cache key.
        let alpha_only = cache.eval_file_selected_roots(&main, &[], &["alpha".to_string()]).unwrap();
        assert_eq!(alpha_only.status, EvalCacheStatus::Miss);
        assert_ne!(alpha_only.cache_key, first.cache_key);
        let alpha_parsed: serde_json::Value = serde_json::from_str(&alpha_only.json).unwrap();
        assert!(alpha_parsed.get("alpha").is_some());
        assert!(alpha_parsed.get("beta").is_none());
    }

    #[test]
    fn memory_tier_enforces_max_entries_bound() {
        let src_dir = tempfile::tempdir().unwrap();
        let f1 = src_dir.path().join("a.ncl");
        let f2 = src_dir.path().join("b.ncl");
        let f3 = src_dir.path().join("c.ncl");
        std::fs::write(&f1, "{ v = 1 }").unwrap();
        std::fs::write(&f2, "{ v = 2 }").unwrap();
        std::fs::write(&f3, "{ v = 3 }").unwrap();

        let mut cache = IncrementalEvalCache::new().with_max_memory_entries(2);
        assert_eq!(cache.eval_file_to_json(&f1, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.eval_file_to_json(&f2, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.memory_len(), 2);

        assert_eq!(cache.eval_file_to_json(&f3, &[]).unwrap().status, EvalCacheStatus::Miss);
        assert_eq!(cache.memory_len(), 2);
        // f1 was evicted as oldest entry; f2 and f3 remain hot.
        assert_eq!(cache.eval_file_to_json(&f2, &[]).unwrap().status, EvalCacheStatus::HitMemory);
        assert_eq!(cache.eval_file_to_json(&f3, &[]).unwrap().status, EvalCacheStatus::HitMemory);
        assert_eq!(cache.eval_file_to_json(&f1, &[]).unwrap().status, EvalCacheStatus::Miss);
    }

    #[test]
    fn nickel_118_symbolic_example_roundtrips_through_incremental_eval_cache_and_converts_identically() {
        let paths = test_stdlib_paths();
        let disk_dir = tempfile::tempdir().unwrap();
        let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/nickel-118-symbolic.ncl");
        assert!(example_path.exists(), "showcase example must exist at {}", example_path.display());

        // Reference uncached evaluation (`evaluate` -> `to_serde`) + `crunch_glue::convert`.
        let uncached_expr = evaluate(&example_path, &paths).unwrap();
        let uncached_drv: CrunchDerivation = uncached_expr.to_serde().unwrap();
        let mut uncached_conv_cache = crunch_glue::ConversionCache::default();
        let (uncached_drv_path, uncached_nix_drv) =
            crunch_glue::convert(&uncached_drv, &mut uncached_conv_cache).unwrap();

        // 1. Cold evaluation -> Miss.
        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let miss = cache.eval_file_to_json(&example_path, &paths).unwrap();
        assert_eq!(miss.status, EvalCacheStatus::Miss);
        assert!(
            miss.tracked_files.len() >= 3,
            "must track entry file plus transitive stdlib imports, got {:?}",
            miss.tracked_files
        );

        // 2. Warm in-memory repeat -> HitMemory (byte-identical JSON).
        let mem_hit = cache.eval_file_to_json(&example_path, &paths).unwrap();
        assert_eq!(mem_hit.status, EvalCacheStatus::HitMemory);
        assert_eq!(mem_hit.json, miss.json);
        assert_eq!(mem_hit.cache_key, miss.cache_key);

        // 3. Fresh cache instance pointing at same disk dir -> HitDisk (byte-identical JSON).
        let mut fresh_cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let (cached_drv, disk_hit) =
            fresh_cache.eval_file_and_deserialize::<CrunchDerivation>(&example_path, &paths).unwrap();
        assert_eq!(disk_hit.status, EvalCacheStatus::HitDisk);
        assert_eq!(disk_hit.json, miss.json);
        assert_eq!(disk_hit.cache_key, miss.cache_key);

        // 4. Prove cached JSON converts identically through crunch_glue::convert.
        let mut cached_conv_cache = crunch_glue::ConversionCache::default();
        let (cached_drv_path, cached_nix_drv) = crunch_glue::convert(&cached_drv, &mut cached_conv_cache).unwrap();
        assert_eq!(cached_drv.name, "nickel-118-demo-2.0");
        assert_eq!(cached_drv_path, uncached_drv_path);
        assert_eq!(cached_nix_drv, uncached_nix_drv);
        assert_eq!(cached_nix_drv.input_derivations.len(), 3);
    }

    #[test]
    fn evaluate_attr_to_canonical_json_projects_lazily_and_rejects_empty_segments() {
        let src_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("attrs.ncl");
        std::fs::write(
            &main,
            r#"{
              nested = { answer = 42, label = "ok" },
              broken = std.fail_with "unselected field must remain lazy",
            }"#,
        )
        .unwrap();

        let answer =
            evaluate_attr_to_canonical_json(&main, &[], &["nested".to_string(), "answer".to_string()]).unwrap();
        assert_eq!(answer, "42");

        let nested = evaluate_attr_to_canonical_json(&main, &[], &["nested".to_string()]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&nested).unwrap();
        assert_eq!(parsed, serde_json::json!({ "answer": 42, "label": "ok" }));

        assert!(evaluate_attr_to_canonical_json(&main, &[], &[]).is_err());
        assert!(evaluate_attr_to_canonical_json(&main, &[], &[String::new()]).is_err());
    }
}
