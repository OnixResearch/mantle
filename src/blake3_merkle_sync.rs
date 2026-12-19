#![forbid(unsafe_code)]

//! Zero-unsafe binary BLAKE3 Merkle-subtree diffing for `O(log N)` fleet delta synchronization.
//!
//! Splits blobs into aligned 16 KiB chunks ([`SYNC_CHUNK_BYTES`]), builds a domain-separated
//! binary BLAKE3 Merkle tree via streaming file I/O (zero full-file RAM buffer), locates dirty
//! chunks top-down in `O(log N)` probe rounds, verifies every transferred chunk and clean basis
//! chunk against its expected leaf hash, verifies the full-file standard BLAKE3 digest, and
//! publishes the synchronized output via atomic sibling rename.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Aligned chunk group size for BLAKE3 Merkle-subtree delta sync (16 KiB).
pub const SYNC_CHUNK_BYTES: usize = 16 * 1024;

/// Domain separation context for Merkle leaf chunk hashes.
const LEAF_DOMAIN: &str = "mantle.v1.merkle-sync.leaf";

/// Domain separation context for Merkle internal node hashes.
const NODE_DOMAIN: &str = "mantle.v1.merkle-sync.node";

/// Arity tag for an empty Merkle tree root.
const NODE_ARITY_EMPTY: u8 = 0;

/// Arity tag for an odd-child Merkle internal node.
const NODE_ARITY_SINGLE: u8 = 1;

/// Arity tag for a two-child Merkle internal node.
const NODE_ARITY_PAIR: u8 = 2;

/// Binary BLAKE3 Merkle tree index over aligned [`SYNC_CHUNK_BYTES`] chunks.
///
/// `levels[0]` stores the leaf hashes (`leaf_hashes`), `levels[1]` stores their parents, and
/// `levels[levels.len() - 1]` contains the single root hash (`[root]`). An empty 0-byte blob has
/// empty `leaf_hashes` and `levels`, with `root` set to the domain-separated empty root digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleTreeIndex {
    /// Total length of the indexed blob in bytes.
    pub total_bytes: u64,
    /// Fixed chunk size in bytes (always [`SYNC_CHUNK_BYTES`] for constructors in this module).
    pub chunk_size: usize,
    /// Ordered leaf hashes, one per aligned chunk.
    pub leaf_hashes: Vec<[u8; 32]>,
    /// Bottom-up Merkle levels (`levels[0] == leaf_hashes`, top level has length 1 == `[root]`).
    pub levels: Vec<Vec<[u8; 32]>>,
    /// Merkle root digest over all `levels`.
    pub root: [u8; 32],
    /// Standard unkeyed BLAKE3 content digest of the full blob.
    pub content_blake3: [u8; 32],
}

/// Top-down subtree probe requesting node hashes at a single Merkle `level`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeProbe {
    /// Merkle tree level (`0` = leaves, `levels.len() - 1` = root).
    pub level: usize,
    /// Node indices requested at `level`.
    pub node_indices: Vec<usize>,
}

/// Response to a [`SubtreeProbe`] carrying `(node_index, hash)` pairs for existing nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeResponse {
    /// Merkle tree level answered.
    pub level: usize,
    /// Present `(node_index, hash)` entries at `level`.
    pub hashes: Vec<(usize, [u8; 32])>,
}

/// Result of top-down `O(log N)` Merkle-subtree diffing between local and remote trees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleDiffResult {
    /// Strictly ascending chunk indices in the remote target that differ from or are missing in local.
    pub dirty_chunk_indices: Vec<usize>,
    /// Count of chunks in the remote target that matched local and need no payload transfer.
    pub clean_chunks: usize,
    /// Number of probe/response rounds executed.
    pub rounds: usize,
    /// Exact serialized control-plane wire bytes exchanged across all probe/response rounds.
    pub control_wire_bytes: usize,
    /// Elapsed diff time in microseconds.
    pub diff_us: u64,
}

/// Self-authenticating chunk patch packet transferred for one dirty chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPatchPacket {
    /// Aligned chunk index within the target blob.
    pub chunk_index: usize,
    /// Expected domain-separated Merkle leaf hash for this chunk.
    pub expected_leaf_hash: [u8; 32],
    /// Raw chunk payload bytes (exact chunk length; may be `< SYNC_CHUNK_BYTES` only on the final chunk).
    pub payload: Vec<u8>,
}

/// End-to-end telemetry for [`sync_files_via_merkle_diff`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MerkleSyncStats {
    /// Final target file size in bytes.
    pub total_bytes: u64,
    /// Number of dirty chunks fetched from remote.
    pub dirty_chunks: usize,
    /// Number of clean chunks reused from basis.
    pub clean_chunks: usize,
    /// Serialized wire bytes for all transferred [`SyncPatchPacket`]s.
    pub payload_wire_bytes: u64,
    /// Serialized wire bytes for all [`SubtreeProbe`] / [`SubtreeResponse`] control rounds.
    pub control_wire_bytes: u64,
    /// Combined control + payload wire bytes (`control_wire_bytes + payload_wire_bytes`).
    pub total_wire_bytes: u64,
    /// Ratio of full target size to total wire bytes (`total_bytes / total_wire_bytes`).
    pub wire_reduction_ratio: f64,
    /// Number of top-down Merkle probe rounds.
    pub rounds: usize,
    /// Elapsed tree-diff time in microseconds.
    pub diff_us: u64,
    /// Elapsed verified patch application time in microseconds.
    pub apply_us: u64,
}

