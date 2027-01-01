//! Lazy on-demand metadata + demand-paged store engine (`mantle-lazy-store`),
//! supporting `/mantle/store` natively alongside `/nix/store` compatibility.
//!
//! Large closures (e.g. ~127 store paths for `fastfetch`) normally pay the full NAR
//! download cost before the first byte of the root binary can execute. This module splits
//! substitution into two phases:
//!
//! 1. **Metadata-only hydration** ([`hydrate_lazy_closure_metadata`]): a BFS over transitive
//!    `References:` using ONLY `/nix-cache-info`, `/<hash>.narinfo`, and `/<hash>.ls` (~1–5 KiB per
//!    path, zero `.nar` downloads). Every `.narinfo` is Ed25519-verified against the configured
//!    trusted keys before it is admitted, and the verified `.narinfo` + `.ls` documents are
//!    persisted atomically into `metadata_cache_dir` so a later process (e.g. a FUSE mount daemon)
//!    can reload them without touching the network.
//! 2. **Demand paging** ([`LazyStoreBackend`]): pure metadata operations (`lookup`, `getattr`,
//!    `readdir`, `readlink`) are answered from an in-memory [`LazyInodeTable`] built from the `.ls`
//!    listings, with zero network I/O. Only when a regular file's bytes are actually read does the
//!    backend materialize the single owning store path: it checks `host_store_root`, then
//!    `user_store_dir`, and otherwise downloads exactly that path's NAR, verifies
//!    `FileSize`/`FileHash` (when advertised) plus the signed `NarSize`/`NarHash`, extracts it into
//!    a private staging directory, and atomically renames it to `user_store_dir/<base>`. Concurrent
//!    reads of the same store path coalesce on a per-path [`tokio::sync::OnceCell`], so at most one
//!    NAR download happens per path.
//!
//! The FUSE wiring itself (`mantle store lazy-mount`) lives in the CLI layer; this module
//! exposes inode-shaped primitives ([`LAZY_ROOT_INODE`], [`LazyAttr`], [`LazyDirEntry`]) plus
//! [`check_fuse_available`] and [`render_lazy_mount_plan`] so that layer stays thin.
//!
//! Known gap: `cache.nixos.org` serves `.ls` documents with `Content-Encoding: br`; this crate
//! has no Brotli decoder dependency yet, so such listings are rejected with an explicit error
//! (gzip/zstd/xz/bzip2 content encodings are decoded).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::BufRead;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use nix_compat::narinfo::NarInfo;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use reqwest::StatusCode;
use sha2::Digest as _;
use sha2::Sha256;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::OnceCell;
use url::Url;

use crate::Error;
use crate::nar_listing::NAR_LISTING_VERSION;
use crate::nar_listing::NarListingNode;
use crate::pull::DEFAULT_NIX_CACHE_PRIORITY;
use crate::pull::NIX_CACHE_INFO_FILE_NAME;
use crate::pull::PullOptions;
use crate::pull::build_http_pull_client;
use crate::pull::decoded_nar_reader;
use crate::pull::normalize_http_cache_base_url;
use crate::pull::parse_nix_cache_info;
use crate::pull::resolve_relative_nar_url;
use crate::pull::validate_http_cache_url;
use crate::pull::validate_store_dir_compatibility;
use crate::pull::verify_narinfo_signatures;

/// Error type returned by the lazy store engine (alias of the crate-wide store error).
pub type StoreError = Error;

/// FUSE root inode number (`FUSE_ROOT_ID`); its children are the lazily hydrated store paths.
pub const LAZY_ROOT_INODE: u64 = 1;

/// Maximum accepted `.narinfo` document size.
pub const MAX_LAZY_NARINFO_BYTES: u64 = 1_048_576;

/// Maximum accepted (decoded) `.ls` listing document size.
pub const MAX_LAZY_LISTING_BYTES: u64 = 64 * 1_048_576;

/// Maximum accepted `nix-cache-info` document size.
const MAX_NIX_CACHE_INFO_BYTES: u64 = 64 * 1024;

/// Maximum number of store paths a single lazy hydration may discover.
pub const MAX_LAZY_CLOSURE_PATHS: usize = 250_000;

/// Maximum number of concurrent `.narinfo` + `.ls` fetches during lazy metadata hydration.
pub const MAX_HYDRATE_CONCURRENCY: usize = 16;

/// Number of concurrent `.narinfo` + `.ls` fetches during hydration (alias of
/// [`MAX_HYDRATE_CONCURRENCY`]).
pub const LAZY_HYDRATION_CONCURRENCY: usize = MAX_HYDRATE_CONCURRENCY;

/// Number of concurrent NAR materializations during background prefetch.
pub const LAZY_PREFETCH_CONCURRENCY: usize = 4;

/// Maximum directory depth accepted in `.ls` listings and NAR extraction.
const MAX_LAZY_TREE_DEPTH: usize = 256;

/// Maximum nodes accepted from a single `.ls` listing.
const MAX_LAZY_LISTING_NODES: usize = 1_000_000;

/// Nix canonical store mtime (seconds since epoch).
const NIX_STORE_MTIME_SECS: i64 = 1;

const NARINFO_SUFFIX: &str = ".narinfo";
const LISTING_SUFFIX: &str = ".ls";
const ORIGIN_SUFFIX: &str = ".origin";

// ── Configuration & metadata types ─────────────────────────────────────────

/// Configuration for metadata-only hydration and demand-paged materialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyStoreConfig {
    /// Logical store directory used for fingerprints and `StoreDir:` checks (e.g. `/mantle/store`
    /// or `/nix/store`).
    pub store_dir: String,
    /// Read-only host store root checked first (e.g. `/mantle/store` or `/nix/store`); paths
    /// present here are skipped.
    pub host_store_root: PathBuf,
    /// Writable per-user store root where demand-paged NARs are extracted (`<dir>/<base>`).
    pub user_store_dir: PathBuf,
    /// Directory where verified `.narinfo` + `.ls` (+ `.origin`) metadata is persisted.
    pub metadata_cache_dir: PathBuf,
    /// Substituter URLs (`https://`, loopback/LAN `http://`, `file://`, or local directories).
    pub substituters: Vec<String>,
    /// Trusted Ed25519 keys in Nix `name:base64` form. Empty means nothing is trusted (fail
    /// closed).
    pub trusted_public_keys: Vec<String>,
    /// Whether callers should warm all lazy paths in the background after mounting.
    pub prefetch_background: bool,
}

impl LazyStoreConfig {
    fn normalized_store_dir(&self) -> Result<String, Error> {
        crate::store_prefix::normalize_store_root(&self.store_dir).map(str::to_string).map_err(|error| {
            Error::Store(format!("lazy store requires an absolute store_dir, got {:?}: {error}", self.store_dir))
        })
    }

    fn pull_options(&self) -> Result<PullOptions, Error> {
        let mut keys = Vec::with_capacity(self.trusted_public_keys.len());
        for raw in &self.trusted_public_keys {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = VerifyingKey::parse(trimmed)
                .map_err(|error| Error::Store(format!("invalid trusted public key {trimmed:?}: {error}")))?;
            keys.push(key);
        }
        Ok(PullOptions {
            trust_unsigned: false,
            trusted_public_keys: keys,
        })
    }
}

/// One node of a lazily known store path tree, derived from the cache's `.ls` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyInodeEntry {
    Regular {
        size: u64,
        executable: bool,
        /// Byte offset of the file contents inside the uncompressed NAR stream.
        nar_offset: u64,
    },
    Directory {
        children: BTreeMap<String, LazyInodeEntry>,
    },
    Symlink {
        target: String,
    },
}

impl LazyInodeEntry {
    /// Convert a parsed `.ls` listing node, validating entry names and bounding depth/size.
    pub fn from_listing(node: NarListingNode) -> Result<Self, StoreError> {
        let mut budget = MAX_LAZY_LISTING_NODES;
        listing_to_entry(node, 0, &mut budget).map_err(Error::Cache)
    }

    /// Count of nodes (including this one) in the subtree.
    pub fn node_count(&self) -> u64 {
        match self {
            Self::Directory { children } => children.values().fold(1u64, |acc, c| acc.saturating_add(c.node_count())),
            _ => 1,
        }
    }

    /// Sum of regular file sizes in the subtree.
    pub fn total_file_bytes(&self) -> u64 {
        match self {
            Self::Regular { size, .. } => *size,
            Self::Directory { children } => {
                children.values().fold(0u64, |acc, c| acc.saturating_add(c.total_file_bytes()))
            }
            Self::Symlink { .. } => 0,
        }
    }
}

fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

fn listing_to_entry(node: NarListingNode, depth: usize, budget: &mut usize) -> Result<LazyInodeEntry, String> {
    if depth > MAX_LAZY_TREE_DEPTH {
        return Err(format!("NAR listing exceeds maximum depth {MAX_LAZY_TREE_DEPTH}"));
    }
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| format!("NAR listing exceeds maximum node count {MAX_LAZY_LISTING_NODES}"))?;
    Ok(match node {
        NarListingNode::Regular {
            size,
            executable,
            nar_offset,
        } => LazyInodeEntry::Regular {
            size,
            executable,
            nar_offset,
        },
        NarListingNode::Symlink { target } => {
            if target.is_empty() || target.contains('\0') {
                return Err("NAR listing contains an empty or NUL-containing symlink target".to_string());
            }
            LazyInodeEntry::Symlink { target }
        }
        NarListingNode::Directory { entries } => {
            let mut children = BTreeMap::new();
            for (name, child) in entries {
                if !is_valid_entry_name(&name) {
                    return Err(format!("NAR listing contains invalid entry name {name:?}"));
                }
                let converted = listing_to_entry(child, depth + 1, budget)?;
                children.insert(name, converted);
            }
            LazyInodeEntry::Directory { children }
        }
    })
}

/// Verified metadata for one lazily hydrated store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyStorePathMeta {
    /// Store path base name (`<hash>-<name>`).
    pub store_path: String,
    /// `sha256:<nixbase32>` NAR hash from the signed `.narinfo`.
    pub nar_hash: String,
    /// Uncompressed NAR size from the signed `.narinfo`.
    pub nar_size: u64,
    /// Referenced store path base names.
    pub references: Vec<String>,
    /// File tree from the `.ls` listing.
    pub listing: LazyInodeEntry,
    /// Substituter that served this path's metadata (and will serve its NAR on demand).
    pub substituter: String,
    /// Raw verified `.narinfo` text (re-verified before any NAR is fetched).
    pub narinfo_text: String,
}

/// Compile-time lifecycle state of a lazily managed store path entry.
///
/// Makes invalid combinations (such as a materialized entry lacking a local path,
/// or a metadata-only entry claiming a local path) unrepresentable at compile time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyEntryState {
    /// Verified `.narinfo` + `.ls` metadata is available, but NAR bytes have not
    /// yet been materialized locally.
    MetadataOnly {
        nar_hash: String,
        nar_size: u64,
        substituter: String,
    },
    /// A single demand-paged NAR download + verification + extraction is currently
    /// in flight; concurrent readers coalesce on this state.
    Hydrating,
    /// Store path is materialized locally and ready for direct file reads.
    Materialized { local_path: PathBuf },
}

impl LazyEntryState {
    /// Construct the initial metadata-only state from verified metadata.
    pub fn from_meta(meta: &LazyStorePathMeta) -> Self {
        Self::MetadataOnly {
            nar_hash: meta.nar_hash.clone(),
            nar_size: meta.nar_size,
            substituter: meta.substituter.clone(),
        }
    }

    /// Pure transition when demand-paged hydration begins.
    ///
    /// Only valid from [`Self::MetadataOnly`]; already-hydrating or materialized
    /// entries cannot regress.
    pub fn begin_hydration(self) -> Result<Self, Self> {
        match self {
            Self::MetadataOnly { .. } => Ok(Self::Hydrating),
            other => Err(other),
        }
    }

    /// Pure transition when demand-paged materialization completes.
    ///
    /// Only valid from [`Self::Hydrating`].
    pub fn finish_materialization(self, local_path: PathBuf) -> Result<Self, Self> {
        match self {
            Self::Hydrating => Ok(Self::Materialized { local_path }),
            other => Err(other),
        }
    }
}

/// Outcome of [`hydrate_lazy_closure_metadata`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyHydrationReport {
    /// Total distinct store paths visited (`already_local + lazy_hydrated`).
    pub total_paths: u64,
    /// Paths already materialized in `host_store_root` or `user_store_dir` (skipped).
    pub already_local: u64,
    /// Paths whose verified metadata is available for lazy serving.
    pub lazy_hydrated: u64,
    /// Subset of `lazy_hydrated` served from `metadata_cache_dir` without network I/O.
    pub metadata_cache_hits: u64,
    /// Wire bytes of `nix-cache-info`, `.narinfo`, and `.ls` documents fetched.
    pub metadata_bytes_fetched: u64,
    /// NAR bytes fetched during hydration (always 0: hydration never downloads NARs).
    pub nar_bytes_fetched: u64,
    /// Sum of `NarSize` for lazily hydrated paths (download cost deferred until first read).
    pub deferred_nar_bytes: u64,
    /// Wall-clock hydration time in milliseconds.
    pub elapsed_ms: u64,
    /// Base names of already-local paths.
    pub local_paths: Vec<String>,
    /// Verified metadata for every lazily hydrated path, sorted by base name.
    pub paths: Vec<LazyStorePathMeta>,
}

