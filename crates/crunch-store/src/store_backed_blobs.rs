#![forbid(unsafe_code)]
//! Zero-copy store-backed `BlobService` adapter.
//!
//! Wraps a local `BlobService` (`<state_dir>/blobs`) with a compact, crash-safe
//! metadata index (`<state_dir>/store-backed-blobs.index`) mapping BLAKE3 file
//! digests directly to immutable regular files already materialized under
//! `<store-prefix>`.
//!
//! - Writes (`open_write`) always go to the wrapped `BlobService` unchanged.
//! - Reads (`has`, `chunks`, `open_read`) check the wrapped `BlobService` first, falling back to
//!   verified on-disk store files without duplicating payloads into `<state_dir>/blobs`.
//! - Every read enforces strict symlink containment under the canonical store root and exact
//!   byte-length verification, failing closed if a backing file is missing, replaced by a symlink,
//!   escapes `<store-prefix>`, or changes size.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::SystemTime;

use async_trait::async_trait;
use serde::Deserialize;
use serde::Serialize;
use snix_castore::B3Digest;
use snix_castore::blobservice::BlobReader;
use snix_castore::blobservice::BlobService;
use snix_castore::blobservice::BlobWriter;
use snix_castore::proto::stat_blob_response::ChunkMeta;
use snix_castore::service_provenance::LayeredRead;

use crate::Error;

/// On-disk filename of the compact store-backed blob index inside `<state_dir>`.
pub const STORE_BACKED_BLOBS_INDEX_FILENAME: &str = "store-backed-blobs.index";

const INDEX_MAGIC: &[u8; 12] = b"MANTLEZCB1\0\0";
const INDEX_VERSION: u32 = 1;
const INDEX_HEADER_BYTES: usize = 16;
const MAX_STORE_BACKED_INDEX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STORE_BACKED_INDEX_ENTRIES: usize = 4_000_000;
const MAX_RELATIVE_PATH_BYTES: usize = 4_096;

/// One immutable on-disk file location backing a castore BLAKE3 blob digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StoreBackedBlobRecord {
    /// Clean slash-separated relative path under `<store-prefix>`
    /// (e.g. `<32-nixbase32>-<name>` or `<32-nixbase32>-<name>/bin/tool`).
    pub relative_path: String,
    /// Exact observed file length in bytes.
    pub size: u64,
}

#[derive(Serialize, Deserialize)]
struct DiskIndexEntry {
    digest: [u8; 32],
    relative_path: String,
    size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IndexDiskStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

impl IndexDiskStamp {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }
}

#[derive(Default)]
struct LoadedIndexState {
    entries: HashMap<[u8; 32], StoreBackedBlobRecord>,
    disk_stamp: Option<IndexDiskStamp>,
    checked_disk: bool,
}

/// `BlobService` adapter that serves zero-copy adopted file blobs directly from
/// `<store-prefix>` while delegating normal blob writes and hits to `inner`.
pub struct StoreBackedBlobService {
    inner: Arc<dyn BlobService>,
    state_dir: PathBuf,
    store_root: PathBuf,
    read_only: bool,
    index: RwLock<LoadedIndexState>,
}

impl StoreBackedBlobService {
    /// Wrap `inner` with store-backed read-back rooted at `store_root` and
    /// indexed under `state_dir/store-backed-blobs.index`.
    pub fn new(inner: Arc<dyn BlobService>, state_dir: PathBuf, store_root: PathBuf, read_only: bool) -> Self {
        Self {
            inner,
            state_dir,
            store_root,
            read_only,
            index: RwLock::new(LoadedIndexState::default()),
        }
    }

