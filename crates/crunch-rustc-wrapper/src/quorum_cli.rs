//! Portable CLI and fail-closed promotion gate seam for multi-builder Ed25519
//! Rust cache quorum attestations and receipts.
//!
//! Performs strictly bounded, non-symlink, atomic portable I/O (zero Unix-only
//! APIs) and delegates all cryptographic verification, policy enforcement,
//! reproducibility divergence detection, and persistence to
//! [`crunch_rust_cache::quorum`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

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
use crunch_rust_cache_core::canonical_ar::ArCanonicalizeOptions;
use crunch_rust_cache_core::canonical_ar::ArCanonicalizeReport;
use crunch_rust_cache_core::canonical_ar::canonicalize_ar_archive;
use crunch_rust_cache_core::canonical_archive::ArchiveCanonicalizeReport;
use crunch_rust_cache_core::canonical_archive::canonicalize_if_known_archive;
use crunch_rust_cache_core::canonical_archive::canonicalize_known_archive;
use crunch_rust_cache_core::canonical_elf::ElfCanonicalizeReport;
use crunch_rust_cache_core::canonical_elf::canonicalize_elf64_le_build_id;
use crunch_rust_cache_core::canonical_elf::has_elf64_le_header;
use crunch_rust_cache_core::canonical_gzip::GzipCanonicalizeReport;
use crunch_rust_cache_core::canonical_gzip::canonicalize_gzip_stream;
use crunch_rust_cache_core::canonical_macho::MachOCanonicalizeReport;
use crunch_rust_cache_core::canonical_macho::canonicalize_macho64_le_uuid;
use crunch_rust_cache_core::canonical_macho::has_macho64_le_header;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapInput;
use crunch_rust_cache_core::canonical_remap::CanonicalRemapPlan;
use crunch_rust_cache_core::canonical_remap::plan_canonical_rustc_remap_args;
use crunch_rust_cache_core::canonical_tar::TarCanonicalizeReport;
use crunch_rust_cache_core::canonical_tar::canonicalize_ustar_tar;
use crunch_rust_cache_core::canonical_zip::ZipCanonicalizeReport;
use crunch_rust_cache_core::canonical_zip::canonicalize_zip_archive;
use crunch_rust_cache_core::repro_diff::EntropyScanReport;
use crunch_rust_cache_core::repro_diff::MAX_ARTIFACT_BYTES;
use crunch_rust_cache_core::repro_diff::MAX_FORBIDDEN_PATTERNS;
use crunch_rust_cache_core::repro_diff::PerturbCheckEvalInput;
use crunch_rust_cache_core::repro_diff::PerturbCheckReport;
use crunch_rust_cache_core::repro_diff::PerturbCheckVerdict;
use crunch_rust_cache_core::repro_diff::PerturbationProfile;
use crunch_rust_cache_core::repro_diff::ReproDiffOptions;
use crunch_rust_cache_core::repro_diff::ReproDiffReport;
use crunch_rust_cache_core::repro_diff::build_entropy_scan_report;
use crunch_rust_cache_core::repro_diff::classify_artifact_divergence;
use crunch_rust_cache_core::repro_diff::default_adversarial_perturbation_pair;
use crunch_rust_cache_core::repro_diff::evaluate_perturb_check_results;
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
const MAX_CLI_ARGUMENTS: usize = 256;
const MAX_PERTURB_COPY_DEPTH: usize = 32;
const MAX_PERTURB_COPY_ENTRIES: usize = 4_096;
const MAX_PERTURB_COPY_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COMPILER_STDERR_SNIPPET_BYTES: usize = 1_024;
const PERTURB_BWRAP_BASENAME: &str = "bwrap";
const PERTURB_SRC_PLACEHOLDER: &str = "{SRC}";
const PERTURB_OUT_PLACEHOLDER: &str = "{OUT}";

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
    PerturbCheck(PerturbCheckArgs),
    CanonicalizeAr(CanonicalizeArArgs),
    CanonicalizeTar(CanonicalizeTarArgs),
    CanonicalizeZip(CanonicalizeZipArgs),
    CanonicalizeGz(CanonicalizeGzArgs),
    CanonicalizeElf(CanonicalizeElfArgs),
    CanonicalizeMacho(CanonicalizeMachoArgs),
    CanonicalizeAuto(CanonicalizeAutoArgs),
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-ar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeArArgs {
    pub input: PathBuf,
    pub output: PathBuf,
    pub sort_members: bool,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-tar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeTarArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-zip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeZipArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-gz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeGzArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-elf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeElfArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-macho`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeMachoArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum canonicalize-auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeAutoArgs {
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Arguments for `mantle-rust-cache-quorum perturb-check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerturbCheckArgs {
    pub source_dir: PathBuf,
    pub compiler: PathBuf,
    pub output_name: String,
    pub bwrap: Option<PathBuf>,
    pub canonical_remap: bool,
    pub canonicalize_ar: bool,
    pub canonicalize_archives: bool,
    pub canonicalize_elf: bool,
    pub no_canonical_sandbox: bool,
    pub allow_entropy_leaks: bool,
    pub compiler_args: Vec<String>,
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
    Diff(Box<ReproDiffReport>),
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
        "perturb-check" => parse_perturb_check_args(tail).map(QuorumCommand::PerturbCheck),
        "canonicalize-ar" => parse_canonicalize_ar_args(tail).map(QuorumCommand::CanonicalizeAr),
        "canonicalize-tar" => parse_canonicalize_tar_args(tail).map(QuorumCommand::CanonicalizeTar),
        "canonicalize-zip" => parse_canonicalize_zip_args(tail).map(QuorumCommand::CanonicalizeZip),
        "canonicalize-gz" => parse_canonicalize_gz_args(tail).map(QuorumCommand::CanonicalizeGz),
        "canonicalize-elf" => parse_canonicalize_elf_args(tail).map(QuorumCommand::CanonicalizeElf),
        "canonicalize-macho" => parse_canonicalize_macho_args(tail).map(QuorumCommand::CanonicalizeMacho),
        "canonicalize-auto" => parse_canonicalize_auto_args(tail).map(QuorumCommand::CanonicalizeAuto),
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
                let leak_count = report.findings.len().saturating_add(report.dwarf_string_path_leaks.len());
                serialize_divergent_json(&report, format!("entropy-leak-detected:{leak_count}"))
            }
            Ok(ReproProbeOutput::Diff(report))
                if report.identical && report.entropy_leaks.is_empty() && report.dwarf_string_path_leaks.is_empty() =>
            {
                serialize_ok_json(&report)
            }
            Ok(ReproProbeOutput::Diff(report)) => {
                let detail = if !report.identical {
                    format!("repro-divergence:{}", report.primary_category)
                } else {
                    let leak_count = report.entropy_leaks.len().saturating_add(report.dwarf_string_path_leaks.len());
                    format!("entropy-leak-detected:{leak_count}")
                };
                serialize_divergent_json(&report, detail)
            }
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::RemapPlan(args) => match run_remap_plan(&args) {
            Ok(plan) => serialize_ok_json(&plan),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::PerturbCheck(args) => match run_perturb_check(&args) {
            Ok(report) if report.verdict == PerturbCheckVerdict::ReproducibleBitForBit => serialize_ok_json(&report),
            Ok(report) => {
                let detail = match report.verdict {
                    PerturbCheckVerdict::ReproducibleBitForBit => unreachable!("handled above"),
                    PerturbCheckVerdict::NonReproducibleDivergence => {
                        format!("perturb-check-divergence:{}", report.diff_report.primary_category)
                    }
                    PerturbCheckVerdict::EntropyLeakDetected => format!(
                        "perturb-check-entropy-leak:a={},b={},dwarf={}",
                        report.entropy_leaks_a.len(),
                        report.entropy_leaks_b.len(),
                        report.diff_report.dwarf_string_path_leaks.len()
                    ),
                };
                serialize_divergent_json(&report, detail)
            }
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeAr(args) => match run_canonicalize_ar(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeTar(args) => match run_canonicalize_tar(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeZip(args) => match run_canonicalize_zip(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeGz(args) => match run_canonicalize_gz(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeElf(args) => match run_canonicalize_elf(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeMacho(args) => match run_canonicalize_macho(&args) {
            Ok(report) => serialize_ok_json(&report),
            Err(error) => failure_execution(EXIT_QUORUM_FAILURE, error.to_string()),
        },
        QuorumCommand::CanonicalizeAuto(args) => match run_canonicalize_auto(&args) {
            Ok(report) => serialize_ok_json(&report),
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
            Ok(ReproProbeOutput::Diff(Box::new(classify_artifact_divergence(&left_bytes, &right_bytes, &options))))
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

/// Read a GNU `ar` archive (`--input`) via bounded non-symlink I/O,
/// canonicalize it via [`canonicalize_ar_archive`], and atomically persist the
/// canonical archive to `--output` without clobbering existing files or
/// symlinks.
pub fn run_canonicalize_ar(args: &CanonicalizeArArgs) -> Result<ArCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-ar-output")?;
    let input_bytes = read_artifact_bounded(&args.input)?;
    let (canonical_bytes, report) = canonicalize_ar_archive(&input_bytes, ArCanonicalizeOptions {
        sort_regular_members: args.sort_members,
    })
    .map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber(
        parent,
        &args.output,
        &canonical_bytes,
        ".canonical-ar-",
        "canonical-ar",
        "canonicalize-ar-output-path",
    )?;
    Ok(report)
}

/// Read a POSIX USTAR `.tar` archive (`--input`) via bounded non-symlink I/O,
/// canonicalize it via [`canonicalize_ustar_tar`], and atomically persist the
/// canonical archive to `--output` without clobbering existing files or
/// symlinks.
pub fn run_canonicalize_tar(args: &CanonicalizeTarArgs) -> Result<TarCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-tar-output")?;
    let input_bytes = read_artifact_bounded(&args.input)?;
    let (canonical_bytes, report) =
        canonicalize_ustar_tar(&input_bytes).map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber(
        parent,
        &args.output,
        &canonical_bytes,
        ".canonical-tar-",
        "canonical-tar",
        "canonicalize-tar-output-path",
    )?;
    Ok(report)
}

/// Read a ZIP/Wheel/JAR archive (`--input`) via bounded non-symlink I/O,
/// canonicalize it via [`canonicalize_zip_archive`], and atomically persist
/// the canonical archive to `--output` without clobbering existing files or
/// symlinks.
pub fn run_canonicalize_zip(args: &CanonicalizeZipArgs) -> Result<ZipCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-zip-output")?;
    let input_bytes = read_artifact_bounded(&args.input)?;
    let (canonical_bytes, report) =
        canonicalize_zip_archive(&input_bytes).map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber(
        parent,
        &args.output,
        &canonical_bytes,
        ".canonical-zip-",
        "canonical-zip",
        "canonicalize-zip-output-path",
    )?;
    Ok(report)
}

/// Read an RFC-1952 `.gz` stream (`--input`) via bounded non-symlink I/O,
/// canonicalize its header via [`canonicalize_gzip_stream`], and atomically
/// persist the canonical stream to `--output` without clobbering existing files
/// or symlinks.
pub fn run_canonicalize_gz(args: &CanonicalizeGzArgs) -> Result<GzipCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-gz-output")?;
    let input_bytes = read_artifact_bounded(&args.input)?;
    let (canonical_bytes, report) =
        canonicalize_gzip_stream(&input_bytes).map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber(
        parent,
        &args.output,
        &canonical_bytes,
        ".canonical-gz-",
        "canonical-gz",
        "canonicalize-gz-output-path",
    )?;
    Ok(report)
}

/// Read a 64-bit little-endian ELF artifact (`--input`) via bounded
/// non-symlink I/O, canonicalize its `.note.gnu.build-id` descriptor in place
/// via [`canonicalize_elf64_le_build_id`], and atomically persist the
/// canonical binary to `--output` without clobbering existing files or
/// symlinks while preserving input file permissions (including executable
/// bits).
pub fn run_canonicalize_elf(args: &CanonicalizeElfArgs) -> Result<ElfCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-elf-output")?;
    let (input_bytes, input_permissions) = read_artifact_bounded_with_permissions(&args.input)?;
    let (canonical_bytes, report) =
        canonicalize_elf64_le_build_id(&input_bytes).map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber_with_permissions(
        parent,
        &args.output,
        &canonical_bytes,
        Some(input_permissions),
        ".canonical-elf-",
        "canonical-elf",
        "canonicalize-elf-output-path",
    )?;
    Ok(report)
}

/// Read a 64-bit little-endian Mach-O (`MH_MAGIC_64`) artifact (`--input`) via
/// bounded single-FD non-symlink I/O, canonicalize its `LC_UUID` payload in
/// place via [`canonicalize_macho64_le_uuid`], and atomically persist the
/// canonical binary to `--output` without clobbering existing files or
/// symlinks while preserving input file permissions (including executable
/// bits).
pub fn run_canonicalize_macho(args: &CanonicalizeMachoArgs) -> Result<MachOCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-macho-output")?;
    let (input_bytes, input_permissions) = read_artifact_bounded_with_permissions(&args.input)?;
    let (canonical_bytes, report) =
        canonicalize_macho64_le_uuid(&input_bytes).map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber_with_permissions(
        parent,
        &args.output,
        &canonical_bytes,
        Some(input_permissions),
        ".canonical-macho-",
        "canonical-macho",
        "canonicalize-macho-output-path",
    )?;
    Ok(report)
}

/// Read an archive (`--input`) via bounded non-symlink I/O, auto-detect its
/// container format (`ar`, `ustar`, `zip`, or `gzip`), canonicalize it via
/// [`canonicalize_known_archive`], and atomically persist the canonical output
/// to `--output` without clobbering existing files or symlinks.
///
/// Fails closed on unrecognized formats or corrupt/hostile archives.
pub fn run_canonicalize_auto(args: &CanonicalizeAutoArgs) -> Result<ArchiveCanonicalizeReport, Error> {
    let parent = prepare_noclobber_output(&args.output, "canonicalize-auto-output")?;
    let input_bytes = read_artifact_bounded(&args.input)?;
    let (canonical_bytes, report) = canonicalize_known_archive(&input_bytes, ArCanonicalizeOptions {
        sort_regular_members: true,
    })
    .map_err(|error| Error::Core(error.to_string()))?;

    persist_artifact_atomic_noclobber(
        parent,
        &args.output,
        &canonical_bytes,
        ".canonical-auto-",
        "canonical-auto",
        "canonicalize-auto-output-path",
    )?;
    Ok(report)
}

fn prepare_noclobber_output<'a>(output: &'a Path, prefix: &str) -> Result<&'a Path, Error> {
    if output.as_os_str().is_empty() {
        return Err(Error::Policy(format!("{prefix}-path-empty")));
    }
    let path_prefix = format!("{prefix}-path");
    reject_existing_or_symlink_path(output, &path_prefix)?;

    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent_prefix = format!("{prefix}-parent");
    ensure_non_symlink_directory(parent, &parent_prefix)?;
    Ok(parent)
}

fn persist_artifact_atomic_noclobber(
    parent: &Path,
    output: &Path,
    bytes: &[u8],
    temp_prefix: &str,
    io_label: &str,
    path_error_prefix: &str,
) -> Result<(), Error> {
    persist_artifact_atomic_noclobber_with_permissions(
        parent,
        output,
        bytes,
        None,
        temp_prefix,
        io_label,
        path_error_prefix,
    )
}

fn persist_artifact_atomic_noclobber_with_permissions(
    parent: &Path,
    output: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
    temp_prefix: &str,
    io_label: &str,
    path_error_prefix: &str,
) -> Result<(), Error> {
    let mut temp = Builder::new().prefix(temp_prefix).tempfile_in(parent).map_err(|source| Error::Io {
        context: format!("create-{io_label}-temp:{}", parent.display()),
        source,
    })?;
    temp.as_file_mut().write_all(bytes).map_err(|source| Error::Io {
        context: format!("write-{io_label}-temp:{}", output.display()),
        source,
    })?;
    if let Some(perms) = permissions {
        temp.as_file().set_permissions(perms).map_err(|source| Error::Io {
            context: format!("chmod-{io_label}-temp:{}", output.display()),
            source,
        })?;
    }
    temp.as_file_mut().sync_all().map_err(|source| Error::Io {
        context: format!("sync-{io_label}-temp:{}", output.display()),
        source,
    })?;
    temp.persist_noclobber(output).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            Error::Policy(format!("{path_error_prefix}-already-exists:{}", output.display()))
        } else {
            Error::Io {
                context: format!("persist-{io_label}:{}", output.display()),
                source: error.error,
            }
        }
    })?;
    assert!(output.is_file());
    Ok(())
}

