//! Recursive castore completeness checking against the active storage services.
//!
//! r[impl cache_substitution.castore_completeness]

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::SystemTime;

use futures::StreamExt as _;
use snix_castore::B3Digest;
use snix_castore::Node;
use snix_castore::blobservice::BlobService;
use snix_castore::directoryservice::DirectoryService;
use tokio::io::AsyncReadExt;

use crate::Error;
use crate::store_backed_blobs::FastStatCheck;
use crate::store_backed_blobs::ImmutableStatStamp;
use crate::store_backed_blobs::StoreBackedBlobService;
use crate::store_backed_blobs::VerifiedStampUpdate;

/// Maximum recursive node visits before aborting (safety bound).
///
/// This admits the fetcher's bounded 500,000 archive entries plus the castore
/// root node. Keeping one shared public limit prevents authenticated large
/// source trees from being fetched successfully and then rejected as missing.
pub const MAX_CASTORE_TREE_NODES: u32 = 500_001;
/// Maximum directory tree depth before aborting.
const MAX_DEPTH: u32 = 128;
/// Bounded concurrency for parallel file blob completeness verification.
const MAX_COMPLETENESS_CONCURRENCY: usize = 32;
const BLOB_COMPLETENESS_READ_BUFFER_BYTES: usize = 65_536;
const INITIAL_COMPLETENESS_WORKLIST_CAPACITY: usize = 128;

type PendingBackfillStamp = (usize, [u8; 32], String, u64, ImmutableStatStamp);

enum FileVerificationOutcome {
    Incomplete,
    Complete { backfill: Option<PendingBackfillStamp> },
}

/// Recursively check that a node's full castore tree is present.
///
/// Checks every child blob and directory under `node` root. Symlinks
/// are always complete because their targets are inline. This free function is
/// uncached: every call checks the active services so stale process-global
/// facts cannot admit missing data. Callers that may honestly repeat a check
/// within one store handle use `StoreHandle::castore_node_verified_complete`,
/// whose per-handle memo skips repeats; action-result admission keeps this
/// fresh check.
pub async fn recursive_castore_completeness(
    blob_service: &dyn BlobService,
    directory_service: &dyn DirectoryService,
    node: &Node,
) -> Result<bool, Error> {
    recursive_castore_completeness_with_fast_path(blob_service, directory_service, &[], node).await
}

