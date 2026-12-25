#![forbid(unsafe_code)]

//! Remote delta negotiation and output substitution for `StoreHandle`.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSubstitutionMode {
    Delta,
    Full,
}

impl OutputSubstitutionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Delta => "delta",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OutputSubstitutionReport {
    pub mode: OutputSubstitutionMode,
    pub transferred_bytes: u64,
    pub reused_bytes: u64,
    pub metadata_reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

pub(super) const DELTA_CAPABILITY_TIMEOUT_MS: u64 = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RemoteDeltaCapability {
    Supported(DeltaCapabilityAdvertisementWire),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum DeltaChunkingAlgorithmWire {
    FastCdc,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum DeltaChunkDigestAlgorithmWire {
    Blake3,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaChunkProfileWire {
    pub(super) chunking: DeltaChunkingAlgorithmWire,
    pub(super) chunk_digest: DeltaChunkDigestAlgorithmWire,
    pub(super) min_chunk_bytes: u32,
    pub(super) avg_chunk_bytes: u32,
    pub(super) max_chunk_bytes: u32,
}

impl DeltaChunkProfileWire {
    pub(super) fn protocol_v1() -> Self {
        Self {
            chunking: DeltaChunkingAlgorithmWire::FastCdc,
            chunk_digest: DeltaChunkDigestAlgorithmWire::Blake3,
            min_chunk_bytes: 131_072,
            avg_chunk_bytes: 262_144,
            max_chunk_bytes: 524_288,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct DeltaNegotiationOfferWire {
    pub(super) supported_versions: Vec<u32>,
    pub(super) supported_chunk_profiles: Vec<DeltaChunkProfileWire>,
}

impl DeltaNegotiationOfferWire {
    pub(super) fn protocol_v1() -> Self {
        Self {
            supported_versions: vec![1],
            supported_chunk_profiles: vec![DeltaChunkProfileWire::protocol_v1()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaHttpEndpointsWire {
    pub(super) capability_path: String,
    pub(super) candidate_path: String,
    pub(super) has_set_path: String,
    pub(super) stream_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaCapabilityAdvertisementWire {
    pub(super) supported_versions: Vec<u32>,
    pub(super) supported_chunk_profiles: Vec<DeltaChunkProfileWire>,
    pub(super) endpoints: DeltaHttpEndpointsWire,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct DeltaCandidateRequestWire {
    pub(super) logical_path: String,
    pub(super) output_name: String,
    pub(super) client_offer: DeltaNegotiationOfferWire,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaNegotiatedProtocolWire {
    pub(super) version: u32,
    pub(super) chunk_profile: DeltaChunkProfileWire,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaChunkRefWire {
    pub(super) digest: snix_castore::B3Digest,
    pub(super) size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum DeltaArtifactNodeWire {
    Directory {
        digest: snix_castore::B3Digest,
        children: Vec<DeltaArtifactNodeWire>,
    },
    Blob {
        digest: snix_castore::B3Digest,
        size_bytes: u64,
        chunks: Vec<DeltaChunkRefWire>,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaOutputFixtureWire {
    pub(super) output_id: String,
    pub(super) root: DeltaArtifactNodeWire,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaClosureFixtureWire {
    pub(super) store_prefix: String,
    pub(super) outputs: Vec<DeltaOutputFixtureWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaCandidateResponseWire {
    pub(super) session_id: String,
    pub(super) negotiated: DeltaNegotiatedProtocolWire,
    pub(super) sender: DeltaClosureFixtureWire,
    pub(super) output_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaReceiverManifestWire {
    pub(super) store_prefix: String,
    pub(super) known_outputs: Vec<String>,
    pub(super) known_directories: Vec<snix_castore::B3Digest>,
    pub(super) known_blobs: Vec<snix_castore::B3Digest>,
    pub(super) known_chunks: Vec<snix_castore::B3Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaReceiverHasSetWire {
    pub(super) manifest: DeltaReceiverManifestWire,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct DeltaStreamRequestWire {
    pub(super) session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum DeltaTransferFrameWire {
    Blob {
        digest: snix_castore::B3Digest,
        bytes: Vec<u8>,
    },
    Chunk {
        parent_digest: snix_castore::B3Digest,
        chunk_digest: snix_castore::B3Digest,
        chunk_index: u32,
        bytes: Vec<u8>,
    },
    FinalPathInfo {
        path_info: PathInfo,
    },
}

#[derive(Debug, Clone)]
pub(super) struct AppliedDeltaChunkWire {
    pub(super) digest: snix_castore::B3Digest,
    pub(super) chunk_index: u32,
}

#[derive(Debug, Clone)]
pub(super) struct AppliedDeltaStreamWire {
    pub(super) final_path_info: PathInfo,
    pub(super) chunk_frames_by_parent: HashMap<snix_castore::B3Digest, BTreeMap<u32, AppliedDeltaChunkWire>>,
    pub(super) blob_frames: u32,
    pub(super) chunk_frames: u32,
    pub(super) transferred_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeltaAttemptResult {
    Accepted {
        path_info: Box<PathInfo>,
        report: OutputSubstitutionReport,
    },
    Fallback {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RemoteSubstitutionRequest<'a> {
    pub(super) digest: [u8; DIGEST_SIZE],
    pub(super) output_path: &'a StorePath<String>,
    pub(super) output_name: &'a str,
    pub(super) is_root: bool,
    pub(super) root_source: Option<GcRootSource>,
}

impl StoreHandle {
    pub(super) fn ensure_remote_delta_http_client(&mut self) -> Result<reqwest::Client, String> {
        if let Some(client) = &self.remote_delta_http_client {
            return Ok(client.clone());
        }

        let client = build_delta_http_client()?;
        self.remote_delta_http_client = Some(client.clone());
        Ok(client)
    }

    pub(super) async fn probe_remote_delta_capability_if_needed(
        &mut self,
        output_path: &StorePath<String>,
        output_name: &str,
    ) {
        if self.remote_delta_capability.is_some() {
            return;
        }

        let Some(cache_url) = self.remote_cache_urls.first().cloned() else {
            self.remote_delta_capability = Some(RemoteDeltaCapability::Unsupported);
            return;
        };

        let client = match self.ensure_remote_delta_http_client() {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta capability client setup failed, using full-artifact substitution"
                );
                self.remote_delta_capability = Some(RemoteDeltaCapability::Unsupported);
                return;
            }
        };

        let capability = match probe_remote_delta_capability(&client, &cache_url).await {
            Ok(capability) => capability,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta capability probe failed, using full-artifact substitution"
                );
                RemoteDeltaCapability::Unsupported
            }
        };

        if matches!(capability, RemoteDeltaCapability::Supported(_)) {
            trace_info!(
                path = %output_path,
                output = %output_name,
                cache = %cache_url,
                "same-authority delta capability detected; attempting candidate negotiation before full-artifact fallback"
            );
        }

        self.remote_delta_capability = Some(capability);
    }

    pub(super) async fn local_output_matches_candidate(&mut self, logical_path: &str) -> Result<bool, String> {
        let store_path = match StorePath::from_absolute_path_with_prefix(logical_path.as_bytes(), &self.store_dir) {
            Ok(store_path) => store_path,
            Err(_) => return Ok(false),
        };
        let reused = self
            .cached_node_for_path(&store_path)
            .await
            .map_err(|e| format!("checking local output match for {logical_path}: {e}"))?;
        Ok(reused.is_some())
    }

    pub(super) async fn collect_known_receiver_content(
        &self,
        root: &DeltaArtifactNodeWire,
        known_directories: &mut HashSet<snix_castore::B3Digest>,
        known_blobs: &mut HashSet<snix_castore::B3Digest>,
        known_chunks: &mut HashSet<snix_castore::B3Digest>,
    ) -> Result<(), String> {
        let mut pending_nodes: Vec<&DeltaArtifactNodeWire> = vec![root];
        while let Some(node) = pending_nodes.pop() {
            match node {
                DeltaArtifactNodeWire::Directory { digest, children } => {
                    let local_directory = self
                        .directory_service
                        .get(digest)
                        .await
                        .map_err(|e| format!("directory lookup for {digest}: {e}"))?;
                    if local_directory.is_some() {
                        known_directories.insert(*digest);
                        continue;
                    }
                    for child in children.iter().rev() {
                        pending_nodes.push(child);
                    }
                }
                DeltaArtifactNodeWire::Blob { digest, chunks, .. } => {
                    let has_blob = self
                        .blob_service
                        .has(digest)
                        .await
                        .map_err(|e| format!("blob presence lookup for {digest}: {e}"))?;
                    if has_blob {
                        known_blobs.insert(*digest);
                        continue;
                    }
                    for chunk in chunks {
                        let has_chunk = self
                            .blob_service
                            .has(&chunk.digest)
                            .await
                            .map_err(|e| format!("chunk presence lookup for {}: {e}", chunk.digest))?;
                        if has_chunk {
                            known_chunks.insert(chunk.digest);
                        }
                    }
                }
                DeltaArtifactNodeWire::Symlink { .. } => {}
            }
        }
        Ok(())
    }

    pub(super) async fn build_receiver_has_set_for_candidate(
        &mut self,
        candidate: &DeltaCandidateResponseWire,
    ) -> Result<DeltaReceiverHasSetWire, String> {
        if candidate.sender.store_prefix != self.store_dir {
            return Err(format!(
                "store prefix mismatch: sender={} receiver={}",
                candidate.sender.store_prefix, self.store_dir
            ));
        }

        let mut known_outputs = HashSet::<String>::new();
        let mut known_directories = HashSet::<snix_castore::B3Digest>::new();
        let mut known_blobs = HashSet::<snix_castore::B3Digest>::new();
        let mut known_chunks = HashSet::<snix_castore::B3Digest>::new();

        for output in &candidate.sender.outputs {
            if self.local_output_matches_candidate(&output.output_id).await? {
                known_outputs.insert(output.output_id.clone());
                continue;
            }
            self.collect_known_receiver_content(
                &output.root,
                &mut known_directories,
                &mut known_blobs,
                &mut known_chunks,
            )
            .await?;
        }

        let mut known_outputs: Vec<String> = known_outputs.into_iter().collect();
        known_outputs.sort();
        let mut known_directories: Vec<snix_castore::B3Digest> = known_directories.into_iter().collect();
        known_directories.sort_by_key(|digest| digest.to_string());
        let mut known_blobs: Vec<snix_castore::B3Digest> = known_blobs.into_iter().collect();
        known_blobs.sort_by_key(|digest| digest.to_string());
        let mut known_chunks: Vec<snix_castore::B3Digest> = known_chunks.into_iter().collect();
        known_chunks.sort_by_key(|digest| digest.to_string());

        Ok(DeltaReceiverHasSetWire {
            manifest: DeltaReceiverManifestWire {
                store_prefix: self.store_dir.clone(),
                known_outputs,
                known_directories,
                known_blobs,
                known_chunks,
            },
        })
    }

    pub(super) async fn content_bytes_for_node(&self, node: &Node) -> Result<u64, Error> {
        let mut total_bytes = 0u64;
        let mut pending_nodes = vec![node.clone()];
        while let Some(next_node) = pending_nodes.pop() {
            match next_node {
                Node::File { size, .. } => {
                    total_bytes = total_bytes.saturating_add(size);
                }
                Node::Symlink { .. } => {}
                Node::Directory { digest, .. } => {
                    let directory = self
                        .directory_service
                        .get(&digest)
                        .await
                        .map_err(|e| Error::DirectoryService(format!("loading directory {digest}: {e}")))?
                        .ok_or_else(|| Error::DirectoryService(format!("directory not found: {digest}")))?;
                    for (_name, child) in directory.nodes() {
                        pending_nodes.push(child.clone());
                    }
                }
            }
        }
        Ok(total_bytes)
    }

    pub(super) async fn write_blob_with_expected_digest(
        &self,
        expected_digest: &snix_castore::B3Digest,
        bytes: &[u8],
    ) -> Result<(), String> {
        let mut writer = self.blob_service.open_write().await;
        writer.write_all(bytes).await.map_err(|e| format!("writing blob {expected_digest}: {e}"))?;
        let written_digest =
            writer.close().await.map_err(|e| format!("closing blob writer for {expected_digest}: {e}"))?;
        if written_digest != *expected_digest {
            return Err(format!("delta blob digest mismatch: expected {expected_digest}, got {written_digest}"));
        }
        Ok(())
    }

    pub(super) async fn read_blob_by_digest(&self, digest: &snix_castore::B3Digest) -> Result<Option<Vec<u8>>, String> {
        let Some(mut reader) =
            self.blob_service.open_read(digest).await.map_err(|e| format!("opening blob {digest}: {e}"))?
        else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.map_err(|e| format!("reading blob {digest}: {e}"))?;
        Ok(Some(bytes))
    }

    pub(super) async fn apply_delta_transfer_frames(
        &self,
        frames: Vec<DeltaTransferFrameWire>,
    ) -> Result<AppliedDeltaStreamWire, String> {
        let mut final_path_info = None;
        let mut chunk_frames_by_parent = HashMap::<snix_castore::B3Digest, BTreeMap<u32, AppliedDeltaChunkWire>>::new();
        let mut blob_frames = 0u32;
        let mut chunk_frames = 0u32;
        let mut transferred_bytes = 0u64;

        for frame in frames {
            match frame {
                DeltaTransferFrameWire::Blob { digest, bytes } => {
                    self.write_blob_with_expected_digest(&digest, &bytes).await?;
                    transferred_bytes = transferred_bytes.saturating_add(bytes.len() as u64);
                    blob_frames = blob_frames.saturating_add(1);
                }
                DeltaTransferFrameWire::Chunk {
                    parent_digest,
                    chunk_digest,
                    chunk_index,
                    bytes,
                } => {
                    self.write_blob_with_expected_digest(&chunk_digest, &bytes).await?;
                    transferred_bytes = transferred_bytes.saturating_add(bytes.len() as u64);
                    let previous = chunk_frames_by_parent.entry(parent_digest).or_default().insert(
                        chunk_index,
                        AppliedDeltaChunkWire {
                            digest: chunk_digest,
                            chunk_index,
                        },
                    );
                    if previous.is_some() {
                        return Err(format!(
                            "duplicate chunk frame for parent {} index {}",
                            parent_digest, chunk_index
                        ));
                    }
                    chunk_frames = chunk_frames.saturating_add(1);
                }
                DeltaTransferFrameWire::FinalPathInfo { path_info } => {
                    if final_path_info.replace(path_info).is_some() {
                        return Err("delta stream carried multiple final PathInfo frames".to_string());
                    }
                }
            }
        }

        let final_path_info = final_path_info.ok_or_else(|| "delta stream ended without final PathInfo".to_string())?;
        Ok(AppliedDeltaStreamWire {
            final_path_info,
            chunk_frames_by_parent,
            blob_frames,
            chunk_frames,
            transferred_bytes,
        })
    }

    pub(super) fn requested_candidate_root<'a>(
        &'a self,
        candidate: &'a DeltaCandidateResponseWire,
        output_path: &StorePath<String>,
    ) -> Result<&'a DeltaArtifactNodeWire, String> {
        let requested_logical_path = output_path.to_absolute_path_with_prefix(&self.store_dir);
        candidate
            .sender
            .outputs
            .iter()
            .find(|output| output.output_id == requested_logical_path)
            .map(|output| &output.root)
            .ok_or_else(|| format!("delta candidate missing requested output {requested_logical_path}"))
    }

    pub(super) fn ensure_delta_root_matches_pathinfo(
        &self,
        root: &DeltaArtifactNodeWire,
        path_info: &PathInfo,
    ) -> Result<(), String> {
        match (root, &path_info.node) {
            (
                DeltaArtifactNodeWire::Directory { digest, .. },
                Node::Directory {
                    digest: node_digest, ..
                },
            ) if digest == node_digest => Ok(()),
            (
                DeltaArtifactNodeWire::Blob { digest, size_bytes, .. },
                Node::File {
                    digest: node_digest,
                    size,
                    ..
                },
            ) if digest == node_digest && size_bytes == size => Ok(()),
            (DeltaArtifactNodeWire::Symlink { target }, Node::Symlink { target: node_target })
                if target.as_bytes() == node_target.as_ref() =>
            {
                Ok(())
            }
            _ => Err(format!("delta final PathInfo node mismatch for {}", path_info.store_path)),
        }
    }

    pub(super) async fn ensure_directory_closure_available(
        &self,
        root_digest: &snix_castore::B3Digest,
    ) -> Result<(), String> {
        let mut pending = vec![*root_digest];
        let mut seen = HashSet::<snix_castore::B3Digest>::new();
        while let Some(directory_digest) = pending.pop() {
            if !seen.insert(directory_digest) {
                continue;
            }
            let directory = self
                .directory_service
                .get(&directory_digest)
                .await
                .map_err(|e| format!("loading directory {directory_digest}: {e}"))?
                .ok_or_else(|| {
                    format!(
                        "delta directory {} missing locally; wire format lacks directory entry names",
                        directory_digest
                    )
                })?;
            for (_name, child) in directory.nodes() {
                match child {
                    Node::Directory { digest, .. } => pending.push(*digest),
                    Node::File { digest, .. } => {
                        let has_blob =
                            self.blob_service.has(digest).await.map_err(|e| format!("checking blob {digest}: {e}"))?;
                        if !has_blob {
                            return Err(format!("delta directory closure missing blob {digest}"));
                        }
                    }
                    Node::Symlink { .. } => {}
                }
            }
        }
        Ok(())
    }

    pub(super) async fn materialize_chunked_blob_from_local_content(
        &self,
        blob_digest: &snix_castore::B3Digest,
        size_bytes: u64,
        chunks: &[DeltaChunkRefWire],
        applied: &AppliedDeltaStreamWire,
    ) -> Result<(), String> {
        if let Some(streamed_chunks) = applied.chunk_frames_by_parent.get(blob_digest) {
            if streamed_chunks.len() > chunks.len() {
                return Err(format!(
                    "delta stream advertised too many chunks for blob {}: {} > {}",
                    blob_digest,
                    streamed_chunks.len(),
                    chunks.len()
                ));
            }
            for chunk in streamed_chunks.values() {
                let chunk_idx = usize::try_from(chunk.chunk_index)
                    .map_err(|_| format!("chunk index {} overflows usize", chunk.chunk_index))?;
                let expected_chunk = chunks.get(chunk_idx).ok_or_else(|| {
                    format!("delta stream chunk index {} out of range for blob {}", chunk.chunk_index, blob_digest)
                })?;
                if expected_chunk.digest != chunk.digest {
                    return Err(format!(
                        "delta stream chunk digest mismatch for blob {} index {}",
                        blob_digest, chunk.chunk_index
                    ));
                }
            }
        }

        let capacity_bytes = usize::try_from(size_bytes)
            .map_err(|_| format!("blob {} too large to materialize: {} bytes", blob_digest, size_bytes))?;
        let mut bytes = Vec::with_capacity(capacity_bytes);
        for chunk in chunks {
            let chunk_bytes = self
                .read_blob_by_digest(&chunk.digest)
                .await?
                .ok_or_else(|| format!("delta blob {} missing chunk {}", blob_digest, chunk.digest))?;
            let expected_len = usize::try_from(chunk.size_bytes)
                .map_err(|_| format!("chunk {} too large to materialize", chunk.digest))?;
            if chunk_bytes.len() != expected_len {
                return Err(format!(
                    "delta chunk size mismatch for {}: expected {}, got {}",
                    chunk.digest,
                    chunk.size_bytes,
                    chunk_bytes.len()
                ));
            }
            bytes.extend_from_slice(&chunk_bytes);
        }
        if bytes.len() != capacity_bytes {
            return Err(format!(
                "delta blob size mismatch for {}: expected {}, got {}",
                blob_digest,
                size_bytes,
                bytes.len()
            ));
        }
        self.write_blob_with_expected_digest(blob_digest, &bytes).await
    }

    pub(super) async fn reconstruct_delta_output_node(
        &self,
        root: &DeltaArtifactNodeWire,
        applied: &AppliedDeltaStreamWire,
    ) -> Result<Node, String> {
        self.ensure_delta_root_matches_pathinfo(root, &applied.final_path_info)?;

        match (&applied.final_path_info.node, root) {
            (
                node @ Node::File {
                    digest,
                    size,
                    executable: _,
                },
                DeltaArtifactNodeWire::Blob {
                    digest: root_digest,
                    size_bytes,
                    chunks,
                },
            ) => {
                if digest != root_digest {
                    return Err(format!("delta blob digest mismatch for {}", applied.final_path_info.store_path));
                }
                if size != size_bytes {
                    return Err(format!("delta blob size mismatch for {}", applied.final_path_info.store_path));
                }
                let has_blob =
                    self.blob_service.has(digest).await.map_err(|e| format!("checking blob {digest}: {e}"))?;
                if !has_blob {
                    if chunks.is_empty() {
                        return Err(format!("delta stream missing full blob {}", digest));
                    }
                    self.materialize_chunked_blob_from_local_content(digest, *size, chunks, applied).await?;
                }
                Ok(node.clone())
            }
            (
                node @ Node::Directory { digest, size },
                DeltaArtifactNodeWire::Directory {
                    digest: root_digest, ..
                },
            ) => {
                if digest != root_digest {
                    return Err(format!("delta directory digest mismatch for {}", applied.final_path_info.store_path));
                }
                self.ensure_directory_closure_available(digest).await?;
                let directory = self
                    .directory_service
                    .get(digest)
                    .await
                    .map_err(|e| format!("loading directory {digest}: {e}"))?
                    .ok_or_else(|| format!("delta directory {} missing locally", digest))?;
                if directory.size() != *size {
                    return Err(format!(
                        "delta directory size mismatch for {}: expected {}, got {}",
                        digest,
                        size,
                        directory.size()
                    ));
                }
                Ok(node.clone())
            }
            (node @ Node::Symlink { .. }, DeltaArtifactNodeWire::Symlink { .. }) => Ok(node.clone()),
            _ => Err(format!("delta root kind mismatch for {}", applied.final_path_info.store_path)),
        }
    }

    pub(super) fn delta_content_bytes(root: &DeltaArtifactNodeWire) -> u64 {
        match root {
            DeltaArtifactNodeWire::Directory { children, .. } => {
                children.iter().fold(0u64, |total, child| total.saturating_add(Self::delta_content_bytes(child)))
            }
            DeltaArtifactNodeWire::Blob { size_bytes, .. } => *size_bytes,
            DeltaArtifactNodeWire::Symlink { .. } => 0,
        }
    }

    pub(super) fn effective_remote_trust_keys(&self) -> &[VerifyingKey] {
        if self.admission_trusted_public_keys.is_empty() {
            &self.remote_trusted_public_keys
        } else {
            &self.admission_trusted_public_keys
        }
    }

    pub(super) fn verify_remote_admission(&self, path_info: &PathInfo) -> Result<(), String> {
        if self.trust_unsigned_admission {
            return Ok(());
        }
        let trusted_keys = self.effective_remote_trust_keys();
        if trusted_keys.is_empty() {
            return Err(format!("remote PathInfo for {} has no effective trusted keys", path_info.store_path));
        }
        if path_info.signatures.is_empty() {
            return Err(format!("remote PathInfo for {} had no signatures", path_info.store_path));
        }
        let fingerprint = compute_pathinfo_fingerprint(path_info, &self.store_dir);
        let is_trusted = path_info.signatures.iter().any(|signature| {
            let signature_ref = signature.as_ref();
            trusted_keys.iter().any(|key| key.verify(&fingerprint, &signature_ref))
        });
        if is_trusted {
            Ok(())
        } else {
            Err(format!(
                "remote PathInfo signatures for {} did not match the effective trusted keys",
                path_info.store_path
            ))
        }
    }

    pub(super) fn verify_delta_pathinfo_trusted(&self, path_info: &PathInfo) -> Result<(), String> {
        self.verify_remote_admission(path_info)
    }

    pub(super) async fn attempt_delta_candidate_negotiation(
        &mut self,
        output_path: &StorePath<String>,
        output_name: &str,
        capability: &DeltaCapabilityAdvertisementWire,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> DeltaAttemptResult {
        let Some(cache_url) = self.remote_cache_urls.first().cloned() else {
            return DeltaAttemptResult::Fallback {
                reason: "cache_url_missing".to_string(),
            };
        };

        let client = match self.ensure_remote_delta_http_client() {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta candidate client setup failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_client_setup_failed".to_string(),
                };
            }
        };

        let candidate_url = match resolve_same_authority_endpoint_url(&cache_url, &capability.endpoints.candidate_path)
        {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta candidate endpoint invalid, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_endpoint_invalid".to_string(),
                };
            }
        };

        let request = DeltaCandidateRequestWire {
            logical_path: output_path.to_absolute_path_with_prefix(&self.store_dir),
            output_name: output_name.to_string(),
            client_offer: DeltaNegotiationOfferWire::protocol_v1(),
        };

        let response = match client.post(candidate_url.clone()).json(&request).send().await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta candidate negotiation failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_request_failed".to_string(),
                };
            }
        };

        if !response.status().is_success() {
            if response.status() == StatusCode::NOT_FOUND || response.status() == StatusCode::FORBIDDEN {
                trace_info!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    candidate = %candidate_url,
                    status = %response.status(),
                    "delta candidate endpoint unavailable, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_endpoint_unavailable".to_string(),
                };
            }
            tracing::warn!(
                path = %output_path,
                output = %output_name,
                cache = %cache_url,
                candidate = %candidate_url,
                status = %response.status(),
                "delta candidate negotiation returned unexpected status, using full-artifact substitution"
            );
            return DeltaAttemptResult::Fallback {
                reason: "candidate_status_unexpected".to_string(),
            };
        }

        let candidate = match response.json::<DeltaCandidateResponseWire>().await {
            Ok(candidate) => candidate,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    candidate = %candidate_url,
                    err = %err,
                    "delta candidate response was invalid JSON, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_json_invalid".to_string(),
                };
            }
        };
        if candidate.output_name != output_name {
            tracing::warn!(
                path = %output_path,
                requested_output = %output_name,
                candidate_output = %candidate.output_name,
                cache = %cache_url,
                candidate = %candidate_url,
                "delta candidate response output name mismatch, using full-artifact substitution"
            );
            return DeltaAttemptResult::Fallback {
                reason: "candidate_output_name_mismatch".to_string(),
            };
        }

        let has_set = match self.build_receiver_has_set_for_candidate(&candidate).await {
            Ok(has_set) => has_set,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    candidate = %candidate_url,
                    err = %err,
                    "building receiver delta manifest failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "receiver_manifest_failed".to_string(),
                };
            }
        };

        let has_set_url = match resolve_same_authority_endpoint_url(&cache_url, &capability.endpoints.has_set_path) {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta has-set endpoint invalid, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "has_set_endpoint_invalid".to_string(),
                };
            }
        };

        let has_set_response = match client.post(has_set_url.clone()).json(&has_set).send().await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    has_set = %has_set_url,
                    err = %err,
                    "delta has-set POST failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "has_set_request_failed".to_string(),
                };
            }
        };

        if !has_set_response.status().is_success() {
            if has_set_response.status() == StatusCode::NOT_FOUND || has_set_response.status() == StatusCode::FORBIDDEN
            {
                trace_info!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    has_set = %has_set_url,
                    status = %has_set_response.status(),
                    "delta has-set endpoint unavailable, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "has_set_endpoint_unavailable".to_string(),
                };
            }
            tracing::warn!(
                path = %output_path,
                output = %output_name,
                cache = %cache_url,
                has_set = %has_set_url,
                status = %has_set_response.status(),
                "delta has-set POST returned unexpected status, using full-artifact substitution"
            );
            return DeltaAttemptResult::Fallback {
                reason: "has_set_status_unexpected".to_string(),
            };
        }

        let stream_url = match resolve_same_authority_endpoint_url(&cache_url, &capability.endpoints.stream_path) {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta stream endpoint invalid, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "stream_endpoint_invalid".to_string(),
                };
            }
        };
        let stream_request = DeltaStreamRequestWire {
            session_id: candidate.session_id.clone(),
        };
        let stream_response = match client.post(stream_url.clone()).json(&stream_request).send().await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    stream = %stream_url,
                    err = %err,
                    "delta stream request failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "stream_request_failed".to_string(),
                };
            }
        };

        if !stream_response.status().is_success() {
            if stream_response.status() == StatusCode::NOT_FOUND || stream_response.status() == StatusCode::FORBIDDEN {
                trace_info!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    stream = %stream_url,
                    status = %stream_response.status(),
                    "delta stream endpoint unavailable, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "stream_endpoint_unavailable".to_string(),
                };
            }
            tracing::warn!(
                path = %output_path,
                output = %output_name,
                cache = %cache_url,
                stream = %stream_url,
                status = %stream_response.status(),
                "delta stream request returned unexpected status, using full-artifact substitution"
            );
            return DeltaAttemptResult::Fallback {
                reason: "stream_status_unexpected".to_string(),
            };
        }

        let stream_frames = match decode_delta_transfer_frames(stream_response).await {
            Ok(frames) => frames,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    stream = %stream_url,
                    err = %err,
                    "delta stream decode failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "stream_decode_failed".to_string(),
                };
            }
        };
        let applied = match self.apply_delta_transfer_frames(stream_frames).await {
            Ok(applied) => applied,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    stream = %stream_url,
                    err = %err,
                    "delta stream application failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "stream_application_failed".to_string(),
                };
            }
        };
        let root = match self.requested_candidate_root(&candidate, output_path) {
            Ok(root) => root,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    candidate = %candidate_url,
                    err = %err,
                    "delta candidate root lookup failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "candidate_root_missing".to_string(),
                };
            }
        };
        let total_content_bytes = Self::delta_content_bytes(root);
        let final_node = match self.reconstruct_delta_output_node(root, &applied).await {
            Ok(node) => node,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    stream = %stream_url,
                    err = %err,
                    "delta reconstruction failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "delta_reconstruction_failed".to_string(),
                };
            }
        };
        if let Err(err) = self.verify_delta_pathinfo_trusted(&applied.final_path_info) {
            tracing::warn!(
                path = %output_path,
                output = %output_name,
                cache = %cache_url,
                stream = %stream_url,
                err = %err,
                "delta final PathInfo was untrusted, using full-artifact substitution"
            );
            return DeltaAttemptResult::Fallback {
                reason: "delta_pathinfo_untrusted".to_string(),
            };
        }

        let path_info = match self
            .persist_and_export_signed_output(PersistOutputRequest {
                output_name,
                output_path,
                path_info: applied.final_path_info.clone(),
                final_node,
                provenance: None,
                is_root,
                root_source,
            })
            .await
        {
            Ok(path_info) => path_info,
            Err(err) => {
                tracing::warn!(
                    path = %output_path,
                    output = %output_name,
                    cache = %cache_url,
                    err = %err,
                    "delta final acceptance failed, using full-artifact substitution"
                );
                return DeltaAttemptResult::Fallback {
                    reason: "delta_acceptance_failed".to_string(),
                };
            }
        };

        trace_info!(
            path = %output_path,
            output = %output_name,
            cache = %cache_url,
            candidate = %candidate_url,
            has_set = %has_set_url,
            stream = %stream_url,
            session = %candidate.session_id,
            blob_frames = applied.blob_frames,
            chunk_frames = applied.chunk_frames,
            transferred_bytes = applied.transferred_bytes,
            reused_bytes = total_content_bytes.saturating_sub(applied.transferred_bytes),
            "delta substitution accepted"
        );
        DeltaAttemptResult::Accepted {
            path_info: Box::new(path_info),
            report: OutputSubstitutionReport {
                mode: OutputSubstitutionMode::Delta,
                transferred_bytes: applied.transferred_bytes,
                reused_bytes: total_content_bytes.saturating_sub(applied.transferred_bytes),
                metadata_reused: false,
                fallback_reason: None,
            },
        }
    }

    /// Try to fetch a single output from the remote binary cache.
    ///
    /// On hit: persists PathInfo locally (write-through), caches the
    /// output node, and returns the PathInfo.
    /// Tries the primary remote cache first, then falls back through
    /// any additional configured URLs in configured priority order.
    /// r[impl cache_substitution.ordered_substituters]
    pub async fn try_substitute_remote(
        &mut self,
        digest: [u8; DIGEST_SIZE],
        output_path: &StorePath<String>,
        output_name: &str,
        is_root: bool,
        root_source: Option<GcRootSource>,
    ) -> Result<Option<PathInfo>, Error> {
        assert!(!output_name.is_empty(), "output_name must not be empty");
        if digest != *output_path.digest() {
            return Err(Error::Cache(format!("remote-substitution-request-digest-mismatch: output {output_path}")));
        }
        let request = RemoteSubstitutionRequest {
            digest,
            output_path,
            output_name,
            is_root,
            root_source: root_source.map(GcRootSource::for_remote_result),
        };

        // Try the primary remote PathInfo service (built from the first URL).
        if let Some(primary) = &self.remote_pathinfo.clone() {
            let result = self.try_substitute_remote_from_service(primary.as_ref(), request).await?;
            if result.is_some() {
                return Ok(result);
            }
        }

        // Iterate through remaining configured URLs as fallbacks.
        // Delta capability probing is skipped for fallback URLs.
        if self.remote_cache_urls.len() > 1 {
            for fallback_idx in 1..self.remote_cache_urls.len() {
                let url_str = self.remote_cache_urls[fallback_idx].as_str().to_string();
                let Ok(fallback_svc) = build_remote_pathinfo(RemotePathInfoOptions {
                    cache_url: &url_str,
                    lease: self.remote_source_leases[fallback_idx].clone(),
                    store_dir: &self.store_dir,
                    blob_service: self.blob_service.clone(),
                    directory_service: self.directory_service.clone(),
                }) else {
                    tracing::warn!(
                        url = %url_str,
                        "failed to build fallback remote cache PathInfo service, skipping"
                    );
                    continue;
                };
                let result = self.try_substitute_remote_fallback(fallback_svc.as_ref(), request).await?;
                if result.is_some() {
                    return Ok(result);
                }
            }
        }

        Ok(None)
    }

    /// Attempt substitution through a single remote PathInfo service
    /// with full delta capability probing (primary cache path).
    pub(super) async fn try_substitute_remote_from_service(
        &mut self,
        remote: &dyn PathInfoService,
        request: RemoteSubstitutionRequest<'_>,
    ) -> Result<Option<PathInfo>, Error> {
        self.probe_remote_delta_capability_if_needed(request.output_path, request.output_name).await;

        let delta_capability = match self.remote_delta_capability.clone() {
            Some(RemoteDeltaCapability::Supported(capability)) => Some(capability),
            Some(RemoteDeltaCapability::Unsupported) | None => None,
        };
        let mut delta_fallback_reason = None;
        if let Some(capability) = delta_capability.as_ref() {
            match self
                .attempt_delta_candidate_negotiation(
                    request.output_path,
                    request.output_name,
                    capability,
                    request.is_root,
                    request.root_source,
                )
                .await
            {
                DeltaAttemptResult::Accepted { path_info, report } => {
                    self.record_output_substitution_report(request.output_path, report);
                    return Ok(Some(*path_info));
                }
                DeltaAttemptResult::Fallback { reason } => {
                    delta_fallback_reason = Some(reason);
                }
            }
        }

        self.try_substitute_remote_fetch(remote, request, delta_fallback_reason).await
    }

    /// Attempt substitution through a remote PathInfo service without
    /// delta capability probing (fallback cache path).
    pub(super) async fn try_substitute_remote_fallback(
        &mut self,
        remote: &dyn PathInfoService,
        request: RemoteSubstitutionRequest<'_>,
    ) -> Result<Option<PathInfo>, Error> {
        self.try_substitute_remote_fetch(remote, request, None).await
    }

    /// Core NAR-fetch substitution for a single remote PathInfo service.
    ///
    /// Consults the advisory metadata cache before the remote probe:
    /// - Fresh Narinfo entry → proceed, preserving metadata_reused flag.
    /// - Fresh NegativeMiss entry → skip (return None without network call).
    /// - No entry (or stale/expired) → normal live probe.
    ///
    /// Records the result (hit or miss) in the cache after completing.
    ///
    /// r[impl cache_substitution.remote_metadata_cache]
    pub(super) async fn try_substitute_remote_fetch(
        &mut self,
        remote: &dyn PathInfoService,
        request: RemoteSubstitutionRequest<'_>,
        delta_fallback_reason: Option<String>,
    ) -> Result<Option<PathInfo>, Error> {
        // Build a metadata cache key for this cache identity + output.
        // Trust-policy digest is omitted (advisory-only; final verification
        // handles trust separately).
        let cache_url = self.remote_cache_urls.first().map(|url| url.as_str().to_string()).unwrap_or_default();
        let output_digest_hex = request.digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();

        let meta_key = metadata_cache_key(MetadataCacheKeyInput {
            cache_identity: &cache_url,
            trust_policy_digest: "", // advisory only; final verification owns trust
            store_prefix: &self.store_dir,
            output_digest: &output_digest_hex,
            metadata_class: MetadataClass::Narinfo,
        });
        let miss_key = metadata_cache_key(MetadataCacheKeyInput {
            cache_identity: &cache_url,
            trust_policy_digest: "", // advisory only; final verification owns trust
            store_prefix: &self.store_dir,
            output_digest: &output_digest_hex,
            metadata_class: MetadataClass::NegativeMiss,
        });

        let now_secs = advisory_metadata_time_now_secs()?;

        // Check negative miss cache first.
        if let Some(entry) = self.advisory_metadata_cache.get(&miss_key) {
            let validity = check_metadata_validity(entry, &miss_key, now_secs, RefreshPolicy::Normal);
            if validity.is_reusable() {
                tracing::debug!(
                    cache = %cache_url,
                    path = %request.output_path,
                    "advisory metadata: negative miss (skipping remote probe)"
                );
                return Ok(None);
            }
        }

        // Check positive narinfo cache.
        let mut is_metadata_reused = false;
        if let Some(entry) = self.advisory_metadata_cache.get(&meta_key) {
            let validity = check_metadata_validity(entry, &meta_key, now_secs, RefreshPolicy::Normal);
            if validity.is_reusable() {
                is_metadata_reused = true;
                tracing::debug!(
                    cache = %cache_url,
                    path = %request.output_path,
                    "advisory metadata: narinfo known (reusing cached probe)"
                );
            }
        }

        match remote.get(request.digest).await {
            Ok(Some(remote_pi)) => {
                // r[impl cache_substitution.requested_path_identity]
                require_requested_path_identity(request.digest, request.output_path, &remote_pi)
                    .map_err(Error::Cache)?;
                if let Err(error) = self.verify_remote_admission(&remote_pi) {
                    tracing::warn!(
                        path = %request.output_path,
                        output = %request.output_name,
                        cache = %cache_url,
                        err = %error,
                        "rejected remote substitution before authoritative publication"
                    );
                    return Ok(None);
                }
                trace_info!(
                    path = %request.output_path,
                    output = %request.output_name,
                    "substituting from remote cache"
                );

                self.pathinfo_service
                    .put(remote_pi.clone())
                    .await
                    .map_err(|e| Error::Cache(format!("persisting substituted PathInfo: {e}")))?;
                persist_artifact_attestation(&self.state_dir, &self.store_dir, &remote_pi, request.output_name, None)
                    .await?;

                let transferred_bytes = match self.content_bytes_for_node(&remote_pi.node).await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        tracing::warn!(
                            path = %request.output_path,
                            output = %request.output_name,
                            err = %err,
                            "could not derive full substitution content-byte count from local castore; falling back to PathInfo.nar_size"
                        );
                        remote_pi.nar_size
                    }
                };
                self.record_output_substitution_report(request.output_path, OutputSubstitutionReport {
                    mode: OutputSubstitutionMode::Full,
                    transferred_bytes,
                    reused_bytes: 0,
                    fallback_reason: delta_fallback_reason,
                    metadata_reused: is_metadata_reused,
                });
                self.output_nodes.insert(request.output_path.clone(), remote_pi.node.clone());
                self.built_outputs
                    .insert(request.output_path.to_absolute_path_with_prefix(&self.output_dir_str), remote_pi.clone());
                self.export_output_if_needed(request.output_path, &remote_pi.node, request.is_root).await?;
                if request.is_root
                    && let Some(source) = request.root_source
                {
                    self.register_retained_root(request.output_path, source).await?;
                }

                // Record successful hit in advisory cache (if metadata was not
                // already known, or to refresh the entry).
                if !is_metadata_reused {
                    let hit_entry = new_metadata_entry(meta_key, now_secs, "substituted".to_string());
                    self.advisory_metadata_cache.put(hit_entry);
                    self.advisory_metadata_cache.save(&self.state_dir);
                }

                Ok(Some(remote_pi))
            }
            Ok(None) => {
                // Record negative miss in advisory cache.
                let miss_entry = new_metadata_entry(miss_key, now_secs, "not found".to_string());
                self.advisory_metadata_cache.put(miss_entry);
                self.advisory_metadata_cache.save(&self.state_dir);
                Ok(None)
            }
            Err(e) => {
                tracing::warn!(
                    path = %request.output_path,
                    err = %e,
                    "remote cache query failed, building locally"
                );
                Ok(None)
            }
        }
    }
}

