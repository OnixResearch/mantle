//! Live multi-node loopback Iroh 1.5.0 QUIC end-to-end integration tests for:
//! - `/onix/mantle-remote-build/1` P2P build dispatch
//! - `/onix/store-blobs/1` Bao Merkle-verified CAS input/output streaming
//! - Target-triple (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`), live capacity, and Bao CAS
//!   warmth routing
//! - Signed `RemoteBuildReceiptV1` verification & second-client cache hit without re-execution
//! - Fail-closed negative tests: corrupted Bao chunk, tampered/expired/unauthorized/replayed
//!   admission capability, and wrong target-triple rejection.

use std::future::Future;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crunch_remote_core::p2p_protocol::P2pBuildRouteRequest;
use crunch_remote_core::p2p_protocol::P2pRouteDecision;
use crunch_remote_core::resource::Capacity;
use ed25519_dalek::SigningKey;
use iroh::Endpoint;
use iroh::RelayMode;
use iroh::SecretKey;
use iroh::endpoint::Connection;
use iroh::endpoint::presets;
use iroh::protocol::AcceptError;
use iroh::protocol::ProtocolHandler;
use iroh::protocol::Router;
use mantle_iroh_mesh::UnifiedMeshConfig;
use mantle_iroh_mesh::UnifiedMeshNode;
use mantle_iroh_mesh::blake3_hash_hex;
use mantle_iroh_mesh::remote_build_mesh::BuildCapabilitySpec;
use mantle_iroh_mesh::remote_build_mesh::BuildMeshClock;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildActionRequest;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionToken;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildBlobRef;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecFuture;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutionContext;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutor;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildMeshError;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildWorkerConfig;
use mantle_iroh_mesh::remote_build_mesh::SignedBuildCapabilityV1;
use mantle_iroh_mesh::remote_build_mesh::SignedCapabilityAdmissionVerifier;
use mantle_iroh_mesh::remote_build_mesh::compute_action_input_digest;
use mantle_iroh_mesh::remote_build_mesh::fetch_bao_verified_from_peer;
use mantle_iroh_mesh::rust_cache_mesh::MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION;
use mantle_iroh_mesh::rust_cache_mesh::RUST_CACHE_MESH_ALPN;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshCandidate;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshError;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshRequest;
use mantle_iroh_mesh::rust_cache_mesh::RustCacheMeshResponse;
use mantle_iroh_mesh::store_mesh::STORE_BLOBS_ALPN;
use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

const TEST_NOW_UNIX_S: u64 = 1_750_000_000;

struct DeterministicCountingExecutor {
    worker_label: String,
    executions: Arc<AtomicU64>,
}

impl RemoteBuildExecutor for DeterministicCountingExecutor {
    fn execute<'a>(
        &'a self,
        ctx: RemoteBuildExecutionContext,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>> {
        let label = self.worker_label.clone();
        let counter = Arc::clone(&self.executions);
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut combined = Vec::new();
            combined.extend_from_slice(label.as_bytes());
            combined.push(b'|');
            combined.extend_from_slice(ctx.target_triple.as_bytes());
            combined.push(b'|');
            for (name, bytes) in &ctx.verified_inputs {
                combined.extend_from_slice(name.as_bytes());
                combined.push(b'=');
                combined.extend_from_slice(bytes);
            }
            // Pad deterministically beyond 32 KiB so Bao output streaming crosses multiple 16 KiB chunk groups.
            let mut artifact = Vec::with_capacity(48 * 1024 + combined.len());
            artifact.extend_from_slice(&combined);
            for i in 0usize..(48 * 1024) {
                artifact.push(((i.wrapping_mul(29) ^ combined.len()) & 0xff) as u8);
            }
            Ok(vec![("out.rlib".to_owned(), artifact)])
        })
    }
}

fn loopback_config() -> UnifiedMeshConfig {
    UnifiedMeshConfig {
        bind_port: Some(0),
        store_config: StoreMeshConfig::loopback(),
    }
}

fn make_capability(
    issuer: &SigningKey,
    holder: iroh::EndpointId,
    worker: iroh::EndpointId,
    targets: &[&str],
    cpu_limit: u32,
    not_before: u64,
    expires: u64,
    nonce_byte: u8,
) -> RemoteBuildAdmissionToken {
    let cap = SignedBuildCapabilityV1::sign(issuer, BuildCapabilitySpec {
        holder_endpoint_id: holder,
        worker_endpoint_id: worker,
        allowed_targets: targets.iter().map(|t| (*t).to_owned()).collect(),
        max_capacity: Capacity {
            cpu_units: cpu_limit,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            scratch_bytes: 16 * 1024 * 1024 * 1024,
        },
        action_digest_scope: None,
        not_before_unix_s: not_before,
        expires_unix_s: expires,
        nonce: [nonce_byte; 32],
    })
    .expect("sign capability");
    RemoteBuildAdmissionToken::SignedCapabilityV1 { capability: cap }
}

