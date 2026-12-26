//! Binary cache push: export signed PathInfo as narinfo + compressed/uncompressed NARs
//! to local directories, HTTP(S) binary caches (`HEAD` dedup + `PUT`), and `s3://` buckets
//! with pure-Rust AWS SigV4 signing.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use async_compression::Level;
use async_compression::tokio::write::XzEncoder;
use nix_compat::narinfo::SigningKey;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use reqwest::Method;
use reqwest::StatusCode;
use reqwest::header::AUTHORIZATION;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::HeaderMap;
use reqwest::header::HeaderName;
use reqwest::header::HeaderValue;
use sha2::Digest as _;
use sha2::Sha256;
use snix_store::path_info::PathInfo;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::Error;
use crate::handle::StoreHandle;
use crate::nar_listing::build_nar_listing;
use crate::nar_listing::nar_listing_filename_for;
use crate::realisations::Realisation;
use crate::realisations::export_realisation_to_cache_dir;
use crate::realisations::realisation_relative_url;

/// Default Nix binary cache priority written into `nix-cache-info`.
pub const DEFAULT_CACHE_PRIORITY: u32 = 30;

/// Compression algorithm and level for pushed NAR archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushCompression {
    /// Store uncompressed `.nar` files (`Compression: none`).
    None,
    /// Compress with zstd `.nar.zst` (`Compression: zstd`).
    Zstd { level: i32 },
    /// Compress with xz/lzma2 `.nar.xz` (`Compression: xz`).
    Xz { level: u32 },
}

impl Default for PushCompression {
    fn default() -> Self {
        Self::Zstd { level: 3 }
    }
}

impl PushCompression {
    /// Nix `.narinfo` `Compression:` header value.
    pub fn narinfo_name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Zstd { .. } => "zstd",
            Self::Xz { .. } => "xz",
        }
    }

    /// NAR filename extension (including leading `.nar`).
    pub fn file_extension(self) -> &'static str {
        match self {
            Self::None => ".nar",
            Self::Zstd { .. } => ".nar.zst",
            Self::Xz { .. } => ".nar.xz",
        }
    }

    /// HTTP `Content-Type` header for uploaded NAR objects.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::None => "application/x-nix-nar",
            Self::Zstd { .. } => "application/zstd",
            Self::Xz { .. } => "application/x-xz",
        }
    }
}

/// AWS SigV4 credentials for `s3://` binary cache endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

/// Backward-compatible options controlling legacy `export_paths_to_cache_dir` behavior.
#[derive(Debug, Clone)]
pub struct PushOptions {
    /// Include unsigned PathInfo entries in the push.
    pub trust_unsigned: bool,
}

/// Full options for compressed directory export, HTTP `PUT`, and `s3://` binary cache pushes.
#[derive(Clone)]
pub struct HttpPushOptions {
    /// Include unsigned PathInfo entries in the push.
    pub trust_unsigned: bool,
    /// Compression applied to NAR payloads (`None`, `Zstd`, `Xz`).
    pub compression: PushCompression,
    /// Upload even when `<hash>.narinfo` already exists at destination.
    pub force: bool,
    /// Emit `<32-char-hash>.ls` Nix NAR directory listing JSON alongside `.narinfo`.
    pub emit_listings: bool,
    /// Optional `Authorization: Bearer <token>` for HTTP(S) caches.
    pub bearer_token: Option<String>,
    /// Optional AWS SigV4 credentials for `s3://` caches.
    pub s3_credentials: Option<S3Credentials>,
    /// Optional Ed25519 signing key to sign `.narinfo` (and realisations) prior to upload.
    pub signing_key: Option<SigningKey<ed25519_dalek::SigningKey>>,
    /// Optional CA realisations (`.doi`) to publish alongside store paths.
    pub realisations: Vec<Realisation>,
    /// Priority written into `nix-cache-info` if absent.
    pub priority: u32,
}

impl Default for HttpPushOptions {
    fn default() -> Self {
        Self {
            trust_unsigned: false,
            compression: PushCompression::default(),
            force: false,
            emit_listings: false,
            bearer_token: None,
            s3_credentials: None,
            signing_key: None,
            realisations: Vec::new(),
            priority: DEFAULT_CACHE_PRIORITY,
        }
    }
}

impl From<&PushOptions> for HttpPushOptions {
    fn from(options: &PushOptions) -> Self {
        Self {
            trust_unsigned: options.trust_unsigned,
            compression: PushCompression::None,
            ..Self::default()
        }
    }
}

/// Summary of a completed legacy directory push operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushReport {
    pub pushed_count: u32,
    pub skipped_unsigned_count: u32,
    pub skipped_already_present_count: u32,
    pub total_nar_bytes: u64,
    pub total_narinfo_bytes: u64,
    pub paths: Vec<PushedPath>,
}

/// Structured summary of an extended directory, HTTP, or S3 push operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushSummary {
    pub uploaded: u32,
    pub skipped_present: u32,
    pub skipped_unsigned: u32,
    pub compressed_bytes: u64,
    pub nar_bytes: u64,
    pub listings_emitted: u32,
    pub realisations_emitted: u32,
    pub paths: Vec<PushedPath>,
}

/// Record of a single pushed store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushedPath {
    pub store_path: String,
    pub nar_hash_hex: String,
    pub nar_size: u64,
}

/// Export selected PathInfo entries to a flat Nix binary cache directory (uncompressed, legacy
/// API).
///
/// Layout:
/// ```text
/// <dest>/nix-cache-info
/// <dest>/<store-path-hash>.narinfo
/// <dest>/nar/<nar-sha256-nixbase32>.nar
/// ```
///
/// Paths without signatures are skipped unless `options.trust_unsigned` is set.
/// Paths whose narinfo already exists in `dest` are skipped (idempotent).
pub async fn export_paths_to_cache_dir(
    handle: &StoreHandle,
    paths: &[PathInfo],
    dest: &Path,
    options: &PushOptions,
) -> Result<PushReport, Error> {
    assert!(!dest.as_os_str().is_empty(), "push destination must not be empty");
    assert!(paths.len() <= MAX_PUSH_PATHS, "push batch exceeds limit of {MAX_PUSH_PATHS}");
    handle.revalidate_overlay_bases()?;

    let nar_dir = dest.join("nar");
    tokio::fs::create_dir_all(&nar_dir)
        .await
        .map_err(|e| Error::Export(format!("creating nar directory {}: {e}", nar_dir.display())))?;

    write_nix_cache_info_if_absent(dest, handle.store_dir(), DEFAULT_CACHE_PRIORITY).await?;

    let mut push_result = PushReport {
        pushed_count: 0,
        skipped_unsigned_count: 0,
        skipped_already_present_count: 0,
        total_nar_bytes: 0,
        total_narinfo_bytes: 0,
        paths: Vec::with_capacity(paths.len()),
    };
    let context = PushContext {
        handle,
        destination: dest,
        nar_directory: &nar_dir,
        options,
        store_dir: handle.store_dir(),
    };

    for path_info in paths {
        handle.revalidate_overlay_bases()?;
        push_single_path(&context, path_info, &mut push_result).await?;
        handle.revalidate_overlay_bases()?;
    }

    Ok(push_result)
}

