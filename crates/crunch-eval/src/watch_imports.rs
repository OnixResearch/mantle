//! Files whose changes can invalidate one file-backed Nickel evaluation.
//!
//! Walk the parsed import expressions, not text matches: comments and string
//! literals must not create phantom dependencies. Each candidate is selected
//! in Nickel's importer-directory-then-import-path order. This scan is a
//! watch hint, not evaluation authority: a failed scan never admits goals.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use nickel_lang_core::cache::CacheHub;
use nickel_lang_core::cache::InputFormat;
use nickel_lang_core::cache::SourcePath;
use nickel_lang_core::cache::normalize_path;
use nickel_lang_core::parser::ErrorTolerantParserCompat;
use nickel_lang_core::parser::grammar::TermParser;
use nickel_lang_core::parser::lexer::Lexer;
use nickel_lang_core::position::PosTable;
use nickel_lang_core::term::Import;
use nickel_lang_core::term::RecRecordData;
use nickel_lang_core::term::Term;
use nickel_lang_core::term::record::Field;
use nickel_lang_core::term::record::RecordAttrs;
use nickel_lang_core::traverse::Traverse;
use nickel_lang_core::traverse::TraverseControl;

use crate::Error;

const MAX_WATCH_FILES: usize = 2_048;
const MAX_WATCH_FILE_BYTES: usize = 16_777_216;
const MAX_WATCH_TOTAL_BYTES: usize = 134_217_728;
/// Record attributes of a manifest that carries no record annotation.
const PLAIN_RECORD_ATTRS: RecordAttrs = RecordAttrs {
    open: false,
    frozen: false,
};

/// Telemetry reported by [`SharedImportCache::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SharedImportCacheStats {
    /// Distinct files read, BLAKE3-hashed, and (for Nickel files) parsed from disk.
    pub files_scanned: u64,
    /// Repeated lookups satisfied from the shared batch cache without re-reading or re-hashing.
    pub cache_hits: u64,
    /// Number of unique `(path, format)` entries retained in the shared cache.
    pub unique_entries: usize,
}

#[derive(Clone)]
struct CachedFileScan {
    len_bytes: usize,
    blake3: [u8; 32],
    discovered_imports: Vec<(OsString, InputFormat)>,
}

#[derive(Default)]
struct SharedImportInner {
    entries: RwLock<BTreeMap<(PathBuf, u8), CachedFileScan>>,
    files_scanned: AtomicU64,
    cache_hits: AtomicU64,
}

/// Thread-safe per-batch import-parse and BLAKE3-digest cache.
///
/// Parallel batch evaluations share one [`SharedImportCache`] across worker
/// threads so shared imports (such as `lib.ncl` or large catalog lockfiles)
/// are read, BLAKE3-hashed, and parsed for direct imports at most once per batch.
#[derive(Clone, Default)]
pub struct SharedImportCache {
    inner: Arc<SharedImportInner>,
}

impl SharedImportCache {
    /// Create an empty shared import/digest cache for one evaluation batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return scan and cache-hit telemetry for this batch cache.
    pub fn stats(&self) -> SharedImportCacheStats {
        let unique_entries = self.inner.entries.read().unwrap_or_else(PoisonError::into_inner).len();
        SharedImportCacheStats {
            files_scanned: self.inner.files_scanned.load(Ordering::Relaxed),
            cache_hits: self.inner.cache_hits.load(Ordering::Relaxed),
            unique_entries,
        }
    }

