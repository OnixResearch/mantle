use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::path::PathBuf;

use crunch_build::CompatibilityNetworkPolicy;
use crunch_build::ENV_NETWORK_AUDIT_CLASS;
use crunch_build::ENV_NETWORK_CAPABILITY;
use crunch_build::ENV_NETWORK_DNS_NAMESERVERS;
use crunch_build::ENV_NETWORK_DNS_POLICY;
use crunch_build::ENV_NETWORK_POLICY_BASIS;
use crunch_build::NETWORK_CAPABILITY_BUILD_TIME;
use crunch_build::NETWORK_DNS_POLICY_EXPLICIT;
use crunch_build::pasta_netns::ABSTRACT_SOCKET_MITIGATION_CVES;
use crunch_build::pasta_netns::FodNetworkIsolationMode;
use crunch_build::pasta_netns::MAX_FORWARDED_PROXY_PORTS;
use crunch_build::pasta_netns::PASTA_ISOLATION_SCHEMA;
use crunch_build::pasta_netns::PastaBinaryResolution;
use crunch_build::pasta_netns::PastaNetnsError;
use crunch_build::pasta_netns::ResolvedPastaInvocation;
use crunch_build::pasta_netns::analyze_proxy_entries;
use crunch_build::pasta_netns::bound_forwarded_proxy_ports;
use crunch_build::pasta_netns::discover_proxy_forwards;
use crunch_build::pasta_netns::parse_proxy_url;
use crunch_build::pasta_netns::plan_pasta_fod_launch;
use crunch_build::pasta_netns::plan_pasta_fod_launch_with_extra_ports;
use crunch_build::pasta_netns::resolve_pasta_binary;
use crunch_build::pasta_netns::resolve_pasta_binary_for_mode;
use crunch_build::plan_network_policy;
use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;

fn sample_command() -> Vec<String> {
    vec![
        "/usr/bin/bwrap".to_string(),
        "--".to_string(),
        "builtin:fetchurl".to_string(),
    ]
}

fn env_pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
}

fn sample_fod_fetcher_derivation() -> Derivation {
    let mut outputs = BTreeMap::new();
    outputs.insert("out".to_string(), Output {
        path: None,
        ca_hash: Some(CAHash::Flat(NixHash::Sha256([0x42; 32]))),
    });
    let mut environment = BTreeMap::new();
    environment.insert("name".to_string(), "fetch-source".into());
    environment.insert("url".to_string(), "https://example.org/archive.tar.gz".into());
    environment.insert("out".to_string(), "".into());
    Derivation {
        arguments: Vec::new(),
        builder: "builtin:fetchurl".to_string(),
        environment,
        input_derivations: BTreeMap::new(),
        input_sources: BTreeSet::new(),
        outputs,
        system: "builtin".to_string(),
    }
}

fn make_executable_file(path: &std::path::Path) {
    std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }
}

#[test]
fn proxy_url_parsing_detects_ipv4_ipv6_and_localhost_loopback_targets() {
    let v4_1 = parse_proxy_url("HTTP_PROXY", "http://127.0.0.1:8118").unwrap();
    assert!(v4_1.is_loopback);
    assert_eq!(v4_1.port, 8118);
    assert_eq!(v4_1.host, "127.0.0.1");

    let v4_range = parse_proxy_url("http_proxy", "http://127.0.1.1").unwrap();
    assert!(v4_range.is_loopback);
    assert_eq!(v4_range.port, 80);
    assert_eq!(v4_range.host, "127.0.1.1");

    let v6_loopback = parse_proxy_url("ALL_PROXY", "socks5://[::1]").unwrap();
    assert!(v6_loopback.is_loopback);
    assert_eq!(v6_loopback.port, 1080);
    assert_eq!(v6_loopback.host, "[::1]");

    let v6_mapped = parse_proxy_url("HTTPS_PROXY", "https://[::ffff:127.0.0.1]:8443").unwrap();
    assert!(v6_mapped.is_loopback);
    assert_eq!(v6_mapped.port, 8443);

    let localhost = parse_proxy_url("https_proxy", "https://LOCALHOST").unwrap();
    assert!(localhost.is_loopback);
    assert_eq!(localhost.port, 443);
    assert_eq!(localhost.host, "localhost");

    let localhost_dot = parse_proxy_url("http_proxy", "http://localhost.:3128").unwrap();
    assert!(localhost_dot.is_loopback);
    assert_eq!(localhost_dot.port, 3128);
}

