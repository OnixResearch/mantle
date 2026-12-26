#![forbid(unsafe_code)]
//! Zero-Copy Streaming Remote Builds with UCAN-Attenuated Iroh Tickets (`/onix/stream-build/1`).
//!
//! Eliminates tarball and NAR packing (`tar_nar_bytes_serialized == 0`) by combining:
//! - Ed25519-signed, scope-attenuated [`UcanBuildTicket`] admission (bound to trusted issuer,
//!   worker [`EndpointId`], expiration window, and exact `input_root` [`Blake3Hex`]),
//! - On-demand Bao-verified byte-range fetching of only the requested input slices from the
//!   caller's live Iroh 1.5.0 endpoint via [`crate::bao_range_stream`],
//! - Incremental binary chunk streaming of build outputs straight back into the caller's live
//!   `iroh-blobs` CAS over a QUIC bi-stream with per-chunk and final `output_root` BLAKE3
//!   verification,
//! - Sealed linear witness [`VerifiedStreamingBuildSession`] that cannot be forged, cloned, copied,
//!   defaulted, or deserialized.
//!
//! # Unforgeability Invariants (`VerifiedStreamingBuildSession`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use mantle_iroh_mesh::streaming_remote_build::VerifiedStreamingBuildSession;
//! use mantle_store_contract::Blake3Hex;
//! let zero = Blake3Hex::from_bytes(&[0u8; 32]);
//! let _forged = VerifiedStreamingBuildSession {
//!     session_id: [0u8; 16],
//!     input_root: zero.clone(),
//!     output_root: zero,
//!     authorized_issuer: [0u8; 32],
//!     streamed_input_bytes: 0,
//!     streamed_output_bytes: 0,
//!     tar_nar_bytes_serialized: 0,
//! };
//! ```
//!
//! 2. No raw `pub fn new` constructor exists:
//! ```compile_fail
//! use mantle_iroh_mesh::streaming_remote_build::VerifiedStreamingBuildSession;
//! let _forged = VerifiedStreamingBuildSession::new();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented (nor `Copy`):
//! ```compile_fail
//! use mantle_iroh_mesh::streaming_remote_build::VerifiedStreamingBuildSession;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedStreamingBuildSession>();
//! ```
//!
//! 4. `Default` construction is rejected:
//! ```compile_fail
//! use mantle_iroh_mesh::streaming_remote_build::VerifiedStreamingBuildSession;
//! let _forged = VerifiedStreamingBuildSession::default();
//! ```
//!
//! 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use mantle_iroh_mesh::streaming_remote_build::VerifiedStreamingBuildSession;
//! fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
//! require_deserialize::<VerifiedStreamingBuildSession>();
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use ed25519_dalek::Signature;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::RelayMode;
use iroh::SecretKey;
use iroh::endpoint::Connection;
use iroh::endpoint::RecvStream;
use iroh::endpoint::SendStream;
use iroh::endpoint::presets;
use iroh::protocol::AcceptError;
use iroh::protocol::ProtocolHandler;
use iroh::protocol::Router;
use iroh_blobs::BlobFormat;
use iroh_blobs::BlobsProtocol;
use iroh_blobs::Hash;
use iroh_blobs::api::TempTag;
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::ticket::BlobTicket;
use mantle_store_contract::Blake3Hex;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::bao_range_stream::fetch_bao_verified_byte_range_with_endpoint_timeout;
use crate::bao_range_stream::parse_raw_blob_ticket;
use crate::read_exact_incremental;
use crate::store_mesh::high_throughput_transport_config;
use crate::store_mesh::wait_for_endpoint_addrs;

/// Live Iroh QUIC ALPN for zero-copy streaming remote builds with UCAN tickets.
pub const STREAM_BUILD_ALPN: &[u8] = b"/onix/stream-build/1";

/// Maximum serialized control frame size (request / completed / error metadata: 256 KiB).
pub const MAX_STREAM_BUILD_CONTROL_FRAME_BYTES: usize = 256 * 1024;

/// Maximum raw payload bytes per incremental output chunk frame (1 MiB).
pub const MAX_STREAM_CHUNK_BYTES: usize = 1024 * 1024;

/// Hard ceiling on total input bytes authorized by one streaming build ticket (64 MiB).
pub const MAX_STREAM_BUILD_INPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Hard ceiling on total output bytes authorized by one streaming build ticket (64 MiB).
pub const MAX_STREAM_BUILD_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Hard ceiling on discrete input byte ranges requested in one streaming build.
pub const MAX_REQUESTED_INPUT_RANGES: usize = 256;

/// Default per-session RPC deadline for streaming remote builds.
pub const DEFAULT_STREAM_BUILD_TIMEOUT: Duration = Duration::from_secs(30);

/// Default concurrent streaming build sessions per worker.
pub const DEFAULT_MAX_CONCURRENT_STREAM_BUILDS: usize = 16;

const UCAN_BUILD_TICKET_DOMAIN: &[u8] = b"mantle/ucan-stream-build-ticket/v1\0";
const FRAME_TAG_REQUEST: u8 = 0x01;
const FRAME_TAG_OUTPUT_CHUNK: u8 = 0x02;
const FRAME_TAG_COMPLETED: u8 = 0x03;
const FRAME_TAG_ERROR: u8 = 0x04;
const CHUNK_HEADER_BYTES: usize = 8 + 8 + 32 + 4;

/// Fail-closed error domain for `/onix/stream-build/1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamingBuildError {
    UntrustedIssuer,
    InvalidTicketSignature {
        detail: String,
    },
    AudienceMismatch,
    TicketExpired {
        now_epoch_secs: u64,
        expires_epoch_secs: u64,
    },
    TicketNotYetValid {
        now_epoch_secs: u64,
        issued_epoch_secs: u64,
    },
    InputRootScopeMismatch {
        ticket_root: Blake3Hex,
        requested_root: Blake3Hex,
    },
    InvalidRange {
        detail: String,
    },
    LimitExceeded {
        actual: u64,
        max: u64,
    },
    TamperedOutputChunk {
        seq: u64,
        expected: Blake3Hex,
        actual: Blake3Hex,
    },
    OutputRootMismatch {
        expected: Blake3Hex,
        actual: Blake3Hex,
    },
    SessionMismatch {
        detail: String,
    },
    WorkerRejected {
        code: String,
        detail: String,
    },
    BaoRange {
        detail: String,
    },
    Protocol {
        detail: String,
    },
    Transport {
        detail: String,
    },
    Deadline,
}

impl StreamingBuildError {
    /// Stable machine-readable rejection code for wire error frames.
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::UntrustedIssuer => "untrusted_issuer",
            Self::InvalidTicketSignature { .. } => "invalid_ticket_signature",
            Self::AudienceMismatch => "audience_mismatch",
            Self::TicketExpired { .. } => "ticket_expired",
            Self::TicketNotYetValid { .. } => "ticket_not_yet_valid",
            Self::InputRootScopeMismatch { .. } => "input_root_scope_mismatch",
            Self::InvalidRange { .. } => "invalid_range",
            Self::LimitExceeded { .. } => "limit_exceeded",
            Self::TamperedOutputChunk { .. } => "tampered_output_chunk",
            Self::OutputRootMismatch { .. } => "output_root_mismatch",
            Self::SessionMismatch { .. } => "session_mismatch",
            Self::WorkerRejected { .. } => "worker_rejected",
            Self::BaoRange { .. } => "bao_range_failed",
            Self::Protocol { .. } => "protocol_error",
            Self::Transport { .. } => "transport_error",
            Self::Deadline => "deadline_exceeded",
        }
    }
}

