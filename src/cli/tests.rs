#![forbid(unsafe_code)]

use std::fs;

use super::*;

#[test]
fn failure_observability_records_bounded_rejections_when_log_shell_is_unavailable() {
    const TEST_FENCE_GENERATION: u64 = 1;
    let temp = tempfile::tempdir().unwrap();
    let mut coordinator = remote_build::RemoteCoordinatorState::default();
    let attempt = remote_build::RemoteProductionAttemptBinding {
        job_id: crunch_remote_core::attempt::RemoteJobId::new("failure-observability-job").unwrap(),
        attempt_id: crunch_remote_core::attempt::RemoteAttemptId::new("failure-observability-attempt").unwrap(),
        fence_generation: crunch_remote_core::attempt::RemoteFenceGeneration::new(TEST_FENCE_GENERATION).unwrap(),
    };
    let export_config = remote_telemetry_export::RemoteTelemetryExportConfig::default();
    let telemetry_policy = crunch_build::distributed::RemoteTelemetryPolicy::default();
    let mut telemetry = crunch_build::distributed::RemoteTelemetryBuffer::default();

    let outcomes = [
        remote_build::RemoteProductionTelemetryFact::ExecutionFailed,
        remote_build::RemoteProductionTelemetryFact::OutputRejected,
    ]
    .into_iter()
    .map(|fact| {
        record_remote_failure_observability(RemoteFailureObservabilityInput {
            export_config: &export_config,
            telemetry_policy,
            state_dir: temp.path(),
            coordinator: &mut coordinator,
            attempt: &attempt,
            telemetry: &mut telemetry,
            fact,
            debug_context: None,
        })
    })
    .collect::<Vec<_>>();

    assert_eq!(telemetry.events.len(), 2);
    assert_eq!(telemetry.events[0].reason, crunch_build::distributed::RemoteTelemetryReasonClass::ExecutionFailed);
    assert_eq!(telemetry.events[1].reason, crunch_build::distributed::RemoteTelemetryReasonClass::OutputRejected);
    assert!(outcomes.iter().all(|outcome| outcome.immutable_log.is_err()));
    assert_eq!(outcomes[0].exporters.events_received, 1);
    assert_eq!(outcomes[1].exporters.events_received, 2);
    assert!(coordinator.jobs.is_empty());
    assert_eq!(
        remote_protocol_failure_fact("remote-production-input-transfer-interrupted-after-checkpoint"),
        remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    );
    assert_eq!(
        remote_protocol_failure_fact("remote-production-transfer-interrupted-after-checkpoint"),
        remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    );
    assert_eq!(
        remote_protocol_failure_fact("remote-protocol-frame-invalid"),
        remote_build::RemoteProductionTelemetryFact::ExecutionFailed
    );
    assert_eq!(
        remote_protocol_failure_fact(
            crunch_remote_core::attempt::RemoteAttemptReasonCode::StaleReportRejected.as_str()
        ),
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
    );
}

const TEST_REMOTE_TRANSFERRED_BYTES: u64 = 11;
const TEST_REMOTE_REUSED_BYTES: u64 = 0;
const TEST_REMOTE_STATUS_CONCURRENCY: u32 = 2;
const TEST_REMOTE_STATUS_CONCURRENCY_TEXT: &str = "2";
const TEST_REMOTE_TICKET_FD: i32 = 9;
const TEST_REMOTE_TICKET_FD_TEXT: &str = "9";
fn parse_args_with_cli_test_stack(args: Vec<&'static str>) -> Result<Args, clap::Error> {
    crate::command_input::test_support::parse_args_on_cli_test_stack(args)
}

fn args_with_store_prefix(store_prefix: &str, nix_compat: bool) -> Args {
    Args {
        verbose: false,
        log_level: None,
        json: false,
        store: PathBuf::from("/nix/store"),
        store_prefix: store_prefix.to_string(),
        nix_compat,
        state_dir: None,
        remote_binding_config: None,
        store_backend: crunch_store::StoreBackend::Snix,
        base_stores: Vec::new(),
        command: Command::Doctor {
            profile: DoctorProfile::Build,
            readiness_socket: None,
            repair: false,
        },
    }
}

fn remote_client_report_fixture() -> remote_build::RemoteClientBuildReport {
    let telemetry = crunch_build::distributed::RemoteTelemetryBuffer::default();
    let trace_context = remote_trace_context::accept_remote_trace_context(false, None, None).1;
    let priority = remote_build::plan_remote_root_priority(&crunch_build::scheduling::SchedulingPolicy::default(), &[
        remote_build::RemoteRootPriorityCandidate {
            input_index: 0,
            root_identity_blake3: blake3::hash(b"root").to_hex().to_string(),
        },
    ])
    .unwrap();
    let observability = remote_build::RemoteAttemptObservabilityReport {
        events: Vec::new(),
        health: remote_build::RemoteAttemptObservabilityHealth {
            telemetry: remote_build::remote_telemetry_buffer_health(&telemetry),
            exporters: remote_telemetry_export::export_remote_telemetry(
                &remote_telemetry_export::RemoteTelemetryExportConfig::default(),
                &[],
            ),
            trace_context,
            immutable_log: remote_build::remote_observability_adapter_health(
                remote_telemetry_export::RemoteTelemetryAdapterStatus::Disabled,
                "remote-observability-log-not-requested",
            ),
            non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
        },
        immutable_log: None,
    };
    remote_build::RemoteClientBuildReport {
        schema: REMOTE_CLIENT_BUILD_REPORT_SCHEMA.to_string(),
        builder: "builder-1".to_string(),
        store_prefix: "/mantle/store".to_string(),
        priority_decisions: vec![priority.evidence],
        imported: vec![remote_build::RemoteClientImportedBuild {
            label: "root".to_string(),
            request_id: "request-1".to_string(),
            imported: remote_build::RemoteOutputImportReport {
                request_id: "request-1".to_string(),
                store_prefix: "/mantle/store".to_string(),
                outputs: vec![remote_build::RemoteImportedOutput {
                    name: "out".to_string(),
                    logical_path: "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fixture".to_string(),
                    path_info_signing_key_id: "builder-key".to_string(),
                    artifact_attestation_digest_blake3: blake3::hash(b"artifact").to_hex().to_string(),
                    artifact_attestation_path: "/tmp/remote-state/attestations/artifacts/out.json".to_string(),
                }],
                transfer: remote_build::RemoteTransferReport {
                    mode: remote_build::RemoteTransferMode::Full,
                    mode_label: "full".to_string(),
                    transferred_bytes: TEST_REMOTE_TRANSFERRED_BYTES,
                    reused_bytes: TEST_REMOTE_REUSED_BYTES,
                    fallback_reason: Some("delta-transfer-failed".to_string()),
                    verified_builder_key: "builder-key".to_string(),
                },
            },
            observability,
        }],
    }
}

#[test]
fn default_store_prefix_is_mantle() {
    let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "doctor"])).expect("CLI parser test");
    assert_eq!(resolve_store_prefix(&args), "/mantle/store");
}

#[test]
fn store_backend_is_explicitly_selectable_and_unknown_names_fail_to_parse() {
    let default = parse_args_with_cli_test_stack(Vec::from(["mantle", "store", "list"])).unwrap();
    assert_eq!(default.store_backend, crunch_store::StoreBackend::Snix);
    let casita =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "--store-backend", "casita", "store", "list"])).unwrap();
    assert_eq!(casita.store_backend, crunch_store::StoreBackend::Casita);
    assert!(
        parse_args_with_cli_test_stack(Vec::from(["mantle", "--store-backend", "tape", "store", "list",])).is_err()
    );
}