#[tokio::test]
async fn live_multi_node_p2p_build_routing_bao_cas_and_second_client_cache_hit() {
    let issuer_key = SigningKey::from_bytes(&[42u8; 32]);

    let key_a = SecretKey::generate();
    let key_b_x86 = SecretKey::generate();
    let key_b_arm = SecretKey::generate();
    let key_c = SecretKey::generate();

    let policy = StoreMeshPeerPolicy::from_endpoint_ids([
        key_a.public(),
        key_b_x86.public(),
        key_b_arm.public(),
        key_c.public(),
    ])
    .expect("fleet allowlist");

    let x86_exec_count = Arc::new(AtomicU64::new(0));
    let arm_exec_count = Arc::new(AtomicU64::new(0));

    let node_a = UnifiedMeshNode::bind_with_secret_key(key_a.clone(), loopback_config(), policy.clone())
        .await
        .expect("bind coordinator A");

    let node_c = UnifiedMeshNode::bind_with_secret_key(key_c.clone(), loopback_config(), policy.clone())
        .await
        .expect("bind client C");

    let x86_admission = Arc::new(
        SignedCapabilityAdmissionVerifier::new(key_b_x86.public(), [issuer_key.verifying_key()])
            .expect("x86 admission verifier"),
    );
    let worker_x86 = UnifiedMeshNode::bind_with_remote_build(
        key_b_x86.clone(),
        loopback_config(),
        policy.clone(),
        RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 8,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                scratch_bytes: 32 * 1024 * 1024 * 1024,
            },
            admission: x86_admission,
            executor: Arc::new(DeterministicCountingExecutor {
                worker_label: "aspen2-x86".to_owned(),
                executions: Arc::clone(&x86_exec_count),
            }),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(20),
            max_concurrent_streams: 16,
        },
    )
    .await
    .expect("bind x86 worker");

    let arm_admission = Arc::new(
        SignedCapabilityAdmissionVerifier::new(key_b_arm.public(), [issuer_key.verifying_key()])
            .expect("arm admission verifier"),
    );
    let worker_arm = UnifiedMeshNode::bind_with_remote_build(
        key_b_arm.clone(),
        loopback_config(),
        policy.clone(),
        RemoteBuildWorkerConfig {
            supported_targets: vec!["aarch64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 12,
                memory_bytes: 32 * 1024 * 1024 * 1024,
                scratch_bytes: 64 * 1024 * 1024 * 1024,
            },
            admission: arm_admission,
            executor: Arc::new(DeterministicCountingExecutor {
                worker_label: "britton-mac-pro-arm64".to_owned(),
                executions: Arc::clone(&arm_exec_count),
            }),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(20),
            max_concurrent_streams: 16,
        },
    )
    .await
    .expect("bind arm64 worker");

    // 1. Publish a 40 KiB source input blob on Coordinator Node A's Bao CAS.
    let src_input: Vec<u8> = (0..(40 * 1024)).map(|i| ((i * 17) & 0xff) as u8).collect();
    let src_hex = node_a.publish_cas_blob(src_input.clone()).await.expect("publish input blob on Node A");
    let input_ref = RemoteBuildBlobRef {
        name: "src/lib.rs".to_owned(),
        blake3_hex: mantle_iroh_mesh::Blake3Hex::parse(&src_hex).expect("canonical blake3 hex"),
        size_bytes: src_input.len() as u64,
    };

    let worker_addrs = vec![worker_x86.endpoint_addr(), worker_arm.endpoint_addr()];
    let client_a = node_a.remote_build_client();

    // 2. Route & execute an x86_64-linux action from Node A -> Worker B (x86_64-linux).
    let x86_args = vec!["rustc".to_owned(), "--crate-type=rlib".to_owned()];
    let x86_input_digest =
        compute_action_input_digest("crate-core-x86", "x86_64-linux", &x86_args, std::slice::from_ref(&input_ref));
    let (selected_x86_addr, x86_decision) = client_a
        .select_worker_for_action(
            &worker_addrs,
            &P2pBuildRouteRequest {
                target_triple: "x86_64-linux".to_owned(),
                requested_cpu_units: 2,
                requested_memory_bytes: 1024 * 1024,
                requested_scratch_bytes: 1024 * 1024,
                required_input_digests: vec![src_hex.clone()],
                excluded_workers: Vec::new(),
            },
            &x86_input_digest,
        )
        .await
        .expect("route x86_64-linux");
    assert_eq!(selected_x86_addr.id, worker_x86.endpoint_id());
    assert!(matches!(x86_decision, P2pRouteDecision::Selected { .. }));

    let req_x86 = RemoteBuildActionRequest {
        action_id: "crate-core-x86".to_owned(),
        input_digest: x86_input_digest.clone(),
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 2,
        requested_memory_bytes: 1024 * 1024,
        requested_scratch_bytes: 1024 * 1024,
        command_args: x86_args.clone(),
        inputs: vec![input_ref.clone()],
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker_x86.endpoint_id(),
            &["x86_64-linux"],
            4,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            1,
        ),
    };
    let outcome_a = client_a
        .submit_build_verified(&selected_x86_addr, req_x86)
        .await
        .expect("submit x86_64-linux build");
    assert!(!outcome_a.receipt.cache_hit);
    assert_eq!(outcome_a.receipt.worker_node_id, worker_x86.endpoint_id().to_string());
    assert_eq!(outcome_a.receipt.target_triple, "x86_64-linux");
    assert_eq!(x86_exec_count.load(Ordering::SeqCst), 1);
    assert_eq!(arm_exec_count.load(Ordering::SeqCst), 0);
    assert_eq!(outcome_a.outputs.len(), 1);
    assert_eq!(outcome_a.outputs[0].0, "out.rlib");
    assert!(outcome_a.outputs[0].1.starts_with(b"aspen2-x86|x86_64-linux|"));

    // 3. Route & execute an aarch64-linux action from Node A -> Worker B2 (`britton-mac-pro`).
    let arm_args = vec!["rustc".to_owned(), "--target=aarch64-unknown-linux-gnu".to_owned()];
    let arm_input_digest =
        compute_action_input_digest("crate-core-arm64", "aarch64-linux", &arm_args, std::slice::from_ref(&input_ref));
    let (selected_arm_addr, _) = client_a
        .select_worker_for_action(
            &worker_addrs,
            &P2pBuildRouteRequest {
                target_triple: "aarch64-linux".to_owned(),
                requested_cpu_units: 2,
                requested_memory_bytes: 1024 * 1024,
                requested_scratch_bytes: 1024 * 1024,
                required_input_digests: vec![src_hex.clone()],
                excluded_workers: Vec::new(),
            },
            &arm_input_digest,
        )
        .await
        .expect("route aarch64-linux");
    assert_eq!(selected_arm_addr.id, worker_arm.endpoint_id());

    let req_arm = RemoteBuildActionRequest {
        action_id: "crate-core-arm64".to_owned(),
        input_digest: arm_input_digest,
        target_triple: "aarch64-linux".to_owned(),
        requested_cpu_units: 2,
        requested_memory_bytes: 1024 * 1024,
        requested_scratch_bytes: 1024 * 1024,
        command_args: arm_args,
        inputs: vec![input_ref.clone()],
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker_arm.endpoint_id(),
            &["aarch64-linux"],
            4,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            2,
        ),
    };
    let outcome_arm = client_a
        .submit_build_verified(&selected_arm_addr, req_arm)
        .await
        .expect("submit aarch64-linux build");
    assert!(!outcome_arm.receipt.cache_hit);
    assert_eq!(outcome_arm.receipt.worker_node_id, worker_arm.endpoint_id().to_string());
    assert_eq!(outcome_arm.receipt.target_triple, "aarch64-linux");
    assert_eq!(arm_exec_count.load(Ordering::SeqCst), 1);
    assert!(outcome_arm.outputs[0].1.starts_with(b"britton-mac-pro-arm64|aarch64-linux|"));

    // 4. Node C (second client) requests the exact same x86_64-linux build key -> hits the verified
    //    remote cache without re-executing!
    let client_c = node_c.remote_build_client();
    let req_c = RemoteBuildActionRequest {
        action_id: "crate-core-x86".to_owned(),
        input_digest: x86_input_digest,
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 2,
        requested_memory_bytes: 1024 * 1024,
        requested_scratch_bytes: 1024 * 1024,
        command_args: x86_args,
        inputs: vec![input_ref],
        requester_addr: node_c.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_c.endpoint_id(),
            worker_x86.endpoint_id(),
            &["x86_64-linux"],
            4,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            3,
        ),
    };
    let outcome_c = client_c
        .submit_build_verified(&selected_x86_addr, req_c)
        .await
        .expect("Node C verified remote cache hit");
    assert!(outcome_c.receipt.cache_hit, "second client must hit verified remote cache");
    assert_eq!(x86_exec_count.load(Ordering::SeqCst), 1, "build executor must not re-run on cache hit");
    assert_eq!(outcome_c.receipt.output_digest, outcome_a.receipt.output_digest);
    assert_eq!(outcome_c.outputs, outcome_a.outputs);

    // 5. Wrong target triple (`aarch64-darwin`) is NEVER selected when no Darwin worker exists.
    let no_darwin = client_a
        .select_worker_for_action(
            &worker_addrs,
            &P2pBuildRouteRequest {
                target_triple: "aarch64-darwin".to_owned(),
                requested_cpu_units: 1,
                requested_memory_bytes: 1024,
                requested_scratch_bytes: 1024,
                required_input_digests: Vec::new(),
                excluded_workers: Vec::new(),
            },
            &blake3_hash_hex(b"darwin-only-action"),
        )
        .await
        .expect_err("wrong target triple must not select x86/arm-linux worker");
    assert!(matches!(no_darwin, RemoteBuildMeshError::NoCompatibleWorker { .. }));

    node_a.shutdown().await;
    node_c.shutdown().await;
    worker_x86.shutdown().await;
    worker_arm.shutdown().await;
}

