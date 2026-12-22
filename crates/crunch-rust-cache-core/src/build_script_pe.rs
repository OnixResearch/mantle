//! Pure partial-evaluation core for Rust `build.rs` scripts (`build_rs(p, s) = build_rs_p(s)`).
//!
//! Cargo `build.rs` scripts (`cc`, `ring`, `openssl-sys`, `zstd-sys`, `bindgen`,
//! `prost-build`) are the Rust equivalent of Autoconf `conftest.c`: on every
//! clean target or worktree build they re-compile and re-probe the host C
//! compiler, `pkg-config`, and system headers to emit identical `cargo:`
//! directives and `OUT_DIR` artifacts.
//!
//! This pure module defines:
//! - [`BuildScriptPlatformIdentity`]: exact fixed platform key `p` (`rustc`, `cc`, `pkg-config`,
//!   target/host triples, `build.rs` + `Cargo.toml` digests, active features, sys-lib digests, env
//!   inputs).
//! - [`parse_cargo_directives`]: parses both `cargo::` and legacy `cargo:` directives verbatim
//!   while capturing every `rerun-if-changed` and `rerun-if-env-changed` invalidation trigger.
//! - [`seal_frozen_build_script`] & [`check_replay_validity`]: fail-closed cache hit/miss
//!   verification over platform identity, watched file digests, and watched environment variables.
//! - [`seal_build_script_witness`]: bit-identical equivalence proof comparing live `build.rs`
//!   stdout + `OUT_DIR` tree BLAKE3 against replayed output.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::RustCacheError;

pub const BUILD_SCRIPT_PE_SCHEMA: &str = "mantle-build-script-pe-v1";
pub const BUILD_SCRIPT_PE_WITNESS_SCHEMA: &str = "mantle-build-script-pe-witness-v1";
pub const MAX_BUILD_SCRIPT_FEATURES: usize = 256;
pub const MAX_BUILD_SCRIPT_ENV_ENTRIES: usize = 512;
pub const MAX_BUILD_SCRIPT_DIRECTIVES: usize = 8_192;
pub const MAX_BUILD_SCRIPT_OUT_DIR_FILES: usize = 4_096;
pub const MAX_BUILD_SCRIPT_WATCHED_ENTRIES: usize = 4_096;
const BLAKE3_HEX_LEN: usize = 64;

const PLATFORM_KEY_DOMAIN: &[u8] = b"mantle.rust.build-script-pe.platform.v1\0";
const ENTRY_DOMAIN: &[u8] = b"mantle.rust.build-script-pe.entry.v1\0";
const OUT_DIR_TREE_DOMAIN: &[u8] = b"mantle.rust.build-script-pe.out-dir-tree.v1\0";
const WITNESS_DOMAIN: &[u8] = b"mantle.rust.build-script-pe.witness.v1\0";

/// Exact fixed platform & toolchain identity `p` for partial evaluation of `build.rs`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildScriptPlatformIdentity {
    pub crate_name: String,
    pub crate_version: String,
    pub target_triple: String,
    pub host_triple: String,
    pub profile: String,
    pub opt_level: String,
    pub rustc_digest_blake3: String,
    pub cc_digest_blake3: Option<String>,
    pub pkg_config_digest_blake3: Option<String>,
    pub build_rs_source_blake3: String,
    pub cargo_toml_blake3: String,
    pub features: Vec<String>,
    pub env_inputs: BTreeMap<String, String>,
    pub sys_lib_digests: BTreeMap<String, String>,
}

/// Normalized `cargo:` / `cargo::` build-script directive.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CargoDirective {
    RustcCfg { value: String },
    RustcCheckCfg { value: String },
    RustcLinkLib { value: String },
    RustcLinkSearch { value: String },
    RustcLinkArg { value: String },
    RustcEnv { key: String, value: String },
    RustcFlags { value: String },
    RerunIfChanged { path: String },
    RerunIfEnvChanged { var_name: String },
    Warning { message: String },
    Metadata { key: String, value: String },
}

