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
const MAX_PROJECTED_TASKS: usize = 256;
const MAX_DEPS_PER_TASK: usize = 64;
const MAX_COMMAND_ARGV_LEN: usize = 128;
const MAX_SELECTOR_BYTES: usize = 512;
const MAX_PATH_BYTES: usize = 1024;
const MAX_TASK_NAME_BYTES: usize = 128;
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
    let root = match root_arg {
        Some(path) => {
            validate_workflow_path(path, "root directory")?;
            path.to_path_buf()
        }
        None => current_dir_or_error()?,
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
        Some((path, inferred_name)) => {
            import_workflow_into_lattice(&path, LATTICE_BIN, &mantle_bin, None)?;
            inferred_name
        }
        None => {
            validate_workflow_name(selector)?;
            selector.to_string()
        }
    };

    let argv = build_lattice_run_args(&workflow_name, allow_local_effects, progress, json);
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

    let evaluated = evaluate_nickel_file_to_value(file)?;
    let workflow_name = resolve_projected_workflow_name(explicit_name, &evaluated, file)?;
    let dag = project_checks_from_value(&evaluated, &workflow_name)?;

    if let Some(output_path) = output {
        let is_nickel = output_path.extension().and_then(|ext| ext.to_str()) == Some("ncl");
        let (rendered, format_label) = if is_nickel {
            (dag.to_lattice_workflow_nickel(), "nickel")
        } else {
            let wf_json = serde_json::to_string_pretty(&dag.to_lattice_workflow_json()).map_err(|err| {
                RunError::Internal(format!("mantle workflow project-checks: serializing JSON: {err}"))
            })?;
            (format!("{wf_json}\n"), "json")
        };

        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                RunError::Internal(format!("mantle workflow project-checks: creating {}: {err}", parent.display()))
            })?;
        }
        std::fs::write(output_path, rendered).map_err(|err| {
            RunError::Internal(format!("mantle workflow project-checks: writing {}: {err}", output_path.display()))
        })?;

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

    let rendered = serde_json::to_string_pretty(&dag.to_lattice_workflow_json())
        .map_err(|err| RunError::Internal(format!("mantle workflow project-checks: serializing JSON: {err}")))?;
    println!("{rendered}");
    Ok(())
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

/// Validate a logical Lattice workflow name (no flag prefix, path separators, NUL, or control
/// chars).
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

/// Deterministically discover Lattice Nickel workflows under `root`.
///
/// Scans `workflows/*.ncl`, `evals/workflows/*.ncl`, and `*.workflow.ncl`.
pub fn discover_workflows(root: &Path) -> Result<Vec<DiscoveredWorkflow>, RunError> {
    if !root.exists() {
        return Err(RunError::Internal(format!("workflow discovery root does not exist: {}", root.display())));
    }
    if !root.is_dir() {
        return Err(RunError::Internal(format!("workflow discovery root is not a directory: {}", root.display())));
    }

    let mut discovered = Vec::new();
    scan_workflow_dir(
        root,
        &root.join("workflows"),
        "workflows",
        WorkflowSourceGroup::Workflows,
        false,
        &mut discovered,
    )?;
    scan_workflow_dir(
        root,
        &root.join("evals").join("workflows"),
        "evals/workflows",
        WorkflowSourceGroup::EvalsWorkflows,
        false,
        &mut discovered,
    )?;
    scan_workflow_dir(root, root, "", WorkflowSourceGroup::RootPattern, true, &mut discovered)?;

    discovered.sort_by(|left, right| left.name.cmp(&right.name).then_with(|| left.path.cmp(&right.path)));
    Ok(discovered)
}

