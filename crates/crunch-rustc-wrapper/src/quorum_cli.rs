//! Portable CLI and fail-closed promotion gate seam for multi-builder Ed25519
//! Rust cache quorum attestations and receipts.
//!
//! Performs strictly bounded, non-symlink, atomic portable I/O (zero Unix-only
//! APIs) and delegates all cryptographic verification, policy enforcement,
//! reproducibility divergence detection, and persistence to
//! [`crunch_rust_cache::quorum`].

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crunch_rust_cache::RustCache;
use crunch_rust_cache::quorum::BuilderAttestationPayload;
use crunch_rust_cache::quorum::ED25519_PUBLIC_KEY_BYTES;
use crunch_rust_cache::quorum::ED25519_PUBLIC_KEY_HEX_CHARS;
use crunch_rust_cache::quorum::QuorumEvaluationOutcome;
use crunch_rust_cache::quorum::QuorumPromotionGateDecision;
use crunch_rust_cache::quorum::QuorumPromotionPolicy;
use crunch_rust_cache::quorum::QuorumPromotionReceipt;
use crunch_rust_cache::quorum::RUST_BUILDER_ATTESTATION_SCHEMA;
use crunch_rust_cache::quorum::generate_ed25519_signing_key;
use crunch_rust_cache::quorum::read_quorum_policy_bounded;
use crunch_rust_cache::quorum::sign_builder_attestation;
use crunch_rust_cache::quorum::validate_blake3_hex;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapInput;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapPlan;
use crunch_rust_cache_core::canonical_remap::plan_canonical_rustc_remap_args;
use crunch_rust_cache_core::repro_diff::EntropyScanReport;
use crunch_rust_cache_core::repro_diff::MAX_ARTIFACT_BYTES;
use crunch_rust_cache_core::repro_diff::MAX_FORBIDDEN_PATTERNS;
use crunch_rust_cache_core::repro_diff::ReproDiffOptions;
use crunch_rust_cache_core::repro_diff::ReproDiffReport;
use crunch_rust_cache_core::repro_diff::build_entropy_scan_report;
use crunch_rust_cache_core::repro_diff::classify_artifact_divergence;
use data_encoding::HEXLOWER;
use data_encoding::HEXLOWER_PERMISSIVE;
use ed25519_dalek::SigningKey;
use serde::Deserialize;
use serde::Serialize;
use tempfile::Builder;

use crate::Error;

/// Standard CLI usage error exit code (`EX_USAGE`).
pub const EXIT_USAGE: i32 = 64;

/// Fail-closed exit code for quorum verification, policy, or I/O failures.
pub const EXIT_QUORUM_FAILURE: i32 = 1;

/// Dedicated fail-closed exit code when independent builders diverge on
/// `output_tree_blake3` or `abi_cutoff_digest_blake3`.
pub const EXIT_REPRODUCIBILITY_DIVERGENCE: i32 = 2;

/// Schema identifier for canonical JSON reports emitted by
/// `mantle-rust-cache-quorum`.
pub const QUORUM_CLI_REPORT_SCHEMA: &str = "mantle.rust-cache-quorum-cli-report.v1";

/// Optional sidecar filename loaded beside the daemon policy to enable
/// fail-closed quorum gating on shared cache reads and publications.
pub const QUORUM_PROMOTION_POLICY_FILENAME: &str = "quorum-promotion-policy.json";

const DIVERGENCE_ERROR_CODE: &str = "rust-quorum-reproducibility-divergence";
const DEFAULT_RUSTC_VERSION_SEED: &[u8] = b"mantle.rust-cache-quorum.default-rustc-version.v1";
const MAX_SIGNING_KEY_FILE_BYTES: u64 = 128;
const MAX_CLI_ARGUMENTS: usize = 64;

/// Parsed subcommand for `mantle-rust-cache-quorum`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuorumCommand {
    Keygen(KeygenArgs),
    Attest(AttestArgs),
    Verify(VerifyArgs),
    Status(StatusArgs),
    Diff(DiffArgs),
    ReproProbe(ReproProbeArgs),
    RemapPlan(RemapPlanArgs),
}

/// Arguments for `mantle-rust-cache-quorum remap-plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemapPlanArgs {
    pub work_dir: String,
    pub stage_dir: String,
    pub input_roots: Vec<String>,
    pub compiler_path: Option<String>,
}

/// Arguments for `mantle-rust-cache-quorum diff`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffArgs {
    pub left: PathBuf,
    pub right: PathBuf,
    pub left_root: Option<String>,
    pub right_root: Option<String>,
    pub forbidden: Vec<String>,
}

/// Execution mode for `mantle-rust-cache-quorum repro-probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReproProbeMode {
    Diff {
        left: PathBuf,
        right: PathBuf,
        left_root: Option<String>,
        right_root: Option<String>,
    },
    ScanOnly {
        artifact: PathBuf,
    },
}

/// Arguments for `mantle-rust-cache-quorum repro-probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReproProbeArgs {
    pub mode: ReproProbeMode,
    pub forbidden: Vec<String>,
}

/// Output produced by [`run_repro_probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReproProbeOutput {
    Diff(ReproDiffReport),
    Scan(EntropyScanReport),
}

