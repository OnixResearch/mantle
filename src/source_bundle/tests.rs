use super::*;

fn write_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.txt"), b"hello").unwrap();
}

fn write_test_tar_archive(source: &Path, archive: &Path) {
    let file = fs::File::create(archive).unwrap();
    let mut builder = tar::Builder::new(file);
    builder.append_dir_all("source", source).unwrap();
    builder.finish().unwrap();
}

fn fixed_fetcher(name: &str, url: &str) -> crunch_glue::CrunchDerivation {
    let mut env = std::collections::HashMap::new();
    env.insert(FETCH_ENV_URL_KEY.to_string(), url.to_string());
    crunch_glue::CrunchDerivation {
        name: name.to_string(),
        builder: BUILTIN_FETCHURL_BUILDER.to_string(),
        system: "x86_64-linux".to_string(),
        args: Vec::new(),
        outputs: vec!["out".to_string()],
        dynamic_plan_outputs: Vec::new(),
        env,
        inputs: Vec::new(),
        fixed_output: Some(crunch_glue::FixedOutput {
            hash: "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
            algo: "sha256".to_string(),
            mode: "flat".to_string(),
        }),
        addressing_mode: "input-addressed".to_string(),
        provenance: None,
    }
}

fn fixed_fetcher_with_flat_blake3(name: &str, url: &str, content: &[u8]) -> crunch_glue::CrunchDerivation {
    let mut derivation = fixed_fetcher(name, url);
    let hash = NixHash::Blake3(*blake3::hash(content).as_bytes()).to_sri_string();
    derivation.fixed_output = Some(crunch_glue::FixedOutput {
        hash,
        algo: "blake3".to_string(),
        mode: "flat".to_string(),
    });
    derivation
}

fn root_derivation(inputs: Vec<crunch_glue::Input>) -> crunch_glue::CrunchDerivation {
    crunch_glue::CrunchDerivation {
        name: "root".to_string(),
        builder: "/bin/sh".to_string(),
        system: "x86_64-linux".to_string(),
        args: vec!["-c".to_string(), "true".to_string()],
        outputs: vec!["out".to_string()],
        dynamic_plan_outputs: Vec::new(),
        env: std::collections::HashMap::new(),
        inputs,
        fixed_output: None,
        addressing_mode: "input-addressed".to_string(),
        provenance: None,
    }
}

fn file_url(path: &Path) -> String {
    if path.is_dir() {
        return Url::from_directory_path(path).unwrap().to_string();
    }
    Url::from_file_path(path).unwrap().to_string()
}

fn materialized_record_from_payload(record: &SourceRecord, payload_path: &Path, skip_git_dir: bool) -> SourceRecord {
    let (files, payload_bytes) = if source_record_is_fetcher_input(record) {
        canonicalize_fetch_payload_entries(payload_path, skip_git_dir).unwrap()
    } else {
        canonicalize_payload_entries_with_policy(payload_path, SourcePayloadCollectionPolicy {
            is_skipping_git_dir: skip_git_dir,
            is_chunking_large_files: false,
            root_entry_allowlist: None,
            is_skipping_lock_vendor_table: false,
        })
        .unwrap()
    };
    let content_blake3 = digest_source_record_content(&record.kind, &record.metadata, &files).unwrap();
    SourceRecord {
        payload_bytes,
        content_blake3,
        files,
        ..record.clone()
    }
}

fn package_adapter(adapter: &str, lock_identity: &str, offline_control: &str, boundary: &str) -> SourceAdapterMetadata {
    let mut extra = BTreeMap::new();
    extra.insert("mirror-kind".to_string(), format!("{adapter}-mirror"));
    SourceAdapterMetadata {
        adapter: adapter.to_string(),
        lock_identity: lock_identity.to_string(),
        offline_control: offline_control.to_string(),
        generated_source_boundary: boundary.to_string(),
        extra,
    }
}

fn non_cargo_adapter() -> SourceAdapterMetadata {
    package_adapter("npm", "package-lock:demo", "npm-cache-offline", "no-generated-node-modules")
}

fn cargo_adapter() -> SourceAdapterMetadata {
    package_adapter("cargo", "Cargo.lock:demo", "cargo-net-offline", "vendor-deps-only")
}

fn adapter_with_extra(key: &str, value: &str) -> SourceAdapterMetadata {
    let mut adapter = cargo_adapter();
    adapter.extra.insert(key.to_string(), value.to_string());
    adapter
}

fn write_provider_manifest(path: &Path, provider_kind: &str) {
    let json = serde_json::json!({
        "schema_version": 1,
        "provider_kind": provider_kind,
        "reduction": {
            "retained_tools": ["cc", "ar"],
            "dropped_components": ["locale-catalogs"]
        },
        "normalized_seed_contract": {
            "target": "x86_64-linux-musl",
            "dynamic_linker": "ld-musl-x86_64.so.1"
        }
    });
    fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
}

fn bootstrap_profile_fixture(temp: &Path) -> BootstrapSourceBundleProfileInput {
    let provider_archive = temp.join("provider-archive");
    let provider_manifest = temp.join("provider.json");
    let bootstrap_source = temp.join("bootstrap-src");
    let mantle_source = temp.join("mantle-src");
    let vendor_deps = temp.join("vendor-deps");
    let toolchain = temp.join("toolchain");
    let proof = temp.join("proof");
    write_fixture(&provider_archive);
    write_provider_manifest(&provider_manifest, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
    write_fixture(&bootstrap_source);
    write_fixture(&mantle_source);
    write_fixture(&mantle_source.join(VENDOR_DEPS_DIR_NAME));
    fs::write(mantle_source.join("not-build-input.txt"), b"excluded").unwrap();
    write_fixture(&vendor_deps);
    write_fixture(&toolchain);
    write_fixture(&proof);
    BootstrapSourceBundleProfileInput {
        mode: BootstrapSourceBundleMode::SelfBuildProof,
        provider_archive,
        provider_manifest,
        bootstrap_sources: vec![bootstrap_source],
        stagex_source_bundle: None,
        mantle_source: Some(mantle_source),
        vendor_deps: Some(vendor_deps),
        toolchain_source_root: Some(toolchain),
        proof_inputs: vec![proof],
        supplemental_records: Vec::new(),
        lock_vendor: None,
    }
}

fn source_built_fixed_point_profile_fixture(temp: &Path) -> BootstrapSourceBundleProfileInput {
    let mut input = bootstrap_profile_fixture(temp);
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let payload = temp.join("native-fixed-payload.txt");
    fs::write(&payload, b"authenticated native source payload").unwrap();
    let fetcher = fixed_fetcher("native-fixed-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let planned = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
    let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
    let native_source_manifest = assemble_source_bundle(vec![supplemental.clone()], "/mantle/store").unwrap();
    let native_source_manifest_path = temp.join("native-source-closure.json");
    write_source_bundle(&native_source_manifest_path, &native_source_manifest).unwrap();
    input.mode = BootstrapSourceBundleMode::SourceBuiltFixedPoint;
    input.provider_archive = repo.join("bootstrap/seeds/AMD64/hex0-seed");
    input.provider_manifest = repo.join("bootstrap/stagex-transition-lineage.json");
    input.bootstrap_sources = vec![native_source_manifest_path.clone()];
    input.stagex_source_bundle = Some(native_source_manifest_path);
    input.toolchain_source_root = None;
    input.supplemental_records = vec![supplemental];
    assert!(input.mantle_source.is_some());
    assert!(!input.proof_inputs.is_empty());
    input
}

fn cargo_sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(bytes))
}

fn write_hydration_checkout(checkout: &Path) {
    const PACKAGE_CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fs::create_dir_all(checkout.join(".cargo")).unwrap();
    fs::write(
        checkout.join(".cargo/vendor-config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n[source.vendored-sources]\ndirectory = \"vendor-deps\"\n",
    )
    .unwrap();
    fs::write(
        checkout.join("Cargo.lock"),
        format!(
            "version = 4\n\n[[package]]\nname = \"dep-a\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{PACKAGE_CHECKSUM}\"\n"
        ),
    )
    .unwrap();
}

fn write_hydration_vendor(vendor: &Path, is_tampered: bool) {
    const PACKAGE_CHECKSUM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let package = vendor.join("dep-a");
    let manifest = b"[package]\nname = \"dep-a\"\nversion = \"0.1.0\"\n";
    let valid_lib = b"pub fn dep_a() {}\n";
    let materialized_lib = if is_tampered {
        b"pub fn tampered() {}\n".as_slice()
    } else {
        valid_lib.as_slice()
    };
    fs::create_dir_all(package.join("src")).unwrap();
    fs::write(package.join("Cargo.toml"), manifest).unwrap();
    fs::write(package.join("src/lib.rs"), materialized_lib).unwrap();
    let checksum = serde_json::json!({
        "files": {
            "Cargo.toml": cargo_sha256_hex(manifest),
            "src/lib.rs": cargo_sha256_hex(valid_lib),
        },
        "package": PACKAGE_CHECKSUM,
    });
    fs::write(package.join(".cargo-checksum.json"), serde_json::to_vec(&checksum).unwrap()).unwrap();
}

fn hydration_fixture(temp: &Path, is_vendor_tampered: bool) -> (SourceBundleManifest, PathBuf) {
    let input = bootstrap_profile_fixture(&temp.join("profile"));
    let vendor = input.vendor_deps.as_ref().unwrap();
    fs::remove_dir_all(vendor).unwrap();
    write_hydration_vendor(vendor, is_vendor_tampered);
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let checkout = temp.join("fresh-clone");
    write_hydration_checkout(&checkout);
    (manifest, checkout)
}

fn source_built_hydration_fixture(temp: &Path) -> (SourceBundleManifest, PathBuf) {
    let input = source_built_fixed_point_profile_fixture(&temp.join("profile"));
    let vendor = input.vendor_deps.as_ref().unwrap();
    fs::remove_dir_all(vendor).unwrap();
    write_hydration_vendor(vendor, false);
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let checkout = temp.join("source-built-fresh-clone");
    write_hydration_checkout(&checkout);
    assert!(manifest.records.len() > REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    (manifest, checkout)
}
const LOCK_VENDOR_TEST_PARENT: &str = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-lock-vendor-plan.drv";
const LOCK_VENDOR_TEST_PLAN_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
fn lock_vendor_hydration_fixture(temp: &Path) -> (SourceBundleManifest, PathBuf, PathBuf, PathBuf) {
    let mut input = bootstrap_profile_fixture(&temp.join("profile"));
    input.mode = BootstrapSourceBundleMode::FreshCloneLockVendorInputs;
    input.bootstrap_sources.clear();
    input.vendor_deps = None;
    let source = input.mantle_source.as_ref().unwrap();
    write_hydration_checkout(source);
    let excluded = source.join(VENDOR_DEPS_DIR_NAME);
    fs::remove_dir_all(&excluded).unwrap();
    write_hydration_vendor(&excluded, false);
    let table = temp.join("selected-hashes-v1");
    fs::write(&table, "mantle-shared-lock-hashes-v1\n").unwrap();
    let producer = temp.join("lock-vendor-producer");
    fs::write(&producer, b"selected lock-vendor producer identity").unwrap();
    let output = temp.join(format!("{}-lock-vendor-inputs", "a".repeat(32)));
    write_hydration_vendor(&output, false);
    input.lock_vendor = Some(LockVendorProfileInputs {
        producer,
        selected_table: table,
        output: output.clone(),
        parent_drv_path: LOCK_VENDOR_TEST_PARENT.to_string(),
        canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST.to_string(),
        excluded_vendor: excluded,
    });
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let checkout = temp.join("fresh-checkout");
    write_hydration_checkout(&checkout);
    (manifest, checkout, output, source.to_path_buf())
}

#[test]
fn lock_vendor_profile_omits_vendor_bytes_and_hydrates_fresh_checkout_with_verified_packages() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout, output, source) = lock_vendor_hydration_fixture(temp.path());
    let report =
        bootstrap_source_bundle_profile_report(&manifest, BootstrapSourceBundleMode::FreshCloneLockVendorInputs)
            .unwrap();
    let receipt = lock_vendor_acquisition_record(&manifest).unwrap();
    let source_record = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
    let initial = manifest.manifest_blake3.clone();

    fs::create_dir_all(source.join("bootstrap/pins")).unwrap();
    fs::write(
        source.join("bootstrap/pins/cargo-shared-lock-hashes-v1"),
        concat!(
            "mantle-shared-lock-hashes-v1\n",
            "cargo/artifact-auth-core@0.1.0/git+ssh://git@github.com/OnixResearch/onix-artifact.git?rev=c932138d880ddf4c2967f4c024b489b5c0022bf1#c932138d880ddf4c2967f4c024b489b5c0022bf1\trecursive-sha256\t5c640b1bad0335e63d15461c3a69fa71f627842209cf2a9ff955bdca87c36055\thttps://github.com/OnixResearch/onix-artifact.git\n",
        ),
    )
    .unwrap();
    let mut input = bootstrap_profile_fixture(&temp.path().join("second-profile"));
    input.mode = BootstrapSourceBundleMode::FreshCloneLockVendorInputs;
    input.bootstrap_sources.clear();
    input.vendor_deps = None;
    input.mantle_source = Some(source.clone());
    input.lock_vendor = Some(LockVendorProfileInputs {
        producer: temp.path().join("lock-vendor-producer"),
        selected_table: temp.path().join("selected-hashes-v1"),
        output: output.clone(),
        parent_drv_path: LOCK_VENDOR_TEST_PARENT.to_string(),
        canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST.to_string(),
        excluded_vendor: source.join(VENDOR_DEPS_DIR_NAME),
    });
    // The reviewed B row changes the mutable full table, not the selected
    // producer input or source snapshot of the locked A package.
    let with_unrelated_row = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let unchanged_source =
        require_single_profile_record(&with_unrelated_row, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
    assert_eq!(source_record.content_blake3, unchanged_source.content_blake3);
    assert_eq!(receipt.content_blake3, lock_vendor_acquisition_record(&with_unrelated_row).unwrap().content_blake3);
    assert_eq!(initial, with_unrelated_row.manifest_blake3);
    assert!(receipt.files.is_empty());
    assert_eq!(receipt.payload_bytes, 0);
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    let state = temp.path().join("state");
    let hydrated = hydrate_lock_vendor_source_bundle(LockVendorHydrationRequest {
        manifest: &manifest,
        expected_manifest_blake3: &initial,
        checkout: &checkout,
        state_dir: &state,
        producer_output: &output,
        parent_drv_path: LOCK_VENDOR_TEST_PARENT,
        canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST,
    })
    .unwrap();
    assert_eq!(hydrated.vendor_content_blake3, receipt.metadata[LOCK_VENDOR_OUTPUT_CONTENT_KEY]);
    assert_eq!(
        observed_hydrated_vendor_bytes(&manifest, &checkout).unwrap(),
        report.excluded_vendor_payload_bytes.unwrap()
    );
    assert_eq!(observed_imported_source_state(&manifest, &state, true).unwrap(), manifest.records.len() as u32);
    fs::write(checkout.join(VENDOR_DEPS_DIR_NAME).join("dep-a/src/lib.rs"), b"pub fn tampered() {}\n").unwrap();
    assert!(observed_hydrated_vendor_bytes(&manifest, &checkout).is_err());
}

#[test]
fn lock_vendor_hydration_rejects_output_or_checkout_lock_mismatch_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout, output, _) = lock_vendor_hydration_fixture(temp.path());
    let state = temp.path().join("state");
    fs::write(output.join("dep-a/src/lib.rs"), b"pub fn tampered() {}\n").unwrap();
    assert!(
        hydrate_lock_vendor_source_bundle(LockVendorHydrationRequest {
            manifest: &manifest,
            expected_manifest_blake3: &manifest.manifest_blake3,
            checkout: &checkout,
            state_dir: &state,
            producer_output: &output,
            parent_drv_path: LOCK_VENDOR_TEST_PARENT,
            canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST,
        })
        .is_err()
    );
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert!(!source_pins_dir(&state).exists());
    write_hydration_vendor(&output, false);
    fs::OpenOptions::new()
        .append(true)
        .open(checkout.join("Cargo.lock"))
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert!(
        hydrate_lock_vendor_source_bundle(LockVendorHydrationRequest {
            manifest: &manifest,
            expected_manifest_blake3: &manifest.manifest_blake3,
            checkout: &checkout,
            state_dir: &state,
            producer_output: &output,
            parent_drv_path: LOCK_VENDOR_TEST_PARENT,
            canonical_plan_digest: LOCK_VENDOR_TEST_PLAN_DIGEST,
        })
        .is_err()
    );
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert!(!source_pins_dir(&state).exists());
}

