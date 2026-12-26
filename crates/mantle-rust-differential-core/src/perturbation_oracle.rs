//! Pure-Rust 10-Axis Hostile Perturbation Oracle & Deterministic Build Policy Engine
//! (`mantle.perturbation-repro.v1`).
//!
//! This module performs zero filesystem, environment, process, clock, or network I/O.
//! It defines the 10 adversarial perturbation axes, synthesizes canonical scrubbed
//! environments and deterministic `rustc` invocation flags, detects host-path leaks
//! in compiled artifacts, and mints a linear, non-forgeable [`VerifiedBitReproducibleBuild`]
//! witness only when two independent builds under distinct hostile perturbation profiles
//! produce exact 32-byte identical artifact digests and byte lengths with zero leaked
//! host paths.
//!
//! # Non-Forgeability & Linearity Invariants
//!
//! [`VerifiedBitReproducibleBuild`] has private fields, exposes no `pub fn new`, and
//! intentionally omits `Clone`, `Copy`, `Default`, and `serde::Deserialize`:
//!
//! 1. External struct-literal forging is rejected at compile time:
//! ```compile_fail,E0451
//! use std::collections::BTreeSet;
//! use mantle_rust_differential_core::Digest;
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! let _forged = VerifiedBitReproducibleBuild {
//!     schema: String::from("mantle.perturbation-repro.v1"),
//!     artifact_label: String::from("app"),
//!     artifact_digest_bytes: [0u8; 32],
//!     artifact_byte_len: 1,
//!     profile_a_digest: Digest::from_slice(b"a"),
//!     profile_b_digest: Digest::from_slice(b"b"),
//!     perturbed_axes: BTreeSet::new(),
//!     witness_digest: Digest::from_slice(b"w"),
//! };
//! ```
//!
//! 2. `Default` forging is rejected at compile time:
//! ```compile_fail,E0599
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! let _forged = VerifiedBitReproducibleBuild::default();
//! ```
//!
//! 3. `Deserialize` forging via `serde_json` is rejected at compile time:
//! ```compile_fail,E0277
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! let _forged: VerifiedBitReproducibleBuild = serde_json::from_str("{}").unwrap();
//! ```
//!
//! 4. Unchecked `new()` constructor does not exist:
//! ```compile_fail,E0599
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! let _forged = VerifiedBitReproducibleBuild::new();
//! ```
//!
//! 5. Duplicating a linear witness via `Clone` is rejected at compile time:
//! ```compile_fail,E0277
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! fn duplicate(witness: &VerifiedBitReproducibleBuild) -> VerifiedBitReproducibleBuild {
//!     Clone::clone(witness)
//! }
//! ```
//!
//! 6. Duplicating a linear witness via `Copy` (use-after-move) is rejected at compile time:
//! ```compile_fail,E0382
//! use mantle_rust_differential_core::perturbation_oracle::VerifiedBitReproducibleBuild;
//! fn split(
//!     witness: VerifiedBitReproducibleBuild,
//! ) -> (VerifiedBitReproducibleBuild, VerifiedBitReproducibleBuild) {
//!     let first = witness;
//!     let second = witness;
//!     (first, second)
//! }
//! ```

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::Digest;

/// Canonical schema identifier for Mantle's 10-axis perturbation reproducibility oracle.
pub const PERTURBATION_SCHEMA_V1: &str = "mantle.perturbation-repro.v1";

/// Domain-separation prefix for profile identity digests.
pub const PROFILE_DOMAIN_V1: &[u8] = b"mantle.perturbation-repro.profile.v1\0";

/// Domain-separation prefix for verified reproducibility witness digests.
pub const WITNESS_DOMAIN_V1: &[u8] = b"mantle.perturbation-repro.witness.v1\0";

/// Exact number of adversarial perturbation axes modeled by the oracle.
pub const ALL_PERTURBATION_AXIS_COUNT: usize = 10;

/// Canonical virtual source directory mapped via `--remap-path-prefix`.
pub const CANONICAL_SOURCE_ROOT: &str = "/mantle/src";

/// Canonical virtual output directory mapped via `--remap-path-prefix`.
pub const CANONICAL_OUT_ROOT: &str = "/mantle/out";

/// Canonical virtual temporary directory mapped via `--remap-path-prefix`.
pub const CANONICAL_TMP_ROOT: &str = "/mantle/tmp";

/// Canonical virtual home directory mapped via `--remap-path-prefix`.
pub const CANONICAL_HOME_ROOT: &str = "/mantle/home";

/// Canonical virtual sysroot directory mapped via `--remap-path-prefix`.
pub const CANONICAL_SYSROOT_ROOT: &str = "/mantle/sysroot";

/// Canonical `SOURCE_DATE_EPOCH` value injected by Mantle deterministic builds.
pub const CANONICAL_SOURCE_DATE_EPOCH: &str = "0";

/// Canonical timezone injected by Mantle deterministic builds.
pub const CANONICAL_TZ: &str = "UTC";

/// Canonical POSIX locale injected by Mantle deterministic builds.
pub const CANONICAL_LC_ALL: &str = "C";

/// Canonical `ZERO_AR_DATE` value for deterministic archive headers.
pub const CANONICAL_ZERO_AR_DATE: &str = "1";

/// Canonical user name injected into scrubbed build environments.
pub const CANONICAL_USER: &str = "mantle";

/// Canonical hostname injected into scrubbed build environments.
pub const CANONICAL_HOSTNAME: &str = "mantle-builder";

/// Canonical octal umask enforced by deterministic policy.
pub const CANONICAL_UMASK_OCTAL: &str = "0022";

/// Canonical codegen unit count for deterministic LLVM codegen.
pub const CANONICAL_CODEGEN_UNITS: u16 = 1;

/// Maximum permitted length in bytes for single profile string fields.
pub const MAX_FIELD_BYTES: usize = 4096;

/// Ambient compiler/linker noise environment variables unconditionally stripped.
pub const STRIPPED_AMBIENT_COMPILER_ENV_KEYS: [&str; 12] = [
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOCFLAGS",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC_LOG",
    "CARGO_INCREMENTAL",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "CPATH",
    "C_INCLUDE_PATH",
];

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// The 10 adversarial host/environment perturbation axes exercised by the oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerturbationAxis {
    BuildDirPathLength,
    Timezone,
    Locale,
    UserAndHome,
    TmpDir,
    WallClockEpoch,
    ParallelCodegenUnits,
    PathOrder,
    AmbientCompilerEnvNoise,
    UmaskAndHostname,
}

impl PerturbationAxis {
    /// Complete ordered list of all 10 adversarial perturbation axes.
    pub const ALL: [Self; ALL_PERTURBATION_AXIS_COUNT] = [
        Self::BuildDirPathLength,
        Self::Timezone,
        Self::Locale,
        Self::UserAndHome,
        Self::TmpDir,
        Self::WallClockEpoch,
        Self::ParallelCodegenUnits,
        Self::PathOrder,
        Self::AmbientCompilerEnvNoise,
        Self::UmaskAndHostname,
    ];

    /// Stable canonical string identifier for this axis.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuildDirPathLength => "build_dir_path_length",
            Self::Timezone => "timezone",
            Self::Locale => "locale",
            Self::UserAndHome => "user_and_home",
            Self::TmpDir => "tmp_dir",
            Self::WallClockEpoch => "wall_clock_epoch",
            Self::ParallelCodegenUnits => "parallel_codegen_units",
            Self::PathOrder => "path_order",
            Self::AmbientCompilerEnvNoise => "ambient_compiler_env_noise",
            Self::UmaskAndHostname => "umask_and_hostname",
        }
    }
}

