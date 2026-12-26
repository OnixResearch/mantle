#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::Instant;

use tempfile::TempDir;

use super::*;

const CARGO_PROFILE_RELEASE: &str = "release";
const CARGO_PROFILE_BENCH: &str = "bench";
const CARGO_OPT_LEVEL_DEBUG: &str = "0";
const CARGO_OPT_LEVEL_RELEASE: &str = "3";
const CARGO_DEBUG_INFO_NONE: u8 = 0;
const CARGO_DEBUG_INFO_FULL: u8 = 2;
const CARGO_CODEGEN_UNITS_DEV: u16 = 256;
const CARGO_CODEGEN_UNITS_RELEASE: u16 = 16;
const CARGO_DEBUG_FALSE: &str = "false";
const MANTLE_DETERMINISTIC_NUM_JOBS: &str = "1";
const RUST_UNIT_REPLAY_EVIDENCE_MAX_KIBIBYTES: usize = 16;
const RUST_UNIT_REPLAY_EVIDENCE_MAX_JSON_BYTES: usize =
    RUST_UNIT_REPLAY_EVIDENCE_MAX_KIBIBYTES.saturating_mul(BYTES_PER_KIBIBYTE);
const REDACTED_DIAGNOSTIC_MAX_LINES: usize = 12;
const REDACTED_DIAGNOSTIC_TEMP_PATH: &str = mantle_rust_plan_core::REDACTED_DIAGNOSTIC_TEMP_PATH;

const PROFILE_ENV_CHILD_PROBE_ENV: &str = "MANTLE_PROFILE_ENV_CHILD_PROBE";
const PROFILE_ENV_CHILD_PROBE_VALUE: &str = "present";
const PROFILE_CODEGEN_CHILD_PROBE_ENV: &str = "MANTLE_PROFILE_CODEGEN_CHILD_PROBE";
const AMBIENT_RUSTFLAGS_ENV: &str = "RUSTFLAGS";
const AMBIENT_RUSTFLAGS_VALUE: &str = "-C opt-level=1 -C debuginfo=1";
const AMBIENT_OPT_LEVEL_VALUE: &str = "ambient-opt-level";
const AMBIENT_DEBUG_VALUE: &str = "ambient-debug";
const AMBIENT_NUM_JOBS_VALUE: &str = "999";
const TEST_DIGEST_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TEST_DIGEST_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TEST_DIGEST_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const PROCESS_GLOBAL_ENV_PREFIX: &str = "std::env::";
const PROCESS_GLOBAL_ENV_SET_FN: &str = "set_var";
const PROCESS_GLOBAL_ENV_REMOVE_FN: &str = "remove_var";
const PROCESS_GLOBAL_ENV_SAMPLE_KEY: &str = "MANTLE_TEST_RACY_ENV";
const PROCESS_GLOBAL_ENV_SAMPLE_VALUE: &str = "bad";

fn ok_output(text: &str) -> CargoOutput {
    CargoOutput {
        stdout: text.as_bytes().to_vec(),
        stderr: Vec::new(),
        status_code: 0,
    }
}

fn failing_output(text: &str) -> CargoOutput {
    CargoOutput {
        stdout: Vec::new(),
        stderr: text.as_bytes().to_vec(),
        status_code: 101,
    }
}
#[test]
fn cargo_oracle_capture_accepts_exact_bound_and_rejects_oversized_streams() {
    let metadata = b"{\"a\":1}";
    let exact = read_bounded_cargo_stream(std::io::Cursor::new(metadata), metadata.len(), "stdout").unwrap();
    assert_eq!(exact.as_slice(), metadata.as_slice());
    let too_large = read_bounded_cargo_stream(std::io::Cursor::new(metadata), metadata.len() - 1, "stdout");
    assert!(matches!(
        too_large,
        Err(RunError::Build(message)) if message == "Cargo oracle stdout exceeds the 6-byte capture limit"
    ));
    let stderr = read_bounded_cargo_stream(std::io::Cursor::new(b"error"), 4, "stderr");
    assert!(matches!(
        stderr,
        Err(RunError::Build(message)) if message == "Cargo oracle stderr exceeds the 4-byte capture limit"
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn cargo_oracle_real_child_capture_bounds_both_streams_and_reaps() {
    const SCRIPT: &str = r#"
printf '%s' "$$" > "$MANTLE_CARGO_CAPTURE_PID"
case "$MANTLE_CARGO_CAPTURE_MODE" in
  ok) printf '{"ok":true}' ;;
  stdout|stderr)
count=0
while [ "$count" -lt 4096 ]; do
  if [ "$MANTLE_CARGO_CAPTURE_MODE" = stdout ]; then
    printf x
  else
    printf x >&2
  fi
  count=$((count + 1))
done
;;
esac
"#;
    let directory = TempDir::new().unwrap();
    let run = |mode: &str| {
        let pid_file = directory.path().join(format!("{mode}.pid"));
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", SCRIPT])
            .env("MANTLE_CARGO_CAPTURE_PID", &pid_file)
            .env("MANTLE_CARGO_CAPTURE_MODE", mode);
        let output = run_bounded_cargo_process(command, Path::new("/bin/sh"), 128, 128);
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
        output
    };
    let accepted = run("ok").unwrap();
    assert_eq!(accepted.status_code, 0);
    assert_eq!(accepted.stdout.as_slice(), br#"{"ok":true}"#.as_slice());
    assert!(accepted.stderr.is_empty());
    assert!(matches!(
        run("stdout"),
        Err(RunError::Build(message)) if message == "Cargo oracle stdout exceeds the 128-byte capture limit"
    ));
    assert!(matches!(
        run("stderr"),
        Err(RunError::Build(message)) if message == "Cargo oracle stderr exceeds the 128-byte capture limit"
    ));
}

#[cfg(unix)]
#[test]
fn cargo_oracle_preserves_readonly_noncanonical_lock_and_rejects_stale_lock() {
    let directory = TempDir::new().unwrap();
    let options = source_only_topology_fixture(directory.path());
    let lock_path = directory.path().join("Cargo.lock");
    let original = std::fs::read(&lock_path).unwrap();
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let cargo = Path::new(env!("CARGO"));
    let observe = |args: Vec<String>| {
        let mut command = Command::new(cargo);
        command
            .args(args)
            .current_dir(directory.path())
            .env("CARGO_HOME", directory.path().join("cargo-home"))
            .env("CARGO_TARGET_DIR", directory.path().join("target"))
            .env("CARGO_NET_OFFLINE", "true");
        run_bounded_cargo_process(command, cargo, CARGO_ORACLE_STDOUT_MAX_BYTES, CARGO_ORACLE_STDERR_MAX_BYTES).unwrap()
    };
    let metadata = observe(metadata_args());
    assert_eq!(metadata.status_code, 0, "{}", String::from_utf8_lossy(&metadata.stderr));
    assert_eq!(std::fs::read(&lock_path).unwrap(), original);
    let graph = observe(unit_graph_args(&options));
    assert_eq!(graph.status_code, 0, "{}", String::from_utf8_lossy(&graph.stderr));
    assert_eq!(std::fs::read(&lock_path).unwrap(), original);
    std::fs::write(
        directory.path().join("Cargo.toml"),
        "[package]\nname = \"static-topology\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let stale = observe(metadata_args());
    assert_ne!(stale.status_code, 0, "a stale lock must not be silently updated");
    assert_eq!(std::fs::read(&lock_path).unwrap(), original);
}

#[test]
fn safe_path_component_preserves_short_identity_and_replaces_unsafe_bytes() {
    assert_eq!(safe_path_component("unit.lib-build"), "unit.lib-build");
    assert_eq!(safe_path_component("unit/path:build"), "unit_path_build");
}

#[test]
fn safe_path_component_bounds_long_identity_without_collisions() {
    let long_prefix = "a".repeat(SAFE_PATH_COMPONENT_BYTES_MAX);
    let left = safe_path_component(&format!("{long_prefix}-left"));
    let right = safe_path_component(&format!("{long_prefix}-right"));
    assert_eq!(left.len(), SAFE_PATH_COMPONENT_BYTES_MAX);
    assert_eq!(right.len(), SAFE_PATH_COMPONENT_BYTES_MAX);
    assert_ne!(left, right);
    assert!(left.ends_with(&blake3::hash(format!("{long_prefix}-left").as_bytes()).to_hex().to_string()));
}

fn options(root: &Path) -> RustPlanOptions {
    RustPlanOptions {
        root: root.to_path_buf(),
        cargo: PathBuf::from("cargo"),
        rustc: PathBuf::from("rustc"),
        host_triple: host_target_triple(),
        targets: vec!["x86_64-unknown-linux-gnu".to_string()],
        profile: default_profile(),
        profile_table: load_root_profile_table(root).unwrap(),
        workspace_members: BTreeSet::new(),
        features: vec!["b".to_string(), "a".to_string()],
        all_features: false,
        no_default_features: true,
        no_cargo_oracle: false,
        deterministic_release_paths: false,
        path_remaps: Vec::new(),
    }
}

fn source_only_topology_fixture(root: &Path) -> RustPlanOptions {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"static-topology\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"static-topology\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub const VALUE: u32 = 7;\n").unwrap();
    std::fs::write(root.join("build.rs"), "fn main() { println!(\"cargo:rustc-cfg=static_plan\"); }\n").unwrap();
    RustPlanOptions {
        cargo: root.join("not-produced-cargo"),
        rustc: root.join("not-produced-rustc"),
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(root)
    }
}

#[test]
fn source_only_topology_canonicalizes_primary_sources_from_parent_paths() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let options = source_only_topology_fixture(&root);
    std::fs::create_dir_all(root.join("vendor/nested/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"static-topology\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"src/../build.rs\"\n[lib]\npath = \"src/../src/lib.rs\"\n[dependencies]\nnested = { path = \"src/../vendor/nested\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("vendor/nested/Cargo.toml"),
        "[package]\nname = \"nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"src/../build.rs\"\n[lib]\npath = \"src/../src/lib.rs\"\n",
    )
    .unwrap();
    std::fs::write(root.join("vendor/nested/src/lib.rs"), "pub const VALUE: u32 = 1;\n").unwrap();
    std::fs::write(root.join("vendor/nested/build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"static-topology\"\nversion = \"0.1.0\"\ndependencies = [\"nested\"]\n\n[[package]]\nname = \"nested\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let topology = plan_cargo_free_unit_topology(&options, &[]).unwrap();
    let primary_sources = topology
        .effects
        .iter()
        .map(|effect| {
            let source = rustc_source_path(&effect.arguments).unwrap();
            assert!(!source.components().any(|part| matches!(part, std::path::Component::ParentDir)));
            let materialized = root.join(&source);
            assert_eq!(materialized.canonicalize().unwrap(), materialized);
            ((effect.package_id.as_str(), effect.target_kind.as_str()), materialized)
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        primary_sources,
        BTreeMap::from([
            (("path+native#nested@0.1.0", "custom-build"), root.join("vendor/nested/build.rs")),
            (("path+native#nested@0.1.0", "lib"), root.join("vendor/nested/src/lib.rs")),
            (("path+native#static-topology@0.1.0", "custom-build"), root.join("build.rs")),
            (("path+native#static-topology@0.1.0", "lib"), root.join("src/lib.rs")),
        ])
    );
}

#[test]
fn source_only_topology_orders_generated_build_script_before_consumer_without_compiler() {
    let dir = TempDir::new().unwrap();
    let options = source_only_topology_fixture(dir.path());
    let topology = plan_cargo_free_unit_topology(&options, &[]).unwrap();
    assert_eq!(topology.effects.iter().map(|effect| effect.target_kind.as_str()).collect::<Vec<_>>(), [
        "custom-build",
        "lib"
    ],);
    assert_eq!(topology.effects[1].dependency_unit_ids, [topology.effects[0].unit_id.clone()]);
    assert_eq!(topology.effects[0].execution_kind, HOST_EXECUTION_KIND);
    assert_eq!(topology.effects[1].execution_kind, TARGET_EXECUTION_KIND);
    let before = topology
        .graph
        .derivations
        .iter()
        .find(|unit| unit.target_kind == "lib")
        .unwrap()
        .source_digest
        .clone();
    std::fs::write(dir.path().join("src/lib.rs"), "pub const VALUE: u32 = 8;\n").unwrap();
    let changed = plan_cargo_free_unit_topology(&options, &[]).unwrap();
    let after = &changed.graph.derivations.iter().find(|unit| unit.target_kind == "lib").unwrap().source_digest;
    assert_ne!(&before, after);
}

#[test]
fn source_only_topology_binds_declared_host_before_resolving_host_dependencies() {
    let dir = TempDir::new().unwrap();
    let mut options = source_only_topology_fixture(dir.path());
    options.host_triple = "x86_64-unknown-linux-musl".into();
    std::fs::create_dir_all(dir.path().join("helper/src")).unwrap();
    std::fs::write(
        dir.path().join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("helper/src/lib.rs"), "pub const VALUE: u32 = 1;\n").unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"static-topology\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nhelper = { path = \"helper\" }\n\
         [build-dependencies]\nhelper = { path = \"helper\" }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"static-topology\"\nversion = \"0.1.0\"\ndependencies = [\"helper\"]\n\
         [[package]]\nname = \"helper\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let topology = plan_cargo_free_unit_topology(&options, &[]).unwrap();
    let host_dependency = topology
        .graph
        .derivations
        .iter()
        .find(|unit| unit.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND && unit.target_name == "helper")
        .expect("build dependency must have its own compiler-host producer");
    assert_eq!(host_dependency.selected_triple, "x86_64-unknown-linux-musl");
    let build_script = topology.graph.derivations.iter().find(|unit| unit.target_kind == "custom-build").unwrap();
    assert_eq!(build_script.selected_triple, "x86_64-unknown-linux-musl");
    assert_eq!(build_script.derivation.env[BUILD_SCRIPT_HOST_ENV], "x86_64-unknown-linux-musl");
    assert!(
        build_script
            .dependency_artifacts
            .iter()
            .any(|dependency| { dependency.producer_unit_id.as_deref() == Some(host_dependency.unit_id.as_str()) })
    );
    let target = topology
        .graph
        .derivations
        .iter()
        .find(|unit| unit.execution_kind == TARGET_EXECUTION_KIND && unit.target_name == "static-topology")
        .unwrap();
    assert_eq!(target.selected_triple, options.targets[0]);
    assert_ne!(target.selected_triple, host_dependency.selected_triple);
    options.host_triple = "x86_64-unknown-linux-gnu".into();
    let other_host = plan_cargo_free_unit_topology(&options, &[]).unwrap();
    assert_ne!(topology.graph.digest_blake3, other_host.graph.digest_blake3);
    options.host_triple.clear();
    assert!(
        plan_cargo_free_unit_topology(&options, &[])
            .err()
            .unwrap()
            .to_string()
            .contains("explicit compiler host triple")
    );
}

#[test]
fn source_only_topology_rejects_cargo_oracle_and_missing_declared_source() {
    let dir = TempDir::new().unwrap();
    let mut options = source_only_topology_fixture(dir.path());
    options.no_cargo_oracle = false;
    let error = plan_cargo_free_unit_topology(&options, &[])
        .err()
        .expect("Cargo oracle must not enter source-only planning");
    assert!(error.to_string().contains("requires no_cargo_oracle"));
    options.no_cargo_oracle = true;
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"static-topology\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"missing.rs\"\n",
    ).unwrap();
    let error = plan_cargo_free_unit_topology(&options, &[])
        .err()
        .expect("missing declared source must block topology")
        .to_string();
    let missing = dir.path().join("missing.rs").display().to_string();
    assert!(error.contains(&missing), "rejection must name the missing declared source: {error}");
}

fn test_c_compiler_route() -> crate::source_toolchain_closure::ReceiptBoundCCompilerRoute {
    crate::source_toolchain_closure::ReceiptBoundCCompilerRoute {
        role: crate::source_toolchain_closure::ToolchainRole::CCompiler,
        name: "cc".to_string(),
        execution_path: "/provider/bin/x86_64-linux-musl-gcc".to_string(),
        content_digest_blake3: TEST_DIGEST_A.to_string(),
        source: crate::source_toolchain_closure::ToolchainSourceIdentity {
            kind: crate::source_toolchain_closure::ToolchainSourceKind::LocalTree,
            name: "source-root-v1".to_string(),
            digest_blake3: TEST_DIGEST_B.to_string(),
        },
        build_receipt: crate::source_toolchain_closure::ToolchainBuildReceiptIdentity {
            kind: crate::source_toolchain_closure::ToolchainBuildReceiptKind::ExternalAttestedBuild,
            name: "source-root-receipt".to_string(),
            digest_blake3: TEST_DIGEST_C.to_string(),
        },
        compiler_family: "gcc".to_string(),
    }
}

fn empty_unit_graph() -> Value {
    serde_json::json!({"units": []})
}

fn empty_registry_planning() -> NativeRegistrySourcePlanningSummary {
    NativeRegistrySourcePlanningSummary {
        ready: true,
        comparison_status: "matched".to_string(),
        lockfile_digest_blake3: "test-lockfile".to_string(),
        digest_blake3: "test-registry".to_string(),
        sources: Vec::new(),
        blockers: Vec::new(),
        non_claims: vec!["declared-local-vendor-source-only".to_string()],
    }
}

fn test_registry_source(name: &str, version: &str, manifest_path: &Path) -> NativeRegistrySourceSummary {
    let registry_source = "registry+https://github.com/rust-lang/crates.io-index";
    NativeRegistrySourceSummary {
        package_id: format!("{registry_source}#{name}@{version}"),
        name: name.to_string(),
        version: version.to_string(),
        source: registry_source.to_string(),
        source_class: "crates-io".to_string(),
        checksum: blake3::hash(format!("{name}-{version}").as_bytes()).to_hex().to_string(),
        vendor_root: normalize_path_string(manifest_path.parent().unwrap_or_else(|| Path::new("."))),
        manifest_path: normalize_path_string(manifest_path),
        source_digest: test_source_digest(&format!("{name}-{version}")),
        lockfile_identity: LockPackageIdentity {
            name: name.to_string(),
            version: version.to_string(),
            source: Some(registry_source.to_string()),
            checksum: None,
        },
    }
}

fn empty_git_planning() -> NativeGitSourcePlanningSummary {
    NativeGitSourcePlanningSummary {
        ready: true,
        comparison_status: "matched".to_string(),
        lockfile_digest_blake3: "test-lockfile".to_string(),
        source_closure_digest_blake3: "test-source-closure".to_string(),
        digest_blake3: "test-git".to_string(),
        sources: Vec::new(),
        blockers: Vec::new(),
        non_claims: vec!["captured-source-closure-only".to_string()],
    }
}

fn test_source_digest(seed: &str) -> SourceDigest {
    let value = blake3::hash(seed.as_bytes()).to_hex().to_string();
    SourceDigest {
        algorithm: PATH_SOURCE_DIGEST_ALGORITHM.to_string(),
        value,
    }
}

fn write_test_vendor_checksum_manifest(source_root: &Path, package_checksum: &str, relative_paths: &[&str]) {
    let mut files = BTreeMap::new();
    for relative_path in relative_paths {
        let digest = cargo_sha256_file_hex(&source_root.join(relative_path)).unwrap();
        files.insert((*relative_path).to_string(), digest);
    }
    let manifest = serde_json::json!({
        "package": package_checksum,
        "files": files,
    });
    let text = serde_json::to_string(&manifest).unwrap();
    std::fs::write(source_root.join(CARGO_VENDOR_CHECKSUM_FILE_NAME), text).unwrap();
}

fn write_test_no_cargo_registry_source_workspace(
    root: &Path,
    lock_checksum: &str,
    vendor_package_checksum: &str,
) -> PathBuf {
    let app_dir = root.join("app");
    let dep_dir = root.join("vendor-deps/dep-crate-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep-crate = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { dep_crate::dep() }\n").unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn dep() -> u32 { 7 }\n").unwrap();
    write_test_vendor_checksum_manifest(&dep_dir, vendor_package_checksum, &["Cargo.toml", "src/lib.rs"]);
    std::fs::write(
        root.join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep-crate\",\n]\n\n[[package]]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{lock_checksum}\"\n",
        ),
    )
    .unwrap();
    dep_dir
}

#[test]
fn source_only_topology_uses_only_explicit_vendor_authority_without_overlay() {
    const CHECKSUM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("source");
    std::fs::create_dir(&root).unwrap();
    write_test_no_cargo_registry_source_workspace(&root, CHECKSUM, CHECKSUM);
    let vendor = dir.path().join("independently-admitted-vendor");
    std::fs::rename(root.join("vendor-deps"), &vendor).unwrap();
    std::fs::create_dir(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"ambient-vendor\"\n[source.ambient-vendor]\ndirectory = {:?}\n",
            vendor.to_str().unwrap()
        ),
    )
    .unwrap();
    let options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        rustc: root.join("not-yet-produced-rustc"),
        ..options(&root)
    };
    let rejected = plan_cargo_free_unit_topology(&options, &[])
        .err()
        .expect("config cannot inject proof vendor authority");
    assert!(rejected.to_string().contains("blocked"));
    let topology = plan_cargo_free_unit_topology(&options, std::slice::from_ref(&vendor)).unwrap();
    assert_eq!(topology.native_registry_sources.sources[0].vendor_root, normalize_path_string(&vendor));
    assert!(topology.effects[0].package_id.contains("#dep-crate@"));
    assert_eq!(topology.effects[1].dependency_unit_ids, [topology.effects[0].unit_id.clone()]);
    assert!(!root.join("vendor-deps").exists());
}

fn test_cargo_package_env(name: &str, version: &str) -> BTreeMap<String, String> {
    let package = NativeManifestPackage {
        name: name.to_string(),
        version: NativeManifestInheritedString {
            value: Some(version.to_string()),
            workspace: false,
        },
        authors: None,
        edition: NativeManifestInheritedString::default(),
        build: None,
        description: None,
        homepage: None,
        license: None,
        license_file: None,
        links: None,
        readme: None,
        repository: None,
        rust_version: None,
    };
    native_cargo_package_env(&package, &NativeWorkspacePackage::default(), version)
}

fn test_native_package(
    package_id: &str,
    name: &str,
    target_kind: &str,
    path_dependencies: Vec<NativePathDependencySummary>,
) -> NativePackagePlanningSummary {
    NativePackagePlanningSummary {
        package_id: package_id.to_string(),
        name: name.to_string(),
        version: "0.1.0".to_string(),
        manifest_path: format!("/test/{name}/Cargo.toml"),
        links: None,
        cargo_package_env: test_cargo_package_env(name, "0.1.0"),
        selected_features: Vec::new(),
        targets: vec![NativeTargetPlanningSummary {
            name: name.to_string(),
            kind: target_kind.to_string(),
            crate_name: rust_crate_name(name),
            source_path: format!("/test/{name}/src/lib.rs"),
            edition: "2021".to_string(),
        }],
        path_dependencies,
        build_dependencies: Vec::new(),
        dev_dependencies: Vec::new(),
        target_cfg_dependencies: Vec::new(),
        workspace_dependencies: Vec::new(),
        source_digest: test_source_digest(package_id),
    }
}

fn test_package_planning(packages: Vec<NativePackagePlanningSummary>) -> NativePackageTargetPlanningSummary {
    NativePackageTargetPlanningSummary {
        ready: true,
        comparison_status: "matched".to_string(),
        cargo_oracle_identity: "test-oracle".to_string(),
        digest_blake3: "test-package-planning".to_string(),
        packages,
        blockers: Vec::new(),
        non_claims: Vec::new(),
    }
}

fn test_source_closure(packages: &[NativePackagePlanningSummary]) -> SourceClosureSummary {
    SourceClosureSummary {
        source_count: packages.len(),
        ready: true,
        digest_blake3: "test-source-closure".to_string(),
        sources: packages
            .iter()
            .map(|package| SourceInputSummary {
                package_id: package.package_id.clone(),
                name: package.name.clone(),
                version: package.version.clone(),
                kind: SourceKind::Path,
                source: None,
                manifest_path: package.manifest_path.clone(),
                lockfile_identity: None,
                resolved_revision: None,
                source_digest: package.source_digest.clone(),
            })
            .collect(),
        blockers: Vec::new(),
    }
}

fn test_source_closure_with_kind(package_id: &str, package_name: &str, kind: SourceKind) -> SourceClosureSummary {
    SourceClosureSummary {
        source_count: 1,
        ready: true,
        digest_blake3: "test-source-closure".to_string(),
        sources: vec![SourceInputSummary {
            package_id: package_id.to_string(),
            name: package_name.to_string(),
            version: "0.1.0".to_string(),
            kind,
            source: None,
            manifest_path: format!("/{package_name}/Cargo.toml"),
            lockfile_identity: None,
            resolved_revision: None,
            source_digest: test_source_digest(package_id),
        }],
        blockers: Vec::new(),
    }
}

fn test_native_rust_unit(
    package_id: &str,
    package_name: &str,
    target_kind: &str,
    root: &Path,
) -> NativeRustUnitSummary {
    NativeRustUnitSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id,
            target_name: package_name,
            target_kind,
            mode: "build",
        }),
        package_id: package_id.to_string(),
        package_name: package_name.to_string(),
        package_links: None,
        package_root: normalize_path_string(&root.join(package_name)),
        cargo_package_env: test_cargo_package_env(package_name, "0.1.0"),
        target_name: package_name.to_string(),
        target_kind: target_kind.to_string(),
        crate_name: rust_crate_name(package_name),
        source_path: root.join(package_name).join("src/lib.rs").display().to_string(),
        edition: "2021".to_string(),
        selected_features: Vec::new(),
        crate_types: vec![target_kind.to_string()],
        mode: "build".to_string(),
        profile: DEFAULT_CARGO_PROFILE.to_string(),
        source_digest: test_source_digest(package_id),
        dependency_artifacts: Vec::new(),
    }
}

fn test_native_host_unit(
    package_id: &str,
    package_name: &str,
    target_kind: &str,
    root: &Path,
) -> NativeHostUnitSummary {
    NativeHostUnitSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id,
            target_name: package_name,
            target_kind,
            mode: "build",
        }),
        package_id: package_id.to_string(),
        package_name: package_name.to_string(),
        package_links: None,
        package_root: normalize_path_string(&root.join(package_name)),
        cargo_package_env: test_cargo_package_env(package_name, "0.1.0"),
        target_name: package_name.to_string(),
        target_kind: target_kind.to_string(),
        crate_name: rust_crate_name(package_name),
        source_path: root.join(package_name).join("src/lib.rs").display().to_string(),
        edition: "2021".to_string(),
        selected_features: Vec::new(),
        crate_types: vec![target_kind.to_string()],
        mode: "build".to_string(),
        profile: DEFAULT_CARGO_PROFILE.to_string(),
        source_digest: test_source_digest(package_id),
        artifact: test_host_artifact(package_id, target_kind),
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
    }
}

fn test_rust_derivation(
    index: usize,
    package_id: &str,
    target_kind: &str,
    execution_kind: &str,
    dependencies: Vec<RustDependencyArtifact>,
) -> RustUnitDerivationSummary {
    let selected_triple = if execution_kind == TARGET_EXECUTION_KIND {
        "x86_64-unknown-linux-gnu".to_string()
    } else {
        host_target_triple()
    };
    let rustc_metadata_hash =
        test_source_digest(&format!("metadata-{index}")).value[..RUSTC_METADATA_HEX_CHARS].to_string();
    let mut rustc_args = vec![
        RUSTC_CODEGEN_OPTION_FLAG.to_string(),
        format!("{RUSTC_METADATA_ARG_PREFIX}{rustc_metadata_hash}"),
    ];
    let profile_role = if unit_uses_profile_build_override(execution_kind) {
        CargoProfileUnitRole::Host { dual_use: false }
    } else {
        CargoProfileUnitRole::Target
    };
    append_profile_codegen_args(&mut rustc_args, DEFAULT_CARGO_PROFILE, profile_role);
    let mut env = BTreeMap::new();
    append_profile_build_override_markers(&mut env, execution_kind, false);
    RustUnitDerivationSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index,
            package_id,
            target_name: package_id,
            target_kind,
            mode: "build",
        }),
        package_id: package_id.to_string(),
        target_name: package_id.to_string(),
        target_kind: target_kind.to_string(),
        execution_kind: execution_kind.to_string(),
        selected_triple,
        rustc_metadata_hash,
        crate_types: vec![target_kind.to_string()],
        mode: "build".to_string(),
        profile: default_profile(),
        source_digest: test_source_digest(package_id),
        dependency_artifacts: dependencies,
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
        derivation: ReviewableRustDerivation {
            name: format!("unit-{index}"),
            builder: "rustc".to_string(),
            system: "x86_64-linux".to_string(),
            args: rustc_args,
            outputs: vec!["out".to_string()],
            env,
            inputs: Vec::new(),
            addressing_mode: "content-addressed".to_string(),
        },
        rustc_args_digest_blake3: test_source_digest(&format!("args-{index}")).value,
    }
}

fn test_dependency_artifact(package_id: &str, name: &str) -> RustDependencyArtifact {
    RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: name.to_string(),
        producer_unit_id: None,
        artifact: format!("artifact:{package_id}:{name}"),
    }
}

fn test_host_artifact(package_id: &str, target_kind: &str) -> RustHostArtifact {
    RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: package_id.to_string(),
        target_kind: target_kind.to_string(),
        producer_unit_id: None,
        artifact: format!("host-artifact:{package_id}:{target_kind}"),
        metadata_digest_blake3: None,
    }
}

fn test_unit_derivation_graph(derivations: Vec<RustUnitDerivationSummary>) -> UnitDerivationGraphSummary {
    UnitDerivationGraphSummary {
        derivation_count: derivations.len(),
        host_unit_count: derivations.iter().filter(|unit| unit.execution_kind == "host").count(),
        host_artifact_count: 0,
        ready: true,
        digest_blake3: "test-unit-graph".to_string(),
        derivations,
        blockers: Vec::new(),
    }
}

const TEST_RUSTC_VERSION_VERBOSE: &str =
    "rustc 1.99.0-test\nrelease: 1.99.0-test\ncommit-hash: test-commit\nhost: x86_64-unknown-linux-gnu";
const TEST_POLICY_PROVIDER: &str = "octet";
const TEST_POLICY_PROFILE: &str = "artifact-required";
const TEST_POLICY_ADAPTER_KIND: &str = "dylint-rustc-driver";
const TEST_POLICY_REQUIRED_ENV_KEY: &str = "DYLINT_NO_DEPS";
const TEST_POLICY_REQUIRED_ENV_VALUE: &str = "1";
const TEST_POLICY_WAIVER_DIGEST: &str = "b3:1111111111111111111111111111111111111111111111111111111111111111";
const TEST_POLICY_BAD_DIGEST: &str = "b3:0000000000000000000000000000000000000000000000000000000000000000";
const TEST_FAKE_RUSTC_ARTIFACT: &str = "libpolicy_fixture.rlib";
const TEST_FAKE_CACHE_A_ARTIFACT: &str = "libcache_a.rlib";
const TEST_FAKE_CACHE_B_ARTIFACT: &str = "libcache_b.rlib";
const TEST_FAKE_POLICY_FAIL_STATUS: i32 = 17;
const TEST_FAKE_RUSTC_MISSING_OUT_STATUS: i32 = 2;
const TEST_FAKE_POLICY_ENV_STATUS: i32 = 9;
const TEST_COMPILER_INVOCATION_COUNT: &str = "1";
const TEST_TOPOLOGY_COMPILER_INVOCATION_COUNT: &str = "2";
const TEST_COMPILER_DELAY_SECONDS_TEXT: &str = "0.2";
#[cfg(unix)]
const TEST_EXECUTABLE_MODE: u32 = 0o755;

fn write_executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(TEST_EXECUTABLE_MODE);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

fn write_fake_rustc(dir: &Path) -> PathBuf {
    let rustc = dir.join("rustc");
    write_executable(
        &rustc,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"-vV\" ]; then\n  printf '%s\\n' \"{TEST_RUSTC_VERSION_VERBOSE}\"\n  exit 0\nfi\nout=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--out-dir\" ]; then out=\"$arg\"; fi\n  prev=\"$arg\"\ndone\nif [ -z \"$out\" ]; then echo missing-out-dir >&2; exit {TEST_FAKE_RUSTC_MISSING_OUT_STATUS}; fi\nmkdir -p \"$out\"\nprintf fake-rlib > \"$out/{TEST_FAKE_RUSTC_ARTIFACT}\"\n"
        ),
    );
    rustc
}

fn write_counting_fake_rustc(dir: &Path, counter: &Path) -> PathBuf {
    let rustc = dir.join("counting-rustc");
    let counter = counter.display().to_string();
    assert!(!counter.contains('\''));
    write_executable(
        &rustc,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"-vV\" ]; then\n  printf '%s\\n' \"{TEST_RUSTC_VERSION_VERBOSE}\"\n  exit 0\nfi\ncount=0\nif [ -f '{counter}' ]; then read count < '{counter}'; fi\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{counter}'\nsleep {TEST_COMPILER_DELAY_SECONDS_TEXT}\nout=''\nprev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--out-dir\" ]; then out=\"$arg\"; fi\n  prev=\"$arg\"\ndone\nif [ -z \"$out\" ]; then exit {TEST_FAKE_RUSTC_MISSING_OUT_STATUS}; fi\nmkdir -p \"$out\"\nprintf fake-rlib > \"$out/{TEST_FAKE_RUSTC_ARTIFACT}\"\nprintf fake-rlib > \"$out/{TEST_FAKE_CACHE_A_ARTIFACT}\"\nprintf fake-rlib > \"$out/{TEST_FAKE_CACHE_B_ARTIFACT}\"\n"
        ),
    );
    assert!(rustc.is_file());
    assert!(!counter.is_empty());
    rustc
}

fn test_local_cache_selection(root: &Path, rustc: &Path) -> RustUnitLocalCacheSelection {
    let cache = RustCache::open(crunch_store::StoreConfig {
        backend: crunch_store::StoreBackend::Snix,
        state_dir: root.join("state"),
        output_dir: root.join("store"),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: "/mantle/store".to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .unwrap();
    let compiler_digest_blake3 = digest_artifact_path(rustc).unwrap().blake3;
    let policy = LocalCachePolicy {
        reads_enabled: true,
        writes_enabled: true,
        ..LocalCachePolicy::default()
    };
    let selection = RustUnitLocalCacheSelection {
        cache: Arc::new(cache),
        policy,
        shared: None,
        compiler_digest_blake3,
        toolchain_closure_digest_blake3: TEST_DIGEST_A.to_string(),
        execution_platform_digest_blake3: TEST_DIGEST_A.to_string(),
        sysroot: root.join("test-sysroot"),
    };
    assert!(selection.policy.reads_enabled);
    assert!(selection.policy.writes_enabled);
    selection
}

fn test_shared_cache_selection(source: Arc<dyn RustResultSource>, publish: bool) -> RustUnitSharedCacheSelection {
    const TEST_SHARED_KEY_BYTE: u8 = 61;
    let signing_key = Arc::new(ed25519_dalek::SigningKey::from_bytes(
        &[TEST_SHARED_KEY_BYTE; crunch_rust_cache_core::shared::ED25519_PUBLIC_KEY_BYTES],
    ));
    let trusted_key = crunch_rust_cache_core::shared::TrustedRustResultKey {
        signer_name: "shared-test-key".to_string(),
        verifier_key_hex: data_encoding::HEXLOWER.encode(signing_key.verifying_key().as_bytes()),
    };
    let selection = RustUnitSharedCacheSelection {
        policy: SharedRustCachePolicy {
            reads_enabled: true,
            publishes_enabled: publish,
            ..SharedRustCachePolicy::default()
        },
        trust_policy: RustResultTrustPolicy {
            schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
            policy_id: "shared-test-trust-policy-v1".to_string(),
            accepted_producer_policy_ids: vec!["shared-test-producer-policy-v1".to_string()],
            trusted_keys: vec![trusted_key],
        },
        sources: vec![source.clone()],
        publication_source: publish.then_some(source),
        producer: RustResultProducerIdentity {
            producer_id: "shared-test-producer".to_string(),
            producer_policy_id: "shared-test-producer-policy-v1".to_string(),
        },
        signer_name: "shared-test-key".to_string(),
        signing_key: publish.then_some(signing_key),
    };
    assert_eq!(selection.publication_source.is_some(), publish);
    assert_eq!(selection.signing_key.is_some(), publish);
    selection
}

fn write_fake_policy_adapter(dir: &Path, passes: bool, report_json: Option<&str>) -> PathBuf {
    let adapter = dir.join(if passes { "policy-driver" } else { "policy-driver-fails" });
    let report_writer = report_json.map_or_else(String::new, |json| {
        assert!(!json.contains('\''), "policy report fixture must remain shell-single-quote safe");
        format!(
            "if [ -n \"$MANTLE_COMPILER_POLICY_REPORT\" ]; then\n  printf '%s\\n' '{json}' > \"$MANTLE_COMPILER_POLICY_REPORT\"\nfi\n"
        )
    });
    let status = if passes { 0 } else { TEST_FAKE_POLICY_FAIL_STATUS };
    write_executable(
        &adapter,
        &format!(
            "#!/bin/sh\nif [ \"${{{TEST_POLICY_REQUIRED_ENV_KEY}:-}}\" != \"{TEST_POLICY_REQUIRED_ENV_VALUE}\" ]; then echo missing-policy-env >&2; exit {TEST_FAKE_POLICY_ENV_STATUS}; fi\n{report_writer}if [ {status} -ne 0 ]; then echo policy-denied >&2; exit {status}; fi\nrustc=\"$1\"\nshift\nexec \"$rustc\" \"$@\"\n"
        ),
    );
    adapter
}

fn write_policy_manifest(
    dir: &Path,
    rustc: &Path,
    driver: &Path,
    include_standards: bool,
) -> (PathBuf, PathBuf, PathBuf, Option<PathBuf>) {
    let lint_library = dir.join("liboctet_lints.so");
    let config = dir.join("dylint.toml");
    let standards = dir.join("octet-standards.json");
    std::fs::write(&lint_library, "lint-library").unwrap();
    std::fs::write(&config, "[octet]\ndisabled_lints=[]\n").unwrap();
    if include_standards {
        std::fs::write(&standards, "{\"standards\":true}\n").unwrap();
    }
    let standards_json = if include_standards {
        serde_json::json!({
            "path": normalize_path_string(&standards),
            "blake3": compiler_policy_digest_bytes(&std::fs::read(&standards).unwrap()),
        })
    } else {
        Value::Null
    };
    let manifest = serde_json::json!({
        "schema": "octet-compiler-policy-provider/v1",
        "provider": TEST_POLICY_PROVIDER,
        "profile": TEST_POLICY_PROFILE,
        "adapter_kind": TEST_POLICY_ADAPTER_KIND,
        "compatible_rustc": {
            "executable": normalize_path_string(rustc),
            "executable_blake3": Value::Null,
            "version_verbose": TEST_RUSTC_VERSION_VERBOSE,
            "release": "1.99.0-test",
            "commit_hash": "test-commit"
        },
        "driver": {
            "path": normalize_path_string(driver),
            "blake3": compiler_policy_digest_bytes(&std::fs::read(driver).unwrap())
        },
        "lint_library": {
            "path": normalize_path_string(&lint_library),
            "blake3": compiler_policy_digest_bytes(&std::fs::read(&lint_library).unwrap())
        },
        "config": {
            "path": normalize_path_string(&config),
            "blake3": compiler_policy_digest_bytes(&std::fs::read(&config).unwrap())
        },
        "standards_policy": standards_json,
        "required_environment": { TEST_POLICY_REQUIRED_ENV_KEY: TEST_POLICY_REQUIRED_ENV_VALUE },
        "required_lints": ["no_unwrap"],
        "disabled_lints": [],
        "waiver_contract": {"syntax": ["octet-allow:"], "required_fields": ["owner"], "summary_shape": ["count"]},
        "claims": ["configured-profile-compliance"],
        "non_claims": ["program-correctness", "complete-fcis-proof", "general-safety", "absence-of-all-defects"]
    });
    let manifest_path = dir.join("provider-manifest.json");
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    (manifest_path, lint_library, config, if include_standards { Some(standards) } else { None })
}

fn write_policy_manifest_with_rustc_version(dir: &Path, rustc: &Path, driver: &Path, version_verbose: &str) -> PathBuf {
    let (manifest_path, _lint, _config, _standards) = write_policy_manifest(dir, rustc, driver, true);
    let mut manifest = serde_json::from_slice::<Value>(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["compatible_rustc"]["version_verbose"] = Value::String(version_verbose.to_string());
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    manifest_path
}

fn policy_selection(mode: RustCompilerPolicyMode, manifest: &Path) -> RustCompilerPolicySelection {
    RustCompilerPolicySelection {
        mode,
        provider_manifest: Some(manifest.to_path_buf()),
        expected_provider_manifest_digest: None,
    }
}

fn policy_test_graph(dir: &Path) -> UnitDerivationGraphSummary {
    let crate_dir = dir.join("policy-crate");
    let manifest_path = crate_dir.join("Cargo.toml");
    let src_dir = crate_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='policy-crate'\nversion='0.1.0'\n").unwrap();
    let lib_path = src_dir.join("lib.rs");
    std::fs::write(&lib_path, "pub fn answer() -> u32 { 42 }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://policy-crate#policy-crate@0.1.0".to_string(),
        name: "policy-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://policy-crate#policy-crate@0.1.0",
            "target": {"name": "policy-crate", "kind": ["lib"], "crate_types": ["lib"], "src_path": lib_path.display().to_string(), "edition": "2021"},
            "mode": "build",
            "deps": []
        }]
    });
    summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir)).unwrap()
}

fn rustc_edition_arg(args: &[String]) -> &str {
    let edition_index = args.iter().position(|arg| arg == "--edition").expect("missing --edition flag");
    args.get(edition_index + 1).expect("missing edition value").as_str()
}

fn has_ordered_arg_pair(args: &[String], flag: &str, value: &str) -> bool {
    let mut previous_matches_flag = false;
    for arg in args {
        if previous_matches_flag && arg == value {
            return true;
        }
        previous_matches_flag = arg == flag;
    }
    false
}

fn rustc_metadata_arg(args: &[String]) -> Option<&str> {
    args.windows(2)
        .find(|window| window[0] == RUSTC_CODEGEN_OPTION_FLAG && window[1].starts_with(RUSTC_METADATA_ARG_PREFIX))
        .map(|window| window[1].as_str())
}

fn assert_profile_codegen_args(
    args: &[String],
    opt_level: &str,
    debuginfo: u8,
    debug_assertions: bool,
    overflow_checks: bool,
    codegen_units: u16,
) {
    let expected = [
        format!("opt-level={opt_level}"),
        format!("debuginfo={debuginfo}"),
        format!("debug-assertions={debug_assertions}"),
        format!("overflow-checks={overflow_checks}"),
        format!("codegen-units={codegen_units}"),
    ];
    for value in &expected {
        assert!(has_ordered_arg_pair(args, RUSTC_CODEGEN_OPTION_FLAG, value));
    }
    assert_eq!(expected.len(), PROFILE_CODEGEN_SETTING_COUNT);
}

fn rust_plan_source_contains_process_global_env_mutation(source: &str) -> bool {
    let set_var_call = format!("{PROCESS_GLOBAL_ENV_PREFIX}{PROCESS_GLOBAL_ENV_SET_FN}");
    if source.contains(&set_var_call) {
        return true;
    }
    let remove_var_call = format!("{PROCESS_GLOBAL_ENV_PREFIX}{PROCESS_GLOBAL_ENV_REMOVE_FN}");
    source.contains(&remove_var_call)
}

#[test]
fn rust_plan_tests_do_not_mutate_process_global_environment_in_process() {
    let sources = [
        ("rust_plan.rs", include_str!("../rust_plan.rs")),
        ("rust_plan/build_scripts.rs", include_str!("build_scripts.rs")),
        ("rust_plan/cache.rs", include_str!("cache.rs")),
        ("rust_plan/compiler_policy.rs", include_str!("compiler_policy.rs")),
        ("rust_plan/lowering.rs", include_str!("lowering.rs")),
        ("rust_plan/package_planning.rs", include_str!("package_planning.rs")),
        ("rust_plan/receipts.rs", include_str!("receipts.rs")),
        ("rust_plan/sources.rs", include_str!("sources.rs")),
        ("rust_plan/tests.rs", include_str!("tests.rs")),
        ("rust_plan/unit_graph.rs", include_str!("unit_graph.rs")),
    ];

    for (name, source) in sources {
        assert!(!source.is_empty(), "{name} should not be empty");
        assert!(
            !rust_plan_source_contains_process_global_env_mutation(source),
            "{name} must not mutate process-global environment in process"
        );
    }
}

#[test]
fn process_global_env_mutation_guard_detects_set_and_remove_var_calls() {
    let set_sample = format!(
        "{}{}(\"{}\", \"{}\");",
        PROCESS_GLOBAL_ENV_PREFIX,
        PROCESS_GLOBAL_ENV_SET_FN,
        PROCESS_GLOBAL_ENV_SAMPLE_KEY,
        PROCESS_GLOBAL_ENV_SAMPLE_VALUE,
    );
    let remove_sample = format!(
        "{}{}(\"{}\");",
        PROCESS_GLOBAL_ENV_PREFIX, PROCESS_GLOBAL_ENV_REMOVE_FN, PROCESS_GLOBAL_ENV_SAMPLE_KEY,
    );

    assert!(rust_plan_source_contains_process_global_env_mutation(&set_sample));
    assert!(rust_plan_source_contains_process_global_env_mutation(&remove_sample));
}

#[test]
fn native_feature_resolver_reaches_fixed_point_for_defaults_explicit_and_optional_dependencies() {
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("default".to_string(), vec!["std".to_string()]);
    feature_defs.insert("std".to_string(), vec!["alloc".to_string(), "dep:serde".to_string()]);
    feature_defs.insert("alloc".to_string(), Vec::new());
    let request = NativeFeatureResolutionRequest {
        feature_defs,
        optional_dependencies: BTreeSet::from(["serde".to_string()]),
        explicit_features: Vec::new(),
        all_features: false,
        no_default_features: false,
    };

    let resolution = resolve_native_features(request);

    assert!(resolution.blockers.is_empty(), "{:#?}", resolution.blockers);
    assert_eq!(resolution.selected_features, vec!["alloc".to_string(), "default".to_string(), "std".to_string()]);
    assert_eq!(resolution.activated_optional_dependencies, vec!["serde".to_string()]);
}

#[test]
fn native_feature_resolver_models_dependency_feature_edges_and_rejects_unknown_entries() {
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("cli".to_string(), vec![
        "dep:clap".to_string(),
        "serde/derive".to_string(),
        "optional?/fast".to_string(),
    ]);
    feature_defs.insert("broken".to_string(), vec!["missing".to_string()]);
    let request = NativeFeatureResolutionRequest {
        feature_defs,
        optional_dependencies: BTreeSet::from(["clap".to_string()]),
        explicit_features: vec!["cli".to_string(), "broken".to_string()],
        all_features: false,
        no_default_features: true,
    };

    let resolution = resolve_native_features(request);

    assert_eq!(resolution.activated_optional_dependencies, vec!["clap".to_string()]);
    assert!(resolution.dependency_feature_edges.contains(&mantle_rust_plan_core::NativeDependencyFeatureEdge {
        dependency: "serde".to_string(),
        feature: "derive".to_string(),
        weak: false,
    }));
    assert!(resolution.dependency_feature_edges.contains(&mantle_rust_plan_core::NativeDependencyFeatureEdge {
        dependency: "optional".to_string(),
        feature: "fast".to_string(),
        weak: true,
    }));
    assert!(resolution.blockers.iter().any(|blocker| blocker.code == "unknown-feature-entry"));
}

#[test]
fn native_feature_resolver_leaves_optional_dependency_unselected_without_feature() {
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("default".to_string(), Vec::new());
    let request = NativeFeatureResolutionRequest {
        feature_defs,
        optional_dependencies: BTreeSet::from(["serde".to_string()]),
        explicit_features: Vec::new(),
        all_features: false,
        no_default_features: false,
    };

    let resolution = resolve_native_features(request);

    assert!(resolution.blockers.is_empty(), "{:#?}", resolution.blockers);
    assert_eq!(resolution.selected_features, vec!["default".to_string()]);
    assert!(resolution.activated_optional_dependencies.is_empty());
}

#[test]
fn native_feature_resolver_exposes_bare_optional_dependency_as_cfg_feature() {
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("derive".to_string(), vec!["serde_derive".to_string()]);
    let request = NativeFeatureResolutionRequest {
        feature_defs,
        optional_dependencies: BTreeSet::from(["serde_derive".to_string()]),
        explicit_features: vec!["derive".to_string()],
        all_features: false,
        no_default_features: true,
    };

    let resolution = resolve_native_features(request);

    assert!(resolution.blockers.is_empty(), "{:#?}", resolution.blockers);
    assert_eq!(resolution.selected_features, vec!["derive".to_string(), "serde_derive".to_string()]);
    assert_eq!(resolution.activated_optional_dependencies, vec!["serde_derive".to_string()]);
}

#[test]
fn native_feature_resolver_blocks_malformed_feature_edges() {
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("default".to_string(), vec!["dep:".to_string(), "serde/".to_string()]);
    let request = NativeFeatureResolutionRequest {
        feature_defs,
        optional_dependencies: BTreeSet::from(["serde".to_string()]),
        explicit_features: Vec::new(),
        all_features: false,
        no_default_features: false,
    };

    let resolution = resolve_native_features(request);

    assert_eq!(resolution.selected_features, vec!["default".to_string()]);
    assert!(resolution.blockers.iter().any(|blocker| blocker.code == "unsupported-feature-entry"));
    assert!(resolution.blockers.iter().any(|blocker| blocker.message.contains("dep:")));
    assert!(resolution.blockers.iter().any(|blocker| blocker.message.contains("serde/")));
}

#[test]
fn native_feature_role_resolver_keeps_normal_build_and_host_features_separate() {
    let mut normal_defs = BTreeMap::new();
    normal_defs.insert("default".to_string(), vec!["std".to_string()]);
    normal_defs.insert("std".to_string(), Vec::new());
    let mut build_defs = BTreeMap::new();
    build_defs.insert("build-default".to_string(), vec!["dep:cc".to_string()]);
    let mut host_defs = BTreeMap::new();
    host_defs.insert("proc-macro".to_string(), vec!["syn/derive".to_string()]);
    let normal = resolve_native_features(NativeFeatureResolutionRequest {
        feature_defs: normal_defs,
        optional_dependencies: BTreeSet::new(),
        explicit_features: Vec::new(),
        all_features: false,
        no_default_features: false,
    });
    let build = resolve_native_features(NativeFeatureResolutionRequest {
        feature_defs: build_defs,
        optional_dependencies: BTreeSet::from(["cc".to_string()]),
        explicit_features: vec!["build-default".to_string()],
        all_features: false,
        no_default_features: true,
    });
    let host = resolve_native_features(NativeFeatureResolutionRequest {
        feature_defs: host_defs,
        optional_dependencies: BTreeSet::new(),
        explicit_features: vec!["proc-macro".to_string()],
        all_features: false,
        no_default_features: true,
    });

    assert_eq!(normal.selected_features, vec!["default".to_string(), "std".to_string()]);
    assert_eq!(build.selected_features, vec!["build-default".to_string()]);
    assert_eq!(build.activated_optional_dependencies, vec!["cc".to_string()]);
    assert_eq!(host.selected_features, vec!["proc-macro".to_string()]);
    assert!(host.dependency_feature_edges.contains(&mantle_rust_plan_core::NativeDependencyFeatureEdge {
        dependency: "syn".to_string(),
        feature: "derive".to_string(),
        weak: false,
    }));
    assert!(!normal.selected_features.contains(&"build-default".to_string()));
    assert!(!build.selected_features.contains(&"std".to_string()));
}

#[test]
fn rustc_metadata_disambiguator_distinguishes_same_crate_package_versions() {
    let source_digest = test_source_digest("same-crate-source");
    let crate_types = vec!["lib".to_string()];
    let features = vec!["std".to_string()];
    let first = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: "registry+https://github.com/rust-lang/crates.io-index#getrandom@0.2.17",
        target_name: "getrandom",
        target_kind: "lib",
        mode: "build",
        profile: DEFAULT_CARGO_PROFILE,
        source_digest: &source_digest,
        selected_features: &features,
        crate_types: &crate_types,
    });
    let second = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: "registry+https://github.com/rust-lang/crates.io-index#getrandom@0.4.2",
        target_name: "getrandom",
        target_kind: "lib",
        mode: "build",
        profile: DEFAULT_CARGO_PROFILE,
        source_digest: &source_digest,
        selected_features: &features,
        crate_types: &crate_types,
    });

    assert_eq!(first.len(), RUSTC_METADATA_HEX_CHARS);
    assert_eq!(second.len(), RUSTC_METADATA_HEX_CHARS);
    assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(second.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_ne!(first, second);
}

#[test]
fn native_target_and_host_builders_emit_profile_codegen_flags() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://profile#profile@0.1.0";
    let target = test_native_rust_unit(package_id, "profile", "lib", dir.path());
    let host = test_native_host_unit(package_id, "profile-macro", "proc-macro", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "profile", SourceKind::Path);
    let dev_options = options(dir.path());
    let mut release_options = options(dir.path());
    release_options.profile = CARGO_PROFILE_RELEASE.to_string();

    let dev_target = native_unit_derivation(&target, Vec::new(), &source_closure, &dev_options);
    let release_target = native_unit_derivation(&target, Vec::new(), &source_closure, &release_options);
    let release_host = native_host_unit_derivation(&host, &source_closure, &release_options);

    assert_profile_codegen_args(
        &dev_target.derivation.args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_FULL,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_profile_codegen_args(
        &release_target.derivation.args,
        CARGO_OPT_LEVEL_RELEASE,
        CARGO_DEBUG_INFO_NONE,
        false,
        false,
        CARGO_CODEGEN_UNITS_RELEASE,
    );
    assert_profile_codegen_args(
        &release_host.derivation.args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_NONE,
        false,
        false,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_eq!(release_host.derivation.env.get(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV).unwrap(), CARGO_DEBUG_FALSE);
    assert_ne!(dev_target.rustc_args_digest_blake3, release_target.rustc_args_digest_blake3);
}

#[test]
fn root_manifest_custom_profile_reaches_codegen_identity_build_env_and_receipt() {
    const CUSTOM_CODEGEN_UNITS: u16 = 7;
    const CHANGED_CODEGEN_UNITS: u16 = 8;
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://profile#profile@0.1.0";
    let target = test_native_rust_unit(package_id, "profile", "lib", dir.path());
    let host = test_native_host_unit(package_id, "profile-macro", "proc-macro", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "profile", SourceKind::Path);
    let manifest = format!(
        "[profile.fast]\ninherits = 'dev'\nopt-level = 1\n\
         [profile.fast.package.profile]\ncodegen-units = {CUSTOM_CODEGEN_UNITS}\n\
         [profile.fast.build-override]\nopt-level = 2\ndebug = false\n"
    );
    std::fs::write(dir.path().join("Cargo.toml"), &manifest).unwrap();
    let mut plan_options = options(dir.path());
    plan_options.profile = "fast".to_string();

    let target_derivation = native_unit_derivation(&target, Vec::new(), &source_closure, &plan_options);
    let host_derivation = native_host_unit_derivation(&host, &source_closure, &plan_options);
    let target_policy = profile_policy_for_receipt(&target_derivation).unwrap().unwrap();
    let host_policy = profile_policy_for_receipt(&host_derivation).unwrap().unwrap();

    assert_profile_codegen_args(
        &target_derivation.derivation.args,
        "1",
        CARGO_DEBUG_INFO_FULL,
        true,
        true,
        CUSTOM_CODEGEN_UNITS,
    );
    assert_profile_codegen_args(
        &host_derivation.derivation.args,
        "2",
        CARGO_DEBUG_INFO_NONE,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_eq!(target_policy.selected_profile, "fast");
    assert_eq!(target_policy.settings.codegen_units, CUSTOM_CODEGEN_UNITS);
    assert_eq!(
        host_policy.build_override.as_ref().unwrap().environment.get(BUILD_SCRIPT_OPT_LEVEL_ENV),
        Some(&"2".to_string())
    );
    assert_eq!(
        host_policy.build_override.as_ref().unwrap().environment.get(BUILD_SCRIPT_DEBUG_ENV),
        Some(&CARGO_DEBUG_FALSE.to_string())
    );

    let changed_manifest = manifest.replace(
        &format!("codegen-units = {CUSTOM_CODEGEN_UNITS}"),
        &format!("codegen-units = {CHANGED_CODEGEN_UNITS}"),
    );
    std::fs::write(dir.path().join("Cargo.toml"), changed_manifest).unwrap();
    let mut changed_options = options(dir.path());
    changed_options.profile = "fast".to_string();
    let changed = native_unit_derivation(&target, Vec::new(), &source_closure, &changed_options);

    assert_ne!(target_derivation.rustc_metadata_hash, changed.rustc_metadata_hash);
    assert_ne!(target_derivation.rustc_args_digest_blake3, changed.rustc_args_digest_blake3);
}

#[test]
fn cargo_unit_builder_emits_profile_codegen_flags() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://cargo-profile#cargo-profile@0.1.0";
    let facts = CargoUnitFacts {
        package_id: package_id.to_string(),
        target_name: "cargo-profile".to_string(),
        target_kind: "lib".to_string(),
        execution_kind: TARGET_EXECUTION_KIND.to_string(),
        crate_types: vec!["lib".to_string()],
        edition: "2021".to_string(),
        source_path: dir.path().join("src/lib.rs").display().to_string(),
        selected_features: Vec::new(),
        mode: "build".to_string(),
        source_digest: test_source_digest(package_id),
    };
    let source_closure = test_source_closure_with_kind(package_id, "cargo-profile", SourceKind::Path);
    let mut release_options = options(dir.path());
    release_options.profile = CARGO_PROFILE_RELEASE.to_string();

    let (args, metadata) = cargo_unit_rustc_args(&facts, &[], &source_closure, &release_options);

    assert_profile_codegen_args(
        &args,
        CARGO_OPT_LEVEL_RELEASE,
        CARGO_DEBUG_INFO_NONE,
        false,
        false,
        CARGO_CODEGEN_UNITS_RELEASE,
    );
    assert_eq!(metadata.len(), RUSTC_METADATA_HEX_CHARS);

    let mut host_facts = facts;
    host_facts.target_kind = "proc-macro".to_string();
    host_facts.execution_kind = HOST_EXECUTION_KIND.to_string();
    host_facts.crate_types = vec!["proc-macro".to_string()];
    let (host_args, host_metadata) = cargo_unit_rustc_args(&host_facts, &[], &source_closure, &release_options);
    assert_profile_codegen_args(
        &host_args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_NONE,
        false,
        false,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_eq!(host_metadata.len(), RUSTC_METADATA_HEX_CHARS);
    assert_ne!(args, host_args);
}

#[test]
fn dev_dependency_builders_emit_profile_codegen_flags() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://dev-profile#dev-profile@0.1.0";
    let package = test_native_package(package_id, "dev-profile", "lib", Vec::new());
    let test_source = dir.path().join("profile_test.rs");
    fs::write(&test_source, "fn main() {}\n").unwrap();
    let plan = DevDependencyTestPlan {
        package: &package,
        test_name: "profile_test".to_string(),
        test_source,
    };

    let lib = dev_dependency_lib_derivation(&package, "dev-profile").unwrap();
    let (test_args, metadata) = dev_dependency_test_rustc_args(&plan, &[]);

    assert_profile_codegen_args(
        &lib.derivation.args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_FULL,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_profile_codegen_args(
        &test_args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_FULL,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_eq!(metadata.len(), RUSTC_METADATA_HEX_CHARS);
}

#[test]
fn profile_codegen_builders_ignore_ambient_rustflags() {
    let output = Command::new(std::env::current_exe().expect("test binary path is available"))
        .arg("rust_plan::tests::profile_codegen_child_ignores_ambient_rustflags_probe")
        .arg("--exact")
        .arg("--nocapture")
        .env(PROFILE_CODEGEN_CHILD_PROBE_ENV, PROFILE_ENV_CHILD_PROBE_VALUE)
        .env(AMBIENT_RUSTFLAGS_ENV, AMBIENT_RUSTFLAGS_VALUE)
        .output()
        .expect("child test process runs");

    assert!(
        output.status.success(),
        "child stdout:\n{}\nchild stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn profile_codegen_child_ignores_ambient_rustflags_probe() {
    if std::env::var(PROFILE_CODEGEN_CHILD_PROBE_ENV).as_deref() != Ok(PROFILE_ENV_CHILD_PROBE_VALUE) {
        return;
    }
    assert_eq!(std::env::var(AMBIENT_RUSTFLAGS_ENV).unwrap(), AMBIENT_RUSTFLAGS_VALUE);
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://ambient-profile#ambient-profile@0.1.0";
    let unit = test_native_rust_unit(package_id, "ambient-profile", "lib", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "ambient-profile", SourceKind::Path);
    let mut release_options = options(dir.path());
    release_options.profile = CARGO_PROFILE_RELEASE.to_string();

    let derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &release_options);

    assert_profile_codegen_args(
        &derivation.derivation.args,
        CARGO_OPT_LEVEL_RELEASE,
        CARGO_DEBUG_INFO_NONE,
        false,
        false,
        CARGO_CODEGEN_UNITS_RELEASE,
    );
    assert!(!derivation.derivation.args.contains(&"opt-level=1".to_string()));
    assert!(!derivation.derivation.args.contains(&"debuginfo=1".to_string()));
}

#[test]
fn profile_changes_metadata_identity_for_identical_crate_facts() {
    let source_digest = test_source_digest("profile-identity");
    let crate_types = vec!["lib".to_string()];
    let dev = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: "path+file://same#same@0.1.0",
        target_name: "same",
        target_kind: "lib",
        mode: "build",
        profile: DEFAULT_CARGO_PROFILE,
        source_digest: &source_digest,
        selected_features: &[],
        crate_types: &crate_types,
    });
    let release = rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
        package_id: "path+file://same#same@0.1.0",
        target_name: "same",
        target_kind: "lib",
        mode: "build",
        profile: CARGO_PROFILE_RELEASE,
        source_digest: &source_digest,
        selected_features: &[],
        crate_types: &crate_types,
    });

    assert_eq!(dev.len(), RUSTC_METADATA_HEX_CHARS);
    assert_eq!(release.len(), RUSTC_METADATA_HEX_CHARS);
    assert_ne!(dev, release);
}

#[test]
fn unknown_profile_fails_before_planning() {
    let dir = TempDir::new().unwrap();
    let mut plan_options = options(dir.path());
    plan_options.profile = "production".to_string();

    let error = validate_options(&plan_options).unwrap_err().to_string();

    assert!(error.contains("unknown-profile"));
    assert!(error.contains("production"));
}

#[test]
fn native_unit_derivation_emits_stable_metadata_disambiguator() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#bytes@1.11.1";
    let mut unit = test_native_rust_unit(package_id, "bytes", "lib", dir.path());
    unit.selected_features = vec!["serde".to_string(), "std".to_string()];
    let source_closure = test_source_closure_with_kind(package_id, "bytes", SourceKind::Registry);
    let first = native_unit_derivation(&unit, Vec::new(), &source_closure, &options(dir.path()));
    let second = native_unit_derivation(&unit, Vec::new(), &source_closure, &options(dir.path()));
    let expected = format!(
        "{RUSTC_METADATA_ARG_PREFIX}{}",
        rustc_unit_metadata_disambiguator(RustcMetadataDisambiguatorInputs {
            package_id: &unit.package_id,
            target_name: &unit.target_name,
            target_kind: &unit.target_kind,
            mode: &unit.mode,
            profile: &unit.profile,
            source_digest: &unit.source_digest,
            selected_features: &unit.selected_features,
            crate_types: &unit.crate_types,
        })
    );

    assert_eq!(rustc_metadata_arg(&first.derivation.args), Some(expected.as_str()));
    assert_eq!(rustc_metadata_arg(&second.derivation.args), Some(expected.as_str()));
    assert_eq!(first.rustc_args_digest_blake3, second.rustc_args_digest_blake3);
}

#[test]
fn native_unit_metadata_disambiguator_ignores_ambient_tool_roots() {
    let first_dir = TempDir::new().unwrap();
    let second_dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#bytes@1.11.1";
    let mut unit = test_native_rust_unit(package_id, "bytes", "lib", first_dir.path());
    unit.selected_features = vec!["serde".to_string(), "std".to_string()];
    let source_closure = test_source_closure_with_kind(package_id, "bytes", SourceKind::Registry);
    let mut first_options = options(first_dir.path());
    first_options.cargo = first_dir.path().join("cargo-a");
    first_options.rustc = first_dir.path().join("rustc-a");
    let mut second_options = options(second_dir.path());
    second_options.cargo = second_dir.path().join("cargo-b");
    second_options.rustc = second_dir.path().join("rustc-b");

    let first = native_unit_derivation(&unit, Vec::new(), &source_closure, &first_options);
    let second = native_unit_derivation(&unit, Vec::new(), &source_closure, &second_options);

    assert_eq!(rustc_metadata_arg(&first.derivation.args), rustc_metadata_arg(&second.derivation.args));
    assert_eq!(first.rustc_args_digest_blake3, second.rustc_args_digest_blake3);
}

#[test]
fn deterministic_release_paths_add_remaps_and_provider_placeholder_env() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("source");
    let execution = dir.path().join("proof").join("execution");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(&execution).unwrap();
    let package_id = "path+file://app#app@0.1.0";
    let mut unit = test_native_rust_unit(package_id, "app", "lib", &root);
    unit.package_root = normalize_path_string(&root);
    unit.source_path = normalize_path_string(&root.join("src/lib.rs"));
    let mut source_closure = test_source_closure_with_kind(package_id, "app", SourceKind::Path);
    source_closure.sources[0].manifest_path = normalize_path_string(&root.join("Cargo.toml"));
    let mut plan_options = options(&root);
    plan_options.deterministic_release_paths = true;
    plan_options.path_remaps = deterministic_release_path_remaps(&root, Some(&execution));
    let second_root = dir.path().join("second-source");
    let second_execution = dir.path().join("second-proof").join("execution");
    let mut second_source_closure = source_closure.clone();
    second_source_closure.sources[0].manifest_path = normalize_path_string(&second_root.join("Cargo.toml"));
    let mut second_options = options(&second_root);
    second_options.deterministic_release_paths = true;
    second_options.path_remaps = deterministic_release_path_remaps(&second_root, Some(&second_execution));
    let fake_linker = execution.join("stage").join("cargo-guard-bin").join("cc");
    let raw_digest = source_closure_digest(&source_closure.sources, &source_closure.blockers).unwrap();
    let second_raw_digest =
        source_closure_digest(&second_source_closure.sources, &second_source_closure.blockers).unwrap();

    let derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &plan_options);

    assert_ne!(raw_digest, second_raw_digest);
    assert_eq!(
        execution_source_closure_digest(&source_closure, &plan_options),
        execution_source_closure_digest(&second_source_closure, &second_options)
    );
    assert_eq!(rustc_source_path(&derivation.derivation.args).unwrap(), PathBuf::from("src/lib.rs"));
    assert_eq!(rustc_materialized_source_path(&derivation.derivation.args).unwrap(), root.join("src/lib.rs"));
    assert_eq!(rustc_source_root_from_remaps(&derivation.derivation.args).unwrap(), root.clone());
    assert_eq!(rustc_linker_arg(&fake_linker, &plan_options), "linker=cc");
    assert_eq!(
        rustc_linker_arg(&fake_linker, &options(&root)),
        format!("linker={}", normalize_path_string(&fake_linker))
    );
    assert!(has_ordered_arg_pair(
        &derivation.derivation.args,
        RUSTC_REMAP_PATH_PREFIX_FLAG,
        &format!("{}{}{}", normalize_path_string(&root), RUSTC_REMAP_SEPARATOR, DETERMINISTIC_RELEASE_SOURCE_PREFIX),
    ));
    assert!(has_ordered_arg_pair(
        &derivation.derivation.args,
        RUSTC_REMAP_PATH_PREFIX_FLAG,
        &format!(
            "{}{}{}",
            normalize_path_string(&execution),
            RUSTC_REMAP_SEPARATOR,
            DETERMINISTIC_RELEASE_EXECUTION_PREFIX
        ),
    ));
    assert_eq!(
        derivation.derivation.env.get(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV).unwrap(),
        DETERMINISTIC_RELEASE_SOURCE_PREFIX
    );
    assert_eq!(
        derivation.derivation.env.get(SNIX_BUILD_SANDBOX_SHELL_ENV).unwrap(),
        DETERMINISTIC_RELEASE_SANDBOX_SHELL
    );
    assert_eq!(
        derivation.derivation.env.get("SOURCE_CLOSURE_DIGEST").unwrap(),
        &execution_source_closure_digest(&source_closure, &plan_options)
    );
}

#[test]
fn custom_build_manifest_dir_stays_real_in_deterministic_mode() {
    let dir = TempDir::new().unwrap();
    let package_root = dir.path().join("build-pkg");
    let builder_dir = package_root.join("builder");
    std::fs::create_dir_all(&builder_dir).unwrap();
    let source_path = builder_dir.join("main.rs");
    std::fs::write(&source_path, "fn main() {}\n").unwrap();
    let mut unit = test_rust_derivation(0, "path+file://build-pkg#build-pkg@0.1.0", "custom-build", "host", Vec::new());
    unit.derivation.args.push(normalize_path_string(&source_path));
    let mut plan_options = options(&package_root);
    plan_options.deterministic_release_paths = true;
    plan_options.path_remaps = deterministic_release_path_remaps(&package_root, Some(&dir.path().join("execution")));

    let manifest_dir = compile_time_manifest_dir(CompileTimeManifestDirInputs {
        package_root: &normalize_path_string(&package_root),
        target_kind: "custom-build",
        options: &plan_options,
    });
    unit.derivation.env.insert(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(), manifest_dir.clone());
    let root = build_script_package_root(&unit).expect("real manifest dir should be available");
    unit.derivation
        .env
        .insert(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(), DETERMINISTIC_RELEASE_SOURCE_PREFIX.to_string());
    let fallback_root = build_script_package_root(&unit).expect("source parent should be available");

    assert_eq!(manifest_dir, normalize_path_string(&package_root));
    assert_ne!(manifest_dir, DETERMINISTIC_RELEASE_SOURCE_PREFIX);
    assert_eq!(root, package_root);
    assert_eq!(fallback_root, builder_dir);
    assert_ne!(fallback_root, PathBuf::from(DETERMINISTIC_RELEASE_SOURCE_PREFIX));
}

#[test]
fn build_script_child_env_adds_c_prefix_map_flags_for_receipt_bound_gnu_compiler() {
    let dir = TempDir::new().unwrap();
    let package_root = dir.path().join("build-pkg");
    let execution_root = dir.path().join("execution");
    let out_dir = execution_root.join("out");
    let mut unit = test_rust_derivation(0, "path+file://build-pkg#build-pkg@0.1.0", "custom-build", "host", Vec::new());
    unit.derivation.args.extend([
        RUSTC_REMAP_PATH_PREFIX_FLAG.to_string(),
        format!(
            "{}{}{}",
            normalize_path_string(&package_root),
            RUSTC_REMAP_SEPARATOR,
            DETERMINISTIC_RELEASE_SOURCE_PREFIX
        ),
        RUSTC_REMAP_PATH_PREFIX_FLAG.to_string(),
        format!(
            "{}{}{}",
            normalize_path_string(&execution_root),
            RUSTC_REMAP_SEPARATOR,
            DETERMINISTIC_RELEASE_EXECUTION_PREFIX
        ),
    ]);
    let mut route = test_c_compiler_route();
    route.compiler_family = "gcc".to_string();
    let options = RustUnitExecutionOptions {
        rustc: dir.path().join("rustc"),
        output_root: execution_root.clone(),
        compiler_policy: rust_compiler_policy_selection("plain", None, None).unwrap(),
        local_cache: None,
        wait_diagnostics: None,
    };

    let env = build_script_child_env(&unit, &options, &out_dir, Some(&package_root), Some(&route));

    let source_map = format!("-ffile-prefix-map={}={DETERMINISTIC_RELEASE_SOURCE_PREFIX}", package_root.display());
    let execution_map =
        format!("-ffile-prefix-map={}={DETERMINISTIC_RELEASE_EXECUTION_PREFIX}", execution_root.display());
    for key in C_PREFIX_MAP_ENV_KEYS {
        let value = env.get(*key).expect("prefix map env key should be set");
        assert!(value.contains(&source_map), "{key} should include source prefix map: {value}");
        assert!(value.contains(&execution_map), "{key} should include execution prefix map: {value}");
        assert!(value.contains("-fmacro-prefix-map="), "{key} should include macro prefix map: {value}");
        assert!(value.contains("-fdebug-prefix-map="), "{key} should include debug prefix map: {value}");
    }
}

#[test]
fn deterministic_release_path_remaps_prefer_provider_toolchain_inside_source_root() {
    let dir = TempDir::new().unwrap();
    let source_root = dir.path().join("source");
    let execution_root = dir.path().join("proof").join("execution");
    let provider_root = source_root.join(".pi/source-root-provider/store/hash-toolchain");
    let provider_compiler = provider_root.join("bin/x86_64-linux-musl-gcc");
    let provider_header = provider_root.join("x86_64-linux-musl/include/bits/alltypes.h");
    let mut route = test_c_compiler_route();
    route.execution_path = normalize_path_string(&provider_compiler);
    route.compiler_family = "gcc".to_string();

    let remaps = deterministic_release_path_remaps_with_c_compiler(&source_root, Some(&execution_root), Some(&route));
    let remapped_header = remap_normalized_path_string(&provider_header, &remaps);
    let flags = c_prefix_map_flags(&remaps, Some(&route)).expect("provider-capable compiler should get C prefix maps");
    let provider_map = format!(
        "-ffile-prefix-map={}={DETERMINISTIC_RELEASE_PROVIDER_C_TOOLCHAIN_PREFIX}",
        normalize_path_string(&provider_root)
    );
    let source_map =
        format!("-ffile-prefix-map={}={DETERMINISTIC_RELEASE_SOURCE_PREFIX}", normalize_path_string(&source_root));
    let provider_position = flags.find(&provider_map).expect("provider prefix map should be present");
    let source_position = flags.find(&source_map).expect("source prefix map should be present");

    assert_eq!(
        remapped_header,
        format!("{DETERMINISTIC_RELEASE_PROVIDER_C_TOOLCHAIN_PREFIX}/x86_64-linux-musl/include/bits/alltypes.h")
    );
    assert!(
        source_position < provider_position,
        "more-specific provider prefix map should follow source map so GCC applies it last: {flags}"
    );
}

#[test]
fn c_prefix_map_flags_reject_unknown_compiler_family_and_empty_remaps() {
    let dir = TempDir::new().unwrap();
    let mut route = test_c_compiler_route();
    route.compiler_family = "unknown".to_string();
    let remaps = deterministic_release_path_remaps(dir.path(), Some(&dir.path().join("execution")));
    let mut env = BTreeMap::from([(CFLAGS_ENV.to_string(), "-O2".to_string())]);

    assert!(c_prefix_map_flags(&remaps, None).is_none());
    assert!(c_prefix_map_flags(&remaps, Some(&route)).is_none());
    route.compiler_family = "clang".to_string();
    assert!(c_prefix_map_flags(&[], Some(&route)).is_none());
    append_env_flags(AppendEnvFlagsInputs {
        env: &mut env,
        key: CFLAGS_ENV,
        flags: "-ffile-prefix-map=/a=/b",
    });
    assert_eq!(env.get(CFLAGS_ENV).unwrap(), "-O2 -ffile-prefix-map=/a=/b");
}

#[test]
fn native_host_unit_derivation_emits_metadata_disambiguator() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#spez@0.1.2";
    let unit = test_native_host_unit(package_id, "spez", "proc-macro", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "spez", SourceKind::Registry);
    let derivation = native_host_unit_derivation(&unit, &source_closure, &options(dir.path()));
    let host_settings = resolve_build_override_policy(&unit.profile, false).unwrap().settings;
    let expected = format!(
        "{RUSTC_METADATA_ARG_PREFIX}{}",
        rustc_unit_metadata_disambiguator_with_settings(
            RustcMetadataDisambiguatorInputs {
                package_id: &unit.package_id,
                target_name: &unit.target_name,
                target_kind: &unit.target_kind,
                mode: &unit.mode,
                profile: &unit.profile,
                source_digest: &unit.source_digest,
                selected_features: &unit.selected_features,
                crate_types: &unit.crate_types,
            },
            &host_settings
        )
    );

    assert_eq!(rustc_metadata_arg(&derivation.derivation.args), Some(expected.as_str()));
    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CODEGEN_OPTION_FLAG, expected.as_str()));
    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_EXTERN_FLAG, RUSTC_PROC_MACRO_EXTERN));
}

#[test]
fn proc_macro_crate_type_only_overrides_lib_shaped_targets() {
    let lib_kind = vec!["lib".to_string()];
    let rlib_kind = vec!["rlib".to_string()];
    let bin_kind = vec!["bin".to_string()];
    let missing_kind = Vec::new();
    let proc_macro_crate_type = vec!["proc-macro".to_string()];
    let lib_crate_type = vec!["lib".to_string()];

    assert_eq!(classify_supported_cargo_target_kind(&lib_kind, &proc_macro_crate_type), Some("proc-macro"));
    assert_eq!(classify_supported_cargo_target_kind(&rlib_kind, &proc_macro_crate_type), Some("proc-macro"));
    assert_eq!(classify_supported_cargo_target_kind(&lib_kind, &lib_crate_type), Some("lib"));
    assert_eq!(classify_supported_cargo_target_kind(&bin_kind, &proc_macro_crate_type), Some("bin"));
    assert_eq!(classify_supported_cargo_target_kind(&missing_kind, &proc_macro_crate_type), None);
}

#[test]
fn cargo_unit_derivation_promotes_proc_macro_crate_type_to_host_unit() {
    let dir = TempDir::new().unwrap();
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#spez@0.1.2";
    let lib_id = "registry+https://github.com/rust-lang/crates.io-index#ordinary@0.1.0";
    let packages = vec![
        test_native_package(proc_macro_id, "spez", "proc-macro", Vec::new()),
        test_native_package(lib_id, "ordinary", "lib", Vec::new()),
    ];
    let source_closure = test_source_closure(&packages);
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": proc_macro_id,
                "target": {"name": "spez", "kind": ["lib"], "crate_types": ["proc-macro"], "src_path": "/test/spez/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": lib_id,
                "target": {"name": "ordinary", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/ordinary/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            }
        ]
    });

    let graph = summarize_cargo_unit_derivation_graph(&unit_graph, &source_closure, &options(dir.path())).unwrap();

    assert!(graph.ready, "{:#?}", graph.blockers);
    assert_eq!(graph.host_unit_count, 1usize);
    assert_eq!(graph.host_artifact_count, 1usize);
    let proc_macro = graph
        .derivations
        .iter()
        .find(|unit| unit.package_id == proc_macro_id)
        .expect("proc-macro unit present");
    assert_eq!(proc_macro.target_kind, "proc-macro");
    assert_eq!(proc_macro.execution_kind, "host");
    assert!(has_ordered_arg_pair(&proc_macro.derivation.args, "--crate-type", "proc-macro"));
    assert!(!has_ordered_arg_pair(&proc_macro.derivation.args, "--crate-type", "lib"));
    let ordinary = graph.derivations.iter().find(|unit| unit.package_id == lib_id).expect("ordinary lib unit present");
    assert_eq!(ordinary.target_kind, "lib");
    assert_eq!(ordinary.execution_kind, "target");
    assert!(!ordinary.derivation.inputs.iter().any(|input| input.starts_with("host-artifact:")));
}

#[test]
fn native_unit_derivation_adds_selected_feature_cfg_args() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://syn#syn@0.1.0".to_string();
    let mut unit = NativeRustUnitSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id: &package_id,
            target_name: "syn",
            target_kind: "lib",
            mode: "build",
        }),
        package_id: package_id.clone(),
        package_name: "syn".to_string(),
        package_links: None,
        package_root: normalize_path_string(&dir.path().join("syn")),
        cargo_package_env: test_cargo_package_env("syn", "0.1.0"),
        target_name: "syn".to_string(),
        target_kind: "lib".to_string(),
        crate_name: "syn".to_string(),
        source_path: dir.path().join("syn/src/lib.rs").display().to_string(),
        edition: "2021".to_string(),
        selected_features: vec!["parsing".to_string(), "visit-mut".to_string()],
        crate_types: vec!["lib".to_string()],
        mode: "build".to_string(),
        profile: DEFAULT_CARGO_PROFILE.to_string(),
        source_digest: test_source_digest(&package_id),
        dependency_artifacts: Vec::new(),
    };
    let source_closure = SourceClosureSummary {
        source_count: 1,
        ready: true,
        digest_blake3: "test-source-closure".to_string(),
        sources: Vec::new(),
        blockers: Vec::new(),
    };

    let feature_derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &options(dir.path()));
    unit.selected_features.clear();
    let default_derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &options(dir.path()));

    assert!(has_ordered_arg_pair(&feature_derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"parsing\""));
    assert!(has_ordered_arg_pair(&feature_derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"visit-mut\"",));
    assert!(!has_ordered_arg_pair(&default_derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"parsing\""));
}

#[test]
fn native_unit_derivation_emits_resolved_feature_closure_cfg_args() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://featureful#featureful@0.1.0";
    let mut feature_defs = BTreeMap::new();
    feature_defs.insert("default".to_string(), vec!["derive".to_string()]);
    feature_defs.insert("derive".to_string(), vec!["printing".to_string()]);
    feature_defs.insert("printing".to_string(), Vec::new());
    let mut plan_options = options(dir.path());
    plan_options.features.clear();
    plan_options.no_default_features = false;
    let selected_features = native_selected_features(&plan_options, &feature_defs, &BTreeSet::new());
    let mut unit = test_native_rust_unit(package_id, "featureful", "lib", dir.path());
    unit.selected_features = selected_features;
    let source_closure = test_source_closure_with_kind(package_id, "featureful", SourceKind::Path);

    let derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &plan_options);

    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"default\""));
    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"derive\""));
    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CFG_FLAG, "feature=\"printing\""));
}

#[test]
fn native_unit_derivation_caps_lints_for_registry_and_git_sources() {
    let dir = TempDir::new().unwrap();
    let registry_id = "registry+https://github.com/rust-lang/crates.io-index#derive_builder_core@0.20.2";
    let git_id = "git+https://example.test/repo#git_dep@0.1.0";
    let mut unit = test_native_rust_unit(registry_id, "derive_builder_core", "lib", dir.path());
    let registry_source_closure =
        test_source_closure_with_kind(registry_id, "derive_builder_core", SourceKind::Registry);
    let registry_derivation = native_unit_derivation(&unit, Vec::new(), &registry_source_closure, &options(dir.path()));
    unit.package_id = git_id.to_string();
    unit.source_digest = test_source_digest(git_id);
    let git_source_closure = test_source_closure_with_kind(git_id, "git_dep", SourceKind::Git);
    let git_derivation = native_unit_derivation(&unit, Vec::new(), &git_source_closure, &options(dir.path()));

    assert!(has_ordered_arg_pair(
        &registry_derivation.derivation.args,
        RUSTC_CAP_LINTS_FLAG,
        RUSTC_CAP_LINTS_ALLOW,
    ));
    assert!(has_ordered_arg_pair(&git_derivation.derivation.args, RUSTC_CAP_LINTS_FLAG, RUSTC_CAP_LINTS_ALLOW,));
}

#[test]
fn native_unit_derivation_leaves_path_sources_uncapped() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://local#local@0.1.0";
    let unit = test_native_rust_unit(package_id, "local", "lib", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "local", SourceKind::Path);

    let derivation = native_unit_derivation(&unit, Vec::new(), &source_closure, &options(dir.path()));

    assert!(!has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CAP_LINTS_FLAG, RUSTC_CAP_LINTS_ALLOW,));
}

#[test]
fn native_host_derivation_caps_lints_for_registry_source() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#darling_macro@0.20.11";
    let unit = test_native_host_unit(package_id, "darling_macro", "proc-macro", dir.path());
    let source_closure = test_source_closure_with_kind(package_id, "darling_macro", SourceKind::Registry);

    let derivation = native_host_unit_derivation(&unit, &source_closure, &options(dir.path()));

    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_CAP_LINTS_FLAG, RUSTC_CAP_LINTS_ALLOW,));
    assert!(has_ordered_arg_pair(&derivation.derivation.args, RUSTC_EXTERN_FLAG, RUSTC_PROC_MACRO_EXTERN,));
}

#[test]
fn native_host_derivation_adds_compiler_proc_macro_extern() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://mac#mac@0.1.0".to_string();
    let mut unit = NativeHostUnitSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id: &package_id,
            target_name: "mac",
            target_kind: "proc-macro",
            mode: "build",
        }),
        package_id: package_id.clone(),
        package_name: "mac".to_string(),
        package_links: None,
        package_root: normalize_path_string(&dir.path().join("mac")),
        cargo_package_env: test_cargo_package_env("mac", "0.1.0"),
        target_name: "mac".to_string(),
        target_kind: "proc-macro".to_string(),
        crate_name: "mac".to_string(),
        source_path: dir.path().join("mac/src/lib.rs").display().to_string(),
        edition: "2021".to_string(),
        selected_features: Vec::new(),
        crate_types: vec!["proc-macro".to_string()],
        mode: "build".to_string(),
        profile: DEFAULT_CARGO_PROFILE.to_string(),
        source_digest: test_source_digest(&package_id),
        artifact: test_host_artifact(&package_id, "proc-macro"),
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: None,
    };
    let source_closure = SourceClosureSummary {
        source_count: 1,
        ready: true,
        digest_blake3: "test-source-closure".to_string(),
        sources: Vec::new(),
        blockers: Vec::new(),
    };

    let proc_macro_derivation = native_host_unit_derivation(&unit, &source_closure, &options(dir.path()));
    unit.target_kind = "custom-build".to_string();
    unit.crate_types = vec!["bin".to_string()];
    let custom_build_derivation = native_host_unit_derivation(&unit, &source_closure, &options(dir.path()));

    assert!(has_ordered_arg_pair(
        &proc_macro_derivation.derivation.args,
        RUSTC_EXTERN_FLAG,
        RUSTC_PROC_MACRO_EXTERN,
    ));
    assert!(!has_ordered_arg_pair(
        &custom_build_derivation.derivation.args,
        RUSTC_EXTERN_FLAG,
        RUSTC_PROC_MACRO_EXTERN,
    ));
}

#[test]
fn native_host_dependencies_use_normal_deps_only_for_proc_macro_units() {
    let dep_id = "path+file://proc-macro2#proc-macro2@0.1.0";
    let macro_id = "path+file://async-stream-impl#async-stream-impl@0.1.0";
    let dep_package = test_native_package(dep_id, "proc-macro2", "lib", Vec::new());
    let dependency = NativePathDependencySummary {
        name: "proc-macro2".to_string(),
        manifest_path: dep_package.manifest_path.clone(),
    };
    let macro_package = test_native_package(macro_id, "async-stream-impl", "proc-macro", vec![dependency]);
    let packages = vec![macro_package.clone(), dep_package.clone()];
    let packages_by_id = packages.iter().map(|package| (package.package_id.clone(), package)).collect();
    let source_closure = test_source_closure(&packages);
    let selected_artifacts = BTreeSet::from([RustDependencyArtifact {
        package_id: dep_id.to_string(),
        name: "proc_macro2".to_string(),
        producer_unit_id: Some("cargo-oracle-producer".to_string()),
        artifact: format!("artifact:{dep_id}:proc_macro2"),
    }]);
    let mut blockers = Vec::new();

    let proc_macro_deps = native_host_unit_dependency_artifacts(NativeHostUnitDependencyInputs {
        package: &macro_package,
        target_kind: "proc-macro",
        selected_artifacts: Some(&selected_artifacts),
        packages_by_id: &packages_by_id,
        packages: &packages,
        source_closure: &source_closure,
        blockers: &mut blockers,
    });
    let custom_build_deps = native_host_unit_dependency_artifacts(NativeHostUnitDependencyInputs {
        package: &macro_package,
        target_kind: "custom-build",
        selected_artifacts: None,
        packages_by_id: &packages_by_id,
        packages: &packages,
        source_closure: &source_closure,
        blockers: &mut blockers,
    });

    assert!(blockers.is_empty(), "{blockers:#?}");
    assert_eq!(proc_macro_deps.len(), 1usize);
    assert_eq!(proc_macro_deps[0].package_id, dep_id);
    assert_eq!(proc_macro_deps[0].name, "proc_macro2");
    assert_eq!(proc_macro_deps[0].producer_unit_id, None);
    assert!(custom_build_deps.is_empty());
}

#[test]
fn native_host_dependencies_drop_build_script_artifacts_for_proc_macro_units() {
    let package_id = "path+file://rustversion#rustversion@1.0.0";
    let mut package = test_native_package(package_id, "rustversion", "proc-macro", Vec::new());
    package.targets.push(NativeTargetPlanningSummary {
        name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        kind: "custom-build".to_string(),
        crate_name: rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
        source_path: "/test/rustversion/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let packages = vec![package.clone()];
    let packages_by_id = packages.iter().map(|package| (package.package_id.clone(), package)).collect();
    let source_closure = test_source_closure(&packages);
    let selected_artifacts = BTreeSet::from([test_dependency_artifact(
        package_id,
        &rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
    )]);
    let mut blockers = Vec::new();

    let proc_macro_deps = native_host_unit_dependency_artifacts(NativeHostUnitDependencyInputs {
        package: &package,
        target_kind: "proc-macro",
        selected_artifacts: Some(&selected_artifacts),
        packages_by_id: &packages_by_id,
        packages: &packages,
        source_closure: &source_closure,
        blockers: &mut blockers,
    });

    assert!(blockers.is_empty(), "{blockers:#?}");
    assert!(proc_macro_deps.is_empty());
}

#[test]
fn native_host_planning_normalizes_proc_macro_target_names_and_follows_selected_units_only() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0";
    let selected_macro_id = "path+file://selected-macro#selected-macro@0.1.0";
    let unselected_macro_id = "path+file://jiff-static#jiff-static@0.2.23";
    let quote_id = "path+file://quote#quote@1.0.0";
    let mut app = test_native_package(app_id, "app", "lib", Vec::new());
    let selected_macro = test_native_package(selected_macro_id, "selected-macro", "proc-macro", Vec::new());
    let unselected_macro =
        test_native_package(unselected_macro_id, "jiff-static", "proc-macro", vec![NativePathDependencySummary {
            name: "quote".to_string(),
            manifest_path: "/test/quote/Cargo.toml".to_string(),
        }]);
    let quote = test_native_package(quote_id, "quote", "lib", Vec::new());
    app.path_dependencies.push(NativePathDependencySummary {
        name: "selected-macro".to_string(),
        manifest_path: selected_macro.manifest_path.clone(),
    });
    let package_planning = test_package_planning(vec![app.clone(), selected_macro.clone(), unselected_macro, quote]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": quote_id,
                "target": {"name": "quote", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/quote/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": selected_macro_id,
                "target": {"name": "selected_macro", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/selected-macro/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": quote_id, "extern_crate_name": "quote"}]
            },
            {
                "pkg_id": app_id,
                "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": selected_macro_id, "extern_crate_name": "selected_macro"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    assert!(native_hosts.host_units.iter().any(|unit| unit.package_id == selected_macro_id));
    assert!(!native_hosts.host_units.iter().any(|unit| unit.package_id == unselected_macro_id));
    let selected_host = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.package_id == selected_macro_id)
        .expect("selected host unit planned");
    assert_eq!(selected_host.dependency_artifacts, vec![test_dependency_artifact(quote_id, "quote")]);
    let app_consumer = native_hosts
        .target_consumers
        .iter()
        .find(|consumer| consumer.package_id == app_id)
        .expect("app consumes selected proc macro");
    assert_eq!(app_consumer.consumed_host_artifacts.len(), 1usize);
    assert_eq!(app_consumer.consumed_host_artifacts[0].package_id, selected_macro_id);
}

#[test]
fn native_host_planning_selects_lib_kind_proc_macro_crate_type() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0";
    let proc_macro_id = "path+file://spez#spez@0.1.2";
    let mut app = test_native_package(app_id, "app", "lib", Vec::new());
    let proc_macro = test_native_package(proc_macro_id, "spez", "proc-macro", Vec::new());
    app.path_dependencies.push(NativePathDependencySummary {
        name: "spez".to_string(),
        manifest_path: proc_macro.manifest_path.clone(),
    });
    let package_planning = test_package_planning(vec![app, proc_macro]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": proc_macro_id,
                "target": {"name": "spez", "kind": ["lib"], "crate_types": ["proc-macro"], "src_path": "/test/spez/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": app_id,
                "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": proc_macro_id, "extern_crate_name": "spez"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    assert_eq!(native_hosts.host_units.len(), 1usize);
    assert_eq!(native_hosts.host_units[0].package_id, proc_macro_id);
    assert_eq!(native_hosts.host_units[0].target_kind, "proc-macro");
    assert_eq!(native_hosts.target_consumers.len(), 1usize);
    assert_eq!(native_hosts.target_consumers[0].package_id, app_id);
    assert_eq!(native_hosts.target_consumers[0].consumed_host_artifacts.len(), 1usize);
    assert_eq!(native_hosts.target_consumers[0].consumed_host_artifacts[0].package_id, proc_macro_id);
}

#[test]
fn native_host_planning_keeps_selected_same_package_build_script_for_proc_macro() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://rustversion#rustversion@1.0.0";
    let mut package = test_native_package(package_id, "rustversion", "proc-macro", Vec::new());
    package.targets.push(NativeTargetPlanningSummary {
        name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        kind: "custom-build".to_string(),
        crate_name: rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
        source_path: "/test/rustversion/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let package_planning = test_package_planning(vec![package]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": package_id,
                "target": {"name": "build-script-main", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/rustversion/build.rs", "edition": "2021"},
                "mode": "run-custom-build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": package_id,
                "target": {"name": "rustversion", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/rustversion/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": package_id, "extern_crate_name": "build_script_build"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    assert_eq!(native_hosts.host_units.len(), 2usize);
    let proc_macro = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.target_kind == "proc-macro")
        .expect("selected proc macro planned");
    assert!(proc_macro.dependency_artifacts.is_empty());
    assert_eq!(proc_macro.consumed_host_artifacts.len(), 1usize);
    assert_eq!(proc_macro.consumed_host_artifacts[0].target_kind, "custom-build");
}

#[test]
fn native_host_planning_links_proc_macro_dependency_proc_macros_without_cargo_edges() {
    let dir = TempDir::new().unwrap();
    let macro_id = "path+file://strum_macros#strum_macros@0.1.0";
    let rustversion_id = "path+file://rustversion#rustversion@1.0.0";
    let rustversion = test_native_package(rustversion_id, "rustversion", "proc-macro", Vec::new());
    let mut macro_package =
        test_native_package(macro_id, "strum_macros", "proc-macro", vec![NativePathDependencySummary {
            name: "rustversion".to_string(),
            manifest_path: rustversion.manifest_path.clone(),
        }]);
    macro_package.targets[0].name = "strum_macros".to_string();
    macro_package.targets[0].crate_name = "strum_macros".to_string();
    let package_planning = test_package_planning(vec![macro_package, rustversion]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": rustversion_id,
                "target": {"name": "rustversion", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/rustversion/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": macro_id,
                "target": {"name": "strum_macros", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/strum_macros/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            }
        ]
    });
    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    let macro_unit = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.package_id == macro_id)
        .expect("macro host unit planned");
    assert_eq!(macro_unit.consumed_host_artifacts.len(), 1usize);
    assert_eq!(macro_unit.consumed_host_artifacts[0].package_id, rustversion_id);
    assert_eq!(macro_unit.consumed_host_artifacts[0].target_kind, "proc-macro");
}

#[test]
fn native_host_planning_preserves_duplicate_selected_proc_macro_unit_ids() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0";
    let proc_macro_id = "path+file://dupe_macro#dupe_macro@0.1.0";
    let mut app = test_native_package(app_id, "app", "lib", Vec::new());
    let proc_macro = test_native_package(proc_macro_id, "dupe_macro", "proc-macro", Vec::new());
    app.path_dependencies.push(NativePathDependencySummary {
        name: "dupe_macro".to_string(),
        manifest_path: proc_macro.manifest_path.clone(),
    });
    let package_planning = test_package_planning(vec![app, proc_macro]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": proc_macro_id,
                "target": {"name": "dupe_macro", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/dupe_macro/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": ["first"],
                "deps": []
            },
            {
                "pkg_id": proc_macro_id,
                "target": {"name": "dupe_macro", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/dupe_macro/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": ["second"],
                "deps": []
            },
            {
                "pkg_id": app_id,
                "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"index": 1, "extern_crate_name": "dupe_macro"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    let host_unit_ids = native_hosts.host_units.iter().map(|unit| unit.unit_id.clone()).collect::<Vec<_>>();
    assert_eq!(host_unit_ids.len(), 2usize);
    assert_ne!(host_unit_ids[0], host_unit_ids[1]);
    assert!(host_unit_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: 0,
        package_id: proc_macro_id,
        target_name: "dupe_macro",
        target_kind: "proc-macro",
        mode: "build",
    })));
    assert!(host_unit_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: 1,
        package_id: proc_macro_id,
        target_name: "dupe_macro",
        target_kind: "proc-macro",
        mode: "build",
    })));
    let app_consumer = native_hosts
        .target_consumers
        .iter()
        .find(|consumer| consumer.package_id == app_id)
        .expect("app consumes selected duplicate proc macro");
    assert_eq!(app_consumer.consumed_host_artifacts.len(), 1usize);
    assert_eq!(
        app_consumer.consumed_host_artifacts[0].producer_unit_id,
        Some(rust_unit_id(RustUnitIdInputs {
            index: 1,
            package_id: proc_macro_id,
            target_name: "dupe_macro",
            target_kind: "proc-macro",
            mode: "build",
        }))
    );
}

#[test]
fn native_host_planning_preserves_duplicate_selected_custom_build_unit_ids() {
    let dir = TempDir::new().unwrap();
    let helper_id = "path+file://build-helper#build-helper@0.1.0";
    let mut helper = test_native_package(helper_id, "build-helper", "proc-macro", Vec::new());
    helper.targets.push(NativeTargetPlanningSummary {
        name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        kind: "custom-build".to_string(),
        crate_name: rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
        source_path: "/test/build-helper/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let package_planning = test_package_planning(vec![helper]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper/build.rs", "edition": "2021"},
                "mode": "build",
                "features": ["first"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper/build.rs", "edition": "2021"},
                "mode": "build",
                "features": ["second"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-helper", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/build-helper/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"index": 1, "extern_crate_name": "build_script_build"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    let custom_build_ids = native_hosts
        .host_units
        .iter()
        .filter(|unit| unit.target_kind == "custom-build")
        .map(|unit| unit.unit_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(custom_build_ids.len(), 2usize);
    assert_ne!(custom_build_ids[0], custom_build_ids[1]);
    assert!(custom_build_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: 0,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    })));
    assert!(custom_build_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: 1,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    })));
    let proc_macro = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.target_kind == "proc-macro")
        .expect("proc macro host unit planned");
    assert_eq!(proc_macro.consumed_host_artifacts.len(), 1usize);
    assert_eq!(
        proc_macro.consumed_host_artifacts[0].producer_unit_id,
        Some(rust_unit_id(RustUnitIdInputs {
            index: 1,
            package_id: helper_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
            target_kind: "custom-build",
            mode: "build",
        }))
    );
}

#[test]
fn native_host_planning_binds_run_custom_build_alias_to_exact_unique_build_unit() {
    const BUILD_INDEX: usize = 0;
    const RUN_BUILD_INDEX: usize = 1;
    const PROC_MACRO_INDEX: usize = 2;
    let dir = TempDir::new().unwrap();
    let helper_id = "path+file://build-helper-exact#build-helper-exact@0.1.0";
    let mut helper = test_native_package(helper_id, "build-helper-exact", "proc-macro", Vec::new());
    helper.targets.push(NativeTargetPlanningSummary {
        name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        kind: "custom-build".to_string(),
        crate_name: rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
        source_path: "/test/build-helper-exact/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let package_planning = test_package_planning(vec![helper]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper-exact/build.rs", "edition": "2021"},
                "mode": "build",
                "features": ["only"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper-exact/build.rs", "edition": "2021"},
                "mode": "run-custom-build",
                "features": ["only"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-helper-exact", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/build-helper-exact/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"index": RUN_BUILD_INDEX, "extern_crate_name": "build_script_build"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    let exact_build_unit_id = rust_unit_id(RustUnitIdInputs {
        index: BUILD_INDEX,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    let run_alias_unit_id = rust_unit_id(RustUnitIdInputs {
        index: RUN_BUILD_INDEX,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "run-custom-build",
    });
    let exact_proc_macro_unit_id = rust_unit_id(RustUnitIdInputs {
        index: PROC_MACRO_INDEX,
        package_id: helper_id,
        target_name: "build-helper-exact",
        target_kind: "proc-macro",
        mode: "build",
    });
    let units = unit_graph.get("units").and_then(Value::as_array).expect("unit graph has units");
    assert_eq!(
        host_dependency_producer_unit_id(&serde_json::json!({"index": RUN_BUILD_INDEX}), units),
        Some(exact_build_unit_id.clone())
    );
    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    let custom_build_ids = native_hosts
        .host_units
        .iter()
        .filter(|unit| unit.target_kind == "custom-build")
        .map(|unit| unit.unit_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(custom_build_ids, vec![exact_build_unit_id.clone()]);
    assert!(!custom_build_ids.contains(&run_alias_unit_id));
    let proc_macro = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.unit_id == exact_proc_macro_unit_id)
        .expect("proc macro host unit planned");
    assert_eq!(proc_macro.consumed_host_artifacts.len(), 1usize);
    assert_eq!(proc_macro.consumed_host_artifacts[0].target_kind, "custom-build");
    assert_eq!(proc_macro.consumed_host_artifacts[0].producer_unit_id, Some(exact_build_unit_id));
}

#[test]
fn native_host_planning_does_not_bind_run_custom_build_alias_to_first_duplicate() {
    const FIRST_BUILD_INDEX: usize = 0;
    const SECOND_BUILD_INDEX: usize = 1;
    const RUN_BUILD_INDEX: usize = 2;
    const EXPECTED_DUPLICATE_PRODUCER_COUNT: usize = 2;
    let dir = TempDir::new().unwrap();
    let helper_id = "path+file://build-helper#build-helper@0.1.0";
    let mut helper = test_native_package(helper_id, "build-helper", "proc-macro", Vec::new());
    helper.targets.push(NativeTargetPlanningSummary {
        name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        kind: "custom-build".to_string(),
        crate_name: rust_crate_name(BUILD_SCRIPT_TARGET_NAME),
        source_path: "/test/build-helper/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let package_planning = test_package_planning(vec![helper]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper/build.rs", "edition": "2021"},
                "mode": "build",
                "features": ["first"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper/build.rs", "edition": "2021"},
                "mode": "build",
                "features": ["second"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-script-build", "kind": ["custom-build"], "crate_types": ["bin"], "src_path": "/test/build-helper/build.rs", "edition": "2021"},
                "mode": "run-custom-build",
                "features": ["second"],
                "deps": []
            },
            {
                "pkg_id": helper_id,
                "target": {"name": "build-helper", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": "/test/build-helper/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"index": RUN_BUILD_INDEX, "extern_crate_name": "build_script_build"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();

    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    let proc_macro = native_hosts
        .host_units
        .iter()
        .find(|unit| unit.target_kind == "proc-macro")
        .expect("proc macro host unit planned");
    let producer_unit_ids = proc_macro
        .consumed_host_artifacts
        .iter()
        .filter_map(|artifact| artifact.producer_unit_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(producer_unit_ids.len(), EXPECTED_DUPLICATE_PRODUCER_COUNT);
    assert!(producer_unit_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: FIRST_BUILD_INDEX,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    })));
    assert!(producer_unit_ids.contains(&rust_unit_id(RustUnitIdInputs {
        index: SECOND_BUILD_INDEX,
        package_id: helper_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    })));
}

#[test]
fn native_cargo_package_env_sets_version_components_and_empty_defaults() {
    let manifest = toml::from_str::<NativeManifest>(
        r#"
[package]
name = "aws-lc-sys"
version = "0.39.1-alpha.2+build.5"
links = "aws_lc_0_39_1"
authors = ["AWS", "Crypto"]
repository = "https://github.com/aws/aws-lc-rs"
"#,
    )
    .unwrap();
    let package = manifest.package.as_ref().unwrap();

    let env = native_cargo_package_env(package, &NativeWorkspacePackage::default(), "0.39.1-alpha.2+build.5");

    assert_eq!(env.get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV).unwrap(), "aws-lc-sys");
    assert_eq!(env.get(BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV).unwrap(), "aws_lc_0_39_1");
    assert_eq!(env.get(CARGO_PKG_VERSION_ENV).unwrap(), "0.39.1-alpha.2+build.5");
    assert_eq!(env.get(CARGO_PKG_VERSION_MAJOR_ENV).unwrap(), "0");
    assert_eq!(env.get(CARGO_PKG_VERSION_MINOR_ENV).unwrap(), "39");
    assert_eq!(env.get(CARGO_PKG_VERSION_PATCH_ENV).unwrap(), "1");
    assert_eq!(env.get(CARGO_PKG_VERSION_PRE_ENV).unwrap(), "alpha.2");
    assert_eq!(env.get(CARGO_PKG_AUTHORS_ENV).unwrap(), "AWS:Crypto");
    assert_eq!(env.get(CARGO_PKG_REPOSITORY_ENV).unwrap(), "https://github.com/aws/aws-lc-rs");
    assert_eq!(env.get(CARGO_PKG_DESCRIPTION_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_PKG_HOMEPAGE_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_PKG_LICENSE_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_PKG_LICENSE_FILE_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_PKG_README_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_PKG_RUST_VERSION_ENV).unwrap(), "");
}

#[test]
fn native_cargo_package_env_inherits_optional_workspace_metadata() {
    let member_manifest = toml::from_str::<NativeManifest>(
        r#"
[package]
name = "member"
version = "0.1.0"
authors.workspace = true
description.workspace = true
homepage.workspace = true
license.workspace = true
license-file.workspace = true
readme.workspace = true
repository.workspace = true
rust-version.workspace = true
"#,
    )
    .unwrap();
    let workspace_manifest = toml::from_str::<NativeManifest>(
        r#"
[workspace]
members = ["member"]

[workspace.package]
authors = ["Workspace", "Team"]
description = "workspace description"
homepage = "https://example.invalid/home"
license = "Apache-2.0"
license-file = "LICENSE.md"
readme = "README.md"
repository = "https://example.invalid/repo"
rust-version = "1.80"
"#,
    )
    .unwrap();
    let package = member_manifest.package.as_ref().unwrap();
    let workspace_package = &workspace_manifest.workspace.as_ref().unwrap().package;

    let env = native_cargo_package_env(package, workspace_package, "0.1.0");

    assert_eq!(env.get(CARGO_PKG_AUTHORS_ENV).unwrap(), "Workspace:Team");
    assert_eq!(env.get(CARGO_PKG_DESCRIPTION_ENV).unwrap(), "workspace description");
    assert_eq!(env.get(CARGO_PKG_HOMEPAGE_ENV).unwrap(), "https://example.invalid/home");
    assert_eq!(env.get(CARGO_PKG_LICENSE_ENV).unwrap(), "Apache-2.0");
    assert_eq!(env.get(CARGO_PKG_LICENSE_FILE_ENV).unwrap(), "LICENSE.md");
    assert_eq!(env.get(CARGO_PKG_README_ENV).unwrap(), "README.md");
    assert_eq!(env.get(CARGO_PKG_REPOSITORY_ENV).unwrap(), "https://example.invalid/repo");
    assert_eq!(env.get(CARGO_PKG_RUST_VERSION_ENV).unwrap(), "1.80");
    assert_eq!(env.get(BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV).unwrap(), "");
}

#[test]
fn native_host_derivation_carries_manifest_package_name_for_build_script_env() {
    let dir = TempDir::new().unwrap();
    let package_name = "hyphen-pkg".to_string();
    let package_id = "path+file://hyphen-pkg#hyphen-pkg@0.1.0".to_string();
    let source_path = dir.path().join("hyphen-pkg/build.rs");
    let mut unit = NativeHostUnitSummary {
        unit_id: rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id: &package_id,
            target_name: "build-script-build",
            target_kind: "custom-build",
            mode: "build",
        }),
        package_id: package_id.clone(),
        package_name: package_name.clone(),
        package_links: None,
        package_root: normalize_path_string(&dir.path().join("hyphen-pkg")),
        cargo_package_env: test_cargo_package_env(&package_name, "1.2.3-alpha.1+build.5"),
        target_name: "build-script-build".to_string(),
        target_kind: "custom-build".to_string(),
        crate_name: "build_script_build".to_string(),
        source_path: source_path.display().to_string(),
        edition: "2021".to_string(),
        selected_features: Vec::new(),
        crate_types: vec!["bin".to_string()],
        mode: "build".to_string(),
        profile: DEFAULT_CARGO_PROFILE.to_string(),
        source_digest: test_source_digest(&package_id),
        artifact: test_host_artifact(&package_id, "custom-build"),
        dependency_artifacts: Vec::new(),
        consumed_host_artifacts: Vec::new(),
        metadata_dependencies: Vec::new(),
        generated_metadata: Some(build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id: &package_id,
            target_name: "build-script-build",
        })),
    };
    unit.cargo_package_env
        .insert(BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV.to_string(), "hyphen_links".to_string());
    let source_closure = SourceClosureSummary {
        source_count: 1,
        ready: true,
        digest_blake3: "test-source-closure".to_string(),
        sources: Vec::new(),
        blockers: Vec::new(),
    };

    let derivation = native_host_unit_derivation(&unit, &source_closure, &options(dir.path()));

    assert_eq!(derivation.derivation.env.get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV).unwrap(), &package_name);
    assert_eq!(derivation.derivation.env.get(CARGO_PKG_VERSION_ENV).unwrap(), "1.2.3-alpha.1+build.5");
    assert_eq!(derivation.derivation.env.get(CARGO_PKG_VERSION_PRE_ENV).unwrap(), "alpha.1");
    assert_eq!(derivation.derivation.env.get(BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV).unwrap(), "hyphen_links");
    assert_eq!(
        derivation.derivation.env.get(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV).unwrap(),
        &normalize_path_string(&dir.path().join("hyphen-pkg"))
    );
    let child_env = build_script_child_env(
        &derivation,
        &RustUnitExecutionOptions {
            rustc: dir.path().join("rustc"),
            output_root: dir.path().join("unit-out"),
            compiler_policy: RustCompilerPolicySelection::default(),
            local_cache: None,
            wait_diagnostics: None,
        },
        &dir.path().join("out"),
        None,
        None,
    );
    assert_eq!(child_env.get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV).unwrap(), &package_name);
    assert_eq!(child_env.get(CARGO_PKG_VERSION_ENV).unwrap(), "1.2.3-alpha.1+build.5");
    assert_eq!(child_env.get(CARGO_PKG_VERSION_PRE_ENV).unwrap(), "alpha.1");
    assert_eq!(child_env.get(BUILD_SCRIPT_CARGO_MANIFEST_LINKS_ENV).unwrap(), "hyphen_links");
}

#[test]
fn build_script_target_cfg_env_derives_x86_64_linux_values() {
    let env = build_script_target_cfg_env("x86_64-unknown-linux-gnu");

    assert_eq!(env.get(CARGO_CFG_TARGET_ARCH_ENV).unwrap(), "x86_64");
    assert_eq!(env.get(CARGO_CFG_TARGET_VENDOR_ENV).unwrap(), "unknown");
    assert_eq!(env.get(CARGO_CFG_TARGET_OS_ENV).unwrap(), "linux");
    assert_eq!(env.get(CARGO_CFG_TARGET_ENV_ENV).unwrap(), "gnu");
    assert_eq!(env.get(CARGO_CFG_TARGET_FAMILY_ENV).unwrap(), "unix");
    assert_eq!(env.get(CARGO_CFG_TARGET_ENDIAN_ENV).unwrap(), "little");
    assert_eq!(env.get(CARGO_CFG_TARGET_POINTER_WIDTH_ENV).unwrap(), "64");
    assert_eq!(env.get(CARGO_CFG_TARGET_FEATURE_ENV).unwrap(), "fxsr,sse,sse2,x87");
    assert_eq!(env.get(CARGO_CFG_UNIX_ENV).unwrap(), "");
    assert!(!env.contains_key(CARGO_CFG_WINDOWS_ENV));
}

#[test]
fn build_script_target_cfg_env_uses_empty_env_for_wasm_unknown() {
    let env = build_script_target_cfg_env("wasm32-unknown-unknown");

    assert_eq!(env.get(CARGO_CFG_TARGET_ARCH_ENV).unwrap(), "wasm32");
    assert_eq!(env.get(CARGO_CFG_TARGET_VENDOR_ENV).unwrap(), "unknown");
    assert_eq!(env.get(CARGO_CFG_TARGET_OS_ENV).unwrap(), "unknown");
    assert_eq!(env.get(CARGO_CFG_TARGET_ENV_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_CFG_TARGET_FAMILY_ENV).unwrap(), "wasm");
    assert_eq!(env.get(CARGO_CFG_TARGET_POINTER_WIDTH_ENV).unwrap(), "32");
    assert!(!env.contains_key(CARGO_CFG_UNIX_ENV));
    assert!(!env.contains_key(CARGO_CFG_WINDOWS_ENV));
}

#[test]
fn build_script_profile_env_derives_build_override_defaults() {
    for profile in [
        DEFAULT_CARGO_PROFILE,
        CARGO_PROFILE_TEST,
        CARGO_PROFILE_RELEASE,
        CARGO_PROFILE_BENCH,
    ] {
        let env = build_script_profile_env(profile, false);

        assert_eq!(env.get(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), CARGO_OPT_LEVEL_DEBUG);
        assert_eq!(env.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_FALSE);
        assert_eq!(env.get(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), MANTLE_DETERMINISTIC_NUM_JOBS);
    }

    let dual_use_dev = build_script_profile_env(DEFAULT_CARGO_PROFILE, true);
    assert_eq!(dual_use_dev.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_TRUE);
}

#[test]
fn build_script_metadata_out_dir_is_scoped_by_output_root_and_unit_id() {
    let dir = TempDir::new().unwrap();
    let invocation_dir = dir.path().join("invocation");
    let first_root = dir.path().join("first-output");
    let second_root = dir.path().join("second-output");
    let first_unit = "unit:alpha/lib";
    let second_unit = "unit:beta/lib";

    let first = build_script_out_dir(&first_root, &invocation_dir, first_unit);
    let repeated = build_script_out_dir(&first_root, &invocation_dir, first_unit);
    let different_root = build_script_out_dir(&second_root, &invocation_dir, first_unit);
    let different_unit = build_script_out_dir(&first_root, &invocation_dir, second_unit);

    assert_eq!(first, repeated);
    assert!(first.starts_with(&first_root));
    assert!(first.ends_with(BUILD_SCRIPT_OUT_DIR_NAME));
    assert_ne!(first, different_root);
    assert_ne!(first, different_unit);
}

#[test]
fn compiler_policy_report_path_is_scoped_by_output_root_and_unit_id() {
    let dir = TempDir::new().unwrap();
    let first_root = dir.path().join("first-policy-output");
    let second_root = dir.path().join("second-policy-output");
    let first_unit =
        test_rust_derivation(0, "path+file://policy-a#policy-a@0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());
    let second_unit =
        test_rust_derivation(1, "path+file://policy-b#policy-b@0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());

    let first = compiler_policy_report_path(&first_root, &first_unit);
    let repeated = compiler_policy_report_path(&first_root, &first_unit);
    let different_root = compiler_policy_report_path(&second_root, &first_unit);
    let different_unit = compiler_policy_report_path(&first_root, &second_unit);

    assert_eq!(first, repeated);
    assert!(first.starts_with(&first_root));
    assert!(first.parent().unwrap().ends_with(COMPILER_POLICY_REPORT_DIR));
    assert_ne!(first, different_root);
    assert_ne!(first, different_unit);
}

#[test]
fn build_script_child_env_ignores_ambient_profile_env() {
    let output = Command::new(std::env::current_exe().expect("test binary path is available"))
        .arg("rust_plan::tests::build_script_profile_env_child_ignores_ambient_process_env_probe")
        .arg("--exact")
        .arg("--nocapture")
        .env(PROFILE_ENV_CHILD_PROBE_ENV, PROFILE_ENV_CHILD_PROBE_VALUE)
        .env(BUILD_SCRIPT_OPT_LEVEL_ENV, AMBIENT_OPT_LEVEL_VALUE)
        .env(BUILD_SCRIPT_DEBUG_ENV, AMBIENT_DEBUG_VALUE)
        .env(BUILD_SCRIPT_NUM_JOBS_ENV, AMBIENT_NUM_JOBS_VALUE)
        .output()
        .expect("child test process runs");

    assert!(
        output.status.success(),
        "child stdout:\n{}\nchild stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn build_script_profile_env_child_ignores_ambient_process_env_probe() {
    if std::env::var(PROFILE_ENV_CHILD_PROBE_ENV).as_deref() != Ok(PROFILE_ENV_CHILD_PROBE_VALUE) {
        return;
    }
    assert_eq!(std::env::var(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), AMBIENT_OPT_LEVEL_VALUE);
    assert_eq!(std::env::var(BUILD_SCRIPT_DEBUG_ENV).unwrap(), AMBIENT_DEBUG_VALUE);
    assert_eq!(std::env::var(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), AMBIENT_NUM_JOBS_VALUE);

    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("out");
    let mut unit = test_rust_derivation(0, "path+file://package#package@0.1.0", "custom-build", "host", Vec::new());
    unit.profile = CARGO_PROFILE_RELEASE.to_string();
    let options = RustUnitExecutionOptions {
        rustc: dir.path().join("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    };

    let env = build_script_child_env(&unit, &options, &out_dir, None, None);

    assert_eq!(env.get(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), CARGO_OPT_LEVEL_DEBUG);
    assert_eq!(env.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_FALSE);
    assert_eq!(env.get(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), MANTLE_DETERMINISTIC_NUM_JOBS);
    assert_ne!(env.get(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), AMBIENT_OPT_LEVEL_VALUE);
    assert_ne!(env.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), AMBIENT_DEBUG_VALUE);
    assert_ne!(env.get(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), AMBIENT_NUM_JOBS_VALUE);
}

#[test]
fn build_script_child_env_sets_tool_target_and_manifest_package_name() {
    let dir = TempDir::new().unwrap();
    let package_root = dir.path().join("hyphen-pkg");
    let source_path = package_root.join("build.rs");
    let out_dir = dir.path().join("out");
    let rustc_path = dir.path().join("bin/rustc");
    let target_triple = "wasm32-unknown-unknown".to_string();
    let package_name = "hyphen-pkg".to_string();
    let mut unit =
        test_rust_derivation(0, "path+file://hyphen-pkg#hyphen-pkg@0.1.0", "custom-build", "host", Vec::new());
    unit.target_name = "build-script-build".to_string();
    unit.profile = "release".to_string();
    unit.derivation.args = vec![
        "--crate-name".to_string(),
        "build_script_build".to_string(),
        source_path.display().to_string(),
    ];
    unit.derivation.env.insert(BUILD_SCRIPT_TARGET_ENV.to_string(), target_triple.clone());
    unit.derivation.env.insert(BUILD_SCRIPT_CARGO_PKG_NAME_ENV.to_string(), package_name.clone());
    unit.derivation.env.insert(CARGO_PKG_VERSION_ENV.to_string(), "9.8.7".to_string());
    let options = RustUnitExecutionOptions {
        rustc: rustc_path.clone(),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    };

    let root = build_script_package_root(&unit).expect("source path has package root");
    let env = build_script_child_env(&unit, &options, &out_dir, Some(&root), None);

    assert_eq!(root, package_root);
    assert_eq!(env.get(BUILD_SCRIPT_RUSTC_ENV).unwrap(), &normalize_path_string(&rustc_path));
    assert_eq!(env.get(BUILD_SCRIPT_TARGET_ENV).unwrap(), &target_triple);
    assert_eq!(env.get(BUILD_SCRIPT_HOST_ENV).unwrap(), &host_target_triple());
    assert_eq!(env.get(BUILD_SCRIPT_PROFILE_ENV).unwrap(), "release");
    assert_eq!(env.get(BUILD_SCRIPT_OUT_DIR_ENV).unwrap(), &normalize_path_string(&out_dir));
    assert_eq!(env.get(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV).unwrap(), &normalize_path_string(&package_root));
    assert_eq!(env.get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV).unwrap(), &package_name);
    assert_eq!(env.get(CARGO_PKG_VERSION_ENV).unwrap(), "9.8.7");
    assert_eq!(env.get(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), CARGO_OPT_LEVEL_DEBUG);
    assert_eq!(env.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_FALSE);
    assert_eq!(env.get(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), MANTLE_DETERMINISTIC_NUM_JOBS);
    assert_eq!(env.get(CARGO_CFG_TARGET_ARCH_ENV).unwrap(), "wasm32");
    assert_eq!(env.get(CARGO_CFG_TARGET_OS_ENV).unwrap(), "unknown");
    assert_eq!(env.get(CARGO_CFG_TARGET_ENV_ENV).unwrap(), "");
    assert_eq!(env.get(CARGO_CFG_TARGET_FAMILY_ENV).unwrap(), "wasm");
}

#[test]
fn build_script_child_env_omits_manifest_dir_without_source_arg() {
    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("out");
    let mut unit = test_rust_derivation(0, "path+file://package#package@0.1.0", "custom-build", "host", Vec::new());
    unit.derivation.args.clear();
    unit.derivation.env.clear();
    let options = RustUnitExecutionOptions {
        rustc: dir.path().join("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    };

    let env = build_script_child_env(&unit, &options, &out_dir, build_script_package_root(&unit).as_deref(), None);

    assert!(!env.contains_key(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV));
    assert_eq!(env.get(BUILD_SCRIPT_CARGO_PKG_NAME_ENV).unwrap(), &rust_crate_name(&unit.target_name));
    assert_eq!(env.get(BUILD_SCRIPT_TARGET_ENV).unwrap(), &host_target_triple());
    assert_eq!(env.get(BUILD_SCRIPT_PROFILE_ENV).unwrap(), DEFAULT_CARGO_PROFILE);
    assert_eq!(env.get(BUILD_SCRIPT_OPT_LEVEL_ENV).unwrap(), CARGO_OPT_LEVEL_DEBUG);
    assert_eq!(env.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_FALSE);
    assert_eq!(env.get(BUILD_SCRIPT_NUM_JOBS_ENV).unwrap(), MANTLE_DETERMINISTIC_NUM_JOBS);
}

#[test]
fn build_script_child_env_does_not_forward_compiler_guard_bypass_env() {
    let dir = TempDir::new().unwrap();
    let out_dir = dir.path().join("out");
    let mut unit =
        test_rust_derivation(0, "path+file://aws-lc-sys#aws-lc-sys@0.39.1", "custom-build", "host", Vec::new());
    unit.derivation.env.insert(BUILD_SCRIPT_HOST_ENV.to_string(), "spoofed-host".to_string());
    unit.derivation.env.insert("CC".to_string(), "/ambient/cc".to_string());
    unit.derivation.env.insert("CFLAGS".to_string(), "-Dbypass".to_string());
    let options = RustUnitExecutionOptions {
        rustc: dir.path().join("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    };

    let env = build_script_child_env(&unit, &options, &out_dir, None, None);

    assert_eq!(env.get(BUILD_SCRIPT_HOST_ENV).unwrap(), &host_target_triple());
    assert_ne!(env.get(BUILD_SCRIPT_HOST_ENV).unwrap(), "spoofed-host");
    assert!(!env.contains_key("CC"));
    assert!(!env.contains_key("CFLAGS"));
}

#[test]
fn rust_topology_child_env_rejects_ambient_compiler_guard_bypass_env() {
    let candidates = BTreeMap::from([
        ("CC".to_string(), OsString::from("/ambient/cc")),
        ("CFLAGS".to_string(), OsString::from("-Dbypass")),
        (BUILD_SCRIPT_HOST_ENV.to_string(), OsString::from("spoofed-host")),
        (BUILD_SCRIPT_TARGET_ENV.to_string(), OsString::from("spoofed-target")),
        (RUSTC_BOOTSTRAP_ENV.to_string(), OsString::from("1")),
    ]);

    let allowed = allowed_rust_topology_compile_env(&candidates);

    assert!(!allowed.contains_key("CC"));
    assert!(!allowed.contains_key("CFLAGS"));
    assert!(!allowed.contains_key(BUILD_SCRIPT_HOST_ENV));
    assert!(!allowed.contains_key(BUILD_SCRIPT_TARGET_ENV));
    assert_eq!(allowed.get(RUSTC_BOOTSTRAP_ENV), Some(&OsString::from("1")));
}

#[test]
fn aws_lc_memcmp_guard_failure_becomes_stable_compiler_guard_blocker() {
    let mut unit = test_rust_derivation(
        0,
        "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1",
        "custom-build",
        "host",
        Vec::new(),
    );
    unit.derivation
        .env
        .insert(BUILD_SCRIPT_CARGO_PKG_NAME_ENV.to_string(), AWS_LC_SYS_PACKAGE_NAME.to_string());
    let diagnostic = "### COMPILER BUG DETECTED ###\nmemcmp related bug reported in https://gcc.gnu.org/bugzilla/show_bug.cgi?id=95189";
    let route = test_c_compiler_route();

    let blocker = build_script_run_failure_blocker(&unit, diagnostic, Some(&route));

    assert_eq!(blocker.class, UNSUPPORTED_COMPILER_GUARD_BLOCKER_CLASS);
    assert!(blocker.message.contains(AWS_LC_SYS_PACKAGE_NAME));
    assert!(blocker.message.contains("selected_compiler"));
    assert!(blocker.message.contains("source-root-receipt"));
    assert!(blocker.message.contains(TEST_DIGEST_A));
    assert!(blocker.message.contains(AWS_LC_MEMCMP_GUARD_BANNER));
    assert!(blocker.message.contains(AWS_LC_MEMCMP_GUARD_BUG_ID));
}

#[test]
fn non_aws_lc_guard_text_stays_plain_build_script_failure() {
    let unit = test_rust_derivation(0, "path+file://other#other@0.1.0", "custom-build", "host", Vec::new());
    let diagnostic = "### COMPILER BUG DETECTED ###\nmemcmp related bug reported in bug 95189";

    let blocker = build_script_run_failure_blocker(&unit, diagnostic, Some(&test_c_compiler_route()));

    assert_eq!(blocker.class, BUILD_SCRIPT_RUN_FAILED_BLOCKER_CLASS);
    assert_eq!(blocker.message, diagnostic);
}

#[test]
fn source_built_c_compiler_route_json_validates_receipt_bound_identity() {
    let route = test_c_compiler_route();
    let text = serde_json::to_string(&route).unwrap();

    let parsed = source_built_c_compiler_route_from_json(&text).unwrap().unwrap();

    assert_eq!(parsed, route);
    assert_eq!(parsed.role, crate::source_toolchain_closure::ToolchainRole::CCompiler);
    assert_eq!(parsed.build_receipt.digest_blake3, TEST_DIGEST_C);
}

#[test]
fn source_built_c_compiler_route_json_rejects_non_compiler_route() {
    let mut route = test_c_compiler_route();
    route.role = crate::source_toolchain_closure::ToolchainRole::Linker;
    let text = serde_json::to_string(&route).unwrap();

    let blocker = source_built_c_compiler_route_from_json(&text).unwrap_err();

    assert_eq!(blocker.class, "source-built-c-compiler-route-invalid");
    assert!(blocker.message.contains("CCompiler"));
}

#[test]
fn build_script_metadata_success_receipt_records_selected_compiler_route() {
    let dir = TempDir::new().unwrap();
    let stdout = b"cargo:include=/tmp/aws-lc/include\n";
    let metadata = parse_build_script_metadata(std::str::from_utf8(stdout).unwrap(), dir.path()).unwrap();
    let unit = test_rust_derivation(0, "path+file://aws-lc-sys#aws-lc-sys@0.39.1", "custom-build", "host", Vec::new());
    let route = test_c_compiler_route();

    let receipt = build_script_metadata_run_receipt(&unit, metadata, Vec::new(), stdout, Some(route.clone()));

    assert_eq!(receipt.execution_status, "success");
    assert_eq!(receipt.selected_c_compiler, Some(route));
    assert!(receipt.blocker.is_none());
}

#[test]
fn parse_build_script_metadata_captures_link_metadata() {
    let dir = TempDir::new().unwrap();
    let stdout = "cargo:include=/tmp/aws-lc/include\ncargo:libcrypto=aws_lc_0_39_1_crypto\ncargo:warning=ignored\ncargo:rustc-check-cfg=cfg(universal)\n";

    let metadata = parse_build_script_metadata(stdout, dir.path()).expect("metadata parses");

    assert_eq!(metadata.metadata.get("include").unwrap(), "/tmp/aws-lc/include");
    assert_eq!(metadata.metadata.get("libcrypto").unwrap(), "aws_lc_0_39_1_crypto");
    assert!(!metadata.metadata.contains_key("warning"));
    assert!(!metadata.metadata.contains_key("rustc-check-cfg"));
}

#[test]
fn parse_build_script_metadata_accepts_bounded_link_lib_forms() {
    let dir = TempDir::new().unwrap();
    let stdout = "cargo:rustc-link-lib=stdc++\ncargo:rustc-link-lib=static=aws_lc_0_39_1_crypto\ncargo:rustc-link-lib=static:+whole-archive,-bundle=crypto_core\n";

    let metadata = parse_build_script_metadata(stdout, dir.path()).expect("metadata parses");

    assert_eq!(metadata.rustc_link_lib, vec![
        "static:+whole-archive,-bundle=crypto_core".to_string(),
        "static=aws_lc_0_39_1_crypto".to_string(),
        "stdc++".to_string(),
    ]);
    assert!(metadata.rustc_link_search.is_empty());
}

#[test]
fn parse_build_script_metadata_rejects_unsafe_link_lib_forms() {
    let dir = TempDir::new().unwrap();
    let cases = [
        ("cargo:rustc-link-lib=shared=crypto\n", "unsupported rustc-link-lib kind"),
        (
            "cargo:rustc-link-lib=static:/tmp/libcrypto.a\n",
            "rustc-link-lib renames and comma-separated names are not supported",
        ),
        ("cargo:rustc-link-lib=static:whole-archive=crypto\n", "rustc-link-lib modifier must be a safe token"),
        (
            "cargo:rustc-link-lib=static=crypto:renamed\n",
            "rustc-link-lib renames and comma-separated names are not supported",
        ),
        ("cargo:rustc-link-lib=static=/tmp/libcrypto.a\n", "rustc-link-lib name must be a safe token"),
    ];

    for (stdout, expected) in cases {
        let err = parse_build_script_metadata(stdout, dir.path()).unwrap_err();
        assert_eq!(err.class, "malformed-build-script-metadata");
        assert!(err.message.contains(expected), "unexpected error: {}", err.message);
    }
}

#[test]
fn parse_build_script_metadata_rejects_bad_custom_key() {
    let dir = TempDir::new().unwrap();
    let stdout = "cargo:bad.key=value\n";

    let err = parse_build_script_metadata(stdout, dir.path()).unwrap_err();

    assert_eq!(err.class, "malformed-build-script-metadata");
    assert!(err.message.contains("metadata key"));
}

#[test]
fn bind_build_script_metadata_adds_dep_env_for_linked_dependency() {
    let mut unit =
        test_rust_derivation(0, "path+file://aws-lc-rs#aws-lc-rs@1.16.2", "custom-build", "host", Vec::new());
    unit.metadata_dependencies.push(BuildScriptMetadataDependency {
        package_id: "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.0".to_string(),
        links: "aws_lc_0_39_1".to_string(),
        producer_unit_id: None,
    });
    let mut metadata = BTreeMap::new();
    metadata.insert(
        "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.0".to_string(),
        BuildScriptMetadataSummary {
            out_dir: "/tmp/out".to_string(),
            rustc_cfg: Vec::new(),
            rustc_env: BTreeMap::new(),
            rustc_link_lib: Vec::new(),
            rustc_link_search: Vec::new(),
            rerun_if_changed: Vec::new(),
            metadata: BTreeMap::from([("include".to_string(), "/tmp/aws-lc/include".to_string())]),
            digest_blake3: "digest".to_string(),
        },
    );

    let bound = bind_all_build_script_metadata(&unit, &metadata).expect("metadata binds");

    assert_eq!(bound.derivation.env.get("DEP_AWS_LC_0_39_1_INCLUDE").unwrap(), "/tmp/aws-lc/include");
    assert!(!bound.derivation.env.contains_key("DEP_AWS_LC_0_39_1_MISSING"));
}

#[test]
fn rust_topology_child_env_preserves_non_empty_inherited_path() {
    let mut explicit = BTreeMap::new();
    explicit.insert("TARGET".to_string(), "x86_64-unknown-linux-gnu".to_string());

    let env = rust_topology_child_env(&explicit, Some(OsString::from("/tool/bin:/bash/bin")), &BTreeMap::new());

    assert_eq!(env.get(RUST_TOPOLOGY_TOOL_PATH_ENV), Some(&OsString::from("/tool/bin:/bash/bin")));
    assert_eq!(env.get("TARGET"), Some(&OsString::from("x86_64-unknown-linux-gnu")));
}

#[test]
fn rust_topology_child_env_omits_empty_inherited_path() {
    let explicit = BTreeMap::new();

    let env = rust_topology_child_env(&explicit, Some(OsString::new()), &BTreeMap::new());

    assert!(!env.contains_key(RUST_TOPOLOGY_TOOL_PATH_ENV));
    assert!(env.is_empty());
}

#[test]
fn rust_topology_child_env_prefers_explicit_derivation_path() {
    let mut explicit = BTreeMap::new();
    explicit.insert(RUST_TOPOLOGY_TOOL_PATH_ENV.to_string(), "/derivation/bin".to_string());

    let env = rust_topology_child_env(&explicit, Some(OsString::from("/caller/bin")), &BTreeMap::new());

    assert_eq!(env.get(RUST_TOPOLOGY_TOOL_PATH_ENV), Some(&OsString::from("/derivation/bin")));
    assert_eq!(env.len(), 1usize);
}

#[test]
fn rust_topology_child_env_forwards_allowlisted_compile_env() {
    let explicit = BTreeMap::new();
    let inherited_compile_env = BTreeMap::from([
        (SNIX_BUILD_SANDBOX_SHELL_ENV.to_string(), OsString::from("/nix/store/static-busybox/bin/busybox")),
        (RUSTC_BOOTSTRAP_ENV.to_string(), OsString::from("1")),
    ]);

    let env = rust_topology_child_env(&explicit, None, &inherited_compile_env);

    assert_eq!(
        env.get(SNIX_BUILD_SANDBOX_SHELL_ENV),
        Some(&OsString::from("/nix/store/static-busybox/bin/busybox"))
    );
    assert_eq!(env.get(RUSTC_BOOTSTRAP_ENV), Some(&OsString::from("1")));
    assert_eq!(env.len(), 2usize);
}

#[test]
fn rust_topology_child_env_prefers_explicit_compile_env() {
    let mut explicit = BTreeMap::new();
    explicit.insert(SNIX_BUILD_SANDBOX_SHELL_ENV.to_string(), "/explicit/busybox".to_string());
    let inherited_compile_env =
        BTreeMap::from([(SNIX_BUILD_SANDBOX_SHELL_ENV.to_string(), OsString::from("/ambient/busybox"))]);

    let env = rust_topology_child_env(&explicit, None, &inherited_compile_env);

    assert_eq!(env.get(SNIX_BUILD_SANDBOX_SHELL_ENV), Some(&OsString::from("/explicit/busybox")));
    assert_eq!(env.len(), 1usize);
}

#[test]
fn allowed_rust_topology_compile_env_rejects_unrelated_ambient_env() {
    let candidates = BTreeMap::from([
        (SNIX_BUILD_SANDBOX_SHELL_ENV.to_string(), OsString::from("/busybox")),
        (RUSTC_BOOTSTRAP_ENV.to_string(), OsString::from("1")),
        ("LD_PRELOAD".to_string(), OsString::from("/tmp/inject.so")),
        ("SECRET_TOKEN".to_string(), OsString::from("do-not-forward")),
    ]);

    let env = allowed_rust_topology_compile_env(&candidates);

    assert_eq!(env.get(SNIX_BUILD_SANDBOX_SHELL_ENV), Some(&OsString::from("/busybox")));
    assert_eq!(env.get(RUSTC_BOOTSTRAP_ENV), Some(&OsString::from("1")));
    assert!(!env.contains_key("LD_PRELOAD"));
    assert!(!env.contains_key("SECRET_TOKEN"));
    assert_eq!(env.len(), 2usize);
}

#[test]
fn host_dependency_topology_accepts_proc_macro_host_producer() {
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#consumer@0.1.0";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#rustversion@1.0.22";
    let graph = test_unit_derivation_graph(vec![
        test_rust_derivation(0, host_consumer_id, "custom-build", "host", vec![test_dependency_artifact(
            proc_macro_id,
            "rustversion",
        )]),
        test_rust_derivation(1, proc_macro_id, "proc-macro", "host", Vec::new()),
    ]);
    let mut proc_macro_producers = BTreeMap::new();
    proc_macro_producers.insert(proc_macro_id.to_string(), 1usize);

    let plan = plan_host_dependency_topology(
        &[0usize, 1usize],
        &BTreeMap::new(),
        &proc_macro_producers,
        &BTreeMap::new(),
        &graph,
    )
    .unwrap();

    assert!(plan.target_dependency_indices.is_empty());
    assert_eq!(plan.host_edges.get(&0).cloned().unwrap_or_default(), vec![1usize]);
    assert!(plan.host_edges.get(&1).cloned().unwrap_or_default().is_empty());
}

#[test]
fn host_dependency_topology_accepts_target_lib_producer() {
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#consumer@0.1.0";
    let target_lib_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let graph = test_unit_derivation_graph(vec![
        test_rust_derivation(0, target_lib_id, "lib", "target", Vec::new()),
        test_rust_derivation(1, host_consumer_id, "custom-build", "host", vec![test_dependency_artifact(
            target_lib_id,
            "cc",
        )]),
    ]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(target_lib_id.to_string(), 0usize);

    let plan =
        plan_host_dependency_topology(&[1usize], &lib_producers, &BTreeMap::new(), &BTreeMap::new(), &graph).unwrap();

    assert_eq!(plan.target_dependency_indices.iter().copied().collect::<Vec<_>>(), vec![0usize]);
    assert_eq!(plan.host_edges.get(&1).cloned().unwrap_or_default(), vec![0usize]);
}

#[test]
fn bind_all_host_artifacts_adds_proc_macro_extern_without_dependency_placeholder() {
    let dir = TempDir::new().unwrap();
    let target_id = "registry+https://github.com/rust-lang/crates.io-index#darling@0.20.11";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#darling_macro@0.20.11";
    let produced_path = dir.path().join("libdarling_macro.so");
    std::fs::write(&produced_path, b"proc-macro").unwrap();
    let mut unit = test_rust_derivation(0, target_id, "lib", "target", Vec::new());
    unit.target_name = "darling".to_string();
    unit.derivation.args = vec!["--crate-name".to_string(), "darling".to_string()];
    let host_artifact = RustHostArtifact {
        package_id: proc_macro_id.to_string(),
        target_name: "darling_macro".to_string(),
        target_kind: "proc-macro".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:darling_macro".to_string(),
        metadata_digest_blake3: None,
    };
    unit.derivation.inputs = vec![host_artifact.artifact.clone()];
    unit.consumed_host_artifacts = vec![host_artifact];
    let mut produced_host_artifacts = BTreeMap::new();
    produced_host_artifacts.insert(proc_macro_id.to_string(), produced_path.clone());
    let produced_path_string = normalize_path_string(&produced_path);

    let bound = bind_all_host_artifacts(&unit, &produced_host_artifacts).unwrap();

    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("darling_macro={produced_path_string}")
    ));
    assert!(bound.derivation.inputs.contains(&produced_path_string));
    assert_eq!(bound.consumed_host_artifacts[0].artifact, produced_path_string);
    assert!(bound.dependency_artifacts.is_empty());
    assert_ne!(bound.rustc_args_digest_blake3, unit.rustc_args_digest_blake3);
}

#[test]
fn bind_target_unit_artifacts_adds_proc_macro_search_path_for_transitive_metadata() {
    let dir = TempDir::new().unwrap();
    let target_id = "registry+https://github.com/rust-lang/crates.io-index#derive_builder_core@0.20.2";
    let darling_id = "registry+https://github.com/rust-lang/crates.io-index#darling@0.20.11";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#darling_macro@0.20.11";
    let darling_path = dir.path().join("libdarling.rlib");
    let proc_macro_path = dir.path().join("proc-macros/libdarling_macro.so");
    std::fs::create_dir_all(proc_macro_path.parent().unwrap()).unwrap();
    std::fs::write(&darling_path, b"darling").unwrap();
    std::fs::write(&proc_macro_path, b"darling-macro").unwrap();
    let mut unit =
        test_rust_derivation(0, target_id, "lib", "target", vec![test_dependency_artifact(darling_id, "darling")]);
    unit.target_name = "derive_builder_core".to_string();
    unit.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("darling=artifact:{darling_id}:darling"),
    ];
    let mut produced_target_artifacts = BTreeMap::new();
    produced_target_artifacts.insert(darling_id.to_string(), darling_path.clone());
    let mut produced_proc_macro_artifacts = BTreeMap::new();
    produced_proc_macro_artifacts.insert(proc_macro_id.to_string(), proc_macro_path.clone());
    let proc_macro_search_path = format!("dependency={}", normalize_path_string(proc_macro_path.parent().unwrap()));

    let bound = bind_target_unit_artifacts(
        &unit,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &produced_target_artifacts,
        &produced_proc_macro_artifacts,
    )
    .unwrap();

    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("darling={}", normalize_path_string(&darling_path))
    ));
    assert!(has_ordered_arg_pair(&bound.derivation.args, "-L", &proc_macro_search_path));
    assert!(!has_rustc_extern_arg(&bound.derivation.args, "darling_macro"));
    assert_ne!(bound.rustc_args_digest_blake3, unit.rustc_args_digest_blake3);
}

#[test]
fn append_all_produced_dependency_search_paths_keeps_duplicate_package_variant_dirs() {
    let dir = TempDir::new().unwrap();
    let earlier_variant = dir.path().join("variant-a/libcrunch_attestation_core.rlib");
    let later_variant = dir.path().join("variant-b/libcrunch_attestation_core.rlib");
    std::fs::create_dir_all(earlier_variant.parent().unwrap()).unwrap();
    std::fs::create_dir_all(later_variant.parent().unwrap()).unwrap();
    std::fs::write(&earlier_variant, b"earlier").unwrap();
    std::fs::write(&later_variant, b"later").unwrap();
    let unit_index = 0usize;
    let expected_search_path_count = 2usize;
    let mut unit = test_rust_derivation(
        unit_index,
        "path+file:///workspace/duplicate-variant-crate#0.1.0",
        "lib",
        "target",
        Vec::new(),
    );
    let earlier_search_path =
        format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(earlier_variant.parent().unwrap()));
    let later_search_path =
        format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(later_variant.parent().unwrap()));
    unit.derivation.args = vec![RUSTC_LINK_SEARCH_FLAG.to_string(), earlier_search_path.clone()];
    let original_digest = unit.rustc_args_digest_blake3.clone();

    append_all_produced_dependency_search_paths(&mut unit, &[earlier_variant.clone(), later_variant], &[]);

    assert!(has_ordered_arg_pair(&unit.derivation.args, RUSTC_LINK_SEARCH_FLAG, &earlier_search_path));
    assert!(has_ordered_arg_pair(&unit.derivation.args, RUSTC_LINK_SEARCH_FLAG, &later_search_path));
    assert_eq!(rustc_dependency_search_args(&unit.derivation.args).len(), expected_search_path_count);
    assert_ne!(unit.rustc_args_digest_blake3, original_digest);
}

#[test]
fn unit_dependency_artifacts_preserve_selected_cargo_unit_id() {
    let package_id = "same-package";
    let crate_name = rust_crate_name(package_id);
    let units = vec![
        serde_json::json!({
            "pkg_id": package_id,
            "target": {
                "name": package_id,
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": "/same/src/lib.rs",
                "edition": "2021"
            },
            "mode": "build",
            "features": ["default"],
            "deps": []
        }),
        serde_json::json!({
            "pkg_id": package_id,
            "target": {
                "name": package_id,
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": "/same/src/lib.rs",
                "edition": "2021"
            },
            "mode": "build",
            "features": ["alt"],
            "deps": []
        }),
        serde_json::json!({
            "pkg_id": "consumer",
            "target": {
                "name": "consumer",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": "/consumer/src/lib.rs",
                "edition": "2021"
            },
            "mode": "build",
            "deps": [{"index": 1, "extern_crate_name": crate_name}]
        }),
    ];

    let artifacts = unit_dependency_artifacts(&units[2], &units);

    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0].producer_unit_id,
        Some(rust_unit_id(RustUnitIdInputs {
            index: 1,
            package_id,
            target_name: package_id,
            target_kind: "lib",
            mode: "build",
        }))
    );
    assert_ne!(
        artifacts[0].producer_unit_id,
        Some(rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id,
            target_name: package_id,
            target_kind: "lib",
            mode: "build",
        }))
    );
}

#[test]
fn unit_dependency_artifacts_skip_host_producer_edges() {
    let package_id = "path+file:///workspace/build-link-crate#0.1.0";
    let units = vec![
        serde_json::json!({
            "pkg_id": package_id,
            "target": {
                "name": "build-script-build",
                "kind": ["custom-build"],
                "crate_types": ["bin"],
                "src_path": "/workspace/build-link-crate/build.rs",
                "edition": "2021"
            },
            "mode": "build",
            "deps": []
        }),
        serde_json::json!({
            "pkg_id": package_id,
            "target": {
                "name": "build-link-crate",
                "kind": ["bin"],
                "crate_types": ["bin"],
                "src_path": "/workspace/build-link-crate/src/main.rs",
                "edition": "2021"
            },
            "mode": "build",
            "deps": [{"index": 0, "extern_crate_name": "build_script_build"}]
        }),
    ];

    let artifacts = unit_dependency_artifacts(&units[1], &units);

    assert!(artifacts.is_empty());
    assert_eq!(dependency_producer_target_kind(&units[1]["deps"][0], &units), Some("custom-build".to_string()));
}

#[test]
fn native_unit_graph_uses_stable_native_unit_identity() {
    let package_id = "same-package";
    let mut package = test_native_package(package_id, package_id, "lib", Vec::new());
    package.selected_features = vec!["alt".to_string(), "default".to_string()];
    let package_planning = test_package_planning(vec![package.clone()]);
    let source_closure = test_source_closure(&[package]);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(Path::new("/test"))
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": package_id,
                "target": {
                    "name": package_id,
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "src_path": "/test/same-package/src/lib.rs",
                    "edition": "2021"
                },
                "mode": "build",
                "features": ["default"],
                "deps": []
            },
            {
                "pkg_id": package_id,
                "target": {
                    "name": package_id,
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "src_path": "/test/same-package/src/lib.rs",
                    "edition": "2021"
                },
                "mode": "build",
                "features": ["alt"],
                "deps": []
            }
        ]
    });
    let reversed_unit_graph = serde_json::json!({
        "units": unit_graph["units"].as_array().unwrap().iter().rev().cloned().collect::<Vec<_>>()
    });

    let native_graph =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let reversed_native_graph =
        summarize_native_unit_graph_planning(&reversed_unit_graph, &source_closure, &package_planning, &plan_options)
            .unwrap();

    assert!(native_graph.ready, "{:#?}", native_graph.blockers);
    assert_eq!(native_graph.units.len(), 1);
    assert_eq!(native_graph.units[0].unit_id, reversed_native_graph.units[0].unit_id);
    assert!(native_graph.units[0].unit_id.starts_with("native:"));
    assert_ne!(
        native_graph.units[0].unit_id,
        rust_unit_id(RustUnitIdInputs {
            index: 0,
            package_id,
            target_name: package_id,
            target_kind: "lib",
            mode: "build",
        })
    );
    assert_eq!(native_graph.units[0].selected_features, vec!["alt".to_string(), "default".to_string()]);
}

#[test]
fn target_dependency_producer_index_uses_selected_unit_variant() {
    let package_id = "same-package";
    let first_index = 0usize;
    let selected_index = 1usize;
    let first_unit = test_rust_derivation(first_index, package_id, "lib", "target", Vec::new());
    let selected_unit = test_rust_derivation(selected_index, package_id, "lib", "target", Vec::new());
    let dependency = RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: rust_crate_name(package_id),
        producer_unit_id: Some(selected_unit.unit_id.clone()),
        artifact: format!("artifact:{package_id}:{}", rust_crate_name(package_id)),
    };
    let graph = test_unit_derivation_graph(vec![first_unit, selected_unit]);
    let unit_indices_by_id = rust_unit_indices_by_id(&graph);
    let mut package_first_lib_producers = BTreeMap::new();
    package_first_lib_producers.insert(package_id.to_string(), first_index);

    let producer_index =
        target_dependency_producer_index(&dependency, &graph, &unit_indices_by_id, &package_first_lib_producers)
            .unwrap();

    assert_eq!(producer_index, selected_index);
    assert_ne!(producer_index, package_first_lib_producers[package_id]);
}

#[test]
fn bind_dependency_artifacts_uses_selected_unit_variant() {
    let dir = TempDir::new().unwrap();
    let package_id = "same-package";
    let crate_name = rust_crate_name(package_id);
    let earlier_path = dir.path().join("variant-a/libsame_package.rlib");
    let selected_path = dir.path().join("variant-b/libsame_package.rlib");
    std::fs::create_dir_all(earlier_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(selected_path.parent().unwrap()).unwrap();
    std::fs::write(&earlier_path, b"earlier").unwrap();
    std::fs::write(&selected_path, b"selected").unwrap();
    let earlier_unit = test_rust_derivation(0, package_id, "lib", "target", Vec::new());
    let selected_unit = test_rust_derivation(1, package_id, "lib", "target", Vec::new());
    let placeholder = format!("artifact:{package_id}:{crate_name}");
    let dependency = RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: crate_name.clone(),
        producer_unit_id: Some(selected_unit.unit_id.clone()),
        artifact: placeholder.clone(),
    };
    let mut consumer = test_rust_derivation(2, "consumer", "lib", "target", vec![dependency]);
    consumer.derivation.inputs = vec![placeholder.clone()];
    consumer.derivation.args = vec![RUSTC_EXTERN_FLAG.to_string(), format!("{crate_name}={placeholder}")];
    let mut index = ProducedArtifactIndex::default();
    index.record_unit(&earlier_unit, earlier_path.clone());
    index.record_unit(&selected_unit, selected_path.clone());

    let bound = bind_all_dependency_artifacts_with_index(&consumer, &index).unwrap();

    let selected_path_string = normalize_path_string(&selected_path);
    let earlier_path_string = normalize_path_string(&earlier_path);
    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("{crate_name}={selected_path_string}")
    ));
    assert!(bound.derivation.inputs.contains(&selected_path_string));
    assert!(!bound.derivation.args.iter().any(|arg| arg.contains(&earlier_path_string)));
    assert!(!bound.derivation.inputs.contains(&earlier_path_string));
}

#[test]
fn package_only_dependency_artifacts_fail_on_ambiguous_unit_variants() {
    let dir = TempDir::new().unwrap();
    let package_id = "same-package";
    let crate_name = rust_crate_name(package_id);
    let first_path = dir.path().join("variant-a/libsame_package.rlib");
    let second_path = dir.path().join("variant-b/libsame_package.rlib");
    std::fs::create_dir_all(first_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(second_path.parent().unwrap()).unwrap();
    std::fs::write(&first_path, b"first").unwrap();
    std::fs::write(&second_path, b"second").unwrap();
    let first_unit = test_rust_derivation(0, package_id, "lib", "target", Vec::new());
    let second_unit = test_rust_derivation(1, package_id, "lib", "target", Vec::new());
    let dependency = test_dependency_artifact(package_id, &crate_name);
    let mut consumer = test_rust_derivation(2, "consumer", "lib", "target", vec![dependency]);
    consumer.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("{crate_name}=artifact:{package_id}:{crate_name}"),
    ];
    let mut index = ProducedArtifactIndex::default();
    index.record_unit(&first_unit, first_path);
    index.record_unit(&second_unit, second_path);

    let blocker = bind_all_dependency_artifacts_with_index(&consumer, &index).unwrap_err();

    assert_eq!(blocker.class, "ambiguous-dependency-producer");
    assert!(blocker.message.contains("package-only producer candidates"));
}

#[test]
fn package_only_dependency_artifacts_bind_single_renamed_crate_candidate() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#lock_api@0.4.14";
    let produced_crate_name = "lock_api";
    let dependency_crate_name = "lock_api_crate";
    let produced_path = dir.path().join("liblock_api.rlib");
    std::fs::write(&produced_path, b"lock-api").unwrap();
    let producer = test_rust_derivation(0, package_id, "lib", "target", Vec::new());
    let placeholder = format!("artifact:{package_id}:{dependency_crate_name}");
    let dependency = RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: dependency_crate_name.to_string(),
        producer_unit_id: None,
        artifact: placeholder.clone(),
    };
    let mut consumer = test_rust_derivation(1, "consumer", "lib", "target", vec![dependency]);
    consumer.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("{dependency_crate_name}={placeholder}"),
    ];
    consumer.derivation.inputs = vec![placeholder];
    let mut index = ProducedArtifactIndex::default();
    index.record_unit(&producer, produced_path.clone());

    let bound = bind_all_dependency_artifacts_with_index(&consumer, &index).unwrap();

    let produced_path_string = normalize_path_string(&produced_path);
    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("{dependency_crate_name}={produced_path_string}")
    ));
    assert!(
        !bound
            .derivation
            .args
            .iter()
            .any(|arg| arg.contains(produced_crate_name) && !arg.contains(dependency_crate_name))
    );
}

#[test]
fn selected_dependency_search_paths_follow_unit_variant_closure_only() {
    let dir = TempDir::new().unwrap();
    let producer_package = "same-package";
    let leaf_package = "leaf-package";
    let producer_crate_name = rust_crate_name(producer_package);
    let leaf_crate_name = rust_crate_name(leaf_package);
    let proc_macro_package = "macro-package";
    let selected_path = dir.path().join("selected/libsame_package.rlib");
    let unrelated_path = dir.path().join("unrelated/libsame_package.rlib");
    let leaf_path = dir.path().join("leaf/libleaf_package.rlib");
    let proc_macro_path = dir.path().join("macro/libmacro_package.so");
    for path in [&selected_path, &unrelated_path, &leaf_path, &proc_macro_path] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"artifact").unwrap();
    }
    let leaf_unit = test_rust_derivation(0, leaf_package, "lib", "target", Vec::new());
    let leaf_dependency = RustDependencyArtifact {
        package_id: leaf_package.to_string(),
        name: leaf_crate_name,
        producer_unit_id: Some(leaf_unit.unit_id.clone()),
        artifact: format!("artifact:{leaf_package}:{}", rust_crate_name(leaf_package)),
    };
    let proc_macro_unit = test_rust_derivation(4, proc_macro_package, "proc-macro", "host", Vec::new());
    let mut selected_unit = test_rust_derivation(1, producer_package, "lib", "target", vec![leaf_dependency]);
    selected_unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: proc_macro_package.to_string(),
        target_name: proc_macro_package.to_string(),
        target_kind: "proc-macro".to_string(),
        producer_unit_id: Some(proc_macro_unit.unit_id.clone()),
        artifact: format!("host-artifact:{proc_macro_package}:proc-macro"),
        metadata_digest_blake3: None,
    }];
    let unrelated_unit = test_rust_derivation(2, producer_package, "lib", "target", Vec::new());
    let producer_dependency = RustDependencyArtifact {
        package_id: producer_package.to_string(),
        name: producer_crate_name.clone(),
        producer_unit_id: Some(selected_unit.unit_id.clone()),
        artifact: format!("artifact:{producer_package}:{producer_crate_name}"),
    };
    let mut consumer = test_rust_derivation(3, "consumer", "lib", "target", vec![producer_dependency]);
    let graph = test_unit_derivation_graph(vec![
        leaf_unit.clone(),
        selected_unit.clone(),
        unrelated_unit.clone(),
        consumer.clone(),
        proc_macro_unit.clone(),
    ]);
    let mut index = ProducedArtifactIndex::default();
    index.record_unit(&leaf_unit, leaf_path.clone());
    index.record_unit(&selected_unit, selected_path.clone());
    index.record_unit(&unrelated_unit, unrelated_path.clone());
    index.record_unit(&proc_macro_unit, proc_macro_path.clone());

    append_selected_dependency_search_paths(&mut consumer, &graph, &index).unwrap();

    let selected_search =
        format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(selected_path.parent().unwrap()));
    let leaf_search = format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(leaf_path.parent().unwrap()));
    let unrelated_search =
        format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(unrelated_path.parent().unwrap()));
    let proc_macro_search =
        format!("{RUSTC_DEPENDENCY_SEARCH_PREFIX}{}", normalize_path_string(proc_macro_path.parent().unwrap()));
    assert!(has_ordered_arg_pair(&consumer.derivation.args, RUSTC_LINK_SEARCH_FLAG, &selected_search));
    assert!(has_ordered_arg_pair(&consumer.derivation.args, RUSTC_LINK_SEARCH_FLAG, &leaf_search));
    assert!(has_ordered_arg_pair(&consumer.derivation.args, RUSTC_LINK_SEARCH_FLAG, &proc_macro_search));
    assert!(!has_ordered_arg_pair(&consumer.derivation.args, RUSTC_LINK_SEARCH_FLAG, &unrelated_search));
}

#[test]
fn bind_all_host_artifacts_does_not_add_extern_for_custom_build_artifact() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#serde_core@1.0.228";
    let produced_path = dir.path().join("build_script_build");
    std::fs::write(&produced_path, b"build-script").unwrap();
    let mut unit = test_rust_derivation(0, package_id, "lib", "target", Vec::new());
    let host_artifact = RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        target_kind: "custom-build".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:build-script".to_string(),
        metadata_digest_blake3: None,
    };
    unit.derivation.inputs = vec![host_artifact.artifact.clone()];
    unit.consumed_host_artifacts = vec![host_artifact];
    let mut produced_host_artifacts = BTreeMap::new();
    produced_host_artifacts.insert(package_id.to_string(), produced_path.clone());
    let produced_path_string = normalize_path_string(&produced_path);

    let bound = bind_all_host_artifacts(&unit, &produced_host_artifacts).unwrap();

    assert!(bound.derivation.inputs.contains(&produced_path_string));
    assert_eq!(bound.consumed_host_artifacts[0].artifact, produced_path_string);
    assert!(!has_rustc_extern_arg(&bound.derivation.args, "build_script_build"));
    assert_eq!(bound.dependency_artifacts, Vec::<RustDependencyArtifact>::new());
}

#[test]
fn bind_all_host_artifacts_rewrites_custom_build_main_alias_placeholder() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1";
    let produced_path = dir.path().join(BUILD_SCRIPT_BUILD_CRATE_NAME);
    std::fs::write(&produced_path, b"build-script").unwrap();
    let dependency = RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: BUILD_SCRIPT_MAIN_CRATE_NAME.to_string(),
        producer_unit_id: None,
        artifact: format!("artifact:{package_id}:{BUILD_SCRIPT_MAIN_CRATE_NAME}"),
    };
    let mut unit = test_rust_derivation(0, package_id, "lib", "target", vec![dependency.clone()]);
    unit.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("{BUILD_SCRIPT_MAIN_CRATE_NAME}={}", dependency.artifact),
    ];
    unit.derivation.inputs = vec![dependency.artifact.clone(), "host-artifact:build-script".to_string()];
    unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        target_kind: "custom-build".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:build-script".to_string(),
        metadata_digest_blake3: None,
    }];
    let mut produced_host_artifacts = BTreeMap::new();
    produced_host_artifacts.insert(package_id.to_string(), produced_path.clone());
    let produced_path_string = normalize_path_string(&produced_path);

    let bound = bind_all_host_artifacts(&unit, &produced_host_artifacts).unwrap();

    assert_eq!(bound.dependency_artifacts[0].artifact, produced_path_string);
    assert!(bound.derivation.inputs.contains(&produced_path_string));
    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("{BUILD_SCRIPT_MAIN_CRATE_NAME}={produced_path_string}")
    ));
    assert!(
        !bound
            .derivation
            .args
            .iter()
            .any(|arg| arg == &format!("{BUILD_SCRIPT_MAIN_CRATE_NAME}={}", dependency.artifact))
    );
    assert_ne!(bound.rustc_args_digest_blake3, unit.rustc_args_digest_blake3);
}

#[test]
fn bind_all_host_artifacts_with_index_blocks_ambiguous_package_only_host_candidates() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#dupe-macro@0.1.0";
    let mut unit = test_rust_derivation(0, "path+file://consumer#consumer@0.1.0", "lib", "target", Vec::new());
    unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: "dupe_macro".to_string(),
        target_kind: "proc-macro".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:dupe_macro".to_string(),
        metadata_digest_blake3: None,
    }];
    let mut produced = ProducedHostArtifactIndex::default();
    let mut first = test_rust_derivation(1, package_id, "proc-macro", "host", Vec::new());
    let mut second = test_rust_derivation(2, package_id, "proc-macro", "host", Vec::new());
    first.target_name = "dupe_macro".to_string();
    second.target_name = "dupe_macro".to_string();
    produced.record_unit(&first, dir.path().join("libdupe_macro_first.so"));
    produced.record_unit(&second, dir.path().join("libdupe_macro_second.so"));

    let err = bind_all_host_artifacts_with_index(&unit, &produced).unwrap_err();

    assert_eq!(err.class, "ambiguous-host-artifact-producer");
    assert!(err.message.contains("package-only candidates"));
}

#[test]
fn bind_build_script_metadata_with_index_blocks_ambiguous_package_only_metadata_candidates() {
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#dupe-sys@0.1.0";
    let mut unit = test_rust_derivation(0, "path+file://consumer#consumer@0.1.0", "lib", "target", Vec::new());
    unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        target_kind: "custom-build".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:dupe-sys-build".to_string(),
        metadata_digest_blake3: None,
    }];
    let mut produced = ProducedBuildScriptMetadataIndex::default();
    let first = test_rust_derivation(1, package_id, "custom-build", "host", Vec::new());
    let second = test_rust_derivation(2, package_id, "custom-build", "host", Vec::new());
    produced.record_unit(
        &first,
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
        }),
    );
    produced.record_unit(
        &second,
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
        }),
    );

    let err = bind_all_build_script_metadata_with_index(&unit, &produced).unwrap_err();

    assert_eq!(err.class, "ambiguous-build-script-metadata-producer");
    assert!(err.message.contains("package-only candidates"));
}

#[test]
fn build_script_metadata_producer_index_keeps_same_alias_duplicates_ambiguous() {
    const FIRST_BUILD_INDEX: usize = 0;
    const SECOND_BUILD_INDEX: usize = 1;
    const MAIN_ALIAS_INDEX: usize = 2;
    const CONSUMER_INDEX: usize = 3;
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#dupe-sys@0.1.0";
    let mut first = test_rust_derivation(FIRST_BUILD_INDEX, package_id, "custom-build", "host", Vec::new());
    let mut second = test_rust_derivation(SECOND_BUILD_INDEX, package_id, "custom-build", "host", Vec::new());
    let mut main_alias = test_rust_derivation(MAIN_ALIAS_INDEX, package_id, "custom-build", "host", Vec::new());
    first.target_name = BUILD_SCRIPT_TARGET_NAME.to_string();
    first.unit_id = rust_unit_id(RustUnitIdInputs {
        index: FIRST_BUILD_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    second.target_name = BUILD_SCRIPT_TARGET_NAME.to_string();
    second.unit_id = rust_unit_id(RustUnitIdInputs {
        index: SECOND_BUILD_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    main_alias.target_name = BUILD_SCRIPT_MAIN_TARGET_NAME.to_string();
    main_alias.unit_id = rust_unit_id(RustUnitIdInputs {
        index: MAIN_ALIAS_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_MAIN_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    let consumer =
        test_rust_derivation(CONSUMER_INDEX, "path+file://consumer#consumer@0.1.0", "custom-build", "host", Vec::new());
    let graph = test_unit_derivation_graph(vec![first, second, main_alias, consumer.clone()]);
    let producers = build_script_metadata_producers(&graph, &[FIRST_BUILD_INDEX, SECOND_BUILD_INDEX, MAIN_ALIAS_INDEX]);
    let dependency = BuildScriptMetadataDependency {
        package_id: package_id.to_string(),
        links: "dupe_native".to_string(),
        producer_unit_id: None,
    };

    let err = select_build_script_metadata_producer_index(&consumer, &dependency, &producers, &graph).unwrap_err();

    assert_eq!(err.class, "ambiguous-build-script-metadata-producer");
    assert!(err.message.contains("candidate custom-build producers"));
}

#[test]
fn bind_build_script_metadata_with_index_keeps_same_alias_duplicates_ambiguous() {
    const CONSUMER_INDEX: usize = 0;
    const FIRST_BUILD_INDEX: usize = 1;
    const SECOND_BUILD_INDEX: usize = 2;
    const MAIN_ALIAS_INDEX: usize = 3;
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#dupe-sys@0.1.0";
    let mut unit =
        test_rust_derivation(CONSUMER_INDEX, "path+file://consumer#consumer@0.1.0", "lib", "target", Vec::new());
    unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        target_kind: "custom-build".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:dupe-sys-build".to_string(),
        metadata_digest_blake3: None,
    }];
    let mut produced = ProducedBuildScriptMetadataIndex::default();
    let mut first = test_rust_derivation(FIRST_BUILD_INDEX, package_id, "custom-build", "host", Vec::new());
    let mut second = test_rust_derivation(SECOND_BUILD_INDEX, package_id, "custom-build", "host", Vec::new());
    let mut main_alias = test_rust_derivation(MAIN_ALIAS_INDEX, package_id, "custom-build", "host", Vec::new());
    first.target_name = BUILD_SCRIPT_TARGET_NAME.to_string();
    first.unit_id = rust_unit_id(RustUnitIdInputs {
        index: FIRST_BUILD_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    second.target_name = BUILD_SCRIPT_TARGET_NAME.to_string();
    second.unit_id = rust_unit_id(RustUnitIdInputs {
        index: SECOND_BUILD_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    main_alias.target_name = BUILD_SCRIPT_MAIN_TARGET_NAME.to_string();
    main_alias.unit_id = rust_unit_id(RustUnitIdInputs {
        index: MAIN_ALIAS_INDEX,
        package_id,
        target_name: BUILD_SCRIPT_MAIN_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    produced.record_unit(
        &first,
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
        }),
    );
    produced.record_unit(
        &second,
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id,
            target_name: BUILD_SCRIPT_TARGET_NAME,
        }),
    );
    produced.record_unit(
        &main_alias,
        build_script_metadata_summary(BuildScriptMetadataKeyInputs {
            package_id,
            target_name: BUILD_SCRIPT_MAIN_TARGET_NAME,
        }),
    );

    let err = bind_all_build_script_metadata_with_index(&unit, &produced).unwrap_err();

    assert_eq!(err.class, "ambiguous-build-script-metadata-producer");
    assert!(err.message.contains("package-only candidates"));
}

#[test]
fn bind_all_host_artifacts_leaves_unknown_custom_build_alias_placeholder() {
    let dir = TempDir::new().unwrap();
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1";
    let unknown_alias = "custom_build_helper";
    let produced_path = dir.path().join(BUILD_SCRIPT_BUILD_CRATE_NAME);
    std::fs::write(&produced_path, b"build-script").unwrap();
    let dependency = RustDependencyArtifact {
        package_id: package_id.to_string(),
        name: unknown_alias.to_string(),
        producer_unit_id: None,
        artifact: format!("artifact:{package_id}:{unknown_alias}"),
    };
    let mut unit = test_rust_derivation(0, package_id, "lib", "target", vec![dependency.clone()]);
    unit.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("{unknown_alias}={}", dependency.artifact),
    ];
    unit.derivation.inputs = vec![dependency.artifact.clone(), "host-artifact:build-script".to_string()];
    unit.consumed_host_artifacts = vec![RustHostArtifact {
        package_id: package_id.to_string(),
        target_name: BUILD_SCRIPT_TARGET_NAME.to_string(),
        target_kind: "custom-build".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:build-script".to_string(),
        metadata_digest_blake3: None,
    }];
    let mut produced_host_artifacts = BTreeMap::new();
    produced_host_artifacts.insert(package_id.to_string(), produced_path.clone());
    let produced_path_string = normalize_path_string(&produced_path);

    let bound = bind_all_host_artifacts(&unit, &produced_host_artifacts).unwrap();

    assert_ne!(bound.consumed_host_artifacts[0].artifact, unit.consumed_host_artifacts[0].artifact);
    assert_eq!(bound.dependency_artifacts[0], dependency);
    assert!(bound.derivation.inputs.contains(&produced_path_string));
    assert!(bound.derivation.inputs.contains(&dependency.artifact));
    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("{unknown_alias}={}", dependency.artifact)
    ));
    assert!(!has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("{unknown_alias}={produced_path_string}")
    ));
}

#[test]
fn bind_all_host_artifacts_rewrites_existing_proc_macro_placeholder_without_duplicate() {
    let dir = TempDir::new().unwrap();
    let target_id = "registry+https://github.com/rust-lang/crates.io-index#darling@0.20.11";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#darling_macro@0.20.11";
    let produced_path = dir.path().join("libdarling_macro.so");
    std::fs::write(&produced_path, b"proc-macro").unwrap();
    let dependency = test_dependency_artifact(proc_macro_id, "darling_macro");
    let mut unit = test_rust_derivation(0, target_id, "lib", "target", vec![dependency.clone()]);
    unit.target_name = "darling".to_string();
    unit.derivation.args = vec![
        RUSTC_EXTERN_FLAG.to_string(),
        format!("darling_macro={}", dependency.artifact),
    ];
    let host_artifact = RustHostArtifact {
        package_id: proc_macro_id.to_string(),
        target_name: "darling_macro".to_string(),
        target_kind: "proc-macro".to_string(),
        producer_unit_id: None,
        artifact: "host-artifact:darling_macro".to_string(),
        metadata_digest_blake3: None,
    };
    unit.derivation.inputs = vec![dependency.artifact.clone(), host_artifact.artifact.clone()];
    unit.consumed_host_artifacts = vec![host_artifact];
    let mut produced_host_artifacts = BTreeMap::new();
    produced_host_artifacts.insert(proc_macro_id.to_string(), produced_path.clone());
    let produced_path_string = normalize_path_string(&produced_path);

    let bound = bind_all_host_artifacts(&unit, &produced_host_artifacts).unwrap();
    let extern_count = bound
        .derivation
        .args
        .windows(RUSTC_EXTERN_ARG_PAIR_WIDTH)
        .filter(|window| window[0] == RUSTC_EXTERN_FLAG && window[1].starts_with("darling_macro="))
        .count();

    assert_eq!(extern_count, 1);
    assert!(has_ordered_arg_pair(
        &bound.derivation.args,
        RUSTC_EXTERN_FLAG,
        &format!("darling_macro={produced_path_string}")
    ));
    assert_eq!(bound.dependency_artifacts[0].artifact, produced_path_string);
    assert!(!bound.derivation.args.iter().any(|arg| arg == &format!("darling_macro={}", dependency.artifact)));
    assert_ne!(bound.rustc_args_digest_blake3, unit.rustc_args_digest_blake3);
}

#[test]
fn combined_unit_topology_orders_proc_macro_dependency_lib_before_host_unit() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#proc-macro2@1.0.106";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#async-stream-impl@0.3.6";
    let target_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#async-stream@0.3.6";
    let dependency_lib = test_rust_derivation(0, dependency_id, "lib", "target", Vec::new());
    let proc_macro = test_rust_derivation(1, proc_macro_id, "proc-macro", "host", vec![test_dependency_artifact(
        dependency_id,
        "proc_macro2",
    )]);
    let mut target_consumer = test_rust_derivation(2, target_consumer_id, "lib", "target", Vec::new());
    target_consumer.consumed_host_artifacts = vec![test_host_artifact(proc_macro_id, "proc-macro")];
    let graph = test_unit_derivation_graph(vec![dependency_lib, proc_macro, target_consumer]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(dependency_id.to_string(), 0usize);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(proc_macro_id.to_string(), 1usize);
    let mut proc_macro_producers = BTreeMap::new();
    proc_macro_producers.insert(proc_macro_id.to_string(), 1usize);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(0usize, Vec::new());
    target_edges.insert(2usize, Vec::new());

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[0usize, 2usize],
        host_indices: &[1usize],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &proc_macro_producers,
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    assert_eq!(order, vec![0usize, 1usize, 2usize]);
}

#[test]
fn host_dependency_derivations_clone_libs_for_host_consumers_without_rewriting_targets() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1";
    let target_consumer_id = "path+file://mantle#mantle@0.1.0";
    let target_dependency = test_rust_derivation(0, dependency_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    let target_dependency_unit_id = target_dependency.unit_id.clone();
    let target_dependency_metadata = target_dependency.rustc_metadata_hash.clone();
    let host_dependency_id = host_dependency_unit_id(&target_dependency_unit_id);
    let dependency_artifact = RustDependencyArtifact {
        package_id: dependency_id.to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(target_dependency_unit_id.clone()),
        artifact: format!("artifact:{dependency_id}:cc"),
    };
    let host_consumer = test_rust_derivation(1, host_consumer_id, "custom-build", HOST_EXECUTION_KIND, vec![
        dependency_artifact.clone(),
    ]);
    let target_consumer =
        test_rust_derivation(2, target_consumer_id, "lib", TARGET_EXECUTION_KIND, vec![dependency_artifact]);
    let mut derivations = vec![target_dependency, host_consumer, target_consumer];

    add_host_dependency_derivations(&mut derivations, &host_target_triple());

    let host_dependency = derivations
        .iter()
        .find(|unit| unit.unit_id == host_dependency_id)
        .expect("host dependency clone exists");
    assert_eq!(host_dependency.execution_kind, HOST_DEPENDENCY_EXECUTION_KIND);
    assert_eq!(host_dependency.selected_triple, host_target_triple());
    assert_ne!(host_dependency.rustc_metadata_hash, target_dependency_metadata);
    assert_eq!(host_dependency.target_kind, "lib");
    assert_eq!(host_dependency.derivation.env.get(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV).unwrap(), CARGO_DEBUG_TRUE);
    assert_profile_codegen_args(
        &host_dependency.derivation.args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_FULL,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
    assert_eq!(host_dependency.derivation.env.get("CRATE_KIND").unwrap(), HOST_DEPENDENCY_CRATE_KIND);
    assert_eq!(
        host_dependency.derivation.env.get(RUST_UNIT_EXECUTION_KIND_ENV).unwrap(),
        HOST_DEPENDENCY_EXECUTION_KIND
    );
    let remapped_host_consumer = derivations.iter().find(|unit| unit.package_id == host_consumer_id).unwrap();
    assert_eq!(
        remapped_host_consumer.dependency_artifacts[0].producer_unit_id.as_deref(),
        Some(host_dependency_id.as_str())
    );
    let untouched_target_consumer = derivations.iter().find(|unit| unit.package_id == target_consumer_id).unwrap();
    assert_eq!(
        untouched_target_consumer.dependency_artifacts[0].producer_unit_id.as_deref(),
        Some(target_dependency_unit_id.as_str())
    );
}

#[test]
fn host_only_dependency_uses_non_dual_build_override() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#host-only@1.0.0";
    let target_dependency = test_rust_derivation(0, dependency_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    let host_dependency_id = host_dependency_unit_id(&target_dependency.unit_id);
    let host_consumer =
        test_rust_derivation(1, host_consumer_id, "custom-build", HOST_EXECUTION_KIND, vec![RustDependencyArtifact {
            package_id: dependency_id.to_string(),
            name: "cc".to_string(),
            producer_unit_id: Some(target_dependency.unit_id.clone()),
            artifact: format!("artifact:{dependency_id}:cc"),
        }]);
    let mut derivations = vec![target_dependency, host_consumer];

    add_host_dependency_derivations(&mut derivations, &host_target_triple());

    let host_dependency = derivations
        .iter()
        .find(|unit| unit.unit_id == host_dependency_id)
        .expect("host dependency clone exists");
    assert_eq!(host_dependency.derivation.env.get(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV).unwrap(), CARGO_DEBUG_FALSE);
    assert_profile_codegen_args(
        &host_dependency.derivation.args,
        CARGO_OPT_LEVEL_DEBUG,
        CARGO_DEBUG_INFO_NONE,
        true,
        true,
        CARGO_CODEGEN_UNITS_DEV,
    );
}

#[test]
fn finalized_receipt_records_dual_use_build_override() {
    let mut unit = test_rust_derivation(
        0,
        "registry+https://github.com/rust-lang/crates.io-index#shared@1.0.0",
        "lib",
        HOST_DEPENDENCY_EXECUTION_KIND,
        Vec::new(),
    );
    unit.derivation.env.insert(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV.to_string(), true.to_string());
    replace_profile_codegen_args(&mut unit.derivation.args, &unit.profile, true);
    unit.rustc_args_digest_blake3 = blake3::hash(unit.derivation.args.join("\0").as_bytes()).to_hex().to_string();

    let receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: &unit,
        execution_status: "success",
        rebuild_reason: "test",
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3: TEST_DIGEST_B.to_string(),
        dependency_artifact_digests: Vec::new(),
        host_artifact_digests: Vec::new(),
        output_artifact_digests: Vec::new(),
        compiler_policy: None,
        blocker: None,
    })
    .unwrap();

    let profile_policy = receipt.profile_policy.expect("profile policy is receipt-bound");
    let build_override = profile_policy.build_override.expect("build override is receipt-bound");
    assert!(build_override.dual_use);
    assert_eq!(build_override.settings.debuginfo, CARGO_DEBUG_INFO_FULL);
    assert_eq!(build_override.environment.get(BUILD_SCRIPT_DEBUG_ENV).unwrap(), CARGO_DEBUG_TRUE);
}

#[test]
fn unrecorded_host_dependency_dual_use_fails_receipt_validation() {
    let mut unit = test_rust_derivation(
        0,
        "registry+https://github.com/rust-lang/crates.io-index#missing-record@1.0.0",
        "lib",
        HOST_DEPENDENCY_EXECUTION_KIND,
        Vec::new(),
    );
    unit.derivation.env.remove(PROFILE_BUILD_OVERRIDE_DUAL_USE_ENV);

    let error = profile_policy_for_receipt(&unit).unwrap_err();

    assert!(error.to_string().contains("profile-build-override-parity"));
    assert!(error.to_string().contains("dual-use decision"));
}

#[test]
fn finalized_receipt_records_role_triple_policy_and_identity() {
    let mut unit = test_rust_derivation(0, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());
    unit.derivation
        .env
        .insert(RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV.to_string(), TEST_DIGEST_A.to_string());

    let receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: &unit,
        execution_status: "success",
        rebuild_reason: "test",
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3: TEST_DIGEST_B.to_string(),
        dependency_artifact_digests: Vec::new(),
        host_artifact_digests: Vec::new(),
        output_artifact_digests: Vec::new(),
        compiler_policy: None,
        blocker: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_kind, TARGET_EXECUTION_KIND);
    assert_eq!(receipt.selected_triple, unit.selected_triple);
    assert_eq!(receipt.rustc_metadata_hash, unit.rustc_metadata_hash);
    assert_eq!(receipt.toolchain_policy_digest_blake3, TEST_DIGEST_A);
    assert_eq!(receipt.artifact_identity_digest_blake3.len(), BLAKE3_HEX_CHARS);
    let profile_policy = receipt.profile_policy.expect("profile policy is receipt-bound");
    assert_eq!(profile_policy.selected_profile, DEFAULT_CARGO_PROFILE);
    assert!(!profile_policy.incremental);
    assert_eq!(profile_policy.settings.codegen_units, CARGO_CODEGEN_UNITS_DEV);
    assert!(profile_policy.build_override.is_none());
}

#[test]
fn blocked_receipt_records_diagnostic_context_and_bounded_replay_evidence() {
    const EXPECTED_DECLARED_OUTPUT_COUNT: u32 = 1;
    const EXPECTED_DEPENDENCY_ARTIFACT_COUNT: u32 = 1;
    const EXPECTED_HOST_ARTIFACT_COUNT: u32 = 1;
    const EXPECTED_CONSUMED_ROLE_COUNT: u32 = 2;
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let host_id = "registry+https://github.com/rust-lang/crates.io-index#rustversion@1.0.22";
    let mut unit = test_rust_derivation(0, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, vec![
        test_dependency_artifact(dependency_id, "cc"),
    ]);
    unit.consumed_host_artifacts = vec![test_host_artifact(host_id, "proc-macro")];
    let blocker_class = "missing-host-artifact";

    let receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: &unit,
        execution_status: "blocked",
        rebuild_reason: "test-blocker",
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3: TEST_DIGEST_A.to_string(),
        dependency_artifact_digests: vec![RustExecutionArtifactDigest {
            path: "dep/libcc.rlib".to_string(),
            blake3: TEST_DIGEST_A.to_string(),
        }],
        host_artifact_digests: vec![RustExecutionArtifactDigest {
            path: "host/librustversion.so".to_string(),
            blake3: TEST_DIGEST_B.to_string(),
        }],
        output_artifact_digests: Vec::new(),
        compiler_policy: None,
        blocker: Some(RustUnitExecutionBlocker {
            class: blocker_class.to_string(),
            message: "missing host artifact for replay evidence test".to_string(),
        }),
    })
    .unwrap();

    let context = receipt.diagnostic_context.as_ref().expect("blocked receipt has diagnostic context");
    assert_eq!(context.unit_id, unit.unit_id);
    assert_eq!(context.package_id, unit.package_id);
    assert_eq!(context.execution_kind, TARGET_EXECUTION_KIND);
    assert_eq!(context.selected_triple, unit.selected_triple);
    assert_eq!(context.target_kind, "lib");
    assert_eq!(context.blocker_class, blocker_class);
    assert_eq!(context.artifact_roles.len(), EXPECTED_CONSUMED_ROLE_COUNT as usize);
    assert!(context.artifact_roles.iter().any(|role| role.role == TARGET_EXECUTION_KIND));
    assert!(context.artifact_roles.iter().any(|role| role.role == HOST_EXECUTION_KIND));

    let replay = receipt.replay_evidence.as_ref().expect("blocked receipt has replay evidence");
    assert_eq!(replay.unit_id, unit.unit_id);
    assert_eq!(replay.package_id, unit.package_id);
    assert_eq!(replay.target_kind, "lib");
    assert_eq!(replay.execution_kind, TARGET_EXECUTION_KIND);
    assert_eq!(replay.blocker_class, blocker_class);
    assert_eq!(replay.declared_output_count, EXPECTED_DECLARED_OUTPUT_COUNT);
    assert_eq!(replay.dependency_artifact_count, EXPECTED_DEPENDENCY_ARTIFACT_COUNT);
    assert_eq!(replay.host_artifact_count, EXPECTED_HOST_ARTIFACT_COUNT);
    assert_eq!(replay.output_artifact_count, 0);
    assert_eq!(replay.consumed_artifact_role_count, EXPECTED_CONSUMED_ROLE_COUNT);
    assert_eq!(replay.declared_outputs_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert_eq!(replay.dependency_artifacts_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert_eq!(replay.consumed_artifact_roles_digest_blake3.len(), BLAKE3_HEX_CHARS);

    let encoded = serde_json::to_vec(replay).unwrap();
    let parsed = rust_unit_replay_evidence_from_json(&encoded).unwrap();
    assert_eq!(parsed, *replay);
    let encoded_text = String::from_utf8(encoded).unwrap();
    assert!(!encoded_text.contains("--crate-name"));
    assert!(!encoded_text.contains("host-artifact:"));
}

#[test]
fn replay_evidence_json_rejects_malformed_and_oversized_inputs() {
    let malformed = rust_unit_replay_evidence_from_json(b"{").unwrap_err();
    assert!(malformed.contains("malformed"));

    let oversized = vec![b' '; RUST_UNIT_REPLAY_EVIDENCE_MAX_JSON_BYTES + 1];
    let oversized_err = rust_unit_replay_evidence_from_json(&oversized).unwrap_err();
    assert!(oversized_err.contains("exceeds"));
}

#[test]
fn replay_evidence_json_rejects_invalid_digest_fields() {
    let mut unit = test_rust_derivation(0, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());
    unit.rustc_args_digest_blake3 = TEST_DIGEST_A.to_string();
    let receipt = finalized_execution_receipt(FinalizedExecutionReceiptInputs {
        unit: &unit,
        execution_status: "blocked",
        rebuild_reason: "test-blocker",
        toolchain: missing_toolchain_identity(),
        environment_digest_blake3: TEST_DIGEST_A.to_string(),
        dependency_artifact_digests: Vec::new(),
        host_artifact_digests: Vec::new(),
        output_artifact_digests: Vec::new(),
        compiler_policy: None,
        blocker: Some(RustUnitExecutionBlocker {
            class: "test-blocker".to_string(),
            message: "invalid digest test".to_string(),
        }),
    })
    .unwrap();
    let mut replay = receipt.replay_evidence.unwrap();
    replay.environment_digest_blake3 = "not-a-digest".to_string();
    let encoded = serde_json::to_vec(&replay).unwrap();

    let err = rust_unit_replay_evidence_from_json(&encoded).unwrap_err();

    assert!(err.contains("environment_digest_blake3"));
    assert!(err.contains("BLAKE3"));
}

#[test]
fn role_validation_rejects_host_consumer_bound_to_target_dependency() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let target_dependency = test_rust_derivation(0, dependency_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    let dependency_artifact = RustDependencyArtifact {
        package_id: dependency_id.to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(target_dependency.unit_id.clone()),
        artifact: format!("artifact:{dependency_id}:cc"),
    };
    let host_consumer = test_rust_derivation(
        1,
        "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1",
        "custom-build",
        HOST_EXECUTION_KIND,
        vec![dependency_artifact],
    );
    let graph = test_unit_derivation_graph(vec![target_dependency, host_consumer]);

    let blocker = validate_role_sensitive_artifact_graph(&graph, &host_target_triple()).unwrap();

    assert_eq!(blocker.class, "artifact-identity-mismatch");
    assert!(blocker.message.contains("expected role host-dependency"));
    assert!(blocker.message.contains("got role target"));
}

#[test]
fn role_validation_rejects_host_unit_target_triple_mismatch() {
    let mut host_unit = test_rust_derivation(
        0,
        "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1",
        "custom-build",
        HOST_EXECUTION_KIND,
        Vec::new(),
    );
    host_unit.selected_triple = "x86_64-unknown-linux-musl".to_string();
    let graph = test_unit_derivation_graph(vec![host_unit]);

    let blocker = validate_role_sensitive_artifact_graph(&graph, &host_target_triple()).unwrap();

    assert_eq!(blocker.class, "artifact-identity-mismatch");
    assert!(blocker.message.contains("expected role host"));
    assert!(blocker.message.contains("x86_64-unknown-linux-musl"));
}

#[test]
fn role_validation_rejects_source_package_mismatch() {
    let producer_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let producer = test_rust_derivation(0, producer_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    let dependency_artifact = RustDependencyArtifact {
        package_id: "registry+https://github.com/rust-lang/crates.io-index#wrong@1.0.0".to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(producer.unit_id.clone()),
        artifact: "artifact:wrong:cc".to_string(),
    };
    let consumer = test_rust_derivation(1, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, vec![
        dependency_artifact,
    ]);
    let graph = test_unit_derivation_graph(vec![producer, consumer]);

    let blocker = validate_role_sensitive_artifact_graph(&graph, &host_target_triple()).unwrap();

    assert_eq!(blocker.class, "artifact-identity-mismatch");
    assert!(blocker.message.contains("expected source package"));
    assert!(blocker.message.contains("wrong@1.0.0"));
}

#[test]
fn role_validation_rejects_metadata_hash_mismatch() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let mut producer = test_rust_derivation(0, dependency_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    producer.rustc_metadata_hash = TEST_DIGEST_B[..RUSTC_METADATA_HEX_CHARS].to_string();
    let dependency_artifact = RustDependencyArtifact {
        package_id: dependency_id.to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(producer.unit_id.clone()),
        artifact: format!("artifact:{dependency_id}:cc"),
    };
    let consumer = test_rust_derivation(1, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, vec![
        dependency_artifact,
    ]);
    let graph = test_unit_derivation_graph(vec![producer, consumer]);

    let blocker = validate_role_sensitive_artifact_graph(&graph, &host_target_triple()).unwrap();

    assert_eq!(blocker.class, "artifact-identity-mismatch");
    assert!(blocker.message.contains("expected metadata hash"));
    assert!(blocker.message.contains("got metadata hash"));
}

#[test]
fn role_validation_rejects_toolchain_policy_digest_mismatch() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let mut producer = test_rust_derivation(0, dependency_id, "lib", TARGET_EXECUTION_KIND, Vec::new());
    producer
        .derivation
        .env
        .insert(RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV.to_string(), TEST_DIGEST_A.to_string());
    let dependency_artifact = RustDependencyArtifact {
        package_id: dependency_id.to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(producer.unit_id.clone()),
        artifact: format!("artifact:{dependency_id}:cc"),
    };
    let mut consumer = test_rust_derivation(1, "path+file://mantle#mantle@0.1.0", "lib", TARGET_EXECUTION_KIND, vec![
        dependency_artifact,
    ]);
    consumer
        .derivation
        .env
        .insert(RUST_TOPOLOGY_TOOLCHAIN_POLICY_DIGEST_ENV.to_string(), TEST_DIGEST_B.to_string());
    let graph = test_unit_derivation_graph(vec![producer, consumer]);

    let blocker = validate_role_sensitive_artifact_graph(&graph, &host_target_triple()).unwrap();

    assert_eq!(blocker.class, "artifact-identity-mismatch");
    assert!(blocker.message.contains("expected toolchain-policy digest"));
    assert!(blocker.message.contains(TEST_DIGEST_B));
}

#[test]
fn host_dependency_remap_preserves_explicit_non_target_producers() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#helper@1.0.0";
    let target_unit_id = "target-helper-lib";
    let host_unit_id = host_dependency_unit_id(target_unit_id);
    let explicit_proc_macro_id = "host-helper-proc-macro";
    let mut dependencies = vec![
        RustDependencyArtifact {
            package_id: dependency_id.to_string(),
            name: "helper_macro".to_string(),
            producer_unit_id: Some(explicit_proc_macro_id.to_string()),
            artifact: format!("artifact:{dependency_id}:helper_macro"),
        },
        RustDependencyArtifact {
            package_id: dependency_id.to_string(),
            name: "helper".to_string(),
            producer_unit_id: None,
            artifact: format!("artifact:{dependency_id}:helper"),
        },
    ];
    let host_id_by_target_id = BTreeMap::from([(target_unit_id.to_string(), host_unit_id.clone())]);
    let host_id_by_package = BTreeMap::from([(dependency_id.to_string(), host_unit_id.clone())]);

    remap_dependency_artifacts_to_host_variants(&mut dependencies, &host_id_by_target_id, &host_id_by_package);

    assert_eq!(dependencies[0].producer_unit_id.as_deref(), Some(explicit_proc_macro_id));
    assert_eq!(dependencies[1].producer_unit_id.as_deref(), Some(host_unit_id.as_str()));
}

#[test]
fn host_dependency_derivations_do_not_guess_ambiguous_package_fallbacks() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#duplicate@1.0.0";
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#consumer@1.0.0";
    let target_dependency_a = test_rust_derivation(0, dependency_id, "lib", "target", Vec::new());
    let target_dependency_b = test_rust_derivation(1, dependency_id, "lib", "target", Vec::new());
    let host_consumer =
        test_rust_derivation(2, host_consumer_id, "custom-build", "host", vec![RustDependencyArtifact {
            package_id: dependency_id.to_string(),
            name: "duplicate".to_string(),
            producer_unit_id: None,
            artifact: format!("artifact:{dependency_id}:duplicate"),
        }]);
    let mut derivations = vec![target_dependency_a, target_dependency_b, host_consumer];

    add_host_dependency_derivations(&mut derivations, &host_target_triple());

    let host_dependency_count =
        derivations.iter().filter(|unit| unit.execution_kind == HOST_DEPENDENCY_EXECUTION_KIND).count();
    let remapped_host_consumer = derivations.iter().find(|unit| unit.package_id == host_consumer_id).unwrap();
    assert_eq!(host_dependency_count, 0usize);
    assert_eq!(remapped_host_consumer.dependency_artifacts[0].producer_unit_id, None);
}

#[test]
fn combined_unit_topology_orders_host_dependency_lib_before_host_unit_not_target_lib() {
    let dependency_id = "registry+https://github.com/rust-lang/crates.io-index#cc@1.2.59";
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1";
    let target_consumer_id = "path+file://mantle#mantle@0.1.0";
    let target_dependency = test_rust_derivation(0, dependency_id, "lib", "target", Vec::new());
    let mut host_dependency = test_rust_derivation(1, dependency_id, "lib", HOST_DEPENDENCY_EXECUTION_KIND, Vec::new());
    host_dependency.unit_id = host_dependency_unit_id(&target_dependency.unit_id);
    host_dependency
        .derivation
        .env
        .insert("CRATE_KIND".to_string(), HOST_DEPENDENCY_CRATE_KIND.to_string());
    let host_consumer =
        test_rust_derivation(2, host_consumer_id, "custom-build", "host", vec![RustDependencyArtifact {
            package_id: dependency_id.to_string(),
            name: "cc".to_string(),
            producer_unit_id: Some(host_dependency.unit_id.clone()),
            artifact: format!("artifact:{dependency_id}:cc"),
        }]);
    let target_consumer = test_rust_derivation(3, target_consumer_id, "lib", "target", vec![RustDependencyArtifact {
        package_id: dependency_id.to_string(),
        name: "cc".to_string(),
        producer_unit_id: Some(target_dependency.unit_id.clone()),
        artifact: format!("artifact:{dependency_id}:cc"),
    }]);
    let graph = test_unit_derivation_graph(vec![
        target_dependency,
        host_dependency.clone(),
        host_consumer,
        target_consumer,
    ]);
    let mut host_dependency_lib_producers = BTreeMap::new();
    host_dependency_lib_producers.insert(dependency_id.to_string(), 1usize);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(host_consumer_id.to_string(), 2usize);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(0usize, Vec::new());
    target_edges.insert(1usize, Vec::new());
    target_edges.insert(3usize, vec![0usize]);

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[0usize, 3usize],
        host_indices: &[2usize],
        lib_producers: &host_dependency_lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &BTreeMap::new(),
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    let host_dependency_position = order.iter().position(|index| *index == 1usize).unwrap();
    let host_consumer_position = order.iter().position(|index| *index == 2usize).unwrap();
    let target_dependency_position = order.iter().position(|index| *index == 0usize).unwrap();
    let target_consumer_position = order.iter().position(|index| *index == 3usize).unwrap();
    assert!(host_dependency_position < host_consumer_position);
    assert!(target_dependency_position < target_consumer_position);
    assert!(host_consumer_position < target_consumer_position);
}

#[test]
fn combined_unit_topology_orders_host_build_script_before_same_package_proc_macro() {
    let package_id = "registry+https://github.com/rust-lang/crates.io-index#rustversion@1.0.22";
    let target_id = "path+file://target#target@0.1.0";
    let build_script = test_rust_derivation(0, package_id, "custom-build", "host", Vec::new());
    let mut proc_macro = test_rust_derivation(1, package_id, "proc-macro", "host", Vec::new());
    proc_macro.consumed_host_artifacts = vec![test_host_artifact(package_id, "custom-build")];
    let mut target_consumer = test_rust_derivation(2, target_id, "lib", "target", Vec::new());
    target_consumer.consumed_host_artifacts = vec![test_host_artifact(package_id, "proc-macro")];
    let graph = test_unit_derivation_graph(vec![build_script, proc_macro, target_consumer]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(target_id.to_string(), 2usize);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(package_id.to_string(), 0usize);
    let mut proc_macro_producers = BTreeMap::new();
    proc_macro_producers.insert(package_id.to_string(), 1usize);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(2usize, Vec::new());

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[2usize],
        host_indices: &[0usize, 1usize],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &proc_macro_producers,
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    assert_eq!(order, vec![0usize, 1usize, 2usize]);
}

#[test]
fn combined_unit_topology_orders_target_host_and_proc_macro_edges() {
    let target_lib_id = "registry+https://github.com/rust-lang/crates.io-index#serde_core@1.0.228";
    let proc_macro_id = "registry+https://github.com/rust-lang/crates.io-index#rustversion@1.0.22";
    let mut target_lib = test_rust_derivation(0, target_lib_id, "lib", "target", Vec::new());
    target_lib.consumed_host_artifacts = vec![test_host_artifact(target_lib_id, "custom-build")];
    let host_build_script =
        test_rust_derivation(1, target_lib_id, "custom-build", "host", vec![test_dependency_artifact(
            proc_macro_id,
            "rustversion",
        )]);
    let proc_macro = test_rust_derivation(2, proc_macro_id, "proc-macro", "host", Vec::new());
    let graph = test_unit_derivation_graph(vec![target_lib, host_build_script, proc_macro]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(target_lib_id.to_string(), 0usize);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(target_lib_id.to_string(), 1usize);
    host_producers.insert(proc_macro_id.to_string(), 2usize);
    let mut proc_macro_producers = BTreeMap::new();
    proc_macro_producers.insert(proc_macro_id.to_string(), 2usize);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(0usize, Vec::new());

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[0usize],
        host_indices: &[1usize, 2usize],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &proc_macro_producers,
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    assert_eq!(order, vec![2usize, 1usize, 0usize]);
}

#[test]
fn native_host_metadata_dependencies_follow_selected_target_artifacts_only() {
    let consumer_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-rs@1.16.2";
    let linked_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.1";
    let unselected_id = "registry+https://github.com/rust-lang/crates.io-index#unused-sys@1.0.0";
    let build_only_id = "registry+https://github.com/rust-lang/crates.io-index#build-only-sys@1.0.0";
    let mut consumer = test_native_package(consumer_id, "aws-lc-rs", "custom-build", vec![
        NativePathDependencySummary {
            name: "aws-lc-sys".to_string(),
            manifest_path: "/test/aws-lc-sys/Cargo.toml".to_string(),
        },
        NativePathDependencySummary {
            name: "unused-sys".to_string(),
            manifest_path: "/test/unused-sys/Cargo.toml".to_string(),
        },
    ]);
    consumer.build_dependencies = vec![NativePathDependencySummary {
        name: "build-only-sys".to_string(),
        manifest_path: "/test/build-only-sys/Cargo.toml".to_string(),
    }];
    let mut linked = test_native_package(linked_id, "aws-lc-sys", "custom-build", Vec::new());
    linked.links = Some("aws_lc_0_39_1".to_string());
    let mut unselected = test_native_package(unselected_id, "unused-sys", "custom-build", Vec::new());
    unselected.links = Some("unused_native".to_string());
    let mut build_only = test_native_package(build_only_id, "build-only-sys", "custom-build", Vec::new());
    build_only.links = Some("build_only_native".to_string());
    let packages = [consumer.clone(), linked, unselected, build_only];
    let packages_by_id =
        packages.iter().map(|package| (package.package_id.clone(), package)).collect::<BTreeMap<_, _>>();
    let selected_artifacts = BTreeSet::from([
        test_dependency_artifact(consumer_id, "aws_lc_rs"),
        test_dependency_artifact(linked_id, "aws_lc_sys"),
    ]);
    let linked_producer_unit_id = rust_unit_id(RustUnitIdInputs {
        index: 0,
        package_id: linked_id,
        target_name: BUILD_SCRIPT_TARGET_NAME,
        target_kind: "custom-build",
        mode: "build",
    });
    let custom_build_metadata_producers_by_package =
        BTreeMap::from([(linked_id.to_string(), vec![linked_producer_unit_id.clone()])]);
    let mut blockers = Vec::new();

    let dependencies = native_host_metadata_dependencies(NativeHostMetadataDependencyInputs {
        package: &consumer,
        target_kind: "custom-build",
        selected_artifacts: Some(&selected_artifacts),
        packages_by_id: &packages_by_id,
        custom_build_metadata_producers: &custom_build_metadata_producers_by_package,
        blockers: &mut blockers,
    });

    assert_eq!(dependencies, vec![BuildScriptMetadataDependency {
        package_id: linked_id.to_string(),
        links: "aws_lc_0_39_1".to_string(),
        producer_unit_id: Some(linked_producer_unit_id),
    }]);
    assert!(blockers.is_empty());
    assert!(dependencies.iter().all(|dependency| dependency.package_id != unselected_id));
    assert!(dependencies.iter().all(|dependency| dependency.package_id != build_only_id));
}

#[test]
fn native_host_metadata_dependencies_ignore_unselected_linked_manifest_edges() {
    let consumer_id = "registry+https://github.com/rust-lang/crates.io-index#consumer@1.0.0";
    let linked_id = "registry+https://github.com/rust-lang/crates.io-index#optional-sys@1.0.0";
    let consumer = test_native_package(consumer_id, "consumer", "custom-build", vec![NativePathDependencySummary {
        name: "optional-sys".to_string(),
        manifest_path: "/test/optional-sys/Cargo.toml".to_string(),
    }]);
    let mut linked = test_native_package(linked_id, "optional-sys", "custom-build", Vec::new());
    linked.links = Some("optional_native".to_string());
    let packages = [consumer.clone(), linked];
    let packages_by_id =
        packages.iter().map(|package| (package.package_id.clone(), package)).collect::<BTreeMap<_, _>>();
    let selected_artifacts = BTreeSet::new();
    let custom_build_metadata_producers_by_package = BTreeMap::new();
    let mut blockers = Vec::new();

    let dependencies = native_host_metadata_dependencies(NativeHostMetadataDependencyInputs {
        package: &consumer,
        target_kind: "custom-build",
        selected_artifacts: Some(&selected_artifacts),
        packages_by_id: &packages_by_id,
        custom_build_metadata_producers: &custom_build_metadata_producers_by_package,
        blockers: &mut blockers,
    });

    assert!(dependencies.is_empty());
    assert!(blockers.is_empty());
}

#[test]
fn combined_unit_topology_orders_linked_metadata_before_dependent_build_script() {
    const LINKED_BUILD_INDEX: usize = 0;
    const DEPENDENT_BUILD_INDEX: usize = 1;
    const TARGET_INDEX: usize = 2;
    let linked_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.0";
    let dependent_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-rs@1.16.2";
    let linked_build = test_rust_derivation(LINKED_BUILD_INDEX, linked_id, "custom-build", "host", Vec::new());
    let mut dependent_build =
        test_rust_derivation(DEPENDENT_BUILD_INDEX, dependent_id, "custom-build", "host", Vec::new());
    dependent_build.metadata_dependencies.push(BuildScriptMetadataDependency {
        package_id: linked_id.to_string(),
        links: "aws_lc_0_39_1".to_string(),
        producer_unit_id: None,
    });
    let target_lib = test_rust_derivation(TARGET_INDEX, dependent_id, "lib", "target", Vec::new());
    let graph = test_unit_derivation_graph(vec![linked_build, dependent_build, target_lib]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(dependent_id.to_string(), TARGET_INDEX);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(linked_id.to_string(), LINKED_BUILD_INDEX);
    host_producers.insert(dependent_id.to_string(), DEPENDENT_BUILD_INDEX);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(TARGET_INDEX, Vec::new());

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[TARGET_INDEX],
        host_indices: &[LINKED_BUILD_INDEX, DEPENDENT_BUILD_INDEX],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &BTreeMap::new(),
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    assert_eq!(order, vec![LINKED_BUILD_INDEX, DEPENDENT_BUILD_INDEX, TARGET_INDEX]);
}

#[test]
fn combined_unit_topology_blocks_missing_linked_metadata_producer() {
    const DEPENDENT_BUILD_INDEX: usize = 0;
    const TARGET_INDEX: usize = 1;
    let linked_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-sys@0.39.0";
    let dependent_id = "registry+https://github.com/rust-lang/crates.io-index#aws-lc-rs@1.16.2";
    let mut dependent_build =
        test_rust_derivation(DEPENDENT_BUILD_INDEX, dependent_id, "custom-build", "host", Vec::new());
    dependent_build.metadata_dependencies.push(BuildScriptMetadataDependency {
        package_id: linked_id.to_string(),
        links: "aws_lc_0_39_1".to_string(),
        producer_unit_id: None,
    });
    let target_lib = test_rust_derivation(TARGET_INDEX, dependent_id, "lib", "target", Vec::new());
    let graph = test_unit_derivation_graph(vec![dependent_build, target_lib]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(dependent_id.to_string(), TARGET_INDEX);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(dependent_id.to_string(), DEPENDENT_BUILD_INDEX);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(TARGET_INDEX, Vec::new());

    let err = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[TARGET_INDEX],
        host_indices: &[DEPENDENT_BUILD_INDEX],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &BTreeMap::new(),
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap_err();

    assert_eq!(err.class, "missing-build-script-metadata-producer");
    assert!(err.message.contains(linked_id));
}

#[test]
fn combined_unit_topology_keeps_standalone_host_units() {
    let target_index = 0usize;
    let standalone_host_index = 1usize;
    let expected_unit_count = 2usize;
    let target_lib_id = "registry+https://github.com/rust-lang/crates.io-index#serde_core@1.0.228";
    let standalone_host_id = "registry+https://github.com/rust-lang/crates.io-index#standalone-build@0.1.0";
    let graph = test_unit_derivation_graph(vec![
        test_rust_derivation(target_index, target_lib_id, "lib", "target", Vec::new()),
        test_rust_derivation(standalone_host_index, standalone_host_id, "custom-build", "host", Vec::new()),
    ]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(target_lib_id.to_string(), target_index);
    let mut host_producers = BTreeMap::new();
    host_producers.insert(standalone_host_id.to_string(), standalone_host_index);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(target_index, Vec::new());

    let order = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[target_index],
        host_indices: &[standalone_host_index],
        lib_producers: &lib_producers,
        host_producers: &host_producers,
        proc_macro_producers: &BTreeMap::new(),
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap()
    .ordered_indices;

    assert_eq!(order.len(), expected_unit_count);
    assert!(order.contains(&target_index));
    assert!(order.contains(&standalone_host_index));
}

#[test]
fn combined_unit_topology_blocks_missing_target_host_artifact_producer() {
    let target_lib_id = "registry+https://github.com/rust-lang/crates.io-index#serde_core@1.0.228";
    let mut target_lib = test_rust_derivation(0, target_lib_id, "lib", "target", Vec::new());
    target_lib.consumed_host_artifacts = vec![test_host_artifact(target_lib_id, "custom-build")];
    let graph = test_unit_derivation_graph(vec![target_lib]);
    let mut lib_producers = BTreeMap::new();
    lib_producers.insert(target_lib_id.to_string(), 0usize);
    let mut target_edges = BTreeMap::new();
    target_edges.insert(0usize, Vec::new());

    let err = plan_combined_unit_topology(CombinedTopologyOrderInputs {
        target_indices: &[0usize],
        host_indices: &[],
        lib_producers: &lib_producers,
        host_producers: &BTreeMap::new(),
        proc_macro_producers: &BTreeMap::new(),
        target_edges: &target_edges,
        graph: &graph,
    })
    .unwrap_err();

    assert_eq!(err.class, "missing-host-artifact-producer");
    assert!(err.message.contains(target_lib_id));
}

#[test]
fn host_dependency_topology_blocks_missing_producer() {
    let host_consumer_id = "registry+https://github.com/rust-lang/crates.io-index#consumer@0.1.0";
    let missing_id = "registry+https://github.com/rust-lang/crates.io-index#missing@0.1.0";
    let graph =
        test_unit_derivation_graph(vec![test_rust_derivation(0, host_consumer_id, "custom-build", "host", vec![
            test_dependency_artifact(missing_id, "missing"),
        ])]);

    let err = plan_host_dependency_topology(&[0usize], &BTreeMap::new(), &BTreeMap::new(), &BTreeMap::new(), &graph)
        .unwrap_err();

    assert_eq!(err.class, "missing-host-dependency-producer");
    assert!(err.message.contains(missing_id));
}

#[test]
fn captures_normalized_oracle_receipt() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.lock"), "# lock\n").unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
    let manifest_path = dir.path().join("Cargo.toml");
    let metadata = format!(
        r#"{{"packages":[{{"id":"path+file://root#demo@0.1.0","name":"demo","version":"0.1.0","source":null,"manifest_path":"{}"}}],"workspace_root":"{}","workspace_members":["path+file://root#demo@0.1.0"]}}"#,
        manifest_path.display(),
        dir.path().display()
    );
    let oracle = FixedOracle {
        cargo_version: ok_output("cargo 1.91.0\n"),
        rustc_version: ok_output("rustc 1.91.0\nhost: x86_64-unknown-linux-gnu\n"),
        metadata: ok_output(&metadata),
        unit_graph: ok_output(&format!(
            r#"{{"roots":[0],"units":[{{"pkg_id":"path+file://root#demo@0.1.0","target":{{"name":"demo","kind":["lib"],"crate_types":["lib"],"src_path":"{}","edition":"2021"}},"mode":"build","features":["serde"],"deps":[]}}]}}"#,
            dir.path().join("src/lib.rs").display()
        )),
    };

    let mut plan_options = options(dir.path());
    plan_options.features.clear();
    plan_options.no_default_features = false;
    let receipt = capture_rust_plan_from_fixed(&plan_options, &oracle).unwrap();

    assert_eq!(receipt.schema_version, RECEIPT_SCHEMA_VERSION);
    assert!(receipt.invocation.features.is_empty());
    assert!(receipt.lockfile.blake3.len() >= 32);
    assert_eq!(receipt.package_count, 1);
    assert_eq!(receipt.packages[0].name, "demo");
    assert!(receipt.source_closure.ready);
    assert_eq!(receipt.source_closure.source_count, 1);
    assert_eq!(receipt.source_closure.sources[0].kind, SourceKind::Path);
    assert_eq!(receipt.source_closure.sources[0].source_digest.algorithm, PATH_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(receipt.unit_graph.unit_count, 1);
    assert_eq!(receipt.unit_graph.root_count, 1);
    assert!(
        receipt.unit_derivation_graph.ready,
        "unit derivation graph blockers: {:?}",
        receipt.unit_derivation_graph.blockers
    );
    assert_eq!(receipt.unit_derivation_graph.derivation_count, 1);
    let derivation = &receipt.unit_derivation_graph.derivations[0];
    assert_eq!(derivation.target_kind, "lib");
    assert_eq!(derivation.derivation.builder, "rustc");
    assert!(derivation.derivation.args.contains(&"--crate-name".to_string()));
    assert!(derivation.derivation.args.contains(&"feature=\"serde\"".to_string()));
    assert_eq!(derivation.rustc_args_digest_blake3.len(), 64);
    assert_eq!(receipt.receipt_hash.len(), 64);
}

#[test]
fn path_source_digest_ignores_root_metadata_without_hiding_source_changes() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("src/cairn")).unwrap();
    std::fs::create_dir_all(dir.path().join("cairn/evidence")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn demo() -> u32 { 1 }\n").unwrap();
    std::fs::write(dir.path().join("src/cairn/mod.rs"), "pub fn nested() -> u32 { 1 }\n").unwrap();
    std::fs::write(dir.path().join("cairn/evidence/proof.md"), "external proof A\n").unwrap();

    let original = hash_path_source_tree(dir.path()).unwrap();
    std::fs::write(dir.path().join("cairn/evidence/proof.md"), "external proof B\n").unwrap();
    let metadata_changed = hash_path_source_tree(dir.path()).unwrap();
    std::fs::write(dir.path().join("src/cairn/mod.rs"), "pub fn nested() -> u32 { 2 }\n").unwrap();
    let nested_source_changed = hash_path_source_tree(dir.path()).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn demo() -> u32 { 2 }\n").unwrap();
    let root_source_changed = hash_path_source_tree(dir.path()).unwrap();

    assert_eq!(original, metadata_changed);
    assert_ne!(original, nested_source_changed);
    assert_ne!(nested_source_changed, root_source_changed);
}

#[test]
fn native_package_target_fragment_matches_supported_path_workspace() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let dep_dir = dir.path().join("dep-crate");
    std::fs::create_dir_all(app_dir.join("src/bin")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\", \"dep-crate\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep_crate = { package = \"dep-crate\", path = \"../dep-crate\" }\n\n[lib]\nname = \"app\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"app-cli\"\npath = \"src/bin/app-cli.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn answer() -> u32 { dep_crate::answer() }\n").unwrap();
    std::fs::write(app_dir.join("src/bin/app-cli.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    let packages = vec![
        CargoPackage {
            id: "path+file://app#app@0.1.0".to_string(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![
                CargoTarget {
                    name: "app".to_string(),
                    kind: vec!["lib".to_string()],
                    src_path: app_dir.join("src/lib.rs").display().to_string(),
                },
                CargoTarget {
                    name: "app-cli".to_string(),
                    kind: vec!["bin".to_string()],
                    src_path: app_dir.join("src/bin/app-cli.rs").display().to_string(),
                },
            ],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: "path+file://dep-crate#dep-crate@0.1.0".to_string(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: dep_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "dep-crate".to_string(),
                kind: vec!["lib".to_string()],
                src_path: dep_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let planning = summarize_native_package_target_planning(
        dir.path(),
        &RustPlanOptions {
            features: Vec::new(),
            no_default_features: false,
            ..options(dir.path())
        },
        &empty_unit_graph(),
        &packages,
        &[
            "path+file://app#app@0.1.0".to_string(),
            "path+file://dep-crate#dep-crate@0.1.0".to_string(),
        ],
        &closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();

    assert!(planning.ready, "{:#?}", planning.blockers);
    assert_eq!(planning.comparison_status, "matched");
    assert_eq!(planning.packages.len(), 2);
    let app = planning.packages.iter().find(|package| package.name == "app").unwrap();
    assert_eq!(app.targets.len(), 2);
    assert_eq!(app.path_dependencies[0].name, "dep_crate");
    assert!(planning.non_claims.contains(&"not-full-cargo-compatibility".to_string()));
    assert_eq!(planning.digest_blake3.len(), 64);
}

#[test]
fn native_package_oracle_comparison_accepts_supported_fixture() {
    let package_id = "path+native#app@0.1.0";
    let native = test_native_package(package_id, "app", "lib", Vec::new());
    let cargo = CargoPackage {
        id: package_id.to_string(),
        name: "app".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: native.manifest_path.clone(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };
    let required = vec![&cargo];
    let mut blockers = Vec::new();

    compare_native_packages_to_cargo(&[native], std::slice::from_ref(&cargo), &required, &mut blockers);

    assert!(blockers.is_empty(), "{blockers:#?}");
}

#[test]
fn native_package_oracle_comparison_blocks_identity_mismatch_and_missing_cargo_package() {
    let app_id = "path+native#app@0.1.0";
    let dep_id = "path+native#dep@0.1.0";
    let native = test_native_package(app_id, "app", "lib", Vec::new());
    let app_cargo = CargoPackage {
        id: app_id.to_string(),
        name: "app".to_string(),
        version: "0.2.0".to_string(),
        source: None,
        manifest_path: native.manifest_path.clone(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };
    let dep_cargo = CargoPackage {
        id: dep_id.to_string(),
        name: "dep".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: "/test/dep/Cargo.toml".to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };
    let all_cargo = vec![app_cargo, dep_cargo];
    let required = all_cargo.iter().collect::<Vec<_>>();
    let mut blockers = Vec::new();

    compare_native_packages_to_cargo(&[native], &all_cargo, &required, &mut blockers);
    let classes = blockers.iter().map(|blocker| blocker.class.as_str()).collect::<BTreeSet<_>>();

    assert!(classes.contains("cargo-oracle-package-identity-mismatch"));
    assert!(classes.contains("native-missing-cargo-package"));
}

#[test]
fn parse_native_lockfile_text_extracts_source_identities_revisions_checksums_and_edges() {
    let facts = parse_native_lockfile_text(NativeTextParseInputs {
        path_label: "fixtures/Cargo.lock",
        text: r#"
version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
  "git-dep 0.2.0 (git+https://example.invalid/git-dep?rev=main#abcdef123456)",
  "path-dep",
  "serde 1.0.228 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "git-dep"
version = "0.2.0"
source = "git+https://example.invalid/git-dep?rev=main#abcdef123456"

[[package]]
name = "path-dep"
version = "0.3.0"

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "111122223333444455556666777788889999aaaabbbbccccddddeeeeffff0000"
"#,
    })
    .unwrap();

    assert_eq!(facts.packages.len(), 4usize);
    let app = facts.packages.iter().find(|package| package.name == "app").unwrap();
    assert_eq!(app.dependencies.len(), 3usize);
    assert!(
        app.dependencies
            .iter()
            .any(|dependency| dependency.name == "path-dep" && dependency.version.is_none())
    );
    assert!(app.dependencies.iter().any(|dependency| {
        dependency.name == "serde"
            && dependency.version.as_deref() == Some("1.0.228")
            && dependency.source.as_deref() == Some("registry+https://github.com/rust-lang/crates.io-index")
    }));
    let git_dep = facts.packages.iter().find(|package| package.name == "git-dep").unwrap();
    assert_eq!(git_dep.revision.as_deref(), Some("abcdef123456"));
    let serde = facts.packages.iter().find(|package| package.name == "serde").unwrap();
    assert_eq!(serde.checksum.as_deref(), Some("111122223333444455556666777788889999aaaabbbbccccddddeeeeffff0000"));
}

#[test]
fn parse_native_lockfile_text_rejects_malformed_package_records() {
    let err = parse_native_lockfile_text(NativeTextParseInputs {
        path_label: "bad/Cargo.lock",
        text: "[[package]]\nname = 'bad'\n",
    })
    .unwrap_err();

    assert!(err.contains("parsing lockfile bad/Cargo.lock"));
    assert!(err.contains("missing field `version`"));
}

#[test]
fn parse_native_manifest_text_extracts_core_workspace_package_target_and_dependency_facts() {
    let manifest = parse_native_manifest_text(NativeTextParseInputs {
        path_label: "fixtures/Cargo.toml",
        text: r#"
[workspace]
members = ["app", "crates/*"]

[workspace.package]
version = "1.2.3"
edition = "2024"

[workspace.dependencies]
serde = { version = "1", features = ["derive"], default-features = false }

[package]
name = "app"
version.workspace = true
edition.workspace = true
links = "app_native"

[dependencies]
local_dep = { path = "../local-dep" }
serde = { workspace = true }

[build-dependencies]
build_helper = { path = "../build-helper" }

[lib]
name = "app_core"
path = "src/lib.rs"

[[bin]]
name = "app-cli"
path = "src/bin/app.rs"

[target.'cfg(unix)'.dependencies]
unix_dep = { path = "../unix-dep" }
"#,
    })
    .unwrap();

    let package = manifest.package.as_ref().unwrap();
    let workspace = manifest.workspace.as_ref().unwrap();
    assert_eq!(package.name, "app");
    assert_eq!(package.links.as_deref(), Some("app_native"));
    assert!(package.version.workspace);
    assert!(package.edition.workspace);
    assert_eq!(workspace.members, vec!["app".to_string(), "crates/*".to_string()]);
    assert_eq!(workspace.package.version.as_deref(), Some("1.2.3"));
    assert_eq!(workspace.package.edition.as_deref(), Some("2024"));
    assert!(workspace.dependencies.contains_key("serde"));
    assert!(manifest.dependencies.contains_key("local_dep"));
    assert!(manifest.dependencies.contains_key("serde"));
    assert!(manifest.build_dependencies.contains_key("build_helper"));
    assert_eq!(manifest.lib.as_ref().unwrap().name.as_deref(), Some("app_core"));
    assert_eq!(manifest.bin[0].name.as_deref(), Some("app-cli"));
    assert!(manifest.target.contains_key("cfg(unix)"));
}

#[test]
fn parse_native_manifest_text_rejects_invalid_inherited_package_version() {
    let err = parse_native_manifest_text(NativeTextParseInputs {
        path_label: "bad/Cargo.toml",
        text: "[package]\nname = 'bad'\nversion = { workspace = true, unexpected = true }\n",
    })
    .unwrap_err();

    assert!(err.contains("parsing manifest bad/Cargo.toml"));
    assert!(err.contains("expected string or { workspace = true }"));
}

#[test]
fn native_manifest_package_build_path_and_false_control_targets() {
    let dir = TempDir::new().unwrap();
    let package_dir = dir.path().join("linked");
    let disabled_dir = dir.path().join("disabled");
    std::fs::create_dir_all(package_dir.join("builder")).unwrap();
    std::fs::create_dir_all(package_dir.join("src")).unwrap();
    std::fs::create_dir_all(disabled_dir.join("src")).unwrap();
    std::fs::write(
        package_dir.join("Cargo.toml"),
        "[package]\nname = \"linked\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"builder/main.rs\"\nlinks = \"linked_native\"\n",
    )
    .unwrap();
    std::fs::write(package_dir.join("builder/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(package_dir.join("src/lib.rs"), "pub fn linked() {}\n").unwrap();
    std::fs::write(
        disabled_dir.join("Cargo.toml"),
        "[package]\nname = \"disabled\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = false\n",
    )
    .unwrap();
    std::fs::write(disabled_dir.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(disabled_dir.join("src/lib.rs"), "pub fn disabled() {}\n").unwrap();
    let linked_manifest = read_native_manifest(&package_dir.join("Cargo.toml")).unwrap();
    let disabled_manifest = read_native_manifest(&disabled_dir.join("Cargo.toml")).unwrap();

    let linked_targets = native_targets_for_manifest(NativeTargetsForManifestInputs {
        source_root: &package_dir,
        package_name: "linked",
        package_version: "0.1.0",
        package_edition: "2021",
        manifest: &linked_manifest,
    })
    .unwrap();
    let disabled_targets = native_targets_for_manifest(NativeTargetsForManifestInputs {
        source_root: &disabled_dir,
        package_name: "disabled",
        package_version: "0.1.0",
        package_edition: "2021",
        manifest: &disabled_manifest,
    })
    .unwrap();

    assert_eq!(linked_manifest.package.as_ref().unwrap().links.as_deref(), Some("linked_native"));
    let build_target = linked_targets.iter().find(|target| target.kind == "custom-build").unwrap();
    assert_eq!(build_target.name, BUILD_SCRIPT_TARGET_NAME);
    assert!(build_target.source_path.ends_with("builder/main.rs"));
    assert!(disabled_targets.iter().all(|target| target.kind != "custom-build"));
}

#[test]
fn native_manifest_declared_edition_feeds_target_derivation_args() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("Cargo.toml");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(&manifest_path, "[package]\nname = 'editioned'\nversion = '0.1.0'\nedition = '2024'\n").unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    let package_id = "path+file://editioned#editioned@0.1.0".to_string();
    let packages = vec![CargoPackage {
        id: package_id.clone(),
        name: "editioned".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: vec![CargoTarget {
            name: "editioned".to_string(),
            kind: vec!["lib".to_string()],
            src_path: dir.path().join("src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let source_closure = summarize_source_closure(&packages, &[]).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&package_id),
        &source_closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let target = &package_planning.packages[0].targets[0];
    assert_eq!(target.edition, "2024");
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": package_id,
            "target": {"name": "editioned", "kind": ["lib"], "crate_types": ["lib"], "src_path": target.source_path.clone()},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });
    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert_eq!(native_units.units[0].edition, "2024");
    let graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();
    assert_eq!(rustc_edition_arg(&graph.derivations[0].derivation.args), "2024");
}

#[test]
fn native_manifest_workspace_edition_feeds_target_derivation_args() {
    let dir = TempDir::new().unwrap();
    let member_dir = dir.path().join("member");
    let manifest_path = member_dir.join("Cargo.toml");
    std::fs::create_dir_all(member_dir.join("src")).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = ['member']\n\n[workspace.package]\nedition = '2024'\n",
    )
    .unwrap();
    std::fs::write(
        &manifest_path,
        "[package]\nname = 'workspace-editioned'\nversion = '0.1.0'\nedition.workspace = true\n",
    )
    .unwrap();
    std::fs::write(member_dir.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    let package_id = "path+file://workspace-editioned#workspace-editioned@0.1.0".to_string();
    let packages = vec![CargoPackage {
        id: package_id.clone(),
        name: "workspace-editioned".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: vec![CargoTarget {
            name: "workspace-editioned".to_string(),
            kind: vec!["lib".to_string()],
            src_path: member_dir.join("src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let source_closure = summarize_source_closure(&packages, &[]).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&package_id),
        &source_closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let target = &package_planning.packages[0].targets[0];
    assert_eq!(target.edition, "2024");
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": package_id,
            "target": {"name": "workspace-editioned", "kind": ["lib"], "crate_types": ["lib"], "src_path": target.source_path.clone()},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });
    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert_eq!(native_units.units[0].edition, "2024");
    let graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();
    assert_eq!(rustc_edition_arg(&graph.derivations[0].derivation.args), "2024");
}

#[test]
fn native_manifest_missing_edition_uses_cargo_default() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("Cargo.toml");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(&manifest_path, "[package]\nname = 'defaulted'\nversion = '0.1.0'\n").unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    let package_id = "path+file://defaulted#defaulted@0.1.0".to_string();
    let packages = vec![CargoPackage {
        id: package_id.clone(),
        name: "defaulted".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: vec![CargoTarget {
            name: "defaulted".to_string(),
            kind: vec!["lib".to_string()],
            src_path: dir.path().join("src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let source_closure = summarize_source_closure(&packages, &[]).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&package_id),
        &source_closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let target = &package_planning.packages[0].targets[0];
    assert_eq!(target.edition, DEFAULT_RUST_EDITION);
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": package_id,
            "target": {"name": "defaulted", "kind": ["lib"], "crate_types": ["lib"], "src_path": target.source_path.clone()},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });
    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert_eq!(native_units.units[0].edition, DEFAULT_RUST_EDITION);
    let graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();
    assert_eq!(rustc_edition_arg(&graph.derivations[0].derivation.args), DEFAULT_RUST_EDITION);
}

#[test]
fn native_manifest_proc_macro_alias_feeds_target_planning() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("Cargo.toml");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        &manifest_path,
        "[package]\nname = 'spez'\nversion = '0.1.2'\nedition = '2021'\n\n[lib]\nproc_macro = true\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "extern crate proc_macro;\n").unwrap();
    let manifest = read_native_manifest(&manifest_path).unwrap();

    let targets = native_targets_for_manifest(NativeTargetsForManifestInputs {
        source_root: dir.path(),
        package_name: "spez",
        package_version: "0.1.2",
        package_edition: "2021",
        manifest: &manifest,
    })
    .unwrap();

    assert_eq!(targets.len(), 1usize);
    assert_eq!(targets[0].name, "spez");
    assert_eq!(targets[0].kind, "proc-macro");
}

#[test]
fn native_manifest_declared_edition_feeds_host_derivation_args() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("Cargo.toml");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        &manifest_path,
        "[package]\nname = 'mac'\nversion = '0.1.0'\nedition = '2024'\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "extern crate proc_macro;\n").unwrap();
    let package_id = "path+file://mac#mac@0.1.0".to_string();
    let packages = vec![CargoPackage {
        id: package_id.clone(),
        name: "mac".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: vec![CargoTarget {
            name: "mac".to_string(),
            kind: vec!["proc-macro".to_string()],
            src_path: dir.path().join("src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let source_closure = summarize_source_closure(&packages, &[]).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&package_id),
        &source_closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let target = &package_planning.packages[0].targets[0];
    assert_eq!(target.edition, "2024");
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": package_id,
            "target": {"name": "mac", "kind": ["proc-macro"], "crate_types": ["proc-macro"], "src_path": target.source_path.clone()},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });
    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    assert!(native_units.ready, "{:#?}", native_units.blockers);
    let native_hosts = summarize_native_host_unit_graph_planning(
        &unit_graph,
        &source_closure,
        &empty_registry_planning(),
        &package_planning,
        &native_units,
        &plan_options,
    )
    .unwrap();
    assert!(native_hosts.ready, "{:#?}", native_hosts.blockers);
    assert_eq!(native_hosts.host_units[0].edition, "2024");
    let graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        Some(&native_hosts),
    )
    .unwrap();
    let host_derivation = graph.derivations.iter().find(|derivation| derivation.execution_kind == "host").unwrap();
    assert_eq!(rustc_edition_arg(&host_derivation.derivation.args), "2024");
}

#[test]
fn native_registry_source_planning_binds_declared_vendor_source() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let vendor_dir = dir.path().join("vendor");
    let dep_dir = vendor_dir.join("dep-crate-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep_crate = { package = \"dep-crate\", version = \"0.1.0\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { dep_crate::dep() }\n").unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn dep() -> u32 { 7 }\n").unwrap();
    let checksum = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    write_test_vendor_checksum_manifest(&dep_dir, checksum, &["Cargo.toml", "src/lib.rs"]);
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    let registry_source = "registry+https://github.com/rust-lang/crates.io-index".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: dep_id.clone(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: Some(registry_source.clone()),
            manifest_path: dep_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "dep-crate".to_string(),
                kind: vec!["lib".to_string()],
                src_path: dep_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: Some(registry_source),
        checksum: Some(checksum.to_string()),
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let registry_planning =
        summarize_native_registry_source_planning(dir.path(), &packages, &lock_packages, &lockfile).unwrap();
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        &[app_id, dep_id],
        &source_closure,
        &registry_planning,
        &empty_git_planning(),
    )
    .unwrap();

    assert!(registry_planning.ready, "{:#?}", registry_planning.blockers);
    assert_eq!(registry_planning.sources.len(), 1);
    let registry_source = &registry_planning.sources[0];
    assert_eq!(registry_source.name, "dep-crate");
    assert_eq!(registry_source.checksum, checksum);
    assert_eq!(registry_source.source_digest.algorithm, PATH_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(registry_source.source_digest.value.len(), 64);
    assert!(registry_planning.non_claims.contains(&"no-ambient-cargo-cache".to_string()));
    assert!(package_planning.ready, "{:#?}", package_planning.blockers);
    assert_eq!(package_planning.packages.len(), 2);
    let app = package_planning.packages.iter().find(|package| package.name == "app").unwrap();
    assert_eq!(app.path_dependencies[0].manifest_path, normalize_path_string(&dep_dir.join("Cargo.toml")));
}

#[test]
fn no_cargo_capture_binds_declared_vendored_registry_source() {
    const DEP_CHECKSUM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let dep_dir = dir.path().join("vendor-deps/dep-crate-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep-crate = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { dep_crate::dep() }\n").unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn dep() -> u32 { 7 }\n").unwrap();
    write_test_vendor_checksum_manifest(&dep_dir, DEP_CHECKSUM, &["Cargo.toml", "src/lib.rs"]);
    std::fs::write(
        dir.path().join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep-crate\",\n]\n\n[[package]]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{DEP_CHECKSUM}\"\n",
        ),
    )
    .unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(dir.path())
    };

    let receipt = capture_rust_plan(&plan_options).unwrap();

    assert!(receipt.cargo_mode.no_cargo_oracle);
    assert!(
        receipt.native_registry_source_planning.ready,
        "{:#?}",
        receipt.native_registry_source_planning.blockers
    );
    assert_eq!(receipt.native_registry_source_planning.sources.len(), 1);
    assert_eq!(receipt.native_registry_source_planning.sources[0].checksum, DEP_CHECKSUM);
    assert!(
        receipt.native_package_target_planning.ready,
        "{:#?}",
        receipt.native_package_target_planning.blockers
    );
    assert!(receipt.native_unit_graph_planning.ready, "{:#?}", receipt.native_unit_graph_planning.blockers);
    assert!(receipt.unit_derivation_graph.ready, "{:#?}", receipt.unit_derivation_graph.blockers);
}

#[test]
fn no_cargo_capture_reports_vendor_package_checksum_drift_with_digest_evidence() {
    let dir = TempDir::new().unwrap();
    let dep_dir = write_test_no_cargo_registry_source_workspace(dir.path(), TEST_DIGEST_A, TEST_DIGEST_B);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(dir.path())
    };

    let receipt = capture_rust_plan(&plan_options).unwrap();

    assert!(dep_dir.join(CARGO_VENDOR_CHECKSUM_FILE_NAME).is_file());
    assert!(receipt.cargo_mode.no_cargo_oracle);
    assert!(!receipt.native_registry_source_planning.ready);
    let blocker = receipt
        .native_registry_source_planning
        .blockers
        .iter()
        .find(|blocker| blocker.class == "vendor-checksum-mismatch")
        .unwrap();
    assert_eq!(
        blocker.package_id.as_deref(),
        Some("registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0")
    );
    assert_eq!(blocker.planning_path.as_deref(), Some(VENDOR_CHECKSUM_PLANNING_PATH));
    assert_eq!(blocker.digest_algorithm.as_deref(), Some(CARGO_VENDOR_PACKAGE_DIGEST_ALGORITHM));
    assert_eq!(blocker.digest_subject.as_deref(), Some("package"));
    assert_eq!(blocker.expected_digest.as_deref(), Some(TEST_DIGEST_A));
    assert_eq!(blocker.actual_digest.as_deref(), Some(TEST_DIGEST_B));
    assert!(
        blocker
            .checksum_manifest_path
            .as_deref()
            .is_some_and(|path| path.ends_with(CARGO_VENDOR_CHECKSUM_FILE_NAME))
    );
    assert!(!receipt.unit_derivation_graph.ready);
}

#[test]
fn no_cargo_capture_reports_vendor_file_checksum_drift_with_digest_evidence() {
    let dir = TempDir::new().unwrap();
    let dep_dir = write_test_no_cargo_registry_source_workspace(dir.path(), TEST_DIGEST_A, TEST_DIGEST_A);
    let dep_source = dep_dir.join("src/lib.rs");
    let original_digest = cargo_sha256_file_hex(&dep_source).unwrap();
    std::fs::write(&dep_source, "pub fn dep() -> u32 { 8 }\n").unwrap();
    let changed_digest = cargo_sha256_file_hex(&dep_source).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(dir.path())
    };

    let receipt = capture_rust_plan(&plan_options).unwrap();

    assert_ne!(original_digest, changed_digest);
    assert!(!receipt.native_registry_source_planning.ready);
    let blocker = receipt
        .native_registry_source_planning
        .blockers
        .iter()
        .find(|blocker| blocker.class == "vendor-file-checksum-mismatch")
        .unwrap();
    assert_eq!(blocker.planning_path.as_deref(), Some(VENDOR_CHECKSUM_PLANNING_PATH));
    assert_eq!(blocker.digest_algorithm.as_deref(), Some(CARGO_VENDOR_FILE_DIGEST_ALGORITHM));
    assert_eq!(blocker.digest_subject.as_deref(), Some("src/lib.rs"));
    assert_eq!(blocker.expected_digest.as_deref(), Some(original_digest.as_str()));
    assert_eq!(blocker.actual_digest.as_deref(), Some(changed_digest.as_str()));
    assert!(!receipt.unit_derivation_graph.ready);
}

#[test]
fn no_cargo_capture_binds_captured_git_source() {
    const GIT_REVISION: &str = "abcdef123456";
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let git_dir = dir.path().join("vendor-deps/wu-manber-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(git_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nwu_manber = {{ package = \"wu-manber\", git = \"https://example.invalid/wu-manber.git\", rev = \"{GIT_REVISION}\" }}\n",
        ),
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { wu_manber::scan() }\n").unwrap();
    std::fs::write(
        git_dir.join("Cargo.toml"),
        "[package]\nname = \"wu-manber\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"wu_manber\"\npath = \"src/lib.rs\"\n",
    )
    .unwrap();
    std::fs::write(git_dir.join("src/lib.rs"), "pub fn scan() -> u32 { 7 }\n").unwrap();
    std::fs::write(
        dir.path().join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"wu-manber\",\n]\n\n[[package]]\nname = \"wu-manber\"\nversion = \"0.1.0\"\nsource = \"git+https://example.invalid/wu-manber.git#{GIT_REVISION}\"\n",
        ),
    )
    .unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(dir.path())
    };

    let receipt = capture_rust_plan(&plan_options).unwrap();

    assert!(receipt.cargo_mode.no_cargo_oracle);
    assert!(receipt.native_git_source_planning.ready, "{:#?}", receipt.native_git_source_planning.blockers);
    assert_eq!(receipt.native_git_source_planning.sources.len(), 1);
    let source = &receipt.native_git_source_planning.sources[0];
    assert_eq!(source.name, "wu-manber");
    assert_eq!(source.resolved_revision, GIT_REVISION);
    assert_eq!(source.manifest_path, normalize_path_string(&git_dir.join("Cargo.toml")));
    assert!(
        receipt.native_package_target_planning.ready,
        "{:#?}",
        receipt.native_package_target_planning.blockers
    );
    assert!(receipt.native_unit_graph_planning.ready, "{:#?}", receipt.native_unit_graph_planning.blockers);
    assert!(receipt.unit_derivation_graph.ready, "{:#?}", receipt.unit_derivation_graph.blockers);
}

#[test]
fn no_cargo_capture_blocks_missing_vendored_registry_source() {
    const DEP_CHECKSUM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep-crate = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { 1 }\n").unwrap();
    std::fs::write(
        dir.path().join("Cargo.lock"),
        format!(
            "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep-crate\",\n]\n\n[[package]]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{DEP_CHECKSUM}\"\n",
        ),
    )
    .unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        no_cargo_oracle: true,
        ..options(dir.path())
    };

    let receipt = capture_rust_plan(&plan_options).unwrap();

    assert!(receipt.cargo_mode.no_cargo_oracle);
    assert!(!receipt.native_registry_source_planning.ready);
    assert!(
        receipt
            .native_registry_source_planning
            .blockers
            .iter()
            .any(|blocker| blocker.class == "missing-declared-vendor-root")
    );
    assert!(!receipt.unit_derivation_graph.ready);
    assert!(receipt.cargo_mode.blockers.contains(&"native-package-target-planning-blocked".to_string()));
}

#[test]
fn registry_dependency_source_uses_exact_version_when_names_repeat() {
    let dir = TempDir::new().unwrap();
    let impl_1_manifest = dir.path().join("thiserror-impl-1.0.69/Cargo.toml");
    let impl_2_manifest = dir.path().join("thiserror-impl-2.0.18/Cargo.toml");
    let mut registry = empty_registry_planning();
    registry.sources = vec![
        test_registry_source("thiserror-impl", "1.0.69", &impl_1_manifest),
        test_registry_source("thiserror-impl", "2.0.18", &impl_2_manifest),
    ];
    let dependency: toml::Value = toml::from_str("version = \"=2.0.18\"").unwrap();

    let selected = registry_dependency_source("thiserror-impl", &dependency, &registry).unwrap().unwrap();

    assert_eq!(selected.name, "thiserror-impl");
    assert_eq!(selected.version, "2.0.18");
    assert_eq!(selected.manifest_path, normalize_path_string(&impl_2_manifest));
    assert_ne!(selected.manifest_path, normalize_path_string(&impl_1_manifest));

    let prefix_dependency: toml::Value = toml::from_str("version = \"2.0\"").unwrap();
    let prefix_selected = registry_dependency_source("thiserror-impl", &prefix_dependency, &registry).unwrap().unwrap();
    assert_eq!(prefix_selected.version, "2.0.18");
    assert_eq!(prefix_selected.manifest_path, normalize_path_string(&impl_2_manifest));

    let string_dependency = toml::Value::String("2.0".to_string());
    let string_selected = registry_dependency_source("thiserror-impl", &string_dependency, &registry).unwrap().unwrap();
    assert_eq!(string_selected.version, "2.0.18");
    assert_eq!(string_selected.manifest_path, normalize_path_string(&impl_2_manifest));
}

#[test]
fn registry_dependency_source_uses_default_caret_semver_compatibility() {
    let dir = TempDir::new().unwrap();
    let mut registry = empty_registry_planning();
    registry.sources = vec![
        test_registry_source("bitflags", "1.3.2", &dir.path().join("bitflags-1.3.2/Cargo.toml")),
        test_registry_source("bitflags", "2.11.0", &dir.path().join("bitflags-2.11.0/Cargo.toml")),
    ];
    let dependency: toml::Value = toml::from_str("version = \"2.4.0\"").unwrap();

    let selected = registry_dependency_source("bitflags", &dependency, &registry).unwrap().unwrap();

    assert_eq!(selected.name, "bitflags");
    assert_eq!(selected.version, "2.11.0");
}

#[test]
fn registry_dependency_source_uses_highest_matching_comparator_range() {
    let dir = TempDir::new().unwrap();
    let mut registry = empty_registry_planning();
    registry.sources = vec![
        test_registry_source("getrandom", "0.2.17", &dir.path().join("getrandom-0.2.17/Cargo.toml")),
        test_registry_source("getrandom", "0.3.4", &dir.path().join("getrandom-0.3.4/Cargo.toml")),
        test_registry_source("getrandom", "0.4.2", &dir.path().join("getrandom-0.4.2/Cargo.toml")),
    ];
    let dependency: toml::Value = toml::from_str("version = \">=0.3.0, <0.5\"").unwrap();

    let selected = registry_dependency_source("getrandom", &dependency, &registry).unwrap().unwrap();

    assert_eq!(selected.name, "getrandom");
    assert_eq!(selected.version, "0.4.2");
}

#[test]
fn registry_dependency_source_rejects_missing_exact_same_name_version() {
    let dir = TempDir::new().unwrap();
    let mut registry = empty_registry_planning();
    registry.sources = vec![
        test_registry_source("thiserror-impl", "1.0.69", &dir.path().join("thiserror-impl-1.0.69/Cargo.toml")),
        test_registry_source("thiserror-impl", "2.0.18", &dir.path().join("thiserror-impl-2.0.18/Cargo.toml")),
    ];
    let dependency: toml::Value = toml::from_str("version = \"=3.0.0\"").unwrap();

    let err = registry_dependency_source("thiserror-impl", &dependency, &registry).unwrap_err();

    assert_eq!(err.class, "missing-registry-dependency-version");
    assert!(err.message.contains("thiserror-impl"));
    assert!(err.message.contains("1.0.69"));
    assert!(err.message.contains("2.0.18"));
}

#[test]
fn inherited_workspace_dependency_features_are_additive() {
    let dir = TempDir::new().unwrap();
    let member = dir.path().join("member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nserde = { version = \"1.0\", features = [\"derive\"] }\n",
    )
    .unwrap();
    let mut registry = empty_registry_planning();
    let serde_manifest = dir.path().join("serde-1.0.228/Cargo.toml");
    std::fs::create_dir_all(serde_manifest.parent().unwrap()).unwrap();
    std::fs::write(&serde_manifest, "[package]\nname = \"serde\"\nversion = \"1.0.228\"\n").unwrap();
    registry.sources = vec![test_registry_source("serde", "1.0.228", &serde_manifest)];
    let git = empty_git_planning();
    let dependencies =
        BTreeMap::from([("serde".to_string(), toml::from_str("workspace = true\nfeatures = [\"alloc\"]").unwrap())]);

    let (summaries, selected) = native_workspace_dependencies(NativeWorkspaceDependenciesInputs {
        workspace_root: dir.path(),
        member_package_id: "path+file:///member#member@0.1.0",
        dependencies: &dependencies,
        package_id: Some("path+file:///member#member@0.1.0".to_string()),
        registry_sources: &registry,
        git_sources: &git,
    })
    .unwrap();

    assert_eq!(selected.len(), 1);
    assert_eq!(summaries[0].inherited_features, vec!["alloc".to_string(), "derive".to_string()]);
    // Optionality and platform selection follow Cargo: a member may mark an
    // inherited dependency optional, but may not select a platform.
    let optional =
        BTreeMap::from([("serde".to_string(), toml::from_str("workspace = true\noptional = true").unwrap())]);
    let (_, optional_selected) = native_workspace_dependencies(NativeWorkspaceDependenciesInputs {
        workspace_root: dir.path(),
        member_package_id: "path+file:///member#member@0.1.0",
        dependencies: &optional,
        package_id: Some("path+file:///member#member@0.1.0".to_string()),
        registry_sources: &registry,
        git_sources: &git,
    })
    .unwrap();
    assert_eq!(optional_selected.len(), 1);
    std::fs::create_dir_all(dir.path().join("crates")).unwrap();
    std::fs::write(dir.path().join("crates/Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"1.0.0\"\n").unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nserde = { version = \"1.0\", features = [\"derive\"] }\nlocal = { path = \"crates\" }\n",
    )
    .unwrap();
    let local = BTreeMap::from([("local".to_string(), toml::from_str("workspace = true").unwrap())]);
    let (_, local_selected) = native_workspace_dependencies(NativeWorkspaceDependenciesInputs {
        workspace_root: dir.path(),
        member_package_id: "path+file:///member#member@0.1.0",
        dependencies: &local,
        package_id: Some("path+file:///member#member@0.1.0".to_string()),
        registry_sources: &registry,
        git_sources: &git,
    })
    .unwrap();
    assert_eq!(local_selected[0].manifest_path, normalize_path_string(&dir.path().join("crates/Cargo.toml")));
    // A member `default-features` value takes precedence over the inherited
    // one, matching Cargo's inherited-dependency override.
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nserde = { version = \"1.0\", features = [\"derive\"], default-features = false }\n",
    )
    .unwrap();
    let overridden =
        BTreeMap::from([("serde".to_string(), toml::from_str("workspace = true\ndefault-features = true").unwrap())]);
    let (summaries, selected_override) = native_workspace_dependencies(NativeWorkspaceDependenciesInputs {
        workspace_root: dir.path(),
        member_package_id: "path+file:///member#member@0.1.0",
        dependencies: &overridden,
        package_id: Some("path+file:///member#member@0.1.0".to_string()),
        registry_sources: &registry,
        git_sources: &git,
    })
    .unwrap();
    assert_eq!(selected_override.len(), 1);
    assert_eq!(summaries[0].inherited_default_features, Some(true));
}

#[test]
fn build_mode_dev_dependency_requirements_do_not_block_package_facts() {
    let dir = TempDir::new().unwrap();
    let mut registry = empty_registry_planning();
    registry.sources = vec![
        test_registry_source("redb", "2.6.4", &dir.path().join("redb-2.6.4/Cargo.toml")),
        test_registry_source("redb", "3.1.3", &dir.path().join("redb-3.1.3/Cargo.toml")),
    ];
    let git = empty_git_planning();
    let dev =
        BTreeMap::from([("redb2_6".to_string(), toml::from_str("version = \"=2.6.0\"\npackage = \"redb\"").unwrap())]);

    let resolved = native_dev_dependencies(NativeDevDependenciesInputs {
        source_root: dir.path(),
        dependencies: &dev,
        package_id: None,
        registry_sources: &registry,
        git_sources: &git,
        is_strict_material: false,
    })
    .unwrap();
    // A planning-workspace member keeps its dev material strict, so the same
    // absence is rejected there.
    assert!(
        native_dev_dependencies(NativeDevDependenciesInputs {
            source_root: dir.path(),
            dependencies: &dev,
            package_id: None,
            registry_sources: &registry,
            git_sources: &git,
            is_strict_material: true,
        })
        .is_err()
    );

    assert!(resolved.is_empty());
    // The same unsatisfiable exact requirement still rejects a real build edge.
    assert!(native_dependency_source("redb2_6", &dev["redb2_6"], &registry, &git).is_err());
}

#[test]
fn native_unit_graph_adds_transitive_registry_producer_unit() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let vendor_dir = dir.path().join("vendor");
    let dep_dir = vendor_dir.join("dep-crate-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep_crate = { package = \"dep-crate\", version = \"0.1.0\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { dep_crate::dep() }\n").unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn dep() -> u32 { 7 }\n").unwrap();
    let checksum = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    write_test_vendor_checksum_manifest(&dep_dir, checksum, &["Cargo.toml", "src/lib.rs"]);
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    let registry_source = "registry+https://github.com/rust-lang/crates.io-index".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: dep_id.clone(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: Some(registry_source.clone()),
            manifest_path: dep_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "dep-crate".to_string(),
                kind: vec!["lib".to_string()],
                src_path: dep_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: Some(registry_source),
        checksum: Some(checksum.to_string()),
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let registry_planning =
        summarize_native_registry_source_planning(dir.path(), &packages, &lock_packages, &lockfile).unwrap();
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&app_id),
        &source_closure,
        &registry_planning,
        &empty_git_planning(),
    )
    .unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": app_dir.join("src/lib.rs").display().to_string(), "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let derivation_graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();

    assert!(registry_planning.ready, "{:#?}", registry_planning.blockers);
    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert!(
        native_units
            .units
            .iter()
            .any(|unit| unit.package_id.contains("dep-crate@0.1.0") && unit.target_kind == "lib")
    );
    assert!(derivation_graph.ready, "{:#?}", derivation_graph.blockers);
    assert!(
        derivation_graph
            .derivations
            .iter()
            .any(|unit| unit.package_id.contains("dep-crate@0.1.0") && unit.target_kind == "lib")
    );
}

#[test]
fn native_unit_graph_filters_package_self_dependency_from_lib_unit() {
    let dir = TempDir::new().unwrap();
    let package_id = "path+file://app#app@0.1.0".to_string();
    let mut package = test_native_package(&package_id, "app", "lib", Vec::new());
    package.targets.push(NativeTargetPlanningSummary {
        name: "app-bin".to_string(),
        kind: "bin".to_string(),
        crate_name: "app_bin".to_string(),
        source_path: "/test/app/src/main.rs".to_string(),
        edition: "2021".to_string(),
    });
    let package_planning = test_package_planning(vec![package]);
    let source_closure = test_source_closure(&package_planning.packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": package_id,
                "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": package_id,
                "target": {"name": "app-bin", "kind": ["bin"], "crate_types": ["bin"], "src_path": "/test/app/src/main.rs", "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": package_id, "extern_crate_name": "app"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    let lib_unit = native_units.units.iter().find(|unit| unit.target_kind == "lib").expect("lib unit planned");
    let bin_unit = native_units.units.iter().find(|unit| unit.target_kind == "bin").expect("bin unit planned");
    assert!(lib_unit.dependency_artifacts.is_empty());
    assert_eq!(bin_unit.dependency_artifacts, vec![test_dependency_artifact(&package_id, "app")]);
}

#[test]
fn native_unit_graph_follows_native_dependency_facts_without_cargo_unit_edges() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let extra_id = "registry+https://github.com/rust-lang/crates.io-index#extra-crate@0.1.0".to_string();
    let dep_manifest = "/test/dep-crate/Cargo.toml".to_string();
    let extra_manifest = "/test/extra-crate/Cargo.toml".to_string();
    let app = test_native_package(&app_id, "app", "lib", vec![
        NativePathDependencySummary {
            name: "dep_crate".to_string(),
            manifest_path: dep_manifest.clone(),
        },
        NativePathDependencySummary {
            name: "extra_crate".to_string(),
            manifest_path: extra_manifest.clone(),
        },
    ]);
    let mut dep = test_native_package(&dep_id, "dep-crate", "lib", Vec::new());
    dep.manifest_path = dep_manifest;
    let mut extra = test_native_package(&extra_id, "extra-crate", "lib", Vec::new());
    extra.manifest_path = extra_manifest;
    let packages = vec![app, dep, extra];
    let source_closure = test_source_closure(&packages);
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert!(native_units.units.iter().any(|unit| unit.package_id == dep_id));
    assert!(native_units.units.iter().any(|unit| unit.package_id == extra_id));
    let app_unit = native_units.units.iter().find(|unit| unit.package_id == app_id).unwrap();
    assert_eq!(app_unit.dependency_artifacts.len(), 2);
    assert!(app_unit.dependency_artifacts.iter().any(|dependency| dependency.package_id == dep_id));
    assert!(app_unit.dependency_artifacts.iter().any(|dependency| dependency.package_id == extra_id));
}

#[test]
fn native_unit_graph_uses_lib_crate_name_when_package_name_differs() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#new_debug_unreachable@1.0.6".to_string();
    let dep_manifest = "/test/new_debug_unreachable/Cargo.toml".to_string();
    let app = test_native_package(&app_id, "app", "lib", vec![NativePathDependencySummary {
        name: "new_debug_unreachable".to_string(),
        manifest_path: dep_manifest.clone(),
    }]);
    let mut dep = test_native_package(&dep_id, "new_debug_unreachable", "lib", Vec::new());
    dep.manifest_path = dep_manifest;
    dep.targets[0].name = "debug_unreachable".to_string();
    dep.targets[0].crate_name = "debug_unreachable".to_string();
    let packages = vec![app, dep];
    let source_closure = test_source_closure(&packages);
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    let app_unit = native_units.units.iter().find(|unit| unit.package_id == app_id).unwrap();
    assert_eq!(app_unit.dependency_artifacts.len(), 1usize);
    assert_eq!(app_unit.dependency_artifacts[0].name, "debug_unreachable");
    assert_eq!(app_unit.dependency_artifacts[0].artifact, format!("artifact:{dep_id}:debug_unreachable"));
}

#[test]
fn native_unit_graph_adds_build_dependency_producer_unit() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let build_dep_id = "registry+https://github.com/rust-lang/crates.io-index#build-helper@0.1.0".to_string();
    let build_dep_manifest = "/test/build-helper/Cargo.toml".to_string();
    let mut app = test_native_package(&app_id, "app", "lib", Vec::new());
    app.build_dependencies.push(NativePathDependencySummary {
        name: "build_helper".to_string(),
        manifest_path: build_dep_manifest.clone(),
    });
    let mut build_dep = test_native_package(&build_dep_id, "build-helper", "lib", Vec::new());
    build_dep.manifest_path = build_dep_manifest;
    let packages = vec![app, build_dep];
    let source_closure = test_source_closure(&packages);
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": []
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert!(native_units.units.iter().any(|unit| unit.package_id == app_id));
    assert!(native_units.units.iter().any(|unit| unit.package_id == build_dep_id));
}

#[test]
fn native_unit_graph_keeps_selected_lib_dependency_with_host_target_sibling() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let mut dep = test_native_package(&dep_id, "dep-crate", "lib", Vec::new());
    dep.targets.push(NativeTargetPlanningSummary {
        name: "build-script-build".to_string(),
        kind: "custom-build".to_string(),
        crate_name: "build_script_build".to_string(),
        source_path: "/test/dep-crate/build.rs".to_string(),
        edition: "2021".to_string(),
    });
    let app = test_native_package(&app_id, "app", "lib", vec![NativePathDependencySummary {
        name: "dep_crate".to_string(),
        manifest_path: "/test/dep-crate/Cargo.toml".to_string(),
    }]);
    dep.manifest_path = "/test/dep-crate/Cargo.toml".to_string();
    let packages = vec![app, dep];
    let source_closure = test_source_closure(&packages);
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert!(native_units.units.iter().any(|unit| unit.package_id == dep_id && unit.target_kind == "lib"));
    let app_unit = native_units.units.iter().find(|unit| unit.package_id == app_id).unwrap();
    assert_eq!(app_unit.dependency_artifacts.len(), 1);
    assert_eq!(app_unit.dependency_artifacts[0].package_id, dep_id);
}

#[test]
fn native_unit_graph_blocks_native_dependency_without_package_fact() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let packages = vec![test_native_package(&app_id, "app", "lib", vec![
        NativePathDependencySummary {
            name: "dep_crate".to_string(),
            manifest_path: "/test/dep-crate/Cargo.toml".to_string(),
        },
    ])];
    let source_closure = test_source_closure(&packages);
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let derivation_graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();

    assert!(!native_units.ready);
    assert!(native_units.blockers.iter().any(|blocker| blocker.class == "unresolved-path-dependency-edge"));
    assert!(!derivation_graph.ready);
    assert!(derivation_graph.blockers.iter().any(|blocker| blocker.class == "unresolved-path-dependency-edge"));
}

#[test]
fn native_unit_graph_blocks_native_dependency_without_source_fact() {
    let dir = TempDir::new().unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let dep_manifest = "/test/dep-crate/Cargo.toml".to_string();
    let app = test_native_package(&app_id, "app", "lib", vec![NativePathDependencySummary {
        name: "dep_crate".to_string(),
        manifest_path: dep_manifest.clone(),
    }]);
    let mut dep = test_native_package(&dep_id, "dep-crate", "lib", Vec::new());
    dep.manifest_path = dep_manifest;
    let packages = vec![app, dep];
    let mut source_closure = test_source_closure(&packages);
    source_closure.sources.retain(|source| source.package_id == app_id);
    source_closure.source_count = source_closure.sources.len();
    let package_planning = test_package_planning(packages);
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": "/test/app/src/lib.rs", "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let derivation_graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();

    assert!(!native_units.ready);
    assert!(native_units.blockers.iter().any(|blocker| blocker.class == "missing-source-input"));
    assert!(!derivation_graph.ready);
    assert!(derivation_graph.blockers.iter().any(|blocker| blocker.class == "missing-source-input"));
}

#[test]
fn native_unit_graph_blocks_registry_dependency_without_lib_producer() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let vendor_dir = dir.path().join("vendor");
    let dep_dir = vendor_dir.join("dep-crate-0.1.0");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep_crate = { package = \"dep-crate\", version = \"0.1.0\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { 1 }\n").unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"dep-crate\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(dep_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let checksum = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    write_test_vendor_checksum_manifest(&dep_dir, checksum, &["Cargo.toml", "src/main.rs"]);
    std::fs::write(
        dir.path().join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    let registry_source = "registry+https://github.com/rust-lang/crates.io-index".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: dep_id.clone(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: Some(registry_source.clone()),
            manifest_path: dep_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "dep-crate".to_string(),
                kind: vec!["bin".to_string()],
                src_path: dep_dir.join("src/main.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: Some(registry_source),
        checksum: Some(checksum.to_string()),
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let registry_planning =
        summarize_native_registry_source_planning(dir.path(), &packages, &lock_packages, &lockfile).unwrap();
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&app_id),
        &source_closure,
        &registry_planning,
        &empty_git_planning(),
    )
    .unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": app_id,
            "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": app_dir.join("src/lib.rs").display().to_string(), "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": dep_id, "extern_crate_name": "dep_crate"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &source_closure, &package_planning, &plan_options).unwrap();
    let derivation_graph = summarize_unit_derivation_graph_with_native(
        &unit_graph,
        &source_closure,
        &plan_options,
        Some(&native_units),
        None,
    )
    .unwrap();

    assert!(registry_planning.ready, "{:#?}", registry_planning.blockers);
    assert!(!native_units.ready);
    assert!(native_units.blockers.iter().any(|blocker| blocker.class == "missing-native-dependency-producer"));
    assert!(!derivation_graph.ready);
    assert!(
        derivation_graph
            .blockers
            .iter()
            .any(|blocker| blocker.class == "missing-native-dependency-producer")
    );
}

#[test]
fn native_registry_source_planning_blocks_missing_vendor_material() {
    let dir = TempDir::new().unwrap();
    let registry_source = "registry+https://github.com/rust-lang/crates.io-index".to_string();
    let packages = vec![CargoPackage {
        id: "registry+https://github.com/rust-lang/crates.io-index#dep-crate@0.1.0".to_string(),
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: Some(registry_source.clone()),
        manifest_path: dir.path().join("ambient-cargo-cache/dep-crate-0.1.0/Cargo.toml").display().to_string(),
        targets: vec![CargoTarget {
            name: "dep-crate".to_string(),
            kind: vec!["lib".to_string()],
            src_path: dir.path().join("ambient-cargo-cache/dep-crate-0.1.0/src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let lock_packages = vec![LockPackage {
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: Some(registry_source),
        checksum: Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()),
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };

    let registry_planning =
        summarize_native_registry_source_planning(dir.path(), &packages, &lock_packages, &lockfile).unwrap();

    assert!(!registry_planning.ready);
    assert_eq!(registry_planning.comparison_status, "blocked");
    assert!(registry_planning.sources.is_empty());
    assert!(registry_planning.blockers.iter().any(|blocker| blocker.class == "missing-declared-vendor-root"));
}

#[test]
fn declared_vendor_git_manifest_normalizes_cargo_source_closure_input() {
    let dir = TempDir::new().unwrap();
    let captured_manifest = dir.path().join("cargo-git/package/Cargo.toml");
    let vendor_manifest = dir.path().join("vendor-deps/git-package/Cargo.toml");
    std::fs::create_dir_all(captured_manifest.parent().unwrap()).unwrap();
    std::fs::create_dir_all(vendor_manifest.parent().unwrap()).unwrap();
    std::fs::write(&captured_manifest, "[package]\nname = 'git-package'\nversion = '0.1.0'\n").unwrap();
    std::fs::write(&vendor_manifest, "[package]\nname = 'git-package'\nversion = '0.1.0'\n").unwrap();
    let package = CargoPackage {
        id: "git+https://example.invalid/repo.git#git-package@0.1.0".to_string(),
        name: "git-package".to_string(),
        version: "0.1.0".to_string(),
        source: Some("git+https://example.invalid/repo.git#abcdef123456".to_string()),
        manifest_path: normalize_path_string(&captured_manifest),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };

    let normalized = cargo_packages_with_declared_git_manifests(dir.path(), std::slice::from_ref(&package));

    assert_eq!(normalized.len(), 1);
    assert_eq!(normalized[0].manifest_path, normalize_path_string(&vendor_manifest));
    assert_eq!(normalized[0].id, package.id);
    assert_ne!(normalized[0].manifest_path, package.manifest_path);
}

#[test]
fn missing_declared_vendor_git_manifest_preserves_captured_source_path() {
    let dir = TempDir::new().unwrap();
    let captured_manifest = dir.path().join("cargo-git/package/Cargo.toml");
    std::fs::create_dir_all(captured_manifest.parent().unwrap()).unwrap();
    std::fs::write(&captured_manifest, "[package]\nname = 'git-package'\nversion = '0.1.0'\n").unwrap();
    let package = CargoPackage {
        id: "git+https://example.invalid/repo.git#git-package@0.1.0".to_string(),
        name: "git-package".to_string(),
        version: "0.1.0".to_string(),
        source: Some("git+https://example.invalid/repo.git#abcdef123456".to_string()),
        manifest_path: normalize_path_string(&captured_manifest),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };

    let normalized = cargo_packages_with_declared_git_manifests(dir.path(), std::slice::from_ref(&package));

    assert_eq!(normalized.len(), 1);
    assert_eq!(normalized[0].manifest_path, package.manifest_path);
    assert_eq!(normalized[0].id, package.id);
    assert!(!dir.path().join("vendor-deps").exists());
}

#[test]
fn bounded_dev_dependency_selection_is_workspace_scoped() {
    let workspace_package_id = "path+file:///workspace#app@0.1.0";
    let registry_package_id = "registry+https://github.com/rust-lang/crates.io-index#digest@0.10.7";
    let workspace_members = BTreeSet::from([workspace_package_id.to_string()]);
    let bounded_tests = vec![NativeManifestTest {
        name: Some("bounded".to_string()),
        path: Some("tests/bounded.rs".to_string()),
        harness: false,
    }];
    let cargo_harness_tests = vec![NativeManifestTest {
        name: Some("ordinary".to_string()),
        path: Some("tests/ordinary.rs".to_string()),
        harness: true,
    }];

    assert!(package_uses_bounded_dev_dependencies(workspace_package_id, &workspace_members, &bounded_tests,));
    assert!(!package_uses_bounded_dev_dependencies(registry_package_id, &workspace_members, &bounded_tests,));
    assert!(!package_uses_bounded_dev_dependencies(
        workspace_package_id,
        &workspace_members,
        &cargo_harness_tests,
    ));
}

#[test]
fn native_git_source_planning_binds_captured_source_and_resolves_dependency_edge() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let git_dir = dir.path().join("git-checkout/wu-manber");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(git_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nwu_manber = { package = \"wu-manber\", git = \"https://example.invalid/wu-manber.git\", rev = \"abcdef123456\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { wu_manber::scan() }\n").unwrap();
    std::fs::write(
        git_dir.join("Cargo.toml"),
        "[package]\nname = \"wu-manber\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"wu_manber\"\npath = \"src/lib.rs\"\n",
    )
    .unwrap();
    std::fs::write(git_dir.join("src/lib.rs"), "pub fn scan() -> u32 { 7 }\n").unwrap();
    let git_source = "git+https://example.invalid/wu-manber.git#abcdef123456".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let git_id = "git+https://example.invalid/wu-manber.git#wu-manber@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: git_id.clone(),
            name: "wu-manber".to_string(),
            version: "0.1.0".to_string(),
            source: Some(git_source.clone()),
            manifest_path: git_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "wu-manber".to_string(),
                kind: vec!["lib".to_string()],
                src_path: git_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "wu-manber".to_string(),
        version: "0.1.0".to_string(),
        source: Some(git_source),
        checksum: None,
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let git_planning =
        summarize_native_git_source_planning(&packages, &lock_packages, &lockfile, &source_closure).unwrap();
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &options(dir.path()),
        &empty_unit_graph(),
        &packages,
        &[app_id, git_id],
        &source_closure,
        &empty_registry_planning(),
        &git_planning,
    )
    .unwrap();

    assert!(git_planning.ready, "{:#?}", git_planning.blockers);
    assert_eq!(git_planning.sources.len(), 1);
    let git_source = &git_planning.sources[0];
    assert_eq!(git_source.name, "wu-manber");
    assert_eq!(git_source.resolved_revision, "abcdef123456");
    assert_eq!(git_source.source_digest.algorithm, PATH_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(git_source.source_digest.value.len(), 64);
    assert!(git_planning.non_claims.contains(&"no-network-fetch".to_string()));
    assert!(git_planning.non_claims.contains(&"source-material-provider-agnostic".to_string()));
    assert!(git_planning.non_claims.contains(&"content-addressed-source-by-blake3".to_string()));
    assert_eq!(git_planning.source_closure_digest_blake3, source_closure.digest_blake3);
    assert!(package_planning.ready, "{:#?}", package_planning.blockers);
    let app = package_planning.packages.iter().find(|package| package.name == "app").unwrap();
    assert_eq!(app.path_dependencies[0].manifest_path, normalize_path_string(&git_dir.join("Cargo.toml")));
}

#[test]
fn captured_git_repository_layout_resolves_member_manifests_uniquely() {
    let dir = TempDir::new().unwrap();
    let vendor = dir.path().join("vendor-deps");
    let repository = vendor.join("git-repositories").join("github.com").join("cachix").join("turso");
    std::fs::create_dir_all(repository.join("core")).unwrap();
    std::fs::create_dir_all(repository.join("sdk")).unwrap();
    std::fs::write(
        repository.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core\", \"sdk\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.8.0-pre.7\"\n",
    )
    .unwrap();
    // The member inherits the workspace version, exactly as the captured
    // turso repository does.
    std::fs::write(
        repository.join("core/Cargo.toml"),
        "[package]\nname = \"turso_core\"\nversion.workspace = true\n\n[dependencies.turso]\npath = \"../sdk\"\n",
    )
    .unwrap();
    std::fs::write(repository.join("sdk/Cargo.toml"), "[package]\nname = \"turso\"\nversion = \"0.8.0-pre.7\"\n")
        .unwrap();
    let source = "git+https://github.com/cachix/turso.git?rev=dca55133caa690f90dcdd58d3c4329fb0703659c#dca55133caa690f90dcdd58d3c4329fb0703659c";
    let roots = vec![vendor.clone()];

    // A member inside a captured repository inherits from that repository's
    // workspace; a package without a nearer workspace keeps the planning
    // root.
    assert_eq!(effective_workspace_root(&repository.join("core/Cargo.toml"), &vendor), repository);
    let core = native_lock_source_cargo_package(&roots, &LockPackage {
        name: "turso_core".to_string(),
        version: "0.8.0-pre.7".to_string(),
        source: Some(source.to_string()),
        checksum: None,
    })
    .unwrap();
    let sdk = native_lock_source_cargo_package(&roots, &LockPackage {
        name: "turso".to_string(),
        version: "0.8.0-pre.7".to_string(),
        source: Some(source.to_string()),
        checksum: None,
    })
    .unwrap();

    assert_eq!(core.manifest_path, normalize_path_string(&repository.join("core/Cargo.toml")));
    assert_eq!(sdk.manifest_path, normalize_path_string(&repository.join("sdk/Cargo.toml")));
    // The intra-repository path dependency now resolves beside its member.
    let manifest = read_native_manifest(&repository.join("core/Cargo.toml")).unwrap();
    let path_dependencies = native_manifest_path_dependency_manifests(&repository.join("core/Cargo.toml"), &manifest);
    assert_eq!(path_dependencies.len(), 1);
    assert_eq!(
        std::fs::canonicalize(&path_dependencies[0]).unwrap(),
        std::fs::canonicalize(repository.join("sdk").join("Cargo.toml")).unwrap()
    );
    // A registry package still resolves through the per-crate vendor layout.
    std::fs::create_dir_all(vendor.join("redb-3.1.3")).unwrap();
    assert_eq!(effective_workspace_root(&vendor.join("redb-3.1.3/Cargo.toml"), &vendor), vendor);
    std::fs::write(vendor.join("redb-3.1.3/Cargo.toml"), "[package]\nname = \"redb\"\nversion = \"3.1.3\"\n").unwrap();
    let registry = native_lock_source_cargo_package(&roots, &LockPackage {
        name: "redb".to_string(),
        version: "3.1.3".to_string(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
        checksum: None,
    })
    .unwrap();
    assert_eq!(registry.manifest_path, normalize_path_string(&vendor.join("redb-3.1.3/Cargo.toml")));
    // A duplicate member identity leaves the package unresolved rather than
    // selecting by traversal order.
    std::fs::create_dir_all(repository.join("duplicate")).unwrap();
    std::fs::write(repository.join("duplicate/Cargo.toml"), "[package]\nname = \"turso\"\nversion = \"0.8.0-pre.7\"\n")
        .unwrap();
    assert!(
        locate_captured_git_manifest(CapturedGitManifestInputs {
            vendor_roots: &roots,
            source,
            name: "turso",
            version: "0.8.0-pre.7",
        })
        .is_none()
    );
}

#[test]
fn native_git_dependency_edges_treat_versions_as_requirements() {
    let dir = TempDir::new().unwrap();
    let mut git_planning = empty_git_planning();
    let git_dir = dir.path().join("turso");
    std::fs::create_dir_all(git_dir.join("src")).unwrap();
    std::fs::write(git_dir.join("Cargo.toml"), "[package]\nname = \"turso\"\nversion = \"0.8.0-pre.7\"\n").unwrap();
    let source = "git+https://github.com/cachix/turso.git?rev=dca55133caa690f90dcdd58d3c4329fb0703659c#dca55133caa690f90dcdd58d3c4329fb0703659c";
    git_planning.sources = vec![NativeGitSourceSummary {
        package_id: format!("{source}#turso@0.8.0-pre.7"),
        name: "turso".to_string(),
        version: "0.8.0-pre.7".to_string(),
        source: source.to_string(),
        source_class: "git".to_string(),
        resolved_revision: "dca55133caa690f90dcdd58d3c4329fb0703659c".to_string(),
        source_root: normalize_path_string(&git_dir),
        manifest_path: normalize_path_string(&git_dir.join("Cargo.toml")),
        source_digest: test_source_digest("turso-0.8.0-pre.7"),
        lockfile_identity: LockPackageIdentity {
            name: "turso".to_string(),
            version: "0.8.0-pre.7".to_string(),
            source: Some(source.to_string()),
            checksum: None,
        },
    }];
    let registry = empty_registry_planning();
    let exact = toml::from_str(
        "version = \"=0.8.0-pre.7\"\ngit = \"https://github.com/cachix/turso.git\"\nrev = \"dca55133caa690f90dcdd58d3c4329fb0703659c\"",
    )
    .unwrap();
    let bare = toml::from_str(
        "version = \"0.8.0-pre.7\"\ngit = \"https://github.com/cachix/turso.git\"\nrev = \"dca55133caa690f90dcdd58d3c4329fb0703659c\"",
    )
    .unwrap();
    let wrong_exact = toml::from_str("version = \"=0.7.0\"\ngit = \"https://github.com/cachix/turso.git\"").unwrap();

    assert_eq!(
        native_dependency_source("turso", &exact, &registry, &git_planning).unwrap(),
        Some(git_dir.join("Cargo.toml").to_str().unwrap())
    );
    assert!(native_dependency_source("turso", &bare, &registry, &git_planning).unwrap().is_some());
    let err = native_dependency_source("turso", &wrong_exact, &registry, &git_planning).unwrap_err();
    assert_eq!(err.class, "missing-captured-git-source-fact");
}

#[test]
fn native_git_source_planning_blocks_missing_captured_manifest() {
    let dir = TempDir::new().unwrap();
    let git_source = "git+https://example.invalid/wu-manber.git#abcdef123456".to_string();
    let packages = vec![CargoPackage {
        id: "git+https://example.invalid/wu-manber.git#wu-manber@0.1.0".to_string(),
        name: "wu-manber".to_string(),
        version: "0.1.0".to_string(),
        source: Some(git_source.clone()),
        manifest_path: dir.path().join("missing/wu-manber/Cargo.toml").display().to_string(),
        targets: vec![CargoTarget {
            name: "wu-manber".to_string(),
            kind: vec!["lib".to_string()],
            src_path: dir.path().join("missing/wu-manber/src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let lock_packages = vec![LockPackage {
        name: "wu-manber".to_string(),
        version: "0.1.0".to_string(),
        source: Some(git_source),
        checksum: None,
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();

    let git_planning =
        summarize_native_git_source_planning(&packages, &lock_packages, &lockfile, &source_closure).unwrap();

    assert!(!git_planning.ready);
    assert_eq!(git_planning.comparison_status, "blocked");
    assert!(git_planning.sources.is_empty());
    assert!(git_planning.blockers.iter().any(|blocker| blocker.class == "missing-git-source-manifest"));
}

#[test]
fn native_git_dependency_resolution_blocks_mismatched_revision() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let git_dir = dir.path().join("git-checkout/wu-manber");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(git_dir.join("src")).unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nwu_manber = { package = \"wu-manber\", git = \"https://example.invalid/wu-manber.git\", rev = \"deadbeef\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { wu_manber::scan() }\n").unwrap();
    std::fs::write(
        git_dir.join("Cargo.toml"),
        "[package]\nname = \"wu-manber\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"wu_manber\"\npath = \"src/lib.rs\"\n",
    )
    .unwrap();
    std::fs::write(git_dir.join("src/lib.rs"), "pub fn scan() -> u32 { 7 }\n").unwrap();
    let git_source = "git+https://example.invalid/wu-manber.git#abcdef123456".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let git_id = "git+https://example.invalid/wu-manber.git#wu-manber@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: git_id.clone(),
            name: "wu-manber".to_string(),
            version: "0.1.0".to_string(),
            source: Some(git_source.clone()),
            manifest_path: git_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "wu-manber".to_string(),
                kind: vec!["lib".to_string()],
                src_path: git_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "wu-manber".to_string(),
        version: "0.1.0".to_string(),
        source: Some(git_source),
        checksum: None,
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let git_planning =
        summarize_native_git_source_planning(&packages, &lock_packages, &lockfile, &source_closure).unwrap();
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &options(dir.path()),
        &empty_unit_graph(),
        &packages,
        &[app_id, git_id],
        &source_closure,
        &empty_registry_planning(),
        &git_planning,
    )
    .unwrap();

    assert!(git_planning.ready, "{:#?}", git_planning.blockers);
    assert!(!package_planning.ready);
    assert!(package_planning.blockers.iter().any(|blocker| blocker.class == "git-dependency-reference-mismatch"));
    assert!(!package_planning.blockers.iter().any(|blocker| blocker.class == "unsupported-non-path-dependency"));
}

#[test]
fn native_git_dev_dependency_resolution_blocks_mismatched_revision() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let git_dir = dir.path().join("git-checkout/wu-manber");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(git_dir.join("src")).unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dev-dependencies]\nwu_manber = { package = \"wu-manber\", git = \"https://example.invalid/wu-manber.git\", rev = \"deadbeef\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { 1 }\n").unwrap();
    std::fs::write(
        git_dir.join("Cargo.toml"),
        "[package]\nname = \"wu-manber\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"wu_manber\"\npath = \"src/lib.rs\"\n",
    )
    .unwrap();
    std::fs::write(git_dir.join("src/lib.rs"), "pub fn scan() -> u32 { 7 }\n").unwrap();
    let git_source = "git+https://example.invalid/wu-manber.git#abcdef123456".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let git_id = "git+https://example.invalid/wu-manber.git#wu-manber@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: git_id.clone(),
            name: "wu-manber".to_string(),
            version: "0.1.0".to_string(),
            source: Some(git_source.clone()),
            manifest_path: git_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "wu-manber".to_string(),
                kind: vec!["lib".to_string()],
                src_path: git_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![LockPackage {
        name: "wu-manber".to_string(),
        version: "0.1.0".to_string(),
        source: Some(git_source),
        checksum: None,
    }];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let git_planning =
        summarize_native_git_source_planning(&packages, &lock_packages, &lockfile, &source_closure).unwrap();
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &options(dir.path()),
        &empty_unit_graph(),
        &packages,
        &[app_id, git_id],
        &source_closure,
        &empty_registry_planning(),
        &git_planning,
    )
    .unwrap();

    assert!(git_planning.ready, "{:#?}", git_planning.blockers);
    assert!(!package_planning.ready);
    assert!(package_planning.blockers.iter().any(|blocker| blocker.class == "git-dependency-reference-mismatch"));
    assert!(!package_planning.packages.iter().any(|package| {
        package.name == "app" && package.dev_dependencies.iter().any(|dep| dep.name == "wu_manber")
    }));
}

#[test]
fn native_git_dependency_resolution_blocks_ambiguous_same_url_sources() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let git_dir_old = dir.path().join("git-checkout/wu-manber-old");
    let git_dir_new = dir.path().join("git-checkout/wu-manber-new");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(git_dir_old.join("src")).unwrap();
    std::fs::create_dir_all(git_dir_new.join("src")).unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nwu_manber = { package = \"wu-manber\", git = \"https://example.invalid/wu-manber.git\" }\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn app() -> u32 { wu_manber::scan() }\n").unwrap();
    for (dir_path, version, body) in [
        (&git_dir_old, "0.1.0", "pub fn scan() -> u32 { 7 }\n"),
        (&git_dir_new, "0.2.0", "pub fn scan() -> u32 { 8 }\n"),
    ] {
        std::fs::write(
            dir_path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"wu-manber\"\nversion = \"{version}\"\nedition = \"2021\"\n\n[lib]\nname = \"wu_manber\"\npath = \"src/lib.rs\"\n"
            ),
        )
        .unwrap();
        std::fs::write(dir_path.join("src/lib.rs"), body).unwrap();
    }
    let git_source_old = "git+https://example.invalid/wu-manber.git#abcdef123456".to_string();
    let git_source_new = "git+https://example.invalid/wu-manber.git#fedcba654321".to_string();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let git_id_old = "git+https://example.invalid/wu-manber.git#wu-manber@0.1.0".to_string();
    let git_id_new = "git+https://example.invalid/wu-manber.git#wu-manber@0.2.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "app".to_string(),
                kind: vec!["lib".to_string()],
                src_path: app_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: git_id_old.clone(),
            name: "wu-manber".to_string(),
            version: "0.1.0".to_string(),
            source: Some(git_source_old.clone()),
            manifest_path: git_dir_old.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "wu-manber".to_string(),
                kind: vec!["lib".to_string()],
                src_path: git_dir_old.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: git_id_new.clone(),
            name: "wu-manber".to_string(),
            version: "0.2.0".to_string(),
            source: Some(git_source_new.clone()),
            manifest_path: git_dir_new.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "wu-manber".to_string(),
                kind: vec!["lib".to_string()],
                src_path: git_dir_new.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let lock_packages = vec![
        LockPackage {
            name: "wu-manber".to_string(),
            version: "0.1.0".to_string(),
            source: Some(git_source_old),
            checksum: None,
        },
        LockPackage {
            name: "wu-manber".to_string(),
            version: "0.2.0".to_string(),
            source: Some(git_source_new),
            checksum: None,
        },
    ];
    let lockfile = LockfileIdentity {
        path: "Cargo.lock".to_string(),
        blake3: "lock-digest".to_string(),
    };
    let source_closure = summarize_source_closure(&packages, &lock_packages).unwrap();
    let git_planning =
        summarize_native_git_source_planning(&packages, &lock_packages, &lockfile, &source_closure).unwrap();
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &options(dir.path()),
        &empty_unit_graph(),
        &packages,
        &[app_id, git_id_old, git_id_new],
        &source_closure,
        &empty_registry_planning(),
        &git_planning,
    )
    .unwrap();

    assert!(git_planning.ready, "{:#?}", git_planning.blockers);
    assert_eq!(git_planning.sources.len(), 2);
    assert!(!package_planning.ready);
    assert!(
        package_planning
            .blockers
            .iter()
            .any(|blocker| blocker.class == "ambiguous-captured-git-source-fact")
    );
    assert!(!package_planning.blockers.iter().any(|blocker| blocker.class == "unsupported-non-path-dependency"));
}

#[test]
fn native_unit_graph_fragment_feeds_supported_unit_derivations() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app");
    let dep_dir = dir.path().join("dep-crate");
    std::fs::create_dir_all(app_dir.join("src/bin")).unwrap();
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\", \"dep-crate\"]\n").unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep_crate = { package = \"dep-crate\", path = \"../dep-crate\" }\n\n[lib]\nname = \"app\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"app-cli\"\npath = \"src/bin/app-cli.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        dep_dir.join("Cargo.toml"),
        "[package]\nname = \"dep-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "pub fn answer() -> u32 { dep_crate::answer() }\n").unwrap();
    std::fs::write(app_dir.join("src/bin/app-cli.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dep_dir.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    let app_id = "path+file://app#app@0.1.0".to_string();
    let dep_id = "path+file://dep-crate#dep-crate@0.1.0".to_string();
    let packages = vec![
        CargoPackage {
            id: app_id.clone(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_dir.join("Cargo.toml").display().to_string(),
            targets: vec![
                CargoTarget {
                    name: "app".to_string(),
                    kind: vec!["lib".to_string()],
                    src_path: app_dir.join("src/lib.rs").display().to_string(),
                },
                CargoTarget {
                    name: "app-cli".to_string(),
                    kind: vec!["bin".to_string()],
                    src_path: app_dir.join("src/bin/app-cli.rs").display().to_string(),
                },
            ],
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: dep_id.clone(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: dep_dir.join("Cargo.toml").display().to_string(),
            targets: vec![CargoTarget {
                name: "dep-crate".to_string(),
                kind: vec!["lib".to_string()],
                src_path: dep_dir.join("src/lib.rs").display().to_string(),
            }],
            features: BTreeMap::new(),
        },
    ];
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        &[app_id.clone(), dep_id.clone()],
        &closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": dep_id,
                "target": {"name": "dep-crate", "kind": ["lib"], "crate_types": ["lib"], "src_path": dep_dir.join("src/lib.rs").display().to_string(), "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": []
            },
            {
                "pkg_id": app_id,
                "target": {"name": "app", "kind": ["lib"], "crate_types": ["lib"], "src_path": app_dir.join("src/lib.rs").display().to_string(), "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": "path+file://dep-crate#dep-crate@0.1.0", "extern_crate_name": "dep_crate"}]
            },
            {
                "pkg_id": "path+file://app#app@0.1.0",
                "target": {"name": "app-cli", "kind": ["bin"], "crate_types": ["bin"], "src_path": app_dir.join("src/bin/app-cli.rs").display().to_string(), "edition": "2021"},
                "mode": "build",
                "features": [],
                "deps": [{"pkg_id": "path+file://dep-crate#dep-crate@0.1.0", "extern_crate_name": "dep_crate"}]
            }
        ]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &closure, &package_planning, &plan_options).unwrap();
    let derivation_graph =
        summarize_unit_derivation_graph_with_native(&unit_graph, &closure, &plan_options, Some(&native_units), None)
            .unwrap();

    assert!(native_units.ready, "{:#?}", native_units.blockers);
    assert_eq!(native_units.comparison_status, "matched");
    assert_eq!(native_units.units.len(), 3);
    assert!(native_units.non_claims.contains(&"cargo-unit-graph-retained-as-oracle-evidence-only".to_string()));
    assert!(derivation_graph.ready, "{:#?}", derivation_graph.blockers);
    assert_eq!(derivation_graph.derivation_count, 3);
    assert_eq!(derivation_graph.host_unit_count, 0);
    let app_bin = derivation_graph.derivations.iter().find(|unit| unit.target_name == "app-cli").unwrap();
    assert_eq!(app_bin.derivation.builder, "rustc");
    assert!(app_bin.derivation.args.contains(&"--extern".to_string()));
    assert_eq!(app_bin.derivation.inputs.iter().filter(|input| input.starts_with("source:")).count(), 1);
}

#[test]
fn native_unit_graph_fragment_blocks_mismatch_and_missing_edges() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("app/Cargo.toml");
    std::fs::create_dir_all(manifest_path.parent().unwrap().join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(&manifest_path, "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(manifest_path.parent().unwrap().join("src/lib.rs"), "pub fn app() {}\n").unwrap();
    let package_id = "path+file://app#app@0.1.0".to_string();
    let packages = vec![CargoPackage {
        id: package_id.clone(),
        name: "app".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: vec![CargoTarget {
            name: "app".to_string(),
            kind: vec!["lib".to_string()],
            src_path: manifest_path.parent().unwrap().join("src/lib.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let plan_options = RustPlanOptions {
        features: Vec::new(),
        no_default_features: false,
        ..options(dir.path())
    };
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let mut package_planning = summarize_native_package_target_planning(
        dir.path(),
        &plan_options,
        &empty_unit_graph(),
        &packages,
        std::slice::from_ref(&package_id),
        &closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();
    let missing_id = "path+file://missing#missing_dep@0.1.0".to_string();
    package_planning.packages[0].path_dependencies.push(NativePathDependencySummary {
        name: "unselected_dep".to_string(),
        manifest_path: dir.path().join("unselected/Cargo.toml").display().to_string(),
    });
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": package_id,
            "target": {"name": "app-renamed", "kind": ["lib"], "crate_types": ["lib"], "src_path": manifest_path.parent().unwrap().join("src/lib.rs").display().to_string(), "edition": "2021"},
            "mode": "build",
            "features": [],
            "deps": [{"pkg_id": missing_id, "extern_crate_name": "missing_dep"}]
        }]
    });

    let native_units =
        summarize_native_unit_graph_planning(&unit_graph, &closure, &package_planning, &plan_options).unwrap();

    assert!(!native_units.ready);
    assert_eq!(native_units.comparison_status, "blocked");
    assert!(native_units.blockers.iter().any(|blocker| blocker.class == "unresolved-path-dependency-edge"));
    assert!(native_units.blockers.iter().all(|blocker| blocker.class != "cargo-oracle-unit-graph-mismatch"));
}

#[test]
fn native_package_target_fragment_ignores_out_of_scope_oracle_target_kinds() {
    let dir = TempDir::new().unwrap();
    let crate_dir = dir.path().join("benchy");
    std::fs::create_dir_all(crate_dir.join("src")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"benchy\"]\n").unwrap();
    std::fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"benchy\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(crate_dir.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://benchy#benchy@0.1.0".to_string(),
        name: "benchy".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: crate_dir.join("Cargo.toml").display().to_string(),
        targets: vec![CargoTarget {
            name: "benchy-bench".to_string(),
            kind: vec!["bench".to_string()],
            src_path: crate_dir.join("benches/benchy.rs").display().to_string(),
        }],
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let planning = summarize_native_package_target_planning(
        dir.path(),
        &options(dir.path()),
        &empty_unit_graph(),
        &packages,
        &["path+file://benchy#benchy@0.1.0".to_string()],
        &closure,
        &empty_registry_planning(),
        &empty_git_planning(),
    )
    .unwrap();

    assert!(planning.ready, "{:#?}", planning.blockers);
    assert_eq!(planning.comparison_status, "matched");
    assert!(planning.blockers.iter().all(|blocker| blocker.class != "unsupported-cargo-oracle-target-kind"));
}

#[test]
fn source_closure_records_registry_git_and_path_identities() {
    let dir = TempDir::new().unwrap();
    let path_manifest = dir.path().join("path-crate/Cargo.toml");
    std::fs::create_dir_all(path_manifest.parent().unwrap()).unwrap();
    std::fs::write(&path_manifest, "[package]\nname='path-crate'\nversion='0.1.0'\n").unwrap();
    let lockfile = r#"
[[package]]
name = "git-crate"
version = "0.2.0"
source = "git+https://example.invalid/repo?rev=main#abcdef123456"

[[package]]
name = "path-crate"
version = "0.1.0"

[[package]]
name = "registry-crate"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0123456789abcdef"
"#;
    std::fs::write(dir.path().join("Cargo.lock"), lockfile).unwrap();
    let packages = vec![
        CargoPackage {
            id: "git+https://example.invalid/repo?rev=main#abcdef123456#git-crate@0.2.0".to_string(),
            name: "git-crate".to_string(),
            version: "0.2.0".to_string(),
            source: Some("git+https://example.invalid/repo?rev=main#abcdef123456".to_string()),
            manifest_path: dir.path().join("git-crate/Cargo.toml").display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: "path+file:///path-crate#path-crate@0.1.0".to_string(),
            name: "path-crate".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: path_manifest.display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: "registry+https://github.com/rust-lang/crates.io-index#registry-crate@1.2.3".to_string(),
            name: "registry-crate".to_string(),
            version: "1.2.3".to_string(),
            source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
            manifest_path: dir.path().join("registry-crate/Cargo.toml").display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
    ];
    let closure = summarize_source_closure(&packages, &parse_lockfile_packages(dir.path()).unwrap()).unwrap();

    assert!(closure.ready);
    assert_eq!(closure.source_count, 3);
    assert_eq!(closure.sources[0].kind, SourceKind::Git);
    assert_eq!(closure.sources[0].resolved_revision.as_deref(), Some("abcdef123456"));
    assert_eq!(closure.sources[0].source_digest.algorithm, GIT_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(closure.sources[1].kind, SourceKind::Path);
    assert_eq!(closure.sources[1].source_digest.algorithm, PATH_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(closure.sources[2].kind, SourceKind::Registry);
    assert_eq!(closure.sources[2].lockfile_identity.as_ref().unwrap().checksum.as_deref(), Some("0123456789abcdef"));
    assert_eq!(closure.sources[2].source_digest.algorithm, REGISTRY_SOURCE_DIGEST_ALGORITHM);
    assert_eq!(closure.digest_blake3.len(), 64);
}

#[test]
fn source_closure_blocks_registry_without_checksum() {
    let package = CargoPackage {
        id: "registry+https://github.com/rust-lang/crates.io-index#missing@1.0.0".to_string(),
        name: "missing".to_string(),
        version: "1.0.0".to_string(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
        manifest_path: "/tmp/missing/Cargo.toml".to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    };

    let closure = summarize_source_closure(&[package], &[]).unwrap();

    assert!(!closure.ready);
    assert_eq!(closure.blockers[0].class, "missing-registry-checksum");
    assert_eq!(closure.sources[0].source_digest.algorithm, "missing");
}

#[test]
fn unit_derivation_graph_emits_binary_with_dependency_artifact() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("app/Cargo.toml");
    std::fs::create_dir_all(manifest_path.parent().unwrap().join("src")).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='app'\nversion='0.1.0'\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://app#app@0.1.0".to_string(),
        name: "app".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://app#app@0.1.0",
            "target": {
                "name": "app-bin",
                "kind": ["bin"],
                "crate_types": ["bin"],
                "src_path": dir.path().join("app/src/main.rs").display().to_string(),
                "edition": "2021"
            },
            "mode": "build",
            "features": ["cli"],
            "deps": [{
                "pkg_id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
                "extern_crate_name": "serde"
            }]
        }]
    });

    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    assert!(graph.ready);
    assert_eq!(graph.derivation_count, 1);
    let unit = &graph.derivations[0];
    assert_eq!(unit.target_kind, "bin");
    assert_eq!(unit.derivation.name, "rust-unit-0-app_bin");
    assert!(unit.derivation.args.contains(&"--crate-type".to_string()));
    assert!(unit.derivation.args.contains(&"bin".to_string()));
    assert!(unit.derivation.args.contains(&"--extern".to_string()));
    assert_eq!(unit.dependency_artifacts[0].name, "serde");
    assert_eq!(unit.derivation.env.get("SOURCE_CLOSURE_DIGEST"), Some(&closure.digest_blake3));
    assert_eq!(graph.digest_blake3.len(), 64);
}

#[test]
fn executes_first_supported_lib_unit_from_derivation_graph() {
    let dir = TempDir::new().unwrap();
    let crate_dir = dir.path().join("exec-crate");
    let manifest_path = crate_dir.join("Cargo.toml");
    let src_dir = crate_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='exec-crate'\nversion='0.1.0'\n").unwrap();
    let lib_path = src_dir.join("lib.rs");
    std::fs::write(&lib_path, "pub fn answer() -> u32 { 42 }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://exec-crate#exec-crate@0.1.0".to_string(),
        name: "exec-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://exec-crate#exec-crate@0.1.0",
            "target": {
                "name": "exec-crate",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": lib_path.display().to_string(),
                "edition": "2021"
            },
            "mode": "build",
            "deps": []
        }]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "success");
    assert_eq!(receipt.rebuild_reason, "rebuilt-explicit-unit");
    assert_eq!(receipt.target_kind, "lib");
    assert_eq!(receipt.rustc_args_digest_blake3, graph.derivations[0].rustc_args_digest_blake3);
    assert_eq!(
        receipt.environment_digest_blake3,
        rust_derivation_env_digest(&graph.derivations[0].derivation.env).unwrap()
    );
    assert_eq!(receipt.environment_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert_eq!(receipt.declared_outputs, vec!["out".to_string()]);
    assert_eq!(receipt.toolchain.tool, "rustc");
    assert!(!receipt.toolchain.version_verbose.is_empty());
    assert_eq!(receipt.toolchain.version_digest_blake3.len(), 64);
    assert!(receipt.blocker.is_none());
    assert!(!receipt.output_artifact_digests.is_empty());
    assert!(receipt.output_artifact_digests.iter().any(|artifact| artifact.path.ends_with(".rlib")));
    assert!(receipt.output_artifact_digests.iter().all(|artifact| artifact.path.starts_with("declared-output/")));
    assert_eq!(receipt.receipt_hash.len(), 64);

    let repeated = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();
    assert_eq!(repeated.execution_status, "success");
    assert_eq!(repeated.rebuild_reason, "reused-explicit-unit-output");
    assert_eq!(repeated.declared_outputs, receipt.declared_outputs);
    assert_eq!(repeated.toolchain, receipt.toolchain);
    assert_eq!(repeated.environment_digest_blake3, receipt.environment_digest_blake3);
    assert_eq!(repeated.output_artifact_digests, receipt.output_artifact_digests);
    assert_eq!(repeated.receipt_hash.len(), BLAKE3_HEX_CHARS);

    let mut changed_env_graph = graph.clone();
    changed_env_graph.derivations[0]
        .derivation
        .env
        .insert("MANTLE_TEST_ENV".to_string(), "changed".to_string());
    let stale = execute_first_supported_rust_unit(&changed_env_graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();
    assert_eq!(stale.execution_status, "blocked");
    assert_eq!(stale.rebuild_reason, "not-run-stale-cached-output");
    assert_eq!(stale.blocker.as_ref().unwrap().class, "stale-cached-output");
    assert_ne!(stale.environment_digest_blake3, receipt.environment_digest_blake3);
    assert!(receipt.compiler_policy.is_none());
}

#[test]
fn effective_child_environment_and_unclassified_paths_change_cache_eligibility() {
    let environment_a = BTreeMap::from([("PATH".to_string(), OsString::from("/tools/a"))]);
    let environment_b = BTreeMap::from([("PATH".to_string(), OsString::from("/tools/b"))]);
    let digest_a = rust_cache_effective_environment_digest(&environment_a).unwrap();
    let digest_b = rust_cache_effective_environment_digest(&environment_b).unwrap();
    assert_ne!(digest_a, digest_b);
    assert_eq!(digest_a.len(), BLAKE3_HEX_CHARS);

    let replacements = vec![("/project/unit".to_string(), "@manifest-root".to_string())];
    let manifest = BTreeMap::from([
        (BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(), "/project/unit".to_string()),
        ("CARGO_PKG_AUTHORS".to_string(), String::new()),
    ]);
    let admitted = rust_cache_admitted_environment(&manifest, &replacements).unwrap();
    assert_eq!(admitted[BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV], "@manifest-root");
    assert!(!admitted.contains_key("CARGO_PKG_AUTHORS"));
    let without_empty =
        BTreeMap::from([(BUILD_SCRIPT_CARGO_MANIFEST_DIR_ENV.to_string(), "/project/unit".to_string())]);
    let admitted_without_empty = rust_cache_admitted_environment(&without_empty, &replacements).unwrap();
    assert_ne!(
        admitted[RUST_CACHE_EFFECTIVE_ENV_DIGEST_KEY],
        admitted_without_empty[RUST_CACHE_EFFECTIVE_ENV_DIGEST_KEY]
    );
    let empty_key = BTreeMap::from([(String::new(), "value".to_string())]);
    assert!(
        rust_cache_admitted_environment(&empty_key, &replacements)
            .unwrap_err()
            .to_string()
            .contains("environment name is empty")
    );
    let mut unclassified = manifest;
    unclassified.insert("CUSTOM_TOOL".to_string(), "/ambient/tool".to_string());
    let error = rust_cache_admitted_environment(&unclassified, &replacements).unwrap_err().to_string();
    assert!(error.contains("unclassified absolute path"));
    assert!(error.contains("CUSTOM_TOOL"));
    unclassified.insert("CUSTOM_TOOL".to_string(), "/project/unit-sibling/tool".to_string());
    let error = rust_cache_admitted_environment(&unclassified, &replacements).unwrap_err().to_string();
    assert!(error.contains("unclassified absolute path"));
    assert!(error.contains("CUSTOM_TOOL"));
}

#[test]
fn local_castore_restoration_skips_second_compiler_invocation() {
    let dir = TempDir::new().unwrap();
    let counter = dir.path().join("compiler-count");
    let rustc = write_counting_fake_rustc(dir.path(), &counter);
    let graph = policy_test_graph(dir.path());
    let output_root = dir.path().join("cache-execution");
    let selection = test_local_cache_selection(dir.path(), &rustc);
    let options = RustUnitExecutionOptions {
        rustc,
        output_root: output_root.clone(),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(selection),
        wait_diagnostics: None,
    };

    let first_started = Instant::now();
    let first = execute_first_supported_rust_unit(&graph, &options).unwrap();
    let first_elapsed = first_started.elapsed();
    let unit_output = output_root.join(safe_path_component(&graph.derivations[0].unit_id));
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_COMPILER_INVOCATION_COUNT);
    assert_eq!(first.local_cache.as_ref().unwrap().disposition, crunch_rust_cache::CACHE_DISPOSITION_MISS);
    assert!(first.local_cache.as_ref().unwrap().compiler_executed);
    std::fs::remove_dir_all(&unit_output).unwrap();

    let second_started = Instant::now();
    let second = execute_first_supported_rust_unit(&graph, &options).unwrap();
    let second_elapsed = second_started.elapsed();
    let existing_started = Instant::now();
    let existing = execute_first_supported_rust_unit(&graph, &options).unwrap();
    let existing_elapsed = existing_started.elapsed();
    let uncached_options = RustUnitExecutionOptions {
        rustc: options.rustc.clone(),
        output_root: dir.path().join("uncached-execution"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    };
    let uncached_started = Instant::now();
    let uncached = execute_first_supported_rust_unit(&graph, &uncached_options).unwrap();
    let uncached_elapsed = uncached_started.elapsed();
    let restored_report = second.local_cache.as_ref().unwrap();
    eprintln!(
        "rust-local-cache-benchmark: sample=policy-fixture cold_cache_miss_us={} uncached_compile_us={} existing_output_us={} castore_restore_us={} restored_bytes={} reused_bytes={} compiler_invocations=2",
        first_elapsed.as_micros(),
        uncached_elapsed.as_micros(),
        existing_elapsed.as_micros(),
        second_elapsed.as_micros(),
        restored_report.restored_bytes,
        restored_report.reused_bytes,
    );

    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_TOPOLOGY_COMPILER_INVOCATION_COUNT);
    assert_eq!(second.rebuild_reason, RUST_CACHE_RESTORE_REBUILD_REASON);
    assert_eq!(restored_report.disposition, crunch_rust_cache::CACHE_DISPOSITION_HIT);
    assert!(!restored_report.compiler_executed);
    assert_eq!(existing.local_cache.as_ref().unwrap().disposition, RUST_CACHE_OUTPUT_REUSE);
    assert_eq!(uncached.execution_status, "success");
    assert!(unit_output.join(RUST_UNIT_EXECUTION_RECEIPT_FILE).is_file());
}

#[test]
fn clean_client_shared_cache_hit_skips_second_compiler_invocation() {
    let dir = TempDir::new().unwrap();
    let counter = dir.path().join("shared-compiler-count");
    let rustc = write_counting_fake_rustc(dir.path(), &counter);
    let graph = policy_test_graph(dir.path());
    let source: Arc<dyn RustResultSource> = Arc::new(
        crunch_rust_cache::shared::DirectoryRustResultSource::open(dir.path().join("shared-results"), true).unwrap(),
    );
    let mut producer_cache = test_local_cache_selection(&dir.path().join("producer"), &rustc);
    producer_cache.shared = Some(test_shared_cache_selection(source.clone(), true));
    let producer_options = RustUnitExecutionOptions {
        rustc: rustc.clone(),
        output_root: dir.path().join("producer-output"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(producer_cache),
        wait_diagnostics: None,
    };

    let produced = execute_first_supported_rust_unit(&graph, &producer_options).unwrap();
    assert_eq!(produced.execution_status, "success");
    assert_eq!(produced.shared_cache.as_ref().unwrap().publications.len(), 1);
    assert_eq!(produced.shared_cache.as_ref().unwrap().publications[0].disposition, "published");
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_COMPILER_INVOCATION_COUNT);

    let mut client_cache = test_local_cache_selection(&dir.path().join("client"), &rustc);
    client_cache.shared = Some(test_shared_cache_selection(source, false));
    let client_options = RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("client-output"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(client_cache),
        wait_diagnostics: None,
    };

    let restored = execute_first_supported_rust_unit(&graph, &client_options).unwrap();

    assert_eq!(restored.execution_status, "success");
    assert_eq!(restored.rebuild_reason, RUST_SHARED_CACHE_RESTORE_REBUILD_REASON);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_COMPILER_INVOCATION_COUNT);
    assert_eq!(restored.shared_cache.as_ref().unwrap().disposition, crunch_rust_cache::shared::SHARED_CACHE_HIT);
    assert!(!restored.shared_cache.as_ref().unwrap().compiler_executed);
}

#[test]
fn untrusted_shared_candidate_records_rejection_before_compiler_fallback() {
    const WRONG_SHARED_KEY_BYTE: u8 = 67;
    let dir = TempDir::new().unwrap();
    let counter = dir.path().join("shared-fallback-compiler-count");
    let rustc = write_counting_fake_rustc(dir.path(), &counter);
    let graph = policy_test_graph(dir.path());
    let source: Arc<dyn RustResultSource> = Arc::new(
        crunch_rust_cache::shared::DirectoryRustResultSource::open(dir.path().join("shared-results"), true).unwrap(),
    );
    let mut producer_cache = test_local_cache_selection(&dir.path().join("producer"), &rustc);
    producer_cache.shared = Some(test_shared_cache_selection(source.clone(), true));
    let producer_options = RustUnitExecutionOptions {
        rustc: rustc.clone(),
        output_root: dir.path().join("producer-output"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(producer_cache),
        wait_diagnostics: None,
    };
    execute_first_supported_rust_unit(&graph, &producer_options).unwrap();

    let mut client_cache = test_local_cache_selection(&dir.path().join("client"), &rustc);
    let mut shared = test_shared_cache_selection(source, false);
    let wrong_key = ed25519_dalek::SigningKey::from_bytes(
        &[WRONG_SHARED_KEY_BYTE; crunch_rust_cache_core::shared::ED25519_PUBLIC_KEY_BYTES],
    );
    shared.trust_policy.trusted_keys[0].verifier_key_hex =
        data_encoding::HEXLOWER.encode(wrong_key.verifying_key().as_bytes());
    client_cache.shared = Some(shared);
    let client_options = RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("client-output"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(client_cache),
        wait_diagnostics: None,
    };

    let receipt = execute_first_supported_rust_unit(&graph, &client_options).unwrap();

    assert_eq!(receipt.execution_status, "success");
    assert_eq!(receipt.rebuild_reason, RUST_CACHE_COMPILE_REBUILD_REASON);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_TOPOLOGY_COMPILER_INVOCATION_COUNT);
    assert!(receipt.shared_cache.as_ref().unwrap().compiler_executed);
    assert!(
        receipt.shared_cache.as_ref().unwrap().observations.iter().any(|observation| {
            observation.reason_codes.contains(&"shared-rust-verifier-key-untrusted".to_string())
        })
    );
}

#[test]
fn local_castore_restores_every_target_unit_without_compiler_invocation() {
    let dir = TempDir::new().unwrap();
    let counter = dir.path().join("topology-compiler-count");
    let rustc = write_counting_fake_rustc(dir.path(), &counter);
    let source_a = dir.path().join("cache-a.rs");
    let source_b = dir.path().join("cache-b.rs");
    std::fs::write(&source_a, "pub fn a() {}\n").unwrap();
    std::fs::write(&source_b, "pub fn b() {}\n").unwrap();
    let mut unit_a = test_rust_derivation(0, "cache-a 0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());
    unit_a.target_name = "cache-a".to_string();
    unit_a.derivation.args.push(normalize_path_string(&source_a));
    let mut unit_b = test_rust_derivation(1, "cache-b 0.1.0", "lib", TARGET_EXECUTION_KIND, Vec::new());
    unit_b.target_name = "cache-b".to_string();
    unit_b.derivation.args.push(normalize_path_string(&source_b));
    let graph = test_unit_derivation_graph(vec![unit_a, unit_b]);
    let output_root = dir.path().join("topology-cache-execution");
    let selection = test_local_cache_selection(dir.path(), &rustc);
    let options = RustUnitExecutionOptions {
        rustc,
        output_root: output_root.clone(),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: Some(selection),
        wait_diagnostics: None,
    };

    let first = execute_rust_target_unit_topology(&graph, &options).unwrap();
    assert_eq!(first.execution_status, "success", "blocker={:?}", first.blocker);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_TOPOLOGY_COMPILER_INVOCATION_COUNT);
    std::fs::remove_dir_all(&output_root).unwrap();

    let second = execute_rust_target_unit_topology(&graph, &options).unwrap();

    assert_eq!(second.execution_status, "success");
    assert_eq!(second.unit_executions.len(), graph.derivations.len());
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), TEST_TOPOLOGY_COMPILER_INVOCATION_COUNT);
    assert!(second.unit_executions.iter().all(|receipt| {
        receipt.local_cache.as_ref().is_some_and(|report| {
            report.disposition == crunch_rust_cache::CACHE_DISPOSITION_HIT && !report.compiler_executed
        })
    }));
}

#[test]
fn compiler_policy_audit_mode_records_adapter_identity_and_waivers() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let report = serde_json::json!({
        "waiver_summary": {
            "count": 1,
            "policies": ["octet::no_unwrap"],
            "entries_digest_blake3": TEST_POLICY_WAIVER_DIGEST
        }
    });
    let adapter = write_fake_policy_adapter(dir.path(), true, Some(&report.to_string()));
    let (manifest, _lint, _config, standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("audit-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Audit, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    let policy = receipt.compiler_policy.as_ref().expect("policy receipt is present");
    assert_eq!(receipt.execution_status, "success");
    assert_eq!(policy.identity.mode, COMPILER_POLICY_MODE_AUDIT);
    assert_eq!(policy.identity.provider, TEST_POLICY_PROVIDER);
    assert_eq!(policy.identity.profile, TEST_POLICY_PROFILE);
    assert_eq!(policy.identity.adapter_kind, TEST_POLICY_ADAPTER_KIND);
    assert_eq!(policy.invocation_status, COMPILER_POLICY_STATUS_PASSED);
    assert!(
        policy
            .identity
            .provider_manifest_digest_blake3
            .as_ref()
            .unwrap()
            .starts_with(COMPILER_POLICY_DIGEST_PREFIX)
    );
    assert_eq!(policy.waiver_summary.as_ref().unwrap().count, 1);
    assert_eq!(policy.waiver_summary.as_ref().unwrap().entries_digest_blake3, TEST_POLICY_WAIVER_DIGEST);
    assert_eq!(policy.standards_gate.as_ref().unwrap().scope, COMPILER_POLICY_STANDARDS_SCOPE_UNIT_SOURCE);
    assert_eq!(
        policy.standards_gate.as_ref().unwrap().policy_digest_blake3,
        compiler_policy_digest_bytes(&std::fs::read(standards.unwrap()).unwrap())
    );
    assert!(policy.non_claims.iter().any(|claim| claim == "program-correctness"));
}

#[test]
fn compiler_policy_json_receipt_contains_identity_and_waiver_summary() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let report = serde_json::json!({
        "waiver_summary": {
            "count": 1,
            "policies": ["octet::no_unwrap"],
            "entries_digest_blake3": TEST_POLICY_WAIVER_DIGEST
        }
    });
    let adapter = write_fake_policy_adapter(dir.path(), true, Some(&report.to_string()));
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("json-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Audit, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();
    let json = serde_json::to_value(&receipt).unwrap();

    assert_eq!(json["compiler_policy"]["identity"]["provider"], TEST_POLICY_PROVIDER);
    assert_eq!(json["compiler_policy"]["identity"]["mode"], COMPILER_POLICY_MODE_AUDIT);
    assert_eq!(json["compiler_policy"]["waiver_summary"]["count"], 1);
    assert_eq!(json["compiler_policy"]["waiver_summary"]["entries_digest_blake3"], TEST_POLICY_WAIVER_DIGEST);
    assert!(
        json["compiler_policy"]["identity"]["provider_manifest_digest_blake3"]
            .as_str()
            .unwrap()
            .starts_with(COMPILER_POLICY_DIGEST_PREFIX)
    );
}

#[test]
fn compiler_policy_deny_mode_rejects_adapter_failure() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), false, None);
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("deny-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Deny, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    let policy = receipt.compiler_policy.as_ref().expect("policy receipt is present");
    assert_eq!(receipt.execution_status, "failed");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "rustc-failed");
    assert_eq!(policy.identity.mode, COMPILER_POLICY_MODE_DENY);
    assert_eq!(policy.invocation_status, COMPILER_POLICY_STATUS_FAILED);
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn compiler_policy_required_mode_records_complete_static_identity() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("required-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    let policy = receipt.compiler_policy.as_ref().expect("policy receipt is present");
    assert_eq!(receipt.execution_status, "success");
    assert_eq!(policy.identity.mode, COMPILER_POLICY_MODE_REQUIRED);
    assert_eq!(policy.invocation_status, COMPILER_POLICY_STATUS_PASSED);
    assert!(policy.identity.driver_digest_blake3.as_ref().unwrap().starts_with(COMPILER_POLICY_DIGEST_PREFIX));
    assert!(
        policy
            .identity
            .lint_library_digest_blake3
            .as_ref()
            .unwrap()
            .starts_with(COMPILER_POLICY_DIGEST_PREFIX)
    );
    assert!(policy.identity.config_digest_blake3.as_ref().unwrap().starts_with(COMPILER_POLICY_DIGEST_PREFIX));
    assert!(
        policy
            .identity
            .standards_policy_digest_blake3
            .as_ref()
            .unwrap()
            .starts_with(COMPILER_POLICY_DIGEST_PREFIX)
    );
    assert_eq!(policy.identity.adapter_environment_digest_blake3.len(), BLAKE3_HEX_CHARS);
    assert!(policy.compliance_claim.contains("compiler-policy profile"));
}

#[test]
fn compiler_policy_required_mode_blocks_missing_driver() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    std::fs::remove_file(adapter).unwrap();
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("missing-driver-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.rebuild_reason, "not-run-compiler-policy-blocker");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-missing-material");
    assert!(receipt.compiler_policy.is_some());
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn compiler_policy_required_mode_blocks_missing_lint_library() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    std::fs::remove_file(lint).unwrap();
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("missing-lint-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-missing-material");
    assert!(receipt.compiler_policy.as_ref().unwrap().identity.lint_library_digest_blake3.is_some());
}

#[test]
fn compiler_policy_required_mode_blocks_toolchain_mismatch() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let manifest =
        write_policy_manifest_with_rustc_version(dir.path(), &rustc, &adapter, "rustc 0.0.0\nrelease: 0.0.0");
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("toolchain-mismatch-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-toolchain-mismatch");
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn compiler_policy_required_mode_blocks_policy_digest_mismatch() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    std::fs::write(config, "[octet]\ndisabled_lints=['no_unwrap']\n").unwrap();
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("digest-mismatch-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-digest-mismatch");
    assert!(receipt.compiler_policy.as_ref().unwrap().identity.config_digest_blake3.is_some());
}

#[test]
fn compiler_policy_required_mode_blocks_missing_standards_artifact() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, _config, standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    std::fs::remove_file(standards.unwrap()).unwrap();
    let graph = policy_test_graph(dir.path());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("missing-standards-out"),
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-missing-material");
    assert!(receipt.compiler_policy.as_ref().unwrap().identity.standards_policy_digest_blake3.is_some());
}

#[test]
fn compiler_policy_required_mode_rejects_raw_rustc_cached_output() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());
    let output_root = dir.path().join("reuse-out");

    let plain = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: rustc.clone(),
        output_root: output_root.clone(),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();
    let required = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root,
        compiler_policy: policy_selection(RustCompilerPolicyMode::Required, &manifest),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(plain.execution_status, "success");
    assert!(plain.compiler_policy.is_none());
    assert_eq!(required.execution_status, "blocked");
    assert_eq!(required.blocker.as_ref().unwrap().class, "stale-cached-output");
    assert!(required.compiler_policy.is_some());
    assert!(required.blocker.as_ref().unwrap().message.contains("compiler-policy identity"));
}

#[test]
fn compiler_policy_expected_manifest_digest_mismatch_blocks_required_mode() {
    let dir = TempDir::new().unwrap();
    let rustc = write_fake_rustc(dir.path());
    let adapter = write_fake_policy_adapter(dir.path(), true, None);
    let (manifest, _lint, _config, _standards) = write_policy_manifest(dir.path(), &rustc, &adapter, true);
    let graph = policy_test_graph(dir.path());
    let mut selection = policy_selection(RustCompilerPolicyMode::Required, &manifest);
    selection.expected_provider_manifest_digest = Some(TEST_POLICY_BAD_DIGEST.to_string());

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc,
        output_root: dir.path().join("manifest-digest-out"),
        compiler_policy: selection,
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "compiler-policy-provider-manifest-digest-mismatch");
    assert!(receipt.compiler_policy.is_some());
}

#[test]
fn executes_dependency_chain_from_produced_lib_artifact() {
    let dir = TempDir::new().unwrap();
    let dep_dir = dir.path().join("dep-crate");
    let app_dir = dir.path().join("app-crate");
    std::fs::create_dir_all(dep_dir.join("src")).unwrap();
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    let dep_manifest = dep_dir.join("Cargo.toml");
    let app_manifest = app_dir.join("Cargo.toml");
    std::fs::write(&dep_manifest, "[package]\nname='dep-crate'\nversion='0.1.0'\n").unwrap();
    std::fs::write(&app_manifest, "[package]\nname='app-crate'\nversion='0.1.0'\n").unwrap();
    let dep_lib = dep_dir.join("src/lib.rs");
    let app_main = app_dir.join("src/lib.rs");
    std::fs::write(&dep_lib, "pub fn answer() -> u32 { 42 }\n").unwrap();
    std::fs::write(&app_main, "pub fn call_dep() -> u32 { dep_crate::answer() }\n").unwrap();
    let packages = vec![
        CargoPackage {
            id: "path+file://app-crate#app-crate@0.1.0".to_string(),
            name: "app-crate".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_manifest.display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: "path+file://dep-crate#dep-crate@0.1.0".to_string(),
            name: "dep-crate".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: dep_manifest.display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
    ];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": "path+file://dep-crate#dep-crate@0.1.0",
                "target": {"name": "dep-crate", "kind": ["lib"], "crate_types": ["lib"], "src_path": dep_lib.display().to_string(), "edition": "2021"},
                "mode": "build",
                "deps": []
            },
            {
                "pkg_id": "path+file://app-crate#app-crate@0.1.0",
                "target": {"name": "app-crate", "kind": ["lib"], "crate_types": ["lib"], "src_path": app_main.display().to_string(), "edition": "2021"},
                "mode": "build",
                "deps": [{"pkg_id": "path+file://dep-crate#dep-crate@0.1.0", "extern_crate_name": "dep_crate"}]
            }
        ]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();
    assert!(graph.ready);
    let consumer = graph
        .derivations
        .iter()
        .find(|unit| unit.package_id == "path+file://app-crate#app-crate@0.1.0")
        .unwrap();
    assert_eq!(
        consumer.dependency_artifacts[0].artifact,
        "artifact:path+file://dep-crate#dep-crate@0.1.0:dep_crate"
    );

    let receipt = execute_first_rust_unit_dependency_chain(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("chain-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "success", "{receipt:#?}");
    assert!(receipt.claim.contains("bounded explicit Rust dependency edge"));
    assert_eq!(receipt.unit_executions.len(), 2);
    assert_eq!(receipt.unit_executions[0].target_kind, "lib");
    assert_eq!(receipt.unit_executions[1].target_kind, "lib");
    assert_eq!(receipt.unit_executions[1].execution_status, "success");
    assert_eq!(receipt.unit_executions[1].dependency_artifact_digests.len(), 1);
    assert!(receipt.unit_executions[1].dependency_artifact_digests[0].path.ends_with(".rlib"));
    assert!(receipt.unit_executions[1].blocker.is_none());
    assert_eq!(receipt.receipt_hash.len(), 64);
}

#[test]
fn dependency_chain_blocks_missing_producer_before_consumer_rustc() {
    let dir = TempDir::new().unwrap();
    let app_dir = dir.path().join("app-crate");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    let app_manifest = app_dir.join("Cargo.toml");
    std::fs::write(&app_manifest, "[package]\nname='app-crate'\nversion='0.1.0'\n").unwrap();
    let app_main = app_dir.join("src/main.rs");
    std::fs::write(&app_main, "fn main() { let _ = missing_dep::answer(); }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://app-crate#app-crate@0.1.0".to_string(),
        name: "app-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: app_manifest.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://app-crate#app-crate@0.1.0",
            "target": {"name": "app-crate", "kind": ["bin"], "crate_types": ["bin"], "src_path": app_main.display().to_string(), "edition": "2021"},
            "mode": "build",
            "deps": [{"pkg_id": "path+file://missing-dep#missing-dep@0.1.0", "extern_crate_name": "missing_dep"}]
        }]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();
    assert!(graph.ready);

    let receipt = execute_first_rust_unit_dependency_chain(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("chain-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert!(receipt.unit_executions.is_empty());
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "missing-dependency-producer");
    assert_eq!(receipt.receipt_hash.len(), 64);
}

#[test]
fn rust_unit_execution_blocks_missing_source_before_rustc() {
    let dir = TempDir::new().unwrap();
    let crate_dir = dir.path().join("missing-source-crate");
    let manifest_path = crate_dir.join("Cargo.toml");
    std::fs::create_dir_all(&crate_dir).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='missing-source-crate'\nversion='0.1.0'\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://missing-source-crate#missing-source-crate@0.1.0".to_string(),
        name: "missing-source-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://missing-source-crate#missing-source-crate@0.1.0",
            "target": {
                "name": "missing-source-crate",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": crate_dir.join("src/lib.rs").display().to_string(),
                "edition": "2021"
            },
            "mode": "build",
            "deps": []
        }]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.rebuild_reason, "not-run-preflight-blocker");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "missing-source-material");
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn rust_unit_execution_blocks_source_closure_blocker_before_rustc() {
    let dir = TempDir::new().unwrap();
    let crate_dir = dir.path().join("registry-crate");
    let manifest_path = crate_dir.join("Cargo.toml");
    let src_dir = crate_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='registry-crate'\nversion='1.0.0'\n").unwrap();
    let lib_path = src_dir.join("lib.rs");
    std::fs::write(&lib_path, "pub fn answer() -> u32 { 42 }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "registry+https://github.com/rust-lang/crates.io-index#registry-crate@1.0.0".to_string(),
        name: "registry-crate".to_string(),
        version: "1.0.0".to_string(),
        source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    assert!(!closure.ready);
    assert_eq!(closure.blockers[0].class, "missing-registry-checksum");
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "registry+https://github.com/rust-lang/crates.io-index#registry-crate@1.0.0",
            "target": {
                "name": "registry-crate",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": lib_path.display().to_string(),
                "edition": "2021"
            },
            "mode": "build",
            "deps": []
        }]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();
    assert!(!graph.ready);
    assert_eq!(graph.blockers[0].class, "source-closure-blocked");

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.rebuild_reason, "not-run-preflight-blocker");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "unit-derivation-graph-blocked");
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn rust_unit_execution_blocks_missing_dependency_artifact_before_rustc() {
    let dir = TempDir::new().unwrap();
    let crate_dir = dir.path().join("dep-crate");
    let manifest_path = crate_dir.join("Cargo.toml");
    let src_dir = crate_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='dep-crate'\nversion='0.1.0'\n").unwrap();
    let lib_path = src_dir.join("lib.rs");
    std::fs::write(&lib_path, "pub fn answer() -> u32 { 42 }\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://dep-crate#dep-crate@0.1.0".to_string(),
        name: "dep-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://dep-crate#dep-crate@0.1.0",
            "target": {
                "name": "dep-crate",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": lib_path.display().to_string(),
                "edition": "2021"
            },
            "mode": "build",
            "deps": [{"pkg_id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0", "extern_crate_name": "serde"}]
        }]
    });
    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();
    assert!(graph.ready);
    assert_eq!(graph.derivations[0].dependency_artifacts[0].name, "serde");

    let receipt = execute_first_supported_rust_unit(&graph, &RustUnitExecutionOptions {
        rustc: PathBuf::from("rustc"),
        output_root: dir.path().join("unit-out"),
        compiler_policy: RustCompilerPolicySelection::default(),
        local_cache: None,
        wait_diagnostics: None,
    })
    .unwrap();

    assert_eq!(receipt.execution_status, "blocked");
    assert_eq!(receipt.blocker.as_ref().unwrap().class, "missing-dependency-artifact");
    assert!(receipt.blocker.as_ref().unwrap().message.contains("artifact:"));
    assert!(receipt.output_artifact_digests.is_empty());
}

#[test]
fn redacted_diagnostic_limits_lines_and_redacts_temp_paths() {
    let lines = (0..=REDACTED_DIAGNOSTIC_MAX_LINES)
        .map(|index| format!("line-{index}: /tmp/mantle-secret-{index}/src/lib.rs:1:1\0"))
        .collect::<Vec<_>>()
        .join("\n");

    let diagnostic = redacted_diagnostic(lines.as_bytes());

    assert!(diagnostic.contains(REDACTED_DIAGNOSTIC_TEMP_PATH));
    assert!(!diagnostic.contains("mantle-secret"));
    assert!(!diagnostic.contains('\0'));
    assert_eq!(diagnostic.lines().count(), REDACTED_DIAGNOSTIC_MAX_LINES);
}

#[test]
fn redacted_diagnostic_preserves_non_temp_context() {
    let diagnostic = redacted_diagnostic(b"error: failed at /workspace/src/lib.rs\n");

    assert!(diagnostic.contains("/workspace/src/lib.rs"));
    assert!(!diagnostic.contains(REDACTED_DIAGNOSTIC_TEMP_PATH));
}

#[test]
fn unit_derivation_graph_represents_build_script_host_units() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("build-crate/Cargo.toml");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='build-crate'\nversion='0.1.0'\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://build-crate#build-crate@0.1.0".to_string(),
        name: "build-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://build-crate#build-crate@0.1.0",
            "target": {
                "name": "build-script-build",
                "kind": ["custom-build"],
                "crate_types": ["bin"],
                "src_path": dir.path().join("build-crate/build.rs").display().to_string(),
                "edition": "2021"
            },
            "mode": "build"
        }]
    });

    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    assert!(graph.ready);
    assert_eq!(graph.derivation_count, 1);
    assert_eq!(graph.host_unit_count, 1);
    assert_eq!(graph.host_artifact_count, 1);
    let unit = &graph.derivations[0];
    assert_eq!(unit.execution_kind, "host");
    assert_eq!(unit.target_kind, "custom-build");
    let metadata = unit.generated_metadata.as_ref().unwrap();
    assert!(metadata.out_dir.contains("OUT_DIR"));
    assert_eq!(metadata.digest_blake3.len(), 64);
    assert!(unit.derivation.inputs.iter().any(|input| input.starts_with("source:")));
}

#[test]
fn unit_derivation_graph_binds_proc_macro_host_artifacts_to_target_units() {
    let dir = TempDir::new().unwrap();
    let macro_manifest = dir.path().join("mac/Cargo.toml");
    let app_manifest = dir.path().join("app/Cargo.toml");
    std::fs::create_dir_all(macro_manifest.parent().unwrap().join("src")).unwrap();
    std::fs::create_dir_all(app_manifest.parent().unwrap().join("src")).unwrap();
    std::fs::write(&macro_manifest, "[package]\nname='mac'\nversion='0.1.0'\n").unwrap();
    std::fs::write(&app_manifest, "[package]\nname='app'\nversion='0.1.0'\n").unwrap();
    let packages = vec![
        CargoPackage {
            id: "path+file://app#app@0.1.0".to_string(),
            name: "app".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: app_manifest.display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
        CargoPackage {
            id: "path+file://mac#mac@0.1.0".to_string(),
            name: "mac".to_string(),
            version: "0.1.0".to_string(),
            source: None,
            manifest_path: macro_manifest.display().to_string(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        },
    ];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [
            {
                "pkg_id": "path+file://mac#mac@0.1.0",
                "target": {
                    "name": "mac",
                    "kind": ["proc-macro"],
                    "crate_types": ["proc-macro"],
                    "src_path": dir.path().join("mac/src/lib.rs").display().to_string(),
                    "edition": "2021"
                },
                "mode": "build"
            },
            {
                "pkg_id": "path+file://app#app@0.1.0",
                "target": {
                    "name": "app",
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "src_path": dir.path().join("app/src/lib.rs").display().to_string(),
                    "edition": "2021"
                },
                "mode": "build",
                "deps": [{"pkg_id": "path+file://mac#mac@0.1.0", "extern_crate_name": "mac"}]
            }
        ]
    });

    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    assert!(graph.ready);
    assert_eq!(graph.derivation_count, 2);
    assert_eq!(graph.host_unit_count, 1);
    let target = graph.derivations.iter().find(|unit| unit.execution_kind == "target").unwrap();
    assert_eq!(target.consumed_host_artifacts.len(), 1);
    assert_eq!(target.consumed_host_artifacts[0].target_kind, "proc-macro");
    assert!(target.derivation.inputs.iter().any(|input| input.starts_with("host-artifact:")));
}

#[test]
fn unit_derivation_graph_blocks_unsupported_target_kinds() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("example/Cargo.toml");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='example'\nversion='0.1.0'\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://example#example@0.1.0".to_string(),
        name: "example".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://example#example@0.1.0",
            "target": {
                "name": "example-test",
                "kind": ["test"],
                "crate_types": ["bin"],
                "src_path": dir.path().join("example/tests/smoke.rs").display().to_string(),
                "edition": "2021"
            },
            "mode": "build"
        }]
    });

    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    assert!(!graph.ready);
    assert_eq!(graph.derivation_count, 0);
    assert_eq!(graph.blockers[0].class, "unsupported-target-kind");
    assert!(graph.blockers[0].message.contains("lib/bin"));
}

#[test]
fn unit_derivation_graph_blocks_doctest_or_non_build_modes() {
    let dir = TempDir::new().unwrap();
    let manifest_path = dir.path().join("doc-crate/Cargo.toml");
    std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
    std::fs::write(&manifest_path, "[package]\nname='doc-crate'\nversion='0.1.0'\n").unwrap();
    let packages = vec![CargoPackage {
        id: "path+file://doc-crate#doc-crate@0.1.0".to_string(),
        name: "doc-crate".to_string(),
        version: "0.1.0".to_string(),
        source: None,
        manifest_path: manifest_path.display().to_string(),
        targets: Vec::new(),
        features: BTreeMap::new(),
    }];
    let closure = summarize_source_closure(&packages, &[]).unwrap();
    let unit_graph = serde_json::json!({
        "units": [{
            "pkg_id": "path+file://doc-crate#doc-crate@0.1.0",
            "target": {
                "name": "doc_crate",
                "kind": ["lib"],
                "crate_types": ["lib"],
                "src_path": dir.path().join("doc-crate/src/lib.rs").display().to_string(),
                "edition": "2021"
            },
            "mode": "doctest"
        }]
    });

    let graph = summarize_unit_derivation_graph(&unit_graph, &closure, &options(dir.path())).unwrap();

    assert!(!graph.ready);
    assert_eq!(graph.derivation_count, 0);
    assert_eq!(graph.blockers[0].class, "unsupported-unit-mode");
    assert!(graph.blockers[0].message.contains("doctest"));
}

#[test]
fn unit_graph_failure_fails_closed() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("Cargo.lock"), "# lock\n").unwrap();
    let oracle = FixedOracle {
        cargo_version: ok_output("cargo 1.91.0\n"),
        rustc_version: ok_output("rustc 1.91.0\n"),
        metadata: ok_output(r#"{"packages":[],"workspace_root":"/tmp/demo","workspace_members":[]}"#),
        unit_graph: failing_output("the option `Z` is only accepted on nightly"),
    };

    let error = capture_rust_plan_from_fixed(&options(dir.path()), &oracle).unwrap_err();

    assert!(
        matches!(error, RunError::Build(message) if message.contains("cargo build --unit-graph") && message.contains("nightly"))
    );
}