#[test]
fn lock_vendor_parent_identity_is_required_and_checked_before_hydration_publication() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout, output, _) = lock_vendor_hydration_fixture(temp.path());
    let state = temp.path().join("state");
    for (parent, digest) in [
        ("/mantle/store/cccccccccccccccccccccccccccccccc-other.drv", LOCK_VENDOR_TEST_PLAN_DIGEST),
        (LOCK_VENDOR_TEST_PARENT, "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"),
        ("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-not-a-derivation", LOCK_VENDOR_TEST_PLAN_DIGEST),
        (LOCK_VENDOR_TEST_PARENT, "not-a-blake3-digest"),
    ] {
        let error = hydrate_lock_vendor_source_bundle(LockVendorHydrationRequest {
            manifest: &manifest,
            expected_manifest_blake3: &manifest.manifest_blake3,
            checkout: &checkout,
            state_dir: &state,
            producer_output: &output,
            parent_drv_path: parent,
            canonical_plan_digest: digest,
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("lock-vendor"), "{error}");
        assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
        assert!(!source_pins_dir(&state).exists());
    }
    let mut incomplete = manifest.clone();
    let receipt = incomplete
        .records
        .iter_mut()
        .find(|record| record.identity == BOOTSTRAP_PROFILE_CLASS_LOCK_VENDOR_ACQUISITION)
        .unwrap();
    receipt.metadata.remove(LOCK_VENDOR_PLAN_DIGEST_KEY);
    assert!(lock_vendor_acquisition_record(&incomplete).is_err());
}

#[cfg(unix)]
#[test]
fn foreign_source_bundle_preserves_directory_links_and_modes_and_rejects_mode_tamper() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    const PAYLOAD_ID: &str = "foreign-tree";
    const STORE_PREFIX: &str = "/mantle/store";
    const FOREIGN_PATH: &str = "/nix/store/00000000000000000000000000000000-foreign-tree";
    const TARGET_PATH: &str = "/mantle/store/00000000000000000000000000000000-foreign-tree";
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir_all(source.join("bin")).unwrap();
    fs::write(source.join("bin/tool"), b"tool").unwrap();
    fs::set_permissions(source.join("bin/tool"), fs::Permissions::from_mode(UNIX_EXECUTABLE_FILE_MODE)).unwrap();
    symlink("bin/tool", source.join("tool-link")).unwrap();
    let expected_content_blake3 = digest_bound_foreign_source_path(PAYLOAD_ID, &source).unwrap();
    let requirements = [crate::foreign_graph_compiler::CompiledSourceRequirement {
        payload_id: PAYLOAD_ID.to_string(),
        foreign_path: FOREIGN_PATH.to_string(),
        target_path: TARGET_PATH.to_string(),
        descriptor_digest: blake3::hash(b"foreign-tree-descriptor").to_hex().to_string(),
        expected_content_blake3: Some(expected_content_blake3),
    }];
    let bindings = [ForeignSourcePathBinding {
        payload_id: PAYLOAD_ID.to_string(),
        path: source.clone(),
    }];

    let manifest = plan_bound_foreign_source_bundle(&requirements, &bindings, STORE_PREFIX).unwrap();
    let record = manifest.records.first().unwrap();
    assert!(record.files.iter().any(|file| file.path == "bin/tool" && file.executable));
    assert!(record.files.iter().any(|file| {
        file.path == "tool-link"
            && file.file_type == SourceFileType::Symlink
            && file.symlink_target.as_deref() == Some("bin/tool")
    }));
    let materialized = temp.path().join("materialized");
    materialize_source_record_exact_payload(record, &materialized).unwrap();
    assert_eq!(fs::read(materialized.join("bin/tool")).unwrap(), b"tool");
    assert_eq!(fs::read_link(materialized.join("tool-link")).unwrap(), PathBuf::from("bin/tool"));

    fs::write(source.join("bin/tool"), b"tampered tool").unwrap();
    let producer_binding_error = plan_bound_foreign_source_bundle(&requirements, &bindings, STORE_PREFIX).unwrap_err();
    assert!(producer_binding_error.to_string().contains("does not match the producer binding"));

    let mut tampered = record.clone();
    tampered.files.iter_mut().find(|file| file.path == "bin/tool").unwrap().executable = false;
    let error = materialize_source_record_exact_payload(&tampered, &temp.path().join("rejected")).unwrap_err();
    assert!(error.to_string().contains("content digest mismatch"));
}

#[test]
fn explicit_empty_source_bundle_is_digest_bound_and_rejects_structure_tamper() {
    let manifest = plan_empty_source_bundle("/nix/store").unwrap();
    validate_empty_source_bundle(&manifest).unwrap();
    assert!(manifest.records.is_empty());
    assert!(manifest.roots.is_empty());

    let mut tampered = manifest;
    tampered.store_prefix = "relative/store".to_string();
    tampered.manifest_blake3 = digest_manifest_without_digest(&tampered).unwrap();
    assert!(validate_empty_source_bundle(&tampered).is_err());
}

#[test]
fn source_bundle_canonicalizes_equivalent_traversal() {
    let temp = tempfile::tempdir().unwrap();
    write_fixture(temp.path());
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: temp.path().to_path_buf(),
        adapter: None,
    };
    let first = plan_source_bundle(std::slice::from_ref(&spec), "/mantle/store").unwrap();
    let second = plan_source_bundle(&[spec], "/mantle/store").unwrap();
    assert_eq!(first.manifest_blake3, second.manifest_blake3);
    assert_eq!(first.records[0].files[0].path, "src/main.txt");
}

#[test]
fn source_relative_path_accepts_double_dot_inside_safe_cargo_fixture_name() {
    let path = "json_scanner/tests/inputs/n_number_-1.0..json";

    validate_source_relative_path_text(path).unwrap();

    assert!(path.contains(".."));
    assert!(!path.split('/').any(|component| component == ".."));
}

#[test]
fn source_relative_path_rejects_parent_and_empty_components() {
    let parent = validate_source_relative_path_text("package/../outside").unwrap_err();
    let empty = validate_source_relative_path_text("package//file").unwrap_err();

    assert!(parent.to_string().contains("unsafe source relative path"));
    assert!(empty.to_string().contains("unsafe source relative path"));
}

#[test]
fn source_bundle_accepts_single_file_payload_root() {
    let temp = tempfile::tempdir().unwrap();
    let source_file = temp.path().join("payload.txt");
    fs::write(&source_file, b"payload").unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture-file".to_string(),
        path: source_file,
        adapter: None,
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

    assert_eq!(manifest.records[0].files.len(), 1);
    assert_eq!(manifest.records[0].files[0].path, "payload.txt");
    assert_eq!(manifest.records[0].payload_bytes, 7);
}

#[cfg(target_os = "linux")]
#[test]
fn source_bundle_allows_case_sensitive_kernel_headers_only_for_bootstrap_archives() {
    let temp = tempfile::tempdir().unwrap();
    let headers = temp.path().join("headers");
    fs::create_dir_all(&headers).unwrap();
    fs::write(headers.join("xt_MARK.h"), b"upper\n").unwrap();
    fs::write(headers.join("xt_mark.h"), b"lower\n").unwrap();
    let bootstrap_spec = SourceSpec {
        kind: SourceRecordKind::BootstrapArchive,
        identity: "legacy-provider-headers".to_string(),
        path: headers.clone(),
        adapter: None,
    };
    let portable_spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "portable-input".to_string(),
        path: headers,
        adapter: None,
    };

    let manifest = plan_source_bundle(&[bootstrap_spec], "/mantle/store").unwrap();
    let error = plan_source_bundle(&[portable_spec], "/mantle/store").unwrap_err();

    assert_eq!(manifest.records[0].files.len(), 2);
    assert!(error.to_string().contains("path case collision"));
}

#[test]
fn exact_legacy_provider_fetch_is_a_case_sensitive_override_input() {
    let mut derivation = fixed_fetcher("legacy-provider", crate::bootstrap_source_root::LEGACY_MUSL_CC_URL);
    derivation.env.insert(FETCH_ENV_UNPACK_KEY.to_string(), "1".to_string());
    derivation.fixed_output = Some(crunch_glue::FixedOutput {
        hash: crate::bootstrap_source_root::LEGACY_MUSL_CC_HASH.to_string(),
        algo: "sha256".to_string(),
        mode: "recursive".to_string(),
    });

    let record = fixed_fetcher_source_record(&derivation).unwrap().unwrap();
    let mut wrong_hash_record = record.clone();
    wrong_hash_record.metadata.insert(RECORD_METADATA_HASH_KEY.to_string(), "sha256-wrong".to_string());

    assert_eq!(record.kind, SourceRecordKind::BootstrapArchive);
    assert!(source_record_is_fetcher_input(&record));
    assert_eq!(source_fetch_override_kind(&record).unwrap(), crunch_build::FetchSourceOverrideKind::Tarball);
    assert!(!source_record_is_legacy_provider_fetch(&wrong_hash_record));
    assert!(source_fetch_override_kind(&wrong_hash_record).is_err());
}

#[test]
fn streaming_manifest_digest_matches_canonical_compact_json() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload");
    fs::write(&payload, b"digest fixture").unwrap();
    let manifest = plan_source_bundle(
        &[SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "digest-fixture".to_string(),
            path: payload,
            adapter: None,
        }],
        "/mantle/store",
    )
    .unwrap();
    let mut legacy_view = manifest.clone();
    legacy_view.manifest_blake3.clear();
    let expected = blake3::hash(&serde_json::to_vec(&legacy_view).unwrap()).to_hex().to_string();

    assert_eq!(digest_manifest_without_digest(&manifest).unwrap(), expected);
    assert_eq!(manifest.manifest_blake3, expected);
}

#[test]
fn source_bundle_accepts_bounded_legacy_provider_compiler_payload() {
    const LEGACY_PROVIDER_COMPILER_BYTES: u64 = 16_777_217;
    let temp = tempfile::tempdir().unwrap();
    let compiler = temp.path().join("cc1plus");
    fs::File::create(&compiler).unwrap().set_len(LEGACY_PROVIDER_COMPILER_BYTES).unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::BootstrapArchive,
        identity: "legacy-provider-compiler".to_string(),
        path: compiler,
        adapter: None,
    };

    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

    assert_eq!(manifest.records[0].payload_bytes, LEGACY_PROVIDER_COMPILER_BYTES);
    assert!(manifest.records[0].payload_bytes < MAX_SOURCE_FILE_BYTES);
}

#[test]
fn source_bundle_rejects_payload_above_named_file_limit() {
    let temp = tempfile::tempdir().unwrap();
    let oversized = temp.path().join("oversized");
    fs::File::create(&oversized)
        .unwrap()
        .set_len(MAX_SOURCE_FILE_BYTES.checked_add(1).unwrap())
        .unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::BootstrapArchive,
        identity: "oversized-provider-file".to_string(),
        path: oversized,
        adapter: None,
    };

    let error = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("limit"));
    assert!(error.to_string().contains(&MAX_SOURCE_FILE_BYTES.to_string()));
}

#[test]
fn source_file_chunk_layout_is_bounded_exact_and_has_no_empty_tail() {
    const TEST_CHUNK_SIZE_BYTES_MAX: u64 = 8;
    const TEST_CHUNK_COUNT: u64 = 2;
    let exact_size_bytes = TEST_CHUNK_SIZE_BYTES_MAX.checked_mul(TEST_CHUNK_COUNT).unwrap();
    let partial_size_bytes = exact_size_bytes.checked_add(1).unwrap();

    let partial_tail = source_file_chunk_sizes(partial_size_bytes, TEST_CHUNK_SIZE_BYTES_MAX).unwrap();
    let exact_tail = source_file_chunk_sizes(exact_size_bytes, TEST_CHUNK_SIZE_BYTES_MAX).unwrap();

    assert_eq!(partial_tail, vec![TEST_CHUNK_SIZE_BYTES_MAX, TEST_CHUNK_SIZE_BYTES_MAX, 1]);
    assert_eq!(exact_tail, vec![TEST_CHUNK_SIZE_BYTES_MAX, TEST_CHUNK_SIZE_BYTES_MAX]);
    assert!(partial_tail.iter().all(|size| *size <= TEST_CHUNK_SIZE_BYTES_MAX));
    assert!(exact_tail.iter().all(|size| *size > 0));
}

