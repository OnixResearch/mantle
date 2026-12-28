//! Content-addressed materialization of locked flake inputs.
//!
//! [`InputStore`] turns a [`LockedSource`] into a local directory whose NAR
//! SHA-256 equals the lock's `narHash`, without invoking any Nix binary:
//!
//! 1. **Verified cache hit** — `<cache_root>/<sha256-nixbase32>/` with a sibling
//!    `<sha256-nixbase32>.verified` marker is returned immediately (`O(1)`). The marker is a
//!    sibling, not a child, so the cached tree's NAR hash is exactly the source's NAR hash.
//! 2. **Local Nix store reuse** — the Nix-compatible fixed-output store path
//!    `/nix/store/<hash>-source` is derived from `narHash` alone; when it exists locally it is
//!    reused with zero network traffic.
//! 3. **Pure-Rust archive fetch** — `github`, `gitlab`, `sourcehut`, `tarball` (and flat `file`)
//!    inputs are streamed over HTTP(S) with `ureq` (bounded size and timeout), unpacked from
//!    `.tar.gz`/`.tar.zst`/`.tar.xz` (stripping a single top-level directory, as Nix's tarball
//!    fetcher does), NAR-hashed with `nix-archive`, verified fail-closed against `narHash`, and
//!    atomically renamed into the cache.
//! 4. **Pure-git fetch** — `git` inputs (and `builtins.fetchGit` via
//!    [`InputStore::fetch_git_tree`]) are fetched directly with `git` (never `nix`) into a staging
//!    directory (shallow-first with full-fetch fallback and optional recursive submodules),
//!    stripped of `.git` metadata, NAR-hashed, verified fail-closed against `narHash` when pinned,
//!    and atomically published into the cache.
//!
//! `path` inputs resolve against the flake root (or their `parent` input),
//! canonicalized and containment-checked, and are NAR-hashed in place.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nix_derivation::CAHash;
use nix_derivation::NixHash as DrvNixHash;
use nix_derivation::StorePath;
use serde::Deserialize;
use serde::Serialize;

use crate::flake_lock::FlakeLock;
use crate::flake_lock::FlakeLockError;
use crate::flake_lock::ForgeSpec;
use crate::flake_lock::GitRef;
use crate::flake_lock::GitRev;
use crate::flake_lock::LockNode;
use crate::flake_lock::LockedSource;
use crate::flake_lock::MAX_FOLLOWS_DEPTH;
use crate::flake_lock::NarHash;
use crate::flake_lock::NodeKey;
use crate::flake_lock::PathSpec;
use crate::flake_lock::SourceKind;
use crate::flake_lock::SourceSpec;
use crate::flake_lock::SourceUrl;

/// Default physical Nix store probed for zero-network reuse.
pub const NIX_STORE_DIR: &str = "/nix/store";
/// Store path name Nix gives every fetched flake input.
pub const SOURCE_NAME: &str = "source";
/// Suffix of the sibling marker that records a verified cache entry.
pub const VERIFIED_MARKER_SUFFIX: &str = ".verified";

const USER_AGENT: &str = "mantle-nix-eval/0.1";
const ARCHIVE_MAGIC_LEN: usize = 6;
const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_MAX_UNPACKED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_REDIRECTS: u32 = 10;

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Every way materializing an input can fail. All failures are fail-closed:
/// nothing is published into the cache unless its NAR hash was verified.
#[derive(Debug)]
pub enum InputStoreError {
    /// A filesystem operation failed.
    Io {
        context: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// An HTTP request failed or returned a non-success status.
    Http { url: String, message: String },
    /// A `git` subprocess fetch or checkout failed.
    Git { url: String, message: String },
    /// Unpacking a fetched archive failed.
    Unpack { origin: String, message: String },
    /// The archive expanded past [`HttpLimits::max_unpacked_bytes`].
    UnpackedTooLarge { origin: String, limit: u64 },
    /// The archive is not gzip-compressed tar.
    UnsupportedArchive { origin: String, format: &'static str },
    /// The input would need the network but the store is offline.
    NetworkDisabled { kind: SourceKind, url: String },
    /// A fetchable input has no `narHash` to verify against.
    MissingNarHash { kind: SourceKind },
    /// The materialized tree does not match the locked `narHash`.
    NarHashMismatch { expected: NarHash, actual: NarHash },
    /// No pure-Rust materializer exists for this input in its current state.
    Unsupported { kind: SourceKind, reason: &'static str },
    /// An `indirect` reference survived into the lock unresolved.
    UnlockedIndirect { id: String },
    /// A relative `path` input escapes its base directory.
    PathEscapesRoot { path: PathBuf, root: PathBuf },
    /// An absolute `path` input was rejected by policy.
    AbsolutePathRejected { path: String },
    /// A URL scheme is not fetchable by this store.
    UnsupportedUrl { url: String },
    /// A tree cannot be NAR-serialized (bad names, too deep, I/O failure).
    Nar { path: PathBuf, message: String },
    /// The Nix store path for a NAR hash could not be built.
    StorePath { nar_hash: NarHash, message: String },
    /// The root node is the consuming flake, not a fetchable input.
    RootNode { node: String },
    /// A `parent` chain nests deeper than [`MAX_FOLLOWS_DEPTH`].
    ParentChainTooDeep { node: String, limit: usize },
    /// The lock graph rejected a lookup.
    Lock(FlakeLockError),
}

impl fmt::Display for InputStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, path, source } => write!(f, "{context} {}: {source}", path.display()),
            Self::Http { url, message } => write!(f, "fetching {url}: {message}"),
            Self::Git { url, message } => write!(f, "git fetching {url}: {message}"),
            Self::Unpack { origin, message } => write!(f, "unpacking {origin}: {message}"),
            Self::UnpackedTooLarge { origin, limit } => write!(f, "{origin} unpacks past {limit} bytes"),
            Self::UnsupportedArchive { origin, format } => {
                write!(f, "{origin} is a {format} archive; only gzip, zstd, and xz tar archives are supported")
            }
            Self::NetworkDisabled { kind, url } => write!(f, "{kind} input {url} needs the network, which is disabled"),
            Self::MissingNarHash { kind } => write!(f, "{kind} input has no narHash to verify against"),
            Self::NarHashMismatch { expected, actual } => {
                write!(f, "NAR hash mismatch: lock expects {expected}, materialized tree is {actual}")
            }
            Self::Unsupported { kind, reason } => write!(f, "cannot materialize {kind} input: {reason}"),
            Self::UnlockedIndirect { id } => write!(f, "indirect input {id:?} is not locked"),
            Self::PathEscapesRoot { path, root } => {
                write!(f, "path input {} escapes {}", path.display(), root.display())
            }
            Self::AbsolutePathRejected { path } => write!(f, "absolute path input {path:?} rejected by policy"),
            Self::UnsupportedUrl { url } => write!(f, "unsupported URL scheme in {url}"),
            Self::Nar { path, message } => write!(f, "NAR-hashing {}: {message}", path.display()),
            Self::StorePath { nar_hash, message } => write!(f, "store path for {nar_hash}: {message}"),
            Self::RootNode { node } => write!(f, "node {node:?} is the lock root, not an input"),
            Self::ParentChainTooDeep { node, limit } => {
                write!(f, "parent chain of node {node:?} exceeds depth {limit}")
            }
            Self::Lock(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for InputStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Lock(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FlakeLockError> for InputStoreError {
    fn from(error: FlakeLockError) -> Self {
        Self::Lock(error)
    }
}

fn io_error(context: &'static str, path: &Path) -> impl FnOnce(io::Error) -> InputStoreError {
    move |source| InputStoreError::Io {
        context,
        path: path.to_path_buf(),
        source,
    }
}

// ---------------------------------------------------------------------------
// Configuration and results
// ---------------------------------------------------------------------------

/// Bounds applied to every network fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpLimits {
    /// Maximum compressed bytes read from one response body.
    pub max_download_bytes: u64,
    /// Maximum decompressed tar bytes read from one archive.
    pub max_unpacked_bytes: u64,
    /// Whole-request deadline.
    pub timeout: Duration,
    /// Connection establishment deadline.
    pub connect_timeout: Duration,
    /// Maximum redirects followed (forge archive URLs redirect once).
    pub max_redirects: u32,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            max_unpacked_bytes: DEFAULT_MAX_UNPACKED_BYTES,
            timeout: DEFAULT_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
        }
    }
}

/// Whether the store may reach the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// Only the cache, the local Nix store, local `file://` sources (when
    /// `allow_absolute_path_inputs` is enabled), and `path` inputs are
    /// consulted.
    Offline,
    /// HTTP(S) archive and remote git fetches are allowed within these limits.
    Online(HttpLimits),
}

/// Configuration for an [`InputStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputStoreConfig {
    /// Root of the content-addressed input cache.
    pub cache_root: PathBuf,
    /// Directory containing the consuming `flake.nix` / `flake.lock`.
    pub flake_root: PathBuf,
    /// Physical local Nix store probed for zero-network reuse (`None` skips).
    pub local_store_dir: Option<PathBuf>,
    /// Network access policy.
    pub network: NetworkPolicy,
    /// Re-hash local Nix store hits instead of trusting store immutability.
    pub verify_local_store_hits: bool,
    /// Hash `path` inputs and enforce their locked `narHash` when present.
    pub verify_path_inputs: bool,
    /// Accept absolute `path` inputs (relative ones are always contained).
    pub allow_absolute_path_inputs: bool,
}

impl InputStoreConfig {
    /// Online defaults: `/nix/store` reuse, verified path inputs, absolute
    /// path inputs allowed.
    pub fn new(cache_root: impl Into<PathBuf>, flake_root: impl Into<PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
            flake_root: flake_root.into(),
            local_store_dir: Some(PathBuf::from(NIX_STORE_DIR)),
            network: NetworkPolicy::Online(HttpLimits::default()),
            verify_local_store_hits: false,
            verify_path_inputs: true,
            allow_absolute_path_inputs: true,
        }
    }
}

/// Which tier satisfied a materialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterializeOrigin {
    /// Verified entry already present in the cache.
    Cache,
    /// Existing path in the local Nix store.
    LocalStore,
    /// Fetched (or read from a `file://` archive), verified, and cached.
    Fetched,
    /// Local `path` input used in place.
    LocalPath,
}

/// Whether an input is evaluated as a flake (`flake = true`, the default) or
/// consumed as a plain source tree (`flake = false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlakeMode {
    Flake,
    PlainSource,
}

impl FlakeMode {
    /// The mode recorded by a lock node's `flake` attribute.
    pub const fn of_node(node: &LockNode) -> Self {
        if node.flake { Self::Flake } else { Self::PlainSource }
    }

    /// Whether this is a flake input.
    pub const fn is_flake(self) -> bool {
        matches!(self, Self::Flake)
    }
}

/// A locked input available on the local filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedInput {
    /// Local directory (or file, for `file` inputs) holding the source.
    pub path: PathBuf,
    /// Nix-compatible store path (`/nix/store/<hash>-source`).
    pub out_path: StorePath,
    /// NAR hash of `path` (verified, or computed for unhashed `path` inputs).
    pub nar_hash: NarHash,
    /// Pinned revision, when the lock records one.
    pub rev: Option<GitRev>,
    /// Lock `lastModified` timestamp.
    pub last_modified: Option<u64>,
    /// `false` for `flake = false` inputs.
    pub is_flake: bool,
    /// Which tier produced this result.
    pub origin: MaterializeOrigin,
}

impl MaterializedInput {
    /// Absolute store path string, `/nix/store/<hash>-source`.
    pub fn out_path_string(&self) -> String {
        self.out_path.to_absolute_path()
    }

    /// SRI spelling of the NAR hash, `sha256-<base64>`.
    pub fn nar_hash_sri(&self) -> String {
        self.nar_hash.to_sri()
    }
}

/// Parameters for [`InputStore::fetch_git_tree`], shared by locked `git`
/// flake inputs and `builtins.fetchGit`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitFetchRequest {
    /// Repository URL (`https://`, `http://`, `ssh://`, `git://`, `file://`,
    /// `git+https://`, `git+http://`, `git+ssh://`, `git+file://`) or an
    /// absolute local path.
    pub url: String,
    /// Optional pinned commit revision (40- or 64-character hex OID).
    pub rev: Option<GitRev>,
    /// Optional branch, tag, or ref name (for example `refs/heads/main`).
    pub git_ref: Option<GitRef>,
    /// Optional expected NAR hash (verified fail-closed when set; also enables
    /// O(1) cache and `/nix/store` hits without invoking `git`).
    pub nar_hash: Option<NarHash>,
    /// Store path name (defaults to [`SOURCE_NAME`], `"source"`).
    pub name: Option<String>,
    /// Whether to recursively initialize git submodules.
    pub submodules: bool,
    /// Whether to omit `rev_count` and prefer shallow fetches (`shallow = true`).
    pub shallow: bool,
    /// Whether to fetch all refs so commits outside the default branch are
    /// reachable (`allRefs = true`).
    pub all_refs: bool,
}

/// Result of [`InputStore::fetch_git_tree`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedGitTree {
    /// Local directory holding the checked-out tree (without `.git`).
    pub path: PathBuf,
    /// Nix-compatible store path (`/nix/store/<hash>-<name>`).
    pub out_path: StorePath,
    /// SHA-256 NAR hash of `path` (verified against `req.nar_hash` when set).
    pub nar_hash: NarHash,
    /// Resolved commit revision (`None` only when unavailable on a cache hit).
    pub rev: Option<GitRev>,
    /// Number of commits reachable from `rev` (`None` when `shallow` or unavailable).
    pub rev_count: Option<u64>,
    /// Commit timestamp (Unix seconds, `%ct`).
    pub last_modified: Option<u64>,
    /// Whether submodules were included.
    pub submodules: bool,
    /// Which tier satisfied the request.
    pub origin: MaterializeOrigin,
}

// ---------------------------------------------------------------------------
// Pure helpers: store paths, URLs, NAR hashing
// ---------------------------------------------------------------------------

