# Remote build farm configuration contract.
#
# Defines the typed, provider-neutral schema for remote builder pools,
# capability profiles, transfer limits, output trust roots, fallback
# policy, and publisher profiles.
#
# Runtime Rust consumes the evaluated JSON export of this contract.
# Provider-specific transport details remain inside adapters.
#
# r[impl remote_builds.production_operator_configuration]
#
# Nickel record contracts may carry at most one field without a definition,
# so every record that declares several required fields is expressed as an
# open defaults contract that fills the defaulted fields, followed by the
# shape check for the required fields. The Rust glue layer stays the
# admission authority for the evaluated configuration.

let { Shape, .. } = import "contracts.ncl" in

let RemoteTransportMode = [|
  'stdio,
  'ssh-stdio,
  'p2p,
|] in

let RemoteSandboxMode = [|
  'practical,
  'strict,
|] in

let RemoteNetworkMode = [|
  'none,
  'local,
  'full,
|] in

let RemoteFallbackPolicy = [|
  'never,
  'always,
  'trusted-only,
|] in

let DefaultRemoteConcurrency = 1 in
let DefaultRemoteUploadBytes = 1073741824 in
let DefaultRemoteBuildTimeSecs = 3600 in
let DefaultRemoteRetryAttempts = 3 in
let DefaultRemoteRetryDelaySecs = 5 in
let DefaultRemoteAttemptTimeoutSecs = DefaultRemoteBuildTimeSecs in
let DefaultTransferChunkBytes = 65536 in
let DefaultTransferInFlightBytes = 1048576 in
let DefaultTransferInFlightChunks = 16 in
let DefaultTransferBufferedChunks = 16 in
let DefaultTransferArtifacts = 4096 in
let DefaultTransferChunks = 65536 in
let DefaultTransferTotalBytes = DefaultRemoteUploadBytes in
let DefaultTransferCheckpointBytes = 262144 in
let DefaultTransferIdleProgressSteps = 1024 in
let DefaultTransferReplayRounds = 4 in
let DefaultTransferControlBytes = 1048576 in
let DefaultTelemetryEventCapacity = 1024 in
let DefaultTelemetryBatchSize = 128 in
let DefaultOtlpTimeoutMs = 2000 in
let DefaultFailureDebugMetadataBytes = 1048576 in
let DefaultFailureDebugObjectBytes = 67108864 in
let DefaultFailureDebugRetentionSecs = 604800 in
let DefaultFailureCaptureFiles = 32 in
let DefaultFailureCaptureTotalBytes = 16777216 in
let DefaultFailureCaptureFileBytes = 8388608 in
let DefaultFailureCaptureDepth = 16 in

let RemoteTelemetryPolicy = {
  event_capacity
    | doc "Maximum provider-neutral lifecycle events admitted per export cycle"
    | Number
    | default = DefaultTelemetryEventCapacity,
  batch_size
    | doc "Maximum events carried by one exporter batch"
    | Number
    | default = DefaultTelemetryBatchSize,
} in

let RemotePrometheusTelemetry = {
  enabled
    | doc "Opt in to atomic Prometheus node-textfile snapshots"
    | Bool
    | default = false,
  textfile_path
    | doc "Existing non-symlinked node-textfile collector directory and output path"
    | String
    | default = "",
} in

let RemoteOtlpTelemetry = {
  enabled
    | doc "Opt in to OTLP/HTTP metrics delivery; plaintext endpoints must be literal loopback addresses"
    | Bool
    | default = false,
  endpoint
    | doc "Loopback OTLP/HTTP metrics endpoint without credentials, query, or fragment"
    | String
    | default = "",
  timeout_ms
    | doc "Bounded connect, write, and response timeout"
    | Number
    | default = DefaultOtlpTimeoutMs,
} in

let RemoteTelemetryExport = {
  telemetry | RemoteTelemetryPolicy | default = {},
  prometheus | RemotePrometheusTelemetry | default = {},
  otlp | RemoteOtlpTelemetry | default = {},
} in