/// Export selected PathInfo entries to a flat Nix binary cache directory with full compression,
/// optional `.ls` NAR listings, optional dynamic signing, and optional CA `.doi` realisations.
pub async fn export_paths_to_cache_dir_with_options(
    handle: &StoreHandle,
    paths: &[PathInfo],
    dest: &Path,
    options: &HttpPushOptions,
) -> Result<PushSummary, Error> {
    assert!(!dest.as_os_str().is_empty(), "push destination must not be empty");
    assert!(paths.len() <= MAX_PUSH_PATHS, "push batch exceeds limit of {MAX_PUSH_PATHS}");
    handle.revalidate_overlay_bases()?;

    let nar_dir = dest.join("nar");
    tokio::fs::create_dir_all(&nar_dir)
        .await
        .map_err(|e| Error::Export(format!("creating nar directory {}: {e}", nar_dir.display())))?;

    write_nix_cache_info_if_absent(dest, handle.store_dir(), options.priority).await?;

    let mut summary = PushSummary {
        paths: Vec::with_capacity(paths.len()),
        ..PushSummary::default()
    };

    for path_info in paths {
        handle.revalidate_overlay_bases()?;
        if path_info.signatures.is_empty() && options.signing_key.is_none() && !options.trust_unsigned {
            summary.skipped_unsigned = summary.skipped_unsigned.saturating_add(1);
            continue;
        }

        let narinfo_filename = narinfo_filename_for(&path_info.store_path);
        let narinfo_path = dest.join(&narinfo_filename);
        if !options.force && narinfo_path.exists() {
            summary.skipped_present = summary.skipped_present.saturating_add(1);
            continue;
        }

        let prepared =
            prepare_nar_payload(handle, path_info, options.compression, options.signing_key.as_ref()).await?;

        let nar_path = nar_dir.join(&prepared.nar_filename);
        if options.force || !nar_path.exists() {
            write_atomic_file(&nar_path, &prepared.compressed_bytes, "NAR").await?;
        }

        if options.emit_listings {
            let listing = build_nar_listing(handle, &path_info.node).await?;
            let listing_bytes = listing.to_json_bytes()?;
            let listing_path = dest.join(nar_listing_filename_for(&path_info.store_path));
            write_atomic_file(&listing_path, &listing_bytes, "NAR listing").await?;
            summary.listings_emitted = summary.listings_emitted.saturating_add(1);
        }

        write_atomic_file(&narinfo_path, prepared.narinfo_text.as_bytes(), "narinfo").await?;

        summary.uploaded = summary.uploaded.saturating_add(1);
        summary.compressed_bytes = summary.compressed_bytes.saturating_add(prepared.file_size);
        summary.nar_bytes = summary.nar_bytes.saturating_add(path_info.nar_size);
        summary.paths.push(PushedPath {
            store_path: path_info.store_path.to_string(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
            nar_size: path_info.nar_size,
        });
        handle.revalidate_overlay_bases()?;
    }

    for realisation in &options.realisations {
        let mut to_export = realisation.clone();
        if let Some(ref key) = options.signing_key {
            to_export.sign(key)?;
        }
        let rel = realisation_relative_url(&to_export.id)?;
        let target = dest.join(rel);
        if !options.force && target.exists() {
            continue;
        }
        export_realisation_to_cache_dir(dest, &to_export).await?;
        summary.realisations_emitted = summary.realisations_emitted.saturating_add(1);
    }

    Ok(summary)
}

/// Push selected PathInfo entries to an HTTP(S) or `s3://` Nix binary cache.
///
/// Protocol sequence:
/// 1. `HEAD <base>/nix-cache-info` -> `PUT` if missing.
/// 2. For each store path:
///    - Skip if unsigned (unless `options.trust_unsigned` or `options.signing_key` is set).
///    - `HEAD <base>/<hash>.narinfo` -> skip cleanly if 200 OK (unless `options.force`).
///    - Render & compress NAR (`none` / `zstd` / `xz`), verify `NarHash` & `NarSize`.
///    - `PUT <base>/nar/<file_hash>.nar[.zst|.xz]`
///    - If `options.emit_listings`, `PUT <base>/<hash>.ls`
///    - `PUT <base>/<hash>.narinfo` (published last as atomic commit marker)
/// 3. For each realisation in `options.realisations`:
///    - `HEAD <base>/realisations/<url-encoded-id>.doi` -> `PUT` if missing or `options.force`.
pub async fn push_paths_to_http_cache(
    handle: &StoreHandle,
    paths: &[PathInfo],
    base_url: &str,
    options: &HttpPushOptions,
) -> Result<PushSummary, Error> {
    assert!(paths.len() <= MAX_PUSH_PATHS, "push batch exceeds limit of {MAX_PUSH_PATHS}");
    handle.revalidate_overlay_bases()?;

    let target = PushTarget::parse(base_url, options.bearer_token.as_deref(), options.s3_credentials.as_ref())?;
    let client = build_push_http_client()?;

    // Ensure nix-cache-info exists on the remote cache.
    if !target.head_exists(&client, "nix-cache-info").await? {
        let cache_info = format_nix_cache_info(handle.store_dir(), options.priority);
        target
            .put_object(&client, "nix-cache-info", cache_info.into_bytes(), "text/x-nix-cache-info")
            .await?;
    }

    let mut summary = PushSummary {
        paths: Vec::with_capacity(paths.len()),
        ..PushSummary::default()
    };

    for path_info in paths {
        handle.revalidate_overlay_bases()?;
        if path_info.signatures.is_empty() && options.signing_key.is_none() && !options.trust_unsigned {
            summary.skipped_unsigned = summary.skipped_unsigned.saturating_add(1);
            continue;
        }

        let narinfo_filename = narinfo_filename_for(&path_info.store_path);
        if !options.force && target.head_exists(&client, &narinfo_filename).await? {
            summary.skipped_present = summary.skipped_present.saturating_add(1);
            continue;
        }

        let prepared =
            prepare_nar_payload(handle, path_info, options.compression, options.signing_key.as_ref()).await?;

        // 1. Upload compressed NAR payload first.
        target
            .put_object(&client, &prepared.nar_url, prepared.compressed_bytes, options.compression.content_type())
            .await?;

        // 2. Optionally upload `.ls` NAR directory listing JSON.
        if options.emit_listings {
            let listing = build_nar_listing(handle, &path_info.node).await?;
            let listing_bytes = listing.to_json_bytes()?;
            let listing_filename = nar_listing_filename_for(&path_info.store_path);
            target.put_object(&client, &listing_filename, listing_bytes, "application/json").await?;
            summary.listings_emitted = summary.listings_emitted.saturating_add(1);
        }

        // 3. Upload `.narinfo` last so the path becomes visible atomically.
        target
            .put_object(&client, &narinfo_filename, prepared.narinfo_text.into_bytes(), "text/x-nix-narinfo")
            .await?;

        summary.uploaded = summary.uploaded.saturating_add(1);
        summary.compressed_bytes = summary.compressed_bytes.saturating_add(prepared.file_size);
        summary.nar_bytes = summary.nar_bytes.saturating_add(path_info.nar_size);
        summary.paths.push(PushedPath {
            store_path: path_info.store_path.to_string(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
            nar_size: path_info.nar_size,
        });
        handle.revalidate_overlay_bases()?;
    }

    for realisation in &options.realisations {
        let mut to_push = realisation.clone();
        if let Some(ref key) = options.signing_key {
            to_push.sign(key)?;
        }
        to_push.validate()?;
        let rel_path = realisation_relative_url(&to_push.id)?;
        if !options.force && target.head_exists(&client, &rel_path).await? {
            continue;
        }
        let payload = to_push.to_json_bytes()?;
        target.put_object(&client, &rel_path, payload, "application/json").await?;
        summary.realisations_emitted = summary.realisations_emitted.saturating_add(1);
    }

    Ok(summary)
}

const MAX_PUSH_PATHS: usize = 1_000_000;
const HTTP_PUSH_TIMEOUT_SECS: u64 = 120;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;

struct PushContext<'a> {
    handle: &'a StoreHandle,
    destination: &'a Path,
    nar_directory: &'a Path,
    options: &'a PushOptions,
    store_dir: &'a str,
}

async fn push_single_path(
    context: &PushContext<'_>,
    path_info: &PathInfo,
    result: &mut PushReport,
) -> Result<(), Error> {
    assert!(!path_info.store_path.name().is_empty());
    assert!(!context.store_dir.is_empty());
    // Skip unsigned unless trusted.
    if path_info.signatures.is_empty() && !context.options.trust_unsigned {
        result.skipped_unsigned_count = result.skipped_unsigned_count.saturating_add(1);
        return Ok(());
    }

    // Idempotent: skip if narinfo already present.
    let narinfo_filename = narinfo_filename_for(&path_info.store_path);
    let narinfo_path = context.destination.join(&narinfo_filename);
    if narinfo_path.exists() {
        result.skipped_already_present_count = result.skipped_already_present_count.saturating_add(1);
        return Ok(());
    }

    // Render NAR to a temp file in the nar directory, then rename.
    let nar_hash_nixbase32 = nixbase32::encode(&path_info.nar_sha256);
    let nar_filename = format!("{nar_hash_nixbase32}.nar");
    let nar_path = context.nar_directory.join(&nar_filename);

    // NAR dedup: if the NAR already exists (shared content), skip rendering.
    if !nar_path.exists() {
        render_nar_to_file(context.handle, path_info, &nar_path).await?;
    }

    // Build narinfo text.
    let nar_url = format!("nar/{nar_filename}");
    let narinfo_text = build_narinfo_text(NarinfoRenderInput {
        path_info,
        nar_url: &nar_url,
        compression: PushCompression::None,
        file_hash: path_info.nar_sha256,
        file_size: path_info.nar_size,
        store_dir: context.store_dir,
        signing_key: None,
    })?;
    let narinfo_bytes = narinfo_text.as_bytes();

    // Write narinfo atomically via temp + rename.
    write_atomic_file(&narinfo_path, narinfo_bytes, "narinfo").await?;

    let narinfo_size_bytes = u64::try_from(narinfo_bytes.len())
        .map_err(|_| Error::Export("narinfo byte length does not fit u64".to_string()))?;
    result.pushed_count = result.pushed_count.saturating_add(1);
    result.total_nar_bytes = result.total_nar_bytes.saturating_add(path_info.nar_size);
    result.total_narinfo_bytes = result.total_narinfo_bytes.saturating_add(narinfo_size_bytes);
    result.paths.push(PushedPath {
        store_path: path_info.store_path.to_string(),
        nar_hash_hex: data_encoding::HEXLOWER.encode(&path_info.nar_sha256),
        nar_size: path_info.nar_size,
    });

    Ok(())
}

struct PreparedNarPayload {
    nar_filename: String,
    nar_url: String,
    compressed_bytes: Vec<u8>,
    file_size: u64,
    narinfo_text: String,
}

async fn prepare_nar_payload(
    handle: &StoreHandle,
    path_info: &PathInfo,
    compression: PushCompression,
    signing_key: Option<&SigningKey<ed25519_dalek::SigningKey>>,
) -> Result<PreparedNarPayload, Error> {
    let mut nar_bytes = Vec::new();
    handle.render_nar(&path_info.node, &mut nar_bytes).await?;

    let rendered_size =
        u64::try_from(nar_bytes.len()).map_err(|_| Error::Export("rendered NAR size does not fit u64".to_string()))?;
    if rendered_size != path_info.nar_size {
        return Err(Error::Export(format!(
            "NAR size mismatch for {}: PathInfo has {}, rendered {}",
            path_info.store_path, path_info.nar_size, rendered_size
        )));
    }
    let rendered_sha256: [u8; 32] = Sha256::digest(&nar_bytes).into();
    if rendered_sha256 != path_info.nar_sha256 {
        return Err(Error::Export(format!(
            "NAR hash mismatch for {}: PathInfo does not match rendered castore content",
            path_info.store_path
        )));
    }

    let compressed_bytes = compress_nar_bytes(&nar_bytes, compression).await?;
    let file_size = u64::try_from(compressed_bytes.len())
        .map_err(|_| Error::Export("compressed NAR size does not fit u64".to_string()))?;
    let file_hash: [u8; 32] = match compression {
        PushCompression::None => rendered_sha256,
        PushCompression::Zstd { .. } | PushCompression::Xz { .. } => Sha256::digest(&compressed_bytes).into(),
    };

    let file_hash_b32 = nixbase32::encode(&file_hash);
    let nar_filename = format!("{file_hash_b32}{}", compression.file_extension());
    let nar_url = format!("nar/{nar_filename}");
    let narinfo_text = build_narinfo_text(NarinfoRenderInput {
        path_info,
        nar_url: &nar_url,
        compression,
        file_hash,
        file_size,
        store_dir: handle.store_dir(),
        signing_key,
    })?;

    Ok(PreparedNarPayload {
        nar_filename,
        nar_url,
        compressed_bytes,
        file_size,
        narinfo_text,
    })
}

async fn compress_nar_bytes(nar_bytes: &[u8], compression: PushCompression) -> Result<Vec<u8>, Error> {
    match compression {
        PushCompression::None => Ok(nar_bytes.to_vec()),
        PushCompression::Zstd { level } => zstd::stream::encode_all(Cursor::new(nar_bytes), level)
            .map_err(|e| Error::Export(format!("zstd-compressing NAR (level {level}): {e}"))),
        PushCompression::Xz { level } => {
            let clamped_level = level.min(9) as i32;
            let mut encoder = XzEncoder::with_quality(Vec::new(), Level::Precise(clamped_level));
            encoder
                .write_all(nar_bytes)
                .await
                .map_err(|e| Error::Export(format!("xz-compressing NAR (level {level}): {e}")))?;
            encoder.shutdown().await.map_err(|e| Error::Export(format!("finalizing xz NAR stream: {e}")))?;
            Ok(encoder.into_inner())
        }
    }
}

async fn render_nar_to_file(handle: &StoreHandle, pi: &PathInfo, nar_path: &Path) -> Result<(), Error> {
    let tmp_nar = temp_path_for(nar_path);
    let file = tokio::fs::File::create(&tmp_nar)
        .await
        .map_err(|e| Error::Export(format!("creating NAR file {}: {e}", tmp_nar.display())))?;

    let mut buf_writer = tokio::io::BufWriter::new(file);
    handle.render_nar(&pi.node, &mut buf_writer).await?;
    buf_writer.flush().await.map_err(|e| Error::Export(format!("flushing NAR: {e}")))?;
    drop(buf_writer);

    tokio::fs::rename(&tmp_nar, nar_path)
        .await
        .map_err(|e| Error::Export(format!("renaming NAR: {e}")))?;

    Ok(())
}

async fn write_atomic_file(target_path: &Path, bytes: &[u8], label: &str) -> Result<(), Error> {
    let tmp = temp_path_for(target_path);
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| Error::Export(format!("writing {label} {}: {e}", tmp.display())))?;
    tokio::fs::rename(&tmp, target_path)
        .await
        .map_err(|e| Error::Export(format!("renaming {label} {}: {e}", target_path.display())))?;
    Ok(())
}