struct PerturbRunContext<'a> {
    source_dir: &'a Path,
    scratch_root: &'a Path,
    compiler_str: &'a str,
    bwrap_path: Option<&'a Path>,
    output_name: &'a str,
    canonical_remap: bool,
    compiler_args: &'a [String],
}

struct PerturbRunLayout {
    work_dir: PathBuf,
    work_dir_str: String,
    src_dir_str: String,
    out_dir_str: String,
    output_artifact_path: PathBuf,
}

struct PerturbedBuildOutcome {
    work_dir_str: String,
    src_dir_str: String,
    out_dir_str: String,
    artifact_bytes: Vec<u8>,
    elapsed_ms: u64,
}

struct CopyBudget {
    entries: usize,
    total_bytes: u64,
}

/// Execute the adversarial reproducibility perturbation oracle:
/// copies `args.source_dir` into two opposing scratch layouts, invokes
/// `args.compiler` twice (under canonical `bwrap` isolation when `--bwrap` is
/// supplied without `--no-canonical-sandbox`, or directly under opposing raw
/// host perturbation profiles otherwise), and evaluates both artifacts via the
/// pure `#![no_std]` [`evaluate_perturb_check_results`] classifier.
pub fn run_perturb_check(args: &PerturbCheckArgs) -> Result<PerturbCheckReport, Error> {
    if args.canonicalize_ar && args.canonicalize_archives {
        return Err(Error::Policy("conflicting-options:--canonicalize-ar:--canonicalize-archives".to_string()));
    }
    if args.canonicalize_ar && args.canonicalize_elf {
        return Err(Error::Policy("conflicting-options:--canonicalize-ar:--canonicalize-elf".to_string()));
    }
    validate_source_directory(&args.source_dir)?;
    let resolved_compiler = resolve_existing_executable(&args.compiler, "perturb-compiler")?;
    let compiler_str = path_to_utf8(&resolved_compiler, "perturb-compiler-path-not-utf8")?;

    let resolved_bwrap = match (&args.bwrap, args.no_canonical_sandbox) {
        (Some(bwrap_path), false) => {
            let resolved = resolve_existing_executable(bwrap_path, "perturb-bwrap")?;
            let is_bwrap = resolved.file_name().and_then(|name| name.to_str()) == Some(PERTURB_BWRAP_BASENAME);
            if !is_bwrap {
                return Err(Error::Policy(format!("perturb-bwrap-basename-invalid:{}", resolved.display())));
            }
            Some(resolved)
        }
        _ => None,
    };
    let canonical_sandbox_enforced = resolved_bwrap.is_some();

    let scratch_dir = Builder::new().prefix("mantle-perturb-").tempdir().map_err(|source| Error::Io {
        context: "create-perturb-scratch-dir".to_string(),
        source,
    })?;
    let scratch_root = fs::canonicalize(scratch_dir.path()).map_err(|source| Error::Io {
        context: format!("canonicalize-perturb-scratch:{}", scratch_dir.path().display()),
        source,
    })?;
    let scratch_root_str = path_to_utf8(&scratch_root, "perturb-scratch-path-not-utf8")?;
    let source_dir_str = path_to_utf8(&args.source_dir, "perturb-source-path-not-utf8")?;

    let (profile_a, profile_b) = default_adversarial_perturbation_pair();
    let run_ctx = PerturbRunContext {
        source_dir: &args.source_dir,
        scratch_root: &scratch_root,
        compiler_str: &compiler_str,
        bwrap_path: resolved_bwrap.as_deref(),
        output_name: &args.output_name,
        canonical_remap: args.canonical_remap,
        compiler_args: &args.compiler_args,
    };

    let outcome_a = execute_perturbed_build(&run_ctx, &profile_a)?;
    let outcome_b = execute_perturbed_build(&run_ctx, &profile_b)?;

    let (artifact_a, artifact_b) = if args.canonicalize_ar {
        let options = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let (canon_a, _) = canonicalize_ar_archive(&outcome_a.artifact_bytes, options)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-ar-a:{error}")))?;
        let (canon_b, _) = canonicalize_ar_archive(&outcome_b.artifact_bytes, options)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-ar-b:{error}")))?;
        (canon_a, canon_b)
    } else if args.canonicalize_archives && args.canonicalize_elf {
        let options = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let canon_a = canonicalize_archive_or_elf64_le(outcome_a.artifact_bytes, options, "a")?;
        let canon_b = canonicalize_archive_or_elf64_le(outcome_b.artifact_bytes, options, "b")?;
        (canon_a, canon_b)
    } else if args.canonicalize_archives {
        let options = ArCanonicalizeOptions {
            sort_regular_members: true,
        };
        let canon_a = canonicalize_if_known_archive(&outcome_a.artifact_bytes, options)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-archive-a:{error}")))?
            .map_or(outcome_a.artifact_bytes, |(bytes, _)| bytes);
        let canon_b = canonicalize_if_known_archive(&outcome_b.artifact_bytes, options)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-archive-b:{error}")))?
            .map_or(outcome_b.artifact_bytes, |(bytes, _)| bytes);
        (canon_a, canon_b)
    } else if args.canonicalize_elf {
        let (canon_a, _) = canonicalize_elf64_le_build_id(&outcome_a.artifact_bytes)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-elf-a:{error}")))?;
        let (canon_b, _) = canonicalize_elf64_le_build_id(&outcome_b.artifact_bytes)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-elf-b:{error}")))?;
        (canon_a, canon_b)
    } else {
        (outcome_a.artifact_bytes, outcome_b.artifact_bytes)
    };

    let profile_b_hostname = profile_b.hostname.clone();
    let extra_forbidden = [
        scratch_root_str.as_str(),
        outcome_a.src_dir_str.as_str(),
        outcome_a.out_dir_str.as_str(),
        outcome_b.src_dir_str.as_str(),
        outcome_b.out_dir_str.as_str(),
        source_dir_str.as_str(),
        profile_b_hostname.as_str(),
    ];

    Ok(evaluate_perturb_check_results(PerturbCheckEvalInput {
        profile_a,
        profile_b,
        artifact_a: &artifact_a,
        artifact_b: &artifact_b,
        root_a: Some(&outcome_a.work_dir_str),
        root_b: Some(&outcome_b.work_dir_str),
        extra_forbidden_literals: &extra_forbidden,
        canonical_sandbox_enforced,
        canonical_remap_enabled: args.canonical_remap,
        canonicalize_ar_enabled: args.canonicalize_ar,
        canonicalize_archives_enabled: args.canonicalize_archives,
        canonicalize_elf_enabled: args.canonicalize_elf,
        allow_entropy_leaks: args.allow_entropy_leaks,
        elapsed_a_ms: outcome_a.elapsed_ms,
        elapsed_b_ms: outcome_b.elapsed_ms,
    }))
}

