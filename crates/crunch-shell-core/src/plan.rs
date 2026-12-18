use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::ActivationPlan;
use crate::EnvIsolationMode;
use crate::HostEnv;
use crate::ShellEnvOptions;
use crate::ShellError;
use crate::ShellSidecar;
use crate::ShellWarning;
use crate::limits::count_with_overflow_marker;

const PROTECTED_VARS: &[&str] = &["HOME", "USER", "TERM", "LOGNAME", "DISPLAY", "LANG", "SHELL"];
const IN_MANTLE_SHELL_VAR: &str = "IN_MANTLE_SHELL";
const IN_MANTLE_SHELL_VALUE: &str = "1";
const IN_NIX_SHELL_VAR: &str = "IN_NIX_SHELL";
const IN_NIX_SHELL_IMPURE: &str = "impure";
const IN_NIX_SHELL_PURE: &str = "pure";
const MAX_PATH_ENTRIES: u32 = 4096;
const MAX_ENV_VARS: u32 = 4096;
const MAX_WARNINGS: u32 = 256;

pub fn compute_activation(
    sidecar: ShellSidecar,
    host_env: HostEnv,
    output_path: String,
    with_paths: Vec<String>,
) -> Result<ActivationPlan, ShellError> {
    compute_activation_with_options(sidecar, host_env, output_path, with_paths, ShellEnvOptions::impure())
}

pub fn compute_activation_with_options(
    sidecar: ShellSidecar,
    host_env: HostEnv,
    output_path: String,
    with_paths: Vec<String>,
    options: ShellEnvOptions,
) -> Result<ActivationPlan, ShellError> {
    debug_assert_eq!(sidecar.version, 1, "caller must validate sidecar version");
    assert!(!output_path.is_empty(), "output path must not be empty");
    assert!(output_path.starts_with('/'), "output path must be absolute");
    assert!(entries_are_non_empty(&with_paths), "with path entries must not be empty");

    let (clear_host_env, keep_env) = match &options.isolation {
        EnvIsolationMode::Impure => (false, Vec::new()),
        EnvIsolationMode::Pure { keep } => (true, validate_and_dedup_keep_vars(keep)?),
    };

    let (env, warnings) = build_activation_env(&sidecar, &host_env, &output_path, clear_host_env, &keep_env)?;
    let inherit_host_path = !clear_host_env || keep_env.iter().any(|var_name| var_name == "PATH");
    let host_path_entries: &[String] = if inherit_host_path { &host_env.path_entries } else { &[] };
    let path_entries = compose_activation_path(&with_paths, &sidecar.path_entries, host_path_entries)?;
    let hook = sidecar.hook.clone();

    Ok(ActivationPlan {
        env,
        path_entries,
        hook,
        warnings,
        clear_host_env,
        keep_env,
    })
}

pub(crate) fn validate_env_var_name(name: &str) -> Result<(), ShellError> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(ShellError::InvalidEnvVarName { name: name.to_string() });
    }
    Ok(())
}

fn validate_and_dedup_keep_vars(keep: &[String]) -> Result<Vec<String>, ShellError> {
    let keep_count = count_with_overflow_marker(keep.len(), MAX_ENV_VARS);
    if keep_count > MAX_ENV_VARS {
        return Err(ShellError::TooManyEnvVars {
            count: keep_count,
            limit: MAX_ENV_VARS,
        });
    }
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(keep.len());
    for var_name in keep {
        validate_env_var_name(var_name)?;
        if seen.insert(var_name.clone()) {
            validated.push(var_name.clone());
        }
    }
    Ok(validated)
}