impl fmt::Display for PerturbationAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fail-closed error variants for perturbation policy synthesis and witness minting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PerturbationError {
    InvalidSchema {
        expected: String,
        actual: String,
    },
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    IdentityComputationFailed,
    EmptyArtifact {
        artifact_label: String,
    },
    ArtifactLabelMismatch {
        left: String,
        right: String,
    },
    HostPathLeakDetected {
        artifact_label: String,
        leaked: Vec<String>,
    },
    IdenticalPerturbationProfiles,
    InsufficientPerturbationAxes {
        required: usize,
        observed: usize,
    },
    ByteLengthDivergence {
        left: u64,
        right: u64,
    },
    DigestDivergence {
        left_hex: String,
        right_hex: String,
    },
}

impl fmt::Display for PerturbationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema { expected, actual } => {
                write!(f, "invalid perturbation schema: expected `{expected}`, got `{actual}`")
            }
            Self::InvalidField { field, reason } => {
                write!(f, "invalid perturbation field `{field}`: {reason}")
            }
            Self::IdentityComputationFailed => write!(f, "failed to compute domain-separated identity digest"),
            Self::EmptyArtifact { artifact_label } => {
                write!(f, "refusing empty build artifact `{artifact_label}`")
            }
            Self::ArtifactLabelMismatch { left, right } => {
                write!(f, "artifact label mismatch: `{left}` vs `{right}`")
            }
            Self::HostPathLeakDetected { artifact_label, leaked } => {
                write!(f, "host path leak detected in `{artifact_label}`: {leaked:?}")
            }
            Self::IdenticalPerturbationProfiles => {
                write!(f, "cannot mint reproducibility witness from identical perturbation profiles")
            }
            Self::InsufficientPerturbationAxes { required, observed } => {
                write!(f, "insufficient perturbed axes: required at least {required}, observed {observed}")
            }
            Self::ByteLengthDivergence { left, right } => {
                write!(f, "artifact byte length diverged: {left} != {right}")
            }
            Self::DigestDivergence { left_hex, right_hex } => {
                write!(f, "artifact 32-byte digest diverged: {left_hex} != {right_hex}")
            }
        }
    }
}

impl core::error::Error for PerturbationError {}

/// Explicit 10-axis hostile perturbation profile for a single build invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerturbationProfile {
    pub profile_id: String,
    pub build_dir: String,
    pub out_dir: String,
    pub timezone: String,
    pub locale: String,
    pub user: String,
    pub home_dir: String,
    pub tmp_dir: String,
    pub wall_clock_epoch: u64,
    pub requested_codegen_units: u16,
    pub path_entries: Vec<String>,
    pub ambient_compiler_env: BTreeMap<String, String>,
    pub umask_octal: String,
    pub hostname: String,
}

