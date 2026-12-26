#![forbid(unsafe_code)]
//! Proof #2: 1-Line Private-Body Edit Rust Workspace ABI Early-Cutoff Duel.
//!
//! Compares two real `rustc --crate-type=rlib` incremental rebuild pipelines
//! across a 24-crate layered DAG workspace (`core_0` -> 6 `mid_*` -> 17 `leaf_*`)
//! after a 1-line private function body edit in `core_0`:
//!
//! 1. **Nix / Input-Hash Baseline:** input-hash cascade invalidates and recompiles all **24/24**
//!    crates with real `rustc`.
//! 2. **Mantle L3 Public-ABI Early-Cutoff:** recompiles only `core_0` (**1/24**), computes its
//!    canonical `AbiInterfaceDigest`, mints the linear non-forgeable [`VerifiedAbiCutoffHit`]
//!    witness, proves all 23 downstream [`WrapperAbiCutoffCacheKey`] entries remain unchanged and
//!    hit on-disk [`RustCache`] mappings, and skips **23/24** downstream compilations.
//! 3. **Soundness Negative Verification:** proves that editing a `pub fn` signature, a `pub struct`
//!    field (both public and private layout fields), or an `#[inline]` function body immediately
//!    changes `AbiInterfaceDigest`, refuses to mint [`VerifiedAbiCutoffHit`], and invalidates
//!    **23/23** downstream cache keys (zero false cutoffs).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use crunch_rust_cache::RustCache;
use crunch_rust_cache::early_cutoff::AbiCutoffError;
use crunch_rust_cache::early_cutoff::AbiDependencyKey;
use crunch_rust_cache::early_cutoff::AbiInterfaceDigest;
use crunch_rust_cache::early_cutoff::DEFAULT_MAX_ABI_ARTIFACT_BYTES;
use crunch_rust_cache::early_cutoff::MAX_ABI_SOURCE_BYTES;
use crunch_rust_cache::early_cutoff::VerifiedAbiCutoffHit;
use crunch_rust_cache::early_cutoff::collect_crate_rust_sources_bounded;
use crunch_rust_cache::early_cutoff::compute_crate_public_abi_from_dir;
use crunch_rust_cache::early_cutoff::hash_file_blake3_bounded;
use crunch_rust_cache::early_cutoff::plan_wrapper_abi_cutoff_cache_key;
use crunch_rust_cache::early_cutoff::verify_abi_cutoff_hit;
use crunch_rust_cache::early_cutoff::verify_crate_dir_abi_cutoff_hit;
use crunch_rust_cache_core::RustArtifactIdentity;
use crunch_rust_cache_core::RustSemanticArgument;
use crunch_rust_cache_core::RustUnitAction;
use crunch_rust_cache_core::RustUnitActionInput;
use crunch_rust_cache_core::canonical_rust_action;
use crunch_rust_cache_core::wrapper::DeclaredInput;
use crunch_rust_cache_core::wrapper::DeclaredInputKind;
use crunch_rust_cache_core::wrapper::WrapperAbiCutoffCacheKey;
use crunch_rust_cache_core::wrapper::WrapperArtifactKind;
use crunch_rust_cache_core::wrapper::WrapperOutputContract;
use crunch_rust_cache_core::wrapper::arguments_identity_blake3;
use crunch_rust_cache_core::wrapper::canonical_wrapper_action;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use serde::Serialize;

const MID_CRATE_COUNT: usize = 6;
const LEAF_CRATE_COUNT: usize = 17;
const TOTAL_CRATE_COUNT: usize = 1 + MID_CRATE_COUNT + LEAF_CRATE_COUNT;
const TARGET_TRIPLE: &str = "x86_64-unknown-linux-gnu";

#[derive(Debug, Clone)]
struct WorkspaceCrateSpec {
    name: String,
    src_dir: PathBuf,
    deps: Vec<String>,
}

#[derive(Debug, Clone)]
struct ToolchainDigests {
    compiler_blake3: String,
    version_blake3: String,
    toolchain_blake3: String,
    platform_blake3: String,
    policy_blake3: String,
}

#[derive(Debug, Serialize)]
struct Duel2Report {
    crates_total: usize,
    nix_recompiled_crates: usize,
    mantle_recompiled_crates: usize,
    downstream_crates_skipped: usize,
    nix_wall_ms: f64,
    mantle_wall_ms: f64,
    speedup_factor: f64,
    crates_skipped_pct: f64,
    soundness_negative_passed: bool,
    soundness_cases_verified: usize,
    core_rlib_changed: bool,
    core_abi_digest_hex: String,
    cutoff_witness_digest_hex: String,
}

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