fn build_activation_env(
    sidecar: &ShellSidecar,
    host_env: &HostEnv,
    output_path: &str,
    clear_host_env: bool,
    keep_env: &[String],
) -> Result<(BTreeMap<String, String>, Vec<ShellWarning>), ShellError> {
    let mut env = BTreeMap::new();
    let mut warnings = Vec::with_capacity(usize_limit_from_u32(MAX_WARNINGS));

    assert!(output_path.starts_with('/'), "output path must be absolute");
    assert!(warnings.is_empty(), "warnings must start empty");

    for (key, value) in &sidecar.env {
        if is_protected(key) {
            if warning_slot_available(warnings.len()) {
                warnings.push(ShellWarning::ProtectedVarSkipped { key: key.clone() });
            }
            continue;
        }
        checked_insert_env(&mut env, key.clone(), value.clone())?;
    }

    if clear_host_env {
        for keep_key in keep_env {
            if keep_key == "PATH" {
                continue;
            }
            if let Some(value) = host_env.env.get(keep_key) {
                checked_insert_env(&mut env, keep_key.clone(), value.clone())?;
            }
        }
    } else {
        for protected_key in PROTECTED_VARS {
            if let Some(value) = host_env.env.get(*protected_key) {
                checked_insert_env(&mut env, (*protected_key).to_string(), value.clone())?;
            }
        }
    }

    checked_insert_env(&mut env, "CRUNCH_SHELL".to_string(), output_path.to_string())?;
    checked_insert_env(&mut env, IN_MANTLE_SHELL_VAR.to_string(), IN_MANTLE_SHELL_VALUE.to_string())?;
    let nix_shell_mode = if clear_host_env {
        IN_NIX_SHELL_PURE
    } else {
        IN_NIX_SHELL_IMPURE
    };
    checked_insert_env(&mut env, IN_NIX_SHELL_VAR.to_string(), nix_shell_mode.to_string())?;
    Ok((env, warnings))
}

fn compose_activation_path(
    with_paths: &[String],
    sidecar_path_entries: &[String],
    host_path_entries: &[String],
) -> Result<Vec<String>, ShellError> {
    let path_entry_count_estimate =
        with_paths.len().saturating_add(sidecar_path_entries.len()).saturating_add(host_path_entries.len());
    let mut seen = BTreeSet::new();
    let mut path_entries = Vec::with_capacity(path_entry_count_estimate);

    assert!(path_entries.is_empty(), "activation path must start empty");
    assert!(seen.is_empty(), "path dedup set must start empty");

    append_unique_entries(&mut path_entries, &mut seen, with_paths);
    append_unique_entries(&mut path_entries, &mut seen, sidecar_path_entries);
    append_unique_entries(&mut path_entries, &mut seen, host_path_entries);

    if path_entries.is_empty() {
        return Err(ShellError::EmptyPath);
    }
    let path_entry_count = count_with_overflow_marker(path_entries.len(), MAX_PATH_ENTRIES);
    if path_entry_count > MAX_PATH_ENTRIES {
        return Err(ShellError::TooManyPathEntries {
            count: path_entry_count,
            limit: MAX_PATH_ENTRIES,
        });
    }
    Ok(path_entries)
}

fn append_unique_entries(path_entries: &mut Vec<String>, seen: &mut BTreeSet<String>, source_entries: &[String]) {
    for source_entry in source_entries {
        if seen.insert(source_entry.clone()) {
            path_entries.push(source_entry.clone());
        }
    }
}

fn is_protected(key: &str) -> bool {
    PROTECTED_VARS.contains(&key)
}

fn checked_insert_env(env: &mut BTreeMap<String, String>, key: String, value: String) -> Result<(), ShellError> {
    let is_new_key = !env.contains_key(&key);
    if is_new_key && env.len() >= usize_limit_from_u32(MAX_ENV_VARS) {
        return Err(ShellError::TooManyEnvVars {
            count: count_with_overflow_marker(env.len().saturating_add(1), MAX_ENV_VARS),
            limit: MAX_ENV_VARS,
        });
    }
    env.insert(key, value);
    Ok(())
}

fn warning_slot_available(current_warning_count: usize) -> bool {
    current_warning_count < usize_limit_from_u32(MAX_WARNINGS)
}

fn entries_are_non_empty(entries: &[String]) -> bool {
    entries.iter().all(|entry| !entry.is_empty())
}

