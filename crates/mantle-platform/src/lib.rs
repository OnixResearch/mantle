//! OS-agnostic platform guardrails for Mantle.
//!
//! This crate intentionally has zero OS-specific dependencies and forbids `unsafe`
//! code. It provides:
//! - Canonical platform profiles, backend trait boundaries, cross-OS service manifest rendering,
//!   and Iroh fleet Linux build routing ([`traits`]).
//! - Portable relative path normalization and deterministic case-collision detection across Linux,
//!   macOS, and Windows filesystems ([`paths`]).
//! - Pure-Rust cross-OS canonical tree admission, hazard rejection, and non-forgeable
//!   [`VerifiedCanonicalTree`] digest witnesses ([`canonical_tree`]).
//! - Pure-Rust binary header inspection for ELF64, Mach-O 64, Mach-O universal, PE64, WebAssembly,
//!   and shebang scripts ([`binary_format`]).
//! - Pure-Rust Mach-O 64-bit store-path relocation and Apple Silicon ad-hoc `LC_CODE_SIGNATURE`
//!   generation ([`macho_relocate`]).
//! - Static source-tree portability auditing that rejects un-`#[cfg(...)]`-gated OS-specific
//!   imports and Linux-only paths ([`portability_audit`]).

#![forbid(unsafe_code)]

use std::fmt;
use std::path::PathBuf;

pub mod binary_format;
pub mod canonical_tree;
pub mod macho_relocate;
pub mod paths;
pub mod portability_audit;
pub mod traits;

pub use binary_format::BinaryFormat;
pub use binary_format::BinaryHeaderSummary;
pub use binary_format::inspect_binary_header;
pub use canonical_tree::CANONICAL_TREE_DOMAIN;
pub use canonical_tree::CanonicalMode;
pub use canonical_tree::CanonicalTreeEntry;
pub use canonical_tree::CanonicalTreeError;
pub use canonical_tree::CanonicalTreeOptions;
pub use canonical_tree::RawEntryContent;
pub use canonical_tree::RawTreeEntry;
pub use canonical_tree::RawTreeMetadata;
pub use canonical_tree::VerifiedCanonicalTree;
pub use canonical_tree::admit_canonical_tree;
pub use canonical_tree::admit_directory_tree;
pub use macho_relocate::CodeSignatureSummary;
pub use macho_relocate::MachO64Arch;
pub use macho_relocate::MachO64Inspection;
pub use macho_relocate::MachOPathCommandKind;
pub use macho_relocate::MachORelocateError;
pub use macho_relocate::MachORelocateMode;
pub use macho_relocate::MachORelocateOptions;
pub use macho_relocate::MachORelocateReport;
pub use macho_relocate::MachORewrittenCommand;
pub use macho_relocate::ParsedCodeSignature;
pub use macho_relocate::inspect_macho64;
pub use macho_relocate::relocate_macho64;
pub use macho_relocate::verify_macho64_adhoc_signature;
pub use macho_relocate::verify_relocatable_macho64;
pub use paths::detect_case_collisions;
pub use paths::normalize_portable_rel_path;
pub use portability_audit::PortabilityAuditReport;
pub use portability_audit::PortabilityViolation;
pub use portability_audit::audit_crate_source_tree;
pub use traits::BuildRouteDecision;
pub use traits::HostPlatformProfile;
pub use traits::PlatformFileWatcher;
pub use traits::PlatformSandboxExecutor;
pub use traits::PlatformServiceRenderer;
pub use traits::PlatformVirtualMounter;
pub use traits::SandboxBackendKind;
pub use traits::SandboxExecOutput;
pub use traits::SandboxExecRequest;
pub use traits::ServiceManagerKind;
pub use traits::TargetArch;
pub use traits::TargetOs;
pub use traits::VirtualMountBackendKind;
pub use traits::WatcherBackendKind;
pub use traits::detect_host_platform_profile;
pub use traits::render_service_manifest;
pub use traits::route_build_execution;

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
