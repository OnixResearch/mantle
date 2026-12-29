use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;

use crate::CredentialProvider;
use crate::FilePermissions;
use crate::FlagNode;
use crate::MAX_CONFIG_FILE_BYTES;
use crate::MAX_SHEBANG_LINE_BYTES;
use crate::SEALED_WRAPPER_SCHEMA;
use crate::SEALED_WRAPPER_VERSION;
use crate::WRAPPER_SPEC_SCHEMA;
use crate::WRAPPER_SPEC_VERSION;
use crate::WrapCoreError;
use crate::WrapperConfigFile;
use crate::WrapperCredential;
use crate::WrapperSpec;
use crate::compute_exec_env;
use crate::content_blake3;
use crate::parse_and_verify_sealed_executable;
use crate::render_sealed_executable;
use crate::resolve_wrapper;

fn sample_spec() -> WrapperSpec {
    let mut env = BTreeMap::new();
    env.insert(String::from("APP_CONFIG"), String::from("${CONFIG_DIR}/app.toml"));
    env.insert(String::from("LITERAL_DOLLAR"), String::from("${HOME}:$(id)"));

    let mut config_files = BTreeMap::new();
    config_files.insert(String::from("app.toml"), WrapperConfigFile {
        content: String::from("theme = \"onix\"\n"),
        permissions: FilePermissions::READ_ONLY_DEFAULT,
    });

    let mut credentials = BTreeMap::new();
    credentials.insert(String::from("api_token"), WrapperCredential {
        provider: CredentialProvider::AspenVaultIroh,
        scope: String::from("machine:aspen3"),
        artifact: String::from("my-app"),
        file: String::from("api.token"),
        unit: String::from("my-app.service"),
        env_var: String::from("MY_APP_API_TOKEN"),
    });

    WrapperSpec {
        schema: String::from(WRAPPER_SPEC_SCHEMA),
        version: WRAPPER_SPEC_VERSION,
        name: String::from("my-app-wrapper"),
        bin_name: String::from("my-app"),
        executable: String::from("/usr/bin/env"),
        argv0: None,
        chdir: None,
        clean_env: false,
        env_keep: vec![String::from("HOME"), String::from("TERM")],
        env_unset: vec![String::from("DEBUG")],
        env_default: BTreeMap::new(),
        env,
        path_prepend: vec![String::from("/mantle/bin")],
        path_append: vec![String::from("/usr/local/bin")],
        flags: vec![
            FlagNode {
                id: String::from("config"),
                args: vec![String::from("--config"), String::from("${CONFIG_DIR}/app.toml")],
                before: vec![String::from("user-args")],
                after: vec![],
            },
            FlagNode {
                id: String::from("tail"),
                args: vec![String::from("--trailing")],
                before: vec![],
                after: vec![String::from("user-args")],
            },
        ],
        config_files,
        credentials,
    }
}

#[test]
fn valid_spec_resolves_seals_and_roundtrips_deterministically() {
    let spec = sample_spec();
    let r1 = resolve_wrapper(&spec, "/opt/wrappers/my-app/config").expect("resolve 1");
    let r2 = resolve_wrapper(&spec, "/opt/wrappers/my-app/config").expect("resolve 2");
    assert_eq!(r1, r2, "resolution must be strictly deterministic");

    assert_eq!(r1.sealed.schema, SEALED_WRAPPER_SCHEMA);
    assert_eq!(r1.sealed.version, SEALED_WRAPPER_VERSION);
    assert_eq!(r1.sealed.prepend_args, vec!["--config", "/opt/wrappers/my-app/config/app.toml"]);
    assert_eq!(r1.sealed.append_args, vec!["--trailing"]);
    assert_eq!(r1.sealed.env["APP_CONFIG"], "/opt/wrappers/my-app/config/app.toml");
    assert_eq!(
        r1.sealed.env["LITERAL_DOLLAR"], "${HOME}:$(id)",
        "non-${{CONFIG_DIR}} tokens must never undergo shell expansion"
    );
    assert_eq!(r1.sealed.config_files_digests["app.toml"], content_blake3(b"theme = \"onix\"\n"));

    let rendered = render_sealed_executable("/usr/local/bin/mantle", &r1.sealed).expect("render");
    assert!(rendered.starts_with("#!/usr/local/bin/mantle wrap-exec\n"));
    assert_eq!(rendered.lines().count(), 2);

    let parsed = parse_and_verify_sealed_executable(&rendered).expect("verify sealed");
    assert_eq!(parsed, r1.sealed);
}