#[test]
fn materialization_recanonicalizes_only_declared_chunked_records_with_chunk_support() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload");
    fs::write(&payload, b"payload").unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::ProofInput,
        identity: "chunk-policy-fixture".to_string(),
        path: payload,
        adapter: None,
    };
    let mut manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

    assert!(!source_record_uses_canonical_chunks(&manifest.records[0]));
    manifest.records[0].files[0].chunk_index = Some(0);
    assert!(source_record_uses_canonical_chunks(&manifest.records[0]));
}

#[test]
fn source_file_chunk_layout_rejects_zero_and_excessive_counts() {
    let error_zero_size = source_file_chunk_sizes(0, MAX_SOURCE_FILE_BYTES).unwrap_err();
    let error_zero_bound = source_file_chunk_sizes(1, 0).unwrap_err();
    let excessive_size = u64::try_from(MAX_SOURCE_FILES_PER_RECORD).unwrap().checked_add(1).unwrap();
    let error_excessive_count = source_file_chunk_sizes(excessive_size, 1).unwrap_err();

    assert!(error_zero_size.to_string().contains("positive inputs"));
    assert!(error_zero_bound.to_string().contains("positive inputs"));
    assert!(error_excessive_count.to_string().contains("chunk count exceeds"));
}

#[test]
fn source_bundle_accepts_language_neutral_package_adapters() {
    let temp = tempfile::tempdir().unwrap();
    let cargo_root = temp.path().join("cargo");
    let npm_root = temp.path().join("npm");
    write_fixture(&cargo_root);
    write_fixture(&npm_root);
    let specs = [
        SourceSpec {
            kind: SourceRecordKind::PackageMirror,
            identity: "cargo-mirror".to_string(),
            path: cargo_root,
            adapter: Some(cargo_adapter()),
        },
        SourceSpec {
            kind: SourceRecordKind::PackageMirror,
            identity: "npm-mirror".to_string(),
            path: npm_root,
            adapter: Some(non_cargo_adapter()),
        },
    ];
    let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();
    let adapters = manifest
        .records
        .iter()
        .map(|record| record.adapter.as_ref().unwrap().adapter.as_str())
        .collect::<Vec<_>>();

    assert_eq!(manifest.records.len(), specs.len());
    assert_eq!(adapters, vec!["cargo", "npm"]);
    assert!(manifest.records.iter().all(|record| record.kind == SourceRecordKind::PackageMirror));
}

#[test]
fn source_bundle_rejects_unsafe_identity() {
    let err = parse_source_spec("local-path:../bad:/tmp").unwrap_err();
    assert!(err.to_string().contains("unsafe source identity"));
}

#[test]
fn source_bundle_rejects_incomplete_adapter_metadata() {
    let temp = tempfile::tempdir().unwrap();
    write_fixture(temp.path());
    let mut adapter = non_cargo_adapter();
    adapter.generated_source_boundary.clear();
    let spec = SourceSpec {
        kind: SourceRecordKind::PackageMirror,
        identity: "npm-mirror".to_string(),
        path: temp.path().to_path_buf(),
        adapter: Some(adapter),
    };

    let err = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();
    assert!(err.to_string().contains("generated-source identity"));
}

#[test]
fn source_bundle_rejects_malformed_roots_and_record_order() {
    let temp = tempfile::tempdir().unwrap();
    let first_root = temp.path().join("first");
    let second_root = temp.path().join("second");
    write_fixture(&first_root);
    write_fixture(&second_root);
    let specs = [
        SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "first".to_string(),
            path: first_root,
            adapter: None,
        },
        SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "second".to_string(),
            path: second_root,
            adapter: None,
        },
    ];
    let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();

    let mut bad_roots = manifest.clone();
    bad_roots.roots = vec!["second".to_string(), "first".to_string()];
    bad_roots.manifest_blake3 = digest_manifest_without_digest(&bad_roots).unwrap();
    let roots_err = validate_manifest(&bad_roots).unwrap_err();
    assert!(roots_err.to_string().contains("roots do not match"));

    let mut bad_order = manifest;
    bad_order.records.reverse();
    bad_order.roots = bad_order.records.iter().map(|record| record.identity.clone()).collect();
    bad_order.manifest_blake3 = digest_manifest_without_digest(&bad_order).unwrap();
    let order_err = validate_manifest(&bad_order).unwrap_err();
    assert!(order_err.to_string().contains("canonical order"));
}

fn single_file_manifest(temp: &tempfile::TempDir) -> SourceBundleManifest {
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: payload,
        adapter: None,
    };
    plan_source_bundle(&[spec], "/mantle/store").unwrap()
}

fn redigest_manifest(manifest: &mut SourceBundleManifest) {
    manifest.records[0].content_blake3 = digest_source_record_content(
        &manifest.records[0].kind,
        &manifest.records[0].metadata,
        &manifest.records[0].files,
    )
    .unwrap();
    manifest.manifest_blake3 = digest_manifest_without_digest(manifest).unwrap();
}

#[test]
fn structure_only_validation_accepts_valid_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let manifest = single_file_manifest(&temp);
    validate_manifest_with_payload_mode(&manifest, ManifestPayloadValidation::StructureOnly).unwrap();
}

#[test]
fn structure_only_validation_skips_payload_digest_but_full_mode_rejects_it() {
    let temp = tempfile::tempdir().unwrap();
    let mut tampered = single_file_manifest(&temp);
    tampered.records[0].files[0].content_hex = Some(HEXLOWER.encode(b"tamper"));
    tampered.records[0].files[0].size = 6;
    tampered.records[0].payload_bytes = 6;
    redigest_manifest(&mut tampered);

    validate_manifest_with_payload_mode(&tampered, ManifestPayloadValidation::StructureOnly).unwrap();
    let error = validate_manifest_with_payload_mode(&tampered, ManifestPayloadValidation::VerifyPayloads).unwrap_err();
    assert!(error.to_string().contains("digest mismatch"));
}

#[test]
fn structure_only_validation_still_rejects_structural_violations() {
    let temp = tempfile::tempdir().unwrap();
    let mut bad = single_file_manifest(&temp);
    bad.records[0].files[0].symlink_target = Some("payload.txt".to_string());
    redigest_manifest(&mut bad);

    for mode in [
        ManifestPayloadValidation::StructureOnly,
        ManifestPayloadValidation::VerifyPayloads,
    ] {
        let error = validate_manifest_with_payload_mode(&bad, mode).unwrap_err();
        assert!(
            error.to_string().contains("carries a symlink target"),
            "mode {mode:?} must reject structural violation"
        );
    }
}

#[test]
fn source_bundle_rejects_tampered_file_payload_and_store_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: payload,
        adapter: None,
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();

    let tampered_payload = b"tamper";
    let tampered_payload_len = u64::try_from(tampered_payload.len()).unwrap();
    let mut bad_payload = manifest.clone();
    bad_payload.records[0].files[0].content_hex = Some(HEXLOWER.encode(tampered_payload));
    bad_payload.records[0].files[0].size = tampered_payload_len;
    bad_payload.records[0].payload_bytes = tampered_payload_len;
    bad_payload.records[0].content_blake3 = digest_source_record_content(
        &bad_payload.records[0].kind,
        &bad_payload.records[0].metadata,
        &bad_payload.records[0].files,
    )
    .unwrap();
    bad_payload.manifest_blake3 = digest_manifest_without_digest(&bad_payload).unwrap();
    let payload_err = validate_manifest(&bad_payload).unwrap_err();
    assert!(payload_err.to_string().contains("digest mismatch"));

    let provider_root = temp.path().join("provider");
    write_fixture(&provider_root);
    let provider_spec = SourceSpec {
        kind: SourceRecordKind::ProviderManifest,
        identity: "provider".to_string(),
        path: provider_root,
        adapter: None,
    };
    let mut bad_prefix = plan_source_bundle(&[provider_spec], "/mantle/store").unwrap();
    bad_prefix.records[0].store_prefix = Some("/nix/store".to_string());
    bad_prefix.manifest_blake3 = digest_manifest_without_digest(&bad_prefix).unwrap();
    let prefix_err = validate_manifest(&bad_prefix).unwrap_err();
    assert!(prefix_err.to_string().contains("store prefix mismatch"));
}

#[test]
fn source_bundle_covers_bootstrap_provider_toolchain_and_proof_records() {
    let temp = tempfile::tempdir().unwrap();
    let bootstrap_root = temp.path().join("bootstrap");
    let proof_root = temp.path().join("proof");
    let provider_root = temp.path().join("provider");
    let toolchain_root = temp.path().join("toolchain");
    write_fixture(&bootstrap_root);
    write_fixture(&proof_root);
    write_fixture(&provider_root);
    write_fixture(&toolchain_root);
    let specs = [
        SourceSpec {
            kind: SourceRecordKind::BootstrapArchive,
            identity: "bootstrap".to_string(),
            path: bootstrap_root,
            adapter: None,
        },
        SourceSpec {
            kind: SourceRecordKind::ProofInput,
            identity: "proof".to_string(),
            path: proof_root,
            adapter: None,
        },
        SourceSpec {
            kind: SourceRecordKind::ProviderManifest,
            identity: "provider".to_string(),
            path: provider_root,
            adapter: None,
        },
        SourceSpec {
            kind: SourceRecordKind::ToolchainSourceRoot,
            identity: "toolchain".to_string(),
            path: toolchain_root,
            adapter: None,
        },
    ];
    let manifest = plan_source_bundle(&specs, "/mantle/store").unwrap();

    assert_eq!(manifest.records.len(), specs.len());
    assert_eq!(manifest.records[0].kind, SourceRecordKind::BootstrapArchive);
    assert_eq!(manifest.records[1].kind, SourceRecordKind::ProofInput);
    assert_eq!(manifest.records[2].store_prefix.as_deref(), Some("/mantle/store"));
    assert_eq!(manifest.records[3].store_prefix.as_deref(), Some("/mantle/store"));
}

// r[verify bootstrap_inventory.offline_bootstrap_source_bundles]
#[test]
fn bootstrap_source_profile_exports_imports_and_preflights_ready() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, true).unwrap();

    let preflight = offline_preflight_for_manifest(&manifest, &state_dir, None).unwrap();

    assert_eq!(report.format, BOOTSTRAP_SOURCE_PROFILE_FORMAT);
    assert_eq!(report.mode, BootstrapSourceBundleMode::SelfBuildProof);
    assert_eq!(report.required_record_count, 7);
    assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
    assert_eq!(report.non_claim, BOOTSTRAP_SOURCE_PROFILE_NON_CLAIM);
    assert_eq!(preflight.ready_class, SourceReadiness::Ready);
    assert_eq!(preflight.record_count, report.required_record_count);
    assert!(preflight.source_state_blake3.len() == BLAKE3_HEX_BYTES);
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_materializes_valid_vendor_and_pins_provider_state() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let state_dir = temp.path().join("state");

    let report = hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
    let provider =
        bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

    assert_eq!(report.format, SELF_BUILD_HYDRATION_REPORT_FORMAT);
    assert_eq!(report.manifest_blake3, manifest.manifest_blake3);
    assert!(report.imported_record_count > 0);
    assert!(report.pinned);
    assert!(checkout.join(VENDOR_DEPS_DIR_NAME).is_dir());
    crate::self_build::require_checked_vendor_inputs(&checkout).unwrap();
    assert_eq!(provider.report.ready_class, SourceReadiness::Ready);
    assert_eq!(provider.overrides.len(), 1);
    assert!(provider.overrides[0].payload_path.join("src/main.txt").is_file());
}

#[test]
fn hydration_readback_rejects_partial_vendor_and_missing_pin() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let state_dir = temp.path().join("state");
    hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
    let vendor_index = plan_self_build_hydration(&manifest, &manifest.manifest_blake3).unwrap().vendor_record_index;
    let expected_vendor_bytes = manifest.records[vendor_index].payload_bytes;
    assert_eq!(observed_hydrated_vendor_bytes(&manifest, &checkout).unwrap(), expected_vendor_bytes);
    assert_eq!(
        observed_imported_source_state(&manifest, &state_dir, true).unwrap(),
        u32::try_from(manifest.records.len()).unwrap()
    );
    fs::remove_file(checkout.join(VENDOR_DEPS_DIR_NAME).join("dep-a/src/lib.rs")).unwrap();
    assert!(observed_hydrated_vendor_bytes(&manifest, &checkout).is_err());
    let pin = source_pins_dir(&state_dir).join(format!("{}.json", manifest.manifest_blake3));
    fs::remove_file(pin).unwrap();
    assert!(observed_imported_source_state(&manifest, &state_dir, true).is_err());
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_rejects_wrong_manifest_identity_without_outputs() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let state_dir = temp.path().join("state");
    let wrong_digest = "f".repeat(BLAKE3_HEX_BYTES);

    let error = hydrate_self_build_source_bundle(&manifest, &wrong_digest, &checkout, &state_dir).unwrap_err();

    assert!(error.to_string().contains("manifest BLAKE3 mismatch"));
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert!(!state_dir.exists());
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_rejects_missing_vendor_record_without_outputs() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let records = manifest
        .records
        .into_iter()
        .filter(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                != Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
        })
        .collect::<Vec<_>>();
    let incomplete = assemble_source_bundle(records, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");

    let error =
        hydrate_self_build_source_bundle(&incomplete, &incomplete.manifest_blake3, &checkout, &state_dir).unwrap_err();

    assert!(error.to_string().contains("exactly one vendored-cargo-inputs"));
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert!(!state_dir.exists());
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_fixed_point_hydration_pins_all_sources_and_publishes_only_vendor() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = source_built_hydration_fixture(temp.path());
    let state_dir = temp.path().join("source-built-state");

    let report = hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap();
    let verification = verify_source_bundle_state(&manifest, &state_dir).unwrap();
    let observed_record_count = report.imported_record_count.saturating_add(report.existing_record_count);

    assert_eq!(verification.ready_class, SourceReadiness::Ready);
    assert_eq!(observed_record_count, u32::try_from(manifest.records.len()).unwrap());
    assert!(checkout.join(VENDOR_DEPS_DIR_NAME).is_dir());
    assert!(!checkout.join("native-provider").exists());
    assert!(!checkout.join("rust-provider").exists());
    assert!(!checkout.join("mantle-output").exists());
    assert!(report.pinned);
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_preserves_existing_vendor_without_importing_state() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let destination = checkout.join(VENDOR_DEPS_DIR_NAME);
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), b"preserve").unwrap();
    let state_dir = temp.path().join("state");

    let error =
        hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

    assert!(error.to_string().contains("refuses to replace"));
    assert_eq!(fs::read(destination.join("sentinel")).unwrap(), b"preserve");
    assert!(!state_dir.exists());
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_rejects_vendor_checksum_drift_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), true);
    let state_dir = temp.path().join("state");

    let error =
        hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

    assert!(error.to_string().contains("vendor file checksum mismatch"));
    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert!(!state_dir.exists());
}

