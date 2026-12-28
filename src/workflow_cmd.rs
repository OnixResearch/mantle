#![forbid(unsafe_code)]

//! Native Lattice workflow integration (`mantle workflow`).
//!
//! Keeps Mantle's hermetic core untouched by providing a pure-core discovery,
//! validation, and Nickel-checks-to-Lattice-DAG projection engine paired with a
//! thin delegation shell that invokes `lattice` with zero shell interpolation.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::cli::args::WorkflowAction;
use crate::cli::args::WorkflowArgs;
use crate::cli::args::WorkflowProgressArg;
use crate::cli::current_dir_or_error;
use crate::errors::RunError;

pub const WORKFLOW_LIST_SCHEMA: &str = "mantle.workflow-list.v1";
pub const WORKFLOW_CHECK_SCHEMA: &str = "mantle.workflow-check.v1";
pub const WORKFLOW_PROJECT_SCHEMA: &str = "mantle.workflow-project.v1";

const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 120;
const MAX_CHECK_TIMEOUT_SECS: u64 = 86_400;
const MAX_DISCOVERED_WORKFLOWS: usize = 256;
const MAX_METADATA_READ_BYTES: usize = 256 * 1024;
const MAX_NICKEL_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EVALUATED_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROJECTED_TASKS: usize = 256;
const MAX_DEPS_PER_TASK: usize = 64;
const MAX_COMMAND_ARGV_LEN: usize = 128;
const MAX_ARG_BYTES: usize = 65_536;
const MAX_SHELL_COMMAND_BYTES: usize = 128 * 1024;
const MAX_SELECTOR_BYTES: usize = 512;
const MAX_PATH_BYTES: usize = 1024;
const MAX_TASK_NAME_BYTES: usize = 128;
const CHECKS_SUFFIX: &str = "-checks";
const MAX_DERIVED_BASE_BYTES: usize = MAX_TASK_NAME_BYTES - CHECKS_SUFFIX.len();
const DETERMINISTIC_EPOCH_ISO: &str = "1970-01-01T00:00:00+00:00";
const LATTICE_BIN: &str = "lattice";
const MANTLE_BIN_ENV: &str = "MANTLE_BIN";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum WorkflowSourceGroup {
    #[serde(rename = "workflows")]
    Workflows,
    #[serde(rename = "evals/workflows")]
    EvalsWorkflows,
    #[serde(rename = "root")]
    RootPattern,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DiscoveredWorkflow {
    pub name: String,
    pub path: String,
    pub source: WorkflowSourceGroup,
    pub description: String,
    #[serde(skip_serializing)]
    pub bytes_read: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectedCheckNode {
    pub node_id: u64,
    pub name: String,
    pub description: String,
    pub command_argv: Vec<String>,
    pub shell_command: String,
    pub depends_on: Vec<String>,
    pub timeout_secs: u64,
    pub wave_depth: usize,
    pub lane_index: usize,
    pub stdin_port_id: u64,
    pub stdout_port_id: u64,
    pub stderr_port_id: u64,
    pub exit_port_id: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectedLatticeDag {
    pub workflow_name: String,
    pub description: String,
    pub nodes: Vec<ProjectedCheckNode>,
    pub port_edges: Vec<(u64, u64)>,
    pub wave_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedCheckSpec {
    command_argv: Vec<String>,
    depends_on: Vec<String>,
    description: String,
    timeout_secs: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CheckExecutionOutcome {
    workflow: String,
    resolved_path: String,
    passed: bool,
    import_check_ok: bool,
    import_check_summary: String,
    import_check_stderr: String,
    lint_ok: bool,
    lint_report: Option<Value>,
    lint_stderr: String,
}

/// Entry point dispatched from `mantle workflow <subcommand>`.
pub(crate) fn run(args: &WorkflowArgs, json: bool) -> Result<(), RunError> {
    match &args.action {
        WorkflowAction::List { root } => run_list(root.as_deref(), json),
        WorkflowAction::Check { workflow } => run_check(workflow, json),
        WorkflowAction::Run {
            workflow,
            allow_local_effects,
            progress,
        } => run_execute(workflow, *allow_local_effects, *progress, json),
        WorkflowAction::ProjectChecks { file, name, output } => {
            run_project_checks(file, name.as_deref(), output.as_deref(), json)
        }
    }
}

fn run_list(root_arg: Option<&Path>, json: bool) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    let root = match root_arg {
        Some(path) => {
            validate_workflow_path(path, "root directory")?;
            if path.is_relative() {
                verify_no_symlink_escape(&cwd, path, "root directory")?;
            }
            path.to_path_buf()
        }
        None => cwd,
    };
    let workflows = discover_workflows(&root)?;
    if json {
        let payload = serde_json::json!({
            "schema": WORKFLOW_LIST_SCHEMA,
            "root": root.display().to_string(),
            "count": workflows.len(),
            "workflows": workflows,
        });
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("mantle workflow list: serializing JSON: {err}")))?;
        println!("{rendered}");
        return Ok(());
    }
    print!("{}", format_workflow_list_table(&root, &workflows));
    Ok(())
}

fn run_check(selector: &str, json: bool) -> Result<(), RunError> {
    validate_workflow_selector(selector)?;
    let cwd = current_dir_or_error()?;
    let resolved = resolve_workflow_file_target(&cwd, selector)?;
    let outcome = execute_lattice_check(&resolved, selector, LATTICE_BIN, None)?;
    if json {
        let payload = serde_json::json!({
            "schema": WORKFLOW_CHECK_SCHEMA,
            "workflow": outcome.workflow,
            "path": outcome.resolved_path,
            "passed": outcome.passed,
            "import_check_ok": outcome.import_check_ok,
            "import_check_summary": outcome.import_check_summary,
            "import_check_stderr": outcome.import_check_stderr,
            "lint_ok": outcome.lint_ok,
            "lint": outcome.lint_report,
            "lint_stderr": outcome.lint_stderr,
        });
        let rendered = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("mantle workflow check: serializing JSON: {err}")))?;
        println!("{rendered}");
        if outcome.passed {
            return Ok(());
        }
        return Err(RunError::Reported(1));
    }

    if outcome.passed {
        let warnings = outcome
            .lint_report
            .as_ref()
            .and_then(|val| val.get("warning_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        println!(
            "workflow check ok: {} ({}) [lint: 0 fatal, {warnings} warning(s)]",
            outcome.resolved_path, outcome.import_check_summary
        );
        return Ok(());
    }

    if !outcome.import_check_ok {
        eprintln!(
            "error: lattice import --check failed for {}: {}",
            outcome.resolved_path,
            first_non_empty(&outcome.import_check_stderr, &outcome.import_check_summary)
        );
    }
    if !outcome.lint_ok {
        if !outcome.lint_stderr.is_empty() {
            eprintln!("error: lattice lint failed for {}: {}", outcome.resolved_path, outcome.lint_stderr);
        } else if let Some(report) = &outcome.lint_report {
            let rendered = serde_json::to_string_pretty(report).unwrap_or_else(|_| report.to_string());
            eprintln!("error: lattice lint reported diagnostics for {}:\n{rendered}", outcome.resolved_path);
        } else {
            eprintln!("error: lattice lint failed for {}", outcome.resolved_path);
        }
    }
    Err(RunError::Reported(1))
}

fn run_execute(
    selector: &str,
    allow_local_effects: bool,
    progress: WorkflowProgressArg,
    json: bool,
) -> Result<(), RunError> {
    validate_workflow_selector(selector)?;
    let mantle_bin = std::env::current_exe()
        .map_err(|err| RunError::Internal(format!("mantle workflow run: resolving current executable: {err}")))?;
    let cwd = current_dir_or_error()?;

    let workflow_name = match try_resolve_local_workflow(&cwd, selector)? {
        Some((path, verified_name)) => {
            import_workflow_into_lattice(&path, LATTICE_BIN, &mantle_bin, None)?;
            verified_name
        }
        None => {
            validate_workflow_name(selector)?;
            selector.to_string()
        }
    };

    let argv = build_lattice_run_args(&workflow_name, allow_local_effects, progress, json, Some(&mantle_bin), None);
    let status = Command::new(LATTICE_BIN).args(&argv).env(MANTLE_BIN_ENV, &mantle_bin).status().map_err(|err| {
        RunError::Internal(format!(
            "mantle workflow run: failed to invoke `{LATTICE_BIN}` (ensure `lattice` is installed on PATH): {err}"
        ))
    })?;

    if status.success() {
        return Ok(());
    }
    let code = status.code().and_then(|c| u8::try_from(c).ok()).filter(|c| *c > 0).unwrap_or(1);
    Err(RunError::Reported(code))
}

fn run_project_checks(
    file: &Path,
    explicit_name: Option<&str>,
    output: Option<&Path>,
    json: bool,
) -> Result<(), RunError> {
    validate_workflow_path(file, "Nickel input file")?;
    if let Some(name) = explicit_name {
        validate_workflow_name(name)?;
    }
    if let Some(out) = output {
        validate_workflow_path(out, "output path")?;
    }

    let cwd = current_dir_or_error()?;
    if file.is_relative() {
        verify_no_symlink_escape(&cwd, file, "Nickel input file")?;
    }

    let evaluated = evaluate_nickel_file_to_value(file)?;
    let workflow_name = resolve_projected_workflow_name(explicit_name, &evaluated, file)?;
    let dag = project_checks_from_value(&evaluated, &workflow_name)?;

    if let Some(output_path) = output {
        let is_nickel = has_extension_ignore_ascii_case(output_path, "ncl");
        let (rendered, format_label) = if is_nickel {
            (dag.to_lattice_workflow_nickel(), "nickel")
        } else {
            let wf_json = serde_json::to_string_pretty(&dag.to_lattice_workflow_json()).map_err(|err| {
                RunError::Internal(format!("mantle workflow project-checks: serializing JSON: {err}"))
            })?;
            (format!("{wf_json}\n"), "json")
        };

        write_output_atomically(&cwd, output_path, &rendered)?;

        if json {
            let summary = serde_json::json!({
                "schema": WORKFLOW_PROJECT_SCHEMA,
                "workflow_name": dag.workflow_name,
                "format": format_label,
                "output": output_path.display().to_string(),
                "node_count": dag.nodes.len(),
                "edge_count": dag.port_edges.len(),
                "wave_count": dag.wave_count,
            });
            let text = serde_json::to_string_pretty(&summary).map_err(|err| {
                RunError::Internal(format!("mantle workflow project-checks: serializing summary: {err}"))
            })?;
            println!("{text}");
        } else {
            println!(
                "projected Lattice workflow '{}' ({} node(s), {} edge(s), {} wave(s)) as {} to {}",
                dag.workflow_name,
                dag.nodes.len(),
                dag.port_edges.len(),
                dag.wave_count,
                format_label,
                output_path.display(),
            );
        }
        return Ok(());
    }

    let payload = build_project_checks_stdout_payload(&dag, json);
    let rendered = serde_json::to_string_pretty(&payload)
        .map_err(|err| RunError::Internal(format!("mantle workflow project-checks: serializing JSON: {err}")))?;
    println!("{rendered}");
    Ok(())
}

/// Build the stdout JSON payload for `mantle workflow project-checks` (when `--output` is omitted).
///
/// Emits the canonical `mantle.workflow-project.v1` envelope when `--json` is requested, and the
/// raw Lattice workflow JSON document otherwise.
pub fn build_project_checks_stdout_payload(dag: &ProjectedLatticeDag, json: bool) -> Value {
    let workflow = dag.to_lattice_workflow_json();
    if !json {
        return workflow;
    }
    serde_json::json!({
        "schema": WORKFLOW_PROJECT_SCHEMA,
        "workflow_name": dag.workflow_name,
        "format": "json",
        "output": Value::Null,
        "node_count": dag.nodes.len(),
        "edge_count": dag.port_edges.len(),
        "wave_count": dag.wave_count,
        "workflow": workflow,
    })
}

// ---------------------------------------------------------------------------
// Pure-core validation, discovery, argv construction, and DAG projection
// ---------------------------------------------------------------------------

/// Reject empty, oversized, control/NUL-bearing, flag-injecting, or traversal selectors.
pub fn validate_workflow_selector(selector: &str) -> Result<(), RunError> {
    if selector.trim().is_empty() {
        return Err(RunError::Eval("workflow selector must not be empty".to_string()));
    }
    if selector.len() > MAX_SELECTOR_BYTES {
        return Err(RunError::Eval(format!("workflow selector exceeds {MAX_SELECTOR_BYTES} bytes")));
    }
    if selector.starts_with('-') {
        return Err(RunError::Eval(format!(
            "workflow selector '{selector}' must not start with '-' (flag injection rejected)"
        )));
    }
    if selector.contains('\0') || selector.chars().any(char::is_control) {
        return Err(RunError::Eval("workflow selector must not contain NUL or control characters".to_string()));
    }
    if Path::new(selector).components().any(|comp| matches!(comp, Component::ParentDir)) {
        return Err(RunError::Eval(format!("workflow selector '{selector}' must not contain '..' path traversal")));
    }
    Ok(())
}

/// Validate a logical Lattice workflow name (no flag prefix, path separators, NUL, control
/// chars, or punctuation-only degenerate IDs).
pub fn validate_workflow_name(name: &str) -> Result<(), RunError> {
    if name.trim().is_empty() {
        return Err(RunError::Eval("workflow name must not be empty".to_string()));
    }
    if name.len() > MAX_TASK_NAME_BYTES {
        return Err(RunError::Eval(format!("workflow name '{name}' exceeds {MAX_TASK_NAME_BYTES} bytes")));
    }
    if name.starts_with('-') {
        return Err(RunError::Eval(format!("workflow name '{name}' must not start with '-'")));
    }
    if name.contains('\0') || name.chars().any(char::is_control) {
        return Err(RunError::Eval("workflow name must not contain NUL or control characters".to_string()));
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.chars().any(char::is_whitespace) {
        return Err(RunError::Eval(format!(
            "workflow name '{name}' contains disallowed path or whitespace characters"
        )));
    }
    if !name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')) {
        return Err(RunError::Eval(format!(
            "workflow name '{name}' must contain only ASCII letters, digits, '-', '_', or '.'"
        )));
    }
    if !name.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        return Err(RunError::Eval(format!("workflow name '{name}' must contain at least one ASCII letter or digit")));
    }
    Ok(())
}

