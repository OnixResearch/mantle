//! Zero-Nix drop-in compatibility shims for `devenv`, `nix`, and `nix-shell`.
//!
//! Provides:
//! 1. [`cmd_compat_devenv`] — zero-Nix drop-in `devenv` CLI (`direnvrc`, `version`, `info`,
//!    `print-dev-env`, `shell`, `tasks list|run`, `up`, `processes`).
//! 2. Pure-Rust `devenv.nix` parsers [`parse_devenv_tasks`] and [`parse_devenv_processes`],
//!    topological DAG solver [`resolve_task_dag`], typed Lattice Nickel DAG emitter
//!    [`render_tasks_lattice_dag`], and transient `systemd --user` planner
//!    [`plan_devenv_processes_systemd`].
//! 3. [`translate_nix_compat_args`] — translates `nix` and `nix-shell` CLI invocations into
//!    structured [`NixCompatAction`]s for native Mantle dispatch.
//! 4. [`cmd_compat_install`] — atomically installs guarded `# mantle-compat-shim-v1` POSIX
//!    shims (`devenv`, `nix`, `nix-shell`) into a bin directory without clobbering real upstream
//!    binaries.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crunch_shell::ActivationPlan;
use crunch_shell::EnvIsolationMode;
use crunch_shell::ExecMode;
use crunch_shell::HostEnv;
use crunch_shell::PrintEnvFormat;
use crunch_shell::ShellEnvOptions;
use crunch_shell::apply_activation_env;
use crunch_shell::compute_activation_with_options;
use crunch_shell::render_direnv_stdlib;
use crunch_shell::render_print_env;

use crate::devenv_bridge::DEVENV_LOCK_REL_PATH;
use crate::devenv_bridge::import_from_devenv_dir;
use crate::errors::RunError;
use crate::flake_devshell_bridge::FlakeDevShellLock;

/// Marker embedded in every POSIX shim installed by [`cmd_compat_install`].
pub const MANTLE_COMPAT_SHIM_MARKER: &str = "# mantle-compat-shim-v1";
/// Version string printed by `devenv version` / `devenv --version`.
pub const DEVENV_COMPAT_VERSION: &str = "devenv 1.x (mantle zero-Nix compat)";
/// Shim program names installed by [`cmd_compat_install`].
pub const COMPAT_SHIM_NAMES: &[&str] = &["devenv", "nix", "nix-shell"];

const MAX_DEVENV_NIX_BYTES: usize = 16 * 1024 * 1024;
const MAX_SHIM_INSPECT_BYTES: usize = 4096;
const MAX_NIX_NESTING_DEPTH: usize = 32;
const MAX_TASKS_COUNT: usize = 2048;
const MAX_PROCESSES_COUNT: usize = 512;
const DEFAULT_LATTICE_TIMEOUT_SECS: u64 = 600;
const WORKFLOW_EPOCH_TIMESTAMP: &str = "2026-01-01T00:00:00Z";

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

const _: () = {
    assert!(!MANTLE_COMPAT_SHIM_MARKER.is_empty());
    assert!(!DEVENV_COMPAT_VERSION.is_empty());
    assert!(COMPAT_SHIM_NAMES.len() == 3);
    assert!(MAX_NIX_NESTING_DEPTH > 0);
    assert!(MAX_TASKS_COUNT > 0);
    assert!(MAX_PROCESSES_COUNT > 0);
};

// ---------------------------------------------------------------------------
// Public Domain Types
// ---------------------------------------------------------------------------

/// A parsed task declaration from `devenv.nix` (`tasks."<name>" = { ... };`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevenvTask {
    pub name: String,
    pub description: Option<String>,
    pub exec: Option<String>,
    pub status: Option<String>,
    pub before: Vec<String>,
    pub after: Vec<String>,
    pub cwd: Option<String>,
}

/// A parsed process declaration from `devenv.nix` (`processes.<name>.exec = ...`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevenvProcess {
    pub name: String,
    pub exec: String,
    pub cwd: Option<String>,
}

/// Planned transient `systemd-run --user` invocation for a `devenv` process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdProcessPlan {
    pub name: String,
    pub unit_name: String,
    pub program: String,
    pub args: Vec<String>,
}

impl SystemdProcessPlan {
    /// Render the exact POSIX shell-escaped command line for `--dry-run` output.
    pub fn render_command_line(&self) -> String {
        let mut out = shell_quote(&self.program);
        for arg in &self.args {
            out.push(' ');
            out.push_str(&shell_quote(arg));
        }
        out
    }
}

/// Translated action for a `nix` or `nix-shell` compatibility invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NixCompatAction {
    /// `nix develop ...` -> delegate to `mantle develop ...`.
    Develop { args: Vec<OsString> },
    /// `nix print-dev-env [--json] [ref]` -> emit shell or JSON dev environment.
    PrintDevEnv { json: bool, flake_ref: Option<String> },
    /// `nix shell nixpkgs#foo ... [-c ...]` or `nix-shell -p foo bar [--run cmd | --command cmd] [--pure]`.
    AdhocShell {
        packages: Vec<String>,
        command: Vec<OsString>,
        pure: bool,
    },
    /// `nix run nixpkgs#foo [-- args...]`.
    AdhocRun { package: String, args: Vec<OsString> },
    /// `nix --version` / `nix-shell --version`.
    Version,
    /// Unsupported `nix` subcommand with crisp actionable remediation hint.
    PassthroughError { subcommand: String, hint: String },
}

// ---------------------------------------------------------------------------
// Drop-In `devenv` CLI Entry Point
// ---------------------------------------------------------------------------

/// Execute a zero-Nix drop-in `devenv` compatibility command.
pub fn cmd_compat_devenv(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let Some(first) = args.first() else {
        print!("{}", render_devenv_usage());
        return Ok(0);
    };
    let subcmd = first.to_string_lossy();
    let rest = &args[1..];

    match subcmd.as_ref() {
        "direnvrc" => {
            print!("{}", render_direnv_stdlib());
            Ok(0)
        }
        "version" | "--version" | "-V" => {
            println!("{DEVENV_COMPAT_VERSION}");
            Ok(0)
        }
        "help" | "--help" | "-h" => {
            print!("{}", render_devenv_usage());
            Ok(0)
        }
        "info" => {
            print!("{}", render_devenv_info(cwd)?);
            Ok(0)
        }
        "print-dev-env" => cmd_devenv_print_dev_env(rest, cwd, system),
        "shell" => cmd_devenv_shell(rest, cwd, system),
        "tasks" => cmd_devenv_tasks(rest, cwd, system),
        "up" => cmd_devenv_up(rest, cwd, system),
        "processes" => cmd_devenv_processes(rest, cwd, system),
        other => Err(RunError::Internal(format!(
            "unsupported `devenv {other}` subcommand in mantle zero-Nix compat mode; \
             supported subcommands: direnvrc, version, info, print-dev-env, shell, tasks, up, processes"
        ))),
    }
}

/// Render human-readable `devenv info` output for a project directory.
pub fn render_devenv_info(cwd: &Path) -> Result<String, RunError> {
    let mut out = String::new();
    let _ = writeln!(out, "{DEVENV_COMPAT_VERSION}");
    let _ = writeln!(out, "Project directory: {}", cwd.display());

    let devenv_nix_path = cwd.join("devenv.nix");
    let devenv_yaml_path = cwd.join("devenv.yaml");
    let devenv_lock_path = cwd.join("devenv.lock");
    let profile_path = cwd.join(".devenv").join("profile");
    let mantle_lock_path = cwd.join(DEVENV_LOCK_REL_PATH);

    let _ = writeln!(out, "Files:");
    let _ = writeln!(out, "  devenv.nix: {}", presence_label(&devenv_nix_path, false));
    let _ = writeln!(out, "  devenv.yaml: {}", presence_label(&devenv_yaml_path, false));
    let _ = writeln!(out, "  devenv.lock: {}", presence_label(&devenv_lock_path, false));
    let _ = writeln!(out, "  .devenv/profile: {}", presence_label(&profile_path, true));
    let _ = writeln!(out, "  {DEVENV_LOCK_REL_PATH}: {}", presence_label(&mantle_lock_path, false));

    if devenv_nix_path.is_file() {
        let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
        let tasks = parse_devenv_tasks(&source)?;
        let processes = parse_devenv_processes(&source)?;

        let _ = writeln!(out, "Tasks ({}):", tasks.len());
        if tasks.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for task in tasks.values() {
                let desc = task.description.as_deref().unwrap_or("");
                if desc.is_empty() {
                    let _ = writeln!(out, "  - {}", task.name);
                } else {
                    let _ = writeln!(out, "  - {}: {desc}", task.name);
                }
            }
        }

        let _ = writeln!(out, "Processes ({}):", processes.len());
        if processes.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for proc_def in processes.values() {
                let _ = writeln!(out, "  - {}: {}", proc_def.name, summarize_single_line(&proc_def.exec));
            }
        }
    } else {
        let _ = writeln!(out, "Tasks (0):");
        let _ = writeln!(out, "  (none)");
        let _ = writeln!(out, "Processes (0):");
        let _ = writeln!(out, "  (none)");
    }

    Ok(out)
}

/// Render `devenv print-dev-env [--json]` output for `cwd`.
pub fn render_devenv_print_dev_env(cwd: &Path, system: &str, json: bool) -> Result<String, RunError> {
    let lock = import_from_devenv_dir(cwd, system)?;
    let host_env = snapshot_host_env();
    let plan = build_activation_plan(&lock, &host_env, &ExecMode::Interactive, false)?;
    let fmt = if json {
        PrintEnvFormat::Json
    } else {
        PrintEnvFormat::Sh
    };
    render_print_env(&plan, fmt, &lock.store_paths)
        .map_err(|err| RunError::Internal(format!("rendering devenv print-dev-env: {err}")))
}

fn render_devenv_usage() -> &'static str {
    "Usage: devenv <command> [args...]\n\
     \n\
     Mantle zero-Nix devenv compatibility shim:\n\
     \x20 direnvrc                         Print direnv integration stdlib\n\
     \x20 version | --version              Print compat version\n\
     \x20 info                             Inspect devenv files, tasks, and processes\n\
     \x20 print-dev-env [--json]           Print shell or JSON dev environment\n\
     \x20 shell [-- cmd...]                Enter dev shell or run command inside it\n\
     \x20 tasks list                       List tasks defined in devenv.nix\n\
     \x20 tasks run <names...> [options]   Run tasks via Lattice DAG or topological fallback\n\
     \x20   --emit-lattice [PATH]          Emit typed Lattice .ncl workflow\n\
     \x20   --dry-run                      Print topological execution plan without running\n\
     \x20 up [--dry-run]                   Launch processes as transient systemd --user units\n\
     \x20 processes [list|up|down]         Inspect or control devenv.nix processes\n"
}

fn cmd_devenv_print_dev_env(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let mut json = false;
    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--json" => json = true,
            "--impure" | "--quiet" | "-q" | "--no-warn-dirty" => {}
            other if other.starts_with('-') => {
                return Err(RunError::Internal(format!("unsupported flag '{other}' for `devenv print-dev-env`")));
            }
            _ => {}
        }
    }
    let rendered = render_devenv_print_dev_env(cwd, system, json)?;
    print!("{rendered}");
    Ok(0)
}

fn cmd_devenv_shell(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let mut pure = false;
    let mut run_script: Option<String> = None;
    let mut command_argv: Vec<OsString> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let raw = args[idx].to_string_lossy();
        if raw == "--" {
            command_argv.extend_from_slice(&args[idx + 1..]);
            break;
        }
        if command_argv.is_empty() {
            match raw.as_ref() {
                "--clean" | "--pure" | "-i" | "--ignore-environment" => {
                    pure = true;
                    idx += 1;
                    continue;
                }
                "--impure" | "--quiet" | "-q" => {
                    idx += 1;
                    continue;
                }
                "-c" | "--command" => {
                    if idx + 1 >= args.len() {
                        return Err(RunError::Internal(format!("`devenv shell {raw}` requires an argument")));
                    }
                    run_script = Some(args[idx + 1].to_string_lossy().into_owned());
                    idx += 2;
                    continue;
                }
                _ => {}
            }
        }
        command_argv.extend_from_slice(&args[idx..]);
        break;
    }

    let lock = import_from_devenv_dir(cwd, system)?;
    let host_env = snapshot_host_env();
    let exec_mode = if !command_argv.is_empty() {
        ExecMode::Command {
            argv: command_argv.clone(),
        }
    } else if let Some(script) = run_script.clone() {
        ExecMode::Run { script }
    } else {
        ExecMode::Interactive
    };
    let plan = build_activation_plan(&lock, &host_env, &exec_mode, pure)?;

    if let Some(hook) = plan.hook.as_deref().filter(|h| !h.trim().is_empty()) {
        let sanitized = sanitize_nix_interpolations_for_shell(hook);
        let mut hook_cmd = Command::new(&host_env.shell);
        hook_cmd.current_dir(cwd).arg("-c").arg(&sanitized);
        apply_activation_env(&mut hook_cmd, &plan)
            .map_err(|err| RunError::Internal(format!("applying devenv shell hook env: {err}")))?;
        let status = hook_cmd
            .status()
            .map_err(|err| RunError::Internal(format!("executing devenv enterShell hook: {err}")))?;
        if !status.success() {
            eprintln!("warning: devenv enterShell hook exited with code {}", status.code().unwrap_or(1));
        }
    }

    let mut cmd = if !command_argv.is_empty() {
        let program = resolve_in_activation_path(&command_argv[0], &plan.path).unwrap_or_else(|| command_argv[0].clone());
        let mut c = Command::new(program);
        c.args(&command_argv[1..]);
        c
    } else if let Some(script) = run_script {
        let mut c = Command::new(&host_env.shell);
        c.arg("-c").arg(script);
        c
    } else {
        Command::new(&host_env.shell)
    };

    cmd.current_dir(cwd);
    apply_activation_env(&mut cmd, &plan)
        .map_err(|err| RunError::Internal(format!("applying devenv shell env: {err}")))?;

    let status = cmd
        .status()
        .map_err(|err| RunError::Internal(format!("launching devenv shell command: {err}")))?;
    Ok(status.code().unwrap_or(1))
}