#[test]
fn kahn_dag_orders_flags_with_lexicographical_tiebreak_and_transitive_post_args() {
    let mut spec = sample_spec();
    spec.flags = vec![
        FlagNode {
            id: String::from("z-pre"),
            args: vec![String::from("--z")],
            before: vec![],
            after: vec![],
        },
        FlagNode {
            id: String::from("a-pre"),
            args: vec![String::from("--a")],
            before: vec![],
            after: vec![],
        },
        FlagNode {
            id: String::from("m-first"),
            args: vec![String::from("--first")],
            before: vec![String::from("a-pre")],
            after: vec![],
        },
        FlagNode {
            id: String::from("post-b"),
            args: vec![String::from("--post-b")],
            before: vec![],
            after: vec![String::from("post-a")],
        },
        FlagNode {
            id: String::from("post-a"),
            args: vec![String::from("--post-a")],
            before: vec![],
            after: vec![String::from("user-args")],
        },
        FlagNode {
            id: String::from("post-0"),
            args: vec![String::from("--post-0")],
            before: vec![],
            after: vec![String::from("user-args")],
        },
    ];

    let resolved = resolve_wrapper(&spec, "/opt/cfg").expect("resolve dag");
    // Before user-args: ready initially = {m-first, z-pre} -> m-first unlocks a-pre -> ready {a-pre,
    // z-pre} -> a-pre -> z-pre. After user-args: ready = {post-0, post-a} -> post-0 -> post-a ->
    // post-b.
    assert_eq!(resolved.flag_order, vec!["m-first", "a-pre", "z-pre", "post-0", "post-a", "post-b"]);
    assert_eq!(resolved.sealed.prepend_args, vec!["--first", "--a", "--z"]);
    assert_eq!(resolved.sealed.append_args, vec!["--post-0", "--post-a", "--post-b"]);
}

