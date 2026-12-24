//! Imperative shell and CLI for Layer 3 Unified Fleet CA Hyperstore (`mantle hyperstore`).
//!
//! Unifies `rust-rlib`, `nickel-eval`, `verus-z3`, and `lattice-memo` caches under one
//! Aspen CA Hyperstore with domain-separated BLAKE3 keys (`/v1/cas/objects/<payload_b3>` +
//! `/v1/cas/eval-cache/<derived_key>.json`) and fail-closed `staging -> 2-of-2 Ed25519
//! quorum -> trusted` promotion.

use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr as _;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::Parser;
use clap::Subcommand;
use crunch_rust_cache::cas_server::CasHealthStatus;
use crunch_rust_cache::load_fleet_cas_peers;
use crunch_rust_cache::load_ucan_token_from_env;
use crunch_rust_cache_core::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache_core::cas_http::CAS_METRICS_PATH;
use crunch_rust_cache_core::cas_http::CAS_OBJECTS_PREFIX;
use crunch_rust_cache_core::cas_http::CasKeyedNamespace;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::hyperstore_plane::HYPERSTORE_ENTRY_SCHEMA;
use crunch_rust_cache_core::hyperstore_plane::HYPERSTORE_QUORUM_CERT_SCHEMA;
use crunch_rust_cache_core::hyperstore_plane::HyperstoreDomain;
use crunch_rust_cache_core::hyperstore_plane::HyperstoreEntryEnvelope;
use crunch_rust_cache_core::hyperstore_plane::HyperstoreQuorumCertificate;
use crunch_rust_cache_core::hyperstore_plane::HyperstoreTier;
use crunch_rust_cache_core::hyperstore_plane::MIN_HYPERSTORE_QUORUM;
use crunch_rust_cache_core::hyperstore_plane::QuorumHostSignature;
use crunch_rust_cache_core::hyperstore_plane::VerifiedTrustedHyperstoreEnvelope;
use crunch_rust_cache_core::hyperstore_plane::build_quorum_certificate;
use crunch_rust_cache_core::hyperstore_plane::build_staging_envelope;
use crunch_rust_cache_core::hyperstore_plane::build_trusted_envelope;
use crunch_rust_cache_core::hyperstore_plane::derive_hyperstore_key;
use crunch_rust_cache_core::hyperstore_plane::sign_quorum_host_attestation;
use crunch_rust_cache_core::hyperstore_plane::validate_hyperstore_envelope;
use crunch_rust_cache_core::hyperstore_plane::verify_trusted_envelope;
use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

use crate::errors::RunError;

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 5;
const HTTP_GLOBAL_TIMEOUT_SECS: u64 = 30;
const MAX_ENVELOPE_BYTES: u64 = 1024 * 1024;
const MAX_SIGNING_KEY_FILE_BYTES: u64 = 4_096;
const ED25519_SEED_BYTES: usize = 32;
const ED25519_SEED_HEX_CHARS: usize = 64;
const ENV_CAS_PUT_TOKEN: &str = "MANTLE_CAS_PUT_TOKEN";

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Parser)]
#[command(
    name = "mantle hyperstore",
    about = "Unified Fleet CA Hyperstore with Ed25519 quorum promotion"
)]
struct HyperstoreCli {
    #[command(subcommand)]
    action: HyperstoreAction,
}

#[derive(Debug, Subcommand)]
enum HyperstoreAction {
    /// Store a payload blob and domain-separated Hyperstore envelope in Aspen CAS.
    Put {
        #[arg(long)]
        domain: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long = "cas-url")]
        cas_url: String,
        #[arg(long, default_value = "staging")]
        tier: String,
        #[arg(long)]
        host: Option<String>,
        #[arg(long = "quorum-cert")]
        quorum_cert: Option<PathBuf>,
        #[arg(long, default_value_t = MIN_HYPERSTORE_QUORUM)]
        quorum: usize,
        #[arg(long)]
        json: bool,
    },
    /// Fetch and fail-closed verify a Hyperstore envelope and payload blob from Aspen CAS.
    Get {
        #[arg(long)]
        domain: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long = "cas-url")]
        cas_url: String,
        #[arg(long, default_value = "trusted")]
        tier: String,
        #[arg(long = "peers-file")]
        peers_file: Option<PathBuf>,
        #[arg(long, default_value_t = MIN_HYPERSTORE_QUORUM)]
        quorum: usize,
        #[arg(long)]
        json: bool,
    },
    /// Create a host Ed25519 quorum signature over (domain, key, payload_blake3).
    Attest {
        #[arg(long)]
        domain: String,
        #[arg(long)]
        key: String,
        #[arg(long = "payload-blake3")]
        payload_blake3: String,
        #[arg(long)]
        host: String,
        #[arg(long = "signing-key")]
        signing_key: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Verify staging entry + >= quorum distinct-host Ed25519 attestations and promote to trusted.
    Promote {
        #[arg(long)]
        domain: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        attestations: PathBuf,
        #[arg(long = "cas-url")]
        cas_url: String,
        #[arg(long, default_value_t = MIN_HYPERSTORE_QUORUM)]
        quorum: usize,
        #[arg(long)]
        json: bool,
    },
    /// Query live Aspen CAS health and Prometheus metrics for the fleet Hyperstore.
    Stats {
        #[arg(long = "cas-url")]
        cas_url: String,
        #[arg(long)]
        json: bool,
    },
}

/// Request parameters for [`run_hyperstore_put`].
#[derive(Debug, Clone)]
pub struct HyperstorePutRequest {
    pub domain: HyperstoreDomain,
    pub key: String,
    pub file: PathBuf,
    pub cas_url: String,
    pub tier: HyperstoreTier,
    pub host: String,
    pub quorum_cert: Option<PathBuf>,
    pub min_quorum: usize,
}

/// Structured output emitted by `mantle hyperstore put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperstorePutReport {
    pub status: String,
    pub schema: String,
    pub cas_url: String,
    pub envelope: HyperstoreEntryEnvelope,
}

/// Request parameters for [`run_hyperstore_get`].
#[derive(Debug, Clone)]
pub struct HyperstoreGetRequest {
    pub domain: HyperstoreDomain,
    pub key: String,
    pub out: PathBuf,
    pub cas_url: String,
    pub tier: HyperstoreTier,
    pub peers_file: Option<PathBuf>,
    pub min_quorum: usize,
}