#[tokio::test]
async fn negative_admission_tokens_and_wrong_target_fail_closed_with_zero_executions() {
    let issuer_key = SigningKey::from_bytes(&[7u8; 32]);
    let rogue_issuer = SigningKey::from_bytes(&[99u8; 32]);

    let key_a = SecretKey::generate();
    let key_b = SecretKey::generate();
    let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_a.public(), key_b.public()]).expect("policy");
    let exec_count = Arc::new(AtomicU64::new(0));

    let node_a = UnifiedMeshNode::bind_with_secret_key(key_a.clone(), loopback_config(), policy.clone())
        .await
        .expect("bind client");
    let admission = Arc::new(
        SignedCapabilityAdmissionVerifier::new(key_b.public(), [issuer_key.verifying_key()]).expect("verifier"),
    );
    let worker_b = UnifiedMeshNode::bind_with_remote_build(
        key_b.clone(),
        loopback_config(),
        policy.clone(),
        RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 8,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                scratch_bytes: 32 * 1024 * 1024 * 1024,
            },
            admission,
            executor: Arc::new(DeterministicCountingExecutor {
                worker_label: "worker-b".to_owned(),
                executions: Arc::clone(&exec_count),
            }),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(15),
            max_concurrent_streams: 16,
        },
    )
    .await
    .expect("bind worker");

    let client = node_a.remote_build_client();
    let worker_addr = worker_b.endpoint_addr();
    let args = vec!["rustc".to_owned(), "--crate-name=demo".to_owned()];
    let input_digest = compute_action_input_digest("neg-action", "x86_64-linux", &args, &[]);

    // 1. Expired capability fails closed.
    let expired = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest: input_digest.clone(),
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args.clone(),
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker_b.endpoint_id(),
            &["x86_64-linux"],
            4,
            TEST_NOW_UNIX_S - 600,
            TEST_NOW_UNIX_S - 1,
            10,
        ),
    };
    let err = client
        .submit_build_verified(&worker_addr, expired)
        .await
        .expect_err("expired capability must fail closed");
    assert!(matches!(err, RemoteBuildMeshError::AdmissionDenied { .. }), "{err}");

    // 2. Untrusted issuer fails closed.
    let untrusted = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest: input_digest.clone(),
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args.clone(),
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &rogue_issuer,
            node_a.endpoint_id(),
            worker_b.endpoint_id(),
            &["x86_64-linux"],
            4,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            11,
        ),
    };
    let err = client
        .submit_build_verified(&worker_addr, untrusted)
        .await
        .expect_err("untrusted issuer must fail closed");
    assert!(matches!(err, RemoteBuildMeshError::AdmissionDenied { .. }), "{err}");

    // 3. Tampered signature fails closed.
    let mut tampered_cap = match make_capability(
        &issuer_key,
        node_a.endpoint_id(),
        worker_b.endpoint_id(),
        &["x86_64-linux"],
        4,
        TEST_NOW_UNIX_S - 60,
        TEST_NOW_UNIX_S + 300,
        12,
    ) {
        RemoteBuildAdmissionToken::SignedCapabilityV1 { capability } => capability,
        RemoteBuildAdmissionToken::AttenuatedUcan { .. } => unreachable!(),
    };
    tampered_cap.max_cpu_units = 64;
    let tampered = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest: input_digest.clone(),
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args.clone(),
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: RemoteBuildAdmissionToken::SignedCapabilityV1 {
            capability: tampered_cap,
        },
    };
    let err = client
        .submit_build_verified(&worker_addr, tampered)
        .await
        .expect_err("tampered capability must fail closed");
    assert!(matches!(err, RemoteBuildMeshError::AdmissionDenied { .. }), "{err}");

    // 4. Over-privileged capacity request (requests 8 CPUs when token caps at 2 CPUs) fails closed.
    let over_priv = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest: input_digest.clone(),
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 8,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args.clone(),
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker_b.endpoint_id(),
            &["x86_64-linux"],
            2,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            13,
        ),
    };
    let err = client
        .submit_build_verified(&worker_addr, over_priv)
        .await
        .expect_err("over-privileged capacity request must fail closed");
    assert!(matches!(err, RemoteBuildMeshError::AdmissionDenied { .. }), "{err}");

    // 5. Direct submission for wrong target triple fails closed with TargetMismatch.
    let wrong_target_digest = compute_action_input_digest("neg-action", "aarch64-darwin", &args, &[]);
    let wrong_target = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest: wrong_target_digest,
        target_triple: "aarch64-darwin".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args.clone(),
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker_b.endpoint_id(),
            &["aarch64-darwin"],
            4,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            14,
        ),
    };
    let err = client
        .submit_build_verified(&worker_addr, wrong_target)
        .await
        .expect_err("wrong target triple must fail closed");
    assert!(matches!(err, RemoteBuildMeshError::TargetMismatch { .. }), "{err}");

    // Zero executions must have happened across all negative attempts!
    assert_eq!(exec_count.load(Ordering::SeqCst), 0);

    // 6. Replay check: one valid capability succeeds once, replaying the exact same nonce fails closed.
    let valid_token = make_capability(
        &issuer_key,
        node_a.endpoint_id(),
        worker_b.endpoint_id(),
        &["x86_64-linux"],
        4,
        TEST_NOW_UNIX_S - 60,
        TEST_NOW_UNIX_S + 300,
        15,
    );
    let valid_req = RemoteBuildActionRequest {
        action_id: "neg-action".to_owned(),
        input_digest,
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args,
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: valid_token,
    };
    let _ = client.submit_build_verified(&worker_addr, valid_req.clone()).await.expect("first use succeeds");
    let replay_err = client
        .submit_build_verified(&worker_addr, valid_req)
        .await
        .expect_err("replayed nonce must fail closed");
    assert!(matches!(replay_err, RemoteBuildMeshError::AdmissionDenied { .. }), "{replay_err}");
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);

    node_a.shutdown().await;
    worker_b.shutdown().await;
}