impl MerkleTreeIndex {
    /// Build a [`MerkleTreeIndex`] from an in-memory byte slice.
    pub fn from_bytes(data: &[u8]) -> Self {
        let mut content_hasher = blake3::Hasher::new();
        content_hasher.update(data);
        let content_blake3 = *content_hasher.finalize().as_bytes();

        let leaf_count = data.len().div_ceil(SYNC_CHUNK_BYTES);
        let mut leaf_hashes = Vec::with_capacity(leaf_count);
        for (chunk_index, chunk) in data.chunks(SYNC_CHUNK_BYTES).enumerate() {
            leaf_hashes.push(hash_leaf(chunk_index, chunk));
        }

        let (levels, root) = build_levels(&leaf_hashes);
        Self {
            total_bytes: data.len() as u64,
            chunk_size: SYNC_CHUNK_BYTES,
            leaf_hashes,
            levels,
            root,
            content_blake3,
        }
    }

    /// Build a [`MerkleTreeIndex`] by streaming `path` in [`SYNC_CHUNK_BYTES`] chunks.
    ///
    /// Never loads the full file into RAM: only a single 16 KiB read buffer is allocated.
    pub fn from_file(path: &Path) -> Result<Self, RunError> {
        let mut file = File::open(path).map_err(|err| {
            RunError::Internal(format!(
                "failed to open {} for Merkle indexing: {err}",
                path.display()
            ))
        })?;
        let initial_capacity = file
            .metadata()
            .ok()
            .and_then(|meta| usize::try_from(meta.len().div_ceil(SYNC_CHUNK_BYTES as u64)).ok())
            .unwrap_or(0);

        let mut content_hasher = blake3::Hasher::new();
        let mut leaf_hashes = Vec::with_capacity(initial_capacity);
        let mut buf = vec![0u8; SYNC_CHUNK_BYTES];
        let mut total_bytes = 0u64;

        loop {
            let bytes_read = read_chunk_exact_or_eof(&mut file, &mut buf).map_err(|err| {
                RunError::Internal(format!(
                    "failed to read {} during Merkle indexing: {err}",
                    path.display()
                ))
            })?;
            if bytes_read == 0 {
                break;
            }
            let chunk = &buf[..bytes_read];
            let chunk_index = leaf_hashes.len();
            leaf_hashes.push(hash_leaf(chunk_index, chunk));
            content_hasher.update(chunk);
            total_bytes = total_bytes
                .checked_add(bytes_read as u64)
                .ok_or_else(|| {
                    RunError::Internal(format!(
                        "file size overflow while indexing {}",
                        path.display()
                    ))
                })?;
        }

        let (levels, root) = build_levels(&leaf_hashes);
        let content_blake3 = *content_hasher.finalize().as_bytes();
        Ok(Self {
            total_bytes,
            chunk_size: SYNC_CHUNK_BYTES,
            leaf_hashes,
            levels,
            root,
            content_blake3,
        })
    }

    /// Return the node hash at `(level, node_index)` if it exists in this index.
    pub fn node_hash(&self, level: usize, node_index: usize) -> Option<[u8; 32]> {
        self.levels
            .get(level)
            .and_then(|level_nodes| level_nodes.get(node_index))
            .copied()
    }

    /// Answer a [`SubtreeProbe`] with all present `(node_index, hash)` pairs at `probe.level`.
    pub fn answer_probe(&self, probe: &SubtreeProbe) -> SubtreeResponse {
        let mut hashes = Vec::with_capacity(probe.node_indices.len());
        for &node_index in &probe.node_indices {
            if let Some(hash) = self.node_hash(probe.level, node_index) {
                hashes.push((node_index, hash));
            }
        }
        SubtreeResponse {
            level: probe.level,
            hashes,
        }
    }

    /// Verify internal consistency of `total_bytes`, `chunk_size`, `leaf_hashes`, `levels`, and `root`.
    pub fn verify_tree_integrity(&self) -> Result<(), RunError> {
        if self.chunk_size == 0 {
            return Err(RunError::Build(
                "merkle tree index chunk_size must be non-zero".to_string(),
            ));
        }
        let expected_leaves_u64 = self.total_bytes.div_ceil(self.chunk_size as u64);
        let expected_leaves = usize::try_from(expected_leaves_u64).map_err(|_| {
            RunError::Build(format!(
                "merkle tree index leaf count overflows usize: {expected_leaves_u64}"
            ))
        })?;
        if self.leaf_hashes.len() != expected_leaves {
            return Err(RunError::Build(format!(
                "merkle tree index leaf count mismatch: expected {expected_leaves} for {} bytes (chunk_size {}), got {}",
                self.total_bytes,
                self.chunk_size,
                self.leaf_hashes.len()
            )));
        }
        let (recomputed_levels, recomputed_root) = build_levels(&self.leaf_hashes);
        if self.root != recomputed_root {
            return Err(RunError::Build(format!(
                "merkle tree index root mismatch: declared {}, recomputed {}",
                hex_digest(&self.root),
                hex_digest(&recomputed_root)
            )));
        }
        if self.levels != recomputed_levels {
            return Err(RunError::Build(
                "merkle tree index internal levels do not match recomputed Merkle tree".to_string(),
            ));
        }
        Ok(())
    }
}

