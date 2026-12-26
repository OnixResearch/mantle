#![forbid(unsafe_code)]

//! Frontier Leap F3: Real Self-Hosting & Diverse Double-Compiling (DDC) Proof
//! on the REAL Mantle Production Crate `mantle-bench` (`duel_15_selfhost_ddc`).
//!
//! Compiles the real production `mantle-bench` binary (including real `serde`,
//! `serde_derive` proc-macro, `serde_json`, `syn`, `quote`, `proc-macro2`,
//! `libc`, and Mantle's own `vs_nix_report.rs` + `determinism_report.rs`)
//! twice from scratch across TWO radically different, hostilely perturbed
//! workspace paths, target directories, and 10-axis environments synthesized
//! through `mantle_rust_differential_core::perturbation_oracle`.
//!
//! Verifies:
//! 1. Both Stage 1 and Stage 2 produce real compiled ELF binaries (`> 200_000` bytes, identical
//!    lengths).
//! 2. `count_differing_bytes == 0` and identical 32-byte BLAKE3 digests.
//! 3. `0` host-path leaks (`/home/...`, `/tmp/mantle-selfhost`, target dirs, source dirs,
//!    `CARGO_HOME`, `RUSTC_SYSROOT`, hostile usernames/hostnames).
//! 4. DDC behavioral & output bit-identity: executing both Stage 1 and Stage 2 binaries on
//!    `prove-report` and `determinism-report` over real `proofs/results` emits 100% bit-for-bit
//!    identical JSON bundles, Markdown scoreboards, and SHA-256 content fingerprints.
//! 5. Mints the linear, non-forgeable `VerifiedBitReproducibleBuild` witness across all 10
//!    adversarial perturbation axes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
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
use mantle_rust_differential_core::perturbation_oracle::DeterministicPolicyInput;
use mantle_rust_differential_core::perturbation_oracle::PERTURBATION_SCHEMA_V1;
use mantle_rust_differential_core::perturbation_oracle::PerturbationProfile;
use mantle_rust_differential_core::perturbation_oracle::count_differing_bytes;
use mantle_rust_differential_core::perturbation_oracle::find_leaked_substrings;
use mantle_rust_differential_core::perturbation_oracle::synthesize_deterministic_plan;
use mantle_rust_differential_core::perturbation_oracle::verify_ten_axis_reproducible_build;
use serde_json::Value;
use serde_json::json;

static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

const MIN_REAL_BINARY_BYTES: usize = 200_000;
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const CANONICAL_CARGO_HOME: &str = "/mantle/cargo-home";
const CANONICAL_HOST_HOME: &str = "/mantle/host-home";
const CANONICAL_REPO_ROOT: &str = "/mantle/repo";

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
        fs::create_dir_all(&root).expect("create temp selfhost workspace");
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

struct ToolchainContext {
    repo_root: PathBuf,
    sysroot: String,
    rustc_bin: PathBuf,
    cargo_bin: PathBuf,
    cargo_home: PathBuf,
    host_home: Option<String>,
    linker: String,
}

struct CompiledStage {
    bin_path: PathBuf,
    bytes: Vec<u8>,
    digest: [u8; 32],
    offline: bool,
    build_ms: f64,
}

struct DdcReportOutputs {
    stdout: Vec<u8>,
    json_bytes: Vec<u8>,
    md_bytes: Vec<u8>,
    fingerprint: String,
}

fn resolve_repo_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("resolve workspace root from CARGO_MANIFEST_DIR")
        .to_path_buf();
    assert!(
        repo_root.join("crates").join("mantle-bench").join("Cargo.toml").is_file(),
        "expected real production crate at {}/crates/mantle-bench/Cargo.toml",
        repo_root.display()
    );
    assert!(
        repo_root.join("Cargo.lock").is_file(),
        "expected real Cargo.lock at {}/Cargo.lock",
        repo_root.display()
    );
    assert!(
        repo_root.join("proofs").join("results").is_dir(),
        "expected real proofs/results at {}/proofs/results",
        repo_root.display()
    );
    repo_root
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