    fn index_path(&self) -> PathBuf {
        self.state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME)
    }

    /// Atomically persist a batch of `(digest, StoreBackedBlobRecord)` mappings
    /// into `<state_dir>/store-backed-blobs.index` and make them immediately
    /// visible to this handle.
    ///
    /// Returns the number of newly inserted distinct digests.
    pub fn register_batch(&self, batch: &[(B3Digest, StoreBackedBlobRecord)]) -> Result<usize, Error> {
        if self.read_only {
            return Err(Error::BlobService(
                "cannot register store-backed blobs in a read-only store layer".to_string(),
            ));
        }
        if batch.is_empty() {
            return Ok(0);
        }

        // Pre-validate every record before touching lock or disk (fail-closed).
        for (_, record) in batch {
            validate_store_backed_relative_path(&record.relative_path)?;
        }

        let index_path = self.index_path();
        let mut guard = self
            .index
            .write()
            .map_err(|_| Error::BlobService("store-backed blob index lock poisoned".to_string()))?;

        // Ensure any existing on-disk index entries are merged before rewriting.
        if !guard.checked_disk {
            let (disk_entries, disk_stamp) = load_index_from_disk(&index_path)?;
            guard.entries = disk_entries;
            guard.disk_stamp = disk_stamp;
            guard.checked_disk = true;
        }

        let mut staged = guard.entries.clone();
        let mut newly_added: usize = 0;
        for (digest, record) in batch {
            let key: [u8; 32] = digest
                .as_slice()
                .try_into()
                .map_err(|_| Error::BlobService("store-backed blob digest did not have 32 bytes".to_string()))?;
            if let Some(existing) = staged.get(&key) {
                if existing.size != record.size {
                    return Err(Error::BlobService(format!(
                        "store-backed blob size conflict for {}: existing={} bytes ({}), new={} bytes ({})",
                        digest, existing.size, existing.relative_path, record.size, record.relative_path
                    )));
                }
                // If the previous backing path disappeared on disk, refresh it to the newly
                // verified path with the same content hash and length.
                let keep_existing = self.resolve_verified_file(existing).map(|opt| opt.is_some()).unwrap_or(false);
                if !keep_existing {
                    staged.insert(key, record.clone());
                }
            } else {
                if staged.len() >= MAX_STORE_BACKED_INDEX_ENTRIES {
                    return Err(Error::BlobService(format!(
                        "store-backed blob index exceeds limit {MAX_STORE_BACKED_INDEX_ENTRIES}"
                    )));
                }
                staged.insert(key, record.clone());
                newly_added = newly_added.saturating_add(1);
            }
        }

        let new_stamp = persist_index_atomically(&self.state_dir, &index_path, &staged)?;
        guard.entries = staged;
        guard.disk_stamp = new_stamp;
        guard.checked_disk = true;
        Ok(newly_added)
    }

    fn observe_index_stamp(&self) -> io::Result<Option<IndexDiskStamp>> {
        let index_path = self.index_path();
        match fs::symlink_metadata(&index_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("store-backed blob index '{}' is not a regular file", index_path.display()),
                    ));
                }
                Ok(Some(IndexDiskStamp::from_metadata(&meta)))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn reload_record_if_disk_changed(&self, key: &[u8; 32]) -> io::Result<Option<StoreBackedBlobRecord>> {
        let observed_stamp = self.observe_index_stamp()?;
        let mut guard = self.index.write().map_err(|_| io::Error::other("store-backed blob index lock poisoned"))?;
        if guard.checked_disk && guard.disk_stamp == observed_stamp {
            return Ok(guard.entries.get(key).cloned());
        }

        let index_path = self.index_path();
        let (entries, disk_stamp) =
            load_index_from_disk(&index_path).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        guard.entries = entries;
        guard.disk_stamp = disk_stamp;
        guard.checked_disk = true;
        Ok(guard.entries.get(key).cloned())
    }

    fn lookup_record(&self, digest: &B3Digest) -> io::Result<Option<StoreBackedBlobRecord>> {
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;

        // Fast path: check already-loaded in-memory map under a shared read lock.
        {
            let guard = self.index.read().map_err(|_| io::Error::other("store-backed blob index lock poisoned"))?;
            if guard.checked_disk
                && let Some(record) = guard.entries.get(&key)
            {
                return Ok(Some(record.clone()));
            }
        }

        // Miss or first load: check whether the on-disk index exists or changed since last load.
        self.reload_record_if_disk_changed(&key)
    }

    /// Resolve a `StoreBackedBlobRecord` to a verified on-disk regular file
    /// strictly contained inside the canonical `store_root`.
    ///
    /// Walks every path component with `symlink_metadata` so deleted entries
    /// (e.g. after `nix-collect-garbage`), replaced parent directories, any
    /// intermediate or leaf symlink, escape outside `store_root`, or size
    /// mismatch all return `Ok(None)` cleanly and fail closed.
    fn resolve_verified_file(&self, record: &StoreBackedBlobRecord) -> io::Result<Option<PathBuf>> {
        if validate_store_backed_relative_path(&record.relative_path).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt store-backed blob relative path '{}'", record.relative_path),
            ));
        }
        let canonical_store_root = match fs::canonicalize(&self.store_root) {
            Ok(root) => root,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let segments: Vec<&str> = record.relative_path.split('/').collect();
        let mut current = canonical_store_root.clone();
        for (idx, segment) in segments.iter().enumerate() {
            current.push(segment);
            let meta = match fs::symlink_metadata(&current) {
                Ok(meta) => meta,
                Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
            let is_leaf = idx + 1 == segments.len();
            if is_leaf {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Ok(None);
                }
                if meta.len() != record.size {
                    return Ok(None);
                }
            } else if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Ok(None);
            }
        }
        let canonical_file = match fs::canonicalize(&current) {
            Ok(path) => path,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        if !canonical_file.starts_with(&canonical_store_root)
            || canonical_file == canonical_store_root
            || canonical_file != current
        {
            return Ok(None);
        }
        Ok(Some(canonical_file))
    }

    fn resolve_digest_file(&self, digest: &B3Digest) -> io::Result<Option<(PathBuf, u64)>> {
        let Some(record) = self.lookup_record(digest)? else {
            return Ok(None);
        };
        if let Some(path) = self.resolve_verified_file(&record)? {
            return Ok(Some((path, record.size)));
        }
        // Cached backing path disappeared (e.g. nix-collect-garbage) or mutated;
        // check if another writer refreshed the on-disk index to a live path.
        let key: [u8; 32] = digest
            .as_slice()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid BLAKE3 digest length"))?;
        let Some(refreshed) = self.reload_record_if_disk_changed(&key)? else {
            return Ok(None);
        };
        if refreshed == record {
            return Ok(None);
        }
        let Some(path) = self.resolve_verified_file(&refreshed)? else {
            return Ok(None);
        };
        Ok(Some((path, refreshed.size)))
    }
}