/// Perform top-down `O(log N)` Merkle-subtree CV comparison between `local` and `remote`.
///
/// Counts exact probe/response `rounds` and serialized `control_wire_bytes` exchanged while
/// identifying only the dirty remote leaf chunk indices. Handles identical files, scattered
/// mutations, and file growth or shrinkage.
pub fn diff_merkle_trees(local: &MerkleTreeIndex, remote: &MerkleTreeIndex) -> MerkleDiffResult {
    let started = Instant::now();
    let remote_leaves = remote.leaf_hashes.len();

    if remote_leaves == 0 {
        let probe = SubtreeProbe {
            level: 0,
            node_indices: Vec::new(),
        };
        let response = remote.answer_probe(&probe);
        let control_wire_bytes =
            encoded_probe_bytes(&probe).saturating_add(encoded_response_bytes(&response));
        return MerkleDiffResult {
            dirty_chunk_indices: Vec::new(),
            clean_chunks: 0,
            rounds: 1,
            control_wire_bytes,
            diff_us: elapsed_us(started),
        };
    }

    if local.chunk_size != remote.chunk_size {
        return MerkleDiffResult {
            dirty_chunk_indices: (0..remote_leaves).collect(),
            clean_chunks: 0,
            rounds: 1,
            control_wire_bytes: 0,
            diff_us: elapsed_us(started),
        };
    }

    let local_leaves = local.leaf_hashes.len();
    let Some(top_level) = remote.levels.len().checked_sub(1) else {
        return MerkleDiffResult {
            dirty_chunk_indices: (0..remote_leaves).collect(),
            clean_chunks: 0,
            rounds: 0,
            control_wire_bytes: 0,
            diff_us: elapsed_us(started),
        };
    };

    let mut active_nodes = vec![0usize];
    let mut dirty_chunk_indices = Vec::new();
    let mut rounds = 0usize;
    let mut control_wire_bytes = 0usize;

    for level in (0..=top_level).rev() {
        if active_nodes.is_empty() {
            break;
        }
        let probe = SubtreeProbe {
            level,
            node_indices: active_nodes,
        };
        let response = remote.answer_probe(&probe);
        rounds = rounds.saturating_add(1);
        control_wire_bytes = control_wire_bytes
            .saturating_add(encoded_probe_bytes(&probe))
            .saturating_add(encoded_response_bytes(&response));

        let mut next_active = Vec::new();
        for (node_index, remote_hash) in response.hashes {
            if local.node_hash(level, node_index) == Some(remote_hash) {
                continue;
            }
            if level == 0 {
                dirty_chunk_indices.push(node_index);
                continue;
            }
            let (start_leaf, end_leaf) = subtree_leaf_range(level, node_index, remote_leaves);
            if start_leaf >= local_leaves {
                dirty_chunk_indices.extend(start_leaf..end_leaf);
                continue;
            }
            let child_level = level - 1;
            let child_count = remote.levels.get(child_level).map_or(0, Vec::len);
            let left_child = node_index.saturating_mul(2);
            let right_child = left_child.saturating_add(1);
            if left_child < child_count {
                next_active.push(left_child);
            }
            if right_child < child_count {
                next_active.push(right_child);
            }
        }
        active_nodes = next_active;
    }

    dirty_chunk_indices.sort_unstable();
    dirty_chunk_indices.dedup();
    let clean_chunks = remote_leaves.saturating_sub(dirty_chunk_indices.len());

    MerkleDiffResult {
        dirty_chunk_indices,
        clean_chunks,
        rounds,
        control_wire_bytes,
        diff_us: elapsed_us(started),
    }
}

/// Extract verified [`SyncPatchPacket`]s for the specified `dirty_chunk_indices` from `remote_path`.
pub fn extract_patch_packets(
    remote_path: &Path,
    remote_index: &MerkleTreeIndex,
    dirty_chunk_indices: &[usize],
) -> Result<Vec<SyncPatchPacket>, RunError> {
    remote_index.verify_tree_integrity()?;
    if dirty_chunk_indices.is_empty() {
        return Ok(Vec::new());
    }

    let mut remote_file = File::open(remote_path).map_err(|err| {
        RunError::Internal(format!(
            "failed to open remote source {} for patch extraction: {err}",
            remote_path.display()
        ))
    })?;

    let mut packets = Vec::with_capacity(dirty_chunk_indices.len());
    for &chunk_index in dirty_chunk_indices {
        let expected_leaf_hash = remote_index
            .leaf_hashes
            .get(chunk_index)
            .copied()
            .ok_or_else(|| {
                RunError::Build(format!(
                    "dirty chunk index {chunk_index} out of bounds for remote tree ({} leaves)",
                    remote_index.leaf_hashes.len()
                ))
            })?;
        let chunk_len = expected_chunk_len(
            remote_index.total_bytes,
            remote_index.chunk_size,
            chunk_index,
        )?;
        let offset = chunk_offset_bytes(remote_index.chunk_size, chunk_index)?;
        remote_file.seek(SeekFrom::Start(offset)).map_err(|err| {
            RunError::Internal(format!(
                "failed to seek remote source {} to offset {offset}: {err}",
                remote_path.display()
            ))
        })?;
        let mut payload = vec![0u8; chunk_len];
        remote_file.read_exact(&mut payload).map_err(|err| {
            RunError::Build(format!(
                "failed to read dirty chunk {chunk_index} ({chunk_len} bytes) from {}: {err}",
                remote_path.display()
            ))
        })?;
        let actual_leaf_hash = hash_leaf(chunk_index, &payload);
        if actual_leaf_hash != expected_leaf_hash {
            return Err(RunError::Build(format!(
                "remote source chunk {chunk_index} changed during extraction: expected {}, got {}",
                hex_digest(&expected_leaf_hash),
                hex_digest(&actual_leaf_hash)
            )));
        }
        packets.push(SyncPatchPacket {
            chunk_index,
            expected_leaf_hash,
            payload,
        });
    }

    Ok(packets)
}

