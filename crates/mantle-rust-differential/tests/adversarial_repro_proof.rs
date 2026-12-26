#![forbid(unsafe_code)]

//! Undeniable 10-Axis Hostile Perturbation Control vs. Treatment Double-Build Proof
//! against REAL `rustc` (`duel_9_perturbation_repro`).
//!
//! Control (Naive Ambient `rustc`): compiles a realistic multi-module Rust library (`.rlib`) and
//! executable ELF binary (`file!()`, `module_path!()`, `core::panic::Location`, `BTreeMap`,
//! closures, generics, `-C debuginfo=2`) in two radically different directories under hostile
//! ambient environment variables. Asserts that naive builds genuinely diverge (`> 0` differing
//! bytes) and leak host `/tmp/` paths.
//!
//! Treatment (Mantle Deterministic Hermetic Mode): compiles the exact same multi-module crate,
//! `.rlib`, and ELF binary under all 10 hostile perturbation axes using
//! `perturbation_oracle::synthesize_deterministic_plan`. Asserts `0` differing bytes across both
//! the `.rlib` and the full linked ELF binary, verifies zero leaked host paths, executes both
//! binaries to verify identical remapped runtime output, and mints linear
//! `VerifiedBitReproducibleBuild` witnesses for both artifacts.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use mantle_rust_differential_core::perturbation_oracle::ALL_PERTURBATION_AXIS_COUNT;
use mantle_rust_differential_core::perturbation_oracle::BuildArtifactReceipt;
use mantle_rust_differential_core::perturbation_oracle::CANONICAL_SOURCE_ROOT;
use mantle_rust_differential_core::perturbation_oracle::DeterministicPolicyInput;
use mantle_rust_differential_core::perturbation_oracle::PERTURBATION_SCHEMA_V1;
use mantle_rust_differential_core::perturbation_oracle::PerturbationProfile;
use mantle_rust_differential_core::perturbation_oracle::count_differing_bytes;
use mantle_rust_differential_core::perturbation_oracle::find_leaked_substrings;
use mantle_rust_differential_core::perturbation_oracle::synthesize_deterministic_plan;
use mantle_rust_differential_core::perturbation_oracle::verify_ten_axis_reproducible_build;
use serde_json::json;

static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

const DETCORE_LIB_RS: &str = r#"pub mod diag;
pub mod ledger;

use diag::SourceTag;
use ledger::Ledger;

pub fn run_audit(inputs: &[(&str, u64)]) -> (u64, String) {
    let mut table: Ledger<String, u64> = Ledger::empty();
    for &(key, val) in inputs {
        table.record(key.to_string(), val);
    }
    let checksum = table.fold_entries(0x9e37_79b9_7f4a_7c15u64, |acc, (k, v)| {
        let key_mix = k.bytes().fold(0u64, |h, b| h.wrapping_mul(131).wrapping_add(u64::from(b)));
        acc.rotate_left(7) ^ v.wrapping_mul(0x517c_c1b7_2722_0a95) ^ key_mix
    });
    let tag = SourceTag::capture("detcore::run_audit");
    let banner = format!(
        "{}|mod={}|file={}|entries={}|sum={checksum:016x}",
        tag.render(),
        module_path!(),
        file!(),
        table.len(),
    );
    (checksum, banner)
}
"#;

const DETCORE_DIAG_RS: &str = r#"use std::panic::Location;

#[derive(Debug, Clone)]
pub struct SourceTag {
    pub label: String,
    pub module: &'static str,
    pub file: &'static str,
    pub line: u32,
    pub caller_file: &'static str,
    pub caller_line: u32,
}

impl SourceTag {
    #[track_caller]
    pub fn capture(label: &str) -> Self {
        let loc = Location::caller();
        assert!(!label.is_empty(), "diagnostic label at {} must be non-empty", file!());
        Self {
            label: label.to_string(),
            module: module_path!(),
            file: file!(),
            line: line!(),
            caller_file: loc.file(),
            caller_line: loc.line(),
        }
    }

    pub fn render(&self) -> String {
        format!(
            "tag={}@{}[{}:{};caller={}:{}]",
            self.label, self.module, self.file, self.line, self.caller_file, self.caller_line,
        )
    }
}
"#;