/// Structured output emitted by `mantle hyperstore get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperstoreGetReport {
    pub status: String,
    pub source_cas_url: String,
    pub out_path: String,
    pub verified_blake3: String,
    pub verified_bytes: u64,
    pub envelope: HyperstoreEntryEnvelope,
}

/// Request parameters for [`run_hyperstore_attest`].
#[derive(Debug, Clone)]
pub struct HyperstoreAttestRequest {
    pub domain: HyperstoreDomain,
    pub key: String,
    pub payload_blake3: String,
    pub host: String,
    pub signing_key: String,
    pub out: Option<PathBuf>,
}

/// Request parameters for [`run_hyperstore_promote`].
#[derive(Debug, Clone)]
pub struct HyperstorePromoteRequest {
    pub domain: HyperstoreDomain,
    pub key: String,
    pub attestations: PathBuf,
    pub cas_url: String,
    pub min_quorum: usize,
}

/// Structured output emitted by `mantle hyperstore promote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperstorePromoteReport {
    pub status: String,
    pub cas_url: String,
    pub staging_derived_key: String,
    pub trusted_derived_key: String,
    pub payload_blake3: String,
    pub quorum_threshold: usize,
    pub distinct_hosts: Vec<String>,
    pub envelope: HyperstoreEntryEnvelope,
}

/// Structured output emitted by `mantle hyperstore stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperstoreStatsReport {
    pub status: String,
    pub cas_url: String,
    pub supported_domains: Vec<String>,
    pub health: CasHealthStatus,
    pub metrics_prometheus: String,
}

#[derive(Debug, Deserialize)]
struct SignaturesWrapper {
    signatures: Vec<QuorumHostSignature>,
}

/// Fast-path entrypoint invoked from `cli::main` when the subcommand is `hyperstore`.
pub fn try_hyperstore_cli_main() -> Option<ExitCode> {
    let raw_args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.into_string().ok()).collect::<Option<Vec<_>>>()?;
    let (is_global_json, rest) = match raw_args.as_slice() {
        [cmd, rest @ ..] if cmd == "hyperstore" => (false, rest),
        [flag, cmd, rest @ ..] if flag == "--json" && cmd == "hyperstore" => (true, rest),
        _ => return None,
    };
    Some(run_hyperstore_cli_args(rest, is_global_json))
}

/// Parse and execute `mantle hyperstore <subcommand> ...` arguments.
pub fn run_hyperstore_cli_args(args: &[String], is_global_json: bool) -> ExitCode {
    let mut argv = Vec::with_capacity(args.len().saturating_add(1));
    argv.push("mantle hyperstore".to_string());
    argv.extend(args.iter().cloned());

    let parsed = match HyperstoreCli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(err) => {
            let code = if err.use_stderr() { 2 } else { 0 };
            let _ = err.print();
            return ExitCode::from(code);
        }
    };

    let is_json = is_global_json || action_wants_json(&parsed.action);
    match dispatch_hyperstore_action(parsed.action, is_json) {
        Ok(()) => ExitCode::from(0),
        Err(err) => {
            if is_json {
                eprintln!("{}", err.format_json());
            } else {
                eprintln!("hyperstore error: {err}");
            }
            err.exit_code()
        }
    }
}

fn action_wants_json(action: &HyperstoreAction) -> bool {
    match action {
        HyperstoreAction::Put { json, .. }
        | HyperstoreAction::Get { json, .. }
        | HyperstoreAction::Attest { json, .. }
        | HyperstoreAction::Promote { json, .. }
        | HyperstoreAction::Stats { json, .. } => *json,
    }
}

fn dispatch_hyperstore_action(action: HyperstoreAction, is_json: bool) -> Result<(), RunError> {
    match action {
        HyperstoreAction::Put {
            domain,
            key,
            file,
            cas_url,
            tier,
            host,
            quorum_cert,
            quorum,
            ..
        } => {
            let parsed_domain =
                HyperstoreDomain::from_str(&domain).map_err(|err| RunError::Build(format!("hyperstore put: {err}")))?;
            let parsed_tier =
                HyperstoreTier::from_str(&tier).map_err(|err| RunError::Build(format!("hyperstore put: {err}")))?;
            let report = run_hyperstore_put(&HyperstorePutRequest {
                domain: parsed_domain,
                key,
                file,
                cas_url,
                tier: parsed_tier,
                host: resolve_host(host.as_deref()),
                quorum_cert,
                min_quorum: quorum,
            })?;
            emit_put_report(&report, is_json)
        }
        HyperstoreAction::Get {
            domain,
            key,
            out,
            cas_url,
            tier,
            peers_file,
            quorum,
            ..
        } => {
            let parsed_domain =
                HyperstoreDomain::from_str(&domain).map_err(|err| RunError::Build(format!("hyperstore get: {err}")))?;
            let parsed_tier =
                HyperstoreTier::from_str(&tier).map_err(|err| RunError::Build(format!("hyperstore get: {err}")))?;
            let report = run_hyperstore_get(&HyperstoreGetRequest {
                domain: parsed_domain,
                key,
                out,
                cas_url,
                tier: parsed_tier,
                peers_file,
                min_quorum: quorum,
            })?;
            emit_get_report(&report, is_json)
        }
        HyperstoreAction::Attest {
            domain,
            key,
            payload_blake3,
            host,
            signing_key,
            out,
            ..
        } => {
            let parsed_domain = HyperstoreDomain::from_str(&domain)
                .map_err(|err| RunError::Build(format!("hyperstore attest: {err}")))?;
            let signature = run_hyperstore_attest(&HyperstoreAttestRequest {
                domain: parsed_domain,
                key,
                payload_blake3,
                host,
                signing_key,
                out,
            })?;
            emit_attest_report(&signature, is_json)
        }
        HyperstoreAction::Promote {
            domain,
            key,
            attestations,
            cas_url,
            quorum,
            ..
        } => {
            let parsed_domain = HyperstoreDomain::from_str(&domain)
                .map_err(|err| RunError::Build(format!("hyperstore promote: {err}")))?;
            let report = run_hyperstore_promote(&HyperstorePromoteRequest {
                domain: parsed_domain,
                key,
                attestations,
                cas_url,
                min_quorum: quorum,
            })?;
            emit_promote_report(&report, is_json)
        }
        HyperstoreAction::Stats { cas_url, .. } => {
            let report = run_hyperstore_stats(&cas_url)?;
            emit_stats_report(&report, is_json)
        }
    }
}

