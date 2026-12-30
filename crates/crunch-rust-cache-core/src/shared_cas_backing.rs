#![forbid(unsafe_code)]

//! Pure functional-core configuration, key derivation, path layout, and
//! fail-closed BLAKE3 verification for the Content-Addressed Shared CAS Backing
//! Bridge (`crunch-rust-cache`).
//!
//! This module performs no filesystem, environment, clock, or network I/O.
//! Shell adapters (`crunch-rust-cache::shared_cas_backing`) own bounded I/O,
//! atomic file publication, and optional QUIC peer transport.

use core::fmt;
use core::net::SocketAddr;
use core::str::FromStr;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

use crate::cas_http::CAS_OBJECT_SHARD_LEN;
use crate::cas_http::CasObjectId;
use crate::cas_http::MAX_CAS_OBJECT_BYTES;
use crate::cas_http::parse_iroh_endpoint_hex;

/// Canonical system-wide shared CAS directory (never under a user home directory).
pub const DEFAULT_SHARED_CAS_DIR: &str = "/var/lib/kiln2/cas";

/// Schema identifier for content-addressed action manifests stored in shared CAS.
pub const SHARED_CAS_MANIFEST_SCHEMA: &str = "mantle-shared-cas-backing-manifest-v1";

/// Domain separator for worktree-independent Rust action fingerprint keys.
pub const SHARED_CAS_ACTION_KEY_DOMAIN: &[u8] = b"mantle.shared-cas-backing.action-key.v1";

/// Maximum size of a single shared CAS object payload (64 MiB).
pub const MAX_SHARED_CAS_OBJECT_BYTES: usize = MAX_CAS_OBJECT_BYTES;

/// Maximum number of output artifacts recorded in one action manifest.
pub const MAX_SHARED_CAS_ARTIFACTS: usize = 64;

/// Maximum byte length of a relative path or flag string in action inputs.
pub const MAX_SHARED_CAS_FIELD_BYTES: usize = 4_096;

/// Maximum number of compiler flags or source files accepted in one action input.
pub const MAX_SHARED_CAS_INPUT_ENTRIES: usize = 4_096;

const FORBIDDEN_HOME_PREFIX: &str = "/home/";
const FORBIDDEN_HOME_EXACT: &str = "/home";

/// Fail-closed error type for shared CAS backing configuration, action key
/// derivation, manifest validation, and BLAKE3 verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedCasBackingError {
    InvalidCasDir { reason: &'static str },
    ForbiddenHomePath { path: String },
    InvalidQuicPeer { detail: String },
    InvalidMaxObjectBytes { actual: usize, max: usize },
    ObjectTooLarge { actual: usize, max: usize },
    DigestMismatch { expected: String, actual: String },
    InvalidObjectId { detail: String },
    InvalidActionInput { reason: &'static str },
    InvalidManifest { detail: String },
}

impl fmt::Display for SharedCasBackingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCasDir { reason } => write!(f, "invalid shared CAS directory: {reason}"),
            Self::ForbiddenHomePath { path } => {
                write!(f, "forbidden user home path in shared CAS backing: {path}")
            }
            Self::InvalidQuicPeer { detail } => write!(f, "invalid QUIC peer spec: {detail}"),
            Self::InvalidMaxObjectBytes { actual, max } => {
                write!(f, "invalid max_object_bytes {actual}: must be in 1..={max}")
            }
            Self::ObjectTooLarge { actual, max } => {
                write!(f, "CAS object size {actual} exceeds bound {max}")
            }
            Self::DigestMismatch { expected, actual } => {
                write!(f, "CAS object BLAKE3 mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidObjectId { detail } => write!(f, "invalid CAS object BLAKE3 id: {detail}"),
            Self::InvalidActionInput { reason } => write!(f, "invalid CAS action input: {reason}"),
            Self::InvalidManifest { detail } => write!(f, "invalid CAS action manifest: {detail}"),
        }
    }
}

impl core::error::Error for SharedCasBackingError {}

/// Validated QUIC peer specification in `<64-hex-endpoint>@<ip:port>` form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuicPeerSpec {
    endpoint_hex: String,
    socket_addr: SocketAddr,
}