struct NarinfoRenderInput<'a> {
    path_info: &'a PathInfo,
    nar_url: &'a str,
    compression: PushCompression,
    file_hash: [u8; 32],
    file_size: u64,
    store_dir: &'a str,
    signing_key: Option<&'a SigningKey<ed25519_dalek::SigningKey>>,
}

fn build_narinfo_text(input: NarinfoRenderInput<'_>) -> Result<String, Error> {
    let normalized_deriver = input.path_info.deriver.as_ref().map(normalize_narinfo_deriver).transpose()?;
    let mut narinfo = input.path_info.to_narinfo();
    narinfo.deriver = normalized_deriver.as_ref().map(StorePath::as_ref);
    narinfo.url = input.nar_url;
    narinfo.compression = Some(input.compression.narinfo_name());
    narinfo.file_hash = Some(input.file_hash);
    narinfo.file_size = Some(input.file_size);
    if let Some(signing_key) = input.signing_key {
        let already_signed_by_key = narinfo.signatures.iter().any(|sig| *sig.name() == signing_key.name());
        if !already_signed_by_key {
            narinfo.add_signature_with_store_dir(signing_key, input.store_dir);
        }
    }
    Ok(narinfo.to_string_with_store_dir(input.store_dir))
}

fn normalize_narinfo_deriver(deriver: &StorePath<String>) -> Result<StorePath<String>, Error> {
    let normalized_name = deriver.name().strip_suffix(".drv").unwrap_or_else(|| deriver.name());
    if normalized_name.is_empty() {
        return Err(Error::Export("deriver name is empty after removing the .drv suffix".to_string()));
    }
    StorePath::from_name_and_digest_fixed(normalized_name, *deriver.digest())
        .map_err(|error| Error::Export(format!("normalizing narinfo deriver {}: {error}", deriver)))
}

fn narinfo_filename_for<S: AsRef<str>>(store_path: &nix_compat::store_path::StorePath<S>) -> String {
    let digest_str = nixbase32::encode(store_path.digest());
    format!("{digest_str}.narinfo")
}

fn format_nix_cache_info(store_dir: &str, priority: u32) -> String {
    format!("StoreDir: {store_dir}\nWantMassQuery: 1\nPriority: {priority}\n")
}

async fn write_nix_cache_info_if_absent(dest: &Path, store_dir: &str, priority: u32) -> Result<(), Error> {
    let info_path = dest.join("nix-cache-info");
    if info_path.exists() {
        return Ok(());
    }

    let content = format_nix_cache_info(store_dir, priority);
    write_atomic_file(&info_path, content.as_bytes(), "nix-cache-info").await
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

// ---------------------------------------------------------------------------
// HTTP(S) & S3 (AWS SigV4) binary cache transport
// ---------------------------------------------------------------------------

/// Parsed HTTP(S) or S3 push/pull target.
#[derive(Debug, Clone)]
pub(crate) enum PushTarget {
    Http {
        base_url: Url,
        bearer_token: Option<String>,
    },
    S3 {
        endpoint: S3Endpoint,
        credentials: S3Credentials,
    },
}

/// Parsed S3 bucket/prefix/endpoint/region configuration from an `s3://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Endpoint {
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub endpoint_url: Url,
    pub force_path_style: bool,
}

