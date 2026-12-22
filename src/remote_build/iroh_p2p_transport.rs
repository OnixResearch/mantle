//! Root `mantle` Iroh QUIC P2P remote build transport integration.
//!
//! Bridges `mantle-iroh-mesh`'s live `/onix/mantle-remote-build/1` + Bao CAS
//! `/onix/store-blobs/1` transport with Mantle's receiver-side attenuated UCAN
//! admission (`src/remote_build/attenuated_admission.rs`) and `crunch-remote-core`
//! target-triple + live-capacity + Bao-warmth routing.

use std::sync::Arc;

use crunch_remote_core::p2p_protocol::P2pBuildRouteRequest;
use crunch_remote_core::p2p_protocol::P2pRouteDecision;
use mantle_iroh_mesh::EndpointAddr;
#[cfg(target_os = "linux")]
use mantle_iroh_mesh::EndpointId;
use mantle_iroh_mesh::UnifiedMeshNode;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildActionRequest;
#[cfg(target_os = "linux")]
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionHook;
#[cfg(target_os = "linux")]
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildAdmissionToken;
use mantle_iroh_mesh::remote_build_mesh::RemoteBuildMeshError;
use mantle_iroh_mesh::remote_build_mesh::VerifiedRemoteBuildOutcome;

#[cfg(target_os = "linux")]
use super::ConcreteBuildRequest;
#[cfg(target_os = "linux")]
use super::RemoteConcreteBuildPayload;
#[cfg(target_os = "linux")]
use super::attenuated_admission::ATTENUATED_GRANT_DENIED;
#[cfg(target_os = "linux")]
use super::attenuated_admission::AttenuatedGrantPresentation;
#[cfg(target_os = "linux")]
use super::attenuated_admission::AttenuationAdmission;
#[cfg(target_os = "linux")]
use super::attenuated_admission::admit_presented_grant;
#[cfg(target_os = "linux")]
use crate::errors::RunError;
#[cfg(target_os = "linux")]
use crate::nix_gateway::authority::GatewayVerifier;

#[cfg(target_os = "linux")]
const MAX_UCAN_PRESENTATION_JSON_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const MAX_UCAN_REQUEST_JSON_BYTES: usize = 128 * 1024;

/// Encode a holder-signed [`AttenuatedGrantPresentation`] and its bound
/// [`ConcreteBuildRequest`] into a wire [`RemoteBuildAdmissionToken::AttenuatedUcan`].
#[cfg(target_os = "linux")]
pub fn encode_ucan_admission_token(
    presentation: &AttenuatedGrantPresentation,
    request: &ConcreteBuildRequest,
) -> Result<RemoteBuildAdmissionToken, RunError> {
    let presentation_json = serde_json::to_vec(presentation)
        .map_err(|err| RunError::Internal(format!("remote-p2p:encode-ucan-presentation:{err}")))?;
    if presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES {
        return Err(RunError::Internal("remote-p2p:ucan-presentation-oversized".to_owned()));
    }
    let request_json = serde_json::to_vec(request)
        .map_err(|err| RunError::Internal(format!("remote-p2p:encode-ucan-request:{err}")))?;
    if request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES {
        return Err(RunError::Internal("remote-p2p:ucan-request-oversized".to_owned()));
    }
    debug_assert!(!presentation_json.is_empty());
    debug_assert!(!request_json.is_empty());
    Ok(RemoteBuildAdmissionToken::AttenuatedUcan {
        presentation_json,
        request_json,
    })
}

/// Production receiver-side [`RemoteBuildAdmissionHook`] enforcing holder-attenuated
/// UCAN capability grants over `/onix/mantle-remote-build/1` using
/// [`admit_presented_grant`].
///
/// Fail-closed invariants:
/// - Rejects any non-UCAN token, oversized JSON, malformed presentation, or absent operator
///   authority with the constant string [`ATTENUATED_GRANT_DENIED`].
/// - Verifies that the signed [`ConcreteBuildRequest`] is bound to the exact `action_id`,
///   `input_digest`, and `target_triple` of the wire build request before invoking
///   `admit_presented_grant` (preventing confused-deputy substitution).
/// - Never leaks caveat, path, job, or denial-reason details across the wire.
#[cfg(target_os = "linux")]
pub struct AttenuatedUcanAdmissionHook {
    verifier: Option<Arc<GatewayVerifier>>,
    endpoint_id: String,
    project_scope: String,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for AttenuatedUcanAdmissionHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttenuatedUcanAdmissionHook")
            .field("endpoint_id", &self.endpoint_id)
            .field("project_scope", &self.project_scope)
            .field("has_verifier", &self.verifier.is_some())
            .finish()
    }
}

