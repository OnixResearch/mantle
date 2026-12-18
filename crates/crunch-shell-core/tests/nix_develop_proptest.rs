//! Layer 2 — Adversarial Property-Based Equivalence Proofs (`proptest`) for `crunch-shell-core`.
//!
//! Covers:
//! - Property 5: Arbitrary shell env values round-trip through real `bash` & `sh` evaluation
//!   (`render_print_env(..., PrintEnvFormat::Sh, &[])`), proving zero quoting bugs & zero command injection.
//! - Property 6: Pure shell non-interference (`compute_activation_with_options(..., ShellEnvOptions::pure(...))`),
//!   shell marker enforcement, and deduplicated `--with` > `sidecar` > `host` PATH ordering.
//! - Property 7: `PrintEnvFormat::Json` schema round-trip & `PrintEnvFormat::Nu` escaping round-trip
//!   verified by real `nu --no-config-file` execution.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::process::Command;

use crunch_shell_core::ActivationPlan;
use crunch_shell_core::HostEnv;
use crunch_shell_core::PRINT_ENV_JSON_SCHEMA;
use crunch_shell_core::PrintEnvFormat;
use crunch_shell_core::PrintEnvPayload;
use crunch_shell_core::ShellEnvOptions;
use crunch_shell_core::ShellSidecar;
use crunch_shell_core::compute_activation_with_options;
use crunch_shell_core::render_print_env;
use proptest::prelude::*;

/// Shell/runtime-special or readonly variable names that `bash`, `sh`, `nu`, or
/// `crunch-shell-core` treat specially (e.g. readonly `UID`/`PPID`, dynamic `RANDOM`/`SECONDS`,
/// protected host vars, or forced mantle markers).
const RESERVED_SHELL_VARS: &[&str] = &[
    // Mantle forced markers & hook carrier
    "CRUNCH_SHELL",
    "IN_MANTLE_SHELL",
    "IN_NIX_SHELL",
    "MANTLE_SHELL_HOOK",
    // Protected host vars skipped from sidecar
    "HOME",
    "USER",
    "TERM",
    "LOGNAME",
    "DISPLAY",
    "LANG",
    "SHELL",
    // PATH & working directory / IFS / shell internals
    "PATH",
    "PWD",
    "OLDPWD",
    "IFS",
    "SHLVL",
    "OPTIND",
    "OPTARG",
    "LINENO",
    "RANDOM",
    "SRANDOM",
    "SECONDS",
    "EPOCHSECONDS",
    "EPOCHREALTIME",
    "UID",
    "EUID",
    "PPID",
    "BASHPID",
    "BASH_VERSION",
    "BASH_VERSINFO",
    "BASH_COMMAND",
    "BASH_ENV",
    "BASH_SUBSHELL",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_LINENO",
    "BASH_SOURCE",
    "BASHOPTS",
    "SHELLOPTS",
    "FUNCNAME",
    "GROUPS",
    "HISTCMD",
    "PIPESTATUS",
    "COMP_WORDBREAKS",
    "OSTYPE",
    "HOSTTYPE",
    "MACHTYPE",
    "HOSTNAME",
    "TMOUT",
    "ENV",
    "CDPATH",
    "PS1",
    "PS2",
    "PS4",
    "PROMPT_COMMAND",
    "REPLY",
    "COLUMNS",
    "LINES",
    "POSIXLY_CORRECT",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "MAIL",
    "MAILPATH",
    "MAILCHECK",
    "_",
    // Nushell special env vars
    "FILE_PWD",
    "CURRENT_FILE",
    "ENV_CONVERSIONS",
    "NU_LIB_DIRS",
    "NU_PLUGIN_DIRS",
    "LS_COLORS",
    "config",
    "path",
];

fn is_safe_test_var_name(name: &str) -> bool {
    !RESERVED_SHELL_VARS.iter().any(|reserved| reserved.eq_ignore_ascii_case(name))
}

/// Strategy generating arbitrary valid POSIX identifier names safe for shell assignment.
fn arb_posix_var_name() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[A-Za-z_][A-Za-z0-9_]{0,14}",
        1 => "[A-Z][A-Z0-9_]{1,8}",
    ]
    .prop_filter("avoid reserved or readonly shell variables", |name| is_safe_test_var_name(name))
}