/// Apply verified [`SyncPatchPacket`]s onto `basis_path`, publishing the full verified output to `out_path`.
///
/// Fail-closed guarantees:
/// 1. Validates `target_index` tree integrity and verifies EVERY packet's chunk index, byte length,
///    declared `expected_leaf_hash`, and recomputed BLAKE3 leaf hash BEFORE opening or creating any file.
/// 2. Streams clean chunks from `basis_path` in 16 KiB buffers and verifies every clean chunk's leaf
///    hash against `target_index.leaf_hashes` before writing to a sibling temporary file.
/// 3. Verifies the final full-file standard BLAKE3 digest equals `target_index.content_blake3`
///    before atomically renaming the temporary file to `out_path`.
///
/// Any verification or tampering error returns [`RunError::Build`] without touching `out_path`.
pub fn apply_verified_patch_packets(
    basis_path: &Path,
    target_index: &MerkleTreeIndex,
    packets: &[SyncPatchPacket],
    out_path: &Path,
) -> Result<(), RunError> {
    target_index.verify_tree_integrity()?;
    let packet_map = validate_and_index_packets(target_index, packets)?;

    let total_chunks = target_index.leaf_hashes.len();
    let needs_basis = packet_map.len() < total_chunks;
    let mut basis_file = if needs_basis {
        Some(File::open(basis_path).map_err(|err| {
            RunError::Internal(format!(
                "failed to open basis {} for verified patch apply: {err}",
                basis_path.display()
            ))
        })?)
    } else {
        None
    };

    let parent_dir = out_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp_file = tempfile::Builder::new()
        .prefix(".merkle-sync-")
        .tempfile_in(parent_dir)
        .map_err(|err| {
            RunError::Internal(format!(
                "failed to create sibling temp file in {}: {err}",
                parent_dir.display()
            ))
        })?;

    let mut content_hasher = blake3::Hasher::new();
    let mut written_bytes = 0u64;
    let mut basis_cursor = 0u64;
    let mut basis_buf = vec![0u8; target_index.chunk_size];

    {
        let mut writer = BufWriter::with_capacity(SYNC_CHUNK_BYTES, temp_file.as_file_mut());
        for (chunk_index, &expected_leaf) in target_index.leaf_hashes.iter().enumerate() {
            let chunk_len = expected_chunk_len(
                target_index.total_bytes,
                target_index.chunk_size,
                chunk_index,
            )?;
            if let Some(packet) = packet_map.get(&chunk_index) {
                writer.write_all(&packet.payload).map_err(|err| {
                    RunError::Internal(format!(
                        "failed to write verified patch chunk {chunk_index}: {err}"
                    ))
                })?;
                content_hasher.update(&packet.payload);
                written_bytes = written_bytes.saturating_add(packet.payload.len() as u64);
                continue;
            }

            let Some(file) = basis_file.as_mut() else {
                return Err(RunError::Build(format!(
                    "missing basis file handle for clean chunk {chunk_index}"
                )));
            };
            let offset = chunk_offset_bytes(target_index.chunk_size, chunk_index)?;
            if basis_cursor != offset {
                file.seek(SeekFrom::Start(offset)).map_err(|err| {
                    RunError::Build(format!(
                        "failed to seek basis {} to clean chunk {chunk_index} (offset {offset}): {err}",
                        basis_path.display()
                    ))
                })?;
                basis_cursor = offset;
            }
            let slice = &mut basis_buf[..chunk_len];
            file.read_exact(slice).map_err(|err| {
                RunError::Build(format!(
                    "basis {} missing clean chunk {chunk_index} ({chunk_len} bytes): {err}",
                    basis_path.display()
                ))
            })?;
            basis_cursor = basis_cursor.saturating_add(chunk_len as u64);

            let actual_leaf = hash_leaf(chunk_index, slice);
            if actual_leaf != expected_leaf {
                return Err(RunError::Build(format!(
                    "basis clean chunk {chunk_index} hash mismatch: expected {}, got {}",
                    hex_digest(&expected_leaf),
                    hex_digest(&actual_leaf)
                )));
            }
            writer.write_all(slice).map_err(|err| {
                RunError::Internal(format!(
                    "failed to write verified basis chunk {chunk_index}: {err}"
                ))
            })?;
            content_hasher.update(slice);
            written_bytes = written_bytes.saturating_add(chunk_len as u64);
        }
        writer.flush().map_err(|err| {
            RunError::Internal(format!("failed to flush synced temp file: {err}"))
        })?;
    }

    drop(basis_file);

    if written_bytes != target_index.total_bytes {
        return Err(RunError::Build(format!(
            "synced byte length mismatch: expected {} bytes, wrote {written_bytes} bytes",
            target_index.total_bytes
        )));
    }
    let actual_content_blake3 = *content_hasher.finalize().as_bytes();
    if actual_content_blake3 != target_index.content_blake3 {
        return Err(RunError::Build(format!(
            "synced content BLAKE3 mismatch: expected {}, got {}",
            hex_digest(&target_index.content_blake3),
            hex_digest(&actual_content_blake3)
        )));
    }

    temp_file.as_file().sync_all().map_err(|err| {
        RunError::Internal(format!(
            "failed to fsync temporary synced file before rename to {}: {err}",
            out_path.display()
        ))
    })?;
    temp_file.persist(out_path).map_err(|err| {
        RunError::Internal(format!(
            "failed to atomically rename synced output to {}: {}",
            out_path.display(),
            err.error
        ))
    })?;

    Ok(())
}