/// One content-addressed file emitted into `OUT_DIR` by `build.rs`.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutDirArtifact {
    pub relative_path: String,
    pub digest_blake3: String,
    pub size_bytes: u64,
    pub is_executable: bool,
}

/// Input to [`seal_frozen_build_script`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeBuildScriptInput {
    pub platform: BuildScriptPlatformIdentity,
    pub raw_stdout: String,
    pub out_dir_artifacts: Vec<OutDirArtifact>,
    pub watched_file_digests: BTreeMap<String, String>,
    pub watched_env_values: BTreeMap<String, Option<String>>,
    pub capture_wall_ms: u64,
    pub cc_invocations_eliminated: u32,
    pub pkg_config_invocations_eliminated: u32,
}

/// Sealed frozen `build.rs` partial-evaluation cache entry (`mantle-build-script-pe-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenBuildScriptEntry {
    pub schema: String,
    pub entry_digest_blake3: String,
    pub platform_key_blake3: String,
    pub platform: BuildScriptPlatformIdentity,
    pub directives: Vec<CargoDirective>,
    pub raw_stdout: String,
    pub stdout_blake3: String,
    pub out_dir_artifacts: Vec<OutDirArtifact>,
    pub out_dir_tree_blake3: String,
    pub watched_file_digests: BTreeMap<String, String>,
    pub watched_env_values: BTreeMap<String, Option<String>>,
    pub capture_wall_ms: u64,
    pub cc_invocations_eliminated: u32,
    pub pkg_config_invocations_eliminated: u32,
}

/// Fail-closed replay admission decision.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "kebab-case")]
pub enum ReplayDecision {
    Hit {
        platform_key_blake3: String,
        entry_digest_blake3: String,
    },
    Miss {
        reasons: Vec<String>,
    },
}

/// Input to [`seal_build_script_witness`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildScriptWitnessInput {
    pub crate_name: String,
    pub platform_key_blake3: String,
    pub entry_digest_blake3: String,
    pub original_stdout_blake3: String,
    pub replayed_stdout_blake3: String,
    pub original_out_dir_tree_blake3: String,
    pub replayed_out_dir_tree_blake3: String,
    pub capture_wall_ms: u64,
    pub replay_wall_ms: u64,
    pub cc_invocations_eliminated: u32,
    pub pkg_config_invocations_eliminated: u32,
    pub out_dir_file_count: u32,
}

/// Cryptographic equivalence proof comparing live `build.rs` vs frozen replay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildScriptPeWitness {
    pub schema: String,
    pub witness_digest_blake3: String,
    pub crate_name: String,
    pub platform_key_blake3: String,
    pub entry_digest_blake3: String,
    pub stdout_blake3: String,
    pub out_dir_tree_blake3: String,
    pub capture_wall_ms: u64,
    pub replay_wall_ms: u64,
    pub speedup_permille: u64,
    pub cc_invocations_eliminated: u32,
    pub pkg_config_invocations_eliminated: u32,
    pub out_dir_file_count: u32,
}

