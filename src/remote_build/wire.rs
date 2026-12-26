#![forbid(unsafe_code)]

//! Pure remote-build protocol wire types, frame codec, and handshake/transition validators.

use zeroize::Zeroize;

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHello {
    pub alpn: String,
    pub version: u32,
    pub endpoint_id: String,
    pub capabilities: Vec<String>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub workspace_policy: Option<crate::remote_farm_config::RemoteWorkspacePolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedHello {
    pub endpoint_id: String,
    pub accepted_capabilities: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketAuthRequest {
    pub ticket_id: String,
    pub secret: String,
    /// Untrusted compatibility claim. Authorization ignores this value.
    pub client_endpoint: Option<String>,
    /// Untrusted compatibility claim. Authorization ignores this value.
    pub now_unix_s: u64,
    /// Optional holder-attenuated UCAN presentation. Absent for legacy bearer
    /// admission, which stays unchanged and is never described as delegated.
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub attenuated_grant: Option<attenuated_admission::AttenuatedGrantPresentation>,
}

impl TicketAuthRequest {
    pub(super) fn zeroize_secret(&mut self) {
        self.secret.zeroize();
    }
}

impl Drop for TicketAuthRequest {
    fn drop(&mut self) {
        self.zeroize_secret();
    }
}

impl std::fmt::Debug for TicketAuthRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TicketAuthRequest")
            .field("ticket_id", &self.ticket_id)
            .field("secret", &SECRET_REDACTION)
            .field("client_endpoint", &self.client_endpoint)
            .field("now_unix_s", &self.now_unix_s)
            .field("attenuated_grant", &self.attenuated_grant)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteTransportBinding {
    Loopback,
    Stdio,
    SshStdio,
    P2p,
}

impl RemoteTransportBinding {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Stdio => "stdio",
            Self::SshStdio => "ssh-stdio",
            Self::P2p => "p2p",
        }
    }
}

use crunch_remote_core::protocol::Direction as CoreDirection;
use crunch_remote_core::protocol::FrameKind as CoreFrameKind;
use crunch_remote_core::protocol::Phase as CorePhase;