#[tokio::test]
async fn pathinfo_action_result_reopens_without_rust_cache_dependency() {
    use snix_store::nar::NarCalculationService;
    use tokio::io::AsyncWriteExt;

    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("unopened-state");
    let store = root.path().join("unopened-store");
    let context = RunContext {
        store: store.clone(),
        resolved_state_dir: state.clone(),
        resolved_log_dir: state.join("logs"),
        store_prefix: "/nix/store".to_string(),
        store_backend: crunch_store::StoreBackend::Snix,
        remote_binding_config: None,
        remote_endpoint_admission: None,
        verbose: false,
        json: false,
        base_state_dirs: Vec::new(),
    };

    let config = || {
        crunch_store::StoreConfig::new(
            context.store_backend,
            context.resolved_state_dir.clone(),
            context.store.clone(),
            context.store_prefix.clone(),
        )
    };
    let selected_store = crunch_store::StoreHandle::open(config()).await.unwrap();
    let content = b"PathInfo-backed action result survives process reopen";
    let mut writer = selected_store.blob_service().open_write().await;
    writer.write_all(content).await.unwrap();
    let digest = writer.close().await.unwrap();
    let node = snix_castore::Node::File {
        digest,
        size: content.len() as u64,
        executable: false,
    };
    let (nar_size, nar_sha256) =
        snix_store::nar::SimpleRenderer::new(selected_store.blob_service(), selected_store.directory_service())
            .calculate_nar(&node)
            .await
            .unwrap();
    let store_path =
        nix_compat::store_path::StorePath::from_name_and_digest_fixed("no-rust-cache-output", [41_u8; 20]).unwrap();
    let raw_key = ed25519_dalek::SigningKey::from_bytes(&[43_u8; 32]);
    let verifying_key =
        nix_compat::narinfo::VerifyingKey::new("no-rust-cache-output".to_string(), raw_key.verifying_key());
    let signing_key = nix_compat::narinfo::SigningKey::new("no-rust-cache-output".to_string(), raw_key);
    let mut path_info = snix_store::pathinfoservice::PathInfo {
        store_path: store_path.clone(),
        node,
        references: vec![],
        nar_size,
        nar_sha256,
        signatures: vec![],
        deriver: None,
        ca: None,
    };
    let path_ref = path_info.store_path.as_ref();
    let refs: Vec<nix_compat::store_path::StorePathRef> =
        path_info.references.iter().map(|reference| reference.as_ref()).collect();
    let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
        &path_ref,
        &path_info.nar_sha256,
        path_info.nar_size,
        refs.iter(),
        &context.store_prefix,
    );
    path_info.signatures.push(signing_key.sign(fingerprint.as_bytes()).to_owned());
    selected_store.pathinfo_service().put(path_info.clone()).await.unwrap();

    let to_ref = |prefix: &str, bytes: &[u8]| format!("{prefix}{}", blake3::hash(bytes).to_hex());
    let object_ref =
        to_ref(crunch_action_result_core::OBJECT_REF_PREFIX, &serde_json::to_vec(&path_info.node).unwrap());
    let reference_scan_ref = to_ref(
        crunch_action_result_core::REFERENCE_SCAN_REF_PREFIX,
        &serde_json::to_vec(&serde_json::json!({
            "schema": "mantle-action-result-reference-scan-v1",
            "output_name": "out",
            "object_ref": object_ref,
            "references": path_info.references,
            "status": "accepted",
        }))
        .unwrap(),
    );
    let record =
        crunch_action_result_core::canonical_action_result(crunch_action_result_core::ActionResultRecordInput {
            action_ref: to_ref(crunch_action_result_core::ACTION_REF_PREFIX, content),
            outputs: vec![crunch_action_result_core::ActionResultOutput {
                name: "out".to_string(),
                object_ref,
                store_path: store_path.to_absolute_path_with_prefix(&context.store_prefix),
                path_info_ref: to_ref(
                    crunch_action_result_core::PATH_INFO_REF_PREFIX,
                    &serde_json::to_vec(&path_info).unwrap(),
                ),
            }],
            action_receipt_ref: to_ref(crunch_action_result_core::ACTION_RECEIPT_REF_PREFIX, content),
            reference_scan_refs: vec![reference_scan_ref],
            sandbox_policy_ref: to_ref(crunch_action_result_core::SANDBOX_POLICY_REF_PREFIX, b"offline"),
            network_policy_ref: to_ref(crunch_action_result_core::NETWORK_POLICY_REF_PREFIX, b"none"),
            producer_identity: "no-rust-cache-output".to_string(),
            producer_policy_ref: to_ref(crunch_action_result_core::PRODUCER_POLICY_REF_PREFIX, b"local"),
            signature_refs: vec![to_ref(
                crunch_action_result_core::SIGNATURE_REF_PREFIX,
                path_info.signatures[0].to_string().as_bytes(),
            )],
            publication_policy_ref: to_ref(crunch_action_result_core::PUBLICATION_POLICY_REF_PREFIX, b"local"),
            non_claims: vec![
                "ca-mapping-presence-is-not-output-trust".to_string(),
                "executor-correctness".to_string(),
                "index-presence-is-not-output-trust".to_string(),
            ],
        })
        .unwrap();
    let record_signature = signing_key.sign(record.result_ref.as_bytes()).to_string();
    let signed = crunch_action_result_core::SignedActionResultRecord {
        record,
        record_signatures: vec![crunch_action_result_core::DetachedRecordSignature {
            key_name: "no-rust-cache-output".to_string(),
            signature: record_signature,
        }],
    };
    let action_results = selected_store.into_builder_store_parts().action_results;
    let publication = action_results.publish_local(&signed).await.unwrap();
    assert_eq!(publication[0].record_status, crunch_store::ActionResultPublicationStatus::Published);
    assert_eq!(publication[0].index_status, crunch_store::ActionResultPublicationStatus::Published);
    drop(action_results);

    let reopened = crunch_store::StoreHandle::open(config()).await.unwrap();
    let action_results = reopened.into_builder_store_parts().action_results;
    let discovery = action_results.discover(&signed.record.action_ref).await;
    assert!(discovery.diagnostics.is_empty(), "{:?}", discovery.diagnostics);
    let discovered = discovery
        .lookups
        .iter()
        .flat_map(|lookup| &lookup.records)
        .find(|candidate| candidate.record.result_ref == signed.record.result_ref)
        .expect("published action record must remain discoverable after reopening the selected store");
    let detached = &discovered.record_signatures[0];
    let signature = nix_compat::narinfo::Signature::<String>::parse(&detached.signature).unwrap();
    assert_eq!(detached.key_name, "no-rust-cache-output");
    assert!(verifying_key.verify(&discovered.record.result_ref, &signature.as_ref()));
    let probe = action_results.probe_outputs(&discovered.record).await.unwrap();
    assert_eq!(probe.outputs.get("out"), Some(&path_info));
    assert_eq!(probe.reused_nar_bytes, nar_size);
    assert_eq!(probe.transferred_nar_bytes, 0);
    drop(action_results);

    let mut reopened = crunch_store::StoreHandle::open(config()).await.unwrap();
    assert_eq!(reopened.export_cached_path_info(&store_path).await.unwrap(), Some(path_info));
    assert_eq!(fs::read(store.join(store_path.to_string())).unwrap(), content);
}

#[test]
fn local_remote_builder_child_uses_selected_backend_for_worker_identity_preflight() {
    let root = tempfile::tempdir().unwrap();
    let ctx = RunContext {
        store: root.path().join("coordinator-store"),
        resolved_state_dir: root.path().join("coordinator-state"),
        resolved_log_dir: root.path().join("coordinator-state/logs"),
        store_prefix: "/mantle/store".to_string(),
        store_backend: crunch_store::StoreBackend::Casita,
        remote_binding_config: None,
        remote_endpoint_admission: None,
        verbose: false,
        json: false,
        base_state_dirs: Vec::new(),
    };
    let worker_state = local_remote_worker_root(&ctx, "builder-1").join("state");
    let worker_store = local_remote_worker_root(&ctx, "builder-1").join("store");
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(crunch_store::StoreHandle::open(crunch_store::StoreConfig::new(
            crunch_store::StoreBackend::Snix,
            worker_state.clone(),
            worker_store,
            ctx.store_prefix.clone(),
        )))
        .unwrap();
    let identity_path = worker_state.join("store-identity.json");
    let identity_before = fs::read(&identity_path).unwrap();
    let state_entries_before = fs::read_dir(&worker_state).unwrap().count();
    let secret_request = remote_service_secrets::RemoteServiceSecretRequest {
        manifest_path: root.path().join("missing-secretspec.toml"),
        profile: "bootstrap".to_string(),
        provider: "systemd".to_string(),
    };
    let (_, child_args) = remote_stdio_builder_command("builder-1", None, &[], &secret_request, &ctx).unwrap();
    let argv = std::iter::once(OsString::from("mantle"))
        .chain(child_args.into_iter().map(OsString::from))
        .collect::<Vec<_>>();
    let parsed = std::thread::Builder::new()
        .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
        .spawn(move || Args::try_parse_from(argv))
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let error = crunch_store::StoreConfig::preflight_backend_identity_for(
        parsed.store_backend,
        &worker_state,
        &ctx.store_prefix,
        &[],
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("store-backend-mismatch: requested casita, state declares snix"));
    assert_eq!(fs::read(&identity_path).unwrap(), identity_before);
    assert_eq!(fs::read_dir(&worker_state).unwrap().count(), state_entries_before);
    assert!(!secret_request.manifest_path.exists());
}

#[test]
fn undeclared_cli_capabilities_fail_before_state_access() {
    let base =
        parse_args_with_cli_test_stack(vec!["mantle", "--base-store", "/unopened/base", "store", "list"]).unwrap();
    let mut profile = base.store_backend.profile();
    profile.overlay_composition = false;
    assert!(
        preflight_store_cli_capabilities(&base, profile)
            .unwrap_err()
            .to_string()
            .contains("snix-overlay-unsupported")
    );
    assert!(preflight_store_cli_capabilities(&base, base.store_backend.profile()).is_ok());

    let nario = parse_args_with_cli_test_stack(vec![
        "mantle",
        "--store-backend",
        "casita",
        "store",
        "archive",
        "import",
        "--format",
        "nario-v2",
        "--from",
        "/unopened/archive",
    ])
    .unwrap();
    let mut profile = nario.store_backend.profile();
    profile.atomic_batch_import = false;
    assert!(
        preflight_store_cli_capabilities(&nario, profile)
            .unwrap_err()
            .to_string()
            .contains("casita-atomic-batch-import-unsupported")
    );

    let rust = parse_args_with_cli_test_stack(vec![
        "mantle",
        "rust-cache",
        "serve",
        "--policy",
        "/unopened/policy",
        "--receipt-dir",
        "/unopened/receipts",
        "--once",
    ])
    .unwrap();
    let mut profile = rust.store_backend.profile();
    profile.rust_unit_cache = false;
    assert!(
        preflight_store_cli_capabilities(&rust, profile)
            .unwrap_err()
            .to_string()
            .contains("snix-rust-cache-unsupported")
    );

    let rust_plan = parse_args_with_cli_test_stack(vec![
        "mantle",
        "rust-plan",
        "--execute-first-supported-unit",
        "--local-rust-cache",
        "read",
    ])
    .unwrap();
    let mut profile = rust_plan.store_backend.profile();
    profile.rust_unit_cache = false;
    assert!(
        preflight_store_cli_capabilities(&rust_plan, profile)
            .unwrap_err()
            .to_string()
            .contains("snix-rust-cache-unsupported")
    );

    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("operator-state");
    let output = root.path().join("unopened-output");
    fs::create_dir(&state).unwrap();
    let marker = state.join("keep");
    fs::write(&marker, b"operator-owned").unwrap();
    for (argv, expected_execute) in [
        (
            vec![
                "mantle",
                "store",
                "repair-final-nar",
                "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test",
            ],
            false,
        ),
        (
            vec![
                "mantle",
                "store",
                "repair-final-nar",
                "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test",
                "--execute",
            ],
            true,
        ),
    ] {
        let mut repair = parse_args_with_cli_test_stack(argv).unwrap();
        assert!(matches!(
            &repair.command,
            Command::Store {
                action: StoreAction::RepairFinalNar { execute, .. }
            } if *execute == expected_execute
        ));
        repair.state_dir = Some(state.clone());
        repair.store = output.clone();
        let mut profile = repair.store_backend.profile();
        profile.core = &[];
        assert!(
            preflight_store_cli_capabilities(&repair, profile)
                .unwrap_err()
                .to_string()
                .contains("snix-repair-final-nar-unsupported")
        );
        assert_eq!(fs::read(&marker).unwrap(), b"operator-owned");
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
        assert!(!output.exists());
    }

    let unsigned = parse_args_with_cli_test_stack(vec!["mantle", "store", "verify", "--trust-unsigned"]).unwrap();
    let mut profile = unsigned.store_backend.profile();
    profile.unsigned_admission = false;
    assert!(
        preflight_store_cli_capabilities(&unsigned, profile)
            .unwrap_err()
            .to_string()
            .contains("snix-trust-unsigned-unsupported")
    );
}