fn resolve_toolchain_context() -> ToolchainContext {
    let repo_root = resolve_repo_root();
    let sysroot = query_rustc_sysroot();
    let sysroot_bin = Path::new(&sysroot).join("bin");

    let rustc_bin = sysroot_bin.join("rustc");
    assert!(rustc_bin.is_file(), "expected real rustc binary at {}", rustc_bin.display());

    let cargo_candidate = sysroot_bin.join("cargo");
    let cargo_bin = if cargo_candidate.is_file() {
        cargo_candidate
    } else {
        PathBuf::from("cargo")
    };

    let host_home = env::var("HOME").ok().filter(|s| !s.is_empty());
    let cargo_home = env::var("CARGO_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| {
        let home = host_home
            .as_deref()
            .expect("either CARGO_HOME or HOME must be set to locate offline Cargo registry cache");
        PathBuf::from(home).join(".cargo")
    });
    assert!(cargo_home.is_dir(), "expected warm CARGO_HOME directory at {}", cargo_home.display());

    let linker = env::var("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "cc".to_string());

    ToolchainContext {
        repo_root,
        sysroot,
        rustc_bin,
        cargo_bin,
        cargo_home,
        host_home,
        linker,
    }
}

fn extract_workspace_package_section(root_cargo_toml: &str) -> String {
    let mut in_section = false;
    let mut lines = Vec::new();
    for line in root_cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed == "[workspace.package]" {
            in_section = true;
            lines.push(line);
            continue;
        }
        if in_section {
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                break;
            }
            lines.push(line);
        }
    }
    assert!(!lines.is_empty(), "failed to extract [workspace.package] from root Cargo.toml");
    lines.join("\n")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create destination directory");
    let mut entries: Vec<PathBuf> = fs::read_dir(src)
        .expect("read source directory")
        .map(|entry| entry.expect("read directory entry").path())
        .collect();
    entries.sort();

    for entry in entries {
        let name = entry.file_name().expect("entry file name");
        let target = dst.join(name);
        if entry.is_dir() {
            copy_dir_recursive(&entry, &target);
        } else if entry.is_file() {
            fs::copy(&entry, &target).expect("copy production crate source file");
        }
    }
}

fn materialize_mantle_bench_workspace(repo_root: &Path, dst_workspace: &Path) {
    let dst_crate = dst_workspace.join("crates").join("mantle-bench");
    copy_dir_recursive(&repo_root.join("crates").join("mantle-bench"), &dst_crate);

    let root_cargo_toml = fs::read_to_string(repo_root.join("Cargo.toml")).expect("read root Cargo.toml");
    let ws_package = extract_workspace_package_section(&root_cargo_toml);
    let stage_manifest =
        format!("[workspace]\nresolver = \"2\"\nmembers = [\"crates/mantle-bench\"]\n\n{ws_package}\n");
    fs::write(dst_workspace.join("Cargo.toml"), stage_manifest).expect("write stage workspace Cargo.toml");
    fs::copy(repo_root.join("Cargo.lock"), dst_workspace.join("Cargo.lock")).expect("copy real workspace Cargo.lock");

    // Verify key production source files were copied verbatim.
    for rel in [
        "Cargo.toml",
        "src/main.rs",
        "src/vs_nix_report.rs",
        "src/determinism_report.rs",
    ] {
        let orig =
            fs::read(repo_root.join("crates").join("mantle-bench").join(rel)).expect("read original mantle-bench file");
        let copied = fs::read(dst_crate.join(rel)).expect("read copied mantle-bench file");
        assert_eq!(orig, copied, "staged mantle-bench/{rel} must match repo verbatim");
    }
}