impl PerturbationProfile {
    /// Validate that all profile fields are bounded and well-formed.
    pub fn validate(&self) -> Result<(), PerturbationError> {
        check_non_empty_bounded("profile_id", &self.profile_id)?;
        check_non_empty_bounded("build_dir", &self.build_dir)?;
        check_non_empty_bounded("out_dir", &self.out_dir)?;
        check_non_empty_bounded("timezone", &self.timezone)?;
        check_non_empty_bounded("locale", &self.locale)?;
        check_non_empty_bounded("user", &self.user)?;
        check_non_empty_bounded("home_dir", &self.home_dir)?;
        check_non_empty_bounded("tmp_dir", &self.tmp_dir)?;
        check_non_empty_bounded("hostname", &self.hostname)?;

        if self.requested_codegen_units == 0 {
            return Err(PerturbationError::InvalidField {
                field: "requested_codegen_units",
                reason: "must be >= 1",
            });
        }

        if self.path_entries.is_empty() {
            return Err(PerturbationError::InvalidField {
                field: "path_entries",
                reason: "must contain at least one entry",
            });
        }
        for entry in &self.path_entries {
            check_non_empty_bounded("path_entries", entry)?;
        }

        if !is_valid_umask_octal(&self.umask_octal) {
            return Err(PerturbationError::InvalidField {
                field: "umask_octal",
                reason: "must be 3 or 4 octal digits (e.g. 0022 or 0077)",
            });
        }

        for (k, v) in &self.ambient_compiler_env {
            check_non_empty_bounded("ambient_compiler_env.key", k)?;
            if v.len() > MAX_FIELD_BYTES {
                return Err(PerturbationError::InvalidField {
                    field: "ambient_compiler_env.value",
                    reason: "exceeds maximum field length",
                });
            }
        }

        Ok(())
    }

    /// Compute the canonical domain-separated BLAKE3 digest of this perturbation profile.
    pub fn profile_digest(&self) -> Result<Digest, PerturbationError> {
        self.validate()?;
        mantle_rust_plan_core::domain_digest(PROFILE_DOMAIN_V1, self)
            .map_err(|_| PerturbationError::IdentityComputationFailed)
    }

    /// Return the exact set of perturbation axes that genuinely differ between `self` and `other`.
    #[must_use]
    pub fn perturbed_axes_against(&self, other: &Self) -> BTreeSet<PerturbationAxis> {
        let mut axes = BTreeSet::new();

        if self.build_dir != other.build_dir && self.build_dir.len() != other.build_dir.len() {
            axes.insert(PerturbationAxis::BuildDirPathLength);
        }
        if self.timezone != other.timezone {
            axes.insert(PerturbationAxis::Timezone);
        }
        if self.locale != other.locale {
            axes.insert(PerturbationAxis::Locale);
        }
        if self.user != other.user && self.home_dir != other.home_dir {
            axes.insert(PerturbationAxis::UserAndHome);
        }
        if self.tmp_dir != other.tmp_dir {
            axes.insert(PerturbationAxis::TmpDir);
        }
        if self.wall_clock_epoch != other.wall_clock_epoch {
            axes.insert(PerturbationAxis::WallClockEpoch);
        }
        if self.requested_codegen_units != other.requested_codegen_units {
            axes.insert(PerturbationAxis::ParallelCodegenUnits);
        }
        if self.path_entries != other.path_entries {
            axes.insert(PerturbationAxis::PathOrder);
        }
        if self.ambient_compiler_env != other.ambient_compiler_env {
            axes.insert(PerturbationAxis::AmbientCompilerEnvNoise);
        }
        if self.umask_octal != other.umask_octal && self.hostname != other.hostname {
            axes.insert(PerturbationAxis::UmaskAndHostname);
        }

        axes
    }

    /// Render the un-scrubbed hostile ambient environment map used by the Control run.
    #[must_use]
    pub fn hostile_ambient_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("TZ".to_string(), self.timezone.clone());
        env.insert("LC_ALL".to_string(), self.locale.clone());
        env.insert("LANG".to_string(), self.locale.clone());
        env.insert("USER".to_string(), self.user.clone());
        env.insert("LOGNAME".to_string(), self.user.clone());
        env.insert("HOME".to_string(), self.home_dir.clone());
        env.insert("TMPDIR".to_string(), self.tmp_dir.clone());
        env.insert("SOURCE_DATE_EPOCH".to_string(), self.wall_clock_epoch.to_string());
        env.insert("PATH".to_string(), self.path_entries.join(":"));
        env.insert("HOSTNAME".to_string(), self.hostname.clone());
        env.insert("MANTLE_HOSTILE_UMASK".to_string(), self.umask_octal.clone());
        for (key, value) in &self.ambient_compiler_env {
            env.insert(key.clone(), value.clone());
        }
        env
    }

    /// Return host-specific directory/path substrings that must never survive into
    /// Mantle deterministic build outputs.
    #[must_use]
    pub fn forbidden_host_substrings(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for candidate in [
            self.build_dir.as_str(),
            self.out_dir.as_str(),
            self.tmp_dir.as_str(),
            self.home_dir.as_str(),
            "/tmp/",
        ] {
            if !candidate.is_empty() {
                set.insert(candidate.to_string());
            }
        }
        set.into_iter().collect()
    }
}

/// Pure policy inputs describing how Mantle normalizes a build under any hostile profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeterministicPolicyInput {
    pub crate_name: String,
    pub metadata_salt: String,
    pub canonical_path: String,
    pub sysroot_dir: Option<String>,
    pub extra_remap_prefixes: Vec<(String, String)>,
    pub emit_debuginfo: bool,
}

