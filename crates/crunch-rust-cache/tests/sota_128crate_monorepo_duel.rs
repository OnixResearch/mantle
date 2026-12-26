#![forbid(unsafe_code)]
//! SOTA Benchmark #2 / Duel 19: 128-Crate Deep Rust Monorepo 1-Line Private-Body Edit Duel
//! (Nix/Crane Derivation Input-Hash Full Rebuild vs Mantle L3 Sound Public-ABI Early-Cutoff).
//!
//! Compares two real `rustc --edition=2024 --crate-type=rlib -D warnings` incremental
//! rebuild pipelines across a realistic 4-tier, 128-crate monorepo DAG:
//!
//! - Tier 0: `1` foundational crate (`foundation_0`) with structs, enums, traits, generics, inline
//!   helpers, private helpers, and public API
//! - Tier 1: `7` core crates (`core_0..core_6`) depending on Tier 0
//! - Tier 2: `24` domain crates (`domain_0..domain_23`) depending on Tier 0 + Tier 1
//! - Tier 3: `96` service/leaf crates (`service_0..service_95`) depending on Tier 1 + Tier 2
//!
//! After a 1-line private function body edit in `foundation_0`:
//! 1. **Nix / Crane Derivation Input-Hash Baseline:** source hash change cascades through all 4 DAG
//!    waves and recompiles **128/128** crates with real `rustc` using bounded parallel wave
//!    execution (`WAVE_PARALLELISM = 4`).
//! 2. **Mantle L3 Sound Public-ABI Early-Cutoff:** recompiles ONLY **1/128** crate
//!    (`foundation_0`), proves its `.rlib` BLAKE3 digest genuinely changed, computes its canonical
//!    `AbiInterfaceDigest`, mints the linear non-forgeable [`VerifiedAbiCutoffHit`] witness, proves
//!    all **127/128 (`99.219%`)** downstream [`WrapperAbiCutoffCacheKey`] entries remain unchanged
//!    and hit on-disk [`RustCache`] mappings, and executes **0** downstream `rustc` invocations
//!    under the identical wave scheduler.
//! 3. **Mandatory Soundness Negative Battery (4/4):** proves that changing a `pub fn` signature, a
//!    `pub struct` private layout field, a `pub struct` public field, or an `#[inline]` function
//!    body in `foundation_0` immediately flips `AbiInterfaceDigest`, refuses to mint
//!    [`VerifiedAbiCutoffHit`], and invalidates all **127/127** downstream crates across Tiers 1,
//!    2, and 3 (`0` false cutoffs).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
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

const TIER0_FOUNDATION_COUNT: usize = 1;
const TIER1_CORE_COUNT: usize = 7;
const TIER2_DOMAIN_COUNT: usize = 24;
const TIER3_SERVICE_COUNT: usize = 96;
const TOTAL_CRATE_COUNT: usize = TIER0_FOUNDATION_COUNT + TIER1_CORE_COUNT + TIER2_DOMAIN_COUNT + TIER3_SERVICE_COUNT;
const DOWNSTREAM_CRATE_COUNT: usize = TOTAL_CRATE_COUNT - TIER0_FOUNDATION_COUNT;
const WAVE_PARALLELISM: usize = 4;
const TARGET_TRIPLE: &str = "x86_64-unknown-linux-gnu";

#[derive(Debug, Clone)]
struct WorkspaceCrateSpec {
    name: String,
    tier: usize,
    src_dir: PathBuf,
    direct_deps: Vec<String>,
    transitive_deps: Vec<String>,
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
struct Duel19Report {
    crates_total: usize,
    tier0_foundation_crates: usize,
    tier1_core_crates: usize,
    tier2_domain_crates: usize,
    tier3_service_crates: usize,
    worker_parallelism: usize,
    nix_recompiled: usize,
    mantle_recompiled: usize,
    downstream_crates_skipped: usize,
    downstream_skipped_pct: f64,
    nix_wall_ms: f64,
    mantle_wall_ms: f64,
    nix_total_rustc_cpu_ms: f64,
    mantle_total_rustc_cpu_ms: f64,
    speedup_factor: f64,
    soundness_negative_passed: usize,
    soundness_negative_total: usize,
    soundness_all_passed: bool,
    core_rlib_changed: bool,
    foundation_abi_digest_hex: String,
    cutoff_witness_digest_hex: String,
}

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

fn run_wave_parallel<T, R, F>(items: &[T], max_workers: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = max_workers.clamp(1, items.len());
    let next_index = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());

    thread::scope(|scope| {
        let next_ref = &next_index;
        let results_ref = &results;
        let f_ref = &f;
        for _ in 0..worker_count {
            scope.spawn(move || {
                loop {
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= items.len() {
                        break;
                    }
                    let value = f_ref(&items[idx]);
                    let mut guard = results_ref.lock().expect("lock wave results");
                    guard[idx] = Some(value);
                }
            });
        }
    });

    results
        .into_inner()
        .expect("unwrap wave results")
        .into_iter()
        .map(|slot| slot.expect("every wave item must produce a result"))
        .collect()
}