impl fmt::Display for StreamingBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntrustedIssuer => write!(f, "UCAN ticket issuer is not in worker trusted_issuers"),
            Self::InvalidTicketSignature { detail } => {
                write!(f, "UCAN ticket Ed25519 signature verification failed: {detail}")
            }
            Self::AudienceMismatch => {
                write!(f, "UCAN ticket audience EndpointId does not match target worker")
            }
            Self::TicketExpired {
                now_epoch_secs,
                expires_epoch_secs,
            } => write!(f, "UCAN ticket expired: now={now_epoch_secs} >= expires={expires_epoch_secs}"),
            Self::TicketNotYetValid {
                now_epoch_secs,
                issued_epoch_secs,
            } => write!(f, "UCAN ticket not yet valid: now={now_epoch_secs} < issued={issued_epoch_secs}"),
            Self::InputRootScopeMismatch {
                ticket_root,
                requested_root,
            } => write!(
                f,
                "UCAN ticket input_root attenuation mismatch: ticket={ticket_root}, requested={requested_root}"
            ),
            Self::InvalidRange { detail } => write!(f, "invalid input byte range: {detail}"),
            Self::LimitExceeded { actual, max } => {
                write!(f, "streaming build byte limit exceeded: {actual} > {max}")
            }
            Self::TamperedOutputChunk { seq, expected, actual } => {
                write!(f, "tampered output chunk #{seq}: expected BLAKE3 {expected}, computed {actual}")
            }
            Self::OutputRootMismatch { expected, actual } => {
                write!(f, "output_root BLAKE3 mismatch: declared {expected}, verified stream {actual}")
            }
            Self::SessionMismatch { detail } => write!(f, "streaming build session mismatch: {detail}"),
            Self::WorkerRejected { code, detail } => {
                write!(f, "streaming build worker rejected request ({code}): {detail}")
            }
            Self::BaoRange { detail } => write!(f, "Bao range stream error: {detail}"),
            Self::Protocol { detail } => write!(f, "streaming build protocol error: {detail}"),
            Self::Transport { detail } => write!(f, "streaming build transport error: {detail}"),
            Self::Deadline => write!(f, "streaming build session timed out"),
        }
    }
}

impl std::error::Error for StreamingBuildError {}

/// Sealed linear witness proving that a zero-copy streaming remote build session passed:
/// 1. Fail-closed Ed25519 UCAN capability verification (trusted issuer, worker `EndpointId`
///    audience, expiration window, and exact `input_root` scope attenuation), and
/// 2. Incremental per-chunk and final `output_root` BLAKE3 verification over live Iroh QUIC with
///    zero tarball or NAR serialization (`tar_nar_bytes_serialized == 0`).
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedStreamingBuildSession {
    session_id: [u8; 16],
    input_root: Blake3Hex,
    output_root: Blake3Hex,
    authorized_issuer: [u8; 32],
    streamed_input_bytes: u64,
    streamed_output_bytes: u64,
    tar_nar_bytes_serialized: u64,
}

impl VerifiedStreamingBuildSession {
    /// Unique 16-byte session identifier bound to the verified UCAN ticket.
    #[must_use]
    pub const fn session_id(&self) -> &[u8; 16] {
        &self.session_id
    }

    /// Canonical BLAKE3 root digest of the UCAN-scoped input blob.
    #[must_use]
    pub fn input_root(&self) -> &Blake3Hex {
        &self.input_root
    }

    /// Canonical BLAKE3 root digest incrementally verified across every streamed output chunk.
    #[must_use]
    pub fn output_root(&self) -> &Blake3Hex {
        &self.output_root
    }

    /// Ed25519 verifying key bytes of the trusted issuer that signed the UCAN ticket.
    #[must_use]
    pub const fn authorized_issuer(&self) -> &[u8; 32] {
        &self.authorized_issuer
    }

    /// Exact count of Bao-verified input bytes streamed on demand from caller to worker.
    #[must_use]
    pub const fn streamed_input_bytes(&self) -> u64 {
        self.streamed_input_bytes
    }

    /// Exact count of incrementally BLAKE3-verified output bytes streamed from worker to caller
    /// CAS.
    #[must_use]
    pub const fn streamed_output_bytes(&self) -> u64 {
        self.streamed_output_bytes
    }

    /// Bytes serialized into tarballs or NAR archives (structurally guaranteed to be `0`).
    #[must_use]
    pub const fn tar_nar_bytes_serialized(&self) -> u64 {
        self.tar_nar_bytes_serialized
    }
}

/// Parameters used to mint an Ed25519-signed [`UcanBuildTicket`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UcanTicketMintSpec {
    pub session_id: [u8; 16],
    pub audience: EndpointId,
    pub input_root: Blake3Hex,
    pub issued_epoch_secs: u64,
    pub expires_epoch_secs: u64,
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
    pub proof_digest: Option<Blake3Hex>,
}

/// Ed25519-signed UCAN capability ticket attenuating a streaming remote build to one worker
/// [`EndpointId`], one expiration window, one exact `input_root` [`Blake3Hex`], and explicit
/// input/output byte ceilings.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UcanBuildTicket {
    pub session_id: [u8; 16],
    pub issuer_pubkey: [u8; 32],
    pub audience_endpoint_id: [u8; 32],
    pub input_root: Blake3Hex,
    pub issued_epoch_secs: u64,
    pub expires_epoch_secs: u64,
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_digest: Option<Blake3Hex>,
    pub signature_r: [u8; 32],
    pub signature_s: [u8; 32],
}

impl UcanBuildTicket {
    /// Mint and Ed25519-sign a new scope-attenuated [`UcanBuildTicket`].
    pub fn mint(issuer_signing_key: &SigningKey, spec: UcanTicketMintSpec) -> Result<Self, StreamingBuildError> {
        if spec.issued_epoch_secs >= spec.expires_epoch_secs {
            return Err(StreamingBuildError::TicketExpired {
                now_epoch_secs: spec.issued_epoch_secs,
                expires_epoch_secs: spec.expires_epoch_secs,
            });
        }
        if spec.max_input_bytes > MAX_STREAM_BUILD_INPUT_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: spec.max_input_bytes,
                max: MAX_STREAM_BUILD_INPUT_BYTES,
            });
        }
        if spec.max_output_bytes > MAX_STREAM_BUILD_OUTPUT_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: spec.max_output_bytes,
                max: MAX_STREAM_BUILD_OUTPUT_BYTES,
            });
        }
        let issuer_pubkey = issuer_signing_key.verifying_key().to_bytes();
        let audience_endpoint_id = *spec.audience.as_bytes();
        let mut ticket = Self {
            session_id: spec.session_id,
            issuer_pubkey,
            audience_endpoint_id,
            input_root: spec.input_root,
            issued_epoch_secs: spec.issued_epoch_secs,
            expires_epoch_secs: spec.expires_epoch_secs,
            max_input_bytes: spec.max_input_bytes,
            max_output_bytes: spec.max_output_bytes,
            proof_digest: spec.proof_digest,
            signature_r: [0u8; 32],
            signature_s: [0u8; 32],
        };
        let signing_payload = ticket.signing_bytes();
        let sig_bytes = issuer_signing_key.sign(&signing_payload).to_bytes();
        ticket.signature_r.copy_from_slice(&sig_bytes[..32]);
        ticket.signature_s.copy_from_slice(&sig_bytes[32..64]);
        Ok(ticket)
    }

    fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(UCAN_BUILD_TICKET_DOMAIN);
        out.extend_from_slice(&self.session_id);
        out.extend_from_slice(&self.issuer_pubkey);
        out.extend_from_slice(&self.audience_endpoint_id);
        out.extend_from_slice(self.input_root.as_bytes());
        out.extend_from_slice(&self.issued_epoch_secs.to_le_bytes());
        out.extend_from_slice(&self.expires_epoch_secs.to_le_bytes());
        out.extend_from_slice(&self.max_input_bytes.to_le_bytes());
        out.extend_from_slice(&self.max_output_bytes.to_le_bytes());
        match self.proof_digest.as_ref() {
            Some(proof) => {
                out.push(1);
                out.extend_from_slice(proof.as_bytes());
            }
            None => out.push(0),
        }
        out
    }

    /// Verify this UCAN ticket fail-closed against `trusted_issuers`, `expected_audience`,
    /// `expected_input_root`, and `now_epoch_secs`.
    ///
    /// Returns the verified `issuer_pubkey` bytes on success.
    pub fn verify_fail_closed(
        &self,
        trusted_issuers: &[[u8; 32]],
        expected_audience: EndpointId,
        expected_input_root: &Blake3Hex,
        now_epoch_secs: u64,
    ) -> Result<[u8; 32], StreamingBuildError> {
        if !trusted_issuers.contains(&self.issuer_pubkey) {
            return Err(StreamingBuildError::UntrustedIssuer);
        }
        if self.audience_endpoint_id != *expected_audience.as_bytes() {
            return Err(StreamingBuildError::AudienceMismatch);
        }
        if self.issued_epoch_secs >= self.expires_epoch_secs || now_epoch_secs >= self.expires_epoch_secs {
            return Err(StreamingBuildError::TicketExpired {
                now_epoch_secs,
                expires_epoch_secs: self.expires_epoch_secs,
            });
        }
        if now_epoch_secs < self.issued_epoch_secs {
            return Err(StreamingBuildError::TicketNotYetValid {
                now_epoch_secs,
                issued_epoch_secs: self.issued_epoch_secs,
            });
        }
        if &self.input_root != expected_input_root {
            return Err(StreamingBuildError::InputRootScopeMismatch {
                ticket_root: self.input_root.clone(),
                requested_root: expected_input_root.clone(),
            });
        }
        if self.max_input_bytes > MAX_STREAM_BUILD_INPUT_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: self.max_input_bytes,
                max: MAX_STREAM_BUILD_INPUT_BYTES,
            });
        }
        if self.max_output_bytes > MAX_STREAM_BUILD_OUTPUT_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: self.max_output_bytes,
                max: MAX_STREAM_BUILD_OUTPUT_BYTES,
            });
        }

        let verifying_key = VerifyingKey::from_bytes(&self.issuer_pubkey).map_err(|err| {
            StreamingBuildError::InvalidTicketSignature {
                detail: err.to_string(),
            }
        })?;
        let mut sig_bytes = [0u8; 64];
        sig_bytes[..32].copy_from_slice(&self.signature_r);
        sig_bytes[32..64].copy_from_slice(&self.signature_s);
        let signature = Signature::from_bytes(&sig_bytes);
        let signing_payload = self.signing_bytes();
        verifying_key.verify_strict(&signing_payload, &signature).map_err(|err| {
            StreamingBuildError::InvalidTicketSignature {
                detail: err.to_string(),
            }
        })?;
        Ok(self.issuer_pubkey)
    }
}