/// Nix-compatible store path of a recursive (NAR) SHA-256 fixed-output source
/// named `name` with no references. Uses `nix-derivation` (real SHA-256), not
/// the vendored nix-compat store-path helpers, which are BLAKE3-patched and
/// would not match Nix or cache.nixos.org.
pub fn source_store_path_named(name: &str, nar_hash: &NarHash) -> Result<StorePath, InputStoreError> {
    let content_address = CAHash::Nar(DrvNixHash::Sha256(*nar_hash.digest()));
    nix_derivation::store_path::build_ca_path(name, &content_address, std::iter::empty(), false).map_err(|error| {
        InputStoreError::StorePath {
            nar_hash: *nar_hash,
            message: error.to_string(),
        }
    })
}

/// Nix-compatible store path of a recursive (NAR) SHA-256 fixed-output source
/// named [`SOURCE_NAME`] (`"source"`) with no references.
pub fn source_store_path(nar_hash: &NarHash) -> Result<StorePath, InputStoreError> {
    source_store_path_named(SOURCE_NAME, nar_hash)
}

/// HTTP(S) archive URL for a forge input, matching Nix's `fetchTree`.
pub fn forge_archive_url(kind: SourceKind, forge: &ForgeSpec) -> Option<String> {
    let owner = forge.owner.as_str();
    let repo = forge.repo.as_str();
    let rev = forge.rev.as_str();
    let host = forge.host.as_ref().map(|host| host.as_str());
    match kind {
        SourceKind::GitHub => {
            Some(format!("https://{}/{owner}/{repo}/archive/{rev}.tar.gz", host.unwrap_or("github.com")))
        }
        SourceKind::GitLab => Some(format!(
            "https://{}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={rev}",
            host.unwrap_or("gitlab.com")
        )),
        SourceKind::SourceHut => {
            Some(format!("https://{}/{owner}/{repo}/archive/{rev}.tar.gz", host.unwrap_or("git.sr.ht")))
        }
        _ => None,
    }
}

/// Computes the Nix-exact NAR SHA-256 of a file, symlink, or directory tree
/// (streaming; owner-execute bit decides executability, as in Nix).
pub fn nar_hash_path(path: &Path) -> Result<NarHash, InputStoreError> {
    nix_archive::nar::hash_path(path)
        .map(|(_nar_size, digest)| NarHash::from_digest(digest))
        .map_err(|error| InputStoreError::Nar {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
}

/// Lexically normalizes `relative` starting from `base_rel` (a relative subpath
/// under `root`), rejecting any `..` that would climb above `root` and any
/// absolute/prefix component.
fn join_contained_from(root: &Path, base_rel: &Path, relative: &Path) -> Option<PathBuf> {
    let mut joined = root.to_path_buf();
    let mut depth = 0usize;
    for component in base_rel.components().chain(relative.components()) {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                joined.push(part);
                depth += 1;
            }
            Component::ParentDir => {
                depth = depth.checked_sub(1)?;
                joined.pop();
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(joined)
}

/// Lexically and canonically resolves `relative` starting from `base_dir`,
/// failing closed with [`InputStoreError::PathEscapesRoot`] if `base_dir`,
/// lexical normalization, or symlink canonicalization escapes
/// `containment_root`.
fn resolve_relative_within_root(
    containment_root: &Path,
    base_dir: &Path,
    relative: &Path,
    root_ctx: &'static str,
    base_ctx: &'static str,
    target_ctx: &'static str,
) -> Result<PathBuf, InputStoreError> {
    let canonical_root = fs::canonicalize(containment_root).map_err(io_error(root_ctx, containment_root))?;
    let canonical_base = if base_dir == containment_root {
        canonical_root.clone()
    } else {
        fs::canonicalize(base_dir).map_err(io_error(base_ctx, base_dir))?
    };
    let base_rel = canonical_base.strip_prefix(&canonical_root).map_err(|_| InputStoreError::PathEscapesRoot {
        path: canonical_base.clone(),
        root: canonical_root.clone(),
    })?;
    let lexical =
        join_contained_from(&canonical_root, base_rel, relative).ok_or_else(|| InputStoreError::PathEscapesRoot {
            path: relative.to_path_buf(),
            root: canonical_root.clone(),
        })?;
    let canonical = fs::canonicalize(&lexical).map_err(io_error(target_ctx, &lexical))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(InputStoreError::PathEscapesRoot {
            path: canonical,
            root: canonical_root,
        });
    }
    Ok(canonical)
}

/// Lexically and canonically resolves a `locked.dir` path under `root`, failing
/// closed if it escapes `root` or does not point to a directory.
fn resolve_contained_dir(
    root: &Path,
    relative: &Path,
    root_ctx: &'static str,
    target_ctx: &'static str,
) -> Result<PathBuf, InputStoreError> {
    let canonical = resolve_relative_within_root(root, root, relative, root_ctx, root_ctx, target_ctx)?;
    if !canonical.is_dir() {
        return Err(InputStoreError::Io {
            context: target_ctx,
            path: canonical,
            source: io::Error::new(io::ErrorKind::NotADirectory, "locked dir is not a directory"),
        });
    }
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// Archive streaming
// ---------------------------------------------------------------------------

/// Reader that fails once more than `limit` bytes have been read.
struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    exceeded: bool,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        let read_u64 = u64::try_from(read).unwrap_or(u64::MAX);
        if read_u64 > self.remaining {
            self.exceeded = true;
            return Err(io::Error::new(io::ErrorKind::InvalidData, "archive exceeds unpacked size limit"));
        }
        self.remaining -= read_u64;
        Ok(read)
    }
}

fn read_prefix(reader: &mut dyn Read, want: usize) -> io::Result<Vec<u8>> {
    let mut prefix = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        let Some(window) = prefix.get_mut(filled..) else { break };
        match reader.read(window) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    prefix.truncate(filled);
    Ok(prefix)
}

fn sniff_unsupported(prefix: &[u8]) -> &'static str {
    if prefix.starts_with(b"BZh") {
        "bzip2"
    } else if prefix.starts_with(b"PK\x03\x04") {
        "zip"
    } else {
        "unrecognized"
    }
}

/// Unpacks a gzip, zstd, or xz compressed tar stream into `dest` (which must
/// not exist) and returns the archive root: the single top-level directory
/// when the archive has exactly one, otherwise `dest` itself.
fn unpack_tar_archive<'a>(
    mut reader: impl Read + 'a,
    dest: &Path,
    origin: &str,
    max_unpacked: u64,
) -> Result<PathBuf, InputStoreError> {
    let unpack_error = |error: io::Error| InputStoreError::Unpack {
        origin: origin.to_owned(),
        message: error.to_string(),
    };
    let prefix = read_prefix(&mut reader, ARCHIVE_MAGIC_LEN).map_err(unpack_error)?;
    let decoder: Box<dyn Read + 'a> = if prefix.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::MultiGzDecoder::new(io::Cursor::new(prefix).chain(reader)))
    } else if prefix.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Box::new(zstd::stream::read::Decoder::new(io::Cursor::new(prefix).chain(reader)).map_err(unpack_error)?)
    } else if prefix.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
        Box::new(xz2::read::XzDecoder::new_multi_decoder(io::Cursor::new(prefix).chain(reader)))
    } else {
        return Err(InputStoreError::UnsupportedArchive {
            origin: origin.to_owned(),
            format: sniff_unsupported(&prefix),
        });
    };
    let bounded = BoundedReader {
        inner: decoder,
        remaining: max_unpacked,
        exceeded: false,
    };
    let mut archive = tar::Archive::new(bounded);
    archive.set_preserve_permissions(false);
    archive.set_preserve_mtime(false);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(false);
    fs::create_dir(dest).map_err(io_error("creating unpack directory", dest))?;
    let outcome = archive.unpack(dest);
    if archive.into_inner().exceeded {
        return Err(InputStoreError::UnpackedTooLarge {
            origin: origin.to_owned(),
            limit: max_unpacked,
        });
    }
    outcome.map_err(unpack_error)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(dest).map_err(io_error("listing", dest))? {
        entries.push(entry.map_err(io_error("listing", dest))?);
    }
    if let [only] = entries.as_slice()
        && only.file_type().map_err(io_error("inspecting", dest))?.is_dir()
    {
        return Ok(only.path());
    }
    Ok(dest.to_path_buf())
}