#[test]
fn non_loopback_remote_proxy_is_ignored_for_loopback_forwarding() {
    let env = env_pairs(&[
        ("HTTP_PROXY", "http://proxy.corp.example:3128"),
        ("HTTPS_PROXY", "https://10.20.30.40:8443"),
        ("ALL_PROXY", "socks5://[2001:db8::1]:1080"),
        ("FTP_PROXY", "http://localhost.evil.example:8080"),
    ]);

    let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &env, &[], &sample_command()).unwrap();
    assert!(spec.forwarded_ports.is_empty());
    assert!(spec.loopback_proxies.is_empty());
    assert!(spec.blocks_all_host_loopback());
    assert_eq!(spec.redacted_proxy_summary.len(), 4);
    assert!(spec.redacted_proxy_summary.iter().all(|entry| !entry.is_loopback));
    assert!(spec.pasta_args.windows(2).any(|w| w == ["-T", "none"]));
}

#[test]
fn lowercase_proxy_env_takes_precedence_over_uppercase() {
    let env = env_pairs(&[
        ("HTTP_PROXY", "http://127.0.0.1:9001"),
        ("http_proxy", "http://127.0.0.1:3128"),
        ("HTTPS_PROXY", "http://127.0.0.1:8118"),
        ("all_proxy", "http://remote-proxy.example:8080"),
        ("ALL_PROXY", "http://127.0.0.1:9999"),
        ("ftp_proxy", "   "),
        ("FTP_PROXY", "http://127.0.0.1:2121"),
    ]);

    let analysis = discover_proxy_forwards(&env).unwrap();
    // http_proxy (3128) overrides HTTP_PROXY (9001);
    // HTTPS_PROXY (8118) is active since https_proxy is unset;
    // all_proxy (remote) overrides ALL_PROXY (9999), so 9999 is NOT forwarded;
    // ftp_proxy is whitespace-only so FTP_PROXY (2121) is used.
    assert_eq!(analysis.forwarded_ports, vec![2121, 3128, 8118]);
    let active_vars: Vec<&str> = analysis.redacted_proxy_summary.iter().map(|s| s.env_var.as_str()).collect();
    assert_eq!(active_vars, vec!["http_proxy", "HTTPS_PROXY", "all_proxy", "FTP_PROXY"]);
}

#[test]
fn proxy_credentials_are_redacted_in_audit_reports_and_json() {
    let secret_user = "buildbot_user";
    let secret_pass = "UltraSecretProxyPass98765";
    let secret_token = "api_token_should_not_leak";
    let env = env_pairs(&[
        (
            "HTTPS_PROXY",
            &format!("http://{secret_user}:{secret_pass}@127.0.0.1:8118/proxy?token={secret_token}#frag"),
        ),
        ("HTTP_PROXY", &format!("http://{secret_token}@proxy.internal:3128")),
    ]);

    let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &env, &[], &sample_command()).unwrap();
    let report = spec.isolation_report();
    assert_eq!(report.schema, PASTA_ISOLATION_SCHEMA);
    assert_eq!(report.forwarded_loopback_ports, vec![8118]);
    assert_eq!(report.redacted_proxy_summary.len(), 2);
    assert!(report.redacted_proxy_summary.iter().all(|entry| entry.credentials_redacted));
    assert_eq!(report.redacted_proxy_summary[0].redacted_url, "http://<redacted>@proxy.internal:3128");
    assert_eq!(report.redacted_proxy_summary[1].redacted_url, "http://<redacted>@127.0.0.1:8118");

    let serialized_spec = serde_json::to_string(&spec).unwrap();
    let serialized_report = serde_json::to_string(&report).unwrap();
    for secret in [secret_user, secret_pass, secret_token] {
        assert!(!serialized_spec.contains(secret), "spec leaked secret `{secret}`");
        assert!(!serialized_report.contains(secret), "report leaked secret `{secret}`");
    }
}

#[test]
fn loopback_ports_are_deduplicated_and_sorted() {
    let env = env_pairs(&[
        ("http_proxy", "http://127.0.0.1:8118"),
        ("https_proxy", "http://localhost:8118"),
        ("all_proxy", "socks5://[::1]:1080"),
        ("ftp_proxy", "http://127.0.1.1:8118"),
    ]);

    let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &env, &[], &sample_command()).unwrap();
    assert_eq!(spec.forwarded_ports, vec![1080, 8118]);
    assert_eq!(spec.loopback_proxies.len(), 4);

    let t_flags: Vec<&str> = spec.pasta_args.windows(2).filter(|w| w[0] == "-T").map(|w| w[1].as_str()).collect();
    assert_eq!(t_flags, vec!["1080", "8118"]);
}