impl QuicPeerSpec {
    /// Parses and validates `<ep_hex>@<ip:port>` fail-closed.
    pub fn parse(spec: &str) -> Result<Self, SharedCasBackingError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_SHARED_CAS_FIELD_BYTES {
            return Err(SharedCasBackingError::InvalidQuicPeer {
                detail: "peer spec must be non-empty and bounded".to_string(),
            });
        }
        let Some((ep_hex, addr_str)) = trimmed.split_once('@') else {
            return Err(SharedCasBackingError::InvalidQuicPeer {
                detail: "expected '<64-hex-endpoint>@<ip:port>'".to_string(),
            });
        };
        if addr_str.contains('@') {
            return Err(SharedCasBackingError::InvalidQuicPeer {
                detail: "peer spec must contain a single '@' separator".to_string(),
            });
        }
        parse_iroh_endpoint_hex(ep_hex).map_err(|err| SharedCasBackingError::InvalidQuicPeer {
            detail: format!("endpoint hex invalid: {err}"),
        })?;
        let socket_addr = SocketAddr::from_str(addr_str).map_err(|err| SharedCasBackingError::InvalidQuicPeer {
            detail: format!("socket address invalid: {err}"),
        })?;
        if socket_addr.port() == 0 {
            return Err(SharedCasBackingError::InvalidQuicPeer {
                detail: "QUIC peer port must be non-zero".to_string(),
            });
        }
        Ok(Self {
            endpoint_hex: ep_hex.to_string(),
            socket_addr,
        })
    }

    /// Returns the validated 64-char lowercase Ed25519 endpoint ID hex string.
    pub fn endpoint_hex(&self) -> &str {
        &self.endpoint_hex
    }

    /// Returns the validated peer UDP socket address.
    pub const fn socket_addr(&self) -> SocketAddr {
        self.socket_addr
    }

    /// Returns the canonical `<ep_hex>@<ip:port>` string representation.
    pub fn canonical_spec(&self) -> String {
        format!("{}@{}", self.endpoint_hex, self.socket_addr)
    }
}

/// User/operator configuration for the Content-Addressed Shared CAS Backing
/// Bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedCasBackingConfig {
    /// Absolute shared CAS root directory (e.g. `/var/lib/kiln2/cas`).
    /// Paths under `/home/` are rejected fail-closed.
    pub cas_dir: String,
    /// Optional remote QUIC CAS peer in `<ep_hex>@<ip:port>` form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_peer: Option<String>,
    /// Maximum byte size permitted for any single CAS object read or write.
    #[serde(default = "default_max_object_bytes")]
    pub max_object_bytes: usize,
}

const fn default_max_object_bytes() -> usize {
    MAX_SHARED_CAS_OBJECT_BYTES
}

impl Default for SharedCasBackingConfig {
    fn default() -> Self {
        Self {
            cas_dir: DEFAULT_SHARED_CAS_DIR.to_string(),
            quic_peer: None,
            max_object_bytes: MAX_SHARED_CAS_OBJECT_BYTES,
        }
    }
}

impl SharedCasBackingConfig {
    /// Constructs a [`SharedCasBackingConfig`] with default object bounds.
    pub fn new(cas_dir: impl Into<String>, quic_peer: Option<String>) -> Self {
        Self {
            cas_dir: cas_dir.into(),
            quic_peer,
            max_object_bytes: MAX_SHARED_CAS_OBJECT_BYTES,
        }
    }

    /// Validates this configuration fail-closed and produces a sealed
    /// [`ValidatedSharedCasBackingConfig`].
    pub fn validate(&self) -> Result<ValidatedSharedCasBackingConfig, SharedCasBackingError> {
        validate_cas_dir(&self.cas_dir)?;
        if self.max_object_bytes == 0 || self.max_object_bytes > MAX_SHARED_CAS_OBJECT_BYTES {
            return Err(SharedCasBackingError::InvalidMaxObjectBytes {
                actual: self.max_object_bytes,
                max: MAX_SHARED_CAS_OBJECT_BYTES,
            });
        }
        let quic_peer = match self.quic_peer.as_deref() {
            Some(raw) => Some(QuicPeerSpec::parse(raw)?),
            None => None,
        };
        Ok(ValidatedSharedCasBackingConfig {
            cas_dir: self.cas_dir.clone(),
            quic_peer,
            max_object_bytes: self.max_object_bytes,
        })
    }
}

/// Sealed, validated shared CAS backing configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSharedCasBackingConfig {
    cas_dir: String,
    quic_peer: Option<QuicPeerSpec>,
    max_object_bytes: usize,
}

impl ValidatedSharedCasBackingConfig {
    pub fn cas_dir(&self) -> &str {
        &self.cas_dir
    }

