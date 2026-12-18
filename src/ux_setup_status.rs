//! Mantle UX Pillars #3 (`mantle setup` + `mantle status`) and #8a (`omnibin` /
//! `eval-daemon` / `nix-daemon` `systemd --user` units).
//!
//! - [`run_setup`]: idempotent setup & verification for zero-Nix compat shims, shell
//!   integration (`fish`, `zsh`, `bash`, `nu`), local `nix-index` database,
//!   `mantle-rustc-wrapper` / `rust-cache`, and `systemd --user` service units.
//! - [`render_omnibin_systemd_unit`], [`render_eval_daemon_systemd_unit`], and
//!   [`render_nix_daemon_systemd_unit`]: deterministic `systemd --user` unit generators.
//! - [`collect_status_report`]: fast (<25 ms), strictly local, zero-network cockpit
//!   telemetry covering store metrics, active FUSE mounts, local daemons, project
//!   detection, zero-Nix mode, and canonical sandbox profile hash.
//! - [`render_setup_report`] and [`render_status_dashboard`]: aligned ANSI / plain
//!   terminal renderers.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::compat_shims::COMPAT_SHIM_NAMES;
use crate::compat_shims::MANTLE_COMPAT_SHIM_MARKER;
use crate::compat_shims::cmd_compat_install;
use crate::compat_shims::render_compat_shim_script;
use crate::errors::RunError;
use crate::nix_index_db::NIX_INDEX_SCHEMA;
use crate::nix_index_db::build_local_nix_index;
use crate::nix_index_db::default_nix_index_path;
use crate::nixpkgs_adhoc::default_user_store_dir;
use crate::sandbox_profile_hash::compute_sandbox_profile_hash;
use crate::sandbox_profile_hash::detect_current_sandbox_profile;

/// Default loopback address for `mantle-eval-daemon.service`.
pub const DEFAULT_EVAL_DAEMON_LISTEN: &str = "127.0.0.1:7420";
/// Systemd user unit filename for the lazy `omnibin` FUSE `$PATH` mount.
pub const OMNIBIN_SYSTEMD_UNIT: &str = "mantle-omnibin.service";
/// Systemd user unit filename for the persistent Nickel eval daemon.
pub const EVAL_DAEMON_SYSTEMD_UNIT: &str = "mantle-eval-daemon.service";
/// Systemd user unit filename for the Mantle Nix worker-protocol daemon.
pub const NIX_DAEMON_SYSTEMD_UNIT: &str = "mantle-nix-daemon.service";

const MANTLE_MANAGED_MARKER: &str = "# mantle-setup-managed-v1";
const MAX_SHIM_INSPECT_BYTES: usize = 4096;
const MAX_PROC_MOUNTS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_USER_STORE_SCAN_FILES: usize = 50_000;
const MAX_USER_STORE_SCAN_DEPTH: usize = 16;

// ---------------------------------------------------------------------------
// Setup Types
// ---------------------------------------------------------------------------

/// Configuration for [`run_setup`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetupOptions {
    /// When `false`, only checks state without modifying files. When `true`,
    /// idempotently creates or updates managed files.
    pub apply: bool,
    /// Target shell (`fish`, `zsh`, `bash`, `nu`). Defaults to `$SHELL` basename or `bash`.
    pub shell: Option<String>,
    /// Install `mantle-omnibin.service` under `<home>/.config/systemd/user/`.
    pub enable_omnibin: bool,
    /// Install `mantle-eval-daemon.service` under `<home>/.config/systemd/user/`.
    pub enable_eval_daemon: bool,
    /// Install `mantle-nix-daemon.service` under `<home>/.config/systemd/user/`.
    pub enable_nix_daemon: bool,
    /// Verify / configure `mantle-rustc-wrapper` and local `rust-cache` directory.
    pub enable_rust_cache: bool,
    /// Force rebuilding the local `nix-index` database even when it already exists.
    pub rebuild_index: bool,
    /// Override `$HOME` so callers and unit tests never touch the real home directory.
    pub home_override: Option<PathBuf>,
    /// Override path to the `mantle` executable (defaults to `std::env::current_exe()`).
    pub mantle_bin: Option<PathBuf>,
}

/// Outcome status of a single setup check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupCheckStatus {
    Ok,
    Fixed,
    Warn,
    Missing,
    Skipped,
}

impl SetupCheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Fixed => "FIXED",
            Self::Warn => "WARN",
            Self::Missing => "MISSING",
            Self::Skipped => "SKIPPED",
        }
    }
}

/// One diagnostic / remediation item in a [`SetupReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupCheckItem {
    pub name: String,
    pub status: SetupCheckStatus,
    pub detail: String,
    pub fix_hint: Option<String>,
}

/// Aggregated report returned by [`run_setup`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupReport {
    pub mode: String,
    pub shell: String,
    pub items: Vec<SetupCheckItem>,
    pub all_ok: bool,
}

// ---------------------------------------------------------------------------
// Status Types
// ---------------------------------------------------------------------------

/// Active FUSE mount observed in `/proc/mounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveMountStatus {
    pub source: String,
    pub mountpoint: String,
    pub fs_type: String,
    pub kind: String,
}

/// Local daemon / service status (strictly local inspection, zero network I/O).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub name: String,
    pub active: bool,
    pub unit_installed: bool,
    pub endpoint: Option<String>,
    pub detail: String,
}

/// Project configuration files detected in the current working directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStatus {
    pub cwd: PathBuf,
    pub has_mantle_ncl: bool,
    pub has_crunch_ncl: bool,
    pub has_flake_nix: bool,
    pub has_devenv_nix: bool,
    pub has_envrc: bool,
    pub detected_files: Vec<String>,
}

/// Snapshot returned by [`collect_status_report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub mantle_version: String,
    pub store_dir: String,
    pub user_store_dir: PathBuf,
    pub user_store_entries: usize,
    pub user_store_bytes: u64,
    pub nix_store_entries: usize,
    pub nix_index_path: Option<PathBuf>,
    pub nix_index_entries: usize,
    pub active_mounts: Vec<ActiveMountStatus>,
    pub active_daemons: Vec<DaemonStatus>,
    pub project: ProjectStatus,
    pub zero_nix_mode: bool,
    pub sandbox_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh_fleet: Option<mantle_iroh_mesh::FleetSummary>,
}

// ---------------------------------------------------------------------------
// Systemd User Unit Renderers (Pillar #8a)
// ---------------------------------------------------------------------------