/// Synchronize `basis_path` to match `remote_path` at `out_path` via BLAKE3 Merkle-subtree diffing.
///
/// Streams both inputs in 16 KiB chunks, computes an `O(log N)` Merkle diff, extracts only dirty
/// [`SyncPatchPacket`]s from `remote_path`, verifies every chunk and the final full-file
/// `content_blake3`, and atomically publishes `out_path`.
pub fn sync_files_via_merkle_diff(
    basis_path: &Path,
    remote_path: &Path,
    out_path: &Path,
) -> Result<MerkleSyncStats, RunError> {
    let basis_index = MerkleTreeIndex::from_file(basis_path)?;
    let remote_index = MerkleTreeIndex::from_file(remote_path)?;

    let diff = diff_merkle_trees(&basis_index, &remote_index);
    let packets = extract_patch_packets(remote_path, &remote_index, &diff.dirty_chunk_indices)?;

    let payload_wire_bytes = packets.iter().fold(0u64, |acc, packet| {
        acc.saturating_add(encoded_packet_bytes(packet) as u64)
    });
    let control_wire_bytes = diff.control_wire_bytes as u64;
    let total_wire_bytes = control_wire_bytes.saturating_add(payload_wire_bytes);
    let wire_reduction_ratio = if total_wire_bytes > 0 {
        remote_index.total_bytes as f64 / total_wire_bytes as f64
    } else if remote_index.total_bytes == 0 {
        1.0
    } else {
        remote_index.total_bytes as f64
    };

    let apply_started = Instant::now();
    apply_verified_patch_packets(basis_path, &remote_index, &packets, out_path)?;
    let apply_us = elapsed_us(apply_started);

    Ok(MerkleSyncStats {
        total_bytes: remote_index.total_bytes,
        dirty_chunks: diff.dirty_chunk_indices.len(),
        clean_chunks: diff.clean_chunks,
        payload_wire_bytes,
        control_wire_bytes,
        total_wire_bytes,
        wire_reduction_ratio,
        rounds: diff.rounds,
        diff_us: diff.diff_us,
        apply_us,
    })
}

fn validate_and_index_packets<'a>(
    target_index: &MerkleTreeIndex,
    packets: &'a [SyncPatchPacket],
) -> Result<BTreeMap<usize, &'a SyncPatchPacket>, RunError> {
    let mut packet_map = BTreeMap::new();
    for packet in packets {
        let Some(&index_leaf_hash) = target_index.leaf_hashes.get(packet.chunk_index) else {
            return Err(RunError::Build(format!(
                "patch packet chunk_index {} out of bounds ({} target leaves)",
                packet.chunk_index,
                target_index.leaf_hashes.len()
            )));
        };
        if packet.expected_leaf_hash != index_leaf_hash {
            return Err(RunError::Build(format!(
                "patch packet expected_leaf_hash for chunk {} does not match target index: packet {}, index {}",
                packet.chunk_index,
                hex_digest(&packet.expected_leaf_hash),
                hex_digest(&index_leaf_hash)
            )));
        }
        let expected_len = expected_chunk_len(
            target_index.total_bytes,
            target_index.chunk_size,
            packet.chunk_index,
        )?;
        if packet.payload.len() != expected_len {
            return Err(RunError::Build(format!(
                "patch packet payload length mismatch for chunk {}: expected {expected_len} bytes, got {}",
                packet.chunk_index,
                packet.payload.len()
            )));
        }
        let actual_leaf_hash = hash_leaf(packet.chunk_index, &packet.payload);
        if actual_leaf_hash != packet.expected_leaf_hash {
            return Err(RunError::Build(format!(
                "tampered patch packet rejected for chunk {}: expected {}, got {}",
                packet.chunk_index,
                hex_digest(&packet.expected_leaf_hash),
                hex_digest(&actual_leaf_hash)
            )));
        }
        if packet_map.insert(packet.chunk_index, packet).is_some() {
            return Err(RunError::Build(format!(
                "duplicate patch packet supplied for chunk {}",
                packet.chunk_index
            )));
        }
    }
    Ok(packet_map)
}

fn hash_leaf(chunk_index: usize, chunk: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(LEAF_DOMAIN);
    hasher.update(&(chunk_index as u64).to_le_bytes());
    hasher.update(&(chunk.len() as u64).to_le_bytes());
    hasher.update(chunk);
    *hasher.finalize().as_bytes()
}

fn hash_node_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(NODE_DOMAIN);
    hasher.update(&[NODE_ARITY_PAIR]);
    hasher.update(left);
    hasher.update(right);
    *hasher.finalize().as_bytes()
}

fn hash_node_single(only: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(NODE_DOMAIN);
    hasher.update(&[NODE_ARITY_SINGLE]);
    hasher.update(only);
    *hasher.finalize().as_bytes()
}

fn hash_empty_root() -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(NODE_DOMAIN);
    hasher.update(&[NODE_ARITY_EMPTY]);
    *hasher.finalize().as_bytes()
}

fn build_levels(leaf_hashes: &[[u8; 32]]) -> (Vec<Vec<[u8; 32]>>, [u8; 32]) {
    if leaf_hashes.is_empty() {
        return (Vec::new(), hash_empty_root());
    }
    let mut levels = Vec::new();
    levels.push(leaf_hashes.to_vec());
    while let Some(prev) = levels.last() {
        if prev.len() <= 1 {
            break;
        }
        let mut next = Vec::with_capacity(prev.len().div_ceil(2));
        for pair in prev.chunks(2) {
            match pair {
                [left, right] => next.push(hash_node_pair(left, right)),
                [only] => next.push(hash_node_single(only)),
                _ => {}
            }
        }
        levels.push(next);
    }
    let root = levels
        .last()
        .and_then(|top| top.first().copied())
        .unwrap_or_else(hash_empty_root);
    (levels, root)
}