/// Byte range `[offset .. offset + len)` requested for on-demand Bao-verified input streaming.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputByteRange {
    pub offset: u64,
    pub len: usize,
    pub range_index: u32,
}

/// Wire request frame sent by the caller on `/onix/stream-build/1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamBuildRequest {
    pub ticket: UcanBuildTicket,
    pub input_blob_ticket: String,
    pub requested_input_root: Blake3Hex,
    pub requested_ranges: Vec<InputByteRange>,
}

/// Wire completion summary frame sent by the worker after all output chunks have been streamed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamBuildCompleted {
    pub session_id: [u8; 16],
    pub input_root: Blake3Hex,
    pub output_root: Blake3Hex,
    pub streamed_input_bytes: u64,
    pub streamed_output_bytes: u64,
    pub bao_input_wire_bytes: u64,
    pub total_chunks: u64,
}

/// Wire rejection frame sent by the worker on fail-closed denial or build failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamBuildErrorFrame {
    code: String,
    detail: String,
    fatal: bool,
}

/// One Bao-verified input byte range fetched on demand by the worker from the caller's endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FetchedInputRange {
    pub offset: u64,
    pub range_index: u32,
    pub bytes: Vec<u8>,
    pub bao_wire_bytes: u64,
    pub total_blob_bytes: u64,
}

/// Verified build input context delivered to a worker's [`StreamingBuildExecutor`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamingBuildContext {
    pub session_id: [u8; 16],
    pub input_root: Blake3Hex,
    pub authorized_issuer: [u8; 32],
    pub input_ranges: Vec<FetchedInputRange>,
    pub max_output_bytes: u64,
}

/// Live QUIC output sink that hashes and streams raw output chunks straight to the caller's CAS
/// with zero tarball or NAR serialization.
pub struct StreamingOutputSink {
    send: SendStream,
    hasher: blake3::Hasher,
    max_output_bytes: u64,
    next_seq: u64,
    streamed_output_bytes: u64,
}

impl StreamingOutputSink {
    fn open(send: SendStream, max_output_bytes: u64) -> Self {
        Self {
            send,
            hasher: blake3::Hasher::new(),
            max_output_bytes,
            next_seq: 0,
            streamed_output_bytes: 0,
        }
    }

    /// Stream one verified raw output chunk immediately over the live QUIC bi-stream.
    pub async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), StreamingBuildError> {
        if chunk.len() > MAX_STREAM_CHUNK_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: chunk.len() as u64,
                max: MAX_STREAM_CHUNK_BYTES as u64,
            });
        }
        let chunk_len_u64 = u64::try_from(chunk.len()).map_err(|_| StreamingBuildError::LimitExceeded {
            actual: u64::MAX,
            max: self.max_output_bytes,
        })?;
        let new_total =
            self.streamed_output_bytes.checked_add(chunk_len_u64).ok_or(StreamingBuildError::LimitExceeded {
                actual: u64::MAX,
                max: self.max_output_bytes,
            })?;
        if new_total > self.max_output_bytes {
            return Err(StreamingBuildError::LimitExceeded {
                actual: new_total,
                max: self.max_output_bytes,
            });
        }
        let chunk_len_u32 = u32::try_from(chunk.len()).map_err(|_| StreamingBuildError::LimitExceeded {
            actual: chunk_len_u64,
            max: MAX_STREAM_CHUNK_BYTES as u64,
        })?;

        let chunk_hash = *blake3::hash(chunk).as_bytes();
        self.hasher.update(chunk);

        let mut header = [0u8; 1 + CHUNK_HEADER_BYTES];
        header[0] = FRAME_TAG_OUTPUT_CHUNK;
        header[1..9].copy_from_slice(&self.next_seq.to_be_bytes());
        header[9..17].copy_from_slice(&self.streamed_output_bytes.to_be_bytes());
        header[17..49].copy_from_slice(&chunk_hash);
        header[49..53].copy_from_slice(&chunk_len_u32.to_be_bytes());

        self.send.write_all(&header).await.map_err(|err| StreamingBuildError::Transport {
            detail: err.to_string(),
        })?;
        if !chunk.is_empty() {
            self.send.write_all(chunk).await.map_err(|err| StreamingBuildError::Transport {
                detail: err.to_string(),
            })?;
        }

        self.next_seq = self.next_seq.saturating_add(1);
        self.streamed_output_bytes = new_total;
        Ok(())
    }

    async fn finish_completed(
        mut self,
        session_id: [u8; 16],
        input_root: Blake3Hex,
        streamed_input_bytes: u64,
        bao_input_wire_bytes: u64,
    ) -> Result<(), StreamingBuildError> {
        let output_root = Blake3Hex::from_bytes(self.hasher.finalize().as_bytes());
        let completed = StreamBuildCompleted {
            session_id,
            input_root,
            output_root,
            streamed_input_bytes,
            streamed_output_bytes: self.streamed_output_bytes,
            bao_input_wire_bytes,
            total_chunks: self.next_seq,
        };
        write_tagged_json_frame(&mut self.send, FRAME_TAG_COMPLETED, &completed).await?;
        self.send.finish().map_err(|err| StreamingBuildError::Transport {
            detail: err.to_string(),
        })?;
        let _ = self.send.stopped().await;
        Ok(())
    }

    async fn finish_error(mut self, err: &StreamingBuildError) {
        let frame = StreamBuildErrorFrame {
            code: err.error_code().to_owned(),
            detail: err.to_string(),
            fatal: true,
        };
        let _ = write_tagged_json_frame(&mut self.send, FRAME_TAG_ERROR, &frame).await;
        let _ = self.send.finish();
        let _ = self.send.stopped().await;
    }
}

/// Bounded worker-side build callback invoked only after UCAN verification and Bao-verified
/// input range fetching succeed.
pub trait StreamingBuildExecutor: Send + Sync + 'static {
    fn execute<'a>(
        &'a self,
        ctx: StreamingBuildContext,
        sink: &'a mut StreamingOutputSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), StreamingBuildError>> + Send + 'a>>;
}

/// Configuration for [`StreamingBuildWorker`].
#[derive(Clone, Debug)]
pub struct StreamingBuildWorkerConfig {
    pub trusted_issuers: Vec<[u8; 32]>,
    pub rpc_timeout: Duration,
    pub max_concurrent_streams: usize,
    pub relay_enabled: bool,
    pub loopback_only: bool,
    pub clock_override_epoch_secs: Option<u64>,
}

impl StreamingBuildWorkerConfig {
    /// Create a loopback-only worker configuration trusting `trusted_issuers`.
    #[must_use]
    pub fn loopback(trusted_issuers: Vec<[u8; 32]>) -> Self {
        Self {
            trusted_issuers,
            rpc_timeout: DEFAULT_STREAM_BUILD_TIMEOUT,
            max_concurrent_streams: DEFAULT_MAX_CONCURRENT_STREAM_BUILDS,
            relay_enabled: false,
            loopback_only: true,
            clock_override_epoch_secs: None,
        }
    }