/// Arguments for `mantle-rust-cache-quorum keygen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeygenArgs {
    pub out: PathBuf,
}

/// Canonical JSON output of `mantle-rust-cache-quorum keygen`.
/// Never contains private key material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeygenOutput {
    pub public_key_hex: String,
    pub key_path: String,
}

/// Arguments for `mantle-rust-cache-quorum attest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestArgs {
    pub state_dir: PathBuf,
    pub policy_path: PathBuf,
    pub builder_id: String,
    pub key_file: PathBuf,
    pub action_digest: String,
    pub output_digest: String,
    pub abi_cutoff_digest: Option<String>,
    pub attested_at_unix_secs: Option<u64>,
    pub key_id: Option<String>,
    pub host_arch: Option<String>,
    pub rustc_version_digest: Option<String>,
}

/// Arguments for `mantle-rust-cache-quorum verify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyArgs {
    pub state_dir: PathBuf,
    pub policy_path: PathBuf,
    pub action_digest: String,
}

/// Arguments for `mantle-rust-cache-quorum status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusArgs {
    pub state_dir: PathBuf,
    pub policy_path: PathBuf,
    pub action_digest: String,
}

/// High-level status emitted by `attest` and `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuorumStatus {
    Pending,
    Promoted,
    Divergent,
}

/// Canonical JSON report emitted by `mantle-rust-cache-quorum attest` and
/// `mantle-rust-cache-quorum status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuorumCliReport {
    pub schema: String,
    pub status: QuorumStatus,
    pub promoted: bool,
    pub action_digest_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tree_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_cutoff_digest_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_digest_blake3: Option<String>,
    pub attestation_count: usize,
    pub required_quorum: usize,
    pub verified_builders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attested_at_unix_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<QuorumPromotionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
}

/// Captured exit status and streams from running the CLI dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliExecution {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: Option<String>,
}

/// Outcome of `run_attest`, distinguishing normal pending/promoted outcomes
/// from fail-closed reproducibility divergence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestOutcome {
    Accepted(QuorumCliReport),
    Divergent(QuorumCliReport),
}

/// Parse CLI arguments (excluding argv[0]) into a strongly-typed
/// [`QuorumCommand`].
pub fn parse_args(arguments: &[String]) -> Result<QuorumCommand, String> {
    if arguments.is_empty() || arguments.len() > MAX_CLI_ARGUMENTS {
        return Err(usage());
    }
    let subcommand = arguments[0].as_str();
    let tail = &arguments[1..];
    match subcommand {
        "keygen" => parse_keygen_args(tail).map(QuorumCommand::Keygen),
        "attest" => parse_attest_args(tail).map(QuorumCommand::Attest),
        "verify" => parse_verify_args(tail).map(QuorumCommand::Verify),
        "status" => parse_status_args(tail).map(QuorumCommand::Status),
        "diff" => parse_diff_args(tail).map(QuorumCommand::Diff),
        "repro-probe" => parse_repro_probe_args(tail).map(QuorumCommand::ReproProbe),
        "remap-plan" => parse_remap_plan_args(tail).map(QuorumCommand::RemapPlan),
        _ => Err(format!("unknown-subcommand:{subcommand}:{}", usage())),
    }
}