fn build_hostile_selfhost_profiles(root: &Path) -> (PerturbationProfile, PerturbationProfile, String) {
    let host_path = env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let host_path_entries: Vec<String> =
        host_path.split(':').filter(|entry| !entry.is_empty()).map(ToString::to_string).collect();

    // Stage 1: short paths, UTC, C locale, stage1 user, epoch 0.
    let src_s1 = root.join("s1");
    let tgt_s1 = root.join("t1");
    let home_s1 = root.join("h1");
    let tmp_s1 = root.join("tmp1");
    let path_prefix_s1 = root.join("p1");

    // Stage 2: deeply nested long adversarial paths, hostile TZ/locale/user/hostname/epoch/noise.
    let src_s2 = root
        .join("mantle-selfhost-adversarial-perturbation-stage2-src-dir-2026")
        .join("deep")
        .join("nested");
    let tgt_s2 = root.join("mantle-selfhost-adversarial-perturbation-stage2-build-dir-2026");
    let home_s2 = root.join("mantle-selfhost-adversarial-home-stage2-hostile");
    let tmp_s2 = root.join("mantle-selfhost-adversarial-tmp-stage2-hostile");
    let path_prefix_s2 = root.join("mantle-selfhost-adversarial-path-order-stage2");

    for dir in [
        &src_s1,
        &tgt_s1,
        &home_s1,
        &tmp_s1,
        &path_prefix_s1,
        &src_s2,
        &tgt_s2,
        &home_s2,
        &tmp_s2,
        &path_prefix_s2,
    ] {
        fs::create_dir_all(dir).expect("create selfhost perturbation directory");
    }

    let mut path_entries_s1 = vec![path_prefix_s1.display().to_string()];
    path_entries_s1.extend(host_path_entries.iter().cloned());

    let mut path_entries_s2 = host_path_entries;
    path_entries_s2.push(path_prefix_s2.display().to_string());

    let mut ambient_s1 = BTreeMap::new();
    ambient_s1.insert("RUSTFLAGS".to_string(), "-C opt-level=0".to_string());
    ambient_s1.insert("CFLAGS".to_string(), "-O0 -DMANTLE_STAGE1_NOISE=1".to_string());
    ambient_s1.insert("CXXFLAGS".to_string(), "-O0".to_string());
    ambient_s1.insert("CARGO_INCREMENTAL".to_string(), "1".to_string());

    let mut ambient_s2 = BTreeMap::new();
    ambient_s2
        .insert("RUSTFLAGS".to_string(), "-C opt-level=0 -C target-cpu=native -C debug-assertions=yes".to_string());
    ambient_s2.insert("CFLAGS".to_string(), "-O3 -DMANTLE_STAGE2_HOSTILE=1".to_string());
    ambient_s2.insert("CXXFLAGS".to_string(), "-O3 -fno-omit-frame-pointer".to_string());
    ambient_s2.insert("LDFLAGS".to_string(), "-Wl,--as-needed".to_string());
    ambient_s2.insert("RUSTC_LOG".to_string(), "error".to_string());
    ambient_s2.insert("CARGO_ENCODED_RUSTFLAGS".to_string(), "-C\x1fopt-level=0".to_string());
    ambient_s2.insert("CARGO_INCREMENTAL".to_string(), "1".to_string());

    let profile_s1 = PerturbationProfile {
        profile_id: "selfhost-stage1-short-utc".to_string(),
        build_dir: src_s1.display().to_string(),
        out_dir: tgt_s1.display().to_string(),
        timezone: "UTC".to_string(),
        locale: "C".to_string(),
        user: "stage1".to_string(),
        home_dir: home_s1.display().to_string(),
        tmp_dir: tmp_s1.display().to_string(),
        wall_clock_epoch: 0,
        requested_codegen_units: 1,
        path_entries: path_entries_s1,
        ambient_compiler_env: ambient_s1,
        umask_octal: "0022".to_string(),
        hostname: "stage1-builder".to_string(),
    };

    let profile_s2 = PerturbationProfile {
        profile_id: "selfhost-stage2-adversarial-kiritimati".to_string(),
        build_dir: src_s2.display().to_string(),
        out_dir: tgt_s2.display().to_string(),
        timezone: "Pacific/Kiritimati".to_string(),
        locale: "en_US.UTF-8".to_string(),
        user: "stage2_hostile".to_string(),
        home_dir: home_s2.display().to_string(),
        tmp_dir: tmp_s2.display().to_string(),
        wall_clock_epoch: 1_999_999_999,
        requested_codegen_units: 16,
        path_entries: path_entries_s2,
        ambient_compiler_env: ambient_s2,
        umask_octal: "0077".to_string(),
        hostname: "different-host".to_string(),
    };

    (profile_s1, profile_s2, host_path)
}

fn build_cargo_encoded_rustflags(plan_rustc_flags: &[String], linker: &str) -> String {
    let mut flags = Vec::with_capacity(plan_rustc_flags.len() + 4);
    let mut idx = 0;
    while idx < plan_rustc_flags.len() {
        let arg = &plan_rustc_flags[idx];
        // Cargo manages per-crate `-C metadata` and `-C extra-filename` across the dependency
        // graph (serde, serde_derive, syn, quote, proc-macro2, libc, mantle-bench); applying a
        // single crate's salt globally via CARGO_ENCODED_RUSTFLAGS would collide across crates.
        if arg == "-C"
            && idx + 1 < plan_rustc_flags.len()
            && (plan_rustc_flags[idx + 1].starts_with("metadata=")
                || plan_rustc_flags[idx + 1].starts_with("extra-filename="))
        {
            idx += 2;
            continue;
        }
        flags.push(arg.clone());
        idx += 1;
    }

    flags.push("-C".to_string());
    flags.push("link-arg=-Wl,--build-id=none".to_string());
    flags.push("-C".to_string());
    flags.push(format!("linker={linker}"));

    flags.join("\x1f")
}