#[async_trait]
impl BlobService for StoreBackedBlobService {
    async fn has(&self, digest: &B3Digest) -> io::Result<bool> {
        if self.inner.has(digest).await? {
            return Ok(true);
        }
        Ok(self.resolve_digest_file(digest)?.is_some())
    }

    async fn open_read(&self, digest: &B3Digest) -> io::Result<Option<Box<dyn BlobReader>>> {
        if let Some(reader) = self.inner.open_read(digest).await? {
            return Ok(Some(reader));
        }
        let Some((path, expected_size)) = self.resolve_digest_file(digest)? else {
            return Ok(None);
        };
        let mut open_opts = tokio::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(target_os = "linux")]
        open_opts.custom_flags(libc::O_NOFOLLOW);
        let file = match open_opts.open(&path).await {
            Ok(file) => file,
            Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            #[cfg(target_os = "linux")]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            Err(err) => return Err(err),
        };
        let meta = file.metadata().await?;
        if !meta.is_file() || meta.len() != expected_size {
            return Ok(None);
        }
        Ok(Some(Box::new(file) as Box<dyn BlobReader>))
    }

    async fn open_read_with_layer(&self, digest: &B3Digest) -> io::Result<Option<LayeredRead<Box<dyn BlobReader>>>> {
        if let Some(layered) = self.inner.open_read_with_layer(digest).await? {
            return Ok(Some(layered));
        }
        Ok(self.open_read(digest).await?.map(LayeredRead::local))
    }

    async fn open_write(&self) -> Box<dyn BlobWriter> {
        self.inner.open_write().await
    }

    async fn chunks(&self, digest: &B3Digest) -> io::Result<Option<Vec<ChunkMeta>>> {
        if let Some(chunks) = self.inner.chunks(digest).await? {
            return Ok(Some(chunks));
        }
        if self.resolve_digest_file(digest)?.is_some() {
            // Unchunked single blob backed directly by the immutable file on disk.
            return Ok(Some(Vec::new()));
        }
        Ok(None)
    }

    async fn chunks_with_layer(&self, digest: &B3Digest) -> io::Result<Option<LayeredRead<Vec<ChunkMeta>>>> {
        if let Some(layered) = self.inner.chunks_with_layer(digest).await? {
            return Ok(Some(layered));
        }
        Ok(self.chunks(digest).await?.map(LayeredRead::local))
    }
}

