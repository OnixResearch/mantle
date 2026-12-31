#![forbid(unsafe_code)]
//! Per-FOD `pasta` network namespace isolation and loopback proxy forwarding.
//!
//! Fixed-output derivations (FODs) require outbound network access to fetch
//! content-addressed inputs, which historically meant sharing the host network
//! namespace. Sharing the host network namespace exposes host loopback services
//! (`127.0.0.0/8`, `::1`) and Linux abstract Unix domain sockets (`@socket`),
//! enabling sandbox escapes such as CVE-2024-27297 and CVE-2025-46416.
//!
//! This module implements pure planning and binary resolution for wrapping FOD
//! execution in an isolated `pasta` network namespace that:
//! - denies all inbound host-to-guest forwarding (`-t none -u none`),
//! - blocks host gateway mapping (`--no-map-gw`) and host loopback UDP (`-U none`),
//! - blocks all host loopback TCP (`-T none`) unless an explicit loopback proxy is configured via
//!   standard proxy environment variables, in which case ONLY the exact deduplicated TCP port(s)
//!   are forwarded (`-T <port>`),
//! - forwards at most one guest-side sandbox DNS nameserver (`--dns-forward <ip>`), recording any
//!   remaining nameservers in diagnostics rather than emitting invalid duplicate flags,
//! - redacts proxy credentials from all audit summaries and diagnostics, and
//! - fails closed when `pasta` is unavailable unless the caller explicitly enables
//!   `allow_host_fallback` or `FodNetworkIsolationMode::HostUnisolated`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use snix_build::buildservice::MAX_DNS_NAMESERVERS;
use url::Host;
use url::Url;

/// Maximum number of unique host loopback TCP proxy ports forwarded into a FOD
/// network namespace.
pub const MAX_FORWARDED_PROXY_PORTS: usize = 16;

/// Default executable name searched on `PATH` when no explicit override is given.
pub const PASTA_BINARY_NAME: &str = "pasta";

/// Schema identifier for structured per-FOD `pasta` isolation audit reports.
pub const PASTA_ISOLATION_SCHEMA: &str = "mantle.fod_pasta_isolation.v1";

/// CVE identifiers mitigated by isolating each FOD inside a fresh Linux network
/// namespace (isolating abstract Unix domain sockets `@socket` from the host).
pub const ABSTRACT_SOCKET_MITIGATION_CVES: [&str; 2] = ["CVE-2024-27297", "CVE-2025-46416"];

/// Standard proxy environment variable families in canonical order.
/// Within each family, the lowercase variable takes precedence over the uppercase
/// variable when both are set and non-empty (matching `curl` / `reqwest` / `ureq`).
pub const STANDARD_PROXY_ENV_FAMILIES: [(&str, &str); 4] = [
    ("http_proxy", "HTTP_PROXY"),
    ("https_proxy", "HTTPS_PROXY"),
    ("all_proxy", "ALL_PROXY"),
    ("ftp_proxy", "FTP_PROXY"),
];

const REDACTED_USERINFO_PLACEHOLDER: &str = "<redacted>";

/// Network namespace isolation mode for fixed-output derivations.
///
/// The default mode is fail-closed `Pasta { pasta_binary: None, allow_host_fallback: false }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FodNetworkIsolationMode {
    /// Wrap the FOD inside a fresh `pasta` network namespace with explicit
    /// loopback proxy TCP port forwarding.
    Pasta {
        /// Optional explicit path to the `pasta` executable. When `None`, `PATH` is searched.
        pasta_binary: Option<PathBuf>,
        /// If `false` (default), missing `pasta` fails closed with
        /// `PastaNetnsError::PastaBinaryNotFound`. If `true`, falls back to direct host
        /// execution and emits an explicit `PastaFallbackReport` warning.
        allow_host_fallback: bool,
    },
    /// Explicitly run without per-FOD network namespace isolation.
    HostUnisolated,
}

impl Default for FodNetworkIsolationMode {
    fn default() -> Self {
        Self::Pasta {
            pasta_binary: None,
            allow_host_fallback: false,
        }
    }
}

/// Typed errors produced while planning or resolving per-FOD `pasta` network isolation.
///
/// Error messages deliberately omit raw proxy URLs so embedded credentials never leak
/// into logs, errors, or build receipts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PastaNetnsError {
    #[error("invalid proxy URL in environment variable `{env_var}`: {detail}")]
    InvalidProxyUrl { env_var: String, detail: String },

    #[error(
        "unsupported proxy scheme `{scheme}` in environment variable `{env_var}` \
         (allowed: http, https, socks, socks4, socks4a, socks5, socks5h)"
    )]
    UnsupportedProxyScheme { env_var: String, scheme: String },

    #[error("invalid proxy TCP port {port} in environment variable `{env_var}`")]
    InvalidProxyPort { env_var: String, port: u16 },

    #[error("too many forwarded loopback proxy ports ({count} exceeds maximum {max})")]
    TooManyForwardedProxyPorts { count: usize, max: usize },

    #[error("too many DNS forward servers ({count} exceeds maximum {max})")]
    TooManyDnsServers { count: usize, max: usize },

    #[error("wrapped command for pasta network namespace must not be empty")]
    EmptyCommand,

    #[error(
        "pasta binary not found (override: {searched_override:?}, PATH entries searched: \
         {searched_path_entries}); fail-closed isolation refused unisolated host execution"
    )]
    PastaBinaryNotFound {
        searched_override: Option<PathBuf>,
        searched_path_entries: usize,
    },

    #[error("cannot plan FOD network isolation for offline action `{action_name}`")]
    NetworkDisabledForAction { action_name: String },

    #[error("derivation `{drv_name}` is not a fixed-output derivation")]
    NotFixedOutputDerivation { drv_name: String },
}