#[test]
fn malformed_urls_and_unsafe_schemes_are_rejected_without_leaking_credentials() {
    let malformed = parse_proxy_url("HTTPS_PROXY", "not-a-valid-url").unwrap_err();
    assert!(matches!(
        malformed,
        PastaNetnsError::InvalidProxyUrl { ref env_var, .. } if env_var == "HTTPS_PROXY"
    ));

    let missing_host_with_secret = parse_proxy_url("HTTPS_PROXY", "http://alice:TopSecret99@:8118").unwrap_err();
    assert!(matches!(missing_host_with_secret, PastaNetnsError::InvalidProxyUrl { .. }));
    assert!(!missing_host_with_secret.to_string().contains("TopSecret99"));
    assert!(!missing_host_with_secret.to_string().contains("alice"));

    let port_zero = parse_proxy_url("HTTP_PROXY", "http://127.0.0.1:0").unwrap_err();
    assert_eq!(port_zero, PastaNetnsError::InvalidProxyPort {
        env_var: "HTTP_PROXY".to_string(),
        port: 0,
    });

    for (scheme, url) in [
        ("file", "file:///etc/passwd"),
        ("unix", "unix:///var/run/docker.sock"),
        ("udp", "udp://127.0.0.1:5353"),
        ("ftp", "ftp://127.0.0.1:21"),
        ("javascript", "javascript:alert(1)"),
    ] {
        let err = parse_proxy_url("ALL_PROXY", url).unwrap_err();
        assert_eq!(err, PastaNetnsError::UnsupportedProxyScheme {
            env_var: "ALL_PROXY".to_string(),
            scheme: scheme.to_string(),
        });
    }
}

#[test]
fn forwarded_proxy_ports_enforce_sixteen_port_ceiling() {
    let exact_16_entries: Vec<(String, String)> = (0..MAX_FORWARDED_PROXY_PORTS)
        .map(|i| (format!("proxy_{i}"), format!("http://127.0.0.1:{}", 8000 + i)))
        .collect();
    let borrowed_16: Vec<(&str, &str)> = exact_16_entries.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let analysis = analyze_proxy_entries(borrowed_16).unwrap();
    assert_eq!(analysis.forwarded_ports.len(), MAX_FORWARDED_PROXY_PORTS);

    // 17 entries where two share a port still deduplicate to 16 and succeed.
    let mut dup_17 = exact_16_entries.clone();
    dup_17.push(("proxy_dup".to_string(), "http://localhost:8000".to_string()));
    let borrowed_dup_17: Vec<(&str, &str)> = dup_17.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(analyze_proxy_entries(borrowed_dup_17).unwrap().forwarded_ports.len(), MAX_FORWARDED_PROXY_PORTS);

    // 17 unique loopback ports fail closed with TooManyForwardedProxyPorts.
    let mut unique_17 = exact_16_entries;
    unique_17.push(("proxy_overflow".to_string(), "http://127.0.0.1:9999".to_string()));
    let borrowed_17: Vec<(&str, &str)> = unique_17.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let err = analyze_proxy_entries(borrowed_17).unwrap_err();
    assert_eq!(err, PastaNetnsError::TooManyForwardedProxyPorts {
        count: MAX_FORWARDED_PROXY_PORTS + 1,
        max: MAX_FORWARDED_PROXY_PORTS,
    });

    // Direct port bounding and launch-with-extra-ports also enforce the 16-port cap.
    let ports_17: Vec<u16> = (9000..9017).collect();
    assert_eq!(bound_forwarded_proxy_ports(&ports_17).unwrap_err(), PastaNetnsError::TooManyForwardedProxyPorts {
        count: 17,
        max: MAX_FORWARDED_PROXY_PORTS,
    });
    let err = plan_pasta_fod_launch_with_extra_ports(
        &FodNetworkIsolationMode::default(),
        &env_pairs(&[("HTTPS_PROXY", "http://127.0.0.1:8118")]),
        &[],
        &(9000..9016).collect::<Vec<u16>>(),
        &sample_command(),
    )
    .unwrap_err();
    assert_eq!(err, PastaNetnsError::TooManyForwardedProxyPorts {
        count: 17,
        max: MAX_FORWARDED_PROXY_PORTS,
    });
}