fn cmd_devenv_tasks(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let Some(first) = args.first() else {
        return Err(RunError::Internal(
            "usage: devenv tasks <list|run> [names...] [--emit-lattice [PATH]] [--dry-run]".into(),
        ));
    };
    let subcmd = first.to_string_lossy();
    let rest = &args[1..];

    let devenv_nix_path = cwd.join("devenv.nix");
    if !devenv_nix_path.is_file() {
        return Err(RunError::Internal(format!(
            "no devenv.nix found in '{}' for `devenv tasks`",
            cwd.display()
        )));
    }
    let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
    let tasks = parse_devenv_tasks(&source)?;

    match subcmd.as_ref() {
        "list" => {
            if tasks.is_empty() {
                println!("No tasks defined in {}", devenv_nix_path.display());
                return Ok(0);
            }
            for task in tasks.values() {
                let mut meta_parts = Vec::new();
                if let Some(desc) = task.description.as_deref().filter(|d| !d.is_empty()) {
                    meta_parts.push(desc.to_string());
                }
                if !task.after.is_empty() {
                    meta_parts.push(format!("after=[{}]", task.after.join(", ")));
                }
                if !task.before.is_empty() {
                    meta_parts.push(format!("before=[{}]", task.before.join(", ")));
                }
                if meta_parts.is_empty() {
                    println!("{}", task.name);
                } else {
                    println!("{} — {}", task.name, meta_parts.join(" | "));
                }
            }
            Ok(0)
        }
        "run" => cmd_devenv_tasks_run(rest, &tasks, cwd, system),
        other => Err(RunError::Internal(format!(
            "unsupported `devenv tasks {other}` subcommand; expected `list` or `run`"
        ))),
    }
}

fn cmd_devenv_tasks_run(
    args: &[OsString],
    tasks: &BTreeMap<String, DevenvTask>,
    cwd: &Path,
    system: &str,
) -> Result<i32, RunError> {
    let mut emit_lattice: Option<Option<PathBuf>> = None;
    let mut dry_run = false;
    let mut targets: Vec<String> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if arg == "--dry-run" {
            dry_run = true;
            idx += 1;
        } else if arg == "--emit-lattice" {
            let next_is_path = args.get(idx + 1).is_some_and(|candidate| {
                let c = candidate.to_string_lossy();
                !c.starts_with('-') && !tasks.contains_key(c.as_ref())
            });
            if next_is_path {
                emit_lattice = Some(Some(PathBuf::from(&args[idx + 1])));
                idx += 2;
            } else {
                emit_lattice = Some(None);
                idx += 1;
            }
        } else if let Some(path_str) = arg.strip_prefix("--emit-lattice=") {
            if path_str.is_empty() {
                emit_lattice = Some(None);
            } else {
                emit_lattice = Some(Some(PathBuf::from(path_str)));
            }
            idx += 1;
        } else if arg == "--mode" {
            idx += 2;
        } else if arg.starts_with("--mode=") || arg == "--quiet" || arg == "-q" {
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(RunError::Internal(format!("unsupported flag '{arg}' for `devenv tasks run`")));
        } else {
            targets.push(arg.into_owned());
            idx += 1;
        }
    }

    if targets.is_empty() {
        return Err(RunError::Internal(
            "usage: devenv tasks run <names...> [--emit-lattice [PATH]] [--dry-run]".into(),
        ));
    }

    let order = resolve_task_dag(tasks, &targets)?;

    if let Some(maybe_path) = emit_lattice {
        let dag_ncl = render_tasks_lattice_dag(tasks, &order, cwd);
        match maybe_path {
            Some(path) => {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent).map_err(|err| {
                        RunError::Internal(format!("creating directory '{}': {err}", parent.display()))
                    })?;
                }
                fs::write(&path, dag_ncl.as_bytes()).map_err(|err| {
                    RunError::Internal(format!("writing Lattice DAG to '{}': {err}", path.display()))
                })?;
                println!("wrote Lattice task DAG ({} task(s)) to {}", order.len(), path.display());
            }
            None => {
                print!("{dag_ncl}");
            }
        }
        return Ok(0);
    }

    if dry_run {
        println!("Topological task plan ({} task(s)):", order.len());
        for (step, name) in order.iter().enumerate() {
            let desc = tasks
                .get(name)
                .and_then(|t| t.description.as_deref())
                .filter(|d| !d.is_empty())
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            println!("  {}. {name}{desc}", step + 1);
        }
        return Ok(0);
    }

    let activation_plan = try_load_optional_devenv_plan(cwd, system);

    if let Some(lattice_bin) = find_lattice_binary()
        && let Some(exit_code) =
            try_run_tasks_via_lattice(&lattice_bin, tasks, &order, cwd, activation_plan.as_ref())?
    {
        return Ok(exit_code);
    }

    execute_tasks_sequentially(tasks, &order, cwd, activation_plan.as_ref())
}

fn cmd_devenv_up(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let mut dry_run = false;
    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--dry-run" => dry_run = true,
            "--detach" | "-d" => {}
            other if other.starts_with('-') => {
                return Err(RunError::Internal(format!("unsupported flag '{other}' for `devenv up`")));
            }
            _ => {}
        }
    }

    let devenv_nix_path = cwd.join("devenv.nix");
    if !devenv_nix_path.is_file() {
        return Err(RunError::Internal(format!(
            "no devenv.nix found in '{}' for `devenv up`",
            cwd.display()
        )));
    }
    let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
    let processes = parse_devenv_processes(&source)?;
    if processes.is_empty() {
        println!("No processes defined in {}", devenv_nix_path.display());
        return Ok(0);
    }

    let plans = plan_devenv_processes_systemd(&processes, cwd);
    if dry_run {
        for plan in &plans {
            println!("{}", plan.render_command_line());
        }
        return Ok(0);
    }

    let activation_plan = try_load_optional_devenv_plan(cwd, system);
    run_processes_via_systemd(&plans, activation_plan.as_ref())
}