    fn current_epoch_secs(&self) -> u64 {
        if let Some(override_secs) = self.clock_override_epoch_secs {
            return override_secs;
        }
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

#[derive(Clone)]
struct StreamingBuildProtocolHandler {
    endpoint: Endpoint,
    config: StreamingBuildWorkerConfig,
    concurrency: Arc<Semaphore>,
    executor: Arc<dyn StreamingBuildExecutor>,
}

impl fmt::Debug for StreamingBuildProtocolHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamingBuildProtocolHandler")
            .field("endpoint_id", &self.endpoint.id())
            .field("trusted_issuers", &self.config.trusted_issuers.len())
            .finish_non_exhaustive()
    }
}

impl StreamingBuildProtocolHandler {
    async fn handle_stream(&self, send: SendStream, mut recv: RecvStream) {
        let request = match read_tagged_json_frame::<StreamBuildRequest>(&mut recv, FRAME_TAG_REQUEST).await {
            Ok(req) => req,
            Err(err) => {
                send_error_frame(send, &err).await;
                return;
            }
        };

        let now_epoch_secs = self.config.current_epoch_secs();
        let authorized_issuer = match request.ticket.verify_fail_closed(
            &self.config.trusted_issuers,
            self.endpoint.id(),
            &request.requested_input_root,
            now_epoch_secs,
        ) {
            Ok(issuer) => issuer,
            Err(err) => {
                send_error_frame(send, &err).await;
                return;
            }
        };

        let blob_ticket = match parse_raw_blob_ticket(&request.input_blob_ticket) {
            Ok(ticket) => ticket,
            Err(err) => {
                send_error_frame(send, &StreamingBuildError::BaoRange {
                    detail: err.to_string(),
                })
                .await;
                return;
            }
        };

        let blob_ticket_root = Blake3Hex::from_bytes(blob_ticket.hash().as_bytes());
        if blob_ticket_root != request.ticket.input_root {
            let err = StreamingBuildError::InputRootScopeMismatch {
                ticket_root: request.ticket.input_root.clone(),
                requested_root: blob_ticket_root,
            };
            send_error_frame(send, &err).await;
            return;
        }

        if let Err(err) = validate_requested_ranges(&request.requested_ranges, request.ticket.max_input_bytes) {
            send_error_frame(send, &err).await;
            return;
        }

        let mut fetched_ranges = Vec::with_capacity(request.requested_ranges.len());
        let mut streamed_input_bytes = 0u64;
        let mut bao_input_wire_bytes = 0u64;

        for range in &request.requested_ranges {
            let fetched = match fetch_bao_verified_byte_range_with_endpoint_timeout(
                &self.endpoint,
                &blob_ticket,
                range.offset,
                range.len,
                self.config.rpc_timeout,
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    send_error_frame(send, &StreamingBuildError::BaoRange {
                        detail: err.to_string(),
                    })
                    .await;
                    return;
                }
            };
            let actual_len = u64::try_from(fetched.bytes.len()).unwrap_or(u64::MAX);
            streamed_input_bytes = streamed_input_bytes.saturating_add(actual_len);
            if streamed_input_bytes > request.ticket.max_input_bytes {
                let err = StreamingBuildError::LimitExceeded {
                    actual: streamed_input_bytes,
                    max: request.ticket.max_input_bytes,
                };
                send_error_frame(send, &err).await;
                return;
            }
            bao_input_wire_bytes = bao_input_wire_bytes.saturating_add(fetched.bao_verified_bytes_transferred);
            fetched_ranges.push(FetchedInputRange {
                offset: range.offset,
                range_index: range.range_index,
                bytes: fetched.bytes,
                bao_wire_bytes: fetched.bao_verified_bytes_transferred,
                total_blob_bytes: fetched.total_blob_bytes,
            });
        }

        let ctx = StreamingBuildContext {
            session_id: request.ticket.session_id,
            input_root: request.ticket.input_root.clone(),
            authorized_issuer,
            input_ranges: fetched_ranges,
            max_output_bytes: request.ticket.max_output_bytes,
        };

        let mut sink = StreamingOutputSink::open(send, request.ticket.max_output_bytes);
        if let Err(err) = self.executor.execute(ctx, &mut sink).await {
            sink.finish_error(&err).await;
            return;
        }
        let _ = sink
            .finish_completed(
                request.ticket.session_id,
                request.ticket.input_root,
                streamed_input_bytes,
                bao_input_wire_bytes,
            )
            .await;
    }
}

impl ProtocolHandler for StreamingBuildProtocolHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let mut tasks = JoinSet::new();
        let closed = conn.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                _ = &mut closed => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                accepted = conn.accept_bi() => {
                    let Ok((mut send, mut recv)) = accepted else {
                        break;
                    };
                    let Ok(permit) = Arc::clone(&self.concurrency).try_acquire_owned() else {
                        let _ = send.reset(0u32.into());
                        let _ = recv.stop(0u32.into());
                        continue;
                    };
                    let handler = self.clone();
                    let rpc_timeout = self.config.rpc_timeout;
                    tasks.spawn(async move {
                        let _permit = permit;
                        let _ = timeout(rpc_timeout, handler.handle_stream(send, recv)).await;
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

/// Live Iroh 1.5.0 worker endpoint serving `/onix/stream-build/1`.
pub struct StreamingBuildWorker {
    endpoint: Endpoint,
    router: Router,
}

impl fmt::Debug for StreamingBuildWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamingBuildWorker")
            .field("endpoint_id", &self.endpoint.id())
            .finish_non_exhaustive()
    }
}

impl StreamingBuildWorker {
    /// Bind and spawn a live streaming build worker serving `/onix/stream-build/1`.
    pub async fn bind(
        secret_key: SecretKey,
        config: StreamingBuildWorkerConfig,
        executor: Arc<dyn StreamingBuildExecutor>,
    ) -> Result<Self, StreamingBuildError> {
        let endpoint = bind_streaming_endpoint(Some(secret_key), config.relay_enabled, config.loopback_only).await?;
        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_streams.max(1)));
        let handler = StreamingBuildProtocolHandler {
            endpoint: endpoint.clone(),
            config,
            concurrency,
            executor,
        };
        let router = Router::builder(endpoint.clone()).accept(STREAM_BUILD_ALPN, handler).spawn();
        Ok(Self { endpoint, router })
    }

    /// Return this worker's Ed25519 [`EndpointId`].
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Return this worker's dialable [`EndpointAddr`].
    #[must_use]
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Gracefully shut down the router and underlying Iroh endpoint.
    pub async fn shutdown(self) {
        let _ = self.router.shutdown().await;
        self.endpoint.close().await;
    }
}

/// Live Iroh 1.5.0 caller endpoint serving input blobs over `iroh_blobs::ALPN` and ingesting
/// incrementally verified build output chunks straight into its local `MemStore` CAS.
pub struct StreamingBuildCaller {
    endpoint: Endpoint,
    router: Router,
    cas_store: MemStore,
    pinned_blobs: RwLock<BTreeMap<Blake3Hex, TempTag>>,
    rpc_timeout: Duration,
}

impl fmt::Debug for StreamingBuildCaller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamingBuildCaller")
            .field("endpoint_id", &self.endpoint.id())
            .field("rpc_timeout", &self.rpc_timeout)
            .finish_non_exhaustive()
    }
}

