//! Typed `flake.lock` (versions 5 through 7) parser and input-graph resolver.
//!
//! The parser converts the untyped JSON document into crisp domain types at the
//! boundary: every node key, input name, revision, NAR hash, URL, and path is a
//! validated newtype, and every `follows` path is resolved (with cycle detection
//! and a bounded depth of [`MAX_FOLLOWS_DEPTH`]) before a [`FlakeLock`] value is
//! handed out. A parsed [`FlakeLock`] therefore always has a fully resolved,
//! acyclic input graph; lookups after parsing cannot fail on dangling edges.
//!
//! This module is pure: it performs no network or process effects. The only
//! filesystem effect is the optional [`FlakeLock::from_path`] convenience.

#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use nix_compat::nixbase32;
use nix_compat::nixhash::NixHash;
use serde::Deserialize;
use serde_json::Value;

/// Oldest `flake.lock` schema version accepted.
pub const MIN_LOCK_VERSION: u64 = 5;
/// Newest `flake.lock` schema version accepted.
pub const MAX_LOCK_VERSION: u64 = 7;
/// Maximum nesting of `follows` resolution before failing closed.
pub const MAX_FOLLOWS_DEPTH: usize = 32;
/// Maximum number of nodes accepted in one lock file.
pub const MAX_LOCK_NODES: usize = 16_384;
/// Maximum byte length of any identifier-like string in a lock file.
pub const MAX_IDENTIFIER_LEN: usize = 256;
/// Maximum byte length of a URL or path in a lock file.
pub const MAX_LOCATOR_LEN: usize = 8_192;
/// Maximum accepted `flake.lock` size, in bytes.
pub const MAX_LOCK_FILE_BYTES: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Every way a `flake.lock` document can be rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlakeLockError {
    /// The document is not valid JSON or does not match the lock shape.
    Json { message: String },
    /// Reading the lock file failed.
    Io { path: String, message: String },
    /// The lock file exceeds [`MAX_LOCK_FILE_BYTES`].
    FileTooLarge { path: String, limit: u64 },
    /// The schema version is outside `MIN_LOCK_VERSION..=MAX_LOCK_VERSION`.
    UnsupportedVersion { version: u64 },
    /// The lock has more than [`MAX_LOCK_NODES`] nodes.
    TooManyNodes { count: usize, limit: usize },
    /// A node key was requested or referenced that does not exist.
    UnknownNode { node: String },
    /// A direct input edge points at a node that does not exist.
    DanglingInput {
        node: String,
        input: String,
        target: String,
    },
    /// A `follows` path walks through an input that does not exist.
    MissingInput {
        node: String,
        input: String,
        follows: Vec<String>,
    },
    /// A `follows` path (transitively) refers back to itself.
    FollowsCycle { follows: Vec<String> },
    /// `follows` resolution nested deeper than [`MAX_FOLLOWS_DEPTH`].
    FollowsTooDeep { follows: Vec<String>, limit: usize },
    /// The resolved input graph contains a cycle through `node`.
    GraphCycle { node: String },
    /// A required field is absent from a node's `locked` attributes.
    MissingField { node: String, field: &'static str },
    /// A field has the wrong JSON type.
    WrongFieldType {
        node: String,
        field: String,
        expected: &'static str,
    },
    /// A value failed domain validation.
    InvalidValue {
        what: &'static str,
        value: String,
        reason: &'static str,
    },
    /// A non-root node lacks a `locked` attribute set.
    MissingLocked { node: String },
}

impl fmt::Display for FlakeLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json { message } => write!(f, "invalid flake.lock JSON: {message}"),
            Self::Io { path, message } => write!(f, "cannot read flake.lock {path}: {message}"),
            Self::FileTooLarge { path, limit } => write!(f, "flake.lock {path} exceeds {limit} bytes"),
            Self::UnsupportedVersion { version } => write!(
                f,
                "unsupported flake.lock version {version} (supported {MIN_LOCK_VERSION}..={MAX_LOCK_VERSION})"
            ),
            Self::TooManyNodes { count, limit } => write!(f, "flake.lock has {count} nodes (limit {limit})"),
            Self::UnknownNode { node } => write!(f, "unknown flake.lock node {node:?}"),
            Self::DanglingInput { node, input, target } => {
                write!(f, "node {node:?} input {input:?} points at missing node {target:?}")
            }
            Self::MissingInput { node, input, follows } => write!(
                f,
                "follows path {} walks through missing input {input:?} of node {node:?}",
                render_follows(follows)
            ),
            Self::FollowsCycle { follows } => write!(f, "follows cycle detected at {}", render_follows(follows)),
            Self::FollowsTooDeep { follows, limit } => {
                write!(f, "follows path {} exceeds resolution depth {limit}", render_follows(follows))
            }
            Self::GraphCycle { node } => write!(f, "input graph cycle through node {node:?}"),
            Self::MissingField { node, field } => write!(f, "node {node:?} locked attrs miss required field {field:?}"),
            Self::WrongFieldType { node, field, expected } => {
                write!(f, "node {node:?} field {field:?} must be {expected}")
            }
            Self::InvalidValue { what, value, reason } => write!(f, "invalid {what} {value:?}: {reason}"),
            Self::MissingLocked { node } => write!(f, "non-root node {node:?} has no locked attributes"),
        }
    }
}

impl std::error::Error for FlakeLockError {}

fn render_follows(path: &[String]) -> String {
    if path.is_empty() {
        "<root>".to_owned()
    } else {
        path.join("/")
    }
}

// ---------------------------------------------------------------------------
// Validated newtypes
// ---------------------------------------------------------------------------

type Validation = Result<(), &'static str>;

macro_rules! validated_string {
    ($(#[$meta:meta])* $name:ident, $what:literal, $validate:path) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Validates `value` and wraps it.
            pub fn new(value: impl Into<String>) -> Result<Self, FlakeLockError> {
                let value = value.into();
                match $validate(&value) {
                    Ok(()) => Ok(Self(value)),
                    Err(reason) => Err(FlakeLockError::InvalidValue { what: $what, value, reason }),
                }
            }

            /// Borrows the validated string.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Unwraps into the validated string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = FlakeLockError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = FlakeLockError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
    };
}

fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn validate_bounded(value: &str, limit: usize) -> Validation {
    if value.is_empty() {
        return Err("must not be empty");
    }
    if value.len() > limit {
        return Err("too long");
    }
    if has_control(value) {
        return Err("must not contain control characters");
    }
    Ok(())
}

fn validate_node_key(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)
}

fn validate_input_name(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)?;
    if value.contains('/') || value.chars().any(char::is_whitespace) {
        return Err("must not contain '/' or whitespace");
    }
    Ok(())
}

fn validate_git_rev(value: &str) -> Validation {
    if value.len() != 40 && value.len() != 64 {
        return Err("must be a 40- or 64-character hex object id");
    }
    if !value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("must be lowercase hexadecimal");
    }
    Ok(())
}

fn validate_repo_segment(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)?;
    if value == "." || value == ".." || value.starts_with('.') {
        return Err("must not start with '.'");
    }
    if !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%')) {
        return Err("may only contain ASCII alphanumerics and '-_.~%'");
    }
    Ok(())
}

fn validate_repo_host(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)?;
    if value.starts_with(['.', '-']) {
        return Err("must not start with '.' or '-'");
    }
    if !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':')) {
        return Err("may only contain ASCII alphanumerics and '-.:'");
    }
    Ok(())
}

fn validate_git_ref(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)?;
    if value.contains("..") || value.chars().any(char::is_whitespace) {
        return Err("must not contain '..' or whitespace");
    }
    Ok(())
}

fn validate_source_url(value: &str) -> Validation {
    validate_bounded(value, MAX_LOCATOR_LEN)?;
    if value.chars().any(char::is_whitespace) {
        return Err("must not contain whitespace");
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return Err("must have a URL scheme");
    };
    let mut scheme_bytes = scheme.bytes();
    let starts_alpha = scheme_bytes.next().is_some_and(|b| b.is_ascii_alphabetic());
    if !starts_alpha || !scheme_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return Err("has an invalid URL scheme");
    }
    if rest.is_empty() {
        return Err("must have a location after the scheme");
    }
    Ok(())
}

fn validate_lock_path(value: &str) -> Validation {
    validate_bounded(value, MAX_LOCATOR_LEN)
}

fn validate_source_type_name(value: &str) -> Validation {
    validate_bounded(value, MAX_IDENTIFIER_LEN)?;
    if !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+')) {
        return Err("may only contain ASCII alphanumerics and '-_+'");
    }
    Ok(())
}