fn cmd_devenv_processes(args: &[OsString], cwd: &Path, system: &str) -> Result<i32, RunError> {
    let subcmd = args.first().map(|s| s.to_string_lossy());
    match subcmd.as_deref() {
        None | Some("list") => {
            let devenv_nix_path = cwd.join("devenv.nix");
            if !devenv_nix_path.is_file() {
                return Err(RunError::Internal(format!(
                    "no devenv.nix found in '{}' for `devenv processes`",
                    cwd.display()
                )));
            }
            let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
            let processes = parse_devenv_processes(&source)?;
            if processes.is_empty() {
                println!("No processes defined in {}", devenv_nix_path.display());
                return Ok(0);
            }
            let plans = plan_devenv_processes_systemd(&processes, cwd);
            for plan in &plans {
                let exec = processes
                    .get(&plan.name)
                    .map(|p| summarize_single_line(&p.exec))
                    .unwrap_or_default();
                println!("{} (unit={}): {exec}", plan.name, plan.unit_name);
            }
            Ok(0)
        }
        Some("up") => cmd_devenv_up(&args[1..], cwd, system),
        Some("down") | Some("stop") => {
            let devenv_nix_path = cwd.join("devenv.nix");
            if !devenv_nix_path.is_file() {
                return Err(RunError::Internal(format!(
                    "no devenv.nix found in '{}' for `devenv processes stop`",
                    cwd.display()
                )));
            }
            let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
            let processes = parse_devenv_processes(&source)?;
            let plans = plan_devenv_processes_systemd(&processes, cwd);
            for plan in &plans {
                stop_systemd_user_unit(&plan.unit_name);
            }
            Ok(0)
        }
        Some(other) => Err(RunError::Internal(format!(
            "unsupported `devenv processes {other}` subcommand; expected `list`, `up`, or `down`"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust `devenv.nix` Parser (Tasks & Processes)
// ---------------------------------------------------------------------------

/// Parse `tasks."<name>" = { ... };`, `tasks.<name> = { ... };`, `tasks.<name>.<field> = ...;`,
/// and `tasks = { ... };` declarations from a `devenv.nix` source string.
pub fn parse_devenv_tasks(devenv_nix: &str) -> Result<BTreeMap<String, DevenvTask>, RunError> {
    if devenv_nix.len() > MAX_DEVENV_NIX_BYTES {
        return Err(RunError::Internal(format!(
            "devenv.nix size {} bytes exceeds limit of {MAX_DEVENV_NIX_BYTES} bytes",
            devenv_nix.len()
        )));
    }
    let mut parser = NixAttrParser::new(devenv_nix);
    let mut tasks = BTreeMap::new();
    let mut processes = BTreeMap::new();
    parser.parse_module_top_level(&mut tasks, &mut processes)?;
    Ok(tasks)
}

/// Parse `processes.<name>.exec = ...;`, `processes."<name>" = { exec = ...; };`, and
/// `processes = { ... };` declarations from a `devenv.nix` source string.
pub fn parse_devenv_processes(devenv_nix: &str) -> Result<BTreeMap<String, DevenvProcess>, RunError> {
    if devenv_nix.len() > MAX_DEVENV_NIX_BYTES {
        return Err(RunError::Internal(format!(
            "devenv.nix size {} bytes exceeds limit of {MAX_DEVENV_NIX_BYTES} bytes",
            devenv_nix.len()
        )));
    }
    let mut parser = NixAttrParser::new(devenv_nix);
    let mut tasks = BTreeMap::new();
    let mut processes = BTreeMap::new();
    parser.parse_module_top_level(&mut tasks, &mut processes)?;
    processes.retain(|_, proc_def| !proc_def.exec.trim().is_empty());
    Ok(processes)
}

struct NixAttrParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> NixAttrParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn parse_module_top_level(
        &mut self,
        tasks: &mut BTreeMap<String, DevenvTask>,
        processes: &mut BTreeMap<String, DevenvProcess>,
    ) -> Result<(), RunError> {
        let mut guard = 0usize;
        loop {
            guard += 1;
            if guard > 64 {
                return Err(RunError::Eval("devenv.nix header nesting limit exceeded".into()));
            }
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Ok(());
            }

            // Skip optional `let ... in` block.
            if self.consume_keyword("let") {
                self.skip_let_to_in()?;
                continue;
            }

            // Skip optional `rec` before top-level attrset.
            if self.consume_keyword("rec") {
                continue;
            }

            // Skip lambda parameter headers: `{ ... }:`, `{ ... }@args:`, `args@{ ... }:`, `pkgs:`.
            if self.try_skip_lambda_header()? {
                continue;
            }

            // Handle parenthesized top-level expression `( ... )`.
            if self.peek() == Some(b'(') {
                self.pos += 1;
                continue;
            }

            if self.peek() == Some(b'{') {
                self.pos += 1;
                self.parse_top_level_attrset_body(tasks, processes, 0)?;
                return Ok(());
            }

            // Unrecognized top-level wrapper expression: nothing further to extract.
            return Ok(());
        }
    }

    fn parse_top_level_attrset_body(
        &mut self,
        tasks: &mut BTreeMap<String, DevenvTask>,
        processes: &mut BTreeMap<String, DevenvProcess>,
        depth: usize,
    ) -> Result<(), RunError> {
        if depth > MAX_NIX_NESTING_DEPTH {
            return Err(RunError::Eval("devenv.nix nesting depth exceeded".into()));
        }

        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Ok(());
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(());
            }
            if self.peek() == Some(b';') {
                self.pos += 1;
                continue;
            }
            if self.consume_keyword("inherit") {
                self.skip_until_semicolon()?;
                continue;
            }

            let Some(path) = self.try_parse_attrpath()? else {
                self.skip_until_semicolon()?;
                continue;
            };

            self.skip_ws_and_comments();
            if self.peek() != Some(b'=') {
                self.skip_until_semicolon()?;
                continue;
            }
            self.pos += 1; // consume '='
            self.skip_ws_and_comments();

            match path.first().map(String::as_str) {
                Some("tasks") => self.parse_tasks_binding(&path[1..], tasks, depth + 1)?,
                Some("processes") => self.parse_processes_binding(&path[1..], processes, depth + 1)?,
                _ => {
                    self.skip_until_semicolon()?;
                }
            }
        }
    }

    fn parse_tasks_binding(
        &mut self,
        subpath: &[String],
        tasks: &mut BTreeMap<String, DevenvTask>,
        depth: usize,
    ) -> Result<(), RunError> {
        if depth > MAX_NIX_NESTING_DEPTH {
            return Err(RunError::Eval("devenv.nix tasks nesting depth exceeded".into()));
        }
        match subpath {
            // `tasks = { "lab:check" = { ... }; build.exec = "..."; };`
            [] => {
                let _ = self.consume_keyword("rec");
                self.skip_ws_and_comments();
                if self.peek() != Some(b'{') {
                    self.skip_until_semicolon()?;
                    return Ok(());
                }
                self.pos += 1;
                loop {
                    self.skip_ws_and_comments();
                    if self.pos >= self.bytes.len() {
                        return Err(RunError::Eval("unterminated `tasks = { ... }` block in devenv.nix".into()));
                    }
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        self.consume_optional_semicolon();
                        return Ok(());
                    }
                    if self.consume_keyword("inherit") {
                        self.skip_until_semicolon()?;
                        continue;
                    }
                    let Some(inner_path) = self.try_parse_attrpath()? else {
                        self.skip_until_semicolon()?;
                        continue;
                    };
                    self.skip_ws_and_comments();
                    if self.peek() != Some(b'=') {
                        self.skip_until_semicolon()?;
                        continue;
                    }
                    self.pos += 1;
                    self.skip_ws_and_comments();
                    self.parse_tasks_binding(&inner_path, tasks, depth + 1)?;
                }
            }
            // `tasks."lab:check" = { description = "..."; after = [...]; exec = ''...''; };`
            [task_name] => {
                let _ = self.consume_keyword("rec");
                self.skip_ws_and_comments();
                if self.peek() != Some(b'{') {
                    self.skip_until_semicolon()?;
                    return Ok(());
                }
                self.pos += 1;
                let entry = get_or_insert_task(tasks, task_name)?;
                let mut task = entry.clone();
                self.parse_task_fields_attrset(&mut task)?;
                tasks.insert(task_name.clone(), task);
                self.consume_optional_semicolon();
                Ok(())
            }
            // `tasks."lab:check".exec = ''...'';`
            [task_name, field] => {
                let entry = get_or_insert_task(tasks, task_name)?;
                let mut task = entry.clone();
                self.parse_task_field_value(&mut task, field)?;
                tasks.insert(task_name.clone(), task);
                Ok(())
            }
            _ => {
                self.skip_until_semicolon()?;
                Ok(())
            }
        }
    }

    fn parse_task_fields_attrset(&mut self, task: &mut DevenvTask) -> Result<(), RunError> {
        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval(format!(
                    "unterminated attrset for devenv task '{}'",
                    task.name
                )));
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(());
            }
            if self.peek() == Some(b';') {
                self.pos += 1;
                continue;
            }
            if self.consume_keyword("inherit") {
                self.skip_until_semicolon()?;
                continue;
            }
            let Some(field_path) = self.try_parse_attrpath()? else {
                self.skip_until_semicolon()?;
                continue;
            };
            self.skip_ws_and_comments();
            if self.peek() != Some(b'=') {
                self.skip_until_semicolon()?;
                continue;
            }
            self.pos += 1;
            self.skip_ws_and_comments();
            if field_path.len() == 1 {
                self.parse_task_field_value(task, &field_path[0])?;
            } else {
                self.skip_until_semicolon()?;
            }
        }
    }

    fn parse_task_field_value(&mut self, task: &mut DevenvTask, field: &str) -> Result<(), RunError> {
        match field {
            "description" => {
                if let Some(s) = self.try_parse_string()? {
                    task.description = Some(s);
                }
                self.skip_until_semicolon()?;
            }
            "exec" => {
                if let Some(s) = self.try_parse_string()? {
                    task.exec = Some(s);
                }
                self.skip_until_semicolon()?;
            }
            "status" => {
                if let Some(s) = self.try_parse_string()? {
                    task.status = Some(s);
                }
                self.skip_until_semicolon()?;
            }
            "cwd" => {
                if let Some(s) = self.try_parse_string()? {
                    task.cwd = Some(s);
                }
                self.skip_until_semicolon()?;
            }
            "after" => {
                if let Some(items) = self.try_parse_string_list()? {
                    task.after = items;
                }
                self.skip_until_semicolon()?;
            }
            "before" => {
                if let Some(items) = self.try_parse_string_list()? {
                    task.before = items;
                }
                self.skip_until_semicolon()?;
            }
            _ => {
                self.skip_until_semicolon()?;
            }
        }
        Ok(())
    }

    fn parse_processes_binding(
        &mut self,
        subpath: &[String],
        processes: &mut BTreeMap<String, DevenvProcess>,
        depth: usize,
    ) -> Result<(), RunError> {
        if depth > MAX_NIX_NESTING_DEPTH {
            return Err(RunError::Eval("devenv.nix processes nesting depth exceeded".into()));
        }
        match subpath {
            // `processes = { web.exec = "..."; api = { exec = "..."; }; };`
            [] => {
                let _ = self.consume_keyword("rec");
                self.skip_ws_and_comments();
                if self.peek() != Some(b'{') {
                    self.skip_until_semicolon()?;
                    return Ok(());
                }
                self.pos += 1;
                loop {
                    self.skip_ws_and_comments();
                    if self.pos >= self.bytes.len() {
                        return Err(RunError::Eval("unterminated `processes = { ... }` block in devenv.nix".into()));
                    }
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        self.consume_optional_semicolon();
                        return Ok(());
                    }
                    if self.consume_keyword("inherit") {
                        self.skip_until_semicolon()?;
                        continue;
                    }
                    let Some(inner_path) = self.try_parse_attrpath()? else {
                        self.skip_until_semicolon()?;
                        continue;
                    };
                    self.skip_ws_and_comments();
                    if self.peek() != Some(b'=') {
                        self.skip_until_semicolon()?;
                        continue;
                    }
                    self.pos += 1;
                    self.skip_ws_and_comments();
                    self.parse_processes_binding(&inner_path, processes, depth + 1)?;
                }
            }
            // `processes."api" = { exec = ''...''; cwd = "..."; };`
            [proc_name] => {
                let _ = self.consume_keyword("rec");
                self.skip_ws_and_comments();
                if self.peek() != Some(b'{') {
                    self.skip_until_semicolon()?;
                    return Ok(());
                }
                self.pos += 1;
                let entry = get_or_insert_process(processes, proc_name)?;
                let mut proc_def = entry.clone();
                self.parse_process_fields_attrset(&mut proc_def)?;
                processes.insert(proc_name.clone(), proc_def);
                self.consume_optional_semicolon();
                Ok(())
            }
            // `processes.web.exec = "...";`
            [proc_name, field] => {
                let entry = get_or_insert_process(processes, proc_name)?;
                let mut proc_def = entry.clone();
                self.parse_process_field_value(&mut proc_def, field)?;
                processes.insert(proc_name.clone(), proc_def);
                Ok(())
            }
            _ => {
                self.skip_until_semicolon()?;
                Ok(())
            }
        }
    }

    fn parse_process_fields_attrset(&mut self, proc_def: &mut DevenvProcess) -> Result<(), RunError> {
        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval(format!(
                    "unterminated attrset for devenv process '{}'",
                    proc_def.name
                )));
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(());
            }
            if self.peek() == Some(b';') {
                self.pos += 1;
                continue;
            }
            if self.consume_keyword("inherit") {
                self.skip_until_semicolon()?;
                continue;
            }
            let Some(field_path) = self.try_parse_attrpath()? else {
                self.skip_until_semicolon()?;
                continue;
            };
            self.skip_ws_and_comments();
            if self.peek() != Some(b'=') {
                self.skip_until_semicolon()?;
                continue;
            }
            self.pos += 1;
            self.skip_ws_and_comments();
            if field_path.len() == 1 {
                self.parse_process_field_value(proc_def, &field_path[0])?;
            } else {
                self.skip_until_semicolon()?;
            }
        }
    }

    fn parse_process_field_value(&mut self, proc_def: &mut DevenvProcess, field: &str) -> Result<(), RunError> {
        match field {
            "exec" => {
                if let Some(s) = self.try_parse_string()? {
                    proc_def.exec = s;
                }
                self.skip_until_semicolon()?;
            }
            "cwd" => {
                if let Some(s) = self.try_parse_string()? {
                    proc_def.cwd = Some(s);
                }
                self.skip_until_semicolon()?;
            }
            _ => {
                self.skip_until_semicolon()?;
            }
        }
        Ok(())
    }

    // -- Low-level Nix lexer/scanner helpers --

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos.checked_add(offset)?).copied()
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => {
                    self.pos += 1;
                }
                b'#' => {
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.pos += 2;
                    while self.pos + 1 < self.bytes.len() {
                        if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                            self.pos += 2;
                            break;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn consume_keyword(&mut self, kw: &str) -> bool {
        let kw_bytes = kw.as_bytes();
        if self.bytes.len().saturating_sub(self.pos) < kw_bytes.len() {
            return false;
        }
        if &self.bytes[self.pos..self.pos + kw_bytes.len()] != kw_bytes {
            return false;
        }
        if let Some(next) = self.bytes.get(self.pos + kw_bytes.len())
            && is_nix_ident_continue(*next)
        {
            return false;
        }
        self.pos += kw_bytes.len();
        true
    }

    fn consume_optional_semicolon(&mut self) {
        self.skip_ws_and_comments();
        if self.peek() == Some(b';') {
            self.pos += 1;
        }
    }

    /// Detect and skip Nix lambda headers: `{ a, b, ... }:`, `{ a, ... }@args:`, `args@{ a, ... }:`, `pkgs:`.
    fn try_skip_lambda_header(&mut self) -> Result<bool, RunError> {
        let saved = self.pos;

        // Case 1: `ident :` or `ident @ { ... } :`
        if let Some(ident_end) = self.scan_ident_end(self.pos) {
            let mut probe = NixAttrParser {
                src: self.src,
                bytes: self.bytes,
                pos: ident_end,
            };
            probe.skip_ws_and_comments();
            if probe.peek() == Some(b':') && probe.peek_at(1) != Some(b':') {
                self.pos = probe.pos + 1;
                return Ok(true);
            }
            if probe.peek() == Some(b'@') {
                probe.pos += 1;
                probe.skip_ws_and_comments();
                if probe.peek() == Some(b'{') {
                    probe.skip_balanced_braces()?;
                    probe.skip_ws_and_comments();
                    if probe.peek() == Some(b':') {
                        self.pos = probe.pos + 1;
                        return Ok(true);
                    }
                }
            }
        }

        // Case 2: `{ ... }:` or `{ ... } @ ident :`
        if self.peek() == Some(b'{') {
            let mut probe = NixAttrParser {
                src: self.src,
                bytes: self.bytes,
                pos: self.pos,
            };
            probe.skip_balanced_braces()?;
            probe.skip_ws_and_comments();
            if probe.peek() == Some(b'@') {
                probe.pos += 1;
                probe.skip_ws_and_comments();
                if let Some(end) = probe.scan_ident_end(probe.pos) {
                    probe.pos = end;
                    probe.skip_ws_and_comments();
                }
            }
            if probe.peek() == Some(b':') {
                self.pos = probe.pos + 1;
                return Ok(true);
            }
        }

        self.pos = saved;
        Ok(false)
    }

    fn skip_let_to_in(&mut self) -> Result<(), RunError> {
        let mut let_depth = 1usize;
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;

        while self.pos < self.bytes.len() && let_depth > 0 {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated `let ... in` block in devenv.nix".into()));
            }
            match self.bytes[self.pos] {
                b'"' => {
                    let _ = self.parse_double_quoted_string()?;
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    let _ = self.parse_indented_string()?;
                }
                b'{' => {
                    brace_depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    self.pos += 1;
                }
                b'(' => {
                    paren_depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    self.pos += 1;
                }
                b'[' => {
                    bracket_depth += 1;
                    self.pos += 1;
                }
                b']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    self.pos += 1;
                }
                _ if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                    if self.consume_keyword("let") {
                        let_depth += 1;
                    } else if self.consume_keyword("in") {
                        let_depth -= 1;
                    } else if let Some(end) = self.scan_ident_end(self.pos) {
                        self.pos = end;
                    } else {
                        self.pos += 1;
                    }
                }
                _ => {
                    if let Some(end) = self.scan_ident_end(self.pos) {
                        self.pos = end;
                    } else {
                        self.pos += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn skip_balanced_braces(&mut self) -> Result<(), RunError> {
        if self.peek() != Some(b'{') {
            return Ok(());
        }
        self.pos += 1;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated `{ ... }` block in devenv.nix".into()));
            }
            match self.bytes[self.pos] {
                b'"' => {
                    let _ = self.parse_double_quoted_string()?;
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    let _ = self.parse_indented_string()?;
                }
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Ok(())
    }

    fn skip_until_semicolon(&mut self) -> Result<(), RunError> {
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;

        while self.pos < self.bytes.len() {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Ok(());
            }
            match self.bytes[self.pos] {
                b'"' => {
                    let _ = self.parse_double_quoted_string()?;
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    let _ = self.parse_indented_string()?;
                }
                b'{' => {
                    brace_depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                        // Do not consume the enclosing attrset's closing brace.
                        return Ok(());
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                    self.pos += 1;
                }
                b'(' => {
                    paren_depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    self.pos += 1;
                }
                b'[' => {
                    bracket_depth += 1;
                    self.pos += 1;
                }
                b']' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    self.pos += 1;
                }
                b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Ok(())
    }

    fn try_parse_attrpath(&mut self) -> Result<Option<Vec<String>>, RunError> {
        let mut segments = Vec::new();
        loop {
            self.skip_ws_and_comments();
            let seg = if self.peek() == Some(b'"') {
                self.parse_double_quoted_string()?
            } else if let Some(end) = self.scan_ident_end(self.pos) {
                let s = self.src[self.pos..end].to_string();
                self.pos = end;
                s
            } else {
                break;
            };
            segments.push(seg);
            self.skip_ws_and_comments();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if segments.is_empty() {
            Ok(None)
        } else {
            Ok(Some(segments))
        }
    }

    fn try_parse_string(&mut self) -> Result<Option<String>, RunError> {
        self.skip_ws_and_comments();
        match self.peek() {
            Some(b'"') => Ok(Some(self.parse_double_quoted_string()?)),
            Some(b'\'') if self.peek_at(1) == Some(b'\'') => Ok(Some(self.parse_indented_string()?)),
            _ => Ok(None),
        }
    }

    fn try_parse_string_list(&mut self) -> Result<Option<Vec<String>>, RunError> {
        self.skip_ws_and_comments();
        if self.peek() != Some(b'[') {
            return Ok(None);
        }
        self.pos += 1;
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated list `[ ... ]` in devenv.nix".into()));
            }
            match self.bytes[self.pos] {
                b']' => {
                    self.pos += 1;
                    return Ok(Some(items));
                }
                b'"' => {
                    items.push(self.parse_double_quoted_string()?);
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    items.push(self.parse_indented_string()?);
                }
                b'(' => {
                    self.skip_balanced_delim(b'(', b')')?;
                }
                b'{' => {
                    self.skip_balanced_braces()?;
                }
                b'[' => {
                    self.skip_balanced_delim(b'[', b']')?;
                }
                _ => {
                    // Skip non-string list tokens gracefully.
                    self.pos += 1;
                }
            }
        }
    }

    fn skip_balanced_delim(&mut self, open: u8, close: u8) -> Result<(), RunError> {
        if self.peek() != Some(open) {
            return Ok(());
        }
        self.pos += 1;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            self.skip_ws_and_comments();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated delimited expression in devenv.nix".into()));
            }
            match self.bytes[self.pos] {
                b'"' => {
                    let _ = self.parse_double_quoted_string()?;
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    let _ = self.parse_indented_string()?;
                }
                b if b == open => {
                    depth += 1;
                    self.pos += 1;
                }
                b if b == close => {
                    depth -= 1;
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Ok(())
    }

    fn parse_double_quoted_string(&mut self) -> Result<String, RunError> {
        if self.peek() != Some(b'"') {
            return Err(RunError::Eval("expected opening '\"' in devenv.nix".into()));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' if self.pos + 1 < self.bytes.len() => {
                    let next = self.bytes[self.pos + 1];
                    match next {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'$' => out.push('$'),
                        other => out.push(char::from(other)),
                    }
                    self.pos += 2;
                }
                b'$' if self.peek_at(1) == Some(b'{') => {
                    let interp = self.consume_interpolation()?;
                    out.push_str(&interp);
                }
                _ => {
                    let ch = self.next_char();
                    out.push(ch);
                }
            }
        }
        Err(RunError::Eval("unterminated double-quoted string in devenv.nix".into()))
    }

    fn parse_indented_string(&mut self) -> Result<String, RunError> {
        if self.peek() != Some(b'\'') || self.peek_at(1) != Some(b'\'') {
            return Err(RunError::Eval("expected opening `''` in devenv.nix".into()));
        }
        self.pos += 2;
        let mut raw = String::new();

        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'\'' && self.peek_at(1) == Some(b'\'') {
                // Check Nix indented-string escapes: `'''`, `''$`, `''\<ch>`.
                match self.peek_at(2) {
                    Some(b'\'') => {
                        raw.push_str("''");
                        self.pos += 3;
                        continue;
                    }
                    Some(b'$') => {
                        raw.push('$');
                        self.pos += 3;
                        continue;
                    }
                    Some(b'\\') if self.pos + 3 < self.bytes.len() => {
                        match self.bytes[self.pos + 3] {
                            b'n' => raw.push('\n'),
                            b'r' => raw.push('\r'),
                            b't' => raw.push('\t'),
                            other => raw.push(char::from(other)),
                        }
                        self.pos += 4;
                        continue;
                    }
                    _ => {
                        self.pos += 2;
                        return Ok(strip_nix_indented_string(&raw));
                    }
                }
            }

            if self.bytes[self.pos] == b'$' && self.peek_at(1) == Some(b'{') {
                let interp = self.consume_interpolation()?;
                raw.push_str(&interp);
                continue;
            }

            let ch = self.next_char();
            raw.push(ch);
        }

        Err(RunError::Eval("unterminated `''...''` multiline string in devenv.nix".into()))
    }

    /// Consume `${ ... }` interpolation including nested braces/strings and return verbatim source.
    fn consume_interpolation(&mut self) -> Result<String, RunError> {
        let start = self.pos;
        if self.peek() != Some(b'$') || self.peek_at(1) != Some(b'{') {
            return Err(RunError::Eval("expected `${` interpolation in devenv.nix".into()));
        }
        self.pos += 2;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            match self.bytes[self.pos] {
                b'"' => {
                    let _ = self.parse_double_quoted_string()?;
                }
                b'\'' if self.peek_at(1) == Some(b'\'') => {
                    let _ = self.parse_indented_string()?;
                }
                b'#' => {
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        if depth != 0 {
            return Err(RunError::Eval("unterminated `${...}` interpolation in devenv.nix".into()));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    fn scan_ident_end(&self, start: usize) -> Option<usize> {
        let first = *self.bytes.get(start)?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        let mut end = start + 1;
        while end < self.bytes.len() && is_nix_ident_continue(self.bytes[end]) {
            end += 1;
        }
        Some(end)
    }

    fn next_char(&mut self) -> char {
        let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
        self.pos += ch.len_utf8();
        ch
    }
}

fn is_nix_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
}

fn strip_nix_indented_string(raw: &str) -> String {
    // Strip a single immediate newline after opening `''`.
    let body = raw
        .strip_prefix("\r\n")
        .or_else(|| raw.strip_prefix('\n'))
        .unwrap_or(raw);

    let mut lines: Vec<&str> = body.split('\n').collect();
    // If the final line before closing `''` contains only horizontal spaces/tabs, drop it.
    if let Some(last) = lines.last()
        && last.bytes().all(|b| b == b' ' || b == b'\t' || b == b'\r')
    {
        lines.pop();
    }

    let min_indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.bytes().take_while(|&b| b == b' ').count())
        .min()
        .unwrap_or(0);

    let mut out = String::with_capacity(body.len());
    for (idx, line) in lines.iter().enumerate() {
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        let drop_n = min_indent.min(stripped.bytes().take_while(|&b| b == b' ').count());
        out.push_str(&stripped[drop_n..]);
        if idx + 1 < lines.len() {
            out.push('\n');
        }
    }
    out
}

fn get_or_insert_task<'a>(
    tasks: &'a mut BTreeMap<String, DevenvTask>,
    name: &str,
) -> Result<&'a mut DevenvTask, RunError> {
    if !tasks.contains_key(name) && tasks.len() >= MAX_TASKS_COUNT {
        return Err(RunError::Internal(format!(
            "devenv.nix task count exceeds limit of {MAX_TASKS_COUNT}"
        )));
    }
    Ok(tasks.entry(name.to_string()).or_insert_with(|| DevenvTask {
        name: name.to_string(),
        ..DevenvTask::default()
    }))
}