fn canonicalize_archive_or_elf64_le(
    bytes: Vec<u8>,
    options: ArCanonicalizeOptions,
    side: &str,
) -> Result<Vec<u8>, Error> {
    if has_elf64_le_header(&bytes) {
        let (canon, _) = canonicalize_elf64_le_build_id(&bytes)
            .map_err(|error| Error::Core(format!("perturb-check-canonicalize-artifact-{side}:{error}")))?;
        return Ok(canon);
    }
    // Explicitly opt out non-requested formats (such as Mach-O 64-bit LE, including code-signed
    // Darwin binaries) when only `--canonicalize-archives --canonicalize-elf` are requested.
    if has_macho64_le_header(&bytes) {
        return Ok(bytes);
    }
    let canon = canonicalize_if_known_archive(&bytes, options)
        .map_err(|error| Error::Core(format!("perturb-check-canonicalize-artifact-{side}:{error}")))?
        .map_or(bytes, |(out, _)| out);
    Ok(canon)
}

fn execute_perturbed_build(
    ctx: &PerturbRunContext<'_>,
    profile: &PerturbationProfile,
) -> Result<PerturbedBuildOutcome, Error> {
    let layout = prepare_perturbed_layout(ctx, profile)?;
    let expanded_args: Vec<String> = ctx
        .compiler_args
        .iter()
        .map(|arg| {
            arg.replace(PERTURB_SRC_PLACEHOLDER, &layout.src_dir_str)
                .replace(PERTURB_OUT_PLACEHOLDER, &layout.out_dir_str)
        })
        .collect();

    let final_args = if ctx.canonical_remap {
        let declared_roots = [layout.src_dir_str.as_str()];
        let plan = plan_canonical_rustc_remap_args(&CanonicalRemapInput {
            compiler_path: Some(ctx.compiler_str),
            working_directory: &layout.work_dir_str,
            stage_root: &layout.out_dir_str,
            declared_host_roots: &declared_roots,
            existing_arguments: &expanded_args,
            custom_rules: &[],
        })
        .map_err(|error| Error::Core(String::from(error.code())))?;
        let mut combined = expanded_args;
        combined.extend(plan.rustc_args);
        combined
    } else {
        expanded_args
    };

    let mut command = build_perturbed_compiler_command(ctx, profile, &layout, &final_args);
    let started = Instant::now();
    let output = command.output().map_err(|source| Error::Io {
        context: format!("spawn-perturb-compiler:{}", profile.name),
        source,
    })?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if !output.status.success() {
        let stderr_bytes = &output.stderr[..output.stderr.len().min(MAX_COMPILER_STDERR_SNIPPET_BYTES)];
        let stderr_snippet = String::from_utf8_lossy(stderr_bytes);
        return Err(Error::Process(format!(
            "perturb-check-compiler-failed:{}:status={:?}:{}",
            profile.name,
            output.status.code(),
            stderr_snippet.trim()
        )));
    }

    let artifact_bytes = read_artifact_bounded(&layout.output_artifact_path)?;
    Ok(PerturbedBuildOutcome {
        work_dir_str: layout.work_dir_str,
        src_dir_str: layout.src_dir_str,
        out_dir_str: layout.out_dir_str,
        artifact_bytes,
        elapsed_ms,
    })
}

