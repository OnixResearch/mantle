//! Hermetic import-closure confinement (Pillar #6) and Rayon parallel field
//! evaluation (Pillar #3) for `crunch-eval`.
//!
//! - [`verify_confined_import_closure`] walks the full transitive import graph of an entry `.ncl`
//!   file via [`crate::watch_imports::source_dependencies`], canonicalizes every discovered file
//!   (resolving `..` and symlinks), fails closed if any file lies outside the allowed roots or
//!   embedded stdlib roots, and computes a canonical domain-separated BLAKE3 closure digest.
//! - [`evaluate_fields_parallel`] evaluates independent top-level record fields concurrently across
//!   Rayon worker threads in deterministic input order, reusing [`crate::IncrementalEvalCache`]
//!   memory and disk tiers when supplied.
//! - [`discover_top_level_record_fields`] performs shallow Nickel evaluation (WHNF) to enumerate
//!   top-level record keys without forcing field values.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use rayon::prelude::*;
use serde::Deserialize;
use serde::Serialize;

use crate::Context;
use crate::Error;
use crate::EvalCacheStatus;
use crate::EvalTarget;
use crate::IncrementalEvalCache;
use crate::eval_cache::capture_base_key_hasher;
use crate::eval_cache::eval_attr_source_to_canonical_json;
use crate::eval_cache::finalize_key_for_target;
use crate::import_paths_for_file;
use crate::stdlib;
use crate::watch_imports;

/// Canonical domain separator folded into [`ConfinedEvalClosure::closure_blake3`].
pub const CLOSURE_BLAKE3_DOMAIN: &[u8] = b"mantle-nickel-closure-v1\0";

const MAX_CLOSURE_FILE_BYTES: u64 = 2_097_152;
const MAX_CLOSURE_TOTAL_BYTES: u64 = 16_777_216;
const BLAKE3_HEX_LEN: usize = 64;

/// Verified, hermetically confined transitive Nickel import closure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinedEvalClosure {
    /// Canonical path of the evaluated entry `.ncl` file.
    pub entry_file: PathBuf,
    /// Deterministically sorted `(normalized_path, blake3_hex)` pairs for every
    /// file in the transitive import closure (including `entry_file`).
    pub files: Vec<(String, String)>,
    /// Canonical domain-separated 64-hex BLAKE3 digest over `files`.
    pub closure_blake3: String,
}

/// Result of evaluating a single top-level Nickel record field via
/// [`evaluate_fields_parallel`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParallelFieldEvalResult {
    /// Top-level record field name.
    pub field: String,
    /// Canonical JSON serialization of the evaluated field value.
    pub canonical_json: String,
    /// Cache tier outcome (`HitMemory`, `HitDisk`, or `Miss`).
    pub cache_status: EvalCacheStatus,
    /// Wall-clock evaluation duration for this field in microseconds.
    pub elapsed_us: u64,
}

/// Discover every transitive import of `entry_file`, enforce strict confinement
/// inside `allowed_roots` (plus trusted embedded stdlib roots), and return a
/// deterministic content-addressed [`ConfinedEvalClosure`].
///
/// Fails closed with [`Error::Boundary`] or [`Error::Io`] if:
/// - `allowed_roots` is empty or contains a missing/non-directory path,
/// - any transitive import cannot be resolved or read within byte bounds, or
/// - any canonicalized file (including symlinks and `..` traversals) lies outside every
///   canonicalized root in `allowed_roots` and trusted stdlib roots.
pub fn verify_confined_import_closure(
    entry_file: &Path,
    allowed_roots: &[PathBuf],
    import_paths: &[PathBuf],
) -> Result<ConfinedEvalClosure, Error> {
    if entry_file.as_os_str().is_empty() {
        return Err(boundary("entry_file must not be empty"));
    }
    if allowed_roots.is_empty() {
        return Err(boundary("allowed_roots must contain at least one directory"));
    }

    let canonical_allowed = canonicalize_allowed_roots(allowed_roots)?;
    let canonical_stdlib = trusted_stdlib_roots();
    let canonical_entry = std::fs::canonicalize(entry_file)?;

    let os_import_paths = to_os_strings(import_paths);
    let discovered = watch_imports::source_dependencies(entry_file, &os_import_paths)?;

    let mut hashed_files: BTreeMap<String, String> = BTreeMap::new();
    let mut remaining_bytes = MAX_CLOSURE_TOTAL_BYTES;

    for discovered_path in &discovered {
        let canonical_file = std::fs::canonicalize(discovered_path)?;
        let normalized_key = confined_path_key(&canonical_file, &canonical_allowed, &canonical_stdlib)?;
        let digest_hex = hash_bounded_file(&canonical_file, &mut remaining_bytes)?;
        debug_assert_eq!(digest_hex.len(), BLAKE3_HEX_LEN, "file BLAKE3 hex must be 64 chars");
        hashed_files.insert(normalized_key, digest_hex);
    }

    let files: Vec<(String, String)> = hashed_files.into_iter().collect();
    let closure_blake3 = compute_closure_blake3(&files)?;
    debug_assert_eq!(closure_blake3.len(), BLAKE3_HEX_LEN, "closure BLAKE3 hex must be 64 chars");

    Ok(ConfinedEvalClosure {
        entry_file: canonical_entry,
        files,
        closure_blake3,
    })
}