// ── Substituter transport ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum SubstituterTransport {
    Http(Url),
    Directory(PathBuf),
}

#[derive(Debug, Clone)]
struct Substituter {
    label: String,
    transport: SubstituterTransport,
}

fn parse_substituter_transport(raw: &str) -> Result<SubstituterTransport, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Store("lazy store substituter URL is empty".to_string()));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed)
            .map_err(|error| Error::Store(format!("invalid substituter URL {trimmed:?}: {error}")))?;
        validate_http_cache_url(&parsed)?;
        return Ok(SubstituterTransport::Http(normalize_http_cache_base_url(&parsed)));
    }
    let dir = if trimmed.starts_with("file://") {
        let parsed = Url::parse(trimmed)
            .map_err(|error| Error::Store(format!("invalid file:// substituter {trimmed:?}: {error}")))?;
        parsed
            .to_file_path()
            .map_err(|()| Error::Store(format!("file:// substituter cannot be mapped to a local path: {trimmed}")))?
    } else if trimmed.contains("://") {
        return Err(Error::Store(format!("unsupported lazy store substituter scheme: {trimmed}")));
    } else {
        PathBuf::from(trimmed)
    };
    if !dir.is_dir() {
        return Err(Error::Store(format!("local substituter directory does not exist: {}", dir.display())));
    }
    Ok(SubstituterTransport::Directory(dir))
}

struct FetchedBlob {
    body: Vec<u8>,
    wire_bytes: u64,
}

async fn fetch_bounded(
    client: &reqwest::Client,
    transport: &SubstituterTransport,
    relative: &str,
    max_bytes: u64,
) -> Result<Option<FetchedBlob>, String> {
    match transport {
        SubstituterTransport::Directory(root) => {
            let path = root.join(relative);
            match tokio::fs::metadata(&path).await {
                Ok(meta) if meta.len() > max_bytes => Err(format!("{} exceeds {max_bytes} bytes", path.display())),
                Ok(_) => {
                    let body =
                        tokio::fs::read(&path).await.map_err(|error| format!("reading {}: {error}", path.display()))?;
                    let wire_bytes = body.len() as u64;
                    Ok(Some(FetchedBlob { body, wire_bytes }))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("stat {}: {error}", path.display())),
            }
        }
        SubstituterTransport::Http(base) => {
            let url = base.join(relative).map_err(|error| format!("joining {base} with {relative}: {error}"))?;
            let response = client
                .get(url.clone())
                .send()
                .await
                .map_err(|error| format!("requesting {url}: {}", error.without_url()))?;
            if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
                return Ok(None);
            }
            if !response.status().is_success() {
                return Err(format!("requesting {url}: HTTP {}", response.status()));
            }
            if response.content_length().is_some_and(|len| len > max_bytes) {
                return Err(format!("{url} exceeds {max_bytes} bytes"));
            }
            let encoding = response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.try_next().await.map_err(|error| format!("reading {url}: {error}"))? {
                if (body.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                    return Err(format!("{url} exceeds {max_bytes} bytes"));
                }
                body.extend_from_slice(&chunk);
            }
            let wire_bytes = body.len() as u64;
            let body = decode_content_encoding(body, encoding.as_deref(), max_bytes).await?;
            Ok(Some(FetchedBlob { body, wire_bytes }))
        }
    }
}

async fn decode_content_encoding(body: Vec<u8>, encoding: Option<&str>, max_bytes: u64) -> Result<Vec<u8>, String> {
    let normalized = encoding.map(|value| value.trim().to_ascii_lowercase());
    let algorithm = match normalized.as_deref() {
        None | Some("" | "identity") => return Ok(body),
        Some("gzip" | "x-gzip") => "gzip",
        Some("zstd") => "zstd",
        Some("xz") => "xz",
        Some("bzip2" | "x-bzip2") => "bzip2",
        Some(other) => return Err(format!("unsupported Content-Encoding {other:?} for lazy metadata")),
    };
    let decoded = decoded_nar_reader(std::io::Cursor::new(body), Some(algorithm))
        .ok_or_else(|| format!("no decoder for Content-Encoding {algorithm}"))?;
    let mut out = Vec::new();
    decoded
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)
        .await
        .map_err(|error| format!("decoding {algorithm} body: {error}"))?;
    if out.len() as u64 > max_bytes {
        return Err(format!("decoded body exceeds {max_bytes} bytes"));
    }
    Ok(out)
}

async fn preflight_substituters(
    client: &reqwest::Client,
    raw_urls: &[String],
    store_dir: &str,
) -> Result<(Vec<Substituter>, u64), Error> {
    let parsed: Vec<(usize, String, SubstituterTransport)> = raw_urls
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let transport = parse_substituter_transport(raw)?;
            Ok((index, raw.trim().to_string(), transport))
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let probed: Vec<((u32, usize, Substituter), u64)> = futures::stream::iter(parsed)
        .map(|(index, label, transport)| async move {
            let (priority, wire_bytes) =
                match fetch_bounded(client, &transport, NIX_CACHE_INFO_FILE_NAME, MAX_NIX_CACHE_INFO_BYTES).await {
                    Ok(Some(blob)) => {
                        let text = String::from_utf8_lossy(&blob.body);
                        let info = parse_nix_cache_info(&text);
                        if let Some(remote_store_dir) = info.store_dir.as_deref() {
                            validate_store_dir_compatibility(&label, remote_store_dir, store_dir)?;
                        }
                        (info.priority, blob.wire_bytes)
                    }
                    Ok(None) => (DEFAULT_NIX_CACHE_PRIORITY, 0),
                    Err(detail) => {
                        tracing::warn!(substituter = %label, "lazy store nix-cache-info preflight failed: {detail}");
                        (DEFAULT_NIX_CACHE_PRIORITY, 0)
                    }
                };
            Ok::<_, Error>(((priority, index, Substituter { label, transport }), wire_bytes))
        })
        .buffer_unordered(MAX_HYDRATE_CONCURRENCY)
        .try_collect()
        .await?;

    let mut bytes = 0u64;
    let mut sorted: Vec<(u32, usize, Substituter)> = Vec::with_capacity(probed.len());
    for (entry, wire_bytes) in probed {
        bytes = bytes.saturating_add(wire_bytes);
        sorted.push(entry);
    }
    sorted.sort_by_key(|(priority, index, _)| (*priority, *index));
    Ok((sorted.into_iter().map(|(_, _, sub)| sub).collect(), bytes))
}

// ── Narinfo/listing verification ───────────────────────────────────────────

#[derive(Debug)]
enum MetaRejection {
    Parse(String),
    Mismatch(String),
    Untrusted,
}

impl MetaRejection {
    fn render(&self) -> String {
        match self {
            Self::Parse(detail) => format!("parse error: {detail}"),
            Self::Mismatch(detail) => format!("store path mismatch: {detail}"),
            Self::Untrusted => "no trusted signature".to_string(),
        }
    }
}

struct VerifiedNarinfo {
    base: String,
    nar_hash: String,
    nar_size: u64,
    references: Vec<String>,
}

fn verify_narinfo_text(
    text: &str,
    expected_base: Option<&str>,
    store_dir: &str,
    options: &PullOptions,
) -> Result<VerifiedNarinfo, MetaRejection> {
    let narinfo =
        NarInfo::parse_with_store_dir(text, store_dir).map_err(|error| MetaRejection::Parse(error.to_string()))?;
    let base = narinfo.store_path.to_string();
    if let Some(expected) = expected_base
        && expected != base
    {
        return Err(MetaRejection::Mismatch(format!("requested {expected}, got {base}")));
    }
    if !verify_narinfo_signatures(&narinfo, store_dir, options) {
        return Err(MetaRejection::Untrusted);
    }
    Ok(VerifiedNarinfo {
        base,
        nar_hash: format!("sha256:{}", nixbase32::encode(&narinfo.nar_hash)),
        nar_size: narinfo.nar_size,
        references: narinfo.references.iter().map(ToString::to_string).collect(),
    })
}

/// Tolerant wire representation of Nix `.ls` JSON (accepts optional `narOffset`, matching
/// both `cache.nixos.org` / `nar_listing.rs` and `nix_cache_server.rs` listings).
#[derive(Debug, serde::Deserialize)]
struct WireNarListing {
    version: u32,
    root: WireNarListingNode,
}

#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum WireNarListingNode {
    Directory {
        entries: BTreeMap<String, WireNarListingNode>,
    },
    Regular {
        size: u64,
        #[serde(default)]
        executable: bool,
        #[serde(default, rename = "narOffset")]
        nar_offset: u64,
    },
    Symlink {
        target: String,
    },
}

fn wire_listing_to_entry(node: WireNarListingNode, depth: usize, budget: &mut usize) -> Result<LazyInodeEntry, String> {
    if depth > MAX_LAZY_TREE_DEPTH {
        return Err(format!("NAR listing exceeds maximum depth {MAX_LAZY_TREE_DEPTH}"));
    }
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| format!("NAR listing exceeds maximum node count {MAX_LAZY_LISTING_NODES}"))?;
    Ok(match node {
        WireNarListingNode::Regular {
            size,
            executable,
            nar_offset,
        } => LazyInodeEntry::Regular {
            size,
            executable,
            nar_offset,
        },
        WireNarListingNode::Symlink { target } => {
            if target.is_empty() || target.contains('\0') {
                return Err("NAR listing contains an empty or NUL-containing symlink target".to_string());
            }
            LazyInodeEntry::Symlink { target }
        }
        WireNarListingNode::Directory { entries } => {
            let mut children = BTreeMap::new();
            for (name, child) in entries {
                if !is_valid_entry_name(&name) {
                    return Err(format!("NAR listing contains invalid entry name {name:?}"));
                }
                let converted = wire_listing_to_entry(child, depth + 1, budget)?;
                children.insert(name, converted);
            }
            LazyInodeEntry::Directory { children }
        }
    })
}

fn parse_listing_text(bytes: &[u8]) -> Result<LazyInodeEntry, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!(".ls is not UTF-8: {error}"))?;
    let listing: WireNarListing =
        serde_json::from_str(text).map_err(|error| format!("parsing NAR listing JSON: {error}"))?;
    if listing.version != NAR_LISTING_VERSION {
        return Err(format!("unsupported NAR listing version {}, expected {NAR_LISTING_VERSION}", listing.version));
    }
    let mut budget = MAX_LAZY_LISTING_NODES;
    wire_listing_to_entry(listing.root, 0, &mut budget)
}

fn build_meta(
    narinfo_text: String,
    listing_bytes: &[u8],
    substituter: &str,
    expected_base: Option<&str>,
    store_dir: &str,
    options: &PullOptions,
) -> Result<LazyStorePathMeta, String> {
    let verified = verify_narinfo_text(&narinfo_text, expected_base, store_dir, options).map_err(|r| r.render())?;
    let listing = parse_listing_text(listing_bytes)?;
    Ok(LazyStorePathMeta {
        store_path: verified.base,
        nar_hash: verified.nar_hash,
        nar_size: verified.nar_size,
        references: verified.references,
        listing,
        substituter: substituter.to_string(),
        narinfo_text,
    })
}

// ── Metadata cache persistence ─────────────────────────────────────────────

fn write_atomic(dir: &Path, file_name: &str, bytes: &[u8]) -> Result<(), Error> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".lazy-meta-")
        .tempfile_in(dir)
        .map_err(|error| Error::Store(format!("creating temp file in {}: {error}", dir.display())))?;
    tmp.write_all(bytes)
        .map_err(|error| Error::Store(format!("writing temp metadata {file_name}: {error}")))?;
    tmp.persist(dir.join(file_name))
        .map_err(|error| Error::Store(format!("persisting metadata {file_name}: {}", error.error)))?;
    Ok(())
}

fn persist_meta(dir: &Path, hash: &str, meta: &LazyStorePathMeta, listing_bytes: &[u8]) -> Result<(), Error> {
    // `.narinfo` is written last: its presence marks a complete metadata record.
    write_atomic(dir, &format!("{hash}{LISTING_SUFFIX}"), listing_bytes)?;
    write_atomic(dir, &format!("{hash}{ORIGIN_SUFFIX}"), meta.substituter.as_bytes())?;
    write_atomic(dir, &format!("{hash}{NARINFO_SUFFIX}"), meta.narinfo_text.as_bytes())
}