fn get_or_insert_process<'a>(
    processes: &'a mut BTreeMap<String, DevenvProcess>,
    name: &str,
) -> Result<&'a mut DevenvProcess, RunError> {
    if !processes.contains_key(name) && processes.len() >= MAX_PROCESSES_COUNT {
        return Err(RunError::Internal(format!(
            "devenv.nix process count exceeds limit of {MAX_PROCESSES_COUNT}"
        )));
    }
    Ok(processes.entry(name.to_string()).or_insert_with(|| DevenvProcess {
        name: name.to_string(),
        ..DevenvProcess::default()
    }))
}

// ---------------------------------------------------------------------------
// Task DAG Resolver & Typed Lattice Nickel Emitter
// ---------------------------------------------------------------------------

/// Resolve transitive `after` and `before` dependencies for `targets` in deterministic
/// topological order, returning a clear error on missing tasks or dependency cycles.
///
/// Edge orientation:
/// - If `T` declares `after = ["D"]`, then `D` must run before `T` (`D -> T`).
/// - If `T` declares `before = ["S"]`, then `T` must run before `S` (`T -> S`).
///
/// Built-in devenv virtual lifecycle hooks (`devenv:*`, `processes:*`) that are not explicitly
/// declared in `tasks` are ignored gracefully.
pub fn resolve_task_dag(
    tasks: &BTreeMap<String, DevenvTask>,
    targets: &[String],
) -> Result<Vec<String>, RunError> {
    if tasks.is_empty() && targets.is_empty() {
        return Ok(Vec::new());
    }

    for target in targets {
        if !tasks.contains_key(target) {
            return Err(RunError::Internal(format!("unknown devenv task '{target}'")));
        }
    }

    // Build full prerequisite map `prereqs[node] = { nodes that must run before `node` }`.
    let mut all_prereqs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in tasks.keys() {
        all_prereqs.insert(name.clone(), BTreeSet::new());
    }

    for (name, task) in tasks {
        for dep in &task.after {
            if tasks.contains_key(dep) {
                if let Some(set) = all_prereqs.get_mut(name) {
                    set.insert(dep.clone());
                }
            } else if !is_virtual_devenv_hook(dep) {
                return Err(RunError::Internal(format!(
                    "devenv task '{name}' declares `after = [\"{dep}\"]`, but task '{dep}' is not defined"
                )));
            }
        }
        for succ in &task.before {
            if tasks.contains_key(succ) {
                if let Some(set) = all_prereqs.get_mut(succ) {
                    set.insert(name.clone());
                }
            } else if !is_virtual_devenv_hook(succ) {
                return Err(RunError::Internal(format!(
                    "devenv task '{name}' declares `before = [\"{succ}\"]`, but task '{succ}' is not defined"
                )));
            }
        }
    }

    // Determine selected subgraph: all tasks if `targets` is empty, otherwise transitive closure
    // of prerequisites reaching `targets`.
    let mut selected: BTreeSet<String> = BTreeSet::new();
    if targets.is_empty() {
        selected.extend(tasks.keys().cloned());
    } else {
        let mut queue: VecDeque<String> = VecDeque::new();
        for target in targets {
            if selected.insert(target.clone()) {
                queue.push_back(target.clone());
            }
        }
        while let Some(node) = queue.pop_front() {
            if let Some(deps) = all_prereqs.get(&node) {
                for dep in deps {
                    if selected.insert(dep.clone()) {
                        queue.push_back(dep.clone());
                    }
                }
            }
        }
    }

    // Kahn's topological sort over `selected` using a BTreeSet ready queue for deterministic
    // lexicographical tie-breaking.
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for node in &selected {
        in_degree.insert(node.clone(), 0);
        dependents.insert(node.clone(), Vec::new());
    }

    for node in &selected {
        if let Some(deps) = all_prereqs.get(node) {
            for dep in deps {
                if selected.contains(dep) {
                    if let Some(deg) = in_degree.get_mut(node) {
                        *deg += 1;
                    }
                    if let Some(children) = dependents.get_mut(dep) {
                        children.push(node.clone());
                    }
                }
            }
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter_map(|(name, &deg)| if deg == 0 { Some(name.clone()) } else { None })
        .collect();
    let mut order = Vec::with_capacity(selected.len());

    while let Some(next) = ready.pop_first() {
        order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }

    if order.len() != selected.len() {
        let cycle_nodes: Vec<String> = in_degree
            .into_iter()
            .filter_map(|(name, deg)| if deg > 0 { Some(name) } else { None })
            .collect();
        return Err(RunError::Internal(format!(
            "dependency cycle detected among devenv tasks: {}",
            cycle_nodes.join(" -> ")
        )));
    }

    Ok(order)
}

fn is_virtual_devenv_hook(name: &str) -> bool {
    name.starts_with("devenv:") || name.starts_with("processes:")
}

/// Render a valid typed Lattice Nickel (`.ncl`) workflow DAG for the selected `devenv` tasks.
///
/// The emitted workflow defines typed Nickel contracts (`Port`, `Node`, `Edge`, `EnvVar`,
/// `SecretEnvVar`, `NodeConfig`, `Meta`, `Workflow`), a declarative `depends_on` table, and
/// `nodes`/`edges`/`configs` (`command`) conforming to Lattice's Choregraph & `PortableWorkflow`
/// contract so it can be directly imported and executed by `lattice import` + `lattice run`.
pub fn render_tasks_lattice_dag(
    tasks: &BTreeMap<String, DevenvTask>,
    order: &[String],
    project_dir: &Path,
) -> String {
    let workflow_name = lattice_workflow_name(project_dir, order);
    let cwd_str = project_dir.to_string_lossy();

    let mut id_by_name: BTreeMap<&str, u64> = BTreeMap::new();
    for (idx, name) in order.iter().enumerate() {
        id_by_name.insert(name.as_str(), (idx as u64) + 1);
    }

    // Collect direct dependencies restricted to `order`.
    let mut deps_by_name: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for name in order {
        deps_by_name.insert(name.as_str(), BTreeSet::new());
    }
    for name in order {
        if let Some(task) = tasks.get(name) {
            for dep in &task.after {
                if id_by_name.contains_key(dep.as_str())
                    && let Some(set) = deps_by_name.get_mut(name.as_str())
                {
                    set.insert(dep.clone());
                }
            }
            for succ in &task.before {
                if id_by_name.contains_key(succ.as_str())
                    && let Some(set) = deps_by_name.get_mut(succ.as_str())
                {
                    set.insert(name.clone());
                }
            }
        }
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Generated by mantle zero-Nix devenv tasks -> Lattice Nickel DAG compiler."
    );
    let _ = writeln!(out, "# Project: {}", cwd_str);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "let Port = {{ id | Number, label | String, type_tag | String }} in"
    );
    let _ = writeln!(
        out,
        "let Node = {{ id | Number, label | String, x | Number, y | Number, input_ports | Array Port, output_ports | Array Port }} in"
    );
    let _ = writeln!(out, "let Edge = {{ source | Number, target | Number }} in");
    let _ = writeln!(out, "let EnvVar = {{ key | String, value | String }} in");
    let _ = writeln!(
        out,
        "let SecretEnvVar = {{ name | String, provider | String, key | String, field | Array String }} in"
    );
    let _ = writeln!(
        out,
        "let NodeConfig = {{ node_id | Number, kind | String, command | String, cwd | Array String, env | Array EnvVar, secret_env | Array SecretEnvVar, http_method | String, url | String, headers | Array EnvVar, body | Array String, file_operation | String, file_path | String, file_content | Array String, overwrite | Bool, allowed_roots | Array String, timeout_secs | Number, pipe_stdin | Bool }} in"
    );
    let _ = writeln!(
        out,
        "let Meta = {{ name | String, description | String, created | String, modified | String }} in"
    );
    let _ = writeln!(
        out,
        "let Workflow = {{ meta | Meta, nodes | Array Node, edges | Array Edge, configs | Array NodeConfig }} in"
    );

    let _ = writeln!(out, "let shell_defaults = {{");
    let _ = writeln!(out, "  kind = \"shell\",");
    let _ = writeln!(out, "  cwd = [{}],", nickel_string(&cwd_str));
    let _ = writeln!(out, "  env = [],");
    let _ = writeln!(out, "  secret_env = [],");
    let _ = writeln!(out, "  http_method = \"\",");
    let _ = writeln!(out, "  url = \"\",");
    let _ = writeln!(out, "  headers = [],");
    let _ = writeln!(out, "  body = [],");
    let _ = writeln!(out, "  file_operation = \"\",");
    let _ = writeln!(out, "  file_path = \"\",");
    let _ = writeln!(out, "  file_content = [],");
    let _ = writeln!(out, "  overwrite = false,");
    let _ = writeln!(out, "  allowed_roots = [],");
    let _ = writeln!(out, "  timeout_secs = {DEFAULT_LATTICE_TIMEOUT_SECS},");
    let _ = writeln!(out, "  pipe_stdin = false,");
    let _ = writeln!(out, "}} in");
    let _ = writeln!(
        out,
        "let shell_config = fun config_node_id config_command => shell_defaults & {{ node_id = config_node_id, command = config_command }} in"
    );

    // Declarative `depends_on` summary binding for readability and static inspection.
    let _ = writeln!(out, "let depends_on = {{");
    for name in order {
        let deps_rendered = deps_by_name
            .get(name.as_str())
            .map(|set| {
                set.iter()
                    .map(|d| nickel_string(d))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let _ = writeln!(out, "  {} = [{deps_rendered}],", nickel_string(name));
    }
    let _ = writeln!(out, "}} in");

    let mut edges: Vec<(u64, u64)> = Vec::new();

    let _ = writeln!(out, "(");
    let _ = writeln!(out, "{{");
    let _ = writeln!(out, "  meta = {{");
    let _ = writeln!(out, "    name = {},", nickel_string(&workflow_name));
    let _ = writeln!(
        out,
        "    description = {},",
        nickel_string(&format!("devenv tasks DAG ({})", order.join(", ")))
    );
    let _ = writeln!(out, "    created = \"{WORKFLOW_EPOCH_TIMESTAMP}\",");
    let _ = writeln!(out, "    modified = \"{WORKFLOW_EPOCH_TIMESTAMP}\",");
    let _ = writeln!(out, "  }},");

    let _ = writeln!(out, "  nodes = [");
    for (idx, name) in order.iter().enumerate() {
        let node_id = (idx as u64) + 1;
        let port_base = node_id * 1000;
        let stdout_port = port_base + 1;
        let stderr_port = port_base + 2;
        let exit_port = port_base + 3;
        let deps: Vec<&String> = deps_by_name
            .get(name.as_str())
            .map(|s| s.iter().collect())
            .unwrap_or_default();

        let _ = writeln!(out, "    {{");
        let _ = writeln!(out, "      id = {node_id},");
        let _ = writeln!(out, "      label = {},", nickel_string(name));
        let _ = writeln!(out, "      x = {},", idx * 28);
        let _ = writeln!(out, "      y = 0,");
        let _ = writeln!(out, "      input_ports = [");
        if deps.is_empty() {
            let _ = writeln!(
                out,
                "        {{ id = {}, label = \"stdin\", type_tag = \"string\" }},",
                port_base + 10
            );
        } else {
            for (dep_idx, dep_name) in deps.iter().enumerate() {
                let in_port = port_base + 10 + (dep_idx as u64);
                let _ = writeln!(
                    out,
                    "        {{ id = {in_port}, label = {}, type_tag = \"string\" }},",
                    nickel_string(&format!("dep:{dep_name}"))
                );
                if let Some(&src_node_id) = id_by_name.get(dep_name.as_str()) {
                    let src_stdout = src_node_id * 1000 + 1;
                    edges.push((src_stdout, in_port));
                }
            }
        }
        let _ = writeln!(out, "      ],");
        let _ = writeln!(out, "      output_ports = [");
        let _ = writeln!(
            out,
            "        {{ id = {stdout_port}, label = \"stdout\", type_tag = \"string\" }},"
        );
        let _ = writeln!(
            out,
            "        {{ id = {stderr_port}, label = \"stderr\", type_tag = \"string\" }},"
        );
        let _ = writeln!(
            out,
            "        {{ id = {exit_port}, label = \"exit\", type_tag = \"exitcode\" }},"
        );
        let _ = writeln!(out, "      ],");
        let _ = writeln!(out, "    }},");
    }
    let _ = writeln!(out, "  ],");

    let _ = writeln!(out, "  edges = [");
    for (src, dst) in &edges {
        let _ = writeln!(out, "    {{ source = {src}, target = {dst} }},");
    }
    let _ = writeln!(out, "  ],");

    let _ = writeln!(out, "  configs = [");
    for (idx, name) in order.iter().enumerate() {
        let node_id = (idx as u64) + 1;
        let command = render_task_shell_command(tasks.get(name));
        let _ = writeln!(out, "    shell_config {node_id} {},", nickel_string(&command));
    }
    let _ = writeln!(out, "  ],");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, ") | Workflow");

    out
}

fn lattice_workflow_name(project_dir: &Path, order: &[String]) -> String {
    let repo_hash = short_repo_hash(project_dir);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.devenv.tasks.v1\0");
    for name in order {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
    }
    let plan_hash = &hasher.finalize().to_hex()[..8];
    format!("devenv-tasks-{repo_hash}-{plan_hash}")
}

fn render_task_shell_command(task: Option<&DevenvTask>) -> String {
    let Some(task) = task else {
        return ":".to_string();
    };
    let exec_body = task
        .exec
        .as_deref()
        .map(sanitize_nix_interpolations_for_shell)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ":".to_string());

    if let Some(status_cmd) = task
        .status
        .as_deref()
        .map(sanitize_nix_interpolations_for_shell)
        .filter(|s| !s.trim().is_empty())
    {
        format!("if ({status_cmd}); then\n  :\nelse\n{exec_body}\nfi")
    } else {
        exec_body
    }
}

/// Replace unresolved Nix dotted interpolations (e.g. `${environment.shellHook}`,
/// `${config.devenv.state}`) with benign shell comments so bash does not abort with
/// `bad substitution` when running in zero-Nix mode.
fn sanitize_nix_interpolations_for_shell(script: &str) -> String {
    let mut out = String::with_capacity(script.len());
    let bytes = script.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'$' && bytes.get(pos + 1) == Some(&b'{') {
            let mut end = pos + 2;
            let mut depth = 1usize;
            while end < bytes.len() && depth > 0 {
                match bytes[end] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if depth == 0 {
                let inner = &script[pos + 2..end - 1];
                if looks_like_nix_attr_interpolation(inner) {
                    out.push_str(": # nix-interp: ");
                    out.push_str(inner);
                    pos = end;
                    continue;
                }
            }
        }
        let ch = script[pos..].chars().next().unwrap_or('\0');
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

fn looks_like_nix_attr_interpolation(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() || !trimmed.contains('.') {
        return false;
    }
    // Bash parameter expansions use `:`, `-`, `+`, `?`, `=`, `%`, `#`, `/`, `^`, `,` —
    // a pure Nix dotted attrpath like `environment.shellHook` or `config.devenv.state` only
    // contains identifier characters and dots.
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn nickel_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let bytes = value.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                out.push_str("\\\\");
                i += 1;
            }
            b'"' => {
                out.push_str("\\\"");
                i += 1;
            }
            b'\n' => {
                out.push_str("\\n");
                i += 1;
            }
            b'\r' => {
                out.push_str("\\r");
                i += 1;
            }
            b'\t' => {
                out.push_str("\\t");
                i += 1;
            }
            b'%' if bytes.get(i + 1) == Some(&b'{') => {
                // Escape Nickel string interpolation sequence `%{`.
                out.push_str("\\%{");
                i += 2;
            }
            _ => {
                let ch = value[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// `devenv up` / `systemd-run --user` Planner & Runner
// ---------------------------------------------------------------------------

/// Build deterministic transient `systemd-run --user` launch plans for every parsed process.
pub fn plan_devenv_processes_systemd(
    processes: &BTreeMap<String, DevenvProcess>,
    project_dir: &Path,
) -> Vec<SystemdProcessPlan> {
    let repo_hash = short_repo_hash(project_dir);
    let mut plans = Vec::with_capacity(processes.len());

    for proc_def in processes.values() {
        let unit_suffix = sanitize_systemd_unit_fragment(&proc_def.name);
        let unit_name = format!("mantle-devenv-{repo_hash}-{unit_suffix}");
        let work_dir = match proc_def.cwd.as_deref() {
            Some(rel) if !rel.is_empty() => {
                let p = Path::new(rel);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    project_dir.join(p)
                }
            }
            _ => project_dir.to_path_buf(),
        };
        let sanitized_exec = sanitize_nix_interpolations_for_shell(&proc_def.exec);
        let args = vec![
            "--user".to_string(),
            "--collect".to_string(),
            format!("--unit={unit_name}"),
            format!("--working-directory={}", work_dir.display()),
            format!("--description=mantle devenv process {}", proc_def.name),
            "--".to_string(),
            "bash".to_string(),
            "-c".to_string(),
            sanitized_exec,
        ];
        plans.push(SystemdProcessPlan {
            name: proc_def.name.clone(),
            unit_name,
            program: "systemd-run".to_string(),
            args,
        });
    }

    plans
}

fn short_repo_hash(project_dir: &Path) -> String {
    let canonical = fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let digest = blake3::hash(canonical.to_string_lossy().as_bytes()).to_hex();
    digest[..8].to_string()
}

fn sanitize_systemd_unit_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "proc".to_string()
    } else {
        trimmed.to_string()
    }
}

struct SystemdUnitCleanupGuard {
    units: Vec<String>,
}

impl Drop for SystemdUnitCleanupGuard {
    fn drop(&mut self) {
        for unit in &self.units {
            stop_systemd_user_unit(unit);
        }
    }
}

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_shutdown_signal_handlers() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    // SAFETY: `handle_shutdown_signal` only performs an async-signal-safe atomic store.
    unsafe {
        let handler = handle_shutdown_signal as *const () as libc::sighandler_t;
        let _ = libc::signal(libc::SIGINT, handler);
        let _ = libc::signal(libc::SIGTERM, handler);
    }
}

fn run_processes_via_systemd(
    plans: &[SystemdProcessPlan],
    activation_plan: Option<&ActivationPlan>,
) -> Result<i32, RunError> {
    install_shutdown_signal_handlers();

    let mut guard = SystemdUnitCleanupGuard { units: Vec::new() };
    let mut children: Vec<(String, Child)> = Vec::with_capacity(plans.len());

    for plan in plans {
        let mut cmd = Command::new(&plan.program);
        // Pass `--wait` so each child tracks its transient unit's lifetime cleanly.
        cmd.arg("--user")
            .arg("--wait")
            .arg("--collect")
            .arg(format!("--unit={}", plan.unit_name));
        if let Some(act) = activation_plan {
            if let Ok(joined_path) = std::env::join_paths(&act.path) {
                cmd.arg(format!("--setenv=PATH={}", joined_path.to_string_lossy()));
            }
            for (k, v) in &act.env {
                if k != "PATH" && !v.contains('\0') {
                    cmd.arg(format!("--setenv={k}={v}"));
                }
            }
        }
        // Append the remaining args after `--user`, `--collect`, `--unit=...`.
        for arg in plan.args.iter().skip(3) {
            cmd.arg(arg);
        }

        let child = cmd.spawn().map_err(|err| {
            RunError::Internal(format!(
                "spawning systemd-run unit '{}' for process '{}': {err}",
                plan.unit_name, plan.name
            ))
        })?;
        guard.units.push(plan.unit_name.clone());
        children.push((plan.name.clone(), child));
    }

    let mut exit_code = 0i32;
    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            // Drop guard stops all started systemd units cleanly.
            drop(guard);
            for (_, child) in &mut children {
                let _ = child.wait();
            }
            return Ok(130);
        }

        let mut any_running = false;
        for (_, child) in &mut children {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() && exit_code == 0 {
                        exit_code = status.code().unwrap_or(1);
                    }
                }
                Ok(None) => {
                    any_running = true;
                }
                Err(_) => {}
            }
        }

        if !any_running {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // All processes exited naturally; no need to stop already-exited units.
    guard.units.clear();
    Ok(exit_code)
}

