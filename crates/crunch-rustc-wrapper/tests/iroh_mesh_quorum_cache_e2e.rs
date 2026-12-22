//! Live multi-node Iroh 1.5.0 QUIC end-to-end tests for shared quorum
//! `crunch-rustc-wrapper` cache lookup, Bao-verified `.rlib`/`.rmeta` object
//! streaming, Ed25519 signature verification, and quorum attestation sync.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crunch_rust_cache::PublishRequest;
use crunch_rust_cache::RustCache;
use crunch_rust_cache::quorum::BuilderAttestationPayload;
use crunch_rust_cache::quorum::QuorumEvaluationOutcome;
use crunch_rust_cache::quorum::QuorumPromotionPolicy;
use crunch_rust_cache::quorum::RUST_BUILDER_ATTESTATION_SCHEMA;
use crunch_rust_cache::quorum::TrustedBuilderKey;
use crunch_rust_cache::quorum::sign_builder_attestation;
use crunch_rust_cache::shared::RustResultSource;
use crunch_rust_cache::shared::SHARED_CACHE_HIT;
use crunch_rust_cache::shared::SharedPublishRequest;
use crunch_rust_cache::shared::SharedRestoreRequest;
use crunch_rust_cache::shared::SharedRustCachePolicy;
use crunch_rust_cache_core::LocalCachePolicy;
use crunch_rust_cache_core::RUST_ACTION_REF_PREFIX;
use crunch_rust_cache_core::RustBuildFact;
use crunch_rust_cache_core::RustSemanticArgument;
use crunch_rust_cache_core::RustUnitAction;
use crunch_rust_cache_core::RustUnitActionInput;
use crunch_rust_cache_core::canonical_rust_action;
use crunch_rust_cache_core::shared::RustResultProducerIdentity;
use crunch_rust_cache_core::shared::RustResultTrustPolicy;
use crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA;
use crunch_rust_cache_core::shared::TrustedRustResultKey;
use crunch_rustc_wrapper::iroh_mesh_cache::IrohMeshRustResultSource;
use crunch_rustc_wrapper::iroh_mesh_cache::iroh_mesh_source_id;
use crunch_rustc_wrapper::iroh_mesh_cache::parse_iroh_mesh_endpoint;
use crunch_rustc_wrapper::iroh_mesh_cache::publish_quorum_attestation_to_mesh;
use crunch_rustc_wrapper::iroh_mesh_cache::sync_quorum_attestations_from_mesh;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use ed25519_dalek::SigningKey;
use iroh::SecretKey;
use mantle_iroh_mesh::UnifiedMeshConfig;
use mantle_iroh_mesh::UnifiedMeshNode;
use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

fn loopback_mesh_config() -> UnifiedMeshConfig {
    UnifiedMeshConfig {
        bind_port: Some(0),
        store_config: StoreMeshConfig::loopback(),
    }
}

async fn open_test_rust_cache(root: &Path) -> RustCache {
    let state_dir = root.join("state");
    let store_dir = root.join("store");
    fs::create_dir_all(&state_dir).expect("create state dir");
    fs::create_dir_all(&store_dir).expect("create store dir");
    RustCache::open_async(StoreConfig::new(StoreBackend::Snix, state_dir, store_dir, "/mantle/store".to_owned()))
        .await
        .expect("open RustCache")
}

fn sample_rustc_action(tag: &str) -> RustUnitAction {
    let digest = blake3::hash(tag.as_bytes()).to_hex().to_string();
    canonical_rust_action(RustUnitActionInput {
        unit_id: format!("unit-{tag}"),
        package_id: format!("pkg-{tag}"),
        crate_name: "mantle_quorum_crate".to_owned(),
        target_kind: "lib".to_owned(),
        execution_kind: "target".to_owned(),
        host_triple: "x86_64-unknown-linux-gnu".to_owned(),
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
        profile: "release".to_owned(),
        mode: "build".to_owned(),
        features: Vec::new(),
        source_digest_blake3: digest.clone(),
        compiler_digest_blake3: digest.clone(),
        compiler_version_digest_blake3: digest.clone(),
        toolchain_closure_digest_blake3: digest.clone(),
        execution_platform_digest_blake3: digest.clone(),
        semantic_arguments: vec![RustSemanticArgument {
            value: "--crate-type=rlib".to_owned(),
            contains_absolute_path: false,
            absolute_paths_classified: false,
        }],
        admitted_environment: BTreeMap::new(),
        dependency_artifacts: Vec::new(),
        host_artifacts: Vec::new(),
        build_script_facts: vec![RustBuildFact {
            name: "none".to_owned(),
            value_digest_blake3: digest.clone(),
        }],
        native_link_facts: Vec::new(),
        compiler_policy_digest_blake3: digest,
    })
    .expect("canonical rust action")
}