#[test]
fn rust_cache_serve_cli_binds_global_store_and_state() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "--store",
        "/tmp/mantle-store",
        "--state-dir",
        "/tmp/mantle-state",
        "rust-cache",
        "serve",
        "--policy",
        "/tmp/policy.json",
        "--receipt-dir",
        "/tmp/receipts",
        "--once",
    ]))
    .expect("rust-cache serve CLI should parse");
    assert_eq!(args.store, PathBuf::from("/tmp/mantle-store"));
    assert_eq!(args.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
    let Command::RustCache { action } = args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *action,
        RustCacheAction::Serve {
            policy,
            receipt_dir,
            once: true,
        } if policy.as_path() == Path::new("/tmp/policy.json")
            && receipt_dir.as_path() == Path::new("/tmp/receipts")
    ));
}

#[test]
fn rust_cache_serve_cli_requires_policy_and_receipt_directory() {
    let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-cache", "serve"]))
        .expect_err("rust-cache serve must reject missing required paths");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn rust_cache_cas_serve_cli_parses_bind_and_store() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-serve",
        "--bind",
        "100.64.0.1:7780",
        "--store",
        "/tmp/mantle-cas",
    ]))
    .expect("rust-cache cas-serve CLI should parse");
    let Command::RustCache { action } = args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *action,
        RustCacheAction::CasServe { bind, store, .. } if bind.to_string() == "100.64.0.1:7780"
            && store.as_path() == Path::new("/tmp/mantle-cas")
    ));
}

#[test]
fn rust_cache_cas_serve_cli_requires_bind_and_store() {
    let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-cache", "cas-serve"]))
        .expect_err("rust-cache cas-serve must reject missing required arguments");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn rust_cache_cas_fetch_cli_parses_all_flags() {
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-fetch",
        "--peers",
        "/etc/mantle/peers.json",
        "--host",
        "aspen3",
        "--object",
        DIGEST,
        "--out",
        "/tmp/fetched.bin",
        "--capability",
        "rust-cache",
    ]))
    .expect("rust-cache cas-fetch CLI should parse");
    let Command::RustCache { action } = args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *action,
        RustCacheAction::CasFetch {
            peers,
            host,
            object,
            out,
            capability,
        } if peers.as_path() == Path::new("/etc/mantle/peers.json")
            && host == "aspen3"
            && object == DIGEST
            && out.as_path() == Path::new("/tmp/fetched.bin")
            && capability.as_deref() == Some("rust-cache")
    ));
}

#[test]
fn rust_cache_cas_fetch_cli_requires_mandatory_arguments() {
    let error = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-fetch",
        "--peers",
        "/etc/mantle/peers.json",
    ]))
    .expect_err("rust-cache cas-fetch must reject missing required arguments");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn rust_cache_cas_push_cli_parses_all_flags_and_rejects_missing_required() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-push",
        "--peers",
        "/etc/mantle/peers.json",
        "--host",
        "aspen2",
        "--file",
        "/tmp/object.bin",
        "--peer",
        "britton-desktop",
        "--capability",
        "rust-cache",
    ]))
    .expect("rust-cache cas-push CLI should parse");
    let Command::RustCache { action } = args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *action,
        RustCacheAction::CasPush {
            peers,
            host,
            file,
            peer,
            capability,
        } if peers.as_path() == Path::new("/etc/mantle/peers.json")
            && host == "aspen2"
            && file.as_path() == Path::new("/tmp/object.bin")
            && peer.as_deref() == Some("britton-desktop")
            && capability.as_deref() == Some("rust-cache")
    ));

    let error = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-push",
        "--peers",
        "/etc/mantle/peers.json",
    ]))
    .expect_err("rust-cache cas-push must reject missing required arguments");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn rust_cache_cas_push_and_pull_store_cli_parse_direct_iroh_and_manifest_modes() {
    let iroh_uri = "iroh://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef@192.168.1.252:7781";
    let object_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let store_path = "/nix/store/00000000000000000000000000000000-hello";

    let push_args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "--nix-compat",
        "rust-cache",
        "cas-push-store",
        "--to",
        iroh_uri,
        store_path,
    ]))
    .expect("rust-cache cas-push-store --to should parse");
    let Command::RustCache { action: push_action } = push_args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *push_action,
        RustCacheAction::CasPushStore {
            to,
            peers: None,
            host: None,
            trust_unsigned: false,
            paths,
            ..
        } if to.as_deref() == Some(iroh_uri) && paths == vec![store_path.to_string()]
    ));

    let pull_args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "--nix-compat",
        "rust-cache",
        "cas-pull-store",
        "--from",
        iroh_uri,
        "--object",
        object_hex,
        "--trusted-public-keys",
        "test-key:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ]))
    .expect("rust-cache cas-pull-store --from should parse");
    let Command::RustCache { action: pull_action } = pull_args.command else {
        panic!("expected rust-cache command");
    };
    assert!(matches!(
        *pull_action,
        RustCacheAction::CasPullStore {
            from,
            peers: None,
            host: None,
            object,
            trusted_public_keys,
            trust_unsigned: false,
            no_materialize: false,
            ..
        } if from.as_deref() == Some(iroh_uri)
            && object == object_hex
            && trusted_public_keys == vec!["test-key:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string()]
    ));

    let conflict = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-cache",
        "cas-pull-store",
        "--from",
        iroh_uri,
        "--peers",
        "/etc/mantle/peers.json",
        "--host",
        "aspen2",
        "--object",
        object_hex,
    ]))
    .expect_err("combining --from and --peers must fail closed");
    assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn store_pull_closure_accepts_global_remote_binding_config_before_or_after_subcommand() {
    let path = "/nix/store/00000000000000000000000000000000-hello";
    for argv in [
        Vec::from([
            "mantle",
            "--nix-compat",
            "--remote-binding-config",
            "/etc/mantle/remote-bindings.json",
            "store",
            "pull",
            "--closure",
            "--from",
            "https://cache.nixos.org",
            "--trusted-public-keys",
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            path,
        ]),
        Vec::from([
            "mantle",
            "--nix-compat",
            "store",
            "pull",
            "--closure",
            "--from",
            "http://192.168.1.239:5000",
            "--trusted-public-keys",
            "harmonia-lan-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--remote-binding-config",
            "/etc/mantle/remote-bindings.json",
            path,
        ]),
    ] {
        let args = parse_args_with_cli_test_stack(argv).expect("store pull CLI should parse");
        assert!(args.nix_compat);
        assert_eq!(args.remote_binding_config.as_deref(), Some(Path::new("/etc/mantle/remote-bindings.json")));
        assert!(matches!(args.command, Command::Store {
            action: StoreAction::Pull { closure: true, .. },
        }));
    }
}

#[test]
fn explicit_legacy_crunch_store_prefix_is_preserved() {
    let args = args_with_store_prefix("/crunch/store", false);
    assert_eq!(resolve_store_prefix(&args), "/crunch/store");
}

#[test]
fn nix_compat_overrides_store_prefix_to_nix_store() {
    let args = args_with_store_prefix("/mantle/store", true);
    assert_eq!(resolve_store_prefix(&args), "/nix/store");
}

#[test]
fn hermeticity_mode_selector_covers_all_modes() {
    assert_eq!(
        select_hermeticity_mode(HermeticitySelection {
            strict_hermetic: false,
            impure: false,
        })
        .unwrap(),
        crunch_pipeline::HermeticityMode::Practical
    );
    assert_eq!(
        select_hermeticity_mode(HermeticitySelection {
            strict_hermetic: true,
            impure: false,
        })
        .unwrap(),
        crunch_pipeline::HermeticityMode::Strict
    );
    assert_eq!(
        select_hermeticity_mode(HermeticitySelection {
            strict_hermetic: false,
            impure: true,
        })
        .unwrap(),
        crunch_pipeline::HermeticityMode::Impure
    );
    let err = select_hermeticity_mode(HermeticitySelection {
        strict_hermetic: true,
        impure: true,
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("--strict-hermetic and --impure are mutually exclusive"));
}

#[test]
fn build_cli_rejects_strict_hermetic_with_impure() {
    let err =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "build", "demo.ncl", "--strict-hermetic", "--impure"]))
            .unwrap_err();
    assert!(err.to_string().contains("cannot be used with"));
}