/// Strategy generating adversarial single tokens (injection payloads, quoting edge cases, unicode).
fn arb_adversarial_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("'".to_string()),
        Just("\"".to_string()),
        Just("''".to_string()),
        Just("'\\''".to_string()),
        Just("\\".to_string()),
        Just("\\\\".to_string()),
        Just("$".to_string()),
        Just("$(exit 99)".to_string()),
        Just("`exit 98`".to_string()),
        Just("`id`".to_string()),
        Just("$(uname -a)".to_string()),
        Just("${HOME:-pwned}".to_string()),
        Just("$((1+2))".to_string()),
        Just("; exit 97 #".to_string()),
        Just("| cat /dev/null".to_string()),
        Just("&& false || true".to_string()),
        Just("\n".to_string()),
        Just("\r\n".to_string()),
        Just("\t".to_string()),
        Just("   ".to_string()),
        Just("$env.PATH".to_string()),
        Just("(1 + 1)".to_string()),
        Just("{a: 1}".to_string()),
        Just("λ🦀日本語é".to_string()),
        Just("a=b:c!d?e*f[0]~".to_string()),
        "[^\0]{0,12}",
    ]
}

/// Strategy generating adversarial UTF-8 env values (excluding NUL `\0`).
fn arb_adversarial_env_value() -> impl Strategy<Value = String> {
    prop_oneof![
        // Empty string
        1 => Just(String::new()),
        // Concatenation of adversarial fragments
        5 => prop::collection::vec(arb_adversarial_fragment(), 1..=6).prop_map(|parts| parts.concat()),
        // Arbitrary non-NUL UTF-8 string
        2 => "[^\0]{0,40}",
    ]
}

/// Strategy generating arbitrary env maps of valid POSIX keys -> adversarial UTF-8 values.
fn arb_posix_env_map(max_len: usize) -> impl Strategy<Value = BTreeMap<String, String>> {
    prop::collection::btree_map(arb_posix_var_name(), arb_adversarial_env_value(), 1..=max_len)
}

/// Strategy generating clean non-empty store-like path entries (no NUL or `:`).
fn arb_path_entry() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z0-9_-]{1,10}".prop_map(|seg| format!("/nix/store/{seg}/bin")),
        1 => "[a-z0-9_-]{1,8}".prop_map(|seg| format!("/usr/{seg}/bin")),
        1 => Just("/usr/bin".to_string()),
        1 => Just("/bin".to_string()),
    ]
}

/// Strategy generating non-empty host/sidecar key names including protected & spoofed marker keys.
fn arb_noninterference_key() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => arb_posix_var_name(),
        1 => prop::sample::select(vec![
            "HOME".to_string(),
            "USER".to_string(),
            "TERM".to_string(),
            "LOGNAME".to_string(),
            "DISPLAY".to_string(),
            "LANG".to_string(),
            "SHELL".to_string(),
            "IN_NIX_SHELL".to_string(),
            "IN_MANTLE_SHELL".to_string(),
            "CRUNCH_SHELL".to_string(),
            "SECRET_TOKEN".to_string(),
            "SSH_AUTH_SOCK".to_string(),
        ]),
    ]
}

/// Strategy generating `keep` lists (valid env var names, possibly containing `"PATH"`, duplicates, markers).
fn arb_keep_list() -> impl Strategy<Value = Vec<String>> {
    let elem = prop_oneof![
        3 => arb_noninterference_key(),
        1 => Just("PATH".to_string()),
    ];
    prop::collection::vec(elem, 0..=8)
}