/// Removes a staging directory on drop, whatever the outcome.
struct StagingDir {
    path: PathBuf,
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok() {
            // Best effort: a leftover staging dir is harmless and never read.
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn remove_entry(path: &Path) -> Result<(), InputStoreError> {
    let metadata = fs::symlink_metadata(path).map_err(io_error("inspecting", path))?;
    if metadata.is_dir() {
        fs::remove_dir_all(path).map_err(io_error("removing", path))
    } else {
        fs::remove_file(path).map_err(io_error("removing", path))
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

/// Materializes locked inputs into a verified content-addressed cache.
#[derive(Debug)]
pub struct InputStore {
    config: InputStoreConfig,
    flake_root: PathBuf,
    agent: Option<(ureq::Agent, HttpLimits)>,
}

impl InputStore {
    /// Creates the cache root (if needed) and canonicalizes the flake root.
    pub fn new(config: InputStoreConfig) -> Result<Self, InputStoreError> {
        fs::create_dir_all(&config.cache_root).map_err(io_error("creating cache root", &config.cache_root))?;
        let flake_root =
            fs::canonicalize(&config.flake_root).map_err(io_error("canonicalizing flake root", &config.flake_root))?;
        let agent = match config.network {
            NetworkPolicy::Offline => None,
            NetworkPolicy::Online(limits) => {
                let agent = ureq::Agent::config_builder()
                    .timeout_global(Some(limits.timeout))
                    .timeout_connect(Some(limits.connect_timeout))
                    .max_redirects(limits.max_redirects)
                    .user_agent(USER_AGENT)
                    .build()
                    .new_agent();
                Some((agent, limits))
            }
        };
        Ok(Self {
            config,
            flake_root,
            agent,
        })
    }

    /// The configuration this store was built from.
    pub const fn config(&self) -> &InputStoreConfig {
        &self.config
    }

    /// Cache location for a NAR hash: `<cache_root>/sha256-<nixbase32>`.
    pub fn cache_path(&self, nar_hash: &NarHash) -> PathBuf {
        self.config.cache_root.join(nar_hash.to_dir_name())
    }

    fn marker_path(&self, nar_hash: &NarHash) -> PathBuf {
        self.config.cache_root.join(format!("{}{VERIFIED_MARKER_SUFFIX}", nar_hash.to_dir_name()))
    }

    /// Materializes one non-root node of `lock`, resolving `parent` chains for
    /// relative `path` inputs.
    pub fn materialize_node(&self, lock: &FlakeLock, node_key: &str) -> Result<MaterializedInput, InputStoreError> {
        self.materialize_node_at_depth(lock, node_key, 0)
    }

    /// Materializes every node reachable from the root, in resolution order.
    pub fn materialize_all(&self, lock: &FlakeLock) -> Result<BTreeMap<NodeKey, MaterializedInput>, InputStoreError> {
        let mut out = BTreeMap::new();
        for key in lock.resolution_order() {
            if key == lock.root_key() {
                continue;
            }
            out.insert(key.clone(), self.materialize_node(lock, key.as_str())?);
        }
        Ok(out)
    }

    /// Materializes a locked source. Relative `path` inputs resolve against
    /// the flake root.
    pub fn materialize(&self, source: &LockedSource, mode: FlakeMode) -> Result<MaterializedInput, InputStoreError> {
        self.materialize_with_base(source, mode.is_flake(), &self.flake_root, &self.flake_root)
    }

    fn materialize_node_at_depth(
        &self,
        lock: &FlakeLock,
        node_key: &str,
        depth: usize,
    ) -> Result<MaterializedInput, InputStoreError> {
        if depth > MAX_FOLLOWS_DEPTH {
            return Err(InputStoreError::ParentChainTooDeep {
                node: node_key.to_owned(),
                limit: MAX_FOLLOWS_DEPTH,
            });
        }
        let node: &LockNode = lock.node(node_key).ok_or_else(|| FlakeLockError::UnknownNode {
            node: node_key.to_owned(),
        })?;
        let Some(source) = node.locked.as_ref() else {
            return Err(InputStoreError::RootNode {
                node: node_key.to_owned(),
            });
        };
        let (containment_root, base_dir) = match (&source.spec, node.parent.as_deref()) {
            (SourceSpec::Path(_), Some(parent)) if !parent.is_empty() => {
                let parent_key = lock.resolve_input_path(parent)?;
                if parent_key == lock.root_key() {
                    (self.flake_root.clone(), self.flake_root.clone())
                } else {
                    let parent_root = self.materialize_node_at_depth(lock, parent_key.as_str(), depth + 1)?.path;
                    let base = match lock
                        .node(parent_key.as_str())
                        .and_then(|parent_node| parent_node.locked.as_ref())
                        .and_then(|locked| locked.dir.as_ref())
                    {
                        Some(dir) => resolve_contained_dir(
                            &parent_root,
                            Path::new(dir.as_str()),
                            "canonicalizing parent root",
                            "canonicalizing parent dir",
                        )?,
                        None => parent_root.clone(),
                    };
                    (parent_root, base)
                }
            }
            _ => (self.flake_root.clone(), self.flake_root.clone()),
        };
        self.materialize_with_base(source, FlakeMode::of_node(node).is_flake(), &containment_root, &base_dir)
    }

    fn materialize_with_base(
        &self,
        source: &LockedSource,
        is_flake: bool,
        containment_root: &Path,
        base_dir: &Path,
    ) -> Result<MaterializedInput, InputStoreError> {
        let kind = source.kind();
        let spec_path = match &source.spec {
            SourceSpec::Path(path) => {
                return self.materialize_path(path, source, is_flake, containment_root, base_dir);
            }
            SourceSpec::Indirect(indirect) => {
                return Err(InputStoreError::UnlockedIndirect {
                    id: indirect.id.to_string(),
                });
            }
            other => other,
        };
        let nar_hash = source.nar_hash.ok_or(InputStoreError::MissingNarHash { kind })?;
        if let Some(path) = self.cached(&nar_hash)? {
            return self.result(path, &nar_hash, source, is_flake, MaterializeOrigin::Cache);
        }
        if let Some(path) = self.local_store_hit(&nar_hash)? {
            return self.result(path, &nar_hash, source, is_flake, MaterializeOrigin::LocalStore);
        }
        let path = match spec_path {
            SourceSpec::GitHub(forge) | SourceSpec::GitLab(forge) | SourceSpec::SourceHut(forge) => {
                let url = forge_archive_url(kind, forge).ok_or(InputStoreError::Unsupported {
                    kind,
                    reason: "no archive URL for this forge",
                })?;
                self.fetch_archive(kind, &url, &nar_hash)?
            }
            SourceSpec::Tarball(archive) => self.fetch_archive(kind, archive.url.as_str(), &nar_hash)?,
            SourceSpec::File(archive) => self.fetch_file(kind, &archive.url, &nar_hash)?,
            SourceSpec::Git(git) => {
                let req = GitFetchRequest {
                    url: git.url.as_str().to_owned(),
                    rev: Some(git.rev.clone()),
                    git_ref: git.git_ref.clone(),
                    nar_hash: Some(nar_hash),
                    name: None,
                    submodules: git.submodules,
                    shallow: true,
                    all_refs: true,
                };
                self.fetch_git_tree(&req)?.path
            }
            SourceSpec::Other(_) | SourceSpec::Path(_) | SourceSpec::Indirect(_) => {
                return Err(InputStoreError::Unsupported {
                    kind,
                    reason: "source type not fetchable; not present in the cache or local Nix store",
                });
            }
        };
        self.result(path, &nar_hash, source, is_flake, MaterializeOrigin::Fetched)
    }

    fn result(
        &self,
        path: PathBuf,
        nar_hash: &NarHash,
        source: &LockedSource,
        is_flake: bool,
        origin: MaterializeOrigin,
    ) -> Result<MaterializedInput, InputStoreError> {
        if let Some(dir) = &source.dir {
            resolve_contained_dir(
                &path,
                Path::new(dir.as_str()),
                "canonicalizing input root",
                "canonicalizing input dir",
            )?;
        }
        Ok(MaterializedInput {
            path,
            out_path: source_store_path(nar_hash)?,
            nar_hash: *nar_hash,
            rev: source.rev().cloned(),
            last_modified: source.last_modified,
            is_flake,
            origin,
        })
    }

    fn materialize_path(
        &self,
        spec: &PathSpec,
        source: &LockedSource,
        is_flake: bool,
        containment_root: &Path,
        base_dir: &Path,
    ) -> Result<MaterializedInput, InputStoreError> {
        let raw = spec.path.as_str();
        let raw = raw.strip_prefix("path:").unwrap_or(raw);
        let requested = Path::new(raw);
        let resolved = if requested.is_absolute() {
            if !self.config.allow_absolute_path_inputs {
                return Err(InputStoreError::AbsolutePathRejected { path: raw.to_owned() });
            }
            fs::canonicalize(requested).map_err(io_error("canonicalizing path input", requested))?
        } else {
            resolve_relative_within_root(
                containment_root,
                base_dir,
                requested,
                "canonicalizing path root",
                "canonicalizing path base",
                "canonicalizing path input",
            )?
        };
        let nar_hash = match source.nar_hash {
            Some(expected) if !self.config.verify_path_inputs => expected,
            Some(expected) => {
                let actual = nar_hash_path(&resolved)?;
                if actual != expected {
                    return Err(InputStoreError::NarHashMismatch { expected, actual });
                }
                actual
            }
            None => nar_hash_path(&resolved)?,
        };
        self.result(resolved, &nar_hash, source, is_flake, MaterializeOrigin::LocalPath)
    }

    /// Tier 1: a verified cache entry. An entry without a valid marker (for
    /// example after a crash between rename and marker write) is re-hashed
    /// and either repaired or evicted.
    fn cached(&self, nar_hash: &NarHash) -> Result<Option<PathBuf>, InputStoreError> {
        let dest = self.cache_path(nar_hash);
        if fs::symlink_metadata(&dest).is_err() {
            return Ok(None);
        }
        let marker = self.marker_path(nar_hash);
        if fs::read_to_string(&marker).is_ok_and(|text| text.trim() == nar_hash.to_sri()) {
            return Ok(Some(dest));
        }
        match nar_hash_path(&dest) {
            Ok(actual) if actual == *nar_hash => {
                self.write_marker(nar_hash)?;
                Ok(Some(dest))
            }
            _ => {
                remove_entry(&dest)?;
                Ok(None)
            }
        }
    }

    /// Tier 2: the Nix-compatible store path already present locally.
    fn local_store_hit(&self, nar_hash: &NarHash) -> Result<Option<PathBuf>, InputStoreError> {
        self.local_store_hit_named(SOURCE_NAME, nar_hash)
    }

    fn local_store_hit_named(&self, name: &str, nar_hash: &NarHash) -> Result<Option<PathBuf>, InputStoreError> {
        let Some(store_dir) = self.config.local_store_dir.as_ref() else {
            return Ok(None);
        };
        let candidate = store_dir.join(source_store_path_named(name, nar_hash)?.to_basename());
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(None);
        }
        if self.config.verify_local_store_hits && nar_hash_path(&candidate)? != *nar_hash {
            return Ok(None);
        }
        Ok(Some(candidate))
    }

    fn limits(&self) -> HttpLimits {
        self.agent.as_ref().map(|(_, limits)| *limits).unwrap_or_default()
    }

    fn new_staging(&self, nar_hash: &NarHash) -> Result<StagingDir, InputStoreError> {
        self.new_staging_labeled(&nar_hash.to_dir_name())
    }

    fn new_staging_labeled(&self, label: &str) -> Result<StagingDir, InputStoreError> {
        let sequence = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".staging-{label}-{}-{sequence}", std::process::id());
        let path = self.config.cache_root.join(name);
        fs::create_dir(&path).map_err(io_error("creating staging directory", &path))?;
        Ok(StagingDir { path })
    }

    /// Fetches a git repository via `git` (never `nix`), strips `.git`
    /// metadata, verifies `req.nar_hash` fail-closed when pinned, publishes
    /// the verified tree atomically into the content-addressed cache, and
    /// returns the tree along with resolved commit metadata.
    ///
    /// Checks the verified cache (including the rev index when `req.rev` is
    /// pinned) and local Nix store before spawning `git` or requiring network
    /// access, so cached hits work offline.
    pub fn fetch_git_tree(&self, req: &GitFetchRequest) -> Result<MaterializedGitTree, InputStoreError> {
        let endpoint = self.parse_git_endpoint(&req.url)?;
        if let Some(git_ref) = &req.git_ref
            && git_ref.as_str().starts_with('-')
        {
            return Err(InputStoreError::Git {
                url: req.url.clone(),
                message: format!("invalid git ref {:?}", git_ref.as_str()),
            });
        }
        let store_name = req.name.as_deref().unwrap_or(SOURCE_NAME);

        if let Some(hit) = self.lookup_cached_git_tree(req, store_name)? {
            return Ok(hit);
        }

        if matches!(endpoint, GitEndpoint::Remote { .. }) && matches!(self.config.network, NetworkPolicy::Offline) {
            return Err(InputStoreError::NetworkDisabled {
                kind: SourceKind::Git,
                url: req.url.clone(),
            });
        }
        if let GitEndpoint::Local { path, .. } = &endpoint
            && !path.exists()
        {
            return Err(InputStoreError::Git {
                url: req.url.clone(),
                message: format!("local repository {} does not exist", path.display()),
            });
        }

        self.fetch_git_into_cache(req, &endpoint, store_name)
    }

    fn lookup_cached_git_tree(
        &self,
        req: &GitFetchRequest,
        store_name: &str,
    ) -> Result<Option<MaterializedGitTree>, InputStoreError> {
        if let Some(expected) = req.nar_hash {
            let indexed = req.rev.as_ref().and_then(|rev| self.read_git_index(rev, req));
            if let Some(path) = self.cached(&expected)? {
                let (rev_count, last_modified) =
                    indexed.filter(|entry| entry.nar_hash == expected.to_sri()).map_or((None, None), |entry| {
                        (if req.shallow { None } else { entry.rev_count }, entry.last_modified)
                    });
                return Ok(Some(MaterializedGitTree {
                    path,
                    out_path: source_store_path_named(store_name, &expected)?,
                    nar_hash: expected,
                    rev: req.rev.clone(),
                    rev_count,
                    last_modified,
                    submodules: req.submodules,
                    origin: MaterializeOrigin::Cache,
                }));
            }
            if let Some(path) = self.local_store_hit_named(store_name, &expected)? {
                return Ok(Some(MaterializedGitTree {
                    path,
                    out_path: source_store_path_named(store_name, &expected)?,
                    nar_hash: expected,
                    rev: req.rev.clone(),
                    rev_count: None,
                    last_modified: None,
                    submodules: req.submodules,
                    origin: MaterializeOrigin::LocalStore,
                }));
            }
            return Ok(None);
        }
        if let Some(rev) = &req.rev
            && let Some(entry) = self.read_git_index(rev, req)
            && (req.shallow || entry.rev_count.is_some())
            && let Ok(nar_hash) = NarHash::parse(&entry.nar_hash)
            && let Some(path) = self.cached(&nar_hash)?
        {
            return Ok(Some(MaterializedGitTree {
                path,
                out_path: source_store_path_named(store_name, &nar_hash)?,
                nar_hash,
                rev: Some(rev.clone()),
                rev_count: if req.shallow { None } else { entry.rev_count },
                last_modified: entry.last_modified,
                submodules: req.submodules,
                origin: MaterializeOrigin::Cache,
            }));
        }
        Ok(None)
    }

    fn fetch_git_into_cache(
        &self,
        req: &GitFetchRequest,
        endpoint: &GitEndpoint,
        store_name: &str,
    ) -> Result<MaterializedGitTree, InputStoreError> {
        let staging = self.new_staging_labeled("git")?;
        let checkout = staging.path.join("checkout");
        fs::create_dir(&checkout).map_err(io_error("creating git staging directory", &checkout))?;

        let fetch_url = endpoint.fetch_url();
        run_git_cmd(&checkout, &["init", "-q"], &req.url)?;
        run_git_cmd(&checkout, &["remote", "add", "origin", fetch_url], &req.url)?;
        fetch_and_checkout_git(&checkout, endpoint, req)?;

        let (resolved_rev, rev_count, last_modified) = read_checked_out_git_meta(&checkout, req)?;
        let submodule_mode = if req.submodules && checkout.join(".gitmodules").is_file() {
            fetch_git_submodules(&checkout, endpoint, self.config.network, &req.url)?;
            SubmoduleCleanup::Recursive
        } else {
            SubmoduleCleanup::TopOnly
        };
        remove_git_metadata(&checkout, submodule_mode)?;

        let (nar_size, digest) = nix_archive::nar::hash_path(&checkout).map_err(|error| InputStoreError::Nar {
            path: checkout.clone(),
            message: error.to_string(),
        })?;
        let max_unpacked = self.limits().max_unpacked_bytes;
        if nar_size > max_unpacked {
            return Err(InputStoreError::UnpackedTooLarge {
                origin: req.url.clone(),
                limit: max_unpacked,
            });
        }
        let actual = NarHash::from_digest(digest);
        if let Some(expected) = req.nar_hash
            && actual != expected
        {
            return Err(InputStoreError::NarHashMismatch { expected, actual });
        }

        let published = self.publish(&checkout, &actual)?;
        let _ = self.write_git_index(&resolved_rev, req, &GitIndexEntry {
            nar_hash: actual.to_sri(),
            rev: resolved_rev.as_str().to_owned(),
            rev_count,
            last_modified,
        });

        Ok(MaterializedGitTree {
            path: published,
            out_path: source_store_path_named(store_name, &actual)?,
            nar_hash: actual,
            rev: Some(resolved_rev),
            rev_count,
            last_modified,
            submodules: req.submodules,
            origin: MaterializeOrigin::Fetched,
        })
    }

    fn parse_git_endpoint(&self, raw: &str) -> Result<GitEndpoint, InputStoreError> {
        if raw.is_empty() || raw.starts_with('-') || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            return Err(InputStoreError::UnsupportedUrl { url: raw.to_owned() });
        }
        if raw.starts_with('/') {
            if !self.config.allow_absolute_path_inputs {
                return Err(InputStoreError::AbsolutePathRejected { path: raw.to_owned() });
            }
            return Ok(GitEndpoint::Local {
                path: PathBuf::from(raw),
                url: format!("file://{raw}"),
            });
        }
        let stripped = strip_prefix_ignore_ascii_case(raw, "git+").unwrap_or(raw);
        if let Some(local) = strip_prefix_ignore_ascii_case(stripped, "file://") {
            let path = Path::new(local);
            if !path.is_absolute() {
                return Err(InputStoreError::UnsupportedUrl { url: raw.to_owned() });
            }
            if !self.config.allow_absolute_path_inputs {
                return Err(InputStoreError::AbsolutePathRejected { path: local.to_owned() });
            }
            return Ok(GitEndpoint::Local {
                path: path.to_path_buf(),
                url: format!("file://{local}"),
            });
        }
        let is_remote = ["https://", "http://", "ssh://", "git://"]
            .iter()
            .any(|prefix| strip_prefix_ignore_ascii_case(stripped, prefix).is_some());
        if is_remote {
            return Ok(GitEndpoint::Remote {
                url: stripped.to_owned(),
            });
        }
        Err(InputStoreError::UnsupportedUrl { url: raw.to_owned() })
    }

    fn git_index_path(&self, rev: &GitRev, req: &GitFetchRequest) -> PathBuf {
        let sub_tag = if req.submodules { "sub1" } else { "sub0" };
        self.config.cache_root.join("git-index").join(format!("{}-{sub_tag}.json", rev.as_str()))
    }

    fn read_git_index(&self, rev: &GitRev, req: &GitFetchRequest) -> Option<GitIndexEntry> {
        let text = fs::read_to_string(self.git_index_path(rev, req)).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write_git_index(&self, rev: &GitRev, req: &GitFetchRequest, entry: &GitIndexEntry) -> io::Result<()> {
        let dest = self.git_index_path(rev, req);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let sequence = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = dest.with_extension(format!("tmp-{}-{sequence}", std::process::id()));
        let json = serde_json::to_string(entry).map_err(io::Error::other)?;
        fs::write(&temp, json)?;
        fs::rename(&temp, &dest)
    }

    fn open_url(&self, kind: SourceKind, url: &str) -> Result<(Box<dyn Read>, u64), InputStoreError> {
        if let Some(local) = strip_prefix_ignore_ascii_case(url, "file://") {
            let path = Path::new(local);
            if !path.is_absolute() {
                return Err(InputStoreError::UnsupportedUrl { url: url.to_owned() });
            }
            if !self.config.allow_absolute_path_inputs {
                return Err(InputStoreError::AbsolutePathRejected { path: local.to_owned() });
            }
            let file = fs::File::open(path).map_err(io_error("opening archive", path))?;
            return Ok((Box::new(file), self.limits().max_unpacked_bytes));
        }
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(InputStoreError::UnsupportedUrl { url: url.to_owned() });
        }
        let Some((agent, limits)) = self.agent.as_ref() else {
            return Err(InputStoreError::NetworkDisabled {
                kind,
                url: url.to_owned(),
            });
        };
        let response = agent.get(url).call().map_err(|error| InputStoreError::Http {
            url: url.to_owned(),
            message: error.to_string(),
        })?;
        let reader = response.into_body().into_with_config().limit(limits.max_download_bytes).reader();
        Ok((Box::new(reader), limits.max_unpacked_bytes))
    }

    fn fetch_archive(&self, kind: SourceKind, url: &str, nar_hash: &NarHash) -> Result<PathBuf, InputStoreError> {
        let (reader, max_unpacked) = self.open_url(kind, url)?;
        self.ingest_archive(reader, url, nar_hash, max_unpacked)
    }

    /// Unpacks, verifies, and publishes a compressed tar stream (fail-closed).
    fn ingest_archive(
        &self,
        reader: impl Read,
        origin: &str,
        nar_hash: &NarHash,
        max_unpacked: u64,
    ) -> Result<PathBuf, InputStoreError> {
        let staging = self.new_staging(nar_hash)?;
        let root = unpack_tar_archive(reader, &staging.path.join("unpack"), origin, max_unpacked)?;
        let actual = nar_hash_path(&root)?;
        if actual != *nar_hash {
            return Err(InputStoreError::NarHashMismatch {
                expected: *nar_hash,
                actual,
            });
        }
        self.publish(&root, nar_hash)
    }

    fn fetch_file(&self, kind: SourceKind, url: &SourceUrl, nar_hash: &NarHash) -> Result<PathBuf, InputStoreError> {
        let (reader, max_bytes) = self.open_url(kind, url.as_str())?;
        self.ingest_file(reader, url.as_str(), nar_hash, max_bytes)
    }

    /// Stores, verifies, and publishes a flat `file` input (fail-closed,
    /// bounded to `max_bytes`).
    fn ingest_file(
        &self,
        reader: impl Read,
        origin: &str,
        nar_hash: &NarHash,
        max_bytes: u64,
    ) -> Result<PathBuf, InputStoreError> {
        let staging = self.new_staging(nar_hash)?;
        let target = staging.path.join(SOURCE_NAME);
        let mut file = fs::File::create(&target).map_err(io_error("creating", &target))?;
        let mut bounded = BoundedReader {
            inner: reader,
            remaining: max_bytes,
            exceeded: false,
        };
        let copy_outcome = io::copy(&mut bounded, &mut file);
        if bounded.exceeded {
            return Err(InputStoreError::UnpackedTooLarge {
                origin: origin.to_owned(),
                limit: max_bytes,
            });
        }
        copy_outcome.map_err(|error| InputStoreError::Http {
            url: origin.to_owned(),
            message: error.to_string(),
        })?;
        file.sync_all().map_err(io_error("syncing", &target))?;
        drop(file);
        let actual = nar_hash_path(&target)?;
        if actual != *nar_hash {
            return Err(InputStoreError::NarHashMismatch {
                expected: *nar_hash,
                actual,
            });
        }
        self.publish(&target, nar_hash)
    }

    /// Atomically renames a verified tree into the cache and writes its marker.
    /// A concurrent publisher of the same hash is accepted after re-verifying.
    fn publish(&self, verified: &Path, nar_hash: &NarHash) -> Result<PathBuf, InputStoreError> {
        let dest = self.cache_path(nar_hash);
        if let Err(error) = fs::rename(verified, &dest) {
            let concurrent_winner =
                fs::symlink_metadata(&dest).is_ok() && nar_hash_path(&dest).is_ok_and(|actual| actual == *nar_hash);
            if !concurrent_winner {
                return Err(InputStoreError::Io {
                    context: "publishing into cache",
                    path: dest,
                    source: error,
                });
            }
        }
        self.write_marker(nar_hash)?;
        Ok(dest)
    }

    fn write_marker(&self, nar_hash: &NarHash) -> Result<(), InputStoreError> {
        let marker = self.marker_path(nar_hash);
        let sequence = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = self.config.cache_root.join(format!(
            ".marker-{}-{}-{sequence}",
            nar_hash.to_dir_name(),
            std::process::id()
        ));
        fs::write(&temp, format!("{}\n", nar_hash.to_sri())).map_err(io_error("writing marker", &temp))?;
        fs::rename(&temp, &marker).map_err(io_error("publishing marker", &marker))
    }
}

// ---------------------------------------------------------------------------
// Pure-git fetch helpers (never invoke `nix`)
// ---------------------------------------------------------------------------

enum GitEndpoint {
    Local { path: PathBuf, url: String },
    Remote { url: String },
}

impl GitEndpoint {
    fn fetch_url(&self) -> &str {
        match self {
            Self::Local { url, .. } | Self::Remote { url } => url.as_str(),
        }
    }

    fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }
}

#[derive(Serialize, Deserialize)]
struct GitIndexEntry {
    nar_hash: String,
    rev: String,
    rev_count: Option<u64>,
    last_modified: Option<u64>,
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

fn run_git_output(repo: &Path, args: &[&str], display_url: &str) -> Result<std::process::Output, InputStoreError> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.symlinks=true",
            "-c",
            "gc.auto=0",
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=60",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| InputStoreError::Git {
            url: display_url.to_owned(),
            message: error.to_string(),
        })
}

fn git_output_error(output: &std::process::Output, display_url: &str) -> InputStoreError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let message = if stderr.is_empty() { stdout } else { stderr };
    InputStoreError::Git {
        url: display_url.to_owned(),
        message,
    }
}

fn run_git_cmd(repo: &Path, args: &[&str], display_url: &str) -> Result<Vec<u8>, InputStoreError> {
    let output = run_git_output(repo, args, display_url)?;
    if !output.status.success() {
        return Err(git_output_error(&output, display_url));
    }
    Ok(output.stdout)
}

/// Unsets `remote.<remote>.promisor`, `remote.<remote>.partialclonefilter`, and
/// `extensions.partialclone` after a failed `--filter=tree:0` attempt so
/// fallback fetches never re-apply persisted partial-clone config. Git exits
/// with status 5 when a key is absent.
fn clear_partial_clone_config(repo: &Path, remote: &str, display_url: &str) -> Result<(), InputStoreError> {
    let promisor_key = format!("remote.{remote}.promisor");
    let filter_key = format!("remote.{remote}.partialclonefilter");
    for key in [promisor_key.as_str(), filter_key.as_str(), "extensions.partialclone"] {
        let output = run_git_output(repo, &["config", "--unset-all", key], display_url)?;
        if !output.status.success() && output.status.code() != Some(5) {
            return Err(git_output_error(&output, display_url));
        }
    }
    Ok(())
}

/// Returns `true` when `.git/objects/pack` contains any `.promisor` marker
/// left by an earlier `--filter=tree:0` fetch, meaning a subsequent
/// `--no-filter` fallback must also pass `--refetch` so missing trees/blobs
/// from earlier commits are downloaded instead of stranded.
fn has_promisor_pack(repo: &Path) -> bool {
    let pack_dir = repo.join(".git").join("objects").join("pack");
    fs::read_dir(pack_dir).ok().is_some_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "promisor"))
    })
}

fn git_stdout_trimmed(repo: &Path, args: &[&str], display_url: &str) -> Result<String, InputStoreError> {
    let stdout = run_git_cmd(repo, args, display_url)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

fn git_has_commit(repo: &Path, rev: &str, display_url: &str) -> bool {
    let spec = format!("{rev}^{{commit}}");
    run_git_cmd(repo, &["rev-parse", "--verify", "-q", &spec], display_url).is_ok()
}

#[derive(Clone, Copy)]
enum PartialFetchMode {
    Disabled,
    TreeZero,
}

#[derive(Clone, Copy)]
enum SubmoduleCleanup {
    TopOnly,
    Recursive,
}

fn git_fetch_full(
    repo: &Path,
    remote: &str,
    refspecs: &[&str],
    display_url: &str,
    partial: PartialFetchMode,
) -> Result<(), InputStoreError> {
    let is_shallow = repo.join(".git").join("shallow").exists();
    if matches!(partial, PartialFetchMode::TreeZero) && !is_shallow {
        let mut filtered = vec!["fetch", "--no-tags", "--filter=tree:0", remote];
        filtered.extend_from_slice(refspecs);
        if run_git_cmd(repo, &filtered, display_url).is_ok() {
            return Ok(());
        }
        clear_partial_clone_config(repo, remote, display_url)?;
    }
    let mut args = vec!["fetch", "--no-tags", "--no-filter"];
    if is_shallow {
        args.push("--unshallow");
    }
    if has_promisor_pack(repo) {
        args.push("--refetch");
    }
    args.push(remote);
    args.extend_from_slice(refspecs);
    run_git_cmd(repo, &args, display_url)?;
    Ok(())
}

fn fetch_and_checkout_git(
    checkout: &Path,
    endpoint: &GitEndpoint,
    req: &GitFetchRequest,
) -> Result<(), InputStoreError> {
    let remote = "origin";
    let partial = if endpoint.is_local() {
        PartialFetchMode::Disabled
    } else {
        PartialFetchMode::TreeZero
    };
    if let Some(rev) = &req.rev {
        let rev_str = rev.as_str();
        let prefer_shallow = req.shallow || req.nar_hash.is_some();
        if prefer_shallow {
            let _ = run_git_cmd(checkout, &["fetch", "--no-tags", "--depth", "1", remote, rev_str], &req.url);
        } else if matches!(partial, PartialFetchMode::TreeZero) {
            // Partial clone (`--filter=tree:0`) fetches only the commit graph (preserving
            // exact `revCount`), then `checkout` fetches only the target commit's tree/blobs.
            let fetched =
                run_git_cmd(checkout, &["fetch", "--no-tags", "--filter=tree:0", remote, rev_str], &req.url).is_ok();
            if !fetched || !git_has_commit(checkout, rev_str, &req.url) {
                clear_partial_clone_config(checkout, remote, &req.url)?;
                let mut args = vec!["fetch", "--no-tags", "--no-filter"];
                if has_promisor_pack(checkout) {
                    args.push("--refetch");
                }
                args.extend([remote, rev_str]);
                let _ = run_git_cmd(checkout, &args, &req.url);
            }
        } else {
            let _ = run_git_cmd(checkout, &["fetch", "--no-tags", remote, rev_str], &req.url);
        }
        if !git_has_commit(checkout, rev_str, &req.url)
            && let Some(git_ref) = &req.git_ref
        {
            if prefer_shallow {
                let _ =
                    run_git_cmd(checkout, &["fetch", "--no-tags", "--depth", "1", remote, git_ref.as_str()], &req.url);
            }
            if !git_has_commit(checkout, rev_str, &req.url) {
                let _ = git_fetch_full(checkout, remote, &[git_ref.as_str()], &req.url, partial);
            }
        }
        if !git_has_commit(checkout, rev_str, &req.url) {
            let _ = git_fetch_full(checkout, remote, &[], &req.url, partial);
        }
        if !git_has_commit(checkout, rev_str, &req.url) {
            git_fetch_full(
                checkout,
                remote,
                &["+refs/heads/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"],
                &req.url,
                partial,
            )?;
        }
        if !git_has_commit(checkout, rev_str, &req.url) && req.all_refs {
            let _ = git_fetch_full(checkout, remote, &["+refs/*:refs/remotes/all/*"], &req.url, partial);
        }
        if !git_has_commit(checkout, rev_str, &req.url) {
            return Err(InputStoreError::Git {
                url: req.url.clone(),
                message: format!("commit {rev_str} not found in repository"),
            });
        }
        run_git_cmd(checkout, &["checkout", "-q", "--detach", rev_str], &req.url)?;
        return Ok(());
    }

    let target_ref = req.git_ref.as_ref().map_or("HEAD", GitRef::as_str);
    if req.shallow {
        if run_git_cmd(checkout, &["fetch", "--no-tags", "--depth", "1", remote, target_ref], &req.url).is_err() {
            git_fetch_full(checkout, remote, &[target_ref], &req.url, partial)?;
        }
    } else {
        git_fetch_full(checkout, remote, &[target_ref], &req.url, partial)?;
    }
    run_git_cmd(checkout, &["checkout", "-q", "--detach", "FETCH_HEAD"], &req.url)?;
    Ok(())
}

fn read_checked_out_git_meta(
    checkout: &Path,
    req: &GitFetchRequest,
) -> Result<(GitRev, Option<u64>, Option<u64>), InputStoreError> {
    let resolved_rev = git_stdout_trimmed(checkout, &["rev-parse", "HEAD"], &req.url)?;
    let resolved_rev = GitRev::new(resolved_rev.to_ascii_lowercase()).map_err(|error| InputStoreError::Git {
        url: req.url.clone(),
        message: format!("invalid HEAD revision: {error}"),
    })?;
    if let Some(expected_rev) = &req.rev
        && resolved_rev != *expected_rev
    {
        return Err(InputStoreError::Git {
            url: req.url.clone(),
            message: format!("checked out revision {resolved_rev}, expected {expected_rev}"),
        });
    }
    let last_modified = git_stdout_trimmed(checkout, &["log", "-1", "--format=%ct", "HEAD"], &req.url)
        .ok()
        .and_then(|text| text.parse::<u64>().ok());
    let is_shallow = checkout.join(".git").join("shallow").exists();
    let rev_count = if req.shallow || is_shallow {
        None
    } else {
        git_stdout_trimmed(checkout, &["rev-list", "--count", "HEAD"], &req.url)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
    };
    Ok((resolved_rev, rev_count, last_modified))
}

fn submodule_protocol_args(endpoint: &GitEndpoint, network: NetworkPolicy) -> Vec<&'static str> {
    let mut args = Vec::new();
    if endpoint.is_local() {
        args.extend(["-c", "protocol.file.allow=always"]);
    } else {
        args.extend(["-c", "protocol.file.allow=never"]);
    }
    if matches!(network, NetworkPolicy::Offline) {
        args.extend([
            "-c",
            "protocol.http.allow=never",
            "-c",
            "protocol.https.allow=never",
            "-c",
            "protocol.ssh.allow=never",
            "-c",
            "protocol.git.allow=never",
        ]);
    }
    args
}

