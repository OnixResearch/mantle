#![forbid(unsafe_code)]

use std::net::SocketAddr;

use clap::Parser;

use super::args::MeshOffloadModeArg;
use super::*;

fn parse_eval_args(argv: &[&str]) -> Result<Args, clap::Error> {
    let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
    std::thread::Builder::new()
        .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
        .spawn(move || Args::try_parse_from(owned))
        .expect("spawn CLI parser test thread")
        .join()
        .expect("join CLI parser test thread")
}

#[test]
fn eval_without_cache_dir_parses_as_none() {
    let args = parse_eval_args(&["mantle", "eval", "entry.ncl"]).expect("eval without cache dir must parse");
    match args.command {
        Command::Eval(eval) => {
            assert_eq!(eval.file, PathBuf::from("entry.ncl"));
            assert_eq!(eval.eval_cache_dir, None);
        }
        other => panic!("expected Command::Eval, got {other:?}"),
    }
}

#[test]
fn eval_with_cache_dir_parses_path() {
    let args = parse_eval_args(&[
        "mantle",
        "eval",
        "entry.ncl",
        "--eval-cache-dir",
        "/tmp/mantle-eval-cache",
    ])
    .expect("eval with --eval-cache-dir must parse");
    match args.command {
        Command::Eval(eval) => {
            assert_eq!(eval.file, PathBuf::from("entry.ncl"));
            assert_eq!(eval.eval_cache_dir, Some(PathBuf::from("/tmp/mantle-eval-cache")));
        }
        other => panic!("expected Command::Eval, got {other:?}"),
    }
}

#[test]
fn eval_cache_dir_conflicts_with_budget_policy_in_cli_parser() {
    let err = parse_eval_args(&[
        "mantle",
        "eval",
        "entry.ncl",
        "--eval-cache-dir",
        "/tmp/mantle-eval-cache",
        "--budget-policy",
        "policy.json",
        "--budget-report",
        "report.json",
    ])
    .expect_err("--eval-cache-dir and --budget-policy must conflict at CLI parse time");
    assert!(err.to_string().contains("--eval-cache-dir"));
}

#[test]
fn eval_daemon_serve_parses_defaults_and_overrides() {
    let default_args =
        parse_eval_args(&["mantle", "eval-daemon", "serve"]).expect("eval-daemon serve defaults must parse");
    match default_args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                assert_eq!(serve.max_sessions, eval_daemon_cmd::DEFAULT_MAX_SESSIONS);
                assert_eq!(serve.max_sessions, 256);
                assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
            }
            other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }

    let max_args = parse_eval_args(&["mantle", "eval-daemon", "serve", "--max-sessions", "1024"])
        .expect("eval-daemon serve max sessions must parse");
    match max_args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                assert_eq!(serve.max_sessions, eval_daemon_cmd::MAX_MAX_SESSIONS);
                assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
            }
            other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }

    let args = parse_eval_args(&[
        "mantle",
        "eval-daemon",
        "serve",
        "--listen",
        "127.0.0.1:41234",
        "--max-requests",
        "10",
        "--max-sessions",
        "64",
        "--json",
    ])
    .expect("eval-daemon serve must parse");
    assert!(args.json);
    match args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                assert_eq!(serve.listen, "127.0.0.1:41234".parse().expect("addr"));
                assert!(!serve.allow_non_loopback);
                assert_eq!(serve.max_requests, Some(10));
                assert_eq!(serve.max_sessions, 64);
                assert!(serve.prewarm.is_empty());
                assert_eq!(serve.prewarm_attr, None);
            }
            other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }
}

#[test]
fn eval_daemon_serve_parses_prewarm_and_prewarm_attr() {
    let args = parse_eval_args(&[
        "mantle",
        "eval-daemon",
        "serve",
        "--listen",
        "127.0.0.1:41234",
        "--max-sessions",
        "16",
        "--prewarm",
        "hosts/a.ncl",
        "--prewarm",
        "hosts/b.ncl",
        "--prewarm-attr",
        "packages.default",
    ])
    .expect("eval-daemon serve with --prewarm must parse");
    match args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                assert_eq!(serve.prewarm, vec![PathBuf::from("hosts/a.ncl"), PathBuf::from("hosts/b.ncl")]);
                assert_eq!(serve.prewarm_attr.as_deref(), Some("packages.default"));
                assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
            }
            other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }
}