/// Execute `mantle-rust-cache-quorum` with the provided CLI arguments (excluding
/// argv[0]) and return the deterministic exit code, JSON stdout, and optional
/// stderr diagnostic.
#[must_use]
pub fn execute_cli(arguments: &[String]) -> CliExecution {
    let command = match parse_args(arguments) {
        Ok(command) => command,
        Err(error) => {
            return CliExecution {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: Some(error),
            };
        }
    };

    match command {
        QuorumCommand::Keygen(args) => match run_keygen(&args) {
            Ok(output) => serialize_ok_json(&output),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::Attest(args) => match run_attest(&args) {
            Ok(AttestOutcome::Accepted(report)) => serialize_ok_json(&report),
            Ok(AttestOutcome::Divergent(report)) => {
                let detail = report.error_detail.clone().unwrap_or_else(|| DIVERGENCE_ERROR_CODE.to_string());
                match serde_json::to_string_pretty(&report) {
                    Ok(stdout) => CliExecution {
                        exit_code: EXIT_REPRODUCIBILITY_DIVERGENCE,
                        stdout,
                        stderr: Some(detail),
                    },
                    Err(error) => failure_execution(EXIT_REPRODUCIBILITY_DIVERGENCE, format!("encode-report:{error}")),
                }
            }
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::Verify(args) => match run_verify(&args) {
            Ok(receipt) => serialize_ok_json(&receipt),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::Status(args) => match run_status(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::Diff(args) => match run_diff(&args) {
            Ok(report) if report.identical => serialize_ok_json(&report),
            Ok(report) => serialize_divergent_json(&report, format!("repro-divergence:{}", report.primary_category)),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::ReproProbe(args) => match run_repro_probe(&args) {
            Ok(ReproProbeOutput::Scan(report)) if report.clean => serialize_ok_json(&report),
            Ok(ReproProbeOutput::Scan(report)) => {
                serialize_divergent_json(&report, format!("entropy-leak-detected:{}", report.findings.len()))
            }
            Ok(ReproProbeOutput::Diff(report)) if report.identical && report.entropy_leaks.is_empty() => {
                serialize_ok_json(&report)
            }
            Ok(ReproProbeOutput::Diff(report)) => {
                let detail = if !report.identical {
                    format!("repro-divergence:{}", report.primary_category)
                } else {
                    format!("entropy-leak-detected:{}", report.entropy_leaks.len())
                };
                serialize_divergent_json(&report, detail)
            }
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::RemapPlan(args) => match run_remap_plan(&args) {
            Ok(plan) => serialize_ok_json(&plan),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
    }
}

/// Generate a fresh Ed25519 builder signing keypair and atomically persist the
/// 32-byte hex seed to `args.out` without clobbering existing files or symlinks.
pub fn run_keygen(args: &KeygenArgs) -> Result<KeygenOutput, Error> {
    if args.out.as_os_str().is_empty() {
        return Err(Error::Policy("quorum-key-path-empty".to_string()));
    }
    reject_existing_or_symlink_target(&args.out)?;

    let parent = match args.out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    ensure_non_symlink_directory(parent, "quorum-key-parent")?;

    let signing_key = generate_ed25519_signing_key().map_err(map_cache_error)?;
    let public_key_hex = HEXLOWER.encode(signing_key.verifying_key().as_bytes());
    let seed_hex = HEXLOWER.encode(&signing_key.to_bytes());
    assert_eq!(public_key_hex.len(), ED25519_PUBLIC_KEY_HEX_CHARS);
    assert_eq!(seed_hex.len(), ED25519_PUBLIC_KEY_HEX_CHARS);

    let mut temp = Builder::new().prefix(".quorum-key-").tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-quorum-key-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(seed_hex.as_bytes()).map_err(|source| Error::Io {
        context: format!("write-quorum-key-temp:{}", args.out.display()),
        source,
    })?;
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-quorum-key-temp:{}", args.out.display()),
        source,
    })?;
    temp.persist_noclobber(&args.out).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            Error::Policy(format!("quorum-key-path-already-exists:{}", args.out.display()))
        } else {
            Error::Io {
                context: format!("persist-quorum-key:{}", args.out.display()),
                source: error.error,
            }
        }
    })?;
    assert!(args.out.is_file());

    let output = KeygenOutput {
        public_key_hex,
        key_path: args.out.display().to_string(),
    };
    assert_ne!(output.public_key_hex, seed_hex);
    Ok(output)
}

/// Sign a builder attestation with the key at `args.key_file`, record and
/// evaluate it against `args.policy_path` inside `args.state_dir`, and persist
/// a verified [`QuorumPromotionReceipt`] automatically once quorum is met.
pub fn run_attest(args: &AttestArgs) -> Result<AttestOutcome, Error> {
    let policy = load_quorum_policy(&args.policy_path)?;
    let signing_key = load_quorum_signing_key(&args.key_file)?;
    let cache = RustCache::open_quorum_state(args.state_dir.clone()).map_err(map_cache_error)?;

    let signer_key_id = resolve_signer_key_id(&policy, &args.builder_id, args.key_id.as_deref());
    let host_arch = args
        .host_arch
        .clone()
        .unwrap_or_else(|| format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS));
    let rustc_version_digest = args
        .rustc_version_digest
        .clone()
        .unwrap_or_else(|| blake3::hash(DEFAULT_RUSTC_VERSION_SEED).to_hex().to_string());

    let payload = BuilderAttestationPayload {
        schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_string(),
        action_digest_blake3: args.action_digest.clone(),
        output_tree_blake3: args.output_digest.clone(),
        abi_cutoff_digest_blake3: args.abi_cutoff_digest.clone(),
        builder_id: args.builder_id.clone(),
        host_arch,
        rustc_version_digest,
    };
    let signed = sign_builder_attestation(payload, signer_key_id, &signing_key)
        .map_err(|error| Error::Core(error.to_string()))?;

    match cache.record_builder_attestation_and_evaluate(&policy, &signed) {
        Ok(QuorumEvaluationOutcome::PendingQuorum {
            action_digest_blake3,
            output_tree_blake3,
            abi_cutoff_digest_blake3,
            verified_builders,
            required_builders,
        }) => {
            let attestation_count = verified_builders.len();
            assert!(attestation_count < required_builders);
            Ok(AttestOutcome::Accepted(QuorumCliReport {
                schema: QUORUM_CLI_REPORT_SCHEMA.to_string(),
                status: QuorumStatus::Pending,
                promoted: false,
                action_digest_blake3,
                output_tree_blake3: Some(output_tree_blake3),
                abi_cutoff_digest_blake3,
                receipt_digest_blake3: None,
                attestation_count,
                required_quorum: required_builders,
                verified_builders,
                attested_at_unix_secs: args.attested_at_unix_secs,
                receipt: None,
                error_code: None,
                error_detail: None,
            }))
        }
        Ok(QuorumEvaluationOutcome::Promoted(receipt)) => {
            let attestation_count = receipt.attesting_builders.len();
            assert!(attestation_count >= receipt.required_builders);
            Ok(AttestOutcome::Accepted(QuorumCliReport {
                schema: QUORUM_CLI_REPORT_SCHEMA.to_string(),
                status: QuorumStatus::Promoted,
                promoted: true,
                action_digest_blake3: receipt.action_digest_blake3.clone(),
                output_tree_blake3: Some(receipt.output_tree_blake3.clone()),
                abi_cutoff_digest_blake3: receipt.abi_cutoff_digest_blake3.clone(),
                receipt_digest_blake3: Some(receipt.receipt_digest_blake3.clone()),
                attestation_count,
                required_quorum: receipt.required_builders,
                verified_builders: receipt.attesting_builders.clone(),
                attested_at_unix_secs: args.attested_at_unix_secs,
                receipt: Some(receipt),
                error_code: None,
                error_detail: None,
            }))
        }
        Err(error) if is_divergence_error(&error) => {
            let existing = cache.list_builder_attestations(&args.action_digest).unwrap_or_default();
            let verified_builders: Vec<String> = existing.into_iter().map(|att| att.payload.builder_id).collect();
            let attestation_count = verified_builders.len();
            Ok(AttestOutcome::Divergent(QuorumCliReport {
                schema: QUORUM_CLI_REPORT_SCHEMA.to_string(),
                status: QuorumStatus::Divergent,
                promoted: false,
                action_digest_blake3: args.action_digest.clone(),
                output_tree_blake3: Some(args.output_digest.clone()),
                abi_cutoff_digest_blake3: args.abi_cutoff_digest.clone(),
                receipt_digest_blake3: None,
                attestation_count,
                required_quorum: policy.min_distinct_builders,
                verified_builders,
                attested_at_unix_secs: args.attested_at_unix_secs,
                receipt: None,
                error_code: Some(DIVERGENCE_ERROR_CODE.to_string()),
                error_detail: Some(error.to_string()),
            }))
        }
        Err(error) => Err(map_cache_error(error)),
    }
}

/// Cryptographically verify the persisted [`QuorumPromotionReceipt`] for
/// `args.action_digest` against `args.policy_path` and all persisted backing
/// builder attestations, failing closed if missing, pending, tampered, or
/// divergent.
pub fn run_verify(args: &VerifyArgs) -> Result<QuorumPromotionReceipt, Error> {
    let policy = load_quorum_policy(&args.policy_path)?;
    validate_blake3_hex(&args.action_digest, "action_digest").map_err(|error| Error::Core(error.to_string()))?;
    let cache = RustCache::open_quorum_state(args.state_dir.clone()).map_err(map_cache_error)?;

    if let Some(receipt) =
        cache.lookup_verified_quorum_receipt(&args.action_digest, &policy).map_err(map_cache_error)?
    {
        assert_eq!(receipt.action_digest_blake3, args.action_digest);
        assert!(receipt.attesting_builders.len() >= policy.min_distinct_builders);
        return Ok(receipt);
    }

    // No receipt on disk: still inspect attestations to surface divergence or
    // tampering rather than masking it as a plain pending state.
    let decision = cache.check_quorum_promotion_gate(&args.action_digest, &policy).map_err(map_cache_error)?;
    Err(Error::Policy(format!(
        "quorum-promotion-not-met:{}/{}",
        decision.verified_builders.len(),
        decision.required_builders
    )))
}

/// Inspect the current quorum state (`pending`, `promoted`, or `divergent`) for
/// `args.action_digest` under `args.policy_path`.
pub fn run_status(args: &StatusArgs) -> Result<QuorumCliReport, Error> {
    let policy = load_quorum_policy(&args.policy_path)?;
    validate_blake3_hex(&args.action_digest, "action_digest").map_err(|error| Error::Core(error.to_string()))?;
    let cache = RustCache::open_quorum_state(args.state_dir.clone()).map_err(map_cache_error)?;

    match cache.check_quorum_promotion_gate(&args.action_digest, &policy) {
        Ok(decision) => Ok(report_from_gate_decision(decision)),
        Err(error) if is_divergence_error(&error) => {
            let existing = cache.list_builder_attestations(&args.action_digest).unwrap_or_default();
            let verified_builders: Vec<String> = existing.into_iter().map(|att| att.payload.builder_id).collect();
            let attestation_count = verified_builders.len();
            Ok(QuorumCliReport {
                schema: QUORUM_CLI_REPORT_SCHEMA.to_string(),
                status: QuorumStatus::Divergent,
                promoted: false,
                action_digest_blake3: args.action_digest.clone(),
                output_tree_blake3: None,
                abi_cutoff_digest_blake3: None,
                receipt_digest_blake3: None,
                attestation_count,
                required_quorum: policy.min_distinct_builders,
                verified_builders,
                attested_at_unix_secs: None,
                receipt: None,
                error_code: Some(DIVERGENCE_ERROR_CODE.to_string()),
                error_detail: Some(error.to_string()),
            })
        }
        Err(error) => Err(map_cache_error(error)),
    }
}

/// Compare two artifact files via bounded non-symlink I/O and classify any
/// structural reproducibility divergence.
pub fn run_diff(args: &DiffArgs) -> Result<ReproDiffReport, Error> {
    let left_bytes = read_artifact_bounded(&args.left)?;
    let right_bytes = read_artifact_bounded(&args.right)?;
    let forbidden_refs: Vec<&str> = args.forbidden.iter().map(String::as_str).collect();
    let options = ReproDiffOptions {
        left_root: args.left_root.as_deref(),
        right_root: args.right_root.as_deref(),
        extra_forbidden_literals: &forbidden_refs,
    };
    Ok(classify_artifact_divergence(&left_bytes, &right_bytes, &options))
}

/// Execute `mantle-rust-cache-quorum repro-probe`, either scanning a single
/// artifact for ambient entropy leaks (`--scan-only`) or diffing two artifacts
/// while also enforcing zero ambient entropy leaks.
pub fn run_repro_probe(args: &ReproProbeArgs) -> Result<ReproProbeOutput, Error> {
    let forbidden_refs: Vec<&str> = args.forbidden.iter().map(String::as_str).collect();
    match &args.mode {
        ReproProbeMode::ScanOnly { artifact } => {
            let bytes = read_artifact_bounded(artifact)?;
            Ok(ReproProbeOutput::Scan(build_entropy_scan_report(&bytes, &forbidden_refs)))
        }
        ReproProbeMode::Diff {
            left,
            right,
            left_root,
            right_root,
        } => {
            let left_bytes = read_artifact_bounded(left)?;
            let right_bytes = read_artifact_bounded(right)?;
            let options = ReproDiffOptions {
                left_root: left_root.as_deref(),
                right_root: right_root.as_deref(),
                extra_forbidden_literals: &forbidden_refs,
            };
            Ok(ReproProbeOutput::Diff(classify_artifact_divergence(&left_bytes, &right_bytes, &options)))
        }
    }
}

/// Plan canonical `rustc` `--remap-path-prefix` arguments for a build layout.
pub fn run_remap_plan(args: &RemapPlanArgs) -> Result<CanonicalRemapPlan, Error> {
    let input_root_refs: Vec<&str> = args.input_roots.iter().map(String::as_str).collect();
    plan_canonical_rustc_remap_args(&CanonicalRemapInput {
        compiler_path: args.compiler_path.as_deref(),
        working_directory: &args.work_dir,
        stage_root: &args.stage_dir,
        declared_host_roots: &input_root_refs,
        existing_arguments: &[],
        custom_rules: &[],
    })
    .map_err(|error| Error::Core(String::from(error.code())))
}

/// Read an artifact file using strictly bounded, portable non-symlink I/O.
fn read_artifact_bounded(path: &Path) -> Result<Vec<u8>, Error> {
    if path.as_os_str().is_empty() {
        return Err(Error::Policy("repro-artifact-path-empty".to_string()));
    }
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-repro-artifact:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Policy(format!("repro-artifact-path-is-symlink:{}", path.display())));
    }
    if !metadata.is_file() {
        return Err(Error::Policy(format!("repro-artifact-path-not-regular-file:{}", path.display())));
    }
    let max_bytes = u64::try_from(MAX_ARTIFACT_BYTES)
        .map_err(|_| Error::Bound("repro-artifact-limit-unrepresentable".to_string()))?;
    if metadata.len() > max_bytes {
        return Err(Error::Bound(format!("repro-artifact-too-large:{}>{MAX_ARTIFACT_BYTES}", metadata.len())));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-repro-artifact:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).map_err(|source| Error::Io {
        context: format!("read-repro-artifact:{}", path.display()),
        source,
    })?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(Error::Bound(format!("repro-artifact-too-large:{}>{MAX_ARTIFACT_BYTES}", bytes.len())));
    }
    Ok(bytes)
}