impl S3Endpoint {
    /// Parse `s3://bucket[/prefix]?endpoint=...&region=...[&scheme=http|https][&
    /// force_path_style=true|false]`.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let parsed = Url::parse(raw).map_err(|e| Error::Export(format!("invalid S3 URL '{raw}': {e}")))?;
        if parsed.scheme() != "s3" {
            return Err(Error::Export(format!("expected s3:// URL, got scheme '{}'", parsed.scheme())));
        }
        let bucket = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| Error::Export(format!("S3 URL '{raw}' is missing bucket name")))?
            .to_string();
        let prefix = parsed.path().trim_matches('/').to_string();

        let mut region = "us-east-1".to_string();
        let mut custom_endpoint: Option<String> = None;
        let mut explicit_scheme: Option<String> = None;
        let mut explicit_path_style: Option<bool> = None;

        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "region" if !v.is_empty() => region = v.into_owned(),
                "endpoint" if !v.is_empty() => custom_endpoint = Some(v.into_owned()),
                "scheme" if !v.is_empty() => explicit_scheme = Some(v.into_owned()),
                "force_path_style" | "path-style" => {
                    explicit_path_style = Some(matches!(v.as_ref(), "1" | "true" | "yes"));
                }
                _ => {}
            }
        }

        let (endpoint_url, force_path_style) = match custom_endpoint {
            Some(ep) => {
                let full_ep = if ep.contains("://") {
                    ep
                } else {
                    let scheme = explicit_scheme.as_deref().unwrap_or("https");
                    format!("{scheme}://{ep}")
                };
                let url =
                    Url::parse(&full_ep).map_err(|e| Error::Export(format!("invalid S3 endpoint '{full_ep}': {e}")))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(Error::Export(format!(
                        "S3 endpoint must use http or https scheme, got '{}'",
                        url.scheme()
                    )));
                }
                (url, explicit_path_style.unwrap_or(true))
            }
            None => {
                let scheme = explicit_scheme.as_deref().unwrap_or("https");
                let path_style = explicit_path_style.unwrap_or(false);
                let host = if path_style {
                    format!("s3.{region}.amazonaws.com")
                } else {
                    format!("{bucket}.s3.{region}.amazonaws.com")
                };
                let url = Url::parse(&format!("{scheme}://{host}"))
                    .map_err(|e| Error::Export(format!("constructing AWS S3 endpoint URL: {e}")))?;
                (url, path_style)
            }
        };

        Ok(Self {
            bucket,
            prefix,
            region,
            endpoint_url,
            force_path_style,
        })
    }

    /// Resolve the object URL for a relative cache path (e.g. `nar/abc.nar.zst` or `xyz.narinfo`).
    pub fn object_url(&self, relative_key: &str) -> Result<Url, Error> {
        let key = relative_key.trim_start_matches('/');
        let mut url = self.endpoint_url.clone();
        let base_path = url.path().trim_end_matches('/');

        let mut segments: Vec<&str> = Vec::new();
        if !base_path.is_empty() {
            for seg in base_path.trim_start_matches('/').split('/') {
                if !seg.is_empty() {
                    segments.push(seg);
                }
            }
        }
        if self.force_path_style {
            segments.push(&self.bucket);
        }
        if !self.prefix.is_empty() {
            for seg in self.prefix.split('/') {
                if !seg.is_empty() {
                    segments.push(seg);
                }
            }
        }
        for seg in key.split('/') {
            if !seg.is_empty() {
                segments.push(seg);
            }
        }

        let joined = format!("/{}", segments.join("/"));
        url.set_path(&joined);
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }
}

pub(crate) fn build_push_http_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(HTTP_PUSH_TIMEOUT_SECS))
        .build()
        .map_err(|e| Error::Export(format!("building HTTP push client: {e}")))
}

impl PushTarget {
    pub(crate) fn parse(
        base_url: &str,
        bearer_token: Option<&str>,
        s3_credentials: Option<&S3Credentials>,
    ) -> Result<Self, Error> {
        if base_url.starts_with("s3://") {
            let endpoint = S3Endpoint::parse(base_url)?;
            let credentials = s3_credentials.cloned().ok_or_else(|| {
                Error::Export(format!("S3 cache '{base_url}' requires explicit S3Credentials for SigV4 signing"))
            })?;
            return Ok(Self::S3 { endpoint, credentials });
        }

        let mut parsed =
            Url::parse(base_url).map_err(|e| Error::Export(format!("invalid cache base URL '{base_url}': {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::Export(format!(
                "unsupported cache URL scheme '{}' (expected http://, https://, or s3://)",
                parsed.scheme()
            )));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::Export(format!("cache URL must not embed credentials: {base_url}")));
        }
        parsed.set_query(None);
        parsed.set_fragment(None);
        if !parsed.path().ends_with('/') {
            let path = format!("{}/", parsed.path());
            parsed.set_path(&path);
        }

        Ok(Self::Http {
            base_url: parsed,
            bearer_token: bearer_token.map(ToOwned::to_owned),
        })
    }

    fn resolve_url(&self, relative_path: &str) -> Result<Url, Error> {
        match self {
            Self::Http { base_url, .. } => base_url
                .join(relative_path.trim_start_matches('/'))
                .map_err(|e| Error::Export(format!("joining cache URL {base_url} with {relative_path}: {e}"))),
            Self::S3 { endpoint, .. } => endpoint.object_url(relative_path),
        }
    }

    fn build_headers(
        &self,
        method: &Method,
        url: &Url,
        body: &[u8],
        content_type: Option<&str>,
    ) -> Result<HeaderMap, Error> {
        let mut headers = HeaderMap::new();
        if let Some(ct) = content_type {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_str(ct).map_err(|e| Error::Export(format!("invalid content-type '{ct}': {e}")))?,
            );
        }
        match self {
            Self::Http { bearer_token, .. } => {
                if let Some(token) = bearer_token {
                    let value = format!("Bearer {token}");
                    headers.insert(
                        AUTHORIZATION,
                        HeaderValue::from_str(&value)
                            .map_err(|e| Error::Export(format!("invalid bearer token header: {e}")))?,
                    );
                }
            }
            Self::S3 { endpoint, credentials } => {
                let amz_date = current_amz_date();
                let signed = sign_sigv4_request(method.as_str(), url, body, &endpoint.region, credentials, &amz_date)?;
                for (name, val) in signed.headers {
                    let header_name = HeaderName::from_bytes(name.as_bytes())
                        .map_err(|e| Error::Export(format!("invalid SigV4 header name '{name}': {e}")))?;
                    let header_val = HeaderValue::from_str(&val)
                        .map_err(|e| Error::Export(format!("invalid SigV4 header value for '{name}': {e}")))?;
                    headers.insert(header_name, header_val);
                }
            }
        }
        Ok(headers)
    }

    /// Check whether `relative_path` exists via HTTP `HEAD`.
    pub(crate) async fn head_exists(&self, client: &reqwest::Client, relative_path: &str) -> Result<bool, Error> {
        let url = self.resolve_url(relative_path)?;
        let headers = self.build_headers(&Method::HEAD, &url, &[], None)?;
        let response = client
            .head(url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|e| Error::Export(format!("HEAD {url}: {e}")))?;

        match response.status() {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(Error::Export(format!("HEAD {url} failed with HTTP {status}"))),
        }
    }

    /// Upload `body` to `relative_path` via HTTP `PUT`.
    pub(crate) async fn put_object(
        &self,
        client: &reqwest::Client,
        relative_path: &str,
        body: Vec<u8>,
        content_type: &str,
    ) -> Result<(), Error> {
        let url = self.resolve_url(relative_path)?;
        let headers = self.build_headers(&Method::PUT, &url, &body, Some(content_type))?;
        let response = client
            .put(url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|e| Error::Export(format!("PUT {url}: {e}")))?;

        if !response.status().is_success() {
            return Err(Error::Export(format!("PUT {url} failed with HTTP {}", response.status())));
        }
        Ok(())
    }

    /// Fetch `relative_path` via HTTP `GET`. Returns `Ok(None)` on 404 Not Found.
    pub(crate) async fn get_object(
        &self,
        client: &reqwest::Client,
        relative_path: &str,
    ) -> Result<Option<Vec<u8>>, Error> {
        let url = self.resolve_url(relative_path)?;
        let headers = self.build_headers(&Method::GET, &url, &[], None)?;
        let response = client
            .get(url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|e| Error::Cache(format!("GET {url}: {e}")))?;

        match response.status() {
            StatusCode::OK => {
                let bytes = response
                    .bytes()
                    .await
                    .map_err(|e| Error::Cache(format!("reading response body from {url}: {e}")))?;
                Ok(Some(bytes.to_vec()))
            }
            StatusCode::NOT_FOUND => Ok(None),
            status => Err(Error::Cache(format!("GET {url} failed with HTTP {status}"))),
        }
    }
}