fn subtree_leaf_range(level: usize, node_index: usize, total_leaves: usize) -> (usize, usize) {
    let shift = u32::try_from(level).unwrap_or(u32::MAX);
    let span = 1usize.checked_shl(shift).unwrap_or(usize::MAX);
    let start = node_index.saturating_mul(span).min(total_leaves);
    let end = start.saturating_add(span).min(total_leaves);
    (start, end)
}

fn expected_chunk_len(
    total_bytes: u64,
    chunk_size: usize,
    chunk_index: usize,
) -> Result<usize, RunError> {
    if chunk_size == 0 {
        return Err(RunError::Build("chunk_size must be non-zero".to_string()));
    }
    let offset = chunk_offset_bytes(chunk_size, chunk_index)?;
    if offset >= total_bytes {
        return Err(RunError::Build(format!(
            "chunk_index {chunk_index} (offset {offset}) out of bounds for total_bytes {total_bytes}"
        )));
    }
    let remaining = total_bytes.saturating_sub(offset);
    let len_u64 = remaining.min(chunk_size as u64);
    usize::try_from(len_u64)
        .map_err(|_| RunError::Build(format!("chunk length overflow: {len_u64}")))
}

fn chunk_offset_bytes(chunk_size: usize, chunk_index: usize) -> Result<u64, RunError> {
    (chunk_index as u64)
        .checked_mul(chunk_size as u64)
        .ok_or_else(|| {
            RunError::Build(format!("chunk offset overflow for chunk_index {chunk_index}"))
        })
}