#[test]
fn rust_plan_cache_requires_execution_but_off_allows_printing() {
    assert!(validate_rust_local_cache_mode(RustLocalCacheMode::Off, RustPlanExecutionMode::PrintOnly).is_ok());
    assert!(validate_rust_local_cache_mode(RustLocalCacheMode::Read, RustPlanExecutionMode::FirstSupported).is_ok());
    let error = validate_rust_local_cache_mode(RustLocalCacheMode::ReadWrite, RustPlanExecutionMode::PrintOnly)
        .unwrap_err()
        .to_string();
    assert!(error.contains("requires a Rust unit execution mode"));
}

#[test]
fn shared_rust_cache_requires_local_execution_and_explicit_trust() {
    let empty = Vec::<String>::new();
    let enabled_without_local = RustSharedCacheCliInput {
        mode: RustSharedCacheMode::Read,
        sources: &["/tmp/shared".to_string()],
        publish_target: None,
        trusted_keys: &["builder:key".to_string()],
        producer_policies: &["policy-v1".to_string()],
        signing_key: None,
        offline: false,
    };
    let error = validate_rust_shared_cache_cli_input(
        &enabled_without_local,
        RustLocalCacheMode::Off,
        RustPlanExecutionMode::FirstSupported,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("requires --local-rust-cache"));

    let missing_trust = RustSharedCacheCliInput {
        mode: RustSharedCacheMode::Read,
        sources: &["/tmp/shared".to_string()],
        publish_target: None,
        trusted_keys: &empty,
        producer_policies: &empty,
        signing_key: None,
        offline: false,
    };
    let error = validate_rust_shared_cache_cli_input(
        &missing_trust,
        RustLocalCacheMode::Read,
        RustPlanExecutionMode::FirstSupported,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("trusted key"));
}

#[test]
fn rust_plan_cli_cache_is_explicit_and_defaults_off() {
    let default =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-plan"])).expect("default rust-plan CLI should parse");
    let Command::RustPlan(default_plan) = default.command else {
        panic!("rust-plan command should parse");
    };
    assert_eq!(default_plan.local_rust_cache, RustLocalCacheMode::Off);
    assert_eq!(default_plan.shared_rust_cache, RustSharedCacheMode::Off);

    let enabled = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-plan",
        "--execute-first-supported-unit",
        "--local-rust-cache",
        "read-write",
    ]))
    .expect("explicit rust-plan cache CLI should parse");
    let Command::RustPlan(enabled_plan) = enabled.command else {
        panic!("rust-plan command should parse");
    };
    assert_eq!(enabled_plan.local_rust_cache, RustLocalCacheMode::ReadWrite);

    let shared = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "rust-plan",
        "--execute-first-supported-unit",
        "--local-rust-cache",
        "read",
        "--shared-rust-cache",
        "read",
        "--shared-rust-cache-source",
        "/tmp/shared-rust",
        "--shared-rust-cache-trusted-key",
        "builder-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        "--shared-rust-cache-producer-policy",
        "builder-policy-v1",
        "--shared-rust-cache-offline",
    ]))
    .expect("shared rust-plan cache CLI should parse");
    let Command::RustPlan(shared_plan) = shared.command else {
        panic!("rust-plan command should parse");
    };
    assert_eq!(shared_plan.shared_rust_cache, RustSharedCacheMode::Read);
    assert_eq!(shared_plan.shared_rust_cache_sources, ["/tmp/shared-rust"]);
    assert!(shared_plan.shared_rust_cache_offline);
}

#[test]
fn build_cli_project_selector_is_not_implicit_rust_plan() {
    let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "build", ".#app"])).expect("CLI parser test");
    assert!(matches!(args.command, Command::Build { .. }));
    assert!(!matches!(args.command, Command::RustPlan(_)));
}

#[test]
fn build_cli_interchange_dir_flag_parses() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "build",
        "demo.ncl",
        "--interchange-dir",
        "/tmp/mantle-interchange",
    ]))
    .expect("CLI parser test");
    let Command::Build { opts, .. } = args.command else {
        panic!("expected build command");
    };
    assert_eq!(opts.interchange_dir, Some(PathBuf::from("/tmp/mantle-interchange")));
}

#[test]
fn build_cli_interchange_dir_defaults_to_none() {
    let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "build", "demo.ncl"])).expect("CLI parser test");
    let Command::Build { opts, .. } = args.command else {
        panic!("expected build command");
    };
    assert_eq!(opts.interchange_dir, None);
}

#[test]
fn receipt_bundle_cli_accepts_trusted_public_key_flags() {
    const TEST_KEY_A: &str = "cache.example.com-1:tLAEn+EeaBUJYqEpTd2yeerr7Ic6+0vWe+aXL/vYUpE=";
    const TEST_KEY_B: &str = "cache.example.com-2:tLAEn+EeaBUJYqEpTd2yeerr7Ic6+0vWe+aXL/vYUpE=";
    let export = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "receipt",
        "bundle",
        "export",
        "--output",
        "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
        "--to",
        "/tmp/receipt.json",
        "--trusted-public-key",
        TEST_KEY_A,
        "--trusted-public-key",
        TEST_KEY_B,
    ]))
    .expect("CLI parser test");
    let Command::Receipt {
        action:
            ReceiptAction::Bundle {
                action: ReceiptBundleAction::Export {
                    trusted_public_keys, ..
                },
            },
    } = export.command
    else {
        panic!("expected receipt bundle export command");
    };
    assert_eq!(trusted_public_keys, vec![TEST_KEY_A.to_string(), TEST_KEY_B.to_string()]);

    let verify = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "receipt",
        "bundle",
        "verify",
        "--from",
        "/tmp/receipt.json",
        "--output",
        "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
        "--policy-hash",
        "policy-v1",
        "--trusted-public-key",
        TEST_KEY_A,
    ]))
    .expect("CLI parser test");
    assert!(matches!(verify.command, Command::Receipt {
        action: ReceiptAction::Bundle {
            action: ReceiptBundleAction::Verify { trusted_public_keys, .. },
        },
    } if trusted_public_keys == vec![TEST_KEY_A.to_string()]));

    let import = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "receipt",
        "bundle",
        "import",
        "--from",
        "/tmp/receipt.json",
        "--output",
        "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
        "--policy-hash",
        "policy-v1",
        "--trusted-public-key",
        TEST_KEY_B,
    ]))
    .expect("CLI parser test");
    assert!(matches!(import.command, Command::Receipt {
        action: ReceiptAction::Bundle {
            action: ReceiptBundleAction::Import { trusted_public_keys, .. },
        },
    } if trusted_public_keys == vec![TEST_KEY_B.to_string()]));
}

#[test]
fn build_cli_accepts_remote_builder_ticket_fd_dispatch_flags() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "build",
        "demo.ncl",
        "--builder",
        "builder-1",
        "--ticket-fd",
        TEST_REMOTE_TICKET_FD_TEXT,
        "--builder-program",
        "/bin/remote-builder",
        "--builder-arg",
        "serve",
        "--trusted-builder-key",
        "builder-key",
        "--remote-delta",
    ])
    .expect("remote builder CLI flags parse");
    let Command::Build { opts, .. } = args.command else {
        panic!("expected build command");
    };

    assert_eq!(opts.builder.as_deref(), Some("builder-1"));
    assert_eq!(opts.ticket_fd, Some(TEST_REMOTE_TICKET_FD));
    assert_eq!(opts.builder_program.as_deref(), Some(Path::new("/bin/remote-builder")));
    assert_eq!(opts.builder_args, vec!["serve".to_string()]);
    assert_eq!(opts.trusted_builder_keys, vec!["builder-key".to_string()]);
    assert!(opts.remote_delta);

    let insecure_argv = parse_args_with_cli_test_stack(vec![
        "mantle",
        "build",
        "demo.ncl",
        "--builder",
        "builder-1",
        "--ticket",
        "ticket-1:plaintext",
    ]);
    assert!(insecure_argv.is_err());
}

#[test]
fn build_plan_remote_facts_are_pure_and_redacted() {
    let facts = remote_plan_facts_for_cli(Some("builder-1"), true, &["builder-key".to_string()])
        .expect("remote plan facts construct")
        .expect("remote plan facts present");
    let candidate = realization_routing::remote_builder_candidate_from_facts(&facts);
    let detail = candidate.detail.as_deref().unwrap_or_default();

    assert_eq!(candidate.route, realization_routing::RouteClass::P2pRemoteBuilder);
    assert_eq!(candidate.reason_code, "builder-capability-and-output-trust-match");
    assert!(detail.contains("endpoint=builder-1"));
    assert!(!detail.contains("super-secret"));
    assert!(!detail.contains("ticket-1"));
}

#[test]
fn remote_status_cli_accepts_endpoint_and_concurrency() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "remote",
        "status",
        "--endpoint-id",
        "builder-1",
        "--concurrency",
        TEST_REMOTE_STATUS_CONCURRENCY_TEXT,
    ]))
    .expect("CLI parser test");
    let Command::Remote { action } = args.command else {
        panic!("expected remote status command");
    };
    let RemoteAction::Status {
        endpoint_id,
        concurrency,
    } = *action
    else {
        panic!("expected remote status command");
    };

    assert_eq!(endpoint_id, "builder-1");
    assert_eq!(concurrency, TEST_REMOTE_STATUS_CONCURRENCY);
}