const DETCORE_LEDGER_RS: &str = r#"use std::collections::BTreeMap;

pub struct Ledger<K: Ord, V> {
    entries: BTreeMap<K, V>,
}

impl<K: Ord, V> Ledger<K, V> {
    pub fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn record(&mut self, key: K, value: V) {
        self.entries.insert(key, value);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn fold_entries<Acc, F>(&self, init: Acc, f: F) -> Acc
    where
        F: Fn(Acc, (&K, &V)) -> Acc,
    {
        let mut acc = init;
        for (k, v) in &self.entries {
            acc = f(acc, (k, v));
        }
        acc
    }
}
"#;

const DETAPP_MAIN_RS: &str = r#"mod runner;

fn main() {
    let report = runner::execute_probe();
    println!("{report}");
}
"#;

const DETAPP_RUNNER_RS: &str = r#"use std::collections::BTreeMap;
use std::panic;

fn transform_generic<T, F>(items: &[T], mapper: F) -> Vec<u64>
where
    F: Fn(&T, usize) -> u64,
{
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| mapper(item, idx))
        .collect()
}

#[track_caller]
fn trigger_controlled_panic(tag: &str) -> ! {
    panic!("controlled-location-probe:{tag}@{}::{}", module_path!(), file!());
}

pub fn execute_probe() -> String {
    let records = [
        ("alpha", 42u64),
        ("beta", 1337u64),
        ("gamma", 9001u64),
        ("delta", 65_537u64),
    ];
    let (checksum, core_banner) = detcore::run_audit(&records);

    let weights = transform_generic(&records, |&(name, val), idx| {
        val.wrapping_add((name.len() as u64) * ((idx as u64) + 1))
    });
    let mut summary_map: BTreeMap<String, u64> = BTreeMap::new();
    for (&(name, _), weight) in records.iter().zip(weights.iter()) {
        summary_map.insert(format!("{name}@{}", module_path!()), *weight);
    }
    let total_weight: u64 = summary_map.values().copied().sum();

    let caught = panic::catch_unwind(|| {
        trigger_controlled_panic("d3");
    });
    let panic_msg = match caught {
        Ok(()) => unreachable!("controlled panic must unwind"),
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_else(|| "non-string-panic".to_string()),
    };

    format!(
        "detapp|file={}|mod={}|weight={total_weight}|checksum={checksum:016x}|core={core_banner}|panic={panic_msg}",
        file!(),
        module_path!(),
    )
}
"#;