impl StreamingBuildCaller {
    /// Bind a caller endpoint serving input blobs via `BlobsProtocol` and hosting the output CAS.
    pub async fn bind(
        relay_enabled: bool,
        loopback_only: bool,
        rpc_timeout: Duration,
    ) -> Result<Self, StreamingBuildError> {
        let endpoint = bind_streaming_endpoint(None, relay_enabled, loopback_only).await?;
        let cas_store = MemStore::new();
        let blobs = BlobsProtocol::new(&cas_store, None);
        let router = Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, blobs).spawn();
        Ok(Self {
            endpoint,
            router,
            cas_store,
            pinned_blobs: RwLock::new(BTreeMap::new()),
            rpc_timeout,
        })
    }

    /// Return this caller's [`EndpointId`].
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Publish raw input bytes into the caller's live `iroh-blobs` CAS and return its canonical
    /// `input_root` [`Blake3Hex`] and dialable [`BlobTicket`].
    pub async fn publish_input_blob(&self, bytes: Vec<u8>) -> Result<(Blake3Hex, BlobTicket), StreamingBuildError> {
        let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len_u64 > MAX_STREAM_BUILD_INPUT_BYTES {
            return Err(StreamingBuildError::LimitExceeded {
                actual: len_u64,
                max: MAX_STREAM_BUILD_INPUT_BYTES,
            });
        }
        let expected_digest = Blake3Hex::from_bytes(blake3::hash(&bytes).as_bytes());
        let tag =
            self.cas_store
                .blobs()
                .add_bytes(bytes)
                .temp_tag()
                .await
                .map_err(|err| StreamingBuildError::Transport {
                    detail: format!("iroh-blobs add_bytes failed: {err}"),
                })?;
        let actual_digest = Blake3Hex::from_bytes(tag.hash().as_bytes());
        if actual_digest != expected_digest {
            return Err(StreamingBuildError::OutputRootMismatch {
                expected: expected_digest,
                actual: actual_digest,
            });
        }
        let ticket = BlobTicket::new(self.endpoint.addr(), tag.hash(), BlobFormat::Raw);
        self.pin_cas_tag(expected_digest.clone(), tag)?;
        Ok((expected_digest, ticket))
    }

    /// Execute a live zero-copy streaming build against `worker_addr` on `/onix/stream-build/1`.
    ///
    /// Returns the sealed linear witness [`VerifiedStreamingBuildSession`] **only** after:
    /// 1. Every streamed output chunk is incrementally verified against its BLAKE3 digest and
    ///    strict sequence/offset ordering,
    /// 2. The incremental BLAKE3 root across all streamed output chunks matches `output_root` and
    ///    is admitted directly into this caller's `MemStore` CAS, and
    /// 3. The Ed25519 [`UcanBuildTicket`] is verified against `trusted_issuers`, `worker_addr.id`,
    ///    `input_root`, and `now_epoch_secs`.
    pub async fn execute_streaming_build(
        &self,
        worker_addr: EndpointAddr,
        ticket: UcanBuildTicket,
        trusted_issuers: &[[u8; 32]],
        input_blob_ticket: &BlobTicket,
        requested_ranges: Vec<InputByteRange>,
        now_epoch_secs: u64,
    ) -> Result<VerifiedStreamingBuildSession, StreamingBuildError> {
        let requested_input_root = Blake3Hex::from_bytes(input_blob_ticket.hash().as_bytes());
        let request = StreamBuildRequest {
            ticket: ticket.clone(),
            input_blob_ticket: input_blob_ticket.to_string(),
            requested_input_root,
            requested_ranges,
        };
        let worker_id = worker_addr.id;

        timeout(self.rpc_timeout, async move {
            let conn = self
                .endpoint
                .connect(worker_addr, STREAM_BUILD_ALPN)
                .await
                .map_err(|err| StreamingBuildError::Transport {
                    detail: format!("connect to streaming build worker failed: {err}"),
                })?;
            let (mut send, mut recv) = conn
                .open_bi()
                .await
                .map_err(|err| StreamingBuildError::Transport {
                    detail: format!("open_bi failed: {err}"),
                })?;

            write_tagged_json_frame(&mut send, FRAME_TAG_REQUEST, &request).await?;
            send.finish()
                .map_err(|err| StreamingBuildError::Transport { detail: err.to_string() })?;

            let mut expected_seq = 0u64;
            let mut expected_offset = 0u64;
            let mut output_hasher = blake3::Hasher::new();
            let mut verified_output = Vec::new();

            let completed = loop {
                let tag = read_frame_tag(&mut recv).await?;
                match tag {
                    FRAME_TAG_OUTPUT_CHUNK => {
                        let mut hdr = [0u8; CHUNK_HEADER_BYTES];
                        recv.read_exact(&mut hdr).await.map_err(|err| {
                            StreamingBuildError::Transport {
                                detail: format!("failed to read output chunk header: {err}"),
                            }
                        })?;
                        let seq = u64::from_be_bytes([
                            hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
                        ]);
                        let offset = u64::from_be_bytes([
                            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                        ]);
                        let mut expected_hash_bytes = [0u8; 32];
                        expected_hash_bytes.copy_from_slice(&hdr[16..48]);
                        let chunk_len = usize::try_from(u32::from_be_bytes([
                            hdr[48], hdr[49], hdr[50], hdr[51],
                        ]))
                        .map_err(|_| StreamingBuildError::LimitExceeded {
                            actual: u64::MAX,
                            max: MAX_STREAM_CHUNK_BYTES as u64,
                        })?;

                        if seq != expected_seq || offset != expected_offset {
                            return Err(StreamingBuildError::SessionMismatch {
                                detail: format!(
                                    "out-of-order chunk: expected seq={expected_seq} offset={expected_offset}, got seq={seq} offset={offset}"
                                ),
                            });
                        }
                        if chunk_len > MAX_STREAM_CHUNK_BYTES {
                            return Err(StreamingBuildError::LimitExceeded {
                                actual: chunk_len as u64,
                                max: MAX_STREAM_CHUNK_BYTES as u64,
                            });
                        }
                        let next_offset = expected_offset.checked_add(chunk_len as u64).ok_or(
                            StreamingBuildError::LimitExceeded {
                                actual: u64::MAX,
                                max: ticket.max_output_bytes,
                            },
                        )?;
                        if next_offset > ticket.max_output_bytes {
                            return Err(StreamingBuildError::LimitExceeded {
                                actual: next_offset,
                                max: ticket.max_output_bytes,
                            });
                        }

                        let chunk = if chunk_len == 0 {
                            Vec::new()
                        } else {
                            read_exact_incremental(&mut recv, chunk_len)
                                .await
                                .map_err(map_framed_io_error)?
                        };
                        let expected_chunk_digest = Blake3Hex::from_bytes(&expected_hash_bytes);
                        let actual_chunk_digest = Blake3Hex::from_bytes(blake3::hash(&chunk).as_bytes());
                        if actual_chunk_digest != expected_chunk_digest {
                            return Err(StreamingBuildError::TamperedOutputChunk {
                                seq,
                                expected: expected_chunk_digest,
                                actual: actual_chunk_digest,
                            });
                        }

                        output_hasher.update(&chunk);
                        verified_output.extend_from_slice(&chunk);
                        expected_seq = expected_seq.saturating_add(1);
                        expected_offset = next_offset;
                    }
                    FRAME_TAG_COMPLETED => {
                        let done: StreamBuildCompleted = read_json_payload_after_tag(&mut recv).await?;
                        break done;
                    }
                    FRAME_TAG_ERROR => {
                        let err_frame: StreamBuildErrorFrame = read_json_payload_after_tag(&mut recv).await?;
                        return Err(StreamingBuildError::WorkerRejected {
                            code: err_frame.code,
                            detail: err_frame.detail,
                        });
                    }
                    other => {
                        return Err(StreamingBuildError::Protocol {
                            detail: format!("unexpected stream-build frame tag 0x{other:02x}"),
                        });
                    }
                }
            };

            if completed.session_id != ticket.session_id {
                return Err(StreamingBuildError::SessionMismatch {
                    detail: "worker returned mismatched session_id".to_owned(),
                });
            }
            if completed.input_root != ticket.input_root {
                return Err(StreamingBuildError::InputRootScopeMismatch {
                    ticket_root: ticket.input_root.clone(),
                    requested_root: completed.input_root,
                });
            }
            if completed.total_chunks != expected_seq || completed.streamed_output_bytes != expected_offset {
                return Err(StreamingBuildError::SessionMismatch {
                    detail: format!(
                        "stream completion count mismatch: chunks {}/{}, bytes {}/{}",
                        completed.total_chunks, expected_seq, completed.streamed_output_bytes, expected_offset
                    ),
                });
            }

            let computed_output_root = Blake3Hex::from_bytes(output_hasher.finalize().as_bytes());
            if computed_output_root != completed.output_root {
                return Err(StreamingBuildError::OutputRootMismatch {
                    expected: completed.output_root,
                    actual: computed_output_root,
                });
            }

            let authorized_issuer =
                ticket.verify_fail_closed(trusted_issuers, worker_id, &request.requested_input_root, now_epoch_secs)?;

            let output_tag = self
                .cas_store
                .blobs()
                .add_bytes(verified_output)
                .temp_tag()
                .await
                .map_err(|err| StreamingBuildError::Transport {
                    detail: format!("failed to admit verified output into caller CAS: {err}"),
                })?;
            let cas_digest = Blake3Hex::from_bytes(output_tag.hash().as_bytes());
            if cas_digest != computed_output_root {
                return Err(StreamingBuildError::OutputRootMismatch {
                    expected: computed_output_root,
                    actual: cas_digest,
                });
            }
            self.pin_cas_tag(computed_output_root.clone(), output_tag)?;

            Ok(VerifiedStreamingBuildSession {
                session_id: ticket.session_id,
                input_root: ticket.input_root,
                output_root: computed_output_root,
                authorized_issuer,
                streamed_input_bytes: completed.streamed_input_bytes,
                streamed_output_bytes: completed.streamed_output_bytes,
                tar_nar_bytes_serialized: 0,
            })
        })
        .await
        .map_err(|_| StreamingBuildError::Deadline)?
    }

    /// Read back a verified blob previously admitted into this caller's `MemStore` CAS.
    pub async fn read_cas_blob(&self, digest: &Blake3Hex) -> Result<Vec<u8>, StreamingBuildError> {
        let hash_bytes = crate::parse_blake3_hex(digest.as_str()).ok_or_else(|| StreamingBuildError::Protocol {
            detail: format!("invalid BLAKE3 digest {digest}"),
        })?;
        let bytes = self.cas_store.blobs().get_bytes(Hash::from_bytes(hash_bytes)).await.map_err(|err| {
            StreamingBuildError::Transport {
                detail: format!("caller CAS read failed: {err}"),
            }
        })?;
        Ok(bytes.to_vec())
    }

    /// Gracefully shut down the router, CAS store, and underlying Iroh endpoint.
    pub async fn shutdown(self) {
        crate::shutdown_mesh_components(self.router, self.cas_store, self.endpoint).await;
    }

    fn pin_cas_tag(&self, digest: Blake3Hex, tag: TempTag) -> Result<(), StreamingBuildError> {
        let mut guard = self.pinned_blobs.write().map_err(|_| StreamingBuildError::Protocol {
            detail: "caller pinned_blobs lock poisoned".to_owned(),
        })?;
        guard.insert(digest, tag);
        Ok(())
    }
}