/// Evaluate independent top-level record fields of `entry_file` concurrently
/// using Rayon, returning results in deterministic input order.
///
/// When `cache` is `Some`, each field consults the read-only memory and disk
/// cache tiers under `EvalTarget::attr_path([field])` before invoking Nickel,
/// and newly evaluated misses are persisted to the disk tier (when configured)
/// after verifying the source snapshot did not change during evaluation.
pub fn evaluate_fields_parallel(
    entry_file: &Path,
    fields: &[String],
    import_paths: &[PathBuf],
    cache: Option<&IncrementalEvalCache>,
) -> Result<Vec<ParallelFieldEvalResult>, Error> {
    if entry_file.as_os_str().is_empty() {
        return Err(boundary("entry_file must not be empty"));
    }
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    for field in fields {
        if field.is_empty() {
            return Err(boundary("parallel field name must not be empty"));
        }
    }

    let os_import_paths = to_os_strings(import_paths);
    let source = std::fs::read_to_string(entry_file)?;

    let pre_snapshot = match cache {
        Some(_) => capture_base_key_hasher(entry_file, &os_import_paths).ok().map(|(h, _)| h),
        None => None,
    };

    let evaluated: Vec<(ParallelFieldEvalResult, Option<String>)> = fields
        .par_iter()
        .map(|field| {
            evaluate_single_field_worker(entry_file, &source, field, &os_import_paths, cache, pre_snapshot.as_ref())
        })
        .collect::<Result<Vec<_>, ParallelWorkerError>>()
        .map_err(ParallelWorkerError::into_error)?;

    if let (Some(cache_ref), Some(pre_hasher)) = (cache, pre_snapshot)
        && cache_ref.disk_dir().is_some()
        && evaluated.iter().any(|(_, miss_key)| miss_key.is_some())
        && let Ok((post_hasher, _)) = capture_base_key_hasher(entry_file, &os_import_paths)
        && pre_hasher.finalize() == post_hasher.finalize()
    {
        for (result, miss_key) in &evaluated {
            if let Some(key) = miss_key {
                cache_ref.persist_disk_if_configured(key, &result.canonical_json);
            }
        }
    }

    Ok(evaluated.into_iter().map(|(result, _)| result).collect())
}

/// Discover all defined top-level record field names of `entry_file` via
/// shallow Nickel evaluation (WHNF), without forcing individual field values.
pub fn discover_top_level_record_fields(entry_file: &Path, import_paths: &[PathBuf]) -> Result<Vec<String>, Error> {
    if entry_file.as_os_str().is_empty() {
        return Err(boundary("entry_file must not be empty"));
    }

    let source = std::fs::read_to_string(entry_file)?;
    let os_import_paths = to_os_strings(import_paths);
    let scope = import_paths_for_file(entry_file, &os_import_paths);

    let mut ctx = Context::new().with_added_import_paths(scope).with_source_name(entry_file.display().to_string());
    let shallow = ctx.eval_shallow(&source).map_err(Error::Eval)?;

    let record = shallow
        .as_record()
        .ok_or_else(|| boundary(&format!("top-level Nickel value in '{}' is not a record", entry_file.display())))?;

    let mut fields: Vec<String> = Vec::with_capacity(record.len());
    for (key, value) in record.iter() {
        if value.is_some() {
            fields.push(key.to_owned());
        }
    }
    fields.sort();
    fields.dedup();
    Ok(fields)
}