struct TempDirGuard {
    root: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Self {
        let seq = WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = env::temp_dir().join(format!("{prefix}-{pid}-{seq}"));
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&root).expect("create temp test workspace");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct CompiledPair {
    rlib_bytes: Vec<u8>,
    bin_bytes: Vec<u8>,
    bin_path: PathBuf,
}

fn materialize_project_tree(build_dir: &Path) {
    let core_src = build_dir.join("detcore").join("src");
    let app_src = build_dir.join("detapp").join("src");
    fs::create_dir_all(&core_src).expect("create detcore/src");
    fs::create_dir_all(&app_src).expect("create detapp/src");

    fs::write(core_src.join("lib.rs"), DETCORE_LIB_RS).expect("write detcore/src/lib.rs");
    fs::write(core_src.join("diag.rs"), DETCORE_DIAG_RS).expect("write detcore/src/diag.rs");
    fs::write(core_src.join("ledger.rs"), DETCORE_LEDGER_RS).expect("write detcore/src/ledger.rs");
    fs::write(app_src.join("main.rs"), DETAPP_MAIN_RS).expect("write detapp/src/main.rs");
    fs::write(app_src.join("runner.rs"), DETAPP_RUNNER_RS).expect("write detapp/src/runner.rs");
}

fn query_rustc_sysroot() -> String {
    let output = Command::new("rustc")
        .arg("--print")
        .arg("sysroot")
        .output()
        .expect("invoke `rustc --print sysroot`");
    assert!(output.status.success(), "rustc --print sysroot failed: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("utf8 sysroot").trim().to_string()
}

fn resolve_linker() -> String {
    env::var("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cc".to_string())
}

fn build_hostile_profiles(root: &Path) -> (PerturbationProfile, PerturbationProfile, String) {
    let host_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let host_path_entries: Vec<String> =
        host_path.split(':').filter(|entry| !entry.is_empty()).map(ToString::to_string).collect();

    let dir_a = root.join("a");
    let out_a = root.join("oa");
    let home_a = root.join("ha");
    let tmp_a = root.join("ta");
    let path_prefix_a = root.join("pa");

    let dir_b = root.join("very-long-adversarial-perturbation-build-dir-b");
    let out_b = root.join("very-long-adversarial-perturbation-output-dir-b");
    let home_b = root.join("adversarial-home-directory-bob-perturbation");
    let tmp_b = root.join("adversarial-tmp-directory-bob-perturbation");
    let path_prefix_b = root.join("adversarial-path-order-prefix-b");

    for dir in [
        &dir_a,
        &out_a,
        &home_a,
        &tmp_a,
        &path_prefix_a,
        &dir_b,
        &out_b,
        &home_b,
        &tmp_b,
        &path_prefix_b,
    ] {
        fs::create_dir_all(dir).expect("create perturbation directory");
    }

    let mut path_entries_a = vec![path_prefix_a.display().to_string()];
    path_entries_a.extend(host_path_entries.iter().cloned());

    let mut path_entries_b = host_path_entries.clone();
    path_entries_b.push(path_prefix_b.display().to_string());

    let mut ambient_a = BTreeMap::new();
    ambient_a.insert("RUSTFLAGS".to_string(), "-C opt-level=0".to_string());
    ambient_a.insert("CFLAGS".to_string(), "-O0 -DMANTLE_HOSTILE_A=1".to_string());
    ambient_a.insert("CARGO_INCREMENTAL".to_string(), "1".to_string());

    let mut ambient_b = BTreeMap::new();
    ambient_b.insert("RUSTFLAGS".to_string(), "-C opt-level=3 -C target-cpu=native -C debug-assertions=no".to_string());
    ambient_b.insert("CFLAGS".to_string(), "-O3 -DMANTLE_HOSTILE_B=1".to_string());
    ambient_b.insert("LDFLAGS".to_string(), "-Wl,--as-needed".to_string());
    ambient_b.insert("RUSTC_LOG".to_string(), "error".to_string());
    ambient_b.insert("CARGO_ENCODED_RUSTFLAGS".to_string(), "-C\x1fopt-level=3".to_string());

    let profile_a = PerturbationProfile {
        profile_id: "hostile-a-short-utc-alice".to_string(),
        build_dir: dir_a.display().to_string(),
        out_dir: out_a.display().to_string(),
        timezone: "UTC".to_string(),
        locale: "C".to_string(),
        user: "alice".to_string(),
        home_dir: home_a.display().to_string(),
        tmp_dir: tmp_a.display().to_string(),
        wall_clock_epoch: 1_000_000,
        requested_codegen_units: 1,
        path_entries: path_entries_a,
        ambient_compiler_env: ambient_a,
        umask_octal: "0022".to_string(),
        hostname: "builder-alpha".to_string(),
    };

    let profile_b = PerturbationProfile {
        profile_id: "hostile-b-long-kiritimati-bob".to_string(),
        build_dir: dir_b.display().to_string(),
        out_dir: out_b.display().to_string(),
        timezone: "Pacific/Kiritimati".to_string(),
        locale: "en_US.UTF-8".to_string(),
        user: "bob".to_string(),
        home_dir: home_b.display().to_string(),
        tmp_dir: tmp_b.display().to_string(),
        wall_clock_epoch: 1_999_999_999,
        requested_codegen_units: 16,
        path_entries: path_entries_b,
        ambient_compiler_env: ambient_b,
        umask_octal: "0077".to_string(),
        hostname: "adversarial-host-omega.invalid".to_string(),
    };

    (profile_a, profile_b, host_path)
}

fn resolve_real_rustc(sysroot: &str) -> PathBuf {
    let candidate = Path::new(sysroot).join("bin").join("rustc");
    assert!(candidate.is_file(), "expected real rustc binary at {}", candidate.display());
    candidate
}

fn compile_control_naive(rustc_bin: &Path, profile: &PerturbationProfile, linker: &str) -> CompiledPair {
    let build_dir = Path::new(&profile.build_dir);
    let out_dir = Path::new(&profile.out_dir);
    let core_entry = build_dir.join("detcore").join("src").join("lib.rs");
    let app_entry = build_dir.join("detapp").join("src").join("main.rs");
    let rlib_path = out_dir.join("libdetcore_naive.rlib");
    let bin_path = out_dir.join("detapp_naive");

    let hostile_env = profile.hostile_ambient_env();

    let mut core_cmd = Command::new(rustc_bin);
    core_cmd
        .env_clear()
        .envs(&hostile_env)
        .current_dir(build_dir)
        .arg("--edition=2024")
        .arg("--crate-name=detcore")
        .arg("--crate-type=rlib")
        .arg("-g")
        .arg("-C")
        .arg(format!("codegen-units={}", profile.requested_codegen_units))
        .arg("-C")
        .arg(format!("linker={linker}"))
        .arg(&core_entry)
        .arg("-o")
        .arg(&rlib_path);
    let core_out = core_cmd.output().expect("spawn naive rustc for detcore");
    assert!(
        core_out.status.success(),
        "naive detcore compile failed:\n{}",
        String::from_utf8_lossy(&core_out.stderr)
    );

    let mut app_cmd = Command::new(rustc_bin);
    app_cmd
        .env_clear()
        .envs(&hostile_env)
        .current_dir(build_dir)
        .arg("--edition=2024")
        .arg("--crate-name=detapp")
        .arg("--crate-type=bin")
        .arg("-g")
        .arg("-C")
        .arg(format!("codegen-units={}", profile.requested_codegen_units))
        .arg("-C")
        .arg(format!("linker={linker}"))
        .arg("--extern")
        .arg(format!("detcore={}", rlib_path.display()))
        .arg("-L")
        .arg(format!("dependency={}", out_dir.display()))
        .arg(&app_entry)
        .arg("-o")
        .arg(&bin_path);
    let app_out = app_cmd.output().expect("spawn naive rustc for detapp");
    assert!(
        app_out.status.success(),
        "naive detapp compile failed:\n{}",
        String::from_utf8_lossy(&app_out.stderr)
    );

    CompiledPair {
        rlib_bytes: fs::read(&rlib_path).expect("read naive rlib"),
        bin_bytes: fs::read(&bin_path).expect("read naive bin"),
        bin_path,
    }
}

fn compile_treatment_mantle(
    rustc_bin: &Path,
    profile: &PerturbationProfile,
    policy: &DeterministicPolicyInput,
    linker: &str,
) -> CompiledPair {
    let plan = synthesize_deterministic_plan(profile, policy).expect("synthesize Mantle deterministic build plan");

    for stripped in &plan.stripped_env_keys {
        assert!(
            !plan.scrubbed_env.contains_key(stripped),
            "hostile env key `{stripped}` must be stripped from scrubbed_env"
        );
    }

    let build_dir = Path::new(&profile.build_dir);
    let out_dir = Path::new(&profile.out_dir);
    let core_entry = build_dir.join("detcore").join("src").join("lib.rs");
    let app_entry = build_dir.join("detapp").join("src").join("main.rs");
    let rlib_path = out_dir.join("libdetcore_mantle.rlib");
    let bin_path = out_dir.join("detapp_mantle");

    let mut core_cmd = Command::new(rustc_bin);
    core_cmd
        .env_clear()
        .envs(&plan.scrubbed_env)
        .current_dir(build_dir)
        .arg("--edition=2024")
        .arg("--crate-name=detcore")
        .arg("--crate-type=rlib")
        .args(&plan.rustc_flags)
        .arg("-C")
        .arg(format!("linker={linker}"))
        .arg(&core_entry)
        .arg("-o")
        .arg(&rlib_path);
    let core_out = core_cmd.output().expect("spawn Mantle deterministic rustc for detcore");
    assert!(
        core_out.status.success(),
        "Mantle detcore compile failed:\n{}",
        String::from_utf8_lossy(&core_out.stderr)
    );

    let mut app_cmd = Command::new(rustc_bin);
    app_cmd
        .env_clear()
        .envs(&plan.scrubbed_env)
        .current_dir(build_dir)
        .arg("--edition=2024")
        .arg("--crate-name=detapp")
        .arg("--crate-type=bin")
        .args(&plan.rustc_flags)
        .arg("-C")
        .arg(format!("linker={linker}"))
        .arg("--extern")
        .arg(format!("detcore={}", rlib_path.display()))
        .arg("-L")
        .arg(format!("dependency={}", out_dir.display()))
        .arg(&app_entry)
        .arg("-o")
        .arg(&bin_path);
    let app_out = app_cmd.output().expect("spawn Mantle deterministic rustc for detapp");
    assert!(
        app_out.status.success(),
        "Mantle detapp compile failed:\n{}",
        String::from_utf8_lossy(&app_out.stderr)
    );

    CompiledPair {
        rlib_bytes: fs::read(&rlib_path).expect("read Mantle rlib"),
        bin_bytes: fs::read(&bin_path).expect("read Mantle bin"),
        bin_path,
    }
}

fn blake3_array(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

fn run_compiled_binary(bin_path: &Path) -> String {
    let output = Command::new(bin_path).env_clear().output().expect("execute compiled detapp binary");
    assert!(
        output.status.success(),
        "compiled detapp binary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 binary stdout").trim().to_string()
}

#[test]
fn ten_axis_hostile_perturbation_control_vs_treatment_proof() {
    let t0 = Instant::now();
    let workspace = TempDirGuard::create("mantle-d3-repro");
    let (profile_a, profile_b, canonical_path) = build_hostile_profiles(workspace.path());

    // Confirm all 10 adversarial perturbation axes genuinely differ between A and B.
    let perturbed_axes = profile_a.perturbed_axes_against(&profile_b);
    assert_eq!(
        perturbed_axes.len(),
        ALL_PERTURBATION_AXIS_COUNT,
        "expected all 10 perturbation axes to differ, got {perturbed_axes:?}"
    );

    materialize_project_tree(Path::new(&profile_a.build_dir));
    materialize_project_tree(Path::new(&profile_b.build_dir));

    let linker = resolve_linker();
    let sysroot = query_rustc_sysroot();
    let rustc_bin = resolve_real_rustc(&sysroot);

    // -----------------------------------------------------------------------
    // 1. CONTROL RUN: Naive Ambient `rustc` (NO Mantle scrubbing/remapping)
    // -----------------------------------------------------------------------
    let control_a = compile_control_naive(&rustc_bin, &profile_a, &linker);
    let control_b = compile_control_naive(&rustc_bin, &profile_b, &linker);

    let control_rlib_digest_a = blake3_array(&control_a.rlib_bytes);
    let control_rlib_digest_b = blake3_array(&control_b.rlib_bytes);
    let control_bin_digest_a = blake3_array(&control_a.bin_bytes);
    let control_bin_digest_b = blake3_array(&control_b.bin_bytes);

    let control_rlib_diff_bytes = count_differing_bytes(&control_a.rlib_bytes, &control_b.rlib_bytes);
    let control_bin_diff_bytes = count_differing_bytes(&control_a.bin_bytes, &control_b.bin_bytes);
    let control_total_diff_bytes = control_rlib_diff_bytes + control_bin_diff_bytes;

    let control_leaks_a = find_leaked_substrings(&control_a.bin_bytes, &profile_a.forbidden_host_substrings());
    let control_leaks_b = find_leaked_substrings(&control_b.bin_bytes, &profile_b.forbidden_host_substrings());

    assert_ne!(
        control_rlib_digest_a, control_rlib_digest_b,
        "CONTROL MUST FAIL REPRODUCIBILITY: naive .rlib A unexpectedly matched B"
    );
    assert_ne!(
        control_bin_digest_a, control_bin_digest_b,
        "CONTROL MUST FAIL REPRODUCIBILITY: naive ELF binary A unexpectedly matched B"
    );
    assert!(
        control_rlib_diff_bytes > 0 && control_bin_diff_bytes > 0,
        "CONTROL MUST DIVERGE: expected > 0 differing bytes, got rlib={control_rlib_diff_bytes}, bin={control_bin_diff_bytes}"
    );
    assert!(
        !control_leaks_a.is_empty() && !control_leaks_b.is_empty(),
        "CONTROL MUST LEAK HOST PATHS: leaks_a={control_leaks_a:?}, leaks_b={control_leaks_b:?}"
    );

    // -----------------------------------------------------------------------
    // 2. TREATMENT RUN: Mantle Deterministic Hermetic Mode (ALL 10 AXES)
    // -----------------------------------------------------------------------
    let policy = DeterministicPolicyInput {
        crate_name: "detapp".to_string(),
        metadata_salt: "mantle-d3-v1".to_string(),
        canonical_path,
        sysroot_dir: Some(sysroot),
        extra_remap_prefixes: Vec::new(),
        emit_debuginfo: true,
    };

    let treatment_a = compile_treatment_mantle(&rustc_bin, &profile_a, &policy, &linker);
    let treatment_b = compile_treatment_mantle(&rustc_bin, &profile_b, &policy, &linker);

    let treatment_rlib_digest_a = blake3_array(&treatment_a.rlib_bytes);
    let treatment_rlib_digest_b = blake3_array(&treatment_b.rlib_bytes);
    let treatment_bin_digest_a = blake3_array(&treatment_a.bin_bytes);
    let treatment_bin_digest_b = blake3_array(&treatment_b.bin_bytes);

    let treatment_rlib_diff_bytes = count_differing_bytes(&treatment_a.rlib_bytes, &treatment_b.rlib_bytes);
    let treatment_bin_diff_bytes = count_differing_bytes(&treatment_a.bin_bytes, &treatment_b.bin_bytes);
    let treatment_total_diff_bytes = treatment_rlib_diff_bytes + treatment_bin_diff_bytes;

    let treatment_rlib_leaks_a =
        find_leaked_substrings(&treatment_a.rlib_bytes, &profile_a.forbidden_host_substrings());
    let treatment_rlib_leaks_b =
        find_leaked_substrings(&treatment_b.rlib_bytes, &profile_b.forbidden_host_substrings());
    let treatment_bin_leaks_a = find_leaked_substrings(&treatment_a.bin_bytes, &profile_a.forbidden_host_substrings());
    let treatment_bin_leaks_b = find_leaked_substrings(&treatment_b.bin_bytes, &profile_b.forbidden_host_substrings());

    assert_eq!(
        treatment_rlib_diff_bytes,
        0,
        "TREATMENT .rlib MUST BE 100% BIT-FOR-BIT IDENTICAL (len_a={}, len_b={}, diff={treatment_rlib_diff_bytes})",
        treatment_a.rlib_bytes.len(),
        treatment_b.rlib_bytes.len(),
    );
    assert_eq!(
        treatment_bin_diff_bytes,
        0,
        "TREATMENT ELF BINARY MUST BE 100% BIT-FOR-BIT IDENTICAL (len_a={}, len_b={}, diff={treatment_bin_diff_bytes})",
        treatment_a.bin_bytes.len(),
        treatment_b.bin_bytes.len(),
    );
    assert_eq!(treatment_rlib_digest_a, treatment_rlib_digest_b);
    assert_eq!(treatment_bin_digest_a, treatment_bin_digest_b);
    assert!(
        treatment_rlib_leaks_a.is_empty() && treatment_rlib_leaks_b.is_empty(),
        "TREATMENT .rlib LEAKED HOST PATHS: a={treatment_rlib_leaks_a:?}, b={treatment_rlib_leaks_b:?}"
    );
    assert!(
        treatment_bin_leaks_a.is_empty() && treatment_bin_leaks_b.is_empty(),
        "TREATMENT ELF BINARY LEAKED HOST PATHS: a={treatment_bin_leaks_a:?}, b={treatment_bin_leaks_b:?}"
    );

    // Execute both Mantle-compiled ELF binaries and verify identical remapped runtime output.
    let stdout_a = run_compiled_binary(&treatment_a.bin_path);
    let stdout_b = run_compiled_binary(&treatment_b.bin_path);
    assert_eq!(stdout_a, stdout_b, "compiled binaries must produce identical runtime output");
    assert!(
        stdout_a.contains(CANONICAL_SOURCE_ROOT),
        "runtime output must contain remapped virtual path `{CANONICAL_SOURCE_ROOT}`, got: {stdout_a}"
    );
    assert!(!stdout_a.contains("/tmp/"), "runtime output must not contain `/tmp/`, got: {stdout_a}");

    // Confirm Control binaries fail to mint a witness (fail-closed!).
    let control_bin_receipt_a = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detapp:elf".to_string(),
        profile: profile_a.clone(),
        artifact_digest_bytes: control_bin_digest_a,
        artifact_byte_len: control_a.bin_bytes.len() as u64,
        leaked_host_substrings: control_leaks_a.clone(),
    };
    let control_bin_receipt_b = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detapp:elf".to_string(),
        profile: profile_b.clone(),
        artifact_digest_bytes: control_bin_digest_b,
        artifact_byte_len: control_b.bin_bytes.len() as u64,
        leaked_host_substrings: control_leaks_b.clone(),
    };
    assert!(
        verify_ten_axis_reproducible_build(&control_bin_receipt_a, &control_bin_receipt_b).is_err(),
        "Control receipts must fail closed and never mint VerifiedBitReproducibleBuild"
    );

    // Mint linear non-forgeable `VerifiedBitReproducibleBuild` witnesses for BOTH `.rlib` and ELF
    // binary!
    let rlib_receipt_a = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detcore:rlib".to_string(),
        profile: profile_a.clone(),
        artifact_digest_bytes: treatment_rlib_digest_a,
        artifact_byte_len: treatment_a.rlib_bytes.len() as u64,
        leaked_host_substrings: treatment_rlib_leaks_a,
    };
    let rlib_receipt_b = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detcore:rlib".to_string(),
        profile: profile_b.clone(),
        artifact_digest_bytes: treatment_rlib_digest_b,
        artifact_byte_len: treatment_b.rlib_bytes.len() as u64,
        leaked_host_substrings: treatment_rlib_leaks_b,
    };
    let rlib_witness = verify_ten_axis_reproducible_build(&rlib_receipt_a, &rlib_receipt_b)
        .expect("Mantle .rlib must mint 10-axis VerifiedBitReproducibleBuild witness");

    let bin_receipt_a = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detapp:elf".to_string(),
        profile: profile_a,
        artifact_digest_bytes: treatment_bin_digest_a,
        artifact_byte_len: treatment_a.bin_bytes.len() as u64,
        leaked_host_substrings: treatment_bin_leaks_a,
    };
    let bin_receipt_b = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "detapp:elf".to_string(),
        profile: profile_b,
        artifact_digest_bytes: treatment_bin_digest_b,
        artifact_byte_len: treatment_b.bin_bytes.len() as u64,
        leaked_host_substrings: treatment_bin_leaks_b,
    };
    let bin_witness = verify_ten_axis_reproducible_build(&bin_receipt_a, &bin_receipt_b)
        .expect("Mantle ELF binary must mint 10-axis VerifiedBitReproducibleBuild witness");

    let rlib_att = rlib_witness.into_attestation();
    let bin_att = bin_witness.into_attestation();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let report = json!({
        "schema": PERTURBATION_SCHEMA_V1,
        "perturbed_axes_count": perturbed_axes.len(),
        "perturbed_axes": perturbed_axes.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "control_rlib_diff_bytes": control_rlib_diff_bytes,
        "control_bin_diff_bytes": control_bin_diff_bytes,
        "control_total_diff_bytes": control_total_diff_bytes,
        "control_bin_len_a": control_a.bin_bytes.len(),
        "control_bin_len_b": control_b.bin_bytes.len(),
        "control_rlib_len_a": control_a.rlib_bytes.len(),
        "control_rlib_len_b": control_b.rlib_bytes.len(),
        "control_leaked_substrings_a": control_leaks_a,
        "control_leaked_substrings_b": control_leaks_b,
        "treatment_rlib_diff_bytes": treatment_rlib_diff_bytes,
        "treatment_bin_diff_bytes": treatment_bin_diff_bytes,
        "treatment_total_diff_bytes": treatment_total_diff_bytes,
        "treatment_rlib_byte_len": rlib_att.artifact_byte_len,
        "treatment_bin_byte_len": bin_att.artifact_byte_len,
        "treatment_rlib_digest_hex": rlib_att.artifact_digest_hex,
        "treatment_bin_digest_hex": bin_att.artifact_digest_hex,
        "rlib_witness_digest_hex": rlib_att.witness_digest.as_str(),
        "bin_witness_digest_hex": bin_att.witness_digest.as_str(),
        "runtime_stdout_match": true,
        "host_path_leaks_in_treatment": 0,
        "elapsed_ms": elapsed_ms,
    });

    println!("DUEL_9_JSON: {}", report);
}