impl DeterministicPolicyInput {
    /// Validate policy inputs before plan synthesis.
    pub fn validate(&self) -> Result<(), PerturbationError> {
        check_non_empty_bounded("crate_name", &self.crate_name)?;
        check_non_empty_bounded("metadata_salt", &self.metadata_salt)?;
        check_non_empty_bounded("canonical_path", &self.canonical_path)?;
        if let Some(sysroot) = &self.sysroot_dir {
            check_non_empty_bounded("sysroot_dir", sysroot)?;
        }
        for (from, to) in &self.extra_remap_prefixes {
            check_non_empty_bounded("extra_remap_prefixes.from", from)?;
            check_non_empty_bounded("extra_remap_prefixes.to", to)?;
        }
        Ok(())
    }
}

/// Synthesized deterministic build plan produced by the oracle for a hostile profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeterministicBuildPlan {
    pub schema: String,
    pub scrubbed_env: BTreeMap<String, String>,
    pub stripped_env_keys: BTreeSet<String>,
    pub rustc_flags: Vec<String>,
    pub canonical_umask_octal: String,
    pub effective_codegen_units: u16,
}

/// Synthesize a canonical scrubbed environment and deterministic `rustc` flag set
/// that neutralizes all 10 hostile perturbation axes.
pub fn synthesize_deterministic_plan(
    profile: &PerturbationProfile,
    policy: &DeterministicPolicyInput,
) -> Result<DeterministicBuildPlan, PerturbationError> {
    profile.validate()?;
    policy.validate()?;

    let mut stripped_env_keys: BTreeSet<String> =
        STRIPPED_AMBIENT_COMPILER_ENV_KEYS.iter().map(|k| (*k).to_string()).collect();
    for key in profile.ambient_compiler_env.keys() {
        stripped_env_keys.insert(key.clone());
    }

    let mut scrubbed_env = BTreeMap::new();
    scrubbed_env.insert("SOURCE_DATE_EPOCH".to_string(), CANONICAL_SOURCE_DATE_EPOCH.to_string());
    scrubbed_env.insert("TZ".to_string(), CANONICAL_TZ.to_string());
    scrubbed_env.insert("LC_ALL".to_string(), CANONICAL_LC_ALL.to_string());
    scrubbed_env.insert("LANG".to_string(), CANONICAL_LC_ALL.to_string());
    scrubbed_env.insert("ZERO_AR_DATE".to_string(), CANONICAL_ZERO_AR_DATE.to_string());
    scrubbed_env.insert("USER".to_string(), CANONICAL_USER.to_string());
    scrubbed_env.insert("LOGNAME".to_string(), CANONICAL_USER.to_string());
    scrubbed_env.insert("HOME".to_string(), CANONICAL_HOME_ROOT.to_string());
    scrubbed_env.insert("HOSTNAME".to_string(), CANONICAL_HOSTNAME.to_string());
    scrubbed_env.insert("PATH".to_string(), policy.canonical_path.clone());
    // TMPDIR remains bound to the host-writable temp path so rustc/linker can write
    // scratch object files, while `--remap-path-prefix` neutralizes any path leak.
    scrubbed_env.insert("TMPDIR".to_string(), profile.tmp_dir.clone());

    let mut rustc_flags = vec![
        format!("--remap-path-prefix={}={}", profile.build_dir, CANONICAL_SOURCE_ROOT),
        format!("--remap-path-prefix={}={}", profile.out_dir, CANONICAL_OUT_ROOT),
        format!("--remap-path-prefix={}={}", profile.tmp_dir, CANONICAL_TMP_ROOT),
        format!("--remap-path-prefix={}={}", profile.home_dir, CANONICAL_HOME_ROOT),
    ];

    if let Some(sysroot) = &policy.sysroot_dir {
        rustc_flags.push(format!("--remap-path-prefix={sysroot}={CANONICAL_SYSROOT_ROOT}"));
    }
    for (from, to) in &policy.extra_remap_prefixes {
        rustc_flags.push(format!("--remap-path-prefix={from}={to}"));
    }

    rustc_flags.push("-C".to_string());
    rustc_flags.push("symbol-mangling-version=v0".to_string());
    rustc_flags.push("-C".to_string());
    rustc_flags.push(format!("codegen-units={CANONICAL_CODEGEN_UNITS}"));
    rustc_flags.push("-C".to_string());
    rustc_flags.push(format!("metadata={}", policy.metadata_salt));
    rustc_flags.push("-C".to_string());
    rustc_flags.push(format!("extra-filename=-{}", policy.metadata_salt));

    if policy.emit_debuginfo {
        rustc_flags.push("-C".to_string());
        rustc_flags.push("debuginfo=2".to_string());
        rustc_flags.push("-C".to_string());
        rustc_flags.push("strip=none".to_string());
    }

    Ok(DeterministicBuildPlan {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        scrubbed_env,
        stripped_env_keys,
        rustc_flags,
        canonical_umask_octal: CANONICAL_UMASK_OCTAL.to_string(),
        effective_codegen_units: CANONICAL_CODEGEN_UNITS,
    })
}

/// Adapter-reported receipt for one concrete build artifact produced under a perturbation profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildArtifactReceipt {
    pub schema: String,
    pub artifact_label: String,
    pub profile: PerturbationProfile,
    pub artifact_digest_bytes: [u8; 32],
    pub artifact_byte_len: u64,
    pub leaked_host_substrings: Vec<String>,
}