    /// Clear all cached entries.
    pub fn clear(&self) {
        self.inner.entries.write().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// Hash a single file (without parsing Nickel imports) via the shared digest cache.
    pub(crate) fn hash_file_only(&self, path: &Path, read_limit_bytes: usize) -> Result<([u8; 32], usize), Error> {
        let normalized = normalize_path(path).map_err(Error::Io)?;
        let key = (normalized.clone(), format_tag(InputFormat::Text));
        if let Some(hit) = self.inner.entries.read().unwrap_or_else(PoisonError::into_inner).get(&key) {
            if hit.len_bytes > read_limit_bytes {
                return Err(boundary("watched Nickel sources exceed byte limit"));
            }
            self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((hit.blake3, hit.len_bytes));
        }
        // Also reuse an already-scanned Nickel entry for the same path if present.
        let ncl_key = (normalized.clone(), format_tag(InputFormat::Nickel));
        if let Some(hit) = self.inner.entries.read().unwrap_or_else(PoisonError::into_inner).get(&ncl_key) {
            if hit.len_bytes > read_limit_bytes {
                return Err(boundary("watched Nickel sources exceed byte limit"));
            }
            self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok((hit.blake3, hit.len_bytes));
        }

        let scan = scan_single_file(&normalized, InputFormat::Text, read_limit_bytes)?;
        let out = (scan.blake3, scan.len_bytes);
        self.inner.files_scanned.fetch_add(1, Ordering::Relaxed);
        self.inner.entries.write().unwrap_or_else(PoisonError::into_inner).entry(key).or_insert(scan);
        Ok(out)
    }

    fn scan_cached(&self, path: &Path, format: InputFormat, read_limit_bytes: usize) -> Result<CachedFileScan, Error> {
        let key = (path.to_path_buf(), format_tag(format));
        if let Some(hit) = self.inner.entries.read().unwrap_or_else(PoisonError::into_inner).get(&key) {
            if hit.len_bytes > read_limit_bytes {
                return Err(boundary("watched Nickel sources exceed byte limit"));
            }
            self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit.clone());
        }

        let scan = scan_single_file(path, format, read_limit_bytes)?;
        self.inner.files_scanned.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.inner.entries.write().unwrap_or_else(PoisonError::into_inner);
        Ok(guard.entry(key).or_insert(scan).clone())
    }
}

fn format_tag(format: InputFormat) -> u8 {
    match format {
        InputFormat::Nickel => 1,
        InputFormat::Json => 2,
        InputFormat::Yaml => 3,
        InputFormat::Toml => 4,
        InputFormat::Text => 5,
    }
}

/// Return a stable, sorted set of the root and transitive on-disk imports.
///
/// Bounds prevent an import fanout from making a polling watch consume
/// unbounded memory or open arbitrarily many sources. The caller must keep
/// the previous admitted source set and goals when this returns an error.
/// In particular, missing imports are not silently removed from the watch.
/// Every watch evaluation failure should be retried at the bounded poll rate
/// so a newly created missing import can recover without another root edit.
///
/// This scan alone cannot establish a stable source snapshot across edits;
/// the caller must confirm the observed fingerprints around goal admission.
/// Non-Nickel imports are watched as files, but have no Nickel child imports.
///
/// The file paths deliberately use Nickel's lexical normalization, not
/// `canonicalize`: the Nickel source cache doesn't resolve symlinks.
///
/// # Errors
///
/// Returns an error if any candidate cannot be read, parsed, or bounded.
/// The caller must not retract the last admitted goals on that error.
///
/// # Panics
///
/// Never intentionally panics on malformed source.
///
/// # Examples
///
/// The return value includes the root source even without imports.
pub fn source_dependencies(root: &Path, import_paths: &[OsString]) -> Result<Vec<PathBuf>, Error> {
    let root = normalize_path(root).map_err(Error::Io)?;
    let scope = crate::import_paths_for_file(&root, import_paths);
    source_dependencies_in_scope(&root, &scope)
}

/// Discover all transitive on-disk imports of `root` and return their normalized
/// paths together with their BLAKE3 digests and byte lengths in a single read pass.
///
/// When `shared` is `Some`, repeated reads/parses/hashes of shared imports across
/// parallel batch targets are deduplicated automatically.
pub(crate) fn source_dependencies_with_digests(
    root: &Path,
    import_paths: &[OsString],
    shared: Option<&SharedImportCache>,
) -> Result<BTreeMap<PathBuf, ([u8; 32], usize)>, Error> {
    let root = normalize_path(root).map_err(Error::Io)?;
    let scope = crate::import_paths_for_file(&root, import_paths);
    source_dependencies_with_digests_in_scope(&root, &scope, shared)
}