#[test]
fn pasta_argv_blocks_host_loopback_without_proxy_and_forwards_only_exact_port_with_proxy() {
    let no_proxy_spec =
        plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &[], &sample_command()).unwrap();
    assert_eq!(no_proxy_spec.pasta_args, vec![
        "--config-net",
        "--quiet",
        "--no-map-gw",
        "-t",
        "none",
        "-u",
        "none",
        "-T",
        "none",
        "-U",
        "none",
        "--",
        "/usr/bin/bwrap",
        "--",
        "builtin:fetchurl",
    ]);

    let proxy_env = env_pairs(&[("HTTPS_PROXY", "http://127.0.0.1:8118")]);
    let dns = vec![
        IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2)),
        IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53)),
    ];
    let proxy_spec =
        plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &proxy_env, &dns, &sample_command()).unwrap();
    assert_eq!(proxy_spec.pasta_args, vec![
        "--config-net",
        "--quiet",
        "--no-map-gw",
        "-t",
        "none",
        "-u",
        "none",
        "-T",
        "8118",
        "-U",
        "none",
        "--dns-forward",
        "10.53.0.2",
        "--",
        "/usr/bin/bwrap",
        "--",
        "builtin:fetchurl",
    ]);
    assert_eq!(proxy_spec.active_dns_forward, Some(IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2))));
    assert_eq!(proxy_spec.unforwarded_dns_servers, vec![IpAddr::V6(Ipv6Addr::new(
        0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53
    ))]);
    assert_eq!(proxy_spec.dns_forward_diagnostics.len(), 1);
    assert!(proxy_spec.dns_forward_diagnostics[0].contains("2001:db8::53"));
    let report = proxy_spec.isolation_report();
    assert_eq!(report.active_dns_forward, Some(IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2))));
    assert_eq!(report.unforwarded_dns_servers, vec![IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53))]);
    assert_eq!(report.dns_forward_diagnostics.len(), 1);
    assert!(!proxy_spec.pasta_args.windows(2).any(|w| w == ["-T", "none"]));
    assert!(proxy_spec.abstract_socket_mitigation.isolated_netns);
    assert_eq!(
        proxy_spec.abstract_socket_mitigation.mitigated_cves,
        ABSTRACT_SOCKET_MITIGATION_CVES.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn missing_pasta_fails_closed_by_default_and_emits_diagnostic_report_when_fallback_allowed() {
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_path = empty_dir.path().as_os_str();

    // Fail-closed by default (allow_host_fallback: false).
    let fail_closed_mode = FodNetworkIsolationMode::default();
    let spec = plan_pasta_fod_launch(&fail_closed_mode, &[], &[], &sample_command()).unwrap();
    let err = spec.resolve_invocation(Some(empty_path)).unwrap_err();
    assert_eq!(err, PastaNetnsError::PastaBinaryNotFound {
        searched_override: None,
        searched_path_entries: 1,
    });

    // Explicit override missing also fails closed without falling back to PATH.
    let bin_dir = tempfile::tempdir().unwrap();
    let real_pasta = bin_dir.path().join("pasta");
    make_executable_file(&real_pasta);
    let missing_override = PathBuf::from("/nonexistent/custom/pasta");
    let override_err = resolve_pasta_binary(Some(&missing_override), Some(bin_dir.path().as_os_str())).unwrap_err();
    assert_eq!(override_err, PastaNetnsError::PastaBinaryNotFound {
        searched_override: Some(missing_override.clone()),
        searched_path_entries: 0,
    });

    // Non-executable file named `pasta` is rejected.
    let non_exec_dir = tempfile::tempdir().unwrap();
    std::fs::write(non_exec_dir.path().join("pasta"), "not executable").unwrap();
    assert!(matches!(
        resolve_pasta_binary(None, Some(non_exec_dir.path().as_os_str())),
        Err(PastaNetnsError::PastaBinaryNotFound { .. })
    ));

    // Executable `pasta` on PATH resolves cleanly.
    let found = resolve_pasta_binary(None, Some(bin_dir.path().as_os_str())).unwrap();
    assert_eq!(found, real_pasta);
    let (wrapped, wrapped_report) = spec.resolve_with_report(Some(bin_dir.path().as_os_str())).unwrap();
    assert!(matches!(
        wrapped,
        ResolvedPastaInvocation::PastaWrapped { ref pasta_binary, .. } if pasta_binary == &real_pasta
    ));
    assert!(wrapped_report.isolated_netns);
    assert!(wrapped_report.host_loopback_blocked);
    assert!(wrapped_report.fallback_report.is_none());
    assert!(wrapped_report.abstract_socket_mitigation.isolated_netns);

    // Explicit allow_host_fallback: true emits PastaFallbackReport warning and unisolated mitigation.
    let fallback_mode = FodNetworkIsolationMode::Pasta {
        pasta_binary: Some(missing_override.clone()),
        allow_host_fallback: true,
    };
    let resolution = resolve_pasta_binary_for_mode(&fallback_mode, Some(empty_path)).unwrap();
    let PastaBinaryResolution::HostFallback(ref fallback_report) = resolution else {
        panic!("expected HostFallback resolution, got {resolution:?}");
    };
    assert!(fallback_report.warning.contains("without pasta network namespace isolation"));
    assert_eq!(fallback_report.searched_override.as_ref(), Some(&missing_override));
    assert!(!fallback_report.abstract_socket_mitigation.isolated_netns);
    assert!(fallback_report.abstract_socket_mitigation.mitigated_cves.is_empty());

    let fallback_spec = plan_pasta_fod_launch(&fallback_mode, &[], &[], &sample_command()).unwrap();
    let (invocation, final_report) = fallback_spec.resolve_with_report(Some(empty_path)).unwrap();
    assert!(matches!(
        invocation,
        ResolvedPastaInvocation::HostDirect {
            ref program,
            fallback_report: Some(_),
            ..
        } if program == "/usr/bin/bwrap"
    ));
    assert!(!final_report.isolated_netns);
    assert!(!final_report.host_loopback_blocked);
    assert!(final_report.fallback_report.is_some());
    assert!(!final_report.abstract_socket_mitigation.isolated_netns);
}

#[test]
fn network_policy_integration_wires_fod_and_compatibility_dns_forwarding() {
    let fetcher = sample_fod_fetcher_derivation();
    let plan = plan_network_policy(&fetcher, CompatibilityNetworkPolicy::DenyAll).unwrap();
    let default_report = plan.fod_isolation_report().expect("FOD fetcher should include pasta isolation report");
    assert!(default_report.isolated_netns);
    assert!(default_report.host_loopback_blocked);
    assert!(default_report.abstract_socket_mitigation.isolated_netns);

    let fod_plan = plan
        .plan_fod_network_isolation(
            &FodNetworkIsolationMode::default(),
            &env_pairs(&[("HTTPS_PROXY", "http://127.0.0.1:8118")]),
            &sample_command(),
        )
        .unwrap();
    assert_eq!(fod_plan.action_name, "fetch-source");
    assert_eq!(fod_plan.report.forwarded_loopback_ports, vec![8118]);
    assert!(fod_plan.launch_spec.pasta_args.windows(2).any(|w| w == ["-T", "8118"]));

    // Compatibility network capability with explicit DNS forwards those nameservers to pasta.
    let mut compat_drv = sample_fod_fetcher_derivation();
    compat_drv.builder = "/bin/sh".to_string();
    compat_drv.system = "x86_64-linux".to_string();
    compat_drv.outputs.get_mut("out").unwrap().ca_hash = None;
    compat_drv
        .environment
        .insert(ENV_NETWORK_CAPABILITY.to_string(), NETWORK_CAPABILITY_BUILD_TIME.into());
    compat_drv.environment.insert(ENV_NETWORK_POLICY_BASIS.to_string(), "compat-policy:test".into());
    compat_drv.environment.insert(ENV_NETWORK_AUDIT_CLASS.to_string(), "test-audit".into());
    compat_drv
        .environment
        .insert(ENV_NETWORK_DNS_POLICY.to_string(), NETWORK_DNS_POLICY_EXPLICIT.into());
    compat_drv.environment.insert(ENV_NETWORK_DNS_NAMESERVERS.to_string(), "10.53.0.2".into());

    let compat_plan = plan_network_policy(&compat_drv, CompatibilityNetworkPolicy::AllowDeclared).unwrap();
    let compat_pasta = compat_plan
        .plan_fod_network_isolation(&FodNetworkIsolationMode::default(), &[], &sample_command())
        .unwrap();
    assert_eq!(compat_pasta.launch_spec.dns_servers, vec![IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2))]);
    assert!(compat_pasta.launch_spec.pasta_args.windows(2).any(|w| w == ["--dns-forward", "10.53.0.2"]));

    // Resolving with an empty PATH fails closed by default.
    let err = fod_plan.resolve(Some(OsStr::new(""))).unwrap_err();
    assert!(matches!(err, PastaNetnsError::PastaBinaryNotFound { .. }));
}