/// Malicious `/onix/store-blobs/1` peer that serves a corrupted Bao chunk byte.
#[derive(Clone, Debug)]
struct CorruptedBaoBlobsProtocol {
    corrupted_size: u64,
    corrupted_chunk: Vec<u8>,
}

impl ProtocolHandler for CorruptedBaoBlobsProtocol {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let mut req_buf = [0u8; 256];
            let _ = recv.read(&mut req_buf).await;
            // Send valid-looking 8-byte LE size prefix followed by corrupted payload bytes
            // whose BLAKE3/Bao root hash will NEVER match the requested root hash.
            let _ = send.write_all(&self.corrupted_size.to_le_bytes()).await;
            let _ = send.write_all(&self.corrupted_chunk).await;
            let _ = send.finish();
            let _ = send.stopped().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn corrupted_bao_output_chunk_fails_closed_over_live_iroh_quic() {
    let client_key = SecretKey::generate();
    let rogue_key = SecretKey::generate();
    let policy = StoreMeshPeerPolicy::from_endpoint_ids([client_key.public(), rogue_key.public()]).expect("policy");

    let client_node = UnifiedMeshNode::bind_with_secret_key(client_key, loopback_config(), policy.clone())
        .await
        .expect("bind client node");

    let good_payload: Vec<u8> = (0..(32 * 1024)).map(|i| (i % 199) as u8).collect();
    let expected_hex = blake3_hash_hex(&good_payload);
    let mut poisoned = good_payload.clone();
    poisoned[16 * 1024 + 42] ^= 0xFF;

    let rogue_endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(rogue_key)
        .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .expect("bind loopback")
        .bind()
        .await
        .expect("bind rogue endpoint");
    let rogue_router = Router::builder(rogue_endpoint.clone())
        .accept(STORE_BLOBS_ALPN, CorruptedBaoBlobsProtocol {
            corrupted_size: poisoned.len() as u64,
            corrupted_chunk: poisoned,
        })
        .spawn();

    let lookup = iroh::address_lookup::memory::MemoryLookup::new();
    let err = fetch_bao_verified_from_peer(
        client_node.endpoint(),
        client_node.policy(),
        &lookup,
        &rogue_endpoint.addr(),
        &expected_hex,
        64 * 1024,
        Duration::from_secs(10),
    )
    .await
    .expect_err("corrupted Bao chunk must fail closed");
    assert!(
        matches!(err, RemoteBuildMeshError::BaoVerificationFailed { .. }),
        "expected BaoVerificationFailed, got {err:?}"
    );

    let _ = rogue_router.shutdown().await;
    rogue_endpoint.close().await;
    client_node.shutdown().await;
}

#[tokio::test]
async fn bao_cas_warmth_prefers_warm_worker_over_higher_cpu_cold_worker() {
    let issuer_key = SigningKey::from_bytes(&[88u8; 32]);
    let key_coord = SecretKey::generate();
    let key_cold_fast = SecretKey::generate();
    let key_warm_smaller = SecretKey::generate();

    let policy =
        StoreMeshPeerPolicy::from_endpoint_ids([key_coord.public(), key_cold_fast.public(), key_warm_smaller.public()])
            .expect("policy");

    let coord = UnifiedMeshNode::bind_with_secret_key(key_coord, loopback_config(), policy.clone())
        .await
        .expect("bind coord");

    let cold_worker = UnifiedMeshNode::bind_with_remote_build(
        key_cold_fast.clone(),
        loopback_config(),
        policy.clone(),
        RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 32,
                memory_bytes: 64 * 1024 * 1024 * 1024,
                scratch_bytes: 64 * 1024 * 1024 * 1024,
            },
            admission: Arc::new(
                SignedCapabilityAdmissionVerifier::new(key_cold_fast.public(), [issuer_key.verifying_key()])
                    .expect("cold verifier"),
            ),
            executor: Arc::new(DeterministicCountingExecutor {
                worker_label: "cold-fast".to_owned(),
                executions: Arc::new(AtomicU64::new(0)),
            }),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(15),
            max_concurrent_streams: 16,
        },
    )
    .await
    .expect("bind cold worker");

    let warm_worker = UnifiedMeshNode::bind_with_remote_build(
        key_warm_smaller.clone(),
        loopback_config(),
        policy.clone(),
        RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 8,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                scratch_bytes: 16 * 1024 * 1024 * 1024,
            },
            admission: Arc::new(
                SignedCapabilityAdmissionVerifier::new(key_warm_smaller.public(), [issuer_key.verifying_key()])
                    .expect("warm verifier"),
            ),
            executor: Arc::new(DeterministicCountingExecutor {
                worker_label: "warm-smaller".to_owned(),
                executions: Arc::new(AtomicU64::new(0)),
            }),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(15),
            max_concurrent_streams: 16,
        },
    )
    .await
    .expect("bind warm worker");

    let shared_blob = vec![0x5Au8; 20 * 1024];
    let warm_hex = warm_worker.remote_build_handler().seed_warm_blob(shared_blob).await.expect("seed warm blob");

    let client = coord.remote_build_client();
    let (selected, decision) = client
        .select_worker_for_action(
            &[cold_worker.endpoint_addr(), warm_worker.endpoint_addr()],
            &P2pBuildRouteRequest {
                target_triple: "x86_64-linux".to_owned(),
                requested_cpu_units: 4,
                requested_memory_bytes: 1024 * 1024,
                requested_scratch_bytes: 1024 * 1024,
                required_input_digests: vec![warm_hex],
                excluded_workers: Vec::new(),
            },
            &blake3_hash_hex(b"warmth-test-action"),
        )
        .await
        .expect("select warm worker");

    assert_eq!(selected.id, warm_worker.endpoint_id());
    assert_eq!(decision, P2pRouteDecision::Selected {
        worker_node_id: warm_worker.endpoint_id().to_string(),
        warm_input_matches: 1,
        warm_output_cached: false,
    });

    coord.shutdown().await;
    cold_worker.shutdown().await;
    warm_worker.shutdown().await;
}

