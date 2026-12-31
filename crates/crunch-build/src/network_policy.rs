use std::net::IpAddr;
use std::path::Path;

use nix_compat::derivation::Derivation;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::CAHashMode;
use snix_build::buildservice::SandboxDnsConfig;

use crate::fod::FodNetworkIsolationMode;
use crate::fod::PastaFodPlan;
use crate::fod::default_fod_isolation_report;
use crate::fod::is_fixed_output_derivation;
use crate::fod::plan_fod_pasta_isolation;
use crate::pasta_netns::PastaIsolationReport;
use crate::pasta_netns::PastaNetnsError;
use crate::pasta_netns::plan_pasta_fod_launch;

const FETCH_BUILDER_SELECTOR: &str = "builtin:fetchurl";
const OUTPUT_NAME_OUT: &str = "out";
const ENV_NAME: &str = "name";
const ENV_URL: &str = "url";
pub const ENV_NETWORK_CAPABILITY: &str = "__mantle_network_capability";
pub const ENV_NETWORK_POLICY_BASIS: &str = "__mantle_network_policy_basis";
pub const ENV_NETWORK_AUDIT_CLASS: &str = "__mantle_network_audit_class";
pub const ENV_NETWORK_DNS_POLICY: &str = "__mantle_network_dns_policy";
pub const ENV_NETWORK_DNS_NAMESERVERS: &str = "__mantle_network_dns_nameservers";
pub const ENV_NETWORK_DNS_SEARCH: &str = "__mantle_network_dns_search";
pub const NETWORK_CAPABILITY_BUILD_TIME: &str = "build-time-network";
pub const NETWORK_DNS_POLICY_EXPLICIT: &str = "explicit";
pub const NETWORK_DNS_POLICY_HOST_SNAPSHOT: &str = "host-snapshot";
const DEFAULT_HOST_RESOLV_CONF_PATH: &str = "/etc/resolv.conf";
pub const NETWORK_MODE_OFFLINE: &str = "offline";
pub const NETWORK_MODE_FIXED_OUTPUT_FETCHER: &str = "fixed-output-fetcher";
pub const NETWORK_MODE_COMPATIBILITY_CAPABILITY: &str = "compatibility-capability";
pub const NETWORK_RESULT_DENIED: &str = "denied";
pub const NETWORK_RESULT_ALLOWED: &str = "allowed";
pub const NETWORK_RESULT_BLOCKED: &str = "blocked";
const UNKNOWN_ACTION_NAME: &str = "<unnamed>";
pub const NETWORK_RETRY_POLICY_BOUNDED_TRANSIENT_FETCH: &str = "bounded-transient-fetch-retry";
const HASH_MODE_FLAT: &str = "flat";
const HASH_MODE_RECURSIVE: &str = "recursive";
const HASH_MODE_TEXT: &str = "text";
const DENY_BY_DEFAULT_DIAGNOSTIC: &str = "ordinary derivation network access is denied by default";
const MISSING_POLICY_BASIS_DIAGNOSTIC: &str = "declared network capability is missing policy basis";
const MISSING_AUDIT_CLASS_DIAGNOSTIC: &str = "declared network capability is missing audit class";
const MISSING_DNS_POLICY_DIAGNOSTIC: &str = "declared network capability is missing explicit DNS policy";
const UNSUPPORTED_DNS_POLICY_DIAGNOSTIC: &str = "declared network DNS policy must be 'explicit' or 'host-snapshot'";
const INVALID_CAPABILITY_DIAGNOSTIC: &str = "declared network capability is unsupported";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatibilityNetworkPolicy {
    DenyAll,
    AllowDeclared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedOutputNetworkDeclaration {
    pub url: Option<String>,
    pub hash: Option<String>,
    pub mode: Option<String>,
    pub retry_policy: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildNetworkPolicyReport {
    pub action_name: String,
    pub mode: String,
    pub result: String,
    pub capability: Option<String>,
    pub policy_basis: Option<String>,
    pub audit_class: Option<String>,
    pub dns_policy: Option<String>,
    pub dns_nameservers: Option<Vec<String>>,
    pub fixed_output: Option<FixedOutputNetworkDeclaration>,
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildNetworkPolicyPlan {
    pub allow_network: bool,
    pub dns_config: Option<SandboxDnsConfig>,
    pub report: BuildNetworkPolicyReport,
    pub fod_isolation: Option<PastaIsolationReport>,
}

impl BuildNetworkPolicyPlan {
    /// Return the planned per-FOD `pasta` network namespace isolation report, if any.
    pub fn fod_isolation_report(&self) -> Option<&PastaIsolationReport> {
        self.fod_isolation.as_ref()
    }

    /// Recompute the per-FOD network isolation audit report for an explicit isolation mode
    /// and environment variable snapshot.
    ///
    /// Offline plans (`allow_network == false`) remain without a `pasta` report because they
    /// run completely unshared from networking.
    pub fn with_fod_isolation_mode(
        mut self,
        mode: &FodNetworkIsolationMode,
        env_vars: &[(String, String)],
    ) -> Result<Self, PastaNetnsError> {
        if !self.allow_network {
            self.fod_isolation = None;
            return Ok(self);
        }
        let dns_servers = self.dns_nameservers();
        let report = PastaIsolationReport::from_mode_and_env(mode, env_vars, &dns_servers)?;
        self.fod_isolation = Some(report);
        Ok(self)
    }

    /// Build a concrete `PastaFodPlan` for executing a network-enabled action inside an
    /// isolated `pasta` network namespace (or explicitly unisolated host mode).
    pub fn plan_fod_network_isolation(
        &self,
        mode: &FodNetworkIsolationMode,
        env_vars: &[(String, String)],
        command_and_args: &[String],
    ) -> Result<PastaFodPlan, PastaNetnsError> {
        if !self.allow_network {
            return Err(PastaNetnsError::NetworkDisabledForAction {
                action_name: self.report.action_name.clone(),
            });
        }
        let dns_servers = self.dns_nameservers();
        let launch_spec = plan_pasta_fod_launch(mode, env_vars, &dns_servers, command_and_args)?;
        Ok(PastaFodPlan::from_launch_spec(self.report.action_name.clone(), launch_spec))
    }

    /// Build a concrete `PastaFodPlan` for executing a fixed-output derivation inside an
    /// isolated `pasta` network namespace, merging host and derivation proxy env vars.
    pub fn plan_fod_derivation_isolation(
        &self,
        derivation: &Derivation,
        mode: &FodNetworkIsolationMode,
        host_proxy_env: &[(String, String)],
        command_and_args: &[String],
    ) -> Result<PastaFodPlan, PastaNetnsError> {
        if !self.allow_network {
            return Err(PastaNetnsError::NetworkDisabledForAction {
                action_name: self.report.action_name.clone(),
            });
        }
        let dns_servers = self.dns_nameservers();
        plan_fod_pasta_isolation(derivation, mode, host_proxy_env, &dns_servers, command_and_args)
    }

    fn dns_nameservers(&self) -> Vec<IpAddr> {
        self.dns_config.as_ref().map(|config| config.nameservers.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPolicyDenied {
    pub action_name: String,
    pub capability: Option<String>,
    pub diagnostic: String,
    pub report: Box<BuildNetworkPolicyReport>,
}

pub fn plan_network_policy(
    derivation: &Derivation,
    compatibility_policy: CompatibilityNetworkPolicy,
) -> Result<BuildNetworkPolicyPlan, NetworkPolicyDenied> {
    plan_network_policy_with_host_resolv_conf(
        derivation,
        compatibility_policy,
        Path::new(DEFAULT_HOST_RESOLV_CONF_PATH),
    )
}

fn plan_network_policy_with_host_resolv_conf(
    derivation: &Derivation,
    compatibility_policy: CompatibilityNetworkPolicy,
    host_resolv_conf_path: &Path,
) -> Result<BuildNetworkPolicyPlan, NetworkPolicyDenied> {
    debug_assert!(!derivation.builder.is_empty(), "builder must not be empty");
    debug_assert!(!derivation.outputs.is_empty(), "derivation must declare outputs");

    let action_name = action_name(derivation);
    let capability = env_string(derivation, ENV_NETWORK_CAPABILITY)?;
    if is_fixed_output_fetcher(derivation) {
        return fixed_output_fetcher_plan(derivation, action_name, capability);
    }
    match capability {
        None => Ok(offline_plan(action_name)),
        Some(capability) => {
            compatibility_plan(derivation, compatibility_policy, action_name, capability, host_resolv_conf_path)
        }
    }
}

pub fn is_fixed_output_fetcher(derivation: &Derivation) -> bool {
    let Some(output) = derivation.outputs.get(OUTPUT_NAME_OUT) else {
        return false;
    };
    derivation.builder == FETCH_BUILDER_SELECTOR
        && derivation.outputs.len() == 1
        && output.is_fixed()
        && is_fixed_output_derivation(derivation)
}

fn fixed_output_fetcher_plan(
    derivation: &Derivation,
    action_name: String,
    capability: Option<String>,
) -> Result<BuildNetworkPolicyPlan, NetworkPolicyDenied> {
    let fod_isolation = default_fod_isolation_report(derivation)
        .map_err(|error| denied(action_name.clone(), capability.clone(), &error.to_string()))?;
    Ok(BuildNetworkPolicyPlan {
        allow_network: true,
        dns_config: None,
        report: BuildNetworkPolicyReport {
            action_name,
            mode: NETWORK_MODE_FIXED_OUTPUT_FETCHER.to_string(),
            result: NETWORK_RESULT_ALLOWED.to_string(),
            capability,
            policy_basis: Some("declared fixed-output fetcher".to_string()),
            audit_class: Some("fixed-output-source-acquisition".to_string()),
            dns_policy: None,
            dns_nameservers: None,
            fixed_output: Some(fixed_output_declaration(derivation)),
            diagnostic: None,
        },
        fod_isolation: Some(fod_isolation),
    })
}

fn offline_plan(action_name: String) -> BuildNetworkPolicyPlan {
    BuildNetworkPolicyPlan {
        allow_network: false,
        dns_config: None,
        report: BuildNetworkPolicyReport {
            action_name,
            mode: NETWORK_MODE_OFFLINE.to_string(),
            result: NETWORK_RESULT_DENIED.to_string(),
            capability: None,
            policy_basis: Some(DENY_BY_DEFAULT_DIAGNOSTIC.to_string()),
            audit_class: None,
            dns_policy: None,
            dns_nameservers: None,
            fixed_output: None,
            diagnostic: None,
        },
        fod_isolation: None,
    }
}

fn compatibility_plan(
    derivation: &Derivation,
    compatibility_policy: CompatibilityNetworkPolicy,
    action_name: String,
    capability: String,
    host_resolv_conf_path: &Path,
) -> Result<BuildNetworkPolicyPlan, NetworkPolicyDenied> {
    assert!(!action_name.is_empty(), "network policy action name must not be empty");
    assert!(!capability.is_empty(), "network capability must not be empty");
    if capability != NETWORK_CAPABILITY_BUILD_TIME {
        return Err(denied(action_name, Some(capability), INVALID_CAPABILITY_DIAGNOSTIC));
    }
    let policy_basis = required_env_string(derivation, RequiredNetworkEnvironment {
        key: ENV_NETWORK_POLICY_BASIS,
        action_name: &action_name,
        capability: &capability,
        missing_diagnostic: MISSING_POLICY_BASIS_DIAGNOSTIC,
    })?;
    let audit_class = required_env_string(derivation, RequiredNetworkEnvironment {
        key: ENV_NETWORK_AUDIT_CLASS,
        action_name: &action_name,
        capability: &capability,
        missing_diagnostic: MISSING_AUDIT_CLASS_DIAGNOSTIC,
    })?;
    if compatibility_policy == CompatibilityNetworkPolicy::DenyAll {
        return Err(denied_with_scope(
            action_name,
            Some(capability),
            Some(policy_basis),
            Some(audit_class),
            DENY_BY_DEFAULT_DIAGNOSTIC,
        ));
    }
    let (dns_policy, dns_config) = resolve_sandbox_dns_policy(SandboxDnsPolicyContext {
        derivation,
        action_name: &action_name,
        capability: &capability,
        policy_basis: &policy_basis,
        audit_class: &audit_class,
        host_resolv_conf_path,
    })?;
    let dns_nameservers = dns_config.nameservers.iter().map(ToString::to_string).collect();
    Ok(BuildNetworkPolicyPlan {
        allow_network: true,
        dns_config: Some(dns_config),
        report: BuildNetworkPolicyReport {
            action_name,
            mode: NETWORK_MODE_COMPATIBILITY_CAPABILITY.to_string(),
            result: NETWORK_RESULT_ALLOWED.to_string(),
            capability: Some(capability),
            policy_basis: Some(policy_basis),
            audit_class: Some(audit_class),
            dns_policy: Some(dns_policy),
            dns_nameservers: Some(dns_nameservers),
            fixed_output: None,
            diagnostic: None,
        },
        fod_isolation: None,
    })
}

struct SandboxDnsPolicyContext<'a> {
    derivation: &'a Derivation,
    action_name: &'a str,
    capability: &'a str,
    policy_basis: &'a str,
    audit_class: &'a str,
    host_resolv_conf_path: &'a Path,
}

fn resolve_sandbox_dns_policy(
    context: SandboxDnsPolicyContext<'_>,
) -> Result<(String, SandboxDnsConfig), NetworkPolicyDenied> {
    assert!(!context.action_name.is_empty(), "DNS policy action name must not be empty");
    assert!(!context.capability.is_empty(), "DNS policy capability must not be empty");
    let deny = |diagnostic: &str| {
        denied_with_scope(
            context.action_name.to_string(),
            Some(context.capability.to_string()),
            Some(context.policy_basis.to_string()),
            Some(context.audit_class.to_string()),
            diagnostic,
        )
    };
    let Some(dns_policy) = env_string(context.derivation, ENV_NETWORK_DNS_POLICY)? else {
        return Err(deny(MISSING_DNS_POLICY_DIAGNOSTIC));
    };
    match dns_policy.as_str() {
        NETWORK_DNS_POLICY_EXPLICIT => {
            let Some(raw_nameservers) = env_string(context.derivation, ENV_NETWORK_DNS_NAMESERVERS)? else {
                return Err(deny("explicit DNS policy requires __mantle_network_dns_nameservers"));
            };
            let nameservers = parse_nameserver_list(&raw_nameservers).map_err(|error| deny(&error))?;
            let search_domains = match env_string(context.derivation, ENV_NETWORK_DNS_SEARCH)? {
                Some(raw_search) => parse_token_list(&raw_search),
                None => Vec::new(),
            };
            let config = SandboxDnsConfig::new(nameservers, search_domains).map_err(|error| deny(&error))?;
            Ok((dns_policy, config))
        }
        NETWORK_DNS_POLICY_HOST_SNAPSHOT => {
            if env_string(context.derivation, ENV_NETWORK_DNS_NAMESERVERS)?.is_some()
                || env_string(context.derivation, ENV_NETWORK_DNS_SEARCH)?.is_some()
            {
                return Err(deny("host-snapshot DNS policy forbids explicit nameserver or search overrides"));
            }
            let config =
                SandboxDnsConfig::from_host_resolv_conf(context.host_resolv_conf_path).map_err(|error| deny(&error))?;
            Ok((dns_policy, config))
        }
        _ => Err(deny(UNSUPPORTED_DNS_POLICY_DIAGNOSTIC)),
    }
}

fn parse_token_list(raw: &str) -> Vec<String> {
    raw.split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_nameserver_list(raw: &str) -> Result<Vec<IpAddr>, String> {
    let tokens = parse_token_list(raw);
    if tokens.is_empty() {
        return Err("explicit DNS policy requires at least one nameserver IP".to_string());
    }
    let mut nameservers = Vec::with_capacity(tokens.len());
    for token in tokens {
        let addr = token.parse::<IpAddr>().map_err(|_| format!("invalid DNS nameserver IP {token:?}"))?;
        nameservers.push(addr);
    }
    Ok(nameservers)
}

fn fixed_output_declaration(derivation: &Derivation) -> FixedOutputNetworkDeclaration {
    let ca_hash = derivation.outputs.get(OUTPUT_NAME_OUT).and_then(|output| output.ca_hash.as_ref());
    FixedOutputNetworkDeclaration {
        url: env_string(derivation, ENV_URL).ok().flatten(),
        hash: ca_hash.map(CAHash::to_nix_nixbase32_string),
        mode: ca_hash.map(ca_hash_mode_string),
        retry_policy: NETWORK_RETRY_POLICY_BOUNDED_TRANSIENT_FETCH.to_string(),
    }
}

fn ca_hash_mode_string(hash: &CAHash) -> String {
    match hash.mode() {
        CAHashMode::Flat => HASH_MODE_FLAT,
        CAHashMode::Nar => HASH_MODE_RECURSIVE,
        CAHashMode::Text => HASH_MODE_TEXT,
    }
    .to_string()
}

struct RequiredNetworkEnvironment<'a> {
    key: &'a str,
    action_name: &'a str,
    capability: &'a str,
    missing_diagnostic: &'a str,
}

fn required_env_string(
    derivation: &Derivation,
    required: RequiredNetworkEnvironment<'_>,
) -> Result<String, NetworkPolicyDenied> {
    match env_string(derivation, required.key)? {
        Some(value) => Ok(value),
        None => Err(denied(
            required.action_name.to_string(),
            Some(required.capability.to_string()),
            required.missing_diagnostic,
        )),
    }
}

fn env_string(derivation: &Derivation, key: &str) -> Result<Option<String>, NetworkPolicyDenied> {
    let Some(value) = derivation.environment.get(key) else {
        return Ok(None);
    };
    let bytes: &[u8] = value.as_ref();
    let Ok(value) = std::str::from_utf8(bytes) else {
        return Err(denied(action_name(derivation), Some(key.to_string()), "network policy field is not UTF-8"));
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

fn action_name(derivation: &Derivation) -> String {
    env_string(derivation, ENV_NAME).ok().flatten().unwrap_or_else(|| UNKNOWN_ACTION_NAME.to_string())
}

fn denied(action_name: String, capability: Option<String>, diagnostic: &str) -> NetworkPolicyDenied {
    denied_with_scope(action_name, capability, None, None, diagnostic)
}

fn denied_with_scope(
    action_name: String,
    capability: Option<String>,
    policy_basis: Option<String>,
    audit_class: Option<String>,
    diagnostic: &str,
) -> NetworkPolicyDenied {
    NetworkPolicyDenied {
        action_name: action_name.clone(),
        capability: capability.clone(),
        diagnostic: diagnostic.to_string(),
        report: Box::new(BuildNetworkPolicyReport {
            action_name,
            mode: NETWORK_MODE_COMPATIBILITY_CAPABILITY.to_string(),
            result: NETWORK_RESULT_BLOCKED.to_string(),
            capability,
            policy_basis,
            audit_class,
            dns_policy: None,
            dns_nameservers: None,
            fixed_output: None,
            diagnostic: Some(diagnostic.to_string()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use bstr::BString;
    use nix_compat::derivation::Derivation;
    use nix_compat::derivation::Output;
    use nix_compat::nixhash::CAHash;
    use nix_compat::nixhash::NixHash;

    use super::*;

    const SHA256_BYTE: u8 = 0xBB;

    fn ordinary_derivation() -> Derivation {
        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: None,
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "ordinary".into());
        environment.insert("builder".to_string(), "/bin/sh".into());
        environment.insert("out".to_string(), "".into());
        Derivation {
            arguments: vec!["-c".to_string(), "echo ok > $out".to_string()],
            builder: "/bin/sh".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "x86_64-linux".to_string(),
        }
    }

    fn fetcher_derivation() -> Derivation {
        let mut derivation = ordinary_derivation();
        derivation.builder = FETCH_BUILDER_SELECTOR.to_string();
        derivation.system = "builtin".to_string();
        derivation.arguments.clear();
        derivation.environment.insert("name".to_string(), "fetch".into());
        derivation.environment.insert("url".to_string(), "https://example.com/src.tar.gz".into());
        derivation.outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: Some(CAHash::Flat(NixHash::Sha256([SHA256_BYTE; 32]))),
        });
        derivation
    }

    fn declare_network_capability(derivation: &mut Derivation) {
        derivation
            .environment
            .insert(ENV_NETWORK_CAPABILITY.to_string(), NETWORK_CAPABILITY_BUILD_TIME.into());
        derivation
            .environment
            .insert(ENV_NETWORK_POLICY_BASIS.to_string(), "compat-policy:legacy-upstream".into());
        derivation.environment.insert(ENV_NETWORK_AUDIT_CLASS.to_string(), "legacy-network-build".into());
        derivation
            .environment
            .insert(ENV_NETWORK_DNS_POLICY.to_string(), NETWORK_DNS_POLICY_EXPLICIT.into());
        derivation.environment.insert(ENV_NETWORK_DNS_NAMESERVERS.to_string(), "10.53.0.2".into());
        derivation.environment.insert(ENV_NETWORK_DNS_SEARCH.to_string(), "corp.internal".into());
    }

    #[test]
    fn ordinary_derivation_is_offline_by_default() {
        let derivation = ordinary_derivation();
        let plan = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap();

        assert!(!plan.allow_network);
        assert_eq!(plan.report.mode, NETWORK_MODE_OFFLINE);
        assert_eq!(plan.report.result, NETWORK_RESULT_DENIED);
        assert_eq!(plan.report.policy_basis.as_deref(), Some(DENY_BY_DEFAULT_DIAGNOSTIC));
        assert!(plan.report.fixed_output.is_none());
    }

    #[test]
    fn fixed_output_fetcher_reports_declared_network_boundary() {
        let derivation = fetcher_derivation();
        let plan = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap();
        let fixed = plan.report.fixed_output.as_ref().expect("fixed output declaration");

        assert!(plan.allow_network);
        assert_eq!(plan.report.mode, NETWORK_MODE_FIXED_OUTPUT_FETCHER);
        assert_eq!(plan.report.result, NETWORK_RESULT_ALLOWED);
        assert_eq!(fixed.url.as_deref(), Some("https://example.com/src.tar.gz"));
        assert_eq!(fixed.mode.as_deref(), Some(HASH_MODE_FLAT));
        assert!(fixed.hash.as_deref().is_some_and(|hash| hash.starts_with("fixed:sha256:")));
        assert_eq!(fixed.retry_policy, NETWORK_RETRY_POLICY_BOUNDED_TRANSIENT_FETCH);
    }

    #[test]
    fn custom_fixed_output_builder_stays_offline() {
        let mut derivation = ordinary_derivation();
        derivation.outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: Some(CAHash::Flat(NixHash::Sha256([SHA256_BYTE; 32]))),
        });

        let plan = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap();

        assert!(!plan.allow_network);
        assert_eq!(plan.report.mode, NETWORK_MODE_OFFLINE);
        assert!(plan.report.fixed_output.is_none());
    }

    #[test]
    fn declared_network_capability_is_denied_without_compatibility_policy() {
        let mut derivation = ordinary_derivation();
        declare_network_capability(&mut derivation);

        let error = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap_err();

        assert_eq!(error.action_name, "ordinary");
        assert_eq!(error.capability.as_deref(), Some(NETWORK_CAPABILITY_BUILD_TIME));
        assert_eq!(error.diagnostic, DENY_BY_DEFAULT_DIAGNOSTIC);
        assert_eq!(error.report.action_name, "ordinary");
        assert_eq!(error.report.result, NETWORK_RESULT_BLOCKED);
        assert_eq!(error.report.capability.as_deref(), Some(NETWORK_CAPABILITY_BUILD_TIME));
        assert_eq!(error.report.policy_basis.as_deref(), Some("compat-policy:legacy-upstream"));
        assert_eq!(error.report.audit_class.as_deref(), Some("legacy-network-build"));
    }

    #[test]
    fn allowed_compatibility_capability_reports_scope() {
        let mut derivation = ordinary_derivation();
        declare_network_capability(&mut derivation);

        let plan = plan_network_policy(&derivation, CompatibilityNetworkPolicy::AllowDeclared).unwrap();

        assert!(plan.allow_network);
        assert_eq!(plan.report.mode, NETWORK_MODE_COMPATIBILITY_CAPABILITY);
        assert_eq!(plan.report.capability.as_deref(), Some(NETWORK_CAPABILITY_BUILD_TIME));
        assert_eq!(plan.report.policy_basis.as_deref(), Some("compat-policy:legacy-upstream"));
        assert_eq!(plan.report.audit_class.as_deref(), Some("legacy-network-build"));
        assert_eq!(plan.report.dns_policy.as_deref(), Some(NETWORK_DNS_POLICY_EXPLICIT));
        assert_eq!(plan.report.dns_nameservers.as_deref(), Some(&["10.53.0.2".to_string()][..]));
        let dns = plan.dns_config.expect("explicit DNS config must be attached");
        assert_eq!(dns.render_resolv_conf().unwrap(), "nameserver 10.53.0.2\nsearch corp.internal\n");
    }

    #[test]
    fn compatibility_capability_requires_explicit_dns_policy_and_rejects_malformed_config() {
        let mut missing_policy = ordinary_derivation();
        declare_network_capability(&mut missing_policy);
        missing_policy.environment.remove(ENV_NETWORK_DNS_POLICY);
        let error = plan_network_policy(&missing_policy, CompatibilityNetworkPolicy::AllowDeclared).unwrap_err();
        assert_eq!(error.diagnostic, MISSING_DNS_POLICY_DIAGNOSTIC);

        let mut bad_ip = ordinary_derivation();
        declare_network_capability(&mut bad_ip);
        bad_ip.environment.insert(ENV_NETWORK_DNS_NAMESERVERS.to_string(), "not-an-ip".into());
        let error = plan_network_policy(&bad_ip, CompatibilityNetworkPolicy::AllowDeclared).unwrap_err();
        assert!(error.diagnostic.contains("invalid DNS nameserver IP"));

        let mut bad_mode = ordinary_derivation();
        declare_network_capability(&mut bad_mode);
        bad_mode.environment.insert(ENV_NETWORK_DNS_POLICY.to_string(), "public-default".into());
        let error = plan_network_policy(&bad_mode, CompatibilityNetworkPolicy::AllowDeclared).unwrap_err();
        assert_eq!(error.diagnostic, UNSUPPORTED_DNS_POLICY_DIAGNOSTIC);

        let temp = tempfile::tempdir().unwrap();
        let host_resolv = temp.path().join("resolv.conf");
        std::fs::write(&host_resolv, "nameserver 192.0.2.53\nsearch lab.internal\n").unwrap();
        let mut host_snapshot = ordinary_derivation();
        declare_network_capability(&mut host_snapshot);
        host_snapshot
            .environment
            .insert(ENV_NETWORK_DNS_POLICY.to_string(), NETWORK_DNS_POLICY_HOST_SNAPSHOT.into());
        host_snapshot.environment.remove(ENV_NETWORK_DNS_NAMESERVERS);
        host_snapshot.environment.remove(ENV_NETWORK_DNS_SEARCH);
        let plan = plan_network_policy_with_host_resolv_conf(
            &host_snapshot,
            CompatibilityNetworkPolicy::AllowDeclared,
            &host_resolv,
        )
        .unwrap();
        assert_eq!(plan.report.dns_policy.as_deref(), Some(NETWORK_DNS_POLICY_HOST_SNAPSHOT));
        assert_eq!(
            plan.dns_config.unwrap().render_resolv_conf().unwrap(),
            "nameserver 192.0.2.53\nsearch lab.internal\n"
        );
    }

    #[test]
    fn compatibility_capability_requires_policy_basis() {
        let mut derivation = ordinary_derivation();
        declare_network_capability(&mut derivation);
        derivation.environment.remove(ENV_NETWORK_POLICY_BASIS);

        let error = plan_network_policy(&derivation, CompatibilityNetworkPolicy::AllowDeclared).unwrap_err();

        assert_eq!(error.action_name, "ordinary");
        assert_eq!(error.capability.as_deref(), Some(NETWORK_CAPABILITY_BUILD_TIME));
        assert_eq!(error.diagnostic, MISSING_POLICY_BASIS_DIAGNOSTIC);
    }

    #[test]
    fn invalid_utf8_network_policy_field_fails_closed() {
        let mut derivation = ordinary_derivation();
        derivation.environment.insert(ENV_NETWORK_CAPABILITY.to_string(), BString::from(vec![0xFF]));

        let error = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap_err();

        assert_eq!(error.action_name, "ordinary");
        assert_eq!(error.capability.as_deref(), Some(ENV_NETWORK_CAPABILITY));
        assert_eq!(error.diagnostic, "network policy field is not UTF-8");
    }

    #[test]
    fn fixed_output_fetcher_defaults_to_fail_closed_pasta_isolation() {
        let derivation = fetcher_derivation();
        let plan = plan_network_policy(&derivation, CompatibilityNetworkPolicy::DenyAll).unwrap();
        let isolation = plan.fod_isolation_report().expect("FOD plan should attach pasta isolation report");

        assert_eq!(isolation.mode, FodNetworkIsolationMode::default());
        assert!(isolation.isolated_netns);
        assert!(isolation.host_loopback_blocked);
        assert!(isolation.forwarded_loopback_ports.is_empty());
        assert!(isolation.abstract_socket_mitigation.isolated_netns);
    }

    #[test]
    fn network_policy_plan_wires_fod_isolation_and_rejects_offline_planning() {
        let fetcher = fetcher_derivation();
        let plan = plan_network_policy(&fetcher, CompatibilityNetworkPolicy::DenyAll)
            .unwrap()
            .with_fod_isolation_mode(&FodNetworkIsolationMode::default(), &[(
                "HTTPS_PROXY".to_string(),
                "http://127.0.0.1:8118".to_string(),
            )])
            .unwrap();
        let isolation = plan.fod_isolation_report().unwrap();
        assert_eq!(isolation.forwarded_loopback_ports, vec![8118]);
        assert!(!isolation.host_loopback_blocked);

        let fod_plan = plan
            .plan_fod_network_isolation(
                &FodNetworkIsolationMode::default(),
                &[("HTTPS_PROXY".to_string(), "http://127.0.0.1:8118".to_string())],
                &["builtin:fetchurl".to_string()],
            )
            .unwrap();
        assert_eq!(fod_plan.action_name, "fetch");
        assert_eq!(fod_plan.launch_spec.forwarded_ports, vec![8118]);
        assert!(fod_plan.launch_spec.pasta_args.windows(2).any(|w| w == ["-T", "8118"]));

        let offline = plan_network_policy(&ordinary_derivation(), CompatibilityNetworkPolicy::DenyAll).unwrap();
        assert!(offline.fod_isolation_report().is_none());
        let err = offline
            .plan_fod_network_isolation(&FodNetworkIsolationMode::default(), &[], &["/bin/sh".to_string()])
            .unwrap_err();
        assert_eq!(err, PastaNetnsError::NetworkDisabledForAction {
            action_name: "ordinary".to_string(),
        });
    }
}