#[test]
fn remote_client_json_report_uses_build_report_schema_and_substitution_fields() {
    let report = remote_client_report_fixture();
    let json = remote_client_build_json_report(
        &report,
        Path::new("demo.ncl"),
        Path::new("/tmp/remote-store"),
        Path::new("/tmp/remote-state"),
    )
    .expect("remote build JSON report renders");

    assert_eq!(json["schema"], BUILD_JSON_REPORT_SCHEMA);
    assert_eq!(json["ast_grep_structural_evidence"], serde_json::json!([]));
    assert_eq!(json["ast_grep_structural_evidence_diagnostics"], serde_json::json!([]));
    assert_eq!(json["counts"]["succeeded_total"], 1);
    assert_eq!(json["counts"]["cached_total"], 1);
    assert_eq!(json["outcomes"][0]["cached"], true);
    assert_eq!(
        json["outcomes"][0]["outputs"][0]["path"],
        "/tmp/remote-store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fixture"
    );
    assert_eq!(json["outcomes"][0]["outputs"][0]["substitution"]["mode"], "full");
    assert_eq!(json["outcomes"][0]["outputs"][0]["substitution"]["fallback_reason"], "delta-transfer-failed");
    assert_eq!(
        json["outcomes"][0]["outputs"][0]["artifact_attestation"]["path"],
        "/tmp/remote-state/attestations/artifacts/out.json"
    );
}

#[test]
fn self_build_cli_accepts_impure_mode() {
    let args =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "self-build", "--impure"])).expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.impure && !sb.strict_hermetic));
}

#[test]
fn source_root_provider_store_name_uses_nix_store_hash_shape() {
    let digest = blake3::hash(b"source-root-provider").to_hex().to_string();
    let name = source_root_provider_store_name(&digest).unwrap();
    let (hash, suffix) = name.split_once('-').unwrap();

    assert_eq!(hash.len(), NIX_BASE32_STORE_HASH_CHARS);
    assert_eq!(suffix, bootstrap_source_root::PROVIDER_NAME);
}

#[test]
fn source_root_provider_store_name_rejects_bad_digest() {
    let err = source_root_provider_store_name("ABC").unwrap_err().to_string();

    assert!(err.contains("source-root provider output digest"));
}

#[test]
fn bootstrap_source_root_provider_reaches_materializer_and_fails_closed_on_patches() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    fs::create_dir(&store).unwrap();
    let manifest_path = dir.path().join("source-root.json");
    let output = dir.path().join("seed.ncl");
    fs::write(&manifest_path, source_root_manifest_with_patch_json().to_string()).unwrap();

    let err = source_root_provider_flow::materialize_source_root_provider(&output, &manifest_path, &store, false)
        .unwrap_err()
        .to_string();

    assert!(err.contains("source-root provider materialization failed"));
    assert!(err.contains("patch"));
    assert!(err.contains("not implemented") || err.contains("placeholder"));
    assert!(!output.exists());
}

#[test]
fn bootstrap_rust_source_provider_action_parses() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--recipe",
        "bootstrap/rust-source.ncl",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider {
        recipe,
        route_plan,
        full_source_admission,
        full_source_host_tools,
        full_source_rust_sources,
        import_dir,
        smoke,
        smoke_evidence_dir,
        output_dir,
        scratch_dir,
    }) = bootstrap.action
    else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert_eq!(recipe, PathBuf::from("bootstrap/rust-source.ncl"));
    assert!(route_plan.is_none());
    assert!(full_source_admission.is_none());
    assert!(full_source_host_tools.is_none());
    assert!(full_source_rust_sources.is_none());
    assert!(import_dir.is_none());
    assert!(!smoke);
    assert!(smoke_evidence_dir.is_none());
    assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
    assert!(scratch_dir.is_none());
}

#[test]
fn bootstrap_rust_source_provider_action_parses_route_plan() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--recipe",
        "bootstrap/rust-source.ncl",
        "--route-plan",
        "bootstrap/rust-source-musl-host-plan.ncl",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider {
        route_plan, output_dir, ..
    }) = bootstrap.action
    else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert_eq!(route_plan, Some(PathBuf::from("bootstrap/rust-source-musl-host-plan.ncl")));
    assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
}

#[test]
fn bootstrap_rust_source_provider_action_parses_persistent_scratch() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--scratch-dir",
        "/tmp/mantle-rust-provider-work",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider { scratch_dir, .. }) = bootstrap.action else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert_eq!(scratch_dir, Some(PathBuf::from("/tmp/mantle-rust-provider-work")));
}

#[test]
fn bootstrap_rust_source_provider_action_parses_full_source_admission() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--route-plan",
        "bootstrap/rust-source-musl-host-plan.ncl",
        "--full-source-admission",
        "/evidence/full-source-admission.json",
        "--full-source-host-tools",
        "/evidence/full-source-host-tools.json",
        "--full-source-rust-sources",
        "/evidence/rust-sources",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider {
        full_source_admission,
        full_source_host_tools,
        full_source_rust_sources,
        import_dir,
        ..
    }) = bootstrap.action
    else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert_eq!(full_source_admission, Some(PathBuf::from("/evidence/full-source-admission.json")));
    assert_eq!(full_source_host_tools, Some(PathBuf::from("/evidence/full-source-host-tools.json")));
    assert_eq!(full_source_rust_sources, Some(PathBuf::from("/evidence/rust-sources")));
    assert!(import_dir.is_none());
}

#[test]
fn bootstrap_rust_source_provider_rejects_admission_without_host_tools() {
    let error = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--full-source-admission",
        "/evidence/full-source-admission.json",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap_err()
    .to_string();

    assert!(error.contains("--full-source-host-tools"));
    assert!(error.contains("required"));
}

#[test]
fn bootstrap_rust_source_provider_rejects_host_tools_without_admission() {
    let error = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--full-source-host-tools",
        "/evidence/full-source-host-tools.json",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap_err()
    .to_string();

    assert!(error.contains("--full-source-admission"));
    assert!(error.contains("required"));
}

#[test]
fn bootstrap_rust_source_provider_rejects_sources_without_admission() {
    let error = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--full-source-rust-sources",
        "/evidence/rust-sources",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap_err()
    .to_string();

    assert!(error.contains("--full-source-admission"));
    assert!(error.contains("required"));
}

#[test]
fn bootstrap_rust_source_provider_rejects_binding_an_imported_provider() {
    let error = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--import-dir",
        "/tmp/imported-provider",
        "--full-source-admission",
        "/evidence/full-source-admission.json",
        "--full-source-host-tools",
        "/evidence/full-source-host-tools.json",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap_err()
    .to_string();

    assert!(error.contains("--import-dir"));
    assert!(error.contains("--full-source-admission"));
}

#[test]
fn bootstrap_rust_source_provider_action_parses_import_dir() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--import-dir",
        "/tmp/source-built-rust-provider",
        "--smoke",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider {
        import_dir,
        smoke,
        smoke_evidence_dir,
        output_dir,
        ..
    }) = bootstrap.action
    else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert_eq!(import_dir, Some(PathBuf::from("/tmp/source-built-rust-provider")));
    assert!(smoke);
    assert!(smoke_evidence_dir.is_none());
    assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
}

#[test]
fn bootstrap_rust_source_provider_action_parses_smoke_evidence_dir() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--import-dir",
        "/tmp/source-built-rust-provider",
        "--smoke",
        "--smoke-evidence-dir",
        "/tmp/mantle-rust-provider-smoke-evidence",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ])
    .unwrap();

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected rust-source-provider bootstrap action");
    };
    let Some(BootstrapAction::RustSourceProvider {
        smoke,
        smoke_evidence_dir,
        ..
    }) = bootstrap.action
    else {
        panic!("expected rust-source-provider bootstrap action");
    };
    assert!(smoke);
    assert_eq!(smoke_evidence_dir, Some(PathBuf::from("/tmp/mantle-rust-provider-smoke-evidence")));
}

#[test]
fn bootstrap_offline_source_preflight_flag_parses() {
    let args =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "bootstrap", "--fetch", "--offline-source-preflight"]))
            .expect("CLI parser test");

    let Command::Bootstrap(bootstrap) = args.command else {
        panic!("expected bootstrap command");
    };
    assert!(bootstrap.fetch);
    assert!(bootstrap.offline_source_preflight);
}

#[test]
fn bootstrap_rust_source_provider_rejects_smoke_evidence_without_smoke() {
    let err = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "bootstrap",
        "rust-source-provider",
        "--import-dir",
        "/tmp/source-built-rust-provider",
        "--smoke-evidence-dir",
        "/tmp/mantle-rust-provider-smoke-evidence",
        "--output-dir",
        "/tmp/mantle-rust-provider",
    ]))
    .unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("--smoke"));
    assert!(rendered.contains("required"));
}

#[test]
fn bootstrap_full_source_rust_binding_requires_host_tool_manifest_before_route_execution() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("missing-recipe.ncl");
    let admission = dir.path().join("missing-admission.json");
    let output_dir = dir.path().join("rust-provider");

    let error = cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
        recipe: &recipe,
        route_plan: None,
        full_source_admission: Some(&admission),
        full_source_host_tools: None,
        full_source_rust_sources: None,
        import_dir: None,
        output_dir: &output_dir,
        scratch_dir: None,
        verbose: false,
        smoke: false,
        smoke_evidence_dir: None,
    })
    .unwrap_err()
    .to_string();

    assert!(error.contains("requires --full-source-host-tools"));
    assert!(!error.contains("recipe"));
    assert!(!output_dir.exists());
}

