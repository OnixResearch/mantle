//! Typed fail-closed errors for the capability-rooted DR-VCS shell adapter.

use std::fmt;

use mantle_drvcs_core::DrvcsError;

/// All failure modes produced by workspace loading, materialization, Kiln bridge
/// payload conversion, and CLI command execution.
#[derive(Debug)]
pub enum DrvcsShellError {
    /// Underlying filesystem I/O failure scoped to a path or context label.
    Io { context: String, source: std::io::Error },
    /// Pure core validation, replay, or commutativity failure.
    Core(DrvcsError),
    /// A symlink was encountered while symlinks are rejected fail-closed.
    SymlinkRejected { path: String },
    /// A directory entry was neither a regular file nor a directory (e.g. FIFO, socket, device).
    UnsupportedEntryType { path: String },
    /// Directory traversal exceeded the configured depth limit.
    DepthExceeded {
        path: String,
        depth: usize,
        max_depth: usize,
    },
    /// Directory traversal visited more directories than the hard upper bound.
    TooManyDirectories { max: usize },
    /// A regular file or input JSON document exceeded its byte size limit.
    FileTooLarge { path: String, max_bytes: usize },
    /// JSON parsing or serialization failed.
    InvalidJson { context: String, reason: String },
    /// A commutativity conflict did not produce both `ab_tree_blake3` and `ba_tree_blake3`.
    ConflictCannotProduceTreeDigests {
        order_ab_error: Option<String>,
        order_ba_error: Option<String>,
    },
    /// A caller-supplied argument failed validation.
    InvalidArgument { field: String, reason: String },
}

impl DrvcsShellError {
    /// Construct a contextual [`DrvcsShellError::Io`].
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    /// Construct a contextual [`DrvcsShellError::InvalidJson`].
    pub fn invalid_json(context: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidJson {
            context: context.into(),
            reason: reason.into(),
        }
    }

    /// Construct a contextual [`DrvcsShellError::InvalidArgument`].
    pub fn invalid_argument(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidArgument {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

impl From<DrvcsError> for DrvcsShellError {
    fn from(value: DrvcsError) -> Self {
        Self::Core(value)
    }
}

impl fmt::Display for DrvcsShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "I/O error at `{context}`: {source}"),
            Self::Core(err) => write!(f, "drvcs core error: {err}"),
            Self::SymlinkRejected { path } => write!(f, "symlink rejected fail-closed at `{path}`"),
            Self::UnsupportedEntryType { path } => write!(f, "unsupported filesystem entry type at `{path}`"),
            Self::DepthExceeded { path, depth, max_depth } => {
                write!(f, "directory `{path}` at depth {depth} exceeds max depth {max_depth}")
            }
            Self::TooManyDirectories { max } => {
                write!(f, "directory count exceeded maximum permitted limit of {max}")
            }
            Self::FileTooLarge { path, max_bytes } => {
                write!(f, "file `{path}` exceeds maximum permitted size of {max_bytes} bytes")
            }
            Self::InvalidJson { context, reason } => write!(f, "invalid JSON for `{context}`: {reason}"),
            Self::ConflictCannotProduceTreeDigests {
                order_ab_error,
                order_ba_error,
            } => write!(
                f,
                "commutativity conflict cannot produce both tree digests (ab={order_ab_error:?}, ba={order_ba_error:?})"
            ),
            Self::InvalidArgument { field, reason } => write!(f, "invalid argument `{field}`: {reason}"),
        }
    }
}

impl std::error::Error for DrvcsShellError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Core(err) => Some(err),
            Self::SymlinkRejected { .. }
            | Self::UnsupportedEntryType { .. }
            | Self::DepthExceeded { .. }
            | Self::TooManyDirectories { .. }
            | Self::FileTooLarge { .. }
            | Self::InvalidJson { .. }
            | Self::ConflictCannotProduceTreeDigests { .. }
            | Self::InvalidArgument { .. } => None,
        }
    }
}