/// Evaluate the fail-closed quorum promotion gate for an action reference
/// (`mantle-rust-action://blake3/<hex>`) or raw 64-character BLAKE3 hex digest.
pub fn check_quorum_promotion_gate(
    cache: &RustCache,
    action_ref_or_digest: &str,
    policy: &QuorumPromotionPolicy,
) -> Result<QuorumPromotionGateDecision, Error> {
    let digest = action_ref_or_digest.strip_prefix(RUST_ACTION_REF_PREFIX).unwrap_or(action_ref_or_digest);
    cache.check_quorum_promotion_gate(digest, policy).map_err(map_cache_error)
}

/// Load and strictly validate a [`QuorumPromotionPolicy`] JSON file via bounded
/// non-symlink I/O.
pub fn load_quorum_policy(path: &Path) -> Result<QuorumPromotionPolicy, Error> {
    read_quorum_policy_bounded(path).map_err(map_cache_error)
}

/// Load an optional [`QuorumPromotionPolicy`] sidecar located beside a daemon
/// policy file (`quorum-promotion-policy.json`). Returns `Ok(None)` only when
/// the sidecar does not exist; symlinks, malformed JSON, and invalid policies
/// fail closed.
pub fn load_optional_daemon_quorum_policy(daemon_policy_path: &Path) -> Result<Option<QuorumPromotionPolicy>, Error> {
    let sidecar_path = daemon_policy_path.with_file_name(QUORUM_PROMOTION_POLICY_FILENAME);
    match fs::symlink_metadata(&sidecar_path) {
        Ok(_) => load_quorum_policy(&sidecar_path).map(Some),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            context: format!("stat-quorum-policy-sidecar:{}", sidecar_path.display()),
            source,
        }),
    }
}