enum ParallelWorkerError {
    Io(std::io::Error),
    Boundary(String),
    Serde(String),
    Eval { field: String, message: String },
}

impl ParallelWorkerError {
    fn from_eval_error(field: &str, err: Error) -> Self {
        match err {
            Error::Io(io_err) => Self::Io(io_err),
            Error::Boundary(msg) => Self::Boundary(msg),
            Error::Serde(msg) => Self::Serde(msg),
            other => Self::Eval {
                field: field.to_owned(),
                message: other.to_string(),
            },
        }
    }

    fn into_error(self) -> Error {
        match self {
            Self::Io(io_err) => Error::Io(io_err),
            Self::Boundary(msg) => Error::Boundary(msg),
            Self::Serde(msg) => Error::Serde(msg),
            Self::Eval { field, message } => Error::Labeled {
                label: field,
                source: Box::new(Error::Boundary(message)),
            },
        }
    }
}

fn evaluate_single_field_worker(
    entry_file: &Path,
    source: &str,
    field: &str,
    os_import_paths: &[OsString],
    cache: Option<&IncrementalEvalCache>,
    base_hasher: Option<&blake3::Hasher>,
) -> Result<(ParallelFieldEvalResult, Option<String>), ParallelWorkerError> {
    let start = Instant::now();
    let target = EvalTarget::attr_path([field]);

    let field_cache_key = match base_hasher {
        Some(hasher) => Some(
            finalize_key_for_target(hasher.clone(), &target)
                .map_err(|err| ParallelWorkerError::from_eval_error(field, err))?,
        ),
        None => None,
    };

    if let (Some(cache_ref), Some(cache_key)) = (cache, field_cache_key.as_deref())
        && let Some((canonical_json, cache_status)) = cache_ref.lookup_readonly(cache_key)
    {
        let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        return Ok((
            ParallelFieldEvalResult {
                field: field.to_owned(),
                canonical_json,
                cache_status,
                elapsed_us,
            },
            None,
        ));
    }

    let canonical_json = eval_attr_source_to_canonical_json(entry_file, source, os_import_paths, &[field.to_owned()])
        .map_err(|err| ParallelWorkerError::from_eval_error(field, err))?;
    let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);

    Ok((
        ParallelFieldEvalResult {
            field: field.to_owned(),
            canonical_json,
            cache_status: EvalCacheStatus::Miss,
            elapsed_us,
        },
        field_cache_key,
    ))
}

fn canonicalize_allowed_roots(allowed_roots: &[PathBuf]) -> Result<Vec<PathBuf>, Error> {
    let mut canonical = Vec::with_capacity(allowed_roots.len());
    for root in allowed_roots {
        let resolved = std::fs::canonicalize(root)?;
        if !resolved.is_dir() {
            return Err(boundary(&format!("allowed_roots entry '{}' is not a directory", resolved.display())));
        }
        canonical.push(resolved);
    }
    Ok(canonical)
}

fn trusted_stdlib_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(source_dir) = stdlib::source_stdlib_dir()
        && source_dir.is_dir()
    {
        roots.push(source_dir);
    }
    let embedded_dir = stdlib::default_embedded_stdlib_dir();
    if let Ok(canonical) = std::fs::canonicalize(&embedded_dir)
        && canonical.is_dir()
        && !roots.contains(&canonical)
    {
        roots.push(canonical);
    }
    roots
}