fn is_valid_blake3_hex(value: &str) -> bool {
    if value.len() != BLAKE3_HEX_LEN {
        return false;
    }
    value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_blake3(value: &str, code: &str) -> Result<(), RustCacheError> {
    assert!(!code.is_empty(), "error code must not be empty");
    if !is_valid_blake3_hex(value) {
        return Err(RustCacheError::new(code));
    }
    assert_eq!(value.len(), BLAKE3_HEX_LEN);
    Ok(())
}

/// Compute the deterministic BLAKE3 platform key `p` for a Rust `build.rs` script.
pub fn compute_platform_key(platform: &BuildScriptPlatformIdentity) -> Result<String, RustCacheError> {
    assert!(!platform.crate_name.is_empty(), "crate_name must not be empty");
    if platform.target_triple.is_empty() || platform.host_triple.is_empty() {
        return Err(RustCacheError::new("build-script-pe-triple-empty"));
    }
    if platform.features.len() > MAX_BUILD_SCRIPT_FEATURES {
        return Err(RustCacheError::new("build-script-pe-features-limit-exceeded"));
    }
    if platform.env_inputs.len() > MAX_BUILD_SCRIPT_ENV_ENTRIES {
        return Err(RustCacheError::new("build-script-pe-env-limit-exceeded"));
    }
    require_blake3(&platform.rustc_digest_blake3, "build-script-pe-rustc-digest-invalid")?;
    require_blake3(&platform.build_rs_source_blake3, "build-script-pe-source-digest-invalid")?;
    require_blake3(&platform.cargo_toml_blake3, "build-script-pe-manifest-digest-invalid")?;
    if let Some(cc) = platform.cc_digest_blake3.as_deref() {
        require_blake3(cc, "build-script-pe-cc-digest-invalid")?;
    }
    if let Some(pkg_cfg) = platform.pkg_config_digest_blake3.as_deref() {
        require_blake3(pkg_cfg, "build-script-pe-pkg-config-digest-invalid")?;
    }
    let mut normalized = platform.clone();
    normalized.features.sort();
    normalized.features.dedup();
    let canonical =
        serde_json::to_vec(&normalized).map_err(|_| RustCacheError::new("build-script-pe-platform-encode-failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(PLATFORM_KEY_DOMAIN);
    hasher.update(&canonical);
    let key = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(key.len(), BLAKE3_HEX_LEN);
    Ok(key)
}

fn parse_single_directive(line: &str) -> Option<CargoDirective> {
    let body = line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:"))?;
    let (instruction, rest) = body.split_once('=')?;
    match instruction {
        "rustc-cfg" => Some(CargoDirective::RustcCfg {
            value: String::from(rest),
        }),
        "rustc-check-cfg" => Some(CargoDirective::RustcCheckCfg {
            value: String::from(rest),
        }),
        "rustc-link-lib" => Some(CargoDirective::RustcLinkLib {
            value: String::from(rest),
        }),
        "rustc-link-search" => Some(CargoDirective::RustcLinkSearch {
            value: String::from(rest),
        }),
        "rustc-link-arg" | "rustc-link-arg-bin" | "rustc-link-arg-cdylib" => Some(CargoDirective::RustcLinkArg {
            value: String::from(rest),
        }),
        "rustc-env" => {
            let (key, value) = rest.split_once('=')?;
            Some(CargoDirective::RustcEnv {
                key: String::from(key),
                value: String::from(value),
            })
        }
        "rustc-flags" => Some(CargoDirective::RustcFlags {
            value: String::from(rest),
        }),
        "rerun-if-changed" => Some(CargoDirective::RerunIfChanged {
            path: String::from(rest),
        }),
        "rerun-if-env-changed" => Some(CargoDirective::RerunIfEnvChanged {
            var_name: String::from(rest),
        }),
        "warning" => Some(CargoDirective::Warning {
            message: String::from(rest),
        }),
        "metadata" => {
            let (key, value) = rest.split_once('=')?;
            Some(CargoDirective::Metadata {
                key: String::from(key),
                value: String::from(value),
            })
        }
        other => Some(CargoDirective::Metadata {
            key: String::from(other),
            value: String::from(rest),
        }),
    }
}

/// Validate that an `OUT_DIR` artifact relative path cannot escape its target root.
pub fn validate_relative_artifact_path(relative_path: &str) -> Result<(), RustCacheError> {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\\')
        || relative_path.contains('\0')
    {
        return Err(RustCacheError::new("build-script-pe-artifact-path-invalid"));
    }
    for segment in relative_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(RustCacheError::new("build-script-pe-artifact-path-traversal"));
        }
    }
    assert!(!relative_path.starts_with('/'));
    assert!(!relative_path.contains(".."));
    Ok(())
}

/// Parse all `cargo:` / `cargo::` directives emitted by `build.rs`.
pub fn parse_cargo_directives(stdout: &str) -> Result<Vec<CargoDirective>, RustCacheError> {
    assert!(stdout.len() <= crate::MAX_RECORD_BYTES, "build script stdout exceeds MAX_RECORD_BYTES");
    let mut directives = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if let Some(parsed) = parse_single_directive(trimmed) {
            if directives.len() >= MAX_BUILD_SCRIPT_DIRECTIVES {
                return Err(RustCacheError::new("build-script-pe-directive-limit-exceeded"));
            }
            directives.push(parsed);
        }
    }
    assert!(directives.len() <= MAX_BUILD_SCRIPT_DIRECTIVES);
    Ok(directives)
}