/// Explicit structured mitigation status for Linux abstract Unix domain sockets (`@socket`).
///
/// Running a network-enabled FOD in its own Linux network namespace isolates the
/// abstract Unix domain socket namespace from the host, eliminating the
/// CVE-2024-27297 / CVE-2025-46416 escape vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbstractSocketMitigation {
    /// True when execution runs inside a fresh Linux network namespace.
    pub isolated_netns: bool,
    /// Structured CVE identifiers mitigated by this isolation boundary.
    pub mitigated_cves: Vec<String>,
    /// Human-readable audit reason describing the mitigation state.
    pub reason: String,
}

impl AbstractSocketMitigation {
    /// Mitigation status when a fresh `pasta` network namespace is active.
    pub fn isolated_by_pasta() -> Self {
        Self {
            isolated_netns: true,
            mitigated_cves: ABSTRACT_SOCKET_MITIGATION_CVES.iter().map(|cve| (*cve).to_string()).collect(),
            reason: "per-FOD pasta network namespace isolates Linux abstract Unix domain sockets \
                     (@socket) from host services"
                .to_string(),
        }
    }

    /// Mitigation status when running directly in the host network namespace.
    pub fn unisolated(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        debug_assert!(!reason.is_empty(), "unisolated mitigation reason must not be empty");
        Self {
            isolated_netns: false,
            mitigated_cves: Vec::new(),
            reason,
        }
    }
}

/// A parsed loopback proxy entry requiring outbound TCP port forwarding (`-T <port>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopbackProxyForward {
    /// Source environment variable name (e.g. `HTTPS_PROXY`, `http_proxy`).
    pub env_var: String,
    /// Normalized lowercase proxy URL scheme (`http`, `https`, `socks5`, etc.).
    pub scheme: String,
    /// Normalized loopback host string (`127.0.0.1`, `[::1]`, `localhost`, etc.).
    pub host: String,
    /// Explicit or scheme-default TCP port (always non-zero).
    pub port: u16,
    /// True when userinfo credentials were present and stripped from `redacted_url`.
    pub credentials_redacted: bool,
    /// Safe audit representation with credentials, path, query, and fragment stripped.
    pub redacted_url: String,
}

/// Credentials-redacted audit summary for any recognized proxy environment variable
/// (both loopback and non-loopback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedProxySummary {
    pub env_var: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub is_loopback: bool,
    pub credentials_redacted: bool,
    pub redacted_url: String,
}

/// Combined result of analyzing proxy environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyForwardAnalysis {
    /// Loopback proxies that require `-T <port>` forwarding.
    pub loopback_forwards: Vec<LoopbackProxyForward>,
    /// Deduplicated, sorted TCP ports to forward via `pasta -T <port>`.
    pub forwarded_ports: Vec<u16>,
    /// Redacted summaries of all active proxies (loopback and remote).
    pub redacted_proxy_summary: Vec<RedactedProxySummary>,
}

/// Explicit diagnostic report emitted when `pasta` is missing and
/// `allow_host_fallback` was explicitly opted into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastaFallbackReport {
    pub warning: String,
    pub reason: String,
    pub searched_override: Option<PathBuf>,
    pub searched_path_entries: usize,
    pub abstract_socket_mitigation: AbstractSocketMitigation,
}

/// Result of resolving the `pasta` binary against a `FodNetworkIsolationMode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PastaBinaryResolution {
    /// Resolved executable `pasta` binary path.
    Resolved(PathBuf),
    /// Caller opted into `allow_host_fallback: true` and `pasta` was unavailable.
    HostFallback(PastaFallbackReport),
    /// Caller explicitly requested `FodNetworkIsolationMode::HostUnisolated`.
    ExplicitHostUnisolated,
}

/// Resolved command invocation ready for process spawning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolvedPastaInvocation {
    /// Execute wrapped command through `pasta`.
    PastaWrapped {
        pasta_binary: PathBuf,
        args: Vec<String>,
        abstract_socket_mitigation: AbstractSocketMitigation,
    },
    /// Execute wrapped command directly in the host network namespace.
    HostDirect {
        program: String,
        args: Vec<String>,
        fallback_report: Option<PastaFallbackReport>,
        abstract_socket_mitigation: AbstractSocketMitigation,
    },
}

