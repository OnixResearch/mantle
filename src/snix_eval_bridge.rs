//! In-process, pure-Rust flake devShell evaluation through `snix-eval` (`mantle-nix-eval`).
//!
//! Turns `devShells.<system>.<name>` of a locked flake into an exactly-evaluated `.drv` closure
//! with ZERO `nix`/`iets` process spawns, then reuses the shared
//! [`crate::iets_bridge::devshell_lock_from_drv_dump_with_capture`] pipeline (ATerm lock →
//! optional realise → `stdenv/setup` capture → sanitize) to produce a [`FlakeDevShellLock`].
//! Any evaluation failure (missing/stale `flake.lock`, unsupported git input, IFD, ...) is an
//! `Err`, so callers fall back to the static or `iets` resolvers.

use std::fs;
use std::path::Path;

use crunch_store::store_prefix::NIX_STORE_ROOT;
use mantle_nix_eval::EvalOptions;
use mantle_nix_eval::EvaluatedFlakeDevShell;
use mantle_nix_eval::input_store::NetworkPolicy;

use crate::devshell_realise::default_realise_options;
use crate::errors::RunError;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::validate_devshell_name;
use crate::iets_bridge::DEFAULT_DEVSHELL_NAME;
use crate::iets_bridge::DrvDumpCaptureOptions;
use crate::iets_bridge::devshell_lock_from_drv_dump_with_capture;
use crate::iets_bridge::read_optional_flake_lock;
use crate::nixpkgs_adhoc::default_user_store_dir;

/// Environment variable that disables the snix-eval devShell resolver when set to `1`.
const NO_SNIX_EVAL_ENV: &str = "MANTLE_NO_SNIX_EVAL";

/// Whether the in-process snix-eval devShell resolver may run for `project_dir`: it needs a
/// `flake.nix` or `shell.nix` and is not opted out via `MANTLE_NO_SNIX_EVAL=1`.
pub(crate) fn snix_eval_enabled(project_dir: &Path) -> bool {
    let opt_out = std::env::var(NO_SNIX_EVAL_ENV).ok();
    snix_eval_enabled_with_opt_out(project_dir, opt_out.as_deref())
}

fn is_snix_eval_opted_out(opt_out: Option<&str>) -> bool {
    opt_out
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes"))
}

fn snix_eval_enabled_with_opt_out(project_dir: &Path, opt_out: Option<&str>) -> bool {
    !is_snix_eval_opted_out(opt_out)
        && (project_dir.join("flake.nix").is_file() || project_dir.join("shell.nix").is_file())
}

/// Evaluate `devShells.<system>.<name>` (default `default`) of the flake (or `shell.nix`) in
/// `project_dir` in-process via snix-eval and build a sanitized [`FlakeDevShellLock`].
///
/// - Glue-created store sources (`toFile`, `path`, `filterSource`, `${./x}`) are materialized into
///   the unprivileged user store so builders and `$stdenv/setup` find them on disk.
/// - With `allow_online_realise`, flake inputs may be fetched and the devShell closure is
///   substituted (best-effort: uncached FODs such as rust-overlay toolchains only warn, the
///   drv-exact lock is kept). Without it, evaluation and capture stay fully offline.
pub(crate) fn eval_devshell_via_snix(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    allow_online_realise: bool,
) -> Result<FlakeDevShellLock, RunError> {
    let opt_out = std::env::var(NO_SNIX_EVAL_ENV).ok();
    let user_store = default_user_store_dir();
    eval_devshell_via_snix_with_opt_out(
        project_dir,
        name,
        system,
        allow_online_realise,
        &user_store,
        opt_out.as_deref(),
    )
}

fn eval_devshell_via_snix_with_opt_out(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    allow_online_realise: bool,
    user_store: &Path,
    opt_out: Option<&str>,
) -> Result<FlakeDevShellLock, RunError> {
    if is_snix_eval_opted_out(opt_out) {
        return Err(RunError::Eval(format!("in-process snix-eval devShell resolver disabled by {NO_SNIX_EVAL_ENV}")));
    }
    eval_devshell_via_snix_with_user_store(project_dir, name, system, allow_online_realise, user_store)
}