/// Load an Ed25519 signing key from a bounded regular non-symlink file.
/// Accepts either 32 raw bytes or 64 hex characters (with optional trailing
/// ASCII whitespace). Never includes key material in diagnostics.
pub fn load_quorum_signing_key(path: &Path) -> Result<SigningKey, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-quorum-signing-key:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Policy(format!("quorum-key-path-is-symlink:{}", path.display())));
    }
    if !metadata.is_file() {
        return Err(Error::Policy(format!("quorum-key-path-not-regular-file:{}", path.display())));
    }
    if metadata.len() > MAX_SIGNING_KEY_FILE_BYTES {
        return Err(Error::Bound(format!("quorum-key-file-too-large:{}>{MAX_SIGNING_KEY_FILE_BYTES}", metadata.len())));
    }
    let file = File::open(path).map_err(|source| Error::Io {
        context: format!("open-quorum-signing-key:{}", path.display()),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_SIGNING_KEY_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| Error::Io {
            context: format!("read-quorum-signing-key:{}", path.display()),
            source,
        })?;
    if bytes.len() as u64 > MAX_SIGNING_KEY_FILE_BYTES {
        return Err(Error::Bound(format!("quorum-key-file-too-large:{}>{MAX_SIGNING_KEY_FILE_BYTES}", bytes.len())));
    }

    let seed_bytes = if bytes.len() == ED25519_PUBLIC_KEY_BYTES {
        bytes
    } else {
        let trimmed = trim_ascii_whitespace(&bytes);
        if trimmed.len() != ED25519_PUBLIC_KEY_HEX_CHARS {
            return Err(Error::Policy("quorum-signing-key-size-invalid".to_string()));
        }
        HEXLOWER_PERMISSIVE
            .decode(trimmed)
            .map_err(|_| Error::Policy("quorum-signing-key-hex-invalid".to_string()))?
    };

    let seed: [u8; ED25519_PUBLIC_KEY_BYTES] =
        seed_bytes.try_into().map_err(|_| Error::Policy("quorum-signing-key-size-invalid".to_string()))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn report_from_gate_decision(decision: QuorumPromotionGateDecision) -> QuorumCliReport {
    let status = if decision.promoted {
        QuorumStatus::Promoted
    } else {
        QuorumStatus::Pending
    };
    let receipt_digest_blake3 = decision.receipt.as_ref().map(|receipt| receipt.receipt_digest_blake3.clone());
    let attestation_count = decision.verified_builders.len();
    QuorumCliReport {
        schema: QUORUM_CLI_REPORT_SCHEMA.to_string(),
        status,
        promoted: decision.promoted,
        action_digest_blake3: decision.action_digest_blake3,
        output_tree_blake3: decision.output_tree_blake3,
        abi_cutoff_digest_blake3: decision.abi_cutoff_digest_blake3,
        receipt_digest_blake3,
        attestation_count,
        required_quorum: decision.required_builders,
        verified_builders: decision.verified_builders,
        attested_at_unix_secs: None,
        receipt: decision.receipt,
        error_code: None,
        error_detail: None,
    }
}

fn resolve_signer_key_id(policy: &QuorumPromotionPolicy, builder_id: &str, explicit: Option<&str>) -> String {
    if let Some(key_id) = explicit {
        return key_id.to_string();
    }
    if let Some(trusted) = policy.trusted_builders.iter().find(|entry| entry.builder_id == builder_id) {
        return trusted.key_id.clone();
    }
    format!("{builder_id}-key")
}

fn reject_existing_or_symlink_target(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(Error::Policy(format!("quorum-key-path-is-symlink:{}", path.display())))
            } else if !metadata.is_file() {
                Err(Error::Policy(format!("quorum-key-path-not-regular-file:{}", path.display())))
            } else {
                Err(Error::Policy(format!("quorum-key-path-already-exists:{}", path.display())))
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            context: format!("stat-quorum-key-target:{}", path.display()),
            source,
        }),
    }
}