/// Render `mantle-omnibin.service` running `mantle store omnibin-mount --mountpoint <dir> --threads 2`.
pub fn render_omnibin_systemd_unit(mantle_bin: &Path, mountpoint: &Path, index_path: Option<&Path>) -> String {
    let bin = systemd_quote_arg(&mantle_bin.to_string_lossy());
    let dir = systemd_quote_arg(&mountpoint.to_string_lossy());
    let index_flag = match index_path {
        Some(idx) => format!(" --index {}", systemd_quote_arg(&idx.to_string_lossy())),
        None => String::new(),
    };
    format!(
        "{MANTLE_MANAGED_MARKER}\n\
         [Unit]\n\
         Description=Mantle omnibin lazy FUSE 3 PATH directory\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStartPre=/bin/sh -c 'mkdir -p \"$1\"' _ {dir}\n\
         ExecStart={bin} store omnibin-mount --mountpoint {dir} --threads 2{index_flag}\n\
         ExecStopPost=-/run/wrappers/bin/fusermount3 -uz {dir}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Render `mantle-eval-daemon.service` running `mantle eval-daemon serve`.
pub fn render_eval_daemon_systemd_unit(mantle_bin: &Path) -> String {
    let bin = systemd_quote_arg(&mantle_bin.to_string_lossy());
    format!(
        "{MANTLE_MANAGED_MARKER}\n\
         [Unit]\n\
         Description=Mantle persistent incremental Nickel evaluation daemon\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={bin} eval-daemon serve --listen {DEFAULT_EVAL_DAEMON_LISTEN}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Render `mantle-nix-daemon.service` running `mantle store serve-nix-daemon`.
pub fn render_nix_daemon_systemd_unit(mantle_bin: &Path) -> String {
    let bin = systemd_quote_arg(&mantle_bin.to_string_lossy());
    format!(
        "{MANTLE_MANAGED_MARKER}\n\
         [Unit]\n\
         Description=Mantle Nix worker-protocol daemon\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={bin} store serve-nix-daemon --socket %t/mantle-nix-daemon.sock\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn systemd_quote_arg(raw: &str) -> String {
    let needs_quotes = raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'\\'));
    if !needs_quotes {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// `mantle setup` Runner (Pillar #3)
// ---------------------------------------------------------------------------

/// Execute `mantle setup` in check-only (`!opts.apply`) or idempotent apply (`opts.apply`) mode.
pub fn run_setup(opts: &SetupOptions) -> Result<SetupReport, RunError> {
    let home = resolve_home(opts.home_override.as_deref())?;
    let mantle_bin = resolve_mantle_bin(opts.mantle_bin.as_deref());
    let shell = resolve_shell(opts.shell.as_deref())?;
    let system = current_nix_system();
    let local_bin = home.join(".local").join("bin");

    let mut items = Vec::with_capacity(8);

    // 1. Compat shims in <home>/.local/bin/{devenv,nix,nix-shell,nix-store,nix-prefetch-url}
    items.push(check_or_apply_compat_shims(&local_bin, &mantle_bin, opts.apply)?);

    // 2. Shell integration
    items.push(check_or_apply_shell_integration(&home, &shell, opts.enable_omnibin, opts.apply)?);

    // 3. Local nix-index database
    let index_path = resolve_nix_index_path(&home, opts.home_override.is_some(), &system);
    items.push(check_or_apply_nix_index(
        &home,
        opts.home_override.is_some(),
        &index_path,
        opts.apply,
        opts.rebuild_index,
    )?);

    // 4. mantle-rustc-wrapper + rust-cache
    items.push(check_or_apply_rust_cache(
        &home,
        &local_bin,
        &mantle_bin,
        opts.enable_rust_cache,
        opts.apply,
    )?);

    // 5. Systemd user units under <home>/.config/systemd/user/
    let systemd_dir = home.join(".config").join("systemd").join("user");
    let omnibin_mountpoint = home.join(".local").join("share").join("mantle").join("omnibin");

    let omnibin_unit_content = render_omnibin_systemd_unit(
        &mantle_bin,
        &omnibin_mountpoint,
        Some(index_path.as_path()),
    );
    items.push(check_or_apply_systemd_unit(
        "systemd-omnibin",
        &systemd_dir.join(OMNIBIN_SYSTEMD_UNIT),
        &omnibin_unit_content,
        opts.enable_omnibin,
        opts.apply,
        "--enable-omnibin",
    )?);

    let eval_unit_content = render_eval_daemon_systemd_unit(&mantle_bin);
    items.push(check_or_apply_systemd_unit(
        "systemd-eval-daemon",
        &systemd_dir.join(EVAL_DAEMON_SYSTEMD_UNIT),
        &eval_unit_content,
        opts.enable_eval_daemon,
        opts.apply,
        "--enable-eval-daemon",
    )?);

    let nix_daemon_unit_content = render_nix_daemon_systemd_unit(&mantle_bin);
    items.push(check_or_apply_systemd_unit(
        "systemd-nix-daemon",
        &systemd_dir.join(NIX_DAEMON_SYSTEMD_UNIT),
        &nix_daemon_unit_content,
        opts.enable_nix_daemon,
        opts.apply,
        "--enable-nix-daemon",
    )?);

    let all_ok = items.iter().all(|item| {
        matches!(
            item.status,
            SetupCheckStatus::Ok | SetupCheckStatus::Fixed | SetupCheckStatus::Skipped
        )
    });

    Ok(SetupReport {
        mode: if opts.apply {
            "apply".to_string()
        } else {
            "check".to_string()
        },
        shell,
        items,
        all_ok,
    })
}

fn check_or_apply_compat_shims(
    local_bin: &Path,
    mantle_bin: &Path,
    apply: bool,
) -> Result<SetupCheckItem, RunError> {
    let mut installed_shims = Vec::new();
    let mut missing_shims = Vec::new();
    let mut non_shim_conflicts = Vec::new();

    for &name in COMPAT_SHIM_NAMES {
        let target = local_bin.join(name);
        match fs::symlink_metadata(&target) {
            Err(_) => missing_shims.push(name),
            Ok(meta) => {
                if meta.file_type().is_file() && file_contains_marker(&target, MANTLE_COMPAT_SHIM_MARKER) {
                    installed_shims.push(name);
                } else {
                    non_shim_conflicts.push(name);
                }
            }
        }
    }

    if missing_shims.is_empty() && non_shim_conflicts.is_empty() {
        return Ok(SetupCheckItem {
            name: "compat-shims".to_string(),
            status: SetupCheckStatus::Ok,
            detail: format!(
                "all {} compat shims installed in {}",
                COMPAT_SHIM_NAMES.len(),
                local_bin.display()
            ),
            fix_hint: None,
        });
    }

    if !apply {
        if !non_shim_conflicts.is_empty() {
            return Ok(SetupCheckItem {
                name: "compat-shims".to_string(),
                status: SetupCheckStatus::Warn,
                detail: format!(
                    "non-shim binaries present in {} ({}); missing shims: {}",
                    local_bin.display(),
                    non_shim_conflicts.join(", "),
                    if missing_shims.is_empty() {
                        "none".to_string()
                    } else {
                        missing_shims.join(", ")
                    }
                ),
                fix_hint: Some(
                    "run `mantle setup --apply` to install missing shims without overwriting real binaries"
                        .to_string(),
                ),
            });
        }
        return Ok(SetupCheckItem {
            name: "compat-shims".to_string(),
            status: SetupCheckStatus::Missing,
            detail: format!(
                "{}/{} compat shims missing in {}: {}",
                missing_shims.len(),
                COMPAT_SHIM_NAMES.len(),
                local_bin.display(),
                missing_shims.join(", ")
            ),
            fix_hint: Some("run `mantle setup --apply` or `mantle compat install`".to_string()),
        });
    }

    // Apply mode: if no non-shim conflicts, delegate directly to `cmd_compat_install`.
    if non_shim_conflicts.is_empty() {
        cmd_compat_install(local_bin, mantle_bin, false)?;
        return Ok(SetupCheckItem {
            name: "compat-shims".to_string(),
            status: SetupCheckStatus::Fixed,
            detail: format!(
                "installed {} compat shims in {}",
                COMPAT_SHIM_NAMES.len(),
                local_bin.display()
            ),
            fix_hint: None,
        });
    }

    // Install only the missing shims while preserving existing real non-shim binaries.
    fs::create_dir_all(local_bin).map_err(|err| {
        RunError::Internal(format!("creating compat shim directory '{}': {err}", local_bin.display()))
    })?;
    let mut newly_installed = Vec::new();
    for &name in &missing_shims {
        let target = local_bin.join(name);
        let script = render_compat_shim_script(name, mantle_bin);
        write_atomic_executable(&target, script.as_bytes())?;
        newly_installed.push(name);
    }

    let detail = if newly_installed.is_empty() {
        format!(
            "preserved existing non-shim binaries in {}: {}",
            local_bin.display(),
            non_shim_conflicts.join(", ")
        )
    } else {
        format!(
            "installed {} shim(s) ({}); preserved non-shim binaries: {}",
            newly_installed.len(),
            newly_installed.join(", "),
            non_shim_conflicts.join(", ")
        )
    };
    Ok(SetupCheckItem {
        name: "compat-shims".to_string(),
        status: SetupCheckStatus::Warn,
        detail,
        fix_hint: Some("run `mantle compat install --force` only if you intend to replace real binaries".to_string()),
    })
}

fn check_or_apply_shell_integration(
    home: &Path,
    shell: &str,
    enable_omnibin: bool,
    apply: bool,
) -> Result<SetupCheckItem, RunError> {
    let files = planned_shell_files(home, shell, enable_omnibin);
    let mut out_of_date = Vec::new();
    for (path, expected) in &files {
        let matches = fs::read_to_string(path).is_ok_and(|existing| existing == *expected);
        if !matches {
            out_of_date.push(path.clone());
        }
    }

    if out_of_date.is_empty() {
        let paths_joined = files
            .iter()
            .map(|(p, _)| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(SetupCheckItem {
            name: "shell-integration".to_string(),
            status: SetupCheckStatus::Ok,
            detail: format!("{shell} integration configured ({paths_joined})"),
            fix_hint: None,
        });
    }

    if !apply {
        let missing_joined = out_of_date
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(SetupCheckItem {
            name: "shell-integration".to_string(),
            status: SetupCheckStatus::Missing,
            detail: format!("{shell} integration missing or outdated: {missing_joined}"),
            fix_hint: Some(format!("run `mantle setup --apply --shell {shell}`")),
        });
    }

    for (path, expected) in &files {
        if out_of_date.contains(path) {
            write_atomic_file(path, expected.as_bytes())?;
        }
    }

    let hint = match shell {
        "fish" => None,
        "zsh" => Some("add `source ~/.config/mantle/init.zsh` to ~/.zshrc".to_string()),
        "bash" => Some("add `source ~/.config/mantle/init.bash` to ~/.bashrc".to_string()),
        "nu" => Some("add `source ~/.config/mantle/init.nu` to your Nushell config.nu".to_string()),
        _ => None,
    };

    let paths_joined = files
        .iter()
        .map(|(p, _)| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(SetupCheckItem {
        name: "shell-integration".to_string(),
        status: SetupCheckStatus::Fixed,
        detail: format!("wrote {shell} integration ({paths_joined})"),
        fix_hint: hint,
    })
}

fn planned_shell_files(home: &Path, shell: &str, enable_omnibin: bool) -> Vec<(PathBuf, String)> {
    match shell {
        "fish" => {
            let conf_d = home.join(".config").join("fish").join("conf.d");
            let local_bin_path = conf_d.join("00-mantle-local-bin.fish");
            let ux_path = conf_d.join("90-mantle-ux.fish");

            let omnibin_line = if enable_omnibin {
                "if test -d \"$HOME/.local/share/mantle/omnibin\"\n    fish_add_path --append --path \"$HOME/.local/share/mantle/omnibin\"\nend\n"
            } else {
                ""
            };
            let local_bin_script = format!(
                "{MANTLE_MANAGED_MARKER}\n\
                 # Prepend ~/.local/bin so Mantle compat shims take precedence.\n\
                 if test -d \"$HOME/.local/bin\"\n\
                     fish_add_path --prepend --path \"$HOME/.local/bin\"\n\
                 end\n\
                 {omnibin_line}"
            );

            let ux_script = format!(
                "{MANTLE_MANAGED_MARKER}\n\
                 # Mantle interactive UX: direnv + command-not-found + completions.\n\
                 if status is-interactive\n\
                     if command -q direnv\n\
                         direnv hook fish | source\n\
                     end\n\
                     if command -q mantle\n\
                         mantle nix-index hook fish 2>/dev/null | source\n\
                     end\n\
                 end\n"
            );

            vec![(local_bin_path, local_bin_script), (ux_path, ux_script)]
        }
        "zsh" => {
            let init_path = home.join(".config").join("mantle").join("init.zsh");
            let omnibin_line = if enable_omnibin {
                "if [ -d \"$HOME/.local/share/mantle/omnibin\" ] && [[ \":$PATH:\" != *\":$HOME/.local/share/mantle/omnibin:\"* ]]; then\n  export PATH=\"$PATH:$HOME/.local/share/mantle/omnibin\"\nfi\n"
            } else {
                ""
            };
            let script = format!(
                "{MANTLE_MANAGED_MARKER}\n\
                 # Source from ~/.zshrc: source \"$HOME/.config/mantle/init.zsh\"\n\
                 if [ -d \"$HOME/.local/bin\" ] && [[ \":$PATH:\" != *\":$HOME/.local/bin:\"* ]]; then\n\
                   export PATH=\"$HOME/.local/bin:$PATH\"\n\
                 fi\n\
                 {omnibin_line}\
                 if command -v direnv >/dev/null 2>&1; then\n\
                   eval \"$(direnv hook zsh)\"\n\
                 fi\n\
                 if command -v mantle >/dev/null 2>&1; then\n\
                   eval \"$(mantle nix-index hook zsh 2>/dev/null)\"\n\
                 fi\n"
            );
            vec![(init_path, script)]
        }
        "nu" => {
            let init_path = home.join(".config").join("mantle").join("init.nu");
            let omnibin_line = if enable_omnibin {
                "let mantle_omnibin = ($env.HOME | path join '.local' 'share' 'mantle' 'omnibin')\nif ($mantle_omnibin | path exists) and not ($mantle_omnibin in $env.PATH) {\n    $env.PATH = ($env.PATH | append $mantle_omnibin)\n}\n"
            } else {
                ""
            };
            let script = format!(
                "{MANTLE_MANAGED_MARKER}\n\
                 # Source from Nushell config.nu: source ~/.config/mantle/init.nu\n\
                 let mantle_local_bin = ($env.HOME | path join '.local' 'bin')\n\
                 if ($mantle_local_bin | path exists) and not ($mantle_local_bin in $env.PATH) {{\n\
                     $env.PATH = ($env.PATH | prepend $mantle_local_bin)\n\
                 }}\n\
                 {omnibin_line}"
            );
            vec![(init_path, script)]
        }
        _ => {
            // bash (default POSIX shell)
            let init_path = home.join(".config").join("mantle").join("init.bash");
            let omnibin_line = if enable_omnibin {
                "case \":$PATH:\" in\n  *\":$HOME/.local/share/mantle/omnibin:\"*) ;;\n  *) [ -d \"$HOME/.local/share/mantle/omnibin\" ] && export PATH=\"$PATH:$HOME/.local/share/mantle/omnibin\" ;;\nesac\n"
            } else {
                ""
            };
            let script = format!(
                "{MANTLE_MANAGED_MARKER}\n\
                 # Source from ~/.bashrc: source \"$HOME/.config/mantle/init.bash\"\n\
                 case \":$PATH:\" in\n\
                   *\":$HOME/.local/bin:\"*) ;;\n\
                   *) [ -d \"$HOME/.local/bin\" ] && export PATH=\"$HOME/.local/bin:$PATH\" ;;\n\
                 esac\n\
                 {omnibin_line}\
                 if command -v direnv >/dev/null 2>&1; then\n\
                   eval \"$(direnv hook bash)\"\n\
                 fi\n\
                 if command -v mantle >/dev/null 2>&1; then\n\
                   eval \"$(mantle nix-index hook bash 2>/dev/null)\"\n\
                 fi\n"
            );
            vec![(init_path, script)]
        }
    }
}

fn check_or_apply_nix_index(
    home: &Path,
    isolated_home: bool,
    index_path: &Path,
    apply: bool,
    rebuild_index: bool,
) -> Result<SetupCheckItem, RunError> {
    let exists = index_path.is_file();
    if exists && !rebuild_index {
        let count = count_nix_index_entries(index_path);
        return Ok(SetupCheckItem {
            name: "nix-index".to_string(),
            status: SetupCheckStatus::Ok,
            detail: format!("{count} entries indexed at {}", index_path.display()),
            fix_hint: None,
        });
    }

    if !apply {
        let detail = if exists {
            format!("index rebuild requested for {}", index_path.display())
        } else {
            format!("local nix-index missing at {}", index_path.display())
        };
        return Ok(SetupCheckItem {
            name: "nix-index".to_string(),
            status: SetupCheckStatus::Missing,
            detail,
            fix_hint: Some("run `mantle setup --apply` or `mantle nix-index update`".to_string()),
        });
    }

    let user_store = if isolated_home {
        home.join(".local").join("share").join("mantle").join("user-store")
    } else {
        default_user_store_dir()
    };

    let mut store_dirs = Vec::new();
    if isolated_home {
        let synthetic_nix_store = home.join("nix-store");
        if synthetic_nix_store.is_dir() {
            store_dirs.push(synthetic_nix_store);
        }
    } else {
        let host_store = PathBuf::from("/nix/store");
        if host_store.is_dir() {
            store_dirs.push(host_store);
        }
    }
    if user_store.is_dir() {
        store_dirs.push(user_store);
    }

    if store_dirs.is_empty() {
        return Ok(SetupCheckItem {
            name: "nix-index".to_string(),
            status: SetupCheckStatus::Skipped,
            detail: format!(
                "no local store directory available to scan; skipped {}",
                index_path.display()
            ),
            fix_hint: Some("run `mantle nix-index update` to fetch the upstream binary index".to_string()),
        });
    }

    let count = build_local_nix_index(&store_dirs, &[], index_path)?;
    Ok(SetupCheckItem {
        name: "nix-index".to_string(),
        status: SetupCheckStatus::Fixed,
        detail: format!("built local nix-index with {count} entries at {}", index_path.display()),
        fix_hint: None,
    })
}

fn check_or_apply_rust_cache(
    home: &Path,
    local_bin: &Path,
    mantle_bin: &Path,
    enable_rust_cache: bool,
    apply: bool,
) -> Result<SetupCheckItem, RunError> {
    let wrapper_path = local_bin.join("mantle-rustc-wrapper");
    let cache_dir = home.join(".cache").join("mantle").join("rust-cache");
    let wrapper_present = wrapper_path.is_file() || fs::symlink_metadata(&wrapper_path).is_ok();

    if wrapper_present && (!enable_rust_cache || cache_dir.is_dir()) {
        return Ok(SetupCheckItem {
            name: "rust-cache".to_string(),
            status: SetupCheckStatus::Ok,
            detail: format!(
                "mantle-rustc-wrapper ready at {} (cache: {})",
                wrapper_path.display(),
                if cache_dir.is_dir() {
                    cache_dir.display().to_string()
                } else {
                    "on-demand".to_string()
                }
            ),
            fix_hint: None,
        });
    }

    if !enable_rust_cache {
        return Ok(SetupCheckItem {
            name: "rust-cache".to_string(),
            status: SetupCheckStatus::Skipped,
            detail: format!(
                "mantle-rustc-wrapper not present in {} (optional; pass --enable-rust-cache)",
                local_bin.display()
            ),
            fix_hint: Some("run `mantle setup --apply --enable-rust-cache`".to_string()),
        });
    }

    if !apply {
        return Ok(SetupCheckItem {
            name: "rust-cache".to_string(),
            status: SetupCheckStatus::Missing,
            detail: format!("mantle-rustc-wrapper missing at {}", wrapper_path.display()),
            fix_hint: Some("run `mantle setup --apply --enable-rust-cache`".to_string()),
        });
    }

    fs::create_dir_all(&cache_dir).map_err(|err| {
        RunError::Internal(format!("creating rust-cache directory '{}': {err}", cache_dir.display()))
    })?;

    if wrapper_present {
        return Ok(SetupCheckItem {
            name: "rust-cache".to_string(),
            status: SetupCheckStatus::Fixed,
            detail: format!(
                "initialized rust-cache directory {} (wrapper already at {})",
                cache_dir.display(),
                wrapper_path.display()
            ),
            fix_hint: None,
        });
    }

    // Look for sibling `mantle-rustc-wrapper` or `crunch-rustc-wrapper` next to `mantle_bin`.
    if let Some(bin_parent) = mantle_bin.parent() {
        for candidate_name in ["mantle-rustc-wrapper", "crunch-rustc-wrapper"] {
            let candidate = bin_parent.join(candidate_name);
            if candidate.is_file() {
                fs::create_dir_all(local_bin).map_err(|err| {
                    RunError::Internal(format!("creating '{}': {err}", local_bin.display()))
                })?;
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&candidate, &wrapper_path).map_err(|err| {
                        RunError::Internal(format!(
                            "linking '{}' -> '{}': {err}",
                            wrapper_path.display(),
                            candidate.display()
                        ))
                    })?;
                }
                #[cfg(not(unix))]
                {
                    fs::copy(&candidate, &wrapper_path).map_err(|err| {
                        RunError::Internal(format!(
                            "copying '{}' -> '{}': {err}",
                            candidate.display(),
                            wrapper_path.display()
                        ))
                    })?;
                }
                return Ok(SetupCheckItem {
                    name: "rust-cache".to_string(),
                    status: SetupCheckStatus::Fixed,
                    detail: format!(
                        "linked {} -> {} and initialized {}",
                        wrapper_path.display(),
                        candidate.display(),
                        cache_dir.display()
                    ),
                    fix_hint: Some("activate via `eval \"$(mantle rust-cache env)\"`".to_string()),
                });
            }
        }
    }

    Ok(SetupCheckItem {
        name: "rust-cache".to_string(),
        status: SetupCheckStatus::Warn,
        detail: format!(
            "initialized {}, but no sibling mantle-rustc-wrapper binary was found next to {}",
            cache_dir.display(),
            mantle_bin.display()
        ),
        fix_hint: Some(
            "install `crunch-rustc-wrapper` as `~/.local/bin/mantle-rustc-wrapper` and run `mantle rust-cache env`"
                .to_string(),
        ),
    })
}

fn check_or_apply_systemd_unit(
    check_name: &str,
    unit_path: &Path,
    expected_content: &str,
    enabled: bool,
    apply: bool,
    enable_flag: &str,
) -> Result<SetupCheckItem, RunError> {
    let existing = fs::read_to_string(unit_path).ok();
    if existing.as_deref() == Some(expected_content) {
        return Ok(SetupCheckItem {
            name: check_name.to_string(),
            status: SetupCheckStatus::Ok,
            detail: format!("unit up to date at {}", unit_path.display()),
            fix_hint: None,
        });
    }

    if !enabled {
        if existing.is_some() {
            return Ok(SetupCheckItem {
                name: check_name.to_string(),
                status: SetupCheckStatus::Ok,
                detail: format!("existing unit present at {}", unit_path.display()),
                fix_hint: None,
            });
        }
        return Ok(SetupCheckItem {
            name: check_name.to_string(),
            status: SetupCheckStatus::Skipped,
            detail: format!("not enabled (pass {enable_flag} to install {})", unit_path.display()),
            fix_hint: None,
        });
    }

    if !apply {
        return Ok(SetupCheckItem {
            name: check_name.to_string(),
            status: SetupCheckStatus::Missing,
            detail: format!("systemd user unit missing or outdated: {}", unit_path.display()),
            fix_hint: Some(format!("run `mantle setup --apply {enable_flag}`")),
        });
    }

    write_atomic_file(unit_path, expected_content.as_bytes())?;
    let unit_file = unit_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mantle.service");
    Ok(SetupCheckItem {
        name: check_name.to_string(),
        status: SetupCheckStatus::Fixed,
        detail: format!("installed systemd user unit at {}", unit_path.display()),
        fix_hint: Some(format!(
            "run `systemctl --user daemon-reload && systemctl --user enable --now {unit_file}`"
        )),
    })
}

// ---------------------------------------------------------------------------
// `mantle status` Collector (Pillar #3)
// ---------------------------------------------------------------------------

/// Collect a fast (<25 ms), strictly local, zero-network status snapshot.
pub fn collect_status_report(cwd: &Path, state_dir: &Path, store_dir: &str) -> StatusReport {
    let user_store_dir = default_user_store_dir();
    let (user_store_entries, user_store_bytes) = scan_user_store_metrics(&user_store_dir);
    let nix_store_entries = count_dir_entries(Path::new(store_dir));

    let system = current_nix_system();
    let nix_index_path = default_nix_index_path(&system);
    let nix_index_entries = nix_index_path
        .as_deref()
        .filter(|p| p.is_file())
        .map_or(0, count_nix_index_entries);

    let active_mounts = read_active_mounts();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let active_daemons = collect_daemon_statuses(
        home.as_deref(),
        runtime_dir.as_deref(),
        state_dir,
        &active_mounts,
    );

    let project = detect_project_status(cwd);
    let zero_nix_mode = detect_zero_nix_mode(home.as_deref());

    let profile = detect_current_sandbox_profile(store_dir, "namespace", "none", &[]);
    let sandbox_hash = compute_sandbox_profile_hash(&profile);
    let iroh_fleet = mantle_iroh_mesh::load_iroh_fleet_summary(Path::new(
        mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH,
    ));

    StatusReport {
        mantle_version: env!("CARGO_PKG_VERSION").to_string(),
        store_dir: store_dir.to_string(),
        user_store_dir,
        user_store_entries,
        user_store_bytes,
        nix_store_entries,
        nix_index_path,
        nix_index_entries,
        active_mounts,
        active_daemons,
        project,
        zero_nix_mode,
        sandbox_hash,
        iroh_fleet,
    }
}

/// Parse `/proc/mounts` lines and return any active `mantle-omnibin`, `mantle-lazy`, or
/// Mantle FUSE mounts.
pub fn parse_proc_mounts(content: &str) -> Vec<ActiveMountStatus> {
    let mut mounts = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let (Some(source), Some(mountpoint), Some(fs_type)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };

        let is_omnibin = source.contains("mantle-omnibin") || fs_type == "fuse.mantle-omnibin";
        let is_lazy = source.contains("mantle-lazy") || fs_type == "fuse.mantle-lazy";
        let is_other_mantle_fuse = (fs_type.starts_with("fuse") && source.contains("mantle"))
            || (fs_type.starts_with("fuse") && mountpoint.contains("mantle"));

        let kind = if is_omnibin {
            "omnibin"
        } else if is_lazy {
            "lazy-store"
        } else if is_other_mantle_fuse {
            "fuse"
        } else {
            continue;
        };

        mounts.push(ActiveMountStatus {
            source: unescape_proc_mount_field(source),
            mountpoint: unescape_proc_mount_field(mountpoint),
            fs_type: fs_type.to_string(),
            kind: kind.to_string(),
        });
    }
    mounts
}

fn read_active_mounts() -> Vec<ActiveMountStatus> {
    let path = Path::new("/proc/mounts");
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = String::new();
    let mut bounded = file.take(MAX_PROC_MOUNTS_BYTES);
    if bounded.read_to_string(&mut buf).is_err() {
        return Vec::new();
    }
    parse_proc_mounts(&buf)
}

fn unescape_proc_mount_field(raw: &str) -> String {
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn collect_daemon_statuses(
    home: Option<&Path>,
    runtime_dir: Option<&Path>,
    state_dir: &Path,
    active_mounts: &[ActiveMountStatus],
) -> Vec<DaemonStatus> {
    let systemd_dir = home.map(|h| h.join(".config").join("systemd").join("user"));
    let has_unit = |name: &str| {
        systemd_dir
            .as_ref()
            .is_some_and(|dir| dir.join(name).is_file())
    };

    // 1. eval-daemon
    let eval_unit = has_unit(EVAL_DAEMON_SYSTEMD_UNIT);
    let eval_sock = runtime_dir.map(|r| r.join("mantle-eval-daemon.sock"));
    let eval_state_sock = state_dir.join("eval-daemon.sock");
    let eval_active = eval_sock.as_deref().is_some_and(Path::exists) || eval_state_sock.exists();
    let eval_endpoint = if eval_sock.as_deref().is_some_and(Path::exists) {
        eval_sock.map(|p| p.display().to_string())
    } else if eval_state_sock.exists() {
        Some(eval_state_sock.display().to_string())
    } else if eval_unit {
        Some(DEFAULT_EVAL_DAEMON_LISTEN.to_string())
    } else {
        None
    };
    let eval_detail = if eval_active {
        "socket present".to_string()
    } else if eval_unit {
        "systemd unit installed".to_string()
    } else {
        "not configured".to_string()
    };

    // 2. nix-daemon
    let nix_unit = has_unit(NIX_DAEMON_SYSTEMD_UNIT);
    let nix_sock = runtime_dir.map(|r| r.join("mantle-nix-daemon.sock"));
    let nix_active = nix_sock.as_deref().is_some_and(Path::exists);
    let nix_endpoint = nix_sock.as_ref().map(|p| p.display().to_string());
    let nix_detail = if nix_active {
        "worker socket listening".to_string()
    } else if nix_unit {
        "systemd unit installed (socket inactive)".to_string()
    } else {
        "not configured".to_string()
    };

    // 3. rust-cache
    let rust_cache_dir = state_dir.join("rust-cache");
    let wrapper_present = home.is_some_and(|h| {
        let p = h.join(".local").join("bin").join("mantle-rustc-wrapper");
        p.is_file() || fs::symlink_metadata(&p).is_ok()
    });
    let rust_cache_active = rust_cache_dir.is_dir() && wrapper_present;
    let rust_cache_detail = match (wrapper_present, rust_cache_dir.is_dir()) {
        (true, true) => "wrapper + local CAS ready".to_string(),
        (true, false) => "wrapper installed (CAS initializes on first build)".to_string(),
        (false, true) => "local CAS present (wrapper missing)".to_string(),
        (false, false) => "not configured".to_string(),
    };

    // 4. omnibin
    let omnibin_unit = has_unit(OMNIBIN_SYSTEMD_UNIT);
    let omnibin_mount = active_mounts.iter().find(|m| m.kind == "omnibin");
    let omnibin_active = omnibin_mount.is_some();
    let omnibin_endpoint = omnibin_mount.map(|m| m.mountpoint.clone());
    let omnibin_detail = if let Some(m) = omnibin_mount {
        format!("mounted at {}", m.mountpoint)
    } else if omnibin_unit {
        "systemd unit installed (not mounted)".to_string()
    } else {
        "not configured".to_string()
    };

    vec![
        DaemonStatus {
            name: "eval-daemon".to_string(),
            active: eval_active,
            unit_installed: eval_unit,
            endpoint: eval_endpoint,
            detail: eval_detail,
        },
        DaemonStatus {
            name: "nix-daemon".to_string(),
            active: nix_active,
            unit_installed: nix_unit,
            endpoint: nix_endpoint,
            detail: nix_detail,
        },
        DaemonStatus {
            name: "rust-cache".to_string(),
            active: rust_cache_active,
            unit_installed: false,
            endpoint: Some(rust_cache_dir.display().to_string()),
            detail: rust_cache_detail,
        },
        DaemonStatus {
            name: "omnibin".to_string(),
            active: omnibin_active,
            unit_installed: omnibin_unit,
            endpoint: omnibin_endpoint,
            detail: omnibin_detail,
        },
    ]
}

fn detect_project_status(cwd: &Path) -> ProjectStatus {
    let has_mantle_ncl = cwd.join("mantle.ncl").is_file();
    let has_crunch_ncl = cwd.join("crunch.ncl").is_file();
    let has_flake_nix = cwd.join("flake.nix").is_file();
    let has_devenv_nix = cwd.join("devenv.nix").is_file();
    let has_envrc = cwd.join(".envrc").is_file();

    let mut detected_files = Vec::new();
    if has_mantle_ncl {
        detected_files.push("mantle.ncl".to_string());
    }
    if has_crunch_ncl {
        detected_files.push("crunch.ncl".to_string());
    }
    if has_flake_nix {
        detected_files.push("flake.nix".to_string());
    }
    if has_devenv_nix {
        detected_files.push("devenv.nix".to_string());
    }
    if has_envrc {
        detected_files.push(".envrc".to_string());
    }

    ProjectStatus {
        cwd: cwd.to_path_buf(),
        has_mantle_ncl,
        has_crunch_ncl,
        has_flake_nix,
        has_devenv_nix,
        has_envrc,
        detected_files,
    }
}

fn detect_zero_nix_mode(home: Option<&Path>) -> bool {
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let candidate = dir.join("nix");
            if let Ok(meta) = fs::metadata(&candidate)
                && meta.is_file()
            {
                return file_contains_marker(&candidate, MANTLE_COMPAT_SHIM_MARKER);
            }
        }
        return true;
    }

    if let Some(h) = home {
        let shim = h.join(".local").join("bin").join("nix");
        if shim.is_file() {
            return file_contains_marker(&shim, MANTLE_COMPAT_SHIM_MARKER);
        }
    }
    true
}

// ---------------------------------------------------------------------------
// ANSI / Plain Renderers
// ---------------------------------------------------------------------------

/// Render a human-readable [`SetupReport`] with optional ANSI color styling.
pub fn render_setup_report(report: &SetupReport, color: bool) -> String {
    let mut out = String::new();
    let (bold, reset, dim, green, cyan, yellow, red) = ansi_palette(color);

    let _ = writeln!(
        out,
        "{bold}mantle setup{reset} {dim}(mode: {}, shell: {}){reset}",
        report.mode, report.shell
    );
    let _ = writeln!(out, "{dim}{}{reset}", "─".repeat(64));

    for item in &report.items {
        let badge_color = match item.status {
            SetupCheckStatus::Ok => green,
            SetupCheckStatus::Fixed => cyan,
            SetupCheckStatus::Warn => yellow,
            SetupCheckStatus::Missing => red,
            SetupCheckStatus::Skipped => dim,
        };
        let _ = writeln!(
            out,
            "  {badge_color}[{:<7}]{reset} {:<20} {}",
            item.status.label(),
            item.name,
            item.detail
        );
        if let Some(hint) = &item.fix_hint {
            let _ = writeln!(out, "            {dim}hint: {hint}{reset}");
        }
    }

    let _ = writeln!(out, "{dim}{}{reset}", "─".repeat(64));
    let summary_color = if report.all_ok { green } else { yellow };
    let summary_text = if report.all_ok {
        "ready"
    } else {
        "action required (run `mantle setup --apply`)"
    };
    let _ = writeln!(out, "  status: {summary_color}{summary_text}{reset}");
    out
}

/// Render a crisp 1-screen [`StatusReport`] cockpit dashboard with human-readable bytes
/// and aligned columns.
pub fn render_status_dashboard(report: &StatusReport, color: bool) -> String {
    let mut out = String::new();
    let (bold, reset, dim, green, cyan, yellow, _red) = ansi_palette(color);

    let mode_badge = if report.zero_nix_mode {
        format!("{green}zero-Nix{reset}")
    } else {
        format!("{yellow}hybrid (host nix){reset}")
    };

    let _ = writeln!(
        out,
        "{bold}mantle status{reset} {dim}v{}{reset}  [{mode_badge}]",
        report.mantle_version
    );
    let _ = writeln!(out, "{dim}{}{reset}", "─".repeat(72));

    // Store & Index section
    let _ = writeln!(out, "{cyan}Store & Index{reset}");
    let _ = writeln!(
        out,
        "  {:<18} {} ({} entries)",
        "Host store:", report.store_dir, report.nix_store_entries
    );
    let _ = writeln!(
        out,
        "  {:<18} {} ({} entries, {})",
        "User store:",
        report.user_store_dir.display(),
        report.user_store_entries,
        format_human_bytes(report.user_store_bytes)
    );
    let index_summary = match &report.nix_index_path {
        Some(path) if report.nix_index_entries > 0 => {
            format!("{} ({} entries)", path.display(), report.nix_index_entries)
        }
        Some(path) => format!("{} (empty/missing)", path.display()),
        None => "unconfigured".to_string(),
    };
    let _ = writeln!(out, "  {:<18} {index_summary}", "nix-index:");

    // Project section
    let _ = writeln!(out, "{cyan}Project{reset}");
    let files_label = if report.project.detected_files.is_empty() {
        "(none detected)".to_string()
    } else {
        report.project.detected_files.join(", ")
    };
    let _ = writeln!(out, "  {:<18} {}", "Directory:", report.project.cwd.display());
    let _ = writeln!(out, "  {:<18} {files_label}", "Manifests:");

    // Active FUSE mounts
    let _ = writeln!(out, "{cyan}Active Mounts ({}){reset}", report.active_mounts.len());
    if report.active_mounts.is_empty() {
        let _ = writeln!(out, "  {dim}(none){reset}");
    } else {
        for mount in &report.active_mounts {
            let _ = writeln!(
                out,
                "  {green}●{reset} {:<12} {} {dim}({}, {}){reset}",
                mount.kind, mount.mountpoint, mount.source, mount.fs_type
            );
        }
    }

    // Daemons & services
    let _ = writeln!(out, "{cyan}Services{reset}");
    for daemon in &report.active_daemons {
        let (dot_color, state_label) = if daemon.active {
            (green, "active")
        } else if daemon.unit_installed {
            (yellow, "unit")
        } else {
            (dim, "idle")
        };
        let _ = writeln!(
            out,
            "  {dot_color}●{reset} {:<14} {dot_color}{:<7}{reset} {}",
            daemon.name, state_label, daemon.detail
        );
    }

    // Iroh Fleet Mesh
    let _ = writeln!(out, "{cyan}Iroh Fleet Mesh{reset}");
    match &report.iroh_fleet {
        Some(fleet) => {
            let host_note = fleet
                .host
                .as_deref()
                .map(|host| format!(" (host: {host})"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {green}●{reset} {:<16} {} peers{host_note} {dim}({}){reset}",
                "Fleet peers:",
                fleet.peer_count,
                fleet.config_path.display()
            );
        }
        None => {
            let _ = writeln!(
                out,
                "  {dim}● {:<16} unconfigured ({}){reset}",
                "Fleet peers:",
                mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH
            );
        }
    }

    // Sandbox identity
    let short_hash = if report.sandbox_hash.len() > 23 {
        &report.sandbox_hash[..23]
    } else {
        &report.sandbox_hash
    };
    let _ = writeln!(out, "{dim}{}{reset}", "─".repeat(72));
    let _ = writeln!(out, "  {:<18} {short_hash}…", "Sandbox hash:");
    out
}

/// Format a byte count into a human-readable string (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else if b < TIB {
        format!("{:.2} GiB", b / GIB)
    } else {
        format!("{:.2} TiB", b / TIB)
    }
}

fn ansi_palette(
    color: bool,
) -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
) {
    if color {
        (
            "\x1b[1m",
            "\x1b[0m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[36m",
            "\x1b[33m",
            "\x1b[31m",
        )
    } else {
        ("", "", "", "", "", "", "")
    }
}

// ---------------------------------------------------------------------------
// Internal Helpers
// ---------------------------------------------------------------------------

fn resolve_home(home_override: Option<&Path>) -> Result<PathBuf, RunError> {
    if let Some(override_path) = home_override {
        if override_path.as_os_str().is_empty() {
            return Err(RunError::Internal("home_override must not be empty".to_string()));
        }
        return Ok(override_path.to_path_buf());
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| RunError::Internal("HOME environment variable is not set".to_string()))
}

fn resolve_mantle_bin(mantle_bin: Option<&Path>) -> PathBuf {
    if let Some(explicit) = mantle_bin
        && !explicit.as_os_str().is_empty()
    {
        return explicit.to_path_buf();
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"))
}

fn resolve_shell(explicit: Option<&str>) -> Result<String, RunError> {
    if let Some(raw) = explicit {
        return normalize_shell_name(raw);
    }
    if let Ok(env_shell) = std::env::var("SHELL")
        && let Some(base) = Path::new(&env_shell).file_name().and_then(|n| n.to_str())
        && let Ok(normalized) = normalize_shell_name(base)
    {
        return Ok(normalized);
    }
    Ok("bash".to_string())
}

fn normalize_shell_name(raw: &str) -> Result<String, RunError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "fish" => Ok("fish".to_string()),
        "zsh" => Ok("zsh".to_string()),
        "bash" => Ok("bash".to_string()),
        "nu" | "nushell" => Ok("nu".to_string()),
        other => Err(RunError::Eval(format!(
            "unsupported shell '{other}' for mantle setup (expected fish, zsh, bash, or nu)"
        ))),
    }
}