fn eval_devshell_via_snix_with_user_store(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    allow_online_realise: bool,
    user_store: &Path,
) -> Result<FlakeDevShellLock, RunError> {
    let shell_name = snix_devshell_name(name, system)?;
    let realise_opts = allow_online_realise.then(|| {
        let mut opts = default_realise_options(NIX_STORE_ROOT);
        opts.user_store_dir = Some(user_store.to_path_buf());
        opts
    });

    let mut options = EvalOptions {
        user_store_dir: Some(user_store.to_path_buf()),
        ..EvalOptions::default()
    };
    if realise_opts.as_ref().is_none_or(|opts| opts.offline) {
        options.network = NetworkPolicy::Offline;
    }

    let evaluated = eval_devshell_drvs(project_dir, shell_name, system, &options)?;
    for warning in &evaluated.warnings {
        tracing::debug!("snix-eval devShell '{shell_name}' warning: {warning}");
    }

    if !evaluated.virtual_sources.is_empty() {
        let user_store_existed = user_store.exists();
        fs::create_dir_all(user_store).map_err(|err| {
            RunError::Internal(format!("failed to create user store '{}': {err}", user_store.display()))
        })?;
        #[cfg(unix)]
        if !user_store_existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(user_store, fs::Permissions::from_mode(0o700));
        }
        evaluated.materialize_sources_into(user_store).map_err(|err| {
            RunError::Internal(format!(
                "failed to materialize snix-eval sources into '{}': {err}",
                user_store.display()
            ))
        })?;
    }

    let dump_dir = tempfile::Builder::new()
        .prefix("mantle-snix-drvs-")
        .tempdir()
        .map_err(|err| RunError::Internal(format!("failed to create snix-eval drv dump tempdir: {err}")))?;
    evaluated
        .write_drv_dump(dump_dir.path())
        .map_err(|err| RunError::Internal(format!("failed to write snix-eval drv dump: {err}")))?;

    let flake_lock_bytes = read_optional_flake_lock(project_dir)?;
    devshell_lock_from_drv_dump_with_capture(
        project_dir,
        dump_dir.path(),
        &evaluated.root_drv_path,
        shell_name,
        system,
        flake_lock_bytes.as_deref(),
        DrvDumpCaptureOptions {
            realise: realise_opts.as_ref(),
            user_store: Some(user_store),
        },
    )
}

fn eval_devshell_drvs(
    project_dir: &Path,
    shell_name: &str,
    system: &str,
    options: &EvalOptions,
) -> Result<EvaluatedFlakeDevShell, RunError> {
    let has_flake = project_dir.join("flake.nix").is_file();
    let has_shell_nix = project_dir.join("shell.nix").is_file();
    let mut flake_err = None;
    if has_flake {
        match mantle_nix_eval::eval_flake_devshell_drvs(project_dir, Some(shell_name), system, options) {
            Ok(evaluated) => return Ok(evaluated),
            Err(err) => flake_err = Some(err),
        }
    }
    if shell_name == DEFAULT_DEVSHELL_NAME && has_shell_nix {
        match mantle_nix_eval::eval_shell_nix_drvs(project_dir, system, options) {
            Ok(evaluated) => return Ok(evaluated),
            Err(shell_err) => {
                if let Some(err) = flake_err {
                    return Err(RunError::Eval(format!(
                        "snix-eval of devShell '{shell_name}' failed: {err}; shell.nix fallback failed: {shell_err}"
                    )));
                }
                return Err(RunError::Eval(format!("snix-eval of shell.nix failed: {shell_err}")));
            }
        }
    }
    match flake_err {
        Some(err) => Err(RunError::Eval(format!("snix-eval of devShell '{shell_name}' failed: {err}"))),
        None => Err(RunError::Eval(format!(
            "snix-eval found no flake.nix or eligible shell.nix for devShell '{shell_name}' in '{}'",
            project_dir.display()
        ))),
    }
}

