//! Zero-Nix drop-in compatibility shims for `devenv`, `nix`, `nix-shell`, `nix-store`,
//! and `nix-prefetch-url`.
//!
//! Provides:
//! 1. [`cmd_compat_devenv`] — zero-Nix drop-in `devenv` CLI (`direnvrc`, `version`, `info`,
//!    `print-dev-env`, `shell`, `tasks list|run`, `up`, `processes`), with evaluated
//!    `.devenv/gc/task-config-*` JSON support via [`parse_devenv_tasks_json`].
//! 2. Pure-Rust `devenv.nix` parsers [`parse_devenv_tasks`] and [`parse_devenv_processes`],
//!    topological DAG solver [`resolve_task_dag`], typed Lattice Nickel DAG emitter
//!    [`render_tasks_lattice_dag`], and transient `systemd --user` planner
//!    [`plan_devenv_processes_systemd`].
//! 3. [`translate_nix_compat_args`] & [`translate_nix_compat_dispatch`] — translate `nix`,
//!    `nix-shell`, `nix-store`, and `nix-prefetch-url` CLI invocations into structured
//!    [`NixCompatAction`] / [`NixCompatDispatch`] actions for native Mantle dispatch.
//! 4. Pure-Rust zero-Nix executors: [`cmd_compat_nix_hash`], [`cmd_compat_nix_flake`],
//!    [`cmd_compat_nix_store_subcmd`], [`cmd_compat_nix_eval`], [`cmd_compat_nix_store_cli`],
//!    and [`cmd_compat_nix_prefetch_url`].
//! 5. [`cmd_compat_install`] — atomically installs guarded `# mantle-compat-shim-v1` POSIX
//!    shims (`devenv`, `nix`, `nix-shell`, `nix-store`, `nix-prefetch-url`) into a bin directory
//!    without clobbering real upstream binaries.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crunch_nar::CaseHackPolicy;
use crunch_nar::FilesystemNarRequest;
use crunch_nar::digest_bytes;
use crunch_nar::observe_path;
use crunch_nar::parse_hash_algorithm;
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
use data_encoding::BASE64;
use data_encoding::BASE64_NOPAD;
use data_encoding::HEXLOWER;
use nix_compat::nar;
use nix_compat::nixbase32;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;
use sha2::Sha512;
use url::Url;

use crate::devenv_bridge::DEVENV_LOCK_REL_PATH;
use crate::devenv_bridge::import_from_devenv_dir;
use crate::errors::RunError;
use crate::flake_devshell_bridge::FlakeDevShellLock;

/// Marker embedded in every POSIX shim installed by [`cmd_compat_install`].
pub const MANTLE_COMPAT_SHIM_MARKER: &str = "# mantle-compat-shim-v1";
/// Version string printed by `devenv version` / `devenv --version`.
pub const DEVENV_COMPAT_VERSION: &str = "devenv 1.x (mantle zero-Nix compat)";
/// Version string printed by `nix --version`.
pub const NIX_COMPAT_VERSION: &str = "nix (Mantle zero-Nix compat) 2.36.0";
/// Version string printed by `nix-store --version`.
pub const NIX_STORE_COMPAT_VERSION: &str = "nix-store (Mantle zero-Nix compat) 2.36.0";
/// Shim program names installed by [`cmd_compat_install`].
pub const COMPAT_SHIM_NAMES: &[&str] = &["devenv", "nix", "nix-shell", "nix-store", "nix-prefetch-url"];

const MAX_DEVENV_NIX_BYTES: usize = 16 * 1024 * 1024;
const MAX_SHIM_INSPECT_BYTES: usize = 4096;
const MAX_NIX_NESTING_DEPTH: usize = 32;
const MAX_TASKS_COUNT: usize = 2048;
const MAX_PROCESSES_COUNT: usize = 512;
const DEFAULT_LATTICE_TIMEOUT_SECS: u64 = 600;
const WORKFLOW_EPOCH_TIMESTAMP: &str = "2026-01-01T00:00:00Z";
const MAX_COMPAT_NAR_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB
const MAX_COMPAT_NAR_DEPTH: usize = 256;
const MAX_HTTP_CACHE_INFO_BYTES: u64 = 64 * 1024;
const MAX_PREFETCH_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB
const MAX_REFSCAN_FILES: usize = 100_000;
const MAX_REFSCAN_FILE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB per file
const MAX_REFSCAN_REQUISITES: usize = 16_384;
const MAX_EVAL_EXPR_BYTES: usize = 1024 * 1024;
const MAX_EVAL_DEPTH: usize = 64;
const MAX_REMOTE_HOST_BYTES: usize = 256;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_GLOBAL_TIMEOUT_SECS: u64 = 120;
const NIX_STORE_HASH_LEN: usize = 32;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

const _: () = {
    assert!(!MANTLE_COMPAT_SHIM_MARKER.is_empty());
    assert!(!DEVENV_COMPAT_VERSION.is_empty());
    assert!(COMPAT_SHIM_NAMES.len() == 5);
    assert!(MAX_NIX_NESTING_DEPTH > 0);
    assert!(MAX_TASKS_COUNT > 0);
    assert!(MAX_PROCESSES_COUNT > 0);
    assert!(MAX_COMPAT_NAR_DEPTH > 0);
    assert!(NIX_STORE_HASH_LEN == 32);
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

/// Full zero-Nix CLI parity dispatch action for `nix`, `nix-shell`, `nix-store`, and
/// `nix-prefetch-url` compatibility invocations (Wave 2 CLI wiring surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NixCompatDispatch {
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
    /// `nix copy [--from <URL>] [--to <URL>] [--no-check-sigs] <paths...>`.
    Copy {
        from: Option<String>,
        to: Option<String>,
        no_check_sigs: bool,
        paths: Vec<String>,
    },
    /// `nix build <*.drv ...>` -> delegate to Mantle's foreign-import / foreign-realization engine.
    BuildDrv {
        drv_paths: Vec<String>,
        args: Vec<OsString>,
    },
    /// `nix store verify|sign|gc ...` -> delegate to `mantle store <subcommand>`.
    StorePassthrough {
        subcommand: String,
        args: Vec<OsString>,
    },
    /// `nix store ping|ls|path-info|prefetch-file ...` -> execute via [`cmd_compat_nix_store_subcmd`].
    StoreDirect { args: Vec<OsString> },
    /// `nix hash file|path|convert|to-sri|to-base32|to-base16 ...` -> execute via [`cmd_compat_nix_hash`].
    Hash { args: Vec<OsString> },
    /// `nix flake metadata|show ...` -> execute via [`cmd_compat_nix_flake`].
    Flake { args: Vec<OsString> },
    /// `nix eval ...` -> execute via [`cmd_compat_nix_eval`].
    Eval { args: Vec<OsString> },
    /// Classic `nix-store ...` -> execute via [`cmd_compat_nix_store_cli`].
    ClassicNixStore { args: Vec<OsString> },
    /// Classic `nix-prefetch-url ...` -> execute via [`cmd_compat_nix_prefetch_url`].
    PrefetchUrl { args: Vec<OsString> },
    /// `nix search [<flake_ref>] <query...>` -> delegate to Mantle's local <10ms search.
    Search { args: Vec<OsString> },
    /// `nix why-depends <pkg> <dep>` -> pure-Rust local `/nix/store` reference BFS.
    WhyDepends { args: Vec<OsString> },
    /// `nix derivation show <*.drv...>` -> pure-Rust ATerm parser emitting Nix JSON.
    DerivationShow { args: Vec<OsString> },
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

    let tasks = load_devenv_tasks(cwd).unwrap_or_default();
    let processes = if devenv_nix_path.is_file() {
        let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
        parse_devenv_processes(&source)?
    } else {
        BTreeMap::new()
    };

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

    let (tasks, source_label) = load_devenv_tasks_with_source(cwd)?;

    match subcmd.as_ref() {
        "list" => {
            if tasks.is_empty() {
                println!("No tasks defined in {source_label}");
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
// Evaluated `devenv` Tasks JSON Parser & Pure-Rust `devenv.nix` Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EvaluatedDevenvTaskJson {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    exec: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    before: Vec<String>,
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
}

/// Parse evaluated `devenv` tasks JSON (e.g. `.devenv/gc/task-config-*`) into a deterministic
/// [`BTreeMap`] of [`DevenvTask`]s.
///
/// Supports both devenv's canonical top-level JSON array (`[ { "name": ..., "command": ... } ]`)
/// and a keyed JSON object map (`{ "<name>": { "command": ... } }`). Evaluated tasks carry fully
/// expanded Nix store script paths in `"command"` (mapped to [`DevenvTask::exec`]) so
/// interpolations such as `${environment.shellHook}` are already resolved.
pub fn parse_devenv_tasks_json(json_str: &str) -> Result<BTreeMap<String, DevenvTask>, RunError> {
    if json_str.len() > MAX_DEVENV_NIX_BYTES {
        return Err(RunError::Internal(format!(
            "devenv tasks JSON size {} bytes exceeds limit of {MAX_DEVENV_NIX_BYTES} bytes",
            json_str.len()
        )));
    }
    let root: serde_json::Value = serde_json::from_str(json_str)
        .map_err(|err| RunError::Internal(format!("parsing evaluated devenv tasks JSON: {err}")))?;

    let mut tasks = BTreeMap::new();
    match root {
        serde_json::Value::Array(items) => {
            if items.len() > MAX_TASKS_COUNT {
                return Err(RunError::Internal(format!(
                    "devenv tasks JSON count {} exceeds limit of {MAX_TASKS_COUNT}",
                    items.len()
                )));
            }
            for item in items {
                let mut raw: EvaluatedDevenvTaskJson = serde_json::from_value(item)
                    .map_err(|err| RunError::Internal(format!("decoding evaluated devenv task entry: {err}")))?;
                let name = raw
                    .name
                    .take()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| RunError::Internal("evaluated devenv task entry missing non-empty 'name'".into()))?;
                insert_evaluated_task(&mut tasks, name, raw)?;
            }
        }
        serde_json::Value::Object(map) => {
            if map.len() > MAX_TASKS_COUNT {
                return Err(RunError::Internal(format!(
                    "devenv tasks JSON count {} exceeds limit of {MAX_TASKS_COUNT}",
                    map.len()
                )));
            }
            for (key, value) in map {
                let raw: EvaluatedDevenvTaskJson = serde_json::from_value(value).map_err(|err| {
                    RunError::Internal(format!("decoding evaluated devenv task entry '{key}': {err}"))
                })?;
                let name = raw.name.clone().filter(|s| !s.trim().is_empty()).unwrap_or(key);
                insert_evaluated_task(&mut tasks, name, raw)?;
            }
        }
        _ => {
            return Err(RunError::Internal(
                "evaluated devenv tasks JSON must be a JSON array or object".into(),
            ));
        }
    }

    Ok(tasks)
}

fn insert_evaluated_task(
    tasks: &mut BTreeMap<String, DevenvTask>,
    name: String,
    raw: EvaluatedDevenvTaskJson,
) -> Result<(), RunError> {
    if !tasks.contains_key(&name) && tasks.len() >= MAX_TASKS_COUNT {
        return Err(RunError::Internal(format!(
            "devenv tasks JSON count exceeds limit of {MAX_TASKS_COUNT}"
        )));
    }
    let exec = raw
        .command
        .filter(|s| !s.trim().is_empty())
        .or_else(|| raw.exec.filter(|s| !s.trim().is_empty()));
    let description = raw.description.filter(|s| !s.trim().is_empty());
    let status = raw.status.filter(|s| !s.trim().is_empty());
    let cwd = raw.cwd.filter(|s| !s.trim().is_empty());
    tasks.insert(
        name.clone(),
        DevenvTask {
            name,
            description,
            exec,
            status,
            before: raw.before,
            after: raw.after,
            cwd,
        },
    );
    Ok(())
}

/// Locate the preferred evaluated `.devenv/gc/task-config-*` JSON file under `cwd`, if any.
pub fn find_evaluated_devenv_tasks_json(cwd: &Path) -> Option<PathBuf> {
    let gc_dir = cwd.join(".devenv").join("gc");
    let entries = fs::read_dir(&gc_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if !name_str.starts_with("task-config-") {
                return None;
            }
            let path = entry.path();
            if path.is_file() { Some(path) } else { None }
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort();
    // Prefer the canonical devenv task-config GC root name when present.
    if let Some(canonical) = candidates
        .iter()
        .find(|p| p.file_name().and_then(OsStr::to_str) == Some("task-config-devenv-config-task-config"))
    {
        return Some(canonical.clone());
    }
    candidates.pop()
}

/// Load `devenv` tasks for `cwd`, checking evaluated `.devenv/gc/task-config-*` JSON first
/// and falling back to static parsing of `devenv.nix`.
pub fn load_devenv_tasks(cwd: &Path) -> Result<BTreeMap<String, DevenvTask>, RunError> {
    let (tasks, _) = load_devenv_tasks_with_source(cwd)?;
    Ok(tasks)
}

fn load_devenv_tasks_with_source(cwd: &Path) -> Result<(BTreeMap<String, DevenvTask>, String), RunError> {
    if let Some(json_path) = find_evaluated_devenv_tasks_json(cwd)
        && let Ok(json_text) = read_bounded_text(&json_path, MAX_DEVENV_NIX_BYTES)
        && let Ok(tasks) = parse_devenv_tasks_json(&json_text)
    {
        return Ok((tasks, json_path.display().to_string()));
    }

    let devenv_nix_path = cwd.join("devenv.nix");
    if !devenv_nix_path.is_file() {
        return Err(RunError::Internal(format!(
            "no devenv.nix or evaluated .devenv/gc/task-config-* found in '{}' for `devenv tasks`",
            cwd.display()
        )));
    }
    let source = read_bounded_text(&devenv_nix_path, MAX_DEVENV_NIX_BYTES)?;
    let tasks = parse_devenv_tasks(&source)?;
    Ok((tasks, devenv_nix_path.display().to_string()))
}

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
        "build" => {
            "use `mantle build` instead of `nix build`, or set `MANTLE_REMOTE_EVAL_HOST` for remote Nix evaluation \
             (note: `.drv` paths such as `nix build /nix/store/...-foo.drv` are supported directly)"
                .to_string()
        }
        "eval" => {
            "use `mantle eval` instead of `nix eval`, or set `MANTLE_REMOTE_EVAL_HOST` for remote Nix evaluation"
                .to_string()
        }
        "store" => "use `mantle store` instead of `nix store`".to_string(),
        "profile" => "use `mantle profile` instead of `nix profile`".to_string(),
        "flake" => "use `mantle develop --from-flake-lock` or `mantle project` instead of `nix flake`".to_string(),
        "search" => "use `mantle catalog` instead of `nix search`".to_string(),
        other => format!(
            "unsupported `nix {other}` in mantle zero-Nix compat mode; run `mantle --help` for native Mantle commands"
        ),
    }
}

/// Translate a `nix`, `nix-shell`, `nix-store`, or `nix-prefetch-url` CLI invocation into a
/// full zero-Nix parity [`NixCompatDispatch`] action.
pub fn translate_nix_compat_dispatch(program: &str, args: &[OsString]) -> Result<NixCompatDispatch, RunError> {
    let prog_name = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(program);

    match prog_name {
        "nix-shell" => Ok(nix_action_to_dispatch(translate_nix_shell_args(args)?)),
        "nix-store" => Ok(NixCompatDispatch::ClassicNixStore { args: args.to_vec() }),
        "nix-prefetch-url" => Ok(NixCompatDispatch::PrefetchUrl { args: args.to_vec() }),
        "nix" => translate_nix_cli_dispatch(args),
        other => Err(RunError::Internal(format!(
            "unsupported compat shim program '{other}'; expected 'nix', 'nix-shell', 'nix-store', or 'nix-prefetch-url'"
        ))),
    }
}

fn nix_action_to_dispatch(action: NixCompatAction) -> NixCompatDispatch {
    match action {
        NixCompatAction::Develop { args } => NixCompatDispatch::Develop { args },
        NixCompatAction::PrintDevEnv { json, flake_ref } => NixCompatDispatch::PrintDevEnv { json, flake_ref },
        NixCompatAction::AdhocShell {
            packages,
            command,
            pure,
        } => NixCompatDispatch::AdhocShell {
            packages,
            command,
            pure,
        },
        NixCompatAction::AdhocRun { package, args } => NixCompatDispatch::AdhocRun { package, args },
        NixCompatAction::Version => NixCompatDispatch::Version,
        NixCompatAction::PassthroughError { subcommand, hint } => {
            NixCompatDispatch::PassthroughError { subcommand, hint }
        }
    }
}

fn translate_nix_cli_dispatch(args: &[OsString]) -> Result<NixCompatDispatch, RunError> {
    let mut global_store: Option<OsString> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--version" | "-V" => return Ok(NixCompatDispatch::Version),
            "--store" => {
                if let Some(val) = args.get(idx + 1) {
                    global_store = Some(val.clone());
                }
                idx += 2;
            }
            "--extra-experimental-features" | "--experimental-features" => {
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
            _ if arg.starts_with("--store=") => {
                if let Some(val) = arg.strip_prefix("--store=") {
                    global_store = Some(OsString::from(val));
                }
                idx += 1;
            }
            _ if arg.starts_with("--extra-experimental-features=")
                || arg.starts_with("--experimental-features=") =>
            {
                idx += 1;
            }
            _ => break,
        }
    }

    let Some(subcmd_os) = args.get(idx) else {
        return Ok(NixCompatDispatch::PassthroughError {
            subcommand: String::new(),
            hint: "no `nix` subcommand provided; supported compat subcommands: develop, print-dev-env, shell, run, \
                   copy, store, hash, flake, eval, build (.drv), --version"
                .to_string(),
        });
    };

    let subcmd = subcmd_os.to_string_lossy().into_owned();
    let rest = &args[idx + 1..];

    match subcmd.as_str() {
        "version" => Ok(NixCompatDispatch::Version),
        "develop" => Ok(NixCompatDispatch::Develop { args: rest.to_vec() }),
        "print-dev-env" => Ok(nix_action_to_dispatch(translate_nix_print_dev_env(rest)?)),
        "shell" => Ok(nix_action_to_dispatch(translate_nix_adhoc_shell(rest)?)),
        "run" => Ok(nix_action_to_dispatch(translate_nix_adhoc_run(rest)?)),
        "copy" => translate_nix_copy_args(rest),
        "store" => translate_nix_store_subcmd_dispatch(rest, global_store.as_ref()),
        "path-info" => {
            let mut store_args = Vec::with_capacity(rest.len() + 1);
            store_args.push(OsString::from("path-info"));
            store_args.extend(rest.iter().cloned());
            Ok(NixCompatDispatch::StoreDirect { args: store_args })
        }
        "search" => Ok(NixCompatDispatch::Search { args: rest.to_vec() }),
        "why-depends" => Ok(NixCompatDispatch::WhyDepends { args: rest.to_vec() }),
        "derivation" => {
            if rest.first().is_some_and(|s| s.to_string_lossy() == "show") {
                Ok(NixCompatDispatch::DerivationShow { args: rest.to_vec() })
            } else {
                Ok(NixCompatDispatch::PassthroughError {
                    subcommand: String::from("derivation"),
                    hint: nix_unsupported_subcommand_hint("derivation"),
                })
            }
        }
        "hash" => Ok(NixCompatDispatch::Hash { args: rest.to_vec() }),
        "flake" => {
            let sub = rest.first().map(|s| s.to_string_lossy());
            if matches!(sub.as_deref(), Some("metadata" | "show")) {
                Ok(NixCompatDispatch::Flake { args: rest.to_vec() })
            } else {
                let label = match sub {
                    Some(s) => format!("flake {s}"),
                    None => String::from("flake"),
                };
                Ok(NixCompatDispatch::PassthroughError {
                    subcommand: label,
                    hint: nix_unsupported_subcommand_hint("flake"),
                })
            }
        }
        "eval" => Ok(NixCompatDispatch::Eval { args: rest.to_vec() }),
        "build" => translate_nix_build_args(rest),
        other => Ok(NixCompatDispatch::PassthroughError {
            subcommand: other.to_string(),
            hint: nix_unsupported_subcommand_hint(other),
        }),
    }
}