pub(crate) fn source_dependencies_in_scope(root: &Path, import_paths: &[OsString]) -> Result<Vec<PathBuf>, Error> {
    let map = source_dependencies_with_digests_in_scope(root, import_paths, None)?;
    Ok(map.into_keys().collect())
}

fn source_dependencies_with_digests_in_scope(
    root: &Path,
    import_paths: &[OsString],
    shared: Option<&SharedImportCache>,
) -> Result<BTreeMap<PathBuf, ([u8; 32], usize)>, Error> {
    let root = normalize_path(root).map_err(Error::Io)?;
    let mut pending = vec![(root, InputFormat::Nickel)];
    let mut observed: BTreeSet<PathBuf> = BTreeSet::new();
    let mut digests: BTreeMap<PathBuf, ([u8; 32], usize)> = BTreeMap::new();
    let mut total_bytes = 0_usize;

    while let Some((path, format)) = pending.pop() {
        if !observed.insert(path.clone()) {
            continue;
        }
        if observed.len() > MAX_WATCH_FILES {
            return Err(boundary("too many watched Nickel source files"));
        }
        let remaining = MAX_WATCH_TOTAL_BYTES.saturating_sub(total_bytes);
        let read_limit_bytes = MAX_WATCH_FILE_BYTES.min(remaining);
        let scan = match shared {
            Some(cache) => cache.scan_cached(&path, format, read_limit_bytes)?,
            None => scan_single_file(&path, format, read_limit_bytes)?,
        };
        total_bytes = total_bytes
            .checked_add(scan.len_bytes)
            .filter(|t| *t <= MAX_WATCH_TOTAL_BYTES)
            .ok_or_else(|| boundary("watched Nickel sources exceed byte limit"))?;
        digests.insert(path.clone(), (scan.blake3, scan.len_bytes));
        if format != InputFormat::Nickel {
            continue;
        }
        enqueue_resolved_imports(&path, scan.discovered_imports, import_paths, &mut pending)?;
    }

    debug_assert!(observed.len() <= MAX_WATCH_FILES);
    debug_assert!(total_bytes <= MAX_WATCH_TOTAL_BYTES);
    Ok(digests)
}