fn confined_path_key(
    canonical_file: &Path,
    canonical_allowed: &[PathBuf],
    canonical_stdlib: &[PathBuf],
) -> Result<String, Error> {
    // Prefer the most specific (longest) matching allowed root.
    let mut best_allowed: Option<(usize, usize, &Path)> = None;
    for (idx, root) in canonical_allowed.iter().enumerate() {
        if let Ok(rel) = canonical_file.strip_prefix(root) {
            let depth = root.components().count();
            let replace = match best_allowed {
                Some((_, best_depth, _)) => depth > best_depth,
                None => true,
            };
            if replace {
                best_allowed = Some((idx, depth, rel));
            }
        }
    }

    if let Some((idx, _, rel)) = best_allowed {
        let rel_str = normalize_rel_path(rel)?;
        if canonical_allowed.len() == 1 {
            return Ok(rel_str);
        }
        return Ok(format!("root{idx}/{rel_str}"));
    }

    for stdlib_root in canonical_stdlib {
        if let Ok(rel) = canonical_file.strip_prefix(stdlib_root) {
            let rel_str = normalize_rel_path(rel)?;
            return Ok(format!("stdlib/{rel_str}"));
        }
    }

    let allowed_display: Vec<String> = canonical_allowed.iter().map(|p| p.display().to_string()).collect();
    Err(boundary(&format!(
        "hermetic import-closure escape rejected: '{}' lies outside allowed roots [{}]",
        canonical_file.display(),
        allowed_display.join(", ")
    )))
}