fn translate_nix_copy_args(args: &[OsString]) -> Result<NixCompatDispatch, RunError> {
    let mut from: Option<String> = None;
    let mut to: Option<String> = None;
    let mut no_check_sigs = false;
    let mut paths: Vec<String> = Vec::new();

    let mut idx = 0usize;
    let mut positional_only = false;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if positional_only {
            paths.push(arg.into_owned());
            idx += 1;
            continue;
        }
        match arg.as_ref() {
            "--" => {
                positional_only = true;
                idx += 1;
            }
            "--from" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`nix copy --from` requires a store URL".into()))?;
                from = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--to" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`nix copy --to` requires a store URL".into()))?;
                to = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--no-check-sigs" => {
                no_check_sigs = true;
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--eval-store" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            "--substitute-on-destination"
            | "-s"
            | "--derivation"
            | "--no-recursive"
            | "--refresh"
            | "--offline"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "--impure"
            | "--no-warn-dirty" => {
                idx += 1;
            }
            _ if arg.starts_with("--from=") => {
                if let Some(val) = arg.strip_prefix("--from=") {
                    from = Some(val.to_string());
                }
                idx += 1;
            }
            _ if arg.starts_with("--to=") => {
                if let Some(val) = arg.strip_prefix("--to=") {
                    to = Some(val.to_string());
                }
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                paths.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    Ok(NixCompatDispatch::Copy {
        from,
        to,
        no_check_sigs,
        paths,
    })
}

fn translate_nix_store_subcmd_dispatch(
    args: &[OsString],
    global_store: Option<&OsString>,
) -> Result<NixCompatDispatch, RunError> {
    let mut forwarded = Vec::with_capacity(args.len() + 2);
    let mut subcmd: Option<String> = None;
    let mut sub_args: Vec<OsString> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if subcmd.is_none() {
            match arg.as_ref() {
                "--store" => {
                    if idx + 1 < args.len() {
                        forwarded.push(args[idx].clone());
                        forwarded.push(args[idx + 1].clone());
                        idx += 2;
                        continue;
                    }
                }
                _ if arg.starts_with("--store=") => {
                    forwarded.push(args[idx].clone());
                    idx += 1;
                    continue;
                }
                "--extra-experimental-features" | "--experimental-features" => {
                    idx += 2;
                    continue;
                }
                "--option" => {
                    idx += 3;
                    continue;
                }
                "--quiet" | "-q" | "--verbose" | "-v" | "--offline" | "--refresh" => {
                    idx += 1;
                    continue;
                }
                _ if !arg.starts_with('-') => {
                    subcmd = Some(arg.into_owned());
                    idx += 1;
                    continue;
                }
                _ => {
                    forwarded.push(args[idx].clone());
                    idx += 1;
                    continue;
                }
            }
        }
        sub_args.push(args[idx].clone());
        idx += 1;
    }

    let Some(subcmd) = subcmd else {
        return Ok(NixCompatDispatch::PassthroughError {
            subcommand: "store".to_string(),
            hint: "usage: nix store <ping|ls|path-info|prefetch-file|verify|sign|gc> [args...]".to_string(),
        });
    };

    let mut full_direct = Vec::new();
    if let Some(store_url) = global_store
        && !args.iter().any(|a| {
            let s = a.to_string_lossy();
            s == "--store" || s.starts_with("--store=")
        })
    {
        full_direct.push(OsString::from("--store"));
        full_direct.push(store_url.clone());
    }
    full_direct.extend(forwarded);

    match subcmd.as_str() {
        "verify" | "sign" | "gc" => {
            full_direct.extend(sub_args);
            Ok(NixCompatDispatch::StorePassthrough {
                subcommand: subcmd,
                args: full_direct,
            })
        }
        "ping" | "ls" | "path-info" | "prefetch-file" => {
            full_direct.push(OsString::from(subcmd));
            full_direct.extend(sub_args);
            Ok(NixCompatDispatch::StoreDirect { args: full_direct })
        }
        other => Ok(NixCompatDispatch::PassthroughError {
            subcommand: format!("store {other}"),
            hint: format!(
                "unsupported `nix store {other}`; supported: ping, ls, path-info, prefetch-file, verify, sign, gc (or use `mantle store`)"
            ),
        }),
    }
}

fn translate_nix_build_args(args: &[OsString]) -> Result<NixCompatDispatch, RunError> {
    let mut drv_paths = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "-o" | "--out-link" | "--profile" | "--extra-experimental-features" | "--experimental-features"
            | "--store" | "--eval-store" | "-j" | "--max-jobs" | "--cores" => {
                idx += 2;
                continue;
            }
            "--option" => {
                idx += 3;
                continue;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
                continue;
            }
            _ => {
                let base = arg.split('^').next().unwrap_or(arg.as_ref());
                if base.ends_with(".drv") {
                    drv_paths.push(base.to_string());
                }
                idx += 1;
            }
        }
    }

    if !drv_paths.is_empty() {
        Ok(NixCompatDispatch::BuildDrv {
            drv_paths,
            args: args.to_vec(),
        })
    } else {
        Ok(NixCompatDispatch::PassthroughError {
            subcommand: "build".to_string(),
            hint: nix_unsupported_subcommand_hint("build"),
        })
    }
}

// ---------------------------------------------------------------------------
// Zero-Nix `nix hash` Executor (`file`, `path`, `convert`, `to-*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NixHashEncoding {
    Sri,
    Nix32,
    Base16,
    Base64,
}

impl NixHashEncoding {
    fn parse(raw: &str) -> Result<Self, RunError> {
        match raw {
            "sri" => Ok(Self::Sri),
            "nix32" | "base32" => Ok(Self::Nix32),
            "base16" | "hex" => Ok(Self::Base16),
            "base64" => Ok(Self::Base64),
            other => Err(RunError::Internal(format!(
                "unsupported hash encoding '{other}'; expected sri, nix32, base32, base16, or base64"
            ))),
        }
    }

    fn format_hash(self, hash: &NixHash) -> String {
        match self {
            Self::Sri => hash.to_sri_string(),
            Self::Nix32 => nixbase32::encode(hash.digest_as_bytes()),
            Self::Base16 => HEXLOWER.encode(hash.digest_as_bytes()),
            Self::Base64 => BASE64.encode(hash.digest_as_bytes()),
        }
    }
}

/// Execute `nix hash <file|path|convert|to-sri|to-base32|to-base16|to-base64> ...` in pure Rust.
pub fn cmd_compat_nix_hash(args: &[OsString]) -> Result<i32, RunError> {
    let out = render_nix_hash(args)?;
    print!("{out}");
    Ok(0)
}

/// Pure-Rust implementation of `nix hash` returning rendered output lines.
pub fn render_nix_hash(args: &[OsString]) -> Result<String, RunError> {
    let Some(first) = args.first() else {
        return Err(RunError::Internal(
            "usage: nix hash <file|path|convert|to-sri|to-base32|to-base16> [options] <args...>".into(),
        ));
    };
    let subcmd = first.to_string_lossy();
    let rest = &args[1..];

    match subcmd.as_ref() {
        "file" => render_nix_hash_file_or_path(rest, false),
        "path" => render_nix_hash_file_or_path(rest, true),
        "convert" => render_nix_hash_convert(rest, None),
        "to-sri" => render_nix_hash_convert(rest, Some(NixHashEncoding::Sri)),
        "to-base32" | "to-nix32" => render_nix_hash_convert(rest, Some(NixHashEncoding::Nix32)),
        "to-base16" => render_nix_hash_convert(rest, Some(NixHashEncoding::Base16)),
        "to-base64" => render_nix_hash_convert(rest, Some(NixHashEncoding::Base64)),
        other => Err(RunError::Internal(format!(
            "unsupported `nix hash {other}` subcommand; expected file, path, convert, to-sri, to-base32, or to-base16"
        ))),
    }
}

fn render_nix_hash_file_or_path(args: &[OsString], is_nar_path: bool) -> Result<String, RunError> {
    let mut algo = HashAlgo::Sha256;
    let mut encoding = NixHashEncoding::Sri;
    let mut paths: Vec<PathBuf> = Vec::new();

    let mut idx = 0usize;
    let mut positional_only = false;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if positional_only {
            paths.push(PathBuf::from(&args[idx]));
            idx += 1;
            continue;
        }
        match arg.as_ref() {
            "--" => {
                positional_only = true;
                idx += 1;
            }
            "--sri" => {
                encoding = NixHashEncoding::Sri;
                idx += 1;
            }
            "--base32" | "--nix32" => {
                encoding = NixHashEncoding::Nix32;
                idx += 1;
            }
            "--base16" => {
                encoding = NixHashEncoding::Base16;
                idx += 1;
            }
            "--base64" => {
                encoding = NixHashEncoding::Base64;
                idx += 1;
            }
            "--type" | "--hash-algo" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal(format!("`{arg}` requires a hash algorithm")))?
                    .to_string_lossy();
                algo = parse_hash_algorithm(&raw).map_err(|e| RunError::Internal(e.to_string()))?;
                idx += 2;
            }
            "--format" | "--to" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal(format!("`{arg}` requires an encoding")))?
                    .to_string_lossy();
                encoding = NixHashEncoding::parse(&raw)?;
                idx += 2;
            }
            "--flat" | "--nar" => {
                idx += 1;
            }
            _ if arg.starts_with("--type=") => {
                if let Some(raw) = arg.strip_prefix("--type=") {
                    algo = parse_hash_algorithm(raw).map_err(|e| RunError::Internal(e.to_string()))?;
                }
                idx += 1;
            }
            _ if arg.starts_with("--hash-algo=") => {
                if let Some(raw) = arg.strip_prefix("--hash-algo=") {
                    algo = parse_hash_algorithm(raw).map_err(|e| RunError::Internal(e.to_string()))?;
                }
                idx += 1;
            }
            _ if arg.starts_with("--format=") => {
                if let Some(raw) = arg.strip_prefix("--format=") {
                    encoding = NixHashEncoding::parse(raw)?;
                }
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(RunError::Internal(format!(
                    "unsupported flag '{arg}' for `nix hash {}`",
                    if is_nar_path { "path" } else { "file" }
                )));
            }
            _ => {
                paths.push(PathBuf::from(&args[idx]));
                idx += 1;
            }
        }
    }

    if paths.is_empty() {
        return Err(RunError::Internal(format!(
            "usage: nix hash {} [--sri|--base32|--base16] [--type sha256|sha512|blake3] <path...>",
            if is_nar_path { "path" } else { "file" }
        )));
    }

    let mut out = String::new();
    for path in &paths {
        let hash = if is_nar_path {
            observe_path_absolutized(path, algo)?.digest
        } else {
            hash_regular_file_streaming(path, algo)?
        };
        let _ = writeln!(out, "{}", encoding.format_hash(&hash));
    }
    Ok(out)
}

fn render_nix_hash_convert(
    args: &[OsString],
    forced_to: Option<NixHashEncoding>,
) -> Result<String, RunError> {
    let mut algo_override: Option<HashAlgo> = None;
    let mut from_enc: Option<NixHashEncoding> = None;
    let mut to_enc = forced_to.unwrap_or(NixHashEncoding::Sri);
    let mut inputs: Vec<String> = Vec::new();

    let mut idx = 0usize;
    let mut positional_only = false;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if positional_only {
            inputs.push(arg.into_owned());
            idx += 1;
            continue;
        }
        match arg.as_ref() {
            "--" => {
                positional_only = true;
                idx += 1;
            }
            "--hash-algo" | "--type" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal(format!("`{arg}` requires a hash algorithm")))?
                    .to_string_lossy();
                algo_override = Some(parse_hash_algorithm(&raw).map_err(|e| RunError::Internal(e.to_string()))?);
                idx += 2;
            }
            "--from" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--from` requires an encoding".into()))?
                    .to_string_lossy();
                from_enc = Some(NixHashEncoding::parse(&raw)?);
                idx += 2;
            }
            "--to" => {
                let raw = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--to` requires an encoding".into()))?
                    .to_string_lossy();
                to_enc = NixHashEncoding::parse(&raw)?;
                idx += 2;
            }
            _ if arg.starts_with("--hash-algo=") => {
                if let Some(raw) = arg.strip_prefix("--hash-algo=") {
                    algo_override = Some(parse_hash_algorithm(raw).map_err(|e| RunError::Internal(e.to_string()))?);
                }
                idx += 1;
            }
            _ if arg.starts_with("--type=") => {
                if let Some(raw) = arg.strip_prefix("--type=") {
                    algo_override = Some(parse_hash_algorithm(raw).map_err(|e| RunError::Internal(e.to_string()))?);
                }
                idx += 1;
            }
            _ if arg.starts_with("--from=") => {
                if let Some(raw) = arg.strip_prefix("--from=") {
                    from_enc = Some(NixHashEncoding::parse(raw)?);
                }
                idx += 1;
            }
            _ if arg.starts_with("--to=") => {
                if let Some(raw) = arg.strip_prefix("--to=") {
                    to_enc = NixHashEncoding::parse(raw)?;
                }
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(RunError::Internal(format!("unsupported flag '{arg}' for `nix hash convert`")));
            }
            _ => {
                inputs.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    if inputs.is_empty() {
        return Err(RunError::Internal(
            "usage: nix hash convert [--hash-algo ALGO] [--from FMT] [--to FMT] <hash...>".into(),
        ));
    }

    let mut out = String::new();
    for raw in &inputs {
        let parsed = parse_flexible_nix_hash(raw.trim(), algo_override, from_enc)?;
        let _ = writeln!(out, "{}", to_enc.format_hash(&parsed));
    }
    Ok(out)
}

fn parse_flexible_nix_hash(
    raw: &str,
    algo_override: Option<HashAlgo>,
    from_enc: Option<NixHashEncoding>,
) -> Result<NixHash, RunError> {
    if raw.is_empty() {
        return Err(RunError::Internal("hash string must not be empty".into()));
    }

    // 1. Explicit or auto-detected SRI (`<algo>-<base64>`).
    if from_enc == Some(NixHashEncoding::Sri) || (from_enc.is_none() && raw.contains('-')) {
        if let Ok(parsed) = NixHash::from_sri(raw) {
            if let Some(want) = algo_override
                && want != parsed.algo()
            {
                return Err(RunError::Internal(format!(
                    "conflicting hash algorithm: requested '{want}', input has '{}'",
                    parsed.algo()
                )));
            }
            return Ok(parsed);
        }
        if from_enc == Some(NixHashEncoding::Sri) {
            return Err(RunError::Internal(format!("invalid SRI hash '{raw}'")));
        }
    }

    // 2. Colon-prefixed `<algo>:<digest>` (including `blake3:`).
    let (inline_algo, digest_part) = if let Some((prefix, rest)) = raw.split_once(':') {
        let parsed_algo = parse_hash_algorithm(prefix).map_err(|e| RunError::Internal(e.to_string()))?;
        if let Some(want) = algo_override
            && want != parsed_algo
        {
            return Err(RunError::Internal(format!(
                "conflicting hash algorithm: requested '{want}', input has '{parsed_algo}'"
            )));
        }
        (Some(parsed_algo), rest)
    } else {
        (None, raw)
    };

    let algo = inline_algo.or(algo_override);
    let bytes = decode_hash_digest_bytes(digest_part, algo, from_enc)?;
    let resolved_algo = match algo {
        Some(a) => a,
        None => match bytes.len() {
            16 => HashAlgo::Md5,
            20 => HashAlgo::Sha1,
            32 => HashAlgo::Sha256,
            64 => HashAlgo::Sha512,
            other => {
                return Err(RunError::Internal(format!(
                    "cannot infer hash algorithm from {other}-byte digest; pass `--hash-algo`"
                )));
            }
        },
    };
    NixHash::from_algo_and_digest(resolved_algo, &bytes)
        .map_err(|err| RunError::Internal(format!("invalid digest for {resolved_algo}: {err}")))
}

fn decode_hash_digest_bytes(
    digest: &str,
    algo: Option<HashAlgo>,
    from_enc: Option<NixHashEncoding>,
) -> Result<Vec<u8>, RunError> {
    if let Some(enc) = from_enc {
        return match enc {
            NixHashEncoding::Base16 => HEXLOWER
                .decode(digest.to_ascii_lowercase().as_bytes())
                .map_err(|e| RunError::Internal(format!("invalid base16 hash '{digest}': {e}"))),
            NixHashEncoding::Nix32 => nixbase32::decode(digest.as_bytes())
                .map_err(|e| RunError::Internal(format!("invalid nixbase32 hash '{digest}': {e}"))),
            NixHashEncoding::Base64 => decode_permissive_base64(digest)
                .map_err(|e| RunError::Internal(format!("invalid base64 hash '{digest}': {e}"))),
            NixHashEncoding::Sri => Err(RunError::Internal(format!("invalid SRI hash '{digest}'"))),
        };
    }

    if let Some(a) = algo {
        let len = digest.len();
        if len == HEXLOWER.encode_len(a.digest_length()) {
            return HEXLOWER
                .decode(digest.to_ascii_lowercase().as_bytes())
                .map_err(|e| RunError::Internal(format!("invalid base16 hash '{digest}': {e}")));
        }
        if len == nixbase32::encode_len(a.digest_length()) {
            return nixbase32::decode(digest.as_bytes())
                .map_err(|e| RunError::Internal(format!("invalid nixbase32 hash '{digest}': {e}")));
        }
        if len == BASE64.encode_len(a.digest_length()) || len == BASE64_NOPAD.encode_len(a.digest_length()) {
            return decode_permissive_base64(digest)
                .map_err(|e| RunError::Internal(format!("invalid base64 hash '{digest}': {e}")));
        }
        return Err(RunError::Internal(format!(
            "digest '{digest}' length {len} does not match any supported encoding for {a}"
        )));
    }

    // Auto-detect bare digest encoding by length & alphabet (hex -> nixbase32 -> base64).
    let lower = digest.to_ascii_lowercase();
    if matches!(lower.len(), 32 | 40 | 64 | 128)
        && lower.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(bytes) = HEXLOWER.decode(lower.as_bytes())
    {
        return Ok(bytes);
    }
    if matches!(digest.len(), 26 | 32 | 52 | 103)
        && let Ok(bytes) = nixbase32::decode(digest.as_bytes())
    {
        return Ok(bytes);
    }
    if let Ok(bytes) = decode_permissive_base64(digest)
        && matches!(bytes.len(), 16 | 20 | 32 | 64)
    {
        return Ok(bytes);
    }

    Err(RunError::Internal(format!(
        "unable to decode hash '{digest}'; specify `--from` and `--hash-algo`"
    )))
}

fn decode_permissive_base64(digest: &str) -> Result<Vec<u8>, data_encoding::DecodeError> {
    let trimmed = digest.trim_end_matches('=');
    BASE64_NOPAD.decode(trimmed.as_bytes())
}

fn observe_path_absolutized(
    path: &Path,
    algo: HashAlgo,
) -> Result<crunch_nar::FilesystemNarObservation, RunError> {
    let abs = absolutize_without_deref(path)?;
    observe_path(&abs, FilesystemNarRequest::new(algo, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES))
        .map_err(|err| RunError::Internal(format!("observing NAR for '{}': {err}", path.display())))
}