/// Structured audit report capturing the per-FOD network namespace isolation decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastaIsolationReport {
    pub schema: String,
    pub mode: FodNetworkIsolationMode,
    pub isolated_netns: bool,
    pub host_loopback_blocked: bool,
    pub forwarded_loopback_ports: Vec<u16>,
    pub dns_forward_servers: Vec<IpAddr>,
    /// Single guest-side DNS forward IP emitted via `--dns-forward <ip>` when isolated.
    pub active_dns_forward: Option<IpAddr>,
    /// Additional configured DNS nameservers not emitted as duplicate `--dns-forward` flags.
    pub unforwarded_dns_servers: Vec<IpAddr>,
    /// Diagnostic messages describing any additional nameservers omitted from `--dns-forward`.
    pub dns_forward_diagnostics: Vec<String>,
    pub redacted_proxy_summary: Vec<RedactedProxySummary>,
    pub abstract_socket_mitigation: AbstractSocketMitigation,
    pub fallback_report: Option<PastaFallbackReport>,
}

impl PastaIsolationReport {
    /// Purely build a `PastaIsolationReport` from an isolation mode, environment
    /// variables, and optional custom sandbox DNS nameservers.
    pub fn from_mode_and_env(
        mode: &FodNetworkIsolationMode,
        env_vars: &[(String, String)],
        dns_servers: &[IpAddr],
    ) -> Result<Self, PastaNetnsError> {
        let proxy_analysis = discover_proxy_forwards(env_vars)?;
        let deduped_dns = deduplicate_dns_servers(dns_servers)?;
        Ok(Self::from_parts(mode, &proxy_analysis, deduped_dns, None))
    }

    fn from_parts(
        mode: &FodNetworkIsolationMode,
        proxy_analysis: &ProxyForwardAnalysis,
        dns_forward_servers: Vec<IpAddr>,
        fallback_report: Option<PastaFallbackReport>,
    ) -> Self {
        let (isolated_netns, forwarded_loopback_ports, abstract_socket_mitigation) = match mode {
            FodNetworkIsolationMode::Pasta { .. } if fallback_report.is_none() => {
                (true, proxy_analysis.forwarded_ports.clone(), AbstractSocketMitigation::isolated_by_pasta())
            }
            FodNetworkIsolationMode::Pasta { .. } => {
                let mitigation = fallback_report
                    .as_ref()
                    .map(|report| report.abstract_socket_mitigation.clone())
                    .unwrap_or_else(|| {
                        AbstractSocketMitigation::unisolated(
                            "host network namespace fallback active; abstract Unix domain sockets are not isolated",
                        )
                    });
                (false, Vec::new(), mitigation)
            }
            FodNetworkIsolationMode::HostUnisolated => (
                false,
                Vec::new(),
                AbstractSocketMitigation::unisolated(
                    "explicit HostUnisolated mode requested; abstract Unix domain sockets are not isolated",
                ),
            ),
        };
        let host_loopback_blocked = isolated_netns && forwarded_loopback_ports.is_empty();
        let (active_dns_forward, unforwarded_dns_servers, dns_forward_diagnostics) =
            plan_dns_forward_diagnostics(isolated_netns, &dns_forward_servers);
        Self {
            schema: PASTA_ISOLATION_SCHEMA.to_string(),
            mode: mode.clone(),
            isolated_netns,
            host_loopback_blocked,
            forwarded_loopback_ports,
            dns_forward_servers,
            active_dns_forward,
            unforwarded_dns_servers,
            dns_forward_diagnostics,
            redacted_proxy_summary: proxy_analysis.redacted_proxy_summary.clone(),
            abstract_socket_mitigation,
            fallback_report,
        }
    }
}

/// Pure launch specification for wrapping a FOD command in `pasta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastaLaunchSpec {
    pub mode: FodNetworkIsolationMode,
    /// Deterministic `pasta` CLI arguments (excluding argv[0]), empty in `HostUnisolated` mode.
    pub pasta_args: Vec<String>,
    /// Original wrapped command and arguments (`[program, arg1, ...]`).
    pub wrapped_command: Vec<String>,
    /// Detected loopback proxies forwarded via `-T <port>`.
    pub loopback_proxies: Vec<LoopbackProxyForward>,
    /// Deduplicated, sorted TCP ports forwarded into the namespace (bounded to `<= 16`).
    pub forwarded_ports: Vec<u16>,
    /// Deduplicated custom DNS servers configured for this launch.
    pub dns_servers: Vec<IpAddr>,
    /// Single guest-side DNS forward IP passed via `--dns-forward <ip>` (at most one).
    pub active_dns_forward: Option<IpAddr>,
    /// Additional configured DNS nameservers recorded in diagnostics rather than emitted as
    /// invalid duplicate `--dns-forward` flags.
    pub unforwarded_dns_servers: Vec<IpAddr>,
    /// Diagnostic messages describing any remaining nameservers omitted from `--dns-forward`.
    pub dns_forward_diagnostics: Vec<String>,
    /// Credentials-redacted audit summary of all active proxy environment variables.
    pub redacted_proxy_summary: Vec<RedactedProxySummary>,
    /// Explicit abstract Unix domain socket mitigation metadata.
    pub abstract_socket_mitigation: AbstractSocketMitigation,
}

impl PastaLaunchSpec {
    /// Returns `true` when this launch spec plans to invoke `pasta`.
    pub fn uses_pasta(&self) -> bool {
        matches!(self.mode, FodNetworkIsolationMode::Pasta { .. })
    }

    /// Returns `true` when `pasta` is active and all host loopback TCP/UDP ports are blocked.
    pub fn blocks_all_host_loopback(&self) -> bool {
        self.uses_pasta() && self.forwarded_ports.is_empty()
    }