/// Execute `mantle hyperstore put`.
pub fn run_hyperstore_put(request: &HyperstorePutRequest) -> Result<HyperstorePutReport, RunError> {
    let base_url = normalize_cas_url(&request.cas_url)?;
    let payload = read_bounded_file(&request.file, u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX), "payload")?;
    let payload_blake3 = blake3::hash(&payload).to_hex().to_string();
    let payload_bytes = u64::try_from(payload.len())
        .map_err(|_| RunError::Build("hyperstore put: payload byte count overflow".to_string()))?;

    let envelope = match request.tier {
        HyperstoreTier::Staging => {
            if request.quorum_cert.is_some() {
                return Err(RunError::Build(
                    "hyperstore put: --quorum-cert is only valid with --tier trusted".to_string(),
                ));
            }
            build_staging_envelope(request.domain, &request.key, &payload_blake3, payload_bytes, &request.host)
                .map_err(|err| RunError::Build(format!("hyperstore put: {err}")))?
        }
        HyperstoreTier::Trusted => {
            let cert_path = request.quorum_cert.as_deref().ok_or_else(|| {
                RunError::Build(
                    "hyperstore put: --tier trusted requires --quorum-cert (cannot forge trusted entry)".to_string(),
                )
            })?;
            let cert_bytes = read_bounded_file(cert_path, MAX_ENVELOPE_BYTES, "quorum-cert")?;
            let cert: HyperstoreQuorumCertificate = serde_json::from_slice(&cert_bytes)
                .map_err(|err| RunError::Build(format!("hyperstore put: invalid quorum-cert JSON: {err}")))?;
            let raw_trusted = build_trusted_envelope(
                request.domain,
                &request.key,
                &payload_blake3,
                payload_bytes,
                &request.host,
                cert,
                request.min_quorum,
            )
            .map_err(|err| RunError::Build(format!("hyperstore put: quorum verification failed: {err}")))?;
            let verified: VerifiedTrustedHyperstoreEnvelope =
                verify_trusted_envelope(raw_trusted, request.domain, &request.key, request.min_quorum)
                    .map_err(|err| RunError::Build(format!("hyperstore put: trusted envelope seal failed: {err}")))?;
            verified.into_envelope()
        }
    };

    let agent = build_http_agent();
    let object_url = format!("{base_url}{CAS_OBJECTS_PREFIX}{}", envelope.payload_blake3);
    http_put_bytes(&agent, &object_url, "application/octet-stream", &payload)?;

    let envelope_bytes = serde_json::to_vec(&envelope)
        .map_err(|err| RunError::Internal(format!("hyperstore put: encode envelope: {err}")))?;
    let envelope_url = format!("{base_url}{}", CasKeyedNamespace::EvalCache.canonical_path(&envelope.derived_key));
    http_put_bytes(&agent, &envelope_url, "application/json", &envelope_bytes)?;

    assert_eq!(envelope.schema, HYPERSTORE_ENTRY_SCHEMA);
    assert_eq!(envelope.payload_blake3, payload_blake3);
    Ok(HyperstorePutReport {
        status: "stored".to_string(),
        schema: HYPERSTORE_ENTRY_SCHEMA.to_string(),
        cas_url: base_url,
        envelope,
    })
}

/// Execute `mantle hyperstore get`.
pub fn run_hyperstore_get(request: &HyperstoreGetRequest) -> Result<HyperstoreGetReport, RunError> {
    let candidate_urls = build_candidate_cas_urls(&request.cas_url, request.peers_file.as_deref())?;
    let derived_key = derive_hyperstore_key(request.domain, request.tier, &request.key);
    let envelope_path = CasKeyedNamespace::EvalCache.canonical_path(&derived_key);

    let agent = build_http_agent();
    let (source_url, envelope_bytes) =
        fetch_from_candidates(&agent, &candidate_urls, &envelope_path, MAX_ENVELOPE_BYTES)?.ok_or_else(|| {
            RunError::Build(format!(
                "hyperstore get: entry not found for domain={} tier={} key={} derived={derived_key}",
                request.domain, request.tier, request.key
            ))
        })?;

    let raw_envelope: HyperstoreEntryEnvelope = serde_json::from_slice(&envelope_bytes)
        .map_err(|err| RunError::Build(format!("hyperstore get: malformed envelope JSON: {err}")))?;
    let envelope = match request.tier {
        HyperstoreTier::Trusted => {
            let verified: VerifiedTrustedHyperstoreEnvelope =
                verify_trusted_envelope(raw_envelope, request.domain, &request.key, request.min_quorum).map_err(
                    |err| RunError::Build(format!("hyperstore get: trusted envelope verification failed: {err}")),
                )?;
            verified.into_envelope()
        }
        HyperstoreTier::Staging => {
            validate_hyperstore_envelope(
                &raw_envelope,
                request.domain,
                HyperstoreTier::Staging,
                &request.key,
                request.min_quorum,
            )
            .map_err(|err| RunError::Build(format!("hyperstore get: envelope verification failed: {err}")))?;
            raw_envelope
        }
    };

    let object_path = format!("{CAS_OBJECTS_PREFIX}{}", envelope.payload_blake3);
    let max_obj = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    let (_, payload) = fetch_from_candidates(&agent, &candidate_urls, &object_path, max_obj)?.ok_or_else(|| {
        RunError::Build(format!("hyperstore get: payload object missing: {}", envelope.payload_blake3))
    })?;

    verify_payload_matches_envelope(&payload, &envelope)?;
    atomic_write_bytes(&request.out, &payload)?;

    assert_eq!(envelope.derived_key, derived_key);
    assert!(request.out.is_file());
    Ok(HyperstoreGetReport {
        status: "ok".to_string(),
        source_cas_url: source_url,
        out_path: request.out.display().to_string(),
        verified_blake3: envelope.payload_blake3.clone(),
        verified_bytes: envelope.payload_bytes,
        envelope,
    })
}

/// Execute `mantle hyperstore attest`.
pub fn run_hyperstore_attest(request: &HyperstoreAttestRequest) -> Result<QuorumHostSignature, RunError> {
    let seed = load_ed25519_signing_seed(&request.signing_key)?;
    let signature =
        sign_quorum_host_attestation(request.domain, &request.key, &request.payload_blake3, &request.host, &seed)
            .map_err(|err| RunError::Build(format!("hyperstore attest: {err}")))?;

    if let Some(out_path) = request.out.as_deref() {
        let encoded = serde_json::to_vec_pretty(&signature)
            .map_err(|err| RunError::Internal(format!("hyperstore attest: encode json: {err}")))?;
        atomic_write_bytes(out_path, &encoded)?;
    }

    assert_eq!(signature.host, request.host);
    Ok(signature)
}