fn prepare_perturbed_layout(
    ctx: &PerturbRunContext<'_>,
    profile: &PerturbationProfile,
) -> Result<PerturbRunLayout, Error> {
    let work_dir = ctx.scratch_root.join(&profile.relative_work_subdir);
    let src_dir = work_dir.join("src");
    let out_dir = ctx.scratch_root.join(&profile.relative_out_subdir);
    fs::create_dir_all(&src_dir).map_err(|source| Error::Io {
        context: format!("create-perturb-src:{}", src_dir.display()),
        source,
    })?;
    fs::create_dir_all(&out_dir).map_err(|source| Error::Io {
        context: format!("create-perturb-out:{}", out_dir.display()),
        source,
    })?;
    copy_directory_bounded(ctx.source_dir, &src_dir)?;

    let work_dir_str = path_to_utf8(&work_dir, "perturb-work-path-not-utf8")?;
    let src_dir_str = path_to_utf8(&src_dir, "perturb-src-path-not-utf8")?;
    let out_dir_str = path_to_utf8(&out_dir, "perturb-out-path-not-utf8")?;
    let output_artifact_path = out_dir.join(ctx.output_name);

    Ok(PerturbRunLayout {
        work_dir,
        work_dir_str,
        src_dir_str,
        out_dir_str,
        output_artifact_path,
    })
}

fn build_perturbed_compiler_command(
    ctx: &PerturbRunContext<'_>,
    profile: &PerturbationProfile,
    layout: &PerturbRunLayout,
    final_args: &[String],
) -> Command {
    if let Some(bwrap_path) = ctx.bwrap_path {
        let mut command = Command::new(bwrap_path);
        command.env_clear();
        for &(name, default_value) in crate::CANONICAL_SANDBOX_ENV_DEFAULTS {
            command.env(name, default_value);
        }
        command.args([
            "--die-with-parent",
            "--unshare-user",
            "--uid",
            "0",
            "--gid",
            "0",
            "--unshare-uts",
            "--hostname",
            crate::CANONICAL_SANDBOX_HOSTNAME,
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--new-session",
            "--tmpfs",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
        ]);
        command.args(["--dir", "/tmp"]);
        command.args(["--dir", &layout.work_dir_str]);

        let mut bound_ro = BTreeSet::new();
        if Path::new("/nix/store").exists() && bound_ro.insert("/nix/store".to_string()) {
            command.args(["--ro-bind", "/nix/store", "/nix/store"]);
        }
        if !ctx.compiler_str.starts_with("/nix/store/") {
            for sys_dir in ["/usr", "/lib", "/lib64", "/bin"] {
                if Path::new(sys_dir).exists() && bound_ro.insert(sys_dir.to_string()) {
                    command.args(["--ro-bind", sys_dir, sys_dir]);
                }
            }
            if bound_ro.insert(ctx.compiler_str.to_string()) {
                command.args(["--ro-bind", ctx.compiler_str, ctx.compiler_str]);
            }
        }
        if bound_ro.insert(layout.src_dir_str.clone()) {
            command.args(["--ro-bind", &layout.src_dir_str, &layout.src_dir_str]);
        }
        command.args(["--bind", &layout.out_dir_str, &layout.out_dir_str]);
        command.args(["--chdir", &layout.work_dir_str, "--", ctx.compiler_str]);
        command.args(final_args);
        command
    } else {
        let mut command = Command::new(ctx.compiler_str);
        command.env_clear();
        if let Ok(path_env) = std::env::var("PATH") {
            command.env("PATH", path_env);
        }
        command.env("TZ", &profile.tz);
        command.env("LC_ALL", &profile.lc_all);
        command.env("LANG", &profile.lang);
        command.env("SOURCE_DATE_EPOCH", &profile.source_date_epoch);
        command.env("HOSTNAME", &profile.hostname);
        command.current_dir(&layout.work_dir);
        command.args(final_args);
        command
    }
}