    /// Produce a structured audit report for this launch specification.
    pub fn isolation_report(&self) -> PastaIsolationReport {
        let proxy_analysis = ProxyForwardAnalysis {
            loopback_forwards: self.loopback_proxies.clone(),
            forwarded_ports: self.forwarded_ports.clone(),
            redacted_proxy_summary: self.redacted_proxy_summary.clone(),
        };
        PastaIsolationReport::from_parts(&self.mode, &proxy_analysis, self.dns_servers.clone(), None)
    }

    /// Resolve the `pasta` binary using `search_path` (typically `std::env::var_os("PATH")`)
    /// and produce a concrete `ResolvedPastaInvocation`.
    ///
    /// Fails closed with `PastaNetnsError::PastaBinaryNotFound` when `mode` is
    /// `Pasta { allow_host_fallback: false, .. }` and `pasta` cannot be located.
    pub fn resolve_invocation(&self, search_path: Option<&OsStr>) -> Result<ResolvedPastaInvocation, PastaNetnsError> {
        assert!(!self.wrapped_command.is_empty(), "PastaLaunchSpec must have a non-empty wrapped_command");
        match resolve_pasta_binary_for_mode(&self.mode, search_path)? {
            PastaBinaryResolution::Resolved(pasta_binary) => Ok(ResolvedPastaInvocation::PastaWrapped {
                pasta_binary,
                args: self.pasta_args.clone(),
                abstract_socket_mitigation: AbstractSocketMitigation::isolated_by_pasta(),
            }),
            PastaBinaryResolution::HostFallback(report) => {
                let mitigation = report.abstract_socket_mitigation.clone();
                Ok(ResolvedPastaInvocation::HostDirect {
                    program: self.wrapped_command[0].clone(),
                    args: self.wrapped_command[1..].to_vec(),
                    fallback_report: Some(report),
                    abstract_socket_mitigation: mitigation,
                })
            }
            PastaBinaryResolution::ExplicitHostUnisolated => Ok(ResolvedPastaInvocation::HostDirect {
                program: self.wrapped_command[0].clone(),
                args: self.wrapped_command[1..].to_vec(),
                fallback_report: None,
                abstract_socket_mitigation: self.abstract_socket_mitigation.clone(),
            }),
        }
    }

    /// Resolve the invocation and produce a final `PastaIsolationReport` reflecting any
    /// fallback that occurred during binary resolution.
    pub fn resolve_with_report(
        &self,
        search_path: Option<&OsStr>,
    ) -> Result<(ResolvedPastaInvocation, PastaIsolationReport), PastaNetnsError> {
        let invocation = self.resolve_invocation(search_path)?;
        let fallback_report = match &invocation {
            ResolvedPastaInvocation::HostDirect { fallback_report, .. } => fallback_report.clone(),
            ResolvedPastaInvocation::PastaWrapped { .. } => None,
        };
        let proxy_analysis = ProxyForwardAnalysis {
            loopback_forwards: self.loopback_proxies.clone(),
            forwarded_ports: self.forwarded_ports.clone(),
            redacted_proxy_summary: self.redacted_proxy_summary.clone(),
        };
        let report =
            PastaIsolationReport::from_parts(&self.mode, &proxy_analysis, self.dns_servers.clone(), fallback_report);
        Ok((invocation, report))
    }
}

/// Integrated per-FOD network isolation plan pairing the derivation/action name,
/// launch specification, and structured audit report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastaFodPlan {
    pub action_name: String,
    pub isolation_mode: FodNetworkIsolationMode,
    pub launch_spec: PastaLaunchSpec,
    pub report: PastaIsolationReport,
}

impl PastaFodPlan {
    /// Construct a `PastaFodPlan` from an action name and validated `PastaLaunchSpec`.
    pub fn from_launch_spec(action_name: String, launch_spec: PastaLaunchSpec) -> Self {
        debug_assert!(!action_name.is_empty(), "FOD plan action_name must not be empty");
        let isolation_mode = launch_spec.mode.clone();
        let report = launch_spec.isolation_report();
        Self {
            action_name,
            isolation_mode,
            launch_spec,
            report,
        }
    }

    /// Resolve the `pasta` binary and return the concrete invocation plus updated report.
    pub fn resolve(
        &self,
        search_path: Option<&OsStr>,
    ) -> Result<(ResolvedPastaInvocation, PastaIsolationReport), PastaNetnsError> {
        self.launch_spec.resolve_with_report(search_path)
    }
}

/// Pure builder that plans a per-FOD `pasta` network namespace launch specification.
///
/// Generates exact deterministic `pasta` invocation arguments:
/// - `--config-net`
/// - `--quiet`
/// - `--no-map-gw`
/// - `-t none -u none`
/// - `-T <port>` for each unique detected loopback proxy port, or `-T none` when none exist
/// - `-U none`
/// - `--dns-forward <ip>` for at most one guest-side sandbox DNS nameserver (recording any
///   remaining nameservers in diagnostics)
/// - `-- <wrapped_command...>`
pub fn plan_pasta_fod_launch(
    mode: &FodNetworkIsolationMode,
    env_vars: &[(String, String)],
    dns_servers: &[IpAddr],
    command_and_args: &[String],
) -> Result<PastaLaunchSpec, PastaNetnsError> {
    plan_pasta_fod_launch_with_extra_ports(mode, env_vars, dns_servers, &[], command_and_args)
}