#[test]
fn kahn_dag_rejects_cycles_self_loops_and_unknown_targets() {
    // 2-node cycle
    let mut cycle_spec = sample_spec();
    cycle_spec.flags = vec![
        FlagNode {
            id: String::from("a"),
            args: vec![String::from("-a")],
            before: vec![String::from("b")],
            after: vec![],
        },
        FlagNode {
            id: String::from("b"),
            args: vec![String::from("-b")],
            before: vec![String::from("a")],
            after: vec![],
        },
    ];
    assert!(matches!(resolve_wrapper(&cycle_spec, "/opt/cfg"), Err(WrapCoreError::FlagCycle { .. })));

    // Cycle through user-args sentinel
    let mut sentinel_cycle = sample_spec();
    sentinel_cycle.flags = vec![
        FlagNode {
            id: String::from("after_u"),
            args: vec![String::from("-1")],
            before: vec![String::from("before_u")],
            after: vec![String::from("user-args")],
        },
        FlagNode {
            id: String::from("before_u"),
            args: vec![String::from("-2")],
            before: vec![String::from("user-args")],
            after: vec![],
        },
    ];
    assert!(matches!(resolve_wrapper(&sentinel_cycle, "/opt/cfg"), Err(WrapCoreError::FlagCycle { .. })));

    // Self-loop
    let mut self_loop = sample_spec();
    self_loop.flags = vec![FlagNode {
        id: String::from("loop"),
        args: vec![String::from("-x")],
        before: vec![String::from("loop")],
        after: vec![],
    }];
    assert!(matches!(resolve_wrapper(&self_loop, "/opt/cfg"), Err(WrapCoreError::FlagCycle { .. })));

    // Unknown dangling edge
    let mut dangling = sample_spec();
    dangling.flags = vec![FlagNode {
        id: String::from("a"),
        args: vec![String::from("-a")],
        before: vec![String::from("ghost")],
        after: vec![],
    }];
    assert!(matches!(
        resolve_wrapper(&dangling, "/opt/cfg"),
        Err(WrapCoreError::UnknownFlagEdge { from, target }) if from == "a" && target == "ghost"
    ));

    // Duplicate flag ID
    let mut dup = sample_spec();
    dup.flags = vec![
        FlagNode {
            id: String::from("same"),
            args: vec![String::from("-a")],
            before: vec![],
            after: vec![],
        },
        FlagNode {
            id: String::from("same"),
            args: vec![String::from("-b")],
            before: vec![],
            after: vec![],
        },
    ];
    assert!(matches!(resolve_wrapper(&dup, "/opt/cfg"), Err(WrapCoreError::DuplicateFlagId { .. })));

    // Empty flag args rejected (LOW-3a)
    let mut empty_args = sample_spec();
    empty_args.flags = vec![FlagNode {
        id: String::from("noop"),
        args: vec![],
        before: vec![],
        after: vec![],
    }];
    assert!(matches!(
        resolve_wrapper(&empty_args, "/opt/cfg"),
        Err(WrapCoreError::InvalidToken { field, .. }) if field == "flags.args"
    ));
}

#[test]
fn sealed_executable_detects_tampering_and_enforces_shebang_limit() {
    let spec = sample_spec();
    let resolved = resolve_wrapper(&spec, "/opt/cfg").expect("resolve");

    // Exact 125-byte shebang passes; 126-byte shebang fails closed.
    let prefix_and_suffix_len = "#!".len() + " wrap-exec".len();
    let max_bin_len = usize::try_from(MAX_SHEBANG_LINE_BYTES).expect("usize") - prefix_and_suffix_len;
    let exact_bin = format!("/{}", "a".repeat(max_bin_len - 1));
    assert_eq!(format!("#!{exact_bin} wrap-exec").len(), 125);
    let ok_rendered = render_sealed_executable(&exact_bin, &resolved.sealed).expect("125-byte shebang allowed");
    assert!(parse_and_verify_sealed_executable(&ok_rendered).is_ok());

    let too_long_bin = format!("/{}", "a".repeat(max_bin_len));
    assert_eq!(format!("#!{too_long_bin} wrap-exec").len(), 126);
    assert!(matches!(
        render_sealed_executable(&too_long_bin, &resolved.sealed),
        Err(WrapCoreError::ShebangTooLong {
            length: 126,
            limit: 125
        })
    ));

    // Whitespace in mantle_bin is rejected.
    assert!(matches!(
        render_sealed_executable("/usr/bin/my mantle", &resolved.sealed),
        Err(WrapCoreError::InvalidMantleBin { .. })
    ));

    // Payload tampering fails closed with DigestMismatch.
    let tampered = ok_rendered.replace("--trailing", "--pwned!!!");
    assert!(matches!(parse_and_verify_sealed_executable(&tampered), Err(WrapCoreError::DigestMismatch { .. })));

    // Trailing second line fails closed.
    let extra_line = format!("{ok_rendered}extra\n");
    assert!(matches!(
        parse_and_verify_sealed_executable(&extra_line),
        Err(WrapCoreError::InvalidSealedFormat { .. })
    ));

    // Bad shebang fails closed.
    let bad_shebang = ok_rendered.replacen(" wrap-exec\n", " run\n", 1);
    assert!(matches!(
        parse_and_verify_sealed_executable(&bad_shebang),
        Err(WrapCoreError::InvalidSealedFormat { .. })
    ));

    // Line-2 whitespace smuggling fails closed (LOW-4).
    let (shebang, rest) = ok_rendered.split_once('\n').expect("shebang + json");
    let leading_ws = format!("{shebang}\n {rest}");
    assert!(matches!(
        parse_and_verify_sealed_executable(&leading_ws),
        Err(WrapCoreError::InvalidSealedFormat { .. })
    ));
    let trailing_ws = format!("{shebang}\n{} \n", rest.trim_end_matches('\n'));
    assert!(matches!(
        parse_and_verify_sealed_executable(&trailing_ws),
        Err(WrapCoreError::InvalidSealedFormat { .. })
    ));
    let interior_ws = ok_rendered.replacen(":\"", ": \"", 1);
    assert!(matches!(
        parse_and_verify_sealed_executable(&interior_ws),
        Err(WrapCoreError::InvalidSealedFormat { .. })
    ));
}