fn ensure_non_symlink_directory(path: &Path, context: &str) -> Result<(), Error> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(Error::Policy(format!("{context}-not-directory:{}", path.display())));
    }
    fs::create_dir_all(path).map_err(|source| Error::Io {
        context: format!("create-{context}:{}", path.display()),
        source,
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-{context}:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::Policy(format!("{context}-not-directory:{}", path.display())));
    }
    Ok(())
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn is_divergence_error(error: &crunch_rust_cache::Error) -> bool {
    error.to_string().contains(DIVERGENCE_ERROR_CODE)
}

fn map_cache_error(error: crunch_rust_cache::Error) -> Error {
    match error {
        crunch_rust_cache::Error::Core(message) => Error::Core(message),
        crunch_rust_cache::Error::Bound(message) => Error::Bound(message),
        crunch_rust_cache::Error::State(message) => Error::Policy(message),
        crunch_rust_cache::Error::Json(message) => Error::Protocol(message),
        crunch_rust_cache::Error::Io { context, source } => Error::Io { context, source },
        other => Error::Process(other.to_string()),
    }
}

fn serialize_ok_json(value: &impl Serialize) -> CliExecution {
    match serde_json::to_string_pretty(value) {
        Ok(stdout) => CliExecution {
            exit_code: 0,
            stdout,
            stderr: None,
        },
        Err(error) => failure_execution(EXIT_QUORUM_FAILURE, format!("encode-json:{error}")),
    }
}