/// Evaluate `render_print_env(..., PrintEnvFormat::Sh)` inside real `bash` and verify every key
/// via `printf '%s\0' "${!key}"` (indirect expansion).
fn verify_sh_in_bash(script: &str, expected: &BTreeMap<String, String>) -> Result<(), TestCaseError> {
    let keys: Vec<&String> = expected.keys().collect();
    let probe = format!(
        "{script}\nfor __k in \"$@\"; do printf '%s\\0' \"${{!__k}}\"; done"
    );
    let output = Command::new("bash")
        .arg("-c")
        .arg(&probe)
        .arg("_")
        .args(&keys)
        .output()
        .expect("failed to execute bash");

    prop_assert!(
        output.status.success(),
        "bash failed (status={:?}): stderr={}\nscript:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        script,
    );

    let mut actual_values = output.stdout.split(|&b| b == 0).collect::<Vec<_>>();
    // Trailing `\0` produces one trailing empty slice.
    prop_assert_eq!(
        actual_values.pop(),
        Some(&[][..]),
        "missing NUL terminator in bash output"
    );
    prop_assert_eq!(actual_values.len(), keys.len(), "key count mismatch in bash output");

    for (key, raw_bytes) in keys.iter().zip(actual_values) {
        let actual = std::str::from_utf8(raw_bytes)
            .unwrap_or_else(|e| panic!("non-UTF-8 bash output for {key}: {e}"));
        let want = &expected[*key];
        prop_assert_eq!(actual, want.as_str(), "bash mismatch for env var {}", key);
    }
    Ok(())
}