fn load_cached_meta(
    dir: &Path,
    hash: &str,
    expected_base: Option<&str>,
    store_dir: &str,
    options: &PullOptions,
) -> Result<LazyStorePathMeta, String> {
    let read = |suffix: &str| {
        let path = dir.join(format!("{hash}{suffix}"));
        std::fs::read(&path).map_err(|error| format!("reading {}: {error}", path.display()))
    };
    let narinfo_bytes = read(NARINFO_SUFFIX)?;
    let listing_bytes = read(LISTING_SUFFIX)?;
    let origin_bytes = read(ORIGIN_SUFFIX)?;
    let narinfo_text =
        String::from_utf8(narinfo_bytes).map_err(|error| format!("cached narinfo not UTF-8: {error}"))?;
    let origin = String::from_utf8_lossy(&origin_bytes).trim().to_string();
    build_meta(narinfo_text, &listing_bytes, &origin, expected_base, store_dir, options)
}

// ── Hydration ──────────────────────────────────────────────────────────────

struct HydrationCtx {
    client: reqwest::Client,
    substituters: Vec<Substituter>,
    store_dir: String,
    options: PullOptions,
    metadata_cache_dir: PathBuf,
}

struct FetchedPathMeta {
    meta: LazyStorePathMeta,
    wire_bytes: u64,
    from_cache: bool,
}

fn parse_store_path_input(input: &str, store_dir: &str) -> Result<StorePath<String>, Error> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Store(format!("invalid store path {input:?}: empty")));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::Store(format!("invalid store path {input:?}: control character rejected")));
    }
    if trimmed.contains("..") {
        return Err(Error::Store(format!("invalid store path {input:?}: path traversal rejected")));
    }
    if trimmed.contains("//") {
        return Err(Error::Store(format!("invalid store path {input:?}: duplicate slash rejected")));
    }
    let rest = if let Some(stripped) = crate::store_prefix::strip_store_dir_prefix(trimmed, store_dir) {
        stripped
    } else if trimmed.starts_with('/') {
        return Err(Error::Store(format!("{trimmed} is not inside store directory {store_dir}")));
    } else {
        trimmed
    };
    let base = rest.split('/').next().unwrap_or_default();
    StorePath::<String>::from_bytes(base.as_bytes())
        .map_err(|error| Error::Store(format!("invalid store path {input:?}: {error}")))
}

fn local_store_path(config: &LazyStoreConfig, base: &str) -> Option<PathBuf> {
    [&config.host_store_root, &config.user_store_dir]
        .into_iter()
        .filter(|root| !root.as_os_str().is_empty())
        .map(|root| root.join(base))
        .find(|candidate| std::fs::symlink_metadata(candidate).is_ok())
}

async fn fetch_path_metadata(ctx: Arc<HydrationCtx>, path: StorePath<String>) -> Result<FetchedPathMeta, Error> {
    let base = path.to_string();
    let hash = nixbase32::encode(path.digest());

    match load_cached_meta(&ctx.metadata_cache_dir, &hash, Some(&base), &ctx.store_dir, &ctx.options) {
        Ok(meta) => {
            return Ok(FetchedPathMeta {
                meta,
                wire_bytes: 0,
                from_cache: true,
            });
        }
        Err(detail) => tracing::trace!(path = %base, "lazy metadata cache miss: {detail}"),
    }

    let narinfo_name = format!("{hash}{NARINFO_SUFFIX}");
    let listing_name = format!("{hash}{LISTING_SUFFIX}");
    let mut wire_bytes = 0u64;
    let mut problems: Vec<String> = Vec::new();

    for substituter in &ctx.substituters {
        let (narinfo_opt, listing_opt) = match tokio::try_join!(
            fetch_bounded(&ctx.client, &substituter.transport, &narinfo_name, MAX_LAZY_NARINFO_BYTES),
            fetch_bounded(&ctx.client, &substituter.transport, &listing_name, MAX_LAZY_LISTING_BYTES),
        ) {
            Ok(pair) => pair,
            Err(detail) => {
                problems.push(format!("{}: {detail}", substituter.label));
                continue;
            }
        };
        let Some(narinfo_blob) = narinfo_opt else {
            continue;
        };
        wire_bytes = wire_bytes.saturating_add(narinfo_blob.wire_bytes);
        let Ok(narinfo_text) = String::from_utf8(narinfo_blob.body) else {
            problems.push(format!("{}: narinfo is not UTF-8", substituter.label));
            continue;
        };
        if let Err(rejection) = verify_narinfo_text(&narinfo_text, Some(&base), &ctx.store_dir, &ctx.options) {
            problems.push(format!("{}: {}", substituter.label, rejection.render()));
            continue;
        }
        let Some(listing_blob) = listing_opt else {
            problems.push(format!("{}: no .ls listing published", substituter.label));
            continue;
        };
        wire_bytes = wire_bytes.saturating_add(listing_blob.wire_bytes);

        let meta = match build_meta(
            narinfo_text,
            &listing_blob.body,
            &substituter.label,
            Some(&base),
            &ctx.store_dir,
            &ctx.options,
        ) {
            Ok(meta) => meta,
            Err(detail) => {
                problems.push(format!("{}: {detail}", substituter.label));
                continue;
            }
        };
        persist_meta(&ctx.metadata_cache_dir, &hash, &meta, &listing_blob.body)?;
        return Ok(FetchedPathMeta {
            meta,
            wire_bytes,
            from_cache: false,
        });
    }

    let detail = if problems.is_empty() {
        "not found on any substituter".to_string()
    } else {
        problems.join("; ")
    };
    Err(Error::Cache(format!(
        "lazy hydration could not obtain trusted .narinfo + .ls for {}: {detail}",
        path.to_absolute_path_with_prefix(&ctx.store_dir)
    )))
}

/// Hydrate the transitive closure of `roots` using ONLY `nix-cache-info`, `.narinfo`, and `.ls`.
///
/// Roots may be absolute store paths (optionally with a sub-path) or bare `<hash>-<name>` bases.
/// No `.nar` is ever requested. Paths already materialized in `host_store_root` or
/// `user_store_dir` are counted as `already_local` and not traversed further (a materialized
/// store path implies a materialized closure). Previously persisted, still-verifiable metadata
/// in `metadata_cache_dir` is reused without network I/O.
pub async fn hydrate_lazy_closure_metadata(
    roots: &[String],
    config: &LazyStoreConfig,
) -> Result<LazyHydrationReport, StoreError> {
    let started = Instant::now();
    let store_dir = config.normalized_store_dir()?;
    let options = config.pull_options()?;
    if options.trusted_public_keys.is_empty() {
        return Err(Error::Store(
            "lazy hydration requires at least one trusted public key (refusing unsigned metadata)".to_string(),
        ));
    }
    if config.substituters.is_empty() {
        return Err(Error::Store("lazy hydration requires at least one substituter".to_string()));
    }
    std::fs::create_dir_all(&config.metadata_cache_dir).map_err(|error| {
        Error::Store(format!("creating metadata cache dir {}: {error}", config.metadata_cache_dir.display()))
    })?;

    let mut queue: VecDeque<StorePath<String>> = VecDeque::new();
    let mut seen: BTreeSet<[u8; 20]> = BTreeSet::new();
    for root in roots {
        let path = parse_store_path_input(root, &store_dir)?;
        if seen.insert(*path.digest()) {
            queue.push_back(path);
        }
    }

    let mut report = LazyHydrationReport {
        total_paths: 0,
        already_local: 0,
        lazy_hydrated: 0,
        metadata_cache_hits: 0,
        metadata_bytes_fetched: 0,
        nar_bytes_fetched: 0,
        deferred_nar_bytes: 0,
        elapsed_ms: 0,
        local_paths: Vec::new(),
        paths: Vec::new(),
    };

    // Fast path: everything already local means no substituter traffic at all.
    let mut ctx: Option<Arc<HydrationCtx>> = None;

    while !queue.is_empty() {
        let mut wave: Vec<StorePath<String>> = Vec::new();
        while let Some(path) = queue.pop_front() {
            let base = path.to_string();
            if local_store_path(config, &base).is_some() {
                report.already_local = report.already_local.saturating_add(1);
                report.local_paths.push(base);
            } else {
                wave.push(path);
            }
        }
        if wave.is_empty() {
            continue;
        }

        let active_ctx = match ctx.as_ref() {
            Some(existing) => existing,
            None => {
                let client = build_http_pull_client()?;
                let (substituters, preflight_bytes) =
                    preflight_substituters(&client, &config.substituters, &store_dir).await?;
                report.metadata_bytes_fetched = report.metadata_bytes_fetched.saturating_add(preflight_bytes);
                ctx.insert(Arc::new(HydrationCtx {
                    client,
                    substituters,
                    store_dir: store_dir.clone(),
                    options: options.clone(),
                    metadata_cache_dir: config.metadata_cache_dir.clone(),
                }))
            }
        };

        let mut wave_results: Vec<FetchedPathMeta> = futures::stream::iter(wave)
            .map(|path| fetch_path_metadata(Arc::clone(active_ctx), path))
            .buffer_unordered(MAX_HYDRATE_CONCURRENCY)
            .try_collect()
            .await?;
        // Sort wave results deterministically before traversing references so closure
        // discovery order and MAX_LAZY_CLOSURE_PATHS enforcement remain deterministic.
        wave_results.sort_by(|a, b| a.meta.store_path.cmp(&b.meta.store_path));

        for fetched in wave_results {
            report.metadata_bytes_fetched = report.metadata_bytes_fetched.saturating_add(fetched.wire_bytes);
            if fetched.from_cache {
                report.metadata_cache_hits = report.metadata_cache_hits.saturating_add(1);
            }
            for reference in &fetched.meta.references {
                let parsed = StorePath::<String>::from_bytes(reference.as_bytes())
                    .map_err(|error| Error::Cache(format!("invalid reference {reference:?}: {error}")))?;
                if seen.insert(*parsed.digest()) {
                    if seen.len() > MAX_LAZY_CLOSURE_PATHS {
                        return Err(Error::Cache(format!("lazy closure exceeds {MAX_LAZY_CLOSURE_PATHS} store paths")));
                    }
                    queue.push_back(parsed);
                }
            }
            report.lazy_hydrated = report.lazy_hydrated.saturating_add(1);
            report.deferred_nar_bytes = report.deferred_nar_bytes.saturating_add(fetched.meta.nar_size);
            report.paths.push(fetched.meta);
        }
    }

    report.paths.sort_by(|a, b| a.store_path.cmp(&b.store_path));
    report.local_paths.sort();
    report.total_paths = report.already_local.saturating_add(report.lazy_hydrated);
    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(report)
}

// ── Inode table ────────────────────────────────────────────────────────────

/// Kind of a lazily known inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LazyFileKind {
    Directory,
    Regular,
    Symlink,
}

/// Attributes of a lazily known inode (FUSE `getattr`/`lookup` shaped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LazyAttr {
    pub ino: u64,
    pub kind: LazyFileKind,
    /// File size for regular files, target length for symlinks, 0 for directories.
    pub size: u64,
    /// Permission bits (`0o555` dirs/executables, `0o444` files, `0o777` symlinks).
    pub perm: u16,
    pub nlink: u32,
    pub executable: bool,
}

/// One `readdir` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyDirEntry {
    pub ino: u64,
    pub name: String,
    pub kind: LazyFileKind,
}

#[derive(Debug)]
enum InodeNode {
    Directory {
        children: BTreeMap<String, u64>,
    },
    Regular {
        size: u64,
        executable: bool,
        nar_offset: u64,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug)]
struct InodeRecord {
    parent: u64,
    store_index: Option<u32>,
    rel_path: String,
    node: InodeNode,
}

/// Immutable inode table over every lazily hydrated store path (root inode = store directory).
#[derive(Debug)]
pub struct LazyInodeTable {
    records: Vec<InodeRecord>,
    store_bases: Vec<String>,
    store_roots: HashMap<String, u64>,
}

impl LazyInodeTable {
    /// Build the table; inode numbers are assigned deterministically in sorted order.
    pub fn build(metas: &[LazyStorePathMeta]) -> Result<Self, StoreError> {
        let mut sorted: Vec<&LazyStorePathMeta> = metas.iter().collect();
        sorted.sort_by(|a, b| a.store_path.cmp(&b.store_path));

        let mut table = Self {
            records: vec![InodeRecord {
                parent: LAZY_ROOT_INODE,
                store_index: None,
                rel_path: String::new(),
                node: InodeNode::Directory {
                    children: BTreeMap::new(),
                },
            }],
            store_bases: Vec::with_capacity(sorted.len()),
            store_roots: HashMap::with_capacity(sorted.len()),
        };

        let mut root_children = BTreeMap::new();
        for meta in sorted {
            if !is_valid_entry_name(&meta.store_path) {
                return Err(Error::Cache(format!("invalid store path base {:?}", meta.store_path)));
            }
            if table.store_roots.contains_key(&meta.store_path) {
                return Err(Error::Cache(format!("duplicate lazy store path {}", meta.store_path)));
            }
            let store_index = u32::try_from(table.store_bases.len())
                .map_err(|_| Error::Cache("too many lazy store paths for inode table".to_string()))?;
            table.store_bases.push(meta.store_path.clone());
            let ino = table.insert_entry(LAZY_ROOT_INODE, store_index, String::new(), &meta.listing);
            table.store_roots.insert(meta.store_path.clone(), ino);
            root_children.insert(meta.store_path.clone(), ino);
        }
        table.records[0].node = InodeNode::Directory {
            children: root_children,
        };
        Ok(table)
    }