// Wire DTO enums remain adapter-owned for stable Serde bytes. Exhaustive
// conversion makes the no_std core the sole transition-policy owner.
macro_rules! remote_wire_enum_conversion {
    ($wire:ident, $core:ident, [$($variant:ident),+ $(,)?]) => {
        impl From<$wire> for $core {
            fn from(value: $wire) -> Self {
                match value {
                    $($wire::$variant => Self::$variant,)+
                }
            }
        }
        impl From<$core> for $wire {
            fn from(value: $core) -> Self {
                match value {
                    $($core::$variant => Self::$variant,)+
                }
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteFrameDirection {
    ClientToBuilder,
    BuilderToClient,
}
remote_wire_enum_conversion!(RemoteFrameDirection, CoreDirection, [ClientToBuilder, BuilderToClient]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteProtocolPhase {
    Open,
    AwaitAuth,
    AwaitAuthOk,
    AwaitBuildRequest,
    AwaitInputManifest,
    AwaitMissingInputs,
    AwaitInputUpload,
    AwaitQueueAdmission,
    Queued,
    Building,
    AwaitOutputTransfer,
    Done,
    Failed,
}
remote_wire_enum_conversion!(RemoteProtocolPhase, CorePhase, [
    Open,
    AwaitAuth,
    AwaitAuthOk,
    AwaitBuildRequest,
    AwaitInputManifest,
    AwaitMissingInputs,
    AwaitInputUpload,
    AwaitQueueAdmission,
    Queued,
    Building,
    AwaitOutputTransfer,
    Done,
    Failed,
]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteFrameKind {
    Hello,
    TraceContext,
    TraceContextAck,
    AuthTicket,
    AuthOk,
    BuildRequest,
    InputManifest,
    MissingInputs,
    InputUpload,
    TransferManifest,
    TransferDemand,
    TransferCredit,
    TransferAcknowledgement,
    TransferComplete,
    BuildQueued,
    BuildStarted,
    BuildFinished,
    OutputTransferArtifact,
    OutputTransferDone,
    Done,
    Error,
}

impl RemoteFrameKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Hello => "hello",
            Self::TraceContext => "trace-context",
            Self::TraceContextAck => "trace-context-ack",
            Self::AuthTicket => "auth-ticket",
            Self::AuthOk => "auth-ok",
            Self::BuildRequest => "build-request",
            Self::InputManifest => "input-manifest",
            Self::MissingInputs => "missing-inputs",
            Self::InputUpload => "input-upload",
            Self::TransferManifest => "transfer-manifest",
            Self::TransferDemand => "transfer-demand",
            Self::TransferCredit => "transfer-credit",
            Self::TransferAcknowledgement => "transfer-acknowledgement",
            Self::TransferComplete => "transfer-complete",
            Self::BuildQueued => "build-queued",
            Self::BuildStarted => "build-started",
            Self::BuildFinished => "build-finished",
            Self::OutputTransferArtifact => "output-transfer-artifact",
            Self::OutputTransferDone => "output-transfer-done",
            Self::Done => "done",
            Self::Error => "error",
        }
    }
}
remote_wire_enum_conversion!(RemoteFrameKind, CoreFrameKind, [
    Hello,
    TraceContext,
    TraceContextAck,
    AuthTicket,
    AuthOk,
    BuildRequest,
    InputManifest,
    MissingInputs,
    InputUpload,
    TransferManifest,
    TransferDemand,
    TransferCredit,
    TransferAcknowledgement,
    TransferComplete,
    BuildQueued,
    BuildStarted,
    BuildFinished,
    OutputTransferArtifact,
    OutputTransferDone,
    Done,
    Error,
]);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAuthOk {
    pub builder_signing_keys: Vec<String>,
    pub accepted_capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTraceContextAck {
    pub health: RemoteTraceContextHealth,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInputManifest {
    pub request_id: String,
    pub store_prefix: String,
    pub input_refs: Vec<String>,
    pub closure_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInputUpload {
    pub request_id: String,
    pub refs: Vec<String>,
    pub byte_count: u64,
    #[serde(default = "empty_remote_values", skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<RemoteInputUploadArtifact>,
    #[serde(default = "remote_false")]
    pub streamed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteInputUploadArtifactKind {
    Nar,
}

/// Compatibility full-NAR fallback artifact. This whole-payload DTO is never
/// evidence for `RemoteTransferMode::Streaming`; production streaming uses the
/// bounded socket/stdio data plane in `crate::remote_transfer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInputUploadArtifact {
    pub request_id: String,
    pub input_ref: String,
    pub artifact_kind: RemoteInputUploadArtifactKind,
    pub digest_blake3: String,
    pub size_bytes: u64,
    pub payload: Vec<u8>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteInputUploadClass {
    Store,
    Source,
    Proof,
    SecretDescriptor,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInputUploadPrivacyPolicy {
    pub allowed_classes: BTreeSet<RemoteInputUploadClass>,
    pub max_objects: usize,
    pub max_bytes: u64,
}

#[cfg(test)]
impl Default for RemoteInputUploadPrivacyPolicy {
    fn default() -> Self {
        Self {
            allowed_classes: BTreeSet::from([
                RemoteInputUploadClass::Store,
                RemoteInputUploadClass::Source,
                RemoteInputUploadClass::Proof,
            ]),
            max_objects: MAX_REMOTE_INPUT_REFS,
            max_bytes: MAX_REMOTE_UPLOAD_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInputUploadPrivacySummary {
    pub store_objects: u32,
    pub source_objects: u32,
    pub proof_objects: u32,
    pub secret_descriptor_objects: u32,
    pub total_objects: u32,
    pub total_bytes: u64,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSourceUploadReadiness {
    pub identity: String,
    pub source_kind: String,
    pub ready_class: String,
    pub content_blake3: String,
    pub store_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteBuildFinished {
    pub request_id: String,
    pub output_digest_blake3: String,
    pub builder_signing_key_id: String,
    pub store_prefix: String,
    pub outputs: Vec<RemoteProducedOutput>,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub usage: Option<usage::RemoteSignedUsageReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteOutputTransferArtifactKind {
    PathInfoJson,
    Nar,
}

/// Compatibility full-NAR/PathInfo fallback artifact. Streaming reports may
/// only be built from a completed `RemoteTransferShellReport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOutputTransferArtifact {
    pub request_id: String,
    pub output_name: String,
    pub logical_path: String,
    pub artifact_kind: RemoteOutputTransferArtifactKind,
    pub digest_blake3: String,
    pub size_bytes: u64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedRemoteOutputTransferArtifact {
    pub(super) output_name: String,
    pub(super) logical_path: String,
    pub(super) artifact_kind: RemoteOutputTransferArtifactKind,
    pub(super) digest_blake3: String,
    pub(super) size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteProtocolErrorFrame {
    pub phase: RemoteFailurePhase,
    pub retry_class: RemoteRetryClass,
    pub message: String,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub usage: Option<usage::RemoteSignedUsageReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransferManifestFrame {
    pub direction: crate::remote_transfer::RemoteTransferDirection,
    pub manifest: RemoteTransferManifest,
    pub manifest_digest_blake3: RemoteTransferDigest,
    pub actual_mode: RemoteTransferMode,
    #[serde(default = "absent_remote_value", skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransferDemandFrame {
    pub direction: crate::remote_transfer::RemoteTransferDirection,
    pub demand: RemoteTransferDemand,
    pub sender_state: RemoteTransferCreditState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransferCreditFrame {
    pub direction: crate::remote_transfer::RemoteTransferDirection,
    pub missing: RemoteTransferChunkDemand,
    pub grant: RemoteTransferCreditGrant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RemoteFrame {
    Hello {
        hello: RemoteHello,
    },
    TraceContext {
        context: Option<RemoteTraceContext>,
    },
    TraceContextAck {
        acknowledgement: RemoteTraceContextAck,
    },
    AuthTicket {
        auth: TicketAuthRequest,
    },
    AuthOk {
        auth: RemoteAuthOk,
    },
    BuildRequest {
        request: Box<ConcreteBuildRequest>,
    },
    InputManifest {
        manifest: RemoteInputManifest,
    },
    MissingInputs {
        request_id: String,
        refs: Vec<String>,
    },
    InputUpload {
        upload: RemoteInputUpload,
    },
    TransferManifest {
        transfer: RemoteTransferManifestFrame,
    },
    TransferDemand {
        transfer: RemoteTransferDemandFrame,
    },
    TransferCredit {
        transfer: RemoteTransferCreditFrame,
    },
    TransferAcknowledgement {
        direction: crate::remote_transfer::RemoteTransferDirection,
        acknowledgement: RemoteTransferAcknowledgement,
    },
    TransferComplete {
        direction: crate::remote_transfer::RemoteTransferDirection,
        report: crate::remote_transfer::RemoteTransferShellReport,
    },
    BuildQueued {
        request_id: String,
        session_id: String,
    },
    BuildStarted {
        request_id: String,
    },
    BuildFinished {
        result: RemoteBuildFinished,
    },
    OutputTransferArtifact {
        artifact: RemoteOutputTransferArtifact,
    },
    OutputTransferDone {
        report: RemoteTransferReport,
    },
    Done {
        request_id: String,
    },
    Error {
        error: RemoteProtocolErrorFrame,
    },
}

impl RemoteFrame {
    pub fn kind(&self) -> RemoteFrameKind {
        match self {
            Self::Hello { .. } => RemoteFrameKind::Hello,
            Self::TraceContext { .. } => RemoteFrameKind::TraceContext,
            Self::TraceContextAck { .. } => RemoteFrameKind::TraceContextAck,
            Self::AuthTicket { .. } => RemoteFrameKind::AuthTicket,
            Self::AuthOk { .. } => RemoteFrameKind::AuthOk,
            Self::BuildRequest { .. } => RemoteFrameKind::BuildRequest,
            Self::InputManifest { .. } => RemoteFrameKind::InputManifest,
            Self::MissingInputs { .. } => RemoteFrameKind::MissingInputs,
            Self::InputUpload { .. } => RemoteFrameKind::InputUpload,
            Self::TransferManifest { .. } => RemoteFrameKind::TransferManifest,
            Self::TransferDemand { .. } => RemoteFrameKind::TransferDemand,
            Self::TransferCredit { .. } => RemoteFrameKind::TransferCredit,
            Self::TransferAcknowledgement { .. } => RemoteFrameKind::TransferAcknowledgement,
            Self::TransferComplete { .. } => RemoteFrameKind::TransferComplete,
            Self::BuildQueued { .. } => RemoteFrameKind::BuildQueued,
            Self::BuildStarted { .. } => RemoteFrameKind::BuildStarted,
            Self::BuildFinished { .. } => RemoteFrameKind::BuildFinished,
            Self::OutputTransferArtifact { .. } => RemoteFrameKind::OutputTransferArtifact,
            Self::OutputTransferDone { .. } => RemoteFrameKind::OutputTransferDone,
            Self::Done { .. } => RemoteFrameKind::Done,
            Self::Error { .. } => RemoteFrameKind::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteTransferMode {
    Delta,
    Full,
    /// Negotiated streaming capability label. Production support is claimed
    /// only when the bounded data-plane path and current interruption evidence
    /// accompany this label.
    Streaming,
}

impl RemoteTransferMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Delta => "delta",
            Self::Full => "full",
            Self::Streaming => "streaming",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransferCapabilities {
    pub delta: bool,
    pub full: bool,
    pub streaming: bool,
    pub simulate_delta_failure: bool,
}

impl RemoteTransferCapabilities {
    pub fn delta_and_full() -> Self {
        Self {
            delta: true,
            full: true,
            streaming: false,
            simulate_delta_failure: false,
        }
    }

    pub fn full_only() -> Self {
        Self {
            delta: false,
            full: true,
            streaming: false,
            simulate_delta_failure: false,
        }
    }

    pub fn with_streaming(mut self) -> Self {
        self.streaming = true;
        self
    }

    pub(super) fn as_capability_labels(self) -> Vec<String> {
        let mut labels = Vec::new();
        if self.delta {
            labels.push(RemoteTransferMode::Delta.as_str().to_string());
        }
        if self.full {
            labels.push(RemoteTransferMode::Full.as_str().to_string());
        }
        if self.streaming {
            labels.push(RemoteTransferMode::Streaming.as_str().to_string());
        }
        labels
    }
}

impl From<RemoteTransferCapabilities> for crunch_remote_core::transfer::TransferCapabilities {
    fn from(value: RemoteTransferCapabilities) -> Self {
        Self {
            delta: value.delta,
            full: value.full,
            streaming: value.streaming,
            simulate_delta_failure: value.simulate_delta_failure,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransferReport {
    pub mode: RemoteTransferMode,
    pub mode_label: String,
    pub transferred_bytes: u64,
    pub reused_bytes: u64,
    pub fallback_reason: Option<String>,
    pub verified_builder_key: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct RemoteTicketCredential {
    pub ticket_id: String,
    pub secret: String,
}

impl RemoteTicketCredential {
    pub(super) fn zeroize_secret(&mut self) {
        self.secret.zeroize();
    }
}

impl Drop for RemoteTicketCredential {
    fn drop(&mut self) {
        self.zeroize_secret();
    }
}

impl std::fmt::Debug for RemoteTicketCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteTicketCredential")
            .field("ticket_id", &self.ticket_id)
            .field("secret", &SECRET_REDACTION)
            .finish()
    }
}

pub fn validate_hello(
    hello: &RemoteHello,
    expected_endpoint_id: &str,
    supported_capabilities: &[String],
) -> ProtocolDecision {
    let actual_endpoint = match crate::remote_nominal::RemoteEndpointId::new(&hello.endpoint_id) {
        Ok(value) => value,
        Err(error) => return ProtocolDecision::Reject(format!("endpoint identity invalid: {}", error.as_str())),
    };
    let expected_endpoint = match crate::remote_nominal::RemoteEndpointId::new(expected_endpoint_id) {
        Ok(value) => value,
        Err(error) => return ProtocolDecision::Reject(format!("expected endpoint invalid: {}", error.as_str())),
    };
    if hello.alpn != REMOTE_PROTOCOL_ALPN {
        return ProtocolDecision::Reject(format!("unsupported ALPN {}", hello.alpn));
    }
    if hello.version != REMOTE_PROTOCOL_VERSION {
        return ProtocolDecision::Reject(format!("unsupported protocol version {}", hello.version));
    }
    if actual_endpoint != expected_endpoint {
        return ProtocolDecision::Reject("endpoint identity mismatch".to_string());
    }
    if hello.capabilities.len() > MAX_REMOTE_CAPABILITIES {
        return ProtocolDecision::Reject(format!("capability count exceeds {MAX_REMOTE_CAPABILITIES}"));
    }
    if let Some(policy) = hello.workspace_policy.as_ref()
        && let Err(reason) = crate::remote_farm_config::validate_remote_workspace_policy(policy)
    {
        return ProtocolDecision::Reject(format!("invalid workspace registration: {reason}"));
    }
    let accepted_capabilities = hello
        .capabilities
        .iter()
        .filter(|capability| supported_capabilities.contains(capability))
        .cloned()
        .collect::<Vec<_>>();
    debug_assert!(accepted_capabilities.len() <= hello.capabilities.len());
    debug_assert!(accepted_capabilities.iter().all(|capability| supported_capabilities.contains(capability)));
    ProtocolDecision::Proceed(AcceptedHello {
        endpoint_id: hello.endpoint_id.clone(),
        accepted_capabilities,
    })
}

/// Encode one frame in a zeroizing caller-owned buffer.
///
/// The returned bytes can contain bearer material and wipe on drop.
#[cfg(test)]
pub fn encode_remote_frame(frame: &RemoteFrame) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
    encode_remote_frame_zeroizing(frame)
}

pub(super) struct BoundedFrameCountingWriter {
    bytes_written: usize,
    bytes_max: usize,
    is_exceeded: bool,
}

impl Write for BoundedFrameCountingWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let next_len = self
            .bytes_written
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("remote frame count overflow"))?;
        if next_len > self.bytes_max {
            self.is_exceeded = true;
            return Err(std::io::Error::other("remote frame count exceeds limit"));
        }
        self.bytes_written = next_len;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) struct FixedCapacityFrameWriter<'a> {
    output: &'a mut Vec<u8>,
    bytes_max: usize,
}

impl Write for FixedCapacityFrameWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let next_len = self
            .output
            .len()
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("remote frame write overflow"))?;
        if next_len > self.bytes_max {
            return Err(std::io::Error::other("remote frame write exceeds counted length"));
        }
        self.output.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn count_remote_frame_payload(frame: &RemoteFrame) -> Result<usize, String> {
    let mut counter = BoundedFrameCountingWriter {
        bytes_written: 0,
        bytes_max: MAX_REMOTE_FRAME_BYTES,
        is_exceeded: false,
    };
    if let Err(error) = serde_json::to_writer(&mut counter, frame) {
        if counter.is_exceeded {
            return Err(format!("remote-frame-payload-exceeds-{MAX_REMOTE_FRAME_BYTES}"));
        }
        return Err(format!("serializing remote frame: {error}"));
    }
    assert!(counter.bytes_written <= MAX_REMOTE_FRAME_BYTES);
    Ok(counter.bytes_written)
}

pub(super) fn encode_remote_frame_zeroizing(frame: &RemoteFrame) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
    let counted_len = count_remote_frame_payload(frame)?;
    let mut payload = zeroize::Zeroizing::new(Vec::with_capacity(counted_len));
    let payload_capacity = payload.capacity();
    assert!(payload_capacity >= counted_len);
    serde_json::to_writer(
        &mut FixedCapacityFrameWriter {
            output: &mut payload,
            bytes_max: counted_len,
        },
        frame,
    )
    .map_err(|error| format!("serializing remote frame: {error}"))?;
    assert_eq!(payload.len(), counted_len);
    assert_eq!(payload.capacity(), payload_capacity);
    let payload_len = u32::try_from(counted_len).map_err(|_| "remote-frame-length-overflow".to_string())?;
    let encoded_capacity = REMOTE_FRAME_HEADER_BYTES
        .checked_add(counted_len)
        .ok_or_else(|| "remote-frame-length-overflow".to_string())?;
    let mut encoded = zeroize::Zeroizing::new(Vec::with_capacity(encoded_capacity));
    encoded.extend_from_slice(&payload_len.to_be_bytes());
    encoded.extend_from_slice(&payload);
    assert_eq!(encoded.len(), encoded_capacity);
    Ok(encoded)
}

pub fn decode_remote_frame(encoded: &[u8]) -> Result<RemoteFrame, String> {
    if encoded.len() < REMOTE_FRAME_HEADER_BYTES {
        return Err("remote-frame-header-incomplete".to_string());
    }
    let payload_len = frame_payload_len(encoded)?;
    if payload_len > MAX_REMOTE_FRAME_BYTES {
        return Err(format!("remote-frame-payload-exceeds-{MAX_REMOTE_FRAME_BYTES}"));
    }
    let expected_len = REMOTE_FRAME_HEADER_BYTES.saturating_add(payload_len);
    if encoded.len() != expected_len {
        return Err("remote-frame-length-mismatch-or-unframed-stdout".to_string());
    }
    let payload = &encoded[REMOTE_FRAME_HEADER_BYTES..expected_len];
    serde_json::from_slice(payload).map_err(|err| format!("remote-frame-json-invalid: {err}"))
}

pub fn write_remote_frame(mut writer: impl Write, frame: &RemoteFrame) -> Result<(), String> {
    let encoded = encode_remote_frame_zeroizing(frame)?;
    writer.write_all(&encoded).map_err(|err| format!("writing remote frame: {err}"))
}

pub fn read_remote_frame(mut reader: impl Read) -> Result<RemoteFrame, String> {
    let mut header = [0_u8; REMOTE_FRAME_HEADER_BYTES];
    reader.read_exact(&mut header).map_err(|err| format!("reading remote frame header: {err}"))?;
    let payload_len = frame_payload_len(&header)?;
    if payload_len > MAX_REMOTE_FRAME_BYTES {
        return Err(format!("remote-frame-payload-exceeds-{MAX_REMOTE_FRAME_BYTES}"));
    }
    let mut payload = zeroize::Zeroizing::new(vec![0_u8; payload_len]);
    reader.read_exact(&mut payload).map_err(|err| format!("reading remote frame payload: {err}"))?;
    serde_json::from_slice(&payload).map_err(|err| format!("remote-frame-json-invalid: {err}"))
}

pub fn decode_remote_frame_stream(encoded: &[u8]) -> Result<Vec<RemoteFrame>, String> {
    let mut frames = Vec::with_capacity(MAX_REMOTE_STDIO_FRAME_COUNT.min(encoded.len()));
    let mut offset_bytes = 0_usize;
    while offset_bytes < encoded.len() {
        if frames.len() >= MAX_REMOTE_STDIO_FRAME_COUNT {
            return Err(format!("remote-stdio-frame-count-exceeds-{MAX_REMOTE_STDIO_FRAME_COUNT}"));
        }
        let remaining = encoded.len().saturating_sub(offset_bytes);
        if remaining < REMOTE_FRAME_HEADER_BYTES {
            return Err("remote-frame-header-incomplete-or-unframed-stdout".to_string());
        }
        let payload_len = frame_payload_len(&encoded[offset_bytes..])?;
        if payload_len > MAX_REMOTE_FRAME_BYTES {
            return Err(format!("remote-frame-payload-exceeds-{MAX_REMOTE_FRAME_BYTES}"));
        }
        let frame_len = REMOTE_FRAME_HEADER_BYTES
            .checked_add(payload_len)
            .ok_or_else(|| "remote-frame-length-overflow".to_string())?;
        let end_bytes = offset_bytes
            .checked_add(frame_len)
            .ok_or_else(|| "remote-frame-stream-offset-overflow".to_string())?;
        if end_bytes > encoded.len() {
            return Err("remote-frame-stream-truncated-or-unframed-stdout".to_string());
        }
        let frame = decode_remote_frame(&encoded[offset_bytes..end_bytes])?;
        frames.push(frame);
        offset_bytes = end_bytes;
    }
    debug_assert_eq!(offset_bytes, encoded.len());
    debug_assert!(frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    Ok(frames)
}

#[cfg(test)]
pub fn validate_stdio_child_output(
    output: &RemoteStdioChildOutput,
) -> Result<RemoteStdioTranscript, RemoteFailureClassification> {
    validate_stdio_child_output_for_binding(output, RemoteTransportBinding::Stdio)
}

pub fn validate_stdio_child_output_for_binding(
    output: &RemoteStdioChildOutput,
    binding: RemoteTransportBinding,
) -> Result<RemoteStdioTranscript, RemoteFailureClassification> {
    if !output.status_success {
        return Err(remote_failure(
            RemoteFailurePhase::TransportSetup,
            RemoteRetryClass::Terminal,
            "stdio-child-exit-failed".to_string(),
        ));
    }
    let frames = decode_remote_frame_stream(&output.stdout)
        .map_err(|reason| remote_failure(RemoteFailurePhase::RequestValidation, RemoteRetryClass::Terminal, reason))?;
    let transcript = RemoteStdioTranscript {
        binding,
        frames,
        stderr_summary: bounded_stderr_summary(&output.stderr),
        telemetry: RemoteTelemetryBuffer {
            events: Vec::new(),
            accepted_events: 0,
            dropped_events: 0,
            last_drop_reason: None,
        },
        streaming_output: None,
        trace_context_health: None,
    };
    debug_assert_eq!(transcript.binding, binding);
    debug_assert!(transcript.frames.len() <= MAX_REMOTE_STDIO_FRAME_COUNT);
    Ok(transcript)
}

#[cfg(test)]
pub fn validate_stdio_child_exchange_output(
    request: &ConcreteBuildRequest,
    trusted_output_keys: &[String],
    output: &RemoteStdioChildOutput,
) -> Result<RemoteStdioExchangeReport, RemoteFailureClassification> {
    let transcript = validate_stdio_child_output(output)?;
    let admission = validate_remote_builder_frames_output_import(request, trusted_output_keys, &transcript.frames)
        .map_err(|reason| remote_failure(RemoteFailurePhase::OutputImport, RemoteRetryClass::Terminal, reason))?;
    Ok(RemoteStdioExchangeReport {
        binding: transcript.binding,
        frames: transcript.frames,
        stderr_summary: transcript.stderr_summary,
        admission,
    })
}

pub fn parse_remote_ticket_credential(token: &str) -> Result<RemoteTicketCredential, String> {
    let (ticket_id, secret) = token.split_once(':').ok_or_else(|| "remote-ticket-token-missing-colon".to_string())?;
    if ticket_id.is_empty() {
        return Err("remote-ticket-id-empty".to_string());
    }
    if secret.is_empty() {
        return Err("remote-ticket-secret-empty".to_string());
    }
    crate::remote_credentials::validate_presented_ticket_token(secret)?;
    Ok(RemoteTicketCredential {
        ticket_id: ticket_id.to_string(),
        secret: secret.to_string(),
    })
}

pub fn validate_remote_transition(
    phase: RemoteProtocolPhase,
    direction: RemoteFrameDirection,
    frame: &RemoteFrame,
) -> Result<RemoteProtocolPhase, String> {
    crunch_remote_core::protocol::transition(phase.into(), direction.into(), frame.kind().into())
        .map(RemoteProtocolPhase::from)
        .map_err(crunch_remote_core::protocol::TransitionError::diagnostic)
}

pub(super) fn remote_transfer_to_store_report(
    transfer: &RemoteTransferReport,
) -> crunch_store::OutputSubstitutionReport {
    crunch_store::OutputSubstitutionReport {
        mode: remote_transfer_mode_to_store_mode(transfer.mode),
        transferred_bytes: transfer.transferred_bytes,
        reused_bytes: transfer.reused_bytes,
        metadata_reused: false,
        fallback_reason: transfer.fallback_reason.clone(),
    }
}

pub(super) fn remote_transfer_mode_to_store_mode(mode: RemoteTransferMode) -> crunch_store::OutputSubstitutionMode {
    match mode {
        RemoteTransferMode::Delta => crunch_store::OutputSubstitutionMode::Delta,
        RemoteTransferMode::Full => crunch_store::OutputSubstitutionMode::Full,
        RemoteTransferMode::Streaming => crunch_store::OutputSubstitutionMode::Full,
    }
}

pub(super) fn frame_payload_len(encoded: &[u8]) -> Result<usize, String> {
    if encoded.len() < REMOTE_FRAME_HEADER_BYTES {
        return Err("remote-frame-header-incomplete".to_string());
    }
    let mut header = [0_u8; REMOTE_FRAME_HEADER_BYTES];
    header.copy_from_slice(&encoded[..REMOTE_FRAME_HEADER_BYTES]);
    usize::try_from(u32::from_be_bytes(header)).map_err(|_| "remote-frame-length-conversion-failed".to_string())
}

#[cfg(test)]
pub(super) fn full_transfer_report(
    output_size_bytes: u64,
    verified_builder_key: &str,
    fallback_reason: Option<String>,
) -> RemoteTransferReport {
    RemoteTransferReport {
        mode: RemoteTransferMode::Full,
        mode_label: RemoteTransferMode::Full.as_str().to_string(),
        transferred_bytes: output_size_bytes,
        reused_bytes: 0,
        fallback_reason,
        verified_builder_key: verified_builder_key.to_string(),
    }
}

#[cfg(test)]
pub fn streaming_transfer_report_from_runtime(
    runtime: &crate::remote_transfer::RemoteTransferShellReport,
    verified_builder_key: &str,
) -> Result<RemoteTransferReport, String> {
    production_transfer_report_from_runtime(runtime, verified_builder_key, RemoteTransferMode::Streaming, None)
}

pub(super) fn validate_transfer_report(report: &RemoteTransferReport) -> Result<(), String> {
    let mode = core_transfer_mode(report.mode);
    crunch_remote_core::output::admit_transfer_report(crunch_remote_core::output::TransferReportFacts {
        verified_builder_key: &report.verified_builder_key,
        mode,
        mode_label: &report.mode_label,
        reused_bytes: report.reused_bytes,
        fallback_reason: report.fallback_reason.as_deref(),
    })
    .map_err(|reason| reason.as_str().to_string())
}

pub(super) fn is_blake3_hex_digest(value: &str) -> bool {
    crunch_remote_core::output::is_blake3_hex_digest(value)
}

pub(super) fn push_builder_frame(
    response_frames: &mut Vec<RemoteFrame>,
    phase: &mut RemoteProtocolPhase,
    frame: RemoteFrame,
) -> Result<(), String> {
    *phase = validate_remote_transition(*phase, RemoteFrameDirection::BuilderToClient, &frame)?;
    response_frames.push(frame);
    Ok(())
}

pub(super) fn read_bounded_stdio_input(mut reader: impl Read) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
    let mut input = zeroize::Zeroizing::new(Vec::new());
    let read_limit_bytes =
        u64::try_from(MAX_REMOTE_STDIO_INPUT_BYTES).map_err(|_| "stdio-input-limit-conversion-failed".to_string())?;
    let read_limit_with_probe_bytes =
        read_limit_bytes.checked_add(1).ok_or_else(|| "stdio-input-limit-overflow".to_string())?;
    reader
        .by_ref()
        .take(read_limit_with_probe_bytes)
        .read_to_end(&mut input)
        .map_err(|err| format!("reading stdio remote input: {err}"))?;
    if input.len() > MAX_REMOTE_STDIO_INPUT_BYTES {
        return Err(format!("remote-stdio-input-exceeds-{MAX_REMOTE_STDIO_INPUT_BYTES}"));
    }
    Ok(input)
}

pub(super) fn remote_transfer_capabilities_from_labels(labels: &[String]) -> RemoteTransferCapabilities {
    RemoteTransferCapabilities {
        delta: labels.iter().any(|label| label == "delta"),
        full: labels.iter().any(|label| label == "full"),
        streaming: labels.iter().any(|label| label == "streaming"),
        simulate_delta_failure: false,
    }
}

pub(super) fn production_output_transfer_selection(
    client: RemoteTransferCapabilities,
    builder: RemoteTransferCapabilities,
) -> Result<(RemoteTransferMode, Option<String>), String> {
    let (mode, fallback) =
        crunch_remote_core::transfer::select_production_output_transfer(client.into(), builder.into())
            .map_err(|reason| reason.as_str().to_string())?;
    let mode = match mode {
        crunch_remote_core::transfer::TransferMode::Delta => RemoteTransferMode::Delta,
        crunch_remote_core::transfer::TransferMode::Full => RemoteTransferMode::Full,
        crunch_remote_core::transfer::TransferMode::Streaming => RemoteTransferMode::Streaming,
    };
    Ok((mode, fallback.map(|reason| reason.as_str().to_string())))
}

pub(super) fn core_transfer_mode(mode: RemoteTransferMode) -> crunch_remote_core::transfer::TransferMode {
    match mode {
        RemoteTransferMode::Delta => crunch_remote_core::transfer::TransferMode::Delta,
        RemoteTransferMode::Full => crunch_remote_core::transfer::TransferMode::Full,
        RemoteTransferMode::Streaming => crunch_remote_core::transfer::TransferMode::Streaming,
    }
}

pub(super) fn production_transfer_report_from_runtime(
    runtime: &crate::remote_transfer::RemoteTransferShellReport,
    verified_builder_key: &str,
    actual_mode: RemoteTransferMode,
    fallback_reason: Option<String>,
) -> Result<RemoteTransferReport, String> {
    use crate::remote_transfer::RemoteTransferShellDisposition;
    crunch_remote_core::transfer::validate_production_transfer_runtime_report(
        crunch_remote_core::transfer::ProductionTransferRuntimeFacts {
            output_admission_claimed: runtime.output_admission_claimed,
            disposition_complete: matches!(
                runtime.disposition,
                RemoteTransferShellDisposition::Completed | RemoteTransferShellDisposition::AlreadyPresent
            ),
            verified_builder_key,
            actual_mode: core_transfer_mode(actual_mode),
            has_fallback_reason: fallback_reason.is_some(),
        },
    )
    .map_err(|reason| reason.as_str().to_string())?;
    let transfer_receipt = RemoteTransferReport {
        mode: actual_mode,
        mode_label: actual_mode.as_str().to_string(),
        transferred_bytes: runtime.transferred_bytes,
        reused_bytes: runtime.reused_bytes,
        fallback_reason,
        verified_builder_key: verified_builder_key.to_string(),
    };
    debug_assert_eq!(transfer_receipt.mode_label, actual_mode.as_str());
    debug_assert!(!transfer_receipt.verified_builder_key.is_empty());
    Ok(transfer_receipt)
}