/// Executor intentionally returning duplicate output names to test B5 server-side fail-closed
/// guard.
struct DuplicateOutputExecutor;

impl RemoteBuildExecutor for DuplicateOutputExecutor {
    fn execute<'a>(&'a self, _ctx: RemoteBuildExecutionContext) -> RemoteBuildExecFuture<'a> {
        Box::pin(async move {
            Ok(vec![
                ("libdup.rlib".to_owned(), b"first-copy".to_vec()),
                ("libdup.rlib".to_owned(), b"second-copy".to_vec()),
            ])
        })
    }
}

#[tokio::test]
async fn duplicate_output_names_fail_closed_on_live_worker_and_client() {
    let issuer_key = SigningKey::from_bytes(&[71u8; 32]);
    let key_a = SecretKey::generate();
    let key_worker = SecretKey::generate();
    let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_a.public(), key_worker.public()]).expect("policy");

    let node_a = UnifiedMeshNode::bind_with_secret_key(key_a.clone(), loopback_config(), policy.clone())
        .await
        .expect("bind A");
    let worker = UnifiedMeshNode::bind_with_remote_build(
        key_worker.clone(),
        loopback_config(),
        policy,
        RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 4,
                memory_bytes: 1024 * 1024 * 1024,
                scratch_bytes: 1024 * 1024 * 1024,
            },
            admission: Arc::new(
                SignedCapabilityAdmissionVerifier::new(key_worker.public(), [issuer_key.verifying_key()])
                    .expect("verifier"),
            ),
            executor: Arc::new(DuplicateOutputExecutor),
            clock: BuildMeshClock::fixed(TEST_NOW_UNIX_S),
            rpc_timeout: Duration::from_secs(15),
            max_concurrent_streams: 8,
        },
    )
    .await
    .expect("bind worker");

    let args = vec!["rustc".to_owned()];
    let input_digest = compute_action_input_digest("dup-out-action", "x86_64-linux", &args, &[]);
    let req = RemoteBuildActionRequest {
        action_id: "dup-out-action".to_owned(),
        input_digest,
        target_triple: "x86_64-linux".to_owned(),
        requested_cpu_units: 1,
        requested_memory_bytes: 1024,
        requested_scratch_bytes: 1024,
        command_args: args,
        inputs: Vec::new(),
        requester_addr: node_a.endpoint_addr(),
        admission_token: make_capability(
            &issuer_key,
            node_a.endpoint_id(),
            worker.endpoint_id(),
            &["x86_64-linux"],
            2,
            TEST_NOW_UNIX_S - 60,
            TEST_NOW_UNIX_S + 300,
            91,
        ),
    };
    let err = node_a
        .remote_build_client()
        .submit_build_verified(&worker.endpoint_addr(), req)
        .await
        .expect_err("duplicate output names must fail closed");
    assert!(
        matches!(err, RemoteBuildMeshError::RemoteFailed { ref code, .. } if code == "duplicate-output-name"),
        "expected duplicate-output-name denial, got {err}"
    );

    node_a.shutdown().await;
    worker.shutdown().await;
}