validated_string!(
    /// Key of a node in the lock's `nodes` map (for example `nixpkgs_2`).
    NodeKey,
    "node key",
    validate_node_key
);
validated_string!(
    /// Name of a flake input as written in a node's `inputs` map.
    InputName,
    "input name",
    validate_input_name
);
validated_string!(
    /// Git object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex characters.
    GitRev,
    "git revision",
    validate_git_rev
);
validated_string!(
    /// Owner or repository segment of a forge reference (no '/', no leading '.').
    RepoSegment,
    "repository segment",
    validate_repo_segment
);
validated_string!(
    /// Forge host override (for example a GitHub Enterprise hostname).
    RepoHost,
    "repository host",
    validate_repo_host
);
validated_string!(
    /// Git branch or tag reference.
    GitRef,
    "git ref",
    validate_git_ref
);
validated_string!(
    /// URL with a syntactically valid scheme and no whitespace.
    SourceUrl,
    "source URL",
    validate_source_url
);
validated_string!(
    /// Filesystem path or subdirectory as recorded in a lock file.
    LockPath,
    "lock path",
    validate_lock_path
);
validated_string!(
    /// Name of a `type` that this parser does not model structurally.
    SourceTypeName,
    "source type",
    validate_source_type_name
);
validated_string!(
    /// Registry id of an indirect flake reference (for example `nixpkgs`).
    IndirectId,
    "indirect flake id",
    validate_input_name
);

impl SourceUrl {
    /// The URL scheme, lowercased (`https`, `git+ssh`, ...).
    pub fn scheme(&self) -> String {
        self.0.split_once(':').map(|(scheme, _)| scheme.to_ascii_lowercase()).unwrap_or_default()
    }

    /// Whether the URL can be fetched with a plain HTTP(S) client.
    pub fn is_http(&self) -> bool {
        matches!(self.scheme().as_str(), "http" | "https")
    }
}

/// A SHA-256 NAR hash, as recorded in `locked.narHash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NarHash([u8; 32]);

impl NarHash {
    /// Parses any Nix hash spelling (SRI `sha256-…`, `sha256:<nixbase32|hex>`)
    /// and requires the SHA-256 algorithm.
    pub fn parse(value: &str) -> Result<Self, FlakeLockError> {
        let invalid = |reason| FlakeLockError::InvalidValue {
            what: "narHash",
            value: value.to_owned(),
            reason,
        };
        if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN || has_control(value) {
            return Err(invalid("is not a valid Nix hash"));
        }
        // Reject trailing characters after a 44-byte SHA-256 SRI base64 payload
        // (`NixHash::from_sri` otherwise truncates at 44 bytes).
        if let Some(sri_digest) = value.strip_prefix("sha256-")
            && sri_digest.len() > 44
        {
            return Err(invalid("is not a valid Nix hash"));
        }
        match NixHash::from_str(value, None) {
            Ok(NixHash::Sha256(digest)) => Ok(Self(digest)),
            Ok(_) => Err(invalid("must be a sha256 hash")),
            Err(_) => Err(invalid("is not a valid Nix hash")),
        }
    }

    /// Wraps a raw SHA-256 digest.
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// The raw SHA-256 digest bytes.
    pub const fn digest(&self) -> &[u8; 32] {
        &self.0
    }

    /// SRI spelling, `sha256-<base64>`, exactly as Nix writes `narHash`.
    pub fn to_sri(&self) -> String {
        NixHash::Sha256(self.0).to_sri_string()
    }

    /// Filesystem-safe spelling, `sha256-<nixbase32>` (no '/', '+', or '=').
    pub fn to_dir_name(&self) -> String {
        format!("sha256-{}", nixbase32::encode(&self.0))
    }
}

impl fmt::Display for NarHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sri())
    }
}

// ---------------------------------------------------------------------------
// Domain model
// ---------------------------------------------------------------------------

/// One edge in a node's `inputs` map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEdge {
    /// `"nixpkgs": "nixpkgs_2"` — a direct reference to a node key.
    Node(NodeKey),
    /// `"nixpkgs": ["flake-parts", "nixpkgs-lib"]` — a `follows` path, walked
    /// from the root node. An empty path refers to the root flake itself.
    Follows(Vec<InputName>),
}

/// Forge (`github`, `gitlab`, `sourcehut`) coordinates of a locked input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForgeSpec {
    pub owner: RepoSegment,
    pub repo: RepoSegment,
    pub rev: GitRev,
    pub host: Option<RepoHost>,
    pub git_ref: Option<GitRef>,
}

/// Coordinates of a locked `git` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitSpec {
    pub url: SourceUrl,
    pub rev: GitRev,
    pub git_ref: Option<GitRef>,
    pub rev_count: Option<u64>,
    pub submodules: bool,
    pub shallow: bool,
}

/// Coordinates of a locked `tarball` or `file` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSpec {
    pub url: SourceUrl,
    pub rev: Option<GitRev>,
}

/// Coordinates of a locked `path` input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathSpec {
    pub path: LockPath,
}

/// Coordinates of an `indirect` (registry) reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndirectSpec {
    pub id: IndirectId,
    pub git_ref: Option<GitRef>,
    pub rev: Option<GitRev>,
}

/// The `type`-specific part of a locked source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSpec {
    GitHub(ForgeSpec),
    GitLab(ForgeSpec),
    SourceHut(ForgeSpec),
    Git(GitSpec),
    Tarball(ArchiveSpec),
    File(ArchiveSpec),
    Path(PathSpec),
    Indirect(IndirectSpec),
    /// A `type` this parser does not model (for example `mercurial`). It can
    /// still be satisfied from a content-addressed cache by its `narHash`.
    Other(SourceTypeName),
}

/// Field-less discriminant of [`SourceSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    GitHub,
    GitLab,
    SourceHut,
    Git,
    Tarball,
    File,
    Path,
    Indirect,
    Other,
}

impl SourceKind {
    /// The `type` string as written in `flake.lock` (`Other` renders `other`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::SourceHut => "sourcehut",
            Self::Git => "git",
            Self::Tarball => "tarball",
            Self::File => "file",
            Self::Path => "path",
            Self::Indirect => "indirect",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SourceSpec {
    /// The discriminant of this spec.
    pub const fn kind(&self) -> SourceKind {
        match self {
            Self::GitHub(_) => SourceKind::GitHub,
            Self::GitLab(_) => SourceKind::GitLab,
            Self::SourceHut(_) => SourceKind::SourceHut,
            Self::Git(_) => SourceKind::Git,
            Self::Tarball(_) => SourceKind::Tarball,
            Self::File(_) => SourceKind::File,
            Self::Path(_) => SourceKind::Path,
            Self::Indirect(_) => SourceKind::Indirect,
            Self::Other(_) => SourceKind::Other,
        }
    }
}

/// A node's `locked` attribute set, parsed into typed form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedSource {
    pub spec: SourceSpec,
    pub nar_hash: Option<NarHash>,
    pub last_modified: Option<u64>,
    /// Subdirectory containing `flake.nix`, when the flake is not at the root.
    pub dir: Option<LockPath>,
}

impl LockedSource {
    /// The discriminant of the source type.
    pub const fn kind(&self) -> SourceKind {
        self.spec.kind()
    }

    /// The pinned revision, when the source type records one.
    pub fn rev(&self) -> Option<&GitRev> {
        match &self.spec {
            SourceSpec::GitHub(forge) | SourceSpec::GitLab(forge) | SourceSpec::SourceHut(forge) => Some(&forge.rev),
            SourceSpec::Git(git) => Some(&git.rev),
            SourceSpec::Tarball(archive) | SourceSpec::File(archive) => archive.rev.as_ref(),
            SourceSpec::Indirect(indirect) => indirect.rev.as_ref(),
            SourceSpec::Path(_) | SourceSpec::Other(_) => None,
        }
    }
}

/// Scalar attribute value of an `original` reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrValue {
    Str(String),
    Int(u64),
    Bool(bool),
}

/// A node's `original` (unlocked, user-written) reference, preserved verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginalRef {
    pub kind: SourceTypeName,
    pub attrs: BTreeMap<String, AttrValue>,
}

/// One node of the lock graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockNode {
    pub inputs: BTreeMap<InputName, InputEdge>,
    /// `None` only for the root node.
    pub locked: Option<LockedSource>,
    pub original: Option<OriginalRef>,
    /// `false` for `flake = false` (plain source) inputs; defaults to `true`.
    pub flake: bool,
    /// For relative `path` inputs: the input path of the flake they are
    /// relative to.
    pub parent: Option<Vec<InputName>>,
}