// r[verify bootstrap_inventory.fresh_clone_source_hydration]
#[test]
fn self_build_hydration_rolls_back_vendor_when_state_persistence_fails() {
    let temp = tempfile::tempdir().unwrap();
    let (manifest, checkout) = hydration_fixture(temp.path(), false);
    let state_dir = temp.path().join("state-file");
    fs::write(&state_dir, b"not-a-directory").unwrap();

    hydrate_self_build_source_bundle(&manifest, &manifest.manifest_blake3, &checkout, &state_dir).unwrap_err();

    assert!(!checkout.join(VENDOR_DEPS_DIR_NAME).exists());
    assert_eq!(fs::read(&state_dir).unwrap(), b"not-a-directory");
}

#[test]
fn bootstrap_source_profile_fetch_override_consumes_pinned_provider_archive() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, true).unwrap();

    let plan = bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.overrides.len(), 1);
    assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::Tarball);
    assert_eq!(plan.overrides[0].url, "https://example.invalid/provider.tgz");
    assert!(plan.overrides[0].payload_path.join("src/main.txt").exists());
}

#[test]
fn fresh_clone_source_profile_fetch_override_consumes_pinned_provider_archive() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = bootstrap_profile_fixture(temp.path());
    input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
    input.bootstrap_sources.clear();
    input.mantle_source = None;
    input.toolchain_source_root = None;
    input.proof_inputs.clear();
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, true).unwrap();

    let plan = bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();

    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.overrides.len(), 1);
    assert!(plan.overrides[0].payload_path.join("src/main.txt").exists());
}

#[test]
fn bootstrap_fetch_override_scratch_lives_until_plan_drop() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, true).unwrap();
    let plan = bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap();
    let payload_path = plan.overrides[0].payload_path.clone();
    let retained_overrides = plan.overrides.clone();

    assert!(payload_path.is_dir());
    assert_eq!(retained_overrides[0].payload_path, payload_path);
    drop(plan);
    assert!(!payload_path.exists());
}

#[test]
fn bootstrap_source_profile_fetch_override_rejects_unpinned_provider_archive() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, false).unwrap();

    let err =
        bootstrap_legacy_seed_fetch_override_plan(&state_dir, "https://example.invalid/provider.tgz").unwrap_err();

    assert!(err.to_string().contains("unpinned bootstrap provider archive"));
}

#[test]
fn fresh_clone_source_profile_requires_vendor_but_not_unrelated_proof_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = bootstrap_profile_fixture(temp.path());
    input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
    input.bootstrap_sources.clear();
    input.mantle_source = None;
    input.toolchain_source_root = None;
    input.proof_inputs.clear();

    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();

    assert_eq!(report.mode, BootstrapSourceBundleMode::FreshCloneInputs);
    assert_eq!(report.required_record_count, u32::try_from(REQUIRED_HYDRATION_RECORD_CLASS_COUNT).unwrap());
    assert!(manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
    }));
}

#[test]
fn fresh_clone_fixed_point_profile_adds_materialized_fetches_without_widening_three_record_profile() {
    let temp = tempfile::tempdir().unwrap();
    let mut base_input = bootstrap_profile_fixture(temp.path());
    base_input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
    base_input.bootstrap_sources.clear();
    base_input.mantle_source = None;
    base_input.toolchain_source_root = None;
    base_input.proof_inputs.clear();
    let base_manifest = plan_bootstrap_source_bundle_profile(&base_input, "/mantle/store").unwrap();
    assert_eq!(base_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);

    let payload = temp.path().join("fixed-payload.txt");
    fs::write(&payload, b"fixed payload").unwrap();
    let fetcher = fixed_fetcher("fixed-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let planned = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
    let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
    let mut fixed_point_input = base_input;
    fixed_point_input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
    fixed_point_input.supplemental_records = vec![supplemental.clone()];

    let fixed_point_manifest = plan_bootstrap_source_bundle_profile(&fixed_point_input, "/mantle/store").unwrap();

    assert_eq!(fixed_point_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT + 1);
    assert!(fixed_point_manifest.records.contains(&supplemental));
    assert_eq!(base_manifest.records.len(), REQUIRED_HYDRATION_RECORD_CLASS_COUNT);
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_fixed_point_profile_carries_sources_without_provider_outputs() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());

    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();
    let hydration = plan_self_build_hydration(&manifest, &manifest.manifest_blake3).unwrap();

    assert_eq!(report.mode, BootstrapSourceBundleMode::SourceBuiltFixedPoint);
    assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
    assert!(manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_SEED)
    }));
    assert!(manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_STAGEX_LINEAGE)
    }));
    assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::ProofInput));
    assert!(manifest.records.iter().any(|record| {
        record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
            == Some(BOOTSTRAP_PROFILE_CLASS_BOOTSTRAP_SOURCE)
    }));
    let fixed_point_records = source_built_fixed_point_profile_records(&manifest).unwrap();
    assert_eq!(fixed_point_records.native_source_manifest.identity, "bootstrap-source-0001");
    let mantle_source_record = manifest
        .records
        .iter()
        .find(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
        })
        .expect("Mantle source record");
    assert!(mantle_source_record.files.iter().all(|file| file.path.starts_with("src/")));
    assert!(!mantle_source_record.files.iter().any(|file| file.path.starts_with("vendor-deps/")));
    assert!(!mantle_source_record.files.iter().any(|file| file.path == "not-build-input.txt"));
    assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::LocalPath));
    assert!(manifest.records.iter().any(|record| record.kind == SourceRecordKind::PackageMirror));
    assert_eq!(manifest.records[hydration.provider_archive_record_index].identity, "stagex-seed");
    assert_eq!(manifest.records[hydration.provider_manifest_record_index].identity, "stagex-lineage");
    assert!(!manifest.records.iter().any(|record| record.identity.contains("imported-provider")));
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_mantle_source_refresh_preserves_every_other_record() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let original_records = manifest.records.clone();
    let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
    let replacement_root = temp.path().join("replacement-mantle-source");
    write_fixture(&replacement_root);
    fs::write(replacement_root.join("src/main.txt"), b"refreshed Mantle source").unwrap();
    let replacement =
        source_built_mantle_source_record(&replacement_root, &original.identity, &manifest.store_prefix).unwrap();
    let supplemental_payload = temp.path().join("host-tool-source.tar");
    fs::write(&supplemental_payload, b"host tool source").unwrap();
    let supplemental_fetcher = fixed_fetcher("host-tool-source", &file_url(&supplemental_payload));
    let supplemental_root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(supplemental_fetcher))]);
    let supplemental_plan = plan_source_bundle_from_derivations(
        &[("host-tool-source".to_string(), supplemental_root)],
        &[],
        &manifest.store_prefix,
    )
    .unwrap();
    let supplemental = materialized_record_from_payload(&supplemental_plan.records[0], &supplemental_payload, false);

    let (refreshed, report) =
        plan_source_built_mantle_source_refresh(manifest, replacement.clone(), vec![supplemental.clone()]).unwrap();

    assert_ne!(report.input_manifest_blake3, report.output_manifest_blake3);
    assert_ne!(report.previous_mantle_source_blake3, report.replacement_mantle_source_blake3);
    assert_eq!(report.replacement_mantle_source_blake3, replacement.content_blake3);
    assert_eq!(report.preserved_record_count as usize, original_records.len() - 1);
    assert_eq!(report.added_record_count, 1);
    assert!(refreshed.records.contains(&supplemental));
    for record in original_records.iter().filter(|record| record.identity != original.identity) {
        assert!(refreshed.records.contains(record));
    }
    assert_eq!(
        require_single_profile_record(&refreshed, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE)
            .unwrap()
            .content_blake3,
        replacement.content_blake3
    );
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_vendor_inputs_refresh_replaces_only_the_vendor_record() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let original_records = manifest.records.clone();
    let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS).unwrap().clone();
    assert_eq!(original.kind, SourceRecordKind::PackageMirror);
    let replacement_root = temp.path().join("replacement-vendor-inputs");
    fs::create_dir_all(replacement_root.join("redb-3.1.3")).unwrap();
    fs::write(replacement_root.join("redb-3.1.3/Cargo.toml"), "[package]\nname = \"redb\"\nversion = \"3.1.3\"\n")
        .unwrap();
    fs::create_dir_all(replacement_root.join("git-repositories/github.com/cachix/turso/core")).unwrap();
    fs::write(
        replacement_root.join("git-repositories/github.com/cachix/turso/core/Cargo.toml"),
        "[package]\nname = \"turso_core\"\nversion = \"0.8.0-pre.7\"\n",
    )
    .unwrap();
    let replacement = bootstrap_profile_record(BootstrapProfileRecordRequest {
        kind: SourceRecordKind::PackageMirror,
        identity: original.identity.clone(),
        path: &replacement_root,
        mode: BootstrapSourceBundleMode::SourceBuiltFixedPoint,
        class: BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS,
        provider_metadata: None,
        store_prefix: &manifest.store_prefix,
    })
    .unwrap();

    let (refreshed, report) =
        plan_source_built_vendor_inputs_refresh(manifest.clone(), replacement.clone(), Vec::new()).unwrap();

    assert_ne!(report.input_manifest_blake3, report.output_manifest_blake3);
    assert_eq!(report.replacement_mantle_source_blake3, replacement.content_blake3);
    assert_eq!(report.added_record_count, 0);
    assert_eq!(
        require_single_profile_record(&refreshed, BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
            .unwrap()
            .content_blake3,
        replacement.content_blake3
    );
    for record in original_records.iter().filter(|record| record.identity != original.identity) {
        assert!(refreshed.records.contains(record));
    }
    // A Mantle source replacement cannot stand in for the vendor record.
    let mantle = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
    assert!(plan_source_built_vendor_inputs_refresh(manifest, mantle, Vec::new()).is_err());
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_mantle_source_refresh_rejects_missing_and_duplicate_authority() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let original = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
    let mut missing_records = manifest.records.clone();
    missing_records.retain(|record| record.identity != original.identity);
    let missing = assemble_source_bundle(missing_records, &manifest.store_prefix).unwrap();

    let missing_error = plan_source_built_mantle_source_refresh(missing, original.clone(), Vec::new()).unwrap_err();

    assert!(missing_error.to_string().contains("missing record class mantle-source"));

    let mut duplicate_record = original.clone();
    duplicate_record.identity = "duplicate-mantle-source-tree".to_string();
    let mut duplicate_records = manifest.records.clone();
    duplicate_records.push(duplicate_record);
    let duplicate = assemble_source_bundle(duplicate_records, &manifest.store_prefix).unwrap();

    let duplicate_error = plan_source_built_mantle_source_refresh(duplicate, original, Vec::new()).unwrap_err();

    assert!(duplicate_error.to_string().contains("duplicate record class mantle-source"));
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_mantle_source_refresh_rejects_wrong_profile_mode() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let replacement = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
    let mut records = manifest.records.clone();
    let classified = records
        .iter_mut()
        .find(|record| {
            record.metadata.get(RECORD_METADATA_PROFILE_CLASS_KEY).map(String::as_str)
                == Some(BOOTSTRAP_PROFILE_CLASS_VENDOR_DEPS)
        })
        .unwrap();
    classified.metadata.insert(
        RECORD_METADATA_PROFILE_MODE_KEY.to_string(),
        BootstrapSourceBundleMode::SelfBuildProof.as_str().to_string(),
    );
    classified.content_blake3 =
        digest_source_record_content(&classified.kind, &classified.metadata, &classified.files).unwrap();
    let wrong_mode = assemble_source_bundle(records, &manifest.store_prefix).unwrap();

    let error = plan_source_built_mantle_source_refresh(wrong_mode, replacement, Vec::new()).unwrap_err();

    assert!(error.to_string().contains("every classified record"));
    assert!(error.to_string().contains("source-built-fixed-point mode"));
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_mantle_source_refresh_rejects_supplemental_authority_drift() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let replacement = require_single_profile_record(&manifest, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();

    let classified_error =
        plan_source_built_mantle_source_refresh(manifest.clone(), replacement.clone(), vec![replacement.clone()])
            .unwrap_err();

    assert!(classified_error.to_string().contains("not unclassified fetch-source authority"));

    let mut conflict = manifest
        .records
        .iter()
        .find(|record| {
            !record.metadata.contains_key(RECORD_METADATA_PROFILE_CLASS_KEY) && source_record_is_fetcher_input(record)
        })
        .unwrap()
        .clone();
    conflict.metadata.insert("conflict-probe".to_string(), "true".to_string());
    conflict.content_blake3 =
        digest_source_record_content(&conflict.kind, &conflict.metadata, &conflict.files).unwrap();

    let conflict_error = plan_source_built_mantle_source_refresh(manifest, replacement, vec![conflict]).unwrap_err();

    assert!(conflict_error.to_string().contains("conflicts with the verified profile"));
}

#[test]
fn source_bundle_no_replace_publication_preserves_existing_destination() {
    let temp = tempfile::tempdir().unwrap();
    let manifest = plan_empty_source_bundle("/mantle/store").unwrap();
    let published = temp.path().join("published.json");
    write_source_bundle_no_replace(&published, &manifest).unwrap();
    assert_eq!(read_source_bundle(&published).unwrap(), manifest);

    fs::write(&published, b"existing destination").unwrap();
    let error = write_source_bundle_no_replace(&published, &manifest).unwrap_err();

    assert!(error.to_string().contains("without replacement"));
    assert_eq!(fs::read(&published).unwrap(), b"existing destination");
    assert!(!published.with_extension(SOURCE_REFRESH_TEMP_FILE_EXTENSION).exists());
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_fixed_point_profile_rejects_missing_native_manifest_authority() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = source_built_fixed_point_profile_fixture(temp.path());
    input.bootstrap_sources.clear();

    let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("requires at least one bootstrap source archive"));
    assert!(!error.to_string().contains("supplemental"));
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_fixed_point_profile_rejects_missing_native_source_closure() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = source_built_fixed_point_profile_fixture(temp.path());
    input.supplemental_records.clear();

    let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("source-built-fixed-point"));
    assert!(error.to_string().contains("requires materialized --include-bundle"));
    assert!(!error.to_string().contains("provider output"));
}