fn local_policy() -> LocalCachePolicy {
    LocalCachePolicy {
        reads_enabled: true,
        writes_enabled: true,
        ..LocalCachePolicy::default()
    }
}

fn shared_policy() -> SharedRustCachePolicy {
    SharedRustCachePolicy {
        reads_enabled: true,
        publishes_enabled: true,
        ..SharedRustCachePolicy::default()
    }
}

fn trust_policy_for(signer_name: &str, key: &SigningKey) -> RustResultTrustPolicy {
    RustResultTrustPolicy {
        schema: SHARED_RUST_TRUST_POLICY_SCHEMA.to_owned(),
        policy_id: "fleet-rust-cache-trust-v1".to_owned(),
        accepted_producer_policy_ids: vec!["fleet-worker-policy-v1".to_owned()],
        trusted_keys: vec![TrustedRustResultKey {
            signer_name: signer_name.to_owned(),
            verifier_key_hex: data_encoding::HEXLOWER.encode(key.verifying_key().as_bytes()),
        }],
    }
}

fn quorum_policy_two_builders(key_a: &SigningKey, key_b: &SigningKey) -> QuorumPromotionPolicy {
    QuorumPromotionPolicy {
        min_distinct_builders: 2,
        require_abi_cutoff_digest: false,
        trusted_builders: vec![
            TrustedBuilderKey {
                builder_id: "aspen2".to_owned(),
                key_id: "aspen2-ed25519-1".to_owned(),
                public_key_hex: data_encoding::HEXLOWER.encode(key_a.verifying_key().as_bytes()),
            },
            TrustedBuilderKey {
                builder_id: "britton-mac-pro".to_owned(),
                key_id: "mac-pro-ed25519-1".to_owned(),
                public_key_hex: data_encoding::HEXLOWER.encode(key_b.verifying_key().as_bytes()),
            },
        ],
    }
}