#[tokio::test]
async fn rust_cache_publish_object_streams_over_five_mib_binary_without_json_blowup() {
    let key_hub = SecretKey::generate();
    let key_pub = SecretKey::generate();
    let key_sub = SecretKey::generate();
    let policy =
        StoreMeshPeerPolicy::from_endpoint_ids([key_hub.public(), key_pub.public(), key_sub.public()]).expect("policy");

    let hub = UnifiedMeshNode::bind_with_secret_key(key_hub, loopback_config(), policy.clone())
        .await
        .expect("bind hub");
    let publisher = UnifiedMeshNode::bind_with_secret_key(key_pub, loopback_config(), policy.clone())
        .await
        .expect("bind publisher");
    let subscriber = UnifiedMeshNode::bind_with_secret_key(key_sub, loopback_config(), policy)
        .await
        .expect("bind subscriber");

    // 6 MiB payload: previously would have expanded to ~21 MiB as a JSON number array and failed
    // with FrameTooLarge (>16 MiB). Raw binary framing streams it cleanly and verifies via Bao CAS.
    let large_payload: Vec<u8> = (0usize..(6 * 1024 * 1024)).map(|i| ((i.wrapping_mul(31)) ^ 0x5A) as u8).collect();
    let object_hex = blake3_hash_hex(&large_payload);
    let object_ref = format!("mantle-shared-rust-object://blake3/{object_hex}");

    publisher
        .rust_cache_client()
        .publish_object(&hub.endpoint_addr(), &object_ref, large_payload.clone())
        .await
        .expect("6 MiB object publishes via raw binary framing");

    let fetched = subscriber
        .rust_cache_client()
        .fetch_object_bao_verified(&hub.endpoint_addr(), &object_ref, 8 * 1024 * 1024)
        .await
        .expect("6 MiB object fetches with Bao Merkle verification");
    assert_eq!(fetched.len(), large_payload.len());
    assert_eq!(fetched, large_payload);

    subscriber.shutdown().await;
    publisher.shutdown().await;
    hub.shutdown().await;
}

