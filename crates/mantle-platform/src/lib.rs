//! OS-agnostic platform guardrails for Mantle.
//!
//! This crate intentionally has zero OS-specific dependencies and forbids `unsafe`
//! code. It provides:
//! - Canonical platform profiles, backend trait boundaries, cross-OS service
//!   manifest rendering, and Iroh fleet Linux build routing ([`traits`]).
//! - Portable relative path normalization and deterministic case-collision
//!   detection across Linux, macOS, and Windows filesystems ([`paths`]).
//! - Pure-Rust binary header inspection for ELF64, Mach-O 64, Mach-O universal,
//!   PE64, WebAssembly, and shebang scripts ([`binary_format`]).
//! - Static source-tree portability auditing that rejects un-`#[cfg(...)]`-gated
//!   OS-specific imports and Linux-only paths ([`portability_audit`]).

#![forbid(unsafe_code)]

use std::fmt;
use std::path::PathBuf;

pub mod binary_format;
pub mod paths;
pub mod portability_audit;
pub mod traits;

pub use binary_format::{BinaryFormat, BinaryHeaderSummary, inspect_binary_header};
pub use paths::{detect_case_collisions, normalize_portable_rel_path};
pub use portability_audit::{
    PortabilityAuditReport, PortabilityViolation, audit_crate_source_tree,
};
pub use traits::{
    BuildRouteDecision, HostPlatformProfile, PlatformFileWatcher, PlatformSandboxExecutor,
    PlatformServiceRenderer, PlatformVirtualMounter, SandboxBackendKind, SandboxExecOutput,
    SandboxExecRequest, ServiceManagerKind, TargetArch, TargetOs, VirtualMountBackendKind,
    WatcherBackendKind, detect_host_platform_profile, render_service_manifest,
    route_build_execution,
};

/// Unified error type returned by `mantle-platform` operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlatformError {
    /// A path failed portable relative path validation.
    InvalidPath { raw: String, reason: String },
    /// Filesystem I/O failed while inspecting or auditing a path.
    Io { path: PathBuf, message: String },
    /// A platform backend operation is unsupported or failed.
    UnsupportedOperation { operation: String, reason: String },
}

impl PlatformError {
    pub(crate) fn invalid_path(raw: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidPath {
            raw: raw.into(),
            reason: reason.into(),
        }
    }

    pub(crate) fn io(path: impl Into<PathBuf>, err: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { raw, reason } => {
                write!(f, "invalid portable path {:?}: {}", raw, reason)
            }
            Self::Io { path, message } => {
                write!(f, "I/O error at {}: {}", path.display(), message)
            }
            Self::UnsupportedOperation { operation, reason } => {
                write!(f, "unsupported platform operation {}: {}", operation, reason)
            }
        }
    }
}

impl std::error::Error for PlatformError {}