/// A parsed, validated, fully resolved `flake.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeLock {
    version: u64,
    root: NodeKey,
    nodes: BTreeMap<NodeKey, LockNode>,
    resolved: BTreeMap<NodeKey, BTreeMap<InputName, NodeKey>>,
}

// ---------------------------------------------------------------------------
// Raw serde shape
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawLock {
    nodes: BTreeMap<String, RawNode>,
    root: String,
    version: u64,
}

#[derive(Deserialize)]
struct RawNode {
    #[serde(default)]
    inputs: BTreeMap<String, RawInput>,
    #[serde(default)]
    locked: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    original: Option<serde_json::Map<String, Value>>,
    #[serde(default = "default_true")]
    flake: bool,
    #[serde(default)]
    parent: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawInput {
    Node(String),
    Follows(Vec<String>),
}

const fn default_true() -> bool {
    true
}

/// Typed accessor over one node's attribute map.
struct Attrs<'a> {
    node: &'a str,
    map: &'a serde_json::Map<String, Value>,
}

fn parse_locked_dir(value: &str) -> Result<LockPath, FlakeLockError> {
    let path = LockPath::new(value)?;
    let reject = |reason| FlakeLockError::InvalidValue {
        what: "dir",
        value: value.to_owned(),
        reason,
    };
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(reject("must be a relative subdirectory"));
    }
    for component in Path::new(value).components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return Err(reject("must not contain '..'")),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(reject("must be a relative subdirectory"));
            }
        }
    }
    Ok(path)
}

impl<'a> Attrs<'a> {
    fn opt_str(&self, field: &'static str) -> Result<Option<&'a str>, FlakeLockError> {
        match self.map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.as_str())),
            Some(_) => Err(self.wrong(field, "a string")),
        }
    }

    fn req_str(&self, field: &'static str) -> Result<&'a str, FlakeLockError> {
        self.opt_str(field)?.ok_or_else(|| FlakeLockError::MissingField {
            node: self.node.to_owned(),
            field,
        })
    }

    fn opt_u64(&self, field: &'static str) -> Result<Option<u64>, FlakeLockError> {
        match self.map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(|| self.wrong(field, "a u64")),
            Some(_) => Err(self.wrong(field, "a u64")),
        }
    }

    fn opt_bool(&self, field: &'static str) -> Result<Option<bool>, FlakeLockError> {
        match self.map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(self.wrong(field, "a bool")),
        }
    }

    fn wrong(&self, field: &str, expected: &'static str) -> FlakeLockError {
        FlakeLockError::WrongFieldType {
            node: self.node.to_owned(),
            field: field.to_owned(),
            expected,
        }
    }

    fn forge(&self) -> Result<ForgeSpec, FlakeLockError> {
        Ok(ForgeSpec {
            owner: RepoSegment::new(self.req_str("owner")?)?,
            repo: RepoSegment::new(self.req_str("repo")?)?,
            rev: GitRev::new(self.req_str("rev")?)?,
            host: self.opt_str("host")?.map(RepoHost::new).transpose()?,
            git_ref: self.opt_str("ref")?.map(GitRef::new).transpose()?,
        })
    }

    fn archive(&self) -> Result<ArchiveSpec, FlakeLockError> {
        Ok(ArchiveSpec {
            url: SourceUrl::new(self.req_str("url")?)?,
            rev: self.opt_str("rev")?.map(GitRev::new).transpose()?,
        })
    }

    fn locked_source(&self) -> Result<LockedSource, FlakeLockError> {
        let kind = self.req_str("type")?;
        let spec = match kind {
            "github" => SourceSpec::GitHub(self.forge()?),
            "gitlab" => SourceSpec::GitLab(self.forge()?),
            "sourcehut" => SourceSpec::SourceHut(self.forge()?),
            "git" => SourceSpec::Git(GitSpec {
                url: SourceUrl::new(self.req_str("url")?)?,
                rev: GitRev::new(self.req_str("rev")?)?,
                git_ref: self.opt_str("ref")?.map(GitRef::new).transpose()?,
                rev_count: self.opt_u64("revCount")?,
                submodules: self.opt_bool("submodules")?.unwrap_or(false),
                shallow: self.opt_bool("shallow")?.unwrap_or(false),
            }),
            "tarball" => SourceSpec::Tarball(self.archive()?),
            "file" => SourceSpec::File(self.archive()?),
            "path" => SourceSpec::Path(PathSpec {
                path: LockPath::new(self.req_str("path")?)?,
            }),
            "indirect" => SourceSpec::Indirect(IndirectSpec {
                id: IndirectId::new(self.req_str("id")?)?,
                git_ref: self.opt_str("ref")?.map(GitRef::new).transpose()?,
                rev: self.opt_str("rev")?.map(GitRev::new).transpose()?,
            }),
            other => SourceSpec::Other(SourceTypeName::new(other)?),
        };
        Ok(LockedSource {
            spec,
            nar_hash: self.opt_str("narHash")?.map(NarHash::parse).transpose()?,
            last_modified: self.opt_u64("lastModified")?,
            dir: self.opt_str("dir")?.map(parse_locked_dir).transpose()?,
        })
    }

    fn original_ref(&self) -> Result<OriginalRef, FlakeLockError> {
        let kind = SourceTypeName::new(self.req_str("type")?)?;
        let mut attrs = BTreeMap::new();
        for (key, value) in self.map {
            if key == "type" {
                continue;
            }
            let typed = match value {
                Value::String(text) => AttrValue::Str(text.clone()),
                Value::Bool(flag) => AttrValue::Bool(*flag),
                Value::Number(number) => AttrValue::Int(number.as_u64().ok_or_else(|| self.wrong(key, "a u64"))?),
                _ => return Err(self.wrong(key, "a string, bool, or u64")),
            };
            attrs.insert(key.clone(), typed);
        }
        Ok(OriginalRef { kind, attrs })
    }
}

fn convert_names(names: Vec<String>) -> Result<Vec<InputName>, FlakeLockError> {
    names.into_iter().map(InputName::new).collect()
}

fn convert_node(key: &NodeKey, raw: RawNode) -> Result<LockNode, FlakeLockError> {
    let mut inputs = BTreeMap::new();
    for (name, edge) in raw.inputs {
        let edge = match edge {
            RawInput::Node(target) => InputEdge::Node(NodeKey::new(target)?),
            RawInput::Follows(path) => InputEdge::Follows(convert_names(path)?),
        };
        inputs.insert(InputName::new(name)?, edge);
    }
    let locked = raw
        .locked
        .as_ref()
        .map(|map| {
            Attrs {
                node: key.as_str(),
                map,
            }
            .locked_source()
        })
        .transpose()?;
    let original = raw
        .original
        .as_ref()
        .map(|map| {
            Attrs {
                node: key.as_str(),
                map,
            }
            .original_ref()
        })
        .transpose()?;
    let parent = raw.parent.map(convert_names).transpose()?;
    Ok(LockNode {
        inputs,
        locked,
        original,
        flake: raw.flake,
        parent,
    })
}

// ---------------------------------------------------------------------------
// Parsing and resolution
// ---------------------------------------------------------------------------

impl FlakeLock {
    /// Parses and fully validates a `flake.lock` document.
    pub fn parse(text: &str) -> Result<Self, FlakeLockError> {
        let raw: RawLock = serde_json::from_str(text).map_err(|error| FlakeLockError::Json {
            message: error.to_string(),
        })?;
        if !(MIN_LOCK_VERSION..=MAX_LOCK_VERSION).contains(&raw.version) {
            return Err(FlakeLockError::UnsupportedVersion { version: raw.version });
        }
        if raw.nodes.len() > MAX_LOCK_NODES {
            return Err(FlakeLockError::TooManyNodes {
                count: raw.nodes.len(),
                limit: MAX_LOCK_NODES,
            });
        }
        let root = NodeKey::new(raw.root)?;
        let mut nodes = BTreeMap::new();
        for (key, raw_node) in raw.nodes {
            let key = NodeKey::new(key)?;
            let node = convert_node(&key, raw_node)?;
            nodes.insert(key, node);
        }
        Self::from_parts(raw.version, root, nodes)
    }

    /// Reads and parses a `flake.lock` file (bounded to [`MAX_LOCK_FILE_BYTES`]).
    pub fn from_path(path: &Path) -> Result<Self, FlakeLockError> {
        let display = path.display().to_string();
        let io_error = |error: std::io::Error| FlakeLockError::Io {
            path: display.clone(),
            message: error.to_string(),
        };
        let size = std::fs::metadata(path).map_err(io_error)?.len();
        if size > MAX_LOCK_FILE_BYTES {
            return Err(FlakeLockError::FileTooLarge {
                path: display,
                limit: MAX_LOCK_FILE_BYTES,
            });
        }
        let text = std::fs::read_to_string(path).map_err(io_error)?;
        Self::parse(&text)
    }