fn scan_single_file(path: &Path, format: InputFormat, read_limit_bytes: usize) -> Result<CachedFileScan, Error> {
    let mut bytes = Vec::new();
    let file_read_limit_bytes =
        u64::try_from(read_limit_bytes).map_err(|_| boundary("watched Nickel read limit cannot fit u64"))?;
    std::fs::File::open(path)?.take(file_read_limit_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > read_limit_bytes {
        return Err(boundary("watched Nickel sources exceed byte limit"));
    }
    let len_bytes = bytes.len();
    let blake3 = *blake3::hash(&bytes).as_bytes();
    if format != InputFormat::Nickel {
        return Ok(CachedFileScan {
            len_bytes,
            blake3,
            discovered_imports: Vec::new(),
        });
    }
    let source = String::from_utf8(bytes).map_err(|_| boundary("watched Nickel source is not UTF-8"))?;
    let mut cache = CacheHub::new();
    let id = cache.replace_string(SourcePath::Path(path.to_path_buf(), format), source);
    let parsed = TermParser::new()
        .parse_strict_compat(&mut PosTable::new(), id, Lexer::new(cache.sources.source(id)))
        .map_err(|_| boundary("could not parse watched Nickel source"))?;
    let mut discovered_paths = Vec::new();
    enum ScanStop {
        ImportBudget,
        PackageImport,
    }
    let stop = parsed.traverse_ref(
        &mut |value: &nickel_lang_core::eval::value::NickelValue, _: &()| {
            match value.as_term() {
                Some(Term::Import(Import::Path { path, format })) => {
                    if discovered_paths.len() >= MAX_WATCH_FILES {
                        return TraverseControl::Return(ScanStop::ImportBudget);
                    }
                    discovered_paths.push((path.clone(), *format));
                }
                Some(Term::Import(Import::Package { .. })) => {
                    return TraverseControl::Return(ScanStop::PackageImport);
                }
                _ => {}
            }
            TraverseControl::Continue
        },
        &(),
    );
    match stop {
        Some(ScanStop::ImportBudget) => return Err(boundary("too many watched Nickel imports")),
        Some(ScanStop::PackageImport) => {
            return Err(boundary("watched Nickel package imports need an explicit package map"));
        }
        None => {}
    }
    Ok(CachedFileScan {
        len_bytes,
        blake3,
        discovered_imports: discovered_paths,
    })
}

fn enqueue_resolved_imports(
    path: &Path,
    discovered_paths: Vec<(OsString, InputFormat)>,
    import_paths: &[OsString],
    pending: &mut Vec<(PathBuf, InputFormat)>,
) -> Result<(), Error> {
    for (import, format) in discovered_paths {
        let parent = path.parent().ok_or_else(|| boundary("watched source has no parent directory"))?;
        let found = std::iter::once(parent.to_path_buf())
            .chain(import_paths.iter().map(PathBuf::from))
            .find_map(|base| {
                let candidate = base.join(&import);
                std::fs::File::open(&candidate).ok().map(|_| candidate)
            })
            .ok_or_else(|| boundary("watched Nickel import is missing or unreadable"))?;
        pending.push((normalize_path(found).map_err(Error::Io)?, format));
    }
    Ok(())
}
fn boundary(message: &str) -> Error {
    Error::Boundary(message.to_string())
}

/// Attribute only independent, unannotated direct-import roots. Everything else
/// requires fresh evaluation; a syntactic label is not a dependency proof.
pub(crate) fn independent_import_roots(
    source: &str,
    root: &Path,
    scope: &[OsString],
) -> Result<Option<std::collections::BTreeMap<String, Vec<PathBuf>>>, Error> {
    let mut cache = CacheHub::new();
    let id = cache.replace_string(SourcePath::Query, source.to_string());
    let parsed = TermParser::new()
        .parse_strict_compat(&mut PosTable::new(), id, Lexer::new(cache.sources.source(id)))
        .map_err(|_| boundary("could not parse watched Nickel source"))?;
    let Some(Term::RecRecord(data)) = parsed.as_term() else {
        return Ok(None);
    };
    if !is_plain_manifest(data) {
        return Ok(None);
    }
    let mut collected = Vec::with_capacity(data.record.fields.len());
    for (label, field) in &data.record.fields {
        let Some(dependencies) = independent_root_dependencies(field, root, scope)? else {
            return Ok(None);
        };
        collected.push((label.label().to_string(), dependencies));
    }
    assert_eq!(collected.len(), data.record.fields.len());
    debug_assert!(collected.iter().all(|(_, dependencies)| !dependencies.is_empty()));
    Ok(Some(collected.into_iter().collect()))
}

/// Whether a manifest is a plain record that can carry independent roots.
fn is_plain_manifest(data: &RecRecordData) -> bool {
    if !data.includes.is_empty() || !data.dyn_fields.is_empty() {
        return false;
    }
    if data.record.attrs != PLAIN_RECORD_ATTRS {
        return false;
    }
    if data.record.sealed_tail.is_some() {
        return false;
    }
    if data.record.fields.keys().any(|key| key.label() == "name") {
        return false;
    }
    true
}

/// The import path of a manifest field, when the field is a plain Nickel import.
fn plain_import_path(field: &Field) -> Option<OsString> {
    if !field.metadata.is_empty() || !field.pending_contracts.is_empty() {
        return None;
    }
    let Some(Term::Import(Import::Path {
        path,
        format: InputFormat::Nickel,
    })) = field.value.as_ref().and_then(|value| value.as_term())
    else {
        return None;
    };
    Some(path.clone())
}

/// The dependencies of one manifest field, when that field is an independent
/// import whose own sources do not reach back into the manifest.
fn independent_root_dependencies(
    field: &Field,
    root: &Path,
    scope: &[OsString],
) -> Result<Option<Vec<PathBuf>>, Error> {
    let Some(import_path) = plain_import_path(field) else {
        return Ok(None);
    };
    let mut pending = Vec::new();
    enqueue_resolved_imports(root, vec![(import_path, InputFormat::Nickel)], scope, &mut pending)?;
    let (path, _) = pending.pop().ok_or_else(|| boundary("root import did not resolve"))?;
    let dependencies = source_dependencies_in_scope(&path, scope)?;
    // An import of this manifest can introduce root/sibling recursion.
    if dependencies.iter().any(|path| path == root) {
        return Ok(None);
    }
    Ok(Some(dependencies))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_transitive_imports_and_ignores_comments_and_strings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("main.ncl");
        let mid = dir.path().join("mid.ncl");
        let leaf = dir.path().join("leaf.ncl");
        std::fs::write(&root, "# import \"ghost.ncl\"\nlet x = import \"mid.ncl\" in x").unwrap();
        std::fs::write(&mid, "let x = import \"leaf.ncl\" in x").unwrap();
        std::fs::write(&leaf, "\"import \\\"ghost.ncl\\\"\"").unwrap();
        assert_eq!(source_dependencies(&root, &[]).unwrap(), vec![leaf, root, mid]);
    }

    #[test]
    fn import_search_prefers_importer_parent_and_rejects_missing_or_broken_imports() {
        let root_dir = tempfile::tempdir().unwrap();
        let extra_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().join("main.ncl");
        let local = root_dir.path().join("dep.ncl");
        let extra = extra_dir.path().join("dep.ncl");
        let paths = [extra_dir.path().as_os_str().to_owned()];
        std::fs::write(&root, "import \"dep.ncl\"").unwrap();
        assert!(source_dependencies(&root, &paths).is_err());
        std::fs::write(&extra, "1").unwrap();
        let mut expected = vec![root.clone(), extra];
        expected.sort();
        assert_eq!(source_dependencies(&root, &paths).unwrap(), expected);
        std::fs::write(&local, "syntax error: ??").unwrap();
        assert!(source_dependencies(&root, &paths).is_err());
        std::fs::write(&local, "1").unwrap();
        assert_eq!(source_dependencies(&root, &paths).unwrap(), vec![local, root]);
    }

    #[test]
    fn cyclic_imports_do_not_revisit_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("main.ncl");
        let second = dir.path().join("second.ncl");
        std::fs::write(&root, "import \"second.ncl\"").unwrap();
        std::fs::write(&second, "import \"main.ncl\"").unwrap();
        assert_eq!(source_dependencies(&root, &[]).unwrap(), vec![root, second]);
    }

    #[test]
    fn shared_import_cache_deduplicates_shared_transitive_imports() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared.ncl");
        let a = dir.path().join("a.ncl");
        let b = dir.path().join("b.ncl");
        let c = dir.path().join("c.ncl");
        std::fs::write(&shared, "{ base = 10 }").unwrap();
        std::fs::write(&a, "let s = import \"shared.ncl\" in { v = s.base + 1 }").unwrap();
        std::fs::write(&b, "let s = import \"shared.ncl\" in { v = s.base + 2 }").unwrap();
        std::fs::write(&c, "let s = import \"shared.ncl\" in { v = s.base + 3 }").unwrap();

        let cache = SharedImportCache::new();
        for p in [&a, &b, &c] {
            let deps = source_dependencies_with_digests(p, &[], Some(&cache)).unwrap();
            assert_eq!(deps.len(), 2);
        }
        let st = cache.stats();
        assert_eq!(st.unique_entries, 4, "3 roots + 1 shared import");
        assert_eq!(st.files_scanned, 4, "shared.ncl must be parsed and hashed only once");
        assert_eq!(st.cache_hits, 2, "b and c reuse shared.ncl from cache");
    }
}