fn validate_source_directory(path: &Path) -> Result<(), Error> {
    if path.as_os_str().is_empty() {
        return Err(Error::Policy("perturb-source-dir-empty".to_string()));
    }
    let metadata = fs::symlink_metadata(path).map_err(|source| Error::Io {
        context: format!("stat-perturb-source-dir:{}", path.display()),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Policy(format!("perturb-source-dir-is-symlink:{}", path.display())));
    }
    if !metadata.is_dir() {
        return Err(Error::Policy(format!("perturb-source-dir-not-directory:{}", path.display())));
    }
    Ok(())
}

fn resolve_existing_executable(path: &Path, context: &str) -> Result<PathBuf, Error> {
    if path.as_os_str().is_empty() {
        return Err(Error::Policy(format!("{context}-path-empty")));
    }
    let canonical = fs::canonicalize(path).map_err(|source| Error::Io {
        context: format!("canonicalize-{context}:{}", path.display()),
        source,
    })?;
    let metadata = fs::metadata(&canonical).map_err(|source| Error::Io {
        context: format!("stat-{context}:{}", canonical.display()),
        source,
    })?;
    if !metadata.is_file() {
        return Err(Error::Policy(format!("{context}-not-regular-file:{}", canonical.display())));
    }
    Ok(canonical)
}

fn path_to_utf8(path: &Path, code: &str) -> Result<String, Error> {
    path.to_str().map(str::to_string).ok_or_else(|| Error::Policy(format!("{code}:{}", path.display())))
}

/// Portable, non-symlink, strictly bounded recursive directory copy used by
/// `perturb-check` to duplicate source trees into opposing scratch profiles.
fn copy_directory_bounded(source_dir: &Path, dest_dir: &Path) -> Result<(), Error> {
    let mut budget = CopyBudget {
        entries: 0,
        total_bytes: 0,
    };
    copy_directory_recursive(source_dir, dest_dir, 0, &mut budget)
}

fn copy_directory_recursive(
    source_dir: &Path,
    dest_dir: &Path,
    depth: usize,
    budget: &mut CopyBudget,
) -> Result<(), Error> {
    if depth > MAX_PERTURB_COPY_DEPTH {
        return Err(Error::Bound(format!("perturb-source-depth-exceeded:{depth}>{MAX_PERTURB_COPY_DEPTH}")));
    }
    let read_dir = fs::read_dir(source_dir).map_err(|source| Error::Io {
        context: format!("read-perturb-source-dir:{}", source_dir.display()),
        source,
    })?;
    let mut names = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res.map_err(|source| Error::Io {
            context: format!("entry-perturb-source-dir:{}", source_dir.display()),
            source,
        })?;
        names.push(entry.file_name());
    }
    names.sort();

    for name in names {
        budget.entries = budget.entries.saturating_add(1);
        if budget.entries > MAX_PERTURB_COPY_ENTRIES {
            return Err(Error::Bound(format!(
                "perturb-source-entry-limit-exceeded:{}>{MAX_PERTURB_COPY_ENTRIES}",
                budget.entries
            )));
        }
        let src_path = source_dir.join(&name);
        let dst_path = dest_dir.join(&name);
        let metadata = fs::symlink_metadata(&src_path).map_err(|source| Error::Io {
            context: format!("stat-perturb-source-entry:{}", src_path.display()),
            source,
        })?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(Error::Policy(format!("perturb-source-symlink-rejected:{}", src_path.display())));
        }
        if file_type.is_dir() {
            fs::create_dir_all(&dst_path).map_err(|source| Error::Io {
                context: format!("create-perturb-dest-dir:{}", dst_path.display()),
                source,
            })?;
            copy_directory_recursive(&src_path, &dst_path, depth.saturating_add(1), budget)?;
        } else if file_type.is_file() {
            copy_regular_file_bounded(&src_path, &dst_path, metadata.len(), budget)?;
        } else {
            return Err(Error::Policy(format!("perturb-source-unsupported-file-type:{}", src_path.display())));
        }
    }
    Ok(())
}

fn copy_regular_file_bounded(
    src_path: &Path,
    dst_path: &Path,
    expected_len: u64,
    budget: &mut CopyBudget,
) -> Result<(), Error> {
    let remaining = MAX_PERTURB_COPY_TOTAL_BYTES
        .checked_sub(budget.total_bytes)
        .ok_or_else(|| Error::Bound(format!("perturb-source-byte-limit-exceeded:{MAX_PERTURB_COPY_TOTAL_BYTES}")))?;
    if expected_len > remaining {
        return Err(Error::Bound(format!(
            "perturb-source-byte-limit-exceeded:{}>{MAX_PERTURB_COPY_TOTAL_BYTES}",
            budget.total_bytes.saturating_add(expected_len)
        )));
    }
    let src_file = File::open(src_path).map_err(|source| Error::Io {
        context: format!("open-perturb-source-file:{}", src_path.display()),
        source,
    })?;
    let mut dst_file = File::create(dst_path).map_err(|source| Error::Io {
        context: format!("create-perturb-dest-file:{}", dst_path.display()),
        source,
    })?;
    let mut limited = src_file.take(remaining.saturating_add(1));
    let copied = std::io::copy(&mut limited, &mut dst_file).map_err(|source| Error::Io {
        context: format!("copy-perturb-source-file:{}", src_path.display()),
        source,
    })?;
    if copied > remaining {
        return Err(Error::Bound(format!("perturb-source-byte-limit-exceeded:{MAX_PERTURB_COPY_TOTAL_BYTES}")));
    }
    budget.total_bytes = budget.total_bytes.saturating_add(copied);
    Ok(())
}

/// Read an artifact file using strictly bounded, portable non-symlink I/O.
fn read_artifact_bounded(path: &Path) -> Result<Vec<u8>, Error> {
    read_artifact_bounded_with_permissions(path).map(|(bytes, _)| bytes)
}