fn validate_requested_ranges(ranges: &[InputByteRange], max_input_bytes: u64) -> Result<(), StreamingBuildError> {
    if ranges.is_empty() {
        return Err(StreamingBuildError::InvalidRange {
            detail: "requested_ranges must not be empty".to_owned(),
        });
    }
    if ranges.len() > MAX_REQUESTED_INPUT_RANGES {
        return Err(StreamingBuildError::InvalidRange {
            detail: format!("requested_ranges count {} exceeds maximum {MAX_REQUESTED_INPUT_RANGES}", ranges.len()),
        });
    }
    let mut total_requested = 0u64;
    for range in ranges {
        let len_u64 = u64::try_from(range.len).map_err(|_| StreamingBuildError::InvalidRange {
            detail: "range length overflow".to_owned(),
        })?;
        if range.offset.checked_add(len_u64).is_none() {
            return Err(StreamingBuildError::InvalidRange {
                detail: format!("range offset+len overflow at offset={}", range.offset),
            });
        }
        total_requested = total_requested.checked_add(len_u64).ok_or(StreamingBuildError::LimitExceeded {
            actual: u64::MAX,
            max: max_input_bytes,
        })?;
        if total_requested > max_input_bytes {
            return Err(StreamingBuildError::LimitExceeded {
                actual: total_requested,
                max: max_input_bytes,
            });
        }
    }
    Ok(())
}

async fn bind_streaming_endpoint(
    secret_key: Option<SecretKey>,
    relay_enabled: bool,
    loopback_only: bool,
) -> Result<Endpoint, StreamingBuildError> {
    let mut builder = if relay_enabled {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    }
    .transport_config(high_throughput_transport_config());

    if let Some(key) = secret_key {
        builder = builder.secret_key(key);
    }
    if loopback_only {
        let loopback_v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        builder = builder.bind_addr(loopback_v4).map_err(|err| StreamingBuildError::Transport {
            detail: format!("bind_addr failed: {err}"),
        })?;
    }
    let endpoint = builder.bind().await.map_err(|err| StreamingBuildError::Transport {
        detail: format!("endpoint bind failed: {err}"),
    })?;
    wait_for_endpoint_addrs(&endpoint).await.map_err(|err| StreamingBuildError::Transport {
        detail: err.to_string(),
    })?;
    Ok(endpoint)
}

async fn send_error_frame(mut send: SendStream, err: &StreamingBuildError) {
    let frame = StreamBuildErrorFrame {
        code: err.error_code().to_owned(),
        detail: err.to_string(),
        fatal: true,
    };
    let _ = write_tagged_json_frame(&mut send, FRAME_TAG_ERROR, &frame).await;
    let _ = send.finish();
    let _ = send.stopped().await;
}

async fn write_tagged_json_frame<T: Serialize>(
    send: &mut SendStream,
    tag: u8,
    message: &T,
) -> Result<(), StreamingBuildError> {
    let payload = serde_json::to_vec(message).map_err(|err| StreamingBuildError::Protocol {
        detail: format!("JSON encode failed: {err}"),
    })?;
    if payload.is_empty() || payload.len() > MAX_STREAM_BUILD_CONTROL_FRAME_BYTES {
        return Err(StreamingBuildError::LimitExceeded {
            actual: payload.len() as u64,
            max: MAX_STREAM_BUILD_CONTROL_FRAME_BYTES as u64,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| StreamingBuildError::LimitExceeded {
        actual: payload.len() as u64,
        max: MAX_STREAM_BUILD_CONTROL_FRAME_BYTES as u64,
    })?;
    let mut prefix = [0u8; 5];
    prefix[0] = tag;
    prefix[1..5].copy_from_slice(&len_u32.to_be_bytes());
    send.write_all(&prefix).await.map_err(|err| StreamingBuildError::Transport {
        detail: err.to_string(),
    })?;
    send.write_all(&payload).await.map_err(|err| StreamingBuildError::Transport {
        detail: err.to_string(),
    })?;
    Ok(())
}

async fn read_frame_tag(recv: &mut RecvStream) -> Result<u8, StreamingBuildError> {
    let mut tag = [0u8; 1];
    recv.read_exact(&mut tag).await.map_err(|err| StreamingBuildError::Transport {
        detail: format!("failed to read frame tag: {err}"),
    })?;
    Ok(tag[0])
}

async fn read_json_payload_after_tag<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T, StreamingBuildError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.map_err(|err| StreamingBuildError::Transport {
        detail: format!("failed to read frame length: {err}"),
    })?;
    let payload_len = usize::try_from(u32::from_be_bytes(len_buf)).map_err(|_| StreamingBuildError::LimitExceeded {
        actual: u64::MAX,
        max: MAX_STREAM_BUILD_CONTROL_FRAME_BYTES as u64,
    })?;
    if payload_len == 0 || payload_len > MAX_STREAM_BUILD_CONTROL_FRAME_BYTES {
        return Err(StreamingBuildError::LimitExceeded {
            actual: payload_len as u64,
            max: MAX_STREAM_BUILD_CONTROL_FRAME_BYTES as u64,
        });
    }
    let body = read_exact_incremental(recv, payload_len).await.map_err(map_framed_io_error)?;
    serde_json::from_slice(&body).map_err(|err| StreamingBuildError::Protocol {
        detail: format!("JSON decode failed: {err}"),
    })
}

async fn read_tagged_json_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    expected_tag: u8,
) -> Result<T, StreamingBuildError> {
    let tag = read_frame_tag(recv).await?;
    if tag != expected_tag {
        return Err(StreamingBuildError::Protocol {
            detail: format!("expected frame tag 0x{expected_tag:02x}, got 0x{tag:02x}"),
        });
    }
    read_json_payload_after_tag(recv).await
}