impl BuildArtifactReceipt {
    /// Format the 32-byte artifact digest as 64 lowercase hexadecimal characters.
    #[must_use]
    pub fn artifact_digest_hex(&self) -> String {
        encode_lower_hex_32(&self.artifact_digest_bytes)
    }

    /// Validate receipt schema, non-empty artifact size, profile well-formedness, and zero host
    /// leaks.
    pub fn validate(&self) -> Result<(), PerturbationError> {
        if self.schema != PERTURBATION_SCHEMA_V1 {
            return Err(PerturbationError::InvalidSchema {
                expected: PERTURBATION_SCHEMA_V1.to_string(),
                actual: self.schema.clone(),
            });
        }
        check_non_empty_bounded("artifact_label", &self.artifact_label)?;
        self.profile.validate()?;
        if self.artifact_byte_len == 0 {
            return Err(PerturbationError::EmptyArtifact {
                artifact_label: self.artifact_label.clone(),
            });
        }
        if !self.leaked_host_substrings.is_empty() {
            return Err(PerturbationError::HostPathLeakDetected {
                artifact_label: self.artifact_label.clone(),
                leaked: self.leaked_host_substrings.clone(),
            });
        }
        Ok(())
    }
}

/// Serializable attestation emitted by linearly consuming [`VerifiedBitReproducibleBuild`].
///
/// This record is inert data for reporting and JSON logs; it cannot be converted back
/// into a [`VerifiedBitReproducibleBuild`] witness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReproducibilityAttestation {
    pub schema: String,
    pub artifact_label: String,
    pub artifact_digest_hex: String,
    pub artifact_byte_len: u64,
    pub profile_a_digest: Digest,
    pub profile_b_digest: Digest,
    pub perturbed_axes: Vec<PerturbationAxis>,
    pub witness_digest: Digest,
}

/// Linear, non-forgeable cryptographic witness proving two independent builds under
/// distinct hostile perturbation profiles produced bit-for-bit identical artifacts
/// with zero host-path leaks.
///
/// Private fields, absence of `pub fn new`, and omission of `Clone`, `Copy`,
/// `Default`, and `Deserialize` ensure this witness can only be minted by
/// [`verify_bit_reproducible_build`] or [`verify_ten_axis_reproducible_build`].
#[derive(Debug, PartialEq, Eq)]
#[must_use = "VerifiedBitReproducibleBuild is a linear witness that must be consumed or attested"]
pub struct VerifiedBitReproducibleBuild {
    schema: String,
    artifact_label: String,
    artifact_digest_bytes: [u8; 32],
    artifact_byte_len: u64,
    profile_a_digest: Digest,
    profile_b_digest: Digest,
    perturbed_axes: BTreeSet<PerturbationAxis>,
    witness_digest: Digest,
}

impl VerifiedBitReproducibleBuild {
    /// Canonical schema identifier bound into this witness.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Logical label of the verified artifact (e.g. `app_bin` or `libdetcore.rlib`).
    #[must_use]
    pub fn artifact_label(&self) -> &str {
        &self.artifact_label
    }

    /// Exact 32-byte artifact digest matched across both hostile builds.
    #[must_use]
    pub const fn artifact_digest_bytes(&self) -> &[u8; 32] {
        &self.artifact_digest_bytes
    }

    /// Lowercase 64-character hex encoding of the matched 32-byte artifact digest.
    #[must_use]
    pub fn artifact_digest_hex(&self) -> String {
        encode_lower_hex_32(&self.artifact_digest_bytes)
    }

    /// Exact byte length matched across both hostile builds.
    #[must_use]
    pub const fn artifact_byte_len(&self) -> u64 {
        self.artifact_byte_len
    }

    /// Domain-separated digest of perturbation profile A.
    #[must_use]
    pub const fn profile_a_digest(&self) -> &Digest {
        &self.profile_a_digest
    }

    /// Domain-separated digest of perturbation profile B.
    #[must_use]
    pub const fn profile_b_digest(&self) -> &Digest {
        &self.profile_b_digest
    }

    /// Exact set of perturbation axes verified to differ between profile A and profile B.
    #[must_use]
    pub const fn perturbed_axes(&self) -> &BTreeSet<PerturbationAxis> {
        &self.perturbed_axes
    }

    /// Domain-separated cryptographic digest binding the entire witness proof.
    #[must_use]
    pub const fn witness_digest(&self) -> &Digest {
        &self.witness_digest
    }

    /// Linearly consume this witness into a serializable [`ReproducibilityAttestation`].
    #[must_use]
    pub fn into_attestation(self) -> ReproducibilityAttestation {
        ReproducibilityAttestation {
            schema: self.schema,
            artifact_label: self.artifact_label,
            artifact_digest_hex: encode_lower_hex_32(&self.artifact_digest_bytes),
            artifact_byte_len: self.artifact_byte_len,
            profile_a_digest: self.profile_a_digest,
            profile_b_digest: self.profile_b_digest,
            perturbed_axes: self.perturbed_axes.into_iter().collect(),
            witness_digest: self.witness_digest,
        }
    }
}