#[test]
fn schemeless_proxy_env_vars_are_accepted_while_unsafe_schemes_remain_rejected() {
    let env = env_pairs(&[
        ("http_proxy", "127.0.0.1:3128"),
        ("HTTPS_PROXY", "localhost:8118"),
        ("all_proxy", "[::1]:1080"),
        ("ftp_proxy", "proxy.corp.example:8080"),
    ]);

    let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &env, &[], &sample_command()).unwrap();
    assert_eq!(spec.forwarded_ports, vec![1080, 3128, 8118]);
    assert_eq!(spec.loopback_proxies.len(), 3);
    assert_eq!(spec.redacted_proxy_summary.len(), 4);
    assert!(spec.redacted_proxy_summary.iter().all(|entry| entry.scheme == "http"));
    assert_eq!(spec.redacted_proxy_summary[0].redacted_url, "http://127.0.0.1:3128");
    assert_eq!(spec.redacted_proxy_summary[1].redacted_url, "http://localhost:8118");
    assert_eq!(spec.redacted_proxy_summary[2].redacted_url, "http://[::1]:1080");
    assert!(!spec.redacted_proxy_summary[3].is_loopback);
    assert_eq!(spec.redacted_proxy_summary[3].redacted_url, "http://proxy.corp.example:8080");

    // Scheme-less proxy with credentials must still redact userinfo cleanly.
    let with_creds = parse_proxy_url("http_proxy", "ci-user:SuperSecret123@127.0.0.1:3128").unwrap();
    assert!(with_creds.is_loopback);
    assert!(with_creds.credentials_redacted);
    assert_eq!(with_creds.port, 3128);
    assert_eq!(with_creds.redacted_url, "http://<redacted>@127.0.0.1:3128");

    // Scheme-less with port 0 or missing host still fails closed without leaking credentials.
    assert_eq!(parse_proxy_url("http_proxy", "127.0.0.1:0").unwrap_err(), PastaNetnsError::InvalidProxyPort {
        env_var: "http_proxy".to_string(),
        port: 0,
    });
    let missing_host = parse_proxy_url("http_proxy", "ci-user:SuperSecret123@:3128").unwrap_err();
    assert!(matches!(missing_host, PastaNetnsError::InvalidProxyUrl { .. }));
    assert!(!missing_host.to_string().contains("SuperSecret123"));
    assert!(!missing_host.to_string().contains("ci-user"));

    // Explicit unsafe schemes remain strictly rejected.
    for (scheme, raw) in [
        ("file", "file:///etc/passwd"),
        ("unix", "unix:///var/run/docker.sock"),
        ("udp", "udp://127.0.0.1:5353"),
    ] {
        assert_eq!(parse_proxy_url("http_proxy", raw).unwrap_err(), PastaNetnsError::UnsupportedProxyScheme {
            env_var: "http_proxy".to_string(),
            scheme: scheme.to_string(),
        });
    }
}