    pub const fn quic_peer(&self) -> Option<&QuicPeerSpec> {
        self.quic_peer.as_ref()
    }

    pub const fn max_object_bytes(&self) -> usize {
        self.max_object_bytes
    }
}

/// Worktree-independent compile action fingerprint input.
///
/// All source paths are relative to the crate/repo root so two independent
/// worktrees compiling identical sources with identical compiler flags and
/// dependency digests deterministically derive the exact same BLAKE3 action
/// key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CasActionFingerprintInput {
    pub crate_name: String,
    pub rustc_version: String,
    pub target_triple: String,
    pub rustc_flags: Vec<String>,
    pub source_files: BTreeMap<String, Vec<u8>>,
    pub dependency_digests: BTreeMap<String, String>,
}

impl CasActionFingerprintInput {
    /// Deterministically derives the domain-separated BLAKE3 action key.
    pub fn compute_action_key(&self) -> Result<CasObjectId, SharedCasBackingError> {
        validate_non_empty_field(&self.crate_name, "crate_name must be non-empty and bounded")?;
        validate_non_empty_field(&self.rustc_version, "rustc_version must be non-empty and bounded")?;
        validate_non_empty_field(&self.target_triple, "target_triple must be non-empty and bounded")?;
        if self.rustc_flags.len() > MAX_SHARED_CAS_INPUT_ENTRIES {
            return Err(SharedCasBackingError::InvalidActionInput {
                reason: "rustc_flags exceeds maximum entry bound",
            });
        }
        if self.source_files.is_empty() || self.source_files.len() > MAX_SHARED_CAS_INPUT_ENTRIES {
            return Err(SharedCasBackingError::InvalidActionInput {
                reason: "source_files must be non-empty and bounded",
            });
        }
        if self.dependency_digests.len() > MAX_SHARED_CAS_INPUT_ENTRIES {
            return Err(SharedCasBackingError::InvalidActionInput {
                reason: "dependency_digests exceeds maximum entry bound",
            });
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(SHARED_CAS_ACTION_KEY_DOMAIN);
        update_len_prefixed(&mut hasher, self.crate_name.as_bytes());
        update_len_prefixed(&mut hasher, self.rustc_version.as_bytes());
        update_len_prefixed(&mut hasher, self.target_triple.as_bytes());

        hasher.update(&(self.rustc_flags.len() as u64).to_le_bytes());
        for flag in &self.rustc_flags {
            if flag.len() > MAX_SHARED_CAS_FIELD_BYTES || flag.contains('\0') {
                return Err(SharedCasBackingError::InvalidActionInput {
                    reason: "rustc flag invalid or over bound",
                });
            }
            if contains_home_path(flag) {
                return Err(SharedCasBackingError::ForbiddenHomePath { path: flag.clone() });
            }
            update_len_prefixed(&mut hasher, flag.as_bytes());
        }

        hasher.update(&(self.source_files.len() as u64).to_le_bytes());
        for (rel_path, content) in &self.source_files {
            validate_relative_path(rel_path)?;
            update_len_prefixed(&mut hasher, rel_path.as_bytes());
            let content_digest = blake3::hash(content);
            hasher.update(content_digest.as_bytes());
            hasher.update(&(content.len() as u64).to_le_bytes());
        }

        hasher.update(&(self.dependency_digests.len() as u64).to_le_bytes());
        for (dep_name, dep_hex) in &self.dependency_digests {
            validate_non_empty_field(dep_name, "dependency name must be non-empty and bounded")?;
            let dep_id = CasObjectId::parse(dep_hex).map_err(|err| SharedCasBackingError::InvalidObjectId {
                detail: err.to_string(),
            })?;
            update_len_prefixed(&mut hasher, dep_name.as_bytes());
            hasher.update(dep_id.as_str().as_bytes());
        }

        let hex = HEXLOWER.encode(hasher.finalize().as_bytes());
        CasObjectId::parse(&hex).map_err(|err| SharedCasBackingError::InvalidObjectId {
            detail: err.to_string(),
        })
    }
}

/// Content-addressed artifact pointer stored inside a [`SharedCasActionManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedCasArtifactRecord {
    pub relative_path: String,
    pub object_id: String,
    pub size_bytes: u64,
}

/// Action-to-artifact index record stored in `<cas_dir>/actions/<aa>/<action_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedCasActionManifest {
    pub schema: String,
    pub action_key: String,
    pub artifacts: Vec<SharedCasArtifactRecord>,
}