#[cfg(target_os = "linux")]
impl AttenuatedUcanAdmissionHook {
    /// Construct an attenuated UCAN admission hook for one P2P worker endpoint.
    ///
    /// Passing `verifier = None` explicitly fails closed on every presented grant.
    #[must_use]
    pub fn new(verifier: Option<Arc<GatewayVerifier>>, endpoint_id: String, project_scope: String) -> Self {
        debug_assert!(!endpoint_id.is_empty());
        debug_assert!(!project_scope.is_empty());
        Self {
            verifier,
            endpoint_id,
            project_scope,
        }
    }
}

#[cfg(target_os = "linux")]
impl RemoteBuildAdmissionHook for AttenuatedUcanAdmissionHook {
    fn verify_admission(
        &self,
        _caller_endpoint_id: EndpointId,
        request: &RemoteBuildActionRequest,
        now_unix_s: u64,
    ) -> Result<(), String> {
        let denied = || ATTENUATED_GRANT_DENIED.to_owned();
        let RemoteBuildAdmissionToken::AttenuatedUcan {
            presentation_json,
            request_json,
        } = &request.admission_token
        else {
            return Err(denied());
        };
        if presentation_json.is_empty()
            || presentation_json.len() > MAX_UCAN_PRESENTATION_JSON_BYTES
            || request_json.is_empty()
            || request_json.len() > MAX_UCAN_REQUEST_JSON_BYTES
        {
            return Err(denied());
        }

        let presentation: AttenuatedGrantPresentation =
            serde_json::from_slice(presentation_json).map_err(|_| denied())?;
        let concrete: ConcreteBuildRequest = serde_json::from_slice(request_json).map_err(|_| denied())?;

        // Bind the UCAN-signed ConcreteBuildRequest strictly to this wire build action.
        if concrete.request_id != request.action_id {
            return Err(denied());
        }
        let RemoteConcreteBuildPayload::Action { action_id, spec_json } = &concrete.payload else {
            return Err(denied());
        };
        if action_id != &request.action_id {
            return Err(denied());
        }
        let spec: serde_json::Value = serde_json::from_str(spec_json).map_err(|_| denied())?;
        let bound_input = spec.get("input_digest").and_then(serde_json::Value::as_str);
        let bound_target = spec.get("target_triple").and_then(serde_json::Value::as_str);
        if bound_input != Some(request.input_digest.as_str()) || bound_target != Some(request.target_triple.as_str()) {
            return Err(denied());
        }
        // Fail-closed binding of wire capacity reservation against the UCAN-signed resource requirements.
        let Some(ref requirements) = concrete.resource_requirements else {
            return Err(denied());
        };
        if request.requested_cpu_units != requirements.quantities.cpu_units
            || request.requested_memory_bytes != requirements.quantities.memory_bytes
            || request.requested_scratch_bytes != requirements.quantities.scratch_bytes
        {
            return Err(denied());
        }

        let admission = AttenuationAdmission {
            verifier: self.verifier.as_deref(),
            endpoint_id: &self.endpoint_id,
            project_scope: &self.project_scope,
        };
        let _chain = admit_presented_grant(&admission, &presentation, &concrete, now_unix_s).map_err(|_| denied())?;
        debug_assert_eq!(concrete.request_id, request.action_id);
        Ok(())
    }
}

