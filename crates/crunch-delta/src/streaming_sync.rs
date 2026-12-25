#![forbid(unsafe_code)]

//! Pipelined, bounded-memory FastCDC streaming delta synchronization engine.
//!
//! Indexes a basis file in bounded rolling buffers (`O(max_chunk_size)` RAM),
//! negotiates the minimal missing chunk set via
//! [`crunch_delta_core::plan_missing_chunks`], fetches missing wire chunks in
//! bounded pipelined batches, incrementally verifies every chunk BLAKE3 digest
//! and the whole-file BLAKE3 digest through
//! [`crunch_delta_core::FastCdcDeltaVerifier`], and publishes the target file
//! atomically via staging temp-file + rename — returning the linear,
//! non-forgeable [`crunch_delta_core::VerifiedFastCdcDelta`] witness.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crunch_delta_core::FastCdcChunk;
use crunch_delta_core::FastCdcChunkSource;
use crunch_delta_core::FastCdcConfig;
use crunch_delta_core::FastCdcConfigError;
use crunch_delta_core::FastCdcDeltaVerifier;
use crunch_delta_core::FastCdcRecipe;
use crunch_delta_core::FastCdcVerifyError;
use crunch_delta_core::MissingChunkPlan;
use crunch_delta_core::MissingChunkSpec;
use crunch_delta_core::VerifiedFastCdcDelta;
use crunch_delta_core::find_fastcdc_cut_point;
use crunch_delta_core::plan_missing_chunks;

/// Default number of recipe chunks processed per pipelined streaming batch.
pub const DEFAULT_PIPELINE_BATCH_CHUNKS: usize = 16;

/// Hard upper bound on chunks per pipelined streaming batch.
pub const MAX_PIPELINE_BATCH_CHUNKS: usize = 256;

/// Default hard memory ceiling for per-batch wire chunk buffering (`4 MiB`).
pub const DEFAULT_MAX_BATCH_BUFFER_BYTES: usize = 4 * 1024 * 1024;

static STAGING_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Byte span of a chunk inside a local file (basis or staged output).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BasisChunkSpan {
    pub offset: u64,
    pub len: u32,
}

/// Result of streaming FastCDC indexing over a local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingFileIndex {
    pub recipe: FastCdcRecipe,
    pub chunk_locations: BTreeMap<[u8; 32], BasisChunkSpan>,
}

/// Wire frame carrying a single requested missing chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireChunkFrame {
    pub blake3_digest: [u8; 32],
    pub payload: Vec<u8>,
}

/// Bounded streaming sync configuration controlling batch pipelining, RAM cap,
/// and strict wire-bytes transfer budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingSyncConfig {
    pub batch_chunks: usize,
    pub max_wire_bytes: u64,
    pub max_batch_buffer_bytes: usize,
}

impl StreamingSyncConfig {
    /// Creates a streaming sync config with default batching (`16` chunks,
    /// `4 MiB` batch buffer cap) and the specified strict `max_wire_bytes`
    /// transfer budget.
    pub const fn with_max_wire_bytes(max_wire_bytes: u64) -> Self {
        Self {
            batch_chunks: DEFAULT_PIPELINE_BATCH_CHUNKS,
            max_wire_bytes,
            max_batch_buffer_bytes: DEFAULT_MAX_BATCH_BUFFER_BYTES,
        }
    }

    /// Validates all streaming pipeline bounds fail-closed against
    /// `fastcdc_config`.
    pub fn validate(&self, fastcdc_config: FastCdcConfig) -> Result<(), StreamingSyncError> {
        fastcdc_config.validate()?;
        if self.batch_chunks == 0 || self.batch_chunks > MAX_PIPELINE_BATCH_CHUNKS {
            return Err(StreamingSyncError::InvalidBatchSize {
                batch_chunks: self.batch_chunks,
                max_allowed: MAX_PIPELINE_BATCH_CHUNKS,
            });
        }
        if self.max_batch_buffer_bytes < fastcdc_config.max_size {
            return Err(StreamingSyncError::BatchBufferTooSmall {
                max_batch_buffer_bytes: self.max_batch_buffer_bytes,
                required_min_bytes: fastcdc_config.max_size,
            });
        }
        Ok(())
    }
}