fn resolve_nix_index_path(home: &Path, isolated_home: bool, system: &str) -> PathBuf {
    if !isolated_home
        && let Some(path) = default_nix_index_path(system)
    {
        return path;
    }
    home.join(".cache")
        .join("mantle")
        .join("nix-index")
        .join(format!("{system}.json"))
}

fn current_nix_system() -> String {
    let arch = std::env::consts::ARCH;
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        other => other,
    };
    format!("{arch}-{os}")
}

fn file_contains_marker(path: &Path, marker: &str) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = Vec::with_capacity(MAX_SHIM_INSPECT_BYTES);
    if file.take(MAX_SHIM_INSPECT_BYTES as u64).read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf).contains(marker)
}

fn count_nix_index_entries(path: &Path) -> usize {
    let Ok(file) = fs::File::open(path) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let Ok(first_len) = reader.read_line(&mut line) else {
        return 0;
    };
    if first_len == 0 {
        return 0;
    }
    let is_canonical = line.contains(NIX_INDEX_SCHEMA) && line.trim_end().ends_with("\"entries\":[");
    if is_canonical {
        let mut count = 0usize;
        line.clear();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if line.starts_with("[\"") {
                count = count.saturating_add(1);
            }
            line.clear();
        }
        return count;
    }
    // Fallback for non-canonical line-delimited files
    let mut count = usize::from(!line.trim().is_empty() && !line.trim_start().starts_with('#'));
    line.clear();
    while let Ok(n) = reader.read_line(&mut line) {
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            count = count.saturating_add(1);
        }
        line.clear();
    }
    count
}