/// Validate a filesystem path supplied via CLI flags (no NUL, control chars, traversal, or flag
/// prefix).
pub fn validate_workflow_path(path: &Path, label: &str) -> Result<(), RunError> {
    let raw = path.to_str().ok_or_else(|| RunError::Eval(format!("{label} must be valid UTF-8")))?;
    if raw.trim().is_empty() {
        return Err(RunError::Eval(format!("{label} must not be empty")));
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(RunError::Eval(format!("{label} exceeds {MAX_PATH_BYTES} bytes")));
    }
    if raw.starts_with('-') {
        return Err(RunError::Eval(format!("{label} '{raw}' must not start with '-' (flag injection rejected)")));
    }
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err(RunError::Eval(format!("{label} must not contain NUL or control characters")));
    }
    if path.components().any(|comp| matches!(comp, Component::ParentDir)) {
        return Err(RunError::Eval(format!("{label} '{raw}' must not contain '..' path traversal")));
    }
    Ok(())
}

fn has_extension_ignore_ascii_case(path: &Path, expected: &str) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn strip_suffix_ignore_ascii_case<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    if value.len() < suffix.len() {
        return None;
    }
    let split = value.len() - suffix.len();
    if !value.is_char_boundary(split) {
        return None;
    }
    value[split..].eq_ignore_ascii_case(suffix).then_some(&value[..split])
}

/// Verify that every existing component of a relative path under `root` contains zero symlinks
/// and stays canonically confined within `root`.
fn verify_no_symlink_escape(root: &Path, rel_path: &Path, label: &str) -> Result<(), RunError> {
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|err| RunError::Internal(format!("canonicalizing root '{}': {err}", root.display())))?;
    let mut cursor = root.to_path_buf();
    for component in rel_path.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(segment) => {
                cursor.push(segment);
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(RunError::Eval(format!(
                                "{label} '{}' traverses a symlink at '{}'",
                                rel_path.display(),
                                cursor.display()
                            )));
                        }
                        let canonical_cursor = std::fs::canonicalize(&cursor).map_err(|err| {
                            RunError::Internal(format!("canonicalizing '{}': {err}", cursor.display()))
                        })?;
                        if !canonical_cursor.starts_with(&canonical_root) {
                            return Err(RunError::Eval(format!(
                                "{label} '{}' escapes workspace root '{}'",
                                rel_path.display(),
                                root.display()
                            )));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(RunError::Internal(format!("inspecting '{}': {err}", cursor.display())));
                    }
                }
            }
            Component::ParentDir => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' must not contain '..' path traversal",
                    rel_path.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(RunError::Eval(format!(
                    "{label} '{}' expected a relative path under '{}'",
                    rel_path.display(),
                    root.display()
                )));
            }
        }
    }
    Ok(())
}

/// Reject symlinks on `--output` (and parent traversal outside `cwd` for relative paths), then
/// write atomically via a temporary file in the destination parent directory + atomic rename.
fn write_output_atomically(cwd: &Path, output_path: &Path, content: &str) -> Result<(), RunError> {
    validate_workflow_path(output_path, "output path")?;
    let is_relative = output_path.is_relative();
    if is_relative {
        verify_no_symlink_escape(cwd, output_path, "output path")?;
    }
    let resolved_output = if is_relative {
        cwd.join(output_path)
    } else {
        output_path.to_path_buf()
    };
    let file_name = resolved_output
        .file_name()
        .ok_or_else(|| RunError::Eval(format!("output path '{}' must name a file", output_path.display())))?;

    match std::fs::symlink_metadata(&resolved_output) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RunError::Eval(format!("output path '{}' must not be a symlink", output_path.display())));
            }
            if meta.is_dir() {
                return Err(RunError::Eval(format!(
                    "output path '{}' is a directory, expected a file path",
                    output_path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting output path '{}': {err}", output_path.display())));
        }
    }

    let parent_dir = match resolved_output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => cwd.to_path_buf(),
    };

    if !is_relative {
        match std::fs::symlink_metadata(&parent_dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RunError::Eval(format!(
                    "output parent directory '{}' must not be a symlink",
                    parent_dir.display()
                )));
            }
            Ok(_) | Err(_) => {}
        }
    }

    std::fs::create_dir_all(&parent_dir).map_err(|err| {
        RunError::Internal(format!("mantle workflow project-checks: creating {}: {err}", parent_dir.display()))
    })?;

    let canonical_parent = std::fs::canonicalize(&parent_dir).map_err(|err| {
        RunError::Internal(format!("mantle workflow project-checks: canonicalizing {}: {err}", parent_dir.display()))
    })?;
    if is_relative {
        let canonical_cwd = std::fs::canonicalize(cwd)
            .map_err(|err| RunError::Internal(format!("canonicalizing workspace root {}: {err}", cwd.display())))?;
        if !canonical_parent.starts_with(&canonical_cwd) {
            return Err(RunError::Eval(format!(
                "output path '{}' resolves outside workspace root '{}'",
                output_path.display(),
                cwd.display()
            )));
        }
    }

    let final_target = canonical_parent.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&final_target)
        && meta.file_type().is_symlink()
    {
        return Err(RunError::Eval(format!("output path '{}' must not be a symlink", output_path.display())));
    }

    let mut temp_file = tempfile::NamedTempFile::new_in(&canonical_parent).map_err(|err| {
        RunError::Internal(format!(
            "mantle workflow project-checks: creating temp file in {}: {err}",
            canonical_parent.display()
        ))
    })?;
    temp_file.write_all(content.as_bytes()).map_err(|err| {
        RunError::Internal(format!("mantle workflow project-checks: writing {}: {err}", output_path.display()))
    })?;
    temp_file.flush().map_err(|err| {
        RunError::Internal(format!("mantle workflow project-checks: flushing {}: {err}", output_path.display()))
    })?;
    temp_file.persist(&final_target).map_err(|err| {
        RunError::Internal(format!(
            "mantle workflow project-checks: atomically persisting {}: {}",
            output_path.display(),
            err.error
        ))
    })?;
    Ok(())
}

/// Deterministically discover Lattice Nickel workflows under `root`.
///
/// Scans `workflows/*.ncl`, `evals/workflows/*.ncl`, and `*.workflow.ncl`, rejecting symlinks that
/// escape or masquerade as workflow files/directories.
pub fn discover_workflows(root: &Path) -> Result<Vec<DiscoveredWorkflow>, RunError> {
    let root_meta = std::fs::symlink_metadata(root).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RunError::Internal(format!("workflow discovery root does not exist: {}", root.display()))
        } else {
            RunError::Internal(format!("inspecting workflow discovery root {}: {err}", root.display()))
        }
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(RunError::Eval(format!("workflow discovery root must not be a symlink: {}", root.display())));
    }
    if !root_meta.is_dir() {
        return Err(RunError::Internal(format!("workflow discovery root is not a directory: {}", root.display())));
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|err| {
        RunError::Internal(format!("canonicalizing workflow discovery root {}: {err}", root.display()))
    })?;

    let mut discovered = Vec::new();
    scan_workflow_dir(
        root,
        &canonical_root,
        &["workflows"],
        "workflows",
        WorkflowSourceGroup::Workflows,
        false,
        &mut discovered,
    )?;
    scan_workflow_dir(
        root,
        &canonical_root,
        &["evals", "workflows"],
        "evals/workflows",
        WorkflowSourceGroup::EvalsWorkflows,
        false,
        &mut discovered,
    )?;
    scan_workflow_dir(root, &canonical_root, &[], "", WorkflowSourceGroup::RootPattern, true, &mut discovered)?;

    discovered.sort_by(|left, right| left.name.cmp(&right.name).then_with(|| left.path.cmp(&right.path)));
    Ok(discovered)
}

fn scan_workflow_dir(
    root: &Path,
    canonical_root: &Path,
    subdir_segments: &[&str],
    rel_prefix: &str,
    group: WorkflowSourceGroup,
    require_workflow_suffix: bool,
    out: &mut Vec<DiscoveredWorkflow>,
) -> Result<(), RunError> {
    let mut dir = root.to_path_buf();
    for segment in subdir_segments {
        dir.push(segment);
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(RunError::Eval(format!(
                        "workflow discovery directory '{}' must not be a symlink",
                        dir.display()
                    )));
                }
                if !meta.is_dir() {
                    return Ok(());
                }
                let canonical_dir = std::fs::canonicalize(&dir).map_err(|err| {
                    RunError::Internal(format!("canonicalizing workflow directory {}: {err}", dir.display()))
                })?;
                if !canonical_dir.starts_with(canonical_root) {
                    return Err(RunError::Eval(format!(
                        "workflow discovery directory '{}' escapes root '{}'",
                        dir.display(),
                        root.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(RunError::Internal(format!("inspecting workflow directory {}: {err}", dir.display())));
            }
        }
    }

    let entries = std::fs::read_dir(&dir)
        .map_err(|err| RunError::Internal(format!("reading workflow directory {}: {err}", dir.display())))?;

    let mut file_names = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|err| RunError::Internal(format!("iterating workflow directory {}: {err}", dir.display())))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let matches = if require_workflow_suffix {
            strip_suffix_ignore_ascii_case(&name, ".workflow.ncl").is_some_and(|stem| !stem.is_empty())
        } else {
            strip_suffix_ignore_ascii_case(&name, ".ncl").is_some_and(|stem| !stem.is_empty())
        };
        if !matches {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|err| RunError::Internal(format!("inspecting entry in {}: {err}", dir.display())))?;
        if file_type.is_symlink() {
            return Err(RunError::Eval(format!(
                "discovered workflow file '{}' must not be a symlink",
                entry.path().display()
            )));
        }
        if !file_type.is_file() {
            continue;
        }
        file_names.push(name);
    }
    file_names.sort();

    for file_name in file_names {
        if out.len() >= MAX_DISCOVERED_WORKFLOWS {
            return Err(RunError::Internal(format!(
                "workflow discovery exceeded limit of {MAX_DISCOVERED_WORKFLOWS} files"
            )));
        }
        let full_path = dir.join(&file_name);
        let canonical_file = std::fs::canonicalize(&full_path).map_err(|err| {
            RunError::Internal(format!("canonicalizing workflow file {}: {err}", full_path.display()))
        })?;
        if !canonical_file.starts_with(canonical_root) {
            return Err(RunError::Eval(format!(
                "discovered workflow file '{}' escapes root '{}'",
                full_path.display(),
                root.display()
            )));
        }
        let rel_path = if rel_prefix.is_empty() {
            file_name.clone()
        } else {
            format!("{rel_prefix}/{file_name}")
        };
        let fallback_name = workflow_stem(&file_name);
        let content = read_bounded_utf8(&full_path, MAX_METADATA_READ_BYTES)?;
        let bytes_read = content.len();
        let (name, description) = match evaluate_nickel_source_with_parent(&content, &full_path) {
            Ok(evaluated) => extract_metadata_from_evaluated_value(&evaluated, &fallback_name),
            Err(_) => (sanitize_single_line(&fallback_name), String::new()),
        };
        out.push(DiscoveredWorkflow {
            name,
            path: rel_path,
            source: group,
            description,
            bytes_read,
        });
    }
    Ok(())
}