#[tokio::test]
async fn live_iroh_mesh_quorum_rustc_cache_hit_across_workers_without_recompilation() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // 4 distinct live Iroh 1.5.0 nodes: Fleet Hub (`aspen3`), Worker A (`aspen2`), Worker B
    // (`britton-mac-pro`), and Client C (`britton-desktop`).
    let key_hub = SecretKey::generate();
    let key_worker_a = SecretKey::generate();
    let key_worker_b = SecretKey::generate();
    let key_client_c = SecretKey::generate();
    let policy = StoreMeshPeerPolicy::from_endpoint_ids([
        key_hub.public(),
        key_worker_a.public(),
        key_worker_b.public(),
        key_client_c.public(),
    ])
    .expect("fleet allowlist");

    let node_hub = UnifiedMeshNode::bind_with_secret_key(key_hub, loopback_mesh_config(), policy.clone())
        .await
        .expect("bind fleet hub");
    let node_worker_a = UnifiedMeshNode::bind_with_secret_key(key_worker_a, loopback_mesh_config(), policy.clone())
        .await
        .expect("bind worker A");
    let node_worker_b = UnifiedMeshNode::bind_with_secret_key(key_worker_b, loopback_mesh_config(), policy.clone())
        .await
        .expect("bind worker B");
    let node_client_c = UnifiedMeshNode::bind_with_secret_key(key_client_c, loopback_mesh_config(), policy)
        .await
        .expect("bind client C");

    let cache_a = open_test_rust_cache(&tmp.path().join("aspen2")).await;
    let cache_c = open_test_rust_cache(&tmp.path().join("britton-desktop")).await;

    let action = sample_rustc_action("quorum-rlib-rmeta-v1");
    let action_digest_hex =
        action.action_ref.strip_prefix(RUST_ACTION_REF_PREFIX).expect("action digest hex").to_owned();

    // Worker A produces a 40 KiB .rlib and 24 KiB .rmeta (crossing multiple 16 KiB Bao chunk groups).
    let out_dir_a = tmp.path().join("aspen2-out");
    fs::create_dir_all(&out_dir_a).expect("create out dir A");
    let rlib_bytes: Vec<u8> = (0usize..(40 * 1024)).map(|i| ((i.wrapping_mul(13) ^ 0x5A) & 0xff) as u8).collect();
    let rmeta_bytes: Vec<u8> = (0usize..(24 * 1024)).map(|i| ((i.wrapping_mul(7) ^ 0xA5) & 0xff) as u8).collect();
    fs::write(out_dir_a.join("libmantle_quorum_crate.rlib"), &rlib_bytes).expect("write rlib");
    fs::write(out_dir_a.join("libmantle_quorum_crate.rmeta"), &rmeta_bytes).expect("write rmeta");

    let receipt_ref = format!("mantle-rust-receipt://blake3/{}", "e".repeat(64));
    let published_local = cache_a
        .publish(PublishRequest {
            action: &action,
            output_dir: &out_dir_a,
            producer_receipt_ref: &receipt_ref,
            policy: &local_policy(),
        })
        .await
        .expect("local publish on Worker A");

    let signer_a = SigningKey::from_bytes(&[11u8; 32]);
    let signer_b = SigningKey::from_bytes(&[22u8; 32]);

    // Worker A publishes signed envelope + Bao CAS object to the live fleet mesh hub over Iroh QUIC.
    let source_a = Arc::new(IrohMeshRustResultSource::from_mesh_client(
        node_worker_a.rust_cache_client(),
        node_hub.endpoint_addr(),
    ));
    let pub_report = cache_a
        .publish_shared(source_a.as_ref(), SharedPublishRequest {
            result: &published_local,
            producer: RustResultProducerIdentity {
                producer_id: "aspen2".to_owned(),
                producer_policy_id: "fleet-worker-policy-v1".to_owned(),
            },
            signer_name: "aspen2-ed25519-1".to_owned(),
            signing_key: &signer_a,
            policy: &shared_policy(),
        })
        .await
        .expect("publish signed artifact to live Iroh mesh");
    assert_eq!(pub_report.source_id, iroh_mesh_source_id(node_hub.endpoint_id()));

    // Both Worker A (`aspen2`) and Worker B (`britton-mac-pro`) publish Ed25519 quorum attestations
    // agreeing on the exact output_tree_blake3 digest over `/onix/rust-cache/1`.
    let output_tree_hex = published_local.input.root_node.digest_blake3.clone();
    let rustc_ver_hex = blake3::hash(b"rustc-1.96-nightly").to_hex().to_string();
    let att_a = sign_builder_attestation(
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_owned(),
            action_digest_blake3: action_digest_hex.clone(),
            output_tree_blake3: output_tree_hex.clone(),
            abi_cutoff_digest_blake3: None,
            builder_id: "aspen2".to_owned(),
            host_arch: "x86_64-linux".to_owned(),
            rustc_version_digest: rustc_ver_hex.clone(),
        },
        "aspen2-ed25519-1".to_owned(),
        &signer_a,
    )
    .expect("sign att A");
    let att_b = sign_builder_attestation(
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_owned(),
            action_digest_blake3: action_digest_hex.clone(),
            output_tree_blake3: output_tree_hex,
            abi_cutoff_digest_blake3: None,
            builder_id: "britton-mac-pro".to_owned(),
            host_arch: "aarch64-linux".to_owned(),
            rustc_version_digest: rustc_ver_hex,
        },
        "mac-pro-ed25519-1".to_owned(),
        &signer_b,
    )
    .expect("sign att B");

    publish_quorum_attestation_to_mesh(&node_worker_a.rust_cache_client(), &node_hub.endpoint_addr(), &att_a)
        .await
        .expect("publish att A to mesh");
    publish_quorum_attestation_to_mesh(&node_worker_b.rust_cache_client(), &node_hub.endpoint_addr(), &att_b)
        .await
        .expect("publish att B to mesh");

    // Client Node C (`britton-desktop`) syncs remote quorum attestations over Iroh QUIC
    // and proves 2-of-2 quorum promotion BEFORE trusting the remote cache hit!
    let quorum_policy = quorum_policy_two_builders(&signer_a, &signer_b);
    let quorum_outcome = sync_quorum_attestations_from_mesh(
        &node_client_c.rust_cache_client(),
        &node_hub.endpoint_addr(),
        &cache_c,
        &quorum_policy,
        &action_digest_hex,
    )
    .await
    .expect("sync quorum attestations from mesh");
    assert!(
        matches!(quorum_outcome, Some(QuorumEvaluationOutcome::Promoted(_))),
        "2-of-2 agreeing builders must promote quorum receipt, got {quorum_outcome:?}"
    );
    let gate = cache_c
        .check_quorum_promotion_gate(&action_digest_hex, &quorum_policy)
        .expect("quorum promotion gate");
    assert!(gate.promoted);
    assert_eq!(gate.verified_builders.len(), 2);

    // Client Node C restores the `.rlib` + `.rmeta` from the fleet mesh over live Iroh QUIC
    // (`/onix/rust-cache/1` + Bao-verified `/onix/store-blobs/1`) without invoking rustc!
    let source_c: Arc<dyn RustResultSource> = Arc::new(IrohMeshRustResultSource::from_mesh_client(
        node_client_c.rust_cache_client(),
        node_hub.endpoint_addr(),
    ));
    let restored_dir_c = tmp.path().join("britton-desktop-restored");
    let restore_report = cache_c
        .restore_shared(SharedRestoreRequest {
            action: &action,
            output_dir: &restored_dir_c,
            local_policy: &local_policy(),
            shared_policy: &shared_policy(),
            trust_policy: &trust_policy_for("aspen2-ed25519-1", &signer_a),
            sources: &[source_c],
        })
        .await
        .expect("restore shared over live Iroh QUIC");

    assert_eq!(restore_report.disposition, SHARED_CACHE_HIT);
    assert!(!restore_report.compiler_executed, "cache hit must not execute rustc");
    assert!(restore_report.transferred_bytes > 0);
    assert_eq!(
        fs::read(restored_dir_c.join("libmantle_quorum_crate.rlib")).expect("read restored rlib"),
        rlib_bytes
    );
    assert_eq!(
        fs::read(restored_dir_c.join("libmantle_quorum_crate.rmeta")).expect("read restored rmeta"),
        rmeta_bytes
    );

    node_client_c.shutdown().await;
    node_worker_b.shutdown().await;
    node_worker_a.shutdown().await;
    node_hub.shutdown().await;
}