/// Evaluate `render_print_env(..., PrintEnvFormat::Sh)` inside real POSIX `sh` and verify every
/// key via `printf '%s\0' "$KEY"`.
fn verify_sh_in_posix_sh(script: &str, expected: &BTreeMap<String, String>) -> Result<(), TestCaseError> {
    let keys: Vec<&String> = expected.keys().collect();
    let mut probe = String::from(script);
    probe.push('\n');
    for key in &keys {
        // Every key is validated as a POSIX identifier `[A-Za-z_][A-Za-z0-9_]*`.
        probe.push_str("printf '%s\\0' \"$");
        probe.push_str(key);
        probe.push_str("\"\n");
    }

    let output = Command::new("sh")
        .arg("-c")
        .arg(&probe)
        .output()
        .expect("failed to execute sh");

    prop_assert!(
        output.status.success(),
        "sh failed (status={:?}): stderr={}\nscript:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        script,
    );

    let mut actual_values = output.stdout.split(|&b| b == 0).collect::<Vec<_>>();
    prop_assert_eq!(
        actual_values.pop(),
        Some(&[][..]),
        "missing NUL terminator in sh output"
    );
    prop_assert_eq!(actual_values.len(), keys.len(), "key count mismatch in sh output");

    for (key, raw_bytes) in keys.iter().zip(actual_values) {
        let actual = std::str::from_utf8(raw_bytes)
            .unwrap_or_else(|e| panic!("non-UTF-8 sh output for {key}: {e}"));
        let want = &expected[*key];
        prop_assert_eq!(actual, want.as_str(), "sh mismatch for env var {}", key);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 5 — Arbitrary Shell Env Values Round-Trip Through Real `bash` & `sh` Evaluation.
    ///
    /// Proves zero quoting bugs and zero command injection across arbitrary valid POSIX env var
    /// names and adversarial UTF-8 values (single/double quotes, `$()`, backticks, semicolons,
    /// pipes, newlines, spaces, backslashes, `$(exit 99)`, `` `id` ``, etc.).
    #[test]
    fn prop5_sh_env_roundtrip_in_real_bash_and_sh(
        env_map in arb_posix_env_map(8),
        path_entries in prop::collection::vec(arb_path_entry(), 1..=4),
        clear_host_env in any::<bool>(),
    ) {
        let mut expected = env_map.clone();
        expected.insert("IN_MANTLE_SHELL".to_string(), "1".to_string());
        expected.insert(
            "IN_NIX_SHELL".to_string(),
            if clear_host_env { "pure" } else { "impure" }.to_string(),
        );
        expected.insert("CRUNCH_SHELL".to_string(), "/nix/store/aaaa-proptest-shell".to_string());

        let plan = ActivationPlan {
            env: expected.clone(),
            path_entries: path_entries.clone(),
            hook: None,
            warnings: Vec::new(),
            clear_host_env,
            keep_env: if clear_host_env { vec!["TERM".to_string()] } else { Vec::new() },
        };

        let script = render_print_env(&plan, PrintEnvFormat::Sh, &[])
            .expect("valid POSIX keys and non-NUL values must render cleanly");

        verify_sh_in_bash(&script, &expected)?;
        verify_sh_in_posix_sh(&script, &expected)?;

        // Also confirm PATH itself round-trips identically in bash & sh.
        let joined_path = path_entries.join(":");
        let mut path_expected = BTreeMap::new();
        path_expected.insert("PATH".to_string(), joined_path);
        verify_sh_in_bash(&script, &path_expected)?;
        verify_sh_in_posix_sh(&script, &path_expected)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 6 — Pure Shell Non-Interference Property.
    ///
    /// Mutating any key `k ∉ keep` in `host_env` (and mutating `host_env.path_entries` whenever
    /// `"PATH" ∉ keep`) MUST produce a byte-identical `ActivationPlan`. Enforces shell markers
    /// (`IN_MANTLE_SHELL == "1"`, `IN_NIX_SHELL == "pure"`, `CRUNCH_SHELL == output_path`) and
    /// duplicate-free `--with` > `sidecar` > `host` PATH ordering.
    #[test]
    fn prop6_pure_shell_non_interference_and_path_ordering(
        host_env_map in prop::collection::btree_map(arb_noninterference_key(), arb_adversarial_env_value(), 0..=10),
        host_paths in prop::collection::vec(arb_path_entry(), 0..=5),
        mutated_unkept_kv in prop::collection::btree_map(arb_noninterference_key(), arb_adversarial_env_value(), 1..=8),
        mutated_host_paths in prop::collection::vec(arb_path_entry(), 0..=5),
        sidecar_env in prop::collection::btree_map(arb_noninterference_key(), arb_adversarial_env_value(), 0..=8),
        sidecar_paths in prop::collection::vec(arb_path_entry(), 1..=5),
        with_paths in prop::collection::vec(arb_path_entry(), 0..=4),
        keep in arb_keep_list(),
        hook in prop::option::of(arb_adversarial_env_value()),
        output_suffix in "[a-z0-9]{4,12}",
    ) {
        let output_path = format!("/nix/store/{output_suffix}-devshell");
        let keep_set: BTreeSet<&str> = keep.iter().map(String::as_str).collect();

        // Build mutated host_env differing ONLY on keys `k ∉ keep` (and host_paths if `"PATH" ∉ keep`).
        let mut host_env_mutated_map = host_env_map.clone();
        // Delete existing unkept keys that aren't in keep_set to test removal non-interference.
        let unkept_existing: Vec<String> = host_env_mutated_map
            .keys()
            .filter(|k| !keep_set.contains(k.as_str()))
            .cloned()
            .collect();
        for (idx, k) in unkept_existing.iter().enumerate() {
            if idx % 2 == 0 {
                host_env_mutated_map.remove(k);
            } else {
                host_env_mutated_map.insert(k.clone(), format!("MUTATED_{idx}"));
            }
        }
        // Insert/overwrite fresh unkept keys.
        for (k, v) in mutated_unkept_kv {
            if !keep_set.contains(k.as_str()) {
                host_env_mutated_map.insert(k, v);
            }
        }

        let host_paths_mutated = if keep_set.contains("PATH") {
            host_paths.clone()
        } else {
            mutated_host_paths
        };

        let sidecar = ShellSidecar {
            version: 1,
            env: sidecar_env.clone(),
            path_entries: sidecar_paths.clone(),
            hook,
        };
        let host_a = HostEnv {
            env: host_env_map.clone(),
            path_entries: host_paths.clone(),
        };
        let host_b = HostEnv {
            env: host_env_mutated_map,
            path_entries: host_paths_mutated,
        };

        let plan_a = compute_activation_with_options(
            sidecar.clone(),
            host_a,
            output_path.clone(),
            with_paths.clone(),
            ShellEnvOptions::pure(keep.clone()),
        )
        .expect("pure activation with non-empty sidecar paths must succeed");

        let plan_b = compute_activation_with_options(
            sidecar,
            host_b,
            output_path.clone(),
            with_paths.clone(),
            ShellEnvOptions::pure(keep.clone()),
        )
        .expect("mutated pure activation must succeed");

        // (a) Byte-identical ActivationPlan under arbitrary unkept host env mutations.
        prop_assert_eq!(&plan_a, &plan_b, "unkept host env mutation affected ActivationPlan");
        let bytes_a = serde_json::to_vec(&plan_a).expect("serialize plan_a");
        let bytes_b = serde_json::to_vec(&plan_b).expect("serialize plan_b");
        prop_assert_eq!(bytes_a, bytes_b, "serialized ActivationPlan bytes diverged");

        // (b) Mandatory isolation & marker invariants (immune to sidecar/host spoofing).
        prop_assert!(plan_a.clear_host_env);
        prop_assert_eq!(plan_a.env.get("IN_MANTLE_SHELL").map(String::as_str), Some("1"));
        prop_assert_eq!(plan_a.env.get("IN_NIX_SHELL").map(String::as_str), Some("pure"));
        prop_assert_eq!(plan_a.env.get("CRUNCH_SHELL").map(String::as_str), Some(output_path.as_str()));

        // No unkept host-only key may leak into plan.env.
        let forced_markers: BTreeSet<&str> = ["IN_MANTLE_SHELL", "IN_NIX_SHELL", "CRUNCH_SHELL"].into_iter().collect();
        for host_only_key in host_env_map.keys() {
            if !keep_set.contains(host_only_key.as_str())
                && !sidecar_env.contains_key(host_only_key)
                && !forced_markers.contains(host_only_key.as_str())
            {
                prop_assert!(
                    !plan_a.env.contains_key(host_only_key),
                    "unkept host key {} leaked into pure plan",
                    host_only_key
                );
            }
        }

        // (c) `plan.path_entries` has zero duplicates and respects `--with` > `sidecar` > `host` order.
        let unique_paths: BTreeSet<&String> = plan_a.path_entries.iter().collect();
        prop_assert_eq!(unique_paths.len(), plan_a.path_entries.len(), "duplicate PATH entry found");

        let mut expected_paths = Vec::new();
        let mut seen = BTreeSet::new();
        let host_slice: &[String] = if keep_set.contains("PATH") { &host_paths } else { &[] };
        for entry in with_paths.iter().chain(sidecar_paths.iter()).chain(host_slice.iter()) {
            if seen.insert(entry.clone()) {
                expected_paths.push(entry.clone());
            }
        }
        prop_assert_eq!(&plan_a.path_entries, &expected_paths, "PATH precedence order violated");
    }

    /// Property 7a — `PrintEnvFormat::Json` Schema & Exact Round-Trip.
    #[test]
    fn prop7a_json_schema_and_exact_roundtrip(
        env_map in arb_posix_env_map(8),
        path_entries in prop::collection::vec(arb_path_entry(), 1..=5),
        hook in prop::option::of(arb_adversarial_env_value()),
        clear_host_env in any::<bool>(),
        keep_env in prop::collection::vec(arb_posix_var_name(), 0..=4),
        store_paths in prop::collection::vec("[a-z0-9]{8}".prop_map(|h| format!("/nix/store/{h}-pkg")), 0..=4),
    ) {
        let plan = ActivationPlan {
            env: env_map.clone(),
            path_entries: path_entries.clone(),
            hook: hook.clone(),
            warnings: Vec::new(),
            clear_host_env,
            keep_env: if clear_host_env { keep_env } else { Vec::new() },
        };

        let rendered_1 = render_print_env(&plan, PrintEnvFormat::Json, &store_paths)
            .expect("valid plan must render JSON");
        let rendered_2 = render_print_env(&plan, PrintEnvFormat::Json, &store_paths)
            .expect("JSON rendering must be deterministic");
        prop_assert_eq!(&rendered_1, &rendered_2);

        let decoded: PrintEnvPayload = serde_json::from_str(&rendered_1)
            .expect("rendered JSON must deserialize into PrintEnvPayload");
        prop_assert_eq!(decoded.schema, PRINT_ENV_JSON_SCHEMA);
        prop_assert_eq!(decoded.pure, plan.clear_host_env);
        prop_assert_eq!(decoded.clear_host_env, plan.clear_host_env);
        prop_assert_eq!(decoded.keep_env, plan.keep_env);
        prop_assert_eq!(decoded.env, plan.env);
        prop_assert_eq!(decoded.path_entries, plan.path_entries);
        prop_assert_eq!(decoded.hook, plan.hook);
        prop_assert_eq!(decoded.store_paths, store_paths);
    }
}

/// Strategy generating adversarial UTF-8 values for Nushell (non-NUL, rich escapes & control chars).
fn arb_nu_adversarial_value() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just(String::new()),
        4 => prop::collection::vec(
            prop_oneof![
                arb_adversarial_fragment(),
                Just("\x01\x07\x1b\x7f".to_string()),
                Just("\"hello\\world\"".to_string()),
            ],
            1..=5,
        ).prop_map(|parts| parts.concat()),
        2 => "[^\0]{0,32}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 7b — `PrintEnvFormat::Nu` Escaping Round-Trip Executed via Real `nu --no-config-file`.
    #[test]
    fn prop7b_nu_escaping_roundtrip_in_real_nushell(
        env_map in prop::collection::btree_map(arb_posix_var_name(), arb_nu_adversarial_value(), 1..=6),
        path_entries in prop::collection::vec(arb_path_entry(), 1..=4),
        hook in prop::option::of(arb_nu_adversarial_value()),
        clear_host_env in any::<bool>(),
    ) {
        let mut full_env = env_map.clone();
        full_env.insert("IN_MANTLE_SHELL".to_string(), "1".to_string());
        full_env.insert(
            "IN_NIX_SHELL".to_string(),
            if clear_host_env { "pure" } else { "impure" }.to_string(),
        );
        full_env.insert("CRUNCH_SHELL".to_string(), "/nix/store/bbbb-nu-proptest".to_string());

        let plan = ActivationPlan {
            env: full_env.clone(),
            path_entries: path_entries.clone(),
            hook: hook.clone(),
            warnings: Vec::new(),
            clear_host_env,
            keep_env: if clear_host_env { vec!["TERM".to_string()] } else { Vec::new() },
        };

        let nu_script = render_print_env(&plan, PrintEnvFormat::Nu, &[])
            .expect("valid plan must render Nu");

        // Build a Nushell probe that extracts every expected key, PATH, and optional hook as JSON.
        let mut probe = nu_script.clone();
        probe.push_str("\nlet __out = {\n");
        for key in full_env.keys() {
            probe.push_str(&format!("  \"{key}\": ($env | get \"{key}\"),\n"));
        }
        probe.push_str("  \"__PATH__\": $env.PATH,\n");
        probe.push_str("  \"__HOOK__\": ($env | get -o \"MANTLE_SHELL_HOOK\"),\n");
        probe.push_str("}\n$__out | to json -r\n");

        let output = Command::new("nu")
            .args(["--no-config-file", "-c", &probe])
            .output()
            .expect("failed to execute nu --no-config-file");

        prop_assert!(
            output.status.success(),
            "nu --no-config-file failed (status={:?}): stderr={}\nscript:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr),
            nu_script,
        );

        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "failed to parse nu JSON stdout: {e}\nstdout: {}",
                String::from_utf8_lossy(&output.stdout)
            )
        });
        let obj = parsed.as_object().expect("nu probe must emit JSON object");

        for (key, expected_val) in &full_env {
            let actual = obj
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_else(|| panic!("missing string key {key} in nu output"));
            prop_assert_eq!(actual, expected_val.as_str(), "nu env mismatch for key {}", key);
        }

        let actual_path: Vec<&str> = obj
            .get("__PATH__")
            .and_then(serde_json::Value::as_array)
            .expect("nu probe missing __PATH__ array")
            .iter()
            .map(|v| v.as_str().expect("PATH entry must be string"))
            .collect();
        if clear_host_env {
            let expected_refs: Vec<&str> = path_entries.iter().map(String::as_str).collect();
            prop_assert_eq!(actual_path, expected_refs, "pure nu PATH mismatch");
        } else {
            let prefix: Vec<&str> = actual_path.into_iter().take(path_entries.len()).collect();
            let expected_refs: Vec<&str> = path_entries.iter().map(String::as_str).collect();
            prop_assert_eq!(prefix, expected_refs, "impure nu PATH prefix mismatch");
        }

        let expected_hook = hook.as_deref().filter(|s| !s.trim().is_empty());
        let actual_hook = obj.get("__HOOK__").and_then(serde_json::Value::as_str);
        prop_assert_eq!(actual_hook, expected_hook, "nu MANTLE_SHELL_HOOK mismatch");
    }
}