/// Malicious `/onix/rust-cache/1` peer returning unbounded candidate/attestation vectors to test
/// B3 fail-closed client bounds.
#[derive(Clone, Debug)]
struct ExcessiveRustCachePeer;

impl ProtocolHandler for ExcessiveRustCachePeer {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            return Ok(());
        };
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            return Ok(());
        }
        let req_len = u32::from_be_bytes(len_buf) as usize;
        let mut req_buf = vec![0u8; req_len];
        if recv.read_exact(&mut req_buf).await.is_err() {
            return Ok(());
        }
        let Ok(req) = serde_json::from_slice::<RustCacheMeshRequest>(&req_buf) else {
            return Ok(());
        };
        let response = match req {
            RustCacheMeshRequest::Lookup { action_ref, .. } => {
                // Return 5 candidates even if caller requested max_candidates = 2.
                let candidates = (0..5usize)
                    .map(|idx| RustCacheMeshCandidate {
                        schema: "mantle-shared-rust-candidate-v1".to_owned(),
                        action_ref: action_ref.clone(),
                        envelope_ref: format!("mantle-shared-rust-envelope://blake3/{idx:064x}"),
                        result_ref: format!("mantle-rust-result://blake3/{idx:064x}"),
                    })
                    .collect();
                RustCacheMeshResponse::Candidates { candidates }
            }
            RustCacheMeshRequest::FetchQuorumAttestations { .. } => {
                // Return MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION + 1 items.
                let attestations_json = (0..=MAX_RUST_CACHE_ATTESTATIONS_PER_ACTION)
                    .map(|idx| format!(r#"{{"idx":{idx}}}"#).into_bytes())
                    .collect();
                RustCacheMeshResponse::QuorumAttestations { attestations_json }
            }
            _ => RustCacheMeshResponse::Denied {
                reason: "unsupported".to_owned(),
            },
        };
        let payload = serde_json::to_vec(&response).expect("encode malicious response");
        let len_u32 = u32::try_from(payload.len()).expect("len u32");
        let _ = send.write_all(&len_u32.to_be_bytes()).await;
        let _ = send.write_all(&payload).await;
        let _ = send.finish();
        let _ = send.stopped().await;
        Ok(())
    }
}