fn absolutize_without_deref(path: &Path) -> Result<PathBuf, RunError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = std::env::current_dir()
            .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?;
        Ok(cwd.join(path))
    }
}

fn hash_regular_file_streaming(path: &Path, algo: HashAlgo) -> Result<NixHash, RunError> {
    let mut file = fs::File::open(path)
        .map_err(|err| RunError::Internal(format!("opening '{}' for hashing: {err}", path.display())))?;
    let mut buf = [0u8; 64 * 1024];
    match algo {
        HashAlgo::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(NixHash::Sha256(hasher.finalize().into()))
        }
        HashAlgo::Sha512 => {
            let mut hasher = Sha512::new();
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(NixHash::Sha512(Box::new(hasher.finalize().into())))
        }
        HashAlgo::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(NixHash::Blake3(*hasher.finalize().as_bytes()))
        }
        HashAlgo::Md5 | HashAlgo::Sha1 => {
            let meta = file
                .metadata()
                .map_err(|err| RunError::Internal(format!("stat '{}': {err}", path.display())))?;
            if meta.len() > MAX_PREFETCH_BYTES {
                return Err(RunError::Internal(format!(
                    "'{}' exceeds {MAX_PREFETCH_BYTES}-byte limit for {algo} hashing",
                    path.display()
                )));
            }
            let mut data = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
            file.read_to_end(&mut data)
                .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
            Ok(digest_bytes(&data, algo))
        }
    }
}

// ---------------------------------------------------------------------------
// Zero-Nix `nix flake` Executor (`metadata`, `show`)
// ---------------------------------------------------------------------------

/// Execute `nix flake <metadata|show> [--json] [path]` completely offline without `nix`.
pub fn cmd_compat_nix_flake(args: &[OsString], cwd: &Path) -> Result<i32, RunError> {
    let Some(first) = args.first() else {
        return Err(RunError::Internal(
            "usage: nix flake <metadata|show> [--json] [path]".into(),
        ));
    };
    let subcmd = first.to_string_lossy();
    let rest = &args[1..];

    let mut json = false;
    let mut target_arg: Option<String> = None;
    let mut idx = 0usize;
    while idx < rest.len() {
        let arg = rest[idx].to_string_lossy();
        match arg.as_ref() {
            "--json" => {
                json = true;
                idx += 1;
            }
            "--no-write-lock-file"
            | "--no-update-lock-file"
            | "--offline"
            | "--refresh"
            | "--impure"
            | "--no-warn-dirty"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "--all-systems"
            | "--legacy" => {
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--store" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                if target_arg.is_none() {
                    target_arg = Some(arg.into_owned());
                }
                idx += 1;
            }
        }
    }

    let target_dir = resolve_flake_target_dir(target_arg.as_deref(), cwd)?;
    let out = match subcmd.as_ref() {
        "metadata" => render_nix_flake_metadata(&target_dir, json)?,
        "show" => render_nix_flake_show(&target_dir, json)?,
        other => {
            return Err(RunError::Internal(format!(
                "unsupported `nix flake {other}` in mantle zero-Nix compat mode; \
                 supported: metadata, show (or use `mantle develop --from-flake-lock`)"
            )));
        }
    };
    print!("{out}");
    Ok(0)
}

fn resolve_flake_target_dir(raw: Option<&str>, cwd: &Path) -> Result<PathBuf, RunError> {
    let Some(spec) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(cwd.to_path_buf());
    };
    let without_frag = spec.split('#').next().unwrap_or(spec);
    let cleaned = without_frag
        .strip_prefix("path:")
        .or_else(|| without_frag.strip_prefix("git+file://"))
        .or_else(|| without_frag.strip_prefix("file://"))
        .unwrap_or(without_frag);
    let candidate = Path::new(cleaned);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    if !resolved.is_dir() {
        return Err(RunError::Internal(format!(
            "flake target directory '{}' does not exist (remote flake URLs require local checkout or `MANTLE_REMOTE_EVAL_HOST`)",
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// Render Nix-compatible `nix flake metadata [--json]` output offline from `<dir>/flake.lock` (v7).
pub fn render_nix_flake_metadata(dir: &Path, json: bool) -> Result<String, RunError> {
    let lock_path = dir.join("flake.lock");
    if !lock_path.is_file() {
        return Err(RunError::Internal(format!(
            "no flake.lock found in '{}' for `nix flake metadata`",
            dir.display()
        )));
    }

    let lock_text = read_bounded_text(&lock_path, MAX_DEVENV_NIX_BYTES)?;
    let lock_val: serde_json::Value = serde_json::from_str(&lock_text)
        .map_err(|err| RunError::Internal(format!("parsing '{}': {err}", lock_path.display())))?;

    let version = lock_val.get("version").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if version != 7 {
        return Err(RunError::Internal(format!(
            "unsupported flake.lock version {version} in '{}' (expected version 7)",
            lock_path.display()
        )));
    }
    let root_name = lock_val
        .get("root")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RunError::Internal("flake.lock missing string 'root' field".into()))?;
    let nodes = lock_val
        .get("nodes")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| RunError::Internal("flake.lock missing object 'nodes' field".into()))?;

    let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let path_str = canonical_dir.to_string_lossy().into_owned();
    let url_str = format!("path:{path_str}");
    let description = extract_flake_nix_description(&canonical_dir);
    let last_modified = dir_mtime_unix_secs(&lock_path);

    if json {
        let mut obj = serde_json::Map::new();
        if let Some(desc) = description {
            obj.insert("description".to_string(), serde_json::Value::String(desc));
        }
        obj.insert("lastModified".to_string(), serde_json::json!(last_modified));
        obj.insert("locks".to_string(), lock_val);
        obj.insert(
            "original".to_string(),
            serde_json::json!({ "path": path_str, "type": "path" }),
        );
        obj.insert("originalUrl".to_string(), serde_json::Value::String(url_str.clone()));
        obj.insert("path".to_string(), serde_json::Value::String(path_str.clone()));
        obj.insert(
            "resolved".to_string(),
            serde_json::json!({ "path": path_str, "type": "path" }),
        );
        obj.insert("resolvedUrl".to_string(), serde_json::Value::String(url_str.clone()));
        obj.insert("url".to_string(), serde_json::Value::String(url_str));

        let rendered = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
            .map_err(|err| RunError::Internal(format!("serializing flake metadata JSON: {err}")))?;
        return Ok(format!("{rendered}\n"));
    }

    let mut out = String::new();
    let _ = writeln!(out, "Resolved URL:  {url_str}");
    let _ = writeln!(out, "Locked URL:    {url_str}");
    if let Some(desc) = description {
        let _ = writeln!(out, "Description:   {desc}");
    }
    let _ = writeln!(out, "Path:          {path_str}");
    let _ = writeln!(out, "Last modified: {last_modified}");
    let _ = writeln!(out, "Inputs:");

    let mut visited = BTreeSet::new();
    visited.insert(root_name.to_string());
    render_flake_lock_input_tree(&mut out, nodes, root_name, "", &mut visited, 0);
    Ok(out)
}

fn render_flake_lock_input_tree(
    out: &mut String,
    nodes: &serde_json::Map<String, serde_json::Value>,
    node_key: &str,
    prefix: &str,
    visited: &mut BTreeSet<String>,
    depth: usize,
) {
    if depth >= MAX_NIX_NESTING_DEPTH {
        return;
    }
    let Some(inputs_obj) = nodes
        .get(node_key)
        .and_then(|n| n.get("inputs"))
        .and_then(serde_json::Value::as_object)
    else {
        return;
    };

    let entries: Vec<(&String, &serde_json::Value)> = inputs_obj.iter().collect();
    let count = entries.len();
    for (idx, (input_name, target_val)) in entries.into_iter().enumerate() {
        let is_last = idx + 1 == count;
        let branch = if is_last { "└───" } else { "├───" };
        let child_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });

        if let Some(follows) = target_val.as_array() {
            let path: Vec<&str> = follows.iter().filter_map(serde_json::Value::as_str).collect();
            let _ = writeln!(out, "{prefix}{branch}{input_name} follows input '{}'", path.join("/"));
            continue;
        }

        let Some(target_node_name) = target_val.as_str() else {
            continue;
        };
        let Some(target_node) = nodes.get(target_node_name) else {
            let _ = writeln!(out, "{prefix}{branch}{input_name}: {target_node_name}");
            continue;
        };

        let summary = format_flake_locked_node_summary(target_node);
        let _ = writeln!(out, "{prefix}{branch}{input_name}: {summary}");

        if visited.insert(target_node_name.to_string()) {
            render_flake_lock_input_tree(out, nodes, target_node_name, &child_prefix, visited, depth + 1);
            visited.remove(target_node_name);
        }
    }
}

fn format_flake_locked_node_summary(node: &serde_json::Value) -> String {
    let Some(locked) = node.get("locked").and_then(serde_json::Value::as_object) else {
        return "(unlocked)".to_string();
    };
    let kind = locked.get("type").and_then(serde_json::Value::as_str).unwrap_or("unknown");
    let base = match kind {
        "github" | "gitlab" | "sourcehut" => {
            let owner = locked.get("owner").and_then(serde_json::Value::as_str).unwrap_or("");
            let repo = locked.get("repo").and_then(serde_json::Value::as_str).unwrap_or("");
            let rev = locked.get("rev").and_then(serde_json::Value::as_str).unwrap_or("");
            if rev.is_empty() {
                format!("{kind}:{owner}/{repo}")
            } else {
                format!("{kind}:{owner}/{repo}/{rev}")
            }
        }
        "git" => {
            let url = locked.get("url").and_then(serde_json::Value::as_str).unwrap_or("");
            let rev = locked.get("rev").and_then(serde_json::Value::as_str).unwrap_or("");
            if rev.is_empty() {
                format!("git+{url}")
            } else {
                format!("git+{url}?rev={rev}")
            }
        }
        "path" => {
            let p = locked.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
            format!("path:{p}")
        }
        "tarball" => locked
            .get("url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("tarball")
            .to_string(),
        other => other.to_string(),
    };

    let mut meta = Vec::new();
    if let Some(nar_hash) = locked.get("narHash").and_then(serde_json::Value::as_str) {
        meta.push(format!("narHash={nar_hash}"));
    }
    if let Some(last_mod) = locked.get("lastModified").and_then(serde_json::Value::as_i64) {
        meta.push(format!("lastModified={last_mod}"));
    }
    if meta.is_empty() {
        base
    } else {
        format!("{base} ({})", meta.join(", "))
    }
}

fn extract_flake_nix_description(dir: &Path) -> Option<String> {
    let flake_nix = dir.join("flake.nix");
    if !flake_nix.is_file() {
        return None;
    }
    let text = read_bounded_text(&flake_nix, MAX_DEVENV_NIX_BYTES).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("description") {
            let rest = rest.trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let mut parser = NixAttrParser::new(after_eq);
                if let Ok(Some(desc)) = parser.try_parse_string() {
                    return Some(desc);
                }
            }
        }
    }
    None
}

fn dir_mtime_unix_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Zero-Nix fallback `nix flake show [--json]` inspecting local `flake.lock` and cached Mantle locks.
pub fn render_nix_flake_show(dir: &Path, json: bool) -> Result<String, RunError> {
    let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let path_str = canonical_dir.to_string_lossy().into_owned();
    let system = current_compat_host_system();

    let mut dev_shells = serde_json::Map::new();
    let mantle_lock = canonical_dir.join(DEVENV_LOCK_REL_PATH);
    if mantle_lock.is_file()
        && let Ok(text) = read_bounded_text(&mantle_lock, MAX_DEVENV_NIX_BYTES)
        && let Ok(lock) = serde_json::from_str::<FlakeDevShellLock>(&text)
    {
        let mut sys_map = serde_json::Map::new();
        sys_map.insert(
            lock.name.clone(),
            serde_json::json!({
                "name": lock.name,
                "type": "derivation",
            }),
        );
        dev_shells.insert(lock.system, serde_json::Value::Object(sys_map));
    } else if canonical_dir.join("flake.nix").is_file() {
        let mut sys_map = serde_json::Map::new();
        sys_map.insert(
            "default".to_string(),
            serde_json::json!({
                "name": "default",
                "type": "derivation",
            }),
        );
        dev_shells.insert(system.to_string(), serde_json::Value::Object(sys_map));
    }

    if json {
        let doc = serde_json::json!({
            "devShells": dev_shells,
            "packages": {},
        });
        let rendered = serde_json::to_string_pretty(&doc)
            .map_err(|err| RunError::Internal(format!("serializing flake show JSON: {err}")))?;
        return Ok(format!("{rendered}\n"));
    }

    let mut out = String::new();
    let _ = writeln!(out, "path:{path_str}");
    if dev_shells.is_empty() {
        let _ = writeln!(out, "└───(no static flake outputs cached; run `mantle develop` or set `MANTLE_REMOTE_EVAL_HOST`)");
    } else {
        let _ = writeln!(out, "└───devShells");
        for (sys, shells) in &dev_shells {
            let _ = writeln!(out, "    └───{sys}");
            if let Some(map) = shells.as_object() {
                for shell_name in map.keys() {
                    let _ = writeln!(out, "        └───{shell_name}: development environment '{shell_name}'");
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Zero-Nix `nix store` Subcommands (`ping`, `ls`, `path-info`, `prefetch-file`)
// & `nix-prefetch-url`
// ---------------------------------------------------------------------------

/// Result of prefetching a URL via `nix store prefetch-file` or `nix-prefetch-url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchResult {
    pub url: String,
    pub name: String,
    pub algo: HashAlgo,
    pub hash: NixHash,
    pub size_bytes: u64,
    pub store_path: String,
}

/// Execute `nix store <ping|ls|path-info|prefetch-file> ...` directly in pure Rust.
pub fn cmd_compat_nix_store_subcmd(args: &[OsString]) -> Result<i32, RunError> {
    let mut store_url: Option<String> = None;
    let mut subcmd: Option<String> = None;
    let mut rest: Vec<OsString> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if subcmd.is_none() {
            match arg.as_ref() {
                "--store" => {
                    let val = args
                        .get(idx + 1)
                        .ok_or_else(|| RunError::Internal("`--store` requires a URL".into()))?;
                    store_url = Some(val.to_string_lossy().into_owned());
                    idx += 2;
                    continue;
                }
                _ if arg.starts_with("--store=") => {
                    if let Some(val) = arg.strip_prefix("--store=") {
                        store_url = Some(val.to_string());
                    }
                    idx += 1;
                    continue;
                }
                _ if !arg.starts_with('-') => {
                    subcmd = Some(arg.into_owned());
                    idx += 1;
                    continue;
                }
                _ => {
                    rest.push(args[idx].clone());
                    idx += 1;
                    continue;
                }
            }
        }
        rest.push(args[idx].clone());
        idx += 1;
    }

    let Some(subcmd) = subcmd else {
        return Err(RunError::Internal(
            "usage: nix store <ping|ls|path-info|prefetch-file> [options]".into(),
        ));
    };

    let out = match subcmd.as_str() {
        "ping" => {
            let mut json = false;
            let mut ping_store = store_url;
            let mut i = 0usize;
            while i < rest.len() {
                let a = rest[i].to_string_lossy();
                match a.as_ref() {
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    "--store" => {
                        let val = rest
                            .get(i + 1)
                            .ok_or_else(|| RunError::Internal("`nix store ping --store` requires a URL".into()))?;
                        ping_store = Some(val.to_string_lossy().into_owned());
                        i += 2;
                    }
                    _ if a.starts_with("--store=") => {
                        if let Some(val) = a.strip_prefix("--store=") {
                            ping_store = Some(val.to_string());
                        }
                        i += 1;
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            render_nix_store_ping(ping_store.as_deref(), json)?
        }
        "ls" => render_nix_store_ls(&rest)?,
        "path-info" => render_nix_store_path_info(&rest)?,
        "prefetch-file" => render_nix_store_prefetch_file(&rest)?,
        other => {
            return Err(RunError::Internal(format!(
                "unsupported direct `nix store {other}`; expected ping, ls, path-info, or prefetch-file"
            )));
        }
    };

    print!("{out}");
    Ok(0)
}

/// Render `nix store ping [--store <URL>] [--json]` output.
pub fn render_nix_store_ping(store_url: Option<&str>, json: bool) -> Result<String, RunError> {
    let effective = store_url.map(str::trim).filter(|s| !s.is_empty());

    if let Some(url) = effective
        && (url.starts_with("http://") || url.starts_with("https://"))
    {
        let parsed = Url::parse(url)
            .map_err(|err| RunError::Internal(format!("invalid --store URL '{url}': {err}")))?;
        let base = parsed.as_str().trim_end_matches('/');
        let cache_info_url = format!("{base}/nix-cache-info");
        let agent = build_compat_http_agent();
        let response = agent
            .get(&cache_info_url)
            .header("user-agent", "mantle-compat/0.1")
            .call()
            .map_err(|err| RunError::Internal(format!("fetching '{cache_info_url}': {err}")))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(RunError::Internal(format!(
                "store ping '{cache_info_url}' returned HTTP {status}"
            )));
        }
        let mut body = Vec::new();
        response
            .into_body()
            .with_config()
            .limit(MAX_HTTP_CACHE_INFO_BYTES + 1)
            .reader()
            .read_to_end(&mut body)
            .map_err(|err| RunError::Internal(format!("reading '{cache_info_url}': {err}")))?;
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_HTTP_CACHE_INFO_BYTES {
            return Err(RunError::Internal(format!(
                "nix-cache-info response from '{cache_info_url}' exceeded {MAX_HTTP_CACHE_INFO_BYTES} bytes"
            )));
        }
        let text = String::from_utf8(body)
            .map_err(|err| RunError::Internal(format!("nix-cache-info from '{cache_info_url}' is not UTF-8: {err}")))?;

        let mut store_dir = "/nix/store".to_string();
        let mut want_mass_query = false;
        let mut priority: Option<i64> = None;
        for line in text.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                match key {
                    "StoreDir" => store_dir = val.to_string(),
                    "WantMassQuery" => want_mass_query = val == "1" || val.eq_ignore_ascii_case("true"),
                    "Priority" => priority = val.parse::<i64>().ok(),
                    _ => {}
                }
            }
        }

        if json {
            let mut obj = serde_json::Map::new();
            obj.insert("url".to_string(), serde_json::Value::String(base.to_string()));
            obj.insert("storeDir".to_string(), serde_json::Value::String(store_dir));
            obj.insert("trusted".to_string(), serde_json::Value::Bool(true));
            obj.insert("wantMassQuery".to_string(), serde_json::Value::Bool(want_mass_query));
            if let Some(p) = priority {
                obj.insert("priority".to_string(), serde_json::json!(p));
            }
            let rendered = serde_json::to_string(&serde_json::Value::Object(obj))
                .map_err(|err| RunError::Internal(format!("serializing store ping JSON: {err}")))?;
            return Ok(format!("{rendered}\n"));
        }

        let mut out = String::new();
        let _ = writeln!(out, "Store URL: {base}");
        let _ = writeln!(out, "StoreDir: {store_dir}");
        let _ = writeln!(out, "WantMassQuery: {}", if want_mass_query { 1 } else { 0 });
        if let Some(p) = priority {
            let _ = writeln!(out, "Priority: {p}");
        }
        return Ok(out);
    }

    // Local store health check.
    let (display_url, local_dir) = match effective {
        Some(url) if url.starts_with("file://") => {
            let p = PathBuf::from(url.trim_start_matches("file://"));
            (url.to_string(), p)
        }
        Some(url) if url.starts_with('/') => (format!("local?root={url}"), PathBuf::from(url)),
        Some(other) => (other.to_string(), default_local_store_dir()),
        None => ("local".to_string(), default_local_store_dir()),
    };

    if !local_dir.exists() && local_dir != Path::new("/nix/store") {
        return Err(RunError::Internal(format!(
            "local store directory '{}' does not exist",
            local_dir.display()
        )));
    }

    if json {
        let doc = serde_json::json!({
            "url": display_url,
            "trusted": true,
            "version": NIX_COMPAT_VERSION,
        });
        let rendered = serde_json::to_string(&doc)
            .map_err(|err| RunError::Internal(format!("serializing local store ping JSON: {err}")))?;
        return Ok(format!("{rendered}\n"));
    }

    Ok(format!("Store URL: {display_url}\nVersion: {NIX_COMPAT_VERSION}\nTrusted: 1\n"))
}

fn default_local_store_dir() -> PathBuf {
    if Path::new("/nix/store").is_dir() {
        PathBuf::from("/nix/store")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".local").join("state").join("crunch")
    } else {
        PathBuf::from("/nix/store")
    }
}

/// Render `nix store ls [--long|-l] [--recursive|-R] [--json] <store-path>` output.
pub fn render_nix_store_ls(args: &[OsString]) -> Result<String, RunError> {
    let mut long = false;
    let mut recursive = false;
    let mut json = false;
    let mut target: Option<PathBuf> = None;

    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--long" | "-l" => long = true,
            "--recursive" | "-R" => recursive = true,
            "--json" => json = true,
            "-lR" | "-Rl" => {
                long = true;
                recursive = true;
            }
            _ if s.starts_with('-') => {
                return Err(RunError::Internal(format!("unsupported flag '{s}' for `nix store ls`")));
            }
            _ => {
                if target.is_none() {
                    target = Some(PathBuf::from(arg));
                }
            }
        }
    }

    let Some(path) = target else {
        return Err(RunError::Internal(
            "usage: nix store ls [--long|-l] [--recursive|-R] [--json] <path>".into(),
        ));
    };

    let meta = fs::symlink_metadata(&path)
        .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;

    if json {
        let node = build_local_ls_json(&path, recursive, 0)?;
        let rendered = serde_json::to_string_pretty(&node)
            .map_err(|err| RunError::Internal(format!("serializing `nix store ls --json`: {err}")))?;
        return Ok(format!("{rendered}\n"));
    }

    let mut out = String::new();
    if meta.is_dir() {
        render_local_ls_dir(&mut out, &path, "", long, recursive, 0)?;
    } else {
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        render_local_ls_entry(&mut out, &path, &label, &meta, long)?;
    }
    Ok(out)
}