    /// Builds a lock from already-typed parts, validating the whole graph.
    pub fn from_parts(version: u64, root: NodeKey, nodes: BTreeMap<NodeKey, LockNode>) -> Result<Self, FlakeLockError> {
        if !(MIN_LOCK_VERSION..=MAX_LOCK_VERSION).contains(&version) {
            return Err(FlakeLockError::UnsupportedVersion { version });
        }
        if !nodes.contains_key(&root) {
            return Err(FlakeLockError::UnknownNode {
                node: root.into_string(),
            });
        }
        for (key, node) in &nodes {
            if *key != root && node.locked.is_none() {
                return Err(FlakeLockError::MissingLocked { node: key.to_string() });
            }
            if let Some(dir) = node.locked.as_ref().and_then(|locked| locked.dir.as_ref()) {
                parse_locked_dir(dir.as_str())?;
            }
            for (input, edge) in &node.inputs {
                if let InputEdge::Node(target) = edge
                    && !nodes.contains_key(target)
                {
                    return Err(FlakeLockError::DanglingInput {
                        node: key.to_string(),
                        input: input.to_string(),
                        target: target.to_string(),
                    });
                }
            }
        }
        let mut lock = Self {
            version,
            root,
            nodes,
            resolved: BTreeMap::new(),
        };
        let mut resolved = BTreeMap::new();
        for (key, node) in &lock.nodes {
            let mut edges = BTreeMap::new();
            for (input, edge) in &node.inputs {
                let target = lock.resolve_edge(edge, 0, &mut BTreeSet::new())?;
                edges.insert(input.clone(), target);
            }
            resolved.insert(key.clone(), edges);
        }
        lock.resolved = resolved;
        // Reject cyclic graphs up front so every later traversal terminates.
        lock.compute_resolution_order()?;
        Ok(lock)
    }

    /// Schema version of the parsed document.
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Key of the root node (the flake that owns the lock).
    pub const fn root_key(&self) -> &NodeKey {
        &self.root
    }

    /// The root node (always present: `from_parts` rejects locks without it).
    pub fn root(&self) -> Option<&LockNode> {
        self.nodes.get(&self.root)
    }

    /// All nodes, ordered by key.
    pub const fn nodes(&self) -> &BTreeMap<NodeKey, LockNode> {
        &self.nodes
    }

    /// Looks up one node by key.
    pub fn node(&self, key: &str) -> Option<&LockNode> {
        self.nodes.get(key)
    }

    /// Resolved inputs of `node_key`, as input name → node key strings.
    pub fn resolve_node_inputs(&self, node_key: &str) -> Result<BTreeMap<String, String>, FlakeLockError> {
        let typed = self.resolved_inputs(node_key)?;
        Ok(typed.iter().map(|(name, key)| (name.to_string(), key.to_string())).collect())
    }

    /// Resolved inputs of `node_key`, with every `follows` collapsed to the
    /// node it ultimately designates.
    pub fn resolved_inputs(&self, node_key: &str) -> Result<&BTreeMap<InputName, NodeKey>, FlakeLockError> {
        self.resolved.get(node_key).ok_or_else(|| FlakeLockError::UnknownNode {
            node: node_key.to_owned(),
        })
    }

    /// Resolves an input path walked from the root (the same addressing used
    /// by `follows`). An empty path designates the root node.
    pub fn resolve_input_path(&self, path: &[InputName]) -> Result<&NodeKey, FlakeLockError> {
        let mut current = &self.root;
        for name in path {
            current =
                self.resolved_inputs(current.as_str())?.get(name).ok_or_else(|| FlakeLockError::MissingInput {
                    node: current.to_string(),
                    input: name.to_string(),
                    follows: path.iter().map(ToString::to_string).collect(),
                })?;
        }
        Ok(current)
    }

    /// Deterministic topological order of every node reachable from the root:
    /// each node appears after all of its (resolved) inputs, and the root is
    /// last. Ties are broken by input name, so the order is stable.
    pub fn resolution_order(&self) -> Vec<&NodeKey> {
        // `from_parts` already proved the graph acyclic, so this cannot fail;
        // fall back to an empty order rather than panicking.
        self.compute_resolution_order().unwrap_or_default()
    }

    fn resolve_edge(
        &self,
        edge: &InputEdge,
        depth: usize,
        visiting: &mut BTreeSet<Vec<InputName>>,
    ) -> Result<NodeKey, FlakeLockError> {
        match edge {
            InputEdge::Node(target) => Ok(target.clone()),
            InputEdge::Follows(path) => self.resolve_follows(path, depth + 1, visiting),
        }
    }

    fn resolve_follows(
        &self,
        path: &[InputName],
        depth: usize,
        visiting: &mut BTreeSet<Vec<InputName>>,
    ) -> Result<NodeKey, FlakeLockError> {
        let rendered = || path.iter().map(ToString::to_string).collect::<Vec<_>>();
        if depth > MAX_FOLLOWS_DEPTH {
            return Err(FlakeLockError::FollowsTooDeep {
                follows: rendered(),
                limit: MAX_FOLLOWS_DEPTH,
            });
        }
        if !visiting.insert(path.to_vec()) {
            return Err(FlakeLockError::FollowsCycle { follows: rendered() });
        }
        let mut current = self.root.clone();
        for name in path {
            let node = self.nodes.get(&current).ok_or_else(|| FlakeLockError::UnknownNode {
                node: current.to_string(),
            })?;
            let edge = node.inputs.get(name).ok_or_else(|| FlakeLockError::MissingInput {
                node: current.to_string(),
                input: name.to_string(),
                follows: rendered(),
            })?;
            current = self.resolve_edge(edge, depth, visiting)?;
        }
        visiting.remove(path);
        Ok(current)
    }