fn count_dir_entries(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.count()
}

fn scan_user_store_metrics(user_store_dir: &Path) -> (usize, u64) {
    let Ok(rd) = fs::read_dir(user_store_dir) else {
        return (0, 0);
    };
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut visited = 0usize;
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    let mut seen_roots: BTreeSet<PathBuf> = BTreeSet::new();

    for entry in rd.flatten() {
        let path = entry.path();
        if !seen_roots.insert(path.clone()) {
            continue;
        }
        entries = entries.saturating_add(1);
        stack.push((path, 0));
    }

    while let Some((path, depth)) = stack.pop() {
        if visited >= MAX_USER_STORE_SCAN_FILES {
            break;
        }
        visited += 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
        } else if meta.file_type().is_dir()
            && depth < MAX_USER_STORE_SCAN_DEPTH
            && let Ok(children) = fs::read_dir(&path)
        {
            for child in children.flatten() {
                stack.push((child.path(), depth + 1));
            }
        }
    }

    (entries, total_bytes)
}

fn write_atomic_file(target: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| RunError::Internal(format!("invalid target path '{}'", target.display())))?;
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("creating directory '{}': {err}", parent.display()))
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(".mantle-setup.tmp.")
        .tempfile_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temp file in '{}': {err}", parent.display())))?;
    temp.as_file_mut()
        .write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", target.display())))?;
    temp.persist(target).map_err(|err| {
        RunError::Internal(format!(
            "atomically installing '{}': {}",
            target.display(),
            err.error
        ))
    })?;
    Ok(())
}