pub(super) fn normalized_cache_base_url(cache_url: &Url) -> Url {
    assert!(cache_url.has_host(), "cache_url must include a host");
    let mut base = cache_url.clone();
    base.set_query(None);
    base.set_fragment(None);
    let mut normalized_path = base.path().to_string();
    if !normalized_path.ends_with('/') {
        normalized_path.push('/');
    }
    base.set_path(&normalized_path);
    base
}

pub(super) fn same_cache_authority(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

pub(super) fn resolve_same_authority_endpoint_url(cache_url: &Url, endpoint: &str) -> Result<Url, String> {
    if endpoint.is_empty() {
        return Err("delta endpoint must not be empty".to_string());
    }

    let resolved = match Url::parse(endpoint) {
        Ok(url) => url,
        Err(url::ParseError::RelativeUrlWithoutBase) => normalized_cache_base_url(cache_url)
            .join(endpoint)
            .map_err(|e| format!("joining delta endpoint URL: {e}"))?,
        Err(e) => return Err(format!("parsing delta endpoint URL: {e}")),
    };

    if !same_cache_authority(cache_url, &resolved) {
        return Err(format!("delta endpoint crosses cache authority: {resolved}"));
    }

    Ok(resolved)
}

pub(super) fn delta_capability_url(cache_url: &Url) -> Result<Url, String> {
    resolve_same_authority_endpoint_url(cache_url, "delta/capabilities")
}

pub(super) fn validate_delta_capability_advertisement(
    cache_url: &Url,
    advertisement: &DeltaCapabilityAdvertisementWire,
) -> Result<(), String> {
    if advertisement.supported_versions.is_empty() {
        return Err("delta capability advertisement must include at least one version".to_string());
    }
    if advertisement.supported_chunk_profiles.is_empty() {
        return Err("delta capability advertisement must include at least one chunk profile".to_string());
    }

    let endpoints = &advertisement.endpoints;
    let _ = resolve_same_authority_endpoint_url(cache_url, &endpoints.capability_path)?;
    let _ = resolve_same_authority_endpoint_url(cache_url, &endpoints.candidate_path)?;
    let _ = resolve_same_authority_endpoint_url(cache_url, &endpoints.has_set_path)?;
    let _ = resolve_same_authority_endpoint_url(cache_url, &endpoints.stream_path)?;
    Ok(())
}

pub(super) fn build_delta_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_millis(DELTA_CAPABILITY_TIMEOUT_MS))
        .build()
        .map_err(|e| format!("building delta capability client: {e}"))
}