    fn insert_entry(&mut self, parent: u64, store_index: u32, rel_path: String, entry: &LazyInodeEntry) -> u64 {
        let ino = self.records.len() as u64 + 1;
        let node = match entry {
            LazyInodeEntry::Regular {
                size,
                executable,
                nar_offset,
            } => InodeNode::Regular {
                size: *size,
                executable: *executable,
                nar_offset: *nar_offset,
            },
            LazyInodeEntry::Symlink { target } => InodeNode::Symlink { target: target.clone() },
            LazyInodeEntry::Directory { .. } => InodeNode::Directory {
                children: BTreeMap::new(),
            },
        };
        self.records.push(InodeRecord {
            parent,
            store_index: Some(store_index),
            rel_path: rel_path.clone(),
            node,
        });
        if let LazyInodeEntry::Directory { children } = entry {
            let mut child_inos = BTreeMap::new();
            for (name, child) in children {
                let child_rel = if rel_path.is_empty() {
                    name.clone()
                } else {
                    format!("{rel_path}/{name}")
                };
                let child_ino = self.insert_entry(ino, store_index, child_rel, child);
                child_inos.insert(name.clone(), child_ino);
            }
            if let Some(record) = self.record_mut(ino) {
                record.node = InodeNode::Directory { children: child_inos };
            }
        }
        ino
    }

    fn record(&self, ino: u64) -> Option<&InodeRecord> {
        let index = usize::try_from(ino.checked_sub(1)?).ok()?;
        self.records.get(index)
    }

    fn record_mut(&mut self, ino: u64) -> Option<&mut InodeRecord> {
        let index = usize::try_from(ino.checked_sub(1)?).ok()?;
        self.records.get_mut(index)
    }

    fn attr_of(&self, ino: u64, record: &InodeRecord) -> LazyAttr {
        match &record.node {
            InodeNode::Directory { children } => {
                let subdirs = children
                    .values()
                    .filter(|child| self.record(**child).is_some_and(|r| matches!(r.node, InodeNode::Directory { .. })))
                    .count();
                LazyAttr {
                    ino,
                    kind: LazyFileKind::Directory,
                    size: 0,
                    perm: 0o555,
                    nlink: u32::try_from(subdirs.saturating_add(2)).unwrap_or(u32::MAX),
                    executable: true,
                }
            }
            InodeNode::Regular { size, executable, .. } => LazyAttr {
                ino,
                kind: LazyFileKind::Regular,
                size: *size,
                perm: if *executable { 0o555 } else { 0o444 },
                nlink: 1,
                executable: *executable,
            },
            InodeNode::Symlink { target } => LazyAttr {
                ino,
                kind: LazyFileKind::Symlink,
                size: target.len() as u64,
                perm: 0o777,
                nlink: 1,
                executable: false,
            },
        }
    }

    fn kind_of(record: &InodeRecord) -> LazyFileKind {
        match record.node {
            InodeNode::Directory { .. } => LazyFileKind::Directory,
            InodeNode::Regular { .. } => LazyFileKind::Regular,
            InodeNode::Symlink { .. } => LazyFileKind::Symlink,
        }
    }

    /// Total number of inodes (including the root).
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the table only contains the root inode.
    pub fn is_empty(&self) -> bool {
        self.store_bases.is_empty()
    }

    /// Lazily hydrated store path bases, sorted.
    pub fn store_paths(&self) -> &[String] {
        &self.store_bases
    }

    /// Resolve `name` inside directory inode `parent`.
    pub fn lookup(&self, parent: u64, name: &str) -> Option<LazyAttr> {
        let record = self.record(parent)?;
        let InodeNode::Directory { children } = &record.node else {
            return None;
        };
        let child = match name {
            "." => parent,
            ".." => record.parent,
            other => *children.get(other)?,
        };
        self.getattr(child)
    }

    /// Attributes of inode `ino`.
    pub fn getattr(&self, ino: u64) -> Option<LazyAttr> {
        self.record(ino).map(|record| self.attr_of(ino, record))
    }

    /// Entries of directory inode `ino` (sorted by name, without `.`/`..`).
    pub fn readdir(&self, ino: u64) -> Option<Vec<LazyDirEntry>> {
        let InodeNode::Directory { children } = &self.record(ino)?.node else {
            return None;
        };
        Some(
            children
                .iter()
                .filter_map(|(name, child)| {
                    self.record(*child).map(|record| LazyDirEntry {
                        ino: *child,
                        name: name.clone(),
                        kind: Self::kind_of(record),
                    })
                })
                .collect(),
        )
    }

    /// Target of symlink inode `ino`.
    pub fn readlink(&self, ino: u64) -> Option<String> {
        match &self.record(ino)?.node {
            InodeNode::Symlink { target } => Some(target.clone()),
            _ => None,
        }
    }

    /// Resolve `(store_base, rel_path)` to an inode without following symlinks.
    pub fn resolve(&self, store_base: &str, rel_path: &str) -> Option<u64> {
        let mut ino = *self.store_roots.get(store_base)?;
        for component in normalize_rel_path(rel_path)? {
            let InodeNode::Directory { children } = &self.record(ino)?.node else {
                return None;
            };
            ino = *children.get(component)?;
        }
        Some(ino)
    }

    /// `(store_base, rel_path)` location of inode `ino` (`None` for the root inode).
    pub fn location(&self, ino: u64) -> Option<(&str, &str)> {
        let record = self.record(ino)?;
        let index = usize::try_from(record.store_index?).ok()?;
        Some((self.store_bases.get(index)?.as_str(), record.rel_path.as_str()))
    }

    /// `(size, executable, nar_offset)` of regular-file inode `ino`.
    pub fn regular_info(&self, ino: u64) -> Option<(u64, bool, u64)> {
        match self.record(ino)?.node {
            InodeNode::Regular {
                size,
                executable,
                nar_offset,
            } => Some((size, executable, nar_offset)),
            _ => None,
        }
    }
}

fn normalize_rel_path(rel_path: &str) -> Option<Vec<&str>> {
    let mut components = Vec::new();
    for component in rel_path.split('/') {
        match component {
            "" | "." => {}
            ".." => return None,
            other => components.push(other),
        }
    }
    Some(components)
}

// ── Demand-paged backend ───────────────────────────────────────────────────

/// Live telemetry snapshot of a [`LazyStoreBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LazyStoreMetrics {
    /// Metadata operations served from the inode table (zero network I/O).
    pub metadata_hits: u64,
    /// NAR downloads performed (one per materialized store path).
    pub demand_fetches: u64,
    /// Wire bytes downloaded for demand-fetched NARs.
    pub bytes_downloaded: u64,
    /// `NarSize` of lazily hydrated paths that have NOT been fetched.
    pub bytes_avoided_estimate: u64,
    /// `NarSize` sum of demand-fetched paths.
    pub nar_bytes_materialized: u64,
    /// Materializations satisfied by an existing `host_store_root`/`user_store_dir` path.
    pub local_hits: u64,
    /// Callers that waited on another caller's in-flight fetch instead of fetching.
    pub coalesced_waits: u64,
    /// Number of lazily hydrated store paths known to the backend.
    pub lazy_paths: u64,
}

/// Result of a background prefetch task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LazyPrefetchReport {
    pub requested: u64,
    pub materialized: u64,
    pub failed: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct Counters {
    metadata_hits: AtomicU64,
    demand_fetches: AtomicU64,
    bytes_downloaded: AtomicU64,
    nar_bytes_materialized: AtomicU64,
    local_hits: AtomicU64,
    coalesced_waits: AtomicU64,
}

enum EntryLifecycle {
    MetadataOnly,
    Hydrating(Arc<OnceCell<PathBuf>>),
    Materialized(PathBuf),
}

struct BackendInner {
    config: LazyStoreConfig,
    store_dir: String,
    options: PullOptions,
    client: reqwest::Client,
    table: LazyInodeTable,
    metas: HashMap<String, LazyStorePathMeta>,
    entries: Mutex<HashMap<String, EntryLifecycle>>,
    counters: Counters,
    total_lazy_nar_bytes: u64,
}

/// Demand-paged store backend: metadata from `.ls`, bytes from per-path on-demand NAR pulls.
///
/// Cheap to clone (shared `Arc` state).
#[derive(Clone)]
pub struct LazyStoreBackend {
    inner: Arc<BackendInner>,
}

impl std::fmt::Debug for LazyStoreBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyStoreBackend")
            .field("store_dir", &self.inner.store_dir)
            .field("lazy_paths", &self.inner.metas.len())
            .field("inodes", &self.inner.table.len())
            .finish_non_exhaustive()
    }
}

impl LazyStoreBackend {
    /// Build a backend over already verified metadata (e.g. [`LazyHydrationReport::paths`]).
    pub fn new(config: LazyStoreConfig, metas: Vec<LazyStorePathMeta>) -> Result<Self, StoreError> {
        let store_dir = config.normalized_store_dir()?;
        let options = config.pull_options()?;
        let table = LazyInodeTable::build(&metas)?;
        let total_lazy_nar_bytes = metas.iter().fold(0u64, |acc, meta| acc.saturating_add(meta.nar_size));
        let entries: HashMap<String, EntryLifecycle> = metas
            .iter()
            .map(|meta| {
                let state = match local_store_path(&config, &meta.store_path) {
                    Some(local_path) => EntryLifecycle::Materialized(local_path),
                    None => EntryLifecycle::MetadataOnly,
                };
                (meta.store_path.clone(), state)
            })
            .collect();
        let metas = metas.into_iter().map(|meta| (meta.store_path.clone(), meta)).collect();
        Ok(Self {
            inner: Arc::new(BackendInner {
                client: build_http_pull_client()?,
                config,
                store_dir,
                options,
                table,
                metas,
                entries: Mutex::new(entries),
                counters: Counters::default(),
                total_lazy_nar_bytes,
            }),
        })
    }

    /// Build a backend from a hydration report.
    pub fn from_report(config: LazyStoreConfig, report: &LazyHydrationReport) -> Result<Self, StoreError> {
        Self::new(config, report.paths.clone())
    }