fn write_atomic_executable(target: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| RunError::Internal(format!("invalid target path '{}'", target.display())))?;
    fs::create_dir_all(parent).map_err(|err| {
        RunError::Internal(format!("creating directory '{}': {err}", parent.display()))
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(".mantle-setup-exec.tmp.")
        .tempfile_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temp file in '{}': {err}", parent.display())))?;
    temp.as_file_mut()
        .write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", target.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).map_err(|err| {
            RunError::Internal(format!("setting +x permissions on '{}': {err}", target.display()))
        })?;
    }
    temp.persist(target).map_err(|err| {
        RunError::Internal(format!(
            "atomically installing '{}': {}",
            target.display(),
            err.error
        ))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn base_opts(home: &Path, apply: bool) -> SetupOptions {
        SetupOptions {
            apply,
            shell: Some("fish".to_string()),
            enable_omnibin: true,
            enable_eval_daemon: true,
            enable_nix_daemon: true,
            enable_rust_cache: false,
            rebuild_index: false,
            home_override: Some(home.to_path_buf()),
            mantle_bin: Some(PathBuf::from("/usr/local/bin/mantle")),
        }
    }

    #[test]
    fn setup_check_then_apply_then_idempotent_second_apply() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();

        // Seed a minimal synthetic store entry so local nix-index builds cleanly in isolation.
        let bin_dir = home
            .join("nix-store")
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-ripgrep-14.1.1")
            .join("bin");
        fs::create_dir_all(&bin_dir).expect("create fake store bin");
        let rg_bin = bin_dir.join("rg");
        fs::write(&rg_bin, b"#!/bin/sh\necho rg\n").expect("write rg");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&rg_bin, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        }

        // 1. Check mode reports missing items and does not write files.
        let check_report = run_setup(&base_opts(home, false)).expect("check mode");
        assert_eq!(check_report.mode, "check");
        assert_eq!(check_report.shell, "fish");
        assert!(!check_report.all_ok);
        assert!(
            check_report
                .items
                .iter()
                .any(|i| i.name == "compat-shims" && i.status == SetupCheckStatus::Missing)
        );
        assert!(
            check_report
                .items
                .iter()
                .any(|i| i.name == "shell-integration" && i.status == SetupCheckStatus::Missing)
        );
        assert!(
            check_report
                .items
                .iter()
                .any(|i| i.name == "systemd-omnibin" && i.status == SetupCheckStatus::Missing)
        );
        assert!(!home.join(".local/bin/nix").exists());

        // 2. First apply fixes everything.
        let apply_report = run_setup(&base_opts(home, true)).expect("first apply");
        assert_eq!(apply_report.mode, "apply");
        assert!(apply_report.all_ok, "expected all_ok after apply: {apply_report:#?}");
        for &name in COMPAT_SHIM_NAMES {
            let shim = home.join(".local/bin").join(name);
            assert!(shim.is_file(), "expected shim {}", shim.display());
            let content = fs::read_to_string(&shim).expect("read shim");
            assert!(content.contains(MANTLE_COMPAT_SHIM_MARKER));
        }
        assert!(home.join(".config/fish/conf.d/00-mantle-local-bin.fish").is_file());
        assert!(home.join(".config/fish/conf.d/90-mantle-ux.fish").is_file());
        assert!(home.join(".config/systemd/user/mantle-omnibin.service").is_file());
        assert!(home.join(".config/systemd/user/mantle-eval-daemon.service").is_file());
        assert!(home.join(".config/systemd/user/mantle-nix-daemon.service").is_file());

        let index_item = apply_report
            .items
            .iter()
            .find(|i| i.name == "nix-index")
            .expect("nix-index item");
        assert_eq!(index_item.status, SetupCheckStatus::Fixed);
        assert!(index_item.detail.contains("1 entries"));

        // 3. Second apply is strictly idempotent: all applied items report Ok, none Fixed.
        let second_apply = run_setup(&base_opts(home, true)).expect("second apply");
        assert!(second_apply.all_ok);
        assert!(
            second_apply
                .items
                .iter()
                .all(|i| i.status != SetupCheckStatus::Fixed && i.status != SetupCheckStatus::Missing),
            "expected idempotent Ok/Skipped on second apply: {second_apply:#?}"
        );
    }

    #[test]
    fn setup_preserves_real_non_shim_binary_without_clobbering() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).expect("create local/bin");
        let real_nix = local_bin.join("nix");
        fs::write(&real_nix, b"#!/bin/sh\necho real-upstream-nix\n").expect("write real nix");

        let report = run_setup(&base_opts(home, true)).expect("apply with real nix");
        let shim_item = report
            .items
            .iter()
            .find(|i| i.name == "compat-shims")
            .expect("compat-shims item");
        assert_eq!(shim_item.status, SetupCheckStatus::Warn);
        assert!(shim_item.detail.contains("nix"));

        // Real nix binary must remain completely untouched.
        let preserved = fs::read_to_string(&real_nix).expect("read preserved nix");
        assert_eq!(preserved, "#!/bin/sh\necho real-upstream-nix\n");
        // Other shims were still installed cleanly.
        assert!(local_bin.join("devenv").is_file());
        assert!(local_bin.join("nix-shell").is_file());
    }

    #[test]
    fn setup_supports_bash_zsh_and_nu_shell_hooks() {
        for (shell, expected_rel) in [
            ("bash", ".config/mantle/init.bash"),
            ("zsh", ".config/mantle/init.zsh"),
            ("nu", ".config/mantle/init.nu"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut opts = base_opts(tmp.path(), true);
            opts.shell = Some(shell.to_string());
            opts.enable_omnibin = false;
            opts.enable_eval_daemon = false;
            opts.enable_nix_daemon = false;

            let report = run_setup(&opts).expect("apply shell hook");
            let hook_path = tmp.path().join(expected_rel);
            assert!(hook_path.is_file(), "missing {expected_rel} for {shell}");
            let content = fs::read_to_string(&hook_path).expect("read hook");
            assert!(content.contains(MANTLE_MANAGED_MARKER));
            assert!(content.contains(".local"));

            let shell_item = report
                .items
                .iter()
                .find(|i| i.name == "shell-integration")
                .expect("shell item");
            assert_eq!(shell_item.status, SetupCheckStatus::Fixed);
        }
    }

    #[test]
    fn setup_skips_nix_index_gracefully_when_no_store_exists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = base_opts(tmp.path(), true);
        opts.enable_omnibin = false;
        opts.enable_eval_daemon = false;
        opts.enable_nix_daemon = false;

        let report = run_setup(&opts).expect("apply without store");
        let idx = report.items.iter().find(|i| i.name == "nix-index").expect("nix-index");
        assert_eq!(idx.status, SetupCheckStatus::Skipped);
        assert!(report.all_ok);
    }

    #[test]
    fn systemd_unit_renderers_contain_required_directives() {
        let mantle_bin = Path::new("/opt/mantle/bin/mantle");
        let mountpoint = Path::new("/home/alice/.local/share/mantle/omnibin");
        let index_path = Path::new("/home/alice/.cache/mantle/nix-index/x86_64-linux.json");

        let omnibin = render_omnibin_systemd_unit(mantle_bin, mountpoint, Some(index_path));
        assert!(omnibin.contains("ExecStart=/opt/mantle/bin/mantle store omnibin-mount --mountpoint /home/alice/.local/share/mantle/omnibin --threads 2 --index /home/alice/.cache/mantle/nix-index/x86_64-linux.json"));
        assert!(omnibin.contains("ExecStopPost=-/run/wrappers/bin/fusermount3 -uz /home/alice/.local/share/mantle/omnibin"));
        assert!(omnibin.contains("Restart=on-failure"));
        assert!(omnibin.contains("WantedBy=default.target"));

        let eval_daemon = render_eval_daemon_systemd_unit(mantle_bin);
        assert!(eval_daemon.contains("ExecStart=/opt/mantle/bin/mantle eval-daemon serve --listen 127.0.0.1:7420"));
        assert!(eval_daemon.contains("Restart=on-failure"));

        let nix_daemon = render_nix_daemon_systemd_unit(mantle_bin);
        assert!(nix_daemon.contains("ExecStart=/opt/mantle/bin/mantle store serve-nix-daemon --socket %t/mantle-nix-daemon.sock"));
        assert!(nix_daemon.contains("Restart=on-failure"));
    }

    #[test]
    fn parse_proc_mounts_extracts_omnibin_and_lazy_mounts() {
        let sample = "\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
mantle-omnibin /home/alice/.local/share/mantle/omnibin fuse.mantle-omnibin ro,nosuid,nodev 0 0
mantle-lazy /mnt/lazy-store fuse.mantle-lazy ro,nosuid,nodev 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev 0 0
";
        let mounts = parse_proc_mounts(sample);
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].kind, "omnibin");
        assert_eq!(mounts[0].mountpoint, "/home/alice/.local/share/mantle/omnibin");
        assert_eq!(mounts[1].kind, "lazy-store");
        assert_eq!(mounts[1].mountpoint, "/mnt/lazy-store");
    }

    #[test]
    fn collect_and_render_status_dashboard_plain_and_color() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().join("proj");
        let state_dir = tmp.path().join("state");
        let fake_store = tmp.path().join("store");
        fs::create_dir_all(&cwd).expect("cwd");
        fs::create_dir_all(&state_dir).expect("state");
        fs::create_dir_all(&fake_store).expect("store");
        fs::write(cwd.join("mantle.ncl"), "{}\n").expect("mantle.ncl");
        fs::write(cwd.join(".envrc"), "use mantle\n").expect(".envrc");
        fs::create_dir_all(fake_store.join("aaaa-pkg-1.0")).expect("store entry");

        let report = collect_status_report(&cwd, &state_dir, &fake_store.to_string_lossy());
        assert_eq!(report.nix_store_entries, 1);
        assert!(report.project.has_mantle_ncl);
        assert!(report.project.has_envrc);
        assert!(!report.project.has_flake_nix);
        assert!(report.sandbox_hash.starts_with("blake3:"));
        assert!(!report.active_daemons.is_empty());

        // Verify JSON serialization works cleanly.
        let json = serde_json::to_string(&report).expect("serialize status report");
        assert!(json.contains("\"sandbox_hash\""));

        let plain = render_status_dashboard(&report, false);
        assert!(!plain.contains('\x1b'), "plain output must not contain ANSI escapes");
        assert!(plain.contains("mantle status"));
        assert!(plain.contains("mantle.ncl, .envrc"));
        assert!(plain.contains("Sandbox hash:"));

        let colored = render_status_dashboard(&report, true);
        assert!(colored.contains('\x1b'), "colored output should include ANSI escapes");

        // Verify live Iroh fleet peer visibility renders cleanly when present.
        let mut with_fleet = report;
        with_fleet.iroh_fleet = Some(mantle_iroh_mesh::FleetSummary {
            config_path: PathBuf::from("/etc/kiln/iroh-fleet.json"),
            host: Some("aspen3".to_string()),
            peer_count: 4,
            peers: vec![mantle_iroh_mesh::FleetPeerSummary {
                host: "aspen1".to_string(),
                endpoint_id: Some("aaaa".to_string()),
                role: Some("builder".to_string()),
                lan_ipv4: Some("10.0.0.1".to_string()),
            }],
        });
        let fleet_plain = render_status_dashboard(&with_fleet, false);
        assert!(fleet_plain.contains("Iroh Fleet Mesh"));
        assert!(fleet_plain.contains("4 peers (host: aspen3)"));
    }

    #[test]
    fn render_setup_report_plain_and_color() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let report = run_setup(&base_opts(tmp.path(), false)).expect("check report");

        let plain = render_setup_report(&report, false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("mantle setup"));
        assert!(plain.contains("[MISSING]"));
        assert!(plain.contains("action required"));

        let colored = render_setup_report(&report, true);
        assert!(colored.contains('\x1b'));
    }

    #[test]
    fn format_human_bytes_scales_cleanly() {
        assert_eq!(format_human_bytes(0), "0 B");
        assert_eq!(format_human_bytes(512), "512 B");
        assert_eq!(format_human_bytes(2048), "2.0 KiB");
        assert_eq!(format_human_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_human_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
    }
}