fn stop_systemd_user_unit(unit_name: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", unit_name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

// ---------------------------------------------------------------------------
// `nix` & `nix-shell` Compat Argument Translator
// ---------------------------------------------------------------------------

/// Translate a `nix` or `nix-shell` CLI invocation into a structured [`NixCompatAction`].
pub fn translate_nix_compat_args(program: &str, args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let prog_name = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(program);

    match prog_name {
        "nix-shell" => translate_nix_shell_args(args),
        "nix" => translate_nix_cli_args(args),
        other => Err(RunError::Internal(format!(
            "unsupported compat shim program '{other}'; expected 'nix' or 'nix-shell'"
        ))),
    }
}

fn translate_nix_shell_args(args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let mut pure = false;
    let mut saw_packages_flag = false;
    let mut packages: Vec<String> = Vec::new();
    let mut command: Vec<OsString> = Vec::new();
    let mut raw_passthrough: Vec<OsString> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--version" | "-V" => return Ok(NixCompatAction::Version),
            "--pure" => {
                pure = true;
                raw_passthrough.push(OsString::from("--ignore-environment"));
                idx += 1;
            }
            "--impure" => {
                pure = false;
                idx += 1;
            }
            "-p" | "--packages" => {
                saw_packages_flag = true;
                idx += 1;
                while idx < args.len() {
                    let pkg = args[idx].to_string_lossy();
                    if pkg.starts_with('-') {
                        break;
                    }
                    packages.push(strip_nixpkgs_prefix(&pkg));
                    idx += 1;
                }
            }
            "--run" | "--command" => {
                if idx + 1 >= args.len() {
                    return Err(RunError::Internal(format!("`nix-shell {arg}` requires a command string")));
                }
                let script = args[idx + 1].clone();
                command = vec![OsString::from("sh"), OsString::from("-c"), script.clone()];
                raw_passthrough.push(OsString::from("--run"));
                raw_passthrough.push(script);
                idx += 2;
            }
            "-I" | "--include" | "--keep" | "-k" | "--attr" | "-A" => {
                idx += 2;
            }
            "--arg" | "--argstr" => {
                idx += 3;
            }
            _ if arg.starts_with("--packages=") => {
                saw_packages_flag = true;
                if let Some(rest) = arg.strip_prefix("--packages=") {
                    for pkg in rest.split_whitespace() {
                        packages.push(strip_nixpkgs_prefix(pkg));
                    }
                }
                idx += 1;
            }
            _ if arg.starts_with("--run=") => {
                if let Some(script) = arg.strip_prefix("--run=") {
                    let s = OsString::from(script);
                    command = vec![OsString::from("sh"), OsString::from("-c"), s.clone()];
                    raw_passthrough.push(OsString::from("--run"));
                    raw_passthrough.push(s);
                }
                idx += 1;
            }
            _ if arg.starts_with("--command=") => {
                if let Some(script) = arg.strip_prefix("--command=") {
                    let s = OsString::from(script);
                    command = vec![OsString::from("sh"), OsString::from("-c"), s.clone()];
                    raw_passthrough.push(OsString::from("--run"));
                    raw_passthrough.push(s);
                }
                idx += 1;
            }
            _ if arg.starts_with("-p") && arg.len() > 2 => {
                saw_packages_flag = true;
                packages.push(strip_nixpkgs_prefix(&arg[2..]));
                idx += 1;
            }
            _ => {
                raw_passthrough.push(args[idx].clone());
                idx += 1;
            }
        }
    }

    if saw_packages_flag {
        Ok(NixCompatAction::AdhocShell {
            packages,
            command,
            pure,
        })
    } else {
        Ok(NixCompatAction::Develop {
            args: raw_passthrough,
        })
    }
}