#[test]
fn bootstrap_rust_source_provider_fails_closed_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let recipe = dir.path().join("rust-source.ncl");
    let output_dir = dir.path().join("rust-provider");
    let store = dir.path().join("store");
    let missing_source = dir.path().join("missing-mrustc.tar.gz");
    fs::write(&recipe, "blocked recipe\n").unwrap();
    write_fast_failing_rust_source_route(dir.path(), &missing_source);
    fs::create_dir(&store).unwrap();

    let err = cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
        recipe: &recipe,
        route_plan: None,
        full_source_admission: None,
        full_source_host_tools: None,
        full_source_rust_sources: None,
        import_dir: None,
        output_dir: &output_dir,
        scratch_dir: None,
        verbose: false,
        smoke: false,
        smoke_evidence_dir: None,
    })
    .unwrap_err()
    .to_string();

    assert!(err.contains("Rust source provider materialization failed closed"));
    assert!(err.contains("mrustc-0.12.0"));
    assert!(err.contains("missing-mrustc.tar.gz"));
    assert!(err.contains("preserved_scratch="));
    assert!(!err.contains("Materialized Rust source provider"));
    assert!(!output_dir.exists());
    let preserved_scratch = preserved_scratch_from_error(&err);
    assert!(preserved_scratch.exists());
    fs::remove_dir_all(&preserved_scratch).unwrap();
}

fn preserved_scratch_from_error(message: &str) -> PathBuf {
    const PRESERVED_SCRATCH_FIELD: &str = "preserved_scratch=";
    let (_, value) = message.split_once(PRESERVED_SCRATCH_FIELD).unwrap();
    PathBuf::from(value.trim())
}

fn write_fast_failing_rust_source_route(root: &Path, missing_source: &Path) {
    const SAMPLE_SHA256_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let missing_url = url::Url::from_file_path(missing_source).unwrap().to_string();
    let text = r#"
let Source = {
  id | String,
  kind | String,
  name | String,
  version | String,
  url | String,
  sha256_hex | String,
} in
let Stage = {
  id | String,
  kind | String,
  source_ids | Array String,
  bootstrap_stage_id | String,
  rust_version | String,
  outputs | Array String,
  notes | Array String,
} in
let Output = {
  role | String,
  path | String,
} in
let Policy = {
  source_built | Bool,
  uses_prebuilt_rust | Bool,
  forbids_prebuilt_rust | Bool,
  reference | String,
} in
let Plan = {
  schema | String,
  provider_id | String,
  route | String,
  host_triple | String,
  target_triple | String,
  final_version | String,
  policy | Policy,
  sources | Array Source,
  stages | Array Stage,
  final_outputs | Array Output,
} in
{
  schema = "mantle-rust-source-provider-bootstrap-plan-v1",
  provider_id = "mantle-rust-source-provider",
  route = "mrustc-source-route",
  host_triple = "x86_64-unknown-linux-gnu",
  target_triple = "x86_64-unknown-linux-musl",
  final_version = "1.94.1",
  policy = {
source_built = true,
uses_prebuilt_rust = false,
forbids_prebuilt_rust = true,
reference = "fast failing unit route",
  },
  sources = [
{
  id = "mrustc-0.12.0",
  kind = "tarball",
  name = "mrustc-source",
  version = "0.12.0",
  url = "__MISSING_URL__",
  sha256_hex = "__SAMPLE_SHA256__",
},
{
  id = "rust-1.90.0",
  kind = "tarball",
  name = "rust-compiler-source",
  version = "1.90.0",
  url = "__MISSING_URL__",
  sha256_hex = "__SAMPLE_SHA256__",
},
{
  id = "rust-1.94.1",
  kind = "tarball",
  name = "rust-compiler-source",
  version = "1.94.1",
  url = "__MISSING_URL__",
  sha256_hex = "__SAMPLE_SHA256__",
},
  ],
  stages = [
{
  id = "mrustc-to-rust-1.90.0",
  kind = "mrustc-seed",
  source_ids = ["mrustc-0.12.0", "rust-1.90.0"],
  bootstrap_stage_id = "",
  rust_version = "1.90.0",
  outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
  notes = ["fast failing source fetch boundary"],
},
{
  id = "rust-1.94.1-final",
  kind = "rustc-final",
  source_ids = ["rust-1.94.1"],
  bootstrap_stage_id = "mrustc-to-rust-1.90.0",
  rust_version = "1.94.1",
  outputs = ["rustc", "cargo", "rustdoc", "host-rustlib", "target-rustlib", "provider-receipt"],
  notes = ["install provider metadata and receipts"],
},
  ],
  final_outputs = [
{ role = "rustc", path = "bin/rustc" },
{ role = "cargo", path = "bin/cargo" },
{ role = "rustdoc", path = "bin/rustdoc" },
{ role = "host-rustlib", path = "lib/rustlib/x86_64-unknown-linux-gnu/lib" },
{ role = "target-rustlib", path = "lib/rustlib/x86_64-unknown-linux-musl/lib" },
{ role = "provider-receipt", path = "share/mantle-rust-provider/receipts/build.json" },
  ],
} | Plan
"#
    .replace("__MISSING_URL__", &missing_url)
    .replace("__SAMPLE_SHA256__", SAMPLE_SHA256_HEX);
    fs::write(root.join("rust-source-plan.ncl"), text).unwrap();
}

fn source_root_manifest_with_patch_json() -> serde_json::Value {
    let digest_a = blake3::hash(b"artifact").to_hex().to_string();
    let digest_b = blake3::hash(b"patch").to_hex().to_string();
    let digest_c = blake3::hash(b"output").to_hex().to_string();
    let patch_name = "fix.patch";
    let artifacts: Vec<_> = crate::source_root_provider::REQUIRED_ARTIFACTS
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let patches = if index == 0 { vec![patch_name] } else { Vec::new() };
            serde_json::json!({
                "name": name,
                "source": format!("https://example.invalid/{name}.tar.gz"),
                "digest": {"algorithm": "blake3", "value": digest_a},
                "extraction": {"kind": "tar.gz", "strip_prefix": name},
                "provenance": "fixture source",
                "patches": patches,
            })
        })
        .collect();
    let expected_outputs: Vec<_> = bootstrap_source_root::REQUIRED_PROVIDER_TOOL_ROLES
        .iter()
        .map(|role| {
            serde_json::json!({
                "name": role,
                "kind": "file-or-directory",
                "digest": {"algorithm": "blake3", "value": digest_c},
                "provenance": "fixture output",
                "contract_role": role,
            })
        })
        .collect();
    serde_json::json!({
        "version": bootstrap_source_root::SOURCE_ROOT_MANIFEST_VERSION,
        "artifacts": artifacts,
        "patches": [{
            "name": patch_name,
            "digest": {"algorithm": "blake3", "value": digest_b},
            "provenance": "fixture patch",
            "apply_order": FIRST_SOURCE_ROOT_PATCH_ORDER,
        }],
        "network_trust_roots": [],
        "trust_notes": [],
        "expected_outputs": expected_outputs,
    })
}

#[test]
fn bootstrap_capabilities_is_discoverable_and_self_build_source_root_is_not_advertised() {
    let capabilities = parse_args_with_cli_test_stack(vec!["mantle", "bootstrap", "capabilities"]);
    let unsupported =
        parse_args_with_cli_test_stack(vec!["mantle", "self-build", "--source-root", "/tmp/source-root.json"]);

    assert!(capabilities.is_ok());
    assert!(unsupported.is_err());
}

// r[verify mantle.release_provenance.chapter_transport.optional]
#[test]
fn release_transport_commands_parse() {
    let pack = parse_args_with_cli_test_stack(vec![
        "mantle",
        "release",
        "transport",
        "pack",
        "/tmp/release-bundle",
        "--to",
        "/tmp/release-transport",
    ])
    .unwrap();
    let inspect =
        parse_args_with_cli_test_stack(vec!["mantle", "release", "transport", "inspect", "/tmp/release-transport"])
            .unwrap();
    let unpack = parse_args_with_cli_test_stack(vec![
        "mantle",
        "release",
        "transport",
        "unpack",
        "/tmp/release-transport",
        "--to",
        "/tmp/unpacked-release",
    ])
    .unwrap();

    assert!(matches!(pack.command, Command::Release {
        action: ReleaseAction::Transport {
            action: ReleaseTransportAction::Pack { .. }
        }
    }));
    assert!(matches!(inspect.command, Command::Release {
        action: ReleaseAction::Transport {
            action: ReleaseTransportAction::Inspect { .. }
        }
    }));
    assert!(matches!(unpack.command, Command::Release {
        action: ReleaseAction::Transport {
            action: ReleaseTransportAction::Unpack { .. }
        }
    }));
}

#[test]
fn release_create_accepts_cairn_handoff_flag() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--cairn-handoff",
        "/tmp/cairn-handoff.json",
    ])
    .unwrap();
    assert!(matches!(&args.command, Command::Release {
        action: ReleaseAction::Create(create),
    } if create.cairn_handoff.is_some()));
}

#[test]
fn release_create_accepts_provider_fixed_point_proof_flag() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--provider-fixed-point-proof",
        "/tmp/provider-fixed-point-proof",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::Release {
        action: ReleaseAction::Create(create),
    } if create.provider_fixed_point_proof.is_some()));
}