#[test]
fn compute_exec_env_handles_clean_env_keep_unset_and_path_mutations() {
    let mut inherited = BTreeMap::new();
    inherited.insert(String::from("HOME"), String::from("/home/alice"));
    inherited.insert(String::from("TERM"), String::from("xterm-256color"));
    inherited.insert(String::from("SECRET_LEAK"), String::from("nope"));
    inherited.insert(String::from("DEBUG"), String::from("1"));
    inherited.insert(String::from("PATH"), String::from("/usr/bin:/bin"));

    // 1. Inherited mode (clean_env = false)
    let spec_inherit = sample_spec();
    let res_inherit = resolve_wrapper(&spec_inherit, "/opt/cfg").expect("resolve inherit");
    let env_inherit = compute_exec_env(&res_inherit.sealed, &inherited);
    assert_eq!(env_inherit.get("HOME").map(String::as_str), Some("/home/alice"));
    assert_eq!(env_inherit.get("SECRET_LEAK").map(String::as_str), Some("nope"));
    assert!(!env_inherit.contains_key("DEBUG"), "env_unset must remove DEBUG");
    assert_eq!(env_inherit.get("APP_CONFIG").map(String::as_str), Some("/opt/cfg/app.toml"));
    assert_eq!(env_inherit.get("PATH").map(String::as_str), Some("/mantle/bin:/usr/bin:/bin:/usr/local/bin"));

    // 2. Clean env mode (clean_env = true): keeps only env_keep (minus env_unset) + declared env.
    let mut spec_clean = sample_spec();
    spec_clean.clean_env = true;
    spec_clean.env_keep = vec![String::from("HOME"), String::from("DEBUG"), String::from("MISSING_VAR")];
    spec_clean.env_unset = vec![String::from("DEBUG")];
    let res_clean = resolve_wrapper(&spec_clean, "/opt/cfg").expect("resolve clean");
    let env_clean = compute_exec_env(&res_clean.sealed, &inherited);
    assert_eq!(env_clean.get("HOME").map(String::as_str), Some("/home/alice"));
    assert!(!env_clean.contains_key("TERM"), "unlisted inherited var must be stripped");
    assert!(!env_clean.contains_key("SECRET_LEAK"));
    assert!(!env_clean.contains_key("DEBUG"), "env_unset overrides env_keep");
    assert!(!env_clean.contains_key("MISSING_VAR"));
    assert_eq!(env_clean.get("APP_CONFIG").map(String::as_str), Some("/opt/cfg/app.toml"));
    // PATH was not kept, so prepend + append join cleanly without stray colons.
    assert_eq!(env_clean.get("PATH").map(String::as_str), Some("/mantle/bin:/usr/local/bin"));
}