fn read_chunk_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(read_n) => {
                filled = filled.saturating_add(read_n);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn encoded_probe_bytes(probe: &SubtreeProbe) -> usize {
    postcard::to_stdvec(probe).map_or_else(
        |_| 16usize.saturating_add(probe.node_indices.len().saturating_mul(8)),
        |bytes| bytes.len(),
    )
}

fn encoded_response_bytes(response: &SubtreeResponse) -> usize {
    postcard::to_stdvec(response).map_or_else(
        |_| 16usize.saturating_add(response.hashes.len().saturating_mul(40)),
        |bytes| bytes.len(),
    )
}

fn encoded_packet_bytes(packet: &SyncPatchPacket) -> usize {
    postcard::to_stdvec(packet).map_or_else(
        |_| 48usize.saturating_add(packet.payload.len()),
        |bytes| bytes.len(),
    )
}

fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn hex_digest(digest: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*digest).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn deterministic_blob(len: usize, seed: u8) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state = u64::from(seed).wrapping_add(0x9e37_79b9_7f4a_7c15);
        for chunk in out.chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let bytes = state.to_le_bytes();
            let copy_len = chunk.len();
            chunk.copy_from_slice(&bytes[..copy_len]);
        }
        out
    }

    #[test]
    fn sync_16mib_single_chunk_patch_achieves_over_500x_wire_reduction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.nar");
        let remote_path = dir.path().join("remote.nar");
        let out_path = dir.path().join("synced.nar");

        let total_size = 16 * 1024 * 1024;
        let basis_bytes = deterministic_blob(total_size, 0x11);
        let mut remote_bytes = basis_bytes.clone();

        // Patch a single aligned 16 KiB chunk in the middle of the 16 MiB file.
        let target_chunk = 513usize;
        let patch_start = target_chunk * SYNC_CHUNK_BYTES;
        let patch_bytes = deterministic_blob(SYNC_CHUNK_BYTES, 0x77);
        remote_bytes[patch_start..patch_start + SYNC_CHUNK_BYTES].copy_from_slice(&patch_bytes);

        fs::write(&basis_path, &basis_bytes).expect("write basis");
        fs::write(&remote_path, &remote_bytes).expect("write remote");

        let basis_index = MerkleTreeIndex::from_file(&basis_path).expect("index basis");
        let remote_index = MerkleTreeIndex::from_file(&remote_path).expect("index remote");
        let diff = diff_merkle_trees(&basis_index, &remote_index);
        assert_eq!(diff.dirty_chunk_indices, vec![target_chunk]);
        assert_eq!(diff.clean_chunks, 1023);
        assert!(
            diff.rounds <= 12,
            "expected <= 12 rounds for 16 MiB tree, got {}",
            diff.rounds
        );

        let stats =
            sync_files_via_merkle_diff(&basis_path, &remote_path, &out_path).expect("sync files");
        assert_eq!(stats.total_bytes, total_size as u64);
        assert_eq!(stats.dirty_chunks, 1);
        assert_eq!(stats.clean_chunks, 1023);
        assert!(
            stats.rounds <= 12,
            "expected <= 12 rounds, got {}",
            stats.rounds
        );
        assert!(
            stats.wire_reduction_ratio >= 500.0,
            "expected >= 500x wire reduction, got {:.2}x (control={}B, payload={}B, total={}B)",
            stats.wire_reduction_ratio,
            stats.control_wire_bytes,
            stats.payload_wire_bytes,
            stats.total_wire_bytes
        );
        assert_eq!(
            stats.total_wire_bytes,
            stats.control_wire_bytes + stats.payload_wire_bytes
        );

        let synced_bytes = fs::read(&out_path).expect("read synced output");
        assert_eq!(synced_bytes, remote_bytes);
    }

    #[test]
    fn sync_scattered_edits_and_size_growth_and_shrink() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Scattered edits across 3 disjoint chunks (including partial tail chunk).
        let base_len = 64 * SYNC_CHUNK_BYTES + 3333;
        let basis_bytes = deterministic_blob(base_len, 0x22);
        let mut scattered_remote = basis_bytes.clone();
        let dirty_a = 0usize;
        let dirty_b = 31usize;
        let dirty_c = 64usize; // partial tail chunk
        scattered_remote[dirty_a * SYNC_CHUNK_BYTES + 100] ^= 0xFF;
        scattered_remote[dirty_b * SYNC_CHUNK_BYTES + 4096] ^= 0xAA;
        scattered_remote[dirty_c * SYNC_CHUNK_BYTES + 123] ^= 0x55;

        let basis_path = dir.path().join("basis.bin");
        let scattered_path = dir.path().join("scattered.bin");
        let scattered_out = dir.path().join("scattered_out.bin");
        fs::write(&basis_path, &basis_bytes).expect("write basis");
        fs::write(&scattered_path, &scattered_remote).expect("write scattered remote");

        let basis_idx = MerkleTreeIndex::from_file(&basis_path).expect("index basis");
        let scattered_idx = MerkleTreeIndex::from_file(&scattered_path).expect("index scattered");
        let scattered_diff = diff_merkle_trees(&basis_idx, &scattered_idx);
        assert_eq!(
            scattered_diff.dirty_chunk_indices,
            vec![dirty_a, dirty_b, dirty_c]
        );
        assert_eq!(scattered_diff.clean_chunks, 62);

        let scattered_stats =
            sync_files_via_merkle_diff(&basis_path, &scattered_path, &scattered_out)
                .expect("sync scattered");
        assert_eq!(scattered_stats.dirty_chunks, 3);
        assert_eq!(scattered_stats.clean_chunks, 62);
        assert_eq!(
            fs::read(&scattered_out).expect("read scattered out"),
            scattered_remote
        );

        // 2. File size growth (completes previously partial chunk 64 + appends 10 new chunks + new tail).
        let mut grown_remote = basis_bytes.clone();
        grown_remote.extend_from_slice(&deterministic_blob(10 * SYNC_CHUNK_BYTES + 777, 0x33));
        let grown_path = dir.path().join("grown.bin");
        let grown_out = dir.path().join("grown_out.bin");
        fs::write(&grown_path, &grown_remote).expect("write grown");

        let grown_stats =
            sync_files_via_merkle_diff(&basis_path, &grown_path, &grown_out).expect("sync grown");
        assert_eq!(grown_stats.clean_chunks, 64);
        assert_eq!(grown_stats.dirty_chunks, 11);
        assert_eq!(
            fs::read(&grown_out).expect("read grown out"),
            grown_remote
        );

        // 3. File size shrink to non-aligned smaller size.
        let shrunk_len = 20 * SYNC_CHUNK_BYTES + 1111;
        let shrunk_remote = basis_bytes[..shrunk_len].to_vec();
        let shrunk_path = dir.path().join("shrunk.bin");
        let shrunk_out = dir.path().join("shrunk_out.bin");
        fs::write(&shrunk_path, &shrunk_remote).expect("write shrunk");

        let shrunk_stats = sync_files_via_merkle_diff(&basis_path, &shrunk_path, &shrunk_out)
            .expect("sync shrunk");
        assert_eq!(shrunk_stats.clean_chunks, 20);
        assert_eq!(shrunk_stats.dirty_chunks, 1);
        assert_eq!(
            fs::read(&shrunk_out).expect("read shrunk out"),
            shrunk_remote
        );

        // 4. File size shrink to an aligned chunk boundary (zero dirty chunks needed).
        let aligned_shrunk_remote = basis_bytes[..32 * SYNC_CHUNK_BYTES].to_vec();
        let aligned_shrunk_path = dir.path().join("aligned_shrunk.bin");
        let aligned_shrunk_out = dir.path().join("aligned_shrunk_out.bin");
        fs::write(&aligned_shrunk_path, &aligned_shrunk_remote).expect("write aligned shrunk");

        let aligned_stats =
            sync_files_via_merkle_diff(&basis_path, &aligned_shrunk_path, &aligned_shrunk_out)
                .expect("sync aligned shrunk");
        assert_eq!(aligned_stats.clean_chunks, 32);
        assert_eq!(aligned_stats.dirty_chunks, 0);
        assert_eq!(aligned_stats.payload_wire_bytes, 0);
        assert_eq!(
            fs::read(&aligned_shrunk_out).expect("read aligned shrunk out"),
            aligned_shrunk_remote
        );

        // 5. File size shrink to 0 bytes (empty target).
        let empty_path = dir.path().join("empty.bin");
        let empty_out = dir.path().join("empty_out.bin");
        fs::write(&empty_path, []).expect("write empty");

        let empty_stats =
            sync_files_via_merkle_diff(&basis_path, &empty_path, &empty_out).expect("sync empty");
        assert_eq!(empty_stats.total_bytes, 0);
        assert_eq!(empty_stats.dirty_chunks, 0);
        assert_eq!(empty_stats.clean_chunks, 0);
        assert!(fs::read(&empty_out).expect("read empty out").is_empty());
    }

    #[test]
    fn apply_rejects_tampered_packet_fail_closed_before_touching_out_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.bin");
        let remote_path = dir.path().join("remote.bin");
        let existing_out_path = dir.path().join("existing_out.bin");
        let absent_out_path = dir.path().join("absent_out.bin");

        let basis_bytes = deterministic_blob(8 * SYNC_CHUNK_BYTES, 0x44);
        let mut remote_bytes = basis_bytes.clone();
        remote_bytes[3 * SYNC_CHUNK_BYTES + 42] ^= 0x01;

        fs::write(&basis_path, &basis_bytes).expect("write basis");
        fs::write(&remote_path, &remote_bytes).expect("write remote");
        let sentinel = b"existing-sentinel-must-not-change";
        fs::write(&existing_out_path, sentinel).expect("write sentinel");

        let basis_index = MerkleTreeIndex::from_file(&basis_path).expect("index basis");
        let remote_index = MerkleTreeIndex::from_file(&remote_path).expect("index remote");
        let diff = diff_merkle_trees(&basis_index, &remote_index);
        assert_eq!(diff.dirty_chunk_indices, vec![3]);

        // Case 1: Tamper 1 byte in packet payload.
        let mut tampered_packets =
            extract_patch_packets(&remote_path, &remote_index, &diff.dirty_chunk_indices)
                .expect("extract packets");
        tampered_packets[0].payload[0] ^= 0x80;

        let err = apply_verified_patch_packets(
            &basis_path,
            &remote_index,
            &tampered_packets,
            &existing_out_path,
        )
        .expect_err("tampered payload must fail closed");
        assert!(
            matches!(err, RunError::Build(_)),
            "expected RunError::Build for tampered packet, got {err:?}"
        );
        assert_eq!(
            fs::read(&existing_out_path).expect("read sentinel"),
            sentinel,
            "existing out_path must remain untouched on tampered packet"
        );

        let err_absent = apply_verified_patch_packets(
            &basis_path,
            &remote_index,
            &tampered_packets,
            &absent_out_path,
        )
        .expect_err("tampered payload must fail closed for absent out_path");
        assert!(matches!(err_absent, RunError::Build(_)));
        assert!(
            !absent_out_path.exists(),
            "absent out_path must not be created on tampered packet"
        );

        // Case 2: Attacker also rewrites expected_leaf_hash to match tampered payload.
        tampered_packets[0].expected_leaf_hash =
            hash_leaf(tampered_packets[0].chunk_index, &tampered_packets[0].payload);
        let err_forged = apply_verified_patch_packets(
            &basis_path,
            &remote_index,
            &tampered_packets,
            &existing_out_path,
        )
        .expect_err("forged packet expected_leaf_hash must fail against target_index");
        assert!(matches!(err_forged, RunError::Build(_)));
        assert_eq!(
            fs::read(&existing_out_path).expect("read sentinel after forged packet"),
            sentinel
        );

        // Verify zero leftover sibling temp files in the directory.
        let leftover_temps: Vec<_> = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".merkle-sync-")
            })
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "no leftover temp files should remain: {leftover_temps:?}"
        );
    }

    #[test]
    fn from_file_matches_from_bytes_and_handles_edge_sizes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sizes = [
            0usize,
            1,
            SYNC_CHUNK_BYTES - 1,
            SYNC_CHUNK_BYTES,
            SYNC_CHUNK_BYTES + 1,
            3 * SYNC_CHUNK_BYTES + 77,
        ];
        for (idx, size) in sizes.into_iter().enumerate() {
            let data = deterministic_blob(size, idx as u8);
            let path = dir.path().join(format!("blob_{size}.bin"));
            fs::write(&path, &data).expect("write edge blob");

            let from_bytes = MerkleTreeIndex::from_bytes(&data);
            let from_file = MerkleTreeIndex::from_file(&path).expect("index file");
            assert_eq!(from_file, from_bytes);
            from_file
                .verify_tree_integrity()
                .expect("tree integrity must pass");
        }
    }

    #[test]
    fn identical_files_and_in_place_sync_and_serde_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let basis_path = dir.path().join("basis.bin");
        let remote_path = dir.path().join("remote.bin");
        let out_path = dir.path().join("out.bin");

        let data = deterministic_blob(16 * SYNC_CHUNK_BYTES + 99, 0x55);
        fs::write(&basis_path, &data).expect("write basis");
        fs::write(&remote_path, &data).expect("write remote");

        let stats = sync_files_via_merkle_diff(&basis_path, &remote_path, &out_path)
            .expect("sync identical");
        assert_eq!(stats.rounds, 1);
        assert_eq!(stats.dirty_chunks, 0);
        assert_eq!(stats.clean_chunks, 17);
        assert_eq!(stats.payload_wire_bytes, 0);
        assert_eq!(fs::read(&out_path).expect("read out"), data);

        // In-place sync overwriting basis_path with modified remote.
        let mut modified = data.clone();
        modified[5 * SYNC_CHUNK_BYTES + 17] ^= 0xCC;
        fs::write(&remote_path, &modified).expect("write modified remote");
        let in_place_stats = sync_files_via_merkle_diff(&basis_path, &remote_path, &basis_path)
            .expect("in-place sync");
        assert_eq!(in_place_stats.dirty_chunks, 1);
        assert_eq!(fs::read(&basis_path).expect("read updated basis"), modified);

        // Serde roundtrip for all core wire types.
        let index = MerkleTreeIndex::from_bytes(&modified);
        let index_json = serde_json::to_string(&index).expect("serialize index");
        let index_back: MerkleTreeIndex =
            serde_json::from_str(&index_json).expect("deserialize index");
        assert_eq!(index_back, index);

        let probe = SubtreeProbe {
            level: 2,
            node_indices: vec![0, 1],
        };
        let response = index.answer_probe(&probe);
        let probe_wire = postcard::to_stdvec(&probe).expect("encode probe");
        let probe_back: SubtreeProbe = postcard::from_bytes(&probe_wire).expect("decode probe");
        assert_eq!(probe_back, probe);
        let resp_wire = postcard::to_stdvec(&response).expect("encode response");
        let resp_back: SubtreeResponse = postcard::from_bytes(&resp_wire).expect("decode response");
        assert_eq!(resp_back, response);

        let stats_json = serde_json::to_string(&in_place_stats).expect("serialize stats");
        let stats_back: MerkleSyncStats =
            serde_json::from_str(&stats_json).expect("deserialize stats");
        assert_eq!(stats_back, in_place_stats);
    }
}