/// Computes the canonical sharded relative object path (`objects/<aa>/<64-hex>`).
pub fn cas_object_relative_path(object_id: &CasObjectId) -> String {
    let hex = object_id.as_str();
    format!("objects/{}/{}", &hex[..CAS_OBJECT_SHARD_LEN], hex)
}

/// Computes the canonical sharded relative action manifest path
/// (`actions/<aa>/<64-hex>.json`).
pub fn cas_action_relative_path(action_key: &CasObjectId) -> String {
    let hex = action_key.as_str();
    format!("actions/{}/{}.json", &hex[..CAS_OBJECT_SHARD_LEN], hex)
}

/// Computes the BLAKE3 [`CasObjectId`] for `bytes`, enforcing `max_object_bytes`.
pub fn compute_cas_object_id(bytes: &[u8], max_object_bytes: usize) -> Result<CasObjectId, SharedCasBackingError> {
    if bytes.len() > max_object_bytes {
        return Err(SharedCasBackingError::ObjectTooLarge {
            actual: bytes.len(),
            max: max_object_bytes,
        });
    }
    let hex = HEXLOWER.encode(blake3::hash(bytes).as_bytes());
    CasObjectId::parse(&hex).map_err(|err| SharedCasBackingError::InvalidObjectId {
        detail: err.to_string(),
    })
}

/// Fail-closed BLAKE3 integrity verification of `bytes` against `expected_id`.
pub fn verify_cas_object_bytes(
    expected_id: &CasObjectId,
    bytes: &[u8],
    max_object_bytes: usize,
) -> Result<(), SharedCasBackingError> {
    let actual_id = compute_cas_object_id(bytes, max_object_bytes)?;
    if actual_id != *expected_id {
        return Err(SharedCasBackingError::DigestMismatch {
            expected: expected_id.as_str().to_string(),
            actual: actual_id.as_str().to_string(),
        });
    }
    Ok(())
}

/// Validates a deserialized [`SharedCasActionManifest`] fail-closed against
/// `expected_action_key`.
pub fn validate_action_manifest(
    manifest: &SharedCasActionManifest,
    expected_action_key: &CasObjectId,
) -> Result<(), SharedCasBackingError> {
    if manifest.schema != SHARED_CAS_MANIFEST_SCHEMA {
        return Err(SharedCasBackingError::InvalidManifest {
            detail: format!("unexpected schema '{}'", manifest.schema),
        });
    }
    if manifest.action_key != expected_action_key.as_str() {
        return Err(SharedCasBackingError::InvalidManifest {
            detail: format!(
                "action_key mismatch: expected {}, got {}",
                expected_action_key.as_str(),
                manifest.action_key
            ),
        });
    }
    if manifest.artifacts.is_empty() || manifest.artifacts.len() > MAX_SHARED_CAS_ARTIFACTS {
        return Err(SharedCasBackingError::InvalidManifest {
            detail: format!("artifact count {} out of bounds 1..={MAX_SHARED_CAS_ARTIFACTS}", manifest.artifacts.len()),
        });
    }
    let mut seen_paths = BTreeSet::new();
    for artifact in &manifest.artifacts {
        validate_relative_path(&artifact.relative_path)?;
        if !seen_paths.insert(artifact.relative_path.as_str()) {
            return Err(SharedCasBackingError::InvalidManifest {
                detail: format!("duplicate artifact path '{}'", artifact.relative_path),
            });
        }
        CasObjectId::parse(&artifact.object_id).map_err(|err| SharedCasBackingError::InvalidObjectId {
            detail: err.to_string(),
        })?;
    }
    Ok(())
}

fn validate_cas_dir(cas_dir: &str) -> Result<(), SharedCasBackingError> {
    if cas_dir.is_empty() || cas_dir.len() > MAX_SHARED_CAS_FIELD_BYTES {
        return Err(SharedCasBackingError::InvalidCasDir {
            reason: "cas_dir must be non-empty and bounded",
        });
    }
    if !cas_dir.starts_with('/') {
        return Err(SharedCasBackingError::InvalidCasDir {
            reason: "cas_dir must be an absolute path",
        });
    }
    if cas_dir.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(SharedCasBackingError::InvalidCasDir {
            reason: "cas_dir contains control characters",
        });
    }
    if cas_dir.split('/').any(|seg| seg == "..") {
        return Err(SharedCasBackingError::InvalidCasDir {
            reason: "cas_dir must not contain '..' traversal segments",
        });
    }
    if is_home_path(cas_dir) {
        return Err(SharedCasBackingError::ForbiddenHomePath {
            path: cas_dir.to_string(),
        });
    }
    Ok(())
}