#[test]
fn release_content_bound_requirement_flags_parse() {
    let create = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-content-bound",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--requirement-evidence-root",
        "/tmp/requirement-evidence",
        "--requirement-evidence-input",
        "input.json",
    ]))
    .expect("content-bound release create arguments must parse");
    assert!(matches!(&create.command, Command::Release {
        action: ReleaseAction::Create(create),
    } if create.requirement_evidence_root.is_some() && create.requirement_evidence_input.is_some()));

    let verify = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "verify",
        "/tmp/release-bundle",
        "--requirement-coverage",
        "required",
    ]))
    .expect("strict requirement coverage arguments must parse");
    assert!(matches!(
        &verify.command,
        Command::Release {
            action: ReleaseAction::Verify(verify),
        } if verify.requirement_coverage == "required"
    ));
}

#[test]
fn release_create_accepts_source_acquisition_url_flag() {
    let source_url = "https://example.invalid/releases/mantle-src.tar";
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--source-acquisition-url",
        source_url,
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Create(create),
    } = args.command
    else {
        panic!("expected release create with source acquisition URL");
    };
    let Some(url) = create.source_acquisition_url else {
        panic!("expected release create with source acquisition URL");
    };
    assert_eq!(url, source_url);
}

#[test]
fn release_create_accepts_external_evidence_flags() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--external-evidence",
        "/tmp/stack-provenance.json",
        "--external-evidence-role",
        "stack-provenance-trace",
        "--external-evidence-schema",
        "valence.stack-provenance-adapter.v1",
        "--external-evidence-claim-scope",
        "identity-linkage-sidecar",
        "--external-evidence-non-claim",
        "not semantic validation by Mantle",
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Create(create),
    } = args.command
    else {
        panic!("expected release create with external evidence flags");
    };
    assert_eq!(create.external_evidence, vec![PathBuf::from("/tmp/stack-provenance.json")]);
    assert_eq!(create.external_evidence_role, vec!["stack-provenance-trace".to_string()]);
    assert_eq!(create.external_evidence_schema, vec!["valence.stack-provenance-adapter.v1".to_string()]);
    assert_eq!(create.external_evidence_claim_scope, vec!["identity-linkage-sidecar".to_string()]);
    assert_eq!(create.external_evidence_non_claim, vec!["not semantic validation by Mantle".to_string()]);
}

#[test]
fn release_create_accepts_kani_toolchain_evidence_flag() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--kani-toolchain-evidence",
        "/tmp/kani-toolchain.json",
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Create(create),
    } = args.command
    else {
        panic!("expected release create with Kani toolchain evidence");
    };
    assert_eq!(create.kani_toolchain_evidence, vec![PathBuf::from("/tmp/kani-toolchain.json")]);
}

#[test]
fn release_verify_accepts_required_external_evidence_role() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "verify",
        "/tmp/release-bundle",
        "--require-external-evidence-role",
        "stack-provenance-trace",
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Verify(verify),
    } = args.command
    else {
        panic!("expected release verify with external evidence role");
    };
    assert_eq!(verify.require_external_evidence_role, vec!["stack-provenance-trace".to_string()]);
}

#[test]
fn release_function_address_bind_accepts_typed_artifact_selection() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "release",
        "function-address-bind",
        "/tmp/release-bundle",
        "--mode",
        "required",
        "--sidecar",
        "external/sidecar.json",
        "--valence-receipt",
        "external/valence.json",
        "--kamacite-receipt",
        "external/kamacite.json",
        "--release-binary",
        "binaries/mantle",
        "--receipt-out",
        "/tmp/mantle-binding.json",
    ])
    .expect("function-address binding arguments must parse");
    let Command::Release {
        action:
            ReleaseAction::FunctionAddressBind {
                mode,
                from_preserves_binding,
                sidecar,
                valence_receipt,
                kamacite_receipt,
                release_binary,
                receipt_out,
                ..
            },
    } = args.command
    else {
        panic!("expected release function-address-bind");
    };
    assert_eq!(mode, "required");
    assert!(!from_preserves_binding);
    assert_eq!(sidecar.as_deref(), Some("external/sidecar.json"));
    assert_eq!(valence_receipt.as_deref(), Some("external/valence.json"));
    assert_eq!(kamacite_receipt.as_deref(), Some("external/kamacite.json"));
    assert_eq!(release_binary.as_deref(), Some("binaries/mantle"));
    assert_eq!(receipt_out, PathBuf::from("/tmp/mantle-binding.json"));
}

#[test]
fn release_function_address_bind_accepts_preserves_manifest_selection() {
    let args = parse_args_with_cli_test_stack(vec![
        "mantle",
        "release",
        "function-address-bind",
        "/tmp/release-bundle",
        "--mode",
        "required",
        "--from-preserves-binding",
        "--receipt-out",
        "/tmp/mantle-preserves-binding.json",
    ])
    .expect("Preserves binding arguments must parse");
    let Command::Release {
        action:
            ReleaseAction::FunctionAddressBind {
                from_preserves_binding,
                sidecar,
                valence_receipt,
                kamacite_receipt,
                release_binary,
                ..
            },
    } = args.command
    else {
        panic!("expected Preserves release function-address binding");
    };

    assert!(from_preserves_binding);
    assert!(sidecar.is_none());
    assert!(valence_receipt.is_none());
    assert!(kamacite_receipt.is_none());
    assert!(release_binary.is_none());
}

#[test]
fn release_verify_accepts_onix_stack_release_profile() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "verify",
        "/tmp/release-bundle",
        "--release-profile",
        "onix-stack",
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Verify(verify),
    } = args.command
    else {
        panic!("expected release verify with Onix stack profile");
    };
    assert_eq!(verify.release_profile, "onix-stack");
    assert_eq!(verify.stack_provenance, "optional");
}

#[test]
fn release_create_accepts_git_source_flags() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "create",
        "--release-id",
        "mantle-0.1.0-rc1",
        "--binary",
        "/tmp/mantle",
        "--proof-bundle",
        "/tmp/self-hosting-proof",
        "--git-source-url",
        "file:///tmp/mantle-origin.git",
        "--git-source-commit",
        "0123456789abcdef0123456789abcdef01234567",
        "--git-source-ref",
        "refs/heads/main",
        "--git-source-tag",
        "v0.1.0",
    ]))
    .expect("CLI parser test");
    let Command::Release {
        action: ReleaseAction::Create(create),
    } = args.command
    else {
        panic!("expected release create with Git source flags");
    };
    assert_eq!(create.git_source_url.as_deref(), Some("file:///tmp/mantle-origin.git"));
    assert_eq!(create.git_source_commit.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
    assert_eq!(create.git_source_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(create.git_source_tag.as_deref(), Some("v0.1.0"));
}

#[test]
fn release_gauntlet_continuous_accepts_track_inputs() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "gauntlet",
        "continuous",
        "--context",
        "/tmp/context.json",
        "--track",
        "/tmp/repeatability.json",
        "--report-path",
        "/tmp/report.json",
    ]))
    .expect("CLI parser test");
    assert!(matches!(args.command, Command::Release {
        action: ReleaseAction::Gauntlet {
            action: ReleaseGauntletAction::Continuous { track, .. },
        }
    } if track.len() == EXPECTED_RUN_OUTCOME_COUNT));
}

#[test]
fn release_gauntlet_canonicalize_accepts_report_kind() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "gauntlet",
        "canonicalize",
        "--kind",
        "substitution-cache-attack",
        "/tmp/report.json",
    ]))
    .expect("CLI parser test");
    assert!(matches!(args.command, Command::Release {
        action: ReleaseAction::Gauntlet {
            action: ReleaseGauntletAction::Canonicalize {
                kind: GauntletReportKind::SubstitutionCacheAttack,
                ..
            },
        }
    }));
}

#[test]
fn release_gauntlet_accepts_strict_hermeticity_regression_inputs() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "gauntlet",
        "strict-hermeticity-regression",
        "--run-id",
        "run-a",
        "--plan",
        "/tmp/plan.json",
        "--evidence",
        "/tmp/evidence.json",
        "--report-path",
        "/tmp/report.json",
    ]))
    .expect("CLI parser test");
    assert!(matches!(args.command, Command::Release {
        action: ReleaseAction::Gauntlet {
            action: ReleaseGauntletAction::StrictHermeticityRegression { evidence, .. },
        }
    } if evidence.len() == EXPECTED_RUN_OUTCOME_COUNT));
}

#[test]
fn release_witness_rebuild_accepts_require_independent_source_flag() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "witness-rebuild",
        "/tmp/witness-request",
        "--require-independent-source",
        "--check",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::Release {
        action: ReleaseAction::WitnessRebuild(rebuild),
    } if rebuild.require_independent_source && rebuild.check));
}

#[test]
fn release_witness_rebuild_accepts_require_git_source_flag() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "witness-rebuild",
        "/tmp/witness-request",
        "--require-git-source",
        "--check",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::Release {
        action: ReleaseAction::WitnessRebuild(rebuild),
    } if rebuild.require_git_source && rebuild.check));
}

#[test]
fn release_witness_rebuild_rejects_conflicting_source_replay_modes() {
    let result = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "witness-rebuild",
        "/tmp/witness-request",
        "--require-independent-source",
        "--require-git-source",
    ]));
    assert!(result.is_err());
}

#[test]
fn release_verify_accepts_provider_fixed_point_proof_flags() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "release",
        "verify",
        "/tmp/release-bundle",
        "--provider-fixed-point-proof",
        "/tmp/provider-fixed-point-proof",
        "--require-provider-fixed-point-proof",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::Release {
        action: ReleaseAction::Verify(verify),
    } if verify.provider_fixed_point_proof.is_some() && verify.require_provider_fixed_point_proof));
}