    /// Reload every complete, still-verifiable metadata record from `metadata_cache_dir`
    /// (zero network I/O). Records for paths that are now materialized locally are skipped.
    pub fn from_metadata_cache(config: LazyStoreConfig) -> Result<Self, StoreError> {
        let store_dir = config.normalized_store_dir()?;
        let options = config.pull_options()?;
        let dir = &config.metadata_cache_dir;
        let entries = std::fs::read_dir(dir)
            .map_err(|error| Error::Store(format!("reading metadata cache dir {}: {error}", dir.display())))?;
        let mut metas = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| Error::Store(format!("reading {}: {error}", dir.display())))?;
            let file_name = entry.file_name();
            let Some(hash) = file_name.to_str().and_then(|name| name.strip_suffix(NARINFO_SUFFIX)) else {
                continue;
            };
            if hash.starts_with('.') {
                continue;
            }
            match load_cached_meta(dir, hash, None, &store_dir, &options) {
                Ok(meta) => {
                    if local_store_path(&config, &meta.store_path).is_none() {
                        metas.push(meta);
                    }
                }
                Err(detail) => tracing::warn!(hash, "skipping unusable lazy metadata record: {detail}"),
            }
        }
        Self::new(config, metas)
    }

    /// Backend configuration.
    pub fn config(&self) -> &LazyStoreConfig {
        &self.inner.config
    }

    /// Inode table backing metadata operations.
    pub fn table(&self) -> &LazyInodeTable {
        &self.inner.table
    }

    /// Verified metadata of a lazily hydrated path.
    pub fn meta(&self, store_base: &str) -> Option<&LazyStorePathMeta> {
        self.inner.metas.get(store_base)
    }

    /// Current compile-time lifecycle state of `store_base`.
    pub fn entry_state(&self, store_base: &str) -> Option<LazyEntryState> {
        if let Some(local_path) = self.local_path(store_base) {
            return Some(LazyEntryState::Materialized { local_path });
        }
        let meta = self.inner.metas.get(store_base)?;
        let entries = self.inner.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Some(match entries.get(store_base) {
            Some(EntryLifecycle::Materialized(local_path)) => LazyEntryState::Materialized {
                local_path: local_path.clone(),
            },
            Some(EntryLifecycle::Hydrating(_)) => LazyEntryState::Hydrating,
            Some(EntryLifecycle::MetadataOnly) | None => LazyEntryState::from_meta(meta),
        })
    }

    fn hit(&self) {
        self.inner.counters.metadata_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// FUSE `lookup`: zero network I/O.
    pub fn lookup(&self, parent: u64, name: &str) -> Option<LazyAttr> {
        self.hit();
        self.inner.table.lookup(parent, name)
    }

    /// FUSE `getattr`: zero network I/O.
    pub fn getattr(&self, ino: u64) -> Option<LazyAttr> {
        self.hit();
        self.inner.table.getattr(ino)
    }

    /// FUSE `readdir`: zero network I/O.
    pub fn readdir(&self, ino: u64) -> Option<Vec<LazyDirEntry>> {
        self.hit();
        self.inner.table.readdir(ino)
    }

    /// FUSE `readlink`: zero network I/O.
    pub fn readlink(&self, ino: u64) -> Option<String> {
        self.hit();
        self.inner.table.readlink(ino)
    }

    /// Path-based `getattr` (`rel_path` relative to the store path root, `""` = root).
    pub fn stat_path(&self, store_base: &str, rel_path: &str) -> Option<LazyAttr> {
        self.hit();
        let ino = self.inner.table.resolve(store_base, rel_path)?;
        self.inner.table.getattr(ino)
    }

    /// Path-based `readdir`.
    pub fn list_dir(&self, store_base: &str, rel_path: &str) -> Option<Vec<LazyDirEntry>> {
        self.hit();
        let ino = self.inner.table.resolve(store_base, rel_path)?;
        self.inner.table.readdir(ino)
    }

    /// Path-based `readlink`.
    pub fn read_link_path(&self, store_base: &str, rel_path: &str) -> Option<String> {
        self.hit();
        let ino = self.inner.table.resolve(store_base, rel_path)?;
        self.inner.table.readlink(ino)
    }

    /// Existing materialization of `store_base` in `host_store_root` or `user_store_dir`.
    pub fn local_path(&self, store_base: &str) -> Option<PathBuf> {
        local_store_path(&self.inner.config, store_base)
    }

    /// FUSE `read` on a regular-file inode: materializes only the owning store path.
    pub async fn read(&self, ino: u64, offset: u64, len: u64) -> Result<Vec<u8>, StoreError> {
        let (base, rel) = self
            .inner
            .table
            .location(ino)
            .ok_or_else(|| Error::Store(format!("lazy inode {ino} has no store location")))?;
        let (base, rel) = (base.to_string(), rel.to_string());
        self.read_file(&base, &rel, offset, len).await
    }

    /// Read up to `len` bytes at `offset` from `store_base/rel_path`, materializing ONLY that
    /// store path on demand (host store -> user store -> single verified NAR pull).
    pub async fn read_file(
        &self,
        store_base: &str,
        rel_path: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, StoreError> {
        let components = normalize_rel_path(rel_path)
            .ok_or_else(|| Error::Store(format!("refusing '..' in lazy read path {rel_path:?}")))?;
        let relative: PathBuf = components.iter().collect();

        if self.inner.metas.contains_key(store_base) {
            let ino = self
                .inner
                .table
                .resolve(store_base, rel_path)
                .ok_or_else(|| Error::Store(format!("no such file in {store_base}: {rel_path}")))?;
            let (size, _, _) = self
                .inner
                .table
                .regular_info(ino)
                .ok_or_else(|| Error::Store(format!("{store_base}/{rel_path} is not a regular file")))?;
            if offset >= size || len == 0 {
                return Ok(Vec::new());
            }
        }

        let root = self.materialize_on_demand(store_base).await?;
        let file_path = if relative.as_os_str().is_empty() {
            root
        } else {
            root.join(relative)
        };
        tokio::task::spawn_blocking(move || read_file_range(&file_path, offset, len))
            .await
            .map_err(|error| Error::Store(format!("lazy read task failed: {error}")))?
    }

    /// Ensure `store_base` is materialized locally and return its root path.
    ///
    /// Checks `host_store_root`, then `user_store_dir`; otherwise downloads exactly this path's
    /// NAR once (concurrent callers coalesce), verifies signature + hashes, and extracts it
    /// atomically to `user_store_dir/<base>`.
    pub async fn materialize_on_demand(&self, store_base: &str) -> Result<PathBuf, StoreError> {
        if !is_valid_entry_name(store_base) {
            return Err(Error::Store(format!("invalid store path base {store_base:?}")));
        }
        if let Some(existing) = self.local_path(store_base) {
            if self.inner.metas.contains_key(store_base) {
                let mut entries = self.inner.entries.lock().unwrap_or_else(PoisonError::into_inner);
                entries.insert(store_base.to_string(), EntryLifecycle::Materialized(existing.clone()));
            }
            self.inner.counters.local_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(existing);
        }
        if !self.inner.metas.contains_key(store_base) {
            return Err(Error::Store(format!("{store_base} is neither materialized locally nor lazily hydrated")));
        }
        let cell = {
            let mut entries = self.inner.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match entries.get(store_base) {
                Some(EntryLifecycle::Materialized(local_path)) => {
                    self.inner.counters.local_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(local_path.clone());
                }
                Some(EntryLifecycle::Hydrating(existing_cell)) => Arc::clone(existing_cell),
                Some(EntryLifecycle::MetadataOnly) | None => {
                    let cell = Arc::new(OnceCell::new());
                    entries.insert(store_base.to_string(), EntryLifecycle::Hydrating(Arc::clone(&cell)));
                    cell
                }
            }
        };
        let mut initializer_ran = false;
        let inner = Arc::clone(&self.inner);
        let base = store_base.to_string();
        match cell
            .get_or_try_init(|| {
                initializer_ran = true;
                fetch_and_extract(inner, base)
            })
            .await
        {
            Ok(path) => {
                let path = path.clone();
                {
                    let mut entries = self.inner.entries.lock().unwrap_or_else(PoisonError::into_inner);
                    entries.insert(store_base.to_string(), EntryLifecycle::Materialized(path.clone()));
                }
                if !initializer_ran {
                    self.inner.counters.coalesced_waits.fetch_add(1, Ordering::Relaxed);
                }
                Ok(path)
            }
            Err(error) => {
                let mut entries = self.inner.entries.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(EntryLifecycle::Hydrating(existing)) = entries.get(store_base)
                    && Arc::ptr_eq(existing, &cell)
                    && !cell.initialized()
                {
                    entries.insert(store_base.to_string(), EntryLifecycle::MetadataOnly);
                }
                Err(error)
            }
        }
    }

    /// Warm `paths` in the background (bounded concurrency). Returns `None` outside a Tokio
    /// runtime.
    pub fn spawn_background_prefetch(&self, paths: Vec<String>) -> Option<tokio::task::JoinHandle<LazyPrefetchReport>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let backend = self.clone();
        Some(runtime.spawn(async move {
            let requested = paths.len() as u64;
            let results: Vec<(String, Result<PathBuf, Error>)> = futures::stream::iter(paths)
                .map(|path| {
                    let backend = backend.clone();
                    async move {
                        let result = backend.materialize_on_demand(&path).await;
                        (path, result)
                    }
                })
                .buffer_unordered(LAZY_PREFETCH_CONCURRENCY)
                .collect()
                .await;
            let mut report = LazyPrefetchReport {
                requested,
                ..LazyPrefetchReport::default()
            };
            for (path, result) in results {
                match result {
                    Ok(_) => report.materialized = report.materialized.saturating_add(1),
                    Err(error) => report.failed.push((path, error.to_string())),
                }
            }
            report.failed.sort();
            report
        }))
    }

    /// If `prefetch_background` is enabled, warm every lazy path (smallest NARs first).
    pub fn start_configured_prefetch(&self) -> Option<tokio::task::JoinHandle<LazyPrefetchReport>> {
        if !self.inner.config.prefetch_background {
            return None;
        }
        let mut paths: Vec<(&u64, &String)> =
            self.inner.metas.values().map(|meta| (&meta.nar_size, &meta.store_path)).collect();
        paths.sort();
        self.spawn_background_prefetch(paths.into_iter().map(|(_, base)| base.clone()).collect())
    }

    /// Live telemetry snapshot.
    pub fn metrics(&self) -> LazyStoreMetrics {
        let counters = &self.inner.counters;
        let materialized = counters.nar_bytes_materialized.load(Ordering::Relaxed);
        LazyStoreMetrics {
            metadata_hits: counters.metadata_hits.load(Ordering::Relaxed),
            demand_fetches: counters.demand_fetches.load(Ordering::Relaxed),
            bytes_downloaded: counters.bytes_downloaded.load(Ordering::Relaxed),
            bytes_avoided_estimate: self.inner.total_lazy_nar_bytes.saturating_sub(materialized),
            nar_bytes_materialized: materialized,
            local_hits: counters.local_hits.load(Ordering::Relaxed),
            coalesced_waits: counters.coalesced_waits.load(Ordering::Relaxed),
            lazy_paths: self.inner.metas.len() as u64,
        }
    }
}

fn read_file_range(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
    let file =
        std::fs::File::open(path).map_err(|error| Error::Store(format!("opening {}: {error}", path.display())))?;
    let size = file.metadata().map_err(|error| Error::Store(format!("stat {}: {error}", path.display())))?.len();
    if offset >= size {
        return Ok(Vec::new());
    }
    let want = usize::try_from(len.min(size - offset))
        .map_err(|_| Error::Store("lazy read length exceeds address space".to_string()))?;
    let mut buf = vec![0u8; want];
    file.read_exact_at(&mut buf, offset)
        .map_err(|error| Error::Store(format!("reading {}: {error}", path.display())))?;
    Ok(buf)
}

// ── NAR download, verification & extraction ───────────────────────────────

async fn fetch_and_extract(inner: Arc<BackendInner>, base: String) -> Result<PathBuf, Error> {
    if let Some(existing) = local_store_path(&inner.config, &base) {
        inner.counters.local_hits.fetch_add(1, Ordering::Relaxed);
        return Ok(existing);
    }
    let meta = inner.metas.get(&base).ok_or_else(|| Error::Store(format!("{base} is not lazily hydrated")))?;

    // Defense in depth: re-verify the signed narinfo right before trusting its NAR facts.
    let narinfo = NarInfo::parse_with_store_dir(&meta.narinfo_text, &inner.store_dir)
        .map_err(|error| Error::Cache(format!("re-parsing narinfo for {base}: {error}")))?;
    if narinfo.store_path.to_string() != base {
        return Err(Error::Cache(format!("narinfo for {base} names {}", narinfo.store_path)));
    }
    if !verify_narinfo_signatures(&narinfo, &inner.store_dir, &inner.options) {
        return Err(Error::Cache(format!("narinfo for {base} has no trusted signature")));
    }
    let expected_nar_hash = narinfo.nar_hash;
    let expected_nar_size = narinfo.nar_size;
    if meta.nar_hash != format!("sha256:{}", nixbase32::encode(&expected_nar_hash))
        || meta.nar_size != expected_nar_size
    {
        return Err(Error::Cache(format!("lazy metadata for {base} disagrees with its signed narinfo")));
    }
    let compression = match narinfo.compression {
        Some("none" | "") => None,
        other => other,
    };

    let user_store_dir = &inner.config.user_store_dir;
    tokio::fs::create_dir_all(user_store_dir)
        .await
        .map_err(|error| Error::Store(format!("creating {}: {error}", user_store_dir.display())))?;
    let staging = tempfile::Builder::new()
        .prefix(&format!(".lazy-{}-", nixbase32::encode(narinfo.store_path.digest())))
        .tempdir_in(user_store_dir)
        .map_err(|error| Error::Store(format!("creating staging dir in {}: {error}", user_store_dir.display())))?;

    let transport = parse_substituter_transport(&meta.substituter)?;
    let compressed_path = match &transport {
        SubstituterTransport::Http(base_url) => {
            let nar_url = resolve_relative_nar_url(base_url, narinfo.url).map_err(Error::Cache)?;
            let download_path = staging.path().join("nar.download");
            let limit =
                narinfo.file_size.unwrap_or_else(|| expected_nar_size.saturating_mul(2).saturating_add(1 << 20));
            let downloaded = download_to_file(&inner.client, &nar_url, &download_path, limit, &inner.counters).await?;
            if let Some(file_size) = narinfo.file_size
                && downloaded.0 != file_size
            {
                return Err(Error::Cache(format!(
                    "{base}: FileSize mismatch (expected {file_size}, got {})",
                    downloaded.0
                )));
            }
            if let Some(file_hash) = narinfo.file_hash
                && downloaded.1 != file_hash
            {
                return Err(Error::Cache(format!("{base}: FileHash mismatch")));
            }
            download_path
        }
        SubstituterTransport::Directory(root) => {
            if narinfo.url.starts_with('/') || narinfo.url.split('/').any(|c| c == "..") {
                return Err(Error::Cache(format!("unsafe relative NAR path in narinfo: {}", narinfo.url)));
            }
            let source = root.join(narinfo.url);
            let (size, hash) = hash_file(&source).await?;
            inner.counters.bytes_downloaded.fetch_add(size, Ordering::Relaxed);
            if narinfo.file_size.is_some_and(|expected| expected != size)
                || narinfo.file_hash.is_some_and(|expected| expected != hash)
            {
                return Err(Error::Cache(format!("{base}: local NAR FileSize/FileHash mismatch")));
            }
            source
        }
    };

    let nar_path = staging.path().join("nar");
    decompress_and_verify(&compressed_path, compression, &nar_path, expected_nar_size, expected_nar_hash, &base)
        .await?;
    if compressed_path.starts_with(staging.path()) {
        let _ = tokio::fs::remove_file(&compressed_path).await;
    }

    let out_path = staging.path().join("out");
    let extract_nar = nar_path.clone();
    let extract_out = out_path.clone();
    let dirs = tokio::task::spawn_blocking(move || extract_nar_file(&extract_nar, &extract_out))
        .await
        .map_err(|error| Error::Store(format!("NAR extraction task failed: {error}")))??;
    let _ = tokio::fs::remove_file(&nar_path).await;

    let target = user_store_dir.join(&base);
    if let Err(error) = std::fs::rename(&out_path, &target) {
        if std::fs::symlink_metadata(&target).is_err() {
            return Err(Error::Store(format!(
                "atomically publishing {} -> {}: {error}",
                out_path.display(),
                target.display()
            )));
        }
        // Another process published the same (content-addressed) path first; reuse it.
        inner.counters.local_hits.fetch_add(1, Ordering::Relaxed);
        return Ok(target);
    }
    finalize_directories(&target, &dirs)?;

    inner.counters.demand_fetches.fetch_add(1, Ordering::Relaxed);
    inner.counters.nar_bytes_materialized.fetch_add(expected_nar_size, Ordering::Relaxed);
    tracing::debug!(path = %base, nar_size = expected_nar_size, "lazy store materialized path on demand");
    Ok(target)
}