fn validate_relative_path(path: &str) -> Result<(), SharedCasBackingError> {
    if path.is_empty() || path.len() > MAX_SHARED_CAS_FIELD_BYTES {
        return Err(SharedCasBackingError::InvalidActionInput {
            reason: "relative path must be non-empty and bounded",
        });
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(SharedCasBackingError::InvalidActionInput {
            reason: "path must be relative, not absolute",
        });
    }
    if path.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(SharedCasBackingError::InvalidActionInput {
            reason: "path contains control characters",
        });
    }
    if path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(SharedCasBackingError::InvalidActionInput {
            reason: "path contains invalid segment (empty, '.', or '..')",
        });
    }
    if contains_home_path(path) {
        return Err(SharedCasBackingError::ForbiddenHomePath { path: path.to_string() });
    }
    Ok(())
}

fn validate_non_empty_field(value: &str, reason: &'static str) -> Result<(), SharedCasBackingError> {
    if value.is_empty() || value.len() > MAX_SHARED_CAS_FIELD_BYTES || value.contains('\0') {
        return Err(SharedCasBackingError::InvalidActionInput { reason });
    }
    Ok(())
}

fn is_home_path(path: &str) -> bool {
    path == FORBIDDEN_HOME_EXACT || path.starts_with(FORBIDDEN_HOME_PREFIX)
}

fn contains_home_path(text: &str) -> bool {
    text == FORBIDDEN_HOME_EXACT || text.contains(FORBIDDEN_HOME_PREFIX)
}

fn update_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_var_lib_kiln2_cas_and_validates() {
        let cfg = SharedCasBackingConfig::default();
        assert_eq!(cfg.cas_dir, "/var/lib/kiln2/cas");
        let validated = cfg.validate().expect("default config must validate");
        assert_eq!(validated.cas_dir(), "/var/lib/kiln2/cas");
        assert!(validated.quic_peer().is_none());
    }

    #[test]
    fn config_rejects_home_dir_and_parses_quic_peer() {
        let forbidden_dir = format!("{FORBIDDEN_HOME_PREFIX}user/cas");
        let err = SharedCasBackingConfig::new(forbidden_dir, None).validate().expect_err("must reject user home path");
        assert!(matches!(err, SharedCasBackingError::ForbiddenHomePath { .. }));

        let ep = "a".repeat(64);
        let peer_str = format!("{ep}@100.64.0.10:7781");
        let validated = SharedCasBackingConfig::new("/var/lib/kiln2/cas", Some(peer_str.clone()))
            .validate()
            .expect("valid quic peer must succeed");
        let peer = validated.quic_peer().expect("peer present");
        assert_eq!(peer.endpoint_hex(), ep);
        assert_eq!(peer.socket_addr().port(), 7781);
        assert_eq!(peer.canonical_spec(), peer_str);
    }

    #[test]
    fn action_key_is_sensitive_to_one_byte_source_and_flag_mutations() {
        let mut sources = BTreeMap::new();
        sources.insert("src/lib.rs".to_string(), b"pub fn answer() -> u32 { 42 }\n".to_vec());

        let base = CasActionFingerprintInput {
            crate_name: "demo_crate".to_string(),
            rustc_version: "rustc 1.88.0".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_flags: vec!["-C".to_string(), "opt-level=2".to_string()],
            source_files: sources,
            dependency_digests: BTreeMap::new(),
        };

        let key_a = base.compute_action_key().expect("base key");
        let key_same = base.clone().compute_action_key().expect("identical key");
        assert_eq!(key_a, key_same);

        let mut mutated_source = base.clone();
        mutated_source.source_files.get_mut("src/lib.rs").expect("src/lib.rs")[25] = b'3';
        let key_src_mut = mutated_source.compute_action_key().expect("mutated source key");
        assert_ne!(key_a, key_src_mut);

        let mut mutated_flag = base;
        mutated_flag.rustc_flags[1] = "opt-level=3".to_string();
        let key_flag_mut = mutated_flag.compute_action_key().expect("mutated flag key");
        assert_ne!(key_a, key_flag_mut);
    }
}