fn build_local_ls_json(path: &Path, recursive: bool, depth: usize) -> Result<serde_json::Value, RunError> {
    if depth > MAX_COMPAT_NAR_DEPTH {
        return Err(RunError::Internal("directory recursion depth limit exceeded".into()));
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)
            .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", path.display())))?;
        Ok(serde_json::json!({
            "type": "symlink",
            "target": target.to_string_lossy(),
        }))
    } else if ft.is_file() {
        let executable = is_executable_metadata(&meta);
        let mut map = serde_json::Map::new();
        map.insert("type".to_string(), serde_json::Value::String("regular".to_string()));
        map.insert("size".to_string(), serde_json::json!(meta.len()));
        if executable {
            map.insert("executable".to_string(), serde_json::Value::Bool(true));
        }
        Ok(serde_json::Value::Object(map))
    } else if ft.is_dir() {
        let mut entries = serde_json::Map::new();
        if depth == 0 || recursive {
            let mut children = read_sorted_dir_entries(path)?;
            for (name, child_path) in children.drain(..) {
                let child_val = if recursive {
                    build_local_ls_json(&child_path, true, depth + 1)?
                } else {
                    let cmeta = fs::symlink_metadata(&child_path)
                        .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", child_path.display())))?;
                    if cmeta.file_type().is_dir() {
                        serde_json::json!({ "type": "directory" })
                    } else {
                        build_local_ls_json(&child_path, false, depth + 1)?
                    }
                };
                entries.insert(name, child_val);
            }
        }
        Ok(serde_json::json!({
            "type": "directory",
            "entries": entries,
        }))
    } else {
        Err(RunError::Internal(format!(
            "unsupported file type at '{}'",
            path.display()
        )))
    }
}

fn render_local_ls_dir(
    out: &mut String,
    dir: &Path,
    rel_prefix: &str,
    long: bool,
    recursive: bool,
    depth: usize,
) -> Result<(), RunError> {
    if depth > MAX_COMPAT_NAR_DEPTH {
        return Err(RunError::Internal("directory recursion depth limit exceeded".into()));
    }
    for (name, child_path) in read_sorted_dir_entries(dir)? {
        let meta = fs::symlink_metadata(&child_path)
            .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", child_path.display())))?;
        let display_name = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        render_local_ls_entry(out, &child_path, &display_name, &meta, long)?;
        if recursive && meta.file_type().is_dir() {
            render_local_ls_dir(out, &child_path, &display_name, long, true, depth + 1)?;
        }
    }
    Ok(())
}

fn render_local_ls_entry(
    out: &mut String,
    path: &Path,
    display_name: &str,
    meta: &fs::Metadata,
    long: bool,
) -> Result<(), RunError> {
    if !long {
        let _ = writeln!(out, "{display_name}");
        return Ok(());
    }
    let ft = meta.file_type();
    if ft.is_dir() {
        let _ = writeln!(out, "dr-xr-xr-x {:>12} {display_name}", 0);
    } else if ft.is_symlink() {
        let target = fs::read_link(path)
            .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", path.display())))?;
        let _ = writeln!(out, "lrwxrwxrwx {:>12} {display_name} -> {}", 0, target.display());
    } else {
        let mode = if is_executable_metadata(meta) {
            "-r-xr-xr-x"
        } else {
            "-r--r--r--"
        };
        let _ = writeln!(out, "{mode} {:>12} {display_name}", meta.len());
    }
    Ok(())
}

fn read_sorted_dir_entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, RunError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)
        .map_err(|err| RunError::Internal(format!("reading directory '{}': {err}", dir.display())))?
    {
        let entry = entry.map_err(|err| RunError::Internal(format!("iterating '{}': {err}", dir.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(entries)
}

#[cfg(unix)]
fn is_executable_metadata(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & 0o111) != 0
}

#[cfg(not(unix))]
fn is_executable_metadata(_meta: &fs::Metadata) -> bool {
    false
}

/// Structured Nix-compatible path-info record emitted by `nix store path-info --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NixStorePathInfoRecord {
    pub path: String,
    pub nar_hash: String,
    pub nar_size: u64,
    pub references: Vec<String>,
    pub signatures: Vec<String>,
    pub valid: bool,
}

/// Render `nix store path-info [--json] [--sigs] [-r|--recursive] [-S|--closure-size] <paths...>`.
pub fn render_nix_store_path_info(args: &[OsString]) -> Result<String, RunError> {
    let mut json = false;
    let mut sigs = false;
    let mut recursive = false;
    let mut show_size = false;
    let mut paths: Vec<PathBuf> = Vec::new();

    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--json" => json = true,
            "--sigs" => sigs = true,
            "-r" | "--recursive" => recursive = true,
            "-S" | "--closure-size" | "-s" | "--size" => show_size = true,
            _ if s.starts_with('-') => {
                return Err(RunError::Internal(format!(
                    "unsupported flag '{s}' for `nix store path-info`"
                )));
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }

    if paths.is_empty() {
        return Err(RunError::Internal(
            "usage: nix store path-info [--json] [--sigs] [-r|--recursive] <paths...>".into(),
        ));
    }

    let expanded_paths: Vec<PathBuf> = if recursive {
        compute_store_requisites(&paths)?
            .into_iter()
            .map(PathBuf::from)
            .collect()
    } else {
        paths
    };

    let mut records: BTreeMap<String, NixStorePathInfoRecord> = BTreeMap::new();
    for path in &expanded_paths {
        let key = path.to_string_lossy().into_owned();
        if !path.exists() && fs::symlink_metadata(path).is_err() {
            return Err(RunError::Internal(format!("store path '{}' does not exist", path.display())));
        }
        let obs = observe_path_absolutized(path, HashAlgo::Sha256)?;
        let refs = scan_local_store_references(path)?;
        records.insert(
            key.clone(),
            NixStorePathInfoRecord {
                path: key,
                nar_hash: obs.digest.to_sri_string(),
                nar_size: obs.nar_size,
                references: refs,
                signatures: Vec::new(),
                valid: true,
            },
        );
    }

    if json {
        let rendered = serde_json::to_string_pretty(&records)
            .map_err(|err| RunError::Internal(format!("serializing `nix store path-info --json`: {err}")))?;
        return Ok(format!("{rendered}\n"));
    }

    let mut out = String::new();
    for rec in records.values() {
        if sigs || show_size {
            let _ = writeln!(out, "{}\t{}\t{}", rec.path, rec.nar_hash, rec.nar_size);
        } else {
            let _ = writeln!(out, "{}", rec.path);
        }
    }
    Ok(out)
}

fn render_nix_store_prefetch_file(args: &[OsString]) -> Result<String, RunError> {
    let mut json = false;
    let mut name: Option<String> = None;
    let mut algo = HashAlgo::Sha256;
    let mut expected_hash: Option<String> = None;
    let mut url: Option<String> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--json" => {
                json = true;
                idx += 1;
            }
            "--name" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--name` requires a filename".into()))?;
                name = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--hash-type" | "--type" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal(format!("`{arg}` requires a hash algorithm")))?
                    .to_string_lossy();
                algo = parse_hash_algorithm(&val).map_err(|e| RunError::Internal(e.to_string()))?;
                idx += 2;
            }
            "--expected-hash" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--expected-hash` requires a hash".into()))?;
                expected_hash = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--executable" | "--unpack" => {
                idx += 1;
            }
            _ if arg.starts_with("--name=") => {
                name = arg.strip_prefix("--name=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with("--hash-type=") => {
                if let Some(val) = arg.strip_prefix("--hash-type=") {
                    algo = parse_hash_algorithm(val).map_err(|e| RunError::Internal(e.to_string()))?;
                }
                idx += 1;
            }
            _ if arg.starts_with("--expected-hash=") => {
                expected_hash = arg.strip_prefix("--expected-hash=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(RunError::Internal(format!(
                    "unsupported flag '{arg}' for `nix store prefetch-file`"
                )));
            }
            _ => {
                if url.is_none() {
                    url = Some(arg.into_owned());
                }
                idx += 1;
            }
        }
    }

    let Some(url) = url else {
        return Err(RunError::Internal(
            "usage: nix store prefetch-file [--json] [--name <NAME>] <url>".into(),
        ));
    };

    let result = prefetch_url_artifact(&url, name.as_deref(), algo, expected_hash.as_deref())?;
    if json {
        let doc = serde_json::json!({
            "hash": result.hash.to_sri_string(),
            "storePath": result.store_path,
        });
        let rendered = serde_json::to_string_pretty(&doc)
            .map_err(|err| RunError::Internal(format!("serializing prefetch-file JSON: {err}")))?;
        Ok(format!("{rendered}\n"))
    } else {
        Ok(format!(
            "Downloaded '{}' to '{}' (hash '{}').\n",
            result.url,
            result.store_path,
            result.hash.to_sri_string()
        ))
    }
}

/// Execute classic `nix-prefetch-url [--print-path] [--name <NAME>] [--type <algo>] <url> [expected-hash]`.
pub fn cmd_compat_nix_prefetch_url(args: &[OsString]) -> Result<i32, RunError> {
    let out = render_nix_prefetch_url(args)?;
    print!("{out}");
    Ok(0)
}

/// Pure-Rust implementation of `nix-prefetch-url` returning exact stdout text.
pub fn render_nix_prefetch_url(args: &[OsString]) -> Result<String, RunError> {
    let mut print_path = false;
    let mut name: Option<String> = None;
    let mut algo = HashAlgo::Sha256;
    let mut positionals: Vec<String> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--version" | "-V" => {
                return Ok("nix-prefetch-url (Mantle zero-Nix compat) 2.36.0\n".to_string());
            }
            "--print-path" => {
                print_path = true;
                idx += 1;
            }
            "--name" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--name` requires a filename".into()))?;
                name = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--type" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`--type` requires a hash algorithm".into()))?
                    .to_string_lossy();
                algo = parse_hash_algorithm(&val).map_err(|e| RunError::Internal(e.to_string()))?;
                idx += 2;
            }
            "--unpack" | "--executable" => {
                idx += 1;
            }
            _ if arg.starts_with("--name=") => {
                name = arg.strip_prefix("--name=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with("--type=") => {
                if let Some(val) = arg.strip_prefix("--type=") {
                    algo = parse_hash_algorithm(val).map_err(|e| RunError::Internal(e.to_string()))?;
                }
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(RunError::Internal(format!(
                    "unsupported flag '{arg}' for `nix-prefetch-url`"
                )));
            }
            _ => {
                positionals.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    let Some(url) = positionals.first() else {
        return Err(RunError::Internal(
            "usage: nix-prefetch-url [--print-path] [--name <NAME>] [--type sha256|sha512|blake3] <url> [expected-hash]"
                .into(),
        ));
    };
    let expected_hash = positionals.get(1).map(String::as_str);

    let result = prefetch_url_artifact(url, name.as_deref(), algo, expected_hash)?;
    let hash_b32 = nixbase32::encode(result.hash.digest_as_bytes());
    if print_path {
        Ok(format!("{hash_b32}\n{}\n", result.store_path))
    } else {
        Ok(format!("{hash_b32}\n"))
    }
}

/// Download a `http://`, `https://`, or `file://` URL, compute its streaming digest, and derive
/// its deterministic Nix fixed-output flat store path.
pub fn prefetch_url_artifact(
    url: &str,
    name_override: Option<&str>,
    algo: HashAlgo,
    expected_hash: Option<&str>,
) -> Result<PrefetchResult, RunError> {
    let derived_name = name_override
        .map(sanitize_store_path_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| derive_prefetch_name_from_url(url));

    let (hash, size_bytes) = if let Some(file_path_str) = url.strip_prefix("file://") {
        let p = Path::new(file_path_str);
        let meta = fs::metadata(p)
            .map_err(|err| RunError::Internal(format!("stat '{}': {err}", p.display())))?;
        let hash = hash_regular_file_streaming(p, algo)?;
        (hash, meta.len())
    } else if url.starts_with("http://") || url.starts_with("https://") {
        let _parsed = Url::parse(url)
            .map_err(|err| RunError::Internal(format!("invalid URL '{url}': {err}")))?;
        let agent = build_compat_http_agent();
        let response = agent
            .get(url)
            .header("user-agent", "mantle-compat/0.1")
            .call()
            .map_err(|err| RunError::Internal(format!("fetching '{url}': {err}")))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(RunError::Internal(format!("HTTP {status} fetching '{url}'")));
        }
        let mut body = response.into_body();
        let mut reader = body.with_config().limit(MAX_PREFETCH_BYTES + 1).reader();
        hash_reader_streaming(&mut reader, algo, MAX_PREFETCH_BYTES)?
    } else {
        return Err(RunError::Internal(format!(
            "unsupported URL scheme in '{url}'; expected http://, https://, or file://"
        )));
    };

    if let Some(exp_str) = expected_hash {
        let exp = parse_flexible_nix_hash(exp_str.trim(), Some(algo), None)?;
        if exp != hash {
            return Err(RunError::Internal(format!(
                "hash mismatch for '{url}': expected {}, got {}",
                exp.to_sri_string(),
                hash.to_sri_string()
            )));
        }
    }

    let store_path = compute_nix_flat_fixed_output_store_path(&derived_name, &hash);
    Ok(PrefetchResult {
        url: url.to_string(),
        name: derived_name,
        algo,
        hash,
        size_bytes,
        store_path,
    })
}

fn hash_reader_streaming<R: Read>(
    reader: &mut R,
    algo: HashAlgo,
    max_bytes: u64,
) -> Result<(NixHash, u64), RunError> {
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    match algo {
        HashAlgo::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading response stream: {err}")))?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return Err(RunError::Internal(format!(
                        "download exceeded {max_bytes}-byte limit"
                    )));
                }
                hasher.update(&buf[..n]);
            }
            Ok((NixHash::Sha256(hasher.finalize().into()), total))
        }
        HashAlgo::Sha512 => {
            let mut hasher = Sha512::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading response stream: {err}")))?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return Err(RunError::Internal(format!(
                        "download exceeded {max_bytes}-byte limit"
                    )));
                }
                hasher.update(&buf[..n]);
            }
            Ok((NixHash::Sha512(Box::new(hasher.finalize().into())), total))
        }
        HashAlgo::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading response stream: {err}")))?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return Err(RunError::Internal(format!(
                        "download exceeded {max_bytes}-byte limit"
                    )));
                }
                hasher.update(&buf[..n]);
            }
            Ok((NixHash::Blake3(*hasher.finalize().as_bytes()), total))
        }
        HashAlgo::Md5 | HashAlgo::Sha1 => {
            let mut data = Vec::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| RunError::Internal(format!("reading response stream: {err}")))?;
                if n == 0 {
                    break;
                }
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return Err(RunError::Internal(format!(
                        "download exceeded {max_bytes}-byte limit"
                    )));
                }
                data.extend_from_slice(&buf[..n]);
            }
            Ok((digest_bytes(&data, algo), total))
        }
    }
}

fn compute_nix_flat_fixed_output_store_path(name: &str, hash: &NixHash) -> String {
    let inner_preimage = format!("fixed:out:{}:", hash.to_nix_lowerhex_string());
    let inner_digest = Sha256::digest(inner_preimage.as_bytes());
    let inner_hex = HEXLOWER.encode(inner_digest.as_slice());
    let outer_preimage = format!("output:out:sha256:{inner_hex}:/nix/store:{name}");
    let outer_digest = Sha256::digest(outer_preimage.as_bytes());
    let mut compressed = [0u8; 20];
    for (i, &byte) in outer_digest.iter().enumerate() {
        compressed[i % 20] ^= byte;
    }
    let store_hash = nixbase32::encode(&compressed);
    format!("/nix/store/{store_hash}-{name}")
}

fn derive_prefetch_name_from_url(url: &str) -> String {
    let path_part = url.split(['?', '#']).next().unwrap_or(url);
    let candidate = path_part.rsplit('/').next().unwrap_or("source");
    let sanitized = sanitize_store_path_name(candidate);
    if sanitized.is_empty() {
        "source".to_string()
    } else {
        sanitized
    }
}

fn sanitize_store_path_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '_' | '?' | '=') {
                c
            } else {
                '_'
            }
        })
        .collect();
    cleaned.trim_start_matches('.').to_string()
}

fn build_compat_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(HTTP_GLOBAL_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(5)
        .build()
        .new_agent()
}

fn current_compat_host_system() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-linux",
        ("aarch64", "linux") => "aarch64-linux",
        ("x86_64", "macos") => "x86_64-darwin",
        ("aarch64", "macos") => "aarch64-darwin",
        _ => "x86_64-linux",
    }
}

// ---------------------------------------------------------------------------
// Zero-Nix `nix eval` Executor (Pure-Rust Evaluator + Optional SSH Fallback)
// ---------------------------------------------------------------------------