#[tokio::test]
async fn untrusted_signer_and_divergent_quorum_attestation_fail_closed_over_iroh_mesh() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let key_hub = SecretKey::generate();
    let key_a = SecretKey::generate();
    let key_c = SecretKey::generate();
    let policy =
        StoreMeshPeerPolicy::from_endpoint_ids([key_hub.public(), key_a.public(), key_c.public()]).expect("policy");
    let node_hub = UnifiedMeshNode::bind_with_secret_key(key_hub, loopback_mesh_config(), policy.clone())
        .await
        .expect("bind hub");
    let node_a = UnifiedMeshNode::bind_with_secret_key(key_a, loopback_mesh_config(), policy.clone())
        .await
        .expect("bind A");
    let node_c = UnifiedMeshNode::bind_with_secret_key(key_c, loopback_mesh_config(), policy).await.expect("bind C");

    let cache_a = open_test_rust_cache(&tmp.path().join("node-a")).await;
    let cache_c = open_test_rust_cache(&tmp.path().join("node-c")).await;

    let action = sample_rustc_action("untrusted-signer-negative");
    let action_digest_hex = action.action_ref.strip_prefix(RUST_ACTION_REF_PREFIX).expect("action digest").to_owned();

    let out_dir = tmp.path().join("out-a");
    fs::create_dir_all(&out_dir).expect("mkdir");
    fs::write(out_dir.join("librogue.rlib"), b"rogue-artifact-bytes").expect("write rlib");
    let receipt_ref = format!("mantle-rust-receipt://blake3/{}", "f".repeat(64));
    let local_res = cache_a
        .publish(PublishRequest {
            action: &action,
            output_dir: &out_dir,
            producer_receipt_ref: &receipt_ref,
            policy: &local_policy(),
        })
        .await
        .expect("local publish");

    let rogue_signer = SigningKey::from_bytes(&[99u8; 32]);
    let trusted_signer_a = SigningKey::from_bytes(&[11u8; 32]);
    let trusted_signer_b = SigningKey::from_bytes(&[22u8; 32]);

    let source_a =
        Arc::new(IrohMeshRustResultSource::from_mesh_client(node_a.rust_cache_client(), node_hub.endpoint_addr()));
    cache_a
        .publish_shared(source_a.as_ref(), SharedPublishRequest {
            result: &local_res,
            producer: RustResultProducerIdentity {
                producer_id: "rogue".to_owned(),
                producer_policy_id: "fleet-worker-policy-v1".to_owned(),
            },
            signer_name: "aspen2-ed25519-1".to_owned(),
            signing_key: &rogue_signer,
            policy: &shared_policy(),
        })
        .await
        .expect("rogue publishes to mesh");

    // 1. Client C trusts ONLY `trusted_signer_a` -> rogue-signed `.rlib` MUST be rejected fail-closed!
    let source_c: Arc<dyn RustResultSource> =
        Arc::new(IrohMeshRustResultSource::from_mesh_client(node_c.rust_cache_client(), node_hub.endpoint_addr()));
    let restored_dir = tmp.path().join("restored-c");
    let report = cache_c
        .restore_shared(SharedRestoreRequest {
            action: &action,
            output_dir: &restored_dir,
            local_policy: &local_policy(),
            shared_policy: &shared_policy(),
            trust_policy: &trust_policy_for("aspen2-ed25519-1", &trusted_signer_a),
            sources: &[source_c],
        })
        .await
        .expect("restore evaluates and rejects");
    assert_ne!(report.disposition, SHARED_CACHE_HIT, "untrusted artifact must not hit cache");
    assert!(!restored_dir.exists(), "rejected artifact must not materialize bytes");

    // 2. Corrupted/mismatched object bytes are rejected fail-closed on publish.
    let bad_obj_ref = format!("{}{}", crunch_rust_cache_core::shared::SHARED_RUST_OBJECT_REF_PREFIX, "0".repeat(64));
    let err = node_a
        .rust_cache_client()
        .publish_object(&node_hub.endpoint_addr(), &bad_obj_ref, b"corrupted".to_vec())
        .await
        .expect_err("mismatched object BLAKE3 must fail closed");
    assert!(err.to_string().contains("digest mismatch"), "{err}");

    // 3. Reproducibility divergence across remote quorum attestations fails closed.
    let rustc_ver_hex = blake3::hash(b"rustc-1.96-nightly").to_hex().to_string();
    let att_a = sign_builder_attestation(
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_owned(),
            action_digest_blake3: action_digest_hex.clone(),
            output_tree_blake3: blake3::hash(b"tree-a").to_hex().to_string(),
            abi_cutoff_digest_blake3: None,
            builder_id: "aspen2".to_owned(),
            host_arch: "x86_64-linux".to_owned(),
            rustc_version_digest: rustc_ver_hex.clone(),
        },
        "aspen2-ed25519-1".to_owned(),
        &trusted_signer_a,
    )
    .expect("sign att A");
    let att_b_divergent = sign_builder_attestation(
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_owned(),
            action_digest_blake3: action_digest_hex.clone(),
            output_tree_blake3: blake3::hash(b"tree-b-DIFFERENT").to_hex().to_string(),
            abi_cutoff_digest_blake3: None,
            builder_id: "britton-mac-pro".to_owned(),
            host_arch: "aarch64-linux".to_owned(),
            rustc_version_digest: rustc_ver_hex,
        },
        "mac-pro-ed25519-1".to_owned(),
        &trusted_signer_b,
    )
    .expect("sign divergent att B");

    publish_quorum_attestation_to_mesh(&node_a.rust_cache_client(), &node_hub.endpoint_addr(), &att_a)
        .await
        .expect("publish att A");
    publish_quorum_attestation_to_mesh(&node_a.rust_cache_client(), &node_hub.endpoint_addr(), &att_b_divergent)
        .await
        .expect("publish divergent att B");

    let quorum_policy = quorum_policy_two_builders(&trusted_signer_a, &trusted_signer_b);
    let div_err = sync_quorum_attestations_from_mesh(
        &node_c.rust_cache_client(),
        &node_hub.endpoint_addr(),
        &cache_c,
        &quorum_policy,
        &action_digest_hex,
    )
    .await
    .expect_err("divergent quorum attestations must fail closed");
    assert!(
        div_err.to_string().contains("divergence"),
        "expected reproducibility divergence error, got {div_err}"
    );

    // 4. Cross-action quorum attestation spoofing fails closed before recording into cache!
    let other_action_hex = blake3::hash(b"completely-different-action").to_hex().to_string();
    let spoofed_att = sign_builder_attestation(
        BuilderAttestationPayload {
            schema: RUST_BUILDER_ATTESTATION_SCHEMA.to_owned(),
            action_digest_blake3: other_action_hex.clone(),
            output_tree_blake3: blake3::hash(b"tree-spoofed").to_hex().to_string(),
            abi_cutoff_digest_blake3: None,
            builder_id: "aspen2".to_owned(),
            host_arch: "x86_64-linux".to_owned(),
            rustc_version_digest: blake3::hash(b"rustc-1.96-nightly").to_hex().to_string(),
        },
        "aspen2-ed25519-1".to_owned(),
        &trusted_signer_a,
    )
    .expect("sign spoofed att");
    // Maliciously publish Action B's attestation under a distinct target action slot on the hub.
    let victim_action_hex = blake3::hash(b"victim-action-slot").to_hex().to_string();
    let spoofed_json = serde_json::to_vec(&spoofed_att).expect("encode spoofed att");
    node_a
        .rust_cache_client()
        .publish_quorum_attestation(&node_hub.endpoint_addr(), &victim_action_hex, "aspen2", spoofed_json)
        .await
        .expect("hub stores raw attestation under victim slot");
    let spoof_err = sync_quorum_attestations_from_mesh(
        &node_c.rust_cache_client(),
        &node_hub.endpoint_addr(),
        &cache_c,
        &quorum_policy,
        &victim_action_hex,
    )
    .await
    .expect_err("cross-action spoofed attestation must fail closed");
    assert!(
        spoof_err.to_string().contains("quorum-attestation-action-digest-mismatch"),
        "expected action-digest mismatch error, got {spoof_err}"
    );

    // 5. Endpoint URI parser rejects malformed URIs (fragments, empty ?, unknown keys, bad addr,
    // whitespace/control chars) and accepts canonical `iroh://<64-hex>?addr=...`.
    let valid_uri = format!("iroh://{}?addr=127.0.0.1:7781", node_hub.endpoint_id());
    let parsed = parse_iroh_mesh_endpoint(&valid_uri).expect("parse valid iroh URI");
    assert_eq!(parsed.id, node_hub.endpoint_id());
    for bad_uri in [
        "http://127.0.0.1:7781".to_owned(),
        "iroh://not-hex".to_owned(),
        format!("iroh://{}#frag", node_hub.endpoint_id()),
        format!("iroh://{}?", node_hub.endpoint_id()),
        format!("iroh://{}?foo=bar", node_hub.endpoint_id()),
        format!("iroh://{}?addr=127.0.0.1:7781&foo=bar", node_hub.endpoint_id()),
        format!("iroh://{}?addr=not-a-socket", node_hub.endpoint_id()),
        format!("iroh://{}?addr= 127.0.0.1:7781", node_hub.endpoint_id()),
    ] {
        assert!(parse_iroh_mesh_endpoint(&bad_uri).is_err(), "URI must fail closed: {bad_uri}");
    }

    node_c.shutdown().await;
    node_a.shutdown().await;
    node_hub.shutdown().await;
}