#[test]
fn self_build_cli_accepts_source_built_fixed_point_authority() {
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--source-built-fixed-point",
        "--source-profile",
        "/tmp/source-profile.json",
        "--expected-source-profile-blake3",
        DIGEST,
        "--expected-stagex-lineage-blake3",
        DIGEST,
        "--expected-native-provider-blake3",
        DIGEST,
        "--proof-bwrap",
        "/tmp/bwrap",
        "--proof-sandbox-shell",
        "/tmp/busybox",
        "--out",
        "/tmp/source-built-proof",
    ]))
    .expect("CLI parser test");

    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.source_built_fixed_point
        && !sb.cargo_free
        && sb.source_profile.is_some()
        && sb.out.is_some()));
}

#[test]
fn self_build_cli_accepts_dev_cache_flags_without_promoting_cold_path() {
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--source-built-fixed-point",
        "--source-profile",
        "/tmp/source-profile.json",
        "--expected-source-profile-blake3",
        DIGEST,
        "--expected-stagex-lineage-blake3",
        DIGEST,
        "--expected-native-provider-blake3",
        DIGEST,
        "--proof-bwrap",
        "/tmp/bwrap",
        "--proof-sandbox-shell",
        "/tmp/busybox",
        "--out",
        "/tmp/source-built-proof",
        "--dev-provider-cache",
        "/tmp/dev-cache",
        "--dev-resume",
        "--dev-fast-fail",
    ]))
    .expect("CLI parser test");

    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.source_built_fixed_point
        && sb.dev_provider_cache.is_some()
        && sb.dev_resume
        && sb.dev_fast_fail
        && sb.out.is_some()));
}

#[test]
fn self_build_cli_rejects_resume_without_explicit_cache_authority() {
    let error = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--source-built-fixed-point",
        "--dev-resume",
    ]))
    .expect_err("resume requires an explicitly owned persistent cache");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    assert!(error.to_string().contains("--dev-provider-cache"));
}

#[test]
fn source_program_preparation_requires_source_built_authority() {
    let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "self-build", "--prepare-source-programs"]))
        .expect_err("preparation cannot select the legacy self-build path");
    assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn source_program_preparation_rejects_development_cache_modes() {
    for conflict in [
        &["--dev-provider-cache", "/tmp/dev-cache"][..],
        &["--dev-resume"][..],
        &["--dev-fast-fail"][..],
    ] {
        let mut args = Vec::from([
            "mantle",
            "self-build",
            "--source-built-fixed-point",
            "--prepare-source-programs",
        ]);
        args.extend_from_slice(conflict);
        let error = parse_args_with_cli_test_stack(args)
            .expect_err("source preparation cannot consume development proof state");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

#[test]
fn self_build_cli_rejects_source_built_and_legacy_cargo_free_modes_together() {
    let result = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--source-built-fixed-point",
        "--cargo-free",
    ]));

    assert!(result.is_err());
}

#[test]
fn self_build_cli_accepts_cargo_free_out_dir() {
    let args =
        parse_args_with_cli_test_stack(Vec::from(["mantle", "self-build", "--cargo-free", "--out", "/tmp/mantle-out"]))
            .expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free && !sb.fixed_point && sb.out.is_some()));
}

#[test]
fn self_build_cli_accepts_cargo_free_fixed_point_out_dir() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--fixed-point",
        "--out",
        "/tmp/mantle-fixed-point",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free && sb.fixed_point && sb.out.is_some()));
}

#[test]
fn self_build_cli_accepts_cargo_free_toolchain_closure_manifest() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--out",
        "/tmp/mantle-out",
        "--toolchain-closure",
        "/tmp/toolchain.json",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free && sb.toolchain_closure.is_some()));
}

#[test]
fn self_build_cli_accepts_cargo_free_rust_source_provider() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--out",
        "/tmp/mantle-out",
        "--rust-source-provider",
        "/tmp/rust-source-provider",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free && sb.rust_source_provider.is_some()));
}

#[test]
fn self_build_cli_accepts_cargo_free_target_triple() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--out",
        "/tmp/mantle-out",
        "--target",
        "x86_64-unknown-linux-musl",
    ]))
    .expect("CLI parser test");
    assert!(
        matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free && sb.targets == vec!["x86_64-unknown-linux-musl".to_string()])
    );
}

#[test]
fn self_build_cli_rejects_toolchain_closure_without_cargo_free() {
    let err = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--toolchain-closure",
        "/tmp/toolchain.json",
    ]))
    .unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("--cargo-free"));
    assert!(rendered.contains("required"));
}

#[test]
fn self_build_cli_rejects_rust_source_provider_without_cargo_free() {
    let err = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--rust-source-provider",
        "/tmp/rust-source-provider",
    ]))
    .unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("--cargo-free"));
    assert!(rendered.contains("required"));
}

#[test]
fn self_build_cli_rejects_fixed_point_without_cargo_free() {
    let err = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--fixed-point",
        "--out",
        "/tmp/mantle-out",
    ]))
    .unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("--cargo-free"));
    assert!(rendered.contains("required"));
}

#[test]
fn cargo_free_fixed_point_accepts_strict_hermetic_mode() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--fixed-point",
        "--strict-hermetic",
        "--out",
        "/tmp/mantle-fixed-point",
    ]))
    .expect("CLI parser test");

    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.cargo_free
        && sb.fixed_point
        && sb.strict_hermetic
        && !sb.impure));
}

#[test]
fn cargo_free_fixed_point_rejects_impure_mode() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--fixed-point",
        "--impure",
        "--out",
        "/tmp/mantle-fixed-point",
    ]))
    .expect("CLI parser test");
    let ctx = build_run_context(&args).expect("valid CLI state directory");
    let err = run_self_build_from_command(&ctx, &args.command).unwrap_err();

    assert!(err.to_string().contains("cannot be combined with legacy stage0/store self-build options"));
}

#[test]
fn cargo_free_fixed_point_rejects_legacy_options() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--cargo-free",
        "--fixed-point",
        "--out",
        "/tmp/mantle-fixed-point",
        "--jobs",
        "1",
    ]))
    .expect("CLI parser test");

    let err = run(args).unwrap_err();

    assert_eq!(
        err.to_string(),
        "error: build failed\n--cargo-free self-build cannot be combined with legacy stage0/store self-build options"
    );
}

#[test]
fn cargo_free_self_build_rejects_legacy_options() {
    let err = validate_cargo_free_legacy_self_build_args(CargoFreeLegacyOptions {
        jobs: Some(1),
        no_substitute: false,
        no_verify: false,
        signing_key: None,
        trusted_public_keys: &[],
        trust_unsigned: false,
        impure: false,
        no_host_tools: false,
        stage0_inventory: None,
        source_store_path: None,
        bootstrap_bwrap_path: None,
        bootstrap_busybox_path: None,
        offline_source_manifest_blake3: None,
        offline_source_state_dir: None,
    })
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "error: build failed\n--cargo-free self-build cannot be combined with legacy stage0/store self-build options"
    );
}

#[test]
fn no_host_tools_requires_stage0_inventory_before_host_bwrap_lookup() {
    let err = validate_stage0_inventory_args(true, None).unwrap_err();

    assert_eq!(
        err.to_string(),
        "error: build failed\n--no-host-tools requires --stage0-inventory <path> before any host bwrap lookup"
    );
}

#[test]
fn stage0_inventory_requires_no_host_tools_mode() {
    let path = Path::new("/tmp/stage0-inventory.ncl");
    let err = validate_stage0_inventory_args(false, Some(path)).unwrap_err();

    assert_eq!(err.to_string(), "error: build failed\n--stage0-inventory requires --no-host-tools");
}

#[test]
fn run_target_resolves_selectors_before_file_suffix() {
    let target = name_to_build_target(Some(".#foo.ncl"));
    assert!(matches!(target, project_build::BuildTarget::Selector(_)));
    assert!(!matches!(target, project_build::BuildTarget::File(_)));
}

#[test]
fn run_target_resolves_explicit_files_and_bare_packages() {
    assert!(matches!(name_to_build_target(Some("tool.ncl")), project_build::BuildTarget::File(_)));
    assert!(matches!(name_to_build_target(Some("./tool")), project_build::BuildTarget::File(_)));
    assert!(matches!(name_to_build_target(Some("tool")), project_build::BuildTarget::Selector(_)));
    assert!(matches!(name_to_build_target(None), project_build::BuildTarget::ProjectDefault));
}

#[test]
fn self_build_cli_accepts_reclaim_attempts_and_keep_cohorts() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "self-build",
        "--reclaim-attempts",
        "/tmp/source-built-runs",
        "--keep-cohorts",
        "2",
    ]))
    .expect("CLI parser test");
    assert!(matches!(&args.command, Command::SelfBuild(sb) if sb.reclaim_attempts.is_some() && sb.keep_cohorts == 2));
}

#[test]
fn parse_build_remote_flags_rejects_empty_remote_secret_profile_without_panicking() {
    let args = parse_args_with_cli_test_stack(Vec::from([
        "mantle",
        "build",
        "--builder",
        "foo",
        "--remote-secret-profile",
        "",
    ]))
    .expect("CLI parser test");

    let err = match parse_build_remote_flags(&args.command) {
        Ok(_) => panic!("empty --remote-secret-profile must fail validation"),
        Err(err) => err,
    };
    assert!(matches!(err, RunError::Build(_)));
    assert!(err.to_string().contains("--remote-secret-profile must not be empty"));
}
