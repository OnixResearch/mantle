//! crunch-eval: Nickel evaluation for crunch.
//!
//! Evaluates `.ncl` files using the stable `nickel-lang` API. Returns an
//! [`nickel_lang::Expr`] that can be deserialized directly into typed Rust
//! structs via `Expr::to_serde()` — no JSON round-trip.
//!
//! For debug output, `Expr` can also be exported to JSON via
//! `Context::expr_to_json()`.

use std::ffi::OsString;
use std::path::Path;

use backend::EvalBackend;
use backend::EvalRequest;
#[cfg(feature = "cranelift-proto")]
use backend::cranelift_prototype_backend;
use backend::default_backend;
pub use eval_cache::BatchEvalTarget;
pub use eval_cache::CachedEvalResult;
pub use eval_cache::EvalCacheStats;
pub use eval_cache::EvalCacheStatus;
pub use eval_cache::EvalTarget;
pub use eval_cache::IncrementalEvalCache;
pub use eval_cache::evaluate_attr_to_canonical_json;
pub use eval_cache::evaluate_to_canonical_json;
pub use eval_cache::expr_to_canonical_json;
pub use hermetic_closure::ConfinedEvalClosure;
pub use hermetic_closure::ParallelFieldEvalResult;
pub use hermetic_closure::discover_top_level_record_fields;
pub use hermetic_closure::evaluate_fields_parallel;
pub use hermetic_closure::verify_confined_import_closure;
pub use nickel_lang::Context;
pub use nickel_lang::Error as NickelError;
pub use nickel_lang::Expr;
use serde::de::DeserializeOwned;
pub use watch_imports::SharedImportCache;
pub use watch_imports::SharedImportCacheStats;

mod backend;
#[cfg(feature = "cranelift-proto")]
pub(crate) mod cranelift_proto;
pub mod eval_cache;
pub mod hermetic_closure;
pub mod hot_daemon;
pub mod session;
pub mod stdlib;
pub mod watch_imports;

/// Stable identity for the linked evaluator family.
pub const EVALUATOR_ID: &str = "nickel-lang";
/// Cargo-selected Nickel evaluator version.
pub const EVALUATOR_VERSION: &str = "2.0.0";

/// Canonical length of a lowercase hexadecimal BLAKE3 digest in bytes.
pub(crate) const BLAKE3_HEX_LEN: usize = 64;

/// Parse a canonical 64-character lowercase hexadecimal BLAKE3 digest via
/// [`blake3::Hash::from_hex`].
pub(crate) fn parse_blake3_hex(value: &str) -> Result<blake3::Hash, Error> {
    if value.len() != BLAKE3_HEX_LEN || value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(Error::Boundary(format!("invalid canonical BLAKE3 hex digest: {value}")));
    }
    blake3::Hash::from_hex(value.as_bytes())
        .map_err(|_| Error::Boundary(format!("invalid canonical BLAKE3 hex digest: {value}")))
}

/// Conservative failure scope visible at the evaluator adapter boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureScopeHint {
    /// The adapter identified a root-local failure.
    RootScoped,
    /// The failure can affect more than one selected root.
    SharedFatal,
    /// The adapter protocol or coordinator failed.
    CoordinatorFailure,
}

/// Errors from crunch-eval.
#[derive(Debug)]
pub enum Error {
    /// nickel_lang::Error doesn't implement std::error::Error,
    /// so we wrap it manually rather than using #[from].
    Eval(NickelError),

    Io(std::io::Error),

    Boundary(String),

    Serde(String),

    Labeled {
        label: String,
        source: Box<Error>,
    },
}

impl Error {
    /// Classify only errors whose scope is visible at this adapter boundary.
    ///
    /// The Nickel facade keeps evaluator error variants opaque. Therefore, an
    /// unclassified Nickel error is shared-fatal instead of root-scoped.
    pub fn failure_scope_hint(&self) -> FailureScopeHint {
        match self {
            Error::Eval(_) => FailureScopeHint::SharedFatal,
            Error::Io(_) => FailureScopeHint::SharedFatal,
            Error::Boundary(_) => FailureScopeHint::CoordinatorFailure,
            Error::Serde(_) => FailureScopeHint::RootScoped,
            Error::Labeled { source, .. } => source.failure_scope_hint(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Eval(err) => f.write_str(&format_nickel_error(err)),
            Error::Io(err) => write!(f, "reading source file: {err}"),
            Error::Boundary(err) => write!(f, "evaluation boundary error: {err}"),
            Error::Serde(err) => write!(f, "deserialization error: {err}"),
            Error::Labeled { label, source } => write!(f, "root '{label}': {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Eval(_) => None,
            Error::Io(err) => Some(err),
            Error::Boundary(_) => None,
            Error::Serde(_) => None,
            Error::Labeled { source, .. } => Some(source),
        }
    }
}

impl From<NickelError> for Error {
    fn from(e: NickelError) -> Self {
        Error::Eval(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

fn format_nickel_error(err: &NickelError) -> String {
    let mut rendered = Vec::new();
    if err.format(&mut rendered, nickel_lang::ErrorFormat::Text).is_err() {
        return "Nickel evaluation error".to_string();
    }

    let text = String::from_utf8_lossy(&rendered).trim().to_string();
    if text.is_empty() {
        return "Nickel evaluation error".to_string();
    }

    format!("Nickel evaluation error:\n{text}")
}

/// Evaluate a `.ncl` file, returning the fully-reduced `Expr`.
///
/// The expression has all thunks forced, `not_exported` fields stripped,
/// and all contracts validated. It can be deserialized into typed Rust
/// structs via `expr.to_serde::<T>()`.
///
/// `import_paths` are additional directories to search for imports.
pub fn evaluate(path: &Path, import_paths: &[OsString]) -> Result<Expr, Error> {
    let source = std::fs::read_to_string(path)?;
    let request = file_eval_request(path, &source, import_paths);
    default_backend().eval(request)
}

/// Evaluate a Nickel source string (not a file path).
///
/// Useful for tests and REPL-like usage.
pub fn evaluate_str(source: &str, import_paths: &[OsString]) -> Result<Expr, Error> {
    let request = inline_eval_request(source, import_paths);
    default_backend().eval(request)
}

fn file_eval_request<'a>(path: &Path, source: &'a str, import_paths: &[OsString]) -> EvalRequest<'a> {
    EvalRequest {
        source,
        import_paths: import_paths_for_file(path, import_paths),
        source_name: path.display().to_string(),
    }
}

fn inline_eval_request<'a>(source: &'a str, import_paths: &[OsString]) -> EvalRequest<'a> {
    EvalRequest {
        source,
        import_paths: import_paths.to_vec(),
        source_name: "<input>".to_string(),
    }
}

fn import_paths_for_file(path: &Path, import_paths: &[OsString]) -> Vec<OsString> {
    let mut paths = Vec::with_capacity(import_paths.len().saturating_add(1));
    if let Some(parent) = path.parent() {
        paths.push(parent.into());
    }
    paths.extend_from_slice(import_paths);
    paths
}

fn deserialize_expr<T: DeserializeOwned>(expr: &Expr, context: &str) -> Result<T, Error> {
    expr.to_serde().map_err(|e| Error::Serde(format!("deserializing {context}: {e}")))
}

fn record_name(expr: &Expr) -> Option<String> {
    expr.as_record()?.value_by_name("name")?.as_str().map(str::to_owned)
}

fn deserialize_array_roots<T: DeserializeOwned>(expr: &Expr) -> Result<Vec<(String, T)>, Error> {
    let array = expr
        .as_array()
        .ok_or_else(|| Error::Boundary("array roots require an array expression".to_string()))?;
    let mut derivations = Vec::with_capacity(array.len());

    for (index, item) in array.iter().enumerate() {
        let label = record_name(&item)
            .ok_or_else(|| Error::Boundary(format!("derivation [{index}] is missing string field 'name'")))?;
        let drv = deserialize_expr(&item, &format!("derivation [{index}]"))?;
        derivations.push((label, drv));
    }

    Ok(derivations)
}

fn deserialize_record_roots<T: DeserializeOwned>(expr: &Expr) -> Result<Vec<(String, T)>, Error> {
    let record = expr
        .as_record()
        .ok_or_else(|| Error::Boundary("record roots require a record expression".to_string()))?;
    let mut derivations = Vec::with_capacity(record.len());

    for (key, value) in record.iter() {
        let value = value.ok_or_else(|| Error::Boundary(format!("derivation '{key}' is missing a value")))?;
        let drv = deserialize_expr(&value, &format!("derivation '{key}'"))?;
        derivations.push((key.to_string(), drv));
    }

    Ok(derivations)
}

pub fn extract_named_roots<T: DeserializeOwned>(expr: &Expr) -> Result<Vec<(String, T)>, Error> {
    if expr.is_array() {
        return deserialize_array_roots(expr);
    }

    let Some(record) = expr.as_record() else {
        return Err(Error::Boundary(
            "expected a Derivation record, array of Derivations, or record of Derivations".to_string(),
        ));
    };

    if let Some(label) = record.value_by_name("name").and_then(|value| value.as_str().map(str::to_owned)) {
        let drv = deserialize_expr(expr, "derivation")?;
        return Ok(vec![(label, drv)]);
    }

    deserialize_record_roots(expr)
}

/// Evaluate and extract named derivation roots through direct typed deserialization.
pub fn evaluate_and_extract_named_roots<T: DeserializeOwned>(
    path: &Path,
    import_paths: &[OsString],
) -> Result<Vec<(String, T)>, Error> {
    let expr = evaluate(path, import_paths)?;
    extract_named_roots(&expr)
}

/// Evaluate a Nickel source string and extract named derivation roots.
pub fn evaluate_str_and_extract_named_roots<T: DeserializeOwned>(
    source: &str,
    import_paths: &[OsString],
) -> Result<Vec<(String, T)>, Error> {
    let expr = evaluate_str(source, import_paths)?;
    extract_named_roots(&expr)
}

/// Evaluate and deserialize into a typed Rust struct.
///
/// Goes through JSON export. Keep this path for callers that want Nickel's
/// JSON rendering semantics rather than the direct derivation-extraction path.
pub fn evaluate_and_deserialize<T: serde::de::DeserializeOwned>(
    path: &Path,
    import_paths: &[OsString],
) -> Result<T, Error> {
    let json = evaluate_to_json(path, import_paths)?;
    serde_json::from_str(&json).map_err(|e| Error::Serde(e.to_string()))
}

/// Evaluate a string and deserialize into a typed Rust struct.
pub fn evaluate_str_and_deserialize<T: serde::de::DeserializeOwned>(
    source: &str,
    import_paths: &[OsString],
) -> Result<T, Error> {
    let json = evaluate_str_to_json(source, import_paths)?;
    serde_json::from_str(&json).map_err(|e| Error::Serde(e.to_string()))
}

/// Evaluate a Nickel source string and export to JSON.
pub fn evaluate_str_to_json(source: &str, import_paths: &[OsString]) -> Result<String, Error> {
    let request = inline_eval_request(source, import_paths);
    default_backend().eval_to_json(request)
}

/// Evaluate transferred source bytes with an explicit diagnostic source name.
///
/// The caller owns source and import admission. This function performs no I/O.
pub fn evaluate_source_to_json(source: &str, import_paths: &[OsString], source_name: &str) -> Result<String, Error> {
    assert!(!source.is_empty(), "evaluation source must not be empty");
    assert!(!source_name.is_empty(), "evaluation source name must not be empty");
    let request = EvalRequest {
        source,
        import_paths: import_paths.to_vec(),
        source_name: source_name.to_string(),
    };
    default_backend().eval_to_json(request)
}

/// Evaluate a flat derivation literal through the experimental Cranelift prototype backend.
#[cfg(feature = "cranelift-proto")]
pub fn evaluate_str_to_json_with_cranelift_prototype(source: &str, import_paths: &[OsString]) -> Result<String, Error> {
    let request = inline_eval_request(source, import_paths);
    cranelift_prototype_backend().eval_to_json(request)
}

/// Evaluate a flat derivation literal through the experimental Cranelift prototype backend.
#[cfg(feature = "cranelift-proto")]
pub fn evaluate_str_and_deserialize_with_cranelift_prototype<T: serde::de::DeserializeOwned>(
    source: &str,
    import_paths: &[OsString],
) -> Result<T, Error> {
    let json = evaluate_str_to_json_with_cranelift_prototype(source, import_paths)?;
    serde_json::from_str(&json).map_err(|e| Error::Serde(e.to_string()))
}

/// Evaluate a flat derivation literal through the experimental Cranelift prototype backend.
#[cfg(feature = "cranelift-proto")]
pub fn evaluate_str_and_extract_named_roots_with_cranelift_prototype<T: DeserializeOwned>(
    source: &str,
    import_paths: &[OsString],
) -> Result<Vec<(String, T)>, Error> {
    let json = evaluate_str_to_json_with_cranelift_prototype(source, import_paths)?;
    let value: serde_json::Value = serde_json::from_str(&json).map_err(|e| Error::Serde(e.to_string()))?;
    let label = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::Serde("cranelift prototype output is missing string field `name`".to_string()))?
        .to_string();
    let root = serde_json::from_value(value).map_err(|e| Error::Serde(e.to_string()))?;
    Ok(vec![(label, root)])
}