#[test]
fn validation_rejects_malformed_specs_paths_permissions_and_credentials() {
    // Unknown field in JSON rejected.
    let unknown_field =
        r#"{"schema":"mantle.wrapper.v1","version":1,"name":"a","bin_name":"a","executable":"/bin/true","rogue":1}"#;
    assert!(matches!(WrapperSpec::parse_json(unknown_field), Err(WrapCoreError::InvalidJson { .. })));

    // Bad bin_name containing '/'
    let mut bad_bin = sample_spec();
    bad_bin.bin_name = String::from("../evil");
    assert!(matches!(bad_bin.validate(), Err(WrapCoreError::InvalidToken { .. })));

    // Relative executable rejected
    let mut bad_exec = sample_spec();
    bad_exec.executable = String::from("bin/app");
    assert!(matches!(bad_exec.validate(), Err(WrapCoreError::InvalidPath { .. })));

    // Leading double-slash absolute paths rejected (LOW-1)
    let mut double_slash_exec = sample_spec();
    double_slash_exec.executable = String::from("//usr/bin/hx");
    assert!(matches!(double_slash_exec.validate(), Err(WrapCoreError::InvalidPath { .. })));
    assert!(matches!(resolve_wrapper(&sample_spec(), "//opt/cfg"), Err(WrapCoreError::InvalidPath { .. })));

    // Colon in path_prepend rejected
    let mut bad_path = sample_spec();
    bad_path.path_prepend = vec![String::from("/bin:/tmp")];
    assert!(matches!(bad_path.validate(), Err(WrapCoreError::InvalidPath { .. })));

    // Invalid env var name rejected
    let mut bad_env = sample_spec();
    bad_env.env.insert(String::from("1BAD"), String::from("v"));
    assert!(matches!(bad_env.validate(), Err(WrapCoreError::InvalidEnvVar { .. })));

    // NUL in env value rejected
    let mut nul_env = sample_spec();
    nul_env.env.insert(String::from("GOOD"), String::from("a\0b"));
    assert!(matches!(nul_env.validate(), Err(WrapCoreError::InvalidEnvValue { .. })));

    // Escaping config_files path rejected
    let mut bad_cfg = sample_spec();
    bad_cfg.config_files.insert(String::from("../escape"), WrapperConfigFile {
        content: String::from("x"),
        permissions: FilePermissions::READ_ONLY_DEFAULT,
    });
    assert!(matches!(bad_cfg.validate(), Err(WrapCoreError::InvalidPath { .. })));

    // Overlapping config_files paths rejected
    let mut overlap_cfg = sample_spec();
    overlap_cfg.config_files.insert(String::from("sub"), WrapperConfigFile {
        content: String::from("a"),
        permissions: FilePermissions::READ_ONLY_DEFAULT,
    });
    overlap_cfg.config_files.insert(String::from("sub/child"), WrapperConfigFile {
        content: String::from("b"),
        permissions: FilePermissions::READ_ONLY_DEFAULT,
    });
    assert!(matches!(overlap_cfg.validate(), Err(WrapCoreError::ConfigPathOverlap { .. })));

    // Oversized config file (> 2 MiB) rejected
    let mut big_cfg = sample_spec();
    let too_big_len = usize::try_from(MAX_CONFIG_FILE_BYTES).expect("usize") + 1;
    big_cfg.config_files.insert(String::from("huge.txt"), WrapperConfigFile {
        content: "a".repeat(too_big_len),
        permissions: FilePermissions::READ_ONLY_DEFAULT,
    });
    assert!(matches!(big_cfg.validate(), Err(WrapCoreError::BoundExceeded { .. })));

    // Credential env_var colliding with static env rejected (no plaintext secret shadowing!)
    let mut cred_conflict = sample_spec();
    cred_conflict.env.insert(String::from("MY_APP_API_TOKEN"), String::from("plaintext-leak"));
    assert!(matches!(cred_conflict.validate(), Err(WrapCoreError::CredentialEnvConflict { .. })));

    // Invalid permissions rejected
    assert!(FilePermissions::from_mode(0).is_err());
    assert!(FilePermissions::from_mode(0o1000).is_err());
    assert!(FilePermissions::parse_octal("0888").is_err());
    assert_eq!(FilePermissions::parse_octal("0640").expect("0640").mode(), 0o640);

    // Old aspen-vault-socket provider is rejected; aspen-vault-iroh is accepted
    let old_provider_json = r#"{
      "schema":"mantle.wrapper.v1","version":1,"name":"a","bin_name":"a","executable":"/bin/true",
      "credentials":{"k":{"provider":"aspen-vault-socket","scope":"shared","artifact":"app","file":"tok","unit":"u","env_var":"TOK"}}
    }"#;
    assert!(matches!(WrapperSpec::parse_json(old_provider_json), Err(WrapCoreError::InvalidJson { .. })));

    // Scope validation: "shared" and "machine:<host>" allowed; "user" rejected
    let mut shared_spec = sample_spec();
    shared_spec.credentials.get_mut("api_token").expect("cred").scope = String::from("shared");
    assert!(shared_spec.validate().is_ok());
    assert_eq!(shared_spec.credentials["api_token"].secret_id(), "shared/my-app/api.token");
    assert_eq!(sample_spec().credentials["api_token"].secret_id(), "machine:aspen3/my-app/api.token");

    let mut bad_scope = sample_spec();
    bad_scope.credentials.get_mut("api_token").expect("cred").scope = String::from("user");
    assert!(
        matches!(bad_scope.validate(), Err(WrapCoreError::InvalidToken { field, .. }) if field == "credentials.scope")
    );

    let mut bad_file = sample_spec();
    bad_file.credentials.get_mut("api_token").expect("cred").file = String::from("sub/file");
    assert!(
        matches!(bad_file.validate(), Err(WrapCoreError::InvalidToken { field, .. }) if field == "credentials.file")
    );

    let mut bad_unit = sample_spec();
    bad_unit.credentials.get_mut("api_token").expect("cred").unit = String::from("../evil");
    assert!(
        matches!(bad_unit.validate(), Err(WrapCoreError::InvalidToken { field, .. }) if field == "credentials.unit")
    );

    // Colon in vault unit rejected (MEDIUM-A: matches molten-vault-core::validate_unit_name)
    let mut colon_unit = sample_spec();
    colon_unit.credentials.get_mut("api_token").expect("cred").unit = String::from("user:my-app.service");
    assert!(
        matches!(colon_unit.validate(), Err(WrapCoreError::InvalidToken { field, .. }) if field == "credentials.unit")
    );
}