fn run_cargo_build_mantle_bench(
    ctx: &ToolchainContext,
    profile: &PerturbationProfile,
    scrubbed_env: &BTreeMap<String, String>,
    encoded_rustflags: &str,
    offline: bool,
) -> std::process::Output {
    let mut cmd = Command::new(&ctx.cargo_bin);
    cmd.env_clear()
        .envs(scrubbed_env)
        .env("CARGO_HOME", &ctx.cargo_home)
        .env("RUSTC", &ctx.rustc_bin)
        // Neutralize any host `~/.cargo/config.toml` rustc-wrapper or target-dir so both stages
        // genuinely compile from scratch in complete isolation.
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .env("CARGO_TARGET_DIR", &profile.out_dir)
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_ENCODED_RUSTFLAGS", encoded_rustflags)
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", &ctx.linker)
        .current_dir(&profile.build_dir)
        .arg("build");
    if offline {
        cmd.arg("--offline");
    }
    cmd.arg("--release").arg("-p").arg("mantle-bench");
    cmd.output().expect("spawn cargo build --release -p mantle-bench")
}

fn compile_mantle_bench_stage(
    ctx: &ToolchainContext,
    profile: &PerturbationProfile,
    policy: &DeterministicPolicyInput,
) -> CompiledStage {
    let plan =
        synthesize_deterministic_plan(profile, policy).expect("synthesize Mantle deterministic plan for mantle-bench");

    for stripped in &plan.stripped_env_keys {
        assert!(
            !plan.scrubbed_env.contains_key(stripped),
            "hostile env key `{stripped}` must be stripped from scrubbed_env"
        );
    }
    assert_eq!(
        plan.scrubbed_env.get("SOURCE_DATE_EPOCH").map(String::as_str),
        Some("0"),
        "Mantle deterministic plan must pin SOURCE_DATE_EPOCH=0"
    );
    assert_eq!(
        plan.scrubbed_env.get("TZ").map(String::as_str),
        Some("UTC"),
        "Mantle deterministic plan must pin TZ=UTC"
    );
    assert_eq!(
        plan.scrubbed_env.get("LC_ALL").map(String::as_str),
        Some("C"),
        "Mantle deterministic plan must pin LC_ALL=C"
    );

    let encoded_rustflags = build_cargo_encoded_rustflags(&plan.rustc_flags, &ctx.linker);

    let t0 = Instant::now();
    let mut offline = true;
    let mut output = run_cargo_build_mantle_bench(ctx, profile, &plan.scrubbed_env, &encoded_rustflags, true);
    if !output.status.success() {
        offline = false;
        output = run_cargo_build_mantle_bench(ctx, profile, &plan.scrubbed_env, &encoded_rustflags, false);
    }
    let build_ms = t0.elapsed().as_secs_f64() * 1000.0;

    assert!(
        output.status.success(),
        "cargo build --release -p mantle-bench failed for `{}`:\nSTDOUT:\n{}\nSTDERR:\n{}",
        profile.profile_id,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let bin_path = Path::new(&profile.out_dir).join("release").join("mantle-bench");
    assert!(bin_path.is_file(), "expected compiled production binary at {}", bin_path.display());
    let bytes = fs::read(&bin_path).expect("read compiled mantle-bench binary");
    assert!(
        bytes.len() > MIN_REAL_BINARY_BYTES,
        "compiled mantle-bench binary too small ({} bytes <= {MIN_REAL_BINARY_BYTES})",
        bytes.len()
    );
    assert!(
        bytes.starts_with(&ELF_MAGIC),
        "compiled mantle-bench binary at {} must be a real ELF executable",
        bin_path.display()
    );

    let digest = *blake3::hash(&bytes).as_bytes();

    CompiledStage {
        bin_path,
        bytes,
        digest,
        offline,
        build_ms,
    }
}

fn collect_forbidden_host_needles(
    ctx: &ToolchainContext,
    profile_a: &PerturbationProfile,
    profile_b: &PerturbationProfile,
) -> Vec<String> {
    let mut needles = BTreeSet::new();
    for needle in profile_a.forbidden_host_substrings().into_iter().chain(profile_b.forbidden_host_substrings()) {
        needles.insert(needle);
    }
    if let Some(home) = &ctx.host_home {
        needles.insert(home.clone());
    }
    needles.insert(ctx.cargo_home.display().to_string());
    needles.insert(ctx.sysroot.clone());
    needles.insert(ctx.repo_root.display().to_string());
    needles.insert("/tmp/mantle-selfhost".to_string());
    needles.insert("stage2_hostile".to_string());
    needles.insert("different-host".to_string());
    needles.into_iter().filter(|s| !s.is_empty()).collect()
}

fn execute_ddc_report(
    bin_path: &Path,
    subcommand: &str,
    input_dir: &Path,
    out_json: &Path,
    out_md: &Path,
    expected_schema: &str,
) -> DdcReportOutputs {
    let output = Command::new(bin_path)
        .env_clear()
        .arg(subcommand)
        .arg("--input-dir")
        .arg(input_dir)
        .arg("--out-json")
        .arg(out_json)
        .arg("--out-md")
        .arg(out_md)
        .output()
        .expect("execute compiled mantle-bench binary");

    assert!(
        output.status.success(),
        "mantle-bench {subcommand} failed for {}:\nSTDOUT:\n{}\nSTDERR:\n{}",
        bin_path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json_bytes = fs::read(out_json).expect("read DDC report JSON bundle");
    let md_bytes = fs::read(out_md).expect("read DDC report Markdown scoreboard");
    assert!(!json_bytes.is_empty(), "{subcommand} JSON bundle must be non-empty");
    assert!(!md_bytes.is_empty(), "{subcommand} Markdown scoreboard must be non-empty");
    assert!(!output.stdout.is_empty(), "{subcommand} stdout must be non-empty");

    let parsed: Value = serde_json::from_slice(&json_bytes).expect("parse DDC report JSON bundle");
    assert_eq!(
        parsed.get("schema").and_then(Value::as_str),
        Some(expected_schema),
        "unexpected schema in {subcommand} output"
    );
    assert_eq!(
        parsed.get("verdict").and_then(Value::as_str),
        Some("PASS"),
        "expected PASS verdict in {subcommand} output"
    );
    assert_eq!(
        parsed.get("passed").and_then(Value::as_bool),
        Some(true),
        "expected passed=true in {subcommand} output"
    );

    let fingerprint = parsed
        .get("content_fingerprint")
        .and_then(Value::as_str)
        .expect("expected content_fingerprint string in report bundle")
        .to_string();
    assert!(
        fingerprint.starts_with("sha256:") && fingerprint.len() == "sha256:".len() + 64,
        "unexpected SHA-256 fingerprint format: {fingerprint}"
    );

    DdcReportOutputs {
        stdout: output.stdout,
        json_bytes,
        md_bytes,
        fingerprint,
    }
}

#[test]
fn selfhost_ddc_mantle_bench_bit_identical_proof() {
    let t0 = Instant::now();
    let ctx = resolve_toolchain_context();
    let workspace = TempDirGuard::create("mantle-selfhost-ddc");
    let (profile_s1, profile_s2, canonical_path) = build_hostile_selfhost_profiles(workspace.path());

    // Confirm all 10 adversarial perturbation axes genuinely differ between Stage 1 and Stage 2.
    let perturbed_axes = profile_s1.perturbed_axes_against(&profile_s2);
    assert_eq!(
        perturbed_axes.len(),
        ALL_PERTURBATION_AXIS_COUNT,
        "expected all 10 perturbation axes to differ, got {perturbed_axes:?}"
    );

    // Stage the real production `mantle-bench` crate + real `Cargo.lock` into two radically
    // different source directory depths.
    materialize_mantle_bench_workspace(&ctx.repo_root, Path::new(&profile_s1.build_dir));
    materialize_mantle_bench_workspace(&ctx.repo_root, Path::new(&profile_s2.build_dir));

    let mut extra_remap_prefixes = vec![
        (ctx.cargo_home.display().to_string(), CANONICAL_CARGO_HOME.to_string()),
        (ctx.repo_root.display().to_string(), CANONICAL_REPO_ROOT.to_string()),
    ];
    if let Some(home) = &ctx.host_home {
        extra_remap_prefixes.push((home.clone(), CANONICAL_HOST_HOME.to_string()));
    }

    let policy = DeterministicPolicyInput {
        crate_name: "mantle-bench".to_string(),
        metadata_salt: "mantle-f3-selfhost-ddc-v1".to_string(),
        canonical_path,
        sysroot_dir: Some(ctx.sysroot.clone()),
        extra_remap_prefixes,
        emit_debuginfo: false,
    };

    // -------------------------------------------------------------------------
    // 1. REAL PRODUCTION DOUBLE-BUILD (Stage 1 short vs Stage 2 hostile long)
    // -------------------------------------------------------------------------
    let stage1 = compile_mantle_bench_stage(&ctx, &profile_s1, &policy);
    let stage2 = compile_mantle_bench_stage(&ctx, &profile_s2, &policy);

    // -------------------------------------------------------------------------
    // 2. BIT-FOR-BIT IDENTITY & ZERO HOST-PATH LEAKS
    // -------------------------------------------------------------------------
    assert_eq!(
        stage1.bytes.len(),
        stage2.bytes.len(),
        "Stage 1 and Stage 2 production binaries must have identical byte lengths ({} != {})",
        stage1.bytes.len(),
        stage2.bytes.len()
    );
    assert!(
        stage1.bytes.len() > MIN_REAL_BINARY_BYTES,
        "compiled production binary must exceed {MIN_REAL_BINARY_BYTES} bytes, got {}",
        stage1.bytes.len()
    );

    let differing_bytes = count_differing_bytes(&stage1.bytes, &stage2.bytes);
    assert_eq!(
        differing_bytes,
        0,
        "Stage 1 and Stage 2 production `mantle-bench` ELF binaries MUST have 0 differing bytes (got {differing_bytes}, len={})",
        stage1.bytes.len()
    );
    assert_eq!(stage1.digest, stage2.digest, "Stage 1 and Stage 2 BLAKE3 digests MUST match");

    let forbidden_needles = collect_forbidden_host_needles(&ctx, &profile_s1, &profile_s2);
    let leaks_stage1 = find_leaked_substrings(&stage1.bytes, &forbidden_needles);
    let leaks_stage2 = find_leaked_substrings(&stage2.bytes, &forbidden_needles);
    assert!(
        leaks_stage1.is_empty() && leaks_stage2.is_empty(),
        "compiled production `mantle-bench` leaked host paths: stage1={leaks_stage1:?}, stage2={leaks_stage2:?}"
    );

    // -------------------------------------------------------------------------
    // 3. DDC BEHAVIORAL & OUTPUT BIT-IDENTITY CHECK ON REAL `proofs/results`
    // -------------------------------------------------------------------------
    let results_dir = ctx.repo_root.join("proofs").join("results");
    let ddc_out_dir = workspace.path().join("ddc-outputs");
    fs::create_dir_all(&ddc_out_dir).expect("create ddc output dir");

    let prove_s1 = execute_ddc_report(
        &stage1.bin_path,
        "prove-report",
        &results_dir,
        &ddc_out_dir.join("stage1-prove-bundle.json"),
        &ddc_out_dir.join("stage1-prove-scoreboard.md"),
        "mantle.vs-nix-proof-bundle.v1",
    );
    let prove_s2 = execute_ddc_report(
        &stage2.bin_path,
        "prove-report",
        &results_dir,
        &ddc_out_dir.join("stage2-prove-bundle.json"),
        &ddc_out_dir.join("stage2-prove-scoreboard.md"),
        "mantle.vs-nix-proof-bundle.v1",
    );
    assert_eq!(
        prove_s1.json_bytes, prove_s2.json_bytes,
        "Stage 1 and Stage 2 `prove-report` JSON bundles must be bit-for-bit identical"
    );
    assert_eq!(
        prove_s1.md_bytes, prove_s2.md_bytes,
        "Stage 1 and Stage 2 `prove-report` Markdown scoreboards must be bit-for-bit identical"
    );
    assert_eq!(
        prove_s1.stdout, prove_s2.stdout,
        "Stage 1 and Stage 2 `prove-report` stdout must be bit-for-bit identical"
    );
    assert_eq!(
        prove_s1.fingerprint, prove_s2.fingerprint,
        "Stage 1 and Stage 2 `prove-report` SHA-256 fingerprints must match"
    );

    let det_s1 = execute_ddc_report(
        &stage1.bin_path,
        "determinism-report",
        &results_dir,
        &ddc_out_dir.join("stage1-det-bundle.json"),
        &ddc_out_dir.join("stage1-det-scoreboard.md"),
        "mantle.determinism-proof-bundle.v1",
    );
    let det_s2 = execute_ddc_report(
        &stage2.bin_path,
        "determinism-report",
        &results_dir,
        &ddc_out_dir.join("stage2-det-bundle.json"),
        &ddc_out_dir.join("stage2-det-scoreboard.md"),
        "mantle.determinism-proof-bundle.v1",
    );
    assert_eq!(
        det_s1.json_bytes, det_s2.json_bytes,
        "Stage 1 and Stage 2 `determinism-report` JSON bundles must be bit-for-bit identical"
    );
    assert_eq!(
        det_s1.md_bytes, det_s2.md_bytes,
        "Stage 1 and Stage 2 `determinism-report` Markdown scoreboards must be bit-for-bit identical"
    );
    assert_eq!(
        det_s1.stdout, det_s2.stdout,
        "Stage 1 and Stage 2 `determinism-report` stdout must be bit-for-bit identical"
    );
    assert_eq!(
        det_s1.fingerprint, det_s2.fingerprint,
        "Stage 1 and Stage 2 `determinism-report` SHA-256 fingerprints must match"
    );

    // -------------------------------------------------------------------------
    // 4. MINT LINEAR NON-FORGEABLE `VerifiedBitReproducibleBuild` WITNESS
    // -------------------------------------------------------------------------
    let receipt_s1 = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "mantle-bench:release-elf".to_string(),
        profile: profile_s1,
        artifact_digest_bytes: stage1.digest,
        artifact_byte_len: stage1.bytes.len() as u64,
        leaked_host_substrings: leaks_stage1,
    };
    let receipt_s2 = BuildArtifactReceipt {
        schema: PERTURBATION_SCHEMA_V1.to_string(),
        artifact_label: "mantle-bench:release-elf".to_string(),
        profile: profile_s2,
        artifact_digest_bytes: stage2.digest,
        artifact_byte_len: stage2.bytes.len() as u64,
        leaked_host_substrings: leaks_stage2,
    };

    // Fail-closed negative check: flipping a single bit in Stage 2's digest must reject witness.
    let mut tampered_s2 = receipt_s2.clone();
    tampered_s2.artifact_digest_bytes[0] ^= 0x01;
    assert!(
        verify_ten_axis_reproducible_build(&receipt_s1, &tampered_s2).is_err(),
        "tampered digest must fail closed and never mint VerifiedBitReproducibleBuild"
    );

    let witness = verify_ten_axis_reproducible_build(&receipt_s1, &receipt_s2)
        .expect("bit-identical 10-axis selfhost mantle-bench must mint VerifiedBitReproducibleBuild");
    let attestation = witness.into_attestation();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let report = json!({
        "schema": PERTURBATION_SCHEMA_V1,
        "crate_name": "mantle-bench",
        "artifact_label": attestation.artifact_label,
        "profile": "release",
        "perturbed_axes_count": perturbed_axes.len(),
        "perturbed_axes": perturbed_axes.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "stage1_byte_len": stage1.bytes.len(),
        "stage2_byte_len": stage2.bytes.len(),
        "differing_bytes": differing_bytes,
        "blake3_digest_hex": attestation.artifact_digest_hex,
        "witness_digest_hex": attestation.witness_digest.as_str(),
        "host_path_leaks_stage1": 0,
        "host_path_leaks_stage2": 0,
        "total_host_path_leaks": 0,
        "offline_stage1": stage1.offline,
        "offline_stage2": stage2.offline,
        "stage1_build_ms": stage1.build_ms,
        "stage2_build_ms": stage2.build_ms,
        "ddc_prove_report_json_identical": true,
        "ddc_prove_report_md_identical": true,
        "ddc_prove_report_fingerprint": prove_s1.fingerprint,
        "ddc_determinism_report_json_identical": true,
        "ddc_determinism_report_md_identical": true,
        "ddc_determinism_report_fingerprint": det_s1.fingerprint,
        "elapsed_ms": elapsed_ms,
    });

    println!("DUEL_15_JSON: {report}");
}