/// Map a `mantle shell` / `migrate-flake` selector (`None`, `name`, `.#name`,
/// `.#devShells.<system>.name`) onto a plain devShell attribute name; anything else (foreign
/// flake refs, nested attrs) is unsupported here and left to the fallback resolvers.
pub(crate) fn snix_devshell_name<'a>(name: Option<&'a str>, system: &str) -> Result<&'a str, RunError> {
    let raw = name.map(str::trim).unwrap_or_default();
    let raw = raw.strip_prefix(".#").unwrap_or(raw);
    let raw = raw
        .strip_prefix("devShells.")
        .and_then(|rest| rest.strip_prefix(system))
        .and_then(|rest| {
            if rest.is_empty() {
                Some("")
            } else {
                rest.strip_prefix('.')
            }
        })
        .unwrap_or(raw);
    if raw.is_empty() {
        return Ok(DEFAULT_DEVSHELL_NAME);
    }
    if raw.contains(['#', '.']) {
        return Err(RunError::Eval(format!("snix-eval does not support devShell selector '{raw}'")));
    }
    validate_devshell_name(raw).map_err(RunError::from)?;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snix_devshell_name_normalizes_supported_selectors() {
        let sys = "x86_64-linux";
        assert_eq!(snix_devshell_name(None, sys).unwrap(), "default");
        assert_eq!(snix_devshell_name(Some(" "), sys).unwrap(), "default");
        assert_eq!(snix_devshell_name(Some(".#"), sys).unwrap(), "default");
        assert_eq!(snix_devshell_name(Some("ci"), sys).unwrap(), "ci");
        assert_eq!(snix_devshell_name(Some(".#ci"), sys).unwrap(), "ci");
        assert_eq!(snix_devshell_name(Some(".#devShells.x86_64-linux.ci"), sys).unwrap(), "ci");
        assert!(snix_devshell_name(Some("github:o/r#ci"), sys).is_err());
        assert!(snix_devshell_name(Some(".#packages.x86_64-linux.ci"), sys).is_err());
        assert!(snix_devshell_name(Some("../escape"), sys).is_err());
    }

    #[test]
    fn snix_eval_enabled_requires_flake_or_shell_nix_and_honors_opt_out() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!snix_eval_enabled_with_opt_out(tmp.path(), None));
        fs::write(tmp.path().join("shell.nix"), "{}\n").unwrap();
        assert!(snix_eval_enabled_with_opt_out(tmp.path(), None));
        assert!(!snix_eval_enabled_with_opt_out(tmp.path(), Some("1")));
        fs::remove_file(tmp.path().join("shell.nix")).unwrap();

        fs::write(tmp.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        assert!(snix_eval_enabled_with_opt_out(tmp.path(), None));
        assert!(snix_eval_enabled_with_opt_out(tmp.path(), Some("0")));
        assert!(!snix_eval_enabled_with_opt_out(tmp.path(), Some("1")));
    }

    #[test]
    fn eval_devshell_via_snix_evaluates_synthetic_flake_and_materializes_sources() {
        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();
        let flake_nix = r#"{
  outputs = { self }:
    let
      sys = "x86_64-linux";
      tool = derivation {
        name = "demo-tool-1.0";
        system = sys;
        builder = "/bin/sh";
        args = [ "-c" "echo ok" ];
      };
      banner = builtins.toFile "banner.txt" "hello from snix\n";
    in {
      devShells.${sys}.default = derivation {
        name = "nix-shell";
        system = sys;
        builder = "/bin/sh";
        args = [ "-c" "exit 1" ];
        nativeBuildInputs = [ tool ];
        BANNER_FILE = "${banner}";
        CARGO_TERM_COLOR = "always";
        shellHook = "export MANTLE_DEMO=1";
      };
    };
}
"#;
        let lock_json = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        fs::write(project.path().join("flake.nix"), flake_nix).unwrap();
        fs::write(project.path().join("flake.lock"), lock_json).unwrap();

        let lock =
            eval_devshell_via_snix_with_user_store(project.path(), None, "x86_64-linux", false, user_store.path())
                .expect("synthetic locked flake should evaluate via snix-eval");

        assert_eq!(lock.name, "default");
        assert_eq!(lock.system, "x86_64-linux");
        assert_eq!(lock.flake_lock_blake3, Some(crate::flake_devshell_bridge::hash_flake_lock_bytes(lock_json)));
        assert!(lock.drv_path.as_deref().is_some_and(|p| p.ends_with("-nix-shell.drv")));
        assert_eq!(lock.sidecar.env.get("CARGO_TERM_COLOR").map(String::as_str), Some("always"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export MANTLE_DEMO=1"));
        assert!(
            lock.sidecar.path_entries.iter().any(|p| p.to_string_lossy().ends_with("-demo-tool-1.0/bin")),
            "expected demo-tool/bin in PATH: {:?}",
            lock.sidecar.path_entries
        );
        let banner_path = lock.sidecar.env.get("BANNER_FILE").expect("BANNER_FILE should be captured");
        assert!(lock.store_paths.contains(banner_path));
        let banner_basename = Path::new(banner_path).file_name().unwrap();
        let materialized = user_store.path().join(banner_basename);
        assert_eq!(fs::read_to_string(&materialized).unwrap(), "hello from snix\n");
    }

    #[test]
    fn eval_devshell_via_snix_falls_back_to_shell_nix_for_default_only() {
        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();
        let shell_nix = r#"{ }:
derivation {
  name = "shell-nix-demo";
  system = "x86_64-linux";
  builder = "/bin/sh";
  args = [ "-c" "exit 1" ];
  SHELL_NIX_MARKER = "from-shell-nix";
  shellHook = "export FROM_SHELL_NIX=1";
}
"#;
        fs::write(project.path().join("shell.nix"), shell_nix).unwrap();

        // 1. Pure shell.nix repo (no flake.nix) resolves default shell.
        let lock =
            eval_devshell_via_snix_with_user_store(project.path(), None, "x86_64-linux", false, user_store.path())
                .expect("shell.nix without flake.nix should evaluate for default");
        assert_eq!(lock.name, "default");
        assert_eq!(lock.sidecar.env.get("SHELL_NIX_MARKER").map(String::as_str), Some("from-shell-nix"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export FROM_SHELL_NIX=1"));
        assert!(lock.drv_path.as_deref().is_some_and(|p| p.ends_with("-shell-nix-demo.drv")));

        // 2. Non-default shell name does NOT fall back to shell.nix.
        assert!(
            eval_devshell_via_snix_with_user_store(
                project.path(),
                Some("ci"),
                "x86_64-linux",
                false,
                user_store.path()
            )
            .is_err()
        );

        // 3. When flake.nix exists and fails for default, falls back to shell.nix.
        fs::write(project.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(project.path().join("flake.lock"), br#"{"nodes":{"root":{}},"root":"root","version":7}"#).unwrap();
        let fallback = eval_devshell_via_snix_with_user_store(
            project.path(),
            Some("default"),
            "x86_64-linux",
            false,
            user_store.path(),
        )
        .expect("failing flake.nix should fall back to shell.nix for default");
        assert_eq!(fallback.sidecar.env.get("SHELL_NIX_MARKER").map(String::as_str), Some("from-shell-nix"));

        // Non-default still does not fall back to shell.nix when flake.nix fails.
        assert!(
            eval_devshell_via_snix_with_user_store(
                project.path(),
                Some("ci"),
                "x86_64-linux",
                false,
                user_store.path()
            )
            .is_err()
        );
    }

    #[test]
    fn eval_devshell_via_snix_honors_mantle_no_snix_eval_opt_out() {
        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();
        let flake_nix = r#"{
  outputs = { self }: {
    devShells."x86_64-linux".default = derivation {
      name = "opt-out-shell";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "exit 1" ];
      MARKER = "ok";
    };
  };
}
"#;
        fs::write(project.path().join("flake.nix"), flake_nix).unwrap();
        fs::write(project.path().join("flake.lock"), br#"{"nodes":{"root":{}},"root":"root","version":7}"#).unwrap();

        for disabled in ["1", " 1 ", "true", "TRUE", "yes"] {
            assert!(!snix_eval_enabled_with_opt_out(project.path(), Some(disabled)), "{disabled}");
            let err = eval_devshell_via_snix_with_opt_out(
                project.path(),
                None,
                "x86_64-linux",
                false,
                user_store.path(),
                Some(disabled),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(NO_SNIX_EVAL_ENV), "for {disabled}: {err}");
        }

        for enabled in [None, Some(""), Some("0"), Some("false")] {
            assert!(snix_eval_enabled_with_opt_out(project.path(), enabled), "{enabled:?}");
            let lock = eval_devshell_via_snix_with_opt_out(
                project.path(),
                None,
                "x86_64-linux",
                false,
                user_store.path(),
                enabled,
            )
            .expect("non-opt-out values should allow snix-eval");
            assert_eq!(lock.sidecar.env.get("MARKER").map(String::as_str), Some("ok"));
        }
    }

    #[test]
    fn eval_devshell_via_snix_handles_structured_attrs_multi_output_and_whitespace_path() {
        let project = tempfile::tempdir().unwrap();
        let user_store = tempfile::tempdir().unwrap();
        let flake_nix = r#"{
  outputs = { self }:
    let
      sys = "x86_64-linux";
      curl = derivation {
        name = "curl-8.9.1";
        system = sys;
        builder = "/bin/sh";
        args = [ "-c" "echo ok" ];
        outputs = [ "bin" "dev" "out" ];
      };
    in {
      devShells.${sys}.default = derivation {
        __structuredAttrs = true;
        name = "structured-devshell";
        system = sys;
        builder = "/bin/sh";
        args = [ "-c" "exit 1" ];
        nativeBuildInputs = [ curl.bin null [ curl.dev ] ];
        PATH = [ "" "   " "/path-not-set" "${curl.bin}/libexec" ];
        STRUCTURED_MODE = true;
        RUST_LOG = "info";
        shellHook = "export FROM_STRUCTURED=1";
      };
    };
}
"#;
        let lock_json = br#"{"nodes":{"root":{}},"root":"root","version":7}"#;
        fs::write(project.path().join("flake.nix"), flake_nix).unwrap();
        fs::write(project.path().join("flake.lock"), lock_json).unwrap();

        let lock =
            eval_devshell_via_snix_with_user_store(project.path(), None, "x86_64-linux", false, user_store.path())
                .expect("structuredAttrs multi-output flake should evaluate via snix-eval");

        assert_eq!(lock.name, "default");
        assert_eq!(lock.sidecar.env.get("STRUCTURED_MODE").map(String::as_str), Some("1"));
        assert_eq!(lock.sidecar.env.get("RUST_LOG").map(String::as_str), Some("info"));
        assert!(!lock.sidecar.env.contains_key("__json"));
        assert!(!lock.sidecar.env.contains_key("__structuredAttrs"));
        assert_eq!(lock.sidecar.hook.as_deref(), Some("export FROM_STRUCTURED=1"));

        let path_strs: Vec<String> =
            lock.sidecar.path_entries.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        assert!(
            path_strs.iter().any(|p| p.ends_with("-curl-8.9.1-bin/bin")),
            "expected multi-output curl -bin in PATH: {path_strs:?}"
        );
        assert!(
            path_strs.iter().any(|p| p.ends_with("-curl-8.9.1-dev/bin")),
            "expected multi-output curl -dev in PATH: {path_strs:?}"
        );
        assert!(
            path_strs.iter().any(|p| p.ends_with("-curl-8.9.1-bin/libexec")),
            "expected structured PATH array entry in PATH: {path_strs:?}"
        );
        assert!(path_strs.iter().all(|p| !p.trim().is_empty() && p != "/path-not-set"), "{path_strs:?}");
        assert!(lock.store_paths.iter().any(|p| p.ends_with("-curl-8.9.1-bin")));
        assert!(lock.store_paths.iter().any(|p| p.ends_with("-curl-8.9.1-dev")));
    }
}