/// Validate a slash-separated relative path stored inside `store-backed-blobs.index`.
///
/// Rejects empty strings, leading/trailing slashes, NUL bytes, backslashes, and
/// any path component other than `Component::Normal` (so `.`, `..`, root, and
/// drive prefixes are impossible).
pub fn validate_store_backed_relative_path(relative_path: &str) -> Result<(), Error> {
    if relative_path.is_empty() {
        return Err(Error::BlobService("store-backed blob relative path must not be empty".to_string()));
    }
    if relative_path.len() > MAX_RELATIVE_PATH_BYTES {
        return Err(Error::BlobService(format!(
            "store-backed blob relative path length {} exceeds limit {MAX_RELATIVE_PATH_BYTES}",
            relative_path.len()
        )));
    }
    if relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\0')
        || (cfg!(windows) && relative_path.contains('\\'))
        || relative_path.contains("//")
    {
        return Err(Error::BlobService(format!("invalid store-backed blob relative path '{relative_path}'")));
    }
    let mut component_count: usize = 0;
    for segment in relative_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(Error::BlobService(format!(
                "store-backed blob relative path '{relative_path}' contains forbidden segment '{segment}'"
            )));
        }
        component_count = component_count.saturating_add(1);
    }
    for component in Path::new(relative_path).components() {
        match component {
            Component::Normal(part) if !part.is_empty() => {}
            _ => {
                return Err(Error::BlobService(format!(
                    "store-backed blob relative path '{relative_path}' contains non-normal component"
                )));
            }
        }
    }
    if component_count == 0 {
        return Err(Error::BlobService("store-backed blob relative path has no components".to_string()));
    }
    Ok(())
}

/// Convert a verified file path under `canonical_store_root` into a canonical
/// slash-separated relative path string validated by `validate_store_backed_relative_path`.
pub(crate) fn store_backed_relative_path(canonical_store_root: &Path, file_path: &Path) -> Result<String, Error> {
    assert!(canonical_store_root.is_absolute(), "canonical store root must be absolute");
    let stripped = file_path.strip_prefix(canonical_store_root).map_err(|_| {
        Error::Store(format!(
            "zero-copy adopted file '{}' escaped canonical store root '{}'",
            file_path.display(),
            canonical_store_root.display()
        ))
    })?;
    let mut segments = Vec::new();
    for component in stripped.components() {
        match component {
            Component::Normal(seg) => {
                let seg_str = seg.to_str().ok_or_else(|| {
                    Error::Store(format!(
                        "zero-copy adopted file '{}' contains non-UTF-8 path component",
                        file_path.display()
                    ))
                })?;
                segments.push(seg_str);
            }
            _ => {
                return Err(Error::Store(format!(
                    "zero-copy adopted file '{}' contains invalid relative path component",
                    file_path.display()
                )));
            }
        }
    }
    let relative = segments.join("/");
    validate_store_backed_relative_path(&relative)?;
    Ok(relative)
}