async fn download_to_file(
    client: &reqwest::Client,
    url: &Url,
    dest: &Path,
    limit: u64,
    counters: &Counters,
) -> Result<(u64, [u8; 32]), Error> {
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| Error::Cache(format!("requesting NAR {url}: {}", error.without_url())))?;
    if !response.status().is_success() {
        return Err(Error::Cache(format!("requesting NAR {url}: HTTP {}", response.status())));
    }
    if response.content_length().is_some_and(|len| len > limit) {
        return Err(Error::Cache(format!("NAR {url} exceeds {limit} bytes")));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|error| Error::Store(format!("creating {}: {error}", dest.display())))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) =
        stream.try_next().await.map_err(|error| Error::Cache(format!("reading NAR {url}: {error}")))?
    {
        total = total.saturating_add(chunk.len() as u64);
        if total > limit {
            return Err(Error::Cache(format!("NAR {url} exceeds {limit} bytes")));
        }
        counters.bytes_downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|error| Error::Store(format!("writing {}: {error}", dest.display())))?;
    }
    file.flush().await.map_err(|error| Error::Store(format!("flushing {}: {error}", dest.display())))?;
    Ok((total, hasher.finalize().into()))
}

async fn hash_file(path: &Path) -> Result<(u64, [u8; 32]), Error> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| Error::Cache(format!("opening {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|error| Error::Cache(format!("reading {}: {error}", path.display())))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((total, hasher.finalize().into()))
}

async fn decompress_and_verify(
    source: &Path,
    compression: Option<&str>,
    dest: &Path,
    expected_size: u64,
    expected_hash: [u8; 32],
    base: &str,
) -> Result<(), Error> {
    let file = tokio::fs::File::open(source)
        .await
        .map_err(|error| Error::Store(format!("opening {}: {error}", source.display())))?;
    let mut decoded = decoded_nar_reader(tokio::io::BufReader::new(file), compression)
        .ok_or_else(|| Error::Cache(format!("{base}: unsupported NAR compression {compression:?}")))?;
    let mut out = tokio::fs::File::create(dest)
        .await
        .map_err(|error| Error::Store(format!("creating {}: {error}", dest.display())))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = decoded
            .read(&mut buf)
            .await
            .map_err(|error| Error::Cache(format!("{base}: decompressing NAR: {error}")))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > expected_size {
            return Err(Error::Cache(format!("{base}: NAR exceeds signed NarSize {expected_size}")));
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .await
            .map_err(|error| Error::Store(format!("writing {}: {error}", dest.display())))?;
    }
    out.flush().await.map_err(|error| Error::Store(format!("flushing {}: {error}", dest.display())))?;
    let actual: [u8; 32] = hasher.finalize().into();
    if total != expected_size || actual != expected_hash {
        return Err(Error::Cache(format!(
            "{base}: NAR integrity mismatch (expected size {expected_size} hash {}, got size {total} hash {})",
            nixbase32::encode(&expected_hash),
            nixbase32::encode(&actual)
        )));
    }
    Ok(())
}

/// Extract a verified NAR file into `out`; returns relative paths of created directories.
fn extract_nar_file(nar_path: &Path, out: &Path) -> Result<Vec<PathBuf>, Error> {
    let file = std::fs::File::open(nar_path)
        .map_err(|error| Error::Store(format!("opening {}: {error}", nar_path.display())))?;
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let dyn_reader: &mut (dyn BufRead + Send) = &mut reader;
    let node = nix_compat::nar::reader::open(dyn_reader)
        .map_err(|error| Error::Cache(format!("parsing NAR {}: {error}", nar_path.display())))?;
    let mut dirs = Vec::new();
    extract_node(node, out, out, &mut dirs, 0)
        .map_err(|error| Error::Store(format!("extracting NAR into {}: {error}", out.display())))?;
    Ok(dirs)
}

fn nix_mtime() -> filetime::FileTime {
    filetime::FileTime::from_unix_time(NIX_STORE_MTIME_SECS, 0)
}

fn extract_node(
    node: nix_compat::nar::reader::Node<'_, '_>,
    root: &Path,
    dest: &Path,
    dirs: &mut Vec<PathBuf>,
    depth: usize,
) -> std::io::Result<()> {
    if depth > MAX_LAZY_TREE_DEPTH {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "NAR exceeds maximum depth"));
    }
    match node {
        nix_compat::nar::reader::Node::Symlink { target } => {
            std::os::unix::fs::symlink(OsStr::from_bytes(&target), dest)?;
            filetime::set_symlink_file_times(dest, nix_mtime(), nix_mtime())?;
        }
        nix_compat::nar::reader::Node::File { executable, mut reader } => {
            let file = std::fs::File::create_new(dest)?;
            let mut writer = std::io::BufWriter::new(file);
            reader.copy(&mut writer)?;
            let file = writer.into_inner().map_err(std::io::IntoInnerError::into_error)?;
            let mode = if executable { 0o555 } else { 0o444 };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            drop(file);
            filetime::set_file_times(dest, nix_mtime(), nix_mtime())?;
        }
        nix_compat::nar::reader::Node::Directory(mut dir_reader) => {
            std::fs::create_dir(dest)?;
            let relative = dest.strip_prefix(root).map(Path::to_path_buf).unwrap_or_default();
            dirs.push(relative);
            while let Some(entry) = dir_reader.next()? {
                let nix_compat::nar::reader::Entry { name, node } = entry;
                let child = dest.join(OsStr::from_bytes(name));
                extract_node(node, root, &child, dirs, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn finalize_directories(target: &Path, dirs: &[PathBuf]) -> Result<(), Error> {
    // Deepest first so parent mtimes are not disturbed after being set.
    for relative in dirs.iter().rev() {
        let path = if relative.as_os_str().is_empty() {
            target.to_path_buf()
        } else {
            target.join(relative)
        };
        filetime::set_file_times(&path, nix_mtime(), nix_mtime())
            .map_err(|error| Error::Store(format!("setting mtime on {}: {error}", path.display())))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555))
            .map_err(|error| Error::Store(format!("setting permissions on {}: {error}", path.display())))?;
    }
    Ok(())
}

// ── FUSE helpers for Wave 2 wiring ─────────────────────────────────────────

fn find_fusermount3() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).map(|dir| dir.join("fusermount3")).collect())
        .unwrap_or_default();
    candidates.push(PathBuf::from("/run/wrappers/bin/fusermount3"));
    candidates.push(PathBuf::from("/usr/bin/fusermount3"));
    candidates.push(PathBuf::from("/bin/fusermount3"));
    candidates.into_iter().find(|candidate| {
        std::fs::metadata(candidate).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

/// Whether a FUSE lazy mount is possible: `/dev/fuse` is openable and `fusermount3` is on hand.
pub fn check_fuse_available() -> bool {
    let dev_fuse_ok = std::fs::OpenOptions::new().read(true).open("/dev/fuse").is_ok();
    dev_fuse_ok && find_fusermount3().is_some()
}

/// Human-readable plan for `mantle store lazy-mount` (pass [`check_fuse_available`] result).
pub fn render_lazy_mount_plan(
    config: &LazyStoreConfig,
    report: &LazyHydrationReport,
    mountpoint: &Path,
    fuse_available: bool,
) -> String {
    const MAX_LISTED_PATHS: usize = 64;
    let mut out = String::new();
    let _ = writeln!(out, "mantle lazy-store mount plan");
    let _ = writeln!(out, "  store_dir:           {}", config.store_dir);
    let _ = writeln!(out, "  mountpoint:          {}", mountpoint.display());
    let _ = writeln!(
        out,
        "  fuse:                {}",
        if fuse_available {
            "available (/dev/fuse + fusermount3)"
        } else {
            "UNAVAILABLE (need readable /dev/fuse and fusermount3; falling back to eager pull)"
        }
    );
    let _ = writeln!(out, "  host_store_root:     {}", config.host_store_root.display());
    let _ = writeln!(out, "  user_store_dir:      {}", config.user_store_dir.display());
    let _ = writeln!(out, "  metadata_cache_dir:  {}", config.metadata_cache_dir.display());
    let _ = writeln!(out, "  substituters:        {}", config.substituters.join(" "));
    let _ = writeln!(
        out,
        "  closure:             {} paths ({} lazy, {} already local, {} metadata cache hits)",
        report.total_paths, report.lazy_hydrated, report.already_local, report.metadata_cache_hits
    );
    let _ = writeln!(
        out,
        "  metadata fetched:    {} bytes in {} ms (NAR bytes fetched up front: {})",
        report.metadata_bytes_fetched, report.elapsed_ms, report.nar_bytes_fetched
    );
    let _ = writeln!(out, "  deferred NAR bytes:  {}", report.deferred_nar_bytes);
    let _ = writeln!(out, "  background prefetch: {}", if config.prefetch_background { "on" } else { "off" });
    let _ = writeln!(
        out,
        "  read path:           lazy FUSE view -> user_store_dir -> host_store_root -> single-path NAR pull"
    );
    let _ = writeln!(out, "  paths:");
    let listed = report
        .paths
        .iter()
        .map(|meta| format!("    lazy  {} (nar {} bytes)", meta.store_path, meta.nar_size))
        .chain(report.local_paths.iter().map(|base| format!("    local {base}")));
    let mut count = 0usize;
    for line in listed {
        if count < MAX_LISTED_PATHS {
            let _ = writeln!(out, "{line}");
        }
        count += 1;
    }
    if count > MAX_LISTED_PATHS {
        let _ = writeln!(out, "    ... {} more", count - MAX_LISTED_PATHS);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex as StdMutex;

    use nix_compat::narinfo::SigningKey;
    use snix_castore::B3Digest;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use snix_store::path_info::PathInfo;
    use snix_store::pathinfoservice::PathInfoService as _;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::StoreHandle;
    use crate::nix_cache_server::NixCacheServerConfig;
    use crate::nix_cache_server::NixCacheServerHandle;
    use crate::nix_cache_server::ServeCompression;
    use crate::nix_cache_server::spawn_nix_cache_server;

    fn test_keypair(name: &str, seed: u8) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let public = secret.verifying_key();
        (SigningKey::new(name.to_string(), secret), VerifyingKey::new(name.to_string(), public))
    }

    async fn open_store(dir: &Path) -> Arc<StoreHandle> {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        Arc::new(
            StoreHandle::open(StoreConfig {
                backend: StoreBackend::Snix,
                state_dir,
                output_dir,
                remote_cache_urls: Vec::new(),
                fallback_mode: StoreFallbackMode::Practical,
                store_dir: "/nix/store".to_string(),
                base_state_dirs: Vec::new(),
                source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
            })
            .await
            .unwrap(),
        )
    }

    async fn blob(store: &StoreHandle, bytes: &[u8]) -> B3Digest {
        let mut writer = store.blob_service().open_write().await;
        writer.write_all(bytes).await.unwrap();
        writer.close().await.unwrap()
    }

    fn bin_contents(name: &str) -> Vec<u8> {
        let mut bytes = format!("#!/bin/sh\n# {name}\necho {name}\n").into_bytes();
        bytes.extend(std::iter::repeat_n(b'x', 3000));
        bytes
    }

    fn lib_contents(seed: u8) -> Vec<u8> {
        (0..8192u32).map(|i| (i % 251) as u8 ^ seed).collect()
    }

    struct Package {
        base: String,
        name: String,
        seed: u8,
        nar_size: u64,
    }

    /// Package layout: `bin/<name>` (exe), `lib/lib<seed>.so`, `current -> bin/<name>`.
    async fn put_package(store: &StoreHandle, name: &str, seed: u8, references: Vec<StorePath<String>>) -> Package {
        let bin = bin_contents(name);
        let lib = lib_contents(seed);
        let bin_dir = Directory::try_from_iter([(PathComponent::try_from(name).unwrap(), Node::File {
            digest: blob(store, &bin).await,
            size: bin.len() as u64,
            executable: true,
        })])
        .unwrap();
        let bin_dir_size = bin_dir.size();
        let bin_dir_digest = store.directory_service().put(bin_dir).await.unwrap();
        let lib_dir = Directory::try_from_iter([(
            PathComponent::try_from(format!("lib{seed}.so").as_str()).unwrap(),
            Node::File {
                digest: blob(store, &lib).await,
                size: lib.len() as u64,
                executable: false,
            },
        )])
        .unwrap();
        let lib_dir_size = lib_dir.size();
        let lib_dir_digest = store.directory_service().put(lib_dir).await.unwrap();
        let root_dir = Directory::try_from_iter([
            (PathComponent::try_from("bin").unwrap(), Node::Directory {
                digest: bin_dir_digest,
                size: bin_dir_size,
            }),
            (PathComponent::try_from("current").unwrap(), Node::Symlink {
                target: format!("bin/{name}").as_str().try_into().unwrap(),
            }),
            (PathComponent::try_from("lib").unwrap(), Node::Directory {
                digest: lib_dir_digest,
                size: lib_dir_size,
            }),
        ])
        .unwrap();
        let root_size = root_dir.size();
        let root_digest = store.directory_service().put(root_dir).await.unwrap();
        let node = Node::Directory {
            digest: root_digest,
            size: root_size,
        };
        let mut nar = Vec::new();
        store.render_nar(&node, &mut nar).await.unwrap();
        let mut digest = [seed; 20];
        for (idx, byte) in name.as_bytes().iter().enumerate().take(20) {
            digest[idx] ^= *byte;
        }
        let store_path = StorePath::<String>::from_name_and_digest_fixed(name, digest).unwrap();
        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references,
            nar_sha256: Sha256::digest(&nar).into(),
            nar_size: nar.len() as u64,
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        };
        store.pathinfo_service().put(path_info).await.unwrap();
        Package {
            base: store_path.to_string(),
            name: name.to_string(),
            seed,
            nar_size: nar.len() as u64,
        }
    }

    fn sp(package: &Package) -> StorePath<String> {
        StorePath::<String>::from_bytes(package.base.as_bytes()).unwrap()
    }

    /// Loopback HTTP proxy in front of `nix_cache_server` that records every request target.
    struct CountingProxy {
        addr: SocketAddr,
        log: Arc<StdMutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl CountingProxy {
        async fn spawn(upstream: SocketAddr) -> Self {
            let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let log = Arc::new(StdMutex::new(Vec::new()));
            let task_log = Arc::clone(&log);
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let log = Arc::clone(&task_log);
                    tokio::spawn(proxy_one(stream, upstream, log));
                }
            });
            Self { addr, log, task }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }
    }

    impl Drop for CountingProxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn proxy_one(mut client: TcpStream, upstream: SocketAddr, log: Arc<StdMutex<Vec<String>>>) {
        let mut head = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let Ok(n) = client.read(&mut chunk).await else { return };
            if n == 0 {
                return;
            }
            head.extend_from_slice(&chunk[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if head.len() > 64 * 1024 {
                return;
            }
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let mut parts = text.lines().next().unwrap_or_default().split(' ');
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        log.lock().unwrap().push(target.clone());
        let Ok(mut up) = TcpStream::connect(upstream).await else {
            return;
        };
        let request = format!("{method} {target} HTTP/1.1\r\nHost: {upstream}\r\nConnection: close\r\n\r\n");
        if up.write_all(request.as_bytes()).await.is_err() {
            return;
        }
        let mut response = Vec::new();
        if up.read_to_end(&mut response).await.is_err() {
            return;
        }
        let _ = client.write_all(&response).await;
        let _ = client.shutdown().await;
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        _server: NixCacheServerHandle,
        proxy: CountingProxy,
        verifying_key: VerifyingKey,
        packages: Vec<Package>,
    }

    impl Fixture {
        fn config(&self, keys: Vec<String>) -> LazyStoreConfig {
            LazyStoreConfig {
                store_dir: "/nix/store".to_string(),
                host_store_root: self.root.join("host-store"),
                user_store_dir: self.root.join("user-store"),
                metadata_cache_dir: self.root.join("lazy-meta"),
                substituters: vec![self.proxy.base_url()],
                trusted_public_keys: keys,
                prefetch_background: false,
            }
        }

        fn trusted_config(&self) -> LazyStoreConfig {
            self.config(vec![self.verifying_key.to_string()])
        }

        fn package(&self, name: &str) -> &Package {
            self.packages.iter().find(|p| p.name == name).unwrap()
        }

        fn app(&self) -> &Package {
            self.package("fastfetch-2.30")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            make_tree_writable(&self.root);
        }
    }

    fn make_tree_writable(path: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    make_tree_writable(&entry.path());
                }
            }
        }
    }

    /// 6-path closure: fastfetch -> {glibc, zlib, pciutils, fastfetch-data}; pciutils -> {glibc,
    /// zlib}; zlib -> glibc; fastfetch-data -> hicolor-icons.
    async fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let store = open_store(&root.join("cache-store")).await;
        let (signing_key, verifying_key) = test_keypair("lazy-cache-1", 42);

        let glibc = put_package(&store, "glibc-2.40", 1, vec![]).await;
        let zlib = put_package(&store, "zlib-1.3", 2, vec![sp(&glibc)]).await;
        let icons = put_package(&store, "hicolor-icons-0.18", 3, vec![]).await;
        let data = put_package(&store, "fastfetch-data-2.30", 4, vec![sp(&icons)]).await;
        let pci = put_package(&store, "pciutils-3.13", 5, vec![sp(&glibc), sp(&zlib)]).await;
        let app_refs = vec![sp(&glibc), sp(&zlib), sp(&pci), sp(&data)];
        let app = put_package(&store, "fastfetch-2.30", 6, app_refs).await;

        let server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            priority: 30,
            compression: ServeCompression::Zstd { level: 3 },
            signing_key: Some(signing_key),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        })
        .await
        .unwrap();
        let proxy = CountingProxy::spawn(server.addr()).await;
        std::fs::create_dir_all(root.join("host-store")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            _server: server,
            proxy,
            verifying_key,
            packages: vec![glibc, zlib, icons, data, pci, app],
        }
    }

    fn is_nar_request(target: &str) -> bool {
        target.starts_with("/nar/") || target.ends_with(".nar") || target.contains(".nar.")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lazy_store_metadata_only_hydration_and_single_path_demand_paging() {
        let fx = fixture().await;
        let config = fx.trusted_config();
        let app = fx.app();

        // 1. Metadata-only hydration: ZERO `.nar` requests.
        let report = hydrate_lazy_closure_metadata(&[format!("/nix/store/{}/bin/fastfetch-2.30", app.base)], &config)
            .await
            .unwrap();
        assert_eq!(report.total_paths, 6);
        assert_eq!(report.lazy_hydrated, 6);
        assert_eq!(report.already_local, 0);
        assert_eq!(report.metadata_cache_hits, 0);
        assert_eq!(report.nar_bytes_fetched, 0);
        assert!(report.metadata_bytes_fetched > 0);
        let total_nar: u64 = fx.packages.iter().map(|p| p.nar_size).sum();
        assert_eq!(report.deferred_nar_bytes, total_nar);
        let hydrate_log = fx.proxy.take();
        assert!(hydrate_log.iter().all(|t| !is_nar_request(t)), "hydration fetched a NAR: {hydrate_log:?}");
        assert!(
            hydrate_log.iter().all(|t| t == "/nix-cache-info" || t.ends_with(".narinfo") || t.ends_with(".ls")),
            "unexpected hydration request: {hydrate_log:?}"
        );
        assert_eq!(hydrate_log.iter().filter(|t| t.ends_with(".narinfo")).count(), 6);
        assert_eq!(hydrate_log.iter().filter(|t| t.ends_with(".ls")).count(), 6);
        for package in &fx.packages {
            let hash = package.base.split('-').next().unwrap();
            for suffix in [NARINFO_SUFFIX, LISTING_SUFFIX, ORIGIN_SUFFIX] {
                assert!(config.metadata_cache_dir.join(format!("{hash}{suffix}")).is_file());
            }
        }

        // Re-hydration is served entirely from the persisted metadata cache.
        let again = hydrate_lazy_closure_metadata(std::slice::from_ref(&app.base), &config).await.unwrap();
        assert_eq!(again.metadata_cache_hits, 6);
        assert_eq!(again.paths, report.paths);
        assert!(fx.proxy.take().iter().all(|t| t == "/nix-cache-info"));

        // 2. Backend reloaded from disk; walk every path with lookup/getattr/readdir/readlink.
        let backend = LazyStoreBackend::from_metadata_cache(config.clone()).unwrap();
        let roots = backend.readdir(LAZY_ROOT_INODE).unwrap();
        assert_eq!(roots.len(), 6);
        let mut stack: Vec<u64> = Vec::new();
        for entry in &roots {
            let attr = backend.lookup(LAZY_ROOT_INODE, &entry.name).unwrap();
            assert_eq!(attr.kind, LazyFileKind::Directory);
            stack.push(attr.ino);
        }
        let mut visited = 0usize;
        while let Some(ino) = stack.pop() {
            visited += 1;
            let attr = backend.getattr(ino).unwrap();
            match attr.kind {
                LazyFileKind::Directory => {
                    for child in backend.readdir(ino).unwrap() {
                        let looked = backend.lookup(ino, &child.name).unwrap();
                        assert_eq!(looked.ino, child.ino);
                        stack.push(child.ino);
                    }
                }
                LazyFileKind::Symlink => assert!(backend.readlink(ino).unwrap().starts_with("bin/")),
                LazyFileKind::Regular => assert!(attr.size > 0),
            }
        }
        assert_eq!(visited, 6 * 6, "each package has 6 inodes (root, bin, exe, current, lib, so)");
        for package in &fx.packages {
            let exe = backend.stat_path(&package.base, &format!("bin/{}", package.name)).unwrap();
            assert!(exe.executable);
            assert_eq!(exe.perm, 0o555);
            assert_eq!(exe.size, bin_contents(&package.name).len() as u64);
            let lib = backend.stat_path(&package.base, &format!("lib/lib{}.so", package.seed)).unwrap();
            assert_eq!((lib.size, lib.perm), (8192, 0o444));
            assert_eq!(backend.read_link_path(&package.base, "current").unwrap(), format!("bin/{}", package.name));
            assert_eq!(backend.list_dir(&package.base, "").unwrap().len(), 3);
        }
        let metadata_log = fx.proxy.take();
        assert!(metadata_log.is_empty(), "metadata ops must not touch the network: {metadata_log:?}");
        let metrics = backend.metrics();
        assert!(metrics.metadata_hits > 0);
        assert_eq!(metrics.demand_fetches, 0);
        assert_eq!(metrics.bytes_avoided_estimate, total_nar);

        // 3. Concurrent reads of one binary download ONLY that path's NAR, exactly once.
        let exe_rel = format!("bin/{}", app.name);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let backend = backend.clone();
            let base = app.base.clone();
            let rel = exe_rel.clone();
            handles.push(tokio::spawn(async move { backend.read_file(&base, &rel, 0, 1 << 20).await }));
        }
        let expected = bin_contents(&app.name);
        for handle in handles {
            assert_eq!(handle.await.unwrap().unwrap(), expected);
        }
        let read_log = fx.proxy.take();
        assert_eq!(read_log.len(), 1, "expected exactly one request: {read_log:?}");
        assert!(is_nar_request(&read_log[0]));
        let app_narinfo = NarInfo::parse(&backend.meta(&app.base).unwrap().narinfo_text).unwrap();
        assert_eq!(read_log[0], format!("/{}", app_narinfo.url));

        let metrics = backend.metrics();
        assert_eq!(metrics.demand_fetches, 1);
        assert_eq!(metrics.nar_bytes_materialized, app.nar_size);
        assert_eq!(metrics.bytes_avoided_estimate, total_nar - app.nar_size);
        assert!(metrics.bytes_avoided_estimate > 0);
        assert!(metrics.bytes_downloaded > 0);
        assert!(config.user_store_dir.join(&app.base).join(&exe_rel).is_file());
        for sibling in fx.packages.iter().filter(|p| p.base != app.base) {
            assert!(!config.user_store_dir.join(&sibling.base).exists(), "{} was fetched", sibling.base);
        }
        let mode = std::fs::metadata(config.user_store_dir.join(&app.base).join(&exe_rel))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o555);
        assert_eq!(
            std::fs::read_link(config.user_store_dir.join(&app.base).join("current")).unwrap(),
            PathBuf::from(format!("bin/{}", app.name))
        );

        // Ranged reads + FUSE-style inode reads hit the materialized copy (no new requests).
        let lib_rel = format!("lib/lib{}.so", app.seed);
        let ranged = backend.read_file(&app.base, &lib_rel, 100, 50).await.unwrap();
        assert_eq!(ranged, lib_contents(app.seed)[100..150].to_vec());
        let past_end = backend.read_file(&app.base, &lib_rel, 9000, 10).await.unwrap();
        assert!(past_end.is_empty());
        let exe_ino = backend.table().resolve(&app.base, &exe_rel).unwrap();
        assert_eq!(backend.read(exe_ino, 0, 9).await.unwrap(), b"#!/bin/sh".to_vec());
        assert!(fx.proxy.take().is_empty());
        assert!(backend.read_file(&app.base, "../etc/passwd", 0, 1).await.is_err());
        assert_eq!(backend.metrics().demand_fetches, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_store_skips_local_paths_and_background_prefetch_warms_rest() {
        let fx = fixture().await;
        let config = fx.trusted_config();
        let icons = fx.package("hicolor-icons-0.18");
        let icons_hash = icons.base.split('-').next().unwrap().to_string();
        let host_icons = config.host_store_root.join(&icons.base);
        std::fs::create_dir_all(host_icons.join("share")).unwrap();
        std::fs::write(host_icons.join("share/index.theme"), b"[Icon Theme]\n").unwrap();

        let report = hydrate_lazy_closure_metadata(std::slice::from_ref(&fx.app().base), &config).await.unwrap();
        assert_eq!(report.total_paths, 6);
        assert_eq!(report.already_local, 1);
        assert_eq!(report.lazy_hydrated, 5);
        assert_eq!(report.local_paths, vec![icons.base.clone()]);
        let log = fx.proxy.take();
        assert!(log.iter().all(|t| !t.contains(&icons_hash)), "local path queried remotely: {log:?}");
        assert!(log.iter().all(|t| !is_nar_request(t)));

        let plan = render_lazy_mount_plan(&config, &report, Path::new("/run/user/1000/mantle-lazy"), false);
        assert!(plan.contains("5 lazy, 1 already local"));
        assert!(plan.contains("NAR bytes fetched up front: 0"));
        assert!(plan.contains("UNAVAILABLE"));
        assert!(plan.contains(&format!("local {}", icons.base)));
        let _ = check_fuse_available();

        let backend = LazyStoreBackend::from_report(config.clone(), &report).unwrap();
        // Local paths are served straight from the host store root.
        let theme = backend.read_file(&icons.base, "share/index.theme", 0, 64).await.unwrap();
        assert_eq!(theme, b"[Icon Theme]\n".to_vec());
        assert_eq!(backend.metrics().local_hits, 1);
        assert!(backend.start_configured_prefetch().is_none(), "prefetch disabled by config");

        let mut warm = config.clone();
        warm.prefetch_background = true;
        let warm_backend = LazyStoreBackend::from_report(warm, &report).unwrap();
        let prefetch = warm_backend.start_configured_prefetch().unwrap().await.unwrap();
        assert_eq!(prefetch.requested, 5);
        assert_eq!(prefetch.materialized, 5, "failures: {:?}", prefetch.failed);
        let log = fx.proxy.take();
        assert_eq!(log.iter().filter(|t| is_nar_request(t)).count(), 5);
        assert_eq!(warm_backend.metrics().demand_fetches, 5);
        assert_eq!(warm_backend.metrics().bytes_avoided_estimate, 0);
        // A second backend now finds everything locally and never touches the network.
        let cold = LazyStoreBackend::from_report(config.clone(), &report).unwrap();
        let pci = fx.package("pciutils-3.13");
        let bytes = cold.read_file(&pci.base, "bin/pciutils-3.13", 0, 1 << 20).await.unwrap();
        assert_eq!(bytes, bin_contents(&pci.name));
        assert_eq!(cold.metrics().demand_fetches, 0);
        assert!(fx.proxy.take().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_store_rejects_untrusted_metadata_without_fetching_nars() {
        let fx = fixture().await;
        let (_, other_key) = test_keypair("someone-else", 9);
        let untrusted = fx.config(vec![other_key.to_string()]);
        let error = hydrate_lazy_closure_metadata(std::slice::from_ref(&fx.app().base), &untrusted).await.unwrap_err();
        assert!(error.to_string().contains("no trusted signature"), "{error}");
        let no_keys = fx.config(Vec::new());
        assert!(hydrate_lazy_closure_metadata(std::slice::from_ref(&fx.app().base), &no_keys).await.is_err());
        assert!(fx.proxy.take().iter().all(|t| !is_nar_request(t)));

        // Tampered cached narinfo is ignored when reloading the metadata cache.
        let config = fx.trusted_config();
        hydrate_lazy_closure_metadata(std::slice::from_ref(&fx.app().base), &config).await.unwrap();
        let hash = fx.app().base.split('-').next().unwrap().to_string();
        let narinfo_path = config.metadata_cache_dir.join(format!("{hash}{NARINFO_SUFFIX}"));
        let tampered = std::fs::read_to_string(&narinfo_path).unwrap().replace("NarSize: ", "NarSize: 1");
        std::fs::write(&narinfo_path, tampered).unwrap();
        let backend = LazyStoreBackend::from_metadata_cache(config).unwrap();
        assert_eq!(backend.metrics().lazy_paths, 5);
        assert!(backend.meta(&fx.app().base).is_none());
    }

    #[test]
    fn lazy_inode_entry_rejects_hostile_listings_and_parses_inputs() {
        let bad = NarListingNode::Directory {
            entries: BTreeMap::from([("..".to_string(), NarListingNode::Symlink {
                target: "/".to_string(),
            })]),
        };
        assert!(LazyInodeEntry::from_listing(bad).is_err());
        let slash = NarListingNode::Directory {
            entries: BTreeMap::from([("a/b".to_string(), NarListingNode::Symlink {
                target: "x".to_string(),
            })]),
        };
        assert!(LazyInodeEntry::from_listing(slash).is_err());
        let good = LazyInodeEntry::from_listing(NarListingNode::Directory {
            entries: BTreeMap::from([("f".to_string(), NarListingNode::Regular {
                size: 7,
                executable: false,
                nar_offset: 128,
            })]),
        })
        .unwrap();
        assert_eq!(good.node_count(), 2);
        assert_eq!(good.total_file_bytes(), 7);

        let base = "00bgd045z0d4icpbc2yyz4gx48ak44la-net-tools-1.60_p20170221182432";
        for input in [
            base.to_string(),
            format!("/nix/store/{base}"),
            format!("/nix/store/{base}/bin/ifconfig"),
        ] {
            assert_eq!(parse_store_path_input(&input, "/nix/store").unwrap().to_string(), base);
        }
        assert!(parse_store_path_input(&format!("/other/{base}"), "/nix/store").is_err());
        assert!(parse_store_path_input(&format!("/nix/storex/{base}"), "/nix/store").is_err());
        assert_eq!(normalize_rel_path("a/./b/"), Some(vec!["a", "b"]));
        assert_eq!(normalize_rel_path("a/../b"), None);

        // Wire `.ls` parser accepts both explicit `narOffset` and omitted `narOffset`, rejects bad
        // version.
        let with_offset = r#"{"version":1,"root":{"type":"regular","size":12,"executable":true,"narOffset":288}}"#;
        assert_eq!(parse_listing_text(with_offset.as_bytes()).unwrap(), LazyInodeEntry::Regular {
            size: 12,
            executable: true,
            nar_offset: 288,
        });
        let without_offset = r#"{"version":1,"root":{"type":"regular","size":42}}"#;
        assert_eq!(parse_listing_text(without_offset.as_bytes()).unwrap(), LazyInodeEntry::Regular {
            size: 42,
            executable: false,
            nar_offset: 0,
        });
        let bad_version = r#"{"version":2,"root":{"type":"symlink","target":"x"}}"#;
        assert!(parse_listing_text(bad_version.as_bytes()).is_err());
    }

    #[test]
    fn mantle_store_prefix_is_first_class_in_lazy_store_input_validation() {
        let base = "00bgd045z0d4icpbc2yyz4gx48ak44la-net-tools-1.60_p20170221182432";
        for input in [
            base.to_string(),
            format!("/mantle/store/{base}"),
            format!("/mantle/store/{base}/bin/ifconfig"),
        ] {
            assert_eq!(
                parse_store_path_input(&input, crate::store_prefix::MANTLE_STORE_ROOT).unwrap().to_string(),
                base
            );
        }
        assert!(parse_store_path_input(&format!("/nix/store/{base}"), crate::store_prefix::MANTLE_STORE_ROOT).is_err());
        assert!(
            parse_store_path_input(&format!("/mantle/storex/{base}"), crate::store_prefix::MANTLE_STORE_ROOT).is_err()
        );
        assert!(
            parse_store_path_input(&format!("/mantle/store/{base}/../escape"), crate::store_prefix::MANTLE_STORE_ROOT)
                .is_err()
        );
        assert!(
            parse_store_path_input(&format!("/mantle/store//{base}"), crate::store_prefix::MANTLE_STORE_ROOT).is_err()
        );
        assert!(
            parse_store_path_input(&format!("/mantle/store/{base}\0"), crate::store_prefix::MANTLE_STORE_ROOT).is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_hydration_of_16_paths_overlaps_inflight_and_sorts_deterministically() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let store = open_store(&root.join("cache-store")).await;
        let (signing_key, verifying_key) = test_keypair("parallel-cache-1", 77);

        let mut packages = Vec::with_capacity(16);
        for idx in 0..16u8 {
            let pkg = put_package(&store, &format!("parallel-pkg-{idx:02}"), idx + 10, vec![]).await;
            packages.push(pkg);
        }

        let server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            priority: 20,
            compression: ServeCompression::Zstd { level: 3 },
            signing_key: Some(signing_key),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        })
        .await
        .unwrap();

        let upstream = server.addr();
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let active_in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let active_clone = Arc::clone(&active_in_flight);
        let max_clone = Arc::clone(&max_in_flight);
        let proxy_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let active = Arc::clone(&active_clone);
                let max = Arc::clone(&max_clone);
                tokio::spawn(async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let log = Arc::new(StdMutex::new(Vec::new()));
                    proxy_one(stream, upstream, log).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        std::fs::create_dir_all(root.join("host-store")).unwrap();
        let config = LazyStoreConfig {
            store_dir: "/nix/store".to_string(),
            host_store_root: root.join("host-store"),
            user_store_dir: root.join("user-store"),
            metadata_cache_dir: root.join("lazy-meta"),
            substituters: vec![format!("http://{proxy_addr}")],
            trusted_public_keys: vec![verifying_key.to_string()],
            prefetch_background: false,
        };

        // Pass the 16 roots in reverse sorted order to prove output sorting is deterministic.
        let mut expected_sorted: Vec<String> = packages.iter().map(|p| p.base.clone()).collect();
        expected_sorted.sort();
        let mut reversed_roots = expected_sorted.clone();
        reversed_roots.reverse();

        let report = hydrate_lazy_closure_metadata(&reversed_roots, &config).await.unwrap();

        assert_eq!(report.total_paths, 16);
        assert_eq!(report.lazy_hydrated, 16);
        assert_eq!(report.nar_bytes_fetched, 0);
        let actual_paths: Vec<String> = report.paths.iter().map(|m| m.store_path.clone()).collect();
        assert_eq!(actual_paths, expected_sorted, "hydrated paths must be deterministically sorted");

        let observed_peak = max_in_flight.load(Ordering::SeqCst);
        assert!(
            observed_peak > 1,
            "expected overlapping in-flight fetches > 1 during 16-path hydration, observed peak {observed_peak}"
        );

        // Verify compile-time LazyEntryState lifecycle transitions and live backend state.
        let first_meta = &report.paths[0];
        let state = LazyEntryState::from_meta(first_meta);
        assert!(matches!(state, LazyEntryState::MetadataOnly { .. }));
        assert!(state.clone().finish_materialization(PathBuf::from("/tmp/x")).is_err());
        let hydrating = state.begin_hydration().expect("MetadataOnly -> Hydrating");
        assert_eq!(hydrating, LazyEntryState::Hydrating);
        assert!(hydrating.clone().begin_hydration().is_err());
        let materialized = hydrating
            .finish_materialization(PathBuf::from("/tmp/materialized"))
            .expect("Hydrating -> Materialized");
        assert_eq!(materialized, LazyEntryState::Materialized {
            local_path: PathBuf::from("/tmp/materialized"),
        });
        assert!(materialized.begin_hydration().is_err());

        // Live backend starts every entry in MetadataOnly and transitions only materialized paths.
        let backend = LazyStoreBackend::from_report(config.clone(), &report).unwrap();
        for meta in &report.paths {
            assert_eq!(backend.entry_state(&meta.store_path), Some(LazyEntryState::from_meta(meta)));
        }
        let target_base = &report.paths[0].store_path;
        let local_path = backend.materialize_on_demand(target_base).await.unwrap();
        assert_eq!(backend.entry_state(target_base), Some(LazyEntryState::Materialized { local_path }));
        for sibling in &report.paths[1..] {
            assert_eq!(backend.entry_state(&sibling.store_path), Some(LazyEntryState::from_meta(sibling)));
        }
        proxy_task.abort();
        make_tree_writable(&root);
    }
}