/// Fail-closed error surface for streaming FastCDC indexing and delta sync.
#[derive(Debug, thiserror::Error)]
pub enum StreamingSyncError {
    #[error("invalid FastCDC config: {0}")]
    InvalidConfig(#[from] FastCdcConfigError),
    #[error("invalid streaming batch size {batch_chunks} (allowed: 1..={max_allowed})")]
    InvalidBatchSize { batch_chunks: usize, max_allowed: usize },
    #[error("batch buffer cap {max_batch_buffer_bytes} bytes is smaller than max chunk size {required_min_bytes}")]
    BatchBufferTooSmall {
        max_batch_buffer_bytes: usize,
        required_min_bytes: usize,
    },
    #[error("invalid destination path: missing parent directory")]
    InvalidDestinationPath,
    #[error("planned wire transfer {planned_bytes} bytes exceeds max wire budget {max_wire_bytes} bytes")]
    WireBudgetExceeded { planned_bytes: u64, max_wire_bytes: u64 },
    #[error("wire batch response exceeded buffer budget ({batch_bytes} > {max_batch_buffer_bytes})")]
    BatchBufferExceeded {
        batch_bytes: usize,
        max_batch_buffer_bytes: usize,
    },
    #[error("wire source returned unexpected chunk frame for digest")]
    UnexpectedWireFrame { digest: [u8; 32] },
    #[error("wire source returned duplicate chunk frame for digest")]
    DuplicateWireFrame { digest: [u8; 32] },
    #[error("missing wire chunk for recipe index {index}")]
    MissingWireChunk { index: usize, digest: [u8; 32] },
    #[error("delta verification failed: {0}")]
    Verify(#[from] FastCdcVerifyError),
    #[error("I/O error during {context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Pipelined source of missing wire chunks requested in bounded batches.
pub trait WireChunkBatchSource {
    /// Fetches all chunks listed in `requests` in a single pipelined batch.
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError>;
}

/// Streaming sender-side chunk source backed directly by a target file on disk
/// (`O(batch_bytes)` RAM; zero full-file buffering).
pub struct FileWireChunkSource {
    file: File,
    batches_served: u64,
    wire_bytes_served: u64,
}

impl FileWireChunkSource {
    /// Opens `target_path` for bounded streaming batch reads.
    pub fn open(target_path: &Path) -> Result<Self, StreamingSyncError> {
        let file = File::open(target_path).map_err(|source| StreamingSyncError::Io {
            context: "open target wire source file",
            source,
        })?;
        Ok(Self {
            file,
            batches_served: 0,
            wire_bytes_served: 0,
        })
    }

    /// Number of batched wire requests served.
    pub const fn batches_served(&self) -> u64 {
        self.batches_served
    }

    /// Total wire payload bytes served across all batches.
    pub const fn wire_bytes_served(&self) -> u64 {
        self.wire_bytes_served
    }
}

impl WireChunkBatchSource for FileWireChunkSource {
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError> {
        let mut frames = Vec::with_capacity(requests.len());
        for req in requests {
            let len_usize = usize::try_from(req.len).map_err(|_| StreamingSyncError::MissingWireChunk {
                index: req.recipe_index,
                digest: req.blake3_digest,
            })?;
            let _pos = self.file.seek(SeekFrom::Start(req.offset)).map_err(|source| StreamingSyncError::Io {
                context: "seek target wire source file",
                source,
            })?;
            let mut payload = vec![0u8; len_usize];
            self.file.read_exact(&mut payload).map_err(|source| StreamingSyncError::Io {
                context: "read chunk from target wire source file",
                source,
            })?;
            self.wire_bytes_served = self.wire_bytes_served.saturating_add(u64::from(req.len));
            frames.push(WireChunkFrame {
                blake3_digest: req.blake3_digest,
                payload,
            });
        }
        self.batches_served = self.batches_served.saturating_add(1);
        Ok(frames)
    }
}

/// In-memory batch chunk source backed by a digest map (useful for unit tests
/// and deterministic fault injection).
pub struct InMemoryWireChunkSource {
    chunks: BTreeMap<[u8; 32], Vec<u8>>,
    batches_served: u64,
    wire_bytes_served: u64,
}

impl InMemoryWireChunkSource {
    /// Creates an in-memory batch source from content-addressed chunk payloads.
    pub const fn from_map(chunks: BTreeMap<[u8; 32], Vec<u8>>) -> Self {
        Self {
            chunks,
            batches_served: 0,
            wire_bytes_served: 0,
        }
    }

    /// Number of batched wire requests served.
    pub const fn batches_served(&self) -> u64 {
        self.batches_served
    }

    /// Total wire payload bytes served across all batches.
    pub const fn wire_bytes_served(&self) -> u64 {
        self.wire_bytes_served
    }
}

impl WireChunkBatchSource for InMemoryWireChunkSource {
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError> {
        let mut frames = Vec::with_capacity(requests.len());
        for req in requests {
            let payload = self
                .chunks
                .get(&req.blake3_digest)
                .ok_or(StreamingSyncError::MissingWireChunk {
                    index: req.recipe_index,
                    digest: req.blake3_digest,
                })?
                .clone();
            let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
            self.wire_bytes_served = self.wire_bytes_served.saturating_add(payload_len);
            frames.push(WireChunkFrame {
                blake3_digest: req.blake3_digest,
                payload,
            });
        }
        self.batches_served = self.batches_served.saturating_add(1);
        Ok(frames)
    }
}

/// Streams `path` through a bounded rolling buffer (`2 * config.max_size`
/// bytes) to produce a [`StreamingFileIndex`] whose [`FastCdcRecipe`] is
/// bit-for-bit identical to [`crunch_delta_core::chunk_bytes_fastcdc`].
pub fn index_file_fastcdc_streaming(
    path: &Path,
    config: FastCdcConfig,
) -> Result<StreamingFileIndex, StreamingSyncError> {
    config.validate()?;
    let mut file = File::open(path).map_err(|source| StreamingSyncError::Io {
        context: "open file for streaming FastCDC indexing",
        source,
    })?;

    let buffer_capacity = config.max_size.saturating_mul(2);
    let mut rolling_buf = vec![0u8; buffer_capacity];
    let mut valid_bytes = 0usize;
    let mut reached_eof = false;
    let mut offset_bytes = 0u64;

    let mut payload_hasher = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut chunk_locations = BTreeMap::new();

    loop {
        while !reached_eof && valid_bytes < config.max_size {
            let read_len = file.read(&mut rolling_buf[valid_bytes..]).map_err(|source| StreamingSyncError::Io {
                context: "read file during streaming FastCDC indexing",
                source,
            })?;
            if read_len == 0 {
                reached_eof = true;
            } else {
                valid_bytes = valid_bytes.saturating_add(read_len);
            }
        }

        if valid_bytes == 0 {
            break;
        }

        let cut_len = find_fastcdc_cut_point(&rolling_buf[..valid_bytes], config)?;
        debug_assert!(cut_len > 0);
        debug_assert!(cut_len <= valid_bytes);
        let chunk_slice = &rolling_buf[..cut_len];
        let digest = *blake3::hash(chunk_slice).as_bytes();
        payload_hasher.update(chunk_slice);

        let len_u32 = u32::try_from(cut_len).unwrap_or(u32::MAX);
        debug_assert_eq!(usize::try_from(len_u32).ok(), Some(cut_len));

        chunks.push(FastCdcChunk {
            offset: offset_bytes,
            len: len_u32,
            blake3_digest: digest,
        });
        let _existing = chunk_locations.entry(digest).or_insert(BasisChunkSpan {
            offset: offset_bytes,
            len: len_u32,
        });

        let remaining = valid_bytes.saturating_sub(cut_len);
        if remaining > 0 {
            rolling_buf.copy_within(cut_len..valid_bytes, 0);
        }
        valid_bytes = remaining;
        offset_bytes = offset_bytes.saturating_add(u64::from(len_u32));
    }

    let recipe = FastCdcRecipe {
        config,
        chunks,
        total_bytes: offset_bytes,
        payload_blake3: *payload_hasher.finalize().as_bytes(),
    };
    Ok(StreamingFileIndex {
        recipe,
        chunk_locations,
    })
}

/// Structured input request for [`sync_file_delta_streaming`].
pub struct StreamingDeltaSyncRequest<'a> {
    pub basis_path: &'a Path,
    pub target_recipe: &'a FastCdcRecipe,
    pub destination_path: &'a Path,
    pub sync_config: StreamingSyncConfig,
}

/// Result of a verified pipelined streaming delta synchronization.
///
/// Linear (non-`Clone`, non-`Copy`) because it carries the sealed
/// [`VerifiedFastCdcDelta`] witness.
#[derive(Debug)]
pub struct StreamingDeltaSyncOutcome {
    pub witness: VerifiedFastCdcDelta,
    pub plan: MissingChunkPlan,
    pub batches_executed: u64,
    pub peak_batch_buffer_bytes: usize,
    pub destination_path: PathBuf,
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    const fn armed(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_staging_file(destination_dir: &Path) -> Result<(PathBuf, File), StreamingSyncError> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = STAGING_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = format!(".fastcdc-sync-{pid}-{seq}.tmp");
        let candidate = destination_dir.join(file_name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(StreamingSyncError::Io {
                    context: "create atomic staging file",
                    source,
                });
            }
        }
    }
    Err(StreamingSyncError::Io {
        context: "allocate unique staging file name",
        source: std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exhausted staging file attempts"),
    })
}

fn read_span_into_buf(
    file: &mut File,
    span: BasisChunkSpan,
    buf: &mut Vec<u8>,
    context: &'static str,
) -> Result<(), StreamingSyncError> {
    let len_usize = usize::try_from(span.len).map_err(|_| StreamingSyncError::Io {
        context,
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk span exceeds usize"),
    })?;
    buf.resize(len_usize, 0);
    let _pos = file
        .seek(SeekFrom::Start(span.offset))
        .map_err(|source| StreamingSyncError::Io { context, source })?;
    file.read_exact(buf).map_err(|source| StreamingSyncError::Io { context, source })?;
    Ok(())
}

/// Performs a bounded-memory, pipelined streaming FastCDC delta reconstruction
/// from `request.basis_path` + `wire_source`, publishing atomically to
/// `request.destination_path` only after every chunk BLAKE3 digest, the
/// wire-bytes budget, the exact byte length, and the final whole-file BLAKE3
/// digest are verified by [`FastCdcDeltaVerifier`].
///
/// On any verification, budget, or I/O error, the staging temp file is deleted
/// automatically and `request.destination_path` is left untouched.
pub fn sync_file_delta_streaming<S: WireChunkBatchSource>(
    request: &StreamingDeltaSyncRequest<'_>,
    wire_source: &mut S,
) -> Result<StreamingDeltaSyncOutcome, StreamingSyncError> {
    let recipe = request.target_recipe;
    request.sync_config.validate(recipe.config)?;

    let destination_parent = request
        .destination_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(StreamingSyncError::InvalidDestinationPath)?;

    let basis_index = index_file_fastcdc_streaming(request.basis_path, recipe.config)?;
    let basis_digests: BTreeSet<[u8; 32]> = basis_index.chunk_locations.keys().copied().collect();
    let plan = plan_missing_chunks(recipe, &basis_digests);

    if plan.wire_transfer_bytes > request.sync_config.max_wire_bytes {
        return Err(StreamingSyncError::WireBudgetExceeded {
            planned_bytes: plan.wire_transfer_bytes,
            max_wire_bytes: request.sync_config.max_wire_bytes,
        });
    }

    let mut verifier = FastCdcDeltaVerifier::start(recipe.clone(), request.sync_config.max_wire_bytes)?;

    let (temp_path, staging_file) = create_staging_file(destination_parent)?;
    let mut temp_guard = TempFileGuard::armed(temp_path.clone());
    let mut staged_writer = BufWriter::with_capacity(recipe.config.max_size, staging_file);

    let mut basis_file = File::open(request.basis_path).map_err(|source| StreamingSyncError::Io {
        context: "open basis file for streaming reconstruction",
        source,
    })?;

    let mut scratch_buf = Vec::with_capacity(recipe.config.max_size);
    let mut written_wire_spans: BTreeMap<[u8; 32], BasisChunkSpan> = BTreeMap::new();
    let mut staged_offset = 0u64;
    let mut batches_executed = 0u64;
    let mut peak_batch_buffer_bytes = 0usize;

    let mut cursor = 0usize;
    while cursor < recipe.chunks.len() {
        let mut batch_end = cursor;
        let mut batch_wire_requests = Vec::new();
        let mut batch_wire_requested_digests: BTreeSet<[u8; 32]> = BTreeSet::new();
        let mut planned_batch_wire_bytes = 0usize;

        while batch_end < recipe.chunks.len() && batch_end.saturating_sub(cursor) < request.sync_config.batch_chunks {
            let chunk = recipe.chunks[batch_end];
            let needs_wire = !basis_index.chunk_locations.contains_key(&chunk.blake3_digest)
                && !written_wire_spans.contains_key(&chunk.blake3_digest)
                && !batch_wire_requested_digests.contains(&chunk.blake3_digest);

            if needs_wire {
                let chunk_len = usize::try_from(chunk.len).unwrap_or(usize::MAX);
                let next_wire_bytes = planned_batch_wire_bytes.saturating_add(chunk_len);
                if batch_end > cursor && next_wire_bytes > request.sync_config.max_batch_buffer_bytes {
                    break;
                }
                planned_batch_wire_bytes = next_wire_bytes;
                let _inserted = batch_wire_requested_digests.insert(chunk.blake3_digest);
                batch_wire_requests.push(MissingChunkSpec {
                    recipe_index: batch_end,
                    offset: chunk.offset,
                    len: chunk.len,
                    blake3_digest: chunk.blake3_digest,
                });
            }
            batch_end = batch_end.saturating_add(1);
        }

        let mut batch_wire_map: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
        let mut actual_batch_wire_bytes = 0usize;
        if !batch_wire_requests.is_empty() {
            let frames = wire_source.fetch_chunk_batch(&batch_wire_requests)?;
            for frame in frames {
                if !batch_wire_requested_digests.contains(&frame.blake3_digest) {
                    return Err(StreamingSyncError::UnexpectedWireFrame {
                        digest: frame.blake3_digest,
                    });
                }
                actual_batch_wire_bytes = actual_batch_wire_bytes.saturating_add(frame.payload.len());
                if actual_batch_wire_bytes > request.sync_config.max_batch_buffer_bytes {
                    return Err(StreamingSyncError::BatchBufferExceeded {
                        batch_bytes: actual_batch_wire_bytes,
                        max_batch_buffer_bytes: request.sync_config.max_batch_buffer_bytes,
                    });
                }
                if batch_wire_map.insert(frame.blake3_digest, frame.payload).is_some() {
                    return Err(StreamingSyncError::DuplicateWireFrame {
                        digest: frame.blake3_digest,
                    });
                }
            }
        }

        for (offset_in_batch, chunk) in recipe.chunks[cursor..batch_end].iter().enumerate() {
            let recipe_index = cursor.saturating_add(offset_in_batch);
            if let Some(&basis_span) = basis_index.chunk_locations.get(&chunk.blake3_digest) {
                read_span_into_buf(
                    &mut basis_file,
                    basis_span,
                    &mut scratch_buf,
                    "read basis chunk during streaming sync",
                )?;
                verifier.verify_next_chunk(FastCdcChunkSource::Basis, &scratch_buf)?;
                staged_writer.write_all(&scratch_buf).map_err(|source| StreamingSyncError::Io {
                    context: "write basis chunk to staging file",
                    source,
                })?;
            } else if let Some(wire_payload) = batch_wire_map.get(&chunk.blake3_digest) {
                let source = if written_wire_spans.contains_key(&chunk.blake3_digest) {
                    FastCdcChunkSource::LocalDedup
                } else {
                    FastCdcChunkSource::Wire
                };
                verifier.verify_next_chunk(source, wire_payload)?;
                staged_writer.write_all(wire_payload).map_err(|source| StreamingSyncError::Io {
                    context: "write wire chunk to staging file",
                    source,
                })?;
                let _existing = written_wire_spans.entry(chunk.blake3_digest).or_insert(BasisChunkSpan {
                    offset: staged_offset,
                    len: chunk.len,
                });
            } else if let Some(&staged_span) = written_wire_spans.get(&chunk.blake3_digest) {
                staged_writer.flush().map_err(|source| StreamingSyncError::Io {
                    context: "flush staging writer before local dedup read",
                    source,
                })?;
                let mut staged_reader = File::open(&temp_path).map_err(|source| StreamingSyncError::Io {
                    context: "reopen staging file for local dedup read",
                    source,
                })?;
                read_span_into_buf(
                    &mut staged_reader,
                    staged_span,
                    &mut scratch_buf,
                    "read deduplicated wire chunk from staging file",
                )?;
                verifier.verify_next_chunk(FastCdcChunkSource::LocalDedup, &scratch_buf)?;
                staged_writer.write_all(&scratch_buf).map_err(|source| StreamingSyncError::Io {
                    context: "write deduplicated wire chunk to staging file",
                    source,
                })?;
            } else {
                return Err(StreamingSyncError::MissingWireChunk {
                    index: recipe_index,
                    digest: chunk.blake3_digest,
                });
            }

            staged_offset = staged_offset.saturating_add(u64::from(chunk.len));
        }

        let batch_buffer_footprint = actual_batch_wire_bytes.saturating_add(scratch_buf.capacity());
        if batch_buffer_footprint > peak_batch_buffer_bytes {
            peak_batch_buffer_bytes = batch_buffer_footprint;
        }
        batches_executed = batches_executed.saturating_add(1);
        cursor = batch_end;
    }

    staged_writer.flush().map_err(|source| StreamingSyncError::Io {
        context: "flush staging file writer",
        source,
    })?;
    let staging_file = staged_writer.into_inner().map_err(|err| StreamingSyncError::Io {
        context: "unwrap staging file writer",
        source: err.into_error(),
    })?;
    staging_file.sync_data().map_err(|source| StreamingSyncError::Io {
        context: "sync staged delta file data",
        source,
    })?;
    drop(staging_file);

    let witness = verifier.finish()?;

    fs::rename(&temp_path, request.destination_path).map_err(|source| StreamingSyncError::Io {
        context: "atomically publish reconstructed target file",
        source,
    })?;
    temp_guard.disarm();

    Ok(StreamingDeltaSyncOutcome {
        witness,
        plan,
        batches_executed,
        peak_batch_buffer_bytes,
        destination_path: request.destination_path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = seed;
        for _ in 0..len {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 56) as u8);
        }
        out
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        let seq = STAGING_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("crunch-delta-streaming-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create test temp dir");
        dir
    }