fn scan_workflow_dir(
    _root: &Path,
    dir: &Path,
    rel_prefix: &str,
    group: WorkflowSourceGroup,
    require_workflow_suffix: bool,
    out: &mut Vec<DiscoveredWorkflow>,
) -> Result<(), RunError> {
    if !dir.exists() || !dir.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|err| RunError::Internal(format!("reading workflow directory {}: {err}", dir.display())))?;

    let mut file_names = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|err| RunError::Internal(format!("iterating workflow directory {}: {err}", dir.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|err| RunError::Internal(format!("inspecting entry in {}: {err}", dir.display())))?;
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let matches = if require_workflow_suffix {
            name.ends_with(".workflow.ncl") && name.len() > ".workflow.ncl".len()
        } else {
            name.ends_with(".ncl") && name.len() > ".ncl".len()
        };
        if matches {
            file_names.push(name);
        }
    }
    file_names.sort();

    for file_name in file_names {
        if out.len() >= MAX_DISCOVERED_WORKFLOWS {
            return Err(RunError::Internal(format!(
                "workflow discovery exceeded limit of {MAX_DISCOVERED_WORKFLOWS} files"
            )));
        }
        let full_path = dir.join(&file_name);
        let rel_path = if rel_prefix.is_empty() {
            file_name.clone()
        } else {
            format!("{rel_prefix}/{file_name}")
        };
        let fallback_name = workflow_stem(&file_name);
        let content = read_bounded_utf8(&full_path, MAX_METADATA_READ_BYTES)?;
        let bytes_read = content.len();
        let (name, description) = extract_workflow_metadata(&content, &fallback_name);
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
    file_name
        .strip_suffix(".workflow.ncl")
        .or_else(|| file_name.strip_suffix(".ncl"))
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

/// Extract `(name, description)` safely from a Lattice Nickel workflow file.
pub fn extract_workflow_metadata(source: &str, fallback_name: &str) -> (String, String) {
    let search_region = slice_meta_block(source).unwrap_or(source);
    let raw_name = extract_nickel_string_field(search_region, "name")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let raw_description = extract_nickel_string_field(search_region, "description").unwrap_or_default();
    (sanitize_single_line(&raw_name), sanitize_single_line(&raw_description))
}

fn slice_meta_block(source: &str) -> Option<&str> {
    let value_pos = find_nickel_key_assignment(source, "meta")?;
    let rest = &source[value_pos..];
    if rest.starts_with('{') {
        slice_balanced_braces(rest)
    } else {
        None
    }
}

/// Scan `text` outside comments (`#...\n`) and string literals (`"..."`) for
/// `<key> = <value>` on a word boundary and return the byte offset of `<value>`.
fn find_nickel_key_assignment(text: &str, key: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let key_bytes = key.as_bytes();
    let mut i = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            in_comment = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        if !prev_is_ident && bytes[i..].starts_with(key_bytes) {
            let after_key = i + key_bytes.len();
            let next_is_ident = after_key < bytes.len() && is_ident_byte(bytes[after_key]);
            if !next_is_ident {
                let mut cursor = after_key;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b'=' && bytes.get(cursor + 1) != Some(&b'=') {
                    cursor += 1;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    return Some(cursor);
                }
            }
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn slice_balanced_braces(text: &str) -> Option<&str> {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;
    for (idx, ch) in text.char_indices() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '#' => in_comment = true,
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&text[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_nickel_string_field(region: &str, field_name: &str) -> Option<String> {
    let mut offset = 0_usize;
    while offset < region.len() {
        let rel = find_nickel_key_assignment(&region[offset..], field_name)?;
        let abs = offset + rel;
        if let Some(parsed) = parse_quoted_nickel_string(&region[abs..]) {
            return Some(parsed);
        }
        offset = abs.saturating_add(1);
    }
    None
}

fn parse_quoted_nickel_string(input: &str) -> Option<String> {
    let rest = input.strip_prefix('"')?;
    let mut output = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(output),
            '\\' => match chars.next()? {
                '"' => output.push('"'),
                '\\' => output.push('\\'),
                'n' => output.push(' '),
                'r' => {}
                't' => output.push(' '),
                '%' => output.push('%'),
                other => output.push(other),
            },
            other => output.push(other),
        }
    }
    None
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
    let name_width = workflows.iter().map(|item| item.name.len()).max().unwrap_or(4).max(4);
    let path_width = workflows.iter().map(|item| item.path.len()).max().unwrap_or(4).max(4);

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
    if let Some((path, _)) = try_resolve_local_workflow(root, selector)? {
        return Ok(path);
    }
    Err(RunError::Eval(format!(
        "workflow '{selector}' was not found by discovered name or file path under {}",
        root.display()
    )))
}

fn try_resolve_local_workflow(root: &Path, selector: &str) -> Result<Option<(PathBuf, String)>, RunError> {
    let discovered = discover_workflows(root)?;
    let matches: Vec<&DiscoveredWorkflow> = discovered.iter().filter(|wf| wf.name == selector).collect();
    if matches.len() > 1 {
        let paths = matches.iter().map(|wf| wf.path.as_str()).collect::<Vec<_>>().join(", ");
        return Err(RunError::Eval(format!("workflow name '{selector}' is ambiguous across multiple files: {paths}")));
    }
    if let Some(found) = matches.first() {
        return Ok(Some((root.join(&found.path), found.name.clone())));
    }

    let candidate = Path::new(selector);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    if resolved.is_file() {
        validate_workflow_path(&resolved, "workflow file")?;
        let file_name = resolved.file_name().and_then(|name| name.to_str()).unwrap_or(selector);
        let fallback = workflow_stem(file_name);
        let inferred_name = if resolved.extension().and_then(|ext| ext.to_str()) == Some("json") {
            let text = read_bounded_utf8(&resolved, MAX_NICKEL_SOURCE_BYTES)?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|err| RunError::Eval(format!("parsing workflow JSON {}: {err}", resolved.display())))?;
            val.get("meta")
                .and_then(|meta| meta.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .map_or(fallback, str::to_owned)
        } else {
            let text = read_bounded_utf8(&resolved, MAX_METADATA_READ_BYTES)?;
            extract_workflow_metadata(&text, &fallback).0
        };
        validate_workflow_name(&inferred_name)?;
        return Ok(Some((resolved, inferred_name)));
    }
    Ok(None)
}

/// Build exact verified argv for `lattice import --check <file>`.
pub fn build_lattice_import_check_args(path: &Path, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(6);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("import"));
    argv.push(OsString::from("--check"));
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice lint [--strict] [--json] <file>`.
pub fn build_lattice_lint_args(path: &Path, strict: bool, json: bool, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(7);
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
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice import <file>`.
pub fn build_lattice_import_args(path: &Path, data_dir: Option<&Path>) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(5);
    if let Some(dir) = data_dir {
        argv.push(OsString::from("--data-dir"));
        argv.push(dir.as_os_str().to_os_string());
    }
    argv.push(OsString::from("import"));
    argv.push(path.as_os_str().to_os_string());
    argv
}

/// Build exact verified argv for `lattice run`.
pub fn build_lattice_run_args(
    workflow_name: &str,
    allow_local_effects: bool,
    progress: WorkflowProgressArg,
    json: bool,
) -> Vec<OsString> {
    let mut argv = Vec::with_capacity(8);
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
    argv.push(OsString::from(workflow_name));
    argv
}

struct ScopedTempNickelFile {
    path: PathBuf,
    cleanup_dir: Option<tempfile::TempDir>,
}

impl ScopedTempNickelFile {
    fn for_workflow_path(path: &Path) -> Result<Self, RunError> {
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            return Ok(Self {
                path: path.to_path_buf(),
                cleanup_dir: None,
            });
        }
        let raw_json = read_bounded_utf8(path, MAX_NICKEL_SOURCE_BYTES)?;
        let parsed: Value = serde_json::from_str(&raw_json)
            .map_err(|err| RunError::Eval(format!("parsing Lattice workflow JSON {}: {err}", path.display())))?;
        if !parsed.is_object() {
            return Err(RunError::Eval(format!("Lattice workflow JSON {} must be a top-level object", path.display())));
        }
        let nickel_source = render_json_value_as_nickel(&parsed);
        let dir = tempfile::tempdir()
            .map_err(|err| RunError::Internal(format!("creating temporary directory for workflow check: {err}")))?;
        let temp_ncl = dir.path().join("projected-workflow.ncl");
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

    let lint_argv = build_lattice_lint_args(materialized.path(), false, true, data_dir);
    let lint_output = Command::new(lattice_bin).args(&lint_argv).output().map_err(|err| {
        RunError::Internal(format!("mantle workflow check: failed to invoke `{lattice_bin} lint`: {err}"))
    })?;
    let lint_stdout = String::from_utf8_lossy(&lint_output.stdout).trim().to_string();
    let lint_stderr = String::from_utf8_lossy(&lint_output.stderr).trim().to_string();
    let lint_report = if lint_stdout.is_empty() {
        None
    } else {
        serde_json::from_str::<Value>(&lint_stdout).ok()
    };
    let lint_passed_flag =
        lint_report.as_ref().and_then(|val| val.get("passed")).and_then(Value::as_bool).unwrap_or(true);
    let lint_ok = lint_output.status.success() && lint_passed_flag;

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
    if !file.is_file() {
        return Err(RunError::Eval(format!(
            "Nickel input file does not exist or is not a regular file: {}",
            file.display()
        )));
    }
    let source = read_bounded_utf8(file, MAX_NICKEL_SOURCE_BYTES)?;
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
    let json_text = crunch_eval::evaluate_source_to_json(&source, &import_paths, &source_name)
        .map_err(|err| RunError::Eval(format!("evaluating {}: {err}", file.display())))?;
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
        return Ok(format!("{declared_name}-checks"));
    }
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("mantle");
    let candidate = if matches!(stem, "mantle" | "crunch") {
        file.parent()
            .and_then(|p| std::fs::canonicalize(p).ok().or_else(|| Some(p.to_path_buf())))
            .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .map(|dir| format!("{dir}-checks"))
            .unwrap_or_else(|| "mantle-checks".to_string())
    } else {
        format!("{stem}-checks")
    };
    let sanitized: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches('-');
    let final_name = if trimmed.is_empty() { "mantle-checks" } else { trimmed };
    validate_workflow_name(final_name)?;
    Ok(final_name.to_string())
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
        if arg.contains('\0') || arg.contains('\n') || arg.contains('\r') {
            return Err(RunError::Eval(format!(
                "task '{task_name}' `command[{idx}]` must not contain NUL or newline characters"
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
pub fn format_shell_command(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | ':' | '@' | '=' | '+' | '-'))
            {
                arg.clone()
            } else {
                let escaped = arg.replace('\'', "'\\''");
                format!("'{escaped}'")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
        ] {
            assert!(validate_workflow_name(bad_name).is_err(), "workflow name '{bad_name:?}' must be rejected");
        }

        assert!(validate_workflow_selector("mantle-corpus-eval").is_ok());
        assert!(validate_workflow_selector("workflows/mantle-corpus-eval.ncl").is_ok());
        assert!(validate_workflow_name("mantle-corpus-eval").is_ok());
    }

    #[test]
    fn lattice_argv_builders_preserve_exact_verified_flags() {
        let run_args = build_lattice_run_args("mantle-corpus-eval", true, WorkflowProgressArg::Jsonl, true);
        let rendered: Vec<String> = run_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(rendered, vec![
            "run",
            "--output",
            "json",
            "--progress",
            "jsonl",
            "--allow-local-effects",
            "mantle-corpus-eval"
        ]);

        let check_args = build_lattice_import_check_args(Path::new("workflows/test.ncl"), None);
        let check_rendered: Vec<String> = check_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(check_rendered, vec!["import", "--check", "workflows/test.ncl"]);

        let lint_args = build_lattice_lint_args(Path::new("workflows/test.ncl"), true, true, None);
        let lint_rendered: Vec<String> = lint_args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(lint_rendered, vec!["lint", "--strict", "--json", "workflows/test.ncl"]);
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
}