/// Execute `mantle hyperstore promote`.
pub fn run_hyperstore_promote(request: &HyperstorePromoteRequest) -> Result<HyperstorePromoteReport, RunError> {
    let base_url = normalize_cas_url(&request.cas_url)?;
    let signatures = load_attestation_signatures(&request.attestations)?;

    let staging_key = derive_hyperstore_key(request.domain, HyperstoreTier::Staging, &request.key);
    let staging_url = format!("{base_url}{}", CasKeyedNamespace::EvalCache.canonical_path(&staging_key));
    let agent = build_http_agent();

    let staging_bytes = http_get_optional(&agent, &staging_url, MAX_ENVELOPE_BYTES)?.ok_or_else(|| {
        RunError::Build(format!(
            "hyperstore promote: staging entry not found for domain={} key={} staging_key={staging_key}",
            request.domain, request.key
        ))
    })?;
    let staging_env: HyperstoreEntryEnvelope = serde_json::from_slice(&staging_bytes)
        .map_err(|err| RunError::Build(format!("hyperstore promote: invalid staging envelope JSON: {err}")))?;
    validate_hyperstore_envelope(
        &staging_env,
        request.domain,
        HyperstoreTier::Staging,
        &request.key,
        request.min_quorum,
    )
    .map_err(|err| RunError::Build(format!("hyperstore promote: invalid staging envelope: {err}")))?;

    let object_url = format!("{base_url}{CAS_OBJECTS_PREFIX}{}", staging_env.payload_blake3);
    let max_obj = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    let payload = http_get_optional(&agent, &object_url, max_obj)?.ok_or_else(|| {
        RunError::Build(format!(
            "hyperstore promote: staging payload blob missing in CAS: {}",
            staging_env.payload_blake3
        ))
    })?;
    verify_payload_matches_envelope(&payload, &staging_env)?;

    let cert = build_quorum_certificate(
        request.domain,
        &request.key,
        &staging_env.payload_blake3,
        signatures,
        request.min_quorum,
    )
    .map_err(|err| RunError::Build(format!("hyperstore promote: quorum verification failed: {err}")))?;

    let distinct_hosts = cert.distinct_hosts.clone();
    let quorum_threshold = cert.quorum_threshold;
    let raw_trusted_env = build_trusted_envelope(
        request.domain,
        &request.key,
        &staging_env.payload_blake3,
        staging_env.payload_bytes,
        &staging_env.producer_host,
        cert,
        request.min_quorum,
    )
    .map_err(|err| RunError::Build(format!("hyperstore promote: build trusted envelope failed: {err}")))?;
    let verified_trusted: VerifiedTrustedHyperstoreEnvelope =
        verify_trusted_envelope(raw_trusted_env, request.domain, &request.key, request.min_quorum)
            .map_err(|err| RunError::Build(format!("hyperstore promote: trusted envelope seal failed: {err}")))?;
    let trusted_env = verified_trusted.into_envelope();

    let trusted_bytes = serde_json::to_vec(&trusted_env)
        .map_err(|err| RunError::Internal(format!("hyperstore promote: encode trusted envelope: {err}")))?;
    let trusted_url = format!("{base_url}{}", CasKeyedNamespace::EvalCache.canonical_path(&trusted_env.derived_key));
    http_put_bytes(&agent, &trusted_url, "application/json", &trusted_bytes)?;

    assert_eq!(trusted_env.tier, HyperstoreTier::Trusted);
    assert!(distinct_hosts.len() >= request.min_quorum);
    Ok(HyperstorePromoteReport {
        status: "promoted".to_string(),
        cas_url: base_url,
        staging_derived_key: staging_key,
        trusted_derived_key: trusted_env.derived_key.clone(),
        payload_blake3: trusted_env.payload_blake3.clone(),
        quorum_threshold,
        distinct_hosts,
        envelope: trusted_env,
    })
}

/// Execute `mantle hyperstore stats`.
pub fn run_hyperstore_stats(cas_url: &str) -> Result<HyperstoreStatsReport, RunError> {
    let base_url = normalize_cas_url(cas_url)?;
    let agent = build_http_agent();

    let health_url = format!("{base_url}{CAS_HEALTH_PATH}");
    let health_bytes = http_get_optional(&agent, &health_url, MAX_ENVELOPE_BYTES)?
        .ok_or_else(|| RunError::Build(format!("hyperstore stats: health endpoint not found at {health_url}")))?;
    let health: CasHealthStatus = serde_json::from_slice(&health_bytes)
        .map_err(|err| RunError::Build(format!("hyperstore stats: invalid health JSON: {err}")))?;

    let metrics_url = format!("{base_url}{CAS_METRICS_PATH}");
    let metrics_bytes = http_get_optional(&agent, &metrics_url, MAX_ENVELOPE_BYTES)?
        .ok_or_else(|| RunError::Build(format!("hyperstore stats: metrics endpoint not found at {metrics_url}")))?;
    let metrics_prometheus = String::from_utf8(metrics_bytes)
        .map_err(|_| RunError::Build("hyperstore stats: non-UTF-8 metrics response".to_string()))?;

    let supported_domains = HyperstoreDomain::ALL.iter().map(|domain| domain.as_str().to_string()).collect();
    assert_eq!(health.service, "mantle-cas-http");
    Ok(HyperstoreStatsReport {
        status: "ok".to_string(),
        cas_url: base_url,
        supported_domains,
        health,
        metrics_prometheus,
    })
}

fn verify_payload_matches_envelope(payload: &[u8], envelope: &HyperstoreEntryEnvelope) -> Result<(), RunError> {
    let actual_blake3 = blake3::hash(payload).to_hex().to_string();
    if actual_blake3 != envelope.payload_blake3 {
        return Err(RunError::Build(format!(
            "hyperstore payload BLAKE3 mismatch: expected={}, actual={actual_blake3}",
            envelope.payload_blake3
        )));
    }
    let actual_len =
        u64::try_from(payload.len()).map_err(|_| RunError::Build("hyperstore payload length overflow".to_string()))?;
    if actual_len != envelope.payload_bytes {
        return Err(RunError::Build(format!(
            "hyperstore payload size mismatch: expected={}, actual={actual_len}",
            envelope.payload_bytes
        )));
    }
    Ok(())
}