    /// Iterative post-order DFS from the root. Edges that resolve back to the
    /// root (`follows = ""`) are skipped: the root is the consumer and is
    /// always last.
    fn compute_resolution_order(&self) -> Result<Vec<&NodeKey>, FlakeLockError> {
        enum Visit<'a> {
            Enter(&'a NodeKey),
            Exit(&'a NodeKey),
        }
        let mut order = Vec::new();
        let mut done: BTreeSet<&NodeKey> = BTreeSet::new();
        let mut on_path: BTreeSet<&NodeKey> = BTreeSet::new();
        let mut stack = vec![Visit::Enter(&self.root)];
        while let Some(visit) = stack.pop() {
            match visit {
                Visit::Enter(key) => {
                    if done.contains(key) {
                        continue;
                    }
                    if !on_path.insert(key) {
                        return Err(FlakeLockError::GraphCycle { node: key.to_string() });
                    }
                    stack.push(Visit::Exit(key));
                    let edges =
                        self.resolved.get(key).ok_or_else(|| FlakeLockError::UnknownNode { node: key.to_string() })?;
                    // Push in reverse so the smallest input name is visited first.
                    for target in edges.values().rev() {
                        if *target == self.root || done.contains(target) {
                            continue;
                        }
                        if on_path.contains(target) {
                            return Err(FlakeLockError::GraphCycle {
                                node: target.to_string(),
                            });
                        }
                        stack.push(Visit::Enter(target));
                    }
                }
                Visit::Exit(key) => {
                    on_path.remove(key);
                    if done.insert(key) {
                        order.push(key);
                    }
                }
            }
        }
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITHUB_HASH: &str = "sha256-N84OgNfnhs3ttOfL9/MPkRBjZO/Nlm4ysrbL7eKmIp8=";
    const REV_A: &str = "52384ab5581a4487b62c549eef95cf7ba7e8bad5";
    const REV_B: &str = "bc2eb6f941369fa3c695e30598b5758b11e4f0de";

    fn github_locked(repo: &str, rev: &str) -> String {
        format!(
            r#"{{"lastModified": 1700000000, "narHash": "{GITHUB_HASH}", "owner": "o", "repo": "{repo}", "rev": "{rev}", "type": "github"}}"#
        )
    }

    fn lock_with(nodes: &str) -> String {
        format!(r#"{{"nodes": {{{nodes}}}, "root": "root", "version": 7}}"#)
    }

    #[test]
    fn parses_github_node_with_typed_fields() {
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"nixpkgs": "nixpkgs"}}}},
               "nixpkgs": {{"locked": {}, "original": {{"owner": "o", "repo": "nixpkgs", "type": "github", "ref": "main"}}}}"#,
            github_locked("nixpkgs", REV_A)
        ));
        let lock = FlakeLock::parse(&text).expect("lock parses");
        assert_eq!(lock.version(), 7);
        let node = lock.node("nixpkgs").expect("node exists");
        assert!(node.flake);
        let locked = node.locked.as_ref().expect("locked");
        assert_eq!(locked.kind(), SourceKind::GitHub);
        assert_eq!(locked.last_modified, Some(1_700_000_000));
        assert_eq!(locked.nar_hash.expect("hash").to_sri(), GITHUB_HASH);
        assert_eq!(locked.rev().map(GitRev::as_str), Some(REV_A));
        let SourceSpec::GitHub(forge) = &locked.spec else {
            panic!("expected github spec")
        };
        assert_eq!(forge.owner.as_str(), "o");
        assert_eq!(forge.repo.as_str(), "nixpkgs");
        let original = node.original.as_ref().expect("original");
        assert_eq!(original.kind.as_str(), "github");
        assert_eq!(original.attrs.get("ref"), Some(&AttrValue::Str("main".to_owned())));
        assert_eq!(
            lock.resolve_node_inputs("root").expect("resolves"),
            BTreeMap::from([("nixpkgs".to_owned(), "nixpkgs".to_owned())])
        );
    }

    #[test]
    fn parses_tarball_path_git_gitlab_sourcehut_file_indirect_and_other() {
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"a": "tb", "b": "p", "c": "g", "d": "gl", "e": "sh", "f": "fi", "g": "ind", "h": "hg"}}}},
               "tb": {{"flake": false, "locked": {{"type": "tarball", "url": "https://example.org/x.tar.gz", "narHash": "{GITHUB_HASH}", "rev": "{REV_A}"}}}},
               "p": {{"locked": {{"type": "path", "path": "./sub", "narHash": "{GITHUB_HASH}", "lastModified": 5}}}},
               "g": {{"locked": {{"type": "git", "url": "https://example.org/r.git", "rev": "{REV_B}", "ref": "refs/heads/main", "revCount": 12, "submodules": true, "narHash": "{GITHUB_HASH}"}}}},
               "gl": {{"locked": {{"type": "gitlab", "owner": "group%2Fsub", "repo": "r", "rev": "{REV_A}", "host": "gitlab.example.org", "narHash": "{GITHUB_HASH}"}}}},
               "sh": {{"locked": {{"type": "sourcehut", "owner": "~user", "repo": "r", "rev": "{REV_A}", "narHash": "{GITHUB_HASH}"}}}},
               "fi": {{"flake": false, "locked": {{"type": "file", "url": "https://example.org/f.txt", "narHash": "{GITHUB_HASH}"}}}},
               "ind": {{"locked": {{"type": "indirect", "id": "nixpkgs"}}}},
               "hg": {{"locked": {{"type": "mercurial", "url": "https://hg.example.org/r", "narHash": "{GITHUB_HASH}"}}}}"#
        ));
        let lock = FlakeLock::parse(&text).expect("lock parses");
        let kind = |key: &str| lock.node(key).and_then(|n| n.locked.as_ref()).map(LockedSource::kind);
        assert_eq!(kind("tb"), Some(SourceKind::Tarball));
        assert_eq!(kind("p"), Some(SourceKind::Path));
        assert_eq!(kind("g"), Some(SourceKind::Git));
        assert_eq!(kind("gl"), Some(SourceKind::GitLab));
        assert_eq!(kind("sh"), Some(SourceKind::SourceHut));
        assert_eq!(kind("fi"), Some(SourceKind::File));
        assert_eq!(kind("ind"), Some(SourceKind::Indirect));
        assert_eq!(kind("hg"), Some(SourceKind::Other));
        assert!(!lock.node("tb").expect("tb").flake);
        let Some(SourceSpec::Git(git)) = lock.node("g").and_then(|n| n.locked.as_ref()).map(|l| l.spec.clone()) else {
            panic!("expected git spec")
        };
        assert_eq!(git.rev_count, Some(12));
        assert!(git.submodules);
        assert!(!git.shallow);
        assert_eq!(git.git_ref.as_ref().map(GitRef::as_str), Some("refs/heads/main"));
        let Some(SourceSpec::Path(path)) = lock.node("p").and_then(|n| n.locked.as_ref()).map(|l| l.spec.clone())
        else {
            panic!("expected path spec")
        };
        assert_eq!(path.path.as_str(), "./sub");
    }

    #[test]
    fn resolves_follows_chains_recursively() {
        // root.nixpkgs -> nixpkgs; flake-parts.nixpkgs-lib follows root nixpkgs;
        // root.lib follows flake-parts/nixpkgs-lib (a follows of a follows).
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"nixpkgs": "nixpkgs", "flake-parts": "flake-parts", "lib": ["flake-parts", "nixpkgs-lib"]}}}},
               "flake-parts": {{"inputs": {{"nixpkgs-lib": ["nixpkgs"]}}, "locked": {}}},
               "nixpkgs": {{"locked": {}}}"#,
            github_locked("flake-parts", REV_A),
            github_locked("nixpkgs", REV_B)
        ));
        let lock = FlakeLock::parse(&text).expect("lock parses");
        let root_inputs = lock.resolve_node_inputs("root").expect("root resolves");
        assert_eq!(root_inputs.get("lib").map(String::as_str), Some("nixpkgs"));
        let fp_inputs = lock.resolve_node_inputs("flake-parts").expect("flake-parts resolves");
        assert_eq!(fp_inputs.get("nixpkgs-lib").map(String::as_str), Some("nixpkgs"));
        let path = [
            InputName::new("flake-parts").expect("name"),
            InputName::new("nixpkgs-lib").expect("name"),
        ];
        assert_eq!(lock.resolve_input_path(&path).map(NodeKey::as_str), Ok("nixpkgs"));
        let order: Vec<&str> = lock.resolution_order().into_iter().map(NodeKey::as_str).collect();
        assert_eq!(order, vec!["nixpkgs", "flake-parts", "root"]);
    }

    #[test]
    fn empty_follows_path_designates_root_and_is_skipped_in_order() {
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"dep": "dep"}}}},
               "dep": {{"inputs": {{"self-ref": []}}, "locked": {}}}"#,
            github_locked("dep", REV_A)
        ));
        let lock = FlakeLock::parse(&text).expect("lock parses");
        let inputs = lock.resolve_node_inputs("dep").expect("dep resolves");
        assert_eq!(inputs.get("self-ref").map(String::as_str), Some("root"));
        let order: Vec<&str> = lock.resolution_order().into_iter().map(NodeKey::as_str).collect();
        assert_eq!(order, vec!["dep", "root"]);
    }

    #[test]
    fn rejects_follows_cycles() {
        let text = lock_with(r#""root": {"inputs": {"a": ["b"], "b": ["a"]}}"#);
        let error = FlakeLock::parse(&text).expect_err("cycle must be rejected");
        assert!(matches!(error, FlakeLockError::FollowsCycle { .. }), "{error}");
    }

    #[test]
    fn rejects_self_follows() {
        let text = lock_with(r#""root": {"inputs": {"a": ["a"]}}"#);
        let error = FlakeLock::parse(&text).expect_err("self cycle must be rejected");
        assert!(matches!(error, FlakeLockError::FollowsCycle { .. }), "{error}");
    }

    #[test]
    fn rejects_follows_deeper_than_bound() {
        // i0 -> [i1] -> [i2] -> ... -> [i40] -> "leaf": every link is distinct,
        // so only the depth bound can stop it.
        let links = 40;
        let mut inputs: Vec<String> = (0..links).map(|i| format!(r#""i{i}": ["i{}"]"#, i + 1)).collect();
        inputs.push(format!(r#""i{links}": "leaf""#));
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{{}}}}}, "leaf": {{"locked": {}}}"#,
            inputs.join(", "),
            github_locked("leaf", REV_A)
        ));
        let error = FlakeLock::parse(&text).expect_err("deep follows must be rejected");
        assert!(
            matches!(error, FlakeLockError::FollowsTooDeep {
                limit: MAX_FOLLOWS_DEPTH,
                ..
            }),
            "{error}"
        );
    }

    #[test]
    fn accepts_follows_chain_within_bound() {
        let links = 8;
        let mut inputs: Vec<String> = (0..links).map(|i| format!(r#""i{i}": ["i{}"]"#, i + 1)).collect();
        inputs.push(format!(r#""i{links}": "leaf""#));
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{{}}}}}, "leaf": {{"locked": {}}}"#,
            inputs.join(", "),
            github_locked("leaf", REV_A)
        ));
        let lock = FlakeLock::parse(&text).expect("bounded chain parses");
        assert_eq!(lock.resolve_node_inputs("root").expect("resolves").get("i0").map(String::as_str), Some("leaf"));
    }

    #[test]
    fn rejects_missing_follows_target_and_dangling_edges() {
        let missing = lock_with(r#""root": {"inputs": {"a": ["nope", "x"]}}"#);
        assert!(matches!(FlakeLock::parse(&missing), Err(FlakeLockError::MissingInput { .. })));
        let dangling = lock_with(r#""root": {"inputs": {"a": "ghost"}}"#);
        assert!(matches!(FlakeLock::parse(&dangling), Err(FlakeLockError::DanglingInput { .. })));
    }

    #[test]
    fn rejects_direct_graph_cycles() {
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"a": "a"}}}},
               "a": {{"inputs": {{"b": "b"}}, "locked": {}}},
               "b": {{"inputs": {{"a": "a"}}, "locked": {}}}"#,
            github_locked("a", REV_A),
            github_locked("b", REV_B)
        ));
        assert!(matches!(FlakeLock::parse(&text), Err(FlakeLockError::GraphCycle { .. })));
    }

    #[test]
    fn rejects_bad_versions_hashes_revs_and_segments() {
        let v4 = r#"{"nodes": {"root": {}}, "root": "root", "version": 4}"#;
        assert_eq!(FlakeLock::parse(v4), Err(FlakeLockError::UnsupportedVersion { version: 4 }));
        let bad_hash = lock_with(
            r#""root": {"inputs": {"a": "a"}}, "a": {"locked": {"type": "path", "path": "/x", "narHash": "sha256-nope"}}"#,
        );
        assert!(matches!(FlakeLock::parse(&bad_hash), Err(FlakeLockError::InvalidValue { what: "narHash", .. })));
        let bad_rev = lock_with(
            r#""root": {"inputs": {"a": "a"}}, "a": {"locked": {"type": "github", "owner": "o", "repo": "r", "rev": "HEAD"}}"#,
        );
        assert!(matches!(
            FlakeLock::parse(&bad_rev),
            Err(FlakeLockError::InvalidValue {
                what: "git revision",
                ..
            })
        ));
        let bad_owner = lock_with(&format!(
            r#""root": {{"inputs": {{"a": "a"}}}}, "a": {{"locked": {{"type": "github", "owner": "../evil", "repo": "r", "rev": "{REV_A}"}}}}"#
        ));
        assert!(matches!(
            FlakeLock::parse(&bad_owner),
            Err(FlakeLockError::InvalidValue {
                what: "repository segment",
                ..
            })
        ));
        let missing_locked = lock_with(r#""root": {"inputs": {"a": "a"}}, "a": {}"#);
        assert!(matches!(FlakeLock::parse(&missing_locked), Err(FlakeLockError::MissingLocked { .. })));
        let wrong_type = lock_with(
            r#""root": {"inputs": {"a": "a"}}, "a": {"locked": {"type": "path", "path": "/x", "lastModified": "soon"}}"#,
        );
        assert!(matches!(FlakeLock::parse(&wrong_type), Err(FlakeLockError::WrongFieldType { .. })));
    }

    #[test]
    fn nar_hash_spellings_agree() {
        let sri = NarHash::parse(GITHUB_HASH).expect("sri parses");
        let nix32 = NarHash::parse(&format!("sha256:{}", nixbase32::encode(sri.digest()))).expect("nix32 parses");
        assert_eq!(sri, nix32);
        assert_eq!(sri.to_sri(), GITHUB_HASH);
        let dir = sri.to_dir_name();
        assert!(dir.starts_with("sha256-"));
        assert!(!dir.contains(['/', '+', '=']));
        assert!(NarHash::parse("sha512-AAAA").is_err());
    }

    #[test]
    fn resolution_order_is_deterministic_across_shared_dependencies() {
        let text = lock_with(&format!(
            r#""root": {{"inputs": {{"z": "z", "a": "a"}}}},
               "a": {{"inputs": {{"shared": "shared"}}, "locked": {}}},
               "z": {{"inputs": {{"shared": "shared"}}, "locked": {}}},
               "shared": {{"locked": {}}}"#,
            github_locked("a", REV_A),
            github_locked("z", REV_A),
            github_locked("shared", REV_B)
        ));
        let lock = FlakeLock::parse(&text).expect("lock parses");
        let order: Vec<&str> = lock.resolution_order().into_iter().map(NodeKey::as_str).collect();
        assert_eq!(order, vec!["shared", "a", "z", "root"]);
        assert!(lock.resolve_node_inputs("missing").is_err());
    }

    #[test]
    fn adversarial_cyclic_and_overdeep_follows_chains() {
        // 1. Three-node follows cycle at root: a -> [b] -> [c] -> [a].
        let three_cycle = lock_with(r#""root": {"inputs": {"a": ["b"], "b": ["c"], "c": ["a"]}}"#);
        assert!(matches!(FlakeLock::parse(&three_cycle), Err(FlakeLockError::FollowsCycle { .. })));

        // 2. Nested cross-node follows cycle: node_a.x -> [b, y], node_b.y -> [a, x].
        let nested_cycle = lock_with(&format!(
            r#""root": {{"inputs": {{"a": "node_a", "b": "node_b"}}}},
               "node_a": {{"inputs": {{"x": ["b", "y"]}}, "locked": {}}},
               "node_b": {{"inputs": {{"y": ["a", "x"]}}, "locked": {}}}"#,
            github_locked("a", REV_A),
            github_locked("b", REV_B)
        ));
        assert!(matches!(FlakeLock::parse(&nested_cycle), Err(FlakeLockError::FollowsCycle { .. })));

        // 3. Asymmetric multi-hop follows cycle: root.a -> [b], root.b -> [a, sub].
        let asym_cycle = lock_with(r#""root": {"inputs": {"a": ["b"], "b": ["a", "sub"]}}"#);
        assert!(matches!(FlakeLock::parse(&asym_cycle), Err(FlakeLockError::FollowsCycle { .. })));

        // 4. Follows-induced graph cycle: node_a.dep -> [b], node_b.dep -> [a].
        let graph_cycle = lock_with(&format!(
            r#""root": {{"inputs": {{"a": "node_a", "b": "node_b"}}}},
               "node_a": {{"inputs": {{"dep": ["b"]}}, "locked": {}}},
               "node_b": {{"inputs": {{"dep": ["a"]}}, "locked": {}}}"#,
            github_locked("a", REV_A),
            github_locked("b", REV_B)
        ));
        assert!(matches!(FlakeLock::parse(&graph_cycle), Err(FlakeLockError::GraphCycle { .. })));

        // 5. Exact MAX_FOLLOWS_DEPTH boundary: depth == MAX_FOLLOWS_DEPTH succeeds; depth ==
        //    MAX_FOLLOWS_DEPTH + 1 and depth == 96 fail closed.
        let build_chain = |links: usize| {
            let mut inputs: Vec<String> = (0..links).map(|i| format!(r#""i{i}": ["i{}"]"#, i + 1)).collect();
            inputs.push(format!(r#""i{links}": "leaf""#));
            lock_with(&format!(
                r#""root": {{"inputs": {{{}}}}}, "leaf": {{"locked": {}}}"#,
                inputs.join(", "),
                github_locked("leaf", REV_A)
            ))
        };
        let exact = FlakeLock::parse(&build_chain(MAX_FOLLOWS_DEPTH)).expect("depth == MAX_FOLLOWS_DEPTH allowed");
        assert_eq!(exact.resolve_node_inputs("root").expect("resolve").get("i0").map(String::as_str), Some("leaf"));

        for too_deep in [MAX_FOLLOWS_DEPTH + 1, 96] {
            let err = FlakeLock::parse(&build_chain(too_deep)).expect_err("over-deep follows must fail");
            assert!(
                matches!(err, FlakeLockError::FollowsTooDeep {
                    limit: MAX_FOLLOWS_DEPTH,
                    ..
                }),
                "depth={too_deep}: {err}"
            );
        }
    }

    #[test]
    fn adversarial_lock_versions_and_missing_root() {
        // Supported schema versions 5..=7 parse cleanly.
        for supported in MIN_LOCK_VERSION..=MAX_LOCK_VERSION {
            let doc = format!(r#"{{"nodes": {{"root": {{}}}}, "root": "root", "version": {supported}}}"#);
            let lock = FlakeLock::parse(&doc).expect("supported version parses");
            assert_eq!(lock.version(), supported);
        }

        // Unsupported numeric schema versions (below 5 and above 7) fail closed.
        for unsupported in [0u64, 1, 2, 3, 4, 8, 9, 99, u64::MAX] {
            let doc = format!(r#"{{"nodes": {{"root": {{}}}}, "root": "root", "version": {unsupported}}}"#);
            assert_eq!(FlakeLock::parse(&doc), Err(FlakeLockError::UnsupportedVersion { version: unsupported }));
            let mut nodes = BTreeMap::new();
            let root = NodeKey::new("root").expect("root key");
            nodes.insert(root.clone(), LockNode {
                inputs: BTreeMap::new(),
                locked: None,
                original: None,
                flake: true,
                parent: None,
            });
            assert_eq!(
                FlakeLock::from_parts(unsupported, root, nodes),
                Err(FlakeLockError::UnsupportedVersion { version: unsupported })
            );
        }

        // Non-u64 version fields fail closed with JSON error.
        for bad_version in ["-1", "7.5", r#""7""#, "null", "true", "[]", "{}"] {
            let doc = format!(r#"{{"nodes": {{"root": {{}}}}, "root": "root", "version": {bad_version}}}"#);
            assert!(matches!(FlakeLock::parse(&doc), Err(FlakeLockError::Json { .. })), "{bad_version}");
        }

        // Missing or invalid `root` node fails closed.
        let empty_nodes = r#"{"nodes": {}, "root": "root", "version": 7}"#;
        assert_eq!(
            FlakeLock::parse(empty_nodes),
            Err(FlakeLockError::UnknownNode {
                node: "root".to_owned()
            })
        );

        let wrong_root_name = format!(
            r#"{{"nodes": {{"other": {{"locked": {}}}}}, "root": "missing_root", "version": 7}}"#,
            github_locked("other", REV_A)
        );
        assert_eq!(
            FlakeLock::parse(&wrong_root_name),
            Err(FlakeLockError::UnknownNode {
                node: "missing_root".to_owned()
            })
        );

        for bad_root_doc in [
            r#"{"nodes": {"root": {}}, "version": 7}"#,
            r#"{"nodes": {"root": {}}, "root": "", "version": 7}"#,
            r#"{"nodes": {"root": {}}, "root": "root\u0000x", "version": 7}"#,
            r#"{"nodes": {"root": {}}, "root": null, "version": 7}"#,
            r#"{"nodes": {"root": {}}, "root": 123, "version": 7}"#,
            r#"{"nodes": {"root": {}}, "root": ["root"], "version": 7}"#,
        ] {
            assert!(FlakeLock::parse(bad_root_doc).is_err(), "{bad_root_doc}");
        }
    }

    #[test]
    fn adversarial_malformed_nar_hashes() {
        let oversized = format!("sha256-{}", "A".repeat(512));
        let hex_63 = format!("sha256:{}", "a".repeat(63));
        let hex_65 = format!("sha256:{}", "a".repeat(65));
        let hex_bad = format!("sha256:{}", "g".repeat(64));
        // Valid 64-byte sha512 and 20-byte sha1 SRI hashes (wrong algorithm).
        let sha512_sri = NixHash::Sha512(Box::new([0x42u8; 64])).to_sri_string();
        let sha1_sri = NixHash::Sha1([0x11u8; 20]).to_sri_string();
        let md5_sri = NixHash::Md5([0x22u8; 16]).to_sri_string();
        let truncated_sri = &GITHUB_HASH[..GITHUB_HASH.len() - 2];
        let trailing_junk = format!("{GITHUB_HASH}EXTRA");
        let trailing_pad = format!("{GITHUB_HASH}=");
        let trailing_nl = format!("{GITHUB_HASH}\n");
        let trailing_nul = format!("{GITHUB_HASH}\0");

        let bad_hashes = [
            "",
            "sha256",
            "sha256-",
            "sha256:",
            "sha256-!!!!not-base64!!!!",
            "sha256-AAAA",
            "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
            truncated_sri,
            &trailing_junk,
            &trailing_pad,
            &sha512_sri,
            &sha1_sri,
            &md5_sri,
            "blake3-N84OgNfnhs3ttOfL9/MPkRBjZO/Nlm4ysrbL7eKmIp8=",
            "N84OgNfnhs3ttOfL9/MPkRBjZO/Nlm4ysrbL7eKmIp8=",
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "sha256:deadbeef",
            &hex_63,
            &hex_65,
            &hex_bad,
            &trailing_nl,
            &trailing_nul,
            &oversized,
        ];

        for bad in bad_hashes {
            assert!(NarHash::parse(bad).is_err(), "NarHash::parse must reject {bad:?}");
            let escaped = serde_json::to_string(bad).expect("json string");
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"locked": {{"type": "path", "path": "./x", "narHash": {escaped}}}}}"#
            ));
            assert!(
                matches!(FlakeLock::parse(&doc), Err(FlakeLockError::InvalidValue { what: "narHash", .. })),
                "FlakeLock::parse must reject narHash {bad:?}"
            );
        }

        // Non-string JSON types for `narHash` must fail closed with WrongFieldType.
        for bad_json in ["123", "true", "[]", "{}"] {
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"locked": {{"type": "path", "path": "./x", "narHash": {bad_json}}}}}"#
            ));
            assert!(matches!(FlakeLock::parse(&doc), Err(FlakeLockError::WrongFieldType { .. })), "{bad_json}");
        }
    }

    #[test]
    fn adversarial_non_string_follows_and_bad_dirs() {
        // Non-string follows arrays and non-string/non-array input edges.
        for bad_edge in [
            "[123]",
            "[true]",
            "[null]",
            "[{}]",
            r#"[["nested"]]"#,
            r#"["ok", 42]"#,
            r#"["ok", null]"#,
            "42",
            "true",
            "null",
            "{}",
            r#"[""]"#,
            r#"["bad/slash"]"#,
            r#"["has space"]"#,
            r#"["nul\u0000byte"]"#,
        ] {
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"ok": "dep", "bad": {bad_edge}}}}},
                   "dep": {{"locked": {}}}"#,
                github_locked("dep", REV_A)
            ));
            assert!(FlakeLock::parse(&doc).is_err(), "bad input edge {bad_edge} must fail");
        }

        // Non-string `parent` arrays fail closed.
        for bad_parent in [
            "[123]",
            "[null]",
            r#""root""#,
            "42",
            r#"["bad/slash"]"#,
            r#"["\u0000"]"#,
        ] {
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"parent": {bad_parent}, "locked": {{"type": "path", "path": "./a"}}}}"#
            ));
            assert!(FlakeLock::parse(&doc).is_err(), "bad parent {bad_parent} must fail");
        }

        // NUL, control chars, `..`, absolute, empty, and oversized `dir` fields fail closed.
        let oversized_dir = "a".repeat(MAX_LOCATOR_LEN + 1);
        for bad_dir in [
            "",
            "sub\0dir",
            "\0",
            "sub\ndir",
            "sub\tdir",
            "..",
            "../escape",
            "packages/../../escape",
            "a/../b",
            "a/..",
            "/etc",
            "/",
            "/sub/dir",
            "\\abs",
            &oversized_dir,
        ] {
            let escaped = serde_json::to_string(bad_dir).expect("json string");
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"locked": {{"type": "path", "path": "./mono", "dir": {escaped}}}}}"#
            ));
            assert!(
                matches!(FlakeLock::parse(&doc), Err(FlakeLockError::InvalidValue { .. })),
                "bad dir {bad_dir:?} must fail closed"
            );
        }

        // Non-string `dir` fields fail closed with WrongFieldType.
        for bad_dir_json in ["123", "true", "[]", "{}"] {
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"locked": {{"type": "path", "path": "./mono", "dir": {bad_dir_json}}}}}"#
            ));
            assert!(matches!(FlakeLock::parse(&doc), Err(FlakeLockError::WrongFieldType { .. })), "{bad_dir_json}");
        }

        // Valid relative `dir` parses cleanly.
        for good_dir in ["packages/sub", "./packages/sub", "sub"] {
            let doc = lock_with(&format!(
                r#""root": {{"inputs": {{"a": "a"}}}},
                   "a": {{"locked": {{"type": "path", "path": "./mono", "dir": "{good_dir}"}}}}"#
            ));
            let lock = FlakeLock::parse(&doc).expect("valid relative dir parses");
            assert_eq!(
                lock.node("a").and_then(|n| n.locked.as_ref()).and_then(|l| l.dir.as_ref()).map(LockPath::as_str),
                Some(good_dir)
            );
        }
    }

    /// Deterministic SplitMix64 generator for reproducible fuzz corpora.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn range(&mut self, upper: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(upper.max(1)).unwrap_or(1)).unwrap_or(0)
        }
    }

    #[test]
    fn adversarial_mutated_json_lockfiles_fail_closed_without_panic() {
        let base_doc = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "nixpkgs": "nixpkgs", "sub": "sub", "alias": ["sub", "helper"] }} }},
    "nixpkgs": {{
      "locked": {{
        "lastModified": 1700000000,
        "narHash": "{GITHUB_HASH}",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "{REV_A}",
        "type": "github"
      }},
      "original": {{ "owner": "NixOS", "repo": "nixpkgs", "type": "github" }}
    }},
    "sub": {{
      "inputs": {{ "helper": "helper", "nixpkgs": ["nixpkgs"] }},
      "locked": {{
        "type": "git",
        "url": "https://example.org/repo.git",
        "rev": "{REV_B}",
        "ref": "refs/heads/main",
        "dir": "packages/sub",
        "narHash": "{GITHUB_HASH}"
      }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["sub"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{GITHUB_HASH}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        );
        let base_value: Value = serde_json::from_str(&base_doc).expect("valid base json");
        FlakeLock::parse(&base_doc).expect("base lockfile parses");

        let mut rng = SplitMix64(0x5eed_f1a8_10c4_2026);
        let bad_scalars = [
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::from(-1i64),
            Value::from(0u64),
            Value::from(8u64),
            Value::from(u64::MAX),
            Value::from(""),
            Value::from("..\x00/etc"),
            Value::from("/etc/passwd"),
            Value::from("../escape"),
            Value::from("sha256-bad"),
            Value::from("sha512-AAAA"),
            Value::from("not a url"),
            Value::from("X".repeat(MAX_LOCATOR_LEN + 8)),
            Value::Array(vec![Value::from(1), Value::from("x")]),
            Value::Array(vec![Value::Bool(false)]),
            Value::Object(serde_json::Map::new()),
        ];

        // Part 1: 240 deterministic guaranteed-invalid JSON mutations across schema,
        // types, graph invariants, and JSON syntax — every single one must return Err.
        let mut guaranteed_invalid_count = 0usize;

        // 1a. Truncations at 40 deterministic byte boundaries.
        let base_bytes = base_doc.as_bytes();
        for step in 0..40 {
            let cut = (step * base_bytes.len()) / 40;
            if let Ok(prefix) = std::str::from_utf8(&base_bytes[..cut]) {
                assert!(FlakeLock::parse(prefix).is_err(), "truncated lock at {cut} must fail");
                guaranteed_invalid_count += 1;
            }
        }

        // 1b. 160 deterministic structural invalidations on the parsed JSON AST.
        for case in 0..160 {
            let mut mutated = base_value.clone();
            match case % 16 {
                0 => {
                    mutated["version"] = Value::from(8u64 + u64::try_from(case).unwrap_or(0));
                }
                1 => {
                    mutated["version"] = Value::from(u64::try_from(case % 5).unwrap_or(0));
                }
                2 => {
                    mutated["root"] = Value::from(format!("missing_{case}"));
                }
                3 => {
                    if let Some(obj) = mutated["nodes"].as_object_mut() {
                        obj.remove("root");
                    }
                }
                4 => {
                    mutated["nodes"]["nixpkgs"]["locked"]["narHash"] = Value::from(format!("sha256-corrupt-{case}"));
                }
                5 => {
                    mutated["nodes"]["nixpkgs"]["locked"]["rev"] = Value::from(format!("BADREV{case}"));
                }
                6 => {
                    mutated["nodes"]["sub"]["locked"]["dir"] = match case % 3 {
                        0 => Value::from(format!("../escape_{case}")),
                        1 => Value::from(format!("/abs_{case}")),
                        _ => Value::from(format!("sub\0_{case}")),
                    };
                }
                7 => {
                    mutated["nodes"]["sub"]["locked"]["url"] = Value::from(format!("no-scheme-{case}"));
                }
                8 => {
                    mutated["nodes"]["root"]["inputs"]["alias"] =
                        Value::Array(vec![Value::from("sub"), bad_scalars[case % bad_scalars.len()].clone()]);
                    if mutated["nodes"]["root"]["inputs"]["alias"][1].is_string() {
                        mutated["nodes"]["root"]["inputs"]["alias"] = Value::Array(vec![Value::from(case)]);
                    }
                }
                9 => {
                    mutated["nodes"]["root"]["inputs"]["nixpkgs"] = Value::from(format!("dangling_{case}"));
                }
                10 => {
                    mutated["nodes"]["root"]["inputs"]["cycle_a"] = Value::Array(vec![Value::from("cycle_b")]);
                    mutated["nodes"]["root"]["inputs"]["cycle_b"] = Value::Array(vec![Value::from("cycle_a")]);
                }
                11 => {
                    mutated["nodes"]["nixpkgs"]["locked"] = Value::Null;
                }
                12 => {
                    mutated["nodes"]["nixpkgs"]["locked"]["owner"] = Value::from(format!("../evil_{case}"));
                }
                13 => {
                    mutated["nodes"]["sub"]["locked"]["lastModified"] = Value::from(format!("not-a-u64-{case}"));
                }
                14 => {
                    mutated["nodes"]["helper"]["parent"] = Value::Array(vec![Value::from(case)]);
                }
                _ => {
                    let depth = 140 + (case % 32);
                    let deeply_nested = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
                    assert!(FlakeLock::parse(&deeply_nested).is_err(), "deep JSON nesting {depth} must fail");
                    guaranteed_invalid_count += 1;
                    continue;
                }
            }
            let text = serde_json::to_string(&mutated).expect("serialize mutated");
            assert!(FlakeLock::parse(&text).is_err(), "invalid structural mutation #{case} must fail closed");
            guaranteed_invalid_count += 1;
        }

        // 1c. 40 deterministic syntax-corrupted JSON documents.
        for case in 0..40 {
            let mut bytes = base_bytes.to_vec();
            let pos = rng.range(bytes.len());
            match case % 4 {
                0 => {
                    // Unescaped NUL byte is always invalid JSON (RFC 8259).
                    bytes.insert(pos, 0x00);
                }
                1 => {
                    // Duplicate leading brace breaks JSON object grammar.
                    bytes.insert(0, b'{');
                }
                2 => {
                    // Trailing comma before final closing brace is invalid JSON.
                    if let Some(last_brace) = bytes.iter().rposition(|b| *b == b'}') {
                        bytes.insert(last_brace, b',');
                    }
                }
                _ => bytes.extend_from_slice(b" trailing_garbage"),
            }
            if let Ok(text) = std::str::from_utf8(&bytes) {
                assert!(FlakeLock::parse(text).is_err(), "syntax-corrupted lock #{case} must fail closed");
                guaranteed_invalid_count += 1;
            }
        }
        assert!(
            guaranteed_invalid_count >= 240,
            "expected >= 240 guaranteed-invalid mutations, got {guaranteed_invalid_count}"
        );

        // Part 2: 128 deterministic seeded raw byte/field fuzz mutations — must NEVER
        // panic, and any mutation that happens to remain schema-valid must satisfy all
        // FlakeLock invariants.
        let mut fuzz_errors = 0usize;
        for _ in 0..128 {
            let mut bytes = base_bytes.to_vec();
            let edits = 1 + rng.range(4);
            for _ in 0..edits {
                if bytes.is_empty() {
                    break;
                }
                let idx = rng.range(bytes.len());
                match rng.range(4) {
                    0 => bytes[idx] ^= u8::try_from(1 + rng.range(126)).unwrap_or(1),
                    1 => {
                        bytes.remove(idx);
                    }
                    2 => {
                        let byte = u8::try_from(rng.range(128)).unwrap_or(0);
                        bytes.insert(idx, byte);
                    }
                    _ => {
                        let end = (idx + 1 + rng.range(16)).min(bytes.len());
                        bytes.drain(idx..end);
                    }
                }
            }
            let text = String::from_utf8_lossy(&bytes);
            match FlakeLock::parse(&text) {
                Err(_) => fuzz_errors += 1,
                Ok(lock) => {
                    assert!((MIN_LOCK_VERSION..=MAX_LOCK_VERSION).contains(&lock.version()));
                    assert!(lock.root().is_some());
                    let order = lock.resolution_order();
                    assert_eq!(order.last().copied(), Some(lock.root_key()));
                    for (key, node) in lock.nodes() {
                        assert!(lock.resolved_inputs(key.as_str()).is_ok());
                        if let Some(dir) = node.locked.as_ref().and_then(|l| l.dir.as_ref()) {
                            assert!(!dir.as_str().starts_with('/'));
                            assert!(!dir.as_str().contains('\0'));
                        }
                    }
                }
            }
        }
        assert!(
            fuzz_errors >= 100,
            "expected vast majority of byte-mutated locks to fail closed, got {fuzz_errors}/128"
        );
    }
}