fn load_index_from_disk(
    index_path: &Path,
) -> Result<(HashMap<[u8; 32], StoreBackedBlobRecord>, Option<IndexDiskStamp>), Error> {
    let meta = match fs::symlink_metadata(index_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((HashMap::new(), None)),
        Err(err) => {
            return Err(Error::BlobService(format!(
                "inspecting store-backed blob index '{}': {err}",
                index_path.display()
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' must be a regular file",
            index_path.display()
        )));
    }
    if meta.len() > MAX_STORE_BACKED_INDEX_BYTES {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' size {} exceeds limit {MAX_STORE_BACKED_INDEX_BYTES}",
            index_path.display(),
            meta.len()
        )));
    }
    let bytes = fs::read(index_path).map_err(|err| {
        Error::BlobService(format!("reading store-backed blob index '{}': {err}", index_path.display()))
    })?;
    if bytes.len() < INDEX_HEADER_BYTES || &bytes[..12] != INDEX_MAGIC {
        return Err(Error::BlobService(format!(
            "corrupt store-backed blob index '{}': invalid magic header",
            index_path.display()
        )));
    }
    let version = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if version != INDEX_VERSION {
        return Err(Error::BlobService(format!(
            "unsupported store-backed blob index '{}' version {version} (expected {INDEX_VERSION})",
            index_path.display()
        )));
    }
    let disk_entries: Vec<DiskIndexEntry> = postcard::from_bytes(&bytes[INDEX_HEADER_BYTES..]).map_err(|err| {
        Error::BlobService(format!("decoding store-backed blob index '{}': {err}", index_path.display()))
    })?;
    if disk_entries.len() > MAX_STORE_BACKED_INDEX_ENTRIES {
        return Err(Error::BlobService(format!(
            "store-backed blob index '{}' entry count {} exceeds limit {MAX_STORE_BACKED_INDEX_ENTRIES}",
            index_path.display(),
            disk_entries.len()
        )));
    }
    let mut map = HashMap::with_capacity(disk_entries.len());
    for entry in disk_entries {
        validate_store_backed_relative_path(&entry.relative_path)?;
        map.insert(entry.digest, StoreBackedBlobRecord {
            relative_path: entry.relative_path,
            size: entry.size,
        });
    }
    let stamp = Some(IndexDiskStamp::from_metadata(&meta));
    Ok((map, stamp))
}

fn persist_index_atomically(
    state_dir: &Path,
    index_path: &Path,
    entries: &HashMap<[u8; 32], StoreBackedBlobRecord>,
) -> Result<Option<IndexDiskStamp>, Error> {
    assert!(entries.len() <= MAX_STORE_BACKED_INDEX_ENTRIES);
    let mut sorted: Vec<DiskIndexEntry> = entries
        .iter()
        .map(|(digest, record)| DiskIndexEntry {
            digest: *digest,
            relative_path: record.relative_path.clone(),
            size: record.size,
        })
        .collect();
    sorted.sort_by_key(|entry| entry.digest);

    let payload = postcard::to_allocvec(&sorted)
        .map_err(|err| Error::BlobService(format!("serializing store-backed blob index: {err}")))?;
    let total_len = u64::try_from(INDEX_HEADER_BYTES.saturating_add(payload.len()))
        .map_err(|_| Error::BlobService("store-backed blob index length overflowed u64".to_string()))?;
    if total_len > MAX_STORE_BACKED_INDEX_BYTES {
        return Err(Error::BlobService(format!(
            "serialized store-backed blob index size {total_len} exceeds limit {MAX_STORE_BACKED_INDEX_BYTES}"
        )));
    }

    let mut temp = tempfile::NamedTempFile::new_in(state_dir).map_err(|err| {
        Error::BlobService(format!("creating temp store-backed blob index in '{}': {err}", state_dir.display()))
    })?;
    {
        use std::io::Write as _;
        let file = temp.as_file_mut();
        file.write_all(INDEX_MAGIC)
            .and_then(|()| file.write_all(&INDEX_VERSION.to_le_bytes()))
            .and_then(|()| file.write_all(&payload))
            .and_then(|()| file.sync_all())
            .map_err(|err| Error::BlobService(format!("writing temp store-backed blob index: {err}")))?;
    }
    temp.persist(index_path).map_err(|err| {
        Error::BlobService(format!(
            "atomically persisting store-backed blob index '{}': {}",
            index_path.display(),
            err.error
        ))
    })?;
    fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| Error::BlobService(format!("fsyncing state dir '{}': {err}", state_dir.display())))?;

    let meta = fs::symlink_metadata(index_path).map_err(|err| {
        Error::BlobService(format!("stat persisted store-backed blob index '{}': {err}", index_path.display()))
    })?;
    Ok(Some(IndexDiskStamp::from_metadata(&meta)))
}