fn normalize_rel_path(rel: &Path) -> Result<String, Error> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let text = seg.to_str().ok_or_else(|| boundary("confined import path contains non-UTF-8 segment"))?;
                parts.push(text);
            }
            Component::CurDir => {}
            _ => {
                return Err(boundary(&format!(
                    "unexpected relative path component in confined import '{}'",
                    rel.display()
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(boundary("confined import path resolved to empty relative path"));
    }
    Ok(parts.join("/"))
}

fn hash_bounded_file(path: &Path, remaining_bytes: &mut u64) -> Result<String, Error> {
    let limit = (*remaining_bytes).min(MAX_CLOSURE_FILE_BYTES);
    let mut bytes = Vec::new();
    File::open(path)?.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    let read_bytes = u64::try_from(bytes.len()).map_err(|_| boundary("closure file length overflow"))?;
    if read_bytes > limit {
        return Err(boundary("confined Nickel import closure exceeds byte budget"));
    }
    *remaining_bytes = remaining_bytes.saturating_sub(read_bytes);
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn compute_closure_blake3(files: &[(String, String)]) -> Result<String, Error> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CLOSURE_BLAKE3_DOMAIN);
    let count = u64::try_from(files.len()).map_err(|_| boundary("closure file count overflow"))?;
    hasher.update(&count.to_le_bytes());
    for (key, digest) in files {
        let key_len = u64::try_from(key.len()).map_err(|_| boundary("closure key length overflow"))?;
        hasher.update(&key_len.to_le_bytes());
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
        hasher.update(b"\n");
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn to_os_strings(paths: &[PathBuf]) -> Vec<OsString> {
    paths.iter().map(|p| p.as_os_str().to_owned()).collect()
}

fn boundary(message: &str) -> Error {
    Error::Boundary(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluate_attr_to_canonical_json;
    use crate::evaluate_str;
    use crate::evaluate_to_canonical_json;

    fn stdlib_import_os_paths() -> Vec<OsString> {
        vec![stdlib::stdlib_import_path().unwrap().into_os_string()]
    }

    fn eval_tcb_contract(contract_name: &str, value_expr: &str) -> Result<crate::Expr, Error> {
        let source = format!(r#"let tcb = import "tcb_contracts.ncl" in ({value_expr}) | tcb.{contract_name}"#);
        evaluate_str(&source, &stdlib_import_os_paths())
    }

    fn assert_contract_accepts(contract_name: &str, valid_values: &[&str]) {
        for val in valid_values {
            let quoted = serde_json::to_string(val).unwrap();
            let result = eval_tcb_contract(contract_name, &quoted);
            assert!(result.is_ok(), "expected {contract_name} to ACCEPT {quoted}, got err: {:?}", result.err());
            assert_eq!(result.unwrap().as_str(), Some(*val));
        }
    }

    fn assert_contract_rejects(contract_name: &str, invalid_values: &[&str]) {
        for val in invalid_values {
            let quoted = serde_json::to_string(val).unwrap();
            let result = eval_tcb_contract(contract_name, &quoted);
            assert!(result.is_err(), "expected {contract_name} to REJECT {quoted}, but it passed");
        }
    }

    // ── Pillar #4: Mantle TCB stdlib contracts ─────────────────────────────

    #[test]
    fn tcb_store_hash32_accepts_valid_and_rejects_e_o_t_u_and_bad_lengths() {
        let valid_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        assert_eq!(valid_hash.len(), 32);
        assert_contract_accepts("StoreHash32", &[
            valid_hash,
            "00000000000000000000000000000000",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ]);
        assert_contract_rejects("StoreHash32", &[
            // Forbidden nixbase32 letters: e, o, t, u
            "e123456789abcdfghijklmnpqrsvwxyz",
            "0123456789abcdfghijklmnpqrsvwxyo",
            "0123456789abcdfthijklmnpqrsvwxyz",
            "0123456789abcdfghijklmnpqrsvwxyu",
            // Wrong length / uppercase / traversal
            "0123456789abcdfghijklmnpqrsvwxy",
            "0123456789abcdfghijklmnpqrsvwxyz0",
            "0123456789ABCDFGHJKLMNPQRSVWXYZ0",
            "../0123456789abcdfghijklmnpqrsvw",
            "",
        ]);
    }

    #[test]
    fn tcb_store_paths_accept_valid_and_reject_traversal_and_invalid_hashes() {
        let h = "0123456789abcdfghijklmnpqrsvwxyz";
        let nix_ok = format!("/nix/store/{h}-mantle-1.0.0+git_rev=abc");
        let mantle_ok = format!("/mantle/store/{h}-crunch_eval-0.1.0");
        let nix_dotdot = format!("/nix/store/{h}-pkg..escape");
        let mantle_dotdot = format!("/mantle/store/{h}-../evil");
        let nix_bad_hash = "/nix/store/e123456789abcdfghijklmnpqrsvwxyz-pkg";
        let mantle_bad_hash = "/mantle/store/0123456789abcdfghijklmnpqrsvwxyu-pkg";

        assert_contract_accepts("NixStorePath", &[&nix_ok]);
        assert_contract_rejects("NixStorePath", &[
            &mantle_ok,
            &nix_dotdot,
            nix_bad_hash,
            &format!("/nix/store/{h}-"),
            &format!("/nix/store/{h}-a/b"),
        ]);

        assert_contract_accepts("MantleStorePath", &[&mantle_ok]);
        assert_contract_rejects("MantleStorePath", &[
            &nix_ok,
            &mantle_dotdot,
            mantle_bad_hash,
            &format!("/mantle/store/{h}-"),
            &format!("/mantle/store/{h}-a/b"),
        ]);

        assert_contract_accepts("StorePath", &[&nix_ok, &mantle_ok]);
        assert_contract_rejects("StorePath", &[
            &nix_dotdot,
            &mantle_dotdot,
            nix_bad_hash,
            mantle_bad_hash,
            &format!("/tmp/store/{h}-pkg"),
        ]);
    }

    #[test]
    fn tcb_hashes_and_safe_crate_name_and_semver() {
        let b3_ok = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_contract_accepts("Blake3Hex64", &[b3_ok]);
        assert_contract_rejects("Blake3Hex64", &[
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0",
            "g123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ]);

        assert_contract_accepts("Sha256SriHash", &["sha256-mS+W55lQdax2NrsajeUrDGHXHtMTf6/JeauWtKt43XU="]);
        assert_contract_rejects("Sha256SriHash", &[
            "sha512-mS+W55lQdax2NrsajeUrDGHXHtMTf6/JeauWtKt43XU=",
            "sha256-mS+W55lQdax2NrsajeUrDGHXHtMTf6/JeauWtKt43XU",
            "sha256-short=",
            "sha256-mS+W55lQdax2NrsajeUrDGHXHtMTf6_JeauWtKt43XU=",
        ]);

        let max_len_crate = "a".repeat(64);
        let too_long_crate = "a".repeat(65);
        assert_contract_accepts("SafeCrateName", &["mantle", "crunch-eval", "_internal_01", "A", &max_len_crate]);
        assert_contract_rejects("SafeCrateName", &[
            "../evil",
            "foo/bar",
            "foo\\bar",
            "foo bar",
            "foo\nbar",
            "0leading_digit",
            "-leading-dash",
            "",
            &too_long_crate,
        ]);

        assert_contract_accepts("Semver", &[
            "0.1.0",
            "1.2.3",
            "10.20.30-alpha.1",
            "1.2.3-0.3.7+build.2026",
            "1.2.3+exp.sha.5114f85",
        ]);
        assert_contract_rejects("Semver", &["01.2.3", "1.02.3", "1.2", "v1.2.3", "1.2.3-01", "1.2.3-", "1.2.3+"]);
    }

    #[test]
    fn tcb_loopback_http_url_and_direct_lan_ipv4_fail_closed() {
        assert_contract_accepts("LoopbackHttpUrl", &[
            "http://127.0.0.1:1",
            "http://127.0.0.1:8787",
            "http://localhost:8080",
            "http://[::1]:65535",
            "http://127.0.0.1:65535",
        ]);
        assert_contract_rejects("LoopbackHttpUrl", &[
            "http://10.0.0.1:8787",
            "http://192.168.1.1:8787",
            "https://127.0.0.1:8787",
            "http://127.0.0.1:0",
            "http://127.0.0.1:080",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:8787/",
            "http://127.0.0.1:8787/v1/eval",
            "http://127.0.0.1:8787?foo=bar",
            "http://127.0.0.1:8787#frag",
            "http://user:pass@127.0.0.1:8787",
        ]);

        assert_contract_accepts("DirectLanIpv4", &[
            "10.0.0.1",
            "10.255.255.254",
            "172.16.0.1",
            "172.20.10.5",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.1.42",
        ]);
        assert_contract_rejects("DirectLanIpv4", &[
            "100.82.25.30",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "127.0.0.1",
            "8.8.8.8",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.1.1",
            "10.0.0.256",
            "10.0.0.01",
            "not-an-ip",
        ]);
    }

    #[test]
    fn lib_ncl_exports_tcb_contracts_in_embedded_stdlib() {
        let tmp = tempfile::tempdir().unwrap();
        let embedded = stdlib::write_stdlib(Some(tmp.path())).unwrap();
        assert!(embedded.join("tcb_contracts.ncl").exists());

        let expr = evaluate_str(
            r#"let mantle = import "lib.ncl" in {
                crate = "crunch_eval" | mantle.tcb.SafeCrateName,
                lan = "10.0.0.42" | mantle.tcb.DirectLanIpv4,
                ver = "1.18.0" | mantle.tcb.Semver,
            }"#,
            &[embedded.into_os_string()],
        )
        .unwrap();
        let rec = expr.as_record().unwrap();
        assert_eq!(rec.value_by_name("crate").unwrap().as_str(), Some("crunch_eval"));
        assert_eq!(rec.value_by_name("lan").unwrap().as_str(), Some("10.0.0.42"));
        assert_eq!(rec.value_by_name("ver").unwrap().as_str(), Some("1.18.0"));
    }

    // ── Pillar #6: Strictly hermetic import-closure confinement ────────────

    #[test]
    fn confined_import_closure_accepts_confined_tree_and_tracks_edits() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let leaf = sub.join("leaf.ncl");
        let main = root.path().join("main.ncl");
        std::fs::write(&leaf, r#"{ answer = 42 }"#).unwrap();
        std::fs::write(&main, r#"let l = import "sub/leaf.ncl" in { out = l.answer }"#).unwrap();

        let allowed = vec![root.path().to_path_buf()];
        let first = verify_confined_import_closure(&main, &allowed, &[]).unwrap();
        assert_eq!(first.entry_file, std::fs::canonicalize(&main).unwrap());
        assert_eq!(first.files.len(), 2);
        assert_eq!(first.files[0].0, "main.ncl");
        assert_eq!(first.files[1].0, "sub/leaf.ncl");
        assert_eq!(first.closure_blake3.len(), 64);

        // Deterministic repeat yields identical closure digest.
        let repeat = verify_confined_import_closure(&main, &allowed, &[]).unwrap();
        assert_eq!(repeat, first);

        // Single-byte edit inside transitive import mutates closure_blake3.
        std::fs::write(&leaf, r#"{ answer = 43 }"#).unwrap();
        let edited = verify_confined_import_closure(&main, &allowed, &[]).unwrap();
        assert_ne!(edited.closure_blake3, first.closure_blake3);
    }

    #[test]
    fn confined_import_closure_allows_embedded_stdlib_imports() {
        let root = tempfile::tempdir().unwrap();
        let stdlib_dir = stdlib::stdlib_import_path().unwrap();
        let main = root.path().join("main.ncl");
        std::fs::write(&main, r#"let tcb = import "tcb_contracts.ncl" in { name = "mantle" | tcb.SafeCrateName }"#)
            .unwrap();

        let closure = verify_confined_import_closure(&main, &[root.path().to_path_buf()], &[stdlib_dir]).unwrap();
        assert!(closure.files.iter().any(|(k, _)| k == "main.ncl"));
        assert!(closure.files.iter().any(|(k, _)| k == "stdlib/tcb_contracts.ncl"));
    }

    #[test]
    fn confined_import_closure_fails_closed_on_parent_escape() {
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("workspace");
        std::fs::create_dir_all(&inner).unwrap();

        let secret = outer.path().join("outside_secret.ncl");
        let main = inner.join("main.ncl");
        std::fs::write(&secret, r#"{ token = "super-secret" }"#).unwrap();
        std::fs::write(&main, r#"import "../outside_secret.ncl""#).unwrap();

        let err = verify_confined_import_closure(&main, &[inner], &[]).unwrap_err();
        let rendered = err.to_string();
        assert!(
            matches!(err, Error::Boundary(_)) && rendered.contains("escape"),
            "expected confinement escape boundary error, got: {rendered}"
        );
    }

    #[test]
    fn confined_import_closure_fails_closed_on_import_path_outside_allowed_roots() {
        let allowed_dir = tempfile::tempdir().unwrap();
        let untrusted_dir = tempfile::tempdir().unwrap();

        let secret = untrusted_dir.path().join("outside_secret.ncl");
        let main = allowed_dir.path().join("main.ncl");
        std::fs::write(&secret, r#"{ leaked = true }"#).unwrap();
        std::fs::write(&main, r#"import "outside_secret.ncl""#).unwrap();

        let err = verify_confined_import_closure(&main, &[allowed_dir.path().to_path_buf()], &[untrusted_dir
            .path()
            .to_path_buf()])
        .unwrap_err();
        assert!(
            matches!(err, Error::Boundary(_)) && err.to_string().contains("escape"),
            "import_path escape outside allowed_roots must fail closed, got: {err}"
        );
    }

    #[test]
    fn confined_import_closure_fails_closed_on_entry_outside_roots_and_empty_roots() {
        let allowed_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let main = outside_dir.path().join("main.ncl");
        std::fs::write(&main, r#"{ ok = true }"#).unwrap();

        let empty_err = verify_confined_import_closure(&main, &[], &[]).unwrap_err();
        assert!(matches!(empty_err, Error::Boundary(_)));

        let outside_err = verify_confined_import_closure(&main, &[allowed_dir.path().to_path_buf()], &[]).unwrap_err();
        assert!(
            matches!(outside_err, Error::Boundary(_)) && outside_err.to_string().contains("escape"),
            "entry outside allowed_roots must fail closed, got: {outside_err}"
        );
    }

    // ── Pillar #3: Rayon parallel independent field evaluation ─────────────

    #[test]
    fn parallel_field_eval_matches_sequential_byte_for_byte_across_eight_fields() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.ncl");
        let main = dir.path().join("record8.ncl");

        std::fs::write(
            &helper,
            r#"{
              fib = fun n =>
                if n <= 1 then n else n * (n - 1) + 7,
            }"#,
        )
        .unwrap();
        std::fs::write(
            &main,
            r#"let h = import "helper.ncl" in {
              f1 = { id = 1, label = "alpha", score = h.fib 5 },
              f2 = { id = 2, label = "beta", items = [1, 2, 3, 4] },
              f3 = { id = 3, label = "gamma", active = true, score = h.fib 8 },
              f4 = { id = 4, label = "delta", nested = { a = "x", b = "y" } },
              f5 = { id = 5, label = "epsilon", tag = 'ready },
              f6 = { id = 6, label = "zeta", empty = [] },
              f7 = { id = 7, label = "eta", score = h.fib 11, optional = null },
              f8 = { id = 8, label = "theta", summary = "eight-field-record" },
            }"#,
        )
        .unwrap();

        let discovered = discover_top_level_record_fields(&main, &[]).unwrap();
        assert_eq!(discovered, vec!["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8"]);

        // Pass fields in non-alphabetical order to prove deterministic input ordering.
        let requested: Vec<String> =
            ["f8", "f2", "f7", "f1", "f6", "f3", "f5", "f4"].into_iter().map(str::to_owned).collect();

        let parallel = evaluate_fields_parallel(&main, &requested, &[], None).unwrap();
        assert_eq!(parallel.len(), 8);

        let full_json: serde_json::Value =
            serde_json::from_str(&evaluate_to_canonical_json(&main, &[]).unwrap()).unwrap();

        for (idx, field) in requested.iter().enumerate() {
            assert_eq!(parallel[idx].field, *field);
            assert_eq!(parallel[idx].cache_status, EvalCacheStatus::Miss);
            let sequential = evaluate_attr_to_canonical_json(&main, &[], std::slice::from_ref(field)).unwrap();
            assert_eq!(
                parallel[idx].canonical_json, sequential,
                "parallel field '{field}' must match sequential evaluation byte-for-byte"
            );
            let parsed_parallel: serde_json::Value = serde_json::from_str(&parallel[idx].canonical_json).unwrap();
            assert_eq!(parsed_parallel, full_json[field]);
        }
    }

    #[test]
    fn parallel_field_eval_reuses_memory_and_disk_cache_tiers() {
        let src_dir = tempfile::tempdir().unwrap();
        let disk_dir = tempfile::tempdir().unwrap();
        let main = src_dir.path().join("cached.ncl");
        std::fs::write(&main, r#"{ a = 10, b = 20, c = 30, d = 40 }"#).unwrap();

        let fields: Vec<String> = ["a", "b", "c", "d"].into_iter().map(str::to_owned).collect();

        // Warm one field directly into memory tier, leave others cold.
        let mut cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let mem_seed = cache.eval_file_attr_path(&main, &[], &["a".to_string()]).unwrap();
        assert_eq!(mem_seed.status, EvalCacheStatus::Miss);

        // First parallel pass: `a` hits memory, `b`/`c`/`d` miss and write to disk.
        let pass1 = evaluate_fields_parallel(&main, &fields, &[], Some(&cache)).unwrap();
        assert_eq!(pass1[0].cache_status, EvalCacheStatus::HitMemory);
        assert_eq!(pass1[1].cache_status, EvalCacheStatus::Miss);
        assert_eq!(pass1[2].cache_status, EvalCacheStatus::Miss);
        assert_eq!(pass1[3].cache_status, EvalCacheStatus::Miss);

        // Fresh cache pointing to the same disk_dir hits disk for all 4 fields.
        let cold_mem_cache = IncrementalEvalCache::with_disk_dir(disk_dir.path());
        let pass2 = evaluate_fields_parallel(&main, &fields, &[], Some(&cold_mem_cache)).unwrap();
        for (idx, result) in pass2.iter().enumerate() {
            assert_eq!(result.cache_status, EvalCacheStatus::HitDisk);
            assert_eq!(result.canonical_json, pass1[idx].canonical_json);
        }
    }

    #[test]
    fn discover_top_level_record_fields_is_lazy_and_does_not_force_field_values() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("lazy.ncl");
        std::fs::write(
            &main,
            r#"{
              safe = 123,
              boom = std.fail_with "must not be evaluated during field discovery",
              also_safe = "ok",
            }"#,
        )
        .unwrap();

        let fields = discover_top_level_record_fields(&main, &[]).unwrap();
        assert_eq!(fields, vec!["also_safe", "boom", "safe"]);
    }
}