/// Pure builder like [`plan_pasta_fod_launch`] that also accepts explicit extra
/// loopback TCP ports (deduplicated and bounded by [`MAX_FORWARDED_PROXY_PORTS`]).
pub fn plan_pasta_fod_launch_with_extra_ports(
    mode: &FodNetworkIsolationMode,
    env_vars: &[(String, String)],
    dns_servers: &[IpAddr],
    extra_loopback_ports: &[u16],
    command_and_args: &[String],
) -> Result<PastaLaunchSpec, PastaNetnsError> {
    validate_command_and_args(command_and_args)?;
    let proxy_analysis = discover_proxy_forwards(env_vars)?;
    let deduped_dns = deduplicate_dns_servers(dns_servers)?;

    let mut combined_ports = proxy_analysis.forwarded_ports.clone();
    combined_ports.extend_from_slice(extra_loopback_ports);
    let forwarded_ports = bound_forwarded_proxy_ports(&combined_ports)?;

    match mode {
        FodNetworkIsolationMode::Pasta { .. } => {
            let (active_dns_forward, unforwarded_dns_servers, dns_forward_diagnostics) =
                plan_dns_forward_diagnostics(true, &deduped_dns);
            let pasta_args = build_pasta_argv(&forwarded_ports, active_dns_forward, command_and_args);
            Ok(PastaLaunchSpec {
                mode: mode.clone(),
                pasta_args,
                wrapped_command: command_and_args.to_vec(),
                loopback_proxies: proxy_analysis.loopback_forwards,
                forwarded_ports,
                dns_servers: deduped_dns,
                active_dns_forward,
                unforwarded_dns_servers,
                dns_forward_diagnostics,
                redacted_proxy_summary: proxy_analysis.redacted_proxy_summary,
                abstract_socket_mitigation: AbstractSocketMitigation::isolated_by_pasta(),
            })
        }
        FodNetworkIsolationMode::HostUnisolated => Ok(PastaLaunchSpec {
            mode: mode.clone(),
            pasta_args: Vec::new(),
            wrapped_command: command_and_args.to_vec(),
            loopback_proxies: proxy_analysis.loopback_forwards,
            forwarded_ports: Vec::new(),
            dns_servers: deduped_dns,
            active_dns_forward: None,
            unforwarded_dns_servers: Vec::new(),
            dns_forward_diagnostics: Vec::new(),
            redacted_proxy_summary: proxy_analysis.redacted_proxy_summary,
            abstract_socket_mitigation: AbstractSocketMitigation::unisolated(
                "explicit HostUnisolated mode requested; abstract Unix domain sockets are not isolated",
            ),
        }),
    }
}

/// Discover and analyze standard proxy environment variables (`http_proxy`, `https_proxy`,
/// `all_proxy`, `ftp_proxy` and uppercase equivalents) with lowercase-over-uppercase
/// precedence per proxy family.
pub fn discover_proxy_forwards(env_vars: &[(String, String)]) -> Result<ProxyForwardAnalysis, PastaNetnsError> {
    // Preserve last-write-wins semantics for exact duplicate environment keys.
    let mut env_map: BTreeMap<&str, &str> = BTreeMap::new();
    for (key, value) in env_vars {
        env_map.insert(key.as_str(), value.as_str());
    }

    let mut active_entries: Vec<(&str, &str)> = Vec::new();
    for (lower, upper) in STANDARD_PROXY_ENV_FAMILIES {
        if let Some(value) = non_empty_trimmed(env_map.get(lower).copied()) {
            active_entries.push((lower, value));
        } else if let Some(value) = non_empty_trimmed(env_map.get(upper).copied()) {
            active_entries.push((upper, value));
        }
    }

    analyze_proxy_entries(active_entries)
}

/// Parse an arbitrary list of `(env_var_name, raw_proxy_url)` entries, classify loopback
/// targets, redact credentials, deduplicate and sort TCP ports, and enforce
/// [`MAX_FORWARDED_PROXY_PORTS`].
pub fn analyze_proxy_entries<'a, I>(entries: I) -> Result<ProxyForwardAnalysis, PastaNetnsError>
where I: IntoIterator<Item = (&'a str, &'a str)> {
    let mut loopback_forwards = Vec::new();
    let mut redacted_proxy_summary = Vec::new();
    let mut raw_ports = Vec::new();

    for (env_var, raw_url) in entries {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = parse_proxy_url(env_var, trimmed)?;
        if parsed.is_loopback {
            raw_ports.push(parsed.port);
            loopback_forwards.push(LoopbackProxyForward {
                env_var: parsed.env_var.clone(),
                scheme: parsed.scheme.clone(),
                host: parsed.host.clone(),
                port: parsed.port,
                credentials_redacted: parsed.credentials_redacted,
                redacted_url: parsed.redacted_url.clone(),
            });
        }
        redacted_proxy_summary.push(parsed);
    }

    let forwarded_ports = bound_forwarded_proxy_ports(&raw_ports)?;
    Ok(ProxyForwardAnalysis {
        loopback_forwards,
        forwarded_ports,
        redacted_proxy_summary,
    })
}

