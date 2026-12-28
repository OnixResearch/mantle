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
//!    `.tar.gz` (stripping a single top-level directory, as Nix's tarball fetcher does), NAR-hashed
//!    with `nix_compat::nar::writer` + `sha2`, verified fail-closed against `narHash`, and
//!    atomically renamed into the cache.
//!
//! `path` inputs resolve against the flake root (or their `parent` input),
//! canonicalized and containment-checked, and are NAR-hashed in place.
//! `git` inputs have no pure-Rust fetcher here; they are served from tiers 1–2
//! only and otherwise fail with [`InputStoreError::Unsupported`].

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nix_derivation::CAHash;
use nix_derivation::NixHash as DrvNixHash;
use nix_derivation::StorePath;

use crate::flake_lock::FlakeLock;
use crate::flake_lock::FlakeLockError;
use crate::flake_lock::ForgeSpec;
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
    /// Only the cache, the local Nix store, `file://` archives, and `path`
    /// inputs are consulted.
    Offline,
    /// HTTP(S) archive fetches are allowed within these limits.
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

// ---------------------------------------------------------------------------
// Pure helpers: store paths, URLs, NAR hashing
// ---------------------------------------------------------------------------

/// Nix-compatible store path of a recursive (NAR) SHA-256 fixed-output source
/// with no references. Uses `nix-derivation` (real SHA-256), not the vendored
/// nix-compat store-path helpers, which are BLAKE3-patched and would not match
/// Nix or cache.nixos.org.
pub fn source_store_path(nar_hash: &NarHash) -> Result<StorePath, InputStoreError> {
    let content_address = CAHash::Nar(DrvNixHash::Sha256(*nar_hash.digest()));
    nix_derivation::store_path::build_ca_path(SOURCE_NAME, &content_address, std::iter::empty(), false).map_err(
        |error| InputStoreError::StorePath {
            nar_hash: *nar_hash,
            message: error.to_string(),
        },
    )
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

/// Lexically normalizes `relative` under `base`, rejecting any `..` that would
/// climb above `base` and any absolute/prefix component.
fn join_contained(base: &Path, relative: &Path) -> Option<PathBuf> {
    let mut joined = base.to_path_buf();
    let mut depth = 0usize;
    for component in relative.components() {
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
        Box::new(xz2::read::XzDecoder::new(io::Cursor::new(prefix).chain(reader)))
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
        self.materialize_with_base(source, mode.is_flake(), &self.flake_root)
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
        let base = match (&source.spec, node.parent.as_deref()) {
            (SourceSpec::Path(_), Some(parent)) if !parent.is_empty() => {
                let parent_key = lock.resolve_input_path(parent)?;
                if parent_key == lock.root_key() {
                    self.flake_root.clone()
                } else {
                    self.materialize_node_at_depth(lock, parent_key.as_str(), depth + 1)?.path
                }
            }
            _ => self.flake_root.clone(),
        };
        self.materialize_with_base(source, FlakeMode::of_node(node).is_flake(), &base)
    }

    fn materialize_with_base(
        &self,
        source: &LockedSource,
        is_flake: bool,
        base: &Path,
    ) -> Result<MaterializedInput, InputStoreError> {
        let kind = source.kind();
        let spec_path = match &source.spec {
            SourceSpec::Path(path) => return self.materialize_path(path, source, is_flake, base),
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
            SourceSpec::Git(_) => {
                return Err(InputStoreError::Unsupported {
                    kind,
                    reason: "no pure-Rust git fetcher; not present in the cache or local Nix store",
                });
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
        base: &Path,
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
            let canonical_base = fs::canonicalize(base).map_err(io_error("canonicalizing path base", base))?;
            let lexical =
                join_contained(&canonical_base, requested).ok_or_else(|| InputStoreError::PathEscapesRoot {
                    path: requested.to_path_buf(),
                    root: canonical_base.clone(),
                })?;
            let canonical = fs::canonicalize(&lexical).map_err(io_error("canonicalizing path input", &lexical))?;
            // Symlinks inside the base must not lead outside it either.
            if !canonical.starts_with(&canonical_base) {
                return Err(InputStoreError::PathEscapesRoot {
                    path: canonical,
                    root: canonical_base,
                });
            }
            canonical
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
        let Some(store_dir) = self.config.local_store_dir.as_ref() else {
            return Ok(None);
        };
        let candidate = store_dir.join(source_store_path(nar_hash)?.to_basename());
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(None);
        }
        if self.config.verify_local_store_hits && nar_hash_path(&candidate)? != *nar_hash {
            return Ok(None);
        }
        Ok(Some(candidate))
    }

    fn new_staging(&self, nar_hash: &NarHash) -> Result<StagingDir, InputStoreError> {
        let sequence = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".staging-{}-{}-{sequence}", nar_hash.to_dir_name(), std::process::id());
        let path = self.config.cache_root.join(name);
        fs::create_dir(&path).map_err(io_error("creating staging directory", &path))?;
        Ok(StagingDir { path })
    }

    fn open_url(&self, kind: SourceKind, url: &str) -> Result<(Box<dyn Read>, u64), InputStoreError> {
        if let Some(local) = url.strip_prefix("file://") {
            let path = Path::new(local);
            if !path.is_absolute() {
                return Err(InputStoreError::UnsupportedUrl { url: url.to_owned() });
            }
            let file = fs::File::open(path).map_err(io_error("opening archive", path))?;
            let limits = self.agent.as_ref().map(|(_, limits)| *limits).unwrap_or_default();
            return Ok((Box::new(file), limits.max_unpacked_bytes));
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
        let (reader, _) = self.open_url(kind, url.as_str())?;
        self.ingest_file(reader, url.as_str(), nar_hash)
    }

    /// Stores, verifies, and publishes a flat `file` input (fail-closed).
    fn ingest_file(&self, mut reader: impl Read, origin: &str, nar_hash: &NarHash) -> Result<PathBuf, InputStoreError> {
        let staging = self.new_staging(nar_hash)?;
        let target = staging.path.join(SOURCE_NAME);
        let mut file = fs::File::create(&target).map_err(io_error("creating", &target))?;
        io::copy(&mut reader, &mut file).map_err(|error| InputStoreError::Http {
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
        assert_eq!(join_contained(base, Path::new("./a/../b")), Some(PathBuf::from("/base/b")));
        assert_eq!(join_contained(base, Path::new("..")), None);
        assert_eq!(join_contained(base, Path::new("a/../../x")), None);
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
}