#[test]
fn supplemental_bundle_reader_keeps_fetches_and_excludes_constructed_store_authorities() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload");
    fs::write(&payload, b"source payload").unwrap();
    let fetcher = fixed_fetcher("native-fixed-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let planned = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
    let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
    let constructed = store_path_source_record(StorePathSourceRequest {
        source_path: "/mantle/store/fresh-stagex-provider",
        store_prefix: "/mantle/store",
    })
    .unwrap();
    let manifest = assemble_source_bundle(vec![supplemental.clone(), constructed.clone()], "/mantle/store").unwrap();
    let bundle = temp.path().join("current-native-source.json");
    write_source_bundle(&bundle, &manifest).unwrap();

    let observed = read_supplemental_bundle_records(&[bundle]).unwrap();

    assert_eq!(observed, vec![supplemental]);
    assert!(!source_record_is_fetcher_input(&constructed));
    assert!(constructed.files.is_empty());
}

#[test]
fn supplemental_bundle_merge_deduplicates_exact_records_and_rejects_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload");
    fs::write(&payload, b"source payload").unwrap();
    let mut records = canonicalize_source_specs(
        &[SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "shared-source".to_string(),
            path: payload,
            adapter: None,
        }],
        "/mantle/store",
    )
    .unwrap();
    let record = records.pop().unwrap();

    let merged = merge_identical_source_records(vec![record.clone(), record.clone()]).unwrap();
    assert_eq!(merged, vec![record.clone()]);

    let mut conflict = record;
    conflict.content_blake3 = "f".repeat(conflict.content_blake3.len());
    let error = merge_identical_source_records(vec![merged[0].clone(), conflict]).unwrap_err();
    assert!(error.to_string().contains("conflicting records"));
    assert!(error.to_string().contains("shared-source"));
}

// r[verify bootstrap_inventory.source_built_mantle_fixed_point]
#[test]
fn source_built_fixed_point_profile_rejects_provider_manifest_substitution() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = source_built_fixed_point_profile_fixture(temp.path());
    let provider_manifest = temp.path().join("substituted-provider.json");
    write_provider_manifest(&provider_manifest, BOOTSTRAP_PROVIDER_KIND_STAGEX_LINEAGE);
    input.provider_manifest = provider_manifest;

    let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("StageX lineage manifest"));
    assert!(error.to_string().contains("parsing"));
    assert!(!error.to_string().contains("accepted"));
}

#[test]
fn full_proof_source_override_plan_uses_pinned_fixed_point_profile() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("fixed-payload.txt");
    fs::write(&payload, b"fixed payload").unwrap();
    let fetcher = fixed_fetcher("fixed-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let planned = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
    let supplemental = materialized_record_from_payload(&planned.records[0], &payload, false);
    let mut input = bootstrap_profile_fixture(temp.path());
    input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
    input.bootstrap_sources.clear();
    input.mantle_source = None;
    input.toolchain_source_root = None;
    input.proof_inputs.clear();
    input.supplemental_records = vec![supplemental];
    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&manifest, &state_dir, true).unwrap();

    let plan = full_proof_source_fetch_override_plan(&state_dir, &manifest.manifest_blake3).unwrap();

    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.report.source_state_blake3, plan.overrides[0].source_state_blake3);
    assert_eq!(plan.overrides.len(), 1);
    assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), b"fixed payload");
}

#[test]
fn fresh_clone_fixed_point_profile_rejects_missing_materialized_fetch_closure() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = bootstrap_profile_fixture(temp.path());
    input.mode = BootstrapSourceBundleMode::FreshCloneFixedPoint;
    input.bootstrap_sources.clear();
    input.mantle_source = None;
    input.toolchain_source_root = None;
    input.proof_inputs.clear();
    input.supplemental_records.clear();

    let error = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("requires materialized --include-bundle fetch records"));
    assert!(error.to_string().contains("fresh-clone-fixed-point"));
}

#[test]
fn bootstrap_source_profile_rejects_missing_vendor_for_self_build() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = bootstrap_profile_fixture(temp.path());
    input.vendor_deps = None;

    let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(err.to_string().contains("requires --vendor-deps"));
}

#[test]
fn fresh_clone_source_profile_accepts_runtime_generated_provider_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let mut input = bootstrap_profile_fixture(temp.path());
    input.mode = BootstrapSourceBundleMode::FreshCloneInputs;
    input.bootstrap_sources.clear();
    input.mantle_source = None;
    input.toolchain_source_root = None;
    input.proof_inputs.clear();
    let runtime_manifest = serde_json::json!({
        "provider_id": BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED,
        "target": "x86_64-linux-musl",
        "reduction": {
            "retained_tools": ["cc", "ar"],
            "dropped_components": ["locale-catalogs"]
        }
    });
    fs::write(&input.provider_manifest, serde_json::to_vec_pretty(&runtime_manifest).unwrap()).unwrap();

    let manifest = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let report = bootstrap_source_bundle_profile_report(&manifest, input.mode).unwrap();

    assert_eq!(report.provider_kind, BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED);
    assert_eq!(report.mode, BootstrapSourceBundleMode::FreshCloneInputs);
}

#[test]
fn bootstrap_source_profile_rejects_wrong_provider_kind() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    write_provider_manifest(&input.provider_manifest, BOOTSTRAP_PROVIDER_KIND_SOURCE_ROOT);

    let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(err.to_string().contains("provider kind mismatch"));
}

#[test]
fn bootstrap_source_profile_rejects_provider_manifest_without_reduction() {
    let temp = tempfile::tempdir().unwrap();
    let input = bootstrap_profile_fixture(temp.path());
    let bad = serde_json::json!({
        "schema_version": 1,
        "provider_kind": BOOTSTRAP_PROVIDER_KIND_LEGACY_SEED,
        "normalized_seed_contract": { "target": "x86_64-linux-musl" }
    });
    fs::write(&input.provider_manifest, serde_json::to_string_pretty(&bad).unwrap()).unwrap();

    let err = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap_err();

    assert!(err.to_string().contains("reduced-provider provenance"));
}

#[test]
fn source_bundle_derives_fetcher_and_store_path_inputs_from_build_root() {
    let fetcher = fixed_fetcher("crate-src", "https://static.example.invalid/crate.tar.gz");
    let store_path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash".to_string();
    let root = root_derivation(vec![
        crunch_glue::Input::Derivation(Box::new(fetcher.clone())),
        crunch_glue::Input::Derivation(Box::new(fetcher)),
        crunch_glue::Input::Source(store_path.clone()),
        crunch_glue::Input::Source(store_path.clone()),
    ]);
    let manifest = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

    assert_eq!(manifest.records.len(), 2);
    let fixed = manifest.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();
    assert_eq!(fixed.payload_bytes, 0);
    assert!(fixed.files.is_empty());
    assert_eq!(
        fixed.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
        Some("https://static.example.invalid/crate.tar.gz")
    );
    assert_eq!(fixed.metadata.get(RECORD_METADATA_HASH_ALGO_KEY).map(String::as_str), Some("sha256"));

    let store = manifest.records.iter().find(|record| record.kind == SourceRecordKind::ToolchainSourceRoot).unwrap();
    assert_eq!(store.store_prefix.as_deref(), Some("/mantle/store"));
    assert_eq!(store.metadata.get(RECORD_METADATA_STORE_PATH_KEY), Some(&store_path));
    assert!(store.files.is_empty());
}

#[test]
fn source_bundle_preserves_fetch_policy_metadata_from_fetch_derivation() {
    let mut fetcher = fixed_fetcher("crate-src", "https://static.example.invalid/crate.tar.gz");
    fetcher.env.insert(FETCH_ENV_FETCH_POLICY_KEY.to_string(), "build-fetch-action".to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let manifest = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();
    let record = manifest.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();

    assert_eq!(record.metadata.get(FETCH_ENV_FETCH_POLICY_KEY).map(String::as_str), Some("build-fetch-action"));
    assert_eq!(
        record.metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
        Some("https://static.example.invalid/crate.tar.gz")
    );
}

#[test]
fn source_bundle_derives_vcs_snapshot_from_git_fetcher() {
    let mut git = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
    git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    git.env.insert(FETCH_ENV_REV_KEY.to_string(), "refs/tags/v1".to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);
    let manifest = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

    assert_eq!(manifest.records.len(), 1);
    let record = &manifest.records[0];
    assert_eq!(record.kind, SourceRecordKind::VcsSnapshot);
    assert_eq!(record.metadata.get(FETCH_ENV_REV_KEY).map(String::as_str), Some("refs/tags/v1"));
    assert_eq!(record.metadata.get(FETCH_ENV_TYPE_KEY).map(String::as_str), Some(FETCH_ENV_TYPE_GIT));
}

#[test]
fn source_bundle_rejects_vcs_snapshot_without_revision_identity() {
    let mut git = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
    git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

    let err = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();

    assert!(err.to_string().contains("missing env.rev"));
}

#[test]
fn source_bundle_export_materializes_local_file_fetcher_payload() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

    let planned =
        plan_source_bundle_from_derivations(&[("default".to_string(), root.clone())], &[], "/mantle/store").unwrap();
    let exported =
        export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

    assert!(planned.records[0].files.is_empty());
    assert_eq!(exported.records[0].kind, SourceRecordKind::FixedUrl);
    assert_eq!(exported.records[0].files.len(), 1);
    assert_eq!(exported.records[0].files[0].path, "payload.txt");
    assert_eq!(exported.records[0].payload_bytes, 7);
    assert_eq!(
        exported.records[0].metadata.get(RECORD_METADATA_URL_KEY),
        planned.records[0].metadata.get(RECORD_METADATA_URL_KEY)
    );
}

#[test]
fn source_bundle_export_uses_imported_state_for_remote_fetcher_payload() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let materialized = materialized_record_from_payload(&planned.records[0], &payload, false);
    let source_state_manifest = assemble_source_bundle(vec![materialized.clone()], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

    let exported = export_source_bundle_from_derivations_with_state(&roots, &[], "/mantle/store", &state_dir).unwrap();

    assert_eq!(exported.records[0].files.len(), 1);
    assert_eq!(exported.records[0].files[0].path, "payload.txt");
    assert_eq!(exported.records[0].content_blake3, materialized.content_blake3);
    assert_eq!(exported.records[0].metadata, planned.records[0].metadata);
}

#[test]
fn source_bundle_export_rejects_imported_remote_payload_with_wrong_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let mut wrong = materialized_record_from_payload(&planned.records[0], &payload, false);
    wrong
        .metadata
        .insert(RECORD_METADATA_URL_KEY.to_string(), "https://example.invalid/other.tar.gz".to_string());
    wrong.content_blake3 = digest_source_record_content(&wrong.kind, &wrong.metadata, &wrong.files).unwrap();
    let source_state_manifest = assemble_source_bundle(vec![wrong], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

    let err = export_source_bundle_from_derivations_with_state(&roots, &[], "/mantle/store", &state_dir).unwrap_err();

    assert!(err.to_string().contains("cannot materialize non-local source URL"));
}

#[test]
fn source_bundle_export_materializes_local_vcs_snapshot_without_dot_git() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    let revision = "0123456789abcdef0123456789abcdef01234567";
    fs::create_dir_all(checkout.join("src")).unwrap();
    write_git_checkout_revision(&checkout, "refs/heads/main", revision);
    fs::write(checkout.join("src/main.txt"), b"hello").unwrap();
    fs::write(checkout.join(DOT_GIT_DIR_NAME).join("config"), b"secret").unwrap();
    let mut git = fixed_fetcher("repo-src", &file_url(&checkout));
    git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    git.env.insert(FETCH_ENV_REV_KEY.to_string(), "refs/heads/main".to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

    let exported =
        export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap();

    assert_eq!(exported.records[0].kind, SourceRecordKind::VcsSnapshot);
    let paths = exported.records[0].files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>();
    assert_eq!(paths, vec!["src/main.txt"]);
    assert_eq!(exported.records[0].metadata.get(FETCH_ENV_REV_KEY).map(String::as_str), Some("refs/heads/main"));
}

#[test]
fn source_bundle_export_rejects_local_vcs_revision_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    let head_revision = "0123456789abcdef0123456789abcdef01234567";
    let requested_revision = "89abcdef0123456789abcdef0123456789abcdef";
    fs::create_dir_all(checkout.join("src")).unwrap();
    write_git_checkout_revision(&checkout, "refs/heads/main", head_revision);
    fs::write(checkout.join("src/main.txt"), b"hello").unwrap();
    let mut git = fixed_fetcher("repo-src", &file_url(&checkout));
    git.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    git.env.insert(FETCH_ENV_REV_KEY.to_string(), requested_revision.to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(git))]);

    let err =
        export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();

    assert!(err.to_string().contains("checkout revision mismatch"));
}

fn write_git_checkout_revision(checkout: &Path, ref_name: &str, revision: &str) {
    let git_dir = checkout.join(DOT_GIT_DIR_NAME);
    let ref_path = git_dir.join(ref_name);
    fs::create_dir_all(ref_path.parent().unwrap()).unwrap();
    fs::write(git_dir.join(GIT_HEAD_REF), format!("{GIT_REF_PREFIX}{ref_name}\n")).unwrap();
    fs::write(ref_path, format!("{revision}\n")).unwrap();
}

#[test]
fn source_bundle_export_rejects_remote_fetcher_without_local_payload() {
    let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

    let err =
        export_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();
    assert!(err.to_string().contains("cannot materialize non-local source URL"));
}

#[test]
fn source_bundle_rejects_unfixed_builtin_fetcher_in_build_root() {
    let mut fetcher = fixed_fetcher("bad-src", "https://example.invalid/bad.tar.gz");
    fetcher.fixed_output = None;
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

    let err = plan_source_bundle_from_derivations(&[("default".to_string(), root)], &[], "/mantle/store").unwrap_err();
    assert!(err.to_string().contains("cannot be source-bundled without fixed_output"));
}

#[test]
fn source_bundle_import_and_verify_are_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("source");
    write_fixture(&source_root);
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: source_root,
        adapter: None,
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    let first = import_source_bundle(&manifest, &state_dir, true).unwrap();
    assert_eq!(first.imported_count, 1);
    assert!(first.pinned);
    let second = import_source_bundle(&manifest, &state_dir, true).unwrap();
    assert_eq!(second.imported_count, 0);
    assert_eq!(second.skipped_present_count, 1);
    let verify = verify_source_bundle_state(&manifest, &state_dir).unwrap();
    assert_eq!(verify.ready_class, SourceReadiness::Ready);
}