/// Read an artifact file and capture its permissions from the single opened
/// file descriptor (eliminating path re-stat TOCTOU).
fn read_artifact_bounded_with_permissions(path: &Path) -> Result<(Vec<u8>, fs::Permissions), Error> {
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
    let opened_meta = file.metadata().map_err(|source| Error::Io {
        context: format!("fstat-repro-artifact:{}", path.display()),
        source,
    })?;
    if !opened_meta.is_file() {
        return Err(Error::Policy(format!("repro-artifact-path-not-regular-file:{}", path.display())));
    }
    if opened_meta.len() > max_bytes {
        return Err(Error::Bound(format!("repro-artifact-too-large:{}>{MAX_ARTIFACT_BYTES}", opened_meta.len())));
    }
    let permissions = opened_meta.permissions();
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes).map_err(|source| Error::Io {
        context: format!("read-repro-artifact:{}", path.display()),
        source,
    })?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(Error::Bound(format!("repro-artifact-too-large:{}>{MAX_ARTIFACT_BYTES}", bytes.len())));
    }
    Ok((bytes, permissions))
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
    reject_existing_or_symlink_path(path, "quorum-key-path")
}

fn reject_existing_or_symlink_path(path: &Path, prefix: &str) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(Error::Policy(format!("{prefix}-is-symlink:{}", path.display())))
            } else if !metadata.is_file() {
                Err(Error::Policy(format!("{prefix}-not-regular-file:{}", path.display())))
            } else {
                Err(Error::Policy(format!("{prefix}-already-exists:{}", path.display())))
            }
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            context: format!("stat-{prefix}:{}", path.display()),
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

fn validate_relative_output_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.bytes().any(|byte| byte.is_ascii_control())
        || name.split('/').any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return Err(format!("invalid-output-name:{name}:{}", usage()));
    }
    Ok(())
}

fn parse_perturb_check_args(arguments: &[String]) -> Result<PerturbCheckArgs, String> {
    let Some(separator_idx) = arguments.iter().position(|arg| arg == "--") else {
        return Err(format!("missing-compiler-args-separator:--:{}", usage()));
    };
    let option_args = &arguments[..separator_idx];
    let compiler_args = arguments[separator_idx.saturating_add(1)..].to_vec();
    if compiler_args.is_empty() {
        return Err(format!("missing-compiler-args:{}", usage()));
    }

    let mut value_flags = BTreeMap::<String, String>::new();
    let mut canonical_remap = false;
    let mut canonicalize_ar = false;
    let mut canonicalize_archives = false;
    let mut canonicalize_elf = false;
    let mut no_canonical_sandbox = false;
    let mut allow_entropy_leaks = false;

    let mut index = 0usize;
    while index < option_args.len() {
        let flag = option_args[index].as_str();
        match flag {
            "--source-dir" | "--compiler" | "--output-name" | "--bwrap" => {
                let Some(value) = option_args.get(index.saturating_add(1)) else {
                    return Err(format!("missing-option-value:{flag}:{}", usage()));
                };
                if value.is_empty() {
                    return Err(format!("empty-option-value:{flag}:{}", usage()));
                }
                if value_flags.insert(flag.to_string(), value.clone()).is_some() {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                index = index.saturating_add(2);
            }
            "--canonical-remap" => {
                if canonical_remap {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                canonical_remap = true;
                index = index.saturating_add(1);
            }
            "--canonicalize-ar" => {
                if canonicalize_ar {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                canonicalize_ar = true;
                index = index.saturating_add(1);
            }
            "--canonicalize-archives" => {
                if canonicalize_archives {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                canonicalize_archives = true;
                index = index.saturating_add(1);
            }
            "--canonicalize-elf" => {
                if canonicalize_elf {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                canonicalize_elf = true;
                index = index.saturating_add(1);
            }
            "--no-canonical-sandbox" => {
                if no_canonical_sandbox {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                no_canonical_sandbox = true;
                index = index.saturating_add(1);
            }
            "--allow-entropy-leaks" => {
                if allow_entropy_leaks {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                allow_entropy_leaks = true;
                index = index.saturating_add(1);
            }
            _ => return Err(format!("unknown-option:{flag}:{}", usage())),
        }
    }

    if canonicalize_ar && canonicalize_archives {
        return Err(format!("conflicting-options:--canonicalize-ar:--canonicalize-archives:{}", usage()));
    }
    if canonicalize_ar && canonicalize_elf {
        return Err(format!("conflicting-options:--canonicalize-ar:--canonicalize-elf:{}", usage()));
    }

    let output_name = required_flag(&value_flags, "--output-name")?;
    validate_relative_output_name(&output_name)?;

    Ok(PerturbCheckArgs {
        source_dir: PathBuf::from(required_flag(&value_flags, "--source-dir")?),
        compiler: PathBuf::from(required_flag(&value_flags, "--compiler")?),
        output_name,
        bwrap: value_flags.get("--bwrap").map(PathBuf::from),
        canonical_remap,
        canonicalize_ar,
        canonicalize_archives,
        canonicalize_elf,
        no_canonical_sandbox,
        allow_entropy_leaks,
        compiler_args,
    })
}

fn parse_canonicalize_ar_args(arguments: &[String]) -> Result<CanonicalizeArArgs, String> {
    let mut value_flags = BTreeMap::<String, String>::new();
    let mut sort_members = false;
    let mut index = 0usize;
    while index < arguments.len() {
        let flag = arguments[index].as_str();
        match flag {
            "--input" | "--output" => {
                let Some(value) = arguments.get(index.saturating_add(1)) else {
                    return Err(format!("missing-option-value:{flag}:{}", usage()));
                };
                if value.is_empty() {
                    return Err(format!("empty-option-value:{flag}:{}", usage()));
                }
                if value_flags.insert(flag.to_string(), value.clone()).is_some() {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                index = index.saturating_add(2);
            }
            "--sort-members" => {
                if sort_members {
                    return Err(format!("duplicate-option:{flag}:{}", usage()));
                }
                sort_members = true;
                index = index.saturating_add(1);
            }
            _ => return Err(format!("unknown-option:{flag}:{}", usage())),
        }
    }
    Ok(CanonicalizeArArgs {
        input: PathBuf::from(required_flag(&value_flags, "--input")?),
        output: PathBuf::from(required_flag(&value_flags, "--output")?),
        sort_members,
    })
}

fn parse_canonicalize_tar_args(arguments: &[String]) -> Result<CanonicalizeTarArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeTarArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
    })
}

fn parse_canonicalize_zip_args(arguments: &[String]) -> Result<CanonicalizeZipArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeZipArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
    })
}

fn parse_canonicalize_gz_args(arguments: &[String]) -> Result<CanonicalizeGzArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeGzArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
    })
}

fn parse_canonicalize_elf_args(arguments: &[String]) -> Result<CanonicalizeElfArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeElfArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
    })
}

fn parse_canonicalize_macho_args(arguments: &[String]) -> Result<CanonicalizeMachoArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeMachoArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
    })
}