fn serialize_divergent_json(value: &impl Serialize, detail: String) -> CliExecution {
    match serde_json::to_string_pretty(value) {
        Ok(stdout) => CliExecution {
            exit_code: EXIT_REPRODUCIBILITY_DIVERGENCE,
            stdout,
            stderr: Some(detail),
        },
        Err(error) => failure_execution(EXIT_REPRODUCIBILITY_DIVERGENCE, format!("encode-report:{error}")),
    }
}

fn failure_execution(exit_code: i32, message: String) -> CliExecution {
    assert_ne!(exit_code, 0);
    CliExecution {
        exit_code,
        stdout: String::new(),
        stderr: Some(message),
    }
}

fn parse_flag_map(arguments: &[String], allowed_flags: &[&str]) -> Result<BTreeMap<String, String>, String> {
    if !arguments.len().is_multiple_of(2) {
        return Err(format!("missing-option-value:{}", usage()));
    }
    let mut map = BTreeMap::new();
    let (pairs, remainder) = arguments.as_chunks::<2>();
    debug_assert!(remainder.is_empty());
    for [flag, value] in pairs {
        if !allowed_flags.contains(&flag.as_str()) {
            return Err(format!("unknown-option:{flag}:{}", usage()));
        }
        if value.is_empty() {
            return Err(format!("empty-option-value:{flag}:{}", usage()));
        }
        if map.insert(flag.clone(), value.clone()).is_some() {
            return Err(format!("duplicate-option:{flag}:{}", usage()));
        }
    }
    Ok(map)
}

fn required_flag(flags: &BTreeMap<String, String>, name: &str) -> Result<String, String> {
    flags.get(name).cloned().ok_or_else(|| format!("missing-option:{name}:{}", usage()))
}

fn parse_keygen_args(arguments: &[String]) -> Result<KeygenArgs, String> {
    let flags = parse_flag_map(arguments, &["--out"])?;
    let out = PathBuf::from(required_flag(&flags, "--out")?);
    Ok(KeygenArgs { out })
}

fn parse_attest_args(arguments: &[String]) -> Result<AttestArgs, String> {
    let flags = parse_flag_map(arguments, &[
        "--state-dir",
        "--policy",
        "--builder-id",
        "--key-file",
        "--action-digest",
        "--output-digest",
        "--abi-cutoff-digest",
        "--attested-at-unix-secs",
        "--key-id",
        "--host-arch",
        "--rustc-version-digest",
    ])?;
    let state_dir = PathBuf::from(required_flag(&flags, "--state-dir")?);
    let policy_path = PathBuf::from(required_flag(&flags, "--policy")?);
    let builder_id = required_flag(&flags, "--builder-id")?;
    let key_file = PathBuf::from(required_flag(&flags, "--key-file")?);
    let action_digest = required_flag(&flags, "--action-digest")?;
    let output_digest = required_flag(&flags, "--output-digest")?;
    let abi_cutoff_digest = flags.get("--abi-cutoff-digest").cloned();
    let attested_at_unix_secs = match flags.get("--attested-at-unix-secs") {
        Some(raw) => Some(raw.parse::<u64>().map_err(|_| format!("invalid-attested-at-unix-secs:{raw}"))?),
        None => None,
    };
    let key_id = flags.get("--key-id").cloned();
    let host_arch = flags.get("--host-arch").cloned();
    let rustc_version_digest = flags.get("--rustc-version-digest").cloned();
    Ok(AttestArgs {
        state_dir,
        policy_path,
        builder_id,
        key_file,
        action_digest,
        output_digest,
        abi_cutoff_digest,
        attested_at_unix_secs,
        key_id,
        host_arch,
        rustc_version_digest,
    })
}

fn parse_verify_args(arguments: &[String]) -> Result<VerifyArgs, String> {
    let flags = parse_flag_map(arguments, &["--state-dir", "--policy", "--action-digest"])?;
    Ok(VerifyArgs {
        state_dir: PathBuf::from(required_flag(&flags, "--state-dir")?),
        policy_path: PathBuf::from(required_flag(&flags, "--policy")?),
        action_digest: required_flag(&flags, "--action-digest")?,
    })
}

fn parse_status_args(arguments: &[String]) -> Result<StatusArgs, String> {
    let flags = parse_flag_map(arguments, &["--state-dir", "--policy", "--action-digest"])?;
    Ok(StatusArgs {
        state_dir: PathBuf::from(required_flag(&flags, "--state-dir")?),
        policy_path: PathBuf::from(required_flag(&flags, "--policy")?),
        action_digest: required_flag(&flags, "--action-digest")?,
    })
}