fn workflow_stem(file_name: &str) -> String {
    strip_suffix_ignore_ascii_case(file_name, ".workflow.ncl")
        .or_else(|| strip_suffix_ignore_ascii_case(file_name, ".ncl"))
        .or_else(|| strip_suffix_ignore_ascii_case(file_name, ".json"))
        .unwrap_or(file_name)
        .to_string()
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Result<String, RunError> {
    let file = File::open(path).map_err(|err| RunError::Internal(format!("opening {}: {err}", path.display())))?;
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading {}: {err}", path.display())))?;
    if bytes.len() > max_bytes {
        return Err(RunError::Eval(format!(
            "file {} exceeds maximum bounded read size of {max_bytes} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|err| RunError::Eval(format!("file {} is not valid UTF-8: {err}", path.display())))
}

/// Extract `(name, description)` safely from a Lattice Nickel workflow source via real Nickel
/// evaluation, falling back to `fallback_name` ONLY for preview display if evaluation fails.
pub fn extract_workflow_metadata(source: &str, fallback_name: &str) -> (String, String) {
    let mut import_paths = Vec::new();
    if let Ok(stdlib_dir) = crunch_eval::stdlib::stdlib_import_path() {
        import_paths.push(stdlib_dir.into_os_string());
    }
    if let Ok(json_text) = crunch_eval::evaluate_str_to_json(source, &import_paths)
        && json_text.len() <= MAX_EVALUATED_JSON_BYTES
        && let Ok(val) = serde_json::from_str::<Value>(&json_text)
    {
        return extract_metadata_from_evaluated_value(&val, fallback_name);
    }
    (sanitize_single_line(fallback_name), String::new())
}

fn extract_metadata_from_evaluated_value(val: &Value, fallback_name: &str) -> (String, String) {
    let meta = val.get("meta");
    let raw_name = meta
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(fallback_name);
    let raw_description = meta.and_then(|m| m.get("description")).and_then(Value::as_str).unwrap_or_default();
    (sanitize_single_line(raw_name), sanitize_single_line(raw_description))
}

fn sanitize_single_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_workflow_list_table(root: &Path, workflows: &[DiscoveredWorkflow]) -> String {
    if workflows.is_empty() {
        return format!("No Lattice workflows discovered under {}.\n", root.display());
    }
    let name_width = workflows.iter().map(|item| item.name.chars().count()).max().unwrap_or(4).max(4);
    let path_width = workflows.iter().map(|item| item.path.chars().count()).max().unwrap_or(4).max(4);

    let mut out = format!("{:<name_width$}  {:<path_width$}  DESCRIPTION\n", "NAME", "PATH");
    for item in workflows {
        let desc = truncate_display(&item.description, 88);
        out.push_str(&format!("{:<name_width$}  {:<path_width$}  {desc}\n", item.name, item.path));
    }
    out
}

fn truncate_display(value: &str, max_chars: usize) -> String {
    let count = value.chars().count();
    if count <= max_chars {
        return value.to_string();
    }
    let prefix: String = value.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{prefix}...")
}

fn resolve_workflow_file_target(root: &Path, selector: &str) -> Result<PathBuf, RunError> {
    validate_workflow_selector(selector)?;
    let discovered = discover_workflows(root)?;
    let matches: Vec<&DiscoveredWorkflow> = discovered.iter().filter(|wf| wf.name == selector).collect();
    if matches.len() > 1 {
        let paths = matches.iter().map(|wf| wf.path.as_str()).collect::<Vec<_>>().join(", ");
        return Err(RunError::Eval(format!("workflow name '{selector}' is ambiguous across multiple files: {paths}")));
    }
    if let Some(found) = matches.first() {
        validate_workflow_name(&found.name)?;
        verify_no_symlink_escape(root, Path::new(&found.path), "workflow file")?;
        return Ok(root.join(&found.path));
    }

    if let Some(resolved) = resolve_existing_workflow_path(root, selector)? {
        return Ok(resolved);
    }
    Err(RunError::Eval(format!(
        "workflow '{selector}' was not found by discovered name or file path under {}",
        root.display()
    )))
}

fn resolve_existing_workflow_path(root: &Path, selector: &str) -> Result<Option<PathBuf>, RunError> {
    let candidate = Path::new(selector);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        verify_no_symlink_escape(root, candidate, "workflow file")?;
        root.join(candidate)
    };
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RunError::Eval(format!("workflow file '{}' must not be a symlink", resolved.display())));
            }
            if !meta.is_file() {
                return Ok(None);
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Internal(format!("inspecting workflow file '{}': {err}", resolved.display())));
        }
    }
    validate_workflow_path(&resolved, "workflow file")?;
    Ok(Some(resolved))
}

fn resolve_verified_workflow_name_from_file(path: &Path) -> Result<String, RunError> {
    let evaluated = if has_extension_ignore_ascii_case(path, "json") {
        let text = read_bounded_utf8(path, MAX_EVALUATED_JSON_BYTES)?;
        serde_json::from_str::<Value>(&text)
            .map_err(|err| RunError::Eval(format!("parsing workflow JSON {}: {err}", path.display())))?
    } else {
        evaluate_nickel_file_to_value(path)?
    };
    let name = evaluated
        .get("meta")
        .and_then(|meta| meta.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            RunError::Eval(format!(
                "workflow file '{}' must evaluate to a record with a non-empty string `meta.name`",
                path.display()
            ))
        })?;
    validate_workflow_name(name)?;
    Ok(name.to_string())
}

fn try_resolve_local_workflow(root: &Path, selector: &str) -> Result<Option<(PathBuf, String)>, RunError> {
    validate_workflow_selector(selector)?;
    let discovered = discover_workflows(root)?;
    let matches: Vec<&DiscoveredWorkflow> = discovered.iter().filter(|wf| wf.name == selector).collect();
    if matches.len() > 1 {
        let paths = matches.iter().map(|wf| wf.path.as_str()).collect::<Vec<_>>().join(", ");
        return Err(RunError::Eval(format!("workflow name '{selector}' is ambiguous across multiple files: {paths}")));
    }
    if let Some(found) = matches.first() {
        let resolved = root.join(&found.path);
        verify_no_symlink_escape(root, Path::new(&found.path), "workflow file")?;
        let verified_name = resolve_verified_workflow_name_from_file(&resolved)?;
        if verified_name != selector {
            return Err(RunError::Eval(format!(
                "workflow '{}' resolved to '{}' whose evaluated meta.name is '{}'",
                selector,
                resolved.display(),
                verified_name
            )));
        }
        return Ok(Some((resolved, verified_name)));
    }

    let Some(resolved) = resolve_existing_workflow_path(root, selector)? else {
        return Ok(None);
    };
    let verified_name = resolve_verified_workflow_name_from_file(&resolved)?;
    Ok(Some((resolved, verified_name)))
}