#[test]
fn ergonomic_argv0_env_default_and_chdir_validate_substitute_and_execute() {
    let mut spec = sample_spec();
    spec.argv0 = Some(String::from("my-custom-argv0"));
    spec.chdir = Some(String::from("${CONFIG_DIR}/work"));
    spec.env_default.insert(String::from("THEME"), String::from("${CONFIG_DIR}/theme.toml"));
    spec.env_default.insert(String::from("TERM"), String::from("fallback-term"));
    // Non-secret strings containing "sk-" MUST be accepted (MEDIUM-D)
    spec.env_default.insert(String::from("MODE"), String::from("desk-mode"));
    spec.env_default.insert(String::from("CACHE_KIND"), String::from("disk-cache"));
    spec.env_default.insert(String::from("RUNNER"), String::from("task-runner"));

    let resolved = resolve_wrapper(&spec, "/opt/my-app/config").expect("resolve ergonomic spec");
    assert_eq!(resolved.sealed.argv0.as_deref(), Some("my-custom-argv0"));
    assert_eq!(resolved.sealed.chdir.as_deref(), Some("/opt/my-app/config/work"));
    assert_eq!(resolved.sealed.env_default["THEME"], "/opt/my-app/config/theme.toml");
    assert_eq!(resolved.sealed.env_default["MODE"], "desk-mode");

    let rendered = render_sealed_executable("/usr/bin/mantle", &resolved.sealed).expect("render");
    let verified = parse_and_verify_sealed_executable(&rendered).expect("verify");
    assert_eq!(verified, resolved.sealed);

    // chdir = "/" is valid in both WrapperSpec and SealedWrapper (MEDIUM-D)
    let mut root_chdir = sample_spec();
    root_chdir.chdir = Some(String::from("/"));
    let root_resolved = resolve_wrapper(&root_chdir, "/opt/my-app/config").expect("chdir='/' must be allowed");
    assert_eq!(root_resolved.sealed.chdir.as_deref(), Some("/"));
    let root_rendered = render_sealed_executable("/usr/bin/mantle", &root_resolved.sealed).expect("render root chdir");
    assert_eq!(parse_and_verify_sealed_executable(&root_rendered).expect("verify root chdir"), root_resolved.sealed);

    // env_default sets THEME (missing in inherited) but preserves inherited TERM
    let mut inherited = BTreeMap::new();
    inherited.insert(String::from("TERM"), String::from("xterm-256color"));
    let exec_env = compute_exec_env(&resolved.sealed, &inherited);
    assert_eq!(exec_env.get("THEME").map(String::as_str), Some("/opt/my-app/config/theme.toml"));
    assert_eq!(exec_env.get("TERM").map(String::as_str), Some("xterm-256color"));

    // Forbidden env vars rejected consistently across env, env_default, and credentials.env_var
    // (case-insensitive)
    for forbidden in [
        "LD_PRELOAD",
        "ld_custom",
        "DYLD_FOO",
        "ASPEN_VAULT_IROH_ADDR",
        "aspen_vault_iroh_key_file",
        "CREDENTIALS_DIRECTORY",
        "PATH",
    ] {
        let mut bad_env = sample_spec();
        bad_env.env.insert(String::from(forbidden), String::from("x"));
        assert!(
            matches!(bad_env.validate(), Err(WrapCoreError::InvalidEnvVar { field, .. }) if field == "env"),
            "env must reject {forbidden}"
        );

        let mut bad_default = sample_spec();
        bad_default.env_default.insert(String::from(forbidden), String::from("x"));
        assert!(
            matches!(bad_default.validate(), Err(WrapCoreError::InvalidEnvVar { field, .. }) if field == "env_default"),
            "env_default must reject {forbidden}"
        );

        let mut bad_cred = sample_spec();
        bad_cred.credentials.get_mut("api_token").expect("cred").env_var = String::from(forbidden);
        assert!(
            matches!(bad_cred.validate(), Err(WrapCoreError::InvalidEnvVar { field, .. }) if field == "credentials.env_var"),
            "credentials.env_var must reject {forbidden}"
        );
    }

    // Specific plaintext secret markers rejected in both env and env_default
    for secret in [
        "ghp_1234567890abcdef",
        "sk-live-abc123",
        "sk-proj-abc123",
        "sk-ant-abc123",
        "-----BEGIN PRIVATE KEY-----",
    ] {
        let mut secret_default = sample_spec();
        secret_default.env_default.insert(String::from("API_DEFAULT"), String::from(secret));
        assert!(
            matches!(secret_default.validate(), Err(WrapCoreError::InvalidEnvValue { .. })),
            "env_default must reject {secret}"
        );

        let mut secret_env = sample_spec();
        secret_env.env.insert(String::from("API_ENV"), String::from(secret));
        assert!(
            matches!(secret_env.validate(), Err(WrapCoreError::InvalidEnvValue { .. })),
            "env must reject {secret}"
        );
    }

    // Traversal in chdir rejected
    let mut bad_chdir = sample_spec();
    bad_chdir.chdir = Some(String::from("${CONFIG_DIR}/../escape"));
    assert!(matches!(bad_chdir.validate(), Err(WrapCoreError::InvalidPath { .. })));
}
