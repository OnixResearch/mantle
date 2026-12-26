#![forbid(unsafe_code)]

//! Pure remote-build executable planning, derivation closure validation, root priority, and
//! dispatch planning.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteProductionAttemptBinding {
    pub job_id: RemoteJobId,
    pub attempt_id: RemoteAttemptId,
    pub fence_generation: RemoteFenceGeneration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteFailureReplayBinding {
    pub source_bundle_blake3: crunch_build::distributed::RemoteFailureDebugDigest,
    pub execution_blake3: crunch_build::distributed::RemoteFailureDebugDigest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcreteBuildRequest {
    pub request_id: String,
    pub store_prefix: String,
    pub input_refs: Vec<String>,
    #[serde(default = "empty_remote_values", skip_serializing_if = "Vec::is_empty")]
    pub source_input_refs: Vec<String>,
    pub upload_bytes: u64,
    pub build_time_limit_secs: u64,
    pub contains_raw_frontend_eval: bool,
    pub payload: RemoteConcreteBuildPayload,
    pub expected_outputs: Vec<RemoteExpectedOutput>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub production_attempt: Option<RemoteProductionAttemptBinding>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub transfer_policy: Option<RemoteTransferPolicy>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub resource_requirements: Option<RemoteResourceRequirements>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub locality_scope: Option<RemoteLocalityScope>,
    #[serde(default = "default_remote_failure_debug_policy")]
    pub failure_debug_policy: crunch_build::distributed::RemoteFailureDebugPolicy,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub failure_replay: Option<RemoteFailureReplayBinding>,
    /// Required at the production receiver; absent only for metadata fixtures.
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub endpoint_binding: Option<crunch_remote_core::endpoint::EndpointBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RemoteConcreteBuildPayload {
    /// Recursive Nickel-derived closure; required by a receiver that rebuilds the
    /// graph locally.
    Derivation {
        drv_path: String,
        drv_json: String,
    },
    /// One canonical nix derivation plus its resolved derivation closure.
    /// Workers execute it from uploaded inputs.
    NixDerivation {
        drv_path: String,
        drv_json: String,
        #[serde(default = "empty_remote_values")]
        closure: Vec<RemoteClosureEntry>,
    },
    Action {
        action_id: String,
        spec_json: String,
    },
}

/// One derivation in the resolved closure sent with a nix-derivation payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClosureEntry {
    pub drv_path: String,
    pub hash_derivation_modulo: String,
    pub derivation_json: String,
    /// Resolved output paths for content-addressed outputs of this derivation.
    #[serde(default = "empty_remote_values")]
    pub outputs: Vec<RemoteClosureOutput>,
}

/// One resolved output path carried with a closure derivation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClosureOutput {
    pub name: String,
    pub logical_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteExpectedOutput {
    pub name: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub logical_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteExecutablePlan {
    pub request_id: String,
    pub store_prefix: String,
    pub source: RemoteExecutablePlanSource,
    pub command_args: Vec<String>,
    pub command_env: BTreeMap<String, String>,
    pub system: String,
    pub expected_outputs: Vec<RemoteExpectedOutput>,
    pub plan_digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RemoteExecutablePlanSource {
    Derivation {
        declared_drv_path: String,
        computed_drv_path: String,
        drv_name: String,
        drv_digest_blake3: String,
    },
    Action {
        action_id: String,
        schema: String,
        spec_digest_blake3: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteExecutionOutcome {
    pub request_id: String,
    pub plan_digest_blake3: String,
    pub output_digest_blake3: String,
    pub output_size_bytes: u64,
    pub outputs: Vec<RemoteExecutionOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteExecutionOutput {
    pub name: String,
    pub logical_path: String,
    pub content_digest_blake3: String,
    pub size_bytes: u64,
    pub artifact_attestation_digest_blake3: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub path_info: Option<PathInfo>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub nar_payload: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteProducedOutput {
    pub name: String,
    pub logical_path: String,
    pub content_digest_blake3: String,
    pub size_bytes: u64,
    pub path_info_signing_key_id: String,
    pub artifact_attestation_digest_blake3: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub path_info: Option<PathInfo>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub nar_payload_digest_blake3: Option<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub nar_payload_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RemoteActionSpec {
    pub schema: String,
    pub action_id: String,
    pub builder: String,
    #[serde(default = "default_remote_action_system")]
    pub system: String,
    #[serde(default = "empty_remote_values")]
    pub args: Vec<String>,
    #[serde(default = "empty_remote_map")]
    pub env: BTreeMap<String, String>,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStdioBuilderCommand {
    pub endpoint_id: String,
    pub program: PathBuf,
    pub args: Vec<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSshStdioPlanRequest {
    pub endpoint_id: String,
    pub ssh_program: PathBuf,
    pub destination: String,
    pub remote_program: String,
    pub remote_args: Vec<String>,
}

#[cfg(test)]
pub fn plan_ssh_stdio_builder_command(request: RemoteSshStdioPlanRequest) -> Result<RemoteStdioBuilderCommand, String> {
    let endpoint_id = crate::remote_nominal::RemoteEndpointId::new(&request.endpoint_id)
        .map_err(|error| format!("ssh-stdio-endpoint-{}", error.as_str()))?;
    if request.ssh_program.as_os_str().is_empty() {
        return Err("ssh-stdio-program-empty".to_string());
    }
    if request.destination.is_empty() {
        return Err("ssh-stdio-destination-empty".to_string());
    }
    if request.remote_program.is_empty() {
        return Err("ssh-stdio-remote-program-empty".to_string());
    }
    if request.remote_args.len() > MAX_REMOTE_EXECUTOR_ARGS {
        return Err(format!("ssh-stdio-remote-arg-count-exceeds-{MAX_REMOTE_EXECUTOR_ARGS}"));
    }
    let mut args = Vec::with_capacity(request.remote_args.len().saturating_add(SSH_STDIO_FIXED_ARG_COUNT));
    args.push(request.destination);
    args.push(request.remote_program);
    args.extend(request.remote_args);
    let command = RemoteStdioBuilderCommand {
        endpoint_id: endpoint_id.as_str().to_string(),
        program: request.ssh_program,
        args,
    };
    debug_assert!(!command.endpoint_id.is_empty());
    debug_assert!(command.args.len() >= SSH_STDIO_FIXED_ARG_COUNT);
    Ok(command)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteClientBuildOptions {
    pub store_prefix: String,
    pub endpoint_binding: Option<crunch_remote_core::endpoint::EndpointBinding>,
    pub ticket: RemoteTicketCredential,
    pub builder: RemoteStdioBuilderCommand,
    pub trusted_output_keys: Vec<String>,
    pub now_unix_s: u64,
    pub build_time_limit_secs: u64,
    pub client_endpoint: Option<String>,
    pub transfer_capabilities: RemoteTransferCapabilities,
}

#[derive(Debug, Clone)]
pub struct RemoteClientDerivationInput {
    pub label: String,
    pub drv_path: StorePath<String>,
    pub crunch_derivation: crunch_glue::CrunchDerivation,
    pub nix_derivation: nix_compat::derivation::Derivation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRootPriorityCandidate {
    pub input_index: u32,
    pub root_identity_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRootPriorityPlan {
    pub ordered_input_indices: Vec<u32>,
    pub evidence: crunch_build::scheduling::PriorityDecisionEvidence,
}

pub fn remote_root_priority_identity(
    label: &str,
    drv_path: &StorePath<String>,
    store_prefix: &str,
) -> Result<String, String> {
    if label.is_empty() || store_prefix.is_empty() {
        return Err("remote-root-priority-identity-input-empty".to_string());
    }
    let identity = remote_client_request_id(label, drv_path, store_prefix);
    assert!(is_blake3_hex_digest(&identity));
    assert_eq!(identity.len(), BLAKE3_HEX_LENGTH_CHARS);
    Ok(identity)
}

pub fn plan_remote_root_priority(
    policy: &crunch_build::scheduling::SchedulingPolicy,
    candidates: &[RemoteRootPriorityCandidate],
) -> Result<RemoteRootPriorityPlan, String> {
    if candidates.is_empty() {
        return Err("remote-root-priority-candidates-empty".to_string());
    }
    let candidate_count_max = usize::try_from(crunch_build::scheduling::MAX_READY_GOALS)
        .map_err(|_| "remote-root-priority-candidate-limit-overflow".to_string())?;
    if candidates.len() > candidate_count_max {
        return Err("remote-root-priority-candidate-limit-exceeded".to_string());
    }
    let candidate_count =
        u32::try_from(candidates.len()).map_err(|_| "remote-root-priority-candidate-count-overflow".to_string())?;
    let mut input_indices = BTreeSet::new();
    let mut root_identities = BTreeSet::new();
    let mut index_entries = Vec::with_capacity(candidates.len());
    let mut ready_goals = Vec::with_capacity(candidates.len());
    let mut pressure_entries = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !input_indices.insert(candidate.input_index) {
            return Err("remote-root-priority-input-index-duplicate".to_string());
        }
        if !is_blake3_hex_digest(&candidate.root_identity_blake3) {
            return Err("remote-root-priority-identity-invalid".to_string());
        }
        if !root_identities.insert(candidate.root_identity_blake3.clone()) {
            return Err("remote-root-priority-identity-duplicate".to_string());
        }
        index_entries.push((candidate.root_identity_blake3.clone(), candidate.input_index));
        ready_goals.push(crunch_build::scheduling::ReadyGoalFacts::ordinary(candidate.root_identity_blake3.clone(), 0));
        pressure_entries.push((candidate.root_identity_blake3.clone(), crunch_build::scheduling::KnownGraphPressure {
            known_critical_path_nodes: 0,
            known_critical_path_work_units: 0,
            blocked_root_count: 0,
            blocked_root_count_saturated: false,
        }));
    }
    let index_by_identity = index_entries.into_iter().collect::<BTreeMap<_, _>>();
    let pressures = pressure_entries.into_iter().collect::<BTreeMap<_, _>>();
    let ranked = crunch_build::scheduling::rank_ready_goals(policy, 0, &ready_goals, &pressures)
        .map_err(|error| error.to_string())?;
    let evidence = crunch_build::scheduling::priority_decision_evidence(
        policy,
        0,
        &ranked,
        crunch_build::scheduling::HistoryBasis::StructuralFallbackMissing,
        None,
    )
    .map_err(|error| error.to_string())?;
    let ordered_input_indices = ranked
        .iter()
        .map(|ranked_goal| {
            index_by_identity
                .get(&ranked_goal.goal_key)
                .copied()
                .ok_or_else(|| "remote-root-priority-selection-missing".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(ordered_input_indices.len(), candidates.len());
    assert_eq!(evidence.competing_goal_count, candidate_count);
    Ok(RemoteRootPriorityPlan {
        ordered_input_indices,
        evidence,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteClientDispatchPlan {
    pub label: String,
    pub command: RemoteStdioCommand,
    pub client: RemoteLoopbackClient,
}

pub fn validate_concrete_request(request: &ConcreteBuildRequest, ticket: &RemoteTicket) -> Result<(), String> {
    let _request_id = crate::remote_nominal::RemoteRequestId::new(&request.request_id)
        .map_err(|error| format!("remote-request-id-{}", error.as_str()))?;
    let admitted_ticket = crate::remote_credentials::admit_ticket_policy(ticket)?;
    plan_remote_executable_request(request)?;
    // Reject raw frontend eval requests — CI systems must submit
    // concrete build requests, not eval scheduling fields.
    // r[impl remote_builds.production_ci_build_separation]
    if request.contains_raw_frontend_eval {
        return Err("contains-raw-frontend-eval".to_string());
    }
    if request.input_refs.len() > MAX_REMOTE_INPUT_REFS {
        return Err(format!("input-ref-count-exceeds-{MAX_REMOTE_INPUT_REFS}"));
    }
    validate_source_input_refs(request)?;
    if !crunch_remote_core::transfer::upload_within_ticket_and_global_limit(
        crunch_remote_core::transfer::UploadByteLimits {
            uploaded_bytes: request.upload_bytes,
            ticket_max_bytes: admitted_ticket.upload_byte_limit().bytes(),
            global_max_bytes: MAX_REMOTE_UPLOAD_BYTES,
        },
    ) {
        return Err("upload-byte-limit-exceeded".to_string());
    }
    if request.build_time_limit_secs > admitted_ticket.build_time_limit().seconds()
        || request.build_time_limit_secs > MAX_REMOTE_BUILD_TIME_SECS
    {
        return Err("build-time-limit-exceeded".to_string());
    }
    if let Some(requirements) = &request.resource_requirements {
        canonical_remote_resource_requirements(requirements).map_err(|reason| reason.as_str().to_string())?;
    }
    if let Some(scope) = &request.locality_scope
        && (!is_blake3_hex_digest(&scope.manifest_digest_blake3) || !is_blake3_hex_digest(&scope.policy_digest_blake3))
    {
        return Err("remote-locality-scope-invalid".to_string());
    }
    debug_assert!(!request.contains_raw_frontend_eval);
    debug_assert!(request.input_refs.len() <= MAX_REMOTE_INPUT_REFS);
    Ok(())
}

pub(super) fn validate_source_input_refs(request: &ConcreteBuildRequest) -> Result<(), String> {
    crunch_remote_core::admission::admit_source_input_refs(&request.input_refs, &request.source_input_refs)
        .map_err(crunch_remote_core::admission::InputAdmissionError::diagnostic)
}

pub fn plan_remote_executable_request(request: &ConcreteBuildRequest) -> Result<RemoteExecutablePlan, String> {
    let _request_id = crate::remote_nominal::RemoteRequestId::new(&request.request_id)
        .map_err(|error| format!("remote-request-id-{}", error.as_str()))?;
    if request.contains_raw_frontend_eval {
        return Err("raw-frontend-evaluation-rejected".to_string());
    }
    if !request.store_prefix.starts_with('/') {
        return Err("store-prefix-not-absolute".to_string());
    }
    validate_expected_outputs(&request.expected_outputs, &request.store_prefix)?;
    match &request.payload {
        RemoteConcreteBuildPayload::Action { action_id, spec_json } => {
            plan_remote_action_payload((action_id, spec_json), request)
        }
        RemoteConcreteBuildPayload::Derivation { drv_path, drv_json } => {
            plan_remote_derivation_payload((drv_path, drv_json), request)
        }
        RemoteConcreteBuildPayload::NixDerivation {
            drv_path,
            drv_json,
            closure,
        } => plan_remote_nix_derivation_payload((drv_path, drv_json), closure, request),
    }
}

pub(super) fn plan_remote_action_payload(
    payload: (&str, &str),
    request: &ConcreteBuildRequest,
) -> Result<RemoteExecutablePlan, String> {
    let (action_id, spec_json) = payload;
    if action_id.is_empty() {
        return Err("remote-action-id-empty".to_string());
    }
    validate_remote_payload_json_size(spec_json)?;
    let spec: RemoteActionSpec =
        serde_json::from_str(spec_json).map_err(|err| format!("remote-action-spec-json-invalid: {err}"))?;
    validate_action_spec(action_id, &spec, &request.expected_outputs)?;
    let command_args = remote_action_command_args(&spec)?;
    validate_command_env(&spec.env)?;
    let source = RemoteExecutablePlanSource::Action {
        action_id: action_id.to_string(),
        schema: spec.schema.clone(),
        spec_digest_blake3: remote_action_spec_digest(&spec)?,
    };
    finish_remote_executable_plan(request, source, command_args, spec.env, spec.system)
}

pub(super) fn plan_remote_derivation_payload(
    payload: (&str, &str),
    request: &ConcreteBuildRequest,
) -> Result<RemoteExecutablePlan, String> {
    let (drv_path, drv_json) = payload;
    if drv_path.is_empty() || !drv_path.starts_with(&request.store_prefix) {
        return Err("remote-derivation-path-store-prefix-mismatch".to_string());
    }
    validate_remote_payload_json_size(drv_json)?;
    let drv: crunch_glue::CrunchDerivation =
        serde_json::from_str(drv_json).map_err(|err| format!("remote-derivation-json-invalid: {err}"))?;
    let mut known_paths = crunch_glue::ConversionCache::new(&request.store_prefix);
    let (computed_path, nix_drv) = crunch_glue::convert(&drv, &mut known_paths)
        .map_err(|err| format!("remote-derivation-convert-invalid: {err}"))?;
    let computed_drv_path = computed_path.to_absolute_path_with_prefix(&request.store_prefix);
    validate_derivation_plan_identity(
        (drv_path, &computed_drv_path),
        &nix_drv,
        &request.expected_outputs,
        &request.store_prefix,
    )?;
    debug_assert_eq!(drv_path, computed_drv_path);
    debug_assert!(request.expected_outputs.len() <= MAX_REMOTE_EXPECTED_OUTPUTS);
    let source = RemoteExecutablePlanSource::Derivation {
        declared_drv_path: drv_path.to_string(),
        computed_drv_path,
        drv_name: drv.name,
        drv_digest_blake3: remote_derivation_digest(&nix_drv, &request.store_prefix),
    };
    finish_remote_executable_plan(
        request,
        source,
        remote_derivation_command_args(&nix_drv)?,
        remote_derivation_env_utf8(&nix_drv)?,
        nix_drv.system,
    )
}

/// Parse the JSON form of a Nix derivation sent with a remote payload.
///
/// `nix_compat::derivation::Output` serializes an unset output path (a
/// content-addressed derivation) as `"path": null`, while its derived
/// deserializer accepts only a string. Parse the canonical form first, then
/// rebuild from the wire shape so content-addressed outputs round-trip.
pub(crate) fn parse_remote_derivation_json(text: &str) -> Result<nix_compat::derivation::Derivation, String> {
    if let Ok(derivation) = serde_json::from_str(text) {
        return Ok(derivation);
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WireDerivation {
        #[serde(rename = "args")]
        arguments: Vec<String>,
        builder: String,
        #[serde(rename = "env")]
        environment: std::collections::BTreeMap<String, bstr::BString>,
        #[serde(rename = "inputDrvs")]
        input_derivations:
            std::collections::BTreeMap<nix_compat::store_path::StorePath<String>, std::collections::BTreeSet<String>>,
        #[serde(rename = "inputSrcs")]
        input_sources: std::collections::BTreeSet<nix_compat::store_path::StorePath<String>>,
        outputs: std::collections::BTreeMap<String, serde_json::Value>,
        system: String,
    }
    let wire: WireDerivation =
        serde_json::from_str(text).map_err(|error| format!("remote-derivation-json-invalid: {error}"))?;
    if wire.outputs.len() > MAX_REMOTE_EXPECTED_OUTPUTS {
        return Err(format!("remote-derivation-outputs-exceed-{MAX_REMOTE_EXPECTED_OUTPUTS}"));
    }
    let outputs = wire
        .outputs
        .into_iter()
        .map(|(name, value)| {
            let object = value.as_object().ok_or_else(|| format!("remote-derivation-output-invalid: {name}"))?;
            let path = match object.get("path") {
                None => return Err(format!("remote-derivation-output-path-missing: {name}")),
                Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(text)) => Some(
                    nix_compat::store_path::StorePath::<String>::from_absolute_path(text.as_bytes())
                        .map_err(|_| format!("remote-derivation-output-path-invalid: {name}"))?,
                ),
                Some(_) => return Err(format!("remote-derivation-output-path-invalid: {name}")),
            };
            let ca_hash = if object.contains_key("hash") || object.contains_key("hashAlgo") {
                Some(
                    <nix_compat::nixhash::CAHash as serde::Deserialize>::deserialize(value)
                        .map_err(|error| format!("remote-derivation-output-ca-invalid: {name}: {error}"))?,
                )
            } else {
                None
            };
            Ok((name, nix_compat::derivation::Output { path, ca_hash }))
        })
        .collect::<Result<std::collections::BTreeMap<_, _>, String>>()?;
    Ok(nix_compat::derivation::Derivation {
        arguments: wire.arguments,
        builder: wire.builder,
        environment: wire.environment,
        input_derivations: wire.input_derivations,
        input_sources: wire.input_sources,
        outputs,
        system: wire.system,
    })
}

pub(super) fn plan_remote_nix_derivation_payload(
    payload: (&str, &str),
    closure: &[RemoteClosureEntry],
    request: &ConcreteBuildRequest,
) -> Result<RemoteExecutablePlan, String> {
    let (drv_path, drv_json) = payload;
    if drv_path.is_empty() || !drv_path.starts_with(&request.store_prefix) {
        return Err("remote-derivation-path-store-prefix-mismatch".to_string());
    }
    validate_remote_payload_json_size(drv_json)?;
    let nix_drv = parse_remote_derivation_json(drv_json)
        .map_err(|error| format!("remote-nix-derivation-json-invalid: {error}"))?;
    validate_remote_derivation_closure(closure, drv_path, drv_json, &nix_drv, &request.store_prefix)?;
    let declared: StorePath<String> =
        StorePath::from_absolute_path_with_prefix(drv_path.as_bytes(), &request.store_prefix)
            .map_err(|_| "remote-nix-derivation-path-invalid".to_string())?;
    let drv_name = declared
        .name()
        .strip_suffix(".drv")
        .ok_or_else(|| "remote-nix-derivation-name-invalid".to_string())?;
    let computed = nix_drv
        .calculate_derivation_path_with_store_dir(drv_name, &request.store_prefix)
        .map_err(|err| format!("remote-nix-derivation-path-computation-invalid: {err}"))?;
    let computed_drv_path = computed.to_absolute_path_with_prefix(&request.store_prefix);
    validate_derivation_plan_identity(
        (drv_path, &computed_drv_path),
        &nix_drv,
        &request.expected_outputs,
        &request.store_prefix,
    )?;
    debug_assert_eq!(drv_path, computed_drv_path);
    debug_assert!(request.expected_outputs.len() <= MAX_REMOTE_EXPECTED_OUTPUTS);
    let source = RemoteExecutablePlanSource::Derivation {
        declared_drv_path: drv_path.to_string(),
        computed_drv_path,
        drv_name: drv_name.to_string(),
        drv_digest_blake3: remote_derivation_digest(&nix_drv, &request.store_prefix),
    };
    finish_remote_executable_plan(
        request,
        source,
        remote_derivation_command_args(&nix_drv)?,
        remote_derivation_env_utf8(&nix_drv)?,
        nix_drv.system,
    )
}

/// Verify the sent closure is bounded, path-consistent, and internally
/// HDM-consistent, and that it carries the payload's root derivation.
pub(super) fn validate_remote_derivation_closure(
    closure: &[RemoteClosureEntry],
    root_drv_path: &str,
    root_drv_json: &str,
    root: &nix_compat::derivation::Derivation,
    store_prefix: &str,
) -> Result<(), String> {
    if closure.is_empty() {
        return Err("remote-nix-derivation-closure-missing".to_string());
    }
    if closure.len() > MAX_REMOTE_CLOSURE_ENTRIES {
        return Err("remote-nix-derivation-closure-limit".to_string());
    }
    let mut by_path = std::collections::BTreeMap::new();
    let mut total_bytes = 0_usize;
    let mut has_root = false;
    for entry in closure {
        validate_remote_payload_json_size(&entry.derivation_json)?;
        let declared: StorePath<String> =
            StorePath::from_absolute_path_with_prefix(entry.drv_path.as_bytes(), store_prefix)
                .map_err(|_| "remote-nix-derivation-closure-path-invalid".to_string())?;
        let derivation = parse_remote_derivation_json(&entry.derivation_json)?;
        let drv_name = declared
            .name()
            .strip_suffix(".drv")
            .ok_or_else(|| "remote-nix-derivation-closure-name-invalid".to_string())?;
        let computed = derivation
            .calculate_derivation_path_with_store_dir(drv_name, store_prefix)
            .map_err(|error| format!("remote-nix-derivation-closure-path-computation: {error}"))?;
        if computed != declared {
            return Err(format!(
                "remote-nix-derivation-closure-path-mismatch:{}:computed={}",
                entry.drv_path,
                computed.to_absolute_path_with_prefix(store_prefix)
            ));
        }
        if entry.drv_path == root_drv_path {
            if entry.derivation_json != root_drv_json {
                return Err("remote-nix-derivation-closure-root-drift".to_string());
            }
            has_root = true;
        }
        total_bytes = total_bytes.saturating_add(entry.derivation_json.len());
        if total_bytes > MAX_REMOTE_CLOSURE_BYTES {
            return Err("remote-nix-derivation-closure-bytes".to_string());
        }
        if by_path.insert(entry.drv_path.clone(), entry).is_some() {
            return Err("remote-nix-derivation-closure-duplicate".to_string());
        }
    }
    if !has_root {
        return Err("remote-nix-derivation-closure-root-missing".to_string());
    }
    let hdm_by_path: std::collections::BTreeMap<String, [u8; 32]> = by_path
        .iter()
        .map(|(path, entry)| {
            decode_hex_32(&entry.hash_derivation_modulo)
                .map(|bytes| (path.clone(), bytes))
                .ok_or_else(|| "remote-nix-derivation-closure-hdm-invalid".to_string())
        })
        .collect::<Result<_, String>>()?;
    for entry in by_path.values() {
        let derivation = parse_remote_derivation_json(&entry.derivation_json)?;
        let computed = derivation.hash_derivation_modulo_with_store_dir(
            |input| hdm_by_path.get(&input.to_absolute_path_with_prefix(store_prefix)).copied().unwrap_or([0u8; 32]),
            store_prefix,
        );
        if data_encoding::HEXLOWER.encode(&computed) != entry.hash_derivation_modulo {
            return Err("remote-nix-derivation-closure-hdm-mismatch".to_string());
        }
    }
    debug_assert!(by_path.contains_key(root_drv_path));
    debug_assert!(!root.outputs.is_empty());
    Ok(())
}

pub(super) fn decode_hex_32(value: &str) -> Option<[u8; 32]> {
    let bytes = data_encoding::HEXLOWER.decode(value.as_bytes()).ok()?;
    <[u8; 32]>::try_from(bytes.as_slice()).ok()
}

pub(super) fn validate_remote_payload_json_size(payload_json: &str) -> Result<(), String> {
    if payload_json.is_empty() {
        return Err("remote-build-payload-empty".to_string());
    }
    if payload_json.len() > MAX_REMOTE_BUILD_PAYLOAD_BYTES {
        return Err(format!("remote-build-payload-exceeds-{MAX_REMOTE_BUILD_PAYLOAD_BYTES}"));
    }
    Ok(())
}

pub(super) fn validate_expected_outputs(outputs: &[RemoteExpectedOutput], store_prefix: &str) -> Result<(), String> {
    if outputs.is_empty() {
        return Err("remote-expected-outputs-empty".to_string());
    }
    if outputs.len() > MAX_REMOTE_EXPECTED_OUTPUTS {
        return Err(format!("remote-expected-output-count-exceeds-{MAX_REMOTE_EXPECTED_OUTPUTS}"));
    }
    let mut names = BTreeSet::new();
    for output in outputs {
        let output_id = crate::remote_nominal::RemoteOutputId::new(&output.name)
            .map_err(|error| format!("remote-expected-output-name-{}", error.as_str()))?;
        if !names.insert(output_id.as_str().to_string()) {
            return Err("remote-expected-output-name-duplicate".to_string());
        }
        if let Some(logical_path) = &output.logical_path
            && (logical_path.is_empty() || !logical_path.starts_with(store_prefix))
        {
            return Err("remote-expected-output-store-prefix-mismatch".to_string());
        }
    }
    debug_assert_eq!(names.len(), outputs.len());
    debug_assert!(outputs.len() <= MAX_REMOTE_EXPECTED_OUTPUTS);
    Ok(())
}

pub(super) fn validate_action_spec(
    action_id: &str,
    spec: &RemoteActionSpec,
    expected_outputs: &[RemoteExpectedOutput],
) -> Result<(), String> {
    if spec.schema != REMOTE_ACTION_SPEC_SCHEMA {
        return Err("remote-action-schema-unsupported".to_string());
    }
    if spec.action_id != action_id {
        return Err("remote-action-id-mismatch".to_string());
    }
    if spec.builder.is_empty() || spec.system.is_empty() {
        return Err("remote-action-executor-field-empty".to_string());
    }
    validate_action_outputs(&spec.outputs, expected_outputs)
}

pub(super) fn validate_action_outputs(
    outputs: &[String],
    expected_outputs: &[RemoteExpectedOutput],
) -> Result<(), String> {
    if outputs.is_empty() {
        return Err("remote-action-outputs-empty".to_string());
    }
    if outputs.len() > MAX_REMOTE_EXPECTED_OUTPUTS {
        return Err(format!("remote-action-output-count-exceeds-{MAX_REMOTE_EXPECTED_OUTPUTS}"));
    }
    let mut action_names = BTreeSet::new();
    for output in outputs {
        let output_id = crate::remote_nominal::RemoteOutputId::new(output)
            .map_err(|error| format!("remote-action-output-name-{}", error.as_str()))?;
        if !action_names.insert(output_id.as_str().to_string()) {
            return Err("remote-action-output-name-duplicate".to_string());
        }
    }
    let expected_names = expected_outputs.iter().map(|output| output.name.clone()).collect::<BTreeSet<_>>();
    if action_names != expected_names {
        return Err("remote-action-expected-output-mismatch".to_string());
    }
    debug_assert_eq!(action_names.len(), outputs.len());
    debug_assert_eq!(action_names, expected_names);
    Ok(())
}

pub(super) fn validate_derivation_plan_identity(
    paths: (&str, &str),
    derivation: &nix_compat::derivation::Derivation,
    expected_outputs: &[RemoteExpectedOutput],
    store_prefix: &str,
) -> Result<(), String> {
    let (declared_drv_path, computed_drv_path) = paths;
    if declared_drv_path != computed_drv_path {
        return Err("remote-derivation-path-mismatch".to_string());
    }
    validate_derivation_expected_outputs(derivation, expected_outputs, store_prefix)
}

pub(super) fn validate_derivation_expected_outputs(
    derivation: &nix_compat::derivation::Derivation,
    expected_outputs: &[RemoteExpectedOutput],
    store_prefix: &str,
) -> Result<(), String> {
    for expected in expected_outputs {
        let output = derivation
            .outputs
            .get(&expected.name)
            .ok_or_else(|| "remote-derivation-expected-output-unknown".to_string())?;
        match (&output.path, &expected.logical_path) {
            (Some(path), Some(expected_logical_path)) => {
                let logical_path = path.to_absolute_path_with_prefix(store_prefix);
                if &logical_path != expected_logical_path {
                    return Err("remote-derivation-output-path-mismatch".to_string());
                }
            }
            (Some(_), None) => return Err("remote-derivation-output-path-missing".to_string()),
            (None, Some(_)) => return Err("remote-derivation-output-path-unexpected".to_string()),
            (None, None) => {}
        }
    }
    debug_assert!(expected_outputs.len() <= derivation.outputs.len());
    debug_assert!(expected_outputs.iter().all(|expected| derivation.outputs.contains_key(&expected.name)));
    Ok(())
}

pub(super) fn remote_action_command_args(spec: &RemoteActionSpec) -> Result<Vec<String>, String> {
    let mut command_args = Vec::with_capacity(spec.args.len().saturating_add(1));
    command_args.push(spec.builder.clone());
    command_args.extend(spec.args.clone());
    validate_command_args(&command_args)?;
    Ok(command_args)
}

pub(super) fn remote_derivation_command_args(
    derivation: &nix_compat::derivation::Derivation,
) -> Result<Vec<String>, String> {
    let mut command_args = Vec::with_capacity(derivation.arguments.len().saturating_add(1));
    command_args.push(derivation.builder.clone());
    command_args.extend(derivation.arguments.clone());
    validate_command_args(&command_args)?;
    Ok(command_args)
}

pub(super) fn validate_command_args(command_args: &[String]) -> Result<(), String> {
    if command_args.len() > MAX_REMOTE_EXECUTOR_ARGS {
        return Err(format!("remote-executor-arg-count-exceeds-{MAX_REMOTE_EXECUTOR_ARGS}"));
    }
    if command_args.first().map(String::is_empty).unwrap_or(true) {
        return Err("remote-executor-builder-empty".to_string());
    }
    Ok(())
}

pub(super) fn validate_command_env(env: &BTreeMap<String, String>) -> Result<(), String> {
    if env.len() > MAX_REMOTE_EXECUTOR_ENV_VARS {
        return Err(format!("remote-executor-env-count-exceeds-{MAX_REMOTE_EXECUTOR_ENV_VARS}"));
    }
    for (name, value) in env {
        if name.is_empty() {
            return Err("remote-executor-env-name-empty".to_string());
        }
        if value.len() > MAX_REMOTE_EXECUTOR_ENV_VALUE_BYTES {
            return Err(format!("remote-executor-env-value-exceeds-{MAX_REMOTE_EXECUTOR_ENV_VALUE_BYTES}"));
        }
    }
    Ok(())
}

pub(super) fn remote_derivation_env_utf8(
    derivation: &nix_compat::derivation::Derivation,
) -> Result<BTreeMap<String, String>, String> {
    if derivation.environment.len() > MAX_REMOTE_EXECUTOR_ENV_VARS {
        return Err(format!("remote-executor-env-count-exceeds-{MAX_REMOTE_EXECUTOR_ENV_VARS}"));
    }
    let mut env_entries = Vec::with_capacity(derivation.environment.len());
    for (name, value) in &derivation.environment {
        let value = String::from_utf8(value.to_vec()).map_err(|_| "remote-derivation-env-non-utf8".to_string())?;
        env_entries.push((name.clone(), value));
    }
    let env = env_entries.into_iter().collect::<BTreeMap<_, _>>();
    validate_command_env(&env)?;
    Ok(env)
}

pub(super) fn remote_action_spec_digest(spec: &RemoteActionSpec) -> Result<String, String> {
    let bytes = serde_json::to_vec(spec).map_err(|err| format!("remote-action-spec-digest-json-invalid: {err}"))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

pub(super) fn remote_derivation_digest(derivation: &nix_compat::derivation::Derivation, store_prefix: &str) -> String {
    blake3::hash(&derivation.to_aterm_bytes_with_store_dir(store_prefix)).to_hex().to_string()
}

pub(super) fn finish_remote_executable_plan(
    request: &ConcreteBuildRequest,
    source: RemoteExecutablePlanSource,
    command_args: Vec<String>,
    command_env: BTreeMap<String, String>,
    system: String,
) -> Result<RemoteExecutablePlan, String> {
    let source_facts = match &source {
        RemoteExecutablePlanSource::Action {
            action_id,
            schema,
            spec_digest_blake3,
        } => crunch_remote_core::receipt::ExecutableSourceFacts::Action {
            action_id,
            schema,
            spec_digest_blake3,
        },
        RemoteExecutablePlanSource::Derivation {
            declared_drv_path,
            computed_drv_path,
            drv_name,
            drv_digest_blake3,
        } => crunch_remote_core::receipt::ExecutableSourceFacts::Derivation {
            declared_drv_path,
            computed_drv_path,
            drv_name,
            drv_digest_blake3,
        },
    };
    let digest =
        crunch_remote_core::receipt::executable_plan_digest(crunch_remote_core::receipt::ExecutablePlanFacts {
            request_id: &request.request_id,
            store_prefix: &request.store_prefix,
            source: source_facts,
            system: &system,
            command_args: &command_args,
            command_env: &command_env,
            expected_outputs: request.expected_outputs.iter().map(|output| {
                crunch_remote_core::receipt::ExpectedOutputFacts {
                    name: &output.name,
                    logical_path: output.logical_path.as_deref(),
                }
            }),
        })
        .map_err(|reason| reason.as_str().to_string())?;
    let plan_digest_blake3 = blake3::Hash::from_bytes(digest).to_hex().to_string();
    let plan = RemoteExecutablePlan {
        request_id: request.request_id.clone(),
        store_prefix: request.store_prefix.clone(),
        source,
        command_args,
        command_env,
        system,
        expected_outputs: request.expected_outputs.clone(),
        plan_digest_blake3,
    };
    debug_assert!(is_blake3_hex_digest(&plan.plan_digest_blake3));
    debug_assert_eq!(plan.expected_outputs.len(), request.expected_outputs.len());
    Ok(plan)
}

pub(super) fn hash_labeled_str(hasher: &mut blake3::Hasher, label: &str, value: impl AsRef<str>) {
    let value = value.as_ref();
    hasher.update(label.as_bytes());
    hasher.update(b":");
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
}

pub(super) fn default_remote_action_system() -> String {
    DEFAULT_REMOTE_ACTION_SYSTEM.to_string()
}

pub fn remote_client_request_frames(client: &RemoteLoopbackClient) -> Vec<RemoteFrame> {
    vec![
        RemoteFrame::Hello {
            hello: client.hello.clone(),
        },
        RemoteFrame::AuthTicket {
            auth: client.auth.clone(),
        },
        RemoteFrame::BuildRequest {
            request: Box::new(client.request.clone()),
        },
        RemoteFrame::InputManifest {
            manifest: client.input_manifest.clone(),
        },
        RemoteFrame::InputUpload {
            upload: RemoteInputUpload {
                request_id: client.request.request_id.clone(),
                refs: client.uploaded_input_refs.clone(),
                byte_count: client.request.upload_bytes,
                artifacts: Vec::new(),
                streamed: false,
            },
        },
    ]
}

pub fn plan_remote_stdio_client_dispatch(
    input: RemoteClientDerivationInput,
    options: &RemoteClientBuildOptions,
) -> Result<RemoteClientDispatchPlan, String> {
    plan_remote_client_dispatch_for_binding(input, options, RemoteTransportBinding::Stdio)
}

#[cfg(test)]
pub fn plan_remote_ssh_stdio_client_dispatch(
    input: RemoteClientDerivationInput,
    options: &RemoteClientBuildOptions,
) -> Result<RemoteClientDispatchPlan, String> {
    plan_remote_client_dispatch_for_binding(input, options, RemoteTransportBinding::SshStdio)
}

/// Plan one concrete request for a pool goal executor. The request already
/// carries the derivation payload, expected outputs, and transfer policy.
pub fn plan_remote_stdio_request_dispatch(
    request: ConcreteBuildRequest,
    options: &RemoteClientBuildOptions,
) -> Result<RemoteClientDispatchPlan, String> {
    plan_remote_request_dispatch_for_binding(request, options, RemoteTransportBinding::Stdio, "remote-pool-goal")
}

pub fn plan_remote_stdio_replay_dispatch(
    request: ConcreteBuildRequest,
    options: &RemoteClientBuildOptions,
) -> Result<RemoteClientDispatchPlan, String> {
    if request.production_attempt.is_some() || request.transfer_policy.is_some() {
        return Err("remote-replay-request-stale-authority".to_string());
    }
    if request.failure_replay.is_none() {
        return Err("remote-replay-binding-missing".to_string());
    }
    let dispatch = plan_remote_request_dispatch_for_binding(
        request,
        options,
        RemoteTransportBinding::Stdio,
        "remote-failure-replay",
    )?;
    debug_assert_eq!(dispatch.command.binding, RemoteTransportBinding::Stdio);
    debug_assert!(dispatch.client.request.failure_replay.is_some());
    Ok(dispatch)
}

pub(super) fn plan_remote_request_dispatch_for_binding(
    request: ConcreteBuildRequest,
    options: &RemoteClientBuildOptions,
    binding: RemoteTransportBinding,
    label: &str,
) -> Result<RemoteClientDispatchPlan, String> {
    validate_remote_client_options(options)?;
    plan_remote_executable_request(&request)?;
    if request.store_prefix != options.store_prefix {
        return Err("remote-request-store-prefix-mismatch".to_string());
    }
    let client = remote_loopback_client_for_request(request, options);
    let command = RemoteStdioCommand {
        binding,
        program: options.builder.program.clone(),
        args: options.builder.args.clone(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: options.build_time_limit_secs,
        production_transfer: None,
    };
    Ok(RemoteClientDispatchPlan {
        label: label.to_string(),
        command,
        client,
    })
}

pub(super) fn plan_remote_client_dispatch_for_binding(
    input: RemoteClientDerivationInput,
    options: &RemoteClientBuildOptions,
    binding: RemoteTransportBinding,
) -> Result<RemoteClientDispatchPlan, String> {
    validate_remote_client_options(options)?;
    let request = concrete_remote_derivation_request(&input, options)?;
    let client = remote_loopback_client_for_request(request, options);
    let command = RemoteStdioCommand {
        binding,
        program: options.builder.program.clone(),
        args: options.builder.args.clone(),
        input_frames: remote_client_request_frames(&client),
        timeout_secs: options.build_time_limit_secs,
        production_transfer: None,
    };
    Ok(RemoteClientDispatchPlan {
        label: input.label,
        command,
        client,
    })
}

pub fn concrete_remote_derivation_request(
    input: &RemoteClientDerivationInput,
    options: &RemoteClientBuildOptions,
) -> Result<ConcreteBuildRequest, String> {
    validate_remote_client_options(options)?;
    let drv_json = serde_json::to_string(&input.crunch_derivation)
        .map_err(|err| format!("remote-client-derivation-json-invalid: {err}"))?;
    let expected_outputs = remote_expected_outputs_from_derivation(&input.nix_derivation, &options.store_prefix)?;
    let input_refs = remote_input_refs_from_derivation(&input.nix_derivation, &options.store_prefix);
    let source_input_refs = remote_source_input_refs_from_derivation(&input.nix_derivation, &options.store_prefix);
    let upload_bytes = remote_input_ref_upload_bytes(&input_refs)?;
    let request = ConcreteBuildRequest {
        request_id: remote_client_request_id(&input.label, &input.drv_path, &options.store_prefix),
        endpoint_binding: options.endpoint_binding.clone(),
        store_prefix: options.store_prefix.clone(),
        input_refs,
        source_input_refs,
        upload_bytes,
        build_time_limit_secs: options.build_time_limit_secs,
        contains_raw_frontend_eval: false,
        payload: RemoteConcreteBuildPayload::Derivation {
            drv_path: input.drv_path.to_absolute_path_with_prefix(&options.store_prefix),
            drv_json,
        },
        expected_outputs,
        production_attempt: None,
        transfer_policy: None,
        resource_requirements: None,
        locality_scope: None,
        failure_debug_policy: default_remote_failure_debug_policy(),
        failure_replay: None,
    };
    debug_assert_eq!(request.store_prefix, options.store_prefix);
    debug_assert!(is_blake3_hex_digest(&request.request_id));
    Ok(request)
}

pub fn remote_expected_outputs_from_derivation(
    derivation: &nix_compat::derivation::Derivation,
    store_prefix: &str,
) -> Result<Vec<RemoteExpectedOutput>, String> {
    if !store_prefix.starts_with('/') {
        return Err("remote-client-store-prefix-not-absolute".to_string());
    }
    if derivation.outputs.is_empty() {
        return Err("remote-client-outputs-empty".to_string());
    }
    if derivation.outputs.len() > MAX_REMOTE_EXPECTED_OUTPUTS {
        return Err(format!("remote-client-output-count-exceeds-{MAX_REMOTE_EXPECTED_OUTPUTS}"));
    }
    let mut outputs = Vec::with_capacity(derivation.outputs.len());
    for (name, output) in &derivation.outputs {
        outputs.push(RemoteExpectedOutput {
            name: name.clone(),
            logical_path: output.path.as_ref().map(|path| path.to_absolute_path_with_prefix(store_prefix)),
        });
    }
    Ok(outputs)
}

pub fn remote_input_refs_from_derivation(
    derivation: &nix_compat::derivation::Derivation,
    store_prefix: &str,
) -> Vec<String> {
    let mut refs =
        Vec::with_capacity(derivation.input_derivations.len().saturating_add(derivation.input_sources.len()));
    refs.extend(derivation.input_derivations.keys().map(|path| path.to_absolute_path_with_prefix(store_prefix)));
    refs.extend(derivation.input_sources.iter().map(|path| path.to_absolute_path_with_prefix(store_prefix)));
    refs.sort();
    refs.dedup();
    refs
}

pub fn remote_source_input_refs_from_derivation(
    derivation: &nix_compat::derivation::Derivation,
    store_prefix: &str,
) -> Vec<String> {
    let mut refs = derivation
        .input_sources
        .iter()
        .map(|path| path.to_absolute_path_with_prefix(store_prefix))
        .collect::<Vec<_>>();
    refs.sort();
    refs.dedup();
    refs
}

pub fn remote_input_ref_upload_bytes(input_refs: &[String]) -> Result<u64, String> {
    let mut total = 0_u64;
    for input_ref in input_refs {
        let len = u64::try_from(input_ref.len()).map_err(|_| "remote-client-input-ref-size-overflow".to_string())?;
        total = total.checked_add(len).ok_or_else(|| "remote-client-input-upload-bytes-overflow".to_string())?;
    }
    if total > MAX_REMOTE_UPLOAD_BYTES {
        return Err("remote-client-input-upload-bytes-exceeded".to_string());
    }
    Ok(total)
}

pub(super) fn validate_remote_client_options(options: &RemoteClientBuildOptions) -> Result<(), String> {
    if options.store_prefix.is_empty() || !options.store_prefix.starts_with('/') {
        return Err("remote-client-store-prefix-not-absolute".to_string());
    }
    if options.builder.endpoint_id.is_empty() {
        return Err("remote-client-builder-endpoint-empty".to_string());
    }
    if options.builder.program.as_os_str().is_empty() {
        return Err("remote-client-builder-program-empty".to_string());
    }
    if options.trusted_output_keys.is_empty() {
        return Err("remote-client-trusted-output-keys-empty".to_string());
    }
    if options.build_time_limit_secs == 0 || options.build_time_limit_secs > MAX_REMOTE_BUILD_TIME_SECS {
        return Err("remote-client-build-time-limit-invalid".to_string());
    }
    Ok(())
}

pub(super) fn remote_loopback_client_for_request(
    request: ConcreteBuildRequest,
    options: &RemoteClientBuildOptions,
) -> RemoteLoopbackClient {
    let input_manifest = RemoteInputManifest {
        request_id: request.request_id.clone(),
        store_prefix: request.store_prefix.clone(),
        input_refs: request.input_refs.clone(),
        closure_refs: request.input_refs.clone(),
    };
    let session_id = remote_client_session_id(&request.request_id);
    let client = RemoteLoopbackClient {
        session_id,
        hello: RemoteHello {
            alpn: REMOTE_PROTOCOL_ALPN.to_string(),
            version: REMOTE_PROTOCOL_VERSION,
            endpoint_id: options.builder.endpoint_id.clone(),
            capabilities: options.transfer_capabilities.as_capability_labels(),
            workspace_policy: None,
        },
        auth: TicketAuthRequest {
            ticket_id: options.ticket.ticket_id.clone(),
            secret: options.ticket.secret.clone(),
            client_endpoint: options.client_endpoint.clone(),
            now_unix_s: options.now_unix_s,
            attenuated_grant: None,
        },
        uploaded_input_refs: request.input_refs.clone(),
        request,
        input_manifest,
        trusted_output_keys: options.trusted_output_keys.clone(),
        transfer_capabilities: options.transfer_capabilities,
    };
    debug_assert_eq!(client.hello.endpoint_id, options.builder.endpoint_id);
    debug_assert_eq!(client.input_manifest.request_id, client.request.request_id);
    client
}

pub fn remote_client_request_id(label: &str, drv_path: &StorePath<String>, store_prefix: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "kind", REMOTE_CLIENT_REQUEST_ID_LABEL);
    hash_labeled_str(&mut hasher, "label", label);
    hash_labeled_str(&mut hasher, "drv-path", drv_path.to_absolute_path_with_prefix(store_prefix));
    hasher.finalize().to_hex().to_string()
}

pub(super) fn remote_client_session_id(request_id: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_labeled_str(&mut hasher, "kind", REMOTE_CLIENT_SESSION_ID_LABEL);
    hash_labeled_str(&mut hasher, "request-id", request_id);
    hasher.finalize().to_hex().to_string()
}