#[tokio::test]
async fn open_from_endpoint_uri_keeps_owned_runtime_alive_and_serves_live_cache_hit() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // Reserve a free loopback UDP port so the server can bind to the exact URI passed to
    // `IrohMeshRustResultSource::open_from_endpoint_uri`.
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind probe udp");
    let hub_port = probe.local_addr().expect("probe addr").port();
    drop(probe);

    let key_hub = SecretKey::generate();
    let key_pub = SecretKey::generate();
    let hub_uri = format!("iroh://{}?addr=127.0.0.1:{hub_port}", key_hub.public());

    // Open client directly via `open_from_endpoint_uri` (exercises the owned multi-thread Tokio
    // runtime lifetime without any caller-provided `UnifiedMeshNode`).
    let uri_source = Arc::new(
        IrohMeshRustResultSource::open_from_endpoint_uri(&hub_uri, Duration::from_secs(15))
            .expect("open_from_endpoint_uri succeeds"),
    );
    let uri_client_id = uri_source.local_endpoint_id().expect("owned node id");

    let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_hub.public(), key_pub.public(), uri_client_id])
        .expect("peer policy");

    let hub_cfg = UnifiedMeshConfig {
        bind_port: Some(hub_port),
        store_config: StoreMeshConfig::loopback(),
    };
    let node_hub = UnifiedMeshNode::bind_with_secret_key(key_hub, hub_cfg, policy.clone()).await.expect("bind hub");
    let node_pub = UnifiedMeshNode::bind_with_secret_key(key_pub, loopback_mesh_config(), policy)
        .await
        .expect("bind publisher");

    // Publisher compiles and publishes a signed `.rlib` to the hub.
    let cache_pub = open_test_rust_cache(&tmp.path().join("pub-store")).await;
    let cache_uri = open_test_rust_cache(&tmp.path().join("uri-store")).await;
    let action = sample_rustc_action("uri_live_crate");
    let out_dir = tmp.path().join("pub-out");
    fs::create_dir_all(&out_dir).expect("mkdir");
    let payload: Vec<u8> = (0usize..(24 * 1024)).map(|i| ((i.wrapping_mul(19)) & 0xff) as u8).collect();
    fs::write(out_dir.join("liburi_live.rlib"), &payload).expect("write rlib");

    let receipt_ref = format!("mantle-rust-receipt://blake3/{}", "b".repeat(64));
    let local_res = cache_pub
        .publish(PublishRequest {
            action: &action,
            output_dir: &out_dir,
            producer_receipt_ref: &receipt_ref,
            policy: &local_policy(),
        })
        .await
        .expect("local publish");

    let signer = SigningKey::from_bytes(&[44u8; 32]);
    let pub_source = IrohMeshRustResultSource::from_mesh_client(node_pub.rust_cache_client(), node_hub.endpoint_addr());
    cache_pub
        .publish_shared(&pub_source, SharedPublishRequest {
            result: &local_res,
            producer: RustResultProducerIdentity {
                producer_id: "aspen2".to_owned(),
                producer_policy_id: "fleet-worker-policy-v1".to_owned(),
            },
            signer_name: "aspen2-ed25519-1".to_owned(),
            signing_key: &signer,
            policy: &shared_policy(),
        })
        .await
        .expect("publish shared");

    // Now restore directly through `uri_source` created by `open_from_endpoint_uri`!
    let restored_dir = tmp.path().join("uri-restored");
    let dyn_source: Arc<dyn RustResultSource> = uri_source;
    let report = cache_uri
        .restore_shared(SharedRestoreRequest {
            action: &action,
            output_dir: &restored_dir,
            local_policy: &local_policy(),
            shared_policy: &shared_policy(),
            trust_policy: &trust_policy_for("aspen2-ed25519-1", &signer),
            sources: &[dyn_source],
        })
        .await
        .expect("restore_shared via open_from_endpoint_uri");

    assert_eq!(report.disposition, SHARED_CACHE_HIT);
    assert!(!report.compiler_executed);
    assert_eq!(fs::read(restored_dir.join("liburi_live.rlib")).expect("read restored"), payload);

    node_pub.shutdown().await;
    node_hub.shutdown().await;
}