fn map_framed_io_error(err: crate::FramedIoError) -> StreamingBuildError {
    err.map_into(
        |detail| StreamingBuildError::Protocol { detail },
        |len, max| StreamingBuildError::LimitExceeded {
            actual: len as u64,
            max: max as u64,
        },
        |detail| StreamingBuildError::Transport { detail },
        |detail| StreamingBuildError::Protocol { detail },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    fn deterministic_signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn patterned_256k_input() -> Vec<u8> {
        (0usize..(256 * 1024)).map(|i| ((i.wrapping_mul(29) ^ (i >> 7)) & 0xff) as u8).collect()
    }

    struct DeterministicChunkBuildExecutor {
        invocations: Arc<AtomicUsize>,
        observed_bao_wire_bytes: Arc<AtomicU64>,
    }

    impl StreamingBuildExecutor for DeterministicChunkBuildExecutor {
        fn execute<'a>(
            &'a self,
            ctx: StreamingBuildContext,
            sink: &'a mut StreamingOutputSink,
        ) -> Pin<Box<dyn Future<Output = Result<(), StreamingBuildError>> + Send + 'a>> {
            Box::pin(async move {
                self.invocations.fetch_add(1, Ordering::SeqCst);
                let mut combined = Vec::new();
                combined.extend_from_slice(b"MANTLE-STREAM-BUILD-OUT-V1:");
                combined.extend_from_slice(&ctx.session_id);
                for range in &ctx.input_ranges {
                    self.observed_bao_wire_bytes.fetch_add(range.bao_wire_bytes, Ordering::SeqCst);
                    for &byte in &range.bytes {
                        combined.push(byte ^ 0x5A);
                    }
                }
                // Stream incrementally in 4 KiB raw chunks (zero tar / zero NAR).
                for chunk in combined.chunks(4096) {
                    sink.write_chunk(chunk).await?;
                }
                Ok(())
            })
        }
    }

    #[derive(Clone, Debug)]
    struct TamperedChunkRogueHandler {
        tamper_mode: TamperMode,
    }

    #[derive(Clone, Copy, Debug)]
    enum TamperMode {
        FlipPayloadByte,
        CorruptFinalOutputRoot,
    }

    impl ProtocolHandler for TamperedChunkRogueHandler {
        async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
            let mode = self.tamper_mode;
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let Ok(req) = read_tagged_json_frame::<StreamBuildRequest>(&mut recv, FRAME_TAG_REQUEST).await else {
                    return Ok(());
                };
                let mut payload = vec![0x42u8; 8192];
                let honest_chunk_hash = *blake3::hash(&payload).as_bytes();
                let honest_root = Blake3Hex::from_bytes(&honest_chunk_hash);
                if matches!(mode, TamperMode::FlipPayloadByte) {
                    payload[1337] ^= 0xFF;
                }

                let mut header = [0u8; 1 + CHUNK_HEADER_BYTES];
                header[0] = FRAME_TAG_OUTPUT_CHUNK;
                header[1..9].copy_from_slice(&0u64.to_be_bytes());
                header[9..17].copy_from_slice(&0u64.to_be_bytes());
                header[17..49].copy_from_slice(&honest_chunk_hash);
                header[49..53].copy_from_slice(&(payload.len() as u32).to_be_bytes());
                let _ = send.write_all(&header).await;
                let _ = send.write_all(&payload).await;

                let announced_root = match mode {
                    TamperMode::FlipPayloadByte => honest_root,
                    TamperMode::CorruptFinalOutputRoot => Blake3Hex::from_bytes(&[0xAAu8; 32]),
                };
                let completed = StreamBuildCompleted {
                    session_id: req.ticket.session_id,
                    input_root: req.ticket.input_root,
                    output_root: announced_root,
                    streamed_input_bytes: 0,
                    streamed_output_bytes: payload.len() as u64,
                    bao_input_wire_bytes: 0,
                    total_chunks: 1,
                };
                let _ = write_tagged_json_frame(&mut send, FRAME_TAG_COMPLETED, &completed).await;
                let _ = send.finish();
                let _ = send.stopped().await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn live_two_endpoint_quic_streaming_build_e2e_zero_tar_nar() {
        let issuer_key = deterministic_signing_key(0x11);
        let issuer_pub = issuer_key.verifying_key().to_bytes();
        let worker_secret = SecretKey::generate();
        let invocations = Arc::new(AtomicUsize::new(0));
        let observed_bao_wire_bytes = Arc::new(AtomicU64::new(0));
        let now = 1_750_000_000u64;

        let mut worker_cfg = StreamingBuildWorkerConfig::loopback(vec![issuer_pub]);
        worker_cfg.clock_override_epoch_secs = Some(now);
        let worker = StreamingBuildWorker::bind(
            worker_secret,
            worker_cfg,
            Arc::new(DeterministicChunkBuildExecutor {
                invocations: Arc::clone(&invocations),
                observed_bao_wire_bytes: Arc::clone(&observed_bao_wire_bytes),
            }),
        )
        .await
        .expect("bind streaming build worker");

        let caller = StreamingBuildCaller::bind(false, true, DEFAULT_STREAM_BUILD_TIMEOUT)
            .await
            .expect("bind streaming build caller");

        let input_blob = patterned_256k_input();
        let (input_root, input_blob_ticket) =
            caller.publish_input_blob(input_blob.clone()).await.expect("publish 256 KiB input blob");

        let session_id = [0x5Au8; 16];
        let ticket = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id,
            audience: worker.endpoint_id(),
            input_root: input_root.clone(),
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 600,
            max_input_bytes: 64 * 1024,
            max_output_bytes: 64 * 1024,
            proof_digest: None,
        })
        .expect("mint UCAN build ticket");

        // Request ONLY a 12 KiB byte slice deep inside the 256 KiB blob via Bao range streaming.
        let range_offset = 196_608u64;
        let range_len = 12_288usize;
        let session = caller
            .execute_streaming_build(
                worker.endpoint_addr(),
                ticket,
                &[issuer_pub],
                &input_blob_ticket,
                vec![InputByteRange {
                    offset: range_offset,
                    len: range_len,
                    range_index: 0,
                }],
                now,
            )
            .await
            .expect("live streaming remote build must succeed");

        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        let bao_wire = observed_bao_wire_bytes.load(Ordering::SeqCst);
        assert!(bao_wire > 0, "must transfer Bao-verified input range bytes");
        assert!(
            bao_wire <= 32_768,
            "expected Bao range fetch <= 32768 wire bytes (<< 262144 full blob), got {bao_wire}"
        );
        assert_eq!(session.session_id(), &session_id);
        assert_eq!(session.input_root(), &input_root);
        assert_eq!(session.authorized_issuer(), &issuer_pub);
        assert_eq!(session.streamed_input_bytes(), range_len as u64);
        assert_eq!(session.tar_nar_bytes_serialized(), 0);
        println!(
            "live_streaming_metrics: full_input_blob={}B requested_range={}B bao_input_wire={}B streamed_output={}B tar_nar_serialized={}B output_root={}",
            input_blob.len(),
            session.streamed_input_bytes(),
            bao_wire,
            session.streamed_output_bytes(),
            session.tar_nar_bytes_serialized(),
            session.output_root()
        );

        let mut expected_out = Vec::new();
        expected_out.extend_from_slice(b"MANTLE-STREAM-BUILD-OUT-V1:");
        expected_out.extend_from_slice(&session_id);
        for &b in &input_blob[range_offset as usize..(range_offset as usize + range_len)] {
            expected_out.push(b ^ 0x5A);
        }
        let expected_output_root = Blake3Hex::from_bytes(blake3::hash(&expected_out).as_bytes());
        assert_eq!(session.output_root(), &expected_output_root);
        assert_eq!(session.streamed_output_bytes(), expected_out.len() as u64);

        // Confirm output was admitted straight into the caller's live iroh-blobs CAS.
        let stored_output =
            caller.read_cas_blob(session.output_root()).await.expect("read verified output from caller CAS");
        assert_eq!(stored_output, expected_out);

        caller.shutdown().await;
        worker.shutdown().await;
    }

    #[tokio::test]
    async fn adversarial_ucan_tickets_fail_closed_over_live_quic() {
        let issuer_key = deterministic_signing_key(0x22);
        let issuer_pub = issuer_key.verifying_key().to_bytes();
        let worker_secret = SecretKey::generate();
        let other_worker_secret = SecretKey::generate();
        let invocations = Arc::new(AtomicUsize::new(0));
        let now = 1_750_000_000u64;

        let mut worker_cfg = StreamingBuildWorkerConfig::loopback(vec![issuer_pub]);
        worker_cfg.clock_override_epoch_secs = Some(now);
        let worker = StreamingBuildWorker::bind(
            worker_secret,
            worker_cfg,
            Arc::new(DeterministicChunkBuildExecutor {
                invocations: Arc::clone(&invocations),
                observed_bao_wire_bytes: Arc::new(AtomicU64::new(0)),
            }),
        )
        .await
        .expect("bind streaming build worker");

        let caller = StreamingBuildCaller::bind(false, true, DEFAULT_STREAM_BUILD_TIMEOUT)
            .await
            .expect("bind streaming build caller");

        let (input_root, input_blob_ticket) = caller
            .publish_input_blob(b"mantle-adversarial-input-payload".to_vec())
            .await
            .expect("publish input");
        let ranges = vec![InputByteRange {
            offset: 0,
            len: 16,
            range_index: 0,
        }];

        // 1. Expired UCAN ticket fails closed.
        let expired_ticket = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [1u8; 16],
            audience: worker.endpoint_id(),
            input_root: input_root.clone(),
            issued_epoch_secs: now - 120,
            expires_epoch_secs: now - 1,
            max_input_bytes: 4096,
            max_output_bytes: 4096,
            proof_digest: None,
        })
        .expect("mint expired ticket");
        let err_expired = caller
            .execute_streaming_build(
                worker.endpoint_addr(),
                expired_ticket,
                &[issuer_pub],
                &input_blob_ticket,
                ranges.clone(),
                now,
            )
            .await
            .expect_err("expired UCAN ticket must fail closed");
        assert!(
            matches!(err_expired, StreamingBuildError::WorkerRejected { ref code, .. } if code == "ticket_expired"),
            "expected ticket_expired rejection, got {err_expired:?}"
        );

        // 2. Wrong-audience UCAN ticket fails closed.
        let wrong_aud_ticket = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [2u8; 16],
            audience: other_worker_secret.public(),
            input_root: input_root.clone(),
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 600,
            max_input_bytes: 4096,
            max_output_bytes: 4096,
            proof_digest: None,
        })
        .expect("mint wrong-audience ticket");
        let err_aud = caller
            .execute_streaming_build(
                worker.endpoint_addr(),
                wrong_aud_ticket,
                &[issuer_pub],
                &input_blob_ticket,
                ranges.clone(),
                now,
            )
            .await
            .expect_err("wrong-audience UCAN ticket must fail closed");
        assert!(
            matches!(err_aud, StreamingBuildError::WorkerRejected { ref code, .. } if code == "audience_mismatch"),
            "expected audience_mismatch rejection, got {err_aud:?}"
        );

        // 3. Wrong-input_root UCAN ticket fails closed.
        let other_root = Blake3Hex::from_bytes(blake3::hash(b"different-input-root").as_bytes());
        let wrong_root_ticket = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [3u8; 16],
            audience: worker.endpoint_id(),
            input_root: other_root,
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 600,
            max_input_bytes: 4096,
            max_output_bytes: 4096,
            proof_digest: None,
        })
        .expect("mint wrong-input_root ticket");
        let err_root = caller
            .execute_streaming_build(
                worker.endpoint_addr(),
                wrong_root_ticket,
                &[issuer_pub],
                &input_blob_ticket,
                ranges,
                now,
            )
            .await
            .expect_err("wrong-input_root UCAN ticket must fail closed");
        assert!(
            matches!(err_root, StreamingBuildError::WorkerRejected { ref code, .. } if code == "input_root_scope_mismatch"),
            "expected input_root_scope_mismatch rejection, got {err_root:?}"
        );

        // Executor must NEVER have been invoked for any rejected ticket.
        assert_eq!(invocations.load(Ordering::SeqCst), 0);

        caller.shutdown().await;
        worker.shutdown().await;
    }

    #[tokio::test]
    async fn adversarial_tampered_output_chunk_and_root_fail_closed_over_live_quic() {
        let issuer_key = deterministic_signing_key(0x33);
        let issuer_pub = issuer_key.verifying_key().to_bytes();
        let now = 1_750_000_000u64;

        let caller = StreamingBuildCaller::bind(false, true, DEFAULT_STREAM_BUILD_TIMEOUT).await.expect("bind caller");
        let (input_root, input_blob_ticket) =
            caller.publish_input_blob(b"tamper-test-input".to_vec()).await.expect("publish input");
        let ranges = vec![InputByteRange {
            offset: 0,
            len: 8,
            range_index: 0,
        }];

        // Case A: Rogue worker flips a payload byte inside an output chunk.
        let rogue_ep_a = bind_streaming_endpoint(Some(SecretKey::generate()), false, true)
            .await
            .expect("bind rogue endpoint A");
        let rogue_router_a = Router::builder(rogue_ep_a.clone())
            .accept(STREAM_BUILD_ALPN, TamperedChunkRogueHandler {
                tamper_mode: TamperMode::FlipPayloadByte,
            })
            .spawn();
        let ticket_a = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [0xA1u8; 16],
            audience: rogue_ep_a.id(),
            input_root: input_root.clone(),
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 600,
            max_input_bytes: 4096,
            max_output_bytes: 64 * 1024,
            proof_digest: None,
        })
        .expect("mint ticket A");
        let err_a = caller
            .execute_streaming_build(
                rogue_ep_a.addr(),
                ticket_a,
                &[issuer_pub],
                &input_blob_ticket,
                ranges.clone(),
                now,
            )
            .await
            .expect_err("tampered output chunk must fail closed");
        assert!(
            matches!(err_a, StreamingBuildError::TamperedOutputChunk { seq: 0, .. }),
            "expected TamperedOutputChunk, got {err_a:?}"
        );
        let _ = rogue_router_a.shutdown().await;
        rogue_ep_a.close().await;

        // Case B: Rogue worker sends valid chunk digest but corrupts final output_root.
        let rogue_ep_b = bind_streaming_endpoint(Some(SecretKey::generate()), false, true)
            .await
            .expect("bind rogue endpoint B");
        let rogue_router_b = Router::builder(rogue_ep_b.clone())
            .accept(STREAM_BUILD_ALPN, TamperedChunkRogueHandler {
                tamper_mode: TamperMode::CorruptFinalOutputRoot,
            })
            .spawn();
        let ticket_b = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [0xB2u8; 16],
            audience: rogue_ep_b.id(),
            input_root,
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 600,
            max_input_bytes: 4096,
            max_output_bytes: 64 * 1024,
            proof_digest: None,
        })
        .expect("mint ticket B");
        let err_b = caller
            .execute_streaming_build(rogue_ep_b.addr(), ticket_b, &[issuer_pub], &input_blob_ticket, ranges, now)
            .await
            .expect_err("mismatched final output_root must fail closed");
        assert!(
            matches!(err_b, StreamingBuildError::OutputRootMismatch { .. }),
            "expected OutputRootMismatch, got {err_b:?}"
        );
        let _ = rogue_router_b.shutdown().await;
        rogue_ep_b.close().await;

        caller.shutdown().await;
    }

    #[test]
    fn ucan_ticket_rejects_untrusted_issuer_and_tampered_signature() {
        let issuer_key = deterministic_signing_key(0x44);
        let untrusted_key = deterministic_signing_key(0x55);
        let worker_id = SecretKey::generate().public();
        let root = Blake3Hex::from_bytes(blake3::hash(b"ucan-unit-root").as_bytes());
        let now = 1_750_000_000u64;

        let mut ticket = UcanBuildTicket::mint(&issuer_key, UcanTicketMintSpec {
            session_id: [0x77u8; 16],
            audience: worker_id,
            input_root: root.clone(),
            issued_epoch_secs: now - 10,
            expires_epoch_secs: now + 300,
            max_input_bytes: 8192,
            max_output_bytes: 8192,
            proof_digest: None,
        })
        .expect("mint valid ticket");

        assert_eq!(
            ticket
                .verify_fail_closed(&[issuer_key.verifying_key().to_bytes()], worker_id, &root, now)
                .expect("valid ticket must pass"),
            issuer_key.verifying_key().to_bytes()
        );

        // Untrusted issuer fails closed.
        let untrusted_err = ticket
            .verify_fail_closed(&[untrusted_key.verifying_key().to_bytes()], worker_id, &root, now)
            .expect_err("untrusted issuer must fail closed");
        assert_eq!(untrusted_err, StreamingBuildError::UntrustedIssuer);

        // Tampered signature fails closed.
        ticket.signature_r[0] ^= 0x01;
        let sig_err = ticket
            .verify_fail_closed(&[issuer_key.verifying_key().to_bytes()], worker_id, &root, now)
            .expect_err("tampered signature must fail closed");
        assert!(matches!(sig_err, StreamingBuildError::InvalidTicketSignature { .. }));
    }
}