fn load_attestation_signatures(path: &Path) -> Result<Vec<QuorumHostSignature>, RunError> {
    let bytes = read_bounded_file(path, MAX_ENVELOPE_BYTES, "attestations")?;
    if let Ok(sigs) = serde_json::from_slice::<Vec<QuorumHostSignature>>(&bytes) {
        return Ok(sigs);
    }
    if let Ok(cert) = serde_json::from_slice::<HyperstoreQuorumCertificate>(&bytes) {
        if cert.schema != HYPERSTORE_QUORUM_CERT_SCHEMA {
            return Err(RunError::Build(format!(
                "hyperstore promote: unsupported quorum cert schema '{}'",
                cert.schema
            )));
        }
        return Ok(cert.signatures);
    }
    if let Ok(wrapper) = serde_json::from_slice::<SignaturesWrapper>(&bytes) {
        return Ok(wrapper.signatures);
    }
    Err(RunError::Build(format!(
        "hyperstore promote: {} must be JSON array of QuorumHostSignature or HyperstoreQuorumCertificate",
        path.display()
    )))
}

fn load_ed25519_signing_seed(raw: &str) -> Result<[u8; ED25519_SEED_BYTES], RunError> {
    let trimmed = raw.trim();
    if let Some(seed) = try_decode_hex_seed(trimmed) {
        return Ok(seed);
    }
    let path = Path::new(trimmed);
    let bytes = read_bounded_file(path, MAX_SIGNING_KEY_FILE_BYTES, "signing-key")?;
    if bytes.len() == ED25519_SEED_BYTES {
        let mut seed = [0_u8; ED25519_SEED_BYTES];
        seed.copy_from_slice(&bytes);
        return Ok(seed);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        RunError::Build(format!("hyperstore attest: signing key {} is not 32 raw bytes or UTF-8 hex", path.display()))
    })?;
    try_decode_hex_seed(text.trim()).ok_or_else(|| {
        RunError::Build(format!(
            "hyperstore attest: signing key {} must contain 64 lowercase/uppercase hex chars or 32 raw bytes",
            path.display()
        ))
    })
}

fn try_decode_hex_seed(raw: &str) -> Option<[u8; ED25519_SEED_BYTES]> {
    if raw.len() != ED25519_SEED_HEX_CHARS || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let decoded = HEXLOWER.decode(lower.as_bytes()).ok()?;
    if decoded.len() != ED25519_SEED_BYTES {
        return None;
    }
    let mut seed = [0_u8; ED25519_SEED_BYTES];
    seed.copy_from_slice(&decoded);
    Some(seed)
}

fn resolve_host(explicit: Option<&str>) -> String {
    if let Some(host) = explicit.map(str::trim).filter(|host| !host.is_empty()) {
        return host.to_string();
    }
    if let Ok(env_host) = std::env::var("HOSTNAME")
        && !env_host.trim().is_empty()
    {
        return env_host.trim().to_string();
    }
    "localhost".to_string()
}

fn normalize_cas_url(raw: &str) -> Result<String, RunError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(RunError::Build(format!(
            "hyperstore: invalid --cas-url '{raw}' (must start with http:// or https://)"
        )));
    }
    let _parsed =
        Url::parse(trimmed).map_err(|err| RunError::Build(format!("hyperstore: invalid --cas-url '{raw}': {err}")))?;
    Ok(trimmed.to_string())
}

fn build_candidate_cas_urls(primary: &str, peers_file: Option<&Path>) -> Result<Vec<String>, RunError> {
    let primary_url = normalize_cas_url(primary)?;
    let mut urls = vec![primary_url];
    if let Some(path) = peers_file {
        let manifest = load_fleet_cas_peers(path)
            .map_err(|err| RunError::Build(format!("hyperstore get: loading peers-file {}: {err}", path.display())))?;
        for peer in &manifest.peers {
            if let Ok(normalized) = normalize_cas_url(&peer.cache_endpoint)
                && !urls.contains(&normalized)
            {
                urls.push(normalized);
            }
        }
    }
    assert!(!urls.is_empty());
    Ok(urls)
}

fn build_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(HTTP_GLOBAL_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(2)
        .build()
        .new_agent()
}

fn fetch_from_candidates(
    agent: &ureq::Agent,
    base_urls: &[String],
    path: &str,
    max_bytes: u64,
) -> Result<Option<(String, Vec<u8>)>, RunError> {
    let mut last_error: Option<RunError> = None;
    for base in base_urls {
        let url = format!("{base}{path}");
        match http_get_optional(agent, &url, max_bytes) {
            Ok(Some(bytes)) => return Ok(Some((base.clone(), bytes))),
            Ok(None) => {}
            Err(err) => last_error = Some(err),
        }
    }
    if let Some(err) = last_error {
        return Err(err);
    }
    Ok(None)
}