pub(super) async fn decode_delta_transfer_frames(
    response: reqwest::Response,
) -> Result<Vec<DeltaTransferFrameWire>, String> {
    const MAX_FRAME_COUNT: usize = 100_000;

    const MAX_STREAM_CHUNKS: usize = 10_000_000;
    let mut frames = Vec::<DeltaTransferFrameWire>::with_capacity(256);
    let mut buffered = Vec::<u8>::with_capacity(4096);
    let mut stream = response.bytes_stream();

    for _ in 0..MAX_STREAM_CHUNKS {
        let Some(chunk_result) = stream.next().await else { break };
        let chunk = chunk_result.map_err(|e| format!("reading delta stream chunk: {e}"))?;
        buffered.extend_from_slice(&chunk);

        while let Some(line_end) = buffered.iter().position(|byte| *byte == b'\n') {
            let mut line = buffered.drain(..=line_end).collect::<Vec<u8>>();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            let frame = serde_json::from_slice::<DeltaTransferFrameWire>(&line)
                .map_err(|e| format!("decoding delta stream frame: {e}"))?;
            frames.push(frame);
            assert!(frames.len() <= MAX_FRAME_COUNT, "delta transfer frame count exceeded {MAX_FRAME_COUNT}");
        }
    }

    if !buffered.is_empty() {
        let frame = serde_json::from_slice::<DeltaTransferFrameWire>(&buffered)
            .map_err(|e| format!("decoding trailing delta stream frame: {e}"))?;
        frames.push(frame);
    }
    assert!(frames.len() <= MAX_FRAME_COUNT, "final delta transfer frame count exceeded {MAX_FRAME_COUNT}");

    Ok(frames)
}

pub(super) async fn probe_remote_delta_capability(
    client: &reqwest::Client,
    cache_url: &Url,
) -> Result<RemoteDeltaCapability, String> {
    assert!(!cache_url.as_str().is_empty(), "cache_url must not be empty");
    let is_http_scheme = matches!(cache_url.scheme(), "http" | "https");
    assert!(is_http_scheme, "cache_url must use http or https scheme");

    let capability_url = delta_capability_url(cache_url)?;
    let response = client
        .get(capability_url)
        .send()
        .await
        .map_err(|e| format!("requesting delta capability endpoint: {e}"))?;

    if response.status().is_success() {
        let advertisement = response
            .json::<DeltaCapabilityAdvertisementWire>()
            .await
            .map_err(|e| format!("decoding delta capability advertisement: {e}"))?;
        validate_delta_capability_advertisement(cache_url, &advertisement)?;
        return Ok(RemoteDeltaCapability::Supported(advertisement));
    }
    if response.status() == StatusCode::NOT_FOUND || response.status() == StatusCode::FORBIDDEN {
        return Ok(RemoteDeltaCapability::Unsupported);
    }

    Err(format!("delta capability endpoint returned {}", response.status()))
}