#[test]
fn eval_daemon_query_parses_server_file_attr_and_format() {
    let args = parse_eval_args(&[
        "mantle",
        "eval-daemon",
        "query",
        "--server",
        "127.0.0.1:41234",
        "--attr",
        "packages.hello",
        "--format",
        "json",
        "entry.ncl",
    ])
    .expect("eval-daemon query must parse");
    match args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Query(query) => {
                assert_eq!(query.server, "127.0.0.1:41234".parse().expect("addr"));
                assert_eq!(query.file, PathBuf::from("entry.ncl"));
                assert_eq!(query.attr.as_deref(), Some("packages.hello"));
                assert_eq!(query.format, eval_daemon_cmd::EvalDaemonQueryFormat::Json);
            }
            other => panic!("expected EvalDaemonAction::Query, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }
}

#[test]
fn eval_daemon_ping_parses_server() {
    let args = parse_eval_args(&["mantle", "eval-daemon", "ping", "--server", "127.0.0.1:41234"])
        .expect("eval-daemon ping must parse");
    match args.command {
        Command::EvalDaemon(daemon_args) => match daemon_args.action {
            eval_daemon_cmd::EvalDaemonAction::Ping { server } => {
                assert_eq!(server, "127.0.0.1:41234".parse().expect("addr"));
            }
            other => panic!("expected EvalDaemonAction::Ping, got {other:?}"),
        },
        other => panic!("expected Command::EvalDaemon, got {other:?}"),
    }
}

#[test]
fn shell_and_develop_parse_from_devenv_auto_and_direnv_install() {
    for subcmd in ["shell", "develop"] {
        let devenv_args = parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--print-env", "sh"])
            .expect("from-devenv must parse");
        match devenv_args.command {
            Command::Shell(shell) => {
                assert_eq!(shell.from_devenv, Some(PathBuf::from(".")));
                assert!(!shell.auto);
                assert_eq!(shell.direnv_install, None);
            }
            Command::Develop(develop) => {
                assert_eq!(develop.from_devenv, Some(PathBuf::from(".")));
                assert!(!develop.auto);
                assert_eq!(develop.direnv_install, None);
            }
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        let install_default =
            parse_eval_args(&["mantle", subcmd, "--direnv-install"]).expect("bare --direnv-install must parse");
        match install_default.command {
            Command::Shell(shell) => assert_eq!(shell.direnv_install, Some(None)),
            Command::Develop(develop) => assert_eq!(develop.direnv_install, Some(None)),
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        let install_explicit = parse_eval_args(&["mantle", subcmd, "--direnv-install", "/tmp/mantle-direnv.sh"])
            .expect("--direnv-install with explicit path must parse");
        match install_explicit.command {
            Command::Shell(shell) => {
                assert_eq!(shell.direnv_install, Some(Some(PathBuf::from("/tmp/mantle-direnv.sh"))))
            }
            Command::Develop(develop) => {
                assert_eq!(develop.direnv_install, Some(Some(PathBuf::from("/tmp/mantle-direnv.sh"))));
            }
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        let auto_args = parse_eval_args(&["mantle", subcmd, "--auto"]).expect("--auto must parse");
        match auto_args.command {
            Command::Shell(shell) => assert!(shell.auto),
            Command::Develop(develop) => assert!(develop.auto),
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        let cmd_args = parse_eval_args(&["mantle", subcmd, "-c", "/bin/sh", "-c", "echo hi", "--flag"])
            .expect("-c with trailing hyphenated args must parse");
        match cmd_args.command {
            Command::Shell(shell) => {
                assert_eq!(shell.command, vec![
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from("echo hi"),
                    OsString::from("--flag"),
                ]);
            }
            Command::Develop(develop) => {
                assert_eq!(develop.command, vec![
                    OsString::from("/bin/sh"),
                    OsString::from("-c"),
                    OsString::from("echo hi"),
                    OsString::from("--flag"),
                ]);
            }
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        // Mutual exclusion between --from-devenv and other --from-* flags.
        assert!(parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-flake-lock", "a.json"]).is_err());
        assert!(parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-nix-dev-env", "a.json"]).is_err());
        assert!(parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-foreign-drv", "a.json"]).is_err());

        // Ad-hoc `-p` / `--packages` zero-Nix shell parsing.
        let adhoc_short = parse_eval_args(&["mantle", subcmd, "-p", "ripgrep", "jq", "-c", "rg", "--version"])
            .expect("-p with multiple packages and -c must parse");
        match adhoc_short.command {
            Command::Shell(shell) => {
                assert_eq!(shell.packages, vec!["ripgrep".to_string(), "jq".to_string()]);
                assert_eq!(shell.command, vec![OsString::from("rg"), OsString::from("--version")]);
            }
            Command::Develop(develop) => {
                assert_eq!(develop.packages, vec!["ripgrep".to_string(), "jq".to_string()]);
                assert_eq!(develop.command, vec![OsString::from("rg"), OsString::from("--version")]);
            }
            other => panic!("expected Shell or Develop, got {other:?}"),
        }

        let adhoc_long =
            parse_eval_args(&["mantle", subcmd, "--packages", "nixpkgs#jq", "fd"]).expect("--packages must parse");
        match adhoc_long.command {
            Command::Shell(shell) => assert_eq!(shell.packages, vec!["nixpkgs#jq".to_string(), "fd".to_string()]),
            Command::Develop(develop) => {
                assert_eq!(develop.packages, vec!["nixpkgs#jq".to_string(), "fd".to_string()]);
            }
            other => panic!("expected Shell or Develop, got {other:?}"),
        }
    }
}

#[test]
fn run_parses_adhoc_nixpkgs_and_trailing_args() {
    let parsed = parse_eval_args(&["mantle", "run", "nixpkgs#jq", "--", "-n", "1 + 1"])
        .expect("mantle run nixpkgs#jq -- -n '1 + 1' must parse");
    match parsed.command {
        Command::Run { name, run_args, .. } => {
            assert_eq!(name.as_deref(), Some("nixpkgs#jq"));
            assert_eq!(run_args, vec!["-n".to_string(), "1 + 1".to_string()]);
        }
        other => panic!("expected Command::Run, got {other:?}"),
    }

    let bare = parse_eval_args(&["mantle", "run", "jq", "--", "--version"]).expect("bare run must parse");
    match bare.command {
        Command::Run { name, run_args, .. } => {
            assert_eq!(name.as_deref(), Some("jq"));
            assert_eq!(run_args, vec!["--version".to_string()]);
        }
        other => panic!("expected Command::Run, got {other:?}"),
    }
}

#[test]
fn compat_subcommands_parse_verbatim_including_help_and_version() {
    let devenv_help =
        parse_eval_args(&["mantle", "compat", "devenv", "--help"]).expect("compat devenv --help must pass through");
    match devenv_help.command {
        Command::Compat {
            command: CompatCommand::Devenv { args },
        } => assert_eq!(args, vec![OsString::from("--help")]),
        other => panic!("expected CompatCommand::Devenv, got {other:?}"),
    }

    let devenv_ver = parse_eval_args(&["mantle", "compat", "devenv", "--version"])
        .expect("compat devenv --version must pass through");
    match devenv_ver.command {
        Command::Compat {
            command: CompatCommand::Devenv { args },
        } => assert_eq!(args, vec![OsString::from("--version")]),
        other => panic!("expected CompatCommand::Devenv, got {other:?}"),
    }

    let devenv_json = parse_eval_args(&["mantle", "compat", "devenv", "print-dev-env", "--json"])
        .expect("compat devenv print-dev-env --json must pass through");
    match devenv_json.command {
        Command::Compat {
            command: CompatCommand::Devenv { args },
        } => assert_eq!(args, vec![OsString::from("print-dev-env"), OsString::from("--json")]),
        other => panic!("expected CompatCommand::Devenv, got {other:?}"),
    }

    let nix_ver =
        parse_eval_args(&["mantle", "compat", "nix", "--version"]).expect("compat nix --version must pass through");
    match nix_ver.command {
        Command::Compat {
            command: CompatCommand::Nix { args },
        } => assert_eq!(args, vec![OsString::from("--version")]),
        other => panic!("expected CompatCommand::Nix, got {other:?}"),
    }

    let nix_print_json = parse_eval_args(&["mantle", "compat", "nix", "print-dev-env", "--json"])
        .expect("compat nix print-dev-env --json must pass through");
    match nix_print_json.command {
        Command::Compat {
            command: CompatCommand::Nix { args },
        } => assert_eq!(args, vec![OsString::from("print-dev-env"), OsString::from("--json")]),
        other => panic!("expected CompatCommand::Nix, got {other:?}"),
    }

    let nix_shell = parse_eval_args(&[
        "mantle",
        "compat",
        "nix-shell",
        "-p",
        "ripgrep",
        "jq",
        "--pure",
        "--run",
        "rg --version",
    ])
    .expect("compat nix-shell -p must parse");
    match nix_shell.command {
        Command::Compat {
            command: CompatCommand::NixShell { args },
        } => assert_eq!(args, vec![
            OsString::from("-p"),
            OsString::from("ripgrep"),
            OsString::from("jq"),
            OsString::from("--pure"),
            OsString::from("--run"),
            OsString::from("rg --version"),
        ]),
        other => panic!("expected CompatCommand::NixShell, got {other:?}"),
    }

    let install_default = parse_eval_args(&["mantle", "compat", "install"]).expect("compat install must parse");
    match install_default.command {
        Command::Compat {
            command: CompatCommand::Install { bin_dir, force, .. },
        } => {
            assert_eq!(bin_dir, None);
            assert!(!force);
        }
        other => panic!("expected CompatCommand::Install, got {other:?}"),
    }

    let install_custom = parse_eval_args(&["mantle", "compat", "install", "--bin-dir", "/tmp/shims", "--force"])
        .expect("compat install with flags must parse");
    match install_custom.command {
        Command::Compat {
            command: CompatCommand::Install { bin_dir, force, .. },
        } => {
            assert_eq!(bin_dir, Some(PathBuf::from("/tmp/shims")));
            assert!(force);
        }
        other => panic!("expected CompatCommand::Install, got {other:?}"),
    }
}

#[test]
fn direnv_export_and_hook_subcommands_parse() {
    let default_export = parse_eval_args(&["mantle", "direnv", "export"]).expect("direnv export must parse");
    match default_export.command {
        Command::Direnv {
            command:
                DirenvCommand::Export {
                    format,
                    selector,
                    from_flake_lock,
                    from_devenv,
                    no_cache,
                    extra_args,
                },
        } => {
            assert_eq!(format, "sh");
            assert_eq!(selector, None);
            assert_eq!(from_flake_lock, None);
            assert_eq!(from_devenv, None);
            assert!(!no_cache);
            assert!(extra_args.is_empty());
        }
        other => panic!("expected DirenvCommand::Export, got {other:?}"),
    }

    let full_export = parse_eval_args(&[
        "mantle",
        "--nix-compat",
        "direnv",
        "export",
        "--format",
        "json",
        "--selector",
        "dev",
        "--from-flake-lock",
        ".mantle/devshell-lock/dev.json",
        "--no-cache",
    ])
    .expect("direnv export with flags must parse");
    assert!(full_export.nix_compat);
    match full_export.command {
        Command::Direnv {
            command:
                DirenvCommand::Export {
                    format,
                    selector,
                    from_flake_lock,
                    from_devenv,
                    no_cache,
                    extra_args,
                },
        } => {
            assert_eq!(format, "json");
            assert_eq!(selector.as_deref(), Some("dev"));
            assert_eq!(from_flake_lock, Some(PathBuf::from(".mantle/devshell-lock/dev.json")));
            assert_eq!(from_devenv, None);
            assert!(no_cache);
            assert!(extra_args.is_empty());
        }
        other => panic!("expected DirenvCommand::Export, got {other:?}"),
    }

    let devenv_export = parse_eval_args(&["mantle", "direnv", "export", "--format", "sh", "--from-devenv", "."])
        .expect("direnv export --from-devenv . must parse");
    match devenv_export.command {
        Command::Direnv {
            command: DirenvCommand::Export { from_devenv, .. },
        } => assert_eq!(from_devenv, Some(PathBuf::from("."))),
        other => panic!("expected DirenvCommand::Export, got {other:?}"),
    }

    for shell in ["nu", "zsh", "fish", "bash", "sh"] {
        let hook = parse_eval_args(&["mantle", "direnv", "hook", shell]).expect("direnv hook must parse");
        match hook.command {
            Command::Direnv {
                command: DirenvCommand::Hook { shell: parsed_shell },
            } => assert_eq!(parsed_shell, shell),
            other => panic!("expected DirenvCommand::Hook, got {other:?}"),
        }
    }
}

#[test]
fn store_serve_grpc_subcommand_parses_defaults_and_flags() {
    let default_grpc =
        parse_eval_args(&["mantle", "store", "serve-grpc"]).expect("store serve-grpc defaults must parse");
    match default_grpc.command {
        Command::Store {
            action:
                StoreAction::ServeGrpc {
                    bind,
                    host_store,
                    substituters,
                    trusted_public_keys,
                    trusted,
                    build_logs_dir,
                    emit_systemd_user,
                    quorum_threshold,
                    quorum_peers,
                    offload_mode,
                    peer_timeout_secs,
                },
        } => {
            assert_eq!(bind, "127.0.0.1:50051".parse::<SocketAddr>().unwrap());
            assert_eq!(host_store, None);
            assert!(substituters.is_empty());
            assert!(trusted_public_keys.is_empty());
            assert!(!trusted);
            assert_eq!(build_logs_dir, None);
            assert!(!emit_systemd_user);
            assert_eq!(quorum_threshold, 1);
            assert!(quorum_peers.is_empty());
            assert_eq!(offload_mode, MeshOffloadModeArg::LocalOnly);
            assert_eq!(peer_timeout_secs, 120);
        }
        other => panic!("expected StoreAction::ServeGrpc, got {other:?}"),
    }

    let full_grpc = parse_eval_args(&[
        "mantle",
        "store",
        "serve-grpc",
        "--bind",
        "0.0.0.0:50052",
        "--host-store",
        "/nix/store",
        "--substituter",
        "https://cache.nixos.org",
        "--substituter",
        "http://127.0.0.1:5000",
        "--trusted-public-key",
        "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        "--trusted",
        "--build-logs-dir",
        "/var/log/nix/drvs",
        "--emit-systemd-user",
        "--quorum-threshold",
        "2",
        "--quorum-peer",
        "grpc://10.0.0.2:50051",
        "--quorum-peer",
        "grpc://10.0.0.3:50051",
        "--offload-mode",
        "auto",
        "--peer-timeout-secs",
        "45",
    ])
    .expect("store serve-grpc with all flags must parse");
    match full_grpc.command {
        Command::Store {
            action:
                StoreAction::ServeGrpc {
                    bind,
                    host_store,
                    substituters,
                    trusted_public_keys,
                    trusted,
                    build_logs_dir,
                    emit_systemd_user,
                    quorum_threshold,
                    quorum_peers,
                    offload_mode,
                    peer_timeout_secs,
                },
        } => {
            assert_eq!(bind, "0.0.0.0:50052".parse::<SocketAddr>().unwrap());
            assert_eq!(host_store, Some(PathBuf::from("/nix/store")));
            assert_eq!(substituters, vec![
                "https://cache.nixos.org".to_string(),
                "http://127.0.0.1:5000".to_string(),
            ]);
            assert_eq!(trusted_public_keys, vec![
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
            ]);
            assert!(trusted);
            assert_eq!(build_logs_dir, Some(PathBuf::from("/var/log/nix/drvs")));
            assert!(emit_systemd_user);
            assert_eq!(quorum_threshold, 2);
            assert_eq!(quorum_peers, vec!["grpc://10.0.0.2:50051".to_string(), "grpc://10.0.0.3:50051".to_string(),]);
            assert_eq!(offload_mode, MeshOffloadModeArg::Auto);
            assert_eq!(peer_timeout_secs, 45);
        }
        other => panic!("expected StoreAction::ServeGrpc, got {other:?}"),
    }
}

#[test]
fn compat_nix_store_and_nix_prefetch_url_parse_verbatim() {
    let nix_store_query = parse_eval_args(&[
        "mantle",
        "compat",
        "nix-store",
        "--query",
        "--requisites",
        "/nix/store/00000000000000000000000000000000-hello",
    ])
    .expect("compat nix-store --query must parse");
    match nix_store_query.command {
        Command::Compat {
            command: CompatCommand::NixStore { args },
        } => assert_eq!(args, vec![
            OsString::from("--query"),
            OsString::from("--requisites"),
            OsString::from("/nix/store/00000000000000000000000000000000-hello"),
        ]),
        other => panic!("expected CompatCommand::NixStore, got {other:?}"),
    }

    let nix_store_help = parse_eval_args(&["mantle", "compat", "nix-store", "--help"])
        .expect("compat nix-store --help must pass through");
    match nix_store_help.command {
        Command::Compat {
            command: CompatCommand::NixStore { args },
        } => assert_eq!(args, vec![OsString::from("--help")]),
        other => panic!("expected CompatCommand::NixStore, got {other:?}"),
    }

    let prefetch = parse_eval_args(&[
        "mantle",
        "compat",
        "nix-prefetch-url",
        "--type",
        "sha256",
        "--unpack",
        "--print-path",
        "https://example.invalid/archive.tar.gz",
    ])
    .expect("compat nix-prefetch-url must parse");
    match prefetch.command {
        Command::Compat {
            command: CompatCommand::NixPrefetchUrl { args },
        } => assert_eq!(args, vec![
            OsString::from("--type"),
            OsString::from("sha256"),
            OsString::from("--unpack"),
            OsString::from("--print-path"),
            OsString::from("https://example.invalid/archive.tar.gz"),
        ]),
        other => panic!("expected CompatCommand::NixPrefetchUrl, got {other:?}"),
    }

    let prefetch_help = parse_eval_args(&["mantle", "compat", "nix-prefetch-url", "--help"])
        .expect("compat nix-prefetch-url --help must pass through");
    match prefetch_help.command {
        Command::Compat {
            command: CompatCommand::NixPrefetchUrl { args },
        } => assert_eq!(args, vec![OsString::from("--help")]),
        other => panic!("expected CompatCommand::NixPrefetchUrl, got {other:?}"),
    }
}

#[test]
fn nixpkgs_index_sync_parses_catalogs_and_attrs() {
    let minimal =
        parse_eval_args(&["mantle", "nixpkgs-index", "sync"]).expect("nixpkgs-index sync defaults must parse");
    match minimal.command {
        Command::NixpkgsIndex {
            command:
                NixpkgsIndexCommand::Sync {
                    system,
                    catalogs,
                    output,
                    offline,
                    attrs,
                },
        } => {
            assert_eq!(system, None);
            assert!(catalogs.is_empty());
            assert_eq!(output, None);
            assert!(!offline);
            assert!(attrs.is_empty());
        }
        other => panic!("expected NixpkgsIndexCommand::Sync, got {other:?}"),
    }

    let full = parse_eval_args(&[
        "mantle",
        "nixpkgs-index",
        "sync",
        "--system",
        "x86_64-linux",
        "--catalog",
        "/etc/onixos/packages.json",
        "--catalog",
        "/tmp/extra-catalog.json",
        "--output",
        "/tmp/index.json",
        "--offline",
        "ripgrep",
        "fastfetch",
        "cowsay",
    ])
    .expect("nixpkgs-index sync with all flags must parse");
    match full.command {
        Command::NixpkgsIndex {
            command:
                NixpkgsIndexCommand::Sync {
                    system,
                    catalogs,
                    output,
                    offline,
                    attrs,
                },
        } => {
            assert_eq!(system.as_deref(), Some("x86_64-linux"));
            assert_eq!(catalogs, vec![
                PathBuf::from("/etc/onixos/packages.json"),
                PathBuf::from("/tmp/extra-catalog.json"),
            ]);
            assert_eq!(output, Some(PathBuf::from("/tmp/index.json")));
            assert!(offline);
            assert_eq!(attrs, vec!["ripgrep".to_string(), "fastfetch".to_string(), "cowsay".to_string()]);
        }
        other => panic!("expected NixpkgsIndexCommand::Sync, got {other:?}"),
    }
}

#[test]
fn store_serve_nix_daemon_parses_defaults_and_flags() {
    let default_daemon =
        parse_eval_args(&["mantle", "store", "serve-nix-daemon"]).expect("store serve-nix-daemon defaults must parse");
    match default_daemon.command {
        Command::Store {
            action:
                StoreAction::ServeNixDaemon {
                    socket,
                    host_store,
                    substituters,
                    trusted_public_keys,
                    trusted,
                    build_logs_dir,
                    quorum_threshold,
                    quorum_peers,
                    offload_mode,
                    peer_timeout_secs,
                },
        } => {
            assert_eq!(socket, None);
            assert_eq!(host_store, None);
            assert!(substituters.is_empty());
            assert!(trusted_public_keys.is_empty());
            assert!(!trusted);
            assert_eq!(build_logs_dir, None);
            assert_eq!(quorum_threshold, 1);
            assert!(quorum_peers.is_empty());
            assert_eq!(offload_mode, MeshOffloadModeArg::LocalOnly);
            assert_eq!(peer_timeout_secs, 120);
        }
        other => panic!("expected StoreAction::ServeNixDaemon, got {other:?}"),
    }

    let full_daemon = parse_eval_args(&[
        "mantle",
        "store",
        "serve-nix-daemon",
        "--socket",
        "/run/user/1000/mantle-nix-daemon.sock",
        "--host-store",
        "/nix/store",
        "--substituter",
        "https://cache.nixos.org",
        "--trusted-public-key",
        "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        "--trusted",
        "--build-logs-dir",
        "/tmp/nix-logs",
        "--quorum-threshold",
        "2",
        "--quorum-peer",
        "grpc://10.0.0.2:50051",
        "--offload-mode",
        "always",
        "--peer-timeout-secs",
        "60",
    ])
    .expect("store serve-nix-daemon with flags must parse");
    match full_daemon.command {
        Command::Store {
            action:
                StoreAction::ServeNixDaemon {
                    socket,
                    host_store,
                    substituters,
                    trusted_public_keys,
                    trusted,
                    build_logs_dir,
                    quorum_threshold,
                    quorum_peers,
                    offload_mode,
                    peer_timeout_secs,
                },
        } => {
            assert_eq!(socket, Some(PathBuf::from("/run/user/1000/mantle-nix-daemon.sock")));
            assert_eq!(host_store, Some(PathBuf::from("/nix/store")));
            assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
            assert_eq!(trusted_public_keys, vec![
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
            ]);
            assert!(trusted);
            assert_eq!(build_logs_dir, Some(PathBuf::from("/tmp/nix-logs")));
            assert_eq!(quorum_threshold, 2);
            assert_eq!(quorum_peers, vec!["grpc://10.0.0.2:50051".to_string()]);
            assert_eq!(offload_mode, MeshOffloadModeArg::Always);
            assert_eq!(peer_timeout_secs, 60);
        }
        other => panic!("expected StoreAction::ServeNixDaemon, got {other:?}"),
    }
}

#[test]
fn leapfrog_cli_subcommands_parse_and_command_debug_assert_passes() {
    use clap::CommandFactory;
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| Args::command().debug_assert())
        .expect("spawn debug_assert thread")
        .join()
        .expect("Args::command().debug_assert() must pass");

    // 1. store lazy-mount
    let lazy_mount = parse_eval_args(&[
        "mantle",
        "store",
        "lazy-mount",
        "--mountpoint",
        "/tmp/lazy-nix-store",
        "--substituter",
        "https://cache.nixos.org",
        "--trusted-public-key",
        "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        "--threads",
        "8",
        "--prefetch-background",
        "/nix/store/00000000000000000000000000000000-hello",
    ])
    .expect("store lazy-mount must parse");
    match lazy_mount.command {
        Command::Store {
            action:
                StoreAction::LazyMount {
                    mountpoint,
                    substituters,
                    trusted_public_keys,
                    threads,
                    prefetch_background,
                    store_paths,
                },
        } => {
            assert_eq!(mountpoint, PathBuf::from("/tmp/lazy-nix-store"));
            assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
            assert_eq!(trusted_public_keys, vec![
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
            ]);
            assert_eq!(threads, 8);
            assert!(prefetch_background);
            assert_eq!(store_paths, vec!["/nix/store/00000000000000000000000000000000-hello".to_string()]);
        }
        other => panic!("expected StoreAction::LazyMount, got {other:?}"),
    }

    // 2. rust-cache activate
    let activate = parse_eval_args(&[
        "mantle",
        "rust-cache",
        "activate",
        "--format",
        "fish",
        "--peer",
        "http://100.64.0.10:7780",
        "--peer",
        "http://100.64.0.11:7780",
        "--no-early-cutoff",
        "--no-canonical-elf",
        "--quorum-peers",
        "2",
    ])
    .expect("rust-cache activate must parse");
    match activate.command {
        Command::RustCache { action } => match *action {
            RustCacheAction::Activate {
                format,
                peers,
                no_early_cutoff,
                no_canonical_elf,
                quorum_peers,
            } => {
                assert_eq!(format, "fish");
                assert_eq!(peers, vec![
                    "http://100.64.0.10:7780".to_string(),
                    "http://100.64.0.11:7780".to_string(),
                ]);
                assert!(no_early_cutoff);
                assert!(no_canonical_elf);
                assert_eq!(quorum_peers, 2);
            }
            other => panic!("expected RustCacheAction::Activate, got {other:?}"),
        },
        other => panic!("expected Command::RustCache, got {other:?}"),
    }

    // 3. rust-cache fleet-status
    let fleet_status = parse_eval_args(&[
        "mantle",
        "--json",
        "rust-cache",
        "fleet-status",
        "--peer",
        "http://100.64.0.10:7780",
    ])
    .expect("rust-cache fleet-status must parse");
    assert!(fleet_status.json);
    match fleet_status.command {
        Command::RustCache { action } => match *action {
            RustCacheAction::FleetStatus { peers } => {
                assert_eq!(peers, vec!["http://100.64.0.10:7780".to_string()]);
            }
            other => panic!("expected RustCacheAction::FleetStatus, got {other:?}"),
        },
        other => panic!("expected Command::RustCache, got {other:?}"),
    }
}

#[test]
fn store_lazy_hydrate_and_publish_user_store_parse_flags() {
    let lazy = parse_eval_args(&[
        "mantle",
        "store",
        "lazy-hydrate",
        "--substituter",
        "https://cache.nixos.org",
        "--trusted-public-key",
        "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        "--mount-plan",
        "/tmp/lazy-store",
        "--json",
        "/nix/store/00000000000000000000000000000000-hello",
        "/nix/store/11111111111111111111111111111111-world",
    ])
    .expect("store lazy-hydrate must parse");
    assert!(lazy.json);
    match lazy.command {
        Command::Store {
            action:
                StoreAction::LazyHydrate {
                    substituters,
                    trusted_public_keys,
                    mount_plan,
                    store_paths,
                },
        } => {
            assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
            assert_eq!(trusted_public_keys, vec![
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
            ]);
            assert_eq!(mount_plan, Some(PathBuf::from("/tmp/lazy-store")));
            assert_eq!(store_paths, vec![
                "/nix/store/00000000000000000000000000000000-hello".to_string(),
                "/nix/store/11111111111111111111111111111111-world".to_string(),
            ]);
        }
        other => panic!("expected StoreAction::LazyHydrate, got {other:?}"),
    }

    let publish = parse_eval_args(&[
        "mantle",
        "store",
        "publish-user-store",
        "--cache-dir",
        "/tmp/lan-cache",
        "--signing-key",
        "/tmp/cache.sec",
        "/nix/store/00000000000000000000000000000000-hello",
    ])
    .expect("store publish-user-store must parse");
    match publish.command {
        Command::Store {
            action:
                StoreAction::PublishUserStore {
                    cache_dir,
                    signing_key,
                    paths,
                },
        } => {
            assert_eq!(cache_dir, PathBuf::from("/tmp/lan-cache"));
            assert_eq!(signing_key, Some(PathBuf::from("/tmp/cache.sec")));
            assert_eq!(paths, vec!["/nix/store/00000000000000000000000000000000-hello".to_string()]);
        }
        other => panic!("expected StoreAction::PublishUserStore, got {other:?}"),
    }
}

#[test]
fn store_add_path_and_adopt_parse_flags() {
    let add_path = parse_eval_args(&[
        "mantle",
        "store",
        "add-path",
        "--name",
        "source-tree",
        "/tmp/src",
        "--export",
        "--assert-static-elf64",
        "--verify-elf-arch",
        "x86_64",
        "--stamp-provenance",
        "--json",
    ])
    .expect("store add-path must parse");
    assert!(add_path.json);
    match add_path.command {
        Command::Store {
            action:
                StoreAction::AddPath {
                    name,
                    export,
                    assert_static_elf64,
                    verify_elf_arch,
                    stamp_provenance,
                    path,
                },
        } => {
            assert_eq!(name.as_deref(), Some("source-tree"));
            assert!(export);
            assert!(assert_static_elf64);
            assert_eq!(verify_elf_arch, Some(crunch_store::Elf64TargetArch::X86_64));
            assert!(stamp_provenance);
            assert_eq!(path, PathBuf::from("/tmp/src"));
        }
        other => panic!("expected StoreAction::AddPath, got {other:?}"),
    }

    let adopt = parse_eval_args(&[
        "mantle",
        "store",
        "adopt",
        "/nix/store/00000000000000000000000000000000-a",
        "/nix/store/11111111111111111111111111111111-b",
        "--json",
    ])
    .expect("store adopt must parse");
    assert!(adopt.json);
    match adopt.command {
        Command::Store {
            action:
                StoreAction::Adopt {
                    zero_copy,
                    closure,
                    paths_file,
                    paths,
                },
        } => {
            assert!(!zero_copy);
            assert!(!closure);
            assert!(paths_file.is_none());
            assert_eq!(paths, vec![
                "/nix/store/00000000000000000000000000000000-a".to_string(),
                "/nix/store/11111111111111111111111111111111-b".to_string(),
            ]);
        }
        other => panic!("expected StoreAction::Adopt, got {other:?}"),
    }

    let adopt_zero_copy = parse_eval_args(&[
        "mantle",
        "store",
        "adopt-local",
        "--zero-copy",
        "--closure",
        "--paths-file",
        "/tmp/adopt-paths.txt",
        "/mantle/store/00000000000000000000000000000000-root",
        "--json",
    ])
    .expect("store adopt-local --zero-copy --closure must parse");
    assert!(adopt_zero_copy.json);
    match adopt_zero_copy.command {
        Command::Store {
            action:
                StoreAction::Adopt {
                    zero_copy,
                    closure,
                    paths_file,
                    paths,
                },
        } => {
            assert!(zero_copy);
            assert!(closure);
            assert_eq!(paths_file, Some(PathBuf::from("/tmp/adopt-paths.txt")));
            assert_eq!(paths, vec!["/mantle/store/00000000000000000000000000000000-root".to_string()]);
        }
        other => panic!("expected StoreAction::Adopt, got {other:?}"),
    }

    let relocate = parse_eval_args(&[
        "mantle",
        "store",
        "relocate",
        "/nix/store/0000000000000000000000000000000a-demo",
        "--dest-store",
        "/mantle/store",
        "--stamp-hw-kind",
        "tpm2",
        "--preserve-basename",
        "--state-dir",
        "/tmp/mantle-state",
        "--json",
    ])
    .expect("store relocate must parse");
    assert!(relocate.json);
    assert_eq!(relocate.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
    match relocate.command {
        Command::Store {
            action:
                StoreAction::Relocate {
                    source_path,
                    dest_store,
                    stamp_hw_kind,
                    preserve_basename,
                    ..
                },
        } => {
            assert_eq!(source_path, PathBuf::from("/nix/store/0000000000000000000000000000000a-demo"));
            assert_eq!(dest_store, PathBuf::from("/mantle/store"));
            assert_eq!(stamp_hw_kind.as_deref(), Some("tpm2"));
            assert!(preserve_basename);
        }
        other => panic!("expected StoreAction::Relocate, got {other:?}"),
    }

    let relocate_alias = parse_eval_args(&[
        "mantle",
        "store",
        "relocate-closure",
        "/nix/store/0000000000000000000000000000000a-demo",
    ])
    .expect("store relocate-closure alias must parse");
    assert!(matches!(relocate_alias.command, Command::Store {
        action: StoreAction::Relocate { .. }
    }));

    let graduate = parse_eval_args(&[
        "mantle",
        "store",
        "graduate-closure",
        "/nix/store/0000000000000000000000000000000a-demo",
        "--dest-store",
        "/mantle/store",
        "--stamp-hw-kind",
        "tpm2",
        "--allowlist-out",
        "/tmp/trusted-digests.txt",
        "--jobs",
        "4",
        "--verify-zero-source-refs",
        "--state-dir",
        "/tmp/mantle-state",
        "--json",
    ])
    .expect("store graduate-closure must parse");
    assert!(graduate.json);
    assert_eq!(graduate.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
    match graduate.command {
        Command::Store {
            action:
                StoreAction::GraduateClosure {
                    root_paths,
                    dest_store,
                    stamp_hw_kind,
                    allowlist_out,
                    jobs,
                    verify_zero_source_refs,
                    ..
                },
        } => {
            assert_eq!(root_paths, vec![PathBuf::from("/nix/store/0000000000000000000000000000000a-demo")]);
            assert_eq!(dest_store, PathBuf::from("/mantle/store"));
            assert_eq!(stamp_hw_kind.as_deref(), Some("tpm2"));
            assert_eq!(allowlist_out, Some(PathBuf::from("/tmp/trusted-digests.txt")));
            assert_eq!(jobs, Some(4));
            assert!(verify_zero_source_refs);
        }
        other => panic!("expected StoreAction::GraduateClosure, got {other:?}"),
    }

    let verify_tcb = parse_eval_args(&[
        "mantle",
        "store",
        "verify-tcb",
        "--ca-dir",
        "/tmp/fleet-tcb",
        "--expected-manifest-blake3",
        "1111111111111111111111111111111111111111111111111111111111111111",
        "--emit-rising-tide-receipt",
        "/tmp/tcb-receipt.json",
        "--provenance-class",
        "fresh_physical_host",
        "--host",
        "leviathan",
        "--repo-rev",
        "a5acc317f",
        "--json",
    ])
    .expect("store verify-tcb must parse");
    assert!(verify_tcb.json);
    match verify_tcb.command {
        Command::Store {
            action:
                StoreAction::VerifyTcb {
                    ca_dir,
                    expected_manifest_blake3,
                    emit_rising_tide_receipt,
                    provenance_class,
                    host,
                    repo_rev,
                },
        } => {
            assert_eq!(ca_dir, PathBuf::from("/tmp/fleet-tcb"));
            assert_eq!(
                expected_manifest_blake3.as_deref(),
                Some("1111111111111111111111111111111111111111111111111111111111111111")
            );
            assert_eq!(emit_rising_tide_receipt, Some(PathBuf::from("/tmp/tcb-receipt.json")));
            assert_eq!(provenance_class.as_deref(), Some("fresh_physical_host"));
            assert_eq!(host.as_deref(), Some("leviathan"));
            assert_eq!(repo_rev.as_deref(), Some("a5acc317f"));
        }
        other => panic!("expected StoreAction::VerifyTcb, got {other:?}"),
    }

    let verify_guest = parse_eval_args(&[
        "mantle",
        "store",
        "verify-guest-image",
        "--manifest",
        "/tmp/guest-manifest.json",
        "--emit-rising-tide-receipt",
        "/tmp/guest-receipt.json",
        "--json",
    ])
    .expect("store verify-guest-image must parse");
    assert!(verify_guest.json);
    match verify_guest.command {
        Command::Store {
            action:
                StoreAction::VerifyGuestImage {
                    manifest,
                    store_root,
                    emit_rising_tide_receipt,
                    provenance_class,
                    host,
                    repo_rev,
                },
        } => {
            assert_eq!(manifest, PathBuf::from("/tmp/guest-manifest.json"));
            assert!(store_root.is_none());
            assert_eq!(emit_rising_tide_receipt, Some(PathBuf::from("/tmp/guest-receipt.json")));
            assert!(provenance_class.is_none());
            assert!(host.is_none());
            assert!(repo_rev.is_none());
        }
        other => panic!("expected StoreAction::VerifyGuestImage, got {other:?}"),
    }
}

#[test]
fn nix_index_subcommands_parse_locate_build_sync_and_hook() {
    let locate =
        parse_eval_args(&["mantle", "nix-index", "locate", "--json", "--", "rg"]).expect("nix-index locate must parse");
    assert!(locate.json);
    match locate.command {
        Command::NixIndex {
            command: NixIndexCommand::Locate { system, index, binary },
        } => {
            assert_eq!(system, None);
            assert_eq!(index, None);
            assert_eq!(binary, "rg");
        }
        other => panic!("expected NixIndexCommand::Locate, got {other:?}"),
    }

    let build = parse_eval_args(&[
        "mantle",
        "nix-index",
        "build",
        "--store-dir",
        "/nix/store",
        "--store-dir",
        "/tmp/user-store",
        "--catalog",
        "/etc/onixos/packages.json",
        "--output",
        "/tmp/nix-index.json",
    ])
    .expect("nix-index build must parse");
    match build.command {
        Command::NixIndex {
            command:
                NixIndexCommand::Build {
                    store_dir,
                    catalog,
                    output,
                    system,
                },
        } => {
            assert_eq!(store_dir, vec![PathBuf::from("/nix/store"), PathBuf::from("/tmp/user-store")]);
            assert_eq!(catalog, vec![PathBuf::from("/etc/onixos/packages.json")]);
            assert_eq!(output, Some(PathBuf::from("/tmp/nix-index.json")));
            assert_eq!(system, None);
        }
        other => panic!("expected NixIndexCommand::Build, got {other:?}"),
    }

    let sync = parse_eval_args(&[
        "mantle",
        "nix-index",
        "sync",
        "--url",
        "file:///tmp/index-x86_64-linux",
        "--output",
        "/tmp/synced.json",
    ])
    .expect("nix-index sync must parse");
    match sync.command {
        Command::NixIndex {
            command: NixIndexCommand::Sync { url, output, system },
        } => {
            assert_eq!(url.as_deref(), Some("file:///tmp/index-x86_64-linux"));
            assert_eq!(output, Some(PathBuf::from("/tmp/synced.json")));
            assert_eq!(system, None);
        }
        other => panic!("expected NixIndexCommand::Sync, got {other:?}"),
    }

    for shell in ["bash", "zsh", "fish"] {
        let hook = parse_eval_args(&["mantle", "nix-index", "hook", shell]).expect("nix-index hook must parse");
        match hook.command {
            Command::NixIndex {
                command: NixIndexCommand::Hook { shell: parsed_shell },
            } => assert_eq!(parsed_shell, shell),
            other => panic!("expected NixIndexCommand::Hook, got {other:?}"),
        }
    }
}

#[test]
fn migrate_flake_and_build_fix_hashes_parse_cleanly() {
    let migrate_default = parse_eval_args(&["mantle", "migrate-flake"]).expect("migrate-flake defaults must parse");
    match migrate_default.command {
        Command::MigrateFlake {
            output, name, force, ..
        } => {
            assert_eq!(output, None);
            assert_eq!(name, None);
            assert!(!force);
        }
        other => panic!("expected Command::MigrateFlake, got {other:?}"),
    }

    let migrate_full = parse_eval_args(&[
        "mantle",
        "migrate-flake",
        "--output",
        "custom.ncl",
        "--name",
        "dev",
        "--force",
    ])
    .expect("migrate-flake with flags must parse");
    match migrate_full.command {
        Command::MigrateFlake {
            output, name, force, ..
        } => {
            assert_eq!(output, Some(PathBuf::from("custom.ncl")));
            assert_eq!(name.as_deref(), Some("dev"));
            assert!(force);
        }
        other => panic!("expected Command::MigrateFlake, got {other:?}"),
    }

    let build_fix =
        parse_eval_args(&["mantle", "build", "pkg.ncl", "--fix-hashes"]).expect("build --fix-hashes must parse");
    match build_fix.command {
        Command::Build { opts, .. } => {
            assert_eq!(opts.file, Some(PathBuf::from("pkg.ncl")));
            assert!(!opts.fix);
            assert!(opts.fix_hashes);
        }
        other => panic!("expected Command::Build, got {other:?}"),
    }

    assert!(
        parse_eval_args(&["mantle", "build", "pkg.ncl", "--fix-hashes", "--watch"]).is_err(),
        "build --fix-hashes must conflict with --watch"
    );
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| Args::command().debug_assert())
        .expect("spawn debug_assert thread")
        .join()
        .expect("Args::command().debug_assert() must pass without flag conflicts");
}

#[test]
fn fzak_tier1_store_subcommands_parse_and_debug_assert() {
    let omnibin = parse_eval_args(&[
        "mantle",
        "store",
        "omnibin-mount",
        "--mountpoint",
        "/tmp/omnibin",
        "--index",
        "/tmp/index.json",
        "--mantle-bin",
        "/usr/local/bin/mantle",
        "--store-prefix",
        "/nix/store",
        "--threads",
        "2",
    ])
    .expect("store omnibin-mount must parse");
    match omnibin.command {
        Command::Store {
            action:
                StoreAction::OmnibinMount {
                    mountpoint,
                    index,
                    mantle_bin,
                    store_prefix,
                    threads,
                },
        } => {
            assert_eq!(mountpoint, PathBuf::from("/tmp/omnibin"));
            assert_eq!(index, Some(PathBuf::from("/tmp/index.json")));
            assert_eq!(mantle_bin, Some(PathBuf::from("/usr/local/bin/mantle")));
            assert_eq!(store_prefix, "/nix/store");
            assert_eq!(threads, 2);
        }
        other => panic!("expected StoreAction::OmnibinMount, got {other:?}"),
    }

    let sandbox_hash = parse_eval_args(&[
        "mantle",
        "--json",
        "store",
        "sandbox-hash",
        "--sandbox-mode",
        "namespace",
        "--network-mode",
        "none",
        "--mount",
        "/nix/store",
    ])
    .expect("store sandbox-hash must parse");
    assert!(sandbox_hash.json);
    match sandbox_hash.command {
        Command::Store {
            action:
                StoreAction::SandboxHash {
                    sandbox_mode,
                    network_mode,
                    mounted_host_paths,
                },
        } => {
            assert_eq!(sandbox_mode, "namespace");
            assert_eq!(network_mode, "none");
            assert_eq!(mounted_host_paths, vec![PathBuf::from("/nix/store")]);
        }
        other => panic!("expected StoreAction::SandboxHash, got {other:?}"),
    }

    let shrinkwrap = parse_eval_args(&[
        "mantle",
        "store",
        "elf-shrinkwrap",
        "/bin/sh",
        "--store-prefix",
        "/nix/store",
        "--storeld",
    ])
    .expect("store elf-shrinkwrap must parse");
    match shrinkwrap.command {
        Command::Store {
            action:
                StoreAction::ElfShrinkwrap {
                    elf_path,
                    store_prefix,
                    storeld,
                },
        } => {
            assert_eq!(elf_path, PathBuf::from("/bin/sh"));
            assert_eq!(store_prefix, "/nix/store");
            assert!(storeld);
        }
        other => panic!("expected StoreAction::ElfShrinkwrap, got {other:?}"),
    }

    let stamp = parse_eval_args(&[
        "mantle",
        "store",
        "elf-stamp-provenance",
        "/tmp/app",
        "--payload",
        "{\"drv\":\"abc\"}",
    ])
    .expect("store elf-stamp-provenance must parse");
    match stamp.command {
        Command::Store {
            action:
                StoreAction::ElfStampProvenance {
                    elf_path,
                    payload,
                    payload_file,
                },
        } => {
            assert_eq!(elf_path, PathBuf::from("/tmp/app"));
            assert_eq!(payload.as_deref(), Some("{\"drv\":\"abc\"}"));
            assert!(payload_file.is_none());
        }
        other => panic!("expected StoreAction::ElfStampProvenance, got {other:?}"),
    }

    assert!(
        parse_eval_args(&[
            "mantle",
            "store",
            "elf-stamp-provenance",
            "/tmp/app",
            "--payload",
            "a",
            "--payload-file",
            "/tmp/p",
        ])
        .is_err(),
        "--payload and --payload-file must conflict"
    );

    let read_prov = parse_eval_args(&["mantle", "store", "elf-read-provenance", "/tmp/app"])
        .expect("store elf-read-provenance must parse");
    match read_prov.command {
        Command::Store {
            action: StoreAction::ElfReadProvenance { elf_path },
        } => {
            assert_eq!(elf_path, PathBuf::from("/tmp/app"));
        }
        other => panic!("expected StoreAction::ElfReadProvenance, got {other:?}"),
    }

    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| Args::command().debug_assert())
        .expect("spawn debug_assert thread")
        .join()
        .expect("Args::command().debug_assert() must pass");
}

#[test]
fn ux_100x_commands_parse_and_debug_assert() {
    assert!(parse_eval_args(&["mantle", "try", "rg", "--", "--version"]).is_ok());
    assert!(parse_eval_args(&["mantle", "x", "jq"]).is_ok());
    assert!(parse_eval_args(&["mantle", "search", "ripgrep", "--limit", "10"]).is_ok());
    assert!(parse_eval_args(&["mantle", "add", "jq", "ripgrep", "--init"]).is_ok());
    assert!(parse_eval_args(&["mantle", "rm", "jq"]).is_ok());
    assert!(parse_eval_args(&["mantle", "setup", "--apply", "--omnibin"]).is_ok());
    assert!(parse_eval_args(&["mantle", "status"]).is_ok());
    assert!(parse_eval_args(&["mantle", "tree", "/nix/store/demo", "--depth", "3"]).is_ok());
    assert!(parse_eval_args(&["mantle", "diff", "/nix/store/a", "/nix/store/b"]).is_ok());
    assert!(parse_eval_args(&["mantle", "mount", "omnibin", "--mountpoint", "/tmp/o"]).is_ok());
    assert!(parse_eval_args(&["mantle", "serve", "grpc", "--quorum-threshold", "2"]).is_ok());
    assert!(
        parse_eval_args(&[
            "mantle",
            "serve",
            "mesh",
            "--bind-port",
            "4433",
            "--fleet-config",
            "/etc/kiln/iroh-fleet.json",
        ])
        .is_ok()
    );
    assert!(parse_eval_args(&["mantle", "share", "./artifact.tar"]).is_ok());
    assert!(parse_eval_args(&["mantle", "pull", "blobdemo", "--out", "/tmp/out.tar"]).is_ok());
    assert!(
        parse_eval_args(&[
            "mantle",
            "pull",
            "blobdemo",
            "-o",
            "/tmp/out",
            "--range",
            "0:4096",
            "--repeats",
            "3",
        ])
        .is_ok()
    );
    assert!(parse_eval_args(&["mantle", "elf", "shrinkwrap", "/bin/sh", "--storeld"]).is_ok());
    assert!(
        parse_eval_args(&[
            "mantle",
            "elf",
            "make-relocatable",
            "--mode",
            "origin",
            "/tmp/app",
            "--json",
        ])
        .is_ok()
    );
    assert!(
        parse_eval_args(&[
            "mantle",
            "elf",
            "make-relocatable",
            "--mode",
            "prefix",
            "--dest-store",
            "/mantle/store",
            "--dir",
            "/tmp/entry",
            "--json",
        ])
        .is_ok()
    );
    assert!(
        parse_eval_args(&[
            "mantle",
            "elf",
            "storeld-emit",
            "--lib",
            "/mantle/store/a-foo/lib/libfoo.so",
            "--arch",
            "aarch64",
            "--origin-relative",
            "--out-asm",
            "/tmp/stubs.s",
            "--out-c-loader",
            "/tmp/loader.c",
            "--stamp-binary",
            "/tmp/app",
            "--json",
        ])
        .is_ok()
    );
    assert!(
        parse_eval_args(&[
            "mantle",
            "elf",
            "storeld-bench",
            "--libs",
            "2",
            "--symbols-per-lib",
            "8",
            "--json",
        ])
        .is_ok()
    );
    assert!(parse_eval_args(&["mantle", "completions", "fish"]).is_ok());
    assert!(parse_eval_args(&["mantle", "_complete", "subcommands", "se"]).is_ok());
    assert!(
        parse_eval_args(&[
            "mantle",
            "query",
            "rdeps(//..., //crates/crunch-store:crunch-store)",
            "--dot"
        ])
        .is_ok()
    );
    assert!(parse_eval_args(&["mantle", "ide", "rust-project", "--out", "/tmp/rust-project.json"]).is_ok());
    assert!(
        parse_eval_args(&[
            "mantle",
            "mount",
            "virtual",
            "--manifest",
            "/tmp/m.json",
            "--mountpoint",
            "/tmp/v"
        ])
        .is_ok()
    );
    assert!(
        parse_eval_args(&[
            "mantle",
            "mount",
            "bao-range",
            "--manifest",
            "/tmp/b.json",
            "--mountpoint",
            "/tmp/r"
        ])
        .is_ok()
    );
    assert!(parse_eval_args(&["mantle", "serve", "daemon", "--emit-systemd-user"]).is_ok());
    assert!(parse_eval_args(&["mantle", "elf", "abi", "/bin/sh"]).is_ok());
    assert!(parse_eval_args(&["mantle", "elf", "abi-diff", "/lib/a.so", "/lib/b.so"]).is_ok());
    assert!(parse_eval_args(&["mantle", "verify", "/bin/sh", "--min-quorum", "2"]).is_ok());
    assert!(parse_eval_args(&["mantle", "debug", "/tmp/replay.json", "--run", "--", "/bin/true"]).is_ok());
    assert!(parse_eval_args(&["mantle", "platform", "--service-manifest", "launchd"]).is_ok());
    assert!(parse_eval_args(&["mantle", "daemon", "status"]).is_ok());
    assert!(parse_eval_args(&["mantle", "daemon", "build", "--out", "/tmp/out", "--stamp-provenance"]).is_ok());
    assert!(parse_eval_args(&["mantle", "ide", "cargo-graph"]).is_ok());
    assert!(parse_eval_args(&["mantle", "test-cached", "--name", "smoke", "--", "/bin/true"]).is_ok());
    assert!(parse_eval_args(&["mantle", "plumbing"]).is_ok());
    // Hidden plumbing commands remain 100% callable for backwards compatibility.
    assert!(parse_eval_args(&["mantle", "migrate-flake"]).is_ok());
    assert!(parse_eval_args(&["mantle", "nix-index", "locate", "jq"]).is_ok());

    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| Args::command().debug_assert())
        .expect("spawn debug_assert thread")
        .join()
        .expect("Args::command().debug_assert() must pass");
}