fn translate_nix_cli_args(args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--version" | "-V" => return Ok(NixCompatAction::Version),
            "--extra-experimental-features" | "--experimental-features" | "--store" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            "--impure"
            | "--no-warn-dirty"
            | "--accept-flake-config"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "-L"
            | "--print-build-logs"
            | "--offline"
            | "--refresh" => {
                idx += 1;
            }
            _ if arg.starts_with("--extra-experimental-features=")
                || arg.starts_with("--experimental-features=")
                || arg.starts_with("--store=") =>
            {
                idx += 1;
            }
            _ => break,
        }
    }

    let Some(subcmd_os) = args.get(idx) else {
        return Ok(NixCompatAction::PassthroughError {
            subcommand: String::new(),
            hint: "no `nix` subcommand provided; supported compat subcommands: develop, print-dev-env, shell, run, --version"
                .to_string(),
        });
    };

    let subcmd = subcmd_os.to_string_lossy().into_owned();
    let rest = &args[idx + 1..];

    match subcmd.as_str() {
        "version" => Ok(NixCompatAction::Version),
        "develop" => Ok(NixCompatAction::Develop { args: rest.to_vec() }),
        "print-dev-env" => translate_nix_print_dev_env(rest),
        "shell" => translate_nix_adhoc_shell(rest),
        "run" => translate_nix_adhoc_run(rest),
        other => Ok(NixCompatAction::PassthroughError {
            subcommand: other.to_string(),
            hint: nix_unsupported_subcommand_hint(other),
        }),
    }
}

fn translate_nix_print_dev_env(args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let mut json = false;
    let mut flake_ref: Option<String> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--json" => {
                json = true;
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--profile" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            "--impure" | "--no-warn-dirty" | "--quiet" | "-q" | "--offline" | "--refresh" => {
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                if flake_ref.is_none() {
                    flake_ref = Some(arg.into_owned());
                }
                idx += 1;
            }
        }
    }

    Ok(NixCompatAction::PrintDevEnv { json, flake_ref })
}

fn translate_nix_adhoc_shell(args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let mut packages: Vec<String> = Vec::new();
    let mut command: Vec<OsString> = Vec::new();
    let mut pure = false;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "-i" | "--ignore-environment" | "--pure" => {
                pure = true;
                idx += 1;
            }
            "-c" | "--command" => {
                command.extend_from_slice(&args[idx + 1..]);
                break;
            }
            "--" => {
                command.extend_from_slice(&args[idx + 1..]);
                break;
            }
            "-k" | "--keep" | "-u" | "--unset" | "--extra-experimental-features" | "--experimental-features" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            "--impure" | "--no-warn-dirty" | "--quiet" | "-q" | "--offline" | "--refresh" => {
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                packages.push(strip_nixpkgs_prefix(&arg));
                idx += 1;
            }
        }
    }

    Ok(NixCompatAction::AdhocShell {
        packages,
        command,
        pure,
    })
}

fn translate_nix_adhoc_run(args: &[OsString]) -> Result<NixCompatAction, RunError> {
    let mut package: Option<String> = None;
    let mut run_args: Vec<OsString> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if arg == "--" {
            run_args.extend_from_slice(&args[idx + 1..]);
            break;
        }
        if package.is_some() {
            run_args.extend_from_slice(&args[idx..]);
            break;
        }
        match arg.as_ref() {
            "--extra-experimental-features" | "--experimental-features" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            "--impure" | "--no-warn-dirty" | "--quiet" | "-q" | "--offline" | "--refresh" => {
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                package = Some(strip_nixpkgs_prefix(&arg));
                idx += 1;
            }
        }
    }

    let Some(package) = package else {
        return Err(RunError::Internal(
            "`nix run` requires an installable (e.g. `nix run nixpkgs#jq -- --version`)".into(),
        ));
    };

    Ok(NixCompatAction::AdhocRun {
        package,
        args: run_args,
    })
}

fn strip_nixpkgs_prefix(installable: &str) -> String {
    if let Some(rest) = installable.strip_prefix("flake:nixpkgs#") {
        rest.to_string()
    } else if let Some(rest) = installable.strip_prefix("nixpkgs#") {
        rest.to_string()
    } else {
        installable.to_string()
    }
}

fn nix_unsupported_subcommand_hint(subcommand: &str) -> String {
    match subcommand {
        "build" => "use `mantle build` instead of `nix build`".to_string(),
        "eval" => "use `mantle eval` instead of `nix eval`".to_string(),
        "store" => "use `mantle store` instead of `nix store`".to_string(),
        "profile" => "use `mantle profile` instead of `nix profile`".to_string(),
        "flake" => "use `mantle develop --from-flake-lock` or `mantle project` instead of `nix flake`".to_string(),
        "search" => "use `mantle catalog` instead of `nix search`".to_string(),
        other => format!(
            "unsupported `nix {other}` in mantle zero-Nix compat mode; run `mantle --help` for native Mantle commands"
        ),
    }
}

// ---------------------------------------------------------------------------
// Atomic Guarded Compat Shim Installer
// ---------------------------------------------------------------------------

/// Render the POSIX shell script for a single compat shim (`devenv`, `nix`, or `nix-shell`).
pub fn render_compat_shim_script(shim_name: &str, mantle_bin: &Path) -> String {
    let escaped_bin = escape_posix_double_quoted(&mantle_bin.to_string_lossy());
    format!(
        "#!/bin/sh\n{MANTLE_COMPAT_SHIM_MARKER}\n# Managed by `mantle compat install`. Do not edit manually.\nexec \"{escaped_bin}\" compat {shim_name} \"$@\"\n"
    )
}

/// Atomically install executable POSIX shims (`devenv`, `nix`, `nix-shell`) into `bin_dir`.
///
/// Safety guard: before modifying any file, verifies every target path. If an existing file or
/// symlink at `bin_dir/<name>` is NOT marked with [`MANTLE_COMPAT_SHIM_MARKER`] and `!force`,
/// returns an error refusing to clobber a real upstream binary.
pub fn cmd_compat_install(bin_dir: &Path, mantle_bin: &Path, force: bool) -> Result<Vec<PathBuf>, RunError> {
    if bin_dir.as_os_str().is_empty() {
        return Err(RunError::Internal("compat shim install bin_dir must not be empty".into()));
    }
    if mantle_bin.as_os_str().is_empty() {
        return Err(RunError::Internal("compat shim install mantle_bin must not be empty".into()));
    }

    fs::create_dir_all(bin_dir).map_err(|err| {
        RunError::Internal(format!("creating compat shim directory '{}': {err}", bin_dir.display()))
    })?;

    // Phase 1: Pre-flight safety guard across all targets so we never partially install.
    for &shim_name in COMPAT_SHIM_NAMES {
        let target = bin_dir.join(shim_name);
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.is_dir() {
                return Err(RunError::Internal(format!(
                    "refusing to overwrite directory '{}' while installing '{shim_name}' compat shim",
                    target.display()
                )));
            }
            let is_existing_shim = meta.file_type().is_file() && file_has_compat_shim_marker(&target)?;
            if !is_existing_shim && !force {
                return Err(RunError::Internal(format!(
                    "refusing to clobber existing non-mantle binary '{}' (missing '{MANTLE_COMPAT_SHIM_MARKER}' marker); pass --force to replace",
                    target.display()
                )));
            }
        }
    }

    // Phase 2: Atomic temp-file + chmod 0o755 + rename install for each shim.
    let mut installed = Vec::with_capacity(COMPAT_SHIM_NAMES.len());
    for &shim_name in COMPAT_SHIM_NAMES {
        let target = bin_dir.join(shim_name);
        let script = render_compat_shim_script(shim_name, mantle_bin);

        let mut temp = tempfile::Builder::new()
            .prefix(".mantle-compat-shim.tmp.")
            .tempfile_in(bin_dir)
            .map_err(|err| {
                RunError::Internal(format!("creating temp shim in '{}': {err}", bin_dir.display()))
            })?;

        temp.as_file_mut()
            .write_all(script.as_bytes())
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|err| {
                RunError::Internal(format!("writing compat shim '{}': {err}", target.display()))
            })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o755);
            fs::set_permissions(temp.path(), perms).map_err(|err| {
                RunError::Internal(format!("setting +x permissions on compat shim '{}': {err}", target.display()))
            })?;
        }

        temp.persist(&target).map_err(|err| {
            RunError::Internal(format!(
                "atomically installing compat shim '{}': {}",
                target.display(),
                err.error
            ))
        })?;

        installed.push(target);
    }

    Ok(installed)
}

fn file_has_compat_shim_marker(path: &Path) -> Result<bool, RunError> {
    let file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;
    let mut buf = Vec::with_capacity(MAX_SHIM_INSPECT_BYTES);
    file.take(MAX_SHIM_INSPECT_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
    let text = String::from_utf8_lossy(&buf);
    Ok(text.lines().any(|line| line.trim() == MANTLE_COMPAT_SHIM_MARKER))
}

// ---------------------------------------------------------------------------
// Internal Execution & Formatting Helpers
// ---------------------------------------------------------------------------

fn snapshot_host_env() -> HostEnv {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let shell = env
        .get("SHELL")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    HostEnv { env, shell }
}

fn build_activation_plan(
    lock: &FlakeDevShellLock,
    host_env: &HostEnv,
    exec_mode: &ExecMode,
    pure: bool,
) -> Result<ActivationPlan, RunError> {
    let output_path = lock
        .store_paths
        .iter()
        .find(|p| p.starts_with('/'))
        .cloned()
        .unwrap_or_else(|| format!("/mantle/devenv/{}", lock.name));
    let options = ShellEnvOptions {
        isolation: if pure {
            EnvIsolationMode::Pure { keep: Vec::new() }
        } else {
            EnvIsolationMode::Impure
        },
    };
    compute_activation_with_options(&lock.sidecar, host_env, &output_path, &[], exec_mode, &options)
        .map_err(|err| RunError::Internal(format!("computing devenv activation plan: {err}")))
}

fn try_load_optional_devenv_plan(cwd: &Path, system: &str) -> Option<ActivationPlan> {
    let lock = import_from_devenv_dir(cwd, system).ok()?;
    let host_env = snapshot_host_env();
    build_activation_plan(&lock, &host_env, &ExecMode::Interactive, false).ok()
}

fn resolve_in_activation_path(program: &OsStr, path_entries: &[PathBuf]) -> Option<OsString> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return None;
    }
    for dir in path_entries {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate.into_os_string());
        }
    }
    None
}

fn find_lattice_binary() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        let candidate = PathBuf::from(home).join(".local").join("bin").join("lattice");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("lattice");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn lattice_supports_flag(lattice_bin: &Path, subcmd: &str, flag: &str) -> bool {
    Command::new(lattice_bin)
        .args([subcmd, "--help"])
        .output()
        .ok()
        .is_some_and(|out| {
            String::from_utf8_lossy(&out.stdout).contains(flag)
                || String::from_utf8_lossy(&out.stderr).contains(flag)
        })
}