fn http_get_optional(agent: &ureq::Agent, url: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, RunError> {
    let response = agent
        .get(url)
        .header("user-agent", "mantle-hyperstore/0.1")
        .call()
        .map_err(|err| RunError::Build(format!("HTTP GET {url}: {err}")))?;
    let status = response.status().as_u16();
    if status == 404 {
        return Ok(None);
    }
    if status != 200 {
        return Err(RunError::Build(format!("HTTP GET {url} returned status {status}")));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .with_config()
        .limit(max_bytes.saturating_add(1))
        .reader()
        .read_to_end(&mut body)
        .map_err(|err| RunError::Build(format!("reading HTTP GET {url} body: {err}")))?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(RunError::Build(format!("HTTP GET {url} body exceeded {max_bytes} byte limit")));
    }
    Ok(Some(body))
}

fn http_put_bytes(agent: &ureq::Agent, url: &str, content_type: &str, bytes: &[u8]) -> Result<(), RunError> {
    let ucan_token = load_ucan_token_from_env()
        .map_err(|err| RunError::Build(format!("HTTP PUT {url}: load UCAN token from env: {err}")))?;
    let req = agent.put(url).header("user-agent", "mantle-hyperstore/0.1").content_type(content_type);
    let response = if let Some(ucan) = ucan_token {
        req.header("authorization", format!("Ucan {ucan}")).send(bytes)
    } else if let Some(token) = std::env::var(ENV_CAS_PUT_TOKEN).ok().filter(|tok| !tok.trim().is_empty()) {
        req.header("authorization", format!("Bearer {}", token.trim())).send(bytes)
    } else {
        req.send(bytes)
    }
    .map_err(|err| RunError::Build(format!("HTTP PUT {url}: {err}")))?;
    let status = response.status().as_u16();
    if status != 200 && status != 201 {
        return Err(RunError::Build(format!("HTTP PUT {url} returned status {status}")));
    }
    Ok(())
}

fn read_bounded_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, RunError> {
    let meta = fs::metadata(path)
        .map_err(|err| RunError::Build(format!("hyperstore {label}: stat {}: {err}", path.display())))?;
    if meta.len() > max_bytes {
        return Err(RunError::Build(format!(
            "hyperstore {label}: {} ({} bytes) exceeds limit ({max_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }
    fs::read(path).map_err(|err| RunError::Build(format!("hyperstore {label}: read {}: {err}", path.display())))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating directory {}: {err}", parent.display())))?;
    }
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.file_name().map(OsString::from).unwrap_or_else(|| OsString::from("hyperstore"));
    tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes)
        .map_err(|err| RunError::Internal(format!("writing temp file {}: {err}", tmp_path.display())))?;
    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        RunError::Internal(format!("renaming {} -> {}: {err}", tmp_path.display(), path.display()))
    })
}

fn emit_put_report(report: &HyperstorePutReport, is_json: bool) -> Result<(), RunError> {
    if is_json {
        let encoded = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("hyperstore put: encode report: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "hyperstore put ok: domain={} tier={} key={} derived={} payload_blake3={} bytes={}",
            report.envelope.domain,
            report.envelope.tier,
            report.envelope.input_key,
            report.envelope.derived_key,
            report.envelope.payload_blake3,
            report.envelope.payload_bytes
        );
    }
    Ok(())
}

fn emit_get_report(report: &HyperstoreGetReport, is_json: bool) -> Result<(), RunError> {
    if is_json {
        let encoded = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("hyperstore get: encode report: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "hyperstore get ok: domain={} tier={} key={} blake3={} bytes={} out={}",
            report.envelope.domain,
            report.envelope.tier,
            report.envelope.input_key,
            report.verified_blake3,
            report.verified_bytes,
            report.out_path
        );
    }
    Ok(())
}

fn emit_attest_report(signature: &QuorumHostSignature, is_json: bool) -> Result<(), RunError> {
    if is_json {
        let encoded = serde_json::to_string_pretty(signature)
            .map_err(|err| RunError::Internal(format!("hyperstore attest: encode json: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "hyperstore attest ok: host={} verifying_key={} signature={}",
            signature.host, signature.verifying_key_hex, signature.signature_hex
        );
    }
    Ok(())
}

fn emit_promote_report(report: &HyperstorePromoteReport, is_json: bool) -> Result<(), RunError> {
    if is_json {
        let encoded = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("hyperstore promote: encode report: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "hyperstore promote ok: domain={} key={} trusted_key={} hosts={:?} payload_blake3={}",
            report.envelope.domain,
            report.envelope.input_key,
            report.trusted_derived_key,
            report.distinct_hosts,
            report.payload_blake3
        );
    }
    Ok(())
}

fn emit_stats_report(report: &HyperstoreStatsReport, is_json: bool) -> Result<(), RunError> {
    if is_json {
        let encoded = serde_json::to_string_pretty(report)
            .map_err(|err| RunError::Internal(format!("hyperstore stats: encode report: {err}")))?;
        println!("{encoded}");
    } else {
        println!(
            "hyperstore stats ({}): status={} hits={} peer_hits={} misses={} blake3_rejections={} bytes_served={}",
            report.cas_url,
            report.health.status,
            report.health.hits,
            report.health.peer_hits,
            report.health.misses,
            report.health.blake3_rejections,
            report.health.bytes_served
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_rust_cache::cas_server::CasServerHandle;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_PEERS_SCHEMA;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_STORE_PREFIX;
    use crunch_rust_cache_core::fleet_peers::FLEET_CAS_TRANSPORT_DUAL_STACK;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeer;
    use crunch_rust_cache_core::fleet_peers::FleetCasPeerManifest;

    use super::*;

    fn spawn_loopback_cas(store_dir: PathBuf) -> (CasServerHandle, String) {
        let server =
            CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), store_dir).expect("bind loopback CasHttpServer");
        let addr = server.local_addr();
        let handle = server.spawn().expect("spawn loopback CasHttpServer");
        (handle, format!("http://{addr}"))
    }

    #[test]
    fn staging_put_get_roundtrip_across_all_four_domains_and_stats() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (handle, cas_url) = spawn_loopback_cas(tmp.path().join("cas-store"));

        for (idx, domain) in HyperstoreDomain::ALL.iter().copied().enumerate() {
            let payload_bytes = format!("mantle-layer3-payload-for-{domain}-{idx}").into_bytes();
            let input_path = tmp.path().join(format!("in-{domain}.bin"));
            let out_path = tmp.path().join(format!("out-{domain}.bin"));
            fs::write(&input_path, &payload_bytes).expect("write input");

            let key = format!("unit/{domain}/v1");
            let put_report = run_hyperstore_put(&HyperstorePutRequest {
                domain,
                key: key.clone(),
                file: input_path,
                cas_url: cas_url.clone(),
                tier: HyperstoreTier::Staging,
                host: "aspen2".to_string(),
                quorum_cert: None,
                min_quorum: 2,
            })
            .expect("staging put must succeed");

            assert_eq!(put_report.envelope.domain, domain);
            assert_eq!(put_report.envelope.tier, HyperstoreTier::Staging);
            assert_eq!(put_report.envelope.derived_key, derive_hyperstore_key(domain, HyperstoreTier::Staging, &key));

            // Trusted tier must NOT yet exist.
            let trusted_miss = run_hyperstore_get(&HyperstoreGetRequest {
                domain,
                key: key.clone(),
                out: tmp.path().join(format!("trusted-miss-{domain}.bin")),
                cas_url: cas_url.clone(),
                tier: HyperstoreTier::Trusted,
                peers_file: None,
                min_quorum: 2,
            });
            assert!(trusted_miss.is_err(), "staging entry must not satisfy trusted get");

            // Staging get must succeed and match bytes bit-for-bit.
            let get_report = run_hyperstore_get(&HyperstoreGetRequest {
                domain,
                key,
                out: out_path.clone(),
                cas_url: cas_url.clone(),
                tier: HyperstoreTier::Staging,
                peers_file: None,
                min_quorum: 2,
            })
            .expect("staging get must succeed");

            assert_eq!(get_report.verified_blake3, put_report.envelope.payload_blake3);
            assert_eq!(fs::read(&out_path).expect("read out"), payload_bytes);
        }

        let stats = run_hyperstore_stats(&cas_url).expect("stats query must succeed");
        assert_eq!(stats.health.status, "ok");
        assert_eq!(stats.supported_domains.len(), 4);
        assert!(stats.metrics_prometheus.contains("mantle_cas_hits_total"));
        assert!(stats.health.hits >= 8);

        handle.shutdown();
    }

    #[test]
    fn two_of_two_distinct_host_attest_promote_and_trusted_get_roundtrip() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (handle, cas_url) = spawn_loopback_cas(tmp.path().join("cas-store"));

        let payload = b"verus-z3-proof-cache-blob-v1-verified";
        let input_path = tmp.path().join("proof.z3cache");
        fs::write(&input_path, payload).expect("write input");

        let domain = HyperstoreDomain::VerusZ3;
        let key = "verus:hyperstore_plane:proof-1";

        let put_report = run_hyperstore_put(&HyperstorePutRequest {
            domain,
            key: key.to_string(),
            file: input_path,
            cas_url: cas_url.clone(),
            tier: HyperstoreTier::Staging,
            host: "aspen2".to_string(),
            quorum_cert: None,
            min_quorum: 2,
        })
        .expect("staging put");

        let key_a_hex = HEXLOWER.encode(&[0x41_u8; 32]);
        let key_b_path = tmp.path().join("aspen3.ed25519.key");
        fs::write(&key_b_path, HEXLOWER.encode(&[0x42_u8; 32])).expect("write key b");

        let sig_a = run_hyperstore_attest(&HyperstoreAttestRequest {
            domain,
            key: key.to_string(),
            payload_blake3: put_report.envelope.payload_blake3.clone(),
            host: "aspen2".to_string(),
            signing_key: key_a_hex,
            out: None,
        })
        .expect("attest host a");

        let sig_b = run_hyperstore_attest(&HyperstoreAttestRequest {
            domain,
            key: key.to_string(),
            payload_blake3: put_report.envelope.payload_blake3.clone(),
            host: "aspen3".to_string(),
            signing_key: key_b_path.display().to_string(),
            out: None,
        })
        .expect("attest host b");

        let att_path = tmp.path().join("attestations.json");
        fs::write(&att_path, serde_json::to_vec_pretty(&vec![sig_a, sig_b]).expect("json"))
            .expect("write attestations");

        let promote_report = run_hyperstore_promote(&HyperstorePromoteRequest {
            domain,
            key: key.to_string(),
            attestations: att_path,
            cas_url: cas_url.clone(),
            min_quorum: 2,
        })
        .expect("2-of-2 promote must succeed");

        assert_eq!(promote_report.distinct_hosts, vec!["aspen2".to_string(), "aspen3".to_string()]);
        assert_eq!(promote_report.envelope.tier, HyperstoreTier::Trusted);

        let trusted_out = tmp.path().join("trusted-proof.z3cache");
        let get_report = run_hyperstore_get(&HyperstoreGetRequest {
            domain,
            key: key.to_string(),
            out: trusted_out.clone(),
            cas_url: cas_url.clone(),
            tier: HyperstoreTier::Trusted,
            peers_file: None,
            min_quorum: 2,
        })
        .expect("trusted get must succeed");

        assert_eq!(get_report.verified_blake3, put_report.envelope.payload_blake3);
        assert_eq!(fs::read(&trusted_out).expect("read trusted out"), payload);

        handle.shutdown();
    }

    #[test]
    fn fail_closed_rejects_forged_trusted_duplicate_host_single_host_tampered_sig_and_wrong_digest() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (handle, cas_url) = spawn_loopback_cas(tmp.path().join("cas-store"));

        let payload = b"rust-rlib-canonical-artifact";
        let input_path = tmp.path().join("libdemo.rlib");
        fs::write(&input_path, payload).expect("write input");

        let domain = HyperstoreDomain::RustRlib;
        let key = "rlib:demo:0.1.0";

        // 1. Direct --tier trusted WITHOUT --quorum-cert must fail closed.
        let forged_err = run_hyperstore_put(&HyperstorePutRequest {
            domain,
            key: key.to_string(),
            file: input_path.clone(),
            cas_url: cas_url.clone(),
            tier: HyperstoreTier::Trusted,
            host: "aspen2".to_string(),
            quorum_cert: None,
            min_quorum: 2,
        })
        .expect_err("trusted put without quorum cert must fail");
        assert!(forged_err.to_string().contains("--quorum-cert"));

        // Seed valid staging entry.
        let put_report = run_hyperstore_put(&HyperstorePutRequest {
            domain,
            key: key.to_string(),
            file: input_path,
            cas_url: cas_url.clone(),
            tier: HyperstoreTier::Staging,
            host: "aspen2".to_string(),
            quorum_cert: None,
            min_quorum: 2,
        })
        .expect("staging put");

        let sig_a =
            sign_quorum_host_attestation(domain, key, &put_report.envelope.payload_blake3, "aspen2", &[0x51; 32])
                .expect("sig a");
        let sig_a_dup_host =
            sign_quorum_host_attestation(domain, key, &put_report.envelope.payload_blake3, "aspen2", &[0x52; 32])
                .expect("sig a dup");
        let sig_b =
            sign_quorum_host_attestation(domain, key, &put_report.envelope.payload_blake3, "aspen3", &[0x53; 32])
                .expect("sig b");

        // 2. Single-host attestation rejected.
        let single_path = tmp.path().join("single.json");
        fs::write(&single_path, serde_json::to_vec(&vec![sig_a.clone()]).expect("json")).expect("write");
        let err = run_hyperstore_promote(&HyperstorePromoteRequest {
            domain,
            key: key.to_string(),
            attestations: single_path,
            cas_url: cas_url.clone(),
            min_quorum: 2,
        })
        .expect_err("single host must fail");
        assert!(err.to_string().contains("hyperstore-insufficient-quorum"));

        // 3. Duplicate host rejected.
        let dup_path = tmp.path().join("dup.json");
        fs::write(&dup_path, serde_json::to_vec(&vec![sig_a.clone(), sig_a_dup_host]).expect("json")).expect("write");
        let err = run_hyperstore_promote(&HyperstorePromoteRequest {
            domain,
            key: key.to_string(),
            attestations: dup_path,
            cas_url: cas_url.clone(),
            min_quorum: 2,
        })
        .expect_err("duplicate host must fail");
        assert!(err.to_string().contains("hyperstore-duplicate-host"));

        // 4. Tampered signature rejected.
        let mut bad_sig = sig_b.clone();
        bad_sig.signature_hex.replace_range(
            0..2,
            if bad_sig.signature_hex.starts_with("ff") {
                "00"
            } else {
                "ff"
            },
        );
        let tampered_path = tmp.path().join("tampered.json");
        fs::write(&tampered_path, serde_json::to_vec(&vec![sig_a.clone(), bad_sig]).expect("json")).expect("write");
        let err = run_hyperstore_promote(&HyperstorePromoteRequest {
            domain,
            key: key.to_string(),
            attestations: tampered_path,
            cas_url: cas_url.clone(),
            min_quorum: 2,
        })
        .expect_err("tampered sig must fail");
        assert!(err.to_string().contains("hyperstore-invalid-signature"));

        // 5. Attestations signed over a DIFFERENT payload digest rejected.
        let wrong_digest = blake3::hash(b"different-payload").to_hex().to_string();
        let wrong_a = sign_quorum_host_attestation(domain, key, &wrong_digest, "aspen2", &[0x51; 32]).expect("wa");
        let wrong_b = sign_quorum_host_attestation(domain, key, &wrong_digest, "aspen3", &[0x53; 32]).expect("wb");
        let mismatch_path = tmp.path().join("mismatch.json");
        fs::write(&mismatch_path, serde_json::to_vec(&vec![wrong_a, wrong_b]).expect("json")).expect("write");
        let err = run_hyperstore_promote(&HyperstorePromoteRequest {
            domain,
            key: key.to_string(),
            attestations: mismatch_path,
            cas_url: cas_url.clone(),
            min_quorum: 2,
        })
        .expect_err("mismatched payload digest must fail");
        assert!(err.to_string().contains("hyperstore-invalid-signature"));

        handle.shutdown();
    }

    #[test]
    fn get_falls_back_to_peers_file_when_primary_misses() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (primary_handle, primary_url) = spawn_loopback_cas(tmp.path().join("primary"));
        let (peer_handle, peer_url) = spawn_loopback_cas(tmp.path().join("peer"));

        let payload = b"lattice-memo-from-peer-cas";
        let input_path = tmp.path().join("memo.bin");
        fs::write(&input_path, payload).expect("write input");

        let domain = HyperstoreDomain::LatticeMemo;
        let key = "memo:graph-42";
        run_hyperstore_put(&HyperstorePutRequest {
            domain,
            key: key.to_string(),
            file: input_path,
            cas_url: peer_url.clone(),
            tier: HyperstoreTier::Staging,
            host: "aspen3".to_string(),
            quorum_cert: None,
            min_quorum: 2,
        })
        .expect("put to peer");

        let peers_path = tmp.path().join("peers.json");
        let manifest = FleetCasPeerManifest {
            schema: FLEET_CAS_PEERS_SCHEMA.to_string(),
            store_prefix: FLEET_CAS_STORE_PREFIX.to_string(),
            transport: FLEET_CAS_TRANSPORT_DUAL_STACK.to_string(),
            peers: vec![FleetCasPeer {
                host: "aspen3".to_string(),
                address: "127.0.0.1".to_string(),
                cache_endpoint: peer_url.clone(),
                role: "builder".to_string(),
                capabilities: vec!["rust-cache".to_string()],
                transport: FLEET_CAS_TRANSPORT_DUAL_STACK.to_string(),
                iroh_port: None,
            }],
        };
        fs::write(&peers_path, serde_json::to_vec(&manifest).expect("json")).expect("write peers");

        let out_path = tmp.path().join("fetched.bin");
        let get_report = run_hyperstore_get(&HyperstoreGetRequest {
            domain,
            key: key.to_string(),
            out: out_path.clone(),
            cas_url: primary_url,
            tier: HyperstoreTier::Staging,
            peers_file: Some(peers_path),
            min_quorum: 2,
        })
        .expect("fallback get from peer must succeed");

        assert_eq!(get_report.source_cas_url, peer_url);
        assert_eq!(fs::read(&out_path).expect("read"), payload);

        primary_handle.shutdown();
        peer_handle.shutdown();
    }

    #[test]
    fn cli_dispatch_roundtrip_and_direct_trusted_put_with_quorum_cert() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let tmp = tempfile::tempdir().expect("tempdir");
        let (handle, cas_url) = spawn_loopback_cas(tmp.path().join("cas-store"));

        let payload = b"nickel-eval-canonical-closure-json";
        let input_path = tmp.path().join("eval.json");
        fs::write(&input_path, payload).expect("write input");
        let payload_blake3 = blake3::hash(payload).to_hex().to_string();

        let domain = HyperstoreDomain::NickelEval;
        let key = "nickel:mantle.ncl:fleet";
        let sig_a = sign_quorum_host_attestation(domain, key, &payload_blake3, "aspen2", &[0x61; 32]).expect("a");
        let sig_b = sign_quorum_host_attestation(domain, key, &payload_blake3, "aspen3", &[0x62; 32]).expect("b");
        let cert = build_quorum_certificate(domain, key, &payload_blake3, vec![sig_a, sig_b], 2).expect("cert");
        let cert_path = tmp.path().join("quorum-cert.json");
        fs::write(&cert_path, serde_json::to_vec_pretty(&cert).expect("json")).expect("write cert");

        let put_args: Vec<String> = [
            "put",
            "--domain",
            "nickel-eval",
            "--key",
            key,
            "--file",
            &input_path.display().to_string(),
            "--cas-url",
            &cas_url,
            "--tier",
            "trusted",
            "--host",
            "aspen2",
            "--quorum-cert",
            &cert_path.display().to_string(),
            "--json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(run_hyperstore_cli_args(&put_args, false), ExitCode::from(0));

        let out_path = tmp.path().join("fetched-eval.json");
        let get_args: Vec<String> = [
            "get",
            "--domain",
            "nickel-eval",
            "--key",
            key,
            "--out",
            &out_path.display().to_string(),
            "--cas-url",
            &cas_url,
            "--tier",
            "trusted",
            "--json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(run_hyperstore_cli_args(&get_args, false), ExitCode::from(0));
        assert_eq!(fs::read(&out_path).expect("read fetched"), payload);

        let stats_args: Vec<String> =
            ["stats", "--cas-url", &cas_url, "--json"].into_iter().map(String::from).collect();
        assert_eq!(run_hyperstore_cli_args(&stats_args, false), ExitCode::from(0));

        handle.shutdown();
    }
}