/// High-level coordinator helper that routes a P2P build action across live
/// [`UnifiedMeshNode`] workers by target triple (`x86_64-linux`, `aarch64-linux`,
/// `aarch64-darwin`), live `Capacity`, and Bao CAS warmth, then verifies the
/// returned `RemoteBuildReceiptV1` and Bao-verified output artifacts byte-for-byte.
pub async fn dispatch_p2p_routed_build(
    coordinator: &UnifiedMeshNode,
    worker_addrs: &[EndpointAddr],
    route_request: &P2pBuildRouteRequest,
    build_request: RemoteBuildActionRequest,
) -> Result<(P2pRouteDecision, VerifiedRemoteBuildOutcome), RemoteBuildMeshError> {
    let client = coordinator.remote_build_client();
    let (selected_addr, decision) =
        client.select_worker_for_action(worker_addrs, route_request, &build_request.input_digest).await?;
    let outcome = client.submit_build_verified(&selected_addr, build_request).await?;
    debug_assert_eq!(outcome.receipt.worker_node_id, selected_addr.id.to_string());
    Ok((decision, outcome))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use basalt::ucan::AudienceDid;
    use basalt::ucan::CapabilityDocument;
    use basalt::ucan::CapabilitySet;
    use basalt::ucan::Ed25519InMemorySigner;
    use basalt::ucan::HolderInvocationLimits;
    use basalt::ucan::HolderInvocationNonce;
    use basalt::ucan::HolderInvocationSigningRequest;
    use basalt::ucan::ProofReferences;
    use basalt::ucan::TokenSigner as _;
    use basalt::ucan::TokenTimeBounds;
    use basalt::ucan::VerificationLimits;
    use basalt::ucan::{self};
    use crunch_build::distributed::RemoteFailureDebugPolicy;
    use crunch_build::distributed::RemoteResourceRequirements;
    use crunch_build::distributed::RemoteResourceVector;
    use crunch_remote_core::resource::Capacity;
    use mantle_iroh_mesh::SecretKey;
    use mantle_iroh_mesh::UnifiedMeshConfig;
    use mantle_iroh_mesh::remote_build_mesh::BuildMeshClock;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildBlobRef;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutionContext;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildExecutor;
    use mantle_iroh_mesh::remote_build_mesh::RemoteBuildWorkerConfig;
    use mantle_iroh_mesh::remote_build_mesh::compute_action_input_digest;
    use mantle_iroh_mesh::store_mesh::StoreMeshConfig;
    use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;

    use super::*;
    use crate::nix_gateway::authority::Operation;
    use crate::nix_gateway::authority::OperationRequest;
    use crate::remote_build::RemoteExpectedOutput;
    use crate::remote_build::attenuated_admission::bind_remote_job;
    use crate::remote_build::attenuated_admission::open_operator_authority;

    const SCOPE: &str = "p2p-liquid-builds";
    const ACCOUNT: &str = "account-onix";
    const AUDIENCE: &str = "mantle-p2p-builder";
    const GENERATION: u64 = 1;
    const ROOT_SEED: u8 = 21;
    const DELEGATE_SEED: u8 = 23;
    const HOLDER_SEED: u8 = 29;
    const ENDPOINT_NAME: &str = "aspen2-p2p-worker";

    struct CountingActionExecutor {
        executions: Arc<AtomicU64>,
    }

    impl RemoteBuildExecutor for CountingActionExecutor {
        fn execute<'a>(
            &'a self,
            ctx: RemoteBuildExecutionContext,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<(String, Vec<u8>)>, String>> + Send + 'a>> {
            let counter = Arc::clone(&self.executions);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let src = ctx.verified_inputs.get("input.rs").cloned().unwrap_or_default();
                let mut out = Vec::with_capacity(src.len() + 32);
                out.extend_from_slice(b"built-under-ucan:");
                out.extend_from_slice(ctx.target_triple.as_bytes());
                out.push(b':');
                out.extend_from_slice(&src);
                Ok(vec![("out.rlib".to_owned(), out)])
            })
        }
    }

    fn ucan_signer(seed: u8) -> Ed25519InMemorySigner {
        Ed25519InMemorySigner::from_seed_bytes([seed; 32])
    }

    fn ucan_pubkey(seed: u8) -> [u8; 32] {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32]).verifying_key().to_bytes()
    }

    fn write_private_json(path: &Path, doc: &serde_json::Value) {
        use std::io::Write as _;
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(path).expect("open private json");
        file.write_all(&serde_json::to_vec(doc).expect("encode json")).expect("write json");
        file.sync_all().expect("sync json");
    }

    struct UcanFixture {
        state_dir: std::path::PathBuf,
        verifier: Arc<GatewayVerifier>,
        document: serde_json::Value,
        proofs: Vec<String>,
        next_nonce: u8,
        now_s: u64,
    }

    impl UcanFixture {
        fn new(state_dir: &Path, now_s: u64) -> Self {
            let issuer = ucan_signer(ROOT_SEED);
            let doc = serde_json::json!({
                "version": 1,
                "revision": 1,
                "generation": GENERATION,
                "issued_unix_s": now_s - 1000,
                "expires_unix_s": now_s + 7200,
                "endpoint": ENDPOINT_NAME,
                "audience": AUDIENCE,
                "policy_json": basalt::DEFAULT_POLICY_JSON,
                "policy_blake3": blake3::hash(basalt::DEFAULT_POLICY_JSON.as_bytes()).to_hex().to_string(),
                "trusted_roots": [issuer.issuer().unwrap().as_str()],
                "keys": [ucan_pubkey(ROOT_SEED), ucan_pubkey(DELEGATE_SEED), ucan_pubkey(HOLDER_SEED)],
                "proofs": [],
                "revoked": []
            });
            write_private_json(&state_dir.join("attenuation-authority.json"), &doc);
            let replay = state_dir.join("attenuation-replay");
            std::fs::create_dir(&replay).expect("mkdir replay");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&replay, std::fs::Permissions::from_mode(0o700)).expect("chmod replay");
            }
            let verifier =
                open_operator_authority(state_dir).expect("open operator authority").expect("verifier present");
            Self {
                state_dir: state_dir.to_path_buf(),
                verifier: Arc::new(verifier),
                document: doc,
                proofs: Vec::new(),
                next_nonce: 1,
                now_s,
            }
        }

        fn mint_token(
            &mut self,
            concrete: &ConcreteBuildRequest,
            caveats: Vec<ucan::CaveatDocument>,
            not_before: u64,
            expires: u64,
        ) -> RemoteBuildAdmissionToken {
            let binding = bind_remote_job(concrete, ENDPOINT_NAME).expect("bind remote job");
            let holder = ucan_signer(HOLDER_SEED);
            let op = OperationRequest {
                operation: Operation::BuildSubmit,
                subject: holder.issuer().unwrap().as_str().into(),
                account: ACCOUNT.into(),
                project: SCOPE.into(),
                endpoint: ENDPOINT_NAME.into(),
                audience: AUDIENCE.into(),
                generation: GENERATION,
                request_digest: binding.request_digest,
                target: binding.target,
            };
            let exact = self.verifier.enforcement(&op, self.now_s).expect("enforcement");
            let cap = CapabilitySet::new(vec![
                CapabilityDocument::with_caveats(exact.resource().into(), exact.ability().into(), caveats).unwrap(),
            ])
            .unwrap();
            let audience = AudienceDid::from(holder.issuer().unwrap());
            let proof = ucan::issue_token_with_signer(
                &ucan_signer(ROOT_SEED),
                &AudienceDid::from(ucan_signer(DELEGATE_SEED).issuer().unwrap()),
                &cap,
                &ProofReferences::empty(),
                TokenTimeBounds::new(self.now_s - 600, self.now_s + 3600).unwrap(),
            )
            .unwrap();
            let token = ucan::issue_token_with_signer(
                &ucan_signer(DELEGATE_SEED),
                &audience,
                &cap,
                &ProofReferences::from_references(vec![ucan::proof_reference(&proof)]),
                TokenTimeBounds::new(not_before, expires).unwrap(),
            )
            .unwrap();
            self.proofs.push(proof.as_str().to_owned());
            self.document["revision"] = serde_json::json!(self.document["revision"].as_u64().unwrap() + 1);
            self.document["proofs"] = serde_json::json!(self.proofs);
            write_private_json(&self.state_dir.join("attenuation-authority.json"), &self.document);

            let nonce_bytes = [self.next_nonce; 32];
            self.next_nonce = self.next_nonce.wrapping_add(1);
            let bound = basalt::ucan_enforcement::bind_enforcement_action(op.operation.action(), &exact).unwrap();
            let sig = ucan::sign_holder_invocation(
                &HolderInvocationSigningRequest::new(
                    token.as_str(),
                    &audience,
                    exact.resource(),
                    exact.ability(),
                    bound,
                    HolderInvocationNonce::from_bytes(nonce_bytes),
                ),
                &holder,
                VerificationLimits::default(),
                HolderInvocationLimits::default(),
            )
            .unwrap();
            let presentation = AttenuatedGrantPresentation {
                compact_token: token.as_str().to_owned(),
                nonce: nonce_bytes,
                holder_signature: sig.as_bytes().to_vec(),
                subject: op.subject,
                account: op.account,
                project: op.project,
                audience: op.audience,
                generation: op.generation,
            };
            encode_ucan_admission_token(&presentation, concrete).expect("encode ucan token")
        }
    }

    fn concrete_action_request(action_id: &str, input_digest: &str, target_triple: &str) -> ConcreteBuildRequest {
        ConcreteBuildRequest {
            request_id: action_id.to_owned(),
            endpoint_binding: None,
            store_prefix: "/mantle/store".to_owned(),
            input_refs: Vec::new(),
            source_input_refs: Vec::new(),
            upload_bytes: 0,
            build_time_limit_secs: 60,
            contains_raw_frontend_eval: false,
            payload: RemoteConcreteBuildPayload::Action {
                action_id: action_id.to_owned(),
                spec_json: serde_json::json!({
                    "input_digest": input_digest,
                    "target_triple": target_triple,
                })
                .to_string(),
            },
            expected_outputs: vec![RemoteExpectedOutput {
                name: "out".to_owned(),
                logical_path: Some("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out".to_owned()),
            }],
            production_attempt: None,
            transfer_policy: None,
            resource_requirements: Some(RemoteResourceRequirements {
                quantities: RemoteResourceVector {
                    cpu_units: 2,
                    memory_bytes: 1024 * 1024,
                    scratch_bytes: 1024 * 1024,
                    accelerators: Vec::new(),
                    named_tokens: Vec::new(),
                },
                semantic_accelerator_classes: Vec::new(),
            }),
            locality_scope: None,
            failure_debug_policy: RemoteFailureDebugPolicy::default(),
            failure_replay: None,
        }
    }

    #[tokio::test]
    async fn live_iroh_quic_p2p_build_enforces_real_attenuated_ucan_admission_and_caches_for_node_c() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let now_s = crate::unix_time_now_s().expect("unix time");
        let mut fixture = UcanFixture::new(tmp.path(), now_s);

        let key_a = SecretKey::generate();
        let key_b = SecretKey::generate();
        let key_c = SecretKey::generate();
        let policy = StoreMeshPeerPolicy::from_endpoint_ids([key_a.public(), key_b.public(), key_c.public()])
            .expect("peer policy");

        let loopback = || UnifiedMeshConfig {
            bind_port: Some(0),
            store_config: StoreMeshConfig::loopback(),
        };

        let executions = Arc::new(AtomicU64::new(0));
        let ucan_hook = Arc::new(AttenuatedUcanAdmissionHook::new(
            Some(Arc::clone(&fixture.verifier)),
            ENDPOINT_NAME.to_owned(),
            SCOPE.to_owned(),
        ));

        let node_a = UnifiedMeshNode::bind_with_secret_key(key_a, loopback(), policy.clone()).await.expect("bind A");
        let node_c = UnifiedMeshNode::bind_with_secret_key(key_c, loopback(), policy.clone()).await.expect("bind C");
        let worker_b = UnifiedMeshNode::bind_with_remote_build(key_b, loopback(), policy, RemoteBuildWorkerConfig {
            supported_targets: vec!["x86_64-linux".to_owned()],
            total_capacity: Capacity {
                cpu_units: 8,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                scratch_bytes: 32 * 1024 * 1024 * 1024,
            },
            admission: ucan_hook,
            executor: Arc::new(CountingActionExecutor {
                executions: Arc::clone(&executions),
            }),
            clock: BuildMeshClock::fixed(now_s),
            rpc_timeout: Duration::from_secs(20),
            max_concurrent_streams: 16,
        })
        .await
        .expect("bind worker B");

        let src_bytes = b"pub fn liquid_compute() -> u32 { 42 }\n".to_vec();
        let src_hex = node_a.publish_cas_blob(src_bytes.clone()).await.expect("publish input");
        let input_ref = RemoteBuildBlobRef {
            name: "input.rs".to_owned(),
            blake3_hex: src_hex.clone(),
            size_bytes: src_bytes.len() as u64,
        };
        let args = vec!["rustc".to_owned(), "--crate-type=rlib".to_owned()];
        let action_id = "ucan-action-1";
        let input_digest =
            compute_action_input_digest(action_id, "x86_64-linux", &args, std::slice::from_ref(&input_ref));
        let concrete = concrete_action_request(action_id, &input_digest, "x86_64-linux");

        // 1. Negative: expired UCAN fails closed with constant ATTENUATED_GRANT_DENIED!
        let expired_token = fixture.mint_token(&concrete, Vec::new(), now_s - 600, now_s - 10);
        let expired_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: expired_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), expired_req)
            .await
            .expect_err("expired UCAN must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2. Negative: caveat-rejected UCAN (over-privileged / denied job target) fails closed!
        let job_target = bind_remote_job(&concrete, ENDPOINT_NAME).expect("bind").target;
        let reject_caveat = ucan::CaveatDocument::new(
            "mantle".into(),
            "filter-v1".into(),
            "deny-job".into(),
            format!(r#"{{"kind":"reject","pattern":"{job_target}"}}"#).into_bytes(),
        )
        .unwrap();
        let denied_caveat_token = fixture.mint_token(&concrete, vec![reject_caveat], now_s - 60, now_s + 600);
        let denied_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: denied_caveat_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), denied_req)
            .await
            .expect_err("caveat-rejected UCAN must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2b. Negative: wire capacity exceeding or mismatching UCAN-bound resource_requirements fails
        // closed!
        let over_cpu_token = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let over_cpu_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 4, // UCAN binds cpu_units = 2
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: over_cpu_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), over_cpu_req)
            .await
            .expect_err("over-CPU UCAN request must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 2c. Negative: ConcreteBuildRequest with resource_requirements = None fails closed!
        let mut unbounded_concrete = concrete.clone();
        unbounded_concrete.resource_requirements = None;
        let unbounded_token = fixture.mint_token(&unbounded_concrete, Vec::new(), now_s - 60, now_s + 600);
        let unbounded_req = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: unbounded_token,
        };
        let err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), unbounded_req)
            .await
            .expect_err("UCAN without resource_requirements must fail closed");
        assert_eq!(err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        // 3. Positive: valid holder-signed UCAN admits routed build over live Iroh QUIC!
        let valid_token = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let route_req = P2pBuildRouteRequest {
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            required_input_digests: vec![src_hex],
            excluded_workers: Vec::new(),
        };
        let build_req_a = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest: input_digest.clone(),
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args.clone(),
            inputs: vec![input_ref.clone()],
            requester_addr: node_a.endpoint_addr(),
            admission_token: valid_token.clone(),
        };
        let (_decision, outcome_a) =
            dispatch_p2p_routed_build(&node_a, &[worker_b.endpoint_addr()], &route_req, build_req_a.clone())
                .await
                .expect("valid UCAN build succeeds");
        assert!(!outcome_a.receipt.cache_hit);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(
            outcome_a.outputs[0].1,
            [b"built-under-ucan:x86_64-linux:".as_slice(), src_bytes.as_slice()].concat()
        );

        // 4. Negative: replaying the exact same UCAN presentation nonce fails closed!
        let replay_err = node_a
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), build_req_a)
            .await
            .expect_err("replayed UCAN nonce must fail closed");
        assert_eq!(replay_err, RemoteBuildMeshError::AdmissionDenied {
            reason: ATTENUATED_GRANT_DENIED.to_owned()
        });

        // 5. Positive: Node C submits with a fresh valid UCAN -> hits verified cache without re-executing!
        let token_c = fixture.mint_token(&concrete, Vec::new(), now_s - 60, now_s + 600);
        let build_req_c = RemoteBuildActionRequest {
            action_id: action_id.to_owned(),
            input_digest,
            target_triple: "x86_64-linux".to_owned(),
            requested_cpu_units: 2,
            requested_memory_bytes: 1024 * 1024,
            requested_scratch_bytes: 1024 * 1024,
            command_args: args,
            inputs: vec![input_ref],
            requester_addr: node_c.endpoint_addr(),
            admission_token: token_c,
        };
        let outcome_c = node_c
            .remote_build_client()
            .submit_build_verified(&worker_b.endpoint_addr(), build_req_c)
            .await
            .expect("Node C verified UCAN cache hit");
        assert!(outcome_c.receipt.cache_hit);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(outcome_c.outputs, outcome_a.outputs);

        node_c.shutdown().await;
        node_a.shutdown().await;
        worker_b.shutdown().await;
    }
}