#[test]
fn constructed_store_path_import_skips_only_identical_content() {
    let temp = tempfile::tempdir().unwrap();
    let physical_path = temp.path().join("constructed-provider");
    let state_dir = temp.path().join("state");
    fs::create_dir(&physical_path).unwrap();
    fs::write(physical_path.join("provider.txt"), b"verified-provider").unwrap();
    let logical_path = "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-constructed-provider";

    let first =
        import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();
    let second =
        import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();
    fs::write(physical_path.join("provider.txt"), b"substituted-provider").unwrap();
    let changed =
        import_constructed_store_path_source(logical_path, &physical_path, &state_dir, "/mantle/store").unwrap();

    assert_eq!(first.imported_count, 1);
    assert_eq!(first.skipped_present_count, 0);
    assert_eq!(second.imported_count, 0);
    assert_eq!(second.skipped_present_count, 1);
    assert_eq!(changed.imported_count, 1);
    assert_eq!(changed.skipped_present_count, 0);
    assert_ne!(first.records[0].content_blake3, changed.records[0].content_blake3);
}

#[test]
fn source_bundle_verify_reports_missing_state() {
    let temp = tempfile::tempdir().unwrap();
    write_fixture(temp.path());
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: temp.path().to_path_buf(),
        adapter: None,
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
    let verify = verify_source_bundle_state(&manifest, &temp.path().join("missing-state")).unwrap();
    assert_eq!(verify.ready_class, SourceReadiness::Missing);
    assert_eq!(verify.missing_records, vec!["fixture".to_string()]);
}

#[test]
fn pinned_virtual_store_path_is_not_offline_ready() {
    let temp = tempfile::tempdir().unwrap();
    let logical = format!("/mantle/store/{}-fixture", "0".repeat(32));
    let root = root_derivation(vec![crunch_glue::Input::Source(logical.clone())]);
    let roots = [("default".to_string(), root)];
    let planned =
        assemble_source_bundle(collect_build_source_records(&roots, "/mantle/store").unwrap(), "/mantle/store")
            .unwrap();
    import_source_bundle(&planned, temp.path(), true).unwrap();

    let report = offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", None).unwrap();
    assert_eq!(report.ready_class, SourceReadiness::Missing);
    assert_eq!(report.missing_records, vec![planned.records[0].identity.clone()]);
}

#[test]
fn forged_store_root_attestation_requires_physical_signer() {
    let temp = tempfile::tempdir().unwrap();
    let logical = format!("/mantle/store/{}-fixture", "0".repeat(32));
    let mut record = store_path_source_record(StorePathSourceRequest {
        source_path: &logical,
        store_prefix: "/mantle/store",
    })
    .unwrap();
    let attestation = StorePathAttestation {
        logical_store_path: logical.clone(),
        nar_sha256: "a".repeat(NAR_SHA256_HEX_BYTES),
        nar_size: 1,
        signed_fingerprint_blake3: "b".repeat(BLAKE3_HEX_BYTES),
    };
    record.content_blake3 = digest_attested_store_path_record(&record.kind, &record.metadata, &attestation).unwrap();
    record.store_path_attestation = Some(attestation);
    let signed_manifest = assemble_source_bundle(vec![record.clone()], "/mantle/store").unwrap();
    import_source_bundle(&signed_manifest, temp.path(), true).unwrap();
    let roots = [("default".to_string(), root_derivation(vec![crunch_glue::Input::Source(logical)]))];
    let without_keys = offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", None).unwrap();
    assert_eq!(without_keys.ready_class, SourceReadiness::Untrusted);
    assert_eq!(without_keys.untrusted_records, vec![record.identity.clone()]);

    let output_dir = temp.path().join("store");
    fs::create_dir(&output_dir).unwrap();
    let trust = SourceStoreTrust {
        output_dir: &output_dir,
        backend: crunch_store::StoreBackend::Snix,
        trusted_keys: &[],
    };
    let with_no_signer = offline_preflight_for_derivations(&roots, temp.path(), "/mantle/store", Some(&trust)).unwrap();
    assert_eq!(with_no_signer.ready_class, SourceReadiness::Untrusted);

    let mut wrong_path = record.clone();
    wrong_path.store_path_attestation.as_mut().unwrap().logical_store_path =
        format!("/mantle/store/{}-other", "0".repeat(32));
    wrong_path.content_blake3 = digest_attested_store_path_record(
        &wrong_path.kind,
        &wrong_path.metadata,
        wrong_path.store_path_attestation.as_ref().unwrap(),
    )
    .unwrap();
    assert!(validate_source_record(&wrong_path, ManifestPayloadValidation::VerifyPayloads).is_err());
}

#[test]
fn source_offline_preflight_accepts_pinned_imported_file_payload() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&exported, &state_dir, true).unwrap();

    let report = offline_preflight_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Ready);
    assert_eq!(report.record_count, 1);
    assert!(report.manifest_blake3.is_some());
    assert!(report.missing_records.is_empty());
    assert!(report.network_required_records.is_empty());
    assert!(report.unpinned_records.is_empty());
    assert!(report.next_actions.is_empty());
}

#[test]
fn source_offline_preflight_reports_missing_local_source_state() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

    let report = offline_preflight_for_derivations(
        &[("default".to_string(), root)],
        &temp.path().join("missing-state"),
        "/mantle/store",
        None,
    )
    .unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Missing);
    assert_eq!(report.missing_records.len(), 1);
    assert!(report.network_required_records.is_empty());
    assert_eq!(report.next_actions.len(), 1);
    assert_eq!(report.next_actions[0].blocker_class, "missing-source-state");
    assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_EXPORT_IMPORT_PIN);
}

#[test]
fn source_offline_preflight_reports_remote_network_requirement() {
    let temp = tempfile::tempdir().unwrap();
    let fetcher = fixed_fetcher("remote-src", "https://example.invalid/source.tar.gz");
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);

    let report = offline_preflight_for_derivations(
        &[("default".to_string(), root)],
        &temp.path().join("state"),
        "/mantle/store",
        None,
    )
    .unwrap();

    assert_eq!(report.ready_class, SourceReadiness::NetworkRequired);
    assert_eq!(report.network_required_records.len(), 1);
    assert!(report.missing_records.is_empty());
    assert_eq!(report.next_actions.len(), 1);
    assert_eq!(report.next_actions[0].blocker_class, "network-required-source");
    assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_DECLARE_SOURCE);
}

#[test]
fn source_offline_preflight_rejects_unpinned_imported_source() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&exported, &state_dir, false).unwrap();

    let report = offline_preflight_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Unpinned);
    assert_eq!(report.unpinned_records.len(), 1);
    assert_eq!(report.next_actions.len(), 1);
    assert_eq!(report.next_actions[0].blocker_class, "unpinned-source-state");
    assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_PIN_IMPORTED);
}

#[test]
fn connected_export_fetches_and_fixed_output_validates_missing_file_payload() {
    const PAYLOAD: &[u8] = b"connected source payload";
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, PAYLOAD).unwrap();
    let fetcher = fixed_fetcher_with_flat_blake3("connected-src", &file_url(&payload), PAYLOAD);
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root)];

    let manifest = export_source_bundle_from_derivations_with_connected_fetch(
        &roots,
        &[],
        "/mantle/store",
        &temp.path().join("empty-state"),
    )
    .unwrap();

    assert_eq!(manifest.records.len(), 1);
    assert_eq!(manifest.records[0].files.len(), 1);
    assert_eq!(manifest.records[0].payload_bytes, u64::try_from(PAYLOAD.len()).unwrap());
    assert!(manifest.records[0].files[0].content_hex.is_some());
}

#[test]
fn connected_export_rejects_fixed_output_hash_mismatch() {
    const PAYLOAD: &[u8] = b"connected source payload";
    const WRONG_PAYLOAD: &[u8] = b"wrong source payload";
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, PAYLOAD).unwrap();
    let fetcher = fixed_fetcher_with_flat_blake3("connected-src", &file_url(&payload), WRONG_PAYLOAD);
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root)];

    let error = export_source_bundle_from_derivations_with_connected_fetch(
        &roots,
        &[],
        "/mantle/store",
        &temp.path().join("empty-state"),
    )
    .unwrap_err();

    let diagnostic = error.to_string();
    assert!(diagnostic.contains("hash mismatch"), "unexpected diagnostic: {diagnostic}");
    assert!(diagnostic.contains("validating captured source record"), "unexpected diagnostic: {diagnostic}");
}

#[test]
fn cached_https_archive_keeps_its_upstream_identity_and_rejects_hash_drift() {
    use base64::Engine as _;
    use sha2::Digest as _;

    const URL: &str = "https://example.invalid/pinned-android-tool.zip";
    const PAYLOAD: &[u8] = b"small pinned tool archive";
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("tool.zip");
    fs::write(&archive, PAYLOAD).unwrap();
    let mut fetcher = fixed_fetcher("pinned-android-tool", URL);
    fetcher.fixed_output.as_mut().unwrap().hash =
        format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(PAYLOAD)));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root)];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let captured = materialize_cached_fetch_record(&planned.records[0], &archive).unwrap();
    assert_eq!(captured.metadata[RECORD_METADATA_URL_KEY], URL);
    let manifest = assemble_source_bundle(vec![captured], "/mantle/store").unwrap();
    let state = temp.path().join("source-state");
    import_source_bundle(&manifest, &state, true).unwrap();
    let ready = offline_preflight_for_derivations(&roots, &state, "/mantle/store", None).unwrap();
    assert_eq!(ready.ready_class, SourceReadiness::Ready);

    fs::write(&archive, b"drifted archive").unwrap();
    let error = materialize_cached_fetch_record(&planned.records[0], &archive).unwrap_err();
    assert!(error.to_string().contains("hash mismatch"), "{error}");
}

// r[verify source_transports.source_bundle_realizes_fetcher_inputs]
#[test]
fn source_fetch_override_plan_materializes_pinned_file_fetcher_payload() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&exported, &state_dir, true).unwrap();

    let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.overrides.len(), 1);
    assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::File);
    assert_eq!(plan.overrides[0].url, file_url(&payload));
    assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), b"payload");
    assert!(plan.overrides[0].source_state_blake3.len() == BLAKE3_HEX_BYTES);
}

#[tokio::test]
async fn source_fetch_override_plan_routes_synthetic_file_and_blocks_tool_on_drift() {
    use base64::Engine as _;
    use sha2::Digest as _;
    use snix_build::buildservice::BuildService as _;

    if !(Path::new("/nix/store").exists()
        && std::process::Command::new("bwrap")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success()))
    {
        eprintln!("skipping: /nix/store and bwrap are required");
        return;
    }

    const URL: &str = "https://example.invalid/android-synthetic-tool.tar.gz";
    const BYTES: &[u8] = b"small deterministic synthetic tool archive\n";
    const DRIFTED: &[u8] = b"changed synthetic tool archive\n";
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("synthetic-tool.tar.gz");
    fs::write(&payload, BYTES).unwrap();
    let pinned_sri =
        format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(BYTES)));
    let mut fetcher = fixed_fetcher("synthetic-android-tool-source", URL);
    fetcher.fixed_output.as_mut().unwrap().hash = pinned_sri.clone();
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root)];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/nix/store").unwrap();
    assert_eq!(planned.records.len(), 1);
    assert_eq!(planned.records[0].metadata[RECORD_METADATA_URL_KEY], URL);
    let record = materialized_record_from_payload(&planned.records[0], &payload, false);
    let manifest = assemble_source_bundle(vec![record], "/nix/store").unwrap();
    let state = temp.path().join("source-state");
    import_source_bundle(&manifest, &state, true).unwrap();
    let plan = source_fetch_override_plan_for_derivations(&roots, &state, "/nix/store", None).unwrap();
    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.overrides.len(), 1);
    assert_eq!(plan.overrides[0].url, URL);
    assert_eq!(plan.overrides[0].kind, crunch_build::FetchSourceOverrideKind::File);
    assert_eq!(fs::read(&plan.overrides[0].payload_path).unwrap(), BYTES);

    let store = crunch_store::StoreHandle::open(crunch_store::StoreConfig::new(
        crunch_store::StoreBackend::Snix,
        temp.path().join("fetch-state"),
        temp.path().join("fetch-store"),
        "/nix/store".to_string(),
    ))
    .await
    .unwrap();
    let service = crunch_build::FetchBuildService::new(store.into_pipeline_store_parts().build_service_store)
        .with_source_overrides(plan.overrides.clone())
        .with_source_policy(crunch_build::FetchSourcePolicy::RequireOverride);
    let request = |url: &str| snix_build::buildservice::BuildRequest {
        command_args: vec!["builtin:fetchurl".to_string()],
        outputs: vec![PathBuf::from("nix/store/synthetic-android-source")],
        environment_vars: vec![snix_build::buildservice::EnvVar {
            key: "url".to_string(),
            value: url.to_string().into(),
        }],
        ..snix_build::buildservice::BuildRequest::default()
    };
    let fetched = service.do_build(request(URL)).await.unwrap();
    match &fetched.outputs[0].node {
        snix_castore::Node::File { digest, size, .. } => {
            assert_eq!(*digest, blake3::hash(BYTES).into());
            assert_eq!(*size, BYTES.len() as u64);
        }
        other => panic!("pinned synthetic archive must replay as a flat file: {other:?}"),
    }
    let unmatched_url = file_url(&payload);
    let unmatched = service.do_build(request(&unmatched_url)).await.unwrap_err();
    assert!(unmatched.to_string().contains("offline source policy rejected unmatched builtin fetch"));
    assert!(unmatched.to_string().contains(&unmatched_url));

    // Corrupt only the plan's scratch payload after import, never the pinned
    // source declaration or its original local fixture.
    fs::write(&plan.overrides[0].payload_path, DRIFTED).unwrap();
    let root_file = temp.path().join("synthetic-consumer.ncl");
    fs::write(
        &root_file,
        format!(
            r#"let fetch = import "fetch.ncl" in
let Derivation = import "derivation.ncl" in
({{name = "synthetic-android-tool-consumer",
   builder = "/bin/sh",
   args = ["-c", "printf TOOL_RAN > $out"],
   inputs = [fetch.fetchurl {{url = "{URL}", hash = "{pinned_sri}", name = "synthetic-android-tool-source"}}]}} | Derivation)"#
        ),
    )
    .unwrap();
    let output = tempfile::tempdir().unwrap();
    let build_state = tempfile::tempdir().unwrap();
    let keypair = crunch_build::load_keypair(
        "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==",
    )
    .unwrap();
    let trusted_keys = crunch_build::build_trusted_keys(&keypair, None);
    let config = crunch_pipeline::BuildConfig {
        file: root_file,
        import_paths: vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("lib").into_os_string()],
        output_dir: output.path().to_path_buf(),
        state_dir: build_state.path().to_path_buf(),
        backend: crunch_store::StoreBackend::Snix,
        base_state_dirs: Vec::new(),
        source_admission: None,
        store_dir: "/nix/store".to_string(),
        verbose: false,
        max_jobs: 2,
        scheduling_policy: crunch_pipeline::SchedulingPolicy::default(),
        substituter_urls: Vec::new(),
        hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
        build_cores: 1,
        keypair,
        trusted_keys,
        trust_unsigned: false,
        root_retention_source: None,
        root_registration: None,
        source_fetch_overrides: plan.overrides.clone(),
        remote_enabled: false,
        compile_driver_runtime: None,
        rust_wait_runtime: None,
        interchange_dir: None,
        pool_executor_factory: None,
    };
    let drifted = crunch_pipeline::build(&config).await.unwrap();
    assert!(drifted.outcomes.is_empty(), "changed source-plan bytes must not execute a dependent tool");
    let mismatch = drifted
        .failed
        .iter()
        .find_map(|failure| {
            assert_eq!(failure.error_class, crunch_build::BuildFailureClass::FixedOutputHashMismatch);
            failure.fod_mismatch.as_ref()
        })
        .unwrap_or_else(|| panic!("missing fixed-output drift reason: {:?}", drifted.failed));
    let observed_sri =
        format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(DRIFTED)));
    assert_eq!(mismatch.name, "synthetic-android-tool-source");
    assert_eq!(mismatch.expected_sri, pinned_sri);
    assert_eq!(mismatch.actual_sri, observed_sri);
    assert!(fs::read_dir(output.path()).unwrap().next().is_none(), "tool output marker must remain absent");
}