fn parse_canonicalize_auto_args(arguments: &[String]) -> Result<CanonicalizeAutoArgs, String> {
    let flags = parse_flag_map(arguments, &["--input", "--output"])?;
    Ok(CanonicalizeAutoArgs {
        input: PathBuf::from(required_flag(&flags, "--input")?),
        output: PathBuf::from(required_flag(&flags, "--output")?),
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
     remap-plan --work-dir DIR --stage-dir DIR [--input-root DIR]... [--compiler PATH] | \
     perturb-check --source-dir DIR --compiler PATH --output-name FILE [--bwrap PATH] [--canonical-remap] [--canonicalize-ar] [--canonicalize-archives] [--canonicalize-elf] [--no-canonical-sandbox] [--allow-entropy-leaks] -- <ARGS...> | \
     canonicalize-ar --input PATH --output PATH [--sort-members] | \
     canonicalize-tar --input PATH --output PATH | \
     canonicalize-zip --input PATH --output PATH | \
     canonicalize-gz --input PATH --output PATH | \
     canonicalize-elf --input PATH --output PATH | \
     canonicalize-macho --input PATH --output PATH | \
     canonicalize-auto --input PATH --output PATH"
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

    #[test]
    fn parse_perturb_check_args_accepts_valid_and_rejects_invalid() {
        let parsed = parse_args(&[
            "perturb-check".to_string(),
            "--source-dir".to_string(),
            "/tmp/src".to_string(),
            "--compiler".to_string(),
            "/nix/store/x/bin/rustc".to_string(),
            "--output-name".to_string(),
            "libdemo.rlib".to_string(),
            "--bwrap".to_string(),
            "/nix/store/y/bin/bwrap".to_string(),
            "--canonical-remap".to_string(),
            "--canonicalize-ar".to_string(),
            "--".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--out-dir".to_string(),
            "{OUT}".to_string(),
            "{SRC}/lib.rs".to_string(),
        ])
        .expect("valid perturb-check args");
        assert_eq!(
            parsed,
            QuorumCommand::PerturbCheck(PerturbCheckArgs {
                source_dir: PathBuf::from("/tmp/src"),
                compiler: PathBuf::from("/nix/store/x/bin/rustc"),
                output_name: "libdemo.rlib".to_string(),
                bwrap: Some(PathBuf::from("/nix/store/y/bin/bwrap")),
                canonical_remap: true,
                canonicalize_ar: true,
                canonicalize_archives: false,
                canonicalize_elf: false,
                no_canonical_sandbox: false,
                allow_entropy_leaks: false,
                compiler_args: vec![
                    "--crate-type".to_string(),
                    "rlib".to_string(),
                    "--out-dir".to_string(),
                    "{OUT}".to_string(),
                    "{SRC}/lib.rs".to_string(),
                ],
            })
        );

        // Duplicate --canonicalize-ar must be rejected.
        assert!(
            parse_args(&[
                "perturb-check".to_string(),
                "--source-dir".to_string(),
                "/tmp/src".to_string(),
                "--compiler".to_string(),
                "/bin/rustc".to_string(),
                "--output-name".to_string(),
                "lib.rlib".to_string(),
                "--canonicalize-ar".to_string(),
                "--canonicalize-ar".to_string(),
                "--".to_string(),
                "{SRC}/lib.rs".to_string(),
            ])
            .is_err()
        );

        // Missing `--` separator, empty compiler args, or traversal `--output-name` must fail with
        // usage.
        assert!(parse_args(&["perturb-check".to_string()]).is_err());
        assert!(
            parse_args(&[
                "perturb-check".to_string(),
                "--source-dir".to_string(),
                "/tmp/src".to_string(),
                "--compiler".to_string(),
                "/bin/rustc".to_string(),
                "--output-name".to_string(),
                "lib.rlib".to_string(),
                "--".to_string(),
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "perturb-check".to_string(),
                "--source-dir".to_string(),
                "/tmp/src".to_string(),
                "--compiler".to_string(),
                "/bin/rustc".to_string(),
                "--output-name".to_string(),
                "../escape.rlib".to_string(),
                "--".to_string(),
                "{SRC}/lib.rs".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_canonicalize_ar_args_accepts_valid_and_rejects_invalid() {
        let basic = parse_args(&[
            "canonicalize-ar".to_string(),
            "--input".to_string(),
            "/tmp/in.rlib".to_string(),
            "--output".to_string(),
            "/tmp/out.rlib".to_string(),
        ])
        .expect("valid canonicalize-ar args");
        assert_eq!(
            basic,
            QuorumCommand::CanonicalizeAr(CanonicalizeArArgs {
                input: PathBuf::from("/tmp/in.rlib"),
                output: PathBuf::from("/tmp/out.rlib"),
                sort_members: false,
            })
        );

        let sorted = parse_args(&[
            "canonicalize-ar".to_string(),
            "--sort-members".to_string(),
            "--input".to_string(),
            "/tmp/in.a".to_string(),
            "--output".to_string(),
            "/tmp/out.a".to_string(),
        ])
        .expect("valid canonicalize-ar with --sort-members");
        assert_eq!(
            sorted,
            QuorumCommand::CanonicalizeAr(CanonicalizeArArgs {
                input: PathBuf::from("/tmp/in.a"),
                output: PathBuf::from("/tmp/out.a"),
                sort_members: true,
            })
        );

        assert!(parse_args(&["canonicalize-ar".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-ar".to_string(),
                "--input".to_string(),
                "/tmp/in.a".to_string()
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "canonicalize-ar".to_string(),
                "--input".to_string(),
                "/tmp/in.a".to_string(),
                "--output".to_string(),
                "/tmp/out.a".to_string(),
                "--sort-members".to_string(),
                "--sort-members".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_canonicalize_tar_args_accepts_valid_and_rejects_invalid() {
        let parsed = parse_args(&[
            "canonicalize-tar".to_string(),
            "--input".to_string(),
            "/tmp/source.tar".to_string(),
            "--output".to_string(),
            "/tmp/canonical.tar".to_string(),
        ])
        .expect("valid canonicalize-tar args");
        assert_eq!(
            parsed,
            QuorumCommand::CanonicalizeTar(CanonicalizeTarArgs {
                input: PathBuf::from("/tmp/source.tar"),
                output: PathBuf::from("/tmp/canonical.tar"),
            })
        );

        assert!(parse_args(&["canonicalize-tar".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-tar".to_string(),
                "--input".to_string(),
                "/tmp/source.tar".to_string(),
            ])
            .is_err()
        );
        assert!(
            parse_args(&[
                "canonicalize-tar".to_string(),
                "--input".to_string(),
                "/tmp/source.tar".to_string(),
                "--output".to_string(),
                "/tmp/canonical.tar".to_string(),
                "--unknown".to_string(),
                "1".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_canonicalize_zip_and_gz_args_accept_valid_and_reject_invalid() {
        let zip_parsed = parse_args(&[
            "canonicalize-zip".to_string(),
            "--input".to_string(),
            "/tmp/source.whl".to_string(),
            "--output".to_string(),
            "/tmp/canonical.whl".to_string(),
        ])
        .expect("valid canonicalize-zip args");
        assert_eq!(
            zip_parsed,
            QuorumCommand::CanonicalizeZip(CanonicalizeZipArgs {
                input: PathBuf::from("/tmp/source.whl"),
                output: PathBuf::from("/tmp/canonical.whl"),
            })
        );

        let gz_parsed = parse_args(&[
            "canonicalize-gz".to_string(),
            "--input".to_string(),
            "/tmp/source.tar.gz".to_string(),
            "--output".to_string(),
            "/tmp/canonical.tar.gz".to_string(),
        ])
        .expect("valid canonicalize-gz args");
        assert_eq!(
            gz_parsed,
            QuorumCommand::CanonicalizeGz(CanonicalizeGzArgs {
                input: PathBuf::from("/tmp/source.tar.gz"),
                output: PathBuf::from("/tmp/canonical.tar.gz"),
            })
        );

        assert!(parse_args(&["canonicalize-zip".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-zip".to_string(),
                "--input".to_string(),
                "/tmp/a.zip".to_string()
            ])
            .is_err()
        );
        assert!(parse_args(&["canonicalize-gz".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-gz".to_string(),
                "--output".to_string(),
                "/tmp/a.gz".to_string()
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_canonicalize_auto_and_perturb_check_canonicalize_archives_args() {
        let auto_parsed = parse_args(&[
            "canonicalize-auto".to_string(),
            "--input".to_string(),
            "/tmp/artifact.bin".to_string(),
            "--output".to_string(),
            "/tmp/canonical.bin".to_string(),
        ])
        .expect("valid canonicalize-auto args");
        assert_eq!(
            auto_parsed,
            QuorumCommand::CanonicalizeAuto(CanonicalizeAutoArgs {
                input: PathBuf::from("/tmp/artifact.bin"),
                output: PathBuf::from("/tmp/canonical.bin"),
            })
        );
        assert!(parse_args(&["canonicalize-auto".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-auto".to_string(),
                "--input".to_string(),
                "/tmp/a".to_string(),
            ])
            .is_err()
        );

        let perturb = parse_args(&[
            "perturb-check".to_string(),
            "--source-dir".to_string(),
            "/tmp/src".to_string(),
            "--compiler".to_string(),
            "/bin/rustc".to_string(),
            "--output-name".to_string(),
            "libdemo.rlib".to_string(),
            "--canonicalize-archives".to_string(),
            "--".to_string(),
            "{SRC}/lib.rs".to_string(),
        ])
        .expect("valid perturb-check --canonicalize-archives args");
        assert_eq!(
            perturb,
            QuorumCommand::PerturbCheck(PerturbCheckArgs {
                source_dir: PathBuf::from("/tmp/src"),
                compiler: PathBuf::from("/bin/rustc"),
                output_name: "libdemo.rlib".to_string(),
                bwrap: None,
                canonical_remap: false,
                canonicalize_ar: false,
                canonicalize_archives: true,
                canonicalize_elf: false,
                no_canonical_sandbox: false,
                allow_entropy_leaks: false,
                compiler_args: vec!["{SRC}/lib.rs".to_string()],
            })
        );

        // Duplicate --canonicalize-archives must fail.
        assert!(
            parse_args(&[
                "perturb-check".to_string(),
                "--source-dir".to_string(),
                "/tmp/src".to_string(),
                "--compiler".to_string(),
                "/bin/rustc".to_string(),
                "--output-name".to_string(),
                "libdemo.rlib".to_string(),
                "--canonicalize-archives".to_string(),
                "--canonicalize-archives".to_string(),
                "--".to_string(),
                "{SRC}/lib.rs".to_string(),
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_canonicalize_elf_and_perturb_check_canonicalize_elf_args() {
        let elf_parsed = parse_args(&[
            "canonicalize-elf".to_string(),
            "--input".to_string(),
            "/tmp/app.elf".to_string(),
            "--output".to_string(),
            "/tmp/app.canon.elf".to_string(),
        ])
        .expect("valid canonicalize-elf args");
        assert_eq!(
            elf_parsed,
            QuorumCommand::CanonicalizeElf(CanonicalizeElfArgs {
                input: PathBuf::from("/tmp/app.elf"),
                output: PathBuf::from("/tmp/app.canon.elf"),
            })
        );
        assert!(parse_args(&["canonicalize-elf".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-elf".to_string(),
                "--input".to_string(),
                "/tmp/app.elf".to_string(),
            ])
            .is_err()
        );

        let perturb = parse_args(&[
            "perturb-check".to_string(),
            "--source-dir".to_string(),
            "/tmp/src".to_string(),
            "--compiler".to_string(),
            "/bin/rustc".to_string(),
            "--output-name".to_string(),
            "demo".to_string(),
            "--canonicalize-elf".to_string(),
            "--".to_string(),
            "{SRC}/main.rs".to_string(),
        ])
        .expect("valid perturb-check --canonicalize-elf args");
        assert_eq!(
            perturb,
            QuorumCommand::PerturbCheck(PerturbCheckArgs {
                source_dir: PathBuf::from("/tmp/src"),
                compiler: PathBuf::from("/bin/rustc"),
                output_name: "demo".to_string(),
                bwrap: None,
                canonical_remap: false,
                canonicalize_ar: false,
                canonicalize_archives: false,
                canonicalize_elf: true,
                no_canonical_sandbox: false,
                allow_entropy_leaks: false,
                compiler_args: vec!["{SRC}/main.rs".to_string()],
            })
        );

        // Duplicate --canonicalize-elf must fail.
        assert!(
            parse_args(&[
                "perturb-check".to_string(),
                "--source-dir".to_string(),
                "/tmp/src".to_string(),
                "--compiler".to_string(),
                "/bin/rustc".to_string(),
                "--output-name".to_string(),
                "demo".to_string(),
                "--canonicalize-elf".to_string(),
                "--canonicalize-elf".to_string(),
                "--".to_string(),
                "{SRC}/main.rs".to_string(),
            ])
            .is_err()
        );

        // Conflicting --canonicalize-ar + --canonicalize-elf and --canonicalize-ar +
        // --canonicalize-archives MUST fail closed at parse time so reports never claim shadowed
        // flags.
        let ar_elf_conflict = parse_args(&[
            "perturb-check".to_string(),
            "--source-dir".to_string(),
            "/tmp/src".to_string(),
            "--compiler".to_string(),
            "/bin/rustc".to_string(),
            "--output-name".to_string(),
            "demo".to_string(),
            "--canonicalize-ar".to_string(),
            "--canonicalize-elf".to_string(),
            "--".to_string(),
            "{SRC}/main.rs".to_string(),
        ]);
        assert!(ar_elf_conflict.unwrap_err().contains("conflicting-options:--canonicalize-ar:--canonicalize-elf"));

        let ar_archives_conflict = parse_args(&[
            "perturb-check".to_string(),
            "--source-dir".to_string(),
            "/tmp/src".to_string(),
            "--compiler".to_string(),
            "/bin/rustc".to_string(),
            "--output-name".to_string(),
            "libdemo.rlib".to_string(),
            "--canonicalize-ar".to_string(),
            "--canonicalize-archives".to_string(),
            "--".to_string(),
            "{SRC}/lib.rs".to_string(),
        ]);
        assert!(
            ar_archives_conflict
                .unwrap_err()
                .contains("conflicting-options:--canonicalize-ar:--canonicalize-archives")
        );
    }

    #[test]
    fn parse_canonicalize_macho_args_validates_required_flags() {
        let parsed = parse_args(&[
            "canonicalize-macho".to_string(),
            "--input".to_string(),
            "/tmp/app.macho".to_string(),
            "--output".to_string(),
            "/tmp/app.canon.macho".to_string(),
        ])
        .expect("valid canonicalize-macho args");
        assert_eq!(
            parsed,
            QuorumCommand::CanonicalizeMacho(CanonicalizeMachoArgs {
                input: PathBuf::from("/tmp/app.macho"),
                output: PathBuf::from("/tmp/app.canon.macho"),
            })
        );
        assert!(parse_args(&["canonicalize-macho".to_string()]).is_err());
        assert!(
            parse_args(&[
                "canonicalize-macho".to_string(),
                "--input".to_string(),
                "/tmp/app.macho".to_string(),
            ])
            .is_err()
        );
        assert!(usage().contains("canonicalize-macho --input PATH --output PATH"));
    }
}