fn fetch_git_submodules(
    checkout: &Path,
    endpoint: &GitEndpoint,
    network: NetworkPolicy,
    display_url: &str,
) -> Result<(), InputStoreError> {
    let protocol_args = submodule_protocol_args(endpoint, network);
    let mut shallow_args = protocol_args.clone();
    shallow_args.extend(["submodule", "update", "--init", "--recursive", "--depth", "1"]);
    let mut full_args = protocol_args;
    full_args.extend(["submodule", "update", "--init", "--recursive"]);
    if run_git_cmd(checkout, &shallow_args, display_url).is_err() {
        run_git_cmd(checkout, &full_args, display_url)?;
    }
    Ok(())
}

fn remove_git_metadata(checkout: &Path, cleanup: SubmoduleCleanup) -> Result<(), InputStoreError> {
    let top_git = checkout.join(".git");
    if fs::symlink_metadata(&top_git).is_ok() {
        remove_entry(&top_git)?;
    }
    if matches!(cleanup, SubmoduleCleanup::TopOnly) {
        return Ok(());
    }
    let mut pending = vec![checkout.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(io_error("scanning git tree", &dir))? {
            let entry = entry.map_err(io_error("scanning git tree", &dir))?;
            let path = entry.path();
            if entry.file_name() == ".git" {
                remove_entry(&path)?;
            } else if entry.file_type().map_err(io_error("inspecting git tree", &path))?.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;
    use crate::flake_lock::ArchiveSpec;
    use crate::flake_lock::LockPath;

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Self-cleaning scratch directory (no extra dev-dependencies needed).
    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let sequence = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mantle-input-store-{label}-{}-{sequence}", std::process::id()));
            if fs::symlink_metadata(&path).is_ok() {
                fs::remove_dir_all(&path).expect("clear stale test dir");
            }
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    enum Entry<'a> {
        Dir(&'a str),
        File(&'a str, &'a [u8], u32),
        Link(&'a str, &'a str),
    }

    /// The synthetic tree used throughout: a regular file, an executable in a
    /// subdirectory, an empty directory, and a relative symlink.
    const TREE: &[Entry<'static>] = &[
        Entry::Dir("top/"),
        Entry::File("top/a.txt", b"hello\n", 0o644),
        Entry::Dir("top/empty/"),
        Entry::Link("top/link", "a.txt"),
        Entry::Dir("top/sub/"),
        Entry::File("top/sub/run.sh", b"#!/bin/false\n", 0o755),
    ];

    /// `nix hash path` of TREE's `top/` directory, computed with Nix 2.36.
    const TREE_NAR_HASH: &str = "sha256-EXmqHfhSRPDpkpJPUO/7gZZcEJI2mPYqMnw6LJzEfaI=";

    fn tar_gz(entries: &[Entry<'_>]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for entry in entries {
            let mut header = tar::Header::new_gnu();
            header.set_mtime(0);
            match entry {
                Entry::Dir(path) => {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_mode(0o755);
                    header.set_size(0);
                    builder.append_data(&mut header, path, io::empty()).expect("append dir");
                }
                Entry::File(path, data, mode) => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_mode(*mode);
                    header.set_size(u64::try_from(data.len()).expect("size"));
                    builder.append_data(&mut header, path, *data).expect("append file");
                }
                Entry::Link(path, target) => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    header.set_mode(0o777);
                    header.set_size(0);
                    builder.append_link(&mut header, path, target).expect("append link");
                }
            }
        }
        builder.into_inner().expect("finish tar").finish().expect("finish gzip")
    }

    fn offline_store(dir: &TestDir) -> InputStore {
        let flake_root = dir.path.join("flake");
        fs::create_dir_all(&flake_root).expect("flake root");
        let mut config = InputStoreConfig::new(dir.path.join("cache"), &flake_root);
        config.network = NetworkPolicy::Offline;
        config.local_store_dir = None;
        InputStore::new(config).expect("store")
    }

    fn unpack_tree(dir: &TestDir, entries: &[Entry<'_>]) -> PathBuf {
        let dest = dir.path.join(format!("tree-{}", TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed)));
        unpack_tar_archive(io::Cursor::new(tar_gz(entries)), &dest, "test", u64::MAX).expect("unpack")
    }

    fn tarball_source(url: String, nar_hash: NarHash) -> LockedSource {
        LockedSource {
            spec: SourceSpec::Tarball(ArchiveSpec {
                url: SourceUrl::new(url).expect("url"),
                rev: None,
            }),
            nar_hash: Some(nar_hash),
            last_modified: Some(42),
            dir: None,
        }
    }

    #[test]
    fn nar_hash_matches_nix_for_synthetic_tree() {
        let dir = TestDir::new("nar");
        let root = unpack_tree(&dir, TREE);
        assert!(root.ends_with("top"), "single top-level directory is stripped");
        let hash = nar_hash_path(&root).expect("hash");
        assert_eq!(hash.to_sri(), TREE_NAR_HASH);
    }

    #[test]
    fn nar_hash_detects_executable_bit_content_and_symlink_changes() {
        let dir = TestDir::new("tamper");
        let baseline = nar_hash_path(&unpack_tree(&dir, TREE)).expect("baseline");
        let not_exec = [
            Entry::Dir("top/"),
            Entry::File("top/a.txt", b"hello\n", 0o644),
            Entry::Dir("top/empty/"),
            Entry::Link("top/link", "a.txt"),
            Entry::Dir("top/sub/"),
            Entry::File("top/sub/run.sh", b"#!/bin/false\n", 0o644),
        ];
        let content = [
            Entry::Dir("top/"),
            Entry::File("top/a.txt", b"hellO\n", 0o644),
            Entry::Dir("top/empty/"),
            Entry::Link("top/link", "a.txt"),
            Entry::Dir("top/sub/"),
            Entry::File("top/sub/run.sh", b"#!/bin/false\n", 0o755),
        ];
        let link = [
            Entry::Dir("top/"),
            Entry::File("top/a.txt", b"hello\n", 0o644),
            Entry::Dir("top/empty/"),
            Entry::Link("top/link", "sub"),
            Entry::Dir("top/sub/"),
            Entry::File("top/sub/run.sh", b"#!/bin/false\n", 0o755),
        ];
        for variant in [&not_exec[..], &content[..], &link[..]] {
            let hash = nar_hash_path(&unpack_tree(&dir, variant)).expect("variant hash");
            assert_ne!(hash, baseline);
        }
    }

    /// `nix store add --dry-run --name source` of TREE's `top/`, Nix 2.36.
    const TREE_STORE_PATH: &str = "/nix/store/svcyajqca97jhyyk39ga5yrd3rh575v0-source";

    #[test]
    fn source_store_path_matches_nix_for_known_nar_hash() {
        let nar_hash = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let store_path = source_store_path(&nar_hash).expect("store path");
        assert_eq!(store_path.to_absolute_path(), TREE_STORE_PATH);
    }

    #[test]
    fn fetches_verifies_and_caches_tarball_then_hits_cache() {
        let dir = TestDir::new("fetch");
        let store = offline_store(&dir);
        let archive = dir.path.join("src.tar.gz");
        fs::write(&archive, tar_gz(TREE)).expect("write archive");
        let expected = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let source = tarball_source(format!("file://{}", archive.display()), expected);

        let first = store.materialize(&source, FlakeMode::PlainSource).expect("materialize");
        assert_eq!(first.origin, MaterializeOrigin::Fetched);
        assert_eq!(first.path, store.cache_path(&expected));
        assert_eq!(first.nar_hash_sri(), TREE_NAR_HASH);
        assert_eq!(first.out_path_string(), TREE_STORE_PATH);
        assert_eq!(first.out_path, source_store_path(&expected).expect("store path"));
        assert_eq!(first.last_modified, Some(42));
        assert!(!first.is_flake);
        assert_eq!(fs::read(first.path.join("a.txt")).expect("read"), b"hello\n");
        assert_eq!(nar_hash_path(&first.path).expect("rehash"), expected);

        fs::remove_file(&archive).expect("remove archive");
        let second = store.materialize(&source, FlakeMode::PlainSource).expect("cache hit");
        assert_eq!(second.origin, MaterializeOrigin::Cache);
        assert_eq!(second.path, first.path);
        let leftovers: Vec<_> = fs::read_dir(&store.config().cache_root)
            .expect("list cache")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "staging and marker temp files are cleaned up");
    }

    #[test]
    fn rejects_tampered_archive_and_publishes_nothing() {
        let dir = TestDir::new("reject");
        let store = offline_store(&dir);
        let tampered = [
            Entry::Dir("top/"),
            Entry::File("top/a.txt", b"evil\n", 0o644),
            Entry::Dir("top/empty/"),
            Entry::Link("top/link", "a.txt"),
            Entry::Dir("top/sub/"),
            Entry::File("top/sub/run.sh", b"#!/bin/false\n", 0o755),
        ];
        let archive = dir.path.join("evil.tar.gz");
        fs::write(&archive, tar_gz(&tampered)).expect("write archive");
        let expected = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let source = tarball_source(format!("file://{}", archive.display()), expected);
        let error = store.materialize(&source, FlakeMode::Flake).expect_err("tamper must be rejected");
        assert!(matches!(error, InputStoreError::NarHashMismatch { .. }), "{error}");
        assert!(fs::symlink_metadata(store.cache_path(&expected)).is_err());
        assert_eq!(fs::read_dir(&store.config().cache_root).expect("list").count(), 0);
    }

    #[test]
    fn evicts_unmarked_corrupt_cache_entry_and_repairs_unmarked_good_entry() {
        let dir = TestDir::new("repair");
        let store = offline_store(&dir);
        let expected = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let good = unpack_tree(&dir, TREE);
        fs::rename(&good, store.cache_path(&expected)).expect("seed good entry");
        assert_eq!(store.cached(&expected).expect("repair"), Some(store.cache_path(&expected)));
        assert!(fs::symlink_metadata(store.marker_path(&expected)).is_ok());

        fs::remove_file(store.marker_path(&expected)).expect("drop marker");
        fs::write(store.cache_path(&expected).join("a.txt"), b"corrupt").expect("corrupt");
        assert_eq!(store.cached(&expected).expect("evict"), None);
        assert!(fs::symlink_metadata(store.cache_path(&expected)).is_err());
    }

    #[test]
    fn local_store_hit_reuses_existing_store_path_without_network() {
        let dir = TestDir::new("local");
        let fake_store = dir.path.join("store");
        let expected = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let store_path = source_store_path(&expected).expect("store path");
        let base_name = store_path.to_basename();
        fs::create_dir_all(&fake_store).expect("store dir");
        fs::rename(unpack_tree(&dir, TREE), fake_store.join(&base_name)).expect("seed store path");

        let flake_root = dir.path.join("flake");
        fs::create_dir_all(&flake_root).expect("flake root");
        let mut config = InputStoreConfig::new(dir.path.join("cache"), &flake_root);
        config.network = NetworkPolicy::Offline;
        config.local_store_dir = Some(fake_store.clone());
        config.verify_local_store_hits = true;
        let store = InputStore::new(config).expect("store");
        let source = tarball_source("https://example.invalid/never.tar.gz".to_owned(), expected);
        let hit = store.materialize(&source, FlakeMode::Flake).expect("local hit");
        assert_eq!(hit.origin, MaterializeOrigin::LocalStore);
        assert_eq!(hit.path, fake_store.join(&base_name));
        assert_eq!(hit.out_path, store_path);

        let other = NarHash::from_digest([7u8; 32]);
        let miss =
            store.materialize(&tarball_source("https://example.invalid/x.tar.gz".to_owned(), other), FlakeMode::Flake);
        assert!(matches!(miss, Err(InputStoreError::NetworkDisabled { .. })));
    }

    #[test]
    fn path_inputs_resolve_contained_and_verify_hash() {
        let dir = TestDir::new("path");
        let store = offline_store(&dir);
        let flake_root = dir.path.join("flake");
        fs::rename(unpack_tree(&dir, TREE), flake_root.join("sub")).expect("seed sub");
        let expected = NarHash::parse(TREE_NAR_HASH).expect("hash");
        let path_source = |path: &str, nar_hash: Option<NarHash>| LockedSource {
            spec: SourceSpec::Path(PathSpec {
                path: LockPath::new(path).expect("path"),
            }),
            nar_hash,
            last_modified: None,
            dir: None,
        };

        let ok = store.materialize(&path_source("./sub", Some(expected)), FlakeMode::Flake).expect("path input");
        assert_eq!(ok.origin, MaterializeOrigin::LocalPath);
        assert_eq!(ok.path, fs::canonicalize(flake_root.join("sub")).expect("canonical"));
        assert_eq!(ok.out_path, source_store_path(&expected).expect("store path"));

        let unhashed = store.materialize(&path_source("sub/../sub", None), FlakeMode::Flake).expect("unhashed path");
        assert_eq!(unhashed.nar_hash, expected);

        let wrong = store.materialize(&path_source("./sub", Some(NarHash::from_digest([1u8; 32]))), FlakeMode::Flake);
        assert!(matches!(wrong, Err(InputStoreError::NarHashMismatch { .. })));

        let escape = store.materialize(&path_source("../cache", None), FlakeMode::Flake);
        assert!(matches!(escape, Err(InputStoreError::PathEscapesRoot { .. })));
    }

    #[test]
    fn unsupported_inputs_fail_closed() {
        let dir = TestDir::new("unsupported");
        let store = offline_store(&dir);
        let zip = dir.path.join("x.zip");
        fs::write(&zip, b"PK\x03\x04rest").expect("write zip");
        let source = tarball_source(format!("file://{}", zip.display()), NarHash::from_digest([2u8; 32]));
        let error = store.materialize(&source, FlakeMode::Flake).expect_err("zip rejected");
        assert!(matches!(error, InputStoreError::UnsupportedArchive { format: "zip", .. }), "{error}");

        let missing_hash = LockedSource {
            nar_hash: None,
            ..source
        };
        assert!(matches!(
            store.materialize(&missing_hash, FlakeMode::Flake),
            Err(InputStoreError::MissingNarHash { .. })
        ));
    }

    #[test]
    fn unpack_limit_is_enforced() {
        let dir = TestDir::new("limit");
        let dest = dir.path.join("unpack");
        let error = unpack_tar_archive(io::Cursor::new(tar_gz(TREE)), &dest, "test", 64).expect_err("limit enforced");
        assert!(matches!(error, InputStoreError::UnpackedTooLarge { limit: 64, .. }), "{error}");
    }

    #[test]
    fn unpack_supports_zstd_and_xz_archives() {
        let dir = TestDir::new("zstd-xz");
        let raw_gz = tar_gz(TREE);
        let mut raw_tar = Vec::new();
        flate2::read::MultiGzDecoder::new(io::Cursor::new(&raw_gz))
            .read_to_end(&mut raw_tar)
            .expect("gunzip");
        let zst_bytes = zstd::stream::encode_all(io::Cursor::new(&raw_tar), 1).expect("zstd encode");
        let mut xz_bytes = Vec::new();
        xz2::read::XzEncoder::new(io::Cursor::new(&raw_tar), 1)
            .read_to_end(&mut xz_bytes)
            .expect("xz encode");

        let gz_root = unpack_tree(&dir, TREE);
        let zst_root = unpack_tar_archive(io::Cursor::new(zst_bytes), &dir.path.join("zst"), "test.tar.zst", u64::MAX)
            .expect("unpack zstd");
        let xz_root = unpack_tar_archive(io::Cursor::new(xz_bytes), &dir.path.join("xz"), "test.tar.xz", u64::MAX)
            .expect("unpack xz");
        let expected = nar_hash_path(&gz_root).expect("hash gz");
        assert_eq!(nar_hash_path(&zst_root).expect("hash zst"), expected);
        assert_eq!(nar_hash_path(&xz_root).expect("hash xz"), expected);
    }

    #[test]
    fn join_contained_rejects_escapes() {
        let base = Path::new("/base");
        assert_eq!(join_contained_from(base, Path::new(""), Path::new("./a/../b")), Some(PathBuf::from("/base/b")));
        assert_eq!(join_contained_from(base, Path::new(""), Path::new("..")), None);
        assert_eq!(join_contained_from(base, Path::new(""), Path::new("a/../../x")), None);
        assert_eq!(
            join_contained_from(base, Path::new("packages/sub"), Path::new("../common")),
            Some(PathBuf::from("/base/packages/common"))
        );
        assert_eq!(join_contained_from(base, Path::new("packages/sub"), Path::new("../../../outside")), None);
    }

    #[test]
    fn forge_urls_match_fetch_tree_layout() {
        let forge = ForgeSpec {
            owner: crate::flake_lock::RepoSegment::new("NixOS").expect("owner"),
            repo: crate::flake_lock::RepoSegment::new("nixpkgs").expect("repo"),
            rev: crate::flake_lock::GitRev::new("52384ab5581a4487b62c549eef95cf7ba7e8bad5").expect("rev"),
            host: None,
            git_ref: None,
        };
        assert_eq!(
            forge_archive_url(SourceKind::GitHub, &forge).as_deref(),
            Some("https://github.com/NixOS/nixpkgs/archive/52384ab5581a4487b62c549eef95cf7ba7e8bad5.tar.gz")
        );
        assert_eq!(
            forge_archive_url(SourceKind::GitLab, &forge).as_deref(),
            Some(
                "https://gitlab.com/api/v4/projects/NixOS%2Fnixpkgs/repository/archive.tar.gz?sha=52384ab5581a4487b62c549eef95cf7ba7e8bad5"
            )
        );
        assert_eq!(forge_archive_url(SourceKind::Tarball, &forge), None);
    }

    fn run_test_git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=tester",
                "-c",
                "user.email=tester@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .expect("spawn git");
        assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Creates a bare git repository with two commits and returns
    /// `(bare_path, first_rev, second_rev, second_tree_nar_hash)`.
    fn create_test_bare_git_repo(dir: &TestDir) -> (PathBuf, GitRev, GitRev, NarHash) {
        let work = dir.path.join("git-work");
        let bare = dir.path.join("remote.git");
        fs::create_dir_all(&work).expect("work dir");
        fs::create_dir_all(&bare).expect("bare dir");
        run_test_git(&bare, &["init", "--bare", "-q"]);
        run_test_git(&work, &["init", "-q"]);

        fs::write(work.join("hello.txt"), b"v1\n").expect("write v1");
        run_test_git(&work, &["add", "hello.txt"]);
        run_test_git(&work, &["commit", "-q", "-m", "first"]);
        let first_rev = GitRev::new(run_test_git(&work, &["rev-parse", "HEAD"])).expect("first rev");

        fs::write(work.join("hello.txt"), b"v2\n").expect("write v2");
        fs::create_dir_all(work.join("sub")).expect("sub dir");
        fs::write(work.join("sub/data.txt"), b"payload\n").expect("write sub");
        run_test_git(&work, &["add", "."]);
        run_test_git(&work, &["commit", "-q", "-m", "second"]);
        let second_rev = GitRev::new(run_test_git(&work, &["rev-parse", "HEAD"])).expect("second rev");

        run_test_git(&work, &["remote", "add", "origin", bare.to_str().expect("utf-8 bare")]);
        run_test_git(&work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

        // Compute the expected NAR hash of the clean working tree without `.git`.
        let expected_tree = dir.path.join("expected-tree");
        fs::create_dir_all(expected_tree.join("sub")).expect("expected dir");
        fs::write(expected_tree.join("hello.txt"), b"v2\n").expect("write expected v2");
        fs::write(expected_tree.join("sub/data.txt"), b"payload\n").expect("write expected sub");
        let nar_hash = nar_hash_path(&expected_tree).expect("expected nar hash");

        (bare, first_rev, second_rev, nar_hash)
    }

    #[test]
    fn ingest_file_enforces_max_unpacked_bytes_and_file_url_policy() {
        let dir = TestDir::new("file-limits");
        let flake_root = dir.path.join("flake");
        fs::create_dir_all(&flake_root).expect("flake root");

        let payload = dir.path.join("flat.bin");
        let bytes = vec![b'x'; 256];
        fs::write(&payload, &bytes).expect("write payload");
        let expected = nar_hash_path(&payload).expect("hash flat file");
        let file_url = format!("file://{}", payload.display());
        let flat_source = LockedSource {
            spec: SourceSpec::File(ArchiveSpec {
                url: SourceUrl::new(file_url.clone()).expect("url"),
                rev: None,
            }),
            nar_hash: Some(expected),
            last_modified: None,
            dir: None,
        };

        // Bounded flat-file ingest rejects files larger than max_unpacked_bytes.
        let mut tight_config = InputStoreConfig::new(dir.path.join("cache-tight"), &flake_root);
        tight_config.local_store_dir = None;
        tight_config.network = NetworkPolicy::Online(HttpLimits {
            max_unpacked_bytes: 64,
            ..HttpLimits::default()
        });
        let tight_store = InputStore::new(tight_config).expect("tight store");
        let err = tight_store
            .materialize(&flat_source, FlakeMode::PlainSource)
            .expect_err("oversized flat file must fail");
        assert!(matches!(err, InputStoreError::UnpackedTooLarge { limit: 64, .. }), "{err}");
        assert_eq!(fs::read_dir(&tight_store.config().cache_root).expect("list").count(), 0);

        // Policy `allow_absolute_path_inputs = false` rejects file:// URLs consistently.
        let mut restricted_config = InputStoreConfig::new(dir.path.join("cache-restricted"), &flake_root);
        restricted_config.local_store_dir = None;
        restricted_config.network = NetworkPolicy::Offline;
        restricted_config.allow_absolute_path_inputs = false;
        let restricted_store = InputStore::new(restricted_config).expect("restricted store");
        let err = restricted_store
            .materialize(&flat_source, FlakeMode::PlainSource)
            .expect_err("file:// rejected when absolute paths disallowed");
        assert!(matches!(err, InputStoreError::AbsolutePathRejected { .. }), "{err}");
        let git_err = restricted_store
            .fetch_git_tree(&GitFetchRequest {
                url: file_url.clone(),
                ..GitFetchRequest::default()
            })
            .expect_err("git file:// rejected when absolute paths disallowed");
        assert!(matches!(git_err, InputStoreError::AbsolutePathRejected { .. }), "{git_err}");

        // Within limits and allowed policy, flat file verifies and caches cleanly.
        let ok_store = offline_store(&dir);
        let materialized = ok_store.materialize(&flat_source, FlakeMode::PlainSource).expect("flat ok");
        assert_eq!(materialized.origin, MaterializeOrigin::Fetched);
        assert_eq!(fs::read(&materialized.path).expect("read cached"), bytes);
    }

    #[test]
    fn git_fetch_materializes_caches_verifies_hash_and_respects_offline() {
        let dir = TestDir::new("git-fetch");
        let (bare, first_rev, second_rev, expected_hash) = create_test_bare_git_repo(&dir);
        let file_url = format!("file://{}", bare.display());
        let store = offline_store(&dir);

        // 1. Materialize a locked SourceSpec::Git input and verify exact narHash + stripped .git.
        let locked_git = LockedSource {
            spec: SourceSpec::Git(crate::flake_lock::GitSpec {
                url: SourceUrl::new(file_url.clone()).expect("url"),
                rev: second_rev.clone(),
                git_ref: Some(GitRef::new("refs/heads/main").expect("ref")),
                rev_count: Some(2),
                submodules: false,
                shallow: false,
            }),
            nar_hash: Some(expected_hash),
            last_modified: Some(1_700_000_000),
            dir: None,
        };
        let fetched = store.materialize(&locked_git, FlakeMode::PlainSource).expect("materialize git");
        assert_eq!(fetched.origin, MaterializeOrigin::Fetched);
        assert_eq!(fetched.nar_hash, expected_hash);
        assert_eq!(fetched.out_path, source_store_path(&expected_hash).expect("store path"));
        assert!(!fetched.path.join(".git").exists(), ".git must be stripped before hashing");
        assert_eq!(fs::read_to_string(fetched.path.join("hello.txt")).expect("hello"), "v2\n");

        // 2. Direct fetch_git_tree on the earlier commit (non-tip, fallback path) with full history.
        let earlier = store
            .fetch_git_tree(&GitFetchRequest {
                url: bare.to_string_lossy().into_owned(),
                rev: Some(first_rev.clone()),
                git_ref: Some(GitRef::new("refs/heads/main").expect("ref")),
                name: Some("custom-git".to_owned()),
                shallow: false,
                ..GitFetchRequest::default()
            })
            .expect("fetch first rev");
        assert_eq!(earlier.origin, MaterializeOrigin::Fetched);
        assert_eq!(earlier.rev, Some(first_rev.clone()));
        assert_eq!(earlier.rev_count, Some(1));
        assert_eq!(earlier.last_modified, Some(1_700_000_000));
        assert_eq!(earlier.out_path.name(), "custom-git");
        assert_eq!(fs::read_to_string(earlier.path.join("hello.txt")).expect("v1"), "v1\n");

        // 3. narHash mismatch fails closed without publishing into cache.
        let wrong_hash = NarHash::from_digest([9u8; 32]);
        let mismatch = store
            .fetch_git_tree(&GitFetchRequest {
                url: file_url.clone(),
                rev: Some(second_rev.clone()),
                nar_hash: Some(wrong_hash),
                shallow: true,
                ..GitFetchRequest::default()
            })
            .expect_err("wrong narHash must fail");
        assert!(matches!(mismatch, InputStoreError::NarHashMismatch { expected, .. } if expected == wrong_hash));
        assert!(fs::symlink_metadata(store.cache_path(&wrong_hash)).is_err());

        // 4. Delete bare repo: both pinned narHash and rev-indexed cache hits work without git!
        fs::remove_dir_all(&bare).expect("delete bare repo");
        let cached = store.materialize(&locked_git, FlakeMode::PlainSource).expect("cache hit");
        assert_eq!(cached.origin, MaterializeOrigin::Cache);
        assert_eq!(cached.path, fetched.path);

        let rev_cached = store
            .fetch_git_tree(&GitFetchRequest {
                url: "https://example.invalid/offline-hit.git".to_owned(),
                rev: Some(first_rev),
                shallow: false,
                ..GitFetchRequest::default()
            })
            .expect("rev-indexed cache hit works offline");
        assert_eq!(rev_cached.origin, MaterializeOrigin::Cache);
        assert_eq!(rev_cached.rev_count, Some(1));

        // 5. Offline rejection on uncached remote git URL.
        let offline_miss = store
            .fetch_git_tree(&GitFetchRequest {
                url: "https://example.invalid/uncached.git".to_owned(),
                rev: Some(GitRev::new("1111111111111111111111111111111111111111").expect("rev")),
                ..GitFetchRequest::default()
            })
            .expect_err("remote git must fail offline on cache miss");
        assert!(
            matches!(offline_miss, InputStoreError::NetworkDisabled {
                kind: SourceKind::Git,
                ..
            }),
            "{offline_miss}"
        );

        // 6. Non-http/https/ssh/git/file schemes and option-injection URLs fail closed.
        for bad_url in [
            "ftp://example.invalid/repo.git",
            "ext::sh -c id",
            "--upload-pack=evil",
            "file://relative/repo.git",
            "relative/path/repo",
        ] {
            let rejected = store
                .fetch_git_tree(&GitFetchRequest {
                    url: bad_url.to_owned(),
                    ..GitFetchRequest::default()
                })
                .expect_err("unsupported scheme must fail closed");
            assert!(matches!(rejected, InputStoreError::UnsupportedUrl { .. }), "{bad_url}: {rejected}");
        }
    }

    #[test]
    fn submodule_protocol_args_hardens_remote_file_and_offline_transports() {
        let remote = GitEndpoint::Remote {
            url: "https://example.invalid/repo.git".to_owned(),
        };
        let local = GitEndpoint::Local {
            path: PathBuf::from("/tmp/repo"),
            url: "file:///tmp/repo".to_owned(),
        };

        let remote_online = submodule_protocol_args(&remote, NetworkPolicy::Online(HttpLimits::default()));
        assert!(remote_online.contains(&"protocol.file.allow=never"), "{remote_online:?}");
        assert!(!remote_online.contains(&"protocol.file.allow=always"), "{remote_online:?}");
        assert!(!remote_online.contains(&"protocol.http.allow=never"), "{remote_online:?}");

        let local_offline = submodule_protocol_args(&local, NetworkPolicy::Offline);
        assert!(local_offline.contains(&"protocol.file.allow=always"), "{local_offline:?}");
        for blocked in [
            "protocol.http.allow=never",
            "protocol.https.allow=never",
            "protocol.ssh.allow=never",
            "protocol.git.allow=never",
        ] {
            assert!(local_offline.contains(&blocked), "missing {blocked}: {local_offline:?}");
        }

        let remote_offline = submodule_protocol_args(&remote, NetworkPolicy::Offline);
        assert!(remote_offline.contains(&"protocol.file.allow=never"), "{remote_offline:?}");
        assert!(remote_offline.contains(&"protocol.https.allow=never"), "{remote_offline:?}");
    }

    #[test]
    fn offline_local_git_submodule_blocks_network_protocols_while_allowing_local_submodules() {
        let dir = TestDir::new("git-submodules-policy");
        let store = offline_store(&dir);

        // Create a local child repo to use as a submodule.
        let sub_repo = dir.path.join("child");
        fs::create_dir_all(&sub_repo).expect("child dir");
        run_test_git(&sub_repo, &["init", "-q"]);
        fs::write(sub_repo.join("sub.txt"), b"from-submodule\n").expect("write sub.txt");
        run_test_git(&sub_repo, &["add", "sub.txt"]);
        run_test_git(&sub_repo, &["commit", "-q", "-m", "sub init"]);
        let sub_url = format!("file://{}", sub_repo.display());

        // 1. Local parent with local file:// submodule works offline and strips nested `.git`.
        let parent_local = dir.path.join("parent-local");
        fs::create_dir_all(&parent_local).expect("parent_local dir");
        run_test_git(&parent_local, &["init", "-q"]);
        run_test_git(&parent_local, &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "sub",
        ]);
        run_test_git(&parent_local, &["commit", "-q", "-m", "add local sub"]);

        let local_fetched = store
            .fetch_git_tree(&GitFetchRequest {
                url: format!("file://{}", parent_local.display()),
                submodules: true,
                ..GitFetchRequest::default()
            })
            .expect("offline local submodule fetch should succeed");
        assert_eq!(fs::read_to_string(local_fetched.path.join("sub/sub.txt")).expect("sub file"), "from-submodule\n");
        assert!(!local_fetched.path.join(".git").exists());
        assert!(!local_fetched.path.join("sub/.git").exists());

        // 2. Local parent with an http:// submodule is blocked offline before any TCP connection.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");

        let parent_http = dir.path.join("parent-http");
        fs::create_dir_all(&parent_http).expect("parent_http dir");
        run_test_git(&parent_http, &["init", "-q"]);
        run_test_git(&parent_http, &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "sub",
        ]);
        run_test_git(&parent_http, &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.sub.url",
            &format!("http://{addr}/sub.git"),
        ]);
        run_test_git(&parent_http, &["add", ".gitmodules"]);
        run_test_git(&parent_http, &["commit", "-q", "-m", "point submodule to http"]);

        let err = store
            .fetch_git_tree(&GitFetchRequest {
                url: format!("file://{}", parent_http.display()),
                submodules: true,
                ..GitFetchRequest::default()
            })
            .expect_err("offline http submodule must fail closed");
        assert!(matches!(err, InputStoreError::Git { .. }), "{err}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
            "git must not open a network connection when protocol.http.allow=never"
        );
    }

    #[test]
    fn subflake_dir_parent_resolves_relative_path_child_and_rejects_escaping_dir() {
        let dir = TestDir::new("subflake-dir");
        let store = offline_store(&dir);
        let flake_root = dir.path.join("flake");
        let sub_dir = flake_root.join("monorepo/packages/sub");
        let helper_dir = sub_dir.join("helper");
        fs::create_dir_all(&helper_dir).expect("create helper dir");
        fs::write(sub_dir.join("flake.nix"), "{ outputs = _: {}; }\n").expect("write sub flake");
        fs::write(helper_dir.join("data.txt"), "nested-helper\n").expect("write helper data");

        let mono_hash = nar_hash_path(&flake_root.join("monorepo")).expect("hash monorepo").to_sri();
        let helper_hash = nar_hash_path(&helper_dir).expect("hash helper").to_sri();

        let lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "helper": "helper" }},
      "locked": {{ "type": "path", "path": "./monorepo", "dir": "packages/sub", "narHash": "{mono_hash}" }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{helper_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        );
        let lock = FlakeLock::parse(&lock_json).expect("parse lock");
        let helper = store.materialize_node(&lock, "helper").expect("materialize child relative to subflake dir");
        assert_eq!(helper.path, fs::canonicalize(&helper_dir).expect("canonical helper"));
        assert_eq!(helper.nar_hash_sri(), helper_hash);

        // Escaping `dir` values must fail closed with PathEscapesRoot.
        for bad_dir in ["../escape", "/etc", "packages/../../escape"] {
            let bad_source = LockedSource {
                spec: SourceSpec::Path(PathSpec {
                    path: LockPath::new("./monorepo").expect("path"),
                }),
                nar_hash: Some(NarHash::parse(&mono_hash).expect("hash")),
                last_modified: None,
                dir: Some(LockPath::new(bad_dir).expect("bad dir")),
            };
            let err = store.materialize(&bad_source, FlakeMode::Flake).expect_err("escaping dir must fail");
            assert!(matches!(err, InputStoreError::PathEscapesRoot { .. }), "{bad_dir}: {err}");
        }
    }

    #[test]
    fn unpack_supports_multi_stream_xz_archive() {
        let dir = TestDir::new("xz-multi");
        let raw_gz = tar_gz(TREE);
        let mut raw_tar = Vec::new();
        flate2::read::MultiGzDecoder::new(io::Cursor::new(&raw_gz))
            .read_to_end(&mut raw_tar)
            .expect("gunzip");
        // Split the tar payload into two concatenated independent xz streams.
        let mid = raw_tar.len() / 2;
        let mut multi_xz = Vec::new();
        xz2::read::XzEncoder::new(io::Cursor::new(&raw_tar[..mid]), 1)
            .read_to_end(&mut multi_xz)
            .expect("xz part 1");
        xz2::read::XzEncoder::new(io::Cursor::new(&raw_tar[mid..]), 1)
            .read_to_end(&mut multi_xz)
            .expect("xz part 2");

        let root = unpack_tar_archive(io::Cursor::new(multi_xz), &dir.path.join("xz-multi"), "multi.tar.xz", u64::MAX)
            .expect("multi-stream xz unpack");
        assert_eq!(nar_hash_path(&root).expect("hash").to_sri(), TREE_NAR_HASH);
    }

    fn create_symlink_portable(link_path: &Path, target: &str) {
        let mut sym_nar = Vec::new();
        nix_archive::nar::encode_tree(&mut sym_nar, &nix_archive::nar::Node::Symlink {
            target: target.as_bytes(),
        })
        .expect("encode symlink nar");
        nix_archive::nar::restore_path(&sym_nar, link_path).expect("restore symlink");
    }

    #[test]
    fn tree_zero_fetch_fallback_unsets_partial_clone_config_and_uses_no_filter() {
        let dir = TestDir::new("tree-zero-fallback");
        let (bare, _first_rev, second_rev, _expected_hash) = create_test_bare_git_repo(&dir);
        // Simulate a forge that advertises partial-clone support (`blob:none` only)
        // and actively rejects `--filter=tree:0`.
        run_test_git(&bare, &["config", "uploadpack.allowFilter", "true"]);
        run_test_git(&bare, &["config", "uploadpackfilter.tree.allow", "false"]);
        run_test_git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let file_url = format!("file://{}", bare.display());

        let assert_partial_config_unset = |repo: &Path| {
            for key in [
                "remote.origin.promisor",
                "remote.origin.partialclonefilter",
                "extensions.partialclone",
            ] {
                let output = run_git_output(repo, &["config", "--get", key], &file_url).expect("git config --get");
                assert!(!output.status.success(), "{key} must be unset after fallback");
            }
        };

        // 1. `git_fetch_full` fallback path: exit-status-5 tolerance when keys are absent, followed by
        //    failed `tree:0` attempt that writes `.git/config`, followed by cleanup and `--no-filter`
        //    fallback succeeding.
        let checkout_full = dir.path.join("checkout-full");
        fs::create_dir_all(&checkout_full).expect("checkout-full dir");
        run_git_cmd(&checkout_full, &["init", "-q"], &file_url).expect("init");
        run_git_cmd(&checkout_full, &["remote", "add", "origin", &file_url], &file_url).expect("remote add");
        clear_partial_clone_config(&checkout_full, "origin", &file_url)
            .expect("unsetting absent keys (exit status 5) must succeed");

        // Confirm raw `--filter=tree:0` fails on this server and pollutes `.git/config`.
        let raw_fail = run_git_cmd(
            &checkout_full,
            &["fetch", "--no-tags", "--filter=tree:0", "origin", "refs/heads/main"],
            &file_url,
        );
        assert!(raw_fail.is_err(), "server must reject tree:0");
        assert_eq!(
            git_stdout_trimmed(&checkout_full, &["config", "--get", "remote.origin.partialclonefilter"], &file_url)
                .expect("partialclonefilter persisted"),
            "tree:0"
        );
        assert_eq!(
            git_stdout_trimmed(&checkout_full, &["config", "--get", "remote.origin.promisor"], &file_url)
                .expect("promisor persisted"),
            "true"
        );

        git_fetch_full(&checkout_full, "origin", &["refs/heads/main"], &file_url, PartialFetchMode::TreeZero)
            .expect("git_fetch_full must fall back cleanly via --no-filter");
        assert_partial_config_unset(&checkout_full);
        assert_eq!(
            git_stdout_trimmed(&checkout_full, &["rev-parse", "FETCH_HEAD"], &file_url).expect("rev-parse"),
            second_rev.as_str()
        );
        assert_eq!(
            git_stdout_trimmed(&checkout_full, &["rev-list", "--count", "FETCH_HEAD"], &file_url).expect("rev-list"),
            "2"
        );

        // 2. `fetch_and_checkout_git` rev-fetch fallback path with `GitEndpoint::Remote` (enabling
        //    `PartialFetchMode::TreeZero`).
        let checkout_rev = dir.path.join("checkout-rev");
        fs::create_dir_all(&checkout_rev).expect("checkout-rev dir");
        run_git_cmd(&checkout_rev, &["init", "-q"], &file_url).expect("init rev");
        run_git_cmd(&checkout_rev, &["remote", "add", "origin", &file_url], &file_url).expect("remote add rev");
        let remote_endpoint = GitEndpoint::Remote { url: file_url.clone() };
        let req = GitFetchRequest {
            url: file_url.clone(),
            rev: Some(second_rev.clone()),
            shallow: false,
            nar_hash: None,
            ..GitFetchRequest::default()
        };
        fetch_and_checkout_git(&checkout_rev, &remote_endpoint, &req)
            .expect("fetch_and_checkout_git must fall back cleanly after tree:0 rejection");
        assert_partial_config_unset(&checkout_rev);
        let (resolved_rev, rev_count, _) = read_checked_out_git_meta(&checkout_rev, &req).expect("read meta");
        assert_eq!(resolved_rev, second_rev);
        assert_eq!(rev_count, Some(2));
        assert_eq!(fs::read_to_string(checkout_rev.join("hello.txt")).expect("read hello"), "v2\n");
    }

    #[test]
    fn symlinked_locked_dir_escaping_parent_root_fails_closed_with_path_escapes_root() {
        let dir = TestDir::new("locked-dir-symlink-escape");
        let store = offline_store(&dir);
        let flake_root = dir.path.join("flake");

        // External target outside `flake_root/monorepo`.
        let outside_dir = dir.path.join("outside");
        let outside_helper = outside_dir.join("helper");
        fs::create_dir_all(&outside_helper).expect("create outside helper");
        fs::write(outside_helper.join("secret.txt"), "top-secret\n").expect("write secret");
        let outside_helper_hash = nar_hash_path(&outside_helper).expect("hash outside helper").to_sri();

        // Create `monorepo/packages/escape -> <outside_dir>` plus a legitimate in-bounds symlink.
        let monorepo = flake_root.join("monorepo");
        let real_sub = monorepo.join("packages/real_sub");
        let real_helper = real_sub.join("helper");
        fs::create_dir_all(&real_helper).expect("create real helper");
        fs::write(real_helper.join("ok.txt"), "contained\n").expect("write ok");
        create_symlink_portable(&monorepo.join("packages/escape"), &outside_dir.to_string_lossy());
        create_symlink_portable(&monorepo.join("packages/in_bounds"), "real_sub");

        let mono_hash = nar_hash_path(&monorepo).expect("hash monorepo").to_sri();
        let real_helper_hash = nar_hash_path(&real_helper).expect("hash real helper").to_sri();

        // 1. Direct path parent with symlinked `locked.dir -> <outside_dir>` fails closed.
        let escape_lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "helper": "helper" }},
      "locked": {{ "type": "path", "path": "./monorepo", "dir": "packages/escape", "narHash": "{mono_hash}" }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{outside_helper_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        );
        let escape_lock = FlakeLock::parse(&escape_lock_json).expect("parse escape lock");
        let child_err = store
            .materialize_node(&escape_lock, "helper")
            .expect_err("child path under symlinked escaping locked.dir must fail closed");
        assert!(matches!(child_err, InputStoreError::PathEscapesRoot { .. }), "{child_err}");

        let parent_err = store
            .materialize_node(&escape_lock, "subflake")
            .expect_err("parent with symlinked escaping locked.dir must fail closed");
        assert!(matches!(parent_err, InputStoreError::PathEscapesRoot { .. }), "{parent_err}");

        // 2. Tarball parent containing a symlinked `locked.dir -> <outside_dir>` also fails closed.
        let outside_str = outside_dir.to_string_lossy().into_owned();
        let tarball_entries = [
            Entry::Dir("top/"),
            Entry::Dir("top/packages/"),
            Entry::Link("top/packages/escape", &outside_str),
        ];
        let tar_path = dir.path.join("escaping-parent.tar.gz");
        fs::write(&tar_path, tar_gz(&tarball_entries)).expect("write tarball");
        let unpacked_for_hash = unpack_tree(&dir, &tarball_entries);
        let tar_hash = nar_hash_path(&unpacked_for_hash).expect("hash tarball tree").to_sri();
        let tar_lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "helper": "helper" }},
      "locked": {{ "type": "tarball", "url": "file://{}", "dir": "packages/escape", "narHash": "{tar_hash}" }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{outside_helper_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#,
            tar_path.display()
        );
        let tar_lock = FlakeLock::parse(&tar_lock_json).expect("parse tarball lock");
        let tar_err = store
            .materialize_node(&tar_lock, "helper")
            .expect_err("tarball parent with symlinked escaping locked.dir must fail closed");
        assert!(matches!(tar_err, InputStoreError::PathEscapesRoot { .. }), "{tar_err}");

        // 3. In-bounds symlinked `locked.dir` inside `parent_root` continues to resolve cleanly.
        let ok_lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "helper": "helper" }},
      "locked": {{ "type": "path", "path": "./monorepo", "dir": "packages/in_bounds", "narHash": "{mono_hash}" }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{real_helper_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        );
        let ok_lock = FlakeLock::parse(&ok_lock_json).expect("parse ok lock");
        let helper = store.materialize_node(&ok_lock, "helper").expect("in-bounds symlinked dir resolves");
        assert_eq!(helper.path, fs::canonicalize(&real_helper).expect("canonical real helper"));
    }

    #[test]
    fn monorepo_subflake_sibling_path_resolves_within_parent_root_and_rejects_escape() {
        let dir = TestDir::new("monorepo-sibling");
        let store = offline_store(&dir);
        let flake_root = dir.path.join("flake");
        let outside_dir = dir.path.join("outside");
        fs::create_dir_all(&outside_dir).expect("create outside dir");
        fs::write(outside_dir.join("secret.txt"), "outside-monorepo\n").expect("write outside");

        let monorepo = flake_root.join("monorepo");
        let sub_dir = monorepo.join("packages/sub");
        let common_dir = monorepo.join("packages/common");
        fs::create_dir_all(&sub_dir).expect("create sub dir");
        fs::create_dir_all(&common_dir).expect("create common dir");
        fs::write(sub_dir.join("flake.nix"), "{ outputs = _: {}; }\n").expect("write sub flake");
        fs::write(common_dir.join("lib.txt"), "shared-sibling\n").expect("write common lib");
        create_symlink_portable(&monorepo.join("packages/evil_link"), &outside_dir.to_string_lossy());

        let mono_hash = nar_hash_path(&monorepo).expect("hash monorepo").to_sri();
        let common_hash = nar_hash_path(&common_dir).expect("hash common").to_sri();
        let outside_hash = nar_hash_path(&outside_dir).expect("hash outside").to_sri();

        // 1. Valid monorepo subflake sibling `../common` stays within `parent_root = monorepo` and
        //    succeeds.
        let lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "common": "common", "escape": "escape", "symlink_escape": "symlink_escape" }},
      "locked": {{ "type": "path", "path": "./monorepo", "dir": "packages/sub", "narHash": "{mono_hash}" }}
    }},
    "common": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "../common", "narHash": "{common_hash}" }}
    }},
    "escape": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "../../../outside", "narHash": "{outside_hash}" }}
    }},
    "symlink_escape": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "../evil_link", "narHash": "{outside_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        );
        let lock = FlakeLock::parse(&lock_json).expect("parse monorepo lock");
        let common = store
            .materialize_node(&lock, "common")
            .expect("monorepo subflake sibling ../common must resolve within parent_root");
        assert_eq!(common.path, fs::canonicalize(&common_dir).expect("canonical common"));
        assert_eq!(common.nar_hash_sri(), common_hash);

        // 2. Climbing past `parent_root` (`../../../outside`) fails closed with PathEscapesRoot.
        let escape_err = store
            .materialize_node(&lock, "escape")
            .expect_err("../../../outside past parent_root must fail closed");
        assert!(matches!(escape_err, InputStoreError::PathEscapesRoot { .. }), "{escape_err}");

        // 3. Sibling symlink pointing outside `parent_root` also fails closed with PathEscapesRoot.
        let sym_err = store
            .materialize_node(&lock, "symlink_escape")
            .expect_err("sibling symlink escaping parent_root must fail closed");
        assert!(matches!(sym_err, InputStoreError::PathEscapesRoot { .. }), "{sym_err}");

        // 4. Tarball parent with `dir = "packages/sub"` also resolves sibling `../common` within unpacked
        //    root.
        let tarball_entries = [
            Entry::Dir("top/"),
            Entry::Dir("top/packages/"),
            Entry::Dir("top/packages/sub/"),
            Entry::File("top/packages/sub/flake.nix", b"{ outputs = _: {}; }\n", 0o644),
            Entry::Dir("top/packages/common/"),
            Entry::File("top/packages/common/lib.txt", b"shared-sibling\n", 0o644),
        ];
        let tar_path = dir.path.join("monorepo.tar.gz");
        fs::write(&tar_path, tar_gz(&tarball_entries)).expect("write monorepo tarball");
        let unpacked_for_hash = unpack_tree(&dir, &tarball_entries);
        let tar_hash = nar_hash_path(&unpacked_for_hash).expect("hash tarball").to_sri();
        let tar_lock_json = format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "subflake": "subflake" }} }},
    "subflake": {{
      "inputs": {{ "common": "common", "escape": "escape" }},
      "locked": {{ "type": "tarball", "url": "file://{}", "dir": "packages/sub", "narHash": "{tar_hash}" }}
    }},
    "common": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "../common", "narHash": "{common_hash}" }}
    }},
    "escape": {{
      "flake": false,
      "parent": ["subflake"],
      "locked": {{ "type": "path", "path": "../../../outside", "narHash": "{outside_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#,
            tar_path.display()
        );
        let tar_lock = FlakeLock::parse(&tar_lock_json).expect("parse tarball monorepo lock");
        let tar_common = store
            .materialize_node(&tar_lock, "common")
            .expect("tarball subflake sibling ../common must resolve");
        assert_eq!(tar_common.nar_hash_sri(), common_hash);
        assert_eq!(fs::read_to_string(tar_common.path.join("lib.txt")).expect("read sibling"), "shared-sibling\n");
        let tar_escape_err = store
            .materialize_node(&tar_lock, "escape")
            .expect_err("tarball subflake ../../../outside must fail closed");
        assert!(matches!(tar_escape_err, InputStoreError::PathEscapesRoot { .. }), "{tar_escape_err}");
    }

    #[test]
    fn regular_file_locked_dir_fails_closed_even_when_flake_is_false() {
        let dir = TestDir::new("locked-dir-file");
        let store = offline_store(&dir);
        let flake_root = dir.path.join("flake");
        let monorepo = flake_root.join("mono");
        fs::create_dir_all(&monorepo).expect("create mono dir");
        fs::write(monorepo.join("README.md"), "# not a directory\n").expect("write README.md");
        create_symlink_portable(&monorepo.join("readme-link"), "README.md");
        let mono_hash = nar_hash_path(&monorepo).expect("hash mono");

        for bad_dir in ["README.md", "readme-link"] {
            let source = LockedSource {
                spec: SourceSpec::Path(PathSpec {
                    path: LockPath::new("./mono").expect("path"),
                }),
                nar_hash: Some(mono_hash),
                last_modified: None,
                dir: Some(LockPath::new(bad_dir).expect("dir")),
            };
            let err = store
                .materialize(&source, FlakeMode::PlainSource)
                .expect_err("regular-file locked.dir must fail closed even for flake = false");
            assert!(
                matches!(err, InputStoreError::Io { ref source, .. } if source.kind() == io::ErrorKind::NotADirectory),
                "{bad_dir}: expected NotADirectory, got {err}"
            );
        }
    }

    #[test]
    fn multi_step_tree_zero_fallback_clears_partialclone_extension_and_refetches_promisor_trees() {
        let dir = TestDir::new("promisor-multi-step");
        let bare = dir.path.join("bare.git");
        let work = dir.path.join("work");
        fs::create_dir_all(&bare).expect("bare dir");
        fs::create_dir_all(&work).expect("work dir");
        run_test_git(&bare, &["init", "--bare", "-q"]);
        run_test_git(&work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("a.txt"), "from-main\n").expect("write a.txt");
        run_test_git(&work, &["add", "a.txt"]);
        run_test_git(&work, &["commit", "-q", "-m", "main commit"]);

        run_test_git(&work, &["checkout", "-q", "-b", "other"]);
        fs::write(work.join("b.txt"), "from-other\n").expect("write b.txt");
        run_test_git(&work, &["add", "b.txt"]);
        run_test_git(&work, &["commit", "-q", "-m", "other commit"]);
        let other_rev = GitRev::new(
            String::from_utf8_lossy(
                &Command::new("git")
                    .arg("-C")
                    .arg(&work)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .expect("rev-parse")
                    .stdout,
            )
            .trim(),
        )
        .expect("valid other rev");
        let file_url = format!("file://{}", bare.display());
        run_test_git(&work, &["remote", "add", "origin", &file_url]);
        run_test_git(&work, &["push", "-q", "origin", "main", "other"]);

        // Step 1: Server initially permits `tree:0`; first fetch creates a tree-less `.promisor` pack for
        // `main`.
        run_test_git(&bare, &["config", "uploadpack.allowFilter", "true"]);
        run_test_git(&bare, &["config", "uploadpackfilter.tree.allow", "true"]);

        let checkout = dir.path.join("checkout");
        fs::create_dir_all(&checkout).expect("checkout dir");
        run_git_cmd(&checkout, &["init", "-q"], &file_url).expect("init");
        run_git_cmd(&checkout, &["remote", "add", "origin", &file_url], &file_url).expect("remote add");
        git_fetch_full(&checkout, "origin", &["refs/heads/main"], &file_url, PartialFetchMode::TreeZero)
            .expect("initial tree:0 fetch of main succeeds");
        assert!(has_promisor_pack(&checkout), "initial tree:0 fetch must create a .promisor pack");

        // Explicitly set `extensions.partialclone = origin` (as written by git partial-clone setups)
        // to verify `clear_partial_clone_config` cleans it up on fallback.
        run_git_cmd(&checkout, &["config", "extensions.partialclone", "origin"], &file_url)
            .expect("set extensions.partialclone");

        // Step 2: Subsequent fetch rejects `tree:0`; fallback must clear all partial-clone keys
        // (including `extensions.partialclone`) and pass `--no-filter --refetch` so trees omitted
        // in Step 1 are downloaded and not stranded at checkout time.
        run_test_git(&bare, &["config", "uploadpackfilter.tree.allow", "false"]);
        git_fetch_full(
            &checkout,
            "origin",
            &["+refs/heads/*:refs/remotes/origin/*", "+refs/tags/*:refs/tags/*"],
            &file_url,
            PartialFetchMode::TreeZero,
        )
        .expect("multi-step fallback must refetch missing promisor trees cleanly");

        for key in [
            "remote.origin.promisor",
            "remote.origin.partialclonefilter",
            "extensions.partialclone",
        ] {
            let output = run_git_output(&checkout, &["config", "--get", key], &file_url).expect("git config --get");
            assert!(!output.status.success(), "{key} must be unset after fallback");
        }

        run_git_cmd(&checkout, &["checkout", "-q", "--detach", other_rev.as_str()], &file_url)
            .expect("checkout of other branch sharing main's blobs must succeed without promisor");
        assert_eq!(fs::read_to_string(checkout.join("a.txt")).expect("read a.txt"), "from-main\n");
        assert_eq!(fs::read_to_string(checkout.join("b.txt")).expect("read b.txt"), "from-other\n");
        assert_eq!(git_stdout_trimmed(&checkout, &["rev-list", "--count", "HEAD"], &file_url).expect("rev-list"), "2");
    }
}