/// Execute `nix eval [--expr <expr>] [--raw|--json] ...` in pure Rust, with optional SSH
/// forwarding when `MANTLE_REMOTE_EVAL_HOST` is set for complex Nix expressions.
pub fn cmd_compat_nix_eval(args: &[OsString]) -> Result<i32, RunError> {
    let mut expr: Option<String> = None;
    let mut raw = false;
    let mut json = false;
    let mut installables: Vec<String> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--expr" => {
                let val = args
                    .get(idx + 1)
                    .ok_or_else(|| RunError::Internal("`nix eval --expr` requires an expression".into()))?;
                expr = Some(val.to_string_lossy().into_owned());
                idx += 2;
            }
            "--raw" => {
                raw = true;
                idx += 1;
            }
            "--json" => {
                json = true;
                idx += 1;
            }
            "--impure"
            | "--no-warn-dirty"
            | "--offline"
            | "--refresh"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "--read-only" => {
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--store" | "--apply" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            _ if arg.starts_with("--expr=") => {
                expr = arg.strip_prefix("--expr=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                installables.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    if let Some(expr_src) = expr.as_deref()
        && installables.is_empty()
    {
        match render_nix_eval_expr(expr_src, raw, json) {
            Ok(rendered) => {
                print!("{rendered}");
                return Ok(0);
            }
            Err(local_err) => {
                if let Some(exit_code) = try_remote_nix_eval(args)? {
                    return Ok(exit_code);
                }
                return Err(RunError::Internal(format!(
                    "{local_err}; for full Nix evaluation use `mantle eval` or set `MANTLE_REMOTE_EVAL_HOST`"
                )));
            }
        }
    }

    if let Some(exit_code) = try_remote_nix_eval(args)? {
        return Ok(exit_code);
    }

    Err(RunError::Internal(
        "complex `nix eval` installables require `mantle eval` or `MANTLE_REMOTE_EVAL_HOST` \
         (pure-Rust `nix eval --expr <expr> [--raw|--json]` is supported offline)"
            .into(),
    ))
}

fn try_remote_nix_eval(args: &[OsString]) -> Result<Option<i32>, RunError> {
    let Ok(host) = std::env::var("MANTLE_REMOTE_EVAL_HOST") else {
        return Ok(None);
    };
    let host = host.trim();
    if host.is_empty() {
        return Ok(None);
    }
    validate_remote_eval_host(host)?;

    let mut remote_cmd = String::from("nix eval");
    for arg in args {
        remote_cmd.push(' ');
        remote_cmd.push_str(&shell_quote(&arg.to_string_lossy()));
    }

    let status = Command::new("ssh")
        .arg("--")
        .arg(host)
        .arg(&remote_cmd)
        .status()
        .map_err(|err| RunError::Internal(format!("forwarding `nix eval` to '{host}': {err}")))?;
    Ok(Some(status.code().unwrap_or(1)))
}

fn validate_remote_eval_host(host: &str) -> Result<(), RunError> {
    if host.is_empty() || host.len() > MAX_REMOTE_HOST_BYTES {
        return Err(RunError::Internal(format!(
            "invalid MANTLE_REMOTE_EVAL_HOST length (must be 1..={MAX_REMOTE_HOST_BYTES})"
        )));
    }
    if host.starts_with('-')
        || host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'\0' | b';' | b'`' | b'$' | b'|' | b'&'))
    {
        return Err(RunError::Internal(format!(
            "invalid MANTLE_REMOTE_EVAL_HOST '{host}': contains disallowed characters"
        )));
    }
    Ok(())
}

/// Evaluate a Nix expression string in pure Rust and render as Nix, `--raw`, or `--json`.
pub fn render_nix_eval_expr(expr: &str, raw: bool, json: bool) -> Result<String, RunError> {
    if expr.len() > MAX_EVAL_EXPR_BYTES {
        return Err(RunError::Eval(format!(
            "nix eval expression length {} exceeds limit of {MAX_EVAL_EXPR_BYTES} bytes",
            expr.len()
        )));
    }
    let env = BTreeMap::new();
    let mut parser = NixEvalParser::new(expr);
    let val = parser.eval_full(&env)?;

    if raw && json {
        return Err(RunError::Eval("`--raw` and `--json` are mutually exclusive".into()));
    }
    if raw {
        return match val {
            NixEvalValue::Str(s) => Ok(s),
            other => Err(RunError::Eval(format!(
                "cannot coerce {} to a string for `nix eval --raw`",
                other.type_name()
            ))),
        };
    }
    if json {
        let jv = val.to_json_value()?;
        let s = serde_json::to_string(&jv)
            .map_err(|err| RunError::Eval(format!("serializing `nix eval --json`: {err}")))?;
        return Ok(format!("{s}\n"));
    }
    Ok(format!("{}\n", val.format_nix()))
}

#[derive(Debug, Clone, PartialEq)]
enum NixEvalValue {
    Int(i64),
    Bool(bool),
    Null,
    Str(String),
    List(Vec<NixEvalValue>),
    Attrs(BTreeMap<String, NixEvalValue>),
    Builtin {
        name: &'static str,
        arity: usize,
        applied: Vec<NixEvalValue>,
    },
}

impl NixEvalValue {
    fn type_name(&self) -> &'static str {
        match self {
            Self::Int(_) => "int",
            Self::Bool(_) => "bool",
            Self::Null => "null",
            Self::Str(_) => "string",
            Self::List(_) => "list",
            Self::Attrs(_) => "set",
            Self::Builtin { .. } => "lambda",
        }
    }

    fn from_json_value(val: serde_json::Value) -> Result<Self, RunError> {
        match val {
            serde_json::Value::Null => Ok(Self::Null),
            serde_json::Value::Bool(b) => Ok(Self::Bool(b)),
            serde_json::Value::Number(n) => n
                .as_i64()
                .map(Self::Int)
                .ok_or_else(|| RunError::Eval(format!("non-integer JSON number '{n}' not supported"))),
            serde_json::Value::String(s) => Ok(Self::Str(s)),
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(Self::from_json_value(item)?);
                }
                Ok(Self::List(out))
            }
            serde_json::Value::Object(map) => {
                let mut attrs = BTreeMap::new();
                for (k, v) in map {
                    attrs.insert(k, Self::from_json_value(v)?);
                }
                Ok(Self::Attrs(attrs))
            }
        }
    }

    fn to_json_value(&self) -> Result<serde_json::Value, RunError> {
        match self {
            Self::Int(n) => Ok(serde_json::json!(n)),
            Self::Bool(b) => Ok(serde_json::Value::Bool(*b)),
            Self::Null => Ok(serde_json::Value::Null),
            Self::Str(s) => Ok(serde_json::Value::String(s.clone())),
            Self::List(items) => {
                let mut arr = Vec::with_capacity(items.len());
                for item in items {
                    arr.push(item.to_json_value()?);
                }
                Ok(serde_json::Value::Array(arr))
            }
            Self::Attrs(map) => {
                let mut obj = serde_json::Map::new();
                for (k, v) in map {
                    obj.insert(k.clone(), v.to_json_value()?);
                }
                Ok(serde_json::Value::Object(obj))
            }
            Self::Builtin { name, .. } => Err(RunError::Eval(format!(
                "cannot serialize builtin function '{name}' to JSON"
            ))),
        }
    }

    fn coerce_to_string(&self) -> Result<String, RunError> {
        match self {
            Self::Str(s) => Ok(s.clone()),
            Self::Int(n) => Ok(n.to_string()),
            Self::Bool(true) => Ok("1".to_string()),
            Self::Bool(false) | Self::Null => Ok(String::new()),
            Self::List(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    parts.push(item.coerce_to_string()?);
                }
                Ok(parts.join(" "))
            }
            Self::Attrs(_) | Self::Builtin { .. } => Err(RunError::Eval(format!(
                "cannot coerce {} to string",
                self.type_name()
            ))),
        }
    }

    fn format_nix(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Bool(true) => "true".to_string(),
            Self::Bool(false) => "false".to_string(),
            Self::Null => "null".to_string(),
            Self::Str(s) => format_nix_quoted_string(s),
            Self::List(items) => {
                if items.is_empty() {
                    "[ ]".to_string()
                } else {
                    let inner: Vec<String> = items.iter().map(Self::format_nix).collect();
                    format!("[ {} ]", inner.join(" "))
                }
            }
            Self::Attrs(map) => {
                if map.is_empty() {
                    "{ }".to_string()
                } else {
                    let mut parts = Vec::with_capacity(map.len());
                    for (k, v) in map {
                        let key = if is_plain_nix_ident(k) {
                            k.clone()
                        } else {
                            format_nix_quoted_string(k)
                        };
                        parts.push(format!("{key} = {};", v.format_nix()));
                    }
                    format!("{{ {} }}", parts.join(" "))
                }
            }
            Self::Builtin { name, .. } => format!("<PRIMOP {name}>"),
        }
    }
}

fn format_nix_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn is_plain_nix_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(is_nix_ident_continue)
}

fn builtin_attrset() -> NixEvalValue {
    let mut map = BTreeMap::new();
    map.insert(
        "currentSystem".to_string(),
        NixEvalValue::Str(current_compat_host_system().to_string()),
    );
    map.insert("nixVersion".to_string(), NixEvalValue::Str("2.36.0".to_string()));
    map.insert("langVersion".to_string(), NixEvalValue::Int(6));
    map.insert("storeDir".to_string(), NixEvalValue::Str("/nix/store".to_string()));

    for &(name, arity) in &[
        ("hashString", 2usize),
        ("fromJSON", 1),
        ("toJSON", 1),
        ("toString", 1),
        ("stringLength", 1),
        ("length", 1),
        ("head", 1),
        ("tail", 1),
        ("attrNames", 1),
        ("hasAttr", 2),
        ("getAttr", 2),
        ("concatStringsSep", 2),
        ("typeOf", 1),
        ("isString", 1),
        ("isInt", 1),
        ("isBool", 1),
        ("isList", 1),
        ("isAttrs", 1),
        ("isNull", 1),
        ("getEnv", 1),
        ("pathExists", 1),
        ("readFile", 1),
    ] {
        map.insert(
            name.to_string(),
            NixEvalValue::Builtin {
                name,
                arity,
                applied: Vec::new(),
            },
        );
    }

    NixEvalValue::Attrs(map)
}

fn apply_builtin_arg(
    name: &'static str,
    arity: usize,
    mut applied: Vec<NixEvalValue>,
    arg: NixEvalValue,
) -> Result<NixEvalValue, RunError> {
    applied.push(arg);
    if applied.len() < arity {
        return Ok(NixEvalValue::Builtin { name, arity, applied });
    }
    eval_builtin_call(name, applied)
}

fn eval_builtin_call(name: &'static str, args: Vec<NixEvalValue>) -> Result<NixEvalValue, RunError> {
    match name {
        "hashString" => {
            let algo_str = expect_eval_str(&args[0], "builtins.hashString algo")?;
            let input = expect_eval_str(&args[1], "builtins.hashString input")?;
            let algo = parse_hash_algorithm(algo_str).map_err(|e| RunError::Eval(e.to_string()))?;
            let digest = digest_bytes(input.as_bytes(), algo);
            Ok(NixEvalValue::Str(HEXLOWER.encode(digest.digest_as_bytes())))
        }
        "fromJSON" => {
            let raw = expect_eval_str(&args[0], "builtins.fromJSON")?;
            let parsed: serde_json::Value = serde_json::from_str(raw)
                .map_err(|err| RunError::Eval(format!("builtins.fromJSON: {err}")))?;
            NixEvalValue::from_json_value(parsed)
        }
        "toJSON" => {
            let jv = args[0].to_json_value()?;
            let s = serde_json::to_string(&jv)
                .map_err(|err| RunError::Eval(format!("builtins.toJSON: {err}")))?;
            Ok(NixEvalValue::Str(s))
        }
        "toString" => Ok(NixEvalValue::Str(args[0].coerce_to_string()?)),
        "stringLength" => {
            let s = expect_eval_str(&args[0], "builtins.stringLength")?;
            let len = i64::try_from(s.len()).map_err(|_| RunError::Eval("string length overflow".into()))?;
            Ok(NixEvalValue::Int(len))
        }
        "length" => match &args[0] {
            NixEvalValue::List(items) => {
                let len = i64::try_from(items.len()).map_err(|_| RunError::Eval("list length overflow".into()))?;
                Ok(NixEvalValue::Int(len))
            }
            other => Err(RunError::Eval(format!(
                "builtins.length expects a list, got {}",
                other.type_name()
            ))),
        },
        "head" => match &args[0] {
            NixEvalValue::List(items) => items
                .first()
                .cloned()
                .ok_or_else(|| RunError::Eval("builtins.head called on empty list".into())),
            other => Err(RunError::Eval(format!(
                "builtins.head expects a list, got {}",
                other.type_name()
            ))),
        },
        "tail" => match &args[0] {
            NixEvalValue::List(items) => {
                if items.is_empty() {
                    Err(RunError::Eval("builtins.tail called on empty list".into()))
                } else {
                    Ok(NixEvalValue::List(items[1..].to_vec()))
                }
            }
            other => Err(RunError::Eval(format!(
                "builtins.tail expects a list, got {}",
                other.type_name()
            ))),
        },
        "attrNames" => match &args[0] {
            NixEvalValue::Attrs(map) => Ok(NixEvalValue::List(
                map.keys().cloned().map(NixEvalValue::Str).collect(),
            )),
            other => Err(RunError::Eval(format!(
                "builtins.attrNames expects an attrset, got {}",
                other.type_name()
            ))),
        },
        "hasAttr" => {
            let key = expect_eval_str(&args[0], "builtins.hasAttr")?;
            match &args[1] {
                NixEvalValue::Attrs(map) => Ok(NixEvalValue::Bool(map.contains_key(key))),
                other => Err(RunError::Eval(format!(
                    "builtins.hasAttr expects an attrset, got {}",
                    other.type_name()
                ))),
            }
        }
        "getAttr" => {
            let key = expect_eval_str(&args[0], "builtins.getAttr")?;
            match &args[1] {
                NixEvalValue::Attrs(map) => map
                    .get(key)
                    .cloned()
                    .ok_or_else(|| RunError::Eval(format!("attribute '{key}' missing"))),
                other => Err(RunError::Eval(format!(
                    "builtins.getAttr expects an attrset, got {}",
                    other.type_name()
                ))),
            }
        }
        "concatStringsSep" => {
            let sep = expect_eval_str(&args[0], "builtins.concatStringsSep sep")?;
            match &args[1] {
                NixEvalValue::List(items) => {
                    let mut parts = Vec::with_capacity(items.len());
                    for item in items {
                        parts.push(item.coerce_to_string()?);
                    }
                    Ok(NixEvalValue::Str(parts.join(sep)))
                }
                other => Err(RunError::Eval(format!(
                    "builtins.concatStringsSep expects a list, got {}",
                    other.type_name()
                ))),
            }
        }
        "typeOf" => Ok(NixEvalValue::Str(args[0].type_name().to_string())),
        "isString" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::Str(_)))),
        "isInt" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::Int(_)))),
        "isBool" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::Bool(_)))),
        "isList" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::List(_)))),
        "isAttrs" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::Attrs(_)))),
        "isNull" => Ok(NixEvalValue::Bool(matches!(args[0], NixEvalValue::Null))),
        "getEnv" => {
            let key = expect_eval_str(&args[0], "builtins.getEnv")?;
            Ok(NixEvalValue::Str(std::env::var(key).unwrap_or_default()))
        }
        "pathExists" => {
            let p = expect_eval_str(&args[0], "builtins.pathExists")?;
            Ok(NixEvalValue::Bool(Path::new(p).exists()))
        }
        "readFile" => {
            let p = expect_eval_str(&args[0], "builtins.readFile")?;
            let content = read_bounded_text(Path::new(p), MAX_DEVENV_NIX_BYTES)?;
            Ok(NixEvalValue::Str(content))
        }
        other => Err(RunError::Eval(format!("unsupported builtin '{other}'"))),
    }
}

fn expect_eval_str<'a>(val: &'a NixEvalValue, ctx: &str) -> Result<&'a str, RunError> {
    match val {
        NixEvalValue::Str(s) => Ok(s.as_str()),
        other => Err(RunError::Eval(format!(
            "{ctx} expects a string, got {}",
            other.type_name()
        ))),
    }
}