/// Parse a single proxy URL string, strictly classifying loopback targets
/// (`localhost`, `127.0.0.0/8`, `::1`, and IPv4-mapped loopback), validating the scheme
/// and TCP port, and redacting credentials.
///
/// Scheme-less proxy authorities such as `127.0.0.1:3128`, `localhost:8118`, or `[::1]:1080`
/// are normalized by prepending `http://` (matching `curl`/Go/Python proxy env semantics),
/// while explicit unsafe schemes (`file://`, `unix://`, `udp://`, `javascript:...`) are rejected.
pub fn parse_proxy_url(env_var: &str, raw_url: &str) -> Result<RedactedProxySummary, PastaNetnsError> {
    assert!(!env_var.is_empty(), "proxy environment variable name must not be empty");
    let trimmed = raw_url.trim();
    let candidate = if trimmed.contains("://") {
        std::borrow::Cow::Borrowed(trimmed)
    } else if has_missing_host_after_userinfo(trimmed) {
        return Err(PastaNetnsError::InvalidProxyUrl {
            env_var: env_var.to_string(),
            detail: "proxy URL must specify a host".to_string(),
        });
    } else if is_schemeless_proxy_authority(trimmed) {
        std::borrow::Cow::Owned(format!("http://{trimmed}"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let parsed = Url::parse(&candidate).map_err(|err| PastaNetnsError::InvalidProxyUrl {
        env_var: env_var.to_string(),
        detail: err.to_string(),
    })?;

    let scheme = parsed.scheme().to_ascii_lowercase();
    let Some(default_port) = default_port_for_scheme(&scheme) else {
        return Err(PastaNetnsError::UnsupportedProxyScheme {
            env_var: env_var.to_string(),
            scheme,
        });
    };

    let Some(host) = parsed.host() else {
        return Err(PastaNetnsError::InvalidProxyUrl {
            env_var: env_var.to_string(),
            detail: "proxy URL must specify a host".to_string(),
        });
    };

    if matches!(host, Host::Domain("")) {
        return Err(PastaNetnsError::InvalidProxyUrl {
            env_var: env_var.to_string(),
            detail: "proxy URL host must not be empty".to_string(),
        });
    }

    let port = match parsed.port() {
        Some(0) => {
            return Err(PastaNetnsError::InvalidProxyPort {
                env_var: env_var.to_string(),
                port: 0,
            });
        }
        Some(explicit_port) => explicit_port,
        None => default_port,
    };

    let (is_loopback, host_display) = classify_and_format_host(&host);
    let credentials_redacted = !parsed.username().is_empty() || parsed.password().is_some();
    let redacted_url = if credentials_redacted {
        format!("{scheme}://{REDACTED_USERINFO_PLACEHOLDER}@{host_display}:{port}")
    } else {
        format!("{scheme}://{host_display}:{port}")
    };

    Ok(RedactedProxySummary {
        env_var: env_var.to_string(),
        scheme,
        host: host_display,
        port,
        is_loopback,
        credentials_redacted,
        redacted_url,
    })
}

/// Deduplicate and sort forwarded loopback TCP ports while enforcing non-zero port
/// values and the [`MAX_FORWARDED_PROXY_PORTS`] ceiling.
pub fn bound_forwarded_proxy_ports(ports: &[u16]) -> Result<Vec<u16>, PastaNetnsError> {
    let mut unique = BTreeSet::new();
    for &port in ports {
        if port == 0 {
            return Err(PastaNetnsError::InvalidProxyPort {
                env_var: "<explicit-port>".to_string(),
                port: 0,
            });
        }
        unique.insert(port);
    }
    if unique.len() > MAX_FORWARDED_PROXY_PORTS {
        return Err(PastaNetnsError::TooManyForwardedProxyPorts {
            count: unique.len(),
            max: MAX_FORWARDED_PROXY_PORTS,
        });
    }
    Ok(unique.into_iter().collect())
}

/// Resolve the `pasta` executable path from an explicit override or a `PATH` search string.
///
/// Always fails closed with `PastaNetnsError::PastaBinaryNotFound` if the override or
/// `PATH` search does not yield an executable file.
pub fn resolve_pasta_binary(
    override_path: Option<&Path>,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, PastaNetnsError> {
    if let Some(explicit) = override_path {
        if is_executable_file(explicit) {
            return Ok(explicit.to_path_buf());
        }
        return Err(PastaNetnsError::PastaBinaryNotFound {
            searched_override: Some(explicit.to_path_buf()),
            searched_path_entries: 0,
        });
    }

    let mut searched_path_entries = 0usize;
    if let Some(path_var) = search_path {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            searched_path_entries += 1;
            let candidate = dir.join(PASTA_BINARY_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(PastaNetnsError::PastaBinaryNotFound {
        searched_override: None,
        searched_path_entries,
    })
}

/// Resolve `pasta` availability according to `mode`, failing closed unless
/// `allow_host_fallback` is `true` (emitting `PastaFallbackReport`) or
/// `FodNetworkIsolationMode::HostUnisolated` was explicitly selected.
pub fn resolve_pasta_binary_for_mode(
    mode: &FodNetworkIsolationMode,
    search_path: Option<&OsStr>,
) -> Result<PastaBinaryResolution, PastaNetnsError> {
    match mode {
        FodNetworkIsolationMode::HostUnisolated => Ok(PastaBinaryResolution::ExplicitHostUnisolated),
        FodNetworkIsolationMode::Pasta {
            pasta_binary,
            allow_host_fallback,
        } => match resolve_pasta_binary(pasta_binary.as_deref(), search_path) {
            Ok(resolved) => Ok(PastaBinaryResolution::Resolved(resolved)),
            Err(PastaNetnsError::PastaBinaryNotFound {
                searched_override,
                searched_path_entries,
            }) if *allow_host_fallback => {
                let reason = format!(
                    "pasta binary not found (override: {searched_override:?}, PATH entries searched: \
                     {searched_path_entries}); falling back to unisolated host network namespace because \
                     allow_host_fallback=true"
                );
                let mitigation = AbstractSocketMitigation::unisolated(
                    "pasta binary unavailable and allow_host_fallback=true; abstract Unix domain \
                     sockets (@socket) are NOT isolated from the host",
                );
                Ok(PastaBinaryResolution::HostFallback(PastaFallbackReport {
                    warning: "WARNING: FOD running without pasta network namespace isolation \
                              (host loopback and abstract sockets exposed)"
                        .to_string(),
                    reason,
                    searched_override,
                    searched_path_entries,
                    abstract_socket_mitigation: mitigation,
                }))
            }
            Err(err) => Err(err),
        },
    }
}

fn validate_command_and_args(command_and_args: &[String]) -> Result<(), PastaNetnsError> {
    if command_and_args.is_empty() || command_and_args[0].is_empty() {
        return Err(PastaNetnsError::EmptyCommand);
    }
    Ok(())
}

fn deduplicate_dns_servers(dns_servers: &[IpAddr]) -> Result<Vec<IpAddr>, PastaNetnsError> {
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::with_capacity(dns_servers.len());
    for &server in dns_servers {
        if seen.insert(server) {
            deduped.push(server);
        }
    }
    if deduped.len() > MAX_DNS_NAMESERVERS {
        return Err(PastaNetnsError::TooManyDnsServers {
            count: deduped.len(),
            max: MAX_DNS_NAMESERVERS,
        });
    }
    Ok(deduped)
}

fn plan_dns_forward_diagnostics(isolated: bool, dns_servers: &[IpAddr]) -> (Option<IpAddr>, Vec<IpAddr>, Vec<String>) {
    if !isolated || dns_servers.is_empty() {
        return (None, Vec::new(), Vec::new());
    }
    let primary = dns_servers[0];
    let remaining = dns_servers[1..].to_vec();
    let diagnostics = if remaining.is_empty() {
        Vec::new()
    } else {
        let extra_list = remaining.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        vec![format!(
            "pasta accepts at most one --dns-forward guest IP; forwarding {primary} and recording {} additional \
             nameserver(s) in diagnostics only: {extra_list}",
            remaining.len()
        )]
    };
    (Some(primary), remaining, diagnostics)
}

fn build_pasta_argv(
    forwarded_ports: &[u16],
    active_dns_forward: Option<IpAddr>,
    command_and_args: &[String],
) -> Vec<String> {
    debug_assert!(!command_and_args.is_empty(), "command_and_args must not be empty");
    debug_assert!(
        forwarded_ports.len() <= MAX_FORWARDED_PROXY_PORTS,
        "forwarded_ports must respect MAX_FORWARDED_PROXY_PORTS"
    );

    let mut args = vec![
        "--config-net".to_string(),
        "--quiet".to_string(),
        "--no-map-gw".to_string(),
        "-t".to_string(),
        "none".to_string(),
        "-u".to_string(),
        "none".to_string(),
    ];

    if forwarded_ports.is_empty() {
        args.push("-T".to_string());
        args.push("none".to_string());
    } else {
        for &port in forwarded_ports {
            args.push("-T".to_string());
            args.push(port.to_string());
        }
    }

    args.push("-U".to_string());
    args.push("none".to_string());

    if let Some(dns_ip) = active_dns_forward {
        args.push("--dns-forward".to_string());
        args.push(dns_ip.to_string());
    }

    args.push("--".to_string());
    args.extend(command_and_args.iter().cloned());
    args
}

fn has_missing_host_after_userinfo(trimmed: &str) -> bool {
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    authority
        .rsplit_once('@')
        .is_some_and(|(_, host_port)| host_port.is_empty() || host_port.starts_with(':'))
}

fn is_schemeless_proxy_authority(trimmed: &str) -> bool {
    if trimmed.contains("://") || trimmed.starts_with('/') {
        return false;
    }
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return false;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((addr, after_bracket)) = rest.split_once(']') else {
            return false;
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return after_bracket.is_empty()
            || after_bracket
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    }
    if host_port.parse::<Ipv4Addr>().is_ok()
        || host_port.eq_ignore_ascii_case("localhost")
        || host_port.eq_ignore_ascii_case("localhost.")
    {
        return true;
    }
    if let Some((host, port)) = host_port.rsplit_once(':') {
        return !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        "socks" | "socks4" | "socks4a" | "socks5" | "socks5h" => Some(1080),
        _ => None,
    }
}

fn classify_and_format_host(host: &Host<&str>) -> (bool, String) {
    match host {
        Host::Ipv4(addr) => (addr.is_loopback(), addr.to_string()),
        Host::Ipv6(addr) => {
            let is_loopback = addr.is_loopback() || addr.to_ipv4_mapped().is_some_and(|mapped| mapped.is_loopback());
            (is_loopback, format!("[{addr}]"))
        }
        Host::Domain(domain) => {
            // Note: for non-special schemes such as `socks5://127.0.0.1:1080`, WHATWG URL
            // parsing yields `Host::Domain("127.0.0.1")` instead of `Host::Ipv4`.
            if let Ok(ipv4) = domain.parse::<Ipv4Addr>() {
                return (ipv4.is_loopback(), ipv4.to_string());
            }
            let is_localhost = domain.eq_ignore_ascii_case("localhost") || domain.eq_ignore_ascii_case("localhost.");
            (is_localhost, domain.to_ascii_lowercase())
        }
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    use super::*;

    fn cmd() -> Vec<String> {
        vec![
            "/bin/fetch".to_string(),
            "--url".to_string(),
            "https://example.com".to_string(),
        ]
    }

    #[test]
    fn default_mode_is_fail_closed_pasta() {
        let mode = FodNetworkIsolationMode::default();
        assert_eq!(mode, FodNetworkIsolationMode::Pasta {
            pasta_binary: None,
            allow_host_fallback: false,
        });
    }

    #[test]
    fn no_proxy_blocks_all_host_loopback_and_records_cve_mitigation() {
        let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &[], &cmd()).unwrap();
        assert!(spec.uses_pasta());
        assert!(spec.blocks_all_host_loopback());
        assert!(spec.forwarded_ports.is_empty());
        assert_eq!(spec.pasta_args, vec![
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
            "/bin/fetch",
            "--url",
            "https://example.com",
        ]);
        assert!(spec.abstract_socket_mitigation.isolated_netns);
        assert_eq!(spec.abstract_socket_mitigation.mitigated_cves, vec!["CVE-2024-27297", "CVE-2025-46416",]);
    }

    #[test]
    fn socks5_ipv4_non_special_scheme_detects_loopback() {
        let env = vec![("all_proxy".to_string(), "socks5://127.0.1.9".to_string())];
        let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &env, &[], &cmd()).unwrap();
        assert_eq!(spec.forwarded_ports, vec![1080]);
        assert_eq!(spec.loopback_proxies.len(), 1);
        assert_eq!(spec.loopback_proxies[0].host, "127.0.1.9");
        assert_eq!(spec.loopback_proxies[0].redacted_url, "socks5://127.0.1.9:1080");
    }

    #[test]
    fn dns_forward_servers_deduplicate_preserving_order_and_reject_excess() {
        let dns = vec![
            IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2)),
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x53)),
            IpAddr::V4(Ipv4Addr::new(10, 53, 0, 2)),
        ];
        let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &dns, &cmd()).unwrap();
        assert_eq!(spec.dns_servers, vec![dns[0], dns[1]]);
        assert_eq!(spec.active_dns_forward, Some(dns[0]));
        assert_eq!(spec.unforwarded_dns_servers, vec![dns[1]]);
        assert_eq!(spec.dns_forward_diagnostics.len(), 1);
        assert!(spec.dns_forward_diagnostics[0].contains("2001:db8::53"));
        let dns_flags: Vec<&str> =
            spec.pasta_args.windows(2).filter(|w| w[0] == "--dns-forward").map(|w| w[1].as_str()).collect();
        assert_eq!(dns_flags, vec!["10.53.0.2"]);

        let too_many: Vec<IpAddr> = (1..=9).map(|octet| IpAddr::V4(Ipv4Addr::new(10, 0, 0, octet))).collect();
        let err = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &too_many, &cmd()).unwrap_err();
        assert_eq!(err, PastaNetnsError::TooManyDnsServers {
            count: 9,
            max: MAX_DNS_NAMESERVERS,
        });
    }

    #[test]
    fn empty_command_is_rejected() {
        let err = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &[], &[]).unwrap_err();
        assert_eq!(err, PastaNetnsError::EmptyCommand);
        let err = plan_pasta_fod_launch(&FodNetworkIsolationMode::default(), &[], &[], &[String::new()]).unwrap_err();
        assert_eq!(err, PastaNetnsError::EmptyCommand);
    }

    #[test]
    fn host_unisolated_mode_records_unisolated_mitigation() {
        let spec = plan_pasta_fod_launch(&FodNetworkIsolationMode::HostUnisolated, &[], &[], &cmd()).unwrap();
        assert!(!spec.uses_pasta());
        assert!(spec.pasta_args.is_empty());
        assert!(!spec.abstract_socket_mitigation.isolated_netns);
        assert!(spec.abstract_socket_mitigation.mitigated_cves.is_empty());

        let (invocation, report) = spec.resolve_with_report(None).unwrap();
        assert!(matches!(invocation, ResolvedPastaInvocation::HostDirect {
            fallback_report: None,
            ..
        }));
        assert!(!report.isolated_netns);
        assert!(!report.host_loopback_blocked);
        assert!(report.fallback_report.is_none());
    }
}