fn try_run_tasks_via_lattice(
    lattice_bin: &Path,
    tasks: &BTreeMap<String, DevenvTask>,
    order: &[String],
    cwd: &Path,
    activation_plan: Option<&ActivationPlan>,
) -> Result<Option<i32>, RunError> {
    let dag_ncl = render_tasks_lattice_dag(tasks, order, cwd);
    let workflow_name = lattice_workflow_name(cwd, order);

    let temp_dir = tempfile::Builder::new()
        .prefix("mantle-devenv-lattice-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("creating temp Lattice workspace: {err}")))?;
    let ncl_path = temp_dir.path().join("tasks.ncl");
    fs::write(&ncl_path, dag_ncl.as_bytes())
        .map_err(|err| RunError::Internal(format!("writing temp Lattice DAG file: {err}")))?;

    let use_ephemeral_data_dir = lattice_supports_flag(lattice_bin, "import", "--data-dir")
        && lattice_supports_flag(lattice_bin, "run", "--data-dir");
    let use_allow_local_effects = lattice_supports_flag(lattice_bin, "run", "--allow-local-effects");
    let data_dir = temp_dir.path().join("store");

    let mut import_cmd = Command::new(lattice_bin);
    import_cmd.current_dir(cwd).arg("import");
    if use_ephemeral_data_dir {
        import_cmd.arg("--data-dir").arg(&data_dir);
    }
    import_cmd.arg(&ncl_path);
    if let Some(plan) = activation_plan {
        let _ = apply_activation_env(&mut import_cmd, plan);
    }
    let Ok(import_status) = import_cmd.status() else {
        return Ok(None);
    };
    if !import_status.success() {
        eprintln!("warning: `lattice import` unavailable; falling back to direct topological task execution");
        return Ok(None);
    }

    let mut run_cmd = Command::new(lattice_bin);
    run_cmd.current_dir(cwd).arg("run");
    if use_ephemeral_data_dir {
        run_cmd.arg("--data-dir").arg(&data_dir);
    }
    if use_allow_local_effects {
        run_cmd.arg("--allow-local-effects");
    }
    run_cmd.arg(&workflow_name);
    if let Some(plan) = activation_plan {
        let _ = apply_activation_env(&mut run_cmd, plan);
    }
    let run_status = run_cmd
        .status()
        .map_err(|err| RunError::Internal(format!("executing `lattice run {workflow_name}`: {err}")))?;
    Ok(Some(run_status.code().unwrap_or(1)))
}

fn execute_tasks_sequentially(
    tasks: &BTreeMap<String, DevenvTask>,
    order: &[String],
    cwd: &Path,
    activation_plan: Option<&ActivationPlan>,
) -> Result<i32, RunError> {
    let shell_bin = if Path::new("/bin/bash").is_file() {
        "bash"
    } else {
        "/bin/sh"
    };

    for name in order {
        let Some(task) = tasks.get(name) else {
            continue;
        };
        let task_cwd = match task.cwd.as_deref() {
            Some(rel) if !rel.is_empty() => {
                let p = Path::new(rel);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cwd.join(p)
                }
            }
            _ => cwd.to_path_buf(),
        };

        if let Some(status_script) = task
            .status
            .as_deref()
            .map(sanitize_nix_interpolations_for_shell)
            .filter(|s| !s.trim().is_empty())
        {
            let mut status_cmd = Command::new(shell_bin);
            status_cmd.current_dir(&task_cwd).arg("-c").arg(&status_script);
            apply_optional_task_env(&mut status_cmd, cwd, activation_plan)?;
            if let Ok(status) = status_cmd.status()
                && status.success()
            {
                continue;
            }
        }

        if let Some(exec_script) = task
            .exec
            .as_deref()
            .map(sanitize_nix_interpolations_for_shell)
            .filter(|s| !s.trim().is_empty())
        {
            let mut exec_cmd = Command::new(shell_bin);
            exec_cmd.current_dir(&task_cwd).arg("-c").arg(&exec_script);
            apply_optional_task_env(&mut exec_cmd, cwd, activation_plan)?;
            let status = exec_cmd
                .status()
                .map_err(|err| RunError::Internal(format!("executing devenv task '{name}': {err}")))?;
            if !status.success() {
                return Ok(status.code().unwrap_or(1));
            }
        }
    }

    Ok(0)
}

fn apply_optional_task_env(
    cmd: &mut Command,
    cwd: &Path,
    activation_plan: Option<&ActivationPlan>,
) -> Result<(), RunError> {
    if let Some(plan) = activation_plan {
        apply_activation_env(cmd, plan)
            .map_err(|err| RunError::Internal(format!("applying devenv task env: {err}")))?;
    } else {
        cmd.env("DEVENV_ROOT", cwd);
    }
    Ok(())
}

fn read_bounded_text(path: &Path, limit_bytes: usize) -> Result<String, RunError> {
    let meta = fs::metadata(path)
        .map_err(|err| RunError::Internal(format!("reading metadata for '{}': {err}", path.display())))?;
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if size > limit_bytes {
        return Err(RunError::Internal(format!(
            "'{}' size {size} bytes exceeds limit of {limit_bytes} bytes",
            path.display()
        )));
    }
    fs::read_to_string(path).map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))
}

fn presence_label(path: &Path, is_dir: bool) -> &'static str {
    let exists = if is_dir { path.is_dir() } else { path.is_file() };
    if exists { "present" } else { "missing" }
}

fn summarize_single_line(text: &str) -> String {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if text.lines().filter(|l| !l.trim().is_empty()).count() > 1 {
        format!("{first} ...")
    } else {
        first.to_string()
    }
}

fn shell_quote(raw: &str) -> String {
    if !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'=' | b':' | b'@'))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn escape_posix_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const COMPILER_LAB_DEVENV_NIX: &str = r#"{
  config,
  inputs,
  pkgs,
  ...
}:
let
  environment = import ./nix/dev-environment.nix { inherit pkgs; };
  devenvSourceVersion =
    (builtins.fromTOML (builtins.readFile "${inputs.devenv}/../../Cargo.toml"))
    .workspace.package.version;