/// Signed AWS SigV4 request headers and canonical metadata (exposed for verification and testing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigV4SignedRequest {
    pub authorization: String,
    pub amz_date: String,
    pub payload_sha256_hex: String,
    pub signed_headers: String,
    pub canonical_request: String,
    pub string_to_sign: String,
    pub headers: BTreeMap<String, String>,
}

/// Pure-Rust HMAC-SHA256 implemented directly over `sha2::Sha256` (zero external crates).
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Sign an S3 HTTP request using AWS Signature Version 4 (`AWS4-HMAC-SHA256`).
pub fn sign_sigv4_request(
    method: &str,
    url: &Url,
    body: &[u8],
    region: &str,
    credentials: &S3Credentials,
    amz_date: &str,
) -> Result<SigV4SignedRequest, Error> {
    if amz_date.len() < 8 {
        return Err(Error::Export(format!("invalid AWS x-amz-date '{amz_date}'")));
    }
    let date_stamp = &amz_date[..8];
    let host_header = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        (None, _) => return Err(Error::Export(format!("S3 URL '{url}' has no host"))),
    };

    let payload_sha256: [u8; 32] = Sha256::digest(body).into();
    let payload_sha256_hex = data_encoding::HEXLOWER.encode(&payload_sha256);

    let canonical_uri = aws_uri_encode_path(url.path());
    let canonical_querystring = aws_canonical_query_string(url);

    let mut canonical_headers_map: BTreeMap<String, String> = BTreeMap::new();
    canonical_headers_map.insert("host".to_string(), host_header);
    canonical_headers_map.insert("x-amz-content-sha256".to_string(), payload_sha256_hex.clone());
    canonical_headers_map.insert("x-amz-date".to_string(), amz_date.to_string());
    if let Some(ref token) = credentials.session_token {
        canonical_headers_map.insert("x-amz-security-token".to_string(), token.trim().to_string());
    }

    let mut canonical_headers = String::new();
    let mut signed_header_names: Vec<&str> = Vec::with_capacity(canonical_headers_map.len());
    for (k, v) in &canonical_headers_map {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(k.as_str());
    }
    let signed_headers = signed_header_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_querystring}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
    );
    let canonical_request_hash = data_encoding::HEXLOWER.encode(&Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_secret = format!("AWS4{}", credentials.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = data_encoding::HEXLOWER.encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    );

    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_string(), authorization.clone());
    headers.insert("x-amz-content-sha256".to_string(), payload_sha256_hex.clone());
    headers.insert("x-amz-date".to_string(), amz_date.to_string());
    if let Some(ref token) = credentials.session_token {
        headers.insert("x-amz-security-token".to_string(), token.trim().to_string());
    }

    Ok(SigV4SignedRequest {
        authorization,
        amz_date: amz_date.to_string(),
        payload_sha256_hex,
        signed_headers,
        canonical_request,
        string_to_sign,
        headers,
    })
}

fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let is_unreserved =
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (!encode_slash && b == b'/');
        if is_unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn aws_percent_decode_segment(segment: &str) -> Vec<u8> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2]))
        {
            out.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    out
}

fn aws_uri_encode_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn aws_uri_encode_path(path: &str) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(path.len());
    for (idx, segment) in path.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        let decoded = aws_percent_decode_segment(segment);
        out.push_str(&aws_uri_encode_bytes(&decoded));
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

fn aws_canonical_query_string(url: &Url) -> String {
    let mut pairs: Vec<(String, String)> =
        url.query_pairs().map(|(k, v)| (aws_uri_encode(&k, true), aws_uri_encode(&v, true))).collect();
    pairs.sort();
    pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

fn current_amz_date() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format_amz_date(secs)
}