fn foundation_0_source(
    private_mix_const: u64,
    signature_extra_param: bool,
    salt_type: &str,
    inline_mask: u64,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "/// Public configuration whose layout (including private fields) is part of the ABI.");
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct FoundationConfig {{");
    let _ = writeln!(s, "    pub epoch: u64,");
    let _ = writeln!(s, "    pub scale: u32,");
    let _ = writeln!(s, "    internal_salt: {salt_type},");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct FoundationMetric {{");
    let _ = writeln!(s, "    pub value: u64,");
    let _ = writeln!(s, "    pub checksum: u64,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, Copy, PartialEq, Eq)]");
    let _ = writeln!(s, "pub enum FoundationStatus {{");
    let _ = writeln!(s, "    Nominal,");
    let _ = writeln!(s, "    Elevated(u32),");
    let _ = writeln!(s, "    Saturated,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub trait MetricAccumulator {{");
    let _ = writeln!(s, "    fn accumulate(&self, seed: u64) -> u64;");
    let _ = writeln!(s, "    fn domain_tag(&self) -> u32 {{");
    let _ = writeln!(s, "        0x0010");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "impl MetricAccumulator for FoundationMetric {{");
    let _ = writeln!(s, "    fn accumulate(&self, seed: u64) -> u64 {{");
    let _ = writeln!(s, "        self.value.wrapping_add(seed) ^ self.checksum.rotate_left(7)");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "impl FoundationConfig {{");
    let _ = writeln!(s, "    pub fn new(epoch: u64, scale: u32) -> Self {{");
    let _ = writeln!(s, "        Self {{");
    let _ = writeln!(s, "            epoch,");
    let _ = writeln!(s, "            scale,");
    let _ = writeln!(s, "            internal_salt: (scale ^ 0x5A5A) as {salt_type},");
    let _ = writeln!(s, "        }}");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "/// Generic public helper whose body is monomorphized downstream (ABI-visible).");
    let _ = writeln!(s, "pub fn fold_accumulator<T: MetricAccumulator>(item: &T, seed: u64) -> u64 {{");
    let _ = writeln!(s, "    item.accumulate(seed) ^ u64::from(item.domain_tag())");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "// Private internal helper (non-generic, non-inline: invisible to downstream ABI).");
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
        let _ = writeln!(
            s,
            "pub fn compute_foundation(cfg: &FoundationConfig, input: u64, extra: u32) -> FoundationMetric {{"
        );
        let _ = writeln!(s, "    let salt = (cfg.internal_salt as u64).wrapping_add(u64::from(extra));");
    } else {
        let _ = writeln!(s, "pub fn compute_foundation(cfg: &FoundationConfig, input: u64) -> FoundationMetric {{");
        let _ = writeln!(s, "    let salt = cfg.internal_salt as u64;");
    }
    let _ = writeln!(s, "    let mut acc = mix_private(input.wrapping_add(cfg.epoch), salt);");
    let _ = writeln!(s, "    for round in 0..8_u64 {{");
    let _ = writeln!(s, "        acc = mix_private(acc.wrapping_add(round * u64::from(cfg.scale)), salt ^ round);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    FoundationMetric {{");
    let _ = writeln!(s, "        value: acc,");
    let _ = writeln!(s, "        checksum: fast_bias(acc ^ cfg.epoch),");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn classify_metric(metric: &FoundationMetric) -> FoundationStatus {{");
    let _ = writeln!(s, "    let bucket = (metric.checksum & 0xFF) as u32;");
    let _ = writeln!(s, "    if bucket < 64 {{");
    let _ = writeln!(s, "        FoundationStatus::Nominal");
    let _ = writeln!(s, "    }} else if bucket < 192 {{");
    let _ = writeln!(s, "        FoundationStatus::Elevated(bucket)");
    let _ = writeln!(s, "    }} else {{");
    let _ = writeln!(s, "        FoundationStatus::Saturated");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    s
}

fn core_crate_source(idx: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "use foundation_0::FoundationConfig;");
    let _ = writeln!(s, "use foundation_0::FoundationMetric;");
    let _ = writeln!(s, "use foundation_0::FoundationStatus;");
    let _ = writeln!(s, "use foundation_0::classify_metric;");
    let _ = writeln!(s, "use foundation_0::compute_foundation;");
    let _ = writeln!(s, "use foundation_0::fast_bias;");
    let _ = writeln!(s, "use foundation_0::fold_accumulator;");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct CoreSummary{idx} {{");
    let _ = writeln!(s, "    pub lane: usize,");
    let _ = writeln!(s, "    pub total: u64,");
    let _ = writeln!(s, "    pub digest: u64,");
    let _ = writeln!(s, "    pub samples: Vec<FoundationMetric>,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn build_config_{idx}(epoch: u64, scale: u32) -> FoundationConfig {{");
    let _ = writeln!(s, "    FoundationConfig::new(epoch.wrapping_add({idx}_u64), scale.wrapping_add(3))");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn evaluate_core_{idx}(cfg: &FoundationConfig, seed: u64) -> CoreSummary{idx} {{");
    let _ = writeln!(s, "    let mut samples = Vec::with_capacity(8);");
    let _ = writeln!(s, "    let mut total = 0_u64;");
    let _ = writeln!(s, "    let mut digest = fast_bias(seed ^ {idx}_u64);");
    let _ = writeln!(s, "    for step in 0..8_u64 {{");
    let _ = writeln!(s, "        let metric = compute_foundation(cfg, seed.wrapping_add(step * 31 + {idx}_u64));");
    let _ = writeln!(s, "        let weight = match classify_metric(&metric) {{");
    let _ = writeln!(s, "            FoundationStatus::Nominal => 1_u64,");
    let _ = writeln!(s, "            FoundationStatus::Elevated(v) => u64::from(v),");
    let _ = writeln!(s, "            FoundationStatus::Saturated => 255_u64,");
    let _ = writeln!(s, "        }};");
    let _ = writeln!(s, "        let folded = fold_accumulator(&metric, step);");
    let _ = writeln!(s, "        total = total.wrapping_add(folded.wrapping_mul(weight));");
    let _ = writeln!(s, "        digest = digest.rotate_left(5) ^ metric.checksum;");
    let _ = writeln!(s, "        samples.push(metric);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    CoreSummary{idx} {{ lane: {idx}, total, digest, samples }}");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn format_core_{idx}(summary: &CoreSummary{idx}) -> String {{");
    let _ = writeln!(
        s,
        "    format!(\"core_{idx}:lane={{}}:count={{}}:digest={{:016x}}\", summary.lane, summary.samples.len(), summary.digest)"
    );
    let _ = writeln!(s, "}}");
    s
}

fn domain_crate_source(idx: usize, core_a: usize, core_b: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "use core_{core_a}::evaluate_core_{core_a};");
    let _ = writeln!(s, "use core_{core_a}::format_core_{core_a};");
    let _ = writeln!(s, "use core_{core_b}::evaluate_core_{core_b};");
    let _ = writeln!(s, "use core_{core_b}::format_core_{core_b};");
    let _ = writeln!(s, "use foundation_0::FoundationConfig;");
    let _ = writeln!(s, "use foundation_0::compute_foundation;");
    let _ = writeln!(s, "use foundation_0::fold_accumulator;");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct DomainEnvelope{idx} {{");
    let _ = writeln!(s, "    pub domain_id: usize,");
    let _ = writeln!(s, "    pub score: u64,");
    let _ = writeln!(s, "    pub digest: u64,");
    let _ = writeln!(s, "    pub label: String,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn evaluate_domain_{idx}(cfg: &FoundationConfig, seed: u64) -> DomainEnvelope{idx} {{");
    let _ = writeln!(s, "    let root = compute_foundation(cfg, seed ^ ({idx}_u64.wrapping_mul(17)));");
    let _ = writeln!(s, "    let left = evaluate_core_{core_a}(cfg, seed.wrapping_add(11));");
    let _ = writeln!(s, "    let right = evaluate_core_{core_b}(cfg, seed.wrapping_add(29));");
    let _ = writeln!(
        s,
        "    let score = fold_accumulator(&root, seed).wrapping_add(left.total).wrapping_add(right.total);"
    );
    let _ = writeln!(s, "    let digest = root.checksum ^ left.digest ^ right.digest;");
    let _ = writeln!(
        s,
        "    let label = format!(\"domain_{idx}|{{}}|{{}}|{{:016x}}\", format_core_{core_a}(&left), format_core_{core_b}(&right), digest);"
    );
    let _ = writeln!(s, "    DomainEnvelope{idx} {{ domain_id: {idx}, score, digest, label }}");
    let _ = writeln!(s, "}}");
    s
}

fn service_crate_source(idx: usize, core_idx: usize, domain_a: usize, domain_b: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "#![forbid(unsafe_code)]");
    let _ = writeln!(s);
    let _ = writeln!(s, "use core_{core_idx}::build_config_{core_idx};");
    let _ = writeln!(s, "use core_{core_idx}::evaluate_core_{core_idx};");
    let _ = writeln!(s, "use domain_{domain_a}::evaluate_domain_{domain_a};");
    let _ = writeln!(s, "use domain_{domain_b}::evaluate_domain_{domain_b};");
    let _ = writeln!(s);
    let _ = writeln!(s, "#[derive(Debug, Clone, PartialEq, Eq)]");
    let _ = writeln!(s, "pub struct ServiceReport{idx} {{");
    let _ = writeln!(s, "    pub service_id: usize,");
    let _ = writeln!(s, "    pub combined_score: u64,");
    let _ = writeln!(s, "    pub combined_digest: u64,");
    let _ = writeln!(s, "    pub audit_line: String,");
    let _ = writeln!(s, "}}");
    let _ = writeln!(s);
    let _ = writeln!(s, "pub fn handle_service_{idx}(seed: u64) -> ServiceReport{idx} {{");
    let _ = writeln!(s, "    let cfg = build_config_{core_idx}(seed.wrapping_add({idx}_u64), ({idx} as u32) + 5);");
    let _ = writeln!(s, "    let core_out = evaluate_core_{core_idx}(&cfg, seed ^ 0x1357_9BDF_u64);");
    let _ = writeln!(s, "    let dom_a = evaluate_domain_{domain_a}(&cfg, seed.wrapping_add(13));");
    let _ = writeln!(s, "    let dom_b = evaluate_domain_{domain_b}(&cfg, seed.wrapping_add(37));");
    let _ = writeln!(s, "    let combined_score = core_out.total.wrapping_add(dom_a.score).wrapping_add(dom_b.score);");
    let _ = writeln!(s, "    let combined_digest = core_out.digest ^ dom_a.digest ^ dom_b.digest;");
    let _ = writeln!(
        s,
        "    let audit_line = format!(\"service_{idx}|{{}}|{{}}|{{:016x}}\", dom_a.label, dom_b.label, combined_digest);"
    );
    let _ = writeln!(s, "    ServiceReport{idx} {{ service_id: {idx}, combined_score, combined_digest, audit_line }}");
    let _ = writeln!(s, "}}");
    s
}

fn create_128crate_monorepo_dag(workspace_root: &Path, foundation_source: &str) -> Vec<WorkspaceCrateSpec> {
    let mut specs = Vec::with_capacity(TOTAL_CRATE_COUNT);
    let mut transitive_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    // Tier 0: 1 foundational crate (`foundation_0`)
    let foundation_src_dir = workspace_root.join("crates/foundation_0/src");
    fs::create_dir_all(&foundation_src_dir).expect("create foundation_0 src dir");
    fs::write(foundation_src_dir.join("lib.rs"), foundation_source).expect("write foundation_0 lib.rs");
    transitive_map.insert("foundation_0".to_string(), Vec::new());
    specs.push(WorkspaceCrateSpec {
        name: "foundation_0".to_string(),
        tier: 0,
        src_dir: foundation_src_dir,
        direct_deps: Vec::new(),
        transitive_deps: Vec::new(),
    });

    // Tier 1: 7 core crates depending on Tier 0 (`foundation_0`)
    for core_idx in 0..TIER1_CORE_COUNT {
        let name = format!("core_{core_idx}");
        let src_dir = workspace_root.join(format!("crates/{name}/src"));
        fs::create_dir_all(&src_dir).expect("create core src dir");
        fs::write(src_dir.join("lib.rs"), core_crate_source(core_idx)).expect("write core lib.rs");
        let direct_deps = vec!["foundation_0".to_string()];
        let transitive_deps = direct_deps.clone();
        transitive_map.insert(name.clone(), transitive_deps.clone());
        specs.push(WorkspaceCrateSpec {
            name,
            tier: 1,
            src_dir,
            direct_deps,
            transitive_deps,
        });
    }

    // Tier 2: 24 domain crates depending on Tier 0 + Tier 1
    for domain_idx in 0..TIER2_DOMAIN_COUNT {
        let name = format!("domain_{domain_idx}");
        let core_a = domain_idx % TIER1_CORE_COUNT;
        let core_b = (domain_idx + 1) % TIER1_CORE_COUNT;
        let src_dir = workspace_root.join(format!("crates/{name}/src"));
        fs::create_dir_all(&src_dir).expect("create domain src dir");
        fs::write(src_dir.join("lib.rs"), domain_crate_source(domain_idx, core_a, core_b))
            .expect("write domain lib.rs");
        let direct_deps = vec![
            "foundation_0".to_string(),
            format!("core_{core_a}"),
            format!("core_{core_b}"),
        ];
        let mut closure: BTreeSet<String> = BTreeSet::new();
        for dep in &direct_deps {
            closure.insert(dep.clone());
            if let Some(upstream) = transitive_map.get(dep) {
                for u in upstream {
                    closure.insert(u.clone());
                }
            }
        }
        let transitive_deps: Vec<String> = closure.into_iter().collect();
        transitive_map.insert(name.clone(), transitive_deps.clone());
        specs.push(WorkspaceCrateSpec {
            name,
            tier: 2,
            src_dir,
            direct_deps,
            transitive_deps,
        });
    }

    // Tier 3: 96 service/leaf crates depending on Tier 1 + Tier 2
    for service_idx in 0..TIER3_SERVICE_COUNT {
        let name = format!("service_{service_idx}");
        let core_idx = service_idx % TIER1_CORE_COUNT;
        let domain_a = service_idx % TIER2_DOMAIN_COUNT;
        let domain_b = (service_idx + 5) % TIER2_DOMAIN_COUNT;
        let src_dir = workspace_root.join(format!("crates/{name}/src"));
        fs::create_dir_all(&src_dir).expect("create service src dir");
        fs::write(src_dir.join("lib.rs"), service_crate_source(service_idx, core_idx, domain_a, domain_b))
            .expect("write service lib.rs");
        let direct_deps = vec![
            format!("core_{core_idx}"),
            format!("domain_{domain_a}"),
            format!("domain_{domain_b}"),
        ];
        let mut closure: BTreeSet<String> = BTreeSet::new();
        for dep in &direct_deps {
            closure.insert(dep.clone());
            if let Some(upstream) = transitive_map.get(dep) {
                for u in upstream {
                    closure.insert(u.clone());
                }
            }
        }
        let transitive_deps: Vec<String> = closure.into_iter().collect();
        assert!(
            transitive_deps.iter().any(|dep| dep == "foundation_0"),
            "service crate {name} must carry foundation_0 in its transitive ABI closure"
        );
        transitive_map.insert(name.clone(), transitive_deps.clone());
        specs.push(WorkspaceCrateSpec {
            name,
            tier: 3,
            src_dir,
            direct_deps,
            transitive_deps,
        });
    }

    assert_eq!(specs.len(), TOTAL_CRATE_COUNT);
    specs
}

fn tier_slices(specs: &[WorkspaceCrateSpec]) -> [&[WorkspaceCrateSpec]; 4] {
    let t0_end = TIER0_FOUNDATION_COUNT;
    let t1_end = t0_end + TIER1_CORE_COUNT;
    let t2_end = t1_end + TIER2_DOMAIN_COUNT;
    let t3_end = t2_end + TIER3_SERVICE_COUNT;
    assert_eq!(t3_end, specs.len());
    [
        &specs[0..t0_end],
        &specs[t0_end..t1_end],
        &specs[t1_end..t2_end],
        &specs[t2_end..t3_end],
    ]
}

fn detect_toolchain_digests() -> ToolchainDigests {
    let output = Command::new("rustc").arg("--version").arg("--verbose").output().expect("query rustc version");
    assert!(output.status.success(), "rustc --version --verbose failed");
    let version_blake3 = blake3::hash(&output.stdout).to_hex().to_string();
    ToolchainDigests {
        compiler_blake3: blake3::hash(b"mantle-duel19-rustc").to_hex().to_string(),
        version_blake3,
        toolchain_blake3: blake3::hash(b"mantle-duel19-toolchain").to_hex().to_string(),
        platform_blake3: blake3::hash(TARGET_TRIPLE.as_bytes()).to_hex().to_string(),
        policy_blake3: blake3::hash(b"mantle-duel19-policy-v1").to_hex().to_string(),
    }
}

fn rlib_path(out_dir: &Path, crate_name: &str) -> PathBuf {
    out_dir.join(format!("lib{crate_name}.rlib"))
}

fn compile_crate_with_rustc(spec: &WorkspaceCrateSpec, out_dir: &Path) -> (PathBuf, f64) {
    let start = Instant::now();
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
    if !spec.direct_deps.is_empty() {
        cmd.arg("-L").arg(format!("dependency={}", out_dir.display()));
        for dep in &spec.direct_deps {
            let dep_rlib = rlib_path(out_dir, dep);
            cmd.arg("--extern").arg(format!("{dep}={}", dep_rlib.display()));
        }
    }
    let output = cmd.output().expect("spawn rustc");
    assert!(
        output.status.success(),
        "rustc failed for {} (tier {}): {}",
        spec.name,
        spec.tier,
        String::from_utf8_lossy(&output.stderr)
    );
    let artifact = rlib_path(out_dir, &spec.name);
    assert!(artifact.is_file(), "expected compiled rlib at {}", artifact.display());
    let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
    (artifact, elapsed_ms)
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
    let mut dependency_artifacts = Vec::with_capacity(spec.direct_deps.len() * 2);
    for dep in &spec.direct_deps {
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
    for dep in &spec.direct_deps {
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
    // Use the crate's complete transitive upstream ABI frontier so any ABI-breaking
    // mutation in Tier 0 (`foundation_0`) soundly invalidates Tiers 1, 2, AND 3.
    let dep_keys: Vec<AbiDependencyKey> = spec
        .transitive_deps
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
    cases_total: usize,
}

fn run_soundness_negative_battery(
    specs: &[WorkspaceCrateSpec],
    cache: &RustCache,
    baseline_foundation_source: &str,
    baseline_foundation_sources_map: &BTreeMap<String, String>,
    baseline_abi_digests: &BTreeMap<String, AbiInterfaceDigest>,
    baseline_rlib_digests: &BTreeMap<String, String>,
    baseline_source_digests: &BTreeMap<String, String>,
    toolchain: &ToolchainDigests,
) -> SoundnessVerification {
    let foundation_spec = &specs[0];
    assert_eq!(foundation_spec.name, "foundation_0");
    let baseline_foundation_abi = baseline_abi_digests.get("foundation_0").expect("baseline foundation_0 abi");

    // Four mandatory ABI-breaking mutations covering every required soundness class:
    // 1. `pub fn` signature change (extra parameter in `compute_foundation`)
    // 2. `pub struct` private layout field change (`internal_salt: u32` -> `u64`)
    // 3. `pub struct` public field change (`pub scale: u32` -> `pub scale: u64`)
    // 4. `#[inline]` function body change (`fast_bias` constant mutation)
    let pub_field_mutated = baseline_foundation_source
        .replace("pub scale: u32,", "pub scale: u64,")
        .replace("scale: u32", "scale: u64");
    let cases = [
        ("pub_fn_signature_change", foundation_0_source(0x9E37_79B9_7F4A_7C15, true, "u32", 0x5A5A_5A5A)),
        (
            "pub_struct_private_layout_field_change",
            foundation_0_source(0x9E37_79B9_7F4A_7C15, false, "u64", 0x5A5A_5A5A),
        ),
        ("pub_struct_public_field_change", pub_field_mutated),
        ("inline_fn_body_change", foundation_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0xA5A5_A5A5)),
    ];

    let probe_root = tempfile::tempdir().expect("create soundness probe dir");
    let probe_foundation_src = probe_root.path().join("foundation_0/src");
    fs::create_dir_all(&probe_foundation_src).expect("create probe foundation_0 src");

    let mut cases_verified = 0_usize;
    for (case_label, mutated_source) in &cases {
        // 1. Pure-core witness minting MUST fail closed with AbiInterfaceChanged.
        let direct_err = verify_abi_cutoff_hit("foundation_0", baseline_foundation_source, mutated_source)
            .expect_err("ABI-breaking edit must not mint VerifiedAbiCutoffHit");
        assert!(
            matches!(direct_err, AbiCutoffError::AbiInterfaceChanged { .. }),
            "case {case_label}: expected AbiInterfaceChanged, got {direct_err:?}"
        );

        // 2. Directory-level ABI digest and witness check MUST reject the mutation.
        fs::write(probe_foundation_src.join("lib.rs"), mutated_source).expect("write mutated foundation_0");
        let mutated_abi = compute_crate_public_abi_from_dir(&probe_foundation_src, MAX_ABI_SOURCE_BYTES)
            .expect("compute mutated abi");
        assert_ne!(
            &mutated_abi, baseline_foundation_abi,
            "case {case_label}: ABI-breaking edit must flip AbiInterfaceDigest"
        );
        let dir_err = verify_crate_dir_abi_cutoff_hit(
            "foundation_0",
            baseline_foundation_sources_map,
            &probe_foundation_src,
            MAX_ABI_SOURCE_BYTES,
        )
        .expect_err("directory witness check must reject ABI-breaking edit");
        assert!(
            dir_err.to_string().contains("abi-cutoff-interface-changed"),
            "case {case_label}: expected abi-cutoff-interface-changed, got {dir_err}"
        );

        // 3. Every single downstream crate (7 core + 24 domain + 96 service = 127 crates) MUST miss cache
        //    (0 false cutoffs!).
        let mut mutated_abis = baseline_abi_digests.clone();
        mutated_abis.insert("foundation_0".to_string(), mutated_abi);
        let downstream_specs = &specs[1..];
        let invalidations = run_wave_parallel(downstream_specs, WAVE_PARALLELISM, |downstream| {
            let src_digest = baseline_source_digests.get(&downstream.name).expect("downstream src digest");
            let (_action, mutated_key) =
                compute_mantle_abi_cache_key(downstream, src_digest, &mutated_abis, baseline_rlib_digests, toolchain);
            let lookup = cache.lookup_source_abi_action_mapping(&mutated_key).expect("lookup mutated downstream key");
            assert_eq!(
                lookup, None,
                "case {case_label}: downstream crate {} (tier {}) falsely hit cache on ABI-breaking edit!",
                downstream.name, downstream.tier
            );
            1_usize
        });
        let invalidated_downstream: usize = invalidations.into_iter().sum();
        assert_eq!(
            invalidated_downstream, DOWNSTREAM_CRATE_COUNT,
            "case {case_label}: expected all 127 downstream crates invalidated"
        );
        cases_verified += 1;
    }

    SoundnessVerification {
        passed: cases_verified == cases.len(),
        cases_verified,
        cases_total: cases.len(),
    }
}

#[test]
fn sota_128crate_monorepo_private_body_edit_duel_vs_nix_crane() {
    let temp = tempfile::tempdir().expect("create duel 19 tempdir");
    let workspace_root = temp.path().join("monorepo_128");
    let nix_out_dir = temp.path().join("nix_out");
    let mantle_out_dir = temp.path().join("mantle_out");
    let cache_state_dir = temp.path().join("mantle_cache_state");
    fs::create_dir_all(&nix_out_dir).expect("create nix_out_dir");
    fs::create_dir_all(&mantle_out_dir).expect("create mantle_out_dir");

    let foundation_v1_source = foundation_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0x5A5A_5A5A);
    let foundation_v2_private_edit = foundation_0_source(0xD1B5_4A32_D192_ED03, false, "u32", 0x5A5A_5A5A);
    assert_ne!(foundation_v1_source, foundation_v2_private_edit);

    let specs = create_128crate_monorepo_dag(&workspace_root, &foundation_v1_source);
    let tiers = tier_slices(&specs);
    let toolchain = detect_toolchain_digests();
    let cache = create_test_rust_cache(cache_state_dir);

    // -----------------------------------------------------------------------
    // Phase 0: Cold 4-tier parallel build of all 128 crates (populates both
    // Nix/Crane input-hash cache and Mantle L3 RustCache, warming OS page cache).
    // -----------------------------------------------------------------------
    let before_foundation_sources = collect_crate_rust_sources_bounded(&specs[0].src_dir, MAX_ABI_SOURCE_BYTES)
        .expect("collect before foundation_0");
    let mut baseline_source_digests: BTreeMap<String, String> = BTreeMap::new();
    let mut baseline_abi_digests: BTreeMap<String, AbiInterfaceDigest> = BTreeMap::new();
    let mut nix_rlib_digests_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_action_refs_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_cached_action_refs: BTreeSet<String> = BTreeSet::new();
    let mut mantle_rlib_digests_v1: BTreeMap<String, String> = BTreeMap::new();
    let mut mantle_keys_v1: BTreeMap<String, WrapperAbiCutoffCacheKey> = BTreeMap::new();

    for wave in tiers {
        let wave_results = run_wave_parallel(wave, WAVE_PARALLELISM, |spec| {
            let src_digest = hash_crate_sources(&spec.src_dir);
            let abi_digest =
                compute_crate_public_abi_from_dir(&spec.src_dir, MAX_ABI_SOURCE_BYTES).expect("compute baseline abi");
            let (nix_artifact, _compile_ms) = compile_crate_with_rustc(spec, &nix_out_dir);
            let nix_rlib_hex =
                hash_file_blake3_bounded(&nix_artifact, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash nix rlib");
            let nix_action =
                compute_nix_input_hash_action(spec, &src_digest, &nix_rlib_digests_v1, &nix_action_refs_v1, &toolchain);
            let mantle_artifact = rlib_path(&mantle_out_dir, &spec.name);
            fs::copy(&nix_artifact, &mantle_artifact).expect("seed mantle artifact");
            (spec.name.clone(), src_digest, abi_digest, nix_rlib_hex, nix_action.action_ref)
        });

        for (name, src_digest, abi_digest, rlib_hex, nix_ref) in wave_results {
            baseline_source_digests.insert(name.clone(), src_digest);
            baseline_abi_digests.insert(name.clone(), abi_digest);
            nix_cached_action_refs.insert(nix_ref.clone());
            nix_action_refs_v1.insert(name.clone(), nix_ref);
            nix_rlib_digests_v1.insert(name.clone(), rlib_hex.clone());
            mantle_rlib_digests_v1.insert(name, rlib_hex);
        }

        // Record Mantle L3 source-ABI action mappings for this wave on disk.
        for spec in wave {
            let src_digest = baseline_source_digests.get(&spec.name).expect("wave src digest");
            let (published_action, abi_key) = compute_mantle_abi_cache_key(
                spec,
                src_digest,
                &baseline_abi_digests,
                &mantle_rlib_digests_v1,
                &toolchain,
            );
            cache
                .record_source_abi_action_mapping(&abi_key, &published_action)
                .expect("record mantle abi mapping");
            mantle_keys_v1.insert(spec.name.clone(), abi_key);
        }
    }

    assert_eq!(baseline_abi_digests.len(), TOTAL_CRATE_COUNT);
    assert_eq!(mantle_keys_v1.len(), TOTAL_CRATE_COUNT);

    // -----------------------------------------------------------------------
    // Apply the exact 1-line private function body edit to `foundation_0/src/lib.rs`.
    // -----------------------------------------------------------------------
    fs::write(specs[0].src_dir.join("lib.rs"), &foundation_v2_private_edit)
        .expect("apply 1-line private body edit to foundation_0");

    // -----------------------------------------------------------------------
    // Scenario A: Nix / Crane Derivation Input-Hash Baseline (timed end-to-end).
    // Uses bounded 4-worker parallel wave execution across all 4 DAG tiers.
    // -----------------------------------------------------------------------
    let nix_start = Instant::now();
    let mut nix_recompiled = 0_usize;
    let mut nix_total_rustc_cpu_ms = 0.0_f64;
    let mut nix_rlib_digests_v2: BTreeMap<String, String> = BTreeMap::new();
    let mut nix_action_refs_v2: BTreeMap<String, String> = BTreeMap::new();

    for wave in tiers {
        let wave_outcomes = run_wave_parallel(wave, WAVE_PARALLELISM, |spec| {
            let src_digest = hash_crate_sources(&spec.src_dir);
            let nix_action =
                compute_nix_input_hash_action(spec, &src_digest, &nix_rlib_digests_v2, &nix_action_refs_v2, &toolchain);
            if nix_cached_action_refs.contains(&nix_action.action_ref) {
                let cached_hex = nix_rlib_digests_v1.get(&spec.name).expect("cached rlib").clone();
                (spec.name.clone(), nix_action.action_ref, cached_hex, false, 0.0_f64)
            } else {
                let (compiled, rustc_ms) = compile_crate_with_rustc(spec, &nix_out_dir);
                let rlib_hex = hash_file_blake3_bounded(&compiled, DEFAULT_MAX_ABI_ARTIFACT_BYTES)
                    .expect("hash recompiled nix rlib");
                (spec.name.clone(), nix_action.action_ref, rlib_hex, true, rustc_ms)
            }
        });

        for (name, action_ref, rlib_hex, compiled, rustc_ms) in wave_outcomes {
            if compiled {
                nix_recompiled += 1;
                nix_total_rustc_cpu_ms += rustc_ms;
            }
            nix_action_refs_v2.insert(name.clone(), action_ref);
            nix_rlib_digests_v2.insert(name, rlib_hex);
        }
    }
    let nix_wall_ms = nix_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(nix_recompiled, TOTAL_CRATE_COUNT, "Nix/Crane input-hash baseline must recompile all 128/128 crates");
    assert_ne!(
        nix_rlib_digests_v1.get("foundation_0"),
        nix_rlib_digests_v2.get("foundation_0"),
        "1-line private-body edit must produce a genuinely different libfoundation_0.rlib"
    );

    // -----------------------------------------------------------------------
    // Scenario B: Mantle L3 Sound Public-ABI Early-Cutoff (timed end-to-end).
    // Uses the identical 4-worker parallel wave scheduler across all 4 DAG tiers.
    // Includes real rustc compile of foundation_0, real BLAKE3 .rlib hash,
    // real AbiInterfaceDigest extraction, real linear VerifiedAbiCutoffHit
    // witness minting, and real RustCache lookups for all 127 downstream crates.
    // -----------------------------------------------------------------------
    let mantle_start = Instant::now();
    let mut mantle_recompiled = 0_usize;
    let mut mantle_skipped = 0_usize;
    let mut mantle_total_rustc_cpu_ms = 0.0_f64;
    let mut mantle_rlib_digests_v2 = mantle_rlib_digests_v1.clone();
    let mut mantle_abi_digests_v2 = baseline_abi_digests.clone();

    // Wave 0: Recompile edited upstream crate `foundation_0`.
    let foundation_spec = &specs[0];
    let foundation_src_digest_v2 = hash_crate_sources(&foundation_spec.src_dir);
    assert_ne!(
        baseline_source_digests.get("foundation_0").map(String::as_str),
        Some(foundation_src_digest_v2.as_str()),
        "foundation_0 source digest must change after edit"
    );
    let (foundation_artifact_v2, foundation_rustc_ms) = compile_crate_with_rustc(foundation_spec, &mantle_out_dir);
    mantle_recompiled += 1;
    mantle_total_rustc_cpu_ms += foundation_rustc_ms;
    let foundation_rlib_v2_hex = hash_file_blake3_bounded(&foundation_artifact_v2, DEFAULT_MAX_ABI_ARTIFACT_BYTES)
        .expect("hash mantle foundation_0 rlib");
    let core_rlib_changed =
        mantle_rlib_digests_v1.get("foundation_0").map(String::as_str) != Some(foundation_rlib_v2_hex.as_str());
    assert!(core_rlib_changed, "recompiled foundation_0 .rlib must have a new BLAKE3 digest");
    mantle_rlib_digests_v2.insert("foundation_0".to_string(), foundation_rlib_v2_hex);

    // Compute canonical AbiInterfaceDigest & mint linear VerifiedAbiCutoffHit witness.
    let foundation_abi_v2 = compute_crate_public_abi_from_dir(&foundation_spec.src_dir, MAX_ABI_SOURCE_BYTES)
        .expect("compute foundation_0 v2 abi digest");
    let cutoff_witness: VerifiedAbiCutoffHit = verify_crate_dir_abi_cutoff_hit(
        "foundation_0",
        &before_foundation_sources,
        &foundation_spec.src_dir,
        MAX_ABI_SOURCE_BYTES,
    )
    .expect("private-body edit must mint linear VerifiedAbiCutoffHit");
    assert_eq!(cutoff_witness.crate_name(), "foundation_0");
    assert_eq!(cutoff_witness.abi_digest(), &foundation_abi_v2);
    assert_eq!(Some(cutoff_witness.abi_digest()), baseline_abi_digests.get("foundation_0"));
    assert_ne!(cutoff_witness.before_source_blake3_hex(), cutoff_witness.after_source_blake3_hex());
    mantle_abi_digests_v2.insert("foundation_0".to_string(), foundation_abi_v2.clone());

    // Waves 1, 2, 3: Check all 127 downstream crates under identical WAVE_PARALLELISM.
    for wave in &tiers[1..] {
        let wave_outcomes = run_wave_parallel(wave, WAVE_PARALLELISM, |spec| {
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
                "downstream crate {} (tier {}) action_abi_ref must remain identical across private-body edit",
                spec.name, spec.tier
            );
            if let Some(_cached_mapping) =
                cache.lookup_source_abi_action_mapping(&abi_key_v2).expect("lookup mantle abi cache")
            {
                (spec.name.clone(), None, true, 0.0_f64)
            } else {
                let (compiled, rustc_ms) = compile_crate_with_rustc(spec, &mantle_out_dir);
                let rlib_hex =
                    hash_file_blake3_bounded(&compiled, DEFAULT_MAX_ABI_ARTIFACT_BYTES).expect("hash fallback rlib");
                (spec.name.clone(), Some(rlib_hex), false, rustc_ms)
            }
        });

        for (name, maybe_new_rlib, skipped, rustc_ms) in wave_outcomes {
            if skipped {
                mantle_skipped += 1;
            } else {
                mantle_recompiled += 1;
                mantle_total_rustc_cpu_ms += rustc_ms;
                if let Some(rlib_hex) = maybe_new_rlib {
                    mantle_rlib_digests_v2.insert(name, rlib_hex);
                }
            }
        }
    }
    let mantle_wall_ms = mantle_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(mantle_recompiled, 1, "Mantle L3 early-cutoff must compile ONLY 1/128 crate (foundation_0)");
    assert_eq!(
        mantle_skipped, DOWNSTREAM_CRATE_COUNT,
        "Mantle L3 early-cutoff must skip all 127/128 downstream crates"
    );
    assert!(
        nix_wall_ms > mantle_wall_ms,
        "expected Mantle ({mantle_wall_ms:.3}ms) faster than Nix/Crane ({nix_wall_ms:.3}ms)"
    );

    // -----------------------------------------------------------------------
    // Mandatory Soundness Negative Battery (4/4, zero false cutoffs across all 127 crates).
    // -----------------------------------------------------------------------
    let soundness = run_soundness_negative_battery(
        &specs,
        &cache,
        &foundation_v1_source,
        &before_foundation_sources,
        &baseline_abi_digests,
        &mantle_rlib_digests_v1,
        &baseline_source_digests,
        &toolchain,
    );
    assert!(soundness.passed, "mandatory soundness negative battery must pass 4/4");
    assert_eq!(soundness.cases_verified, 4);
    assert_eq!(soundness.cases_total, 4);

    let speedup_factor = nix_wall_ms / mantle_wall_ms.max(0.001);
    let downstream_skipped_pct = (mantle_skipped as f64 / TOTAL_CRATE_COUNT as f64) * 100.0;

    let report = Duel19Report {
        crates_total: TOTAL_CRATE_COUNT,
        tier0_foundation_crates: TIER0_FOUNDATION_COUNT,
        tier1_core_crates: TIER1_CORE_COUNT,
        tier2_domain_crates: TIER2_DOMAIN_COUNT,
        tier3_service_crates: TIER3_SERVICE_COUNT,
        worker_parallelism: WAVE_PARALLELISM,
        nix_recompiled,
        mantle_recompiled,
        downstream_crates_skipped: mantle_skipped,
        downstream_skipped_pct: round3(downstream_skipped_pct),
        nix_wall_ms: round3(nix_wall_ms),
        mantle_wall_ms: round3(mantle_wall_ms),
        nix_total_rustc_cpu_ms: round3(nix_total_rustc_cpu_ms),
        mantle_total_rustc_cpu_ms: round3(mantle_total_rustc_cpu_ms),
        speedup_factor: round3(speedup_factor),
        soundness_negative_passed: soundness.cases_verified,
        soundness_negative_total: soundness.cases_total,
        soundness_all_passed: soundness.passed,
        core_rlib_changed,
        foundation_abi_digest_hex: foundation_abi_v2.as_hex().to_string(),
        cutoff_witness_digest_hex: cutoff_witness.witness_digest_hex().to_string(),
    };

    let json = serde_json::to_string(&report).expect("serialize DUEL_19_JSON");
    println!("\nDUEL_19_JSON:{json}");
}

#[test]
fn soundness_negative_128crate_dag_forces_full_127_downstream_invalidation() {
    let temp = tempfile::tempdir().expect("create duel 19 soundness tempdir");
    let workspace_root = temp.path().join("monorepo_128_soundness");
    let cache_state_dir = temp.path().join("cache_state");

    let foundation_v1_source = foundation_0_source(0x9E37_79B9_7F4A_7C15, false, "u32", 0x5A5A_5A5A);
    let specs = create_128crate_monorepo_dag(&workspace_root, &foundation_v1_source);
    let toolchain = detect_toolchain_digests();
    let cache = create_test_rust_cache(cache_state_dir);

    let before_foundation_sources = collect_crate_rust_sources_bounded(&specs[0].src_dir, MAX_ABI_SOURCE_BYTES)
        .expect("collect before foundation_0");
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

    let soundness = run_soundness_negative_battery(
        &specs,
        &cache,
        &foundation_v1_source,
        &before_foundation_sources,
        &baseline_abi_digests,
        &baseline_rlib_digests,
        &baseline_source_digests,
        &toolchain,
    );
    assert!(soundness.passed);
    assert_eq!(soundness.cases_verified, 4);
    assert_eq!(soundness.cases_total, 4);
}