#[test]
fn source_fetch_override_plan_deduplicates_identical_url_kind_payloads() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let payload_url = file_url(&payload);
    let first = fixed_fetcher("first-src", &payload_url);
    let second = fixed_fetcher("second-src", &payload_url);
    let root = root_derivation(vec![
        crunch_glue::Input::Derivation(Box::new(first)),
        crunch_glue::Input::Derivation(Box::new(second)),
    ]);
    let roots = [("default".to_string(), root.clone())];
    let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&exported, &state_dir, true).unwrap();

    let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

    assert_eq!(plan.overrides.len(), 1);
    assert_eq!(plan.overrides[0].url, payload_url);
}

#[test]
fn source_fetch_override_mapping_rejects_conflicting_payloads() {
    let url = "https://example.invalid/source.tar";
    let key: SourceOverrideKey = ("tarball", url.to_string(), None);
    let mut mappings = BTreeMap::new();

    assert!(admit_source_override_mapping(&mut mappings, key.clone(), "digest-a".to_string(), url).unwrap());
    let error = admit_source_override_mapping(&mut mappings, key, "digest-b".to_string(), url).unwrap_err();

    assert!(error.to_string().contains("conflicting source override mapping"));
    assert!(error.to_string().contains(url));
}

#[test]
fn source_fetch_override_plan_rejects_unpinned_imported_fetcher_payload() {
    let temp = tempfile::tempdir().unwrap();
    let payload = temp.path().join("payload.txt");
    fs::write(&payload, b"payload").unwrap();
    let fetcher = fixed_fetcher("file-src", &file_url(&payload));
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(fetcher))]);
    let roots = [("default".to_string(), root.clone())];
    let exported = export_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let state_dir = temp.path().join("state");
    import_source_bundle(&exported, &state_dir, false).unwrap();

    let err = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap_err();

    assert!(err.to_string().contains("offline source preflight is not ready"));
    assert!(err.to_string().contains("Unpinned"));
}

// r[verify source_transports.source_bundle_realizes_fetcher_inputs]
#[test]
fn source_fetch_override_plan_materializes_tarball_and_vcs_payloads() {
    let temp = tempfile::tempdir().unwrap();
    let tar_payload = temp.path().join("tar-payload");
    let tar_archive = temp.path().join("source.tar");
    let vcs_payload = temp.path().join("vcs-payload");
    write_fixture(&tar_payload);
    write_test_tar_archive(&tar_payload, &tar_archive);
    write_fixture(&vcs_payload);
    let mut tarball = fixed_fetcher("tar-src", "https://example.invalid/source.tar");
    tarball.env.insert(FETCH_ENV_UNPACK_KEY.to_string(), "1".to_string());
    let mut vcs = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
    vcs.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    vcs.env
        .insert(FETCH_ENV_REV_KEY.to_string(), "0123456789abcdef0123456789abcdef01234567".to_string());
    let root = root_derivation(vec![
        crunch_glue::Input::Derivation(Box::new(tarball)),
        crunch_glue::Input::Derivation(Box::new(vcs)),
    ]);
    let roots = [("default".to_string(), root.clone())];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let tar_record = planned.records.iter().find(|record| record.kind == SourceRecordKind::FixedUrl).unwrap();
    let vcs_record = planned.records.iter().find(|record| record.kind == SourceRecordKind::VcsSnapshot).unwrap();
    let imported = vec![
        materialized_record_from_payload(tar_record, &tar_archive, false),
        materialized_record_from_payload(vcs_record, &vcs_payload, true),
    ];
    let state_dir = temp.path().join("state");
    let source_state_manifest = assemble_source_bundle(imported, "/mantle/store").unwrap();
    import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

    let plan = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap();

    assert_eq!(plan.report.ready_class, SourceReadiness::Ready);
    assert_eq!(plan.overrides.len(), 2);
    let tar_override = plan
        .overrides
        .iter()
        .find(|source_override| source_override.kind == crunch_build::FetchSourceOverrideKind::Tarball)
        .unwrap();
    let vcs_override = plan
        .overrides
        .iter()
        .find(|source_override| source_override.kind == crunch_build::FetchSourceOverrideKind::Git)
        .unwrap();
    assert!(tar_override.payload_path.join("src/main.txt").exists());
    assert!(vcs_override.payload_path.join("src/main.txt").exists());
    assert_eq!(vcs_override.rev.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
}

#[test]
fn source_fetch_override_plan_rejects_wrong_vcs_revision_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let vcs_payload = temp.path().join("vcs-payload");
    write_fixture(&vcs_payload);
    let expected_revision = "0123456789abcdef0123456789abcdef01234567";
    let wrong_revision = "89abcdef0123456789abcdef0123456789abcdef";
    let mut vcs = fixed_fetcher("repo-src", "https://example.invalid/repo.git");
    vcs.env.insert(FETCH_ENV_TYPE_KEY.to_string(), FETCH_ENV_TYPE_GIT.to_string());
    vcs.env.insert(FETCH_ENV_REV_KEY.to_string(), expected_revision.to_string());
    let root = root_derivation(vec![crunch_glue::Input::Derivation(Box::new(vcs))]);
    let roots = [("default".to_string(), root.clone())];
    let planned = plan_source_bundle_from_derivations(&roots, &[], "/mantle/store").unwrap();
    let mut wrong_record = materialized_record_from_payload(&planned.records[0], &vcs_payload, true);
    wrong_record.metadata.insert(FETCH_ENV_REV_KEY.to_string(), wrong_revision.to_string());
    wrong_record.content_blake3 =
        digest_source_record_content(&wrong_record.kind, &wrong_record.metadata, &wrong_record.files).unwrap();
    let state_dir = temp.path().join("state");
    let source_state_manifest = assemble_source_bundle(vec![wrong_record], "/mantle/store").unwrap();
    import_source_bundle(&source_state_manifest, &state_dir, true).unwrap();

    let err = source_fetch_override_plan_for_derivations(&roots, &state_dir, "/mantle/store", None).unwrap_err();

    assert!(err.to_string().contains("offline source preflight is not ready"));
    assert!(err.to_string().contains("Stale"));
}

#[test]
fn source_offline_preflight_reports_unsupported_adapter() {
    let temp = tempfile::tempdir().unwrap();
    write_fixture(temp.path());
    let spec = SourceSpec {
        kind: SourceRecordKind::PackageMirror,
        identity: "unsupported-adapter".to_string(),
        path: temp.path().to_path_buf(),
        adapter: Some(adapter_with_extra(ADAPTER_EXTRA_UNSUPPORTED_KEY, ADAPTER_EXTRA_TRUE_VALUE)),
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
    let report = offline_preflight_for_manifest(&manifest, &temp.path().join("state"), None).unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Unsupported);
    assert_eq!(report.unsupported_records, vec!["unsupported-adapter".to_string()]);
    assert!(
        report.next_actions.iter().any(|action| action.blocker_class == "unsupported-source-adapter"
            && action.command_hint == SOURCE_NEXT_ACTION_INSPECT_ADAPTER),
        "next actions should include unsupported adapter remediation: {:#?}",
        report.next_actions
    );
}

#[test]
fn refresh_mantle_source_writes_only_changed_record_and_verifies_blake3() {
    let temp = tempfile::tempdir().unwrap();
    let input = source_built_fixed_point_profile_fixture(temp.path());
    let manifest_v1 = plan_bootstrap_source_bundle_profile(&input, "/mantle/store").unwrap();
    let shared_dir = temp.path().join("run").join(SHARED_SOURCE_RECORDS_DIR_NAME);
    let profile_v1 = temp.path().join("run/cohort-1/source-profile.json");
    let profile_v2 = temp.path().join("run/cohort-2/source-profile.json");
    write_referenced_source_bundle(&profile_v1, &shared_dir, &manifest_v1, false).unwrap();

    let original_mantle =
        require_single_profile_record(&manifest_v1, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap().clone();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
    for record in &manifest_v1.records {
        let record_path = shared_dir.join(format!("{}.json", record.content_blake3));
        fs::File::options()
            .write(true)
            .open(&record_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
    }

    let replacement_root = temp.path().join("replacement-mantle-source");
    write_fixture(&replacement_root);
    fs::write(replacement_root.join("src/main.txt"), b"updated mantle source v2").unwrap();
    fs::create_dir_all(profile_v2.parent().unwrap()).unwrap();
    cmd_source(
        crate::SourceAction::Bundle {
            action: crate::SourceBundleAction::RefreshMantleSource {
                from: profile_v1.clone(),
                mantle_source: replacement_root,
                include_bundles: Vec::new(),
                to: profile_v2.clone(),
            },
        },
        SourceCliContext {
            state_dir: temp.path(),
            output_dir: temp.path(),
            backend: crunch_store::StoreBackend::Snix,
            store_prefix: "/mantle/store",
            is_json_output: true,
        },
    )
    .unwrap();

    let hydrated_v2 = read_source_bundle(&profile_v2).unwrap();
    validate_manifest(&hydrated_v2).unwrap();
    assert_ne!(hydrated_v2.manifest_blake3, manifest_v1.manifest_blake3);
    let updated_mantle = require_single_profile_record(&hydrated_v2, BOOTSTRAP_PROFILE_CLASS_MANTLE_SOURCE).unwrap();
    assert_ne!(updated_mantle.content_blake3, original_mantle.content_blake3);

    for record in manifest_v1.records.iter().filter(|r| r.identity != original_mantle.identity) {
        let unchanged_path = shared_dir.join(format!("{}.json", record.content_blake3));
        assert_eq!(fs::metadata(unchanged_path).unwrap().modified().unwrap(), old);
    }
    let changed_path = shared_dir.join(format!("{}.json", updated_mantle.content_blake3));
    assert_ne!(fs::metadata(changed_path).unwrap().modified().unwrap(), old);

    let raw_v2: serde_json::Value = serde_json::from_slice(&fs::read(&profile_v2).unwrap()).unwrap();
    assert_eq!(raw_v2["format"], SOURCE_BUNDLE_REF_FORMAT);
}

#[test]
fn shared_tree_materialization_hard_links_and_corrupted_shared_record_fails_closed() {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let fixture_path = temp.path().join("shared-tree-payload.txt");
    fs::write(&fixture_path, b"shared-tree-fixture-bytes").unwrap();
    let manifest = plan_source_bundle(
        &[SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "shared-tree-test".to_string(),
            path: fixture_path,
            adapter: None,
        }],
        "/mantle/store",
    )
    .unwrap();
    let record = &manifest.records[0];
    let shared_dir = temp.path().join(SHARED_SOURCE_RECORDS_DIR_NAME);
    let root_a = temp.path().join("cohort-a/inputs/alpha");
    let root_b = temp.path().join("cohort-b/inputs/alpha");

    let stats_a = materialize_source_record_payload_shared(record, &root_a, Some(&shared_dir)).unwrap();
    assert_eq!(stats_a.bytes_written, record.payload_bytes);
    assert_eq!(stats_a.bytes_shared, 0);

    let stats_b = materialize_source_record_payload_shared(record, &root_b, Some(&shared_dir)).unwrap();
    assert_eq!(stats_b.bytes_written, 0);
    assert_eq!(stats_b.bytes_shared, record.payload_bytes);

    let rel_file = &record.files[0].path;
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(root_a.join(rel_file)).unwrap().ino(),
        fs::metadata(root_b.join(rel_file)).unwrap().ino()
    );

    let cached_file = shared_dir.join(SHARED_TREES_DIR_NAME).join(&record.content_blake3).join(rel_file);
    fs::write(&cached_file, b"tampered-bytes").unwrap();
    let root_c = temp.path().join("cohort-c/inputs/alpha");
    let err = materialize_source_record_payload_shared(record, &root_c, Some(&shared_dir)).unwrap_err();
    assert!(
        err.to_string().contains("failed integrity verification") || err.to_string().contains("differs"),
        "{err}"
    );

    let bundle_path = temp.path().join("ref-bundle.json");
    write_referenced_source_bundle(&bundle_path, &shared_dir, &manifest, false).unwrap();
    let shared_record_file = shared_dir.join(format!("{}.json", record.content_blake3));
    fs::write(&shared_record_file, b"{corrupt").unwrap();
    assert!(read_source_bundle(&bundle_path).is_err());
}