    #[test]
    fn streaming_index_matches_in_memory_fastcdc_bit_for_bit() {
        let dir = unique_test_dir("index-eq");
        let path = dir.join("payload.bin");
        let payload = deterministic_bytes(1_500_000 + 313, 0xCAFE_1234_5678_9ABC);
        fs::write(&path, &payload).expect("write payload");

        for cfg in [
            FastCdcConfig::SMALL_4K,
            FastCdcConfig::DEFAULT_16K,
            FastCdcConfig::DEFAULT_64K,
        ] {
            let in_mem = crunch_delta_core::chunk_bytes_fastcdc(&payload, cfg).expect("in-memory chunking");
            let streamed = index_file_fastcdc_streaming(&path, cfg).expect("streaming chunking");
            assert_eq!(streamed.recipe, in_mem, "streaming index must match in-memory FastCDC exactly");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_sync_deduplicates_repeated_wire_chunks_across_batches() {
        let dir = unique_test_dir("cross-batch-dedup");
        let basis_path = dir.join("basis.bin");
        let target_path = dir.join("target.bin");
        let dest_path = dir.join("dest.bin");

        let cfg = FastCdcConfig::SMALL_4K;
        let repeated_block = deterministic_bytes(32 * 1024, 0xA1A2_A3A4_B1B2_B3B4);
        let mut target = Vec::with_capacity(repeated_block.len() * 4);
        for _ in 0..4 {
            target.extend_from_slice(&repeated_block);
        }

        fs::write(&basis_path, []).expect("write empty basis");
        fs::write(&target_path, &target).expect("write target");

        let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target");
        let mut wire_source = FileWireChunkSource::open(&target_path).expect("open wire source");
        let outcome = sync_file_delta_streaming(
            &StreamingDeltaSyncRequest {
                basis_path: &basis_path,
                target_recipe: &target_index.recipe,
                destination_path: &dest_path,
                sync_config: StreamingSyncConfig {
                    batch_chunks: 4,
                    max_wire_bytes: (target.len() as u64) / 2,
                    max_batch_buffer_bytes: 256 * 1024,
                },
            },
            &mut wire_source,
        )
        .expect("cross-batch deduplicated sync must succeed");

        assert_eq!(fs::read(&dest_path).expect("read dest"), target);
        assert!(outcome.batches_executed >= 4);
        assert_eq!(wire_source.wire_bytes_served(), outcome.witness.wire_transfer_bytes());
        assert!(outcome.witness.wire_transfer_bytes() < (target.len() as u64) / 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