#[derive(Serialize)]
struct WitnessDigestPayload<'a> {
    schema: &'a str,
    artifact_label: &'a str,
    artifact_digest_hex: &'a str,
    artifact_byte_len: u64,
    profile_a_digest: &'a Digest,
    profile_b_digest: &'a Digest,
    perturbed_axes: &'a BTreeSet<PerturbationAxis>,
}

/// Fail-closed verifier that mints a linear [`VerifiedBitReproducibleBuild`] witness
/// ONLY when:
/// 1. Both receipts conform to `mantle.perturbation-repro.v1`, are non-empty, and contain zero
///    leaked host-path substrings.
/// 2. Both receipts target the same `artifact_label`.
/// 3. The two perturbation profiles are strictly distinct and differ across at least
///    `min_perturbed_axes` independent axes (with `1 <= min_perturbed_axes <= 10`).
/// 4. Both receipts report the exact same `artifact_byte_len` and exact same 32-byte
///    `artifact_digest_bytes`.
pub fn verify_bit_reproducible_build(
    receipt_a: &BuildArtifactReceipt,
    receipt_b: &BuildArtifactReceipt,
    min_perturbed_axes: usize,
) -> Result<VerifiedBitReproducibleBuild, PerturbationError> {
    if min_perturbed_axes == 0 || min_perturbed_axes > ALL_PERTURBATION_AXIS_COUNT {
        return Err(PerturbationError::InvalidField {
            field: "min_perturbed_axes",
            reason: "must be in 1..=10",
        });
    }

    receipt_a.validate()?;
    receipt_b.validate()?;

    if receipt_a.artifact_label != receipt_b.artifact_label {
        return Err(PerturbationError::ArtifactLabelMismatch {
            left: receipt_a.artifact_label.clone(),
            right: receipt_b.artifact_label.clone(),
        });
    }

    let profile_a_digest = receipt_a.profile.profile_digest()?;
    let profile_b_digest = receipt_b.profile.profile_digest()?;
    let perturbed_axes = receipt_a.profile.perturbed_axes_against(&receipt_b.profile);

    if receipt_a.profile == receipt_b.profile || profile_a_digest == profile_b_digest || perturbed_axes.is_empty() {
        return Err(PerturbationError::IdenticalPerturbationProfiles);
    }

    if perturbed_axes.len() < min_perturbed_axes {
        return Err(PerturbationError::InsufficientPerturbationAxes {
            required: min_perturbed_axes,
            observed: perturbed_axes.len(),
        });
    }

    if receipt_a.artifact_byte_len != receipt_b.artifact_byte_len {
        return Err(PerturbationError::ByteLengthDivergence {
            left: receipt_a.artifact_byte_len,
            right: receipt_b.artifact_byte_len,
        });
    }

    if receipt_a.artifact_digest_bytes != receipt_b.artifact_digest_bytes {
        return Err(PerturbationError::DigestDivergence {
            left_hex: receipt_a.artifact_digest_hex(),
            right_hex: receipt_b.artifact_digest_hex(),
        });
    }

    let artifact_digest_hex = receipt_a.artifact_digest_hex();
    let payload = WitnessDigestPayload {
        schema: PERTURBATION_SCHEMA_V1,
        artifact_label: &receipt_a.artifact_label,
        artifact_digest_hex: &artifact_digest_hex,
        artifact_byte_len: receipt_a.artifact_byte_len,
        profile_a_digest: &profile_a_digest,
        profile_b_digest: &profile_b_digest,
        perturbed_axes: &perturbed_axes,
    };
    let witness_digest = mantle_rust_plan_core::domain_digest(WITNESS_DOMAIN_V1, &payload)
        .map_err(|_| PerturbationError::IdentityComputationFailed)?;

    Ok(VerifiedBitReproducibleBuild {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: receipt_a.artifact_label.clone(),
        artifact_digest_bytes: receipt_a.artifact_digest_bytes,
        artifact_byte_len: receipt_a.artifact_byte_len,
        profile_a_digest,
        profile_b_digest,
        perturbed_axes,
        witness_digest,
    })
}

/// Convenience verifier requiring all 10 adversarial perturbation axes to differ.
pub fn verify_ten_axis_reproducible_build(
    receipt_a: &BuildArtifactReceipt,
    receipt_b: &BuildArtifactReceipt,
) -> Result<VerifiedBitReproducibleBuild, PerturbationError> {
    verify_bit_reproducible_build(receipt_a, receipt_b, ALL_PERTURBATION_AXIS_COUNT)
}

/// Pure byte-for-byte difference counter between two compiled artifacts.
///
/// Counts every differing byte index up to `min(left.len(), right.len())` plus
/// the absolute byte-length difference `|left.len() - right.len()|`.
#[must_use]
pub fn count_differing_bytes(left: &[u8], right: &[u8]) -> u64 {
    let common_diffs = left.iter().zip(right.iter()).filter(|(a, b)| a != b).count();
    let len_diff = left.len().abs_diff(right.len());
    (common_diffs + len_diff) as u64
}

/// Pure byte-slice scanner returning every forbidden host substring present in `artifact_bytes`.
#[must_use]
pub fn find_leaked_substrings(artifact_bytes: &[u8], forbidden_needles: &[String]) -> Vec<String> {
    let mut leaked = BTreeSet::new();
    for needle in forbidden_needles {
        let needle_bytes = needle.as_bytes();
        if needle_bytes.is_empty() || needle_bytes.len() > artifact_bytes.len() {
            continue;
        }
        if artifact_bytes.windows(needle_bytes.len()).any(|window| window == needle_bytes) {
            leaked.insert(needle.clone());
        }
    }
    leaked.into_iter().collect()
}