let RemoteTraceContext = {
  enabled
    | doc "Opt in to bounded W3C TRACEPARENT/TRACESTATE propagation for diagnostics only"
    | Bool
    | default = false,
} in

let RemoteFailureCapturePolicy = {
  enabled
    | doc "Opt in to allowlisted failed-sandbox regular-file capture before cleanup"
    | Bool
    | default = false,
  allowed_relative_paths
    | doc "Exact normalized relative sandbox paths allowed for capture"
    | Array String
    | default = [],
  sensitivity
    | [| 'public-diagnostic, 'restricted-diagnostic |]
    | default = 'restricted-diagnostic,
  file_count_max | Number | default = DefaultFailureCaptureFiles,
  total_bytes_max | Number | default = DefaultFailureCaptureTotalBytes,
  file_bytes_max | Number | default = DefaultFailureCaptureFileBytes,
  depth_max | Number | default = DefaultFailureCaptureDepth,
  failure_mode
    | [| 'diagnostic-only |]
    | default = 'diagnostic-only,
} in

let RemoteFailureDebugPolicy = {
  policy_name | String | default = "mantle-remote-failure-debug-default-v1",
  metadata_bytes_max | Number | default = DefaultFailureDebugMetadataBytes,
  object_bytes_max | Number | default = DefaultFailureDebugObjectBytes,
  retention_secs | Number | default = DefaultFailureDebugRetentionSecs,
  replay_enabled
    | doc "Allow explicit replay planning and execution; replay always receives new authority"
    | Bool
    | default = false,
  capture | RemoteFailureCapturePolicy | default = {},
} in

let RemoteTransferPolicy = {
  chunk_bytes_max | Number | default = DefaultTransferChunkBytes,
  in_flight_bytes_max | Number | default = DefaultTransferInFlightBytes,
  in_flight_chunks_max | Number | default = DefaultTransferInFlightChunks,
  buffered_chunks_max | Number | default = DefaultTransferBufferedChunks,
  artifact_count_max | Number | default = DefaultTransferArtifacts,
  chunk_count_max | Number | default = DefaultTransferChunks,
  total_bytes_max | Number | default = DefaultTransferTotalBytes,
  checkpoint_bytes_max | Number | default = DefaultTransferCheckpointBytes,
  idle_progress_steps_max | Number | default = DefaultTransferIdleProgressSteps,
  replay_rounds_max | Number | default = DefaultTransferReplayRounds,
  control_bytes_max | Number | default = DefaultTransferControlBytes,
} in

let NamedResourceQuantityDefaults = {
  name | String | optional,
  quantity
    | doc "Positive bounded quantity validated by the Rust admission core"
    | Number
    | optional,
  ..
} in
let NamedResourceQuantityRequired = {
  name : String,
  quantity : Number,
} in
let NamedResourceQuantity = std.contract.Sequence [
  NamedResourceQuantityDefaults,
  Shape [ ] NamedResourceQuantityRequired,
] in

let RemoteResourceVectorDefaults = {
  cpu_units | Number | optional,
  memory_bytes | Number | optional,
  scratch_bytes | Number | optional,
  accelerators | Array NamedResourceQuantity | default = [],
  named_tokens
    | doc "Opaque scarce-token quantities; never credentials"
    | Array NamedResourceQuantity
    | default = [],
  ..
} in
let RemoteResourceVectorRequired = {
  cpu_units : Number,
  memory_bytes : Number,
  scratch_bytes : Number,
} in
let RemoteResourceVector = std.contract.Sequence [
  RemoteResourceVectorDefaults,
  Shape [ "accelerators", "named_tokens" ] RemoteResourceVectorRequired,
] in

let RemoteResourceInventory = {
  total : RemoteResourceVector,
} in

let RemoteResourceRequirementsDefaults = {
  quantities | RemoteResourceVector | optional,
  semantic_accelerator_classes
    | doc "Semantic classes affect action identity; quantities remain scheduling-only"
    | Array String
    | default = [],
  ..
} in
let RemoteResourceRequirementsRequired = {
  quantities : RemoteResourceVector,
} in
let RemoteResourceRequirements = std.contract.Sequence [
  RemoteResourceRequirementsDefaults,
  Shape [ "semantic_accelerator_classes" ] RemoteResourceRequirementsRequired,
] in

let RemoteLocalityPolicy = {
  basis | [| 'receiver-verified |] | default = 'receiver-verified,
  stale | [| 'reject |] | default = 'reject,
  unverified | [| 'no-verified-content |] | default = 'no-verified-content,
} in

let RemoteRetryPolicy = {
  max_attempts
    | doc "Total bounded attempts, including the initial assignment"
    | Number
    | default = DefaultRemoteRetryAttempts,
  retry_delay_secs
    | doc "Provider-neutral delay before a retry becomes eligible"
    | Number
    | default = DefaultRemoteRetryDelaySecs,
  attempt_timeout_secs
    | doc "Per-attempt timeout evaluated against coordinator-supplied time facts"
    | Number
    | default = DefaultRemoteAttemptTimeoutSecs,
} in

let RemoteWorkspacePolicy = {
  modes
    | doc "Workspace modes this endpoint admits; mutable-session must be explicitly listed"
    | Array [| 'none, 'immutable-snapshot, 'mutable-session |]
    | default = ['none],
  authority_class
    | doc "Authority partition used in workspace compatibility and lease checks"
    | String
    | default = "local-default",
  guest_paths
    | doc "Stable guest mount paths admitted by this endpoint"
    | Array String
    | default = ["/build/.mantle-workspace"],
  workspace_count_max | Number | default = 64,
  bytes_max | Number | default = 4294967296,
  files_max | Number | default = 100000,
  snapshots_max | Number | default = 8,
  idle_generations_max | Number | default = 16,
  age_generations_max | Number | default = 256,
  quarantine_count_max | Number | default = 16,
} in

let RemoteCapabilityProfile = {
  system
    | doc "Target system triple"
    | String
    | default = "x86_64-linux",
  sandbox_mode
    | RemoteSandboxMode
    | default = 'practical,
  network_mode
    | RemoteNetworkMode
    | default = 'none,
  features
    | Array String
    | default = [],
  worker_generation
    | doc "Positive monotonic worker/content generation; advance before restart or destructive cache changes"
    | Number
    | default = 1,
  max_concurrency
    | doc "Maximum parallel builds on this builder"
    | Number
    | default = DefaultRemoteConcurrency,
  resource_inventory
    | doc "Explicit quantified capacity; absence is never inferred from concurrency"
    | RemoteResourceInventory
    | optional,
  max_upload_bytes
    | doc "Maximum upload size per request"
    | Number
    | default = DefaultRemoteUploadBytes,
  max_build_time_secs
    | doc "Maximum build duration"
    | Number
    | default = DefaultRemoteBuildTimeSecs,
  retry_policy
    | RemoteRetryPolicy
    | default = {},
  transfer_policy
    | doc "Bounded resumable transfer, receiver credit, checkpoint, and replay policy"
    | RemoteTransferPolicy
    | default = {},
  workspace_policy
    | doc "Explicit workspace registration, compatibility, quota, and retention policy"
    | RemoteWorkspacePolicy
    | default = {},
} in

let TrustRootDefaults = {
  public_key_name
    | doc "Verifier name (e.g. cache.example.com-1)"
    | String
    | optional,
  public_key_base64
    | doc "Ed25519 public key in base64"
    | String
    | optional,
  ..
} in
let TrustRootRequired = {
  public_key_name : String,
  public_key_base64 : String,
} in
let TrustRoot = std.contract.Sequence [
  TrustRootDefaults,
  Shape [ ] TrustRootRequired,
] in

let RemoteEndpointDefaults = {
  endpoint_id
    | doc "Unique identifier for this remote builder endpoint"
    | String
    | optional,
  transport
    | RemoteTransportMode
    | default = 'stdio,
  profile
    | RemoteCapabilityProfile
    | default = {},
  credential_reference
    | doc "Shell-owned handle name for a caller-owned bearer; never a bearer value or FD number"
    | String
    | optional,
  transport_program
    | doc "Absolute transport executable for this endpoint; verified before use"
    | String
    | optional,
  transport_program_digest_blake3
    | doc "Declared BLAKE3 identity of the transport executable; verified before use"
    | String
    | optional,
  transport_args
    | doc "Bounded static transport arguments; credentials and shell syntax are forbidden"
    | Array String
    | default = [],
  p2p_endpoint_uri
    | doc "Iroh 1.5.0 QUIC worker endpoint URI (iroh://<64-hex>[?addr=<ip:port>]) for p2p transport"
    | String
    | optional,
  trusted_output_keys
    | doc "Separate full output-verification keys for this endpoint; names alone are not authority"
    | Array TrustRoot
    | default = [],
  ..
} in
let RemoteEndpointRequired = {
  endpoint_id : String,
} in
let RemoteEndpoint = std.contract.Sequence [
  RemoteEndpointDefaults,
  Shape [
    "transport",
    "profile",
    "credential_reference",
    "trusted_output_keys",
    "transport_program",
    "transport_program_digest_blake3",
    "transport_args",
    "p2p_endpoint_uri",
  ] RemoteEndpointRequired,
] in

let PublisherProfile = {
  mode
    | doc "Publication target type"
    | [| 'nix-cache, 'local-archive, 's3 |]
    | default = 'nix-cache,
  target_url
    | doc "Publication endpoint URL"
    | String
    | default = "",
  trusted_public_keys
    | Array TrustRoot
    | default = [],
} in

let BatchDispatcherCommandDefaults = {
  program
    | doc "Absolute executable path; the adapter verifies its BLAKE3 digest before every operation"
    | String
    | optional,
  expected_digest_blake3 | String | optional,
  args
    | doc "Bounded static arguments; credentials and policy secrets are forbidden"
    | Array String
    | default = [],
  timeout_secs | Number | optional,
  stdout_limit_bytes | Number | optional,
  stderr_limit_bytes | Number | optional,
  ..
} in
let BatchDispatcherCommandRequired = {
  program : String,
  expected_digest_blake3 : String,
  timeout_secs : Number,
  stdout_limit_bytes : Number,
  stderr_limit_bytes : Number,
} in
let BatchDispatcherCommand = std.contract.Sequence [
  BatchDispatcherCommandDefaults,
  Shape [ "args" ] BatchDispatcherCommandRequired,
] in

let BatchEnvironmentHandleDefaults = {
  name
    | doc "Allowlisted shell-owned environment handle name; values never enter canonical records"
    | String
    | optional,
  ..
} in
let BatchEnvironmentHandleRequired = {
  name : String,
} in
let BatchEnvironmentHandle = std.contract.Sequence [
  BatchEnvironmentHandleDefaults,
  Shape [ ] BatchEnvironmentHandleRequired,
] in

let BatchDispatcherProfileDefaults = {
  instance_id | String | optional,
  generation | Number | optional,
  adapter
    | [| 'direct-process-v1, 'slurm-cli-v1 |]
    | optional,
  protocol_schema | String | default = "mantle-batch-dispatch-adapter-v1",
  allowed_operations
    | Array [| 'submit, 'observe, 'cancel, 'reconcile |]
    | default = ['submit, 'observe, 'cancel, 'reconcile],
  provider_class | String | optional,
  submit | BatchDispatcherCommand | optional,
  observe | BatchDispatcherCommand | optional,
  cancel | BatchDispatcherCommand | optional,
  reconcile | BatchDispatcherCommand | optional,
  worker_program | String | optional,
  worker_program_digest_blake3 | String | optional,
  worker_args | Array String | default = [],
  environment_handles | Array BatchEnvironmentHandle | default = [],
  bootstrap_policy
    | [| 'direct-worker-exec-v1, 'fixed-template-v1 |]
    | default = 'direct-worker-exec-v1,
  redact_provider_output | Bool | default = true,
  startup_timeout_secs | Number | optional,
  terminal_timeout_secs | Number | optional,
  max_reconcile_attempts | Number | optional,
  ..
} in
let BatchDispatcherProfileRequired = {
  instance_id : String,
  generation : Number,
  adapter : [| 'direct-process-v1, 'slurm-cli-v1 |],
  provider_class : String,
  submit : BatchDispatcherCommand,
  observe : BatchDispatcherCommand,
  cancel : BatchDispatcherCommand,
  reconcile : BatchDispatcherCommand,
  worker_program : String,
  worker_program_digest_blake3 : String,
  startup_timeout_secs : Number,
  terminal_timeout_secs : Number,
  max_reconcile_attempts : Number,
} in
let BatchDispatcherProfile = std.contract.Sequence [
  BatchDispatcherProfileDefaults,
  Shape [
    "protocol_schema",
    "allowed_operations",
    "worker_args",
    "environment_handles",
    "bootstrap_policy",
    "redact_provider_output",
  ] BatchDispatcherProfileRequired,
] in

let RemotePoolSessionPolicy = {
  max_concurrency
    | doc "Concrete jobs this pool session may dispatch in parallel; never proof of capacity"
    | Number
    | default = DefaultRemoteConcurrency,
  job_count_max
    | doc "Concrete jobs this pool session may dispatch in total"
    | Number
    | default = 1000000,
  session_bytes_max
    | doc "Bytes this pool session may transfer in total"
    | Number
    | default = DefaultRemoteUploadBytes,
} in

let RemoteBuilderPoolContractDefaults = {
  pool_id
    | doc "Unique pool identifier"
    | String
    | optional,
  endpoints
    | Array RemoteEndpoint
    | optional,
  fallback_policy
    | RemoteFallbackPolicy
    | default = 'trusted-only,
  output_trust_roots
    | Array TrustRoot
    | default = [],
  publishers
    | Array PublisherProfile
    | default = [],
  session
    | doc "Bounded pool-session policy; ticket uses stay scoped to admitted concrete jobs"
    | RemotePoolSessionPolicy
    | default = {},
  ..
} in
let RemoteBuilderPoolContractRequired = {
  pool_id : String,
  endpoints : Array RemoteEndpoint,
} in
let RemoteBuilderPoolContract = std.contract.Sequence [
  RemoteBuilderPoolContractDefaults,
  Shape [
    "fallback_policy",
    "output_trust_roots",
    "publishers",
    "session",
  ] RemoteBuilderPoolContractRequired,
] in

{
  RemoteBuilderPool
    | doc "A configured remote builder pool with typed capability and trust facts."
    = RemoteBuilderPoolContract,

  RemoteTelemetry
    | doc "Bounded disabled-by-default Prometheus and OTLP exporter configuration."
    = RemoteTelemetryExport,

  ResourceInventory = RemoteResourceInventory,
  ResourceRequirements = RemoteResourceRequirements,
  LocalityPolicy = RemoteLocalityPolicy,

  RemoteFailureDebug
    | doc "Bounded disabled-by-default remote failure capture and replay configuration."
    = RemoteFailureDebugPolicy,

  BatchDispatcher
    | doc "Typed confined external allocation dispatcher profile."
    = BatchDispatcherProfile,

  pools
    | doc "List of configured remote builder pools."
    | Array RemoteBuilderPoolContract
    | default = [],

  dispatchers
    | doc "Bounded external allocation dispatchers; empty disables external batch scheduling."
    | Array BatchDispatcherProfile
    | default = [],

  telemetry
    | doc "Disabled-by-default bounded remote lifecycle telemetry exporters."
    | RemoteTelemetryExport
    | default = {},

  trace_context
    | doc "Disabled-by-default W3C diagnostic trace propagation; never authoritative."
    | RemoteTraceContext
    | default = {},

  failure_debug
    | doc "Bounded remote-failure bundle, capture, retention, and replay policy; payload capture and replay are disabled by default."
    | RemoteFailureDebugPolicy
    | default = {},
}