/// Evaluate and export to JSON string. For `crunch eval` debug output.
pub fn evaluate_to_json(path: &Path, import_paths: &[OsString]) -> Result<String, Error> {
    let source = std::fs::read_to_string(path)?;
    let request = file_eval_request(path, &source, import_paths);
    default_backend().eval_to_json(request)
}

#[cfg(test)]
mod tests {
    use crunch_glue::CrunchDerivation;
    use crunch_glue::Input;
    use crunch_glue::OutputRef;
    use session::EvaluationSession;
    use session::RootShape;

    use super::*;

    #[test]
    fn failure_scope_hint_preserves_root_shared_and_coordinator_boundaries() {
        let root = Error::Serde("bad root".to_string());
        let shared = Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "missing import"));
        let coordinator = Error::Boundary("worker protocol".to_string());
        let opaque_evaluator = match evaluate_str("{", &[]) {
            Ok(_) => panic!("invalid Nickel must fail"),
            Err(error) => error,
        };
        let labeled_shared = Error::Labeled {
            label: "alpha".to_string(),
            source: Box::new(Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "missing import"))),
        };

        assert_eq!(root.failure_scope_hint(), FailureScopeHint::RootScoped);
        assert_eq!(shared.failure_scope_hint(), FailureScopeHint::SharedFatal);
        assert_eq!(coordinator.failure_scope_hint(), FailureScopeHint::CoordinatorFailure);
        assert_eq!(opaque_evaluator.failure_scope_hint(), FailureScopeHint::SharedFatal);
        assert_eq!(labeled_shared.failure_scope_hint(), FailureScopeHint::SharedFatal);
    }

    // ── Phase 1: File-based evaluation ──────────────────────────

    #[test]
    fn eval_file_simple_record() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.ncl");
        std::fs::write(&file, r#"{ name = "hello", port = 8080 }"#).unwrap();

        let expr = evaluate(&file, &[]).unwrap();
        assert!(expr.is_record());
        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("name").unwrap().as_str(), Some("hello"));
        assert_eq!(record.value_by_name("port").unwrap().as_i64(), Some(8080));
    }

    #[test]
    fn eval_file_resolves_import_from_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dep.ncl"), r#"{ greeting = "hi" }"#).unwrap();
        std::fs::write(dir.path().join("main.ncl"), r#"let dep = import "dep.ncl" in { msg = dep.greeting }"#).unwrap();

        let expr = evaluate(&dir.path().join("main.ncl"), &[]).unwrap();
        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("msg").unwrap().as_str(), Some("hi"));
    }

    #[test]
    fn eval_file_extra_import_path() {
        let main_dir = tempfile::tempdir().unwrap();
        let lib_dir = tempfile::tempdir().unwrap();

        std::fs::write(lib_dir.path().join("util.ncl"), r#"{ version = 42 }"#).unwrap();
        std::fs::write(main_dir.path().join("app.ncl"), r#"let u = import "util.ncl" in { v = u.version }"#).unwrap();

        let import_paths = vec![lib_dir.path().as_os_str().to_owned()];
        let expr = evaluate(&main_dir.path().join("app.ncl"), &import_paths).unwrap();
        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("v").unwrap().as_i64(), Some(42));
    }

    #[test]
    fn eval_file_nonexistent_returns_io_error() {
        let result = evaluate(Path::new("/nonexistent/file.ncl"), &[]);
        let err = result.err().expect("should be Err");
        assert!(matches!(err, Error::Io(_)), "expected Io, got: {err}");
    }

    #[test]
    fn eval_file_to_json_returns_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.ncl");
        std::fs::write(&file, r#"{ x = 1, y = "two" }"#).unwrap();

        let json = evaluate_to_json(&file, &[]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["x"], 1);
        assert_eq!(parsed["y"], "two");
    }

    // ── Phase 3: JSON round-trip deserialization ────────────────

    #[test]
    fn eval_str_and_deserialize_flat_record() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Item {
            name: String,
            count: i64,
        }

        let item: Item = evaluate_str_and_deserialize(r#"{ name = "widget", count = 5 }"#, &[]).unwrap();
        assert_eq!(item.name, "widget");
        assert_eq!(item.count, 5);
    }

    #[test]
    fn eval_str_and_deserialize_enum_tags() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Tagged {
            status: String,
        }

        // Nickel enum tags become strings through the JSON export path
        let t: Tagged = evaluate_str_and_deserialize(r#"{ status = 'active }"#, &[]).unwrap();
        assert_eq!(t.status, "active");
    }

    #[test]
    fn eval_str_and_deserialize_nested_records() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Inner {
            value: i64,
        }
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Outer {
            name: String,
            inner: Inner,
        }

        let o: Outer = evaluate_str_and_deserialize(r#"{ name = "pkg", inner = { value = 99 } }"#, &[]).unwrap();
        assert_eq!(o.name, "pkg");
        assert_eq!(o.inner.value, 99);
    }

    #[test]
    fn eval_str_and_extract_named_roots_single_derivation() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"{
  name = "hello",
  builder = "/bin/sh",
  args = ["-c", "echo hello > $out"],
  addressing_mode = 'input-addressed,
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, "hello");
        assert_eq!(roots[0].1.name, "hello");
        assert_eq!(roots[0].1.builder, "/bin/sh");
    }

    #[test]
    fn derivation_contract_defaults_dynamic_plan_outputs() {
        let import_paths = vec![stdlib::stdlib_import_path().unwrap().into_os_string()];
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"
let Derivation = import "derivation.ncl" in
{
  name = "contract-default",
  builder = "/bin/sh",
} | Derivation
"#,
            &import_paths,
        )
        .unwrap();

        assert_eq!(roots.len(), 1);
        assert!(roots[0].1.dynamic_plan_outputs.is_empty());
    }

    #[test]
    fn derivation_contract_accepts_declared_dynamic_plan_outputs() {
        let import_paths = vec![stdlib::stdlib_import_path().unwrap().into_os_string()];
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"
let Derivation = import "derivation.ncl" in
{
  name = "contract-plan",
  builder = "/bin/sh",
  outputs = ["out", "plan"],
  dynamic_plan_outputs = ["plan"],
} | Derivation
"#,
            &import_paths,
        )
        .unwrap();

        assert_eq!(roots[0].1.outputs, vec!["out".to_string(), "plan".to_string()]);
        assert_eq!(roots[0].1.dynamic_plan_outputs, vec!["plan".to_string()]);
    }

    #[test]
    fn derivation_deserialization_rejects_undeclared_dynamic_plan_output() {
        let import_paths = vec![stdlib::stdlib_import_path().unwrap().into_os_string()];
        let err = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"
let Derivation = import "derivation.ncl" in
{
  name = "contract-bad-plan",
  builder = "/bin/sh",
  outputs = ["out"],
  dynamic_plan_outputs = ["plan"],
} | Derivation
"#,
            &import_paths,
        )
        .unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("dynamic_plan_outputs entry 'plan'"), "error should name bad output: {rendered}");
    }

    #[test]
    fn eval_str_and_extract_named_roots_package_set_preserves_keys() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"{
  hello = {
    name = "hello",
    builder = "/bin/sh",
  },
  world = {
    name = "world",
    builder = "/bin/sh",
  },
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].0, "hello");
        assert_eq!(roots[0].1.name, "hello");
        assert_eq!(roots[1].0, "world");
        assert_eq!(roots[1].1.name, "world");
    }

    #[test]
    fn eval_str_and_extract_named_roots_array_uses_derivation_names() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"[
  {
    name = "alpha",
    builder = "/bin/sh",
  },
  {
    name = "beta",
    builder = "/bin/sh",
  },
]"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].0, "alpha");
        assert_eq!(roots[1].0, "beta");
    }

    #[test]
    fn eval_str_and_extract_named_roots_rejects_non_root_shape_with_boundary_error() {
        let expr = evaluate_str("42", &[]).unwrap();
        let err = extract_named_roots::<CrunchDerivation>(&expr).unwrap_err();
        assert!(matches!(err, Error::Boundary(_)), "expected boundary error, got: {err}");
    }

    #[test]
    fn eval_str_and_extract_named_roots_array_missing_name_returns_boundary_error() {
        let err = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"[
  {
    builder = "/bin/sh",
  },
]"#,
            &[],
        )
        .unwrap_err();
        assert!(matches!(err, Error::Boundary(_)), "expected boundary error, got: {err}");
    }

    #[test]
    fn eval_str_and_extract_named_roots_nested_derivation_enum_tags() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"{
  app = {
    name = "app",
    builder = "/bin/sh",
    system = 'x86_64-linux,
    addressing_mode = 'content-addressed,
    inputs = [
      {
        name = "dep",
        builder = "/bin/sh",
        system = 'x86_64-linux,
        addressing_mode = 'input-addressed,
      },
    ],
  },
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, "app");
        assert_eq!(roots[0].1.system, "x86_64-linux");
        assert_eq!(roots[0].1.addressing_mode, "content-addressed");

        match &roots[0].1.inputs[0] {
            Input::Derivation(dep) => {
                assert_eq!(dep.name, "dep");
                assert_eq!(dep.system, "x86_64-linux");
                assert_eq!(dep.addressing_mode, "input-addressed");
            }
            other => panic!("expected nested derivation input, got {other:?}"),
        }
    }

    #[test]
    fn eval_str_and_extract_named_roots_source_input_uses_manual_input_deserializer() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"{
  name = "uses-source",
  builder = "/bin/sh",
  inputs = ["/nix/store/00000000000000000000000000000000-bash"],
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 1);
        match &roots[0].1.inputs[0] {
            Input::Source(path) => {
                assert_eq!(path, "/nix/store/00000000000000000000000000000000-bash");
            }
            other => panic!("expected source input, got {other:?}"),
        }
    }

    #[test]
    fn eval_str_and_extract_named_roots_output_selection_uses_manual_input_deserializer() {
        let roots = evaluate_str_and_extract_named_roots::<CrunchDerivation>(
            r#"{
  name = "uses-output-selection",
  builder = "/bin/sh",
  inputs = [
    {
      drv = {
        name = "libfoo",
        builder = "/bin/sh",
        outputs = ["out", "dev"],
      },
      output = "dev",
    },
  ],
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(roots.len(), 1);
        match &roots[0].1.inputs[0] {
            Input::OutputSelection(selection) => {
                let OutputRef { drv, output } = selection.as_ref();
                assert_eq!(drv.name, "libfoo");
                assert_eq!(drv.outputs, vec!["out".to_string(), "dev".to_string()]);
                assert_eq!(output, "dev");
            }
            other => panic!("expected output selection input, got {other:?}"),
        }
    }

    #[cfg(feature = "cranelift-proto")]
    #[test]
    fn eval_str_and_deserialize_with_cranelift_prototype_matches_nickel_subset() {
        let source = r#"{
  name = "proto-demo",
  builder = "/bin/sh",
  system = 'x86_64-linux,
  addressing_mode = 'content-addressed,
  args = ["-c", "echo hi"],
}"#;
        let nickel: CrunchDerivation = evaluate_str_and_deserialize(source, &[]).unwrap();
        let prototype: CrunchDerivation = evaluate_str_and_deserialize_with_cranelift_prototype(source, &[]).unwrap();
        assert_eq!(prototype.name, nickel.name);
        assert_eq!(prototype.builder, nickel.builder);
        assert_eq!(prototype.system, nickel.system);
        assert_eq!(prototype.addressing_mode, nickel.addressing_mode);
        assert_eq!(prototype.args, nickel.args);
        assert_eq!(prototype.outputs, nickel.outputs);
    }

    #[cfg(feature = "cranelift-proto")]
    #[test]
    fn eval_str_and_extract_named_roots_with_cranelift_prototype_uses_name_field() {
        let roots = evaluate_str_and_extract_named_roots_with_cranelift_prototype::<CrunchDerivation>(
            r#"{
  name = "proto-roots",
  builder = "/bin/sh",
}"#,
            &[],
        )
        .unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].0, "proto-roots");
        assert_eq!(roots[0].1.name, "proto-roots");
        assert_eq!(roots[0].1.builder, "/bin/sh");
    }

    #[test]
    fn eval_str_and_deserialize_type_mismatch_returns_serde_error() {
        #[derive(serde::Deserialize, Debug)]
        struct NeedsNumber {
            #[serde(rename = "x")]
            _x: i64,
        }

        let result = evaluate_str_and_deserialize::<NeedsNumber>(r#"{ x = "not a number" }"#, &[]);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::Serde(_)));
    }

    // ── Phase 4: Error paths ───────────────────────────────────

    #[test]
    fn eval_str_syntax_error_returns_eval() {
        let result = evaluate_str("{ missing_brace = 1", &[]);
        let err = result.err().expect("should be Err");
        assert!(matches!(err, Error::Eval(_)), "expected Eval, got: {err}");
    }

    #[test]
    fn eval_str_typecheck_failure_returns_eval() {
        let result = evaluate_str(r#"let f : Number -> Number = fun x => x in f "hello""#, &[]);
        let err = result.err().expect("should be Err");
        assert!(matches!(err, Error::Eval(_)), "expected Eval, got: {err}");
    }

    #[test]
    fn eval_and_deserialize_non_record_returns_serde() {
        // Evaluating a number and trying to deserialize as a struct
        #[derive(serde::Deserialize, Debug)]
        struct Rec {
            #[serde(rename = "field")]
            _field: String,
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("num.ncl");
        std::fs::write(&file, "42").unwrap();

        let result = evaluate_and_deserialize::<Rec>(&file, &[]);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::Serde(_)));
    }

    #[test]
    fn eval_error_display_has_context() {
        let err = evaluate_str("{ x | Number = \"bad\" }", &[]).err().expect("should be Err");
        let msg = format!("{err}");
        // The display should say more than just "Nickel evaluation error"
        // — it wraps NickelError which has diagnostic info.
        assert!(!msg.is_empty());
    }

    // ── Original tests ─────────────────────────────────────────

    #[test]
    fn eval_simple_record() {
        let expr = evaluate_str("{ name = \"hello\", port = 8080 }", &[]).unwrap();
        assert!(expr.is_record());

        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("name").unwrap().as_str(), Some("hello"));
        assert_eq!(record.value_by_name("port").unwrap().as_i64(), Some(8080));
    }

    #[test]
    fn eval_not_exported_stripped() {
        let expr = evaluate_str("{ visible = 1, hidden | not_exported = 2 }", &[]).unwrap();

        let record = expr.as_record().unwrap();
        assert!(record.value_by_name("visible").is_some());
        assert!(record.value_by_name("hidden").is_none());
    }

    #[test]
    fn eval_contract_violation() {
        let result = evaluate_str("{ x | Number = \"not a number\" }", &[]);
        assert!(result.is_err());
    }

    #[test]
    fn eval_serde_deserialize() {
        #[derive(::serde::Deserialize, Debug, PartialEq)]
        struct Config {
            name: String,
            port: i64,
            debug: bool,
        }

        let expr = evaluate_str("{ name = \"myapp\", port = 3000, debug = true }", &[]).unwrap();

        let config: Config = expr.to_serde().unwrap();
        assert_eq!(config, Config {
            name: "myapp".to_string(),
            port: 3000,
            debug: true,
        });
    }

    #[test]
    fn eval_recursive_record() {
        let expr = evaluate_str("{ name = \"app\", greeting = \"Hello, %{name}!\" }", &[]).unwrap();

        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("greeting").unwrap().as_str(), Some("Hello, app!"));
    }

    #[test]
    fn eval_enum_tags() {
        let expr = evaluate_str("'Ok", &[]).unwrap();
        assert_eq!(expr.as_enum_tag(), Some("Ok"));
    }

    #[test]
    fn eval_merge() {
        let expr = evaluate_str("{ port | default = 8080 } & { port = 3000 }", &[]).unwrap();

        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("port").unwrap().as_i64(), Some(3000));
    }

    #[test]
    fn eval_defaults_applied() {
        let expr = evaluate_str("{ port | default = 8080, name = \"svc\" }", &[]).unwrap();

        let record = expr.as_record().unwrap();
        assert_eq!(record.value_by_name("port").unwrap().as_i64(), Some(8080));
    }

    // ── Lazy evaluation session tests ──────────────────────────

    #[test]
    fn session_single_derivation_discovers_label_from_name() {
        let session = EvaluationSession::open_str(
            r#"{
  name = "hello",
  builder = "/bin/sh",
  args = ["-c", "echo hello > $out"],
  addressing_mode = 'input-addressed,
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(*session.shape(), RootShape::Single);
        assert_eq!(session.root_labels().len(), 1);
        assert_eq!(session.root_labels()[0].label, "hello");
        assert_eq!(session.root_labels()[0].index, 0);
        assert_eq!(session.explicit_force_count(), 0);
    }

    #[test]
    fn session_record_discovers_labels_from_field_names() {
        let session = EvaluationSession::open_str(
            r#"{
  hello = { name = "hello", builder = "/bin/sh" },
  world = { name = "world", builder = "/bin/sh" },
}"#,
            &[],
        )
        .unwrap();

        assert_eq!(*session.shape(), RootShape::Record);
        let labels: Vec<&str> = session.root_labels().iter().map(|r| r.label.as_str()).collect();
        assert!(labels.contains(&"hello"));
        assert!(labels.contains(&"world"));
        assert_eq!(session.explicit_force_count(), 0);
    }

    #[test]
    fn session_array_discovers_labels_from_derivation_names() {
        let session = EvaluationSession::open_str(
            r#"[
  { name = "alpha", builder = "/bin/sh" },
  { name = "beta", builder = "/bin/sh" },
]"#,
            &[],
        )
        .unwrap();

        assert_eq!(*session.shape(), RootShape::Array);
        assert_eq!(session.root_labels().len(), 2);
        assert_eq!(session.root_labels()[0].label, "alpha");
        assert_eq!(session.root_labels()[1].label, "beta");
        assert_eq!(session.discovery_metrics().name_fields_accessed, 2);
    }

    #[test]
    fn session_force_root_matches_eager_path() {
        let source = r#"{
  hello = {
    name = "hello",
    builder = "/bin/sh",
    args = ["-c", "echo hi"],
    addressing_mode = 'input-addressed,
  },
  world = {
    name = "world",
    builder = "/bin/sh",
    system = 'x86_64-linux,
  },
}"#;

        // Eager path
        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();

        // Lazy path
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();
        let hello: CrunchDerivation = session.force_root("hello").unwrap();
        let world: CrunchDerivation = session.force_root("world").unwrap();

        let eager_hello = &eager.iter().find(|(l, _)| l == "hello").unwrap().1;
        let eager_world = &eager.iter().find(|(l, _)| l == "world").unwrap().1;

        assert_eq!(hello.name, eager_hello.name);
        assert_eq!(hello.builder, eager_hello.builder);
        assert_eq!(hello.args, eager_hello.args);
        assert_eq!(world.name, eager_world.name);
        assert_eq!(world.system, eager_world.system);
        assert_eq!(session.explicit_force_count(), 2);
    }

    #[test]
    fn session_force_all_roots_matches_eager_path() {
        let source = r#"{
  a = { name = "a", builder = "/bin/sh" },
  b = { name = "b", builder = "/bin/sh" },
}"#;

        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();
        let lazy = session.force_all_roots::<CrunchDerivation>().unwrap();

        assert_eq!(eager.len(), lazy.len());
        for (eager_item, lazy_item) in eager.iter().zip(lazy.iter()) {
            assert_eq!(eager_item.0, lazy_item.0);
            assert_eq!(eager_item.1.name, lazy_item.1.name);
            assert_eq!(eager_item.1.builder, lazy_item.1.builder);
        }
    }

    #[test]
    fn session_missing_root_returns_error() {
        let mut session =
            EvaluationSession::open_str(r#"{ hello = { name = "hello", builder = "/bin/sh" } }"#, &[]).unwrap();

        let result = session.force_root::<CrunchDerivation>("nonexistent");
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("nonexistent"), "error should mention the missing label: {err}");
    }

    #[test]
    fn session_invalid_top_level_shape_returns_error() {
        let result = EvaluationSession::open_str("42", &[]);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("neither a derivation"), "error should describe invalid shape: {err}");
    }

    #[test]
    fn session_single_derivation_force_matches_eager() {
        let source = r#"{
  name = "single",
  builder = "/bin/sh",
  args = ["-c", "echo out"],
}"#;

        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();
        let lazy: CrunchDerivation = session.force_root("single").unwrap();

        assert_eq!(eager[0].1.name, lazy.name);
        assert_eq!(eager[0].1.builder, lazy.builder);
        assert_eq!(eager[0].1.args, lazy.args);
    }

    #[test]
    fn session_array_force_matches_eager() {
        let source = r#"[
  { name = "first", builder = "/bin/sh", args = ["-c", "echo 1"] },
  { name = "second", builder = "/bin/sh", args = ["-c", "echo 2"] },
]"#;

        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();

        let first: CrunchDerivation = session.force_root("first").unwrap();
        let second: CrunchDerivation = session.force_root("second").unwrap();

        assert_eq!(first.name, eager[0].1.name);
        assert_eq!(first.args, eager[0].1.args);
        assert_eq!(second.name, eager[1].1.name);
        assert_eq!(second.args, eager[1].1.args);
    }

    #[test]
    fn session_nested_derivation_inputs_match_eager() {
        let source = r#"{
  app = {
    name = "app",
    builder = "/bin/sh",
    inputs = [
      { name = "dep", builder = "/bin/sh", addressing_mode = 'input-addressed },
    ],
  },
}"#;

        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();
        let lazy: CrunchDerivation = session.force_root("app").unwrap();

        match (&eager[0].1.inputs[0], &lazy.inputs[0]) {
            (Input::Derivation(e), Input::Derivation(l)) => {
                assert_eq!(e.name, l.name);
                assert_eq!(e.addressing_mode, l.addressing_mode);
            }
            _ => panic!("expected nested derivation inputs"),
        }
    }

    #[test]
    fn session_file_based_evaluation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pkg.ncl");
        std::fs::write(&file, r#"{ name = "filepkg", builder = "/bin/sh" }"#).unwrap();

        let mut session = EvaluationSession::open_file(&file, &[]).unwrap();
        assert_eq!(*session.shape(), RootShape::Single);
        assert_eq!(session.root_labels()[0].label, "filepkg");

        let drv: CrunchDerivation = session.force_root("filepkg").unwrap();
        assert_eq!(drv.name, "filepkg");
    }

    #[test]
    fn session_file_with_imports() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dep.ncl"), r#"{ name = "dep", builder = "/bin/sh" }"#).unwrap();
        std::fs::write(dir.path().join("main.ncl"), r#"{ mydep = import "dep.ncl" }"#).unwrap();

        let mut session = EvaluationSession::open_file(&dir.path().join("main.ncl"), &[]).unwrap();
        assert_eq!(*session.shape(), RootShape::Record);
        assert_eq!(session.root_labels()[0].label, "mydep");

        let drv: CrunchDerivation = session.force_root("mydep").unwrap();
        assert_eq!(drv.name, "dep");
    }

    #[test]
    fn session_recursive_record_refs_match_eager() {
        let source = r#"let base = { builder = "/bin/sh" } in {
  a = base & { name = "a" },
  b = base & { name = "b" },
}"#;

        let eager = evaluate_str_and_extract_named_roots::<CrunchDerivation>(source, &[]).unwrap();
        let mut session = EvaluationSession::open_str(source, &[]).unwrap();
        let all = session.force_all_roots::<CrunchDerivation>().unwrap();

        assert_eq!(eager.len(), all.len());
        for (e, l) in eager.iter().zip(all.iter()) {
            assert_eq!(e.0, l.0);
            assert_eq!(e.1.name, l.1.name);
            assert_eq!(e.1.builder, l.1.builder);
        }
    }

    #[test]
    fn session_does_not_affect_eval_to_json() {
        // Regression: crunch eval output must be unchanged by the lazy session.
        let source = r#"{ hello = { name = "hello", builder = "/bin/sh" } }"#;
        let json = evaluate_str_to_json(source, &[]).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["hello"]["name"], "hello");
        assert_eq!(parsed["hello"]["builder"], "/bin/sh");
    }

    #[test]
    fn session_import_heavy_fixture_matches_eager() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("base.ncl"), r#"{ builder = "/bin/sh", args = ["-c", "echo base"] }"#).unwrap();
        std::fs::write(dir.path().join("helpers.ncl"), r#"{ make_drv = fun n => (import "base.ncl") & { name = n } }"#)
            .unwrap();
        std::fs::write(
            dir.path().join("main.ncl"),
            r#"let h = import "helpers.ncl" in {
  one = h.make_drv "one",
  two = h.make_drv "two",
  three = h.make_drv "three",
}"#,
        )
        .unwrap();

        let main_path = dir.path().join("main.ncl");
        let eager = evaluate_and_extract_named_roots::<CrunchDerivation>(&main_path, &[]).unwrap();
        let mut session = EvaluationSession::open_file(&main_path, &[]).unwrap();
        assert_eq!(*session.shape(), RootShape::Record);
        assert_eq!(session.root_labels().len(), 3);

        let lazy = session.force_all_roots::<CrunchDerivation>().unwrap();
        assert_eq!(eager.len(), lazy.len());
        for (e, l) in eager.iter().zip(lazy.iter()) {
            assert_eq!(e.0, l.0);
            assert_eq!(e.1.name, l.1.name);
            assert_eq!(e.1.builder, l.1.builder);
            assert_eq!(e.1.args, l.1.args);
        }
    }

    #[test]
    fn session_nonselected_force_count_is_zero_for_single_root() {
        let mut session = EvaluationSession::open_str(
            r#"{
  a = { name = "a", builder = "/bin/sh" },
  b = { name = "b", builder = "/bin/sh" },
  c = { name = "c", builder = "/bin/sh" },
}"#,
            &[],
        )
        .unwrap();

        let _: CrunchDerivation = session.force_root("a").unwrap();
        // We explicitly forced exactly 1 root.
        assert_eq!(session.explicit_force_count(), 1);
    }

    /// Boundary guard: EvaluationSession is defined in crunch-eval, not crunch-pipeline.
    #[test]
    fn session_type_lives_in_crunch_eval() {
        // This test exists solely as a compile-time boundary guard.
        // If EvaluationSession were moved to crunch-pipeline, this test
        // would need to be moved too, making the boundary violation visible.
        let _: fn(&str, &[OsString]) -> Result<EvaluationSession, Error> = EvaluationSession::open_str;
    }

    // ── Nickel 1.18 Superpowers (P1 Symbolic Strings + P2 Native Contracts & ADTs) ──

    fn test_stdlib_paths() -> Vec<OsString> {
        let dir = stdlib::source_stdlib_dir().expect("source stdlib directory must exist");
        vec![dir.into_os_string()]
    }

    #[test]
    fn nickel_118_symbolic_string_in_builder_args_env_lowers_with_zero_manual_inputs() {
        let paths = test_stdlib_paths();
        let source = r#"
        let crunch = import "lib.ncl" in
        let tool = {
          name = "mytool",
          builder = "/bin/sh",
          outputs = ["out", "dev"],
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        let ca_helper = {
          name = "ca-helper",
          builder = "/bin/sh",
          addressing_mode = 'content-addressed,
        } | crunch.Derivation in
        {
          name = "consumer",
          addressing_mode = 'input-addressed,
          builder = drv-s%"%{tool}/bin/mytool"%,
          args = [
            drv-s%"%{tool}/bin/mytool --flag"%,
            drv-s%"--helper=%{ca_helper}/share"%,
          ],
          env = {
            TOOL_BIN = drv-s%"%{tool}/bin/mytool"%,
            SEED_SH = drv-s%"%{'StorePath "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash"}/bin/bash"%,
          },
        } | crunch.Derivation
        "#;

        let expr = evaluate_str(source, &paths).expect("Nickel 1.18 symbolic strings must evaluate");
        let drv: CrunchDerivation = expr.to_serde().expect("direct to_serde must deserialize symbolic strings");
        assert!(drv.inputs.len() >= 4, "embedded inputs must be collected automatically");

        let mut cache = crunch_glue::ConversionCache::default();
        let (_drv_path, nix_drv) = crunch_glue::convert(&drv, &mut cache).expect("convert must lower symbolic strings");

        // Compute expected tool & ca_helper outputs independently.
        let tool_expr = evaluate_str(
            r#"let crunch = import "lib.ncl" in { name = "mytool", builder = "/bin/sh", outputs = ["out", "dev"], addressing_mode = 'input-addressed } | crunch.Derivation"#,
            &paths,
        )
        .unwrap();
        let tool_drv: CrunchDerivation = tool_expr.to_serde().unwrap();
        let mut check_cache = crunch_glue::ConversionCache::default();
        let (tool_drv_path, tool_nix) = crunch_glue::convert(&tool_drv, &mut check_cache).unwrap();
        let tool_out = tool_nix.outputs["out"].path.as_ref().unwrap().to_absolute_path();

        let ca_expr = evaluate_str(
            r#"let crunch = import "lib.ncl" in { name = "ca-helper", builder = "/bin/sh", addressing_mode = 'content-addressed } | crunch.Derivation"#,
            &paths,
        )
        .unwrap();
        let ca_drv: CrunchDerivation = ca_expr.to_serde().unwrap();
        let (ca_drv_path, ca_nix) = crunch_glue::convert(&ca_drv, &mut check_cache).unwrap();
        let ca_provisional = std::str::from_utf8(ca_nix.environment["out"].as_ref()).unwrap().to_string();

        assert_eq!(nix_drv.builder, format!("{tool_out}/bin/mytool"));
        assert_eq!(nix_drv.environment["builder"], format!("{tool_out}/bin/mytool"));
        assert_eq!(nix_drv.arguments, vec![
            format!("{tool_out}/bin/mytool --flag"),
            format!("--helper={ca_provisional}/share")
        ]);
        assert_eq!(nix_drv.environment["TOOL_BIN"], format!("{tool_out}/bin/mytool"));
        assert_eq!(nix_drv.environment["SEED_SH"], "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash/bin/bash");
        // Deduplicated into input_derivations and input_sources.
        assert_eq!(nix_drv.input_derivations.len(), 2);
        assert!(nix_drv.input_derivations.contains_key(&tool_drv_path));
        assert!(nix_drv.input_derivations.contains_key(&ca_drv_path));
        assert_eq!(nix_drv.input_sources.len(), 1);
    }

    #[test]
    fn nickel_118_symbolic_string_output_variant_registers_only_selected_output() {
        let paths = test_stdlib_paths();
        let source = r#"
        let crunch = import "lib.ncl" in
        let dep = {
          name = "libfoo",
          builder = "/bin/sh",
          outputs = ["out", "dev", "doc"],
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        {
          name = "dev-consumer",
          builder = "/bin/sh",
          addressing_mode = 'input-addressed,
          args = [
            drv-s%"-I%{'Output { drv = dep, output = "dev" }}/include"%,
          ],
        } | crunch.Derivation
        "#;

        let expr = evaluate_str(source, &paths).expect("symbolic 'Output must evaluate");
        let drv: CrunchDerivation = expr.to_serde().expect("direct to_serde must deserialize symbolic 'Output");

        let mut cache = crunch_glue::ConversionCache::default();
        let (_, nix_drv) = crunch_glue::convert(&drv, &mut cache).unwrap();

        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (dep_drv_path, outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert_eq!(outputs.iter().map(String::as_str).collect::<Vec<_>>(), vec!["dev"]);

        let dep_entry = cache.get_by_drv_path(&dep_drv_path.to_absolute_path()).unwrap();
        let dev_path = dep_entry.derivation.outputs["dev"].path.as_ref().unwrap().to_absolute_path();
        assert_eq!(nix_drv.arguments, vec![format!("-I{dev_path}/include")]);
    }

    #[test]
    fn nickel_118_symbolic_string_plan_output_auto_registers_binding() {
        let paths = test_stdlib_paths();
        let source = r#"
        let crunch = import "lib.ncl" in
        let plan_producer = {
          name = "cargo-plan-producer",
          builder = "/bin/sh",
          outputs = ["out", "plan"],
          dynamic_plan_outputs = ["plan"],
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        let plan_ref = 'PlanOutput {
          name = "app",
          producer = plan_producer,
          plan_output = "plan",
          root = "unit.app",
          unit_output = "out",
        } in
        {
          name = "plan-consumer",
          builder = "/bin/sh",
          addressing_mode = 'input-addressed,
          args = [drv-s%"exec %{plan_ref}/bin/app"%],
          env = { APP_DIR = drv-s%"%{plan_ref}"% },
        } | crunch.Derivation
        "#;

        let expr = evaluate_str(source, &paths).expect("symbolic 'PlanOutput must evaluate");
        let drv: CrunchDerivation = expr.to_serde().expect("symbolic 'PlanOutput must deserialize");
        let mut cache = crunch_glue::ConversionCache::default();
        let (_, nix_drv) = crunch_glue::convert(&drv, &mut cache).unwrap();

        let bindings: serde_json::Value =
            serde_json::from_slice(nix_drv.environment[crunch_glue::PLAN_OUTPUT_BINDINGS_ENV_KEY].as_ref()).unwrap();
        assert_eq!(bindings.as_array().unwrap().len(), 1);
        assert_eq!(bindings[0]["name"], "app");
        assert_eq!(bindings[0]["plan_output"], "plan");
        let placeholder = bindings[0]["placeholder"].as_str().unwrap();
        assert!(placeholder.starts_with('/'), "placeholder must be a hash placeholder: {placeholder}");
        assert_eq!(nix_drv.arguments, vec![format!("exec {placeholder}/bin/app")]);
        assert_eq!(nix_drv.environment["APP_DIR"], placeholder);
        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (_, outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert_eq!(outputs.iter().map(String::as_str).collect::<Vec<_>>(), vec!["plan"]);
    }

    #[test]
    fn nickel_118_derivation_not_exported_metadata_overrides_lazily_without_json_leakage() {
        let paths = test_stdlib_paths();
        let source = r#"
        let crunch = import "lib.ncl" in
        let Pkg = {
          pname | default = "hello",
          version | default = "1.0",
          name | default = "%{pname}-%{version}",
          builder = "/bin/sh",
          meta = { description = "demo package", license = "MIT" },
          passthru = { extra = "hidden", num = 42 },
        } | crunch.Derivation in
        Pkg & { version = "2.0" }
        "#;

        let json = evaluate_str_to_json(source, &paths).expect("override with not_exported fields must export JSON");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["name"], "hello-2.0");
        assert!(parsed.get("pname").is_none(), "pname must not leak into JSON");
        assert!(parsed.get("version").is_none(), "version must not leak into JSON");
        assert!(parsed.get("meta").is_none(), "meta must not leak into JSON");
        assert!(parsed.get("passthru").is_none(), "passthru must not leak into JSON");

        // Direct to_serde path also succeeds with updated name.
        let expr = evaluate_str(source, &paths).unwrap();
        let drv: CrunchDerivation = expr.to_serde().unwrap();
        assert_eq!(drv.name, "hello-2.0");

        // Extra undeclared fields are still rejected by closed Derivation contract.
        let bogus = evaluate_str(
            r#"let crunch = import "lib.ncl" in { name = "x", builder = "/bin/sh", bogus = true } | crunch.Derivation"#,
            &paths,
        );
        assert!(bogus.is_err(), "closed Derivation contract must still reject unknown fields");
    }

    #[test]
    fn nickel_118_adt_input_variants_roundtrip_through_eval_and_convert() {
        let paths = test_stdlib_paths();
        let source = r#"
        let crunch = import "lib.ncl" in
        let libfoo = {
          name = "libfoo",
          builder = "/bin/sh",
          outputs = ["out", "dev"],
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        let tool = {
          name = "tool",
          builder = "/bin/sh",
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        let plan_producer = {
          name = "plan-prod",
          builder = "/bin/sh",
          outputs = ["out", "plan"],
          dynamic_plan_outputs = ["plan"],
          addressing_mode = 'input-addressed,
        } | crunch.Derivation in
        {
          name = "adt-consumer",
          builder = "/bin/sh",
          addressing_mode = 'input-addressed,
          args = ["{{mantle-plan-output:unit_a}}/bin/run"],
          inputs = [
            'StorePath "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash",
            'Drv tool,
            'Output { drv = libfoo, output = "dev" },
            'PlanOutput {
              name = "unit_a",
              producer = plan_producer,
              plan_output = "plan",
              root = "unit.a",
              unit_output = "out",
            },
          ],
        } | crunch.Derivation
        "#;

        let expr = evaluate_str(source, &paths).expect("ADT Input variants must evaluate");
        let drv: CrunchDerivation = expr.to_serde().expect("ADT Input variants must deserialize via to_serde");
        assert_eq!(drv.inputs.len(), 4);
        assert!(matches!(&drv.inputs[0], Input::Source(p) if p.ends_with("-bash")));
        assert!(matches!(&drv.inputs[1], Input::Derivation(d) if d.name == "tool"));
        assert!(matches!(&drv.inputs[2], Input::OutputSelection(o) if o.output == "dev"));
        assert!(matches!(&drv.inputs[3], Input::PlanOutput(p) if p.name == "unit_a"));

        let mut cache = crunch_glue::ConversionCache::default();
        let (_, nix_drv) = crunch_glue::convert(&drv, &mut cache).unwrap();
        assert_eq!(nix_drv.input_sources.len(), 1);
        assert_eq!(nix_drv.input_derivations.len(), 3);

        // Also verify 'DrvFile ADT variant deserializes cleanly.
        let file_expr = evaluate_str(
            r#"let crunch = import "lib.ncl" in {
              name = "with-file",
              builder = "/bin/sh",
              inputs = [ 'DrvFile { derivation_file = "deps/foo.ncl", output = "dev" } ],
            } | crunch.Derivation"#,
            &paths,
        )
        .unwrap();
        let file_drv: CrunchDerivation = file_expr.to_serde().unwrap();
        assert!(matches!(
            &file_drv.inputs[0],
            Input::DerivationFile(f) if f.path == "deps/foo.ncl" && f.output.as_deref() == Some("dev")
        ));

        // Unknown ADT variant must be rejected by Nickel Input contract.
        let bad = evaluate_str(
            r#"let crunch = import "lib.ncl" in {
              name = "bad-adt",
              builder = "/bin/sh",
              inputs = [ 'UnknownVariant "nope" ],
            } | crunch.Derivation"#,
            &paths,
        );
        assert!(bad.is_err(), "unknown Input enum variant must fail contract");
    }

    #[test]
    fn nickel_118_source_adt_validates_and_rejects_traversal_and_bad_hashes() {
        let paths = test_stdlib_paths();
        let valid = r#"
        let crunch = import "lib.ncl" in
        {
          local_default = crunch.source.local { root = "crates/app" },
          local_filtered = crunch.source.local {
            root = ".",
            include = ["src/**/*.rs", "Cargo.toml"],
            exclude = ["target/**"],
          },
          git_sha1 = crunch.source.git {
            url = "https://github.com/OnixResearch/mantle.git",
            rev = "0123456789abcdef0123456789abcdef01234567",
            hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=",
          },
          git_sha256 = crunch.source.git {
            url = "https://github.com/OnixResearch/mantle.git",
            rev = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            hash = "blake3-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=",
          },
          url_default = crunch.source.url {
            url = "https://example.com/archive.tar.gz",
            hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=",
          },
        }
        "#;
        evaluate_str(valid, &paths).expect("valid Source ADT values must evaluate");

        let invalid_cases = [
            ("traversal root", r#"crunch.source.local { root = "../escape" }"#),
            ("nested traversal root", r#"crunch.source.local { root = "a/../b" }"#),
            ("absolute root", r#"crunch.source.local { root = "/etc/passwd" }"#),
            ("backslash root", r#"crunch.source.local { root = "a\\b" }"#),
            ("traversal include", r#"crunch.source.local { root = "src", include = ["../secret/**"] }"#),
            ("absolute exclude", r#"crunch.source.local { root = "src", exclude = ["/tmp/**"] }"#),
            (
                "mutable git rev",
                r#"crunch.source.git { url = "https://example.com/r.git", rev = "main", hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=" }"#,
            ),
            ("bad hash", r#"crunch.source.url { url = "https://example.com/a.tar.gz", hash = "not-a-hash" }"#),
            (
                "url userinfo",
                r#"crunch.source.url { url = "https://user:pass@example.com/a.tar.gz", hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=" }"#,
            ),
            (
                "url secret query",
                r#"crunch.source.url { url = "https://example.com/a.tar.gz?token=secret", hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=" }"#,
            ),
        ];

        for (label, expr_body) in invalid_cases {
            let full = format!(r#"let crunch = import "lib.ncl" in {expr_body}"#);
            assert!(evaluate_str(&full, &paths).is_err(), "source.ncl must reject invalid case: {label}");
        }
    }

    #[test]
    fn nickel_118_source_adt_local_eval_to_source_core_observation() {
        let paths = test_stdlib_paths();
        let source = r#"
        let lib = import "lib.ncl" in
        lib.source.local {
          root = "src",
          include = ["**/*.rs"],
          exclude = ["target/**"],
        }
        "#;

        let expr = evaluate_str(source, &paths).expect("lib.source.local must evaluate");
        let adt: crunch_glue::SourceAdt =
            expr.to_serde().expect("Expr::to_serde must deserialize 'Local SourceAdt directly");
        assert_eq!(adt, crunch_glue::SourceAdt::Local {
            root: "src".to_string(),
            include: vec!["**/*.rs".to_string()],
            exclude: vec!["target/**".to_string()],
        });

        let request = adt.to_observation_request().expect("SourceAdt::Local must lower to SourceObservationRequest");
        assert_eq!(request.kind, crunch_source_core::SourceKind::LocalLogical);
        assert_eq!(request.locator, crunch_source_core::LocatorClass::LocalLogical {
            path: "src".to_string()
        });
        assert_eq!(request.projection.as_string(), "src");

        let admission = crunch_source_core::admit_source_observation(
            &request,
            &crunch_source_core::LocatorBoundaryPolicy::default(),
        );
        let observation = admission.observation.expect("local SourceObservationRequest must admit");
        assert_eq!(observation.kind, crunch_source_core::SourceKind::LocalLogical);
        assert!(adt.to_fixed_output_derivation(None).expect("valid local FOD query").is_none());
    }

    #[test]
    fn nickel_118_source_adt_git_eval_to_observation_and_fod() {
        let paths = test_stdlib_paths();
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
        let source = format!(
            r#"
            let lib = import "lib.ncl" in
            lib.source.git {{
              url = "https://example.com/repo.git",
              rev = "{rev}",
              hash = "{hash}",
            }}
            "#
        );

        let expr = evaluate_str(&source, &paths).expect("lib.source.git must evaluate");
        let adt: crunch_glue::SourceAdt =
            expr.to_serde().expect("Expr::to_serde must deserialize 'Git SourceAdt directly");
        assert_eq!(adt, crunch_glue::SourceAdt::Git {
            url: "https://example.com/repo.git".to_string(),
            rev: rev.to_string(),
            hash: hash.to_string(),
        });

        let request = adt.to_observation_request().expect("SourceAdt::Git must lower to SourceObservationRequest");
        assert_eq!(request.kind, crunch_source_core::SourceKind::Git);
        assert_eq!(request.locator, crunch_source_core::LocatorClass::GitRemote {
            remote: "https://example.com/repo.git".to_string()
        });
        assert_eq!(request.git_object_format, Some(crunch_source_core::GitObjectFormat::Sha1));
        assert_eq!(request.git_revision.as_deref(), Some(rev));

        let admission = crunch_source_core::admit_source_observation(
            &request,
            &crunch_source_core::LocatorBoundaryPolicy::default(),
        );
        assert!(admission.observation.is_some(), "git SourceObservationRequest must admit");

        let fod = adt
            .to_fixed_output_derivation(None)
            .expect("git FOD lowering succeeds")
            .expect("git yields Some(CrunchDerivation)");
        assert_eq!(fod.name, "repo");
        assert_eq!(fod.builder, "builtin:fetchurl");
        assert_eq!(fod.system, "builtin");
        assert_eq!(fod.env.get("url").map(String::as_str), Some("https://example.com/repo.git"));
        assert_eq!(fod.env.get("type").map(String::as_str), Some("git"));
        assert_eq!(fod.env.get("rev").map(String::as_str), Some(rev));
        assert_eq!(fod.fixed_output.as_ref().unwrap().algo, "sha256");
        assert_eq!(fod.fixed_output.as_ref().unwrap().mode, "recursive");

        let mut cache = crunch_glue::ConversionCache::default();
        let (_drv_path, nix_drv) = crunch_glue::convert(&fod, &mut cache).expect("git FOD must convert");
        assert!(nix_drv.outputs["out"].ca_hash.is_some());
    }

    #[test]
    fn nickel_118_source_adt_url_eval_to_observation_and_fod() {
        let paths = test_stdlib_paths();
        let hash = "blake3-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
        let source = format!(
            r#"
            let lib = import "lib.ncl" in
            lib.source.url {{
              url = "https://example.com/a.tar.gz",
              hash = "{hash}",
              unpack = true,
            }}
            "#
        );

        let expr = evaluate_str(&source, &paths).expect("lib.source.url must evaluate");
        let adt: crunch_glue::SourceAdt =
            expr.to_serde().expect("Expr::to_serde must deserialize 'Url SourceAdt directly");
        assert_eq!(adt, crunch_glue::SourceAdt::Url {
            url: "https://example.com/a.tar.gz".to_string(),
            hash: hash.to_string(),
            unpack: true,
        });

        let request = adt.to_observation_request().expect("SourceAdt::Url must lower to SourceObservationRequest");
        assert_eq!(request.kind, crunch_source_core::SourceKind::FixedUrl);
        assert_eq!(request.locator, crunch_source_core::LocatorClass::FixedUrl {
            url: "https://example.com/a.tar.gz".to_string()
        });
        assert_eq!(request.snapshot_profile.name, crunch_glue::SOURCE_ADT_URL_UNPACKED_PROFILE);

        let admission = crunch_source_core::admit_source_observation(
            &request,
            &crunch_source_core::LocatorBoundaryPolicy::default(),
        );
        assert!(admission.observation.is_some(), "url SourceObservationRequest must admit");

        let fod = adt
            .to_fixed_output_derivation(None)
            .expect("url FOD lowering succeeds")
            .expect("url yields Some(CrunchDerivation)");
        assert_eq!(fod.name, "a");
        assert_eq!(fod.builder, "builtin:fetchurl");
        assert_eq!(fod.system, "x86_64-linux");
        assert_eq!(fod.env.get("url").map(String::as_str), Some("https://example.com/a.tar.gz"));
        assert_eq!(fod.env.get("unpack").map(String::as_str), Some("1"));
        assert_eq!(fod.fixed_output.as_ref().unwrap().algo, "blake3");
        assert_eq!(fod.fixed_output.as_ref().unwrap().mode, "recursive");

        let mut cache = crunch_glue::ConversionCache::default();
        let (_drv_path, nix_drv) = crunch_glue::convert(&fod, &mut cache).expect("url FOD must convert");
        assert!(nix_drv.outputs["out"].ca_hash.is_some());
    }

    #[test]
    fn nickel_118_source_adt_negative_controls_fail_closed_at_both_nickel_and_rust_boundaries() {
        let paths = test_stdlib_paths();
        let valid_hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";

        // Pairs of (label, contracted_nickel_expr, uncontracted_raw_variant_expr).
        // Contracted expressions must fail during Nickel evaluation; uncontracted raw
        // enum variants bypass Nickel contracts and must still fail closed at the Rust
        // crunch-glue / crunch-source-core boundary.
        let cases = [
            (
                "secret query param",
                format!(
                    r#"let lib = import "lib.ncl" in lib.source.url {{ url = "https://example.com/a.tar.gz?token=abc", hash = "{valid_hash}" }}"#
                ),
                format!(
                    r#"'Url {{ url = "https://example.com/a.tar.gz?token=abc", hash = "{valid_hash}", unpack = false }}"#
                ),
            ),
            (
                "path traversal",
                r#"let lib = import "lib.ncl" in lib.source.local { root = "../escape" }"#.to_string(),
                r#"'Local { root = "../escape", include = ["**"], exclude = [] }"#.to_string(),
            ),
            (
                "bad git rev",
                format!(
                    r#"let lib = import "lib.ncl" in lib.source.git {{ url = "https://example.com/repo.git", rev = "refs/heads/main", hash = "{valid_hash}" }}"#
                ),
                format!(
                    r#"'Git {{ url = "https://example.com/repo.git", rev = "refs/heads/main", hash = "{valid_hash}" }}"#
                ),
            ),
            (
                "bad hash",
                r#"let lib = import "lib.ncl" in lib.source.url { url = "https://example.com/a.tar.gz", hash = "not-a-hash" }"#.to_string(),
                r#"'Url { url = "https://example.com/a.tar.gz", hash = "not-a-hash", unpack = false }"#.to_string(),
            ),
        ];

        for (label, contracted, raw_variant) in cases {
            assert!(evaluate_str(&contracted, &paths).is_err(), "Nickel contract must reject {label}");
            let raw_expr = evaluate_str(&raw_variant, &paths)
                .unwrap_or_else(|err| panic!("uncontracted raw variant for {label} should eval: {err}"));
            let adt: crunch_glue::SourceAdt = raw_expr
                .to_serde()
                .unwrap_or_else(|err| panic!("raw variant for {label} should deserialize to SourceAdt: {err}"));
            assert!(adt.validate().is_err(), "Rust validate() must reject {label}");
            assert!(adt.to_observation_request().is_err(), "Rust to_observation_request() must reject {label}");
            assert!(
                adt.to_fixed_output_derivation(None).is_err(),
                "Rust to_fixed_output_derivation() must reject {label}"
            );
        }
    }

    #[test]
    fn nickel_118_helpers_from_enum_convert_and_reject_invalid_tags() {
        let paths = test_stdlib_paths();
        let valid = r#"
        let crunch = import "lib.ncl" in
        {
          sys = crunch.system_to_string 'aarch64-linux,
          algo = crunch.hash_algo_to_string 'blake3,
          mode = crunch.hash_mode_to_string 'recursive,
          addr = crunch.addressing_mode_to_string 'input-addressed,
        }
        "#;
        let json = evaluate_str_to_json(valid, &paths).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["sys"], "aarch64-linux");
        assert_eq!(parsed["algo"], "blake3");
        assert_eq!(parsed["mode"], "recursive");
        assert_eq!(parsed["addr"], "input-addressed");

        let invalid = evaluate_str(r#"let crunch = import "lib.ncl" in crunch.system_to_string 'bogus"#, &paths);
        assert!(invalid.is_err(), "system_to_string must reject unknown tag");
    }

    #[test]
    fn nickel_118_symbolic_example_evaluates_and_converts_end_to_end() {
        let paths = test_stdlib_paths();
        let example_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/nickel-118-symbolic.ncl");
        assert!(example_path.exists(), "showcase example must exist at {}", example_path.display());

        let expr = evaluate(&example_path, &paths).expect("examples/nickel-118-symbolic.ncl must evaluate cleanly");

        // Verify `not_exported` metadata fields were stripped during export evaluation
        // while late-bound `name` recomputed via `& { version = "2.0" }`.
        let record = expr.as_record().expect("showcase example must evaluate to a Derivation record");
        assert_eq!(
            record.value_by_name("name").and_then(|v| v.as_str().map(str::to_owned)).as_deref(),
            Some("nickel-118-demo-2.0")
        );
        for hidden in ["pname", "version", "meta", "passthru"] {
            assert!(
                record.value_by_name(hidden).is_none(),
                "not_exported field `{hidden}` must be stripped from evaluated Derivation"
            );
        }

        let drv: CrunchDerivation = expr
            .to_serde()
            .expect("examples/nickel-118-symbolic.ncl must deserialize directly to CrunchDerivation");
        assert_eq!(drv.name, "nickel-118-demo-2.0");

        let mut cache = crunch_glue::ConversionCache::default();
        let (_drv_path, nix_drv) =
            crunch_glue::convert(&drv, &mut cache).expect("showcase Derivation must convert via crunch-glue");

        // All three dependencies (`dep`, `lib_dep`, `fetched_src`) must be auto-registered
        // solely from `drv-s%"..."%` symbolic strings with zero manual `inputs`.
        assert_eq!(nix_drv.input_derivations.len(), 3);

        let mut dep_out: Option<String> = None;
        let mut lib_dev: Option<String> = None;
        let mut src_out: Option<String> = None;

        for (input_drv_path, selected_outputs) in &nix_drv.input_derivations {
            let entry = cache
                .get_by_drv_path(&input_drv_path.to_absolute_path())
                .expect("every input derivation must exist in ConversionCache");
            let outputs_vec: Vec<&str> = selected_outputs.iter().map(String::as_str).collect();
            let input_name = std::str::from_utf8(entry.derivation.environment["name"].as_ref()).unwrap();

            match input_name {
                "demo-tool-1.0" => {
                    assert_eq!(outputs_vec, vec!["out"], "dep must register only default 'out' output");
                    dep_out = Some(entry.derivation.outputs["out"].path.as_ref().unwrap().to_absolute_path());
                }
                "demo-lib-1.0" => {
                    assert_eq!(
                        outputs_vec,
                        vec!["dev"],
                        "lib_dep must register ONLY the selected 'dev' output from 'Output"
                    );
                    lib_dev = Some(entry.derivation.outputs["dev"].path.as_ref().unwrap().to_absolute_path());
                }
                "nickel-118-demo-src-2.0" => {
                    assert_eq!(outputs_vec, vec!["out"], "fetched_src FOD must register 'out' output");
                    assert_eq!(entry.derivation.builder, "builtin:fetchurl");
                    assert!(
                        entry.derivation.outputs["out"].ca_hash.is_some(),
                        "fetched_src must lower to a fixed-output derivation"
                    );
                    src_out = Some(entry.derivation.outputs["out"].path.as_ref().unwrap().to_absolute_path());
                }
                other => panic!("unexpected input derivation in showcase DAG: {other}"),
            }
        }

        let dep_out = dep_out.expect("dep ('Drv) must be auto-registered in input_derivations");
        let lib_dev = lib_dev.expect("lib_dep ('Output dev) must be auto-registered in input_derivations");
        let src_out = src_out.expect("fetched_src (fetch.from_source FOD) must be auto-registered");

        assert_eq!(nix_drv.builder, format!("{dep_out}/bin/demo-tool"));
        assert_eq!(nix_drv.environment["builder"], format!("{dep_out}/bin/demo-tool"));
        assert_eq!(nix_drv.arguments, vec![format!("--include={lib_dev}/include"), format!("--src={src_out}")]);
        assert_eq!(nix_drv.environment["TOOL_BIN"], format!("{dep_out}/bin/demo-tool"));
        assert_eq!(nix_drv.environment["LIB_DEV_HEADERS"], format!("{lib_dev}/include"));
        assert_eq!(nix_drv.environment["UPSTREAM_SRC"], src_out);
    }

    #[test]
    fn nickel_118_fetch_from_source_lowers_git_url_fods_and_rejects_local() {
        let paths = test_stdlib_paths();
        let rev = "0123456789abcdef0123456789abcdef01234567";
        let sha256_hash = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
        let blake3_hash = "blake3-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";

        // 1. 'Git -> fetchGit FOD (and parity with SourceAdt::to_fixed_output_derivation)
        let git_expr = evaluate_str(
            &format!(
                r#"
                let lib = import "lib.ncl" in
                let fetch = import "fetch.ncl" in
                fetch.from_source (lib.source.git {{
                  url = "https://example.com/mantle.git",
                  rev = "{rev}",
                  hash = "{sha256_hash}",
                }})
                "#
            ),
            &paths,
        )
        .expect("fetch.from_source 'Git must evaluate");
        let git_drv: CrunchDerivation = git_expr.to_serde().expect("'Git FOD must deserialize");
        let rust_git_drv = crunch_glue::SourceAdt::Git {
            url: "https://example.com/mantle.git".to_string(),
            rev: rev.to_string(),
            hash: sha256_hash.to_string(),
        }
        .to_fixed_output_derivation(None)
        .unwrap()
        .unwrap();
        assert_eq!(git_drv.name, "mantle");
        assert_eq!(git_drv.builder, "builtin:fetchurl");
        assert_eq!(git_drv.system, "builtin");
        assert_eq!(git_drv.env.get("url").map(String::as_str), Some("https://example.com/mantle.git"));
        assert_eq!(git_drv.env.get("type").map(String::as_str), Some("git"));
        assert_eq!(git_drv.env.get("rev").map(String::as_str), Some(rev));
        assert_eq!(git_drv.fixed_output.as_ref().unwrap().algo, "sha256");
        assert_eq!(git_drv.fixed_output.as_ref().unwrap().mode, "recursive");
        assert_eq!(git_drv.name, rust_git_drv.name);
        assert_eq!(git_drv.system, rust_git_drv.system);
        assert_eq!(git_drv.env, rust_git_drv.env);

        let mut cache = crunch_glue::ConversionCache::default();
        let (_git_path, git_nix) = crunch_glue::convert(&git_drv, &mut cache).expect("'Git FOD must convert");
        assert!(git_nix.outputs["out"].ca_hash.is_some());

        // 2. 'Url (flat, unpack = false) -> fetchurl FOD
        let url_flat_expr = evaluate_str(
            &format!(
                r#"
                let lib = import "lib.ncl" in
                let fetch = import "fetch.ncl" in
                fetch.from_source (lib.source.url {{
                  url = "https://example.com/LICENSE",
                  hash = "{sha256_hash}",
                }})
                "#
            ),
            &paths,
        )
        .expect("fetch.from_source flat 'Url must evaluate");
        let url_flat_drv: CrunchDerivation = url_flat_expr.to_serde().expect("flat 'Url FOD must deserialize");
        assert_eq!(url_flat_drv.name, "LICENSE");
        assert_eq!(url_flat_drv.builder, "builtin:fetchurl");
        assert_eq!(url_flat_drv.system, "x86_64-linux");
        assert_eq!(url_flat_drv.env.get("url").map(String::as_str), Some("https://example.com/LICENSE"));
        assert!(!url_flat_drv.env.contains_key("unpack"));
        assert_eq!(url_flat_drv.fixed_output.as_ref().unwrap().algo, "sha256");
        assert_eq!(url_flat_drv.fixed_output.as_ref().unwrap().mode, "flat");
        let (_flat_path, flat_nix) = crunch_glue::convert(&url_flat_drv, &mut cache).expect("flat 'Url FOD converts");
        assert!(flat_nix.outputs["out"].ca_hash.is_some());

        // 3. 'Url (unpacked, unpack = true) -> fetchTarball FOD + from_source_with opts
        let url_unpack_expr = evaluate_str(
            &format!(
                r#"
                let lib = import "lib.ncl" in
                let fetch = import "fetch.ncl" in
                fetch.from_source_with
                  {{ name = "custom-archive", fetch_policy = "build-fetch-action" }}
                  (lib.source.url {{
                    url = "https://example.com/archive-1.0.tar.gz",
                    hash = "{blake3_hash}",
                    unpack = true,
                  }})
                "#
            ),
            &paths,
        )
        .expect("fetch.from_source_with unpacked 'Url must evaluate");
        let url_unpack_drv: CrunchDerivation = url_unpack_expr.to_serde().expect("unpacked 'Url FOD must deserialize");
        assert_eq!(url_unpack_drv.name, "custom-archive");
        assert_eq!(url_unpack_drv.builder, "builtin:fetchurl");
        assert_eq!(url_unpack_drv.system, "x86_64-linux");
        assert_eq!(url_unpack_drv.env.get("url").map(String::as_str), Some("https://example.com/archive-1.0.tar.gz"));
        assert_eq!(url_unpack_drv.env.get("unpack").map(String::as_str), Some("1"));
        assert_eq!(url_unpack_drv.env.get("fetch_policy").map(String::as_str), Some("build-fetch-action"));
        assert_eq!(url_unpack_drv.fixed_output.as_ref().unwrap().algo, "blake3");
        assert_eq!(url_unpack_drv.fixed_output.as_ref().unwrap().mode, "recursive");
        let (_unpack_path, unpack_nix) =
            crunch_glue::convert(&url_unpack_drv, &mut cache).expect("unpacked 'Url FOD converts");
        assert!(unpack_nix.outputs["out"].ca_hash.is_some());

        // 4. from_source_named helper overrides derivation name
        let named_expr = evaluate_str(
            &format!(
                r#"
                let lib = import "lib.ncl" in
                let fetch = import "fetch.ncl" in
                fetch.from_source_named "pinned-license" (lib.source.url {{
                  url = "https://example.com/LICENSE",
                  hash = "{sha256_hash}",
                }})
                "#
            ),
            &paths,
        )
        .expect("fetch.from_source_named must evaluate");
        let named_drv: CrunchDerivation = named_expr.to_serde().expect("named 'Url FOD must deserialize");
        assert_eq!(named_drv.name, "pinned-license");

        // 5. 'Local must fail closed with a clear diagnostic pointing to crunch-source-core.
        let Err(local_err) = evaluate_str(
            r#"
            let lib = import "lib.ncl" in
            let fetch = import "fetch.ncl" in
            fetch.from_source (lib.source.local { root = "crates/app" })
            "#,
            &paths,
        ) else {
            panic!("fetch.from_source must fail closed on 'Local");
        };
        let msg = local_err.to_string();
        assert!(msg.contains("'Local"), "diagnostic must mention 'Local: {msg}");
        assert!(msg.contains("crunch-source-core"), "diagnostic must point to crunch-source-core: {msg}");

        // 6. Uncontracted raw 'Git with mutable rev and unknown opts must also fail closed.
        let bad_raw_git = evaluate_str(
            &format!(
                r#"
                let fetch = import "fetch.ncl" in
                fetch.from_source ('Git {{
                  url = "https://example.com/repo.git",
                  rev = "main",
                  hash = "{sha256_hash}",
                }})
                "#
            ),
            &paths,
        );
        assert!(bad_raw_git.is_err(), "fetch.from_source must reject mutable git rev even on raw variant");

        let bad_opts = evaluate_str(
            &format!(
                r#"
                let lib = import "lib.ncl" in
                let fetch = import "fetch.ncl" in
                fetch.from_source_with {{ unknown_opt = true }} (lib.source.url {{
                  url = "https://example.com/LICENSE",
                  hash = "{sha256_hash}",
                }})
                "#
            ),
            &paths,
        );
        assert!(bad_opts.is_err(), "fetch.from_source_with must reject undeclared options");
    }

    #[test]
    fn symbolic_strings_preserve_mantle_store_paths_first_class() {
        let mantle_seed = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash";
        let source = format!(
            r#"
        {{
          name = "mantle-consumer",
          system = "x86_64-linux",
          builder = drv-s%"%{{'StorePath "{mantle_seed}"}}/bin/bash"%,
          args = ["-c", "echo mantle > $out"],
          env = {{
            SEED_SH = drv-s%"%{{'StorePath "{mantle_seed}"}}/bin/bash"%,
          }},
          outputs = ["out"],
        }}
        "#
        );
        let expr = evaluate_str(&source, &[]).expect("mantle store symbolic string must evaluate");
        let drv: crunch_glue::CrunchDerivation = expr.to_serde().expect("mantle store derivation must deserialize");

        let mut cache = crunch_glue::ConversionCache::new("/mantle/store");
        let (drv_path, nix_drv) = crunch_glue::convert(&drv, &mut cache).expect("mantle store drv must convert");
        assert!(drv_path.to_absolute_path_with_prefix("/mantle/store").starts_with("/mantle/store/"));
        assert_eq!(nix_drv.builder, format!("{mantle_seed}/bin/bash"));
        assert_eq!(nix_drv.environment["SEED_SH"], format!("{mantle_seed}/bin/bash"));
        assert_eq!(nix_drv.input_sources.len(), 1);
    }
}