/// Encode a 32-byte digest into exact 64-character lowercase hexadecimal.
#[must_use]
pub fn encode_lower_hex_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(b >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

fn check_non_empty_bounded(field: &'static str, value: &str) -> Result<(), PerturbationError> {
    if value.is_empty() {
        return Err(PerturbationError::InvalidField {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > MAX_FIELD_BYTES {
        return Err(PerturbationError::InvalidField {
            field,
            reason: "exceeds maximum field length",
        });
    }
    Ok(())
}

fn is_valid_umask_octal(value: &str) -> bool {
    (value.len() == 3 || value.len() == 4) && value.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile_a() -> PerturbationProfile {
        let mut ambient = BTreeMap::new();
        ambient.insert("RUSTFLAGS".to_string(), "-C opt-level=0".to_string());
        ambient.insert("CFLAGS".to_string(), "-O0 -DHOSTILE_A=1".to_string());
        PerturbationProfile {
            profile_id: "hostile-a".to_string(),
            build_dir: "/tmp/m/a".to_string(),
            out_dir: "/tmp/m/oa".to_string(),
            timezone: "UTC".to_string(),
            locale: "C".to_string(),
            user: "alice".to_string(),
            home_dir: "/tmp/m/ha".to_string(),
            tmp_dir: "/tmp/m/ta".to_string(),
            wall_clock_epoch: 1_000_000,
            requested_codegen_units: 1,
            path_entries: vec!["/usr/bin".to_string(), "/bin".to_string()],
            ambient_compiler_env: ambient,
            umask_octal: "0022".to_string(),
            hostname: "node-alpha".to_string(),
        }
    }

    fn sample_profile_b() -> PerturbationProfile {
        let mut ambient = BTreeMap::new();
        ambient.insert("RUSTFLAGS".to_string(), "-C opt-level=3 -C debug-assertions=no".to_string());
        ambient.insert("LDFLAGS".to_string(), "-Wl,--as-needed".to_string());
        ambient.insert("RUSTC_LOG".to_string(), "warn".to_string());
        PerturbationProfile {
            profile_id: "hostile-b".to_string(),
            build_dir: "/tmp/mantle-very-long-adversarial-perturbation-build-dir-b".to_string(),
            out_dir: "/tmp/mantle-very-long-adversarial-perturbation-out-dir-b".to_string(),
            timezone: "Pacific/Kiritimati".to_string(),
            locale: "en_US.UTF-8".to_string(),
            user: "bob".to_string(),
            home_dir: "/tmp/mantle-adversarial-home-bob".to_string(),
            tmp_dir: "/tmp/mantle-adversarial-tmp-bob".to_string(),
            wall_clock_epoch: 1_999_999_999,
            requested_codegen_units: 16,
            path_entries: vec!["/bin".to_string(), "/usr/bin".to_string()],
            ambient_compiler_env: ambient,
            umask_octal: "0077".to_string(),
            hostname: "adversary-omega-99.invalid".to_string(),
        }
    }

    fn sample_policy() -> DeterministicPolicyInput {
        DeterministicPolicyInput {
            crate_name: "detprobe".to_string(),
            metadata_salt: "mantle-det-v1".to_string(),
            canonical_path: "/usr/bin:/bin".to_string(),
            sysroot_dir: Some("/nix/store/fake-sysroot".to_string()),
            extra_remap_prefixes: Vec::new(),
            emit_debuginfo: true,
        }
    }

    fn sample_receipt(profile: PerturbationProfile, digest: [u8; 32], len: u64) -> BuildArtifactReceipt {
        BuildArtifactReceipt {
            schema: PERTURBATION_SCHEMA_V1.to_string(),
            artifact_label: "detprobe:bin".to_string(),
            profile,
            artifact_digest_bytes: digest,
            artifact_byte_len: len,
            leaked_host_substrings: Vec::new(),
        }
    }

    #[test]
    fn ten_axes_detected_and_witness_minted_on_exact_match() {
        let a = sample_profile_a();
        let b = sample_profile_b();
        let axes = a.perturbed_axes_against(&b);
        assert_eq!(axes.len(), ALL_PERTURBATION_AXIS_COUNT);
        for axis in PerturbationAxis::ALL {
            assert!(axes.contains(&axis), "missing axis {axis}");
        }

        let digest = [0x42u8; 32];
        let ra = sample_receipt(a, digest, 65_536);
        let rb = sample_receipt(b, digest, 65_536);

        let witness = verify_ten_axis_reproducible_build(&ra, &rb)
            .expect("exact 10-axis match must mint VerifiedBitReproducibleBuild");
        assert_eq!(witness.schema(), PERTURBATION_SCHEMA_V1);
        assert_eq!(witness.artifact_label(), "detprobe:bin");
        assert_eq!(witness.artifact_digest_bytes(), &digest);
        assert_eq!(witness.artifact_digest_hex(), "42".repeat(32));
        assert_eq!(witness.artifact_byte_len(), 65_536);
        assert_eq!(witness.perturbed_axes().len(), ALL_PERTURBATION_AXIS_COUNT);
        assert_ne!(witness.profile_a_digest(), witness.profile_b_digest());

        let attestation = witness.into_attestation();
        assert_eq!(attestation.perturbed_axes.len(), ALL_PERTURBATION_AXIS_COUNT);
        assert_eq!(attestation.artifact_byte_len, 65_536);
    }

    #[test]
    fn fails_closed_on_identical_profiles() {
        let a = sample_profile_a();
        let ra = sample_receipt(a.clone(), [0x11u8; 32], 4096);
        let rb = sample_receipt(a, [0x11u8; 32], 4096);
        let err = verify_bit_reproducible_build(&ra, &rb, 1).expect_err("identical profiles must fail closed");
        assert_eq!(err, PerturbationError::IdenticalPerturbationProfiles);
    }

    #[test]
    fn fails_closed_on_digest_divergence() {
        let ra = sample_receipt(sample_profile_a(), [0x11u8; 32], 4096);
        let rb = sample_receipt(sample_profile_b(), [0x22u8; 32], 4096);
        let err = verify_ten_axis_reproducible_build(&ra, &rb).expect_err("divergent digest must fail closed");
        assert!(matches!(err, PerturbationError::DigestDivergence { .. }));
    }

    #[test]
    fn fails_closed_on_byte_length_divergence() {
        let ra = sample_receipt(sample_profile_a(), [0x11u8; 32], 4096);
        let rb = sample_receipt(sample_profile_b(), [0x11u8; 32], 4097);
        let err = verify_ten_axis_reproducible_build(&ra, &rb).expect_err("length divergence must fail closed");
        assert_eq!(err, PerturbationError::ByteLengthDivergence {
            left: 4096,
            right: 4097
        });
    }

    #[test]
    fn fails_closed_on_insufficient_perturbed_axes() {
        let a = sample_profile_a();
        let mut b = a.clone();
        b.timezone = "Pacific/Kiritimati".to_string();
        let ra = sample_receipt(a, [0x33u8; 32], 4096);
        let rb = sample_receipt(b, [0x33u8; 32], 4096);
        let err =
            verify_ten_axis_reproducible_build(&ra, &rb).expect_err("1 perturbed axis must fail 10-axis verification");
        assert_eq!(err, PerturbationError::InsufficientPerturbationAxes {
            required: 10,
            observed: 1,
        });
    }

    #[test]
    fn fails_closed_on_host_path_leak() {
        let mut ra = sample_receipt(sample_profile_a(), [0x33u8; 32], 4096);
        ra.leaked_host_substrings.push("/tmp/m/a".to_string());
        let rb = sample_receipt(sample_profile_b(), [0x33u8; 32], 4096);
        let err = verify_ten_axis_reproducible_build(&ra, &rb).expect_err("host path leak must fail closed");
        assert!(matches!(err, PerturbationError::HostPathLeakDetected { .. }));
    }

    #[test]
    fn deterministic_plan_scrubs_hostile_env_and_emits_canonical_flags() {
        let plan_a =
            synthesize_deterministic_plan(&sample_profile_a(), &sample_policy()).expect("plan A must synthesize");
        let plan_b =
            synthesize_deterministic_plan(&sample_profile_b(), &sample_policy()).expect("plan B must synthesize");

        for plan in [&plan_a, &plan_b] {
            assert_eq!(plan.scrubbed_env.get("SOURCE_DATE_EPOCH").map(String::as_str), Some("0"));
            assert_eq!(plan.scrubbed_env.get("TZ").map(String::as_str), Some("UTC"));
            assert_eq!(plan.scrubbed_env.get("LC_ALL").map(String::as_str), Some("C"));
            assert_eq!(plan.scrubbed_env.get("ZERO_AR_DATE").map(String::as_str), Some("1"));
            assert!(!plan.scrubbed_env.contains_key("RUSTFLAGS"));
            assert!(!plan.scrubbed_env.contains_key("CFLAGS"));
            assert!(!plan.scrubbed_env.contains_key("LDFLAGS"));
            assert!(plan.stripped_env_keys.contains("RUSTFLAGS"));
            assert_eq!(plan.effective_codegen_units, 1);
            assert!(plan.rustc_flags.iter().any(|f| f == "symbol-mangling-version=v0"));
            assert!(plan.rustc_flags.iter().any(|f| f == "codegen-units=1"));
            assert!(plan.rustc_flags.iter().any(|f| f == "metadata=mantle-det-v1"));
        }

        assert!(plan_a.rustc_flags.contains(&"--remap-path-prefix=/tmp/m/a=/mantle/src".to_string()));
        assert!(plan_b.rustc_flags.contains(
            &"--remap-path-prefix=/tmp/mantle-very-long-adversarial-perturbation-build-dir-b=/mantle/src".to_string()
        ));
    }

    #[test]
    fn byte_diff_and_leak_scanner_are_exact() {
        assert_eq!(count_differing_bytes(b"abcdef", b"abcdef"), 0);
        assert_eq!(count_differing_bytes(b"abcdef", b"abXdef"), 1);
        assert_eq!(count_differing_bytes(b"abc", b"abcdef"), 3);

        let needles = vec!["/tmp/".to_string(), "/home/bob".to_string()];
        assert_eq!(find_leaked_substrings(b"ELF\0/mantle/src/lib.rs\0", &needles), Vec::<String>::new());
        assert_eq!(find_leaked_substrings(b"ELF\0/tmp/hostile/lib.rs\0", &needles), vec!["/tmp/".to_string()]);
    }
}