#[test]
fn pasta_emits_at_most_one_dns_forward_flag_and_records_remaining_nameservers_in_diagnostics() {
    let dns = vec![
        IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2)),
        IpAddr::V4(Ipv4Addr::new(10, 53, 0, 3)),
        IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53)),
    ];
    let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &dns, &sample_command()).unwrap();
    let dns_flags: Vec<&str> =
        spec.pasta_args.windows(2).filter(|w| w[0] == "--dns-forward").map(|w| w[1].as_str()).collect();
    assert_eq!(dns_flags, vec!["10.53.0.2"], "pasta accepts only a single --dns-forward <ip> flag");
    assert_eq!(spec.dns_servers, dns);
    assert_eq!(spec.active_dns_forward, Some(dns[0]));
    assert_eq!(spec.unforwarded_dns_servers, vec![dns[1], dns[2]]);
    assert_eq!(spec.dns_forward_diagnostics.len(), 1);
    assert!(spec.dns_forward_diagnostics[0].contains("10.53.0.3"));
    assert!(spec.dns_forward_diagnostics[0].contains("2001:db8::53"));

    // Single configured nameserver emits one --dns-forward flag with no extra diagnostics.
    let single_spec =
        plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &dns[..1], &sample_command()).unwrap();
    assert_eq!(single_spec.active_dns_forward, Some(dns[0]));
    assert!(single_spec.unforwarded_dns_servers.is_empty());
    assert!(single_spec.dns_forward_diagnostics.is_empty());
}