struct NixEvalParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> NixEvalParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn eval_full(&mut self, env: &BTreeMap<String, NixEvalValue>) -> Result<NixEvalValue, RunError> {
        let val = self.eval_expr(env, 0)?;
        self.skip_ws();
        if self.pos < self.bytes.len() {
            let rem = &self.src[self.pos..self.bytes.len().min(self.pos + 32)];
            return Err(RunError::Eval(format!("unexpected trailing tokens in nix eval: '{rem}'")));
        }
        Ok(val)
    }

    fn eval_expr(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        if depth > MAX_EVAL_DEPTH {
            return Err(RunError::Eval("nix eval recursion depth exceeded".into()));
        }
        self.skip_ws();
        if self.consume_kw("let") {
            return self.eval_let(env, depth + 1);
        }
        if self.consume_kw("if") {
            return self.eval_if(env, depth + 1);
        }
        self.eval_or(env, depth + 1)
    }

    fn eval_let(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut local = env.clone();
        loop {
            self.skip_ws();
            if self.consume_kw("in") {
                return self.eval_expr(&local, depth + 1);
            }
            let ident = self
                .parse_ident()
                .ok_or_else(|| RunError::Eval("expected binding name or `in` inside `let`".into()))?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(RunError::Eval(format!("expected '=' after `let` binding '{ident}'")));
            }
            self.pos += 1;
            let val = self.eval_expr(&local, depth + 1)?;
            self.skip_ws();
            if self.peek() != Some(b';') {
                return Err(RunError::Eval(format!("expected ';' after `let` binding '{ident}'")));
            }
            self.pos += 1;
            local.insert(ident, val);
        }
    }

    fn eval_if(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let cond = self.eval_expr(env, depth + 1)?;
        let cond_bool = match cond {
            NixEvalValue::Bool(b) => b,
            other => {
                return Err(RunError::Eval(format!(
                    "`if` condition must be bool, got {}",
                    other.type_name()
                )));
            }
        };
        self.skip_ws();
        if !self.consume_kw("then") {
            return Err(RunError::Eval("expected `then` in `if` expression".into()));
        }
        let then_val = self.eval_expr(env, depth + 1)?;
        self.skip_ws();
        if !self.consume_kw("else") {
            return Err(RunError::Eval("expected `else` in `if` expression".into()));
        }
        let else_val = self.eval_expr(env, depth + 1)?;
        Ok(if cond_bool { then_val } else { else_val })
    }

    fn eval_or(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_and(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.consume_str("||") {
                let right = self.eval_and(env, depth + 1)?;
                match (left, right) {
                    (NixEvalValue::Bool(a), NixEvalValue::Bool(b)) => left = NixEvalValue::Bool(a || b),
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot apply `||` to {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_and(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_eq(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.consume_str("&&") {
                let right = self.eval_eq(env, depth + 1)?;
                match (left, right) {
                    (NixEvalValue::Bool(a), NixEvalValue::Bool(b)) => left = NixEvalValue::Bool(a && b),
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot apply `&&` to {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_eq(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_cmp(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.consume_str("==") {
                let right = self.eval_cmp(env, depth + 1)?;
                left = NixEvalValue::Bool(left == right);
            } else if self.consume_str("!=") {
                let right = self.eval_cmp(env, depth + 1)?;
                left = NixEvalValue::Bool(left != right);
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_cmp(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_update(env, depth + 1)?;
        loop {
            self.skip_ws();
            let op = if self.consume_str("<=") {
                "<="
            } else if self.consume_str(">=") {
                ">="
            } else if self.peek() == Some(b'<') {
                self.pos += 1;
                "<"
            } else if self.peek() == Some(b'>') {
                self.pos += 1;
                ">"
            } else {
                break;
            };
            let right = self.eval_update(env, depth + 1)?;
            left = match (left, right) {
                (NixEvalValue::Int(a), NixEvalValue::Int(b)) => NixEvalValue::Bool(match op {
                    "<=" => a <= b,
                    ">=" => a >= b,
                    "<" => a < b,
                    _ => a > b,
                }),
                (NixEvalValue::Str(a), NixEvalValue::Str(b)) => NixEvalValue::Bool(match op {
                    "<=" => a <= b,
                    ">=" => a >= b,
                    "<" => a < b,
                    _ => a > b,
                }),
                (a, b) => {
                    return Err(RunError::Eval(format!(
                        "cannot compare {} and {} with `{op}`",
                        a.type_name(),
                        b.type_name()
                    )));
                }
            };
        }
        Ok(left)
    }

    fn eval_update(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_add(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.consume_str("//") {
                let right = self.eval_add(env, depth + 1)?;
                match (left, right) {
                    (NixEvalValue::Attrs(mut a), NixEvalValue::Attrs(b)) => {
                        a.extend(b);
                        left = NixEvalValue::Attrs(a);
                    }
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot apply `//` to {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                }
            } else if self.consume_str("++") {
                let right = self.eval_add(env, depth + 1)?;
                match (left, right) {
                    (NixEvalValue::List(mut a), NixEvalValue::List(b)) => {
                        a.extend(b);
                        left = NixEvalValue::List(a);
                    }
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot apply `++` to {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                }
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_add(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_mul(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b'+') && self.peek_at(1) != Some(b'+') {
                self.pos += 1;
                let right = self.eval_mul(env, depth + 1)?;
                left = match (left, right) {
                    (NixEvalValue::Int(a), NixEvalValue::Int(b)) => NixEvalValue::Int(
                        a.checked_add(b)
                            .ok_or_else(|| RunError::Eval("integer overflow in `+`".into()))?,
                    ),
                    (NixEvalValue::Str(mut a), NixEvalValue::Str(b)) => {
                        a.push_str(&b);
                        NixEvalValue::Str(a)
                    }
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot add {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                };
            } else if self.peek() == Some(b'-') && self.peek_at(1) != Some(b'>') {
                self.pos += 1;
                let right = self.eval_mul(env, depth + 1)?;
                left = match (left, right) {
                    (NixEvalValue::Int(a), NixEvalValue::Int(b)) => NixEvalValue::Int(
                        a.checked_sub(b)
                            .ok_or_else(|| RunError::Eval("integer overflow in `-`".into()))?,
                    ),
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot subtract {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_mul(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut left = self.eval_unary(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b'*') {
                self.pos += 1;
                let right = self.eval_unary(env, depth + 1)?;
                left = match (left, right) {
                    (NixEvalValue::Int(a), NixEvalValue::Int(b)) => NixEvalValue::Int(
                        a.checked_mul(b)
                            .ok_or_else(|| RunError::Eval("integer overflow in `*`".into()))?,
                    ),
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot multiply {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                };
            } else if self.peek() == Some(b'/') && self.peek_at(1) != Some(b'/') && self.peek_at(1) != Some(b'*') {
                self.pos += 1;
                let right = self.eval_unary(env, depth + 1)?;
                left = match (left, right) {
                    (NixEvalValue::Int(a), NixEvalValue::Int(b)) => {
                        if b == 0 {
                            return Err(RunError::Eval("division by zero".into()));
                        }
                        NixEvalValue::Int(
                            a.checked_div(b)
                                .ok_or_else(|| RunError::Eval("integer overflow in `/`".into()))?,
                        )
                    }
                    (a, b) => {
                        return Err(RunError::Eval(format!(
                            "cannot divide {} and {}",
                            a.type_name(),
                            b.type_name()
                        )));
                    }
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn eval_unary(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        self.skip_ws();
        if self.peek() == Some(b'!') && self.peek_at(1) != Some(b'=') {
            self.pos += 1;
            let val = self.eval_unary(env, depth + 1)?;
            return match val {
                NixEvalValue::Bool(b) => Ok(NixEvalValue::Bool(!b)),
                other => Err(RunError::Eval(format!(
                    "cannot apply `!` to {}",
                    other.type_name()
                ))),
            };
        }
        if self.peek() == Some(b'-') {
            self.pos += 1;
            let val = self.eval_unary(env, depth + 1)?;
            return match val {
                NixEvalValue::Int(n) => Ok(NixEvalValue::Int(
                    n.checked_neg()
                        .ok_or_else(|| RunError::Eval("integer overflow in unary `-`".into()))?,
                )),
                other => Err(RunError::Eval(format!(
                    "cannot negate {}",
                    other.type_name()
                ))),
            };
        }
        self.eval_app(env, depth + 1)
    }

    fn eval_app(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut val = self.eval_select(env, depth + 1)?;
        while matches!(val, NixEvalValue::Builtin { .. }) {
            self.skip_ws();
            if !self.looks_like_atom_start() {
                break;
            }
            let arg = self.eval_select(env, depth + 1)?;
            val = match val {
                NixEvalValue::Builtin { name, arity, applied } => apply_builtin_arg(name, arity, applied, arg)?,
                other => other,
            };
        }
        Ok(val)
    }

    fn eval_select(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        let mut val = self.eval_atom(env, depth + 1)?;
        loop {
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
                let key = self.parse_attr_segment(env, depth + 1)?;
                match val {
                    NixEvalValue::Attrs(ref map) => {
                        if let Some(found) = map.get(&key).cloned() {
                            val = found;
                        } else {
                            self.skip_ws();
                            if self.consume_kw("or") {
                                val = self.eval_select(env, depth + 1)?;
                            } else {
                                return Err(RunError::Eval(format!("attribute '{key}' missing")));
                            }
                        }
                    }
                    other => {
                        return Err(RunError::Eval(format!(
                            "cannot select attribute '{key}' from {}",
                            other.type_name()
                        )));
                    }
                }
            } else if self.peek() == Some(b'?') {
                self.pos += 1;
                let key = self.parse_attr_segment(env, depth + 1)?;
                val = match val {
                    NixEvalValue::Attrs(ref map) => NixEvalValue::Bool(map.contains_key(&key)),
                    _ => NixEvalValue::Bool(false),
                };
            } else {
                break;
            }
        }
        Ok(val)
    }

    fn eval_atom(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        if depth > MAX_EVAL_DEPTH {
            return Err(RunError::Eval("nix eval recursion depth exceeded".into()));
        }
        self.skip_ws();
        let Some(ch) = self.peek() else {
            return Err(RunError::Eval("unexpected end of nix expression".into()));
        };
        match ch {
            b'(' => {
                self.pos += 1;
                let val = self.eval_expr(env, depth + 1)?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return Err(RunError::Eval("expected closing ')' in nix expression".into()));
                }
                self.pos += 1;
                Ok(val)
            }
            b'[' => self.eval_list(env, depth + 1),
            b'{' => self.eval_attrset(env, false, depth + 1),
            b'"' => Ok(NixEvalValue::Str(self.eval_double_quoted_string(env, depth + 1)?)),
            b'\'' if self.peek_at(1) == Some(b'\'') => {
                Ok(NixEvalValue::Str(self.eval_indented_string(env, depth + 1)?))
            }
            b'0'..=b'9' => self.parse_int(),
            _ => {
                if self.consume_kw("rec") {
                    self.skip_ws();
                    if self.peek() == Some(b'{') {
                        return self.eval_attrset(env, true, depth + 1);
                    }
                    return Err(RunError::Eval("expected '{' after `rec`".into()));
                }
                if self.consume_kw("true") {
                    return Ok(NixEvalValue::Bool(true));
                }
                if self.consume_kw("false") {
                    return Ok(NixEvalValue::Bool(false));
                }
                if self.consume_kw("null") {
                    return Ok(NixEvalValue::Null);
                }
                if let Some(ident) = self.parse_ident() {
                    if let Some(val) = env.get(&ident) {
                        return Ok(val.clone());
                    }
                    return match ident.as_str() {
                        "builtins" => Ok(builtin_attrset()),
                        "toString" => Ok(NixEvalValue::Builtin {
                            name: "toString",
                            arity: 1,
                            applied: Vec::new(),
                        }),
                        "isNull" => Ok(NixEvalValue::Builtin {
                            name: "isNull",
                            arity: 1,
                            applied: Vec::new(),
                        }),
                        other => Err(RunError::Eval(format!("undefined variable '{other}'"))),
                    };
                }
                let snippet = &self.src[self.pos..self.bytes.len().min(self.pos + 24)];
                Err(RunError::Eval(format!("unsupported nix expression syntax near '{snippet}'")))
            }
        }
    }

    fn eval_list(&mut self, env: &BTreeMap<String, NixEvalValue>, depth: usize) -> Result<NixEvalValue, RunError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated list `[ ... ]`".into()));
            }
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(NixEvalValue::List(items));
            }
            items.push(self.eval_select(env, depth + 1)?);
        }
    }

    fn eval_attrset(
        &mut self,
        env: &BTreeMap<String, NixEvalValue>,
        is_rec: bool,
        depth: usize,
    ) -> Result<NixEvalValue, RunError> {
        self.pos += 1; // '{'
        let mut attrs = BTreeMap::new();
        let mut eval_env = env.clone();
        loop {
            self.skip_ws();
            if self.pos >= self.bytes.len() {
                return Err(RunError::Eval("unterminated attrset `{ ... }`".into()));
            }
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(NixEvalValue::Attrs(attrs));
            }
            if self.consume_kw("inherit") {
                self.skip_ws();
                let source_map = if self.peek() == Some(b'(') {
                    self.pos += 1;
                    let src_val = self.eval_expr(&eval_env, depth + 1)?;
                    self.skip_ws();
                    if self.peek() != Some(b')') {
                        return Err(RunError::Eval("expected ')' after `inherit (...)`".into()));
                    }
                    self.pos += 1;
                    match src_val {
                        NixEvalValue::Attrs(m) => Some(m),
                        other => {
                            return Err(RunError::Eval(format!(
                                "`inherit (...)` expects attrset, got {}",
                                other.type_name()
                            )));
                        }
                    }
                } else {
                    None
                };
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b';') {
                        self.pos += 1;
                        break;
                    }
                    let name = self.parse_attr_segment(&eval_env, depth + 1)?;
                    let val = if let Some(ref src) = source_map {
                        src.get(&name)
                            .cloned()
                            .ok_or_else(|| RunError::Eval(format!("inherited attribute '{name}' missing")))?
                    } else {
                        eval_env
                            .get(&name)
                            .cloned()
                            .ok_or_else(|| RunError::Eval(format!("undefined inherited variable '{name}'")))?
                    };
                    if is_rec {
                        eval_env.insert(name.clone(), val.clone());
                    }
                    attrs.insert(name, val);
                }
                continue;
            }

            let mut path = Vec::new();
            loop {
                path.push(self.parse_attr_segment(&eval_env, depth + 1)?);
                self.skip_ws();
                if self.peek() == Some(b'.') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(RunError::Eval("expected '=' in attrset binding".into()));
            }
            self.pos += 1;
            let val = self.eval_expr(&eval_env, depth + 1)?;
            self.skip_ws();
            if self.peek() != Some(b';') {
                return Err(RunError::Eval("expected ';' after attrset binding".into()));
            }
            self.pos += 1;
            insert_nested_attr(&mut attrs, &path, val.clone())?;
            if is_rec && path.len() == 1 {
                eval_env.insert(path[0].clone(), val);
            }
        }
    }

    fn eval_double_quoted_string(
        &mut self,
        env: &BTreeMap<String, NixEvalValue>,
        depth: usize,
    ) -> Result<String, RunError> {
        self.pos += 1; // '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' if self.pos + 1 < self.bytes.len() => {
                    match self.bytes[self.pos + 1] {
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
                    self.pos += 2;
                    let val = self.eval_expr(env, depth + 1)?;
                    self.skip_ws();
                    if self.peek() != Some(b'}') {
                        return Err(RunError::Eval("unterminated `${...}` interpolation in string".into()));
                    }
                    self.pos += 1;
                    out.push_str(&val.coerce_to_string()?);
                }
                _ => {
                    let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(RunError::Eval("unterminated double-quoted string".into()))
    }

    fn eval_indented_string(
        &mut self,
        env: &BTreeMap<String, NixEvalValue>,
        depth: usize,
    ) -> Result<String, RunError> {
        self.pos += 2; // "''"
        let mut raw = String::new();
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'\'' && self.peek_at(1) == Some(b'\'') {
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
                self.pos += 2;
                let val = self.eval_expr(env, depth + 1)?;
                self.skip_ws();
                if self.peek() != Some(b'}') {
                    return Err(RunError::Eval("unterminated `${...}` interpolation in indented string".into()));
                }
                self.pos += 1;
                raw.push_str(&val.coerce_to_string()?);
                continue;
            }
            let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
            raw.push(ch);
            self.pos += ch.len_utf8();
        }
        Err(RunError::Eval("unterminated indented string".into()))
    }

    fn parse_attr_segment(
        &mut self,
        env: &BTreeMap<String, NixEvalValue>,
        depth: usize,
    ) -> Result<String, RunError> {
        self.skip_ws();
        if self.peek() == Some(b'"') {
            self.eval_double_quoted_string(env, depth + 1)
        } else if let Some(ident) = self.parse_ident() {
            Ok(ident)
        } else {
            Err(RunError::Eval("expected attribute name".into()))
        }
    }

    fn parse_int(&mut self) -> Result<NixEvalValue, RunError> {
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let num = self.src[start..self.pos]
            .parse::<i64>()
            .map_err(|err| RunError::Eval(format!("invalid integer literal: {err}")))?;
        Ok(NixEvalValue::Int(num))
    }

    fn parse_ident(&mut self) -> Option<String> {
        let first = *self.bytes.get(self.pos)?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.bytes.len() && is_nix_ident_continue(self.bytes[self.pos]) {
            self.pos += 1;
        }
        Some(self.src[start..self.pos].to_string())
    }

    fn looks_like_atom_start(&self) -> bool {
        let Some(b) = self.peek() else {
            return false;
        };
        if matches!(b, b'(' | b'[' | b'{' | b'"' | b'0'..=b'9') {
            return true;
        }
        if b == b'\'' && self.peek_at(1) == Some(b'\'') {
            return true;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            // Do not treat expression-closing keywords as function arguments.
            for kw in &["in", "then", "else", "or"] {
                if self.starts_with_kw(kw) {
                    return false;
                }
            }
            return true;
        }
        false
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos.checked_add(offset)?).copied()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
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

    fn starts_with_kw(&self, kw: &str) -> bool {
        let kb = kw.as_bytes();
        if self.bytes.len().saturating_sub(self.pos) < kb.len() {
            return false;
        }
        if &self.bytes[self.pos..self.pos + kb.len()] != kb {
            return false;
        }
        !self
            .bytes
            .get(self.pos + kb.len())
            .is_some_and(|&next| is_nix_ident_continue(next))
    }

    fn consume_kw(&mut self, kw: &str) -> bool {
        if self.starts_with_kw(kw) {
            self.pos += kw.len();
            true
        } else {
            false
        }
    }

    fn consume_str(&mut self, s: &str) -> bool {
        let sb = s.as_bytes();
        if self.bytes.len().saturating_sub(self.pos) >= sb.len()
            && &self.bytes[self.pos..self.pos + sb.len()] == sb
        {
            self.pos += sb.len();
            true
        } else {
            false
        }
    }
}

fn insert_nested_attr(
    attrs: &mut BTreeMap<String, NixEvalValue>,
    path: &[String],
    val: NixEvalValue,
) -> Result<(), RunError> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        attrs.insert(first.clone(), val);
        return Ok(());
    }
    let child = attrs
        .entry(first.clone())
        .or_insert_with(|| NixEvalValue::Attrs(BTreeMap::new()));
    match child {
        NixEvalValue::Attrs(sub) => insert_nested_attr(sub, rest, val),
        other => Err(RunError::Eval(format!(
            "cannot assign nested attribute under non-attrset {}",
            other.type_name()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Classic `nix-store` Binary Shim & Pure-Rust NAR Dump/Restore + Refscanner
// ---------------------------------------------------------------------------

/// Stream a filesystem path (regular file, symlink, or directory tree) into exact Nix NAR bytes.
///
/// Produces 100% byte-identical output to `crunch_nar::observe_path` and upstream `nix-store --dump`.
pub fn write_path_to_nar<W: Write>(path: &Path, writer: &mut W) -> Result<(), RunError> {
    let node = nar::writer::open(writer)
        .map_err(|err| RunError::Internal(format!("initializing NAR stream for '{}': {err}", path.display())))?;
    write_nar_node_recursive(path, node, 0)
}

fn write_nar_node_recursive<W: Write>(
    path: &Path,
    node: nar::writer::Node<'_, W>,
    depth: usize,
) -> Result<(), RunError> {
    if depth > MAX_COMPAT_NAR_DEPTH {
        return Err(RunError::Internal(format!(
            "NAR dump exceeded max directory depth {MAX_COMPAT_NAR_DEPTH} at '{}'",
            path.display()
        )));
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|err| RunError::Internal(format!("stat '{}': {err}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)
            .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", path.display())))?;
        let target_bytes = os_str_to_bytes(target.as_os_str());
        node.symlink(target_bytes)
            .map_err(|err| RunError::Internal(format!("writing NAR symlink '{}': {err}", path.display())))?;
        Ok(())
    } else if ft.is_file() {
        let executable = is_executable_metadata(&meta);
        let size = meta.len();
        let file = fs::File::open(path)
            .map_err(|err| RunError::Internal(format!("opening '{}': {err}", path.display())))?;
        let mut reader = BufReader::new(file);
        node.file(executable, size, &mut reader)
            .map_err(|err| RunError::Internal(format!("writing NAR file '{}': {err}", path.display())))?;
        Ok(())
    } else if ft.is_dir() {
        let mut entries: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        for entry in fs::read_dir(path)
            .map_err(|err| RunError::Internal(format!("reading directory '{}': {err}", path.display())))?
        {
            let entry = entry.map_err(|err| RunError::Internal(format!("iterating '{}': {err}", path.display())))?;
            let name_bytes = os_str_to_bytes(&entry.file_name()).to_vec();
            entries.push((name_bytes, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut dir = node
            .directory()
            .map_err(|err| RunError::Internal(format!("starting NAR directory '{}': {err}", path.display())))?;
        for (name_bytes, child_path) in entries {
            let child_node = dir
                .entry(&name_bytes)
                .map_err(|err| RunError::Internal(format!("writing NAR entry '{}': {err}", child_path.display())))?;
            write_nar_node_recursive(&child_path, child_node, depth + 1)?;
        }
        dir.close()
            .map_err(|err| RunError::Internal(format!("closing NAR directory '{}': {err}", path.display())))?;
        Ok(())
    } else {
        Err(RunError::Internal(format!(
            "unsupported filesystem entry type in NAR dump at '{}'",
            path.display()
        )))
    }
}

/// Extract a Nix NAR byte stream from `reader` into `dest` (creating `dest`).
pub fn restore_nar_to_path<R: BufRead + Send>(reader: &mut R, dest: &Path) -> Result<(), RunError> {
    if dest.as_os_str().is_empty() {
        return Err(RunError::Internal("NAR restore destination must not be empty".into()));
    }
    if fs::symlink_metadata(dest).is_ok() {
        return Err(RunError::Internal(format!(
            "refusing to overwrite existing destination '{}' in `nix-store --restore`",
            dest.display()
        )));
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!("creating parent directory '{}': {err}", parent.display()))
        })?;
    }
    let dyn_reader: &mut nar::reader::Reader<'_> = reader;
    let root = nar::reader::open(dyn_reader)
        .map_err(|err| RunError::Internal(format!("parsing NAR header: {err}")))?;
    restore_nar_node_recursive(root, dest, 0)
}

fn restore_nar_node_recursive(
    node: nar::reader::Node<'_, '_>,
    dest: &Path,
    depth: usize,
) -> Result<(), RunError> {
    if depth > MAX_COMPAT_NAR_DEPTH {
        return Err(RunError::Internal(format!(
            "NAR restore exceeded max directory depth {MAX_COMPAT_NAR_DEPTH} at '{}'",
            dest.display()
        )));
    }
    match node {
        nar::reader::Node::Symlink { target } => {
            let target_os = bytes_to_os_string(&target)?;
            create_symlink(&target_os, dest)
        }
        nar::reader::Node::File { executable, mut reader } => {
            let mut file = fs::File::create(dest)
                .map_err(|err| RunError::Internal(format!("creating file '{}': {err}", dest.display())))?;
            reader
                .copy(&mut file)
                .map_err(|err| RunError::Internal(format!("extracting file '{}': {err}", dest.display())))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if executable { 0o755 } else { 0o644 };
                fs::set_permissions(dest, fs::Permissions::from_mode(mode))
                    .map_err(|err| RunError::Internal(format!("setting permissions on '{}': {err}", dest.display())))?;
            }
            #[cfg(not(unix))]
            let _ = executable;
            Ok(())
        }
        nar::reader::Node::Directory(mut dir) => {
            fs::create_dir(dest)
                .map_err(|err| RunError::Internal(format!("creating directory '{}': {err}", dest.display())))?;
            while let Some(entry) = dir
                .next()
                .map_err(|err| RunError::Internal(format!("reading NAR directory entry: {err}")))?
            {
                let name_os = bytes_to_os_string(entry.name)?;
                let child_dest = dest.join(name_os);
                restore_nar_node_recursive(entry.node, &child_dest, depth + 1)?;
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
fn os_str_to_bytes(s: &OsStr) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes()
}

#[cfg(not(unix))]
fn os_str_to_bytes(s: &OsStr) -> &[u8] {
    s.as_encoded_bytes()
}

#[cfg(unix)]
fn bytes_to_os_string(bytes: &[u8]) -> Result<OsString, RunError> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn bytes_to_os_string(bytes: &[u8]) -> Result<OsString, RunError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|err| RunError::Internal(format!("non-UTF8 NAR entry name: {err}")))?;
    Ok(OsString::from(s))
}

#[cfg(unix)]
fn create_symlink(target: &OsStr, dest: &Path) -> Result<(), RunError> {
    std::os::unix::fs::symlink(target, dest)
        .map_err(|err| RunError::Internal(format!("creating symlink '{}': {err}", dest.display())))
}

#[cfg(not(unix))]
fn create_symlink(_target: &OsStr, dest: &Path) -> Result<(), RunError> {
    Err(RunError::Internal(format!(
        "symlinks are unsupported on this platform for '{}'",
        dest.display()
    )))
}

/// Scan files and symlinks under `path` for `/nix/store/<32char>-<name>` (and sibling store-dir)
/// references, returning a deduplicated, lexicographically sorted list.
pub fn scan_local_store_references(path: &Path) -> Result<Vec<String>, RunError> {
    let mut prefixes: Vec<String> = vec!["/nix/store/".to_string()];
    if let Some(parent) = path.parent()
        && let Some(file_name) = path.file_name().and_then(OsStr::to_str)
        && looks_like_nix_store_entry_name(file_name)
    {
        let parent_prefix = format!("{}/", parent.to_string_lossy().trim_end_matches('/'));
        if !prefixes.contains(&parent_prefix) {
            prefixes.push(parent_prefix);
        }
    }

    let mut refs = BTreeSet::new();
    let mut visited_files = 0usize;
    let mut scratch = Vec::new();
    scan_store_refs_recursive(path, &prefixes, &mut refs, &mut visited_files, 0, &mut scratch)?;
    Ok(refs.into_iter().collect())
}

/// Compute the BFS transitive closure (`--requisites`) of `roots` by following local on-disk
/// store references.
pub fn compute_store_requisites(roots: &[PathBuf]) -> Result<Vec<String>, RunError> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();

    for root in roots {
        let key = root.to_string_lossy().into_owned();
        if visited.insert(key) {
            queue.push_back(root.clone());
        }
    }

    while let Some(current) = queue.pop_front() {
        if visited.len() > MAX_REFSCAN_REQUISITES {
            return Err(RunError::Internal(format!(
                "requisite closure exceeded limit of {MAX_REFSCAN_REQUISITES} paths"
            )));
        }
        if fs::symlink_metadata(&current).is_err() {
            continue;
        }
        let direct_refs = scan_local_store_references(&current)?;
        for reference in direct_refs {
            if visited.insert(reference.clone()) {
                queue.push_back(PathBuf::from(reference));
            }
        }
    }

    Ok(visited.into_iter().collect())
}

fn scan_store_refs_recursive(
    path: &Path,
    prefixes: &[String],
    refs: &mut BTreeSet<String>,
    visited_files: &mut usize,
    depth: usize,
    scratch: &mut Vec<u8>,
) -> Result<(), RunError> {
    if depth > MAX_COMPAT_NAR_DEPTH {
        return Err(RunError::Internal("reference scan recursion depth exceeded".into()));
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|err| RunError::Internal(format!("stat '{}': {err}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)
            .map_err(|err| RunError::Internal(format!("reading symlink '{}': {err}", path.display())))?;
        extract_store_refs_from_bytes(os_str_to_bytes(target.as_os_str()), prefixes, refs);
        return Ok(());
    }
    if ft.is_file() {
        *visited_files = visited_files.saturating_add(1);
        if *visited_files > MAX_REFSCAN_FILES {
            return Err(RunError::Internal(format!(
                "reference scan exceeded file limit of {MAX_REFSCAN_FILES}"
            )));
        }
        if meta.len() > MAX_REFSCAN_FILE_BYTES {
            return Ok(());
        }
        let mut file = fs::File::open(path)
            .map_err(|err| RunError::Internal(format!("opening '{}': {err}", path.display())))?;
        scratch.clear();
        file.read_to_end(scratch)
            .map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))?;
        extract_store_refs_from_bytes(scratch, prefixes, refs);
        return Ok(());
    }
    if ft.is_dir() {
        for (_, child_path) in read_sorted_dir_entries(path)? {
            scan_store_refs_recursive(&child_path, prefixes, refs, visited_files, depth + 1, scratch)?;
        }
    }
    Ok(())
}

fn build_horspool_skip(needle: &[u8]) -> [usize; 256] {
    let nlen = needle.len();
    let mut skip = [nlen; 256];
    if nlen <= 1 {
        return skip;
    }
    for (i, &b) in needle[..nlen - 1].iter().enumerate() {
        skip[usize::from(b)] = nlen - 1 - i;
    }
    skip
}

fn find_subslice_horspool(haystack: &[u8], needle: &[u8], skip: &[usize; 256]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || haystack.len() < nlen {
        return None;
    }
    let last = nlen - 1;
    let last_ch = needle[last];
    let limit = haystack.len() - nlen;
    let mut i = 0usize;
    while i <= limit {
        let tail = haystack[i + last];
        if tail == last_ch && haystack[i..i + last] == needle[..last] {
            return Some(i);
        }
        i += skip[usize::from(tail)];
    }
    None
}

fn extract_store_refs_from_bytes(haystack: &[u8], prefixes: &[String], out: &mut BTreeSet<String>) {
    for prefix in prefixes {
        let pbytes = prefix.as_bytes();
        if haystack.len() < pbytes.len() + NIX_STORE_HASH_LEN + 2 {
            continue;
        }
        let skip = build_horspool_skip(pbytes);
        let mut pos = 0usize;
        while pos + pbytes.len() + NIX_STORE_HASH_LEN + 2 <= haystack.len() {
            let Some(rel) = find_subslice_horspool(&haystack[pos..], pbytes, &skip) else {
                break;
            };
            let start = pos + rel;
            let hash_start = start + pbytes.len();
            let hash_end = hash_start + NIX_STORE_HASH_LEN;
            if hash_end + 1 < haystack.len()
                && haystack[hash_start..hash_end].iter().all(|&b| is_nixbase32_byte(b))
                && haystack[hash_end] == b'-'
            {
                let mut name_end = hash_end + 1;
                while name_end < haystack.len() && is_nix_store_name_byte(haystack[name_end]) {
                    name_end += 1;
                }
                if name_end > hash_end + 1
                    && let Ok(full_path) = std::str::from_utf8(&haystack[start..name_end])
                {
                    out.insert(full_path.to_string());
                }
            }
            pos = start + 1;
        }
    }
}

fn looks_like_nix_store_entry_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > NIX_STORE_HASH_LEN + 1
        && bytes[..NIX_STORE_HASH_LEN].iter().all(|&b| is_nixbase32_byte(b))
        && bytes[NIX_STORE_HASH_LEN] == b'-'
}

fn is_nixbase32_byte(b: u8) -> bool {
    matches!(
        b,
        b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z'
    )
}

fn is_nix_store_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'=')
}

/// Execute classic `nix-store` compatibility CLI (`--version`, `-q --references|--requisites|--hash|--size`,
/// `--dump`, `--restore`, `--verify`).
pub fn cmd_compat_nix_store_cli(args: &[OsString]) -> Result<i32, RunError> {
    if args.is_empty() {
        return Err(RunError::Internal(
            "usage: nix-store [--version] [-q --references|--requisites|--hash|--size <paths...>] \
             [--dump <path>] [--restore <dest>] [--verify [paths...]]"
                .into(),
        ));
    }

    // Handle streaming binary operations (`--dump` to stdout, `--restore` from stdin) directly.
    let first = args[0].to_string_lossy();
    if first == "--dump" {
        let Some(path_arg) = args.get(1) else {
            return Err(RunError::Internal("usage: nix-store --dump <path>".into()));
        };
        let stdout = std::io::stdout();
        let mut handle = std::io::BufWriter::new(stdout.lock());
        write_path_to_nar(Path::new(path_arg), &mut handle)?;
        handle
            .flush()
            .map_err(|err| RunError::Internal(format!("flushing NAR stdout: {err}")))?;
        return Ok(0);
    }
    if first == "--restore" {
        let Some(dest_arg) = args.get(1) else {
            return Err(RunError::Internal("usage: nix-store --restore <dest>".into()));
        };
        let mut reader = BufReader::new(std::io::stdin());
        restore_nar_to_path(&mut reader, Path::new(dest_arg))?;
        return Ok(0);
    }

    let (rendered, exit_code) = render_nix_store_cli(args)?;
    print!("{rendered}");
    Ok(exit_code)
}

/// Pure-Rust text output renderer for classic `nix-store` query/verify/version commands.
pub fn render_nix_store_cli(args: &[OsString]) -> Result<(String, i32), RunError> {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum QueryOp {
        Default,
        References,
        Requisites,
        Hash,
        Size,
    }

    let mut is_query = false;
    let mut is_verify = false;
    let mut check_contents = false;
    let mut query_op = QueryOp::Default;
    let mut paths: Vec<PathBuf> = Vec::new();

    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--version" | "-V" => {
                return Ok((format!("{NIX_STORE_COMPAT_VERSION}\n"), 0));
            }
            "-q" | "--query" => is_query = true,
            "-qR" => {
                is_query = true;
                query_op = QueryOp::Requisites;
            }
            "--references" => {
                is_query = true;
                query_op = QueryOp::References;
            }
            "--requisites" | "-R" => {
                is_query = true;
                query_op = QueryOp::Requisites;
            }
            "--hash" => {
                is_query = true;
                query_op = QueryOp::Hash;
            }
            "--size" => {
                is_query = true;
                query_op = QueryOp::Size;
            }
            "--verify" => is_verify = true,
            "--check-contents" => check_contents = true,
            "--repair" => {}
            _ if s.starts_with('-') => {
                return Err(RunError::Internal(format!(
                    "unsupported flag '{s}' for `nix-store`; supported: --version, -q --references|--requisites|--hash|--size, --dump, --restore, --verify"
                )));
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }

    if is_verify {
        let mut out = String::new();
        let mut missing_or_bad = 0usize;
        if paths.is_empty() {
            let store_dir = default_local_store_dir();
            if !store_dir.exists() {
                let _ = writeln!(out, "store directory '{}' does not exist", store_dir.display());
                return Ok((out, 1));
            }
            return Ok((out, 0));
        }
        for path in &paths {
            if fs::symlink_metadata(path).is_err() {
                let _ = writeln!(out, "path '{}' disappeared", path.display());
                missing_or_bad += 1;
            } else if check_contents && observe_path_absolutized(path, HashAlgo::Sha256).is_err() {
                let _ = writeln!(out, "path '{}' failed content verification", path.display());
                missing_or_bad += 1;
            }
        }
        return Ok((out, if missing_or_bad == 0 { 0 } else { 1 }));
    }

    if is_query {
        if paths.is_empty() {
            return Err(RunError::Internal("`nix-store --query` requires at least one path".into()));
        }
        let mut out = String::new();
        match query_op {
            QueryOp::Default => {
                for p in &paths {
                    let _ = writeln!(out, "{}", p.display());
                }
            }
            QueryOp::References => {
                let mut all_refs = BTreeSet::new();
                for p in &paths {
                    for r in scan_local_store_references(p)? {
                        all_refs.insert(r);
                    }
                }
                for r in all_refs {
                    let _ = writeln!(out, "{r}");
                }
            }
            QueryOp::Requisites => {
                for r in compute_store_requisites(&paths)? {
                    let _ = writeln!(out, "{r}");
                }
            }
            QueryOp::Hash => {
                for p in &paths {
                    let obs = observe_path_absolutized(p, HashAlgo::Sha256)?;
                    let _ = writeln!(out, "{}", obs.digest.to_nix_nixbase32());
                }
            }
            QueryOp::Size => {
                for p in &paths {
                    let obs = observe_path_absolutized(p, HashAlgo::Sha256)?;
                    let _ = writeln!(out, "{}", obs.nar_size);
                }
            }
        }
        return Ok((out, 0));
    }

    Err(RunError::Internal(
        "usage: nix-store [--version] [-q --references|--requisites|--hash|--size <paths...>] \
         [--dump <path>] [--restore <dest>] [--verify [paths...]]"
            .into(),
    ))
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

        // Fresh install writes all 5 shims with marker, exec line, and +x permissions.
        let installed = cmd_compat_install(&bin_dir, mantle_bin, false).expect("initial install");
        assert_eq!(installed.len(), 5);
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
        assert_eq!(reinstalled.len(), 5);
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
        assert_eq!(forced.len(), 5);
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

    fn spawn_single_response_http_server(
        expected_path: &'static str,
        body: Vec<u8>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let resp = if first_line.contains(expected_path) {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = stream.write_all(resp.as_bytes());
                if first_line.contains(expected_path) {
                    let _ = stream.write_all(&body);
                }
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn nix_hash_file_path_and_convert_roundtrips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("hello.txt");
        fs::write(&file, b"abc").expect("write hello.txt");

        // 1. `nix hash file` SHA-256 (known digest of "abc").
        let hex = render_nix_hash(&os_vec(&["file", "--base16", file.to_str().unwrap()])).expect("hash file hex");
        assert_eq!(
            hex.trim(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sri = render_nix_hash(&os_vec(&["file", "--sri", file.to_str().unwrap()])).expect("hash file sri");
        assert_eq!(sri.trim(), "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=");
        let b32 = render_nix_hash(&os_vec(&["file", "--base32", file.to_str().unwrap()])).expect("hash file b32");
        assert_eq!(b32.trim().len(), 52);

        // Also test sha512 and blake3.
        let sri_512 = render_nix_hash(&os_vec(&["file", "--type", "sha512", file.to_str().unwrap()]))
            .expect("hash file sha512");
        assert!(sri_512.trim().starts_with("sha512-"));
        let sri_b3 = render_nix_hash(&os_vec(&["file", "--type", "blake3", file.to_str().unwrap()]))
            .expect("hash file blake3");
        assert!(sri_b3.trim().starts_with("blake3-"));

        // 2. `nix hash path` matches `crunch_nar::observe_path` byte-for-byte.
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("sub")).expect("mkdir tree");
        fs::write(tree.join("a.txt"), b"alpha").expect("write a.txt");
        fs::write(tree.join("sub").join("b.txt"), b"beta").expect("write b.txt");
        let expected_obs = observe_path(
            &tree,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES),
        )
        .expect("crunch_nar observe_path");
        let path_sri = render_nix_hash(&os_vec(&["path", tree.to_str().unwrap()])).expect("hash path sri");
        assert_eq!(path_sri.trim(), expected_obs.digest.to_sri_string());
        let path_b32 =
            render_nix_hash(&os_vec(&["path", "--base32", tree.to_str().unwrap()])).expect("hash path b32");
        assert_eq!(path_b32.trim(), nixbase32::encode(expected_obs.digest.digest_as_bytes()));

        // 3. `nix hash convert` SRI <-> hex <-> nixbase32 <-> base64 roundtrip + legacy subcmds.
        let to_hex = render_nix_hash(&os_vec(&[
            "convert",
            "--from",
            "sri",
            "--to",
            "base16",
            sri.trim(),
        ]))
        .expect("sri->hex");
        assert_eq!(to_hex.trim(), hex.trim());

        let to_nix32 = render_nix_hash(&os_vec(&[
            "convert",
            "--hash-algo",
            "sha256",
            "--from",
            "base16",
            "--to",
            "nix32",
            to_hex.trim(),
        ]))
        .expect("hex->nix32");
        assert_eq!(to_nix32.trim(), b32.trim());

        let back_sri = render_nix_hash(&os_vec(&[
            "convert",
            "--hash-algo",
            "sha256",
            "--from",
            "nix32",
            "--to",
            "sri",
            to_nix32.trim(),
        ]))
        .expect("nix32->sri");
        assert_eq!(back_sri.trim(), sri.trim());

        let legacy_sri = render_nix_hash(&os_vec(&["to-sri", "--type", "sha256", b32.trim()])).expect("to-sri");
        assert_eq!(legacy_sri.trim(), sri.trim());
        let legacy_b32 = render_nix_hash(&os_vec(&["to-base32", sri.trim()])).expect("to-base32");
        assert_eq!(legacy_b32.trim(), b32.trim());
        let legacy_b16 = render_nix_hash(&os_vec(&["to-base16", sri.trim()])).expect("to-base16");
        assert_eq!(legacy_b16.trim(), hex.trim());
    }

    #[test]
    fn nix_flake_metadata_human_and_json_on_v7_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("flake.nix"),
            "{\n  description = \"Zero-Nix test flake\";\n  outputs = { self }: {};\n}\n",
        )
        .expect("write flake.nix");
        let flake_lock = r#"{
  "nodes": {
    "flake-utils": {
      "locked": {
        "lastModified": 1730000000,
        "narHash": "sha256-1111111111111111111111111111111111111111111=",
        "owner": "numtide",
        "repo": "flake-utils",
        "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "type": "github"
      },
      "original": {
        "owner": "numtide",
        "repo": "flake-utils",
        "type": "github"
      }
    },
    "nixpkgs": {
      "locked": {
        "lastModified": 1740000000,
        "narHash": "sha256-2222222222222222222222222222222222222222222=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "ref": "nixos-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "flake-utils": "flake-utils",
        "nixpkgs": "nixpkgs"
      }
    }
  },
  "root": "root",
  "version": 7
}"#;
        fs::write(dir.path().join("flake.lock"), flake_lock).expect("write flake.lock");

        let human = render_nix_flake_metadata(dir.path(), false).expect("human metadata");
        assert!(human.contains("Zero-Nix test flake"), "missing description:\n{human}");
        assert!(human.contains("github:NixOS/nixpkgs/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert!(human.contains("github:numtide/flake-utils/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(human.contains("narHash=sha256-2222222222222222222222222222222222222222222="));
        assert!(human.contains("├───") && human.contains("└───"));

        let json_str = render_nix_flake_metadata(dir.path(), true).expect("json metadata");
        let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid json");
        assert_eq!(parsed["locks"]["version"], 7);
        assert_eq!(parsed["locks"]["root"], "root");
        assert_eq!(parsed["description"], "Zero-Nix test flake");
        assert!(parsed["resolvedUrl"].as_str().unwrap().starts_with("path:"));
        assert!(parsed["path"].as_str().unwrap().starts_with('/'));

        let show_json = render_nix_flake_show(dir.path(), true).expect("flake show --json");
        let show_val: serde_json::Value = serde_json::from_str(&show_json).expect("valid show json");
        assert!(show_val["devShells"].is_object());
    }

    #[test]
    fn nix_store_ping_local_and_loopback_http() {
        // Local ping (human & json).
        let local_txt = render_nix_store_ping(None, false).expect("local ping");
        assert!(local_txt.contains("Store URL:"));
        let local_json = render_nix_store_ping(None, true).expect("local ping json");
        let local_val: serde_json::Value = serde_json::from_str(&local_json).expect("json");
        assert_eq!(local_val["trusted"], true);

        // Loopback HTTP cache server returning nix-cache-info.
        let cache_info = b"StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n".to_vec();
        let (url, handle) = spawn_single_response_http_server("/nix-cache-info", cache_info.clone());
        let http_txt = render_nix_store_ping(Some(&url), false).expect("http ping text");
        assert!(http_txt.contains(&format!("Store URL: {url}")));
        assert!(http_txt.contains("StoreDir: /nix/store"));
        assert!(http_txt.contains("Priority: 30"));
        handle.join().expect("server thread");

        let (url2, handle2) = spawn_single_response_http_server("/nix-cache-info", cache_info);
        let http_json = render_nix_store_ping(Some(&url2), true).expect("http ping json");
        let v: serde_json::Value = serde_json::from_str(&http_json).expect("valid ping json");
        assert_eq!(v["url"], url2);
        assert_eq!(v["storeDir"], "/nix/store");
        assert_eq!(v["trusted"], true);
        assert_eq!(v["wantMassQuery"], true);
        assert_eq!(v["priority"], 30);
        handle2.join().expect("server thread 2");
    }

    #[test]
    fn nix_store_ls_and_path_info_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_store = dir.path().join("store");
        let dep_entry = fake_store.join("00000000000000000000000000000001-dep");
        let app_entry = fake_store.join("00000000000000000000000000000002-app");
        fs::create_dir_all(dep_entry.join("lib")).expect("mkdir dep");
        fs::write(dep_entry.join("lib").join("libdep.so"), b"dep-binary").expect("write dep");

        fs::create_dir_all(app_entry.join("bin")).expect("mkdir app");
        let run_script = app_entry.join("bin").join("run");
        fs::write(&run_script, format!("#!/bin/sh\necho {}\n", dep_entry.display())).expect("write app");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&run_script, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        }

        // `nix store ls`
        let ls_rec = render_nix_store_ls(&os_vec(&["-lR", app_entry.to_str().unwrap()])).expect("ls -lR");
        assert!(ls_rec.contains("bin"));
        assert!(ls_rec.contains("-r-xr-xr-x"));
        assert!(ls_rec.contains("bin/run"));

        let ls_json = render_nix_store_ls(&os_vec(&["--json", "-R", app_entry.to_str().unwrap()])).expect("ls --json");
        let ls_val: serde_json::Value = serde_json::from_str(&ls_json).expect("valid ls json");
        assert_eq!(ls_val["type"], "directory");
        assert_eq!(ls_val["entries"]["bin"]["entries"]["run"]["executable"], true);

        // `nix store path-info --json -r`
        let pi_json = render_nix_store_path_info(&os_vec(&["--json", "-r", app_entry.to_str().unwrap()]))
            .expect("path-info --json -r");
        let pi_val: serde_json::Value = serde_json::from_str(&pi_json).expect("valid path-info json");
        let app_key = app_entry.to_string_lossy().into_owned();
        let dep_key = dep_entry.to_string_lossy().into_owned();
        assert_eq!(pi_val[&app_key]["valid"], true);
        assert!(pi_val[&app_key]["narHash"].as_str().unwrap().starts_with("sha256-"));
        assert!(pi_val[&app_key]["narSize"].as_u64().unwrap() > 0);
        let refs = pi_val[&app_key]["references"].as_array().expect("refs array");
        assert!(refs.iter().any(|r| r.as_str() == Some(dep_key.as_str())));
        assert_eq!(pi_val[&dep_key]["valid"], true);
    }

    #[test]
    fn nix_store_prefetch_file_and_nix_prefetch_url() {
        let payload = b"hello-prefetch-payload".to_vec();
        let expected_digest = digest_bytes(&payload, HashAlgo::Sha256);
        let expected_sri = expected_digest.to_sri_string();
        let expected_b32 = nixbase32::encode(expected_digest.digest_as_bytes());

        // Loopback HTTP for `nix store prefetch-file --json`.
        let (base_url, handle) = spawn_single_response_http_server("/artifact.tar.gz", payload.clone());
        let artifact_url = format!("{base_url}/artifact.tar.gz");
        let pf_json = render_nix_store_prefetch_file(&os_vec(&["--json", &artifact_url])).expect("prefetch-file");
        let pf_val: serde_json::Value = serde_json::from_str(&pf_json).expect("prefetch json");
        assert_eq!(pf_val["hash"], expected_sri);
        let sp = pf_val["storePath"].as_str().expect("storePath");
        assert!(sp.starts_with("/nix/store/") && sp.ends_with("-artifact.tar.gz"));
        handle.join().expect("server thread");

        // `file://` URL for `nix-prefetch-url --print-path`.
        let dir = tempfile::tempdir().expect("tempdir");
        let local_file = dir.path().join("sample.bin");
        fs::write(&local_file, &payload).expect("write sample.bin");
        let file_url = format!("file://{}", local_file.display());
        let npu = render_nix_prefetch_url(&os_vec(&["--print-path", &file_url, &expected_b32]))
            .expect("nix-prefetch-url");
        let lines: Vec<&str> = npu.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], expected_b32);
        assert!(lines[1].starts_with("/nix/store/") && lines[1].ends_with("-sample.bin"));

        // Mismatched expected hash fails closed.
        let mismatch = render_nix_prefetch_url(&os_vec(&[
            &file_url,
            "sha256-0000000000000000000000000000000000000000000=",
        ]));
        assert!(mismatch.is_err());
    }

    #[test]
    fn translate_nix_compat_dispatch_copy_build_drv_store_hash_flake_eval() {
        // 1. `nix copy --from ... --to ... --no-check-sigs <paths...>`
        let copy = translate_nix_compat_dispatch(
            "nix",
            &os_vec(&[
                "copy",
                "--from",
                "https://cache.nixos.org",
                "--to",
                "http://127.0.0.1:7780",
                "--no-check-sigs",
                "/nix/store/00000000000000000000000000000001-hello",
            ]),
        )
        .expect("nix copy");
        assert_eq!(
            copy,
            NixCompatDispatch::Copy {
                from: Some("https://cache.nixos.org".to_string()),
                to: Some("http://127.0.0.1:7780".to_string()),
                no_check_sigs: true,
                paths: vec!["/nix/store/00000000000000000000000000000001-hello".to_string()],
            }
        );

        // 2. `nix build *.drv` -> BuildDrv; non-drv -> PassthroughError mentioning mantle build & MANTLE_REMOTE_EVAL_HOST.
        let drv = translate_nix_compat_dispatch(
            "nix",
            &os_vec(&["build", "/nix/store/00000000000000000000000000000001-foo.drv^*"]),
        )
        .expect("nix build drv");
        assert_eq!(
            drv,
            NixCompatDispatch::BuildDrv {
                drv_paths: vec!["/nix/store/00000000000000000000000000000001-foo.drv".to_string()],
                args: os_vec(&["/nix/store/00000000000000000000000000000001-foo.drv^*"]),
            }
        );
        let non_drv = translate_nix_compat_dispatch("nix", &os_vec(&["build", ".#app"])).expect("nix build flake");
        match non_drv {
            NixCompatDispatch::PassthroughError { subcommand, hint } => {
                assert_eq!(subcommand, "build");
                assert!(hint.contains("mantle build"));
                assert!(hint.contains("MANTLE_REMOTE_EVAL_HOST"));
            }
            other => panic!("expected PassthroughError, got {other:?}"),
        }

        // 3. `nix store` direct vs passthrough.
        let verify = translate_nix_compat_dispatch("nix", &os_vec(&["store", "verify", "--all"])).expect("store verify");
        assert_eq!(
            verify,
            NixCompatDispatch::StorePassthrough {
                subcommand: "verify".to_string(),
                args: os_vec(&["--all"]),
            }
        );
        let ping = translate_nix_compat_dispatch(
            "nix",
            &os_vec(&["--store", "https://cache.nixos.org", "store", "ping", "--json"]),
        )
        .expect("store ping");
        assert_eq!(
            ping,
            NixCompatDispatch::StoreDirect {
                args: os_vec(&["--store", "https://cache.nixos.org", "ping", "--json"]),
            }
        );

        // 4. `nix hash`, `nix flake`, `nix eval`, `nix-store`, `nix-prefetch-url`.
        assert!(matches!(
            translate_nix_compat_dispatch("nix", &os_vec(&["hash", "file", "a"])).unwrap(),
            NixCompatDispatch::Hash { .. }
        ));
        assert!(matches!(
            translate_nix_compat_dispatch("nix", &os_vec(&["flake", "metadata", "--json"])).unwrap(),
            NixCompatDispatch::Flake { .. }
        ));
        assert!(matches!(
            translate_nix_compat_dispatch("nix", &os_vec(&["eval", "--expr", "1 + 1"])).unwrap(),
            NixCompatDispatch::Eval { .. }
        ));
        assert!(matches!(
            translate_nix_compat_dispatch("nix-store", &os_vec(&["--version"])).unwrap(),
            NixCompatDispatch::ClassicNixStore { .. }
        ));
        assert!(matches!(
            translate_nix_compat_dispatch("nix-prefetch-url", &os_vec(&["https://example.com/a"])).unwrap(),
            NixCompatDispatch::PrefetchUrl { .. }
        ));
    }

    #[test]
    fn nix_eval_pure_rust_expressions_and_builtins() {
        assert_eq!(render_nix_eval_expr("1 + 1", false, false).expect("1+1"), "2\n");
        assert_eq!(
            render_nix_eval_expr("let x = 20; in if x > 10 then x * 2 + 2 else 0", false, false).expect("let/if"),
            "42\n"
        );
        assert_eq!(render_nix_eval_expr("\"hello\"", false, false).expect("str"), "\"hello\"\n");
        assert_eq!(render_nix_eval_expr("\"hello\"", true, false).expect("raw str"), "hello");
        assert_eq!(
            render_nix_eval_expr("builtins.currentSystem", true, false).expect("currentSystem"),
            current_compat_host_system()
        );
        assert_eq!(
            render_nix_eval_expr("builtins.hashString \"sha256\" \"abc\"", true, false).expect("hashString"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let json_out = render_nix_eval_expr(
            "builtins.fromJSON \"{\\\"k\\\":42,\\\"arr\\\":[1,2]}\"",
            false,
            true,
        )
        .expect("fromJSON");
        let parsed: serde_json::Value = serde_json::from_str(&json_out).expect("valid json");
        assert_eq!(parsed["k"], 42);
        assert_eq!(parsed["arr"], serde_json::json!([1, 2]));
        assert_eq!(
            render_nix_eval_expr("({ a = 1; } // { b = 2; }).b + builtins.length [ 10 20 30 ]", false, false)
                .expect("merge+length"),
            "5\n"
        );
    }

    #[test]
    fn classic_nix_store_nar_roundtrip_and_queries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_root = dir.path().join("store");
        let leaf = store_root.join("0000000000000000000000000000000a-leaf");
        let mid = store_root.join("0000000000000000000000000000000b-mid");
        let top = store_root.join("0000000000000000000000000000000c-top");

        fs::create_dir_all(&leaf).expect("mkdir leaf");
        fs::write(leaf.join("data.txt"), b"leaf-data").expect("write leaf");

        fs::create_dir_all(mid.join("bin")).expect("mkdir mid");
        let mid_exe = mid.join("bin").join("tool");
        fs::write(&mid_exe, format!("#!/bin/sh\necho {}\n", leaf.display())).expect("write mid");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mid_exe, fs::Permissions::from_mode(0o755)).expect("chmod +x");
            std::os::unix::fs::symlink("data.txt", leaf.join("link.txt")).expect("symlink");
        }

        fs::create_dir_all(&top).expect("mkdir top");
        fs::write(top.join("ref.txt"), format!("depends on {}", mid.display())).expect("write top");

        // 1. `--version`
        let (ver, rc) = render_nix_store_cli(&os_vec(&["--version"])).expect("nix-store --version");
        assert_eq!(rc, 0);
        assert!(ver.contains("nix-store"));

        // 2. `--dump` + `--restore` roundtrip and exact parity with `crunch_nar::observe_path`.
        let mut nar_buf = Vec::new();
        write_path_to_nar(&leaf, &mut nar_buf).expect("write_path_to_nar");
        let obs = observe_path(
            &leaf,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES),
        )
        .expect("observe leaf");
        assert_eq!(nar_buf.len() as u64, obs.nar_size);
        assert_eq!(digest_bytes(&nar_buf, HashAlgo::Sha256), obs.digest);

        let restored = dir.path().join("restored-leaf");
        let mut cursor = std::io::Cursor::new(&nar_buf);
        restore_nar_to_path(&mut cursor, &restored).expect("restore_nar_to_path");
        assert_eq!(fs::read(restored.join("data.txt")).expect("read restored"), b"leaf-data");
        #[cfg(unix)]
        {
            assert_eq!(
                fs::read_link(restored.join("link.txt")).expect("read restored symlink"),
                PathBuf::from("data.txt")
            );
        }
        let restored_obs = observe_path(
            &restored,
            FilesystemNarRequest::new(HashAlgo::Sha256, CaseHackPolicy::native(), MAX_COMPAT_NAR_BYTES),
        )
        .expect("observe restored");
        assert_eq!(restored_obs.digest, obs.digest);

        // 3. `-q --hash` and `-q --size`.
        let (hash_out, rc) = render_nix_store_cli(&os_vec(&["-q", "--hash", leaf.to_str().unwrap()])).expect("-q --hash");
        assert_eq!(rc, 0);
        assert_eq!(hash_out.trim(), obs.digest.to_nix_nixbase32());

        let (size_out, rc) = render_nix_store_cli(&os_vec(&["-q", "--size", leaf.to_str().unwrap()])).expect("-q --size");
        assert_eq!(rc, 0);
        assert_eq!(size_out.trim(), obs.nar_size.to_string());

        // 4. `-q --references` and `-q --requisites`.
        let (refs_out, rc) =
            render_nix_store_cli(&os_vec(&["-q", "--references", top.to_str().unwrap()])).expect("-q --references");
        assert_eq!(rc, 0);
        assert_eq!(refs_out.trim(), mid.to_string_lossy());

        let (reqs_out, rc) =
            render_nix_store_cli(&os_vec(&["-q", "--requisites", top.to_str().unwrap()])).expect("-q --requisites");
        assert_eq!(rc, 0);
        let reqs: Vec<&str> = reqs_out.lines().collect();
        assert_eq!(
            reqs,
            vec![
                leaf.to_string_lossy().as_ref(),
                mid.to_string_lossy().as_ref(),
                top.to_string_lossy().as_ref(),
            ]
        );

        // 5. `--verify`.
        let (_, ok_rc) = render_nix_store_cli(&os_vec(&["--verify", leaf.to_str().unwrap()])).expect("--verify ok");
        assert_eq!(ok_rc, 0);
        let missing = store_root.join("0000000000000000000000000000000z-missing");
        let (miss_out, miss_rc) =
            render_nix_store_cli(&os_vec(&["--verify", missing.to_str().unwrap()])).expect("--verify missing");
        assert_eq!(miss_rc, 1);
        assert!(miss_out.contains("disappeared"));
    }

    #[test]
    fn parse_devenv_tasks_json_compiler_lab_schema_and_gc_precedence() {
        let tasks_json = r#"[
  {
    "after": [],
    "before": ["devenv:enterShell"],
    "command": "/nix/store/4icj3q4h7vbiqrh31nq0k4aw3s20qvk9-devenv-files-cleanup",
    "cwd": null,
    "description": "Cleanup orphaned files",
    "env": {},
    "name": "devenv:files:cleanup",
    "status": null,
    "type": "oneshot"
  },
  {
    "after": ["lab:protocols"],
    "before": [],
    "command": "/nix/store/zcg8693lx94jzr5m76bjbvrlaagw7nf7-lab-check",
    "cwd": null,
    "description": "Check format, unit tests, and protocols",
    "env": {},
    "name": "lab:check",
    "status": null,
    "type": "oneshot"
  },
  {
    "after": [],
    "before": [],
    "command": "/nix/store/pvxdbm8glq89q633a6371d0iivq47jng-lab-protocols",
    "cwd": null,
    "description": "Check native protocols and captured compiler events",
    "env": {},
    "name": "lab:protocols",
    "status": null,
    "type": "oneshot"
  }
]"#;
        let parsed = parse_devenv_tasks_json(tasks_json).expect("parse tasks.json");
        assert_eq!(parsed.len(), 3);
        let check = parsed.get("lab:check").expect("lab:check");
        assert_eq!(
            check.exec.as_deref(),
            Some("/nix/store/zcg8693lx94jzr5m76bjbvrlaagw7nf7-lab-check")
        );
        assert_eq!(check.after, vec!["lab:protocols".to_string()]);
        assert_eq!(
            check.description.as_deref(),
            Some("Check format, unit tests, and protocols")
        );
        assert_eq!(
            resolve_task_dag(&parsed, &["lab:check".to_string()]).expect("dag"),
            vec!["lab:protocols", "lab:check"]
        );

        // Verify `load_devenv_tasks` prefers `.devenv/gc/task-config-*` over static `devenv.nix`.
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("devenv.nix"), COMPILER_LAB_DEVENV_NIX).expect("write devenv.nix");
        let gc_dir = dir.path().join(".devenv").join("gc");
        fs::create_dir_all(&gc_dir).expect("mkdir .devenv/gc");
        fs::write(gc_dir.join("task-config-devenv-config-task-config"), tasks_json).expect("write gc json");

        let loaded = load_devenv_tasks(dir.path()).expect("load_devenv_tasks");
        assert_eq!(
            loaded["lab:check"].exec.as_deref(),
            Some("/nix/store/zcg8693lx94jzr5m76bjbvrlaagw7nf7-lab-check")
        );
        assert!(!loaded["lab:check"].exec.as_deref().unwrap().contains("${environment.shellHook}"));

        // If the real compiler-lab task-config JSON exists on this host, verify parsing it too.
        let real_json = Path::new("/home/brittonr/git/OnixResearch/compiler-lab/.devenv/gc/task-config-devenv-config-task-config");
        if real_json.is_file() {
            let content = fs::read_to_string(real_json).expect("read real task-config");
            let real_tasks = parse_devenv_tasks_json(&content).expect("parse real task-config");
            assert!(real_tasks.contains_key("lab:check"));
            assert!(real_tasks.contains_key("lab:protocols"));
            assert!(real_tasks.contains_key("lab:smoke"));
            assert!(real_tasks["lab:check"].exec.as_deref().unwrap().starts_with("/nix/store/"));
        }
    }
}