/// Recursive castore completeness check with optional tamper-evident immutable
/// stat-stamp fast-path verification for strictly read-only store-backed blobs.
pub(crate) async fn recursive_castore_completeness_with_fast_path(
    blob_service: &dyn BlobService,
    directory_service: &dyn DirectoryService,
    store_backed_blobs: &[&StoreBackedBlobService],
    node: &Node,
) -> Result<bool, Error> {
    const {
        assert!(MAX_COMPLETENESS_CONCURRENCY > 0, "completeness concurrency bound must be positive");
    }
    let Some(pending_files) = collect_unique_tree_files(directory_service, node).await? else {
        return Ok(false);
    };
    if pending_files.is_empty() {
        return Ok(true);
    }

    let mut stream = futures::stream::iter(pending_files)
        .map(|(digest, size)| verify_single_file(blob_service, store_backed_blobs, digest, size))
        .buffer_unordered(MAX_COMPLETENESS_CONCURRENCY);

    let mut backfill_by_service: Vec<Vec<VerifiedStampUpdate>> = vec![Vec::new(); store_backed_blobs.len()];
    while let Some(result) = stream.next().await {
        match result? {
            FileVerificationOutcome::Incomplete => return Ok(false),
            FileVerificationOutcome::Complete { backfill } => {
                if let Some((svc_idx, digest_key, rel_path, size, stamp)) = backfill {
                    backfill_by_service[svc_idx].push((digest_key, rel_path, size, stamp));
                }
            }
        }
    }

    for (svc, stamps) in store_backed_blobs.iter().zip(backfill_by_service) {
        if !stamps.is_empty() {
            svc.record_verified_immutable_stamps(stamps).await;
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
struct DirMemo {
    logical_nodes: u64,
    max_depth: u32,
}

#[derive(Clone, Copy, Debug)]
enum DirVisitState {
    Visiting,
    Visited(DirMemo),
}

struct DirFrame {
    digest_key: [u8; 32],
    depth: u32,
    children: std::vec::IntoIter<Node>,
    logical_nodes: u64,
    max_child_depth: u32,
}

async fn load_bounded_directory_children(
    directory_service: &dyn DirectoryService,
    digest: &B3Digest,
    max_logical_nodes: u64,
) -> Result<Option<Vec<Node>>, Error> {
    let Some(dir) = directory_service
        .get(digest)
        .await
        .map_err(|e| Error::DirectoryService(format!("completeness check: {e}")))?
    else {
        return Ok(None);
    };
    let mut children = Vec::new();
    for (_, child_node) in dir.nodes() {
        let next_count = u64::try_from(children.len()).unwrap_or(u64::MAX).saturating_add(1);
        if next_count > max_logical_nodes {
            return Ok(None);
        }
        children.push(child_node.clone());
    }
    Ok(Some(children))
}

async fn collect_unique_tree_files(
    directory_service: &dyn DirectoryService,
    node: &Node,
) -> Result<Option<Vec<(B3Digest, u64)>>, Error> {
    let max_logical_nodes = u64::from(MAX_CASTORE_TREE_NODES);
    let mut seen_file_sizes: HashMap<[u8; 32], u64> = HashMap::new();
    let mut pending_files: Vec<(B3Digest, u64)> = Vec::new();

    match node {
        Node::Symlink { .. } => return Ok(Some(pending_files)),
        Node::File { digest, size, .. } => {
            let _ = digest_to_array(digest)?;
            pending_files.push((*digest, *size));
            return Ok(Some(pending_files));
        }
        Node::Directory { .. } => {}
    }

    let Node::Directory {
        digest: root_digest, ..
    } = node
    else {
        unreachable!("handled non-directory root above");
    };
    let root_key = digest_to_array(root_digest)?;
    let Some(root_children) =
        load_bounded_directory_children(directory_service, root_digest, max_logical_nodes).await?
    else {
        return Ok(None);
    };

    let mut dir_states: HashMap<[u8; 32], DirVisitState> = HashMap::new();
    dir_states.insert(root_key, DirVisitState::Visiting);

    let mut frames: Vec<DirFrame> = Vec::with_capacity(INITIAL_COMPLETENESS_WORKLIST_CAPACITY);
    frames.push(DirFrame {
        digest_key: root_key,
        depth: 0,
        children: root_children.into_iter(),
        logical_nodes: 1,
        max_child_depth: 0,
    });
    let mut total_logical_nodes: u64 = 1;
    assert_eq!(frames.len(), 1);
    assert_eq!(total_logical_nodes, 1);

    while let Some(frame) = frames.last_mut() {
        let Some(child_node) = frame.children.next() else {
            let Some(finished) = frames.pop() else {
                break;
            };
            let memo = DirMemo {
                logical_nodes: finished.logical_nodes,
                max_depth: finished.max_child_depth,
            };
            if memo.logical_nodes > max_logical_nodes || finished.depth.saturating_add(memo.max_depth) > MAX_DEPTH {
                return Ok(None);
            }
            dir_states.insert(finished.digest_key, DirVisitState::Visited(memo));
            if let Some(parent) = frames.last_mut() {
                let edge_depth = 1u32.saturating_add(memo.max_depth);
                if parent.depth.saturating_add(edge_depth) > MAX_DEPTH {
                    return Ok(None);
                }
                parent.logical_nodes = parent.logical_nodes.saturating_add(memo.logical_nodes);
                if parent.logical_nodes > max_logical_nodes {
                    return Ok(None);
                }
                parent.max_child_depth = parent.max_child_depth.max(edge_depth);
            }
            continue;
        };

        let child_depth = frame.depth.saturating_add(1);
        if child_depth > MAX_DEPTH {
            return Ok(None);
        }

        match child_node {
            Node::Symlink { .. } => {
                total_logical_nodes = total_logical_nodes.saturating_add(1);
                frame.logical_nodes = frame.logical_nodes.saturating_add(1);
                if total_logical_nodes > max_logical_nodes || frame.logical_nodes > max_logical_nodes {
                    return Ok(None);
                }
                frame.max_child_depth = frame.max_child_depth.max(1);
            }
            Node::File { digest, size, .. } => {
                let digest_key = digest_to_array(&digest)?;
                match seen_file_sizes.entry(digest_key) {
                    Entry::Occupied(existing) => {
                        if *existing.get() != size {
                            return Ok(None);
                        }
                    }
                    Entry::Vacant(slot) => {
                        slot.insert(size);
                        pending_files.push((digest, size));
                    }
                }
                total_logical_nodes = total_logical_nodes.saturating_add(1);
                frame.logical_nodes = frame.logical_nodes.saturating_add(1);
                if total_logical_nodes > max_logical_nodes || frame.logical_nodes > max_logical_nodes {
                    return Ok(None);
                }
                frame.max_child_depth = frame.max_child_depth.max(1);
            }
            Node::Directory { digest, .. } => {
                let dir_key = digest_to_array(&digest)?;
                match dir_states.get(&dir_key).copied() {
                    Some(DirVisitState::Visiting) => {
                        // Cycle detected in directory graph -> fail closed immediately.
                        return Ok(None);
                    }
                    Some(DirVisitState::Visited(memo)) => {
                        if child_depth.saturating_add(memo.max_depth) > MAX_DEPTH {
                            return Ok(None);
                        }
                        total_logical_nodes = total_logical_nodes.saturating_add(memo.logical_nodes);
                        frame.logical_nodes = frame.logical_nodes.saturating_add(memo.logical_nodes);
                        if total_logical_nodes > max_logical_nodes || frame.logical_nodes > max_logical_nodes {
                            return Ok(None);
                        }
                        frame.max_child_depth = frame.max_child_depth.max(1u32.saturating_add(memo.max_depth));
                    }
                    None => {
                        total_logical_nodes = total_logical_nodes.saturating_add(1);
                        if total_logical_nodes > max_logical_nodes {
                            return Ok(None);
                        }
                        let Some(children) =
                            load_bounded_directory_children(directory_service, &digest, max_logical_nodes).await?
                        else {
                            return Ok(None);
                        };
                        dir_states.insert(dir_key, DirVisitState::Visiting);
                        frames.push(DirFrame {
                            digest_key: dir_key,
                            depth: child_depth,
                            children: children.into_iter(),
                            logical_nodes: 1,
                            max_child_depth: 0,
                        });
                    }
                }
            }
        }
    }

    Ok(Some(pending_files))
}

fn digest_to_array(digest: &B3Digest) -> Result<[u8; 32], Error> {
    digest
        .as_slice()
        .try_into()
        .map_err(|_| Error::BlobService("completeness check: invalid BLAKE3 digest length".to_string()))
}

async fn verify_single_file(
    blob_service: &dyn BlobService,
    store_backed_blobs: &[&StoreBackedBlobService],
    digest: B3Digest,
    declared_size: u64,
) -> Result<FileVerificationOutcome, Error> {
    let mut authoritative_layer: Option<(usize, &StoreBackedBlobService)> = None;
    for (svc_idx, svc) in store_backed_blobs.iter().enumerate() {
        match svc
            .verify_immutable_blob_stat_fast(&digest, declared_size)
            .await
            .map_err(|e| Error::BlobService(format!("completeness immutable stat check: {e}")))?
        {
            FastStatCheck::Hit => return Ok(FileVerificationOutcome::Complete { backfill: None }),
            FastStatCheck::MustFullVerify => {
                authoritative_layer = Some((svc_idx, *svc));
                break;
            }
            FastStatCheck::NotInLayer => continue,
        }
    }

    if let Some((svc_idx, layer_svc)) = authoritative_layer
        && let Some((is_valid, maybe_stamp)) = layer_svc
            .verify_store_backed_file_and_capture_stamp(&digest, declared_size, SystemTime::now())
            .await?
    {
        if !is_valid {
            return Ok(FileVerificationOutcome::Incomplete);
        }
        let backfill =
            maybe_stamp.map(|(digest_key, rel_path, size, stamp)| (svc_idx, digest_key, rel_path, size, stamp));
        return Ok(FileVerificationOutcome::Complete { backfill });
    }

    if !blob_has_declared_size(blob_service, &digest, declared_size).await? {
        return Ok(FileVerificationOutcome::Incomplete);
    }

    Ok(FileVerificationOutcome::Complete { backfill: None })
}

#[cfg(test)]
fn node_visit_is_within_limit(visited_node_count: u32) -> bool {
    visited_node_count < MAX_CASTORE_TREE_NODES
}

async fn blob_has_declared_size(
    blob_service: &dyn BlobService,
    digest: &B3Digest,
    declared_size: u64,
) -> Result<bool, Error> {
    assert_eq!(digest.as_slice().len(), B3Digest::LENGTH);
    let Some(chunks) = blob_service
        .chunks(digest)
        .await
        .map_err(|e| Error::BlobService(format!("completeness chunk check: {e}")))?
    else {
        return Ok(false);
    };

    if chunks.is_empty() {
        return blob_reader_has_declared_size(blob_service, digest, declared_size).await;
    }
    assert!(!chunks.is_empty());

    let mut total_size_bytes = 0u64;
    for chunk in chunks {
        total_size_bytes = total_size_bytes
            .checked_add(chunk.size)
            .ok_or_else(|| Error::BlobService("completeness chunk check: chunk size overflow".to_string()))?;
        let chunk_digest: B3Digest = chunk
            .digest
            .try_into()
            .map_err(|_| Error::BlobService("completeness chunk check: invalid chunk digest".to_string()))?;
        let is_chunk_present = blob_service
            .has(&chunk_digest)
            .await
            .map_err(|e| Error::BlobService(format!("completeness chunk check: {e}")))?;
        if !is_chunk_present {
            return Ok(false);
        }
        if !blob_reader_has_declared_size(blob_service, &chunk_digest, chunk.size).await? {
            return Ok(false);
        }
    }

    Ok(total_size_bytes == declared_size)
}

async fn blob_reader_has_declared_size(
    blob_service: &dyn BlobService,
    digest: &B3Digest,
    declared_size: u64,
) -> Result<bool, Error> {
    assert_eq!(digest.as_slice().len(), B3Digest::LENGTH);
    let Some(mut reader) = blob_service
        .open_read(digest)
        .await
        .map_err(|e| Error::BlobService(format!("completeness blob read: {e}")))?
    else {
        return Ok(false);
    };

    let mut buffer = vec![0u8; BLOB_COMPLETENESS_READ_BUFFER_BYTES];
    assert!(!buffer.is_empty());
    let mut total_size_bytes = 0u64;
    let mut hasher = blake3::Hasher::new();
    for _read_index in 0..=declared_size {
        let read_byte_count = reader
            .read(&mut buffer)
            .await
            .map_err(|e| Error::BlobService(format!("completeness blob read: {e}")))?;
        if read_byte_count == 0 {
            let observed_digest = B3Digest::from(hasher.finalize().as_bytes());
            return Ok(total_size_bytes == declared_size && observed_digest == *digest);
        }
        hasher.update(&buffer[..read_byte_count]);
        let read_byte_count = u64::try_from(read_byte_count)
            .map_err(|_| Error::BlobService("completeness blob read: read size overflow".to_string()))?;
        total_size_bytes = total_size_bytes
            .checked_add(read_byte_count)
            .ok_or_else(|| Error::BlobService("completeness blob read: blob size overflow".to_string()))?;
        if total_size_bytes > declared_size {
            return Ok(false);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    const DEPTH_OVERFLOW_MARGIN: u32 = 5;

    use async_trait::async_trait;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use snix_castore::SymlinkTarget;
    use snix_castore::blobservice::BlobService;
    use snix_castore::blobservice::BlobWriter;
    use snix_castore::blobservice::MemoryBlobService;
    use snix_castore::directoryservice::DirectoryPutter;
    use snix_castore::proto::stat_blob_response::ChunkMeta;

    use super::*;

    struct ChunkMetadataBlobService {
        root_digest: B3Digest,
        chunk_digest: B3Digest,
        chunk_size: u64,
        chunk_bytes: Vec<u8>,
    }

    #[async_trait]
    impl BlobService for ChunkMetadataBlobService {
        async fn has(&self, digest: &B3Digest) -> std::io::Result<bool> {
            Ok(*digest == self.root_digest || *digest == self.chunk_digest)
        }

        async fn open_read(
            &self,
            digest: &B3Digest,
        ) -> std::io::Result<Option<Box<dyn snix_castore::blobservice::BlobReader>>> {
            if *digest != self.chunk_digest {
                return Ok(None);
            }
            Ok(Some(Box::new(std::io::Cursor::new(self.chunk_bytes.clone()))))
        }

        async fn open_write(&self) -> Box<dyn BlobWriter> {
            unimplemented!("test service is read-only")
        }

        async fn chunks(&self, digest: &B3Digest) -> std::io::Result<Option<Vec<ChunkMeta>>> {
            if *digest != self.root_digest {
                return Ok(None);
            }
            Ok(Some(vec![ChunkMeta {
                digest: self.chunk_digest.as_slice().to_vec().into(),
                size: self.chunk_size,
            }]))
        }
    }

    /// An in-memory stub DirectoryService backed by a Mutex<HashMap>.
    struct StubDirectoryService {
        dirs: Mutex<HashMap<B3Digest, Directory>>,
    }

    impl StubDirectoryService {
        fn new() -> Self {
            Self {
                dirs: Mutex::new(HashMap::new()),
            }
        }
    }

    #[async_trait]
    impl DirectoryService for StubDirectoryService {
        async fn get(&self, digest: &B3Digest) -> Result<Option<Directory>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.dirs.lock().unwrap().get(digest).cloned())
        }

        async fn put(&self, directory: Directory) -> Result<B3Digest, Box<dyn std::error::Error + Send + Sync>> {
            let digest = directory.digest();
            self.dirs.lock().unwrap().insert(digest, directory);
            Ok(digest)
        }

        fn get_recursive(
            &self,
            _root_directory_digest: &B3Digest,
        ) -> futures::stream::BoxStream<'_, Result<Directory, Box<dyn std::error::Error + Send + Sync>>> {
            unimplemented!("not used in tests")
        }

        fn put_multiple_start(&self) -> Box<dyn DirectoryPutter + '_> {
            unimplemented!("not used in tests")
        }
    }

    #[tokio::test]
    async fn blob_node_requires_blob_presence() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();
        let data = b"hello";
        let mut writer = blob.open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, data).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let node = Node::File {
            digest: blob_digest,
            size: 5,
            executable: false,
        };
        assert!(recursive_castore_completeness(&blob, &dir, &node).await.unwrap());

        // Missing blob
        let missing = B3Digest::from(blake3::hash(b"missing-blob").as_bytes());
        let missing_node = Node::File {
            digest: missing,
            size: 0,
            executable: false,
        };
        assert!(!recursive_castore_completeness(&blob, &dir, &missing_node).await.unwrap());
    }

    #[tokio::test]
    async fn blob_node_rejects_declared_size_mismatch() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();
        let data = b"hello";
        let mut writer = blob.open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, data).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let actual_size = u64::try_from(data.len()).expect("test data length fits u64");
        let declared_size = actual_size.saturating_add(1);
        let node = Node::File {
            digest: blob_digest,
            size: declared_size,
            executable: false,
        };

        assert!(!recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
    }

    #[tokio::test]
    async fn chunked_blob_metadata_must_match_declared_size() {
        let root_digest = B3Digest::from(blake3::hash(b"root").as_bytes());
        let chunk_digest = B3Digest::from(blake3::hash(b"chunk").as_bytes());
        let chunk_bytes = b"chunk";
        let chunk_size = u64::try_from(chunk_bytes.len()).expect("test chunk size fits u64");
        let complete_blob = ChunkMetadataBlobService {
            root_digest,
            chunk_digest,
            chunk_size,
            chunk_bytes: chunk_bytes.to_vec(),
        };
        let short_blob = ChunkMetadataBlobService {
            root_digest,
            chunk_digest,
            chunk_size,
            chunk_bytes: b"chun".to_vec(),
        };
        let wrong_digest_blob = ChunkMetadataBlobService {
            root_digest,
            chunk_digest,
            chunk_size,
            chunk_bytes: b"wrong".to_vec(),
        };
        let dir = StubDirectoryService::new();
        let matching = Node::File {
            digest: root_digest,
            size: chunk_size,
            executable: false,
        };
        let mismatched = Node::File {
            digest: root_digest,
            size: chunk_size.saturating_add(1),
            executable: false,
        };

        assert!(recursive_castore_completeness(&complete_blob, &dir, &matching).await.unwrap());
        assert!(!recursive_castore_completeness(&complete_blob, &dir, &mismatched).await.unwrap());
        assert!(!recursive_castore_completeness(&short_blob, &dir, &matching).await.unwrap());
        assert!(!recursive_castore_completeness(&wrong_digest_blob, &dir, &matching).await.unwrap());
    }

    #[test]
    fn node_visit_limit_accepts_last_supported_node_and_rejects_overflow() {
        let last_supported_node = MAX_CASTORE_TREE_NODES.saturating_sub(1);
        assert!(node_visit_is_within_limit(last_supported_node));
        assert!(!node_visit_is_within_limit(MAX_CASTORE_TREE_NODES));
    }

    #[tokio::test]
    async fn symlink_is_always_complete() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();
        let node = Node::Symlink {
            target: SymlinkTarget::try_from("/bin/sh").unwrap(),
        };
        assert!(recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
    }

    #[tokio::test]
    async fn empty_directory_requires_existence() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();
        // Use a non-empty directory with a unique child to avoid digest
        // collision with parallel tests that also create empty directories.
        let mut unique_dir = Directory::new();
        let name = PathComponent::try_from("unique-marker").unwrap();
        unique_dir
            .add(name, Node::Symlink {
                target: SymlinkTarget::try_from("placeholder").unwrap(),
            })
            .unwrap();
        let digest = unique_dir.digest();
        let node = Node::Directory {
            digest,
            size: unique_dir.size(),
        };

        // Not inserted yet
        assert!(!recursive_castore_completeness(&blob, &dir, &node).await.unwrap());

        // Insert and recheck
        dir.put(unique_dir).await.unwrap();
        assert!(recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
    }

    #[tokio::test]
    async fn directory_with_missing_blob_child_is_incomplete() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        let missing = B3Digest::from(blake3::hash(b"missing-child").as_bytes());
        let file_node = Node::File {
            digest: missing,
            size: 0,
            executable: false,
        };

        let name = PathComponent::try_from("missing.txt").unwrap();
        let mut child = Directory::new();
        child.add(name, file_node).unwrap();
        let child_digest = child.digest();
        dir.put(child).await.unwrap();

        let child_name = PathComponent::try_from("subdir").unwrap();
        let mut parent = Directory::new();
        parent
            .add(child_name, Node::Directory {
                digest: child_digest,
                size: 1,
            })
            .unwrap();
        let parent_digest = parent.digest();
        dir.put(parent).await.unwrap();

        let node = Node::Directory {
            digest: parent_digest,
            size: 2,
        };
        assert!(!recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
        assert_ne!(parent_digest, child_digest);
    }

    #[tokio::test]
    async fn completeness_rechecks_and_rejects_removed_directory() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();
        let empty = Directory::new();
        let digest = empty.digest();
        dir.put(empty).await.unwrap();

        let node = Node::Directory { digest, size: 0 };
        assert!(recursive_castore_completeness(&blob, &dir, &node).await.unwrap());

        dir.dirs.lock().unwrap().clear();
        assert!(!recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
    }

    #[tokio::test]
    async fn bounded_depth_rejects_extremely_deep_trees() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        let mut current = Directory::new();
        let mut current_digest = current.digest();
        dir.put(current.clone()).await.unwrap();

        let name = PathComponent::try_from("sub").unwrap();
        for _ in 0..MAX_DEPTH + DEPTH_OVERFLOW_MARGIN {
            let mut parent = Directory::new();
            parent
                .add(name.clone(), Node::Directory {
                    digest: current_digest,
                    size: current.size(),
                })
                .unwrap();
            current_digest = parent.digest();
            dir.put(parent).await.unwrap();
            current = Directory::new();
        }

        let node = Node::Directory {
            digest: current_digest,
            size: 0,
        };
        assert!(!recursive_castore_completeness(&blob, &dir, &node).await.unwrap());
    }

    struct CountingServices {
        inner_blob: MemoryBlobService,
        dirs: Mutex<HashMap<B3Digest, Directory>>,
        blob_open_reads: std::sync::atomic::AtomicUsize,
        dir_gets: std::sync::atomic::AtomicUsize,
    }

    impl CountingServices {
        fn new() -> Self {
            Self {
                inner_blob: MemoryBlobService::default(),
                dirs: Mutex::new(HashMap::new()),
                blob_open_reads: std::sync::atomic::AtomicUsize::new(0),
                dir_gets: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl BlobService for CountingServices {
        async fn has(&self, digest: &B3Digest) -> std::io::Result<bool> {
            self.inner_blob.has(digest).await
        }

        async fn open_read(
            &self,
            digest: &B3Digest,
        ) -> std::io::Result<Option<Box<dyn snix_castore::blobservice::BlobReader>>> {
            self.blob_open_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner_blob.open_read(digest).await
        }

        async fn open_write(&self) -> Box<dyn BlobWriter> {
            self.inner_blob.open_write().await
        }

        async fn chunks(&self, digest: &B3Digest) -> std::io::Result<Option<Vec<ChunkMeta>>> {
            self.inner_blob.chunks(digest).await
        }
    }

    #[async_trait]
    impl DirectoryService for CountingServices {
        async fn get(&self, digest: &B3Digest) -> Result<Option<Directory>, Box<dyn std::error::Error + Send + Sync>> {
            self.dir_gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.dirs.lock().unwrap().get(digest).cloned())
        }

        async fn put(&self, directory: Directory) -> Result<B3Digest, Box<dyn std::error::Error + Send + Sync>> {
            let digest = directory.digest();
            self.dirs.lock().unwrap().insert(digest, directory);
            Ok(digest)
        }

        fn get_recursive(
            &self,
            _root_directory_digest: &B3Digest,
        ) -> futures::stream::BoxStream<'_, Result<Directory, Box<dyn std::error::Error + Send + Sync>>> {
            unimplemented!("not used in tests")
        }

        fn put_multiple_start(&self) -> Box<dyn DirectoryPutter + '_> {
            unimplemented!("not used in tests")
        }
    }

    #[tokio::test]
    async fn deduplicates_shared_directories_and_blobs_and_rejects_size_conflict() {
        let svc = CountingServices::new();
        let data = b"shared-blob-payload";
        let mut writer = svc.open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, data).await.unwrap();
        let blob_digest = writer.close().await.unwrap();
        let size = u64::try_from(data.len()).unwrap();

        let mut shared_sub = Directory::new();
        for idx in 0..4u32 {
            shared_sub
                .add(PathComponent::try_from(format!("copy-{idx}").as_str()).unwrap(), Node::File {
                    digest: blob_digest,
                    size,
                    executable: false,
                })
                .unwrap();
        }
        let shared_sub_digest = svc.put(shared_sub.clone()).await.unwrap();

        let mut root = Directory::new();
        for idx in 0..5u32 {
            root.add(PathComponent::try_from(format!("dir-{idx}").as_str()).unwrap(), Node::Directory {
                digest: shared_sub_digest,
                size: shared_sub.size(),
            })
            .unwrap();
        }
        let root_digest = svc.put(root.clone()).await.unwrap();
        let root_node = Node::Directory {
            digest: root_digest,
            size: root.size(),
        };

        assert!(recursive_castore_completeness(&svc, &svc, &root_node).await.unwrap());
        assert_eq!(
            svc.dir_gets.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "root + shared subdirectory must each be fetched exactly once"
        );
        assert_eq!(
            svc.blob_open_reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "shared blob across 20 file entries must be read and hashed exactly once"
        );

        // Same digest with conflicting declared size must fail closed.
        let mut conflicting = Directory::new();
        conflicting
            .add(PathComponent::try_from("valid").unwrap(), Node::File {
                digest: blob_digest,
                size,
                executable: false,
            })
            .unwrap();
        conflicting
            .add(PathComponent::try_from("forged-size").unwrap(), Node::File {
                digest: blob_digest,
                size: size.saturating_add(1),
                executable: false,
            })
            .unwrap();
        let conflict_digest = svc.put(conflicting.clone()).await.unwrap();
        assert!(
            !recursive_castore_completeness(&svc, &svc, &Node::Directory {
                digest: conflict_digest,
                size: conflicting.size(),
            })
            .await
            .unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_bounded_verification_handles_many_files_and_fails_fast() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        let mut root = Directory::new();
        for idx in 0..80u32 {
            let body = format!("parallel-file-payload-{idx:04}").into_bytes();
            let mut writer = blob.open_write().await;
            tokio::io::AsyncWriteExt::write_all(&mut writer, &body).await.unwrap();
            let digest = writer.close().await.unwrap();
            root.add(PathComponent::try_from(format!("f-{idx:04}").as_str()).unwrap(), Node::File {
                digest,
                size: u64::try_from(body.len()).unwrap(),
                executable: false,
            })
            .unwrap();
        }
        let ok_digest = dir.put(root.clone()).await.unwrap();
        assert!(
            recursive_castore_completeness(&blob, &dir, &Node::Directory {
                digest: ok_digest,
                size: root.size(),
            })
            .await
            .unwrap()
        );

        // Add one missing file among 80 valid files -> must fail closed.
        let mut with_missing = root;
        with_missing
            .add(PathComponent::try_from("z-missing").unwrap(), Node::File {
                digest: B3Digest::from(blake3::hash(b"missing-in-parallel-batch").as_bytes()),
                size: 10,
                executable: false,
            })
            .unwrap();
        let bad_digest = dir.put(with_missing.clone()).await.unwrap();
        assert!(
            !recursive_castore_completeness(&blob, &dir, &Node::Directory {
                digest: bad_digest,
                size: with_missing.size(),
            })
            .await
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fast_path_skips_rehash_for_immutable_blob_and_fails_closed_on_tamper() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::Arc;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("store");
        std::fs::create_dir_all(&state_dir).unwrap();
        let pkg = store_root.join("000000000000000000000000000000fp-pkg");
        std::fs::create_dir_all(&pkg).unwrap();

        let payload = b"immutable-16byte";
        let file_path = pkg.join("bin");
        std::fs::write(&file_path, payload).unwrap();
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let fd = std::fs::File::open(&file_path).unwrap();
        let meta = fd.metadata().unwrap();
        let verified_stamp =
            ImmutableStatStamp::from_verified_fd_pair(&meta, &meta, SystemTime::now() + Duration::from_secs(2))
                .expect("aged readonly fd pair must produce verified stamp");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());
        let size = u64::try_from(payload.len()).unwrap();

        let inner = Arc::new(CountingServices::new());
        let store_backed = StoreBackedBlobService::new(inner.clone(), state_dir, store_root, false);
        store_backed
            .register_batch(&[(digest, crate::store_backed_blobs::StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000fp-pkg/bin".to_string(),
                size,
                immutable_stat_stamp: Some(verified_stamp),
            })])
            .unwrap();

        let dir = StubDirectoryService::new();
        let node = Node::File {
            digest,
            size,
            executable: false,
        };
        assert!(
            recursive_castore_completeness_with_fast_path(&store_backed, &dir, &[&store_backed], &node)
                .await
                .unwrap()
        );
        assert_eq!(inner.blob_open_reads.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Tamper via chmod +w, same-length overwrite, chmod 0444 -> ctime changes -> falls back & fails
        // closed.
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&file_path, b"TAMPERED!-16BYTE").unwrap();
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o444)).unwrap();

        assert!(
            !recursive_castore_completeness_with_fast_path(&store_backed, &dir, &[&store_backed], &node)
                .await
                .unwrap()
        );

        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[tokio::test]
    async fn diamond_dag_bomb_exceeding_max_logical_nodes_fails_closed() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        let leaf_data = b"diamond-leaf";
        let mut writer = blob.open_write().await;
        tokio::io::AsyncWriteExt::write_all(&mut writer, leaf_data).await.unwrap();
        let leaf_digest = writer.close().await.unwrap();

        let mut leaf_dir = Directory::new();
        leaf_dir
            .add(PathComponent::try_from("leaf").unwrap(), Node::File {
                digest: leaf_digest,
                size: u64::try_from(leaf_data.len()).unwrap(),
                executable: false,
            })
            .unwrap();
        let mut current_digest = dir.put(leaf_dir.clone()).await.unwrap();
        let mut current_size = leaf_dir.size();

        // 22-level binary diamond DAG: 22 unique parent directories, >= 2^22 (> 500,001) logical nodes.
        let left_name = PathComponent::try_from("l").unwrap();
        let right_name = PathComponent::try_from("r").unwrap();
        for _ in 0..22_u32 {
            let mut parent = Directory::new();
            parent
                .add(left_name.clone(), Node::Directory {
                    digest: current_digest,
                    size: current_size,
                })
                .unwrap();
            parent
                .add(right_name.clone(), Node::Directory {
                    digest: current_digest,
                    size: current_size,
                })
                .unwrap();
            current_size = parent.size();
            current_digest = dir.put(parent).await.unwrap();
        }

        let root_node = Node::Directory {
            digest: current_digest,
            size: current_size,
        };
        assert!(
            !recursive_castore_completeness(&blob, &dir, &root_node).await.unwrap(),
            "22-level diamond DAG bomb (> MAX_CASTORE_TREE_NODES logical nodes) must fail closed"
        );
    }

    #[tokio::test]
    async fn cyclic_directory_graph_fails_closed() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        // Direct self-cycle: A -> A
        let self_digest = B3Digest::from(blake3::hash(b"self-cycle-dir").as_bytes());
        let mut self_dir = Directory::new();
        self_dir
            .add(PathComponent::try_from("loop").unwrap(), Node::Directory {
                digest: self_digest,
                size: 1,
            })
            .unwrap();
        dir.dirs.lock().unwrap().insert(self_digest, self_dir);
        assert!(
            !recursive_castore_completeness(&blob, &dir, &Node::Directory {
                digest: self_digest,
                size: 1,
            })
            .await
            .unwrap(),
            "direct self-loop directory cycle must fail closed"
        );

        // Two-node cycle: A -> B -> A
        let digest_a = B3Digest::from(blake3::hash(b"cycle-dir-a").as_bytes());
        let digest_b = B3Digest::from(blake3::hash(b"cycle-dir-b").as_bytes());
        let mut dir_a = Directory::new();
        dir_a
            .add(PathComponent::try_from("to-b").unwrap(), Node::Directory {
                digest: digest_b,
                size: 1,
            })
            .unwrap();
        let mut dir_b = Directory::new();
        dir_b
            .add(PathComponent::try_from("to-a").unwrap(), Node::Directory {
                digest: digest_a,
                size: 1,
            })
            .unwrap();
        {
            let mut map = dir.dirs.lock().unwrap();
            map.insert(digest_a, dir_a);
            map.insert(digest_b, dir_b);
        }
        assert!(
            !recursive_castore_completeness(&blob, &dir, &Node::Directory {
                digest: digest_a,
                size: 1,
            })
            .await
            .unwrap(),
            "two-node directory cycle must fail closed"
        );
    }

    #[tokio::test]
    async fn shared_subdirectory_exceeding_max_depth_on_deeper_branch_fails_closed() {
        let blob = MemoryBlobService::default();
        let dir = StubDirectoryService::new();

        // Shared subtree of depth 2: shared -> child -> symlink
        let mut leaf = Directory::new();
        leaf.add(PathComponent::try_from("sym").unwrap(), Node::Symlink {
            target: SymlinkTarget::try_from("target").unwrap(),
        })
        .unwrap();
        let leaf_size = leaf.size();
        let leaf_digest = dir.put(leaf).await.unwrap();

        let mut shared = Directory::new();
        shared
            .add(PathComponent::try_from("leaf").unwrap(), Node::Directory {
                digest: leaf_digest,
                size: leaf_size,
            })
            .unwrap();
        let shared_size = shared.size();
        let shared_digest = dir.put(shared).await.unwrap();

        // Deep chain of length MAX_DEPTH - 1 pointing to `shared` (so `sym` sits at depth MAX_DEPTH + 2).
        let mut deep_digest = shared_digest;
        let mut deep_size = shared_size;
        let step_name = PathComponent::try_from("step").unwrap();
        for _ in 0..MAX_DEPTH.saturating_sub(1) {
            let mut parent = Directory::new();
            parent
                .add(step_name.clone(), Node::Directory {
                    digest: deep_digest,
                    size: deep_size,
                })
                .unwrap();
            deep_size = parent.size();
            deep_digest = dir.put(parent).await.unwrap();
        }

        // Root visits `shared` FIRST at shallow depth 1 (memoizing max_depth=2), then visits `deep`!
        let mut root = Directory::new();
        root.add(PathComponent::try_from("a-shallow").unwrap(), Node::Directory {
            digest: shared_digest,
            size: shared_size,
        })
        .unwrap();
        root.add(PathComponent::try_from("z-deep").unwrap(), Node::Directory {
            digest: deep_digest,
            size: deep_size,
        })
        .unwrap();
        let root_size = root.size();
        let root_digest = dir.put(root).await.unwrap();

        assert!(
            !recursive_castore_completeness(&blob, &dir, &Node::Directory {
                digest: root_digest,
                size: root_size,
            })
            .await
            .unwrap(),
            "memoized shared subtree pushed past MAX_DEPTH on a deeper branch must fail closed"
        );
    }

    struct CorruptInnerBlobService {
        digest: B3Digest,
        corrupt_bytes: Vec<u8>,
    }

    #[async_trait]
    impl BlobService for CorruptInnerBlobService {
        async fn has(&self, digest: &B3Digest) -> std::io::Result<bool> {
            Ok(*digest == self.digest)
        }

        async fn open_read(
            &self,
            digest: &B3Digest,
        ) -> std::io::Result<Option<Box<dyn snix_castore::blobservice::BlobReader>>> {
            if *digest != self.digest {
                return Ok(None);
            }
            Ok(Some(Box::new(std::io::Cursor::new(self.corrupt_bytes.clone()))))
        }

        async fn open_write(&self) -> Box<dyn BlobWriter> {
            unimplemented!("test service is read-only")
        }

        async fn chunks(&self, digest: &B3Digest) -> std::io::Result<Option<Vec<ChunkMeta>>> {
            if *digest == self.digest {
                return Ok(Some(Vec::new()));
            }
            Ok(None)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inner_corrupt_blob_shadows_stamped_store_backed_file_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::Arc;
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        let store_root = temp.path().join("store");
        std::fs::create_dir_all(&state_dir).unwrap();
        let pkg = store_root.join("000000000000000000000000000000sh-pkg");
        std::fs::create_dir_all(&pkg).unwrap();

        let payload = b"good-16-byte-val";
        let file_path = pkg.join("data");
        std::fs::write(&file_path, payload).unwrap();
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let fd = std::fs::File::open(&file_path).unwrap();
        let meta = fd.metadata().unwrap();
        let verified_stamp =
            ImmutableStatStamp::from_verified_fd_pair(&meta, &meta, SystemTime::now() + Duration::from_secs(2))
                .expect("aged readonly stamp");
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());
        let size = u64::try_from(payload.len()).unwrap();

        let corrupt_inner = Arc::new(CorruptInnerBlobService {
            digest,
            corrupt_bytes: b"EVIL-16-BYTE-XXX".to_vec(),
        });
        let store_backed = StoreBackedBlobService::new(corrupt_inner, state_dir, store_root, false);
        store_backed
            .register_batch(&[(digest, crate::store_backed_blobs::StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000sh-pkg/data".to_string(),
                size,
                immutable_stat_stamp: Some(verified_stamp),
            })])
            .unwrap();

        let dir = StubDirectoryService::new();
        let node = Node::File {
            digest,
            size,
            executable: false,
        };
        assert!(
            !recursive_castore_completeness_with_fast_path(&store_backed, &dir, &[&store_backed], &node)
                .await
                .unwrap(),
            "corrupt blob in inner <state_dir>/blobs shadowing a stamped store-backed file MUST fail closed"
        );

        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn overlay_tamper_shadowing_intact_base_fails_closed() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::Arc;
        use std::time::Duration;

        use snix_castore::blobservice::CombinedBlobService;

        let temp = tempfile::tempdir().unwrap();
        let base_state = temp.path().join("base-state");
        let overlay_state = temp.path().join("overlay-state");
        let store_root = temp.path().join("store");
        std::fs::create_dir_all(&base_state).unwrap();
        std::fs::create_dir_all(&overlay_state).unwrap();
        let base_pkg = store_root.join("000000000000000000000000000000b1-base");
        let overlay_pkg = store_root.join("000000000000000000000000000000o1-overlay");
        std::fs::create_dir_all(&base_pkg).unwrap();
        std::fs::create_dir_all(&overlay_pkg).unwrap();

        let payload = b"shared-16-byte!!";
        let digest = B3Digest::from(blake3::hash(payload).as_bytes());
        let size = u64::try_from(payload.len()).unwrap();
        let aged_now = SystemTime::now() + Duration::from_secs(2);

        let base_file = base_pkg.join("f");
        std::fs::write(&base_file, payload).unwrap();
        std::fs::set_permissions(&base_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let base_meta = std::fs::File::open(&base_file).unwrap().metadata().unwrap();
        let base_stamp = ImmutableStatStamp::from_verified_fd_pair(&base_meta, &base_meta, aged_now).unwrap();

        let overlay_file = overlay_pkg.join("f");
        std::fs::write(&overlay_file, payload).unwrap();
        std::fs::set_permissions(&overlay_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let overlay_meta = std::fs::File::open(&overlay_file).unwrap().metadata().unwrap();
        let overlay_stamp = ImmutableStatStamp::from_verified_fd_pair(&overlay_meta, &overlay_meta, aged_now).unwrap();

        let base_svc = Arc::new(StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            base_state,
            store_root.clone(),
            false,
        ));
        base_svc
            .register_batch(&[(digest, crate::store_backed_blobs::StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000b1-base/f".to_string(),
                size,
                immutable_stat_stamp: Some(base_stamp),
            })])
            .unwrap();

        let overlay_svc = Arc::new(StoreBackedBlobService::new(
            Arc::new(MemoryBlobService::default()),
            overlay_state,
            store_root,
            false,
        ));
        overlay_svc
            .register_batch(&[(digest, crate::store_backed_blobs::StoreBackedBlobRecord {
                relative_path: "000000000000000000000000000000o1-overlay/f".to_string(),
                size,
                immutable_stat_stamp: Some(overlay_stamp),
            })])
            .unwrap();

        let combined = CombinedBlobService::new_no_backfill(
            "overlay-test".to_string(),
            overlay_svc.clone() as Arc<dyn BlobService>,
            base_svc.clone() as Arc<dyn BlobService>,
        );
        let dir = StubDirectoryService::new();
        let node = Node::File {
            digest,
            size,
            executable: false,
        };

        assert!(
            recursive_castore_completeness_with_fast_path(&combined, &dir, &[&overlay_svc, &base_svc], &node)
                .await
                .unwrap()
        );

        // Tamper ONLY the overlay file while keeping the base file intact.
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::set_permissions(&overlay_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&overlay_file, b"TAMPERED-OVERLAY").unwrap();
        std::fs::set_permissions(&overlay_file, std::fs::Permissions::from_mode(0o444)).unwrap();

        // Must NOT fall through to base's fast-path hit! Must fail closed!
        assert!(
            !recursive_castore_completeness_with_fast_path(&combined, &dir, &[&overlay_svc, &base_svc], &node)
                .await
                .unwrap(),
            "tampered overlay file shadowing intact base file MUST return false"
        );
        assert!(
            overlay_svc.open_read(&digest).await.unwrap().is_none(),
            "overlay open_read MUST refuse serving tampered overlay bytes"
        );

        std::fs::set_permissions(&base_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&overlay_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}