fn format_amz_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}{m:02}{d:02}T{hour:02}{minute:02}{second:02}Z")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    use nix_compat::narinfo::VerifyingKey;
    use nix_compat::store_path::StorePath;
    use snix_castore::Node;
    use snix_store::path_info::PathInfo;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;
    use crate::PullOptions;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::import_paths_from_cache_dir;
    use crate::import_paths_from_http_cache;
    use crate::nar_listing::NarListing;
    use crate::nar_listing::NarListingNode;
    use crate::realisations::DrvOutputId;

    const DERIVER_DIGEST_BYTE: u8 = 9;
    const STORE_PATH_DIGEST_BYTES: usize = 20;

    /// Build a minimal signed PathInfo with a single blob in the store.
    async fn make_signed_pathinfo(handle: &StoreHandle, name: &str, content: &[u8]) -> PathInfo {
        // Ingest blob.
        let mut writer = handle.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        let blob_digest = writer.close().await.unwrap();

        // Compute NAR hash/size by rendering.
        let node = Node::File {
            digest: blob_digest,
            size: content.len() as u64,
            executable: false,
        };
        let nar_buf = render_nar_bytes_test(handle, &node).await;

        let nar_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_buf).into()
        };

        // Derive a unique digest from the name so different names produce different store paths.
        let mut digest = [0u8; 20];
        for (i, b) in name.as_bytes().iter().enumerate().take(20) {
            digest[i] = *b;
        }
        let store_path = StorePath::from_name_and_digest_fixed(name, digest).unwrap();

        let mut pi = PathInfo {
            store_path,
            node: node.clone(),
            references: vec![],
            nar_sha256,
            nar_size: nar_buf.len() as u64,
            signatures: vec![],
            deriver: None,
            ca: None,
        };

        sign_pathinfo(&mut pi);
        pi
    }

    fn test_signing_key() -> nix_compat::narinfo::SigningKey<ed25519_dalek::SigningKey> {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        nix_compat::narinfo::SigningKey::new("test-key-1".to_string(), secret)
    }

    fn test_verifying_key() -> VerifyingKey {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[42u8; 32]);
        VerifyingKey::new("test-key-1".to_string(), secret.verifying_key())
    }

    fn sign_pathinfo(pi: &mut PathInfo) {
        let signing_key = test_signing_key();
        let store_path_ref: nix_compat::store_path::StorePathRef = pi.store_path.as_ref();
        let refs: Vec<nix_compat::store_path::StorePathRef> = pi.references.iter().map(StorePath::as_ref).collect();
        let fp = nix_compat::narinfo::fingerprint(&store_path_ref, &pi.nar_sha256, pi.nar_size, refs.iter());
        let sig = signing_key.sign(fp.as_bytes()).to_owned();
        pi.signatures.push(sig);
    }

    async fn render_nar_bytes_test(handle: &StoreHandle, node: &Node) -> Vec<u8> {
        use snix_store::nar::write_nar;
        use tokio::io::AsyncReadExt;

        let (mut reader, writer) = tokio::io::duplex(64 * 1024);
        let node = node.clone();
        let blob_service = handle.blob_service();
        let directory_service = handle.directory_service();
        let write_task = tokio::spawn(async move { write_nar(writer, &node, blob_service, directory_service).await });
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.unwrap();
        write_task.await.unwrap().unwrap();
        buf
    }

    async fn open_test_store(dir: &std::path::Path) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
            backend: crate::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
    }

    #[derive(Default)]
    struct LoopbackServerState {
        objects: HashMap<String, Vec<u8>>,
        requests: Vec<RecordedRequest>,
    }

    async fn spawn_loopback_cache_server(
        required_bearer: Option<String>,
        expected_s3_creds: Option<(S3Credentials, String)>,
    ) -> (String, Arc<Mutex<LoopbackServerState>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(LoopbackServerState::default()));
        let state_server = Arc::clone(&state);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state_server);
                let required_bearer = required_bearer.clone();
                let expected_s3_creds = expected_s3_creds.clone();

                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let parts: Vec<&str> = req_line.split_whitespace().collect();
                    if parts.len() < 2 {
                        return;
                    }
                    let method = parts[0].to_string();
                    let path = parts[1].to_string();

                    let mut headers = HashMap::new();
                    let mut content_len: usize = 0;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let val = v.trim().to_string();
                            if key == "content-length" {
                                content_len = val.parse().unwrap_or(0);
                            }
                            headers.insert(key, val);
                        }
                    }

                    while buf.len() < header_end + content_len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = buf[header_end..header_end + content_len].to_vec();

                    state.lock().unwrap().requests.push(RecordedRequest {
                        method: method.clone(),
                        path: path.clone(),
                        headers: headers.clone(),
                    });

                    if let Some(ref expected) = required_bearer {
                        let expected_hdr = format!("Bearer {expected}");
                        if headers.get("authorization").map(String::as_str) != Some(expected_hdr.as_str()) {
                            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    if let Some((ref creds, ref region)) = expected_s3_creds {
                        let amz_date = headers.get("x-amz-date").cloned().unwrap_or_default();
                        let auth_hdr = headers.get("authorization").cloned().unwrap_or_default();
                        let full_url = Url::parse(&format!("http://{addr}{path}")).unwrap();
                        let recomputed =
                            sign_sigv4_request(&method, &full_url, &body, region, creds, &amz_date).unwrap();
                        if auth_hdr != recomputed.authorization {
                            let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    match method.as_str() {
                        "PUT" => {
                            state.lock().unwrap().objects.insert(path, body);
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "HEAD" => {
                            let len = state.lock().unwrap().objects.get(&path).map(Vec::len);
                            let resp = match len {
                                Some(n) => {
                                    format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n")
                                }
                                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    .to_string(),
                            };
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "GET" => {
                            let obj = state.lock().unwrap().objects.get(&path).cloned();
                            match obj {
                                Some(bytes) => {
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        bytes.len()
                                    );
                                    let _ = stream.write_all(hdr.as_bytes()).await;
                                    let _ = stream.write_all(&bytes).await;
                                }
                                None => {
                                    let resp =
                                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                }
                            }
                        }
                        _ => {
                            let resp =
                                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                    }
                });
            }
        });

        (format!("http://{addr}"), state, task)
    }

    #[tokio::test]
    async fn push_single_signed_path() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let pi = make_signed_pathinfo(&handle, "hello", b"hello world").await;

        let dest = tmp.path().join("cache");
        let report = export_paths_to_cache_dir(&handle, std::slice::from_ref(&pi), &dest, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        assert_eq!(report.pushed_count, 1);
        assert_eq!(report.skipped_unsigned_count, 0);
        assert_eq!(report.skipped_already_present_count, 0);
        assert_eq!(report.paths.len(), 1);
        assert_eq!(report.paths[0].store_path, pi.store_path.to_string());

        // Verify nix-cache-info exists.
        let cache_info = std::fs::read_to_string(dest.join("nix-cache-info")).unwrap();
        assert!(cache_info.contains("StoreDir: /nix/store"));
        assert!(cache_info.contains("WantMassQuery: 1"));

        // Verify narinfo file exists and is parseable.
        let digest_str = nixbase32::encode(pi.store_path.digest());
        let narinfo_text = std::fs::read_to_string(dest.join(format!("{digest_str}.narinfo"))).unwrap();
        assert!(narinfo_text.contains("StorePath:"));
        assert!(narinfo_text.contains("NarHash:"));
        assert!(narinfo_text.contains("URL: nar/"));
        assert!(narinfo_text.contains("Sig:"));

        // Verify NAR file exists.
        let nar_hash_b32 = nixbase32::encode(&pi.nar_sha256);
        let nar_path = dest.join("nar").join(format!("{nar_hash_b32}.nar"));
        assert!(nar_path.exists(), "NAR file must exist");

        // Verify NAR sha256 matches.
        let nar_bytes = std::fs::read(&nar_path).unwrap();
        let actual_sha256: [u8; 32] = {
            use sha2::Digest;
            sha2::Sha256::digest(&nar_bytes).into()
        };
        assert_eq!(actual_sha256, pi.nar_sha256, "NAR sha256 must match PathInfo");
    }

    #[tokio::test]
    async fn push_normalizes_deriver_suffix_and_writes_parseable_narinfo() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let mut path_info = make_signed_pathinfo(&handle, "deriver-roundtrip", b"roundtrip").await;
        path_info.deriver = Some(
            StorePath::from_name_and_digest_fixed(
                "example-package.drv",
                [DERIVER_DIGEST_BYTE; STORE_PATH_DIGEST_BYTES],
            )
            .unwrap(),
        );

        let destination = tmp.path().join("cache");
        export_paths_to_cache_dir(&handle, &[path_info.clone()], &destination, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        let digest = nixbase32::encode(path_info.store_path.digest());
        let text = std::fs::read_to_string(destination.join(format!("{digest}.narinfo"))).unwrap();
        let parsed = nix_compat::narinfo::NarInfo::parse(&text).expect("pushed narinfo must parse");
        assert!(text.contains("Deriver:"));
        assert!(!text.contains(".drv.drv"), "deriver suffix must not be duplicated: {text}");
        assert_eq!(*parsed.deriver.unwrap().name(), "example-package");
    }

    #[test]
    fn deriver_normalization_rejects_an_empty_base_name() {
        let deriver =
            StorePath::from_name_and_digest_fixed(".drv", [DERIVER_DIGEST_BYTE; STORE_PATH_DIGEST_BYTES]).unwrap();

        let error = normalize_narinfo_deriver(&deriver).unwrap_err();

        assert!(error.to_string().contains("deriver name is empty"));
        assert_eq!(deriver.name(), ".drv");
    }

    #[tokio::test]
    async fn push_skips_unsigned_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;

        let mut pi = make_signed_pathinfo(&handle, "unsigned-pkg", b"data").await;
        pi.signatures.clear(); // make it unsigned

        let dest = tmp.path().join("cache");
        let report = export_paths_to_cache_dir(&handle, &[pi], &dest, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        assert_eq!(report.pushed_count, 0);
        assert_eq!(report.skipped_unsigned_count, 1);
    }

    #[tokio::test]
    async fn push_includes_unsigned_when_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;

        let mut pi = make_signed_pathinfo(&handle, "unsigned-pkg", b"data").await;
        pi.signatures.clear();

        let dest = tmp.path().join("cache");
        let report = export_paths_to_cache_dir(&handle, &[pi], &dest, &PushOptions { trust_unsigned: true })
            .await
            .unwrap();

        assert_eq!(report.pushed_count, 1);
        assert_eq!(report.skipped_unsigned_count, 0);
    }

    #[tokio::test]
    async fn push_idempotent_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let pi = make_signed_pathinfo(&handle, "hello", b"hello world").await;

        let dest = tmp.path().join("cache");
        let opts = PushOptions { trust_unsigned: false };

        // First push.
        let r1 = export_paths_to_cache_dir(&handle, std::slice::from_ref(&pi), &dest, &opts).await.unwrap();
        assert_eq!(r1.pushed_count, 1);

        // Second push — same path.
        let r2 = export_paths_to_cache_dir(&handle, &[pi], &dest, &opts).await.unwrap();
        assert_eq!(r2.pushed_count, 0);
        assert_eq!(r2.skipped_already_present_count, 1);
    }

    #[tokio::test]
    async fn push_multiple_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let a = make_signed_pathinfo(&handle, "pkg-a", b"aaa").await;
        let b = make_signed_pathinfo(&handle, "pkg-b", b"bbb").await;
        let c = make_signed_pathinfo(&handle, "pkg-c", b"ccc").await;

        let dest = tmp.path().join("cache");
        let report = export_paths_to_cache_dir(&handle, &[a, b, c], &dest, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        assert_eq!(report.pushed_count, 3);
        assert_eq!(report.paths.len(), 3);

        // Three narinfo files + up to three NARs.
        let narinfo_count = std::fs::read_dir(&dest)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "narinfo"))
            .count();
        assert_eq!(narinfo_count, 3);
    }

    #[tokio::test]
    async fn push_narinfo_references_match() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;

        let ref_a = StorePath::from_name_and_digest_fixed("ref-a", [1u8; 20]).unwrap();
        let ref_b = StorePath::from_name_and_digest_fixed("ref-b", [2u8; 20]).unwrap();

        let mut pi = make_signed_pathinfo(&handle, "with-refs", b"content").await;
        pi.references = vec![ref_a.clone(), ref_b.clone()];

        // Re-sign after modifying references.
        pi.signatures.clear();
        sign_pathinfo(&mut pi);

        let dest = tmp.path().join("cache");
        export_paths_to_cache_dir(&handle, std::slice::from_ref(&pi), &dest, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        let digest_str = nixbase32::encode(pi.store_path.digest());
        let narinfo_text = std::fs::read_to_string(dest.join(format!("{digest_str}.narinfo"))).unwrap();

        // References line must contain both ref names.
        assert!(narinfo_text.contains("ref-a"), "narinfo must list ref-a");
        assert!(narinfo_text.contains("ref-b"), "narinfo must list ref-b");

        // NarHash and NarSize must match.
        let expected_hash_str = nixbase32::encode(&pi.nar_sha256);
        assert!(
            narinfo_text.contains(&format!("NarHash: sha256:{expected_hash_str}")),
            "NarHash must match PathInfo"
        );
        assert!(narinfo_text.contains(&format!("NarSize: {}", pi.nar_size)), "NarSize must match PathInfo");
    }

    #[tokio::test]
    async fn push_preserves_existing_nix_cache_info() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store(tmp.path()).await;
        let pi = make_signed_pathinfo(&handle, "hello", b"hello").await;

        let dest = tmp.path().join("cache");
        std::fs::create_dir_all(&dest).unwrap();
        let existing = "StoreDir: /custom/store\nPriority: 10\n";
        std::fs::write(dest.join("nix-cache-info"), existing).unwrap();

        export_paths_to_cache_dir(&handle, &[pi], &dest, &PushOptions { trust_unsigned: false })
            .await
            .unwrap();

        let cache_info = std::fs::read_to_string(dest.join("nix-cache-info")).unwrap();
        assert_eq!(cache_info, existing, "existing nix-cache-info must be preserved");
    }

    async fn open_test_store_with_prefix(dir: &std::path::Path, store_dir: &str) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: crate::StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: store_dir.to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn push_custom_store_dir_narinfo_uses_correct_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let handle = open_test_store_with_prefix(tmp.path(), "/crunch/store").await;
        let pi = make_signed_pathinfo(&handle, "hello", b"hello world").await;

        let dest = tmp.path().join("cache");
        let report = export_paths_to_cache_dir(&handle, std::slice::from_ref(&pi), &dest, &PushOptions {
            trust_unsigned: false,
        })
        .await
        .unwrap();

        assert_eq!(report.pushed_count, 1);

        // nix-cache-info must reference the custom store dir.
        let cache_info = std::fs::read_to_string(dest.join("nix-cache-info")).unwrap();
        assert!(
            cache_info.contains("StoreDir: /crunch/store"),
            "nix-cache-info must use /crunch/store, got: {cache_info}"
        );

        // narinfo StorePath line must use the custom prefix.
        let digest_str = nixbase32::encode(pi.store_path.digest());
        let narinfo_text = std::fs::read_to_string(dest.join(format!("{digest_str}.narinfo"))).unwrap();
        assert!(
            narinfo_text.contains("StorePath: /crunch/store/"),
            "narinfo must use /crunch/store prefix, got: {narinfo_text}"
        );
        assert!(!narinfo_text.contains("/nix/store/"), "narinfo must not contain /nix/store/, got: {narinfo_text}");
    }

    #[tokio::test]
    async fn compressed_push_zstd_xz_none_roundtrips_through_pull() {
        let payload = b"compressible mantle nix binary cache payload! ".repeat(200);
        let cases = [
            ("none", PushCompression::None, ".nar", "none"),
            ("zstd", PushCompression::Zstd { level: 3 }, ".nar.zst", "zstd"),
            ("xz", PushCompression::Xz { level: 3 }, ".nar.xz", "xz"),
        ];

        for (label, compression, expected_ext, expected_comp_name) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let push_store = open_test_store(&tmp.path().join("push")).await;
            let pi = make_signed_pathinfo(&push_store, &format!("pkg-{label}"), &payload).await;
            let cache_dir = tmp.path().join(format!("cache-{label}"));

            let opts = HttpPushOptions {
                compression,
                emit_listings: true,
                ..HttpPushOptions::default()
            };
            let summary =
                export_paths_to_cache_dir_with_options(&push_store, std::slice::from_ref(&pi), &cache_dir, &opts)
                    .await
                    .unwrap();

            assert_eq!(summary.uploaded, 1, "case {label}");
            assert_eq!(summary.skipped_present, 0, "case {label}");
            assert_eq!(summary.listings_emitted, 1, "case {label}");
            assert_eq!(summary.nar_bytes, pi.nar_size, "case {label}");

            let digest_b32 = nixbase32::encode(pi.store_path.digest());
            let narinfo_text = std::fs::read_to_string(cache_dir.join(format!("{digest_b32}.narinfo"))).unwrap();
            let parsed = nix_compat::narinfo::NarInfo::parse(&narinfo_text).unwrap();

            assert!(
                parsed.url.starts_with("nar/") && parsed.url.ends_with(expected_ext),
                "case {label}: unexpected URL {}",
                parsed.url
            );
            assert!(
                narinfo_text.contains(&format!("Compression: {expected_comp_name}\n")),
                "case {label}: missing Compression header in {narinfo_text}"
            );

            // Verify FileHash and FileSize match exact compressed bytes on disk.
            let disk_nar_bytes = std::fs::read(cache_dir.join(parsed.url)).unwrap();
            let actual_file_hash: [u8; 32] = Sha256::digest(&disk_nar_bytes).into();
            assert_eq!(parsed.file_hash, Some(actual_file_hash), "case {label}: FileHash mismatch");
            assert_eq!(parsed.file_size, Some(disk_nar_bytes.len() as u64), "case {label}: FileSize mismatch");
            assert_eq!(parsed.nar_hash, pi.nar_sha256, "case {label}: NarHash mismatch");
            assert_eq!(parsed.nar_size, pi.nar_size, "case {label}: NarSize mismatch");
            assert_eq!(parsed.signatures.len(), 1, "case {label}: Sig missing");

            if !matches!(compression, PushCompression::None) {
                assert!(
                    summary.compressed_bytes < summary.nar_bytes,
                    "case {label}: expected compression ratio < 1 ({} vs {})",
                    summary.compressed_bytes,
                    summary.nar_bytes
                );
            }

            // Verify `.ls` file emitted and valid.
            let ls_json = std::fs::read_to_string(cache_dir.join(format!("{digest_b32}.ls"))).unwrap();
            let listing = NarListing::from_json_str(&ls_json).unwrap();
            assert_eq!(listing.version, 1);
            assert!(matches!(listing.root, NarListingNode::Regular { .. }));

            // Round-trip back through Mantle's own `pull.rs` with strict signature verification!
            let mut pull_store = open_test_store(&tmp.path().join("pull")).await;
            let pull_report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &PullOptions {
                trusted_public_keys: vec![test_verifying_key()],
                trust_unsigned: false,
            })
            .await
            .unwrap();
            assert_eq!(pull_report.imported_count, 1, "case {label}: pull failed");
            let pulled_pi =
                pull_store.cached_path_info(&pi.store_path).await.unwrap().expect("pulled pathinfo must exist");
            assert_eq!(pulled_pi.nar_sha256, pi.nar_sha256);
            assert_eq!(pulled_pi.nar_size, pi.nar_size);
        }
    }

    #[tokio::test]
    async fn http_put_push_with_head_dedup_bearer_auth_listings_realisations_and_http_pull_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("push")).await;
        let payload = b"http binary cache push content ".repeat(100);
        let pi = make_signed_pathinfo(&push_store, "http-zstd-pkg", &payload).await;

        let drv_id = DrvOutputId::from_sha256(&[0x55; 32], "out").unwrap().as_canonical_string();
        let mut realisation = Realisation::new(drv_id.clone(), pi.store_path.to_string()).unwrap();
        realisation.sign(&test_signing_key()).unwrap();

        let (base_url, server_state, server_task) =
            spawn_loopback_cache_server(Some("mantle-push-secret".to_string()), None).await;

        // 1. Unauthenticated push is rejected (401).
        let unauth_err =
            push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &base_url, &HttpPushOptions::default())
                .await;
        assert!(unauth_err.is_err(), "unauthenticated push must fail");

        // 2. Authenticated push succeeds with zstd + .ls + .doi.
        let opts = HttpPushOptions {
            compression: PushCompression::Zstd { level: 3 },
            emit_listings: true,
            bearer_token: Some("mantle-push-secret".to_string()),
            realisations: vec![realisation.clone()],
            ..HttpPushOptions::default()
        };
        let s1 = push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &base_url, &opts).await.unwrap();
        assert_eq!(s1.uploaded, 1);
        assert_eq!(s1.skipped_present, 0);
        assert_eq!(s1.listings_emitted, 1);
        assert_eq!(s1.realisations_emitted, 1);
        assert!(s1.compressed_bytes < s1.nar_bytes);

        let put_paths_after_first: Vec<String> = server_state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.method == "PUT")
            .map(|r| r.path.clone())
            .collect();
        // nix-cache-info + nar/*.nar.zst + *.ls + *.narinfo + realisations/*.doi = 5 PUTs
        assert_eq!(put_paths_after_first.len(), 5);
        let nar_put_idx = put_paths_after_first
            .iter()
            .position(|p| p.starts_with("/nar/") && p.ends_with(".nar.zst"))
            .expect("compressed NAR must be uploaded");
        let narinfo_put_idx = put_paths_after_first
            .iter()
            .position(|p| p.ends_with(".narinfo"))
            .expect("narinfo must be uploaded");
        assert!(nar_put_idx < narinfo_put_idx, "NAR must be uploaded before .narinfo");

        // 3. Second push without force deduplicates cleanly via HEAD (zero new PUTs!).
        let s2 = push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &base_url, &opts).await.unwrap();
        assert_eq!(s2.uploaded, 0);
        assert_eq!(s2.skipped_present, 1);
        assert_eq!(s2.listings_emitted, 0);
        assert_eq!(s2.realisations_emitted, 0);

        let put_count_after_second = server_state.lock().unwrap().requests.iter().filter(|r| r.method == "PUT").count();
        assert_eq!(put_count_after_second, 5, "HEAD dedup must prevent redundant PUTs");

        // 4. Push with force=true re-uploads.
        let force_opts = HttpPushOptions { force: true, ..opts };
        let s3 = push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &base_url, &force_opts)
            .await
            .unwrap();
        assert_eq!(s3.uploaded, 1);
        assert_eq!(s3.skipped_present, 0);

        server_task.abort();

        // 5. Open unauthenticated loopback server and verify full HTTP push -> pull.rs round-trip!
        let (open_url, _open_state, open_task) = spawn_loopback_cache_server(None, None).await;
        let open_opts = HttpPushOptions {
            compression: PushCompression::Zstd { level: 3 },
            emit_listings: true,
            ..HttpPushOptions::default()
        };
        let pushed = push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &open_url, &open_opts)
            .await
            .unwrap();
        assert_eq!(pushed.uploaded, 1);

        let mut pull_store = open_test_store(&tmp.path().join("http-pull")).await;
        let pull_report = import_paths_from_http_cache(
            &pull_store,
            &Url::parse(&open_url).unwrap(),
            std::slice::from_ref(&pi.store_path),
            &PullOptions {
                trusted_public_keys: vec![test_verifying_key()],
                trust_unsigned: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(pull_report.imported_count, 1);
        let pulled_pi = pull_store.cached_path_info(&pi.store_path).await.unwrap().unwrap();
        assert_eq!(pulled_pi.nar_sha256, pi.nar_sha256);

        open_task.abort();
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vectors() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            data_encoding::HEXLOWER.encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn format_amz_date_handles_epoch_spec_date_and_leap_day() {
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        // 2013-05-24T00:00:00Z (AWS SigV4 specification test timestamp)
        assert_eq!(format_amz_date(1_369_353_600), "20130524T000000Z");
        // 2024-02-29T23:59:59Z (leap day)
        assert_eq!(format_amz_date(1_709_251_199), "20240229T235959Z");
    }

    #[test]
    fn s3_url_parsing_and_sigv4_signing_vectors() {
        let ep = S3Endpoint::parse("s3://my-cache/nix/v1?endpoint=http://127.0.0.1:9000&region=us-west-2").unwrap();
        assert_eq!(ep.bucket, "my-cache");
        assert_eq!(ep.prefix, "nix/v1");
        assert_eq!(ep.region, "us-west-2");
        assert!(ep.force_path_style);
        assert_eq!(
            ep.object_url("nar/abc.nar.zst").unwrap().as_str(),
            "http://127.0.0.1:9000/my-cache/nix/v1/nar/abc.nar.zst"
        );

        let aws_ep = S3Endpoint::parse("s3://prod-nix-cache?region=eu-central-1").unwrap();
        assert!(!aws_ep.force_path_style);
        assert_eq!(
            aws_ep.object_url("nix-cache-info").unwrap().as_str(),
            "https://prod-nix-cache.s3.eu-central-1.amazonaws.com/nix-cache-info"
        );

        // Verify deterministic SigV4 signature against AWS S3 GET test vector.
        let creds = S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
        };
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let signed = sign_sigv4_request("GET", &url, b"", "us-east-1", &creds, "20130524T000000Z").unwrap();
        assert_eq!(signed.signed_headers, "host;x-amz-content-sha256;x-amz-date");
        assert!(signed.authorization.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }

    #[tokio::test]
    async fn s3_sigv4_push_and_head_dedup_verified_by_loopback_server() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("s3-push")).await;
        let pi = make_signed_pathinfo(&push_store, "s3-artifact", b"s3 sigv4 test payload").await;

        let creds = S3Credentials {
            access_key_id: "AKIAEXAMPLEKEY123".to_string(),
            secret_access_key: "super-secret-s3-key-for-sigv4-verification".to_string(),
            session_token: Some("temp-session-token".to_string()),
        };
        let region = "us-west-2".to_string();
        let (http_endpoint, server_state, server_task) =
            spawn_loopback_cache_server(None, Some((creds.clone(), region.clone()))).await;

        let s3_url = format!("s3://nix-bucket/cache-prefix?endpoint={http_endpoint}&region={region}");
        let opts = HttpPushOptions {
            compression: PushCompression::Zstd { level: 3 },
            emit_listings: true,
            s3_credentials: Some(creds),
            ..HttpPushOptions::default()
        };

        let s1 = push_paths_to_http_cache(&push_store, std::slice::from_ref(&pi), &s3_url, &opts).await.unwrap();
        assert_eq!(s1.uploaded, 1);
        assert_eq!(s1.listings_emitted, 1);

        // Verify objects landed under /nix-bucket/cache-prefix/... with valid SigV4 headers.
        {
            let guard = server_state.lock().unwrap();
            let digest_b32 = nixbase32::encode(pi.store_path.digest());
            assert!(guard.objects.contains_key("/nix-bucket/cache-prefix/nix-cache-info"));
            assert!(guard.objects.contains_key(&format!("/nix-bucket/cache-prefix/{digest_b32}.narinfo")));
            assert!(guard.objects.contains_key(&format!("/nix-bucket/cache-prefix/{digest_b32}.ls")));
            assert!(guard.requests.iter().all(|r| {
                r.headers
                    .get("authorization")
                    .is_some_and(|h| h.starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLEKEY123/"))
                    && r.headers.contains_key("x-amz-date")
                    && r.headers.contains_key("x-amz-content-sha256")
                    && r.headers.get("x-amz-security-token").map(String::as_str) == Some("temp-session-token")
            }));
        }

        // Second push skips via signed HEAD request.
        let s2 = push_paths_to_http_cache(&push_store, &[pi], &s3_url, &opts).await.unwrap();
        assert_eq!(s2.uploaded, 0);
        assert_eq!(s2.skipped_present, 1);

        server_task.abort();
    }

    #[tokio::test]
    async fn push_dynamically_signs_unsigned_path_and_preserves_ca_and_deriver() {
        let tmp = tempfile::tempdir().unwrap();
        let push_store = open_test_store(&tmp.path().join("sign-push")).await;
        let mut pi = make_signed_pathinfo(&push_store, "dynamic-ca", b"content-addressed payload").await;
        pi.signatures.clear();
        pi.ca = Some(nix_compat::nixhash::CAHash::Nar(nix_compat::nixhash::NixHash::Sha256(pi.nar_sha256)));
        pi.deriver = Some(
            StorePath::from_name_and_digest_fixed("dynamic-ca.drv", [DERIVER_DIGEST_BYTE; STORE_PATH_DIGEST_BYTES])
                .unwrap(),
        );

        let cache_dir = tmp.path().join("cache-dynamic");
        let opts = HttpPushOptions {
            compression: PushCompression::Zstd { level: 3 },
            signing_key: Some(test_signing_key()),
            ..HttpPushOptions::default()
        };
        let summary = export_paths_to_cache_dir_with_options(&push_store, std::slice::from_ref(&pi), &cache_dir, &opts)
            .await
            .unwrap();
        assert_eq!(summary.uploaded, 1);

        let digest_b32 = nixbase32::encode(pi.store_path.digest());
        let narinfo_text = std::fs::read_to_string(cache_dir.join(format!("{digest_b32}.narinfo"))).unwrap();
        assert!(narinfo_text.contains("CA: fixed:r:sha256:"), "CA missing in {narinfo_text}");
        assert!(narinfo_text.contains("Deriver: "), "Deriver missing in {narinfo_text}");
        assert!(narinfo_text.contains("Sig: test-key-1:"), "Sig missing in {narinfo_text}");

        // Must pass strict signature verification in pull.rs!
        let pull_store = open_test_store(&tmp.path().join("sign-pull")).await;
        let pull_report = import_paths_from_cache_dir(&pull_store, &cache_dir, None, &PullOptions {
            trusted_public_keys: vec![test_verifying_key()],
            trust_unsigned: false,
        })
        .await
        .unwrap();
        assert_eq!(pull_report.imported_count, 1);
    }
}