fn core_0_source(private_mix_const: u64, signature_extra_param: bool, salt_type: &str, inline_mask: u64) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "/// Public configuration whose layout (including private fields) is part of the ABI.");
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct CoreConfig {{");
    let _ = writeln!(s, "    pub epoch: u64,");
    let _ = writeln!(s, "    pub scale: u32,");
    let _ = writeln!(s, "    internal_salt: {salt_type},");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct CoreMetric {{");
    let _ = writeln!(s, "    pub value: u64,");
    let _ = writeln!(s, "    pub checksum: u64,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub enum CoreStatus {{");
    let _ = writeln!(s, "    Nominal,");
    let _ = writeln!(s, "    Elevated(u32),");
    let _ = writeln!(s, "    Saturated,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "impl CoreConfig {{");
    let _ = writeln!(s, "    pub fn new(epoch: u64, scale: u32) -> Self {{");
    let _ = writeln!(s, "        Self {{");
    let _ = writeln!(s, "            epoch,");
    let _ = writeln!(s, "            scale,");
    let _ = writeln!(s, "            internal_salt: (scale ^ 0x5A5A) as {salt_type},");
    let _ = writeln!(s, "        }}");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "// Private internal implementation helper (invisible to downstream ABI).");
    let _ = writeln!(s, "fn mix_private(v: u64, salt: u64) -> u64 {{");
    let _ = writeln!(s, "    let mut acc = v ^ {private_mix_const:#018x}_u64;");
    let _ = writeln!(s, "    acc = acc.wrapping_mul(0xBF58_476D_1CE4_E5B9_u64).rotate_left(17);");
    let _ = writeln!(s, "    acc ^ salt.wrapping_mul(0x94D0_49BB_1331_11EB_u64)");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[inline]");
    let _ = writeln!(s, "pub fn fast_bias(x: u64) -> u64 {{");
    let _ = writeln!(s, "    x ^ {inline_mask:#018x}_u64");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    if signature_extra_param {
        let _ = writeln!(s, "pub fn compute_core(cfg: &CoreConfig, input: u64, extra: u32) -> CoreMetric {{");
        let _ = writeln!(s, "    let salt = (cfg.internal_salt as u64).wrapping_add(u64::from(extra));");
    } else {
        let _ = writeln!(s, "pub fn compute_core(cfg: &CoreConfig, input: u64) -> CoreMetric {{");
        let _ = writeln!(s, "    let salt = cfg.internal_salt as u64;");
    }
    let _ = writeln!(s, "    let mut acc = mix_private(input.wrapping_add(cfg.epoch), salt);");
    let _ = writeln!(s, "    for round in 0..8_u64 {{");
    let _ = writeln!(s, "        acc = mix_private(acc.wrapping_add(round * u64::from(cfg.scale)), salt ^ round);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    CoreMetric {{");
    let _ = writeln!(s, "        value: acc,");
    let _ = writeln!(s, "        checksum: fast_bias(acc ^ cfg.epoch),");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn classify_metric(metric: &CoreMetric) -> CoreStatus {{");
    let _ = writeln!(s, "    let bucket = (metric.checksum & 0xFF) as u32;");
    let _ = writeln!(s, "    if bucket < 64 {{");
    let _ = writeln!(s, "        CoreStatus::Nominal");
    let _ = writeln!(s, "    }} else if bucket < 192 {{");
    let _ = writeln!(s, "        CoreStatus::Elevated(bucket)");
    let _ = writeln!(s, "    }} else {{");
    let _ = writeln!(s, "        CoreStatus::Saturated");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    s
}

fn mid_crate_source(idx: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "use core_0::CoreConfig;");
    let _ = writeln!(s, "use core_0::CoreMetric;");
    let _ = writeln!(s, "use core_0::CoreStatus;");
    let _ = writeln!(s, "use core_0::classify_metric;");
    let _ = writeln!(s, "use core_0::compute_core;");
    let _ = writeln!(s, "use core_0::fast_bias;");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct MidSummary{idx} {{");
    let _ = writeln!(s, "    pub lane: usize,");
    let _ = writeln!(s, "    pub total: u64,");
    let _ = writeln!(s, "    pub digest: u64,");
    let _ = writeln!(s, "    pub samples: Vec<CoreMetric>,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn evaluate_mid_{idx}(cfg: &CoreConfig, seed: u64) -> MidSummary{idx} {{");
    let _ = writeln!(s, "    let mut samples = Vec::with_capacity(16);");
    let _ = writeln!(s, "    let mut total = 0_u64;");
    let _ = writeln!(s, "    let mut digest = fast_bias(seed ^ {idx}_u64);");
    let _ = writeln!(s, "    for step in 0..16_u64 {{");
    let _ = writeln!(s, "        let metric = compute_core(cfg, seed.wrapping_add(step * 31 + {idx}_u64));");
    let _ = writeln!(s, "        let weight = match classify_metric(&metric) {{");
    let _ = writeln!(s, "            CoreStatus::Nominal => 1_u64,");
    let _ = writeln!(s, "            CoreStatus::Elevated(v) => u64::from(v),");
    let _ = writeln!(s, "            CoreStatus::Saturated => 255_u64,");
    let _ = writeln!(s, "        }};");
    let _ = writeln!(s, "        total = total.wrapping_add(metric.value.wrapping_mul(weight));");
    let _ = writeln!(s, "        digest = digest.rotate_left(5) ^ metric.checksum;");
    let _ = writeln!(s, "        samples.push(metric);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    MidSummary{idx} {{ lane: {idx}, total, digest, samples }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn format_mid_{idx}(summary: &MidSummary{idx}) -> String {{");
    let _ = writeln!(
        s,
        "    format!(\"mid_{idx}:lane={{}}:count={{}}:digest={{:016x}}\", summary.lane, summary.samples.len(), summary.digest)"
    );
    let _ = writeln!(s, "}}");
    s
}

fn leaf_crate_source(idx: usize, mid_a: usize, mid_b: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "use core_0::CoreConfig;");
    let _ = writeln!(s, "use core_0::compute_core;");
    let _ = writeln!(s, "use mid_{mid_a}::evaluate_mid_{mid_a};");
    let _ = writeln!(s, "use mid_{mid_a}::format_mid_{mid_a};");
    let _ = writeln!(s, "use mid_{mid_b}::evaluate_mid_{mid_b};");
    let _ = writeln!(s, "use mid_{mid_b}::format_mid_{mid_b};");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct LeafReport{idx} {{");
    let _ = writeln!(s, "    pub id: usize,");
    let _ = writeln!(s, "    pub combined_value: u64,");
    let _ = writeln!(s, "    pub combined_digest: u64,");
    let _ = writeln!(s, "    pub summary_line: String,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn run_leaf_{idx}(seed: u64) -> LeafReport{idx} {{");
    let _ = writeln!(s, "    let cfg = CoreConfig::new(seed.wrapping_add({idx}_u64), ({idx} as u32) + 7);");
    let _ = writeln!(s, "    let root_metric = compute_core(&cfg, seed ^ 0x1357_9BDF_u64);");
    let _ = writeln!(s, "    let left = evaluate_mid_{mid_a}(&cfg, seed.wrapping_add(11));");
    let _ = writeln!(s, "    let right = evaluate_mid_{mid_b}(&cfg, seed.wrapping_add(29));");
    let _ =
        writeln!(s, "    let combined_value = root_metric.value.wrapping_add(left.total).wrapping_add(right.total);");
    let _ = writeln!(s, "    let combined_digest = root_metric.checksum ^ left.digest ^ right.digest;");
    let _ = writeln!(
        s,
        "    let summary_line = format!(\"leaf_{idx}|{{}}|{{}}|{{:016x}}\", format_mid_{mid_a}(&left), format_mid_{mid_b}(&right), combined_digest);"
    );
    let _ = writeln!(s, "    LeafReport{idx} {{ id: {idx}, combined_value, combined_digest, summary_line }}");
    let _ = writeln!(s, "}}");
    s
}

fn create_workspace_dag(workspace_root: &Path, core_source: &str) -> Vec<WorkspaceCrateSpec> {
    let mut specs = Vec::with_capacity(TOTAL_CRATE_COUNT);

    let core_src_dir = workspace_root.join("crates/core_0/src");
    fs::create_dir_all(&core_src_dir).expect("create core_0 src dir");
    fs::write(core_src_dir.join("lib.rs"), core_source).expect("write core_0 lib.rs");
    specs.push(WorkspaceCrateSpec {
        name: "core_0".to_string(),
        src_dir: core_src_dir,
        deps: Vec::new(),
    });

    for mid_idx in 0..MID_CRATE_COUNT {
        let name = format!("mid_{mid_idx}");
        let src_dir = workspace_root.join(format!("crates/{name}/src"));
        fs::create_dir_all(&src_dir).expect("create mid src dir");
        fs::write(src_dir.join("lib.rs"), mid_crate_source(mid_idx)).expect("write mid lib.rs");
        specs.push(WorkspaceCrateSpec {
            name,
            src_dir,
            deps: vec!["core_0".to_string()],
        });
    }

    for leaf_idx in 0..LEAF_CRATE_COUNT {
        let name = format!("leaf_{leaf_idx}");
        let mid_a = leaf_idx % MID_CRATE_COUNT;
        let mid_b = (leaf_idx + 1) % MID_CRATE_COUNT;
        let src_dir = workspace_root.join(format!("crates/{name}/src"));
        fs::create_dir_all(&src_dir).expect("create leaf src dir");
        fs::write(src_dir.join("lib.rs"), leaf_crate_source(leaf_idx, mid_a, mid_b)).expect("write leaf lib.rs");
        specs.push(WorkspaceCrateSpec {
            name,
            src_dir,
            deps: vec!["core_0".to_string(), format!("mid_{mid_a}"), format!("mid_{mid_b}")],
        });
    }

    assert_eq!(specs.len(), TOTAL_CRATE_COUNT);
    specs
}

fn detect_toolchain_digests() -> ToolchainDigests {
    let output = Command::new("rustc").arg("--version").arg("--verbose").output().expect("query rustc version");
    assert!(output.status.success(), "rustc --version --verbose failed");
    let version_blake3 = blake3::hash(&output.stdout).to_hex().to_string();
    ToolchainDigests {
        compiler_blake3: blake3::hash(b"mantle-duel2-rustc").to_hex().to_string(),
        version_blake3,
        toolchain_blake3: blake3::hash(b"mantle-duel2-toolchain").to_hex().to_string(),
        platform_blake3: blake3::hash(TARGET_TRIPLE.as_bytes()).to_hex().to_string(),
        policy_blake3: blake3::hash(b"mantle-duel2-policy-v1").to_hex().to_string(),
    }
}

fn rlib_path(out_dir: &Path, crate_name: &str) -> PathBuf {
    out_dir.join(format!("lib{crate_name}.rlib"))
}

fn compile_crate_with_rustc(spec: &WorkspaceCrateSpec, out_dir: &Path) -> PathBuf {
    fs::create_dir_all(out_dir).expect("create out_dir");
    let mut cmd = Command::new("rustc");
    cmd.arg("--edition=2024")
        .arg("--crate-type=rlib")
        .arg("--crate-name")
        .arg(&spec.name)
        .arg(spec.src_dir.join("lib.rs"))
        .arg("--out-dir")
        .arg(out_dir)
        .arg("-D")
        .arg("warnings");
    if !spec.deps.is_empty() {
        cmd.arg("-L").arg(format!("dependency={}", out_dir.display()));
        for dep in &spec.deps {
            let dep_rlib = rlib_path(out_dir, dep);
            cmd.arg("--extern").arg(format!("{dep}={}", dep_rlib.display()));
        }
    }
    let output = cmd.output().expect("spawn rustc");
    assert!(
        output.status.success(),
        "rustc failed for {}: {}",
        spec.name,
        String::from_utf8_lossy(&output.stderr)
    );
    let artifact = rlib_path(out_dir, &spec.name);
    assert!(artifact.is_file(), "expected compiled rlib at {}", artifact.display());
    artifact
}

fn hash_crate_sources(src_dir: &Path) -> String {
    let sources = collect_crate_rust_sources_bounded(src_dir, MAX_ABI_SOURCE_BYTES).expect("collect crate sources");
    let mut hasher = blake3::Hasher::new();
    for (rel_path, content) in sources {
        hasher.update(rel_path.as_bytes());
        hasher.update(&[0]);
        hasher.update(content.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

fn build_unit_action_input(
    spec: &WorkspaceCrateSpec,
    source_digest_blake3: &str,
    dep_rlib_digests: &BTreeMap<String, String>,
    dep_nix_action_refs: Option<&BTreeMap<String, String>>,
    toolchain: &ToolchainDigests,
) -> RustUnitActionInput {
    let mut dependency_artifacts = Vec::with_capacity(spec.deps.len() * 2);
    for dep in &spec.deps {
        let rlib_hex = dep_rlib_digests.get(dep).expect("upstream rlib digest must exist");
        dependency_artifacts.push(RustArtifactIdentity {
            role: "rlib".to_string(),
            name: dep.clone(),
            digest_blake3: rlib_hex.clone(),
        });
        if let Some(nix_refs) = dep_nix_action_refs {
            let dep_ref = nix_refs.get(dep).expect("upstream nix action ref must exist");
            let dep_ref_digest = blake3::hash(dep_ref.as_bytes()).to_hex().to_string();
            dependency_artifacts.push(RustArtifactIdentity {
                role: "nix-input-drv".to_string(),
                name: format!("{dep}-drv"),
                digest_blake3: dep_ref_digest,
            });
        }
    }

    RustUnitActionInput {
        unit_id: format!("unit-{}", spec.name),
        package_id: format!("{}-0.1.0", spec.name),
        crate_name: spec.name.clone(),
        target_kind: "lib".to_string(),
        execution_kind: "target".to_string(),
        host_triple: TARGET_TRIPLE.to_string(),
        target_triple: TARGET_TRIPLE.to_string(),
        profile: "dev".to_string(),
        mode: "build".to_string(),
        features: Vec::new(),
        source_digest_blake3: source_digest_blake3.to_string(),
        compiler_digest_blake3: toolchain.compiler_blake3.clone(),
        compiler_version_digest_blake3: toolchain.version_blake3.clone(),
        toolchain_closure_digest_blake3: toolchain.toolchain_blake3.clone(),
        execution_platform_digest_blake3: toolchain.platform_blake3.clone(),
        semantic_arguments: vec![
            RustSemanticArgument {
                value: "--edition=2024".to_string(),
                contains_absolute_path: false,
                absolute_paths_classified: false,
            },
            RustSemanticArgument {
                value: "--crate-type=rlib".to_string(),
                contains_absolute_path: false,
                absolute_paths_classified: false,
            },
        ],
        admitted_environment: BTreeMap::new(),
        dependency_artifacts,
        host_artifacts: Vec::new(),
        build_script_facts: Vec::new(),
        native_link_facts: Vec::new(),
        compiler_policy_digest_blake3: toolchain.policy_blake3.clone(),
    }
}

fn build_output_contract(crate_name: &str) -> Vec<WrapperOutputContract> {
    vec![WrapperOutputContract {
        staged_relative_path: format!("lib{crate_name}.rlib"),
        destination_path: format!("/workspace/target/lib{crate_name}.rlib"),
        kind: WrapperArtifactKind::File,
        max_bytes: 32 * 1024 * 1024,
        executable: false,
    }]
}

fn build_args_digest(crate_name: &str) -> String {
    let args = vec![
        "--edition=2024".to_string(),
        "--crate-type=rlib".to_string(),
        format!("--crate-name={crate_name}"),
    ];
    arguments_identity_blake3(&args).expect("arguments identity blake3")
}

fn compute_nix_input_hash_action(
    spec: &WorkspaceCrateSpec,
    source_digest_blake3: &str,
    dep_rlib_digests: &BTreeMap<String, String>,
    dep_nix_action_refs: &BTreeMap<String, String>,
    toolchain: &ToolchainDigests,
) -> RustUnitAction {
    let action_input =
        build_unit_action_input(spec, source_digest_blake3, dep_rlib_digests, Some(dep_nix_action_refs), toolchain);
    let args_digest = build_args_digest(&spec.name);
    let outputs = build_output_contract(&spec.name);
    let mut declared_inputs = vec![DeclaredInput {
        role: "source".to_string(),
        path: format!("crates/{}/src/lib.rs", spec.name),
        kind: DeclaredInputKind::File,
        digest_blake3: source_digest_blake3.to_string(),
    }];
    for dep in &spec.deps {
        let rlib_hex = dep_rlib_digests.get(dep).expect("dep rlib digest");
        declared_inputs.push(DeclaredInput {
            role: "extern-rlib".to_string(),
            path: format!("target/lib{dep}.rlib"),
            kind: DeclaredInputKind::File,
            digest_blake3: rlib_hex.clone(),
        });
    }
    canonical_wrapper_action(action_input, &args_digest, &declared_inputs, &outputs).expect("canonical wrapper action")
}

fn compute_mantle_abi_cache_key(
    spec: &WorkspaceCrateSpec,
    source_digest_blake3: &str,
    dep_abi_digests: &BTreeMap<String, AbiInterfaceDigest>,
    dep_rlib_digests: &BTreeMap<String, String>,
    toolchain: &ToolchainDigests,
) -> (RustUnitAction, WrapperAbiCutoffCacheKey) {
    let action_input = build_unit_action_input(spec, source_digest_blake3, dep_rlib_digests, None, toolchain);
    let published_action = canonical_rust_action(action_input.clone()).expect("canonical rust action");
    let args_digest = build_args_digest(&spec.name);
    let outputs = build_output_contract(&spec.name);
    let dep_keys: Vec<AbiDependencyKey> = spec
        .deps
        .iter()
        .map(|dep| {
            let abi = dep_abi_digests.get(dep).expect("dep abi digest").clone();
            let rlib_hex = dep_rlib_digests.get(dep).expect("dep rlib digest");
            AbiDependencyKey::from_abi_digest(dep.as_str(), abi).with_full_artifact_digest(rlib_hex.as_str())
        })
        .collect();
    let abi_key = plan_wrapper_abi_cutoff_cache_key(&action_input, &args_digest, &dep_keys, &outputs)
        .expect("plan wrapper abi cutoff cache key");
    (published_action, abi_key)
}

fn create_test_rust_cache(state_dir: PathBuf) -> RustCache {
    let output_dir = state_dir.join("outputs");
    fs::create_dir_all(&output_dir).expect("create test store output dir");
    let config = StoreConfig::new(StoreBackend::Snix, state_dir, output_dir, "/mantle/store".to_string());
    RustCache::open(config).expect("open rust cache")
}

struct SoundnessVerification {
    passed: bool,
    cases_verified: usize,
}

fn run_soundness_negative_checks(
    specs: &[WorkspaceCrateSpec],
    cache: &RustCache,
    baseline_core_source: &str,
    baseline_core_sources_map: &BTreeMap<String, String>,
    baseline_abi_digests: &BTreeMap<String, AbiInterfaceDigest>,
    baseline_rlib_digests: &BTreeMap<String, String>,
    baseline_source_digests: &BTreeMap<String, String>,
    toolchain: &ToolchainDigests,
) -> SoundnessVerification {
    let core_spec = &specs[0];
    assert_eq!(core_spec.name, "core_0");
    let baseline_core_abi = baseline_abi_digests.get("core_0").expect("baseline core_0 abi");

    // Four strict ABI-breaking mutations covering every required soundness class:
    // 1. `pub fn` signature change (extra parameter in `compute_core`)
    // 2. `pub struct` private layout field type change (`u32` -> `u64` in `CoreConfig`)
    // 3. `pub struct` public field type change (`pub scale: u32` -> `pub scale: u64`)
    // 4. `#[inline]` function body change (`fast_bias` mask mutation)
    let pub_field_mutated = baseline_core_source
        .replace("pub scale: u32,", "pub scale: u64,")
        .replace("scale: u32", "scale: u64");
    let cases = [
        ("pub_fn_signature_change", core_0_source(0x9E37_79B9_7F4A_7C15, true, "u32", 0x5A5A_5A5A)),
        (
            "pub_struct_private_layout_field_change",
            core_0_source(0x9E37_79B9_7F4A_7C15, false, "u64", 0x5A5A_5A5A),
        ),
        ("pub_struct_public_field_change", pub_field_mutated),
        ("inline_fn_body_change", core_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0xA5A5_A5A5)),
    ];

    let probe_root = tempfile::tempdir().expect("create soundness probe dir");
    let probe_core_src = probe_root.path().join("core_0/src");
    fs::create_dir_all(&probe_core_src).expect("create probe core_0 src");

    let mut cases_verified = 0_usize;
    for (case_label, mutated_source) in &cases {
        // 1. Direct pure-core witness minting MUST fail closed with AbiInterfaceChanged.
        let direct_err = verify_abi_cutoff_hit("core_0", baseline_core_source, mutated_source)
            .expect_err("ABI-breaking edit must not mint VerifiedAbiCutoffHit");
        assert!(
            matches!(direct_err, AbiCutoffError::AbiInterfaceChanged { .. }),
            "case {case_label}: expected AbiInterfaceChanged, got {direct_err:?}"
        );

        // 2. Directory-level ABI digest and witness check MUST detect the ABI change.
        fs::write(probe_core_src.join("lib.rs"), mutated_source).expect("write mutated core_0");
        let mutated_abi =
            compute_crate_public_abi_from_dir(&probe_core_src, MAX_ABI_SOURCE_BYTES).expect("compute mutated abi");
        assert_ne!(
            &mutated_abi, baseline_core_abi,
            "case {case_label}: ABI-breaking edit must change AbiInterfaceDigest"
        );
        let dir_err =
            verify_crate_dir_abi_cutoff_hit("core_0", baseline_core_sources_map, &probe_core_src, MAX_ABI_SOURCE_BYTES)
                .expect_err("directory witness check must reject ABI-breaking edit");
        assert!(
            dir_err.to_string().contains("abi-cutoff-interface-changed"),
            "case {case_label}: expected abi-cutoff-interface-changed, got {dir_err}"
        );

        // 3. Every single downstream crate (all 6 mid + 17 leaf = 23 crates) MUST miss cache!
        let mut mutated_abis = baseline_abi_digests.clone();
        mutated_abis.insert("core_0".to_string(), mutated_abi);
        let mut invalidated_downstream = 0_usize;
        for downstream in specs.iter().skip(1) {
            let src_digest = baseline_source_digests.get(&downstream.name).expect("downstream src digest");
            let (_action, mutated_key) =
                compute_mantle_abi_cache_key(downstream, src_digest, &mutated_abis, baseline_rlib_digests, toolchain);
            let lookup = cache.lookup_source_abi_action_mapping(&mutated_key).expect("lookup mutated downstream key");
            assert_eq!(
                lookup, None,
                "case {case_label}: downstream crate {} falsely hit cache on ABI-breaking edit!",
                downstream.name
            );
            invalidated_downstream += 1;
        }
        assert_eq!(
            invalidated_downstream,
            TOTAL_CRATE_COUNT - 1,
            "case {case_label}: expected all 23 downstream crates invalidated"
        );
        cases_verified += 1;
    }

    SoundnessVerification {
        passed: cases_verified == cases.len(),
        cases_verified,
    }
}

#[test]
fn abi_cutoff_24_crate_workspace_duel_vs_nix_input_hash() {
    let temp = tempfile::tempdir().expect("create duel tempdir");
    let workspace_root = temp.path().join("workspace");
    let nix_out_dir = temp.path().join("nix_out");
    let mantle_out_dir = temp.path().join("mantle_out");
    let cache_state_dir = temp.path().join("mantle_cache_state");

    let core_v1_source = core_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0x5A5A_5A5A);
    let core_v2_private_edit = core_0_source(0xD1B5_4A32_D192_ED03, false, "u32", 0x5A5A_5A5A);
    assert_ne!(core_v1_source, core_v2_private_edit);

    let specs = create_workspace_dag(&workspace_root, &core_v1_source);
    let toolchain = detect_toolchain_digests();
    let cache = create_test_rust_cache(cache_state_dir);

    // -----------------------------------------------------------------------
    // Phase 0: Cold build of all 24 crates (populates Nix input-hash cache &
    // Mantle L3 ABI early-cutoff RustCache, and warms rustc in OS page cache).
    // -----------------------------------------------------------------------
    let before_core_sources =
        collect_crate_rust_sources_bounded(&specs[0].src_dir, MAX_ABI_SOURCE_BYTES).expect("collect before core_0");
    let mut baseline_source_digests: BTreeMap<String, String> = BTreeMap::new();
    let mut baseline_abi_digests: BTreeMap<String, AbiInterfaceDigest> = BTreeMap::new();
    let mut nix_rlib_digests_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_action_refs_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_cached_action_refs: BTreeSet<String> = BTreeSet::new();
    let mut mantle_rlib_digests_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut mantle_keys_v1: BTreeMap<String, WrapperAbiCutoffCacheKey> = BTreeMap::new();

    for spec in &specs {
        let src_digest = hash_crate_sources(&spec.src_dir);
        let abi_digest = compute_crate_public_abi_from_dir(&spec.src_dir, MAX_ABI_SOURCE_BYTES).expect("compute abi");
        baseline_source_digests.insert(spec.name.clone(), src_digest.clone());
        baseline_abi_digests.insert(spec.name.clone(), abi_digest);

        let nix_artifact = compile_crate_with_rustc(spec, &nix_out_dir);
        let nix_rlib_hex =
            hash_file_blake3_bounded(&nix_artifact, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash nix rlib");
        let nix_action =
            compute_nix_input_hash_action(spec, &src_digest, &nix_rlib_digests_v1, &nix_action_refs_v1, &toolchain);
        nix_cached_action_refs.insert(nix_action.action_ref.clone());
        nix_action_refs_v1.insert(spec.name.clone(), nix_action.action_ref);
        nix_rlib_digests_v1.insert(spec.name.clone(), nix_rlib_hex.clone());

        // Seed Mantle output dir with the identical cold-built artifact and record L3 ABI mapping.
        fs::create_dir_all(&mantle_out_dir).expect("create mantle_out_dir");
        let mantle_artifact = rlib_path(&mantle_out_dir, &spec.name);
        fs::copy(&nix_artifact, &mantle_artifact).expect("seed mantle artifact");
        let (published_action, abi_key) =
            compute_mantle_abi_cache_key(spec, &src_digest, &baseline_abi_digests, &mantle_rlib_digests_v1, &toolchain);
        cache
            .record_source_abi_action_mapping(&abi_key, &published_action)
            .expect("record mantle abi mapping");
        mantle_keys_v1.insert(spec.name.clone(), abi_key);
        mantle_rlib_digests_v1.insert(spec.name.clone(), nix_rlib_hex);
    }

    // -----------------------------------------------------------------------
    // Apply the exact 1-line private function body edit to `core_0/src/lib.rs`.
    // -----------------------------------------------------------------------
    fs::write(specs[0].src_dir.join("lib.rs"), &core_v2_private_edit).expect("apply 1-line private body edit");

    // -----------------------------------------------------------------------
    // Scenario A: Nix / Input-Hash Baseline (timed end-to-end).
    // -----------------------------------------------------------------------
    let nix_start = Instant::now();
    let mut nix_recompiled_crates = 0_usize;
    let mut nix_rlib_digests_v2: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_action_refs_v2: BTreeMap<String, String> = BTreeMap::new();

    for spec in &specs {
        let src_digest = hash_crate_sources(&spec.src_dir);
        let nix_action =
            compute_nix_input_hash_action(spec, &src_digest, &nix_rlib_digests_v2, &nix_action_refs_v2, &toolchain);
        let rlib_hex = if nix_cached_action_refs.contains(&nix_action.action_ref) {
            nix_rlib_digests_v1.get(&spec.name).expect("cached rlib").clone()
        } else {
            let compiled = compile_crate_with_rustc(spec, &nix_out_dir);
            nix_recompiled_crates += 1;
            hash_file_blake3_bounded(&compiled, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash recompiled nix rlib")
        };
        nix_action_refs_v2.insert(spec.name.clone(), nix_action.action_ref);
        nix_rlib_digests_v2.insert(spec.name.clone(), rlib_hex);
    }
    let nix_wall_ms = nix_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(nix_recompiled_crates, TOTAL_CRATE_COUNT, "Nix input-hash baseline must recompile all 24/24 crates");
    assert_ne!(
        nix_rlib_digests_v1.get("core_0"),
        nix_rlib_digests_v2.get("core_0"),
        "1-line private-body edit must produce a genuinely different libcore_0.rlib"
    );

    // -----------------------------------------------------------------------
    // Scenario B: Mantle L3 Public-ABI Early-Cutoff (timed end-to-end).
    // Includes real rustc compile of core_0, real rlib BLAKE3 hash, real
    // AbiInterfaceDigest extraction, real linear VerifiedAbiCutoffHit witness
    // minting, and real RustCache lookups for all 23 downstream crates!
    // -----------------------------------------------------------------------
    let mantle_start = Instant::now();
    let mut mantle_recompiled_crates = 0_usize;
    let mut mantle_skipped_crates = 0_usize;
    let mut mantle_rlib_digests_v2 = mantle_rlib_digests_v1.clone();
    let mut mantle_abi_digests_v2 = baseline_abi_digests.clone();

    // 1. Recompile edited upstream crate `core_0` (its own source digest changed).
    let core_spec = &specs[0];
    let core_src_digest_v2 = hash_crate_sources(&core_spec.src_dir);
    assert_ne!(
        baseline_source_digests.get("core_0").map(String::as_str),
        Some(core_src_digest_v2.as_str()),
        "core_0 source digest must change after edit"
    );
    let core_artifact_v2 = compile_crate_with_rustc(core_spec, &mantle_out_dir);
    mantle_recompiled_crates += 1;
    let core_rlib_v2_hex =
        hash_file_blake3_bounded(&core_artifact_v2, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash mantle core_0 rlib");
    let core_rlib_changed = mantle_rlib_digests_v1.get("core_0").map(String::as_str) != Some(core_rlib_v2_hex.as_str());
    assert!(core_rlib_changed, "recompiled core_0 .rlib must have a new BLAKE3 digest");
    mantle_rlib_digests_v2.insert("core_0".to_string(), core_rlib_v2_hex);

    // 2. Compute canonical AbiInterfaceDigest & mint linear VerifiedAbiCutoffHit witness.
    let core_abi_v2 = compute_crate_public_abi_from_dir(&core_spec.src_dir, MAX_ABI_SOURCE_BYTES)
        .expect("compute core_0 v2 abi digest");
    let cutoff_witness: VerifiedAbiCutoffHit =
        verify_crate_dir_abi_cutoff_hit("core_0", &before_core_sources, &core_spec.src_dir, MAX_ABI_SOURCE_BYTES)
            .expect("private-body edit must mint linear VerifiedAbiCutoffHit");
    assert_eq!(cutoff_witness.crate_name(), "core_0");
    assert_eq!(cutoff_witness.abi_digest(), &core_abi_v2);
    assert_eq!(Some(cutoff_witness.abi_digest()), baseline_abi_digests.get("core_0"));
    assert_ne!(cutoff_witness.before_source_blake3_hex(), cutoff_witness.after_source_blake3_hex());
    mantle_abi_digests_v2.insert("core_0".to_string(), core_abi_v2.clone());

    // 3. Walk all 23 downstream crates; prove ABI cache keys match and hit RustCache -> skip rustc!
    for spec in specs.iter().skip(1) {
        let src_digest = hash_crate_sources(&spec.src_dir);
        let (_action, abi_key_v2) = compute_mantle_abi_cache_key(
            spec,
            &src_digest,
            &mantle_abi_digests_v2,
            &mantle_rlib_digests_v2,
            &toolchain,
        );
        let abi_key_v1 = mantle_keys_v1.get(&spec.name).expect("v1 abi key");
        assert_eq!(
            abi_key_v2.action_abi_ref, abi_key_v1.action_abi_ref,
            "downstream crate {} action_abi_ref must remain identical across private-body edit",
            spec.name
        );
        if let Some(_cached_mapping) =
            cache.lookup_source_abi_action_mapping(&abi_key_v2).expect("lookup mantle abi cache")
        {
            mantle_skipped_crates += 1;
        } else {
            let compiled = compile_crate_with_rustc(spec, &mantle_out_dir);
            mantle_recompiled_crates += 1;
            let rlib_hex =
                hash_file_blake3_bounded(&compiled, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash fallback rlib");
            mantle_rlib_digests_v2.insert(spec.name.clone(), rlib_hex);
        }
    }
    let mantle_wall_ms = mantle_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(mantle_recompiled_crates, 1, "Mantle L3 early-cutoff must compile only 1/24 crate (core_0)");
    assert_eq!(
        mantle_skipped_crates,
        TOTAL_CRATE_COUNT - 1,
        "Mantle L3 early-cutoff must skip 23/24 downstream crates"
    );
    assert!(
        nix_wall_ms > mantle_wall_ms,
        "expected Mantle ({mantle_wall_ms:.3}ms) faster than Nix ({nix_wall_ms:.3}ms)"
    );

    // -----------------------------------------------------------------------
    // Mandatory Soundness Negative Checks (zero false cutoffs!).
    // -----------------------------------------------------------------------
    let soundness = run_soundness_negative_checks(
        &specs,
        &cache,
        &core_v1_source,
        &before_core_sources,
        &baseline_abi_digests,
        &mantle_rlib_digests_v1,
        &baseline_source_digests,
        &toolchain,
    );
    assert!(soundness.passed, "mandatory soundness negative checks must pass");
    assert_eq!(soundness.cases_verified, 4);

    let speedup_factor = nix_wall_ms / mantle_wall_ms.max(0.001);
    let crates_skipped_pct = (mantle_skipped_crates as f64 / TOTAL_CRATE_COUNT as f64) * 100.0;

    let report = Duel2Report {
        crates_total: TOTAL_CRATE_COUNT,
        nix_recompiled_crates,
        mantle_recompiled_crates,
        downstream_crates_skipped: mantle_skipped_crates,
        nix_wall_ms: round3(nix_wall_ms),
        mantle_wall_ms: round3(mantle_wall_ms),
        speedup_factor: round3(speedup_factor),
        crates_skipped_pct: round3(crates_skipped_pct),
        soundness_negative_passed: soundness.passed,
        soundness_cases_verified: soundness.cases_verified,
        core_rlib_changed,
        core_abi_digest_hex: core_abi_v2.as_hex().to_string(),
        cutoff_witness_digest_hex: cutoff_witness.witness_digest_hex().to_string(),
    };

    let json = serde_json::to_string(&report).expect("serialize DUEL_2_JSON");
    println!("\nDUEL_2_JSON:{json}");
}

#[test]
fn soundness_negative_pub_signature_struct_field_and_inline_body_force_full_invalidation() {
    let temp = tempfile::tempdir().expect("create soundness tempdir");
    let workspace_root = temp.path().join("workspace");
    let cache_state_dir = temp.path().join("cache_state");

    let core_v1_source = core_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0x5A5A_5A5A);
    let specs = create_workspace_dag(&workspace_root, &core_v1_source);
    let toolchain = detect_toolchain_digests();
    let cache = create_test_rust_cache(cache_state_dir);

    let before_core_sources =
        collect_crate_rust_sources_bounded(&specs[0].src_dir, MAX_ABI_SOURCE_BYTES).expect("collect before core_0");
    let mut baseline_source_digests: BTreeMap<String, String> = BTreeMap::new();
    let mut baseline_abi_digests: BTreeMap<String, AbiInterfaceDigest> = BTreeMap::new();
    let mut baseline_rlib_digests: BTreeMap<String, String> = BTreeMap::new();

    for spec in &specs {
        let src_digest = hash_crate_sources(&spec.src_dir);
        let abi_digest = compute_crate_public_abi_from_dir(&spec.src_dir, MAX_ABI_SOURCE_BYTES).expect("compute abi");
        let synthetic_rlib = blake3::hash(format!("rlib-v1-{}", spec.name).as_bytes()).to_hex().to_string();
        baseline_source_digests.insert(spec.name.clone(), src_digest.clone());
        baseline_abi_digests.insert(spec.name.clone(), abi_digest);

        let (published_action, abi_key) =
            compute_mantle_abi_cache_key(spec, &src_digest, &baseline_abi_digests, &baseline_rlib_digests, &toolchain);
        cache.record_source_abi_action_mapping(&abi_key, &published_action).expect("record mapping");
        baseline_rlib_digests.insert(spec.name.clone(), synthetic_rlib);
    }

    let soundness = run_soundness_negative_checks(
        &specs,
        &cache,
        &core_v1_source,
        &before_core_sources,
        &baseline_abi_digests,
        &baseline_rlib_digests,
        &baseline_source_digests,
        &toolchain,
    );
    assert!(soundness.passed);
    assert_eq!(soundness.cases_verified, 4);
}