/// Compute a deterministic BLAKE3 digest over a sorted `OUT_DIR` artifact inventory.
pub fn compute_out_dir_tree_blake3(artifacts: &[OutDirArtifact]) -> Result<String, RustCacheError> {
    assert!(artifacts.len() <= MAX_BUILD_SCRIPT_OUT_DIR_FILES, "OUT_DIR file count exceeds limit");
    let mut sorted = artifacts.to_vec();
    sorted.sort();
    for entry in &sorted {
        validate_relative_artifact_path(&entry.relative_path)?;
        require_blake3(&entry.digest_blake3, "build-script-pe-artifact-digest-invalid")?;
    }
    let canonical =
        serde_json::to_vec(&sorted).map_err(|_| RustCacheError::new("build-script-pe-out-dir-encode-failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(OUT_DIR_TREE_DOMAIN);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

fn compute_entry_digest(entry: &FrozenBuildScriptEntry) -> Result<String, RustCacheError> {
    assert!(!entry.platform_key_blake3.is_empty(), "platform_key_blake3 must not be empty");
    let mut unsigned = entry.clone();
    unsigned.entry_digest_blake3.clear();
    let canonical =
        serde_json::to_vec(&unsigned).map_err(|_| RustCacheError::new("build-script-pe-entry-encode-failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(ENTRY_DOMAIN);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

/// Seal a captured `build.rs` execution into a frozen partial-evaluation cache entry.
pub fn seal_frozen_build_script(input: FreezeBuildScriptInput) -> Result<FrozenBuildScriptEntry, RustCacheError> {
    assert!(!input.platform.crate_name.is_empty(), "crate_name must not be empty");
    if input.out_dir_artifacts.len() > MAX_BUILD_SCRIPT_OUT_DIR_FILES {
        return Err(RustCacheError::new("build-script-pe-out-dir-limit-exceeded"));
    }
    if input.watched_file_digests.len() > MAX_BUILD_SCRIPT_WATCHED_ENTRIES
        || input.watched_env_values.len() > MAX_BUILD_SCRIPT_WATCHED_ENTRIES
    {
        return Err(RustCacheError::new("build-script-pe-watched-limit-exceeded"));
    }
    let platform_key = compute_platform_key(&input.platform)?;
    let directives = parse_cargo_directives(&input.raw_stdout)?;
    let stdout_blake3 = String::from(blake3::hash(input.raw_stdout.as_bytes()).to_hex().as_str());
    let mut sorted_artifacts = input.out_dir_artifacts;
    sorted_artifacts.sort();
    let out_dir_tree_blake3 = compute_out_dir_tree_blake3(&sorted_artifacts)?;

    let mut entry = FrozenBuildScriptEntry {
        schema: String::from(BUILD_SCRIPT_PE_SCHEMA),
        entry_digest_blake3: String::new(),
        platform_key_blake3: platform_key,
        platform: input.platform,
        directives,
        raw_stdout: input.raw_stdout,
        stdout_blake3,
        out_dir_artifacts: sorted_artifacts,
        out_dir_tree_blake3,
        watched_file_digests: input.watched_file_digests,
        watched_env_values: input.watched_env_values,
        capture_wall_ms: input.capture_wall_ms,
        cc_invocations_eliminated: input.cc_invocations_eliminated,
        pkg_config_invocations_eliminated: input.pkg_config_invocations_eliminated,
    };
    entry.entry_digest_blake3 = compute_entry_digest(&entry)?;
    assert_eq!(entry.entry_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(entry)
}

/// Fail-closed check determining whether a frozen `build.rs` entry can be replayed verbatim.
pub fn check_replay_validity(
    entry: &FrozenBuildScriptEntry,
    current_platform: &BuildScriptPlatformIdentity,
    current_watched_files: &BTreeMap<String, String>,
    current_watched_env: &BTreeMap<String, Option<String>>,
) -> Result<ReplayDecision, RustCacheError> {
    assert!(!entry.entry_digest_blake3.is_empty(), "entry digest must not be empty");
    if entry.schema != BUILD_SCRIPT_PE_SCHEMA {
        return Err(RustCacheError::new("build-script-pe-schema-unsupported"));
    }
    let recomputed_entry = compute_entry_digest(entry)?;
    if recomputed_entry != entry.entry_digest_blake3 {
        return Err(RustCacheError::new("build-script-pe-entry-tampered"));
    }
    let recomputed_stdout = String::from(blake3::hash(entry.raw_stdout.as_bytes()).to_hex().as_str());
    if recomputed_stdout != entry.stdout_blake3 {
        return Err(RustCacheError::new("build-script-pe-stdout-digest-tampered"));
    }
    let recomputed_tree = compute_out_dir_tree_blake3(&entry.out_dir_artifacts)?;
    if recomputed_tree != entry.out_dir_tree_blake3 {
        return Err(RustCacheError::new("build-script-pe-out-dir-digest-tampered"));
    }
    let current_key = compute_platform_key(current_platform)?;
    let mut reasons = Vec::new();
    if current_key != entry.platform_key_blake3 {
        reasons.push(String::from("platform-key-mismatch"));
    }
    for (path, expected_digest) in &entry.watched_file_digests {
        match current_watched_files.get(path) {
            Some(actual) if actual == expected_digest => {}
            Some(_) => reasons.push(format!("rerun-if-changed-drifted:{path}")),
            None => reasons.push(format!("rerun-if-changed-missing:{path}")),
        }
    }
    for (var_name, expected_val) in &entry.watched_env_values {
        match current_watched_env.get(var_name) {
            Some(actual) if actual == expected_val => {}
            _ => reasons.push(format!("rerun-if-env-changed-drifted:{var_name}")),
        }
    }
    if reasons.is_empty() {
        assert_eq!(current_key, entry.platform_key_blake3);
        Ok(ReplayDecision::Hit {
            platform_key_blake3: entry.platform_key_blake3.clone(),
            entry_digest_blake3: entry.entry_digest_blake3.clone(),
        })
    } else {
        reasons.sort();
        Ok(ReplayDecision::Miss { reasons })
    }
}

/// Seal a bit-identical equivalence witness proving frozen replay matches real `build.rs`.
pub fn seal_build_script_witness(input: BuildScriptWitnessInput) -> Result<BuildScriptPeWitness, RustCacheError> {
    assert!(!input.crate_name.is_empty(), "crate_name must not be empty");
    require_blake3(&input.platform_key_blake3, "build-script-pe-witness-platform-invalid")?;
    require_blake3(&input.entry_digest_blake3, "build-script-pe-witness-entry-invalid")?;
    require_blake3(&input.original_stdout_blake3, "build-script-pe-witness-stdout-invalid")?;
    require_blake3(&input.replayed_stdout_blake3, "build-script-pe-witness-stdout-invalid")?;
    require_blake3(&input.original_out_dir_tree_blake3, "build-script-pe-witness-outdir-invalid")?;
    require_blake3(&input.replayed_out_dir_tree_blake3, "build-script-pe-witness-outdir-invalid")?;
    if input.original_stdout_blake3 != input.replayed_stdout_blake3 {
        return Err(RustCacheError::new("build-script-pe-stdout-mismatch"));
    }
    if input.original_out_dir_tree_blake3 != input.replayed_out_dir_tree_blake3 {
        return Err(RustCacheError::new("build-script-pe-out-dir-mismatch"));
    }
    let denom_ms = if input.replay_wall_ms == 0 {
        1
    } else {
        input.replay_wall_ms
    };
    let speedup_permille = input.capture_wall_ms.saturating_mul(1_000) / denom_ms;
    let mut witness = BuildScriptPeWitness {
        schema: String::from(BUILD_SCRIPT_PE_WITNESS_SCHEMA),
        witness_digest_blake3: String::new(),
        crate_name: input.crate_name,
        platform_key_blake3: input.platform_key_blake3,
        entry_digest_blake3: input.entry_digest_blake3,
        stdout_blake3: input.original_stdout_blake3,
        out_dir_tree_blake3: input.original_out_dir_tree_blake3,
        capture_wall_ms: input.capture_wall_ms,
        replay_wall_ms: input.replay_wall_ms,
        speedup_permille,
        cc_invocations_eliminated: input.cc_invocations_eliminated,
        pkg_config_invocations_eliminated: input.pkg_config_invocations_eliminated,
        out_dir_file_count: input.out_dir_file_count,
    };
    let canonical =
        serde_json::to_vec(&witness).map_err(|_| RustCacheError::new("build-script-pe-witness-encode-failed"))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(WITNESS_DOMAIN);
    hasher.update(&canonical);
    witness.witness_digest_blake3 = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(witness.witness_digest_blake3.len(), BLAKE3_HEX_LEN);
    Ok(witness)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(ch: char) -> String {
        core::iter::repeat_n(ch, BLAKE3_HEX_LEN).collect()
    }

    fn sample_platform() -> BuildScriptPlatformIdentity {
        BuildScriptPlatformIdentity {
            crate_name: String::from("blake3"),
            crate_version: String::from("1.8.5"),
            target_triple: String::from("x86_64-unknown-linux-gnu"),
            host_triple: String::from("x86_64-unknown-linux-gnu"),
            profile: String::from("release"),
            opt_level: String::from("3"),
            rustc_digest_blake3: hex('a'),
            cc_digest_blake3: Some(hex('b')),
            pkg_config_digest_blake3: Some(hex('c')),
            build_rs_source_blake3: hex('d'),
            cargo_toml_blake3: hex('e'),
            features: vec![String::from("std"), String::from("default")],
            env_inputs: BTreeMap::new(),
            sys_lib_digests: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_legacy_and_double_colon_cargo_directives() {
        let stdout = "\
cargo:rustc-cfg=blake3_avx2_rust\n\
cargo::rustc-check-cfg=cfg(blake3_avx2_rust)\n\
cargo:rustc-link-lib=static=blake3_avx2_avx512_intrinsics\n\
cargo:rustc-link-search=native=/tmp/out\n\
cargo::rustc-env=FOO=bar=baz\n\
cargo:rerun-if-changed=c/blake3_avx2.c\n\
cargo::rerun-if-env-changed=CFLAGS\n";
        let directives = parse_cargo_directives(stdout).expect("directives should parse");
        assert_eq!(directives.len(), 7);
        assert_eq!(directives[0], CargoDirective::RustcCfg {
            value: String::from("blake3_avx2_rust")
        });
        assert_eq!(directives[4], CargoDirective::RustcEnv {
            key: String::from("FOO"),
            value: String::from("bar=baz"),
        });
        assert_eq!(directives[5], CargoDirective::RerunIfChanged {
            path: String::from("c/blake3_avx2.c"),
        });
        assert_eq!(directives[6], CargoDirective::RerunIfEnvChanged {
            var_name: String::from("CFLAGS"),
        });
    }

    #[test]
    fn seals_replays_and_invalidates_fail_closed_on_drift() {
        let platform = sample_platform();
        let mut watched_files = BTreeMap::new();
        watched_files.insert(String::from("c/blake3_avx2.c"), hex('1'));
        let mut watched_env = BTreeMap::new();
        watched_env.insert(String::from("CFLAGS"), Some(String::from("-O3")));

        let entry = seal_frozen_build_script(FreezeBuildScriptInput {
            platform: platform.clone(),
            raw_stdout: String::from(
                "cargo:rustc-cfg=avx2\ncargo:rerun-if-changed=c/blake3_avx2.c\ncargo:rerun-if-env-changed=CFLAGS\n",
            ),
            out_dir_artifacts: vec![OutDirArtifact {
                relative_path: String::from("libblake3_c.a"),
                digest_blake3: hex('2'),
                size_bytes: 32_768,
                is_executable: false,
            }],
            watched_file_digests: watched_files.clone(),
            watched_env_values: watched_env.clone(),
            capture_wall_ms: 420,
            cc_invocations_eliminated: 6,
            pkg_config_invocations_eliminated: 1,
        })
        .expect("entry should seal");

        // Exact hit (even when features are passed in different order).
        let mut reordered_platform = platform.clone();
        reordered_platform.features.reverse();
        let hit = check_replay_validity(&entry, &reordered_platform, &watched_files, &watched_env)
            .expect("validity check ok");
        assert!(matches!(hit, ReplayDecision::Hit { .. }));

        // Watched file drift causes fail-closed Miss.
        let mut drifted_files = watched_files.clone();
        drifted_files.insert(String::from("c/blake3_avx2.c"), hex('9'));
        let miss = check_replay_validity(&entry, &platform, &drifted_files, &watched_env).expect("validity check ok");
        assert_eq!(miss, ReplayDecision::Miss {
            reasons: vec![String::from("rerun-if-changed-drifted:c/blake3_avx2.c")],
        });

        // Witness seals on exact match and rejects stdout/OUT_DIR mismatch.
        let witness = seal_build_script_witness(BuildScriptWitnessInput {
            crate_name: String::from("blake3"),
            platform_key_blake3: entry.platform_key_blake3.clone(),
            entry_digest_blake3: entry.entry_digest_blake3.clone(),
            original_stdout_blake3: entry.stdout_blake3.clone(),
            replayed_stdout_blake3: entry.stdout_blake3.clone(),
            original_out_dir_tree_blake3: entry.out_dir_tree_blake3.clone(),
            replayed_out_dir_tree_blake3: entry.out_dir_tree_blake3.clone(),
            capture_wall_ms: 420,
            replay_wall_ms: 2,
            cc_invocations_eliminated: 6,
            pkg_config_invocations_eliminated: 1,
            out_dir_file_count: 1,
        })
        .expect("witness should seal");
        assert_eq!(witness.speedup_permille, 210_000);

        let bad_witness = seal_build_script_witness(BuildScriptWitnessInput {
            crate_name: String::from("blake3"),
            platform_key_blake3: entry.platform_key_blake3.clone(),
            entry_digest_blake3: entry.entry_digest_blake3.clone(),
            original_stdout_blake3: entry.stdout_blake3.clone(),
            replayed_stdout_blake3: hex('f'),
            original_out_dir_tree_blake3: entry.out_dir_tree_blake3.clone(),
            replayed_out_dir_tree_blake3: entry.out_dir_tree_blake3.clone(),
            capture_wall_ms: 420,
            replay_wall_ms: 2,
            cc_invocations_eliminated: 6,
            pkg_config_invocations_eliminated: 1,
            out_dir_file_count: 1,
        });
        assert_eq!(bad_witness.unwrap_err().code(), "build-script-pe-stdout-mismatch");
    }

    #[test]
    fn rejects_path_traversal_and_parses_double_colon_metadata() {
        assert_eq!(
            validate_relative_artifact_path("../escape.a").unwrap_err().code(),
            "build-script-pe-artifact-path-traversal"
        );
        assert_eq!(
            validate_relative_artifact_path("sub/../../etc/passwd").unwrap_err().code(),
            "build-script-pe-artifact-path-traversal"
        );
        assert_eq!(
            validate_relative_artifact_path("/abs/path.a").unwrap_err().code(),
            "build-script-pe-artifact-path-invalid"
        );
        assert_eq!(
            validate_relative_artifact_path("a\\b.a").unwrap_err().code(),
            "build-script-pe-artifact-path-invalid"
        );
        validate_relative_artifact_path("subdir/libfoo.a").expect("clean relative path must pass");

        let parsed = parse_cargo_directives("cargo::metadata=include=/nix/store/abc/include\n")
            .expect("metadata directive should parse");
        assert_eq!(parsed, vec![CargoDirective::Metadata {
            key: String::from("include"),
            value: String::from("/nix/store/abc/include"),
        }]);
    }
}