#[tokio::test]
async fn rust_cache_client_rejects_excessive_candidates_and_attestations_fail_closed() {
    let key_malicious = SecretKey::generate();
    let key_client = SecretKey::generate();
    let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_malicious.public(), key_client.public()]).expect("policy");

    let malicious_ep = Endpoint::builder(presets::N0)
        .secret_key(key_malicious)
        .relay_mode(RelayMode::Disabled)
        .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .expect("bind addr")
        .bind()
        .await
        .expect("bind malicious ep");
    let malicious_router = Router::builder(malicious_ep).accept(RUST_CACHE_MESH_ALPN, ExcessiveRustCachePeer).spawn();
    let malicious_addr = malicious_router.endpoint().addr();

    let client_node = UnifiedMeshNode::bind_with_secret_key(key_client, loopback_config(), policy)
        .await
        .expect("bind client");
    let client = client_node.rust_cache_client();

    let action_hex = "a".repeat(64);
    let action_ref = format!("mantle-rust-action://blake3/{action_hex}");
    let cand_err = client
        .lookup_candidates(&malicious_addr, &action_ref, 2)
        .await
        .expect_err("excessive candidates must fail closed");
    assert!(matches!(cand_err, RustCacheMeshError::ProtocolError { .. }), "{cand_err}");

    let att_err = client
        .fetch_quorum_attestations(&malicious_addr, &action_hex)
        .await
        .expect_err("excessive attestations must fail closed");
    assert!(matches!(att_err, RustCacheMeshError::ProtocolError { .. }), "{att_err}");

    client_node.shutdown().await;
    let _ = malicious_router.shutdown().await;
}