/// Build exact verified argv for `lattice import --check -- <file>`.
pub fn build_lattice_import_check_args(path: &Path, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(7);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("import"));
    argv.push(OsString::from("--check"));
    argv.push(OsString::from("--"));
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice lint [--strict] [--json] -- <file>`.
pub fn build_lattice_lint_args(path: &Path, strict: bool, json: bool, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(8);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("lint"));
    if strict {
        argv.push(OsString::from("--strict"));
    }
    if json {
        argv.push(OsString::from("--json"));
    }
    argv.push(OsString::from("--"));
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice import -- <file>`.
pub fn build_lattice_import_args(path: &Path, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(6);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("import"));
    argv.push(OsString::from("--"));
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice run`, including `--env MANTLE_BIN=...` and `--`.
pub fn build_lattice_run_args(
    workflow_name: &str,
    allow_local_effects: bool,
    progress: WorkflowProgressArg,
    json: bool,
    mantle_bin: Option<&Path>,
    data_dir: Option<&Path>,
) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(13);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("run"));
    argv.push(OsString::from("--output"));
    argv.push(OsString::from(if json { "json" } else { "text" }));
    argv.push(OsString::from("--progress"));
    argv.push(OsString::from(match progress {
        WorkflowProgressArg::None => "none",
        WorkflowProgressArg::Text => "text",
        WorkflowProgressArg::Jsonl => "jsonl",
    }));
    if allow_local_effects {
        argv.push(OsString::from("--allow-local-effects"));
    }
    if let Some(bin) = mantle_bin {
        let mut binding = OsString::from(format!("{MANTLE_BIN_ENV}="));
        binding.push(bin.as_os_str());
        argv.push(OsString::from("--env"));
        argv.push(binding);
    }
    argv.push(OsString::from("--"));
    argv.push(OsString::from(workflow_name));
    argv
}

struct ScopedTempNickelFile {
    path: PathBuf,
    cleanup_dir: Option<tempfile::TempDir>,
}

impl ScopedTempNickelFile {
    fn for_workflow_path(path: &Path) -> Result<Self, RunError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|err| RunError::Eval(format!("workflow file '{}' cannot be inspected: {err}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(RunError::Eval(format!("workflow file '{}' must not be a symlink", path.display())));
        }
        if !meta.is_file() {
            return Err(RunError::Eval(format!("workflow file '{}' is not a regular file", path.display())));
        }
        if !has_extension_ignore_ascii_case(path, "json") {
            validate_workflow_path(path, "workflow file")?;
            return Ok(Self {
                path: path.to_path_buf(),
                cleanup_dir: None,
            });
        }
        let raw_json = read_bounded_utf8(path, MAX_EVALUATED_JSON_BYTES)?;
        let parsed: Value = serde_json::from_str(&raw_json)
            .map_err(|err| RunError::Eval(format!("parsing Lattice workflow JSON {}: {err}", path.display())))?;
        if !parsed.is_object() {
            return Err(RunError::Eval(format!("Lattice workflow JSON {} must be a top-level object", path.display())));
        }
        let nickel_source = render_json_value_as_nickel(&parsed);
        let dir = tempfile::tempdir()
            .map_err(|err| RunError::Internal(format!("creating temporary directory for workflow check: {err}")))?;
        let canonical_dir = std::fs::canonicalize(dir.path()).map_err(|err| {
            RunError::Internal(format!(
                "canonicalizing temporary directory {} for workflow check: {err}",
                dir.path().display()
            ))
        })?;
        let temp_ncl = canonical_dir.join("projected-workflow.ncl");
        validate_workflow_path(&temp_ncl, "temporary Lattice workflow file")?;
        std::fs::write(&temp_ncl, nickel_source).map_err(|err| {
            RunError::Internal(format!("writing temporary Lattice Nickel file {}: {err}", temp_ncl.display()))
        })?;
        Ok(Self {
            path: temp_ncl,
            cleanup_dir: Some(dir),
        })
    }

    fn path(&self) -> &Path {
        let _ = &self.cleanup_dir;
        &self.path
    }
}

/// Fail-closed parser for `lattice lint --strict --json` output.
///
/// Requires exit code 0, valid JSON, `"passed": true`, and `"fatal_count": 0`.
fn parse_lattice_lint_output(exit_success: bool, stdout: &str, stderr: &str) -> (bool, Option<Value>, String) {
    let trimmed_stdout = stdout.trim();
    let trimmed_stderr = stderr.trim();
    if trimmed_stdout.is_empty() {
        let diag = if trimmed_stderr.is_empty() {
            "lattice lint produced empty stdout instead of lattice.lint.v1 JSON".to_string()
        } else {
            trimmed_stderr.to_string()
        };
        return (false, None, diag);
    }
    match serde_json::from_str::<Value>(trimmed_stdout) {
        Ok(report) => {
            let passed_flag = report.get("passed").and_then(Value::as_bool);
            let fatal_count = report.get("fatal_count").and_then(Value::as_u64);
            let report_ok = passed_flag == Some(true) && fatal_count == Some(0);
            let lint_ok = exit_success && report_ok;
            let diag = if !lint_ok && trimmed_stderr.is_empty() && (passed_flag.is_none() || fatal_count.is_none()) {
                "lattice lint JSON output is missing required `passed` boolean or `fatal_count` integer".to_string()
            } else {
                trimmed_stderr.to_string()
            };
            (lint_ok, Some(report), diag)
        }
        Err(err) => {
            let parse_note = format!("lattice lint emitted invalid JSON: {err}");
            let diag = if trimmed_stderr.is_empty() {
                parse_note
            } else {
                format!("{trimmed_stderr}; {parse_note}")
            };
            (false, None, diag)
        }
    }
}

fn execute_lattice_check(
    resolved_path: &Path,
    selector: &str,
    lattice_bin: &str,
    data_dir: Option<&Path>,
) -> Result<CheckExecutionOutcome, RunError> {
    let materialized = ScopedTempNickelFile::for_workflow_path(resolved_path)?;
    let check_argv = build_lattice_import_check_args(materialized.path(), data_dir);
    let check_output = Command::new(lattice_bin).args(&check_argv).output().map_err(|err| {
        RunError::Internal(format!(
            "mantle workflow check: failed to invoke `{lattice_bin}` (ensure `lattice` is installed on PATH): {err}"
        ))
    })?;

    let import_check_ok = check_output.status.success();
    let import_check_summary = String::from_utf8_lossy(&check_output.stdout).trim().to_string();
    let import_check_stderr = String::from_utf8_lossy(&check_output.stderr).trim().to_string();

    let lint_argv = build_lattice_lint_args(materialized.path(), true, true, data_dir);
    let lint_output = Command::new(lattice_bin).args(&lint_argv).output().map_err(|err| {
        RunError::Internal(format!("mantle workflow check: failed to invoke `{lattice_bin} lint`: {err}"))
    })?;
    let lint_stdout = String::from_utf8_lossy(&lint_output.stdout);
    let lint_stderr_raw = String::from_utf8_lossy(&lint_output.stderr);
    let (lint_ok, lint_report, lint_stderr) =
        parse_lattice_lint_output(lint_output.status.success(), &lint_stdout, &lint_stderr_raw);

    Ok(CheckExecutionOutcome {
        workflow: selector.to_string(),
        resolved_path: resolved_path.display().to_string(),
        passed: import_check_ok && lint_ok,
        import_check_ok,
        import_check_summary,
        import_check_stderr,
        lint_ok,
        lint_report,
        lint_stderr,
    })
}

fn import_workflow_into_lattice(
    resolved_path: &Path,
    lattice_bin: &str,
    mantle_bin: &Path,
    data_dir: Option<&Path>,
) -> Result<(), RunError> {
    let materialized = ScopedTempNickelFile::for_workflow_path(resolved_path)?;
    let argv = build_lattice_import_args(materialized.path(), data_dir);
    let output = Command::new(lattice_bin).args(&argv).env(MANTLE_BIN_ENV, mantle_bin).output().map_err(|err| {
        RunError::Internal(format!("mantle workflow run: failed to invoke `{lattice_bin} import`: {err}"))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(RunError::Eval(format!(
            "lattice import failed for {}: {}",
            resolved_path.display(),
            first_non_empty(&stderr, &stdout)
        )));
    }
    Ok(())
}

fn first_non_empty<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    if !primary.is_empty() { primary } else { fallback }
}

fn evaluate_nickel_file_to_value(file: &Path) -> Result<Value, RunError> {
    let meta = std::fs::symlink_metadata(file).map_err(|err| {
        RunError::Eval(format!("Nickel input file does not exist or cannot be inspected ({}): {err}", file.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(RunError::Eval(format!("Nickel input file must not be a symlink: {}", file.display())));
    }
    if !meta.is_file() {
        return Err(RunError::Eval(format!(
            "Nickel input file does not exist or is not a regular file: {}",
            file.display()
        )));
    }
    let source = read_bounded_utf8(file, MAX_NICKEL_SOURCE_BYTES)?;
    evaluate_nickel_source_with_parent(&source, file)
}

fn evaluate_nickel_source_with_parent(source: &str, file: &Path) -> Result<Value, RunError> {
    if source.trim().is_empty() {
        return Err(RunError::Eval(format!("Nickel source file {} is empty", file.display())));
    }
    let mut import_paths = Vec::new();
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        import_paths.push(parent.as_os_str().to_os_string());
    }
    if let Ok(stdlib_dir) = crunch_eval::stdlib::stdlib_import_path() {
        import_paths.push(stdlib_dir.into_os_string());
    }
    let source_name = file.display().to_string();
    let json_text = crunch_eval::evaluate_source_to_json(source, &import_paths, &source_name)
        .map_err(|err| RunError::Eval(format!("evaluating {}: {err}", file.display())))?;
    if json_text.len() > MAX_EVALUATED_JSON_BYTES {
        return Err(RunError::Eval(format!(
            "evaluated Nickel JSON from {} ({} bytes) exceeds maximum of {MAX_EVALUATED_JSON_BYTES} bytes",
            file.display(),
            json_text.len()
        )));
    }
    serde_json::from_str(&json_text)
        .map_err(|err| RunError::Eval(format!("parsing evaluated Nickel JSON from {}: {err}", file.display())))
}

fn resolve_projected_workflow_name(
    explicit_name: Option<&str>,
    evaluated: &Value,
    file: &Path,
) -> Result<String, RunError> {
    if let Some(name) = explicit_name {
        validate_workflow_name(name)?;
        return Ok(name.to_string());
    }
    if let Some(declared_name) = evaluated.get("name").and_then(Value::as_str)
        && validate_workflow_name(declared_name).is_ok()
    {
        return derive_checks_workflow_name(declared_name);
    }
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("mantle");
    let raw_base = if matches!(stem, "mantle" | "crunch") {
        let dir_for_name = match file.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::canonicalize(dir_for_name)
            .ok()
            .or_else(|| Some(dir_for_name.to_path_buf()))
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .unwrap_or_else(|| "mantle".to_string())
    } else {
        stem.to_string()
    };
    derive_checks_workflow_name(&raw_base)
}

fn derive_checks_workflow_name(raw_base: &str) -> Result<String, RunError> {
    let mut sanitized: String = raw_base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "-");
    }
    let trimmed = sanitized.trim_start_matches(['-', '.']);
    let capped = if trimmed.len() > MAX_DERIVED_BASE_BYTES {
        &trimmed[..MAX_DERIVED_BASE_BYTES]
    } else {
        trimmed
    };
    let clean_base = capped.trim_end_matches(['-', '.']);
    let base = if clean_base.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        clean_base
    } else {
        "mantle"
    };
    let final_name = format!("{base}{CHECKS_SUFFIX}");
    validate_workflow_name(&final_name)?;
    Ok(final_name)
}

/// Pure-core projection from an evaluated Nickel JSON record (`checks` / `runs`)
/// into a validated, acyclic, topologically laid-out Lattice DAG.
pub fn project_checks_from_value(root: &Value, workflow_name: &str) -> Result<ProjectedLatticeDag, RunError> {
    validate_workflow_name(workflow_name)?;
    let root_obj = root
        .as_object()
        .ok_or_else(|| RunError::Eval("Nickel input must evaluate to a top-level record".to_string()))?;

    let mut specs = BTreeMap::<String, ParsedCheckSpec>::new();
    for section_key in ["checks", "runs"] {
        let Some(section_val) = root_obj.get(section_key) else {
            continue;
        };
        let section_obj = section_val.as_object().ok_or_else(|| {
            RunError::Eval(format!(
                "Nickel field `{section_key}` must be a record mapping task names to check declarations"
            ))
        })?;
        for (task_name, task_val) in section_obj {
            validate_task_id(task_name)?;
            if specs.len() >= MAX_PROJECTED_TASKS {
                return Err(RunError::Eval(format!(
                    "colocated checks/runs count exceeds maximum of {MAX_PROJECTED_TASKS}"
                )));
            }
            if specs.contains_key(task_name) {
                return Err(RunError::Eval(format!(
                    "duplicate task id '{task_name}' declared across both `checks` and `runs`"
                )));
            }
            let parsed = parse_check_spec(task_name, task_val)?;
            specs.insert(task_name.clone(), parsed);
        }
    }

    if specs.is_empty() {
        return Err(RunError::Eval("no colocated `checks` or `runs` declarations found in Nickel input".to_string()));
    }

    // Fail closed on any unknown `depends_on` target before graph scheduling.
    for (task_name, spec) in &specs {
        for dep in &spec.depends_on {
            if !specs.contains_key(dep) {
                return Err(RunError::Eval(format!("task '{task_name}' depends_on unknown target '{dep}'")));
            }
        }
    }

    // Deterministic Kahn topological wave sort for acyclicity and layout.
    let mut indegree = BTreeMap::<String, usize>::new();
    let mut dependents = BTreeMap::<String, Vec<String>>::new();
    for (task_name, spec) in &specs {
        indegree.insert(task_name.clone(), spec.depends_on.len());
        dependents.entry(task_name.clone()).or_default();
        for dep in &spec.depends_on {
            dependents.entry(dep.clone()).or_default().push(task_name.clone());
        }
    }
    for children in dependents.values_mut() {
        children.sort();
    }

    let mut current_wave: Vec<String> =
        indegree.iter().filter_map(|(name, deg)| (*deg == 0).then_some(name.clone())).collect();
    current_wave.sort();

    let mut ordered_with_coords: Vec<(String, usize, usize)> = Vec::with_capacity(specs.len());
    let mut wave_depth = 0_usize;
    while !current_wave.is_empty() {
        let mut next_wave_set = BTreeSet::<String>::new();
        for (lane_index, node_name) in current_wave.iter().enumerate() {
            ordered_with_coords.push((node_name.clone(), wave_depth, lane_index));
            if let Some(children) = dependents.get(node_name) {
                for child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            next_wave_set.insert(child.clone());
                        }
                    }
                }
            }
        }
        current_wave = next_wave_set.into_iter().collect();
        wave_depth += 1;
    }

    if ordered_with_coords.len() != specs.len() {
        let cyclic: Vec<String> = indegree.into_iter().filter_map(|(name, deg)| (deg > 0).then_some(name)).collect();
        return Err(RunError::Eval(format!("cycle detected in checks DAG involving: {}", cyclic.join(", "))));
    }

    let mut nodes = Vec::with_capacity(ordered_with_coords.len());
    let mut name_to_index = BTreeMap::<String, usize>::new();
    for (idx, (task_name, depth, lane)) in ordered_with_coords.into_iter().enumerate() {
        let spec = specs
            .get(&task_name)
            .ok_or_else(|| RunError::Internal("projected task disappeared during topological build".to_string()))?;
        let node_id =
            u64::try_from(idx).map_err(|_| RunError::Internal("projected node id overflowed u64".to_string()))?;
        let base_port = node_id
            .checked_mul(4)
            .ok_or_else(|| RunError::Internal("projected port id overflowed u64".to_string()))?;
        let shell_command = format_shell_command(&spec.command_argv);
        if shell_command.len() >= MAX_SHELL_COMMAND_BYTES {
            return Err(RunError::Eval(format!(
                "task '{task_name}' projected shell command ({} bytes) exceeds limit of {} bytes",
                shell_command.len(),
                MAX_SHELL_COMMAND_BYTES - 1
            )));
        }
        name_to_index.insert(task_name.clone(), idx);
        nodes.push(ProjectedCheckNode {
            node_id,
            name: task_name,
            description: spec.description.clone(),
            command_argv: spec.command_argv.clone(),
            shell_command,
            depends_on: spec.depends_on.clone(),
            timeout_secs: spec.timeout_secs,
            wave_depth: depth,
            lane_index: lane,
            stdin_port_id: base_port,
            stdout_port_id: base_port + 1,
            stderr_port_id: base_port + 2,
            exit_port_id: base_port + 3,
        });
    }

    let mut port_edges = Vec::new();
    for node in &nodes {
        for dep in &node.depends_on {
            let dep_idx = *name_to_index
                .get(dep)
                .ok_or_else(|| RunError::Internal(format!("missing node index for dependency '{dep}'")))?;
            port_edges.push((nodes[dep_idx].stdout_port_id, node.stdin_port_id));
        }
    }
    port_edges.sort_unstable();

    let description = root_obj
        .get("description")
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
        .map(sanitize_single_line)
        .unwrap_or_else(|| {
            format!("Projected Mantle colocated checks DAG ({} task(s), {} edge(s)).", nodes.len(), port_edges.len())
        });

    Ok(ProjectedLatticeDag {
        workflow_name: workflow_name.to_string(),
        description,
        nodes,
        port_edges,
        wave_count: wave_depth,
    })
}

fn validate_task_id(task_name: &str) -> Result<(), RunError> {
    if task_name.trim().is_empty() {
        return Err(RunError::Eval("check task name must not be empty".to_string()));
    }
    if task_name.len() > MAX_TASK_NAME_BYTES {
        return Err(RunError::Eval(format!("check task name '{task_name}' exceeds {MAX_TASK_NAME_BYTES} bytes")));
    }
    if task_name.starts_with('-') {
        return Err(RunError::Eval(format!("check task name '{task_name}' must not start with '-'")));
    }
    if task_name.contains('\0') || task_name.chars().any(char::is_control) {
        return Err(RunError::Eval("check task name must not contain NUL or control characters".to_string()));
    }
    if !task_name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':')) {
        return Err(RunError::Eval(format!("check task name '{task_name}' contains disallowed characters")));
    }
    if !task_name.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        return Err(RunError::Eval(format!(
            "check task name '{task_name}' must contain at least one ASCII letter or digit"
        )));
    }
    Ok(())
}

fn parse_check_spec(task_name: &str, value: &Value) -> Result<ParsedCheckSpec, RunError> {
    if let Some(arr) = value.as_array() {
        let command_argv = parse_command_argv(task_name, arr)?;
        return Ok(ParsedCheckSpec {
            command_argv,
            depends_on: Vec::new(),
            description: String::new(),
            timeout_secs: DEFAULT_CHECK_TIMEOUT_SECS,
        });
    }
    let Some(obj) = value.as_object() else {
        return Err(RunError::Eval(format!("task '{task_name}' must be a command array or check record")));
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "command" | "depends_on" | "description" | "timeout_secs") {
            return Err(RunError::Eval(format!(
                "task '{task_name}' contains unknown field `{key}` (allowed fields: command, depends_on, description, timeout_secs)"
            )));
        }
    }
    let command_arr = obj
        .get("command")
        .and_then(Value::as_array)
        .ok_or_else(|| RunError::Eval(format!("task '{task_name}' is missing required array field `command`")))?;
    let command_argv = parse_command_argv(task_name, command_arr)?;

    let mut deps_set = BTreeSet::new();
    if let Some(deps_val) = obj.get("depends_on") {
        let deps_arr = deps_val.as_array().ok_or_else(|| {
            RunError::Eval(format!("task '{task_name}' field `depends_on` must be an array of task names"))
        })?;
        if deps_arr.len() > MAX_DEPS_PER_TASK {
            return Err(RunError::Eval(format!(
                "task '{task_name}' exceeds maximum of {MAX_DEPS_PER_TASK} dependencies"
            )));
        }
        for dep in deps_arr {
            let dep_name = dep.as_str().ok_or_else(|| {
                RunError::Eval(format!("task '{task_name}' field `depends_on` entries must be strings"))
            })?;
            validate_task_id(dep_name)?;
            deps_set.insert(dep_name.to_string());
        }
    }

    let description = match obj.get("description") {
        None => String::new(),
        Some(desc_val) => {
            let desc = desc_val
                .as_str()
                .ok_or_else(|| RunError::Eval(format!("task '{task_name}' field `description` must be a string")))?;
            if desc.contains('\0') || desc.chars().any(char::is_control) {
                return Err(RunError::Eval(format!(
                    "task '{task_name}' field `description` must not contain NUL or control characters"
                )));
            }
            desc.to_string()
        }
    };

    let timeout_secs = match obj.get("timeout_secs") {
        None => DEFAULT_CHECK_TIMEOUT_SECS,
        Some(timeout_val) => {
            let secs = timeout_val.as_u64().ok_or_else(|| {
                RunError::Eval(format!(
                    "task '{task_name}' field `timeout_secs` must be a positive integer in 1..={MAX_CHECK_TIMEOUT_SECS}"
                ))
            })?;
            if secs == 0 || secs > MAX_CHECK_TIMEOUT_SECS {
                return Err(RunError::Eval(format!(
                    "task '{task_name}' field `timeout_secs` ({secs}) out of allowed range 1..={MAX_CHECK_TIMEOUT_SECS}"
                )));
            }
            secs
        }
    };

    Ok(ParsedCheckSpec {
        command_argv,
        depends_on: deps_set.into_iter().collect(),
        description,
        timeout_secs,
    })
}

fn parse_command_argv(task_name: &str, items: &[Value]) -> Result<Vec<String>, RunError> {
    if items.is_empty() {
        return Err(RunError::Eval(format!("task '{task_name}' `command` array must not be empty")));
    }
    if items.len() > MAX_COMMAND_ARGV_LEN {
        return Err(RunError::Eval(format!(
            "task '{task_name}' `command` array exceeds {MAX_COMMAND_ARGV_LEN} arguments"
        )));
    }
    let mut argv = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let arg = item
            .as_str()
            .ok_or_else(|| RunError::Eval(format!("task '{task_name}' `command[{idx}]` must be a string")))?;
        if arg.len() > MAX_ARG_BYTES {
            return Err(RunError::Eval(format!(
                "task '{task_name}' `command[{idx}]` ({} bytes) exceeds maximum of {MAX_ARG_BYTES} bytes",
                arg.len()
            )));
        }
        if arg.contains('\0') || arg.chars().any(char::is_control) {
            return Err(RunError::Eval(format!(
                "task '{task_name}' `command[{idx}]` must not contain NUL or control characters"
            )));
        }
        if idx == 0 && arg.trim().is_empty() {
            return Err(RunError::Eval(format!("task '{task_name}' executable `command[0]` must not be empty")));
        }
        argv.push(arg.to_string());
    }
    Ok(argv)
}

/// Quote an argv slice safely into a POSIX/Lattice single-line shell command string.
///
/// Prefixes with POSIX `exec --` and single-quotes every argument so `argv[0]` can never act as
/// a `KEY=VAL` environment assignment, shell builtin (`eval`, `.`, `:`, `exec`), or shell keyword
/// (`if`), and escapes all `{{` / `}}` sequences so Lattice's pre-shell expression resolver passes
/// every literal byte (including `{{node:0:port:1}}`, `{{.Dir}}`, `a}}b`, and `\{{`) through to
/// `sh -c` bit-for-bit unchanged.
pub fn format_shell_command(argv: &[String]) -> String {
    if argv.is_empty() {
        return String::new();
    }
    let mut parts = Vec::with_capacity(argv.len() + 2);
    parts.push("exec".to_string());
    parts.push("--".to_string());
    for arg in argv {
        let quoted = posix_single_quote(arg);
        parts.push(escape_lattice_expression_delimiters(&quoted));
    }
    parts.join(" ")
}

fn posix_single_quote(arg: &str) -> String {
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Escape literal `{{` and `}}` delimiters for Lattice's `resolve_expression_string` so that
/// `contains_expression` is `false` and `unescape_literal_delimiters` reproduces `input` verbatim.
fn escape_lattice_expression_delimiters(input: &str) -> String {
    if !input.contains("{{") && !input.contains("}}") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{{") {
            out.push_str("\\{{");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("}}") {
            out.push_str("\\}}");
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        } else {
            break;
        }
    }
    out
}

impl ProjectedLatticeDag {
    /// Emit a valid Lattice `Workflow` JSON document (`meta`, `nodes`, `edges`, `configs`,
    /// `triggers`).
    pub fn to_lattice_workflow_json(&self) -> Value {
        let nodes: Vec<Value> = self
            .nodes
            .iter()
            .map(|node| {
                let x = i64::try_from(node.wave_depth).unwrap_or(0) * 360;
                let y = i64::try_from(node.lane_index).unwrap_or(0) * 160;
                serde_json::json!({
                    "id": node.node_id,
                    "label": node.name,
                    "x": x,
                    "y": y,
                    "input_ports": [
                        { "id": node.stdin_port_id, "label": "stdin", "type_tag": "string" }
                    ],
                    "output_ports": [
                        { "id": node.stdout_port_id, "label": "stdout", "type_tag": "string" },
                        { "id": node.stderr_port_id, "label": "stderr", "type_tag": "string" },
                        { "id": node.exit_port_id, "label": "exit", "type_tag": "exitcode" }
                    ]
                })
            })
            .collect();

        let edges: Vec<Value> = self
            .port_edges
            .iter()
            .map(|(source, target)| serde_json::json!({ "source": source, "target": target }))
            .collect();

        let configs: Vec<Value> = self
            .nodes
            .iter()
            .map(|node| {
                serde_json::json!({
                    "node_id": node.node_id,
                    "kind": "shell",
                    "runtime_kind": "shell",
                    "runtime_key": "default",
                    "effect_policy": "",
                    "cache_policy": "",
                    "retry_policy": "",
                    "artifact_policy": "",
                    "command": node.shell_command,
                    "cwd": [],
                    "env": [],
                    "secret_env": [],
                    "http_method": "",
                    "url": "",
                    "headers": [],
                    "body": [],
                    "file_operation": "",
                    "file_path": "",
                    "file_content": [],
                    "overwrite": false,
                    "allowed_roots": [],
                    "image_path": "",
                    "image_allowed_roots": [],
                    "image_max_bytes": 0,
                    "agent_target": "",
                    "agent_prompt": "",
                    "agent_prompt_file": [],
                    "agent_output_mode": "",
                    "agent_model_hint": [],
                    "agent_tool_policy": "",
                    "agent_context_refs": [],
                    "agent_cwd": [],
                    "agent_session": [],
                    "condition_branches": [],
                    "merge_policy": "",
                    "merge_required_inputs": [],
                    "subworkflow_name": "",
                    "subworkflow_input_mappings": [],
                    "subworkflow_output_mappings": [],
                    "approval": [],
                    "timeout_secs": node.timeout_secs,
                    "pipe_stdin": false
                })
            })
            .collect();

        serde_json::json!({
            "meta": {
                "name": self.workflow_name,
                "description": self.description,
                "created": DETERMINISTIC_EPOCH_ISO,
                "modified": DETERMINISTIC_EPOCH_ISO,
            },
            "nodes": nodes,
            "edges": edges,
            "configs": configs,
            "triggers": [],
        })
    }

    /// Render the exact projected Lattice workflow as typed Nickel (`.ncl`)
    /// directly accepted by `lattice import --check`, `lattice lint`, `lattice import`, and
    /// `lattice run`.
    pub fn to_lattice_workflow_nickel(&self) -> String {
        let mut out = String::from("# Projected by `mantle workflow project-checks`.\n");
        out.push_str(&render_json_value_as_nickel(&self.to_lattice_workflow_json()));
        out.push('\n');
        out
    }
}

/// Losslessly render any JSON value as valid Nickel syntax (escaping `%{` interpolation sequences).
pub fn render_json_value_as_nickel(value: &Value) -> String {
    let mut out = String::new();
    write_nickel_value(value, 0, &mut out);
    out
}

fn write_nickel_value(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_nickel_string(s, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            let child_indent = indent + 2;
            for item in items {
                push_indent(child_indent, out);
                write_nickel_value(item, child_indent, out);
                out.push_str(",\n");
            }
            push_indent(indent, out);
            out.push(']');
        }
        Value::Object(map) => write_nickel_object(map, indent, out),
    }
}

fn write_nickel_object(map: &Map<String, Value>, indent: usize, out: &mut String) {
    if map.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push_str("{\n");
    let child_indent = indent + 2;
    let mut ordered_keys: VecDeque<&String> = map.keys().collect();
    while let Some(key) = ordered_keys.pop_front() {
        let val = &map[key];
        push_indent(child_indent, out);
        if is_bare_nickel_ident(key) {
            out.push_str(key);
        } else {
            write_nickel_string(key, out);
        }
        out.push_str(" = ");
        write_nickel_value(val, child_indent, out);
        out.push_str(",\n");
    }
    push_indent(indent, out);
    out.push('}');
}

fn is_bare_nickel_ident(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        return false;
    }
    !matches!(
        key,
        "if" | "then"
            | "else"
            | "forall"
            | "in"
            | "let"
            | "rec"
            | "match"
            | "fun"
            | "import"
            | "merge"
            | "default"
            | "doc"
            | "optional"
            | "priority"
            | "force"
            | "not_exported"
            | "true"
            | "false"
            | "null"
    )
}

fn write_nickel_string(raw: &str, out: &mut String) {
    out.push('"');
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '%' if chars.peek() == Some(&'{') => out.push_str("\\%"),
            other => out.push(other),
        }
    }
    out.push('"');
}

fn push_indent(spaces: usize, out: &mut String) {
    for _ in 0..spaces {
        out.push(' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_discovery_handles_empty_dir_and_deterministic_sorting() {
        let dir = tempfile::tempdir().expect("create temp workspace");
        let empty = discover_workflows(dir.path()).expect("empty dir discovery succeeds");
        assert!(empty.is_empty());

        std::fs::create_dir_all(dir.path().join("workflows")).unwrap();
        std::fs::create_dir_all(dir.path().join("evals/workflows")).unwrap();

        std::fs::write(
            dir.path().join("workflows/zeta.ncl"),
            "{ meta = { name = \"zeta-dag\", description = \"Zeta workflow\" } }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("evals/workflows/alpha.ncl"),
            "{ meta = { name = \"alpha-eval\", description = \"Alpha eval\" } }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("canary.workflow.ncl"),
            "# header comment\n{ meta = { name = \"beta-canary\", description = \"Root canary\" } }\n",
        )
        .unwrap();
        // Unrelated root .ncl files must NOT be discovered unless named *.workflow.ncl.
        std::fs::write(dir.path().join("mantle.ncl"), "{ packages = [] }\n").unwrap();

        let found = discover_workflows(dir.path()).expect("discover workflows");
        let names: Vec<&str> = found.iter().map(|w| w.name.as_str()).collect();
        let paths: Vec<&str> = found.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(names, vec!["alpha-eval", "beta-canary", "zeta-dag"]);
        assert_eq!(paths, vec!["evals/workflows/alpha.ncl", "canary.workflow.ncl", "workflows/zeta.ncl"]);
        assert_eq!(found[0].source, WorkflowSourceGroup::EvalsWorkflows);
        assert_eq!(found[1].source, WorkflowSourceGroup::RootPattern);
        assert_eq!(found[2].source, WorkflowSourceGroup::Workflows);
        assert_eq!(found[1].description, "Root canary");
    }

    #[test]
    fn dag_projection_from_valid_colocated_nickel_checks_with_depends_on_edges() {
        let nickel_src = r#"
{
  name = "demo-repo",
  checks = {
    fmt = ["cargo", "fmt", "--check"],
    clippy = {
      command = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"],
      depends_on = ["fmt"],
      description = "Strict clippy lint",
      timeout_secs = 240,
    },
    unit = {
      command = ["cargo", "test", "--lib", "--", "hello \%{world}"],
      depends_on = ["fmt"],
      timeout_secs = 300,
    },
  },
  runs = {
    gate = {
      command = ["mantle", "doctor"],
      depends_on = ["clippy", "unit"],
      description = "Final doctor gate",
    },
  },
}
"#;
        let json_str = crunch_eval::evaluate_str_to_json(nickel_src, &[]).expect("evaluate colocated Nickel");
        let val: Value = serde_json::from_str(&json_str).expect("parse evaluated JSON");
        let dag = project_checks_from_value(&val, "demo-checks").expect("project valid DAG");

        assert_eq!(dag.workflow_name, "demo-checks");
        assert_eq!(dag.nodes.len(), 4);
        assert_eq!(dag.wave_count, 3);
        assert_eq!(dag.port_edges.len(), 4);

        let names: Vec<&str> = dag.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["fmt", "clippy", "unit", "gate"]);
        assert_eq!(dag.nodes[0].wave_depth, 0);
        assert_eq!(dag.nodes[1].wave_depth, 1);
        assert_eq!(dag.nodes[2].wave_depth, 1);
        assert_eq!(dag.nodes[3].wave_depth, 2);
        assert_eq!(dag.nodes[1].timeout_secs, 240);
        assert_eq!(dag.nodes[3].timeout_secs, DEFAULT_CHECK_TIMEOUT_SECS);

        let wf_json = dag.to_lattice_workflow_json();
        assert_eq!(wf_json["meta"]["name"], "demo-checks");
        assert_eq!(wf_json["nodes"].as_array().unwrap().len(), 4);
        assert_eq!(wf_json["edges"].as_array().unwrap().len(), 4);
        assert_eq!(wf_json["configs"].as_array().unwrap().len(), 4);

        // Lossless bijection: evaluating the rendered Nickel workflow produces the exact same JSON.
        let wf_nickel = dag.to_lattice_workflow_nickel();
        let roundtrip_str = crunch_eval::evaluate_str_to_json(&wf_nickel, &[]).expect("evaluate projected Nickel");
        let roundtrip_val: Value = serde_json::from_str(&roundtrip_str).expect("parse roundtrip JSON");
        assert_eq!(roundtrip_val, wf_json);
    }

    #[test]
    fn dag_projection_detects_cycles_and_fails_closed() {
        let cyclic = serde_json::json!({
            "checks": {
                "a": { "command": ["echo", "a"], "depends_on": ["b"] },
                "b": { "command": ["echo", "b"], "depends_on": ["a"] }
            }
        });
        let err = project_checks_from_value(&cyclic, "cyclic-wf").expect_err("cycle a -> b -> a must fail closed");
        assert!(err.message().contains("cycle detected"), "unexpected error: {}", err.message());

        let self_cycle = serde_json::json!({
            "checks": {
                "self_loop": { "command": ["echo", "loop"], "depends_on": ["self_loop"] }
            }
        });
        let err2 = project_checks_from_value(&self_cycle, "self-loop").expect_err("self-loop must fail closed");
        assert!(err2.message().contains("cycle detected"), "unexpected error: {}", err2.message());
    }

    #[test]
    fn dag_projection_rejects_unknown_depends_on_target_and_duplicate_sections() {
        let missing_dep = serde_json::json!({
            "checks": {
                "test": { "command": ["cargo", "test"], "depends_on": ["nonexistent"] }
            }
        });
        let err =
            project_checks_from_value(&missing_dep, "missing-dep-wf").expect_err("unknown depends_on must fail closed");
        assert!(err.message().contains("unknown target 'nonexistent'"), "unexpected error: {}", err.message());

        let dup = serde_json::json!({
            "checks": { "lint": ["cargo", "clippy"] },
            "runs": { "lint": ["cargo", "fmt"] }
        });
        let dup_err = project_checks_from_value(&dup, "dup-wf").expect_err("duplicate task id must fail closed");
        assert!(dup_err.message().contains("duplicate task id 'lint'"), "unexpected error: {}", dup_err.message());
    }

    #[test]
    fn rejects_flag_injection_nul_traversal_and_invalid_workflow_names() {
        for bad_selector in [
            "",
            "   ",
            "-v",
            "--strict",
            "bad\0name",
            "line\nbreak",
            "../escape.ncl",
            "workflows/../secret.ncl",
        ] {
            assert!(validate_workflow_selector(bad_selector).is_err(), "selector '{bad_selector:?}' must be rejected");
        }

        for bad_name in [
            "",
            "-flag",
            "bad\0wf",
            "dir/wf",
            "dir\\wf",
            "has space",
            "semi;colon",
            "a..b",
            ".",
            "..",
            "...",
            "___",
            "._.",
        ] {
            assert!(validate_workflow_name(bad_name).is_err(), "workflow name '{bad_name:?}' must be rejected");
        }

        for bad_task in ["", "-flag", ".", "..", "...", ":::", "___", "a\0b", "a\tb"] {
            assert!(validate_task_id(bad_task).is_err(), "task id '{bad_task:?}' must be rejected");
        }

        assert!(validate_workflow_selector("mantle-corpus-eval").is_ok());
        assert!(validate_workflow_selector("workflows/mantle-corpus-eval.ncl").is_ok());
        assert!(validate_workflow_name("mantle-corpus-eval").is_ok());
        assert!(validate_task_id("test:unit.1").is_ok());
    }

    #[test]
    fn lattice_argv_builders_preserve_exact_verified_flags() {
        let run_args = build_lattice_run_args(
            "mantle-corpus-eval",
            true,
            WorkflowProgressArg::Jsonl,
            true,
            Some(Path::new("/usr/local/bin/mantle")),
            None,
        );
        let rendered: Vec<String> = run_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(rendered, vec![
            "run",
            "--output",
            "json",
            "--progress",
            "jsonl",
            "--allow-local-effects",
            "--env",
            "MANTLE_BIN=/usr/local/bin/mantle",
            "--",
            "mantle-corpus-eval"
        ]);

        let check_args = build_lattice_import_check_args(Path::new("workflows/test.ncl"), None);
        let check_rendered: Vec<String> = check_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(check_rendered, vec!["import", "--check", "--", "workflows/test.ncl"]);

        let import_args = build_lattice_import_args(Path::new("workflows/test.ncl"), None);
        let import_rendered: Vec<String> = import_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(import_rendered, vec!["import", "--", "workflows/test.ncl"]);

        let lint_args = build_lattice_lint_args(Path::new("workflows/test.ncl"), true, true, None);
        let lint_rendered: Vec<String> = lint_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(lint_rendered, vec!["lint", "--strict", "--json", "--", "workflows/test.ncl"]);

        // Flag-shaped positional paths are unambiguously isolated after `--`.
        let dash_lint = build_lattice_lint_args(Path::new("--strict"), false, true, None);
        let dash_rendered: Vec<String> = dash_lint.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(dash_rendered, vec!["lint", "--json", "--", "--strict"]);
    }

    #[test]
    fn high1_and_high2_format_shell_command_neutralizes_templates_env_hijack_and_builtins() {
        let tpl = format_shell_command(&[
            "printf".to_string(),
            "%s\\n".to_string(),
            "{{node:0:port:1}}".to_string(),
        ]);
        assert_eq!(tpl, "exec -- 'printf' '%s\\n' '\\{{node:0:port:1\\}}'");

        let go_tpl = format_shell_command(&[
            "go".to_string(),
            "list".to_string(),
            "-f".to_string(),
            "{{.Dir}}".to_string(),
            "./...".to_string(),
        ]);
        assert_eq!(go_tpl, "exec -- 'go' 'list' '-f' '\\{{.Dir\\}}' './...'");

        let close_only = format_shell_command(&["echo".to_string(), "a}}b".to_string()]);
        assert_eq!(close_only, "exec -- 'echo' 'a\\}}b'");

        let pre_escaped = format_shell_command(&["printf".to_string(), "%s".to_string(), "\\{{".to_string()]);
        assert_eq!(pre_escaped, "exec -- 'printf' '%s' '\\\\{{'");

        let path_hijack = format_shell_command(&["PATH=/evil".to_string(), "env".to_string()]);
        assert_eq!(path_hijack, "exec -- 'PATH=/evil' 'env'");

        let eval_cmd = format_shell_command(&["eval".to_string(), "echo $(uname)".to_string()]);
        assert_eq!(eval_cmd, "exec -- 'eval' 'echo $(uname)'");

        // Verify POSIX sh -c fails to exec KEY=VAL and builtins rather than hijacking env or running eval.
        for argv in [
            vec!["FOO=bar".to_string(), "printenv".to_string(), "FOO".to_string()],
            vec!["PATH=/bin:/usr/bin".to_string(), "env".to_string()],
            vec!["eval".to_string(), "echo HIJACKED".to_string()],
            vec![".".to_string(), "/dev/null".to_string()],
            vec![":".to_string(), "ok".to_string()],
            vec!["exec".to_string(), "echo".to_string(), "HIJACKED".to_string()],
            vec!["if".to_string(), "true".to_string()],
        ] {
            let cmd = format_shell_command(&argv);
            let out = Command::new("/bin/sh").args(["-c", &cmd]).output().expect("invoke /bin/sh -c");
            assert!(
                !out.status.success(),
                "command {cmd:?} must fail to exec rather than run builtin/env-assign; stdout={:?}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                !stdout.contains("HIJACKED") && !stdout.contains("bar"),
                "unexpected stdout for {cmd:?}: {stdout:?}"
            );
        }

        // Control characters in any argv position must be rejected fail-closed.
        for bad_arg in ["\0", "a\tb", "a\nb", "a\rb", "a\x1bb", "a\x7fb"] {
            let val = serde_json::json!({
                "checks": { "ctrl": ["echo", bad_arg] }
            });
            assert!(
                project_checks_from_value(&val, "ctrl-wf").is_err(),
                "control char arg {bad_arg:?} must be rejected"
            );
            let val0 = serde_json::json!({
                "checks": { "ctrl": [format!("cmd{bad_arg}"), "ok"] }
            });
            assert!(
                project_checks_from_value(&val0, "ctrl-wf").is_err(),
                "control char command[0] {bad_arg:?} must be rejected"
            );
        }
    }

    #[test]
    fn high1_live_lattice_run_passes_template_literals_bit_for_bit_without_injection() {
        if Command::new(LATTICE_BIN).arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().expect("create temp dir");
        let data_dir = dir.path().join("lattice-data");
        let cassette_dir = dir.path().join("cassette");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cassette_dir).unwrap();

        // First verify `go list -f {{.Dir}} ./...` and `a}}b` pass `lattice import --check` + `lint
        // --strict`.
        let go_val = serde_json::json!({
            "checks": {
                "go_list": ["go", "list", "-f", "{{.Dir}}", "./..."],
                "close_braces": ["echo", "a}}b"],
                "escaped_open": ["printf", "%s", "\\{{"]
            }
        });
        let go_dag = project_checks_from_value(&go_val, "go-template-wf").expect("project go template DAG");
        let go_ncl = dir.path().join("go-template.ncl");
        std::fs::write(&go_ncl, go_dag.to_lattice_workflow_nickel()).unwrap();
        let go_check = execute_lattice_check(&go_ncl, "go-template-wf", LATTICE_BIN, Some(&data_dir))
            .expect("lattice check on go template workflow");
        assert!(go_check.passed, "go template DAG must pass strict lattice check: {go_check:?}");

        // Now run the live HIGH-1 injection + literal roundtrip DAG via `lattice run
        // --allow-local-effects`.
        let val = serde_json::json!({
            "checks": {
                "a": ["printf", "%s", "'; echo INJECTED; echo '"],
                "b": {
                    "command": ["printf", "%s\\n", "{{node:0:port:1}}"],
                    "depends_on": ["a"]
                },
                "c": {
                    "command": ["printf", "%s", "{{.Dir}}"],
                    "depends_on": ["a"]
                },
                "d": {
                    "command": ["printf", "%s", "a}}b"],
                    "depends_on": ["a"]
                },
                "e": {
                    "command": ["printf", "%s", "\\{{"],
                    "depends_on": ["a"]
                },
                "f": {
                    "command": ["printenv", "MANTLE_BIN"],
                    "depends_on": ["a"]
                }
            }
        });
        let dag = project_checks_from_value(&val, "high1-live-wf").expect("project live HIGH-1 DAG");
        let wf_ncl = dir.path().join("high1-live.ncl");
        std::fs::write(&wf_ncl, dag.to_lattice_workflow_nickel()).unwrap();

        let check = execute_lattice_check(&wf_ncl, "high1-live-wf", LATTICE_BIN, Some(&data_dir))
            .expect("execute live lattice check");
        assert!(check.passed, "HIGH-1 workflow must pass lattice import --check + lint --strict: {check:?}");

        // MEDIUM-3 live check: an unescaped shell injection MUST fail `execute_lattice_check` under
        // --strict.
        let unsafe_wf = dag
            .to_lattice_workflow_nickel()
            .replace("exec -- 'printf' '%s\\\\n' '\\\\{{node:0:port:1\\\\}}'", "echo {{node:0:port:1}}");
        assert!(unsafe_wf.contains("echo {{node:0:port:1}}"), "must produce unescaped injection fixture");
        let unsafe_ncl = dir.path().join("unsafe-strict.ncl");
        std::fs::write(&unsafe_ncl, unsafe_wf).unwrap();
        let strict_check = execute_lattice_check(&unsafe_ncl, "unsafe-strict", LATTICE_BIN, Some(&data_dir))
            .expect("execute strict lattice check on unsafe workflow");
        assert!(
            !strict_check.passed && !strict_check.lint_ok,
            "execute_lattice_check must run lattice lint --strict and fail on unescaped shell injection: {strict_check:?}"
        );

        let sentinel_mantle_bin = Path::new("/mantle-bin-sentinel");
        import_workflow_into_lattice(&wf_ncl, LATTICE_BIN, sentinel_mantle_bin, Some(&data_dir))
            .expect("import HIGH-1 workflow into isolated lattice store");

        let mut run_args = build_lattice_run_args(
            "high1-live-wf",
            true,
            WorkflowProgressArg::None,
            true,
            Some(sentinel_mantle_bin),
            Some(&data_dir),
        );
        // Insert `--record-cassette <dir>` right before `--` to inspect exact node stdout digests.
        let dash_pos = run_args.iter().position(|arg| arg == "--").expect("run args must include `--`");
        run_args.insert(dash_pos, OsString::from("--record-cassette"));
        run_args.insert(dash_pos + 1, cassette_dir.as_os_str().to_os_string());

        // Intentionally clear ambient MANTLE_BIN to prove `--env MANTLE_BIN=...` delivers it
        // directly into Lattice's node execution environment (MEDIUM-4).
        let run_out = Command::new(LATTICE_BIN)
            .args(&run_args)
            .env_remove(MANTLE_BIN_ENV)
            .output()
            .expect("execute live lattice run");
        assert!(
            run_out.status.success(),
            "live lattice run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run_out.stdout),
            String::from_utf8_lossy(&run_out.stderr)
        );
        let run_summary: Value = serde_json::from_slice(&run_out.stdout).expect("parse lattice run JSON summary");
        assert_eq!(run_summary["status"], "succeeded");
        assert_eq!(run_summary["failures"], 0);

        let cassette_text = std::fs::read_to_string(cassette_dir.join("cassette.json")).expect("read cassette.json");
        let cassette: Value = serde_json::from_str(&cassette_text).expect("parse cassette.json");
        let entries = cassette["entries"].as_array().expect("cassette entries array");
        let port_sha = |label: &str, port_key: &str| -> String {
            entries
                .iter()
                .find(|entry| entry["node_label"] == label)
                .and_then(|entry| entry["ports"][port_key].as_str())
                .unwrap_or("")
                .to_string()
        };
        // Exact SHA-256 of each node's literal stdout port verifies zero injection and bit-for-bit
        // round-trip fidelity through Lattice's expression resolver + POSIX sh -c:
        assert_eq!(
            port_sha("a", "1:stdout"),
            "sha256:80fef5637a63cdae20a7d293ea5ceb5056a0aac03ef44982a9e2fc1b03a3ccc6",
            "node a stdout must equal literal \"'; echo INJECTED; echo '\""
        );
        assert_eq!(
            port_sha("b", "5:stdout"),
            "sha256:bdc2c0a9e55f55187aec059c29ce07a3097ce5d4d1462aa3797573e780138174",
            "node b stdout must equal literal \"{{node:0:port:1}}\" with ZERO template injection"
        );
        assert_eq!(
            port_sha("c", "9:stdout"),
            "sha256:f1172a03cf534c880830382d61db14e7821660be4996fbdb16a8b1e71a7633df",
            "node c stdout must equal literal \"{{.Dir}}\""
        );
        assert_eq!(
            port_sha("d", "13:stdout"),
            "sha256:fbc306e349cc5eecf6cecac7a68ffec7e38813befef9e68694458cc62e934bf4",
            "node d stdout must equal literal \"a}}b\""
        );
        assert_eq!(
            port_sha("e", "17:stdout"),
            "sha256:e398bc6922aa6b534bcfe0e73c36f3d42d8c1291324f5a4bda31fe2c9a88f2bd",
            "node e stdout must equal literal \"\\{{\""
        );
        assert_eq!(
            port_sha("f", "21:stdout"),
            "sha256:b7a0f947933b4a5b4b5a56b82ba776f4fc197f815b1ae98c2de3f28a1f7b461b",
            "node f stdout must equal \"/mantle-bin-sentinel\" delivered via `lattice run --env MANTLE_BIN=...`"
        );
    }

    #[test]
    fn high3_real_nickel_eval_handles_let_bound_meta_multiline_strings_and_rejects_invalid_names() {
        let dir = tempfile::tempdir().expect("create temp workspace");
        std::fs::create_dir_all(dir.path().join("workflows")).unwrap();

        std::fs::write(
            dir.path().join("workflows/let_meta.ncl"),
            r#"
let decoy = { name = "decoy-secret-name" } in
let m = { name = "real-let-wf", description = "Evaluated from let-bound meta" } in
{ meta = m, secret_env = [decoy] }
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("workflows/multiline.ncl"),
            r#"
let prompt_text = m%"
  # fake comment
  meta = { name = "decoy-multiline" }
  name = "decoy-inner"
"% in
{
  meta = { name = "real-multiline-wf", description = "Real after m% string" },
  prompt = prompt_text,
}
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("workflows/invalid_name.ncl"),
            "{ meta = { name = \"bad name;here\", description = \"Invalid name\" } }\n",
        )
        .unwrap();

        std::fs::write(dir.path().join("workflows/broken_syntax.ncl"), "{ meta = { name = ").unwrap();

        let discovered = discover_workflows(dir.path()).expect("discover workflows with preview fallback");
        let names: Vec<&str> = discovered.iter().map(|wf| wf.name.as_str()).collect();
        assert!(names.contains(&"real-let-wf"), "let-bound meta must evaluate: {names:?}");
        assert!(names.contains(&"real-multiline-wf"), "multiline string must not confuse parser: {names:?}");
        assert!(names.contains(&"broken_syntax"), "list preview falls back to stem on syntax error: {names:?}");
        assert!(!names.contains(&"decoy-secret-name"));
        assert!(!names.contains(&"decoy-multiline"));

        // Exact resolution via real Nickel evaluation:
        let (_, resolved_let) = try_resolve_local_workflow(dir.path(), "workflows/let_meta.ncl")
            .expect("resolve let_meta.ncl")
            .expect("must resolve");
        assert_eq!(resolved_let, "real-let-wf");

        let (_, resolved_ml) = try_resolve_local_workflow(dir.path(), "workflows/multiline.ncl")
            .expect("resolve multiline.ncl")
            .expect("must resolve");
        assert_eq!(resolved_ml, "real-multiline-wf");

        // Invalid meta.name MUST fail closed via both discovered-name and file-path lookups!
        assert!(
            try_resolve_local_workflow(dir.path(), "bad name;here").is_err(),
            "discovered invalid meta.name must fail closed"
        );
        assert!(
            try_resolve_local_workflow(dir.path(), "workflows/invalid_name.ncl").is_err(),
            "direct path with invalid meta.name must fail closed"
        );
        assert!(
            resolve_workflow_file_target(dir.path(), "bad name;here").is_err(),
            "workflow check by invalid discovered name must fail closed"
        );

        // Unverified broken Nickel file MUST fail closed on `run_execute` resolution!
        assert!(
            try_resolve_local_workflow(dir.path(), "broken_syntax").is_err(),
            "broken workflow must NEVER run with fallback stem name"
        );
        assert!(
            try_resolve_local_workflow(dir.path(), "workflows/broken_syntax.ncl").is_err(),
            "broken workflow file must fail closed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn medium1_and_low4_reject_symlinks_write_atomically_and_handle_uppercase_extensions() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().expect("create workspace");
        let outside = tempfile::tempdir().expect("create outside dir");
        let outside_file = outside.path().join("victim.txt");
        std::fs::write(&outside_file, "DO_NOT_OVERWRITE").unwrap();

        // 1. Direct symlink --output target must be rejected without touching victim.
        let out_link = workspace.path().join("out.json");
        symlink(&outside_file, &out_link).unwrap();
        assert!(write_output_atomically(workspace.path(), Path::new("out.json"), "evil").is_err());
        assert!(write_output_atomically(workspace.path(), &out_link, "evil").is_err());
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "DO_NOT_OVERWRITE");

        // 2. Relative --output traversing a symlinked parent dir escaping workspace must be rejected.
        symlink(outside.path(), workspace.path().join("escape_dir")).unwrap();
        assert!(write_output_atomically(workspace.path(), Path::new("escape_dir/new.json"), "evil").is_err());
        assert!(!outside.path().join("new.json").exists());

        // 3. Legitimate relative output writes atomically and overwrites cleanly.
        write_output_atomically(workspace.path(), Path::new("nested/out.NCL"), "{ a = 1 }\n")
            .expect("atomic relative write succeeds");
        assert_eq!(std::fs::read_to_string(workspace.path().join("nested/out.NCL")).unwrap(), "{ a = 1 }\n");
        write_output_atomically(workspace.path(), Path::new("nested/out.NCL"), "{ a = 2 }\n")
            .expect("atomic overwrite succeeds");
        assert_eq!(std::fs::read_to_string(workspace.path().join("nested/out.NCL")).unwrap(), "{ a = 2 }\n");
        assert!(has_extension_ignore_ascii_case(Path::new("nested/out.NCL"), "ncl"));
        assert!(has_extension_ignore_ascii_case(Path::new("wf.JSON"), "json"));

        // 4. Case-insensitive `.JSON` materialization + canonical absolute temp path (MEDIUM-2 + LOW-4).
        let upper_json = workspace.path().join("projected.JSON");
        std::fs::write(&upper_json, r#"{"meta":{"name":"upper-json-wf"}}"#).unwrap();
        let scoped = ScopedTempNickelFile::for_workflow_path(&upper_json).expect("materialize .JSON");
        assert!(scoped.path().is_absolute(), "temp Nickel path must be canonical absolute");
        assert!(!scoped.path().to_string_lossy().starts_with('-'));
        let (_, resolved_upper) = try_resolve_local_workflow(workspace.path(), "projected.JSON")
            .expect("resolve .JSON")
            .expect("must find .JSON");
        assert_eq!(resolved_upper, "upper-json-wf");

        // 5. discover_workflows ignores unrelated root symlinks (e.g. `result`) but rejects symlinked
        //    workflow files and symlinked `workflows/` dirs.
        let clean_root = tempfile::tempdir().expect("create clean root");
        symlink(outside.path(), clean_root.path().join("result")).unwrap();
        std::fs::write(
            clean_root.path().join("upper.WORKFLOW.NCL"),
            "{ meta = { name = \"upper-root-wf\", description = \"ok\" } }\n",
        )
        .unwrap();
        let found = discover_workflows(clean_root.path()).expect("unrelated root symlink ignored, .WORKFLOW.NCL found");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "upper-root-wf");

        let outside_wf = outside.path().join("escaped.ncl");
        std::fs::write(&outside_wf, "{ meta = { name = \"escaped\" } }\n").unwrap();
        std::fs::create_dir_all(clean_root.path().join("workflows")).unwrap();
        symlink(&outside_wf, clean_root.path().join("workflows/escape.ncl")).unwrap();
        assert!(discover_workflows(clean_root.path()).is_err(), "symlink workflow file must fail discovery");

        let dir_link_root = tempfile::tempdir().expect("create dir-link root");
        symlink(outside.path(), dir_link_root.path().join("workflows")).unwrap();
        assert!(discover_workflows(dir_link_root.path()).is_err(), "symlink workflows dir must fail discovery");
    }

    #[test]
    fn medium3_lint_parser_fails_closed_on_invalid_empty_or_incomplete_json() {
        assert!(!parse_lattice_lint_output(true, "", "").0);
        assert!(!parse_lattice_lint_output(true, "not valid json", "").0);
        assert!(!parse_lattice_lint_output(true, r#"{"fatal_count":0}"#, "").0);
        assert!(!parse_lattice_lint_output(true, r#"{"passed":true}"#, "").0);
        assert!(!parse_lattice_lint_output(true, r#"{"passed":true,"fatal_count":1}"#, "").0);
        assert!(!parse_lattice_lint_output(true, r#"{"passed":false,"fatal_count":0}"#, "").0);
        assert!(!parse_lattice_lint_output(false, r#"{"passed":true,"fatal_count":0}"#, "").0);
        assert!(parse_lattice_lint_output(true, r#"{"passed":true,"fatal_count":0}"#, "").0);
    }

    #[test]
    fn medium5_rejects_unknown_check_fields_and_oversized_args_or_shell_commands() {
        for typo_key in ["depends", "timeout", "cwd", "env", "unknown_field"] {
            let val = serde_json::json!({
                "checks": {
                    "t": {
                        "command": ["echo", "ok"],
                        typo_key: "unexpected"
                    }
                }
            });
            let err = project_checks_from_value(&val, "typo-wf").expect_err("unknown field must fail closed");
            assert!(err.message().contains("unknown field"), "unexpected error for {typo_key}: {}", err.message());
        }

        let oversized_arg = "a".repeat(MAX_ARG_BYTES + 1);
        let val_arg = serde_json::json!({
            "checks": { "big": ["echo", oversized_arg] }
        });
        assert!(project_checks_from_value(&val_arg, "big-arg").is_err());

        // Three 50 KiB args pass per-arg cap (64 KiB) but exceed MAX_SHELL_COMMAND_BYTES (128 KiB).
        let medium_arg = "a".repeat(50_000);
        let val_cmd = serde_json::json!({
            "checks": { "bigcmd": ["echo", medium_arg, medium_arg, medium_arg] }
        });
        let err = project_checks_from_value(&val_cmd, "big-cmd").expect_err("oversized shell command must fail");
        assert!(err.message().contains("exceeds limit"), "unexpected error: {}", err.message());

        // Single-quote 4x expansion exceeding MAX_SHELL_COMMAND_BYTES must also fail closed.
        let quotes_arg = "'".repeat(40_000);
        let val_quotes = serde_json::json!({
            "checks": { "quotes": ["echo", quotes_arg] }
        });
        assert!(project_checks_from_value(&val_quotes, "big-quotes").is_err());
    }

    #[test]
    fn low1_low3_and_nit1_name_derivation_json_envelope_and_utf8_table_alignment() {
        // LOW-1: bare `mantle.ncl` (empty parent) must canonicalize `.` rather than failing ENOENT.
        let bare_name = resolve_projected_workflow_name(None, &serde_json::json!({}), Path::new("mantle.ncl"))
            .expect("resolve bare mantle.ncl name");
        assert!(bare_name.ends_with("-checks"));
        assert!(validate_workflow_name(&bare_name).is_ok());

        // LOW-1: 122..=128-byte declared `name` must truncate base before appending `-checks`.
        for len in [121, 122, 125, 128] {
            let long_name = "a".repeat(len);
            let derived = resolve_projected_workflow_name(
                None,
                &serde_json::json!({ "name": long_name }),
                Path::new("mantle.ncl"),
            )
            .expect("long declared name must cap before appending -checks");
            assert!(derived.len() <= MAX_TASK_NAME_BYTES);
            assert!(derived.ends_with("-checks"));
            assert!(validate_workflow_name(&derived).is_ok());
        }

        // LOW-1: parent dir containing `..` (e.g. `foo..bar`) must sanitize cleanly.
        let dotdot_name =
            resolve_projected_workflow_name(None, &serde_json::json!({}), Path::new("/tmp/foo..bar/mantle.ncl"))
                .expect("parent dir with .. must sanitize");
        assert_eq!(dotdot_name, "foo-bar-checks");
        assert!(validate_workflow_name(&dotdot_name).is_ok());

        // LOW-3: stdout payload emits `mantle.workflow-project.v1` envelope when `--json` is true,
        // and raw Lattice workflow JSON when `--json` is false.
        let dag = project_checks_from_value(&serde_json::json!({ "checks": { "a": ["echo", "ok"] } }), "proj-wf")
            .expect("project simple DAG");
        let raw_payload = build_project_checks_stdout_payload(&dag, false);
        assert_eq!(raw_payload["meta"]["name"], "proj-wf");
        assert!(raw_payload.get("schema").is_none());

        let json_payload = build_project_checks_stdout_payload(&dag, true);
        assert_eq!(json_payload["schema"], WORKFLOW_PROJECT_SCHEMA);
        assert_eq!(json_payload["workflow_name"], "proj-wf");
        assert_eq!(json_payload["format"], "json");
        assert!(json_payload["output"].is_null());
        assert_eq!(json_payload["node_count"], 1);
        assert_eq!(json_payload["workflow"], raw_payload);

        // NIT-1: UTF-8 multi-byte name aligns columns by char count, not byte length.
        let rows = vec![
            DiscoveredWorkflow {
                name: "café".to_string(),
                path: "workflows/a.ncl".to_string(),
                source: WorkflowSourceGroup::Workflows,
                description: "first".to_string(),
                bytes_read: 10,
            },
            DiscoveredWorkflow {
                name: "abcd".to_string(),
                path: "workflows/b.ncl".to_string(),
                source: WorkflowSourceGroup::Workflows,
                description: "second".to_string(),
                bytes_read: 10,
            },
        ];
        let table = format_workflow_list_table(Path::new("."), &rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        let path_col_header = lines[0].chars().take_while(|_| true).collect::<String>().find("PATH").unwrap();
        let path_col_row1 = lines[1].chars().take(path_col_header).count();
        let path_col_row2 = lines[2].chars().take(path_col_header).count();
        assert_eq!(path_col_row1, path_col_row2);
        assert!(lines[1].contains("café  workflows/a.ncl  first"));
        assert!(lines[2].contains("abcd  workflows/b.ncl  second"));
    }

    #[test]
    fn projected_lattice_workflow_passes_real_lattice_check_when_installed() {
        if Command::new(LATTICE_BIN).arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().expect("create temp dir");
        let mantle_ncl = dir.path().join("mantle.ncl");
        std::fs::write(
            &mantle_ncl,
            r#"
{
  checks = {
    fmt = ["cargo", "fmt", "--check"],
    test = {
      command = ["cargo", "test", "--lib"],
      depends_on = ["fmt"],
      description = "Run unit tests after formatting",
      timeout_secs = 180,
    },
  },
}
"#,
        )
        .unwrap();

        let evaluated = evaluate_nickel_file_to_value(&mantle_ncl).expect("evaluate mantle.ncl");
        let dag = project_checks_from_value(&evaluated, "e2e-projected-checks").expect("project DAG");

        // Verify projected JSON file passes our real `execute_lattice_check` (materializing to Nickel
        // and invoking both `lattice import --check` and `lattice lint --json` against an isolated
        // data-dir).
        let json_path = dir.path().join("projected.json");
        std::fs::write(&json_path, serde_json::to_string_pretty(&dag.to_lattice_workflow_json()).unwrap()).unwrap();
        let data_dir = dir.path().join("lattice-data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let outcome = execute_lattice_check(&json_path, "e2e-projected-checks", LATTICE_BIN, Some(&data_dir))
            .expect("real lattice check invocation succeeds");
        assert!(outcome.passed, "projected Lattice JSON must pass real lattice import --check + lint: {outcome:?}");
        assert!(outcome.import_check_ok);
        assert!(outcome.lint_ok);
        assert_eq!(outcome.lint_report.as_ref().and_then(|r| r.get("fatal_count")).and_then(Value::as_u64), Some(0));

        // Also verify direct `.ncl` emission passes `lattice lint --strict --json`.
        let ncl_path = dir.path().join("projected.ncl");
        std::fs::write(&ncl_path, dag.to_lattice_workflow_nickel()).unwrap();
        let strict_args = build_lattice_lint_args(&ncl_path, true, true, Some(&data_dir));
        let strict_out = Command::new(LATTICE_BIN).args(&strict_args).output().expect("run lattice lint --strict");
        assert!(
            strict_out.status.success(),
            "lattice lint --strict failed: {}",
            String::from_utf8_lossy(&strict_out.stderr)
        );
    }

    #[test]
    fn metadata_extractor_handles_typed_contract_headers_and_comments() {
        let realistic = r#"
# meta = { name = "commented-out", description = "ignore me" }
let Meta = { name | String, description | String } in
let Workflow = { meta | Meta } in
({
  meta = {
    name = "mantle-corpus-eval",
    description = "Typed Lattice \"10-node\" DAG",
  },
}) | Workflow
"#;
        let (name, desc) = extract_workflow_metadata(realistic, "fallback");
        assert_eq!(name, "mantle-corpus-eval");
        assert_eq!(desc, "Typed Lattice \"10-node\" DAG");
    }

    #[test]
    fn dag_projection_rejects_invalid_commands_and_timeouts() {
        let empty_cmd = serde_json::json!({
            "checks": { "bad": { "command": [] } }
        });
        assert!(project_checks_from_value(&empty_cmd, "bad-cmd").is_err());

        let zero_timeout = serde_json::json!({
            "checks": { "bad": { "command": ["echo", "ok"], "timeout_secs": 0 } }
        });
        assert!(project_checks_from_value(&zero_timeout, "bad-timeout").is_err());

        let huge_timeout = serde_json::json!({
            "checks": { "bad": { "command": ["echo", "ok"], "timeout_secs": 999999 } }
        });
        assert!(project_checks_from_value(&huge_timeout, "bad-timeout").is_err());

        let no_sections = serde_json::json!({ "packages": ["jq"] });
        assert!(project_checks_from_value(&no_sections, "empty-wf").is_err());
    }

    #[test]
    fn workflow_cli_args_parse_all_four_subcommands() {
        use clap::Parser as _;

        let parsed = std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(|| {
                let list = crate::cli::Args::try_parse_from(["mantle", "workflow", "list", "--root", ".", "--json"])
                    .expect("parse workflow list");
                assert!(list.json);
                assert!(matches!(
                    list.command,
                    crate::cli::Command::Workflow(WorkflowArgs {
                        action: WorkflowAction::List { root: Some(_) }
                    })
                ));

                let check =
                    crate::cli::Args::try_parse_from(["mantle", "workflow", "check", "mantle-corpus-eval", "--json"])
                        .expect("parse workflow check");
                assert!(check.json);

                let run = crate::cli::Args::try_parse_from([
                    "mantle",
                    "workflow",
                    "run",
                    "mantle-corpus-eval",
                    "--allow-local-effects",
                    "--progress",
                    "jsonl",
                    "--json",
                ])
                .expect("parse workflow run");
                assert!(run.json);

                let proj = crate::cli::Args::try_parse_from([
                    "mantle",
                    "workflow",
                    "project-checks",
                    "--file",
                    "mantle.ncl",
                    "--name",
                    "ci-checks",
                    "--output",
                    "out.ncl",
                    "--json",
                ])
                .expect("parse workflow project-checks");
                assert!(proj.json);
            })
            .expect("spawn cli parse thread")
            .join();
        assert!(parsed.is_ok(), "workflow CLI parse test panicked");
    }

    #[test]
    fn empty_zero_byte_ncl_does_not_panic_in_discovery_or_projection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wf_dir = dir.path().join("workflows");
        std::fs::create_dir_all(&wf_dir).expect("mkdir workflows");
        let empty_path = wf_dir.join("wip.ncl");
        std::fs::write(&empty_path, "").expect("write 0-byte wip.ncl");
        let ws_path = wf_dir.join("spaces.ncl");
        std::fs::write(&ws_path, "   \n\t\n").expect("write whitespace-only spaces.ncl");

        let found = discover_workflows(dir.path()).expect("discover must not panic on 0-byte .ncl");
        let names: Vec<&str> = found.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["spaces", "wip"]);

        let eval_err = evaluate_nickel_file_to_value(&empty_path).expect_err("empty file must return Eval error");
        assert!(eval_err.to_string().contains("is empty"), "unexpected error: {eval_err}");
    }
}