#[test]
fn shared_import_hard_links_records_and_writes_compact_ref_pin() {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::tempdir().unwrap();
    let fixture_path = temp.path().join("shared-import-payload.txt");
    fs::write(&fixture_path, b"shared-import-fixture-bytes").unwrap();
    let manifest = plan_source_bundle(
        &[SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: "shared-import-test".to_string(),
            path: fixture_path,
            adapter: None,
        }],
        "/mantle/store",
    )
    .unwrap();
    let shared_dir = temp.path().join(SHARED_SOURCE_RECORDS_DIR_NAME);
    write_referenced_source_bundle(&temp.path().join("ref.json"), &shared_dir, &manifest, false).unwrap();

    let state_dir = temp.path().join("native-state");
    let (report, stats) = import_source_bundle_shared(&manifest, &state_dir, true, Some(&shared_dir)).unwrap();
    assert_eq!(report.imported_count, 1);
    assert!(stats.bytes_shared > 0);

    let record_name = format!("{}.json", manifest.records[0].content_blake3);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(shared_dir.join(&record_name)).unwrap().ino(),
        fs::metadata(source_records_dir(&state_dir).join(&record_name)).unwrap().ino()
    );

    let pin_path = source_pins_dir(&state_dir).join(format!("{}.json", manifest.manifest_blake3));
    let raw_pin: serde_json::Value = serde_json::from_slice(&fs::read(&pin_path).unwrap()).unwrap();
    assert_eq!(raw_pin["format"], SOURCE_BUNDLE_REF_FORMAT);
    let pinned = read_pinned_source_records(&state_dir).unwrap();
    assert!(pinned.iter().any(|record| record.content_blake3 == manifest.records[0].content_blake3));
}

#[test]
fn source_offline_preflight_reports_untrusted_adapter() {
    let temp = tempfile::tempdir().unwrap();
    write_fixture(temp.path());
    let spec = SourceSpec {
        kind: SourceRecordKind::PackageMirror,
        identity: "untrusted-adapter".to_string(),
        path: temp.path().to_path_buf(),
        adapter: Some(adapter_with_extra(ADAPTER_EXTRA_TRUSTED_PROVENANCE_KEY, "false")),
    };
    let manifest = plan_source_bundle(&[spec], "/mantle/store").unwrap();
    import_source_bundle(&manifest, &temp.path().join("state"), true).unwrap();
    let report = offline_preflight_for_manifest(&manifest, &temp.path().join("state"), None).unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Untrusted);
    assert_eq!(report.untrusted_records, vec!["untrusted-adapter".to_string()]);
    assert_eq!(report.next_actions.len(), 1);
    assert_eq!(report.next_actions[0].blocker_class, "untrusted-source-adapter");
    assert_eq!(report.next_actions[0].command_hint, SOURCE_NEXT_ACTION_TRUST_PROVENANCE);
}

#[test]
fn source_offline_preflight_allows_roots_without_source_requirements() {
    let temp = tempfile::tempdir().unwrap();
    let root = root_derivation(Vec::new());

    let report = offline_preflight_for_derivations(
        &[("default".to_string(), root)],
        &temp.path().join("state"),
        "/mantle/store",
        None,
    )
    .unwrap();

    assert_eq!(report.ready_class, SourceReadiness::Ready);
    assert_eq!(report.record_count, 0);
    assert!(report.manifest_blake3.is_none());
    assert!(report.next_actions.is_empty());
}

#[test]
fn source_bundle_walks_lazy_derivation_files_without_recursive_expansion() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root.ncl");
    let source = temp.path().join("source.ncl");
    fs::write(&root, r#"{ name = "root", builder = "/bin/sh", inputs = [{ derivation_file = "source.ncl" }] }"#)
        .unwrap();
    fs::write(
        &source,
        r#"{
          name = "fixture-source",
          builder = "builtin:fetchurl",
          env = { url = "https://example.invalid/source.tar" },
          fixed_output = {
            hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            algo = "sha256",
            mode = "flat",
          },
        }"#,
    )
    .unwrap();

    let records = collect_build_source_records_from_files(&[root], &[], "/mantle/store").unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].metadata.get(RECORD_METADATA_NAME_KEY).map(String::as_str), Some("fixture-source"));
    assert_eq!(
        records[0].metadata.get(RECORD_METADATA_URL_KEY).map(String::as_str),
        Some("https://example.invalid/source.tar")
    );
}

#[test]
fn source_bundle_rejects_lazy_derivation_file_cycles() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first.ncl");
    let second = temp.path().join("second.ncl");
    fs::write(&first, r#"{ name = "first", builder = "/bin/sh", inputs = [{ derivation_file = "second.ncl" }] }"#)
        .unwrap();
    fs::write(&second, r#"{ name = "second", builder = "/bin/sh", inputs = [{ derivation_file = "first.ncl" }] }"#)
        .unwrap();

    let error = collect_build_source_records_from_files(&[first], &[], "/mantle/store").unwrap_err();

    assert!(error.to_string().contains("derivation-file cycle detected"));
    assert!(!error.to_string().contains("resolved derivation"));
}

#[test]
#[cfg(unix)]
fn source_bundle_rejects_unsafe_symlink() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    symlink("../escape", temp.path().join("bad-link")).unwrap();
    let spec = SourceSpec {
        kind: SourceRecordKind::LocalPath,
        identity: "fixture".to_string(),
        path: temp.path().to_path_buf(),
        adapter: None,
    };
    let err = plan_source_bundle(&[spec], "/mantle/store").unwrap_err();
    assert!(err.to_string().contains("unsafe source symlink"));
}

#[test]
fn source_bundle_rejects_file_below_symlink_record() {
    let content = b"payload";
    let regular = SourceFileEntry {
        path: "link/payload.txt".to_string(),
        file_type: SourceFileType::Regular,
        executable: false,
        size: u64::try_from(content.len()).unwrap(),
        content_hex: Some(HEXLOWER.encode(content)),
        symlink_target: None,
        chunk_index: None,
        chunk_count: None,
        blake3: Blake3Hex::from_bytes(blake3::hash(content).as_bytes()),
    };
    let symlink = SourceFileEntry {
        path: "link".to_string(),
        file_type: SourceFileType::Symlink,
        executable: false,
        size: SYMLINK_PAYLOAD_BYTES,
        content_hex: None,
        symlink_target: Some("safe-target".to_string()),
        chunk_index: None,
        chunk_count: None,
        blake3: Blake3Hex::from_bytes(blake3::hash(b"symlink\0link\0safe-target").as_bytes()),
    };
    let files = vec![symlink, regular];
    let content_blake3 = digest_source_record_content(&SourceRecordKind::LocalPath, &BTreeMap::new(), &files).unwrap();
    let record = SourceRecord {
        kind: SourceRecordKind::LocalPath,
        identity: "symlink-descendant".to_string(),
        store_prefix: None,
        adapter: None,
        metadata: BTreeMap::new(),
        payload_bytes: u64::try_from(content.len()).unwrap(),
        content_blake3,
        files,
        store_path_attestation: None,
    };

    let err = validate_source_record(&record, ManifestPayloadValidation::VerifyPayloads).unwrap_err();
    assert!(err.to_string().contains("below symlink"));
}

mod readback_tests {

    use super::*;

    /// Plan a one-record manifest over a temporary payload.
    fn manifest_for(temp: &tempfile::TempDir, identity: &str) -> SourceBundleManifest {
        let payload = temp.path().join(format!("payload-{identity}.txt"));
        fs::write(&payload, b"payload").unwrap();
        let spec = SourceSpec {
            kind: SourceRecordKind::LocalPath,
            identity: identity.to_string(),
            path: payload,
            adapter: None,
        };
        plan_source_bundle(&[spec], "/mantle/store").unwrap()
    }

    #[test]
    fn a_bundle_that_reads_back_as_written_is_completed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bundle.json");
        let manifest = manifest_for(&temp, "alpha");
        write_source_bundle(&path, &manifest).unwrap();
        assert_eq!(observed_source_bundle_bytes(&path, &manifest).unwrap(), fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn a_missing_bundle_is_rejected_before_reporting() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let missing = temp.path().join("absent.json");
        let error = observed_source_bundle_bytes(&missing, &manifest).expect_err("a missing bundle must fail");
        assert!(error.to_string().contains("did not read back"), "{error}");
    }

    #[test]
    fn a_bundle_that_reads_back_as_a_different_manifest_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bundle.json");
        let written = manifest_for(&temp, "alpha");
        let other = manifest_for(&temp, "beta");
        write_source_bundle(&path, &written).unwrap();
        assert!(observed_source_bundle_bytes(&path, &other).is_err());
        assert!(observed_source_bundle_bytes(&path, &written).is_ok());
    }
    #[test]
    fn imported_state_readback_detects_missing_artifacts_after_replay() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "replay");
        let state_dir = temp.path().join("state");
        let first = import_source_bundle(&manifest, &state_dir, true).unwrap();
        let replay = import_source_bundle(&manifest, &state_dir, true).unwrap();
        assert_eq!(first.imported_count, 1);
        assert_eq!(replay.skipped_present_count, 1);
        assert_eq!(observed_imported_source_state(&manifest, &state_dir, true).unwrap(), 1);
        let record_path = source_records_dir(&state_dir).join(format!("{}.json", manifest.records[0].content_blake3));
        fs::remove_file(record_path).unwrap();
        assert!(observed_imported_source_state(&manifest, &state_dir, true).is_err());
    }

    #[test]
    fn late_record_conflict_preserves_records_pins_and_readiness() {
        let temp = tempfile::tempdir().unwrap();
        let first_path = temp.path().join("alpha.txt");
        let last_path = temp.path().join("zeta.txt");
        fs::write(&first_path, b"first-payload").unwrap();
        fs::write(&last_path, b"last-payload").unwrap();
        let manifest = plan_source_bundle(
            &[
                SourceSpec {
                    kind: SourceRecordKind::LocalPath,
                    identity: "alpha".to_string(),
                    path: first_path,
                    adapter: None,
                },
                SourceSpec {
                    kind: SourceRecordKind::LocalPath,
                    identity: "zeta".to_string(),
                    path: last_path,
                    adapter: None,
                },
            ],
            "/mantle/store",
        )
        .unwrap();
        let state = temp.path().join("state");
        let records = source_records_dir(&state);
        fs::create_dir_all(&records).unwrap();
        let mut conflicting = manifest.records[1].clone();
        conflicting.identity = "old-authority".to_string();
        let target = records.join(format!("{}.json", conflicting.content_blake3));
        fs::write(&target, serde_json::to_vec(&conflicting).unwrap()).unwrap();
        let bytes_before = fs::read(&target).unwrap();
        let readiness_before = verify_source_bundle_state(&manifest, &state).unwrap();
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert_eq!(fs::read(&target).unwrap(), bytes_before);
        assert_eq!(verify_source_bundle_state(&manifest, &state).unwrap(), readiness_before);
        assert!(!records.join(format!("{}.json", manifest.records[0].content_blake3)).exists());
        assert!(!source_pins_dir(&state).exists());
        assert_eq!(fs::read_dir(records).unwrap().count(), 1);
    }

    #[test]
    fn pin_conflict_is_rejected_before_record_publication() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let state = temp.path().join("state");
        let pins = source_pins_dir(&state);
        fs::create_dir_all(&pins).unwrap();
        let target = pins.join(format!("{}.json", manifest.manifest_blake3));
        fs::write(&target, b"unrelated durable authority").unwrap();
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert_eq!(fs::read(target).unwrap(), b"unrelated durable authority");
        assert!(!source_records_dir(&state).exists());
    }

    #[test]
    fn record_publication_never_replaces_an_existing_identity() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let target = temp.path().join("record.json");
        fs::write(&target, b"existing authority").unwrap();
        assert!(write_record_atomically(&target, &manifest.records[0]).is_err());
        assert_eq!(fs::read(target).unwrap(), b"existing authority");
    }

    #[test]
    fn identical_import_preserves_record_and_pin_modification_times() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = manifest_for(&temp, "alpha");
        let state = temp.path().join("state");
        import_source_bundle(&manifest, &state, true).unwrap();
        let record = source_records_dir(&state).join(format!("{}.json", manifest.records[0].content_blake3));
        let pin = source_pins_dir(&state).join(format!("{}.json", manifest.manifest_blake3));
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for path in [&record, &pin] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
        let result = import_source_bundle(&manifest, &state, true).unwrap();
        assert_eq!(result.imported_count, 0);
        assert_eq!(result.skipped_present_count, 1);
        assert_eq!(fs::metadata(record).unwrap().modified().unwrap(), old);
        assert_eq!(fs::metadata(pin).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn conflicting_storage_identities_within_one_bundle_are_write_free() {
        let temp = tempfile::tempdir().unwrap();
        let mut records = manifest_for(&temp, "alpha").records;
        let mut alias = records[0].clone();
        alias.identity = "zeta".to_string();
        records.push(alias);
        let manifest = assemble_source_bundle(records, "/mantle/store").unwrap();
        let state = temp.path().join("state");
        assert!(import_source_bundle(&manifest, &state, true).is_err());
        assert!(!state.exists());
    }
}

mod import_accounting_tests {
    use super::*;

    /// Build one import report with the given counts and declared records.
    fn report(imported_count: u32, skipped_present_count: u32, declared: usize) -> SourceBundleImportReport {
        let records = (0..declared)
            .map(|index| SourceRecordSummary {
                kind: SourceRecordKind::LocalPath,
                identity: format!("record-{index}"),
                payload_bytes: 0,
                content_blake3: "0".repeat(64),
                file_count: 0,
            })
            .collect();
        SourceBundleImportReport {
            imported_count,
            skipped_present_count,
            pinned: false,
            manifest_blake3: "0".repeat(64),
            records,
            non_claim: SOURCE_BUNDLE_NON_CLAIM,
        }
    }

    #[test]
    fn an_import_that_accounts_for_every_record_is_completed() {
        assert_eq!(validated_import_accounting(&report(2, 1, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(3, 0, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(0, 3, 3)).unwrap(), 3);
        assert_eq!(validated_import_accounting(&report(0, 0, 0)).unwrap(), 0);
    }

    #[test]
    fn an_import_that_leaves_a_record_unaccounted_is_rejected() {
        let error = validated_import_accounting(&report(1, 1, 3)).expect_err("2 of 3 must fail closed");
        assert!(error.to_string().contains("accounted for 2 of 3"), "{error}");
    }

    #[test]
    fn an_import_that_counts_more_records_than_declared_is_rejected() {
        assert!(validated_import_accounting(&report(2, 2, 3)).is_err());
        assert!(validated_import_accounting(&report(1, 0, 0)).is_err());
    }
}