#[cfg(test)]
mod tests {
    use snix_castore::blobservice::MemoryBlobService;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[tokio::test]
    async fn zero_copy_index_serves_reads_across_reopen_without_touching_inner_blobs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let entry_dir = store_root.join("00000000000000000000000000000001-demo/bin");
        fs::create_dir_all(&entry_dir).expect("mkdir entry");
        let payload = b"#!/bin/sh\necho zero-copy-hello\n";
        let file_path = entry_dir.join("tool");
        fs::write(&file_path, payload).expect("write tool");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let inner = Arc::new(MemoryBlobService::default());
        let svc = StoreBackedBlobService::new(inner.clone(), state_dir.clone(), store_root.clone(), false);
        let added = svc
            .register_batch(&[(digest, StoreBackedBlobRecord {
                relative_path: "00000000000000000000000000000001-demo/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
            })])
            .expect("register batch");
        assert_eq!(added, 1);

        // Inner blob service received 0 blobs.
        assert!(!inner.has(&digest).await.expect("inner has"));
        // Wrapper serves has/chunks/open_read directly from store_root.
        assert!(svc.has(&digest).await.expect("svc has"));
        assert_eq!(svc.chunks(&digest).await.expect("svc chunks"), Some(Vec::new()));
        let mut reader = svc.open_read(&digest).await.expect("open_read").expect("reader present");
        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).await.expect("read_to_end");
        assert_eq!(read_back, payload);

        // Reopen in a fresh service instance (simulating new process).
        let reopened = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        assert!(reopened.has(&digest).await.expect("reopened has"));
        let mut reopened_reader = reopened.open_read(&digest).await.expect("reopened open_read").expect("reader");
        let mut reopened_bytes = Vec::new();
        reopened_reader.read_to_end(&mut reopened_bytes).await.expect("reopened read");
        assert_eq!(reopened_bytes, payload);

        // Normal writes still go to inner blob service.
        let mut writer = svc.open_write().await;
        writer.write_all(b"written-normal-blob").await.expect("write");
        let written_digest = writer.close().await.expect("close");
        assert!(inner.has(&written_digest).await.expect("inner has written"));
    }

    #[tokio::test]
    async fn fails_closed_on_traversal_deleted_file_size_change_and_symlink_escape() {
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "../secret",
            "a/../b",
            "a/./b",
            "a//b",
            "a\0b",
            "a/",
        ] {
            assert!(
                validate_store_backed_relative_path(bad).is_err(),
                "expected invalid relative path to be rejected: {bad:?}"
            );
        }
        #[cfg(not(windows))]
        assert!(
            validate_store_backed_relative_path(
                "6qqq5prql4952z0wfm5ymjfr7cx4ab7z-systemd-262/example/systemd/system/system-systemd\\x2dcryptsetup.slice"
            )
            .is_ok(),
            "POSIX systemd escaped unit filenames containing literal backslashes must be accepted"
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        let file_path = store_root.join("00000000000000000000000000000002-file");
        let payload = b"immutable-content";
        fs::write(&file_path, payload).expect("write file");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        svc.register_batch(&[(digest, StoreBackedBlobRecord {
            relative_path: "00000000000000000000000000000002-file".to_string(),
            size: u64::try_from(payload.len()).expect("len"),
        })])
        .expect("register");
        assert!(svc.has(&digest).await.expect("present"));

        // Size change -> fail closed (returns false / None).
        fs::write(&file_path, b"immutable-content-extended").expect("mutate size");
        assert!(!svc.has(&digest).await.expect("size mismatch must be absent"));
        assert!(svc.open_read(&digest).await.expect("open_read").is_none());

        // Replacement with symlink pointing outside store_root -> fail closed.
        let outside = temp.path().join("outside-secret");
        fs::write(&outside, payload).expect("write outside");
        fs::remove_file(&file_path).expect("remove file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &file_path).expect("create symlink");
            assert!(!svc.has(&digest).await.expect("symlink replacement must fail closed"));
            assert!(svc.open_read(&digest).await.expect("open_read symlink").is_none());
            fs::remove_file(&file_path).expect("remove symlink");
        }

        // Deleted file -> fail closed.
        assert!(!svc.has(&digest).await.expect("deleted file must fail closed"));
        assert!(svc.open_read(&digest).await.expect("open_read deleted").is_none());
    }

    #[tokio::test]
    async fn corrupt_index_file_fails_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&store_root).expect("mkdir store");
        fs::write(state_dir.join(STORE_BACKED_BLOBS_INDEX_FILENAME), b"BADMAGIC12345678").expect("write corrupt");

        let svc = StoreBackedBlobService::new(Arc::new(MemoryBlobService::default()), state_dir, store_root, true);
        let digest = B3Digest::from(blake3::hash(b"anything").as_bytes());
        assert!(svc.has(&digest).await.is_err(), "corrupt index must return io::Error fail-closed");
    }

    #[tokio::test]
    async fn gc_deleted_backing_file_returns_missing_and_refreshes_on_re_adoption() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("mantle-store");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        let old_pkg = store_root.join("0000000000000000000000000000000a-oldpkg");
        let old_bin = old_pkg.join("bin");
        fs::create_dir_all(&old_bin).expect("mkdir old bin");
        let payload = b"gc-resilient-store-backed-blob";
        let old_file = old_bin.join("tool");
        fs::write(&old_file, payload).expect("write old file");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());

        let reader_svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            true,
        );
        let writer_svc = StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            state_dir.clone(),
            store_root.clone(),
            false,
        );
        writer_svc
            .register_batch(&[(digest.clone(), StoreBackedBlobRecord {
                relative_path: "0000000000000000000000000000000a-oldpkg/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
            })])
            .expect("register old");

        // Warm reader's in-memory cache.
        assert!(reader_svc.has(&digest).await.expect("warm has"));
        assert_eq!(reader_svc.chunks(&digest).await.expect("warm chunks"), Some(Vec::new()));

        // Simulate nix-collect-garbage deleting the entire backing store path.
        fs::remove_dir_all(&old_pkg).expect("gc remove old_pkg");
        assert!(!reader_svc.has(&digest).await.expect("gc has must return false"));
        assert!(reader_svc.chunks(&digest).await.expect("gc chunks must return None").is_none());
        assert!(reader_svc.open_read(&digest).await.expect("gc open_read must return None").is_none());

        // Intermediate directory replaced with a regular file (ENOTDIR) -> cleanly returns false/None.
        fs::write(&old_pkg, b"not-a-dir").expect("replace dir with file");
        assert!(!reader_svc.has(&digest).await.expect("enotdir has must return false"));
        assert!(reader_svc.open_read(&digest).await.expect("enotdir open_read must return None").is_none());
        fs::remove_file(&old_pkg).expect("remove blocker file");

        // Intermediate directory replaced with a symlink (even pointing inside store_root) -> fail closed.
        let new_pkg = store_root.join("0000000000000000000000000000000b-newpkg");
        let new_bin = new_pkg.join("bin");
        fs::create_dir_all(&new_bin).expect("mkdir new bin");
        let new_file = new_bin.join("tool");
        fs::write(&new_file, payload).expect("write new file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&new_pkg, &old_pkg).expect("symlink intermediate dir");
            assert!(!reader_svc.has(&digest).await.expect("intermediate symlink must fail closed"));
            assert!(reader_svc.open_read(&digest).await.expect("intermediate symlink open_read").is_none());
            fs::remove_file(&old_pkg).expect("remove intermediate symlink");
        }

        // Another process re-adopts the same digest at the live store path; the already-open
        // reader detects the updated index on disk and serves the refreshed file.
        writer_svc
            .register_batch(&[(digest.clone(), StoreBackedBlobRecord {
                relative_path: "0000000000000000000000000000000b-newpkg/bin/tool".to_string(),
                size: u64::try_from(payload.len()).expect("len"),
            })])
            .expect("re-register live path");
        assert!(reader_svc.has(&digest).await.expect("refreshed has"));
        let mut reader = reader_svc.open_read(&digest).await.expect("refreshed open_read").expect("reader");
        let mut read_back = Vec::new();
        reader.read_to_end(&mut read_back).await.expect("read_to_end");
        assert_eq!(read_back, payload);
    }
}