in
{
  devenv.latestVersion = devenvSourceVersion;
  packages = environment.packages;
  env.COMPILER_LAB_STATE = config.devenv.state;
  enterShell = environment.shellHook;

  tasks."lab:check" = {
    description = "Check format, unit tests, and protocols";
    after = [ "lab:protocols" ];
    exec = ''
      set -euo pipefail
      ${environment.shellHook}
      cargo fmt --all -- --check
      # A recursive list covers nested packages that the shell glob would skip.
      nixfmt --check flake.nix devenv.nix $(find nix -name '*.nix' | sort)
      cargo clippy --locked --all-targets -- -D warnings
      cargo test --locked
      python3 -m unittest discover -s tests -p "test_*.py"
      python3 nix/check-docs.py
    '';
  };

  tasks."lab:protocols" = {
    description = "Check native protocols and captured compiler events";
    exec = ''
      set -euo pipefail
      ${environment.shellHook}
      bash nix/protocols.sh
    '';
  };

  tasks."lab:smoke" = {
    # <!-- ste-disable-next-line semicolon -->
    description = "Compare Rust, C, C++, and Zig.";
    status = ''
      test -f .smoke-ok
    '';
    exec = ''
      set -euo pipefail
      ${environment.shellHook}
      cargo run --locked -- run --lane native --cases 4 --timeout-ms 120000
    '';
  };

  enterTest = ''
    set -euo pipefail
    ${environment.shellHook}
    cargo test --locked
  '';
}
"#;

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn devenv_direnvrc_contains_use_mantle_use_flake_and_use_devenv() {
        let stdlib = render_direnv_stdlib();
        assert!(stdlib.contains("use_mantle"), "direnvrc missing use_mantle");
        assert!(stdlib.contains("use_flake"), "direnvrc missing use_flake");
        assert!(stdlib.contains("use_devenv"), "direnvrc missing use_devenv");

        let dir = tempfile::tempdir().expect("tempdir");
        let code = cmd_compat_devenv(&os_vec(&["direnvrc"]), dir.path(), "x86_64-linux").expect("direnvrc");
        assert_eq!(code, 0);
    }

    #[test]
    fn devenv_version_and_info_succeed() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("devenv.nix"), COMPILER_LAB_DEVENV_NIX).expect("write devenv.nix");
        fs::write(dir.path().join("devenv.yaml"), "inputs: {}\n").expect("write devenv.yaml");

        let v_code = cmd_compat_devenv(&os_vec(&["--version"]), dir.path(), "x86_64-linux").expect("--version");
        assert_eq!(v_code, 0);

        let info = render_devenv_info(dir.path()).expect("render_devenv_info");
        assert!(info.contains("devenv.nix: present"));
        assert!(info.contains("devenv.yaml: present"));
        assert!(info.contains(".devenv/profile: missing"));
        assert!(info.contains(DEVENV_LOCK_REL_PATH));
        assert!(info.contains("Tasks (3):"));
        assert!(info.contains("lab:check"));
        assert!(info.contains("lab:protocols"));
        assert!(info.contains("lab:smoke"));
    }

    #[test]
    fn parse_devenv_tasks_compiler_lab_style_and_real_file() {
        let tasks = parse_devenv_tasks(COMPILER_LAB_DEVENV_NIX).expect("parse compiler-lab devenv.nix");
        assert_eq!(tasks.len(), 3);

        let check = tasks.get("lab:check").expect("lab:check");
        assert_eq!(
            check.description.as_deref(),
            Some("Check format, unit tests, and protocols")
        );
        assert_eq!(check.after, vec!["lab:protocols".to_string()]);
        let check_exec = check.exec.as_deref().expect("lab:check exec");
        assert!(check_exec.starts_with("set -euo pipefail\n"));
        assert!(check_exec.contains("${environment.shellHook}"));
        assert!(check_exec.contains("# A recursive list covers nested packages"));
        assert!(check_exec.contains("cargo test --locked"));

        let protocols = tasks.get("lab:protocols").expect("lab:protocols");
        assert_eq!(
            protocols.description.as_deref(),
            Some("Check native protocols and captured compiler events")
        );
        assert!(protocols.exec.as_deref().unwrap_or("").contains("bash nix/protocols.sh"));

        let smoke = tasks.get("lab:smoke").expect("lab:smoke");
        assert_eq!(smoke.description.as_deref(), Some("Compare Rust, C, C++, and Zig."));
        assert_eq!(smoke.status.as_deref(), Some("test -f .smoke-ok"));

        // If the real compiler-lab repo is present on this host, verify parsing it too.
        let real_path = Path::new("/home/brittonr/git/OnixResearch/compiler-lab/devenv.nix");
        if real_path.is_file() {
            let real_src = fs::read_to_string(real_path).expect("read real compiler-lab/devenv.nix");
            let real_tasks = parse_devenv_tasks(&real_src).expect("parse real compiler-lab/devenv.nix");
            assert!(real_tasks.contains_key("lab:check"));
            assert!(real_tasks.contains_key("lab:protocols"));
            assert!(real_tasks.contains_key("lab:smoke"));
        }
    }

    #[test]
    fn parse_devenv_tasks_supports_nested_and_dotted_forms_and_escapes() {
        let nix = r#"{ pkgs, ... }: {
          tasks = {
            "app:gen" = {
              description = "Generate \"code\"";
              before = [ "app:build" ];
              exec = ''
                echo ''$HOME '''quoted'''
              '';
            };
          };
          tasks."app:build".description = "Build app";
          tasks."app:build".exec = "cargo build";
          tasks.lint.after = [ "app:build" ];
          tasks.lint.exec = "cargo clippy";
        }"#;

        let tasks = parse_devenv_tasks(nix).expect("parse nested/dotted tasks");
        assert_eq!(tasks.len(), 3);
        let gen_task = tasks.get("app:gen").expect("app:gen");
        assert_eq!(gen_task.description.as_deref(), Some("Generate \"code\""));
        assert_eq!(gen_task.before, vec!["app:build".to_string()]);
        assert_eq!(gen_task.exec.as_deref(), Some("echo $HOME ''quoted''"));

        let order = resolve_task_dag(&tasks, &["lint".to_string()]).expect("resolve dag");
        assert_eq!(order, vec!["app:gen", "app:build", "lint"]);
    }

    #[test]
    fn resolve_task_dag_topological_order_and_cycle_detection() {
        let tasks = parse_devenv_tasks(COMPILER_LAB_DEVENV_NIX).expect("parse tasks");
        let order = resolve_task_dag(&tasks, &["lab:check".to_string()]).expect("resolve lab:check");
        assert_eq!(order, vec!["lab:protocols", "lab:check"]);

        let cyclic_nix = r#"{
          tasks."a" = { after = [ "b" ]; exec = "echo a"; };
          tasks."b" = { after = [ "c" ]; exec = "echo b"; };
          tasks."c" = { after = [ "a" ]; exec = "echo c"; };
        }"#;
        let cyclic = parse_devenv_tasks(cyclic_nix).expect("parse cyclic");
        let err = resolve_task_dag(&cyclic, &["a".to_string()]).expect_err("must detect cycle");
        let msg = err.to_string();
        assert!(msg.contains("cycle"), "expected cycle error, got: {msg}");
        assert!(msg.contains('a') && msg.contains('b') && msg.contains('c'));
    }

    #[test]
    fn render_tasks_lattice_dag_emits_typed_nickel_workflow() {
        let tasks = parse_devenv_tasks(COMPILER_LAB_DEVENV_NIX).expect("parse tasks");
        let order = resolve_task_dag(&tasks, &["lab:check".to_string()]).expect("resolve dag");
        let project_dir = Path::new("/tmp/compiler-lab");
        let ncl = render_tasks_lattice_dag(&tasks, &order, project_dir);

        assert!(ncl.contains("let Workflow ="), "missing typed Workflow contract");
        assert!(ncl.contains("nodes = ["), "missing nodes list");
        assert!(ncl.contains("let depends_on ="), "missing depends_on block");
        assert!(
            ncl.contains("\"lab:check\" = [\"lab:protocols\"]"),
            "missing depends_on entry for lab:check:\n{ncl}"
        );
        assert!(ncl.contains("command ="), "missing command field");
        assert!(
            ncl.contains("{ source = 1001, target = 2010 }"),
            "missing DAG edge 1001 -> 2010:\n{ncl}"
        );
        assert!(ncl.contains("bash nix/protocols.sh"), "missing lab:protocols command");
        assert!(ncl.contains("cargo test --locked"), "missing lab:check command");
        assert!(ncl.trim_end().ends_with(") | Workflow"));
    }

    #[test]
    fn parse_devenv_processes_and_systemd_plan() {
        let nix = r#"{ pkgs, ... }: {
          processes.web.exec = "python3 -m http.server 8080";
          processes."api:worker" = {
            cwd = "services/api";
            exec = ''
              set -euo pipefail
              exec ./bin/worker --port 9000
            '';
          };
          processes = {
            redis.exec = "redis-server --port 6379";
          };
        }"#;

        let processes = parse_devenv_processes(nix).expect("parse processes");
        assert_eq!(processes.len(), 3);
        assert_eq!(processes["web"].exec, "python3 -m http.server 8080");
        assert_eq!(processes["api:worker"].cwd.as_deref(), Some("services/api"));
        assert!(processes["api:worker"].exec.contains("exec ./bin/worker --port 9000"));
        assert_eq!(processes["redis"].exec, "redis-server --port 6379");

        let dir = tempfile::tempdir().expect("tempdir");
        let plans = plan_devenv_processes_systemd(&processes, dir.path());
        assert_eq!(plans.len(), 3);

        let api_plan = plans.iter().find(|p| p.name == "api:worker").expect("api:worker plan");
        assert!(api_plan.unit_name.starts_with("mantle-devenv-"));
        assert!(api_plan.unit_name.ends_with("-api-worker"));
        let cmdline = api_plan.render_command_line();
        assert!(cmdline.starts_with("systemd-run --user --collect --unit=mantle-devenv-"));
        assert!(cmdline.contains("services/api"));
        assert!(cmdline.contains("bash -c"));

        // Exercise `devenv up --dry-run` end-to-end.
        fs::write(dir.path().join("devenv.nix"), nix).expect("write devenv.nix");
        let code = cmd_compat_devenv(&os_vec(&["up", "--dry-run"]), dir.path(), "x86_64-linux")
            .expect("devenv up --dry-run");
        assert_eq!(code, 0);
    }

    #[test]
    fn translate_nix_compat_args_all_required_invocations() {
        // 1. nix develop
        let act = translate_nix_compat_args("nix", &os_vec(&["develop", ".#dev", "-c", "cargo", "test"]))
            .expect("nix develop");
        assert_eq!(
            act,
            NixCompatAction::Develop {
                args: os_vec(&[".#dev", "-c", "cargo", "test"]),
            }
        );

        // 2. nix print-dev-env --json
        let act = translate_nix_compat_args(
            "nix",
            &os_vec(&["--extra-experimental-features", "nix-command flakes", "print-dev-env", "--json", ".#ci"]),
        )
        .expect("nix print-dev-env --json");
        assert_eq!(
            act,
            NixCompatAction::PrintDevEnv {
                json: true,
                flake_ref: Some(".#ci".to_string()),
            }
        );

        // 3. nix shell nixpkgs#ripgrep nixpkgs#jq -c rg --version
        let act = translate_nix_compat_args(
            "nix",
            &os_vec(&["shell", "nixpkgs#ripgrep", "nixpkgs#jq", "-c", "rg", "--version"]),
        )
        .expect("nix shell");
        assert_eq!(
            act,
            NixCompatAction::AdhocShell {
                packages: vec!["ripgrep".to_string(), "jq".to_string()],
                command: os_vec(&["rg", "--version"]),
                pure: false,
            }
        );

        // 4. nix run nixpkgs#jq -- --version
        let act = translate_nix_compat_args("nix", &os_vec(&["run", "nixpkgs#jq", "--", "--version"]))
            .expect("nix run");
        assert_eq!(
            act,
            NixCompatAction::AdhocRun {
                package: "jq".to_string(),
                args: os_vec(&["--version"]),
            }
        );

        // 5. nix-shell -p mold sccache --run "echo hi"
        let act = translate_nix_compat_args(
            "nix-shell",
            &os_vec(&["-p", "mold", "sccache", "--pure", "--run", "echo hi"]),
        )
        .expect("nix-shell -p");
        assert_eq!(
            act,
            NixCompatAction::AdhocShell {
                packages: vec!["mold".to_string(), "sccache".to_string()],
                command: os_vec(&["sh", "-c", "echo hi"]),
                pure: true,
            }
        );

        // 6. nix --version & unsupported subcommand
        assert_eq!(
            translate_nix_compat_args("nix", &os_vec(&["--version"])).expect("nix --version"),
            NixCompatAction::Version
        );
        let unsupported = translate_nix_compat_args("nix", &os_vec(&["build", ".#foo"])).expect("nix build");
        match unsupported {
            NixCompatAction::PassthroughError { subcommand, hint } => {
                assert_eq!(subcommand, "build");
                assert!(hint.contains("mantle build"));
            }
            other => panic!("expected PassthroughError, got {other:?}"),
        }
    }

    #[test]
    fn cmd_compat_install_idempotent_executable_and_no_clobber_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        let mantle_bin = Path::new("/usr/local/bin/mantle");

        // Fresh install writes all 3 shims with marker, exec line, and +x permissions.
        let installed = cmd_compat_install(&bin_dir, mantle_bin, false).expect("initial install");
        assert_eq!(installed.len(), 3);
        for &name in COMPAT_SHIM_NAMES {
            let shim_path = bin_dir.join(name);
            assert!(shim_path.is_file(), "missing shim {name}");
            let content = fs::read_to_string(&shim_path).expect("read shim");
            assert!(content.contains(MANTLE_COMPAT_SHIM_MARKER));
            assert!(
                content.contains(&format!("exec \"/usr/local/bin/mantle\" compat {name} \"$@\"")),
                "unexpected shim content:\n{content}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&shim_path).expect("metadata").permissions().mode();
                assert_ne!(mode & 0o111, 0, "shim {name} must be executable (mode {mode:o})");
            }
        }

        // Idempotent reinstall succeeds without --force when shims carry the marker.
        let reinstalled = cmd_compat_install(&bin_dir, Path::new("/opt/mantle/bin/mantle"), false)
            .expect("idempotent reinstall");
        assert_eq!(reinstalled.len(), 3);
        let updated = fs::read_to_string(bin_dir.join("devenv")).expect("read updated devenv shim");
        assert!(updated.contains("exec \"/opt/mantle/bin/mantle\" compat devenv \"$@\""));

        // Safety guard: refuse to clobber a non-shim file when force=false.
        let real_nix = bin_dir.join("nix");
        fs::write(&real_nix, b"#!/bin/sh\necho real-upstream-nix\n").expect("write real binary");
        let err = cmd_compat_install(&bin_dir, mantle_bin, false).expect_err("must refuse clobber");
        assert!(
            err.to_string().contains("refusing to clobber"),
            "unexpected error: {err}"
        );
        // Verify pre-flight check did NOT partially mutate `devenv` before failing on `nix`.
        let untouched = fs::read_to_string(bin_dir.join("devenv")).expect("read untouched devenv shim");
        assert!(untouched.contains("/opt/mantle/bin/mantle"));

        // Passing force=true explicitly replaces the non-shim binary.
        let forced = cmd_compat_install(&bin_dir, mantle_bin, true).expect("forced install");
        assert_eq!(forced.len(), 3);
        let replaced = fs::read_to_string(&real_nix).expect("read replaced nix shim");
        assert!(replaced.contains(MANTLE_COMPAT_SHIM_MARKER));
    }

    #[test]
    fn devenv_print_dev_env_and_tasks_emit_lattice_work_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let devenv_nix = r#"{
          env.COMPAT_TEST_FLAG = "hello-zero-nix";
          tasks."t:first" = {
            description = "First step";
            exec = "echo first > step.log";
          };
          tasks."t:second" = {
            description = "Second step";
            after = [ "t:first" ];
            exec = "echo second >> step.log";
          };
        }"#;
        fs::write(dir.path().join("devenv.nix"), devenv_nix).expect("write devenv.nix");

        let sh = render_devenv_print_dev_env(dir.path(), "x86_64-linux", false).expect("print-dev-env sh");
        assert!(sh.contains("export COMPAT_TEST_FLAG='hello-zero-nix'"));

        let json = render_devenv_print_dev_env(dir.path(), "x86_64-linux", true).expect("print-dev-env json");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid print-dev-env json");
        assert_eq!(parsed["env"]["COMPAT_TEST_FLAG"], "hello-zero-nix");

        let out_ncl = dir.path().join("out").join("tasks.ncl");
        let code = cmd_compat_devenv(
            &os_vec(&["tasks", "run", "t:second", "--emit-lattice", out_ncl.to_str().expect("utf8")]),
            dir.path(),
            "x86_64-linux",
        )
        .expect("tasks run --emit-lattice");
        assert_eq!(code, 0);
        let emitted = fs::read_to_string(&out_ncl).expect("read emitted ncl");
        assert!(emitted.contains("\"t:second\" = [\"t:first\"]"));
        assert!(emitted.contains("{ source = 1001, target = 2010 }"));

        // Direct sequential fallback execution test.
        let tasks = parse_devenv_tasks(devenv_nix).expect("parse tasks");
        let order = resolve_task_dag(&tasks, &["t:second".to_string()]).expect("resolve dag");
        let rc = execute_tasks_sequentially(&tasks, &order, dir.path(), None).expect("exec sequentially");
        assert_eq!(rc, 0);
        let log = fs::read_to_string(dir.path().join("step.log")).expect("read step.log");
        assert_eq!(log, "first\nsecond\n");
    }

    #[test]
    fn devenv_shell_tasks_list_dry_run_and_processes_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let devenv_nix = r#"{
          env.SHELL_MARKER = "mantle-zero-nix";
          tasks."t:one" = {
            description = "Step one";
            exec = "echo 1";
          };
          tasks."t:two" = {
            description = "Step two";
            after = [ "t:one" ];
            exec = "echo 2";
          };
          processes.svc.exec = "sleep 1";
        }"#;
        fs::write(dir.path().join("devenv.nix"), devenv_nix).expect("write devenv.nix");

        // `devenv shell -- /bin/sh -c ...` verifies activation env and exit code propagation.
        let marker_out = dir.path().join("shell-marker.txt");
        let cmd_str = format!("printf '%s' \"$SHELL_MARKER\" > '{}'", marker_out.display());
        let rc = cmd_compat_devenv(
            &os_vec(&["shell", "--", "/bin/sh", "-c", &cmd_str]),
            dir.path(),
            "x86_64-linux",
        )
        .expect("devenv shell command");
        assert_eq!(rc, 0);
        assert_eq!(fs::read_to_string(&marker_out).expect("read marker"), "mantle-zero-nix");

        // Non-zero exit code propagation from `devenv shell -- ...`.
        let fail_rc = cmd_compat_devenv(
            &os_vec(&["shell", "--", "/bin/sh", "-c", "exit 42"]),
            dir.path(),
            "x86_64-linux",
        )
        .expect("devenv shell nonzero");
        assert_eq!(fail_rc, 42);

        // `devenv tasks list`, `devenv tasks run --dry-run`, `devenv processes list`.
        assert_eq!(
            cmd_compat_devenv(&os_vec(&["tasks", "list"]), dir.path(), "x86_64-linux").expect("tasks list"),
            0
        );
        assert_eq!(
            cmd_compat_devenv(&os_vec(&["tasks", "run", "t:two", "--dry-run"]), dir.path(), "x86_64-linux")
                .expect("tasks dry-run"),
            0
        );
        assert_eq!(
            cmd_compat_devenv(&os_vec(&["processes", "list"]), dir.path(), "x86_64-linux").expect("processes list"),
            0
        );
    }

    #[test]
    fn translate_nix_compat_args_edge_cases() {
        // `nix-shell` without `-p` maps to Develop.
        let dev = translate_nix_compat_args("nix-shell", &os_vec(&["--pure", "--run", "cargo test"]))
            .expect("nix-shell without -p");
        assert_eq!(
            dev,
            NixCompatAction::Develop {
                args: os_vec(&["--ignore-environment", "--run", "cargo test"]),
            }
        );

        // `nix-shell --version` maps to Version.
        assert_eq!(
            translate_nix_compat_args("/usr/bin/nix-shell", &os_vec(&["--version"])).expect("nix-shell --version"),
            NixCompatAction::Version
        );

        // `nix` with no subcommand returns actionable PassthroughError.
        let empty = translate_nix_compat_args("nix", &[]).expect("nix no args");
        assert!(matches!(empty, NixCompatAction::PassthroughError { .. }));

        // `nix run` missing package returns error.
        let missing_pkg = translate_nix_compat_args("nix", &os_vec(&["run"]));
        assert!(missing_pkg.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cmd_compat_install_refuses_to_clobber_upstream_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");

        // Even if the symlink target had our marker or were a real binary, a symlink is treated as external.
        let fake_upstream = dir.path().join("upstream-nix");
        fs::write(&fake_upstream, b"#!/bin/sh\necho upstream\n").expect("write upstream");
        std::os::unix::fs::symlink(&fake_upstream, bin_dir.join("nix")).expect("symlink nix");

        let err = cmd_compat_install(&bin_dir, Path::new("/usr/bin/mantle"), false)
            .expect_err("must refuse clobbering symlink");
        assert!(err.to_string().contains("refusing to clobber"));
    }

    #[test]
    fn emitted_lattice_dag_evaluates_under_nickel_and_imports_in_lattice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tasks = parse_devenv_tasks(COMPILER_LAB_DEVENV_NIX).expect("parse tasks");
        let order = resolve_task_dag(&tasks, &["lab:check".to_string()]).expect("resolve dag");
        let ncl = render_tasks_lattice_dag(&tasks, &order, dir.path());
        let ncl_path = dir.path().join("tasks.ncl");
        fs::write(&ncl_path, &ncl).expect("write tasks.ncl");

        // Validate Nickel evaluation if `nickel` is installed on the host.
        if let Ok(out) = Command::new("nickel").args(["export"]).arg(&ncl_path).output() {
            assert!(
                out.status.success(),
                "nickel export failed:\nstdout: {}\nstderr: {}\nncl:\n{ncl}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            let evaluated: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("nickel export must produce valid JSON");
            assert_eq!(evaluated["nodes"].as_array().map(Vec::len), Some(2));
            assert_eq!(evaluated["edges"].as_array().map(Vec::len), Some(1));
            assert_eq!(evaluated["configs"].as_array().map(Vec::len), Some(2));
        }

        // Validate real Lattice import into an isolated temp store if lattice supports `--data-dir`.
        if let Some(lattice_bin) = find_lattice_binary()
            && lattice_supports_flag(&lattice_bin, "import", "--data-dir")
        {
            let data_dir = dir.path().join("lattice-store");
            let out = Command::new(&lattice_bin)
                .args(["import", "--data-dir"])
                .arg(&data_dir)
                .arg(&ncl_path)
                .output()
                .expect("run lattice import");
            assert!(
                out.status.success(),
                "lattice import failed:\nstdout: {}\nstderr: {}\nncl:\n{ncl}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
    }
}