fn usize_limit_from_u32(limit: u32) -> usize {
    match usize::try_from(limit) {
        Ok(limit_usize) => limit_usize,
        Err(_) => usize::MAX,
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use pretty_assertions::assert_eq;

    use super::compute_activation;
    use super::compute_activation_with_options;
    use crate::HostEnv;
    use crate::ShellEnvOptions;
    use crate::ShellError;
    use crate::ShellSidecar;
    use crate::ShellWarning;

    fn sidecar_v1(env: BTreeMap<String, String>, path_entries: Vec<String>, hook: Option<String>) -> ShellSidecar {
        ShellSidecar {
            version: 1,
            env,
            path_entries,
            hook,
        }
    }

    fn host(env: &[(&str, &str)], path_entries: &[&str]) -> HostEnv {
        HostEnv {
            env: env.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect(),
            path_entries: path_entries.iter().map(|entry| entry.to_string()).collect(),
        }
    }

    #[test]
    fn env_merge_basic() {
        let sidecar = sidecar_v1([("RUST_LOG".into(), "debug".into())].into(), vec!["/store/tool/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin"), ("HOME", "/home/user")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/store/myshell".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.env.get("RUST_LOG").unwrap(), "debug");
        assert_eq!(plan.env.get("HOME").unwrap(), "/home/user");
        assert_eq!(plan.env.get("CRUNCH_SHELL").unwrap(), "/store/myshell");
        assert!(plan.warnings.is_empty());
    }

    #[test]
    fn protected_var_skipped_with_warning() {
        let sidecar = sidecar_v1(
            [("HOME".into(), "/override".into()), ("USER".into(), "root".into())].into(),
            vec!["/bin".into()],
            None,
        );
        let host_env = host(&[("PATH", "/usr/bin"), ("HOME", "/home/user"), ("USER", "alice")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/store/sh".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.env.get("HOME").unwrap(), "/home/user");
        assert_eq!(plan.env.get("USER").unwrap(), "alice");
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.warnings.contains(&ShellWarning::ProtectedVarSkipped { key: "HOME".into() }));
        assert!(plan.warnings.contains(&ShellWarning::ProtectedVarSkipped { key: "USER".into() }));
    }

    #[test]
    fn all_protected_vars_defended() {
        for &protected_var in super::PROTECTED_VARS {
            let sidecar = sidecar_v1([(protected_var.to_string(), "bad".into())].into(), vec!["/bin".into()], None);
            let host_env = host(&[("PATH", "/usr/bin"), (protected_var, "good")], &["/usr/bin"]);
            let plan = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap();
            assert_eq!(plan.env.get(protected_var).unwrap(), "good", "protected var {protected_var} was overwritten");
            assert!(
                plan.warnings.contains(&ShellWarning::ProtectedVarSkipped {
                    key: protected_var.to_string(),
                }),
                "missing warning for {protected_var}"
            );
        }
    }

    #[test]
    fn path_ordering_with_before_sidecar_before_host() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/store/C/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin:/bin")], &["/usr/bin", "/bin"]);
        let with_paths = vec!["/store/A/bin".into(), "/store/B/bin".into()];
        let plan = compute_activation(sidecar, host_env, "/out".to_string(), with_paths).unwrap();
        assert_eq!(
            plan.path_entries,
            vec![
                "/store/A/bin".to_string(),
                "/store/B/bin".to_string(),
                "/store/C/bin".to_string(),
                "/usr/bin".to_string(),
                "/bin".to_string(),
            ]
        );
    }

    #[test]
    fn path_dedup_first_wins() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/usr/bin".into(), "/foo/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin:/bar/bin")], &["/usr/bin", "/bar/bin"]);
        let plan = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.path_entries, vec!["/usr/bin".to_string(), "/foo/bin".to_string(), "/bar/bin".to_string(),]);
    }

    #[test]
    fn empty_path_is_error() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec![], None);
        let host_env = host(&[], &[]);
        let err = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap_err();
        assert_eq!(err, ShellError::EmptyPath);
    }

    #[test]
    fn hook_passthrough() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/bin".into()], Some("echo hello".into()));
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.hook, Some("echo hello".into()));
    }

    #[test]
    fn no_hook() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.hook, None);
    }

    #[test]
    fn crunch_shell_always_set() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/store/myshell".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.env.get("CRUNCH_SHELL").unwrap(), "/store/myshell");
    }

    #[test]
    fn crunch_shell_overrides_sidecar() {
        let sidecar = sidecar_v1([("CRUNCH_SHELL".into(), "wrong".into())].into(), vec!["/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/store/correct".to_string(), Vec::new()).unwrap();
        assert_eq!(plan.env.get("CRUNCH_SHELL").unwrap(), "/store/correct");
    }

    #[test]
    fn protected_var_absent_from_host_not_injected() {
        let sidecar = sidecar_v1([("DISPLAY".into(), ":1".into())].into(), vec!["/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/out".to_string(), Vec::new()).unwrap();
        assert!(!plan.env.contains_key("DISPLAY"));
        assert!(plan.warnings.contains(&ShellWarning::ProtectedVarSkipped { key: "DISPLAY".into() }));
    }

    #[test]
    fn impure_mode_sets_shell_markers_and_does_not_clear_host_env() {
        let sidecar = sidecar_v1(
            [
                ("RUST_LOG".into(), "info".into()),
                ("IN_NIX_SHELL".into(), "spoofed".into()),
            ]
            .into(),
            vec!["/store/tool/bin".into()],
            None,
        );
        let host_env = host(&[("PATH", "/usr/bin"), ("HOME", "/home/alice")], &["/usr/bin"]);
        let plan = compute_activation(sidecar, host_env, "/store/myshell".to_string(), Vec::new()).unwrap();

        assert!(!plan.clear_host_env);
        assert!(plan.keep_env.is_empty());
        assert_eq!(plan.env.get("IN_MANTLE_SHELL").map(String::as_str), Some("1"));
        assert_eq!(plan.env.get("IN_NIX_SHELL").map(String::as_str), Some("impure"));
        assert_eq!(plan.env.get("HOME").map(String::as_str), Some("/home/alice"));
        assert_eq!(plan.path_entries, vec!["/store/tool/bin".to_string(), "/usr/bin".to_string()]);
    }

    #[test]
    fn pure_mode_strips_ambient_vars_and_builds_pure_path() {
        let sidecar = sidecar_v1([("RUST_LOG".into(), "debug".into())].into(), vec!["/store/tool/bin".into()], None);
        let host_env = host(
            &[
                ("PATH", "/usr/bin:/bin"),
                ("HOME", "/home/alice"),
                ("USER", "alice"),
                ("TERM", "xterm-256color"),
                ("SECRET_TOKEN", "do-not-leak"),
                ("SSH_AUTH_SOCK", "/run/ssh.sock"),
            ],
            &["/usr/bin", "/bin"],
        );
        let options = ShellEnvOptions::pure(vec![
            "TERM".to_string(),
            "SSH_AUTH_SOCK".to_string(),
            "TERM".to_string(),
            "UNSET_VAR".to_string(),
        ]);
        let with_paths = vec!["/store/extra/bin".to_string()];
        let plan =
            compute_activation_with_options(sidecar, host_env, "/store/myshell".to_string(), with_paths, options)
                .unwrap();

        assert!(plan.clear_host_env);
        assert_eq!(plan.keep_env, vec!["TERM".to_string(), "SSH_AUTH_SOCK".to_string(), "UNSET_VAR".to_string()]);
        assert_eq!(plan.env.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(plan.env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(plan.env.get("SSH_AUTH_SOCK").map(String::as_str), Some("/run/ssh.sock"));
        assert_eq!(plan.env.get("CRUNCH_SHELL").map(String::as_str), Some("/store/myshell"));
        assert_eq!(plan.env.get("IN_MANTLE_SHELL").map(String::as_str), Some("1"));
        assert_eq!(plan.env.get("IN_NIX_SHELL").map(String::as_str), Some("pure"));

        assert!(!plan.env.contains_key("HOME"));
        assert!(!plan.env.contains_key("USER"));
        assert!(!plan.env.contains_key("SECRET_TOKEN"));
        assert!(!plan.env.contains_key("UNSET_VAR"));
        assert!(!plan.env.contains_key("PATH"));
        assert_eq!(plan.path_entries, vec!["/store/extra/bin".to_string(), "/store/tool/bin".to_string()]);
    }

    #[test]
    fn pure_mode_inherits_host_path_only_when_path_is_kept() {
        let sidecar = sidecar_v1(BTreeMap::new(), vec!["/store/tool/bin".into()], None);
        let host_env = host(&[("PATH", "/usr/bin:/bin")], &["/usr/bin", "/bin"]);
        let options = ShellEnvOptions::pure(vec!["PATH".to_string()]);
        let plan =
            compute_activation_with_options(sidecar, host_env, "/store/myshell".to_string(), Vec::new(), options)
                .unwrap();

        assert!(plan.clear_host_env);
        assert_eq!(plan.keep_env, vec!["PATH".to_string()]);
        assert!(!plan.env.contains_key("PATH"));
        assert_eq!(
            plan.path_entries,
            vec![
                "/store/tool/bin".to_string(),
                "/usr/bin".to_string(),
                "/bin".to_string(),
            ]
        );
    }

    #[test]
    fn pure_mode_empty_devshell_path_without_keep_path_fails_closed() {
        let sidecar = sidecar_v1(BTreeMap::new(), Vec::new(), None);
        let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
        let options = ShellEnvOptions::pure(vec!["TERM".to_string()]);
        let err = compute_activation_with_options(sidecar, host_env, "/store/myshell".to_string(), Vec::new(), options)
            .unwrap_err();
        assert_eq!(err, ShellError::EmptyPath);
    }

    #[test]
    fn pure_mode_rejects_invalid_keep_env_var_names() {
        for invalid in ["", "FOO=BAR", "FOO\0BAR", "=", "\0"] {
            let sidecar = sidecar_v1(BTreeMap::new(), vec!["/store/tool/bin".into()], None);
            let host_env = host(&[("PATH", "/usr/bin")], &["/usr/bin"]);
            let options = ShellEnvOptions::pure(vec![invalid.to_string()]);
            let err =
                compute_activation_with_options(sidecar, host_env, "/store/myshell".to_string(), Vec::new(), options)
                    .unwrap_err();
            assert_eq!(
                err,
                ShellError::InvalidEnvVarName {
                    name: invalid.to_string(),
                }
            );
        }
    }

    #[test]
    fn pure_mode_overrides_spoofed_shell_markers() {
        let sidecar = sidecar_v1(
            [
                ("IN_MANTLE_SHELL".into(), "0".into()),
                ("IN_NIX_SHELL".into(), "impure".into()),
                ("CRUNCH_SHELL".into(), "/fake".into()),
            ]
            .into(),
            vec!["/store/tool/bin".into()],
            None,
        );
        let host_env = host(
            &[
                ("PATH", "/usr/bin"),
                ("IN_NIX_SHELL", "impure"),
                ("IN_MANTLE_SHELL", "0"),
            ],
            &["/usr/bin"],
        );
        let options = ShellEnvOptions::pure(vec!["IN_NIX_SHELL".to_string(), "IN_MANTLE_SHELL".to_string()]);
        let plan =
            compute_activation_with_options(sidecar, host_env, "/store/real".to_string(), Vec::new(), options).unwrap();

        assert_eq!(plan.env.get("CRUNCH_SHELL").map(String::as_str), Some("/store/real"));
        assert_eq!(plan.env.get("IN_MANTLE_SHELL").map(String::as_str), Some("1"));
        assert_eq!(plan.env.get("IN_NIX_SHELL").map(String::as_str), Some("pure"));
    }
}