fn parse_flags_with_repeatable(
    arguments: &[String],
    single_flags: &[&str],
    repeatable_flag: &str,
) -> Result<(BTreeMap<String, String>, Vec<String>), String> {
    if !arguments.len().is_multiple_of(2) {
        return Err(format!("missing-option-value:{}", usage()));
    }
    let mut single = BTreeMap::new();
    let mut repeated = Vec::new();
    let (pairs, remainder) = arguments.as_chunks::<2>();
    debug_assert!(remainder.is_empty());
    for [flag, value] in pairs {
        if value.is_empty() {
            return Err(format!("empty-option-value:{flag}:{}", usage()));
        }
        if flag == repeatable_flag {
            if repeated.len() >= MAX_FORBIDDEN_PATTERNS {
                return Err(format!("too-many-options:{flag}:{}", usage()));
            }
            repeated.push(value.clone());
        } else if single_flags.contains(&flag.as_str()) {
            if single.insert(flag.clone(), value.clone()).is_some() {
                return Err(format!("duplicate-option:{flag}:{}", usage()));
            }
        } else {
            return Err(format!("unknown-option:{flag}:{}", usage()));
        }
    }
    Ok((single, repeated))
}

fn parse_diff_args(arguments: &[String]) -> Result<DiffArgs, String> {
    let (flags, forbidden) =
        parse_flags_with_repeatable(arguments, &["--left", "--right", "--left-root", "--right-root"], "--forbidden")?;
    Ok(DiffArgs {
        left: PathBuf::from(required_flag(&flags, "--left")?),
        right: PathBuf::from(required_flag(&flags, "--right")?),
        left_root: flags.get("--left-root").cloned(),
        right_root: flags.get("--right-root").cloned(),
        forbidden,
    })
}

fn parse_repro_probe_args(arguments: &[String]) -> Result<ReproProbeArgs, String> {
    let (flags, forbidden) = parse_flags_with_repeatable(
        arguments,
        &["--left", "--right", "--left-root", "--right-root", "--scan-only"],
        "--forbidden",
    )?;
    if let Some(scan_path) = flags.get("--scan-only") {
        if flags.contains_key("--left")
            || flags.contains_key("--right")
            || flags.contains_key("--left-root")
            || flags.contains_key("--right-root")
        {
            return Err(format!("conflicting-options:--scan-only:{}", usage()));
        }
        return Ok(ReproProbeArgs {
            mode: ReproProbeMode::ScanOnly {
                artifact: PathBuf::from(scan_path),
            },
            forbidden,
        });
    }
    Ok(ReproProbeArgs {
        mode: ReproProbeMode::Diff {
            left: PathBuf::from(required_flag(&flags, "--left")?),
            right: PathBuf::from(required_flag(&flags, "--right")?),
            left_root: flags.get("--left-root").cloned(),
            right_root: flags.get("--right-root").cloned(),
        },
        forbidden,
    })
}

fn parse_remap_plan_args(arguments: &[String]) -> Result<RemapPlanArgs, String> {
    let (flags, input_roots) =
        parse_flags_with_repeatable(arguments, &["--work-dir", "--stage-dir", "--compiler"], "--input-root")?;
    Ok(RemapPlanArgs {
        work_dir: required_flag(&flags, "--work-dir")?,
        stage_dir: required_flag(&flags, "--stage-dir")?,
        input_roots,
        compiler_path: flags.get("--compiler").cloned(),
    })
}

/// Canonical CLI usage string.
#[must_use]
pub fn usage() -> String {
    "usage: mantle-rust-cache-quorum \
     keygen --out PATH | \
     attest --state-dir DIR --policy JSON --builder-id ID --key-file PATH --action-digest HEX --output-digest HEX [--abi-cutoff-digest HEX] [--attested-at-unix-secs U64] [--key-id ID] [--host-arch ARCH] [--rustc-version-digest HEX] | \
     verify --state-dir DIR --policy JSON --action-digest HEX | \
     status --state-dir DIR --policy JSON --action-digest HEX | \
     diff --left PATH --right PATH [--left-root STR] [--right-root STR] [--forbidden STR]... | \
     repro-probe (--left PATH --right PATH [--left-root STR] [--right-root STR] | --scan-only PATH) [--forbidden STR]... | \
     remap-plan --work-dir DIR --stage-dir DIR [--input-root DIR]... [--compiler PATH]"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_rejects_missing_and_invalid_arguments() {
        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&["bogus".to_string()]).is_err());
        assert!(parse_args(&["keygen".to_string()]).is_err());
        assert!(parse_args(&["keygen".to_string(), "--out".to_string()]).is_err());
        assert!(parse_args(&["keygen".to_string(), "--unknown".to_string(), "/tmp/k".to_string()]).is_err());

        let bad_ts = parse_args(&[
            "attest".to_string(),
            "--state-dir".to_string(),
            "/state".to_string(),
            "--policy".to_string(),
            "/policy.json".to_string(),
            "--builder-id".to_string(),
            "builder-a".to_string(),
            "--key-file".to_string(),
            "/key".to_string(),
            "--action-digest".to_string(),
            "a".repeat(64),
            "--output-digest".to_string(),
            "b".repeat(64),
            "--attested-at-unix-secs".to_string(),
            "not-a-number".to_string(),
        ]);
        assert!(bad_ts.unwrap_err().contains("invalid-attested-at-unix-secs"));
    }

    #[test]
    fn execute_cli_returns_usage_exit_64_on_bad_args() {
        let execution = execute_cli(&["verify".to_string(), "--state-dir".to_string()]);
        assert_eq!(execution.exit_code, EXIT_USAGE);
        assert!(execution.stdout.is_empty());
        assert!(execution.stderr.as_deref().unwrap_or_default().contains("usage:"));
    }
}
