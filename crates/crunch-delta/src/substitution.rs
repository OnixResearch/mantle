use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;

use crunch_store::persist_artifact_attestation;
use futures::StreamExt as _;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::narinfo::fingerprint;
use nix_compat::store_path::StorePathRef;
use snix_castore::B3Digest;
use snix_castore::Node;
use snix_store::path_info::PathInfo;

use crate::BaseRelativeBlobEntry;
use crate::BaseRelativeManifestV2;
use crate::BenchCase;
use crate::ChunkProfileWire;
use crate::ClosureFixture;
use crate::ManifestError;
use crate::NegotiatedProtocol;
use crate::NegotiationError;
use crate::NegotiationOffer;
use crate::OutputFixture;
use crate::PlannedRangeKind;
use crate::ReceiverManifest;
use crate::StaticHttpBlobSource;
use crate::StaticHttpBlobStrategy;
use crate::StaticHttpFallbackSource;
use crate::StaticHttpFetchLimits;
use crate::StaticHttpFetchPlan;
use crate::ZstdPatchCoreError;
use crate::ZstdPatchError;
use crate::ZstdPatchLimits;
use crate::blake3_digest;
use crate::build_receiver_manifest;
use crate::chunk_profile_wire_v1;
use crate::model::b3_digest_from_delta;
use crate::model::closure_full_transfer_bytes;
use crate::model::manifest_has_known_blob;
use crate::model::manifest_has_known_chunk;
use crate::model::manifest_has_known_directory;
use crate::model::manifest_insert_known_blob;
use crate::model::manifest_insert_known_chunk;
use crate::model::new_receiver_manifest;
use crate::negotiate_protocol;
use crate::plan_static_http_fetch;
use crate::zstd_patch::DeltaFallbackReason as ZstdPatchFallbackReason;
use crate::zstd_patch::StaticHttpBlobApplyOutcome;
use crate::zstd_patch::apply_static_http_blob_with_fallback;
use crate::zstd_patch::decode_and_verify_zstd_patch_delta;

pub const MAX_ACTIVE_DIRECTORY_WINDOWS: u32 = 8;
pub const MAX_DELTA_FETCH_CONCURRENCY: usize = 16;
#[cfg(test)]
pub const MAX_ACTIVE_BLOB_WINDOWS: u32 = 8;
#[cfg(test)]
pub const MAX_ACTIVE_CHUNK_WINDOWS: u32 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaHttpEndpoints {
    pub capability_path: String,
    pub candidate_path: String,
    pub has_set_path: String,
    pub stream_path: String,
}

impl DeltaHttpEndpoints {
    pub fn under_cache_authority(authority_prefix: &str) -> Self {
        assert!(!authority_prefix.is_empty(), "authority prefix must not be empty");
        assert!(authority_prefix.starts_with('/'), "authority prefix must be absolute");
        let base = authority_prefix.trim_end_matches('/');
        Self {
            capability_path: format!("{base}/delta/capabilities"),
            candidate_path: format!("{base}/delta/request"),
            has_set_path: format!("{base}/delta/has-set"),
            stream_path: format!("{base}/delta/stream"),
        }
    }

    /// Relative HTTP path for `manifest.v2` base-relative `zstd --patch-from`
    /// manifests under the same cache authority.
    pub fn zstd_patch_manifest_path(&self) -> String {
        let base = self
            .capability_path
            .strip_suffix("/delta/capabilities")
            .unwrap_or_else(|| self.capability_path.trim_end_matches('/'));
        format!("{base}/delta/manifest.v2")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaCapabilityAdvertisement {
    pub supported_versions: Vec<u32>,
    pub supported_chunk_profiles: Vec<ChunkProfileWire>,
    pub endpoints: DeltaHttpEndpoints,
}

impl DeltaCapabilityAdvertisement {
    pub fn to_negotiation_offer(&self) -> NegotiationOffer {
        NegotiationOffer {
            supported_versions: self.supported_versions.clone(),
            supported_chunk_profiles: self.supported_chunk_profiles.clone(),
        }
    }

    /// Returns whether this advertisement supports `delta.v1` `zstd --patch-from`
    /// substitution (defaults to `true` whenever protocol v1 is advertised).
    pub fn zstd_patch_v1(&self) -> bool {
        self.supported_versions.contains(&crate::PROTOCOL_VERSION_V1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaFetchRequest {
    pub logical_path: String,
    pub output_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaCandidateResponse {
    pub session_id: String,
    pub negotiated: NegotiatedProtocol,
    pub sender: ClosureFixture,
    pub output_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaReceiverHasSet {
    pub manifest: ReceiverManifest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaTransferFrame {
    Blob {
        digest: B3Digest,
        bytes: Vec<u8>,
    },
    Chunk {
        parent_digest: B3Digest,
        chunk_digest: B3Digest,
        chunk_index: u32,
        bytes: Vec<u8>,
    },
    FinalPathInfo {
        path_info: PathInfo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaFallbackReason {
    CapabilityUnavailable,
    NegotiationFailed,
    ReuseNotAvailable,
    UntrustedDeltaPathInfo,
    LegacyCache,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaAcceptanceMode {
    Delta,
    FullArtifactFallback(DeltaFallbackReason),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaTransferStats {
    pub transferred_bytes: u64,
    pub peak_active_directory_windows: u32,
    pub peak_active_blob_windows: u32,
    pub peak_active_chunk_windows: u32,
    pub peak_memory_bytes: u64,
    pub streamed_blob_count: u32,
    pub streamed_chunk_count: u32,
}

impl DeltaTransferStats {
    fn record_blob(&mut self, bytes_len: usize) {
        self.streamed_blob_count = self.streamed_blob_count.saturating_add(1);
        self.transferred_bytes = self.transferred_bytes.saturating_add(bytes_len as u64);
        self.peak_active_blob_windows = self.peak_active_blob_windows.max(1);
        self.peak_memory_bytes = self.peak_memory_bytes.max(bytes_len as u64);
    }

    fn record_chunk(&mut self, bytes_len: usize) {
        self.streamed_chunk_count = self.streamed_chunk_count.saturating_add(1);
        self.transferred_bytes = self.transferred_bytes.saturating_add(bytes_len as u64);
        self.peak_active_chunk_windows = self.peak_active_chunk_windows.max(1);
        self.peak_memory_bytes = self.peak_memory_bytes.max(bytes_len as u64);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaFetchOutcome {
    pub acceptance: DeltaAcceptanceMode,
    pub path_info: PathInfo,
    pub transferred_bytes: u64,
    pub full_transfer_bytes: u64,
    pub attestation_digest: String,
    pub stats: DeltaTransferStats,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetainedContentStore {
    pub full_blobs: HashMap<B3Digest, Vec<u8>>,
    pub chunks: HashMap<B3Digest, Vec<u8>>,
}

impl RetainedContentStore {
    pub fn retain_blob(&mut self, digest: B3Digest, bytes: Vec<u8>) {
        self.full_blobs.insert(digest, bytes);
    }

    pub fn retain_chunk(&mut self, digest: B3Digest, bytes: Vec<u8>) {
        self.chunks.insert(digest, bytes);
    }

    pub fn retain_blob_by_raw_digest(&mut self, digest: [u8; 32], bytes: Vec<u8>) {
        self.full_blobs.insert(B3Digest::from(&digest), bytes);
    }

    pub fn load_blob_by_raw_digest(&self, digest: [u8; 32]) -> Option<Vec<u8>> {
        self.full_blobs.get(&B3Digest::from(&digest)).cloned()
    }

    pub fn local_blob_digests(&self) -> BTreeSet<[u8; 32]> {
        self.full_blobs.keys().map(|digest| (*digest).into()).collect()
    }

    fn has_blob(&self, digest: &B3Digest) -> bool {
        self.full_blobs.contains_key(digest)
    }

    fn has_chunk(&self, digest: &B3Digest) -> bool {
        self.chunks.contains_key(digest)
    }
}

/// Verified outcome of substituting a `manifest.v2` base-relative closure via
/// `zstd --patch-from` (`delta.v1`) with deterministic chunk/NAR fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZstdPatchSubstitutionOutcome {
    pub plan: StaticHttpFetchPlan,
    pub reconstructed_blobs: BTreeMap<String, Vec<u8>>,
    pub wire_bytes: u64,
    pub raw_bytes: u64,
    pub patch_hits: u64,
    pub elided_count: u64,
    pub fallback_count: u64,
    pub fallback_reasons: Vec<(String, ZstdPatchFallbackReason)>,
}

impl ZstdPatchSubstitutionOutcome {
    /// Net wire bytes avoided relative to transferring raw target blobs.
    pub fn saved_bytes(&self) -> u64 {
        self.raw_bytes.saturating_sub(self.wire_bytes)
    }
}

/// Explicit compile-time resolution plan for substituting a single target blob.
///
/// Eliminates implicit boolean / `Option` combinations (`zstd_patch_v1`,
/// `base_digest`, local cache hit vs remote patch vs fallback) so impossible
/// states cannot be represented at compile time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubstitutionPlan {
    /// Verified target bytes already exist locally; zero remote I/O needed.
    DirectLocal {
        path: String,
        target_digest: [u8; 32],
        local_bytes: Vec<u8>,
    },
    /// Apply a `delta.v1` `zstd --patch-from` range against a verified local base blob.
    DeltaPatch {
        path: String,
        base_digest: [u8; 32],
        target_digest: [u8; 32],
        target_size: u64,
        pack_rel_path: String,
        byte_offset: u64,
        byte_len: u64,
    },
    /// Fetch verified full target bytes via chunk-pack or full-NAR fallback.
    FullNar {
        path: String,
        target_digest: [u8; 32],
        target_size: u64,
        reason: ZstdPatchFallbackReason,
    },
}

impl SubstitutionPlan {
    /// Pure typestate resolution for a manifest blob entry given `zstd_patch_v1`
    /// policy and locally retained store contents.
    pub fn resolve(entry: &BaseRelativeBlobEntry, receiver: &DeltaReceiverState, zstd_patch_v1: bool) -> Self {
        if let Some(local_bytes) = receiver.retained.load_blob_by_raw_digest(entry.target_digest)
            && (local_bytes.len() as u64) == entry.target_size
            && blake3_digest(&local_bytes) == entry.target_digest
        {
            return Self::DirectLocal {
                path: entry.path.clone(),
                target_digest: entry.target_digest,
                local_bytes,
            };
        }
        if !zstd_patch_v1 {
            return Self::FullNar {
                path: entry.path.clone(),
                target_digest: entry.target_digest,
                target_size: entry.target_size,
                reason: ZstdPatchFallbackReason::StrategyRequestedFallback,
            };
        }
        match &entry.strategy {
            StaticHttpBlobStrategy::ZstdPatchRange {
                pack_rel_path,
                byte_offset,
                byte_len,
                ..
            } => match entry.base_digest {
                Some(base_digest) if receiver.retained.load_blob_by_raw_digest(base_digest).is_some() => {
                    Self::DeltaPatch {
                        path: entry.path.clone(),
                        base_digest,
                        target_digest: entry.target_digest,
                        target_size: entry.target_size,
                        pack_rel_path: pack_rel_path.clone(),
                        byte_offset: *byte_offset,
                        byte_len: *byte_len,
                    }
                }
                Some(required_base_digest) => Self::FullNar {
                    path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    target_size: entry.target_size,
                    reason: ZstdPatchFallbackReason::MissingLocalBase { required_base_digest },
                },
                None => Self::FullNar {
                    path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    target_size: entry.target_size,
                    reason: ZstdPatchFallbackReason::BaseDigestMismatch,
                },
            },
            StaticHttpBlobStrategy::ChunkPackRange { .. } | StaticHttpBlobStrategy::FullNarFallback { .. } => {
                Self::FullNar {
                    path: entry.path.clone(),
                    target_digest: entry.target_digest,
                    target_size: entry.target_size,
                    reason: ZstdPatchFallbackReason::StrategyRequestedFallback,
                }
            }
        }
    }

    /// Monotone fail-closed downgrade from `DeltaPatch` to `FullNar` when remote
    /// patch fetch or verification fails. `DirectLocal` stays `DirectLocal`.
    pub fn downgrade_to_full_nar(self, reason: ZstdPatchFallbackReason) -> Self {
        match self {
            Self::DirectLocal { .. } => self,
            Self::DeltaPatch {
                path,
                target_digest,
                target_size,
                ..
            }
            | Self::FullNar {
                path,
                target_digest,
                target_size,
                ..
            } => Self::FullNar {
                path,
                target_digest,
                target_size,
                reason,
            },
        }
    }
}

/// Configurable substitution client wiring `zstd --patch-from` (`delta.v1`)
/// planning, reconstruction, and fail-closed fallback against `DeltaReceiverState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaSubstitutionClient {
    pub zstd_patch_v1: bool,
    pub limits: StaticHttpFetchLimits,
}

impl Default for DeltaSubstitutionClient {
    fn default() -> Self {
        Self {
            zstd_patch_v1: true,
            limits: StaticHttpFetchLimits::default(),
        }
    }
}

impl DeltaSubstitutionClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_zstd_patch_v1(mut self, enabled: bool) -> Self {
        self.zstd_patch_v1 = enabled;
        self
    }

    pub fn with_limits(mut self, limits: StaticHttpFetchLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn plan_zstd_patch_fetch(
        &self,
        manifest: &BaseRelativeManifestV2,
        receiver: &DeltaReceiverState,
    ) -> Result<StaticHttpFetchPlan, DeltaSubstitutionError> {
        let local_have = receiver.local_blob_digests();
        Ok(plan_static_http_fetch(manifest, &local_have, &self.limits)?)
    }

    /// Resolve a single manifest entry into its compile-time [`SubstitutionPlan`].
    pub fn resolve_substitution_plan(
        &self,
        entry: &BaseRelativeBlobEntry,
        receiver: &DeltaReceiverState,
    ) -> SubstitutionPlan {
        SubstitutionPlan::resolve(entry, receiver, self.zstd_patch_v1)
    }

    /// Resolve every changed blob in `manifest` into its compile-time [`SubstitutionPlan`].
    pub fn plan_manifest_substitutions(
        &self,
        manifest: &BaseRelativeManifestV2,
        receiver: &DeltaReceiverState,
    ) -> Vec<SubstitutionPlan> {
        manifest.changed_blobs.iter().map(|entry| self.resolve_substitution_plan(entry, receiver)).collect()
    }

    /// Reconstruct a single [`BaseRelativeBlobEntry`] via `delta.v1`
    /// `zstd --patch-from` when enabled and a local base digest exists,
    /// falling back deterministically to verified chunk/NAR bytes on any
    /// missing base, digest mismatch, decompression bomb, or HTTP error.
    pub fn fetch_blob_zstd_patch_or_fallback<FPatch, FFallback>(
        &self,
        entry: &BaseRelativeBlobEntry,
        receiver: &mut DeltaReceiverState,
        mut fetch_patch_bytes: FPatch,
        mut fetch_fallback_bytes: FFallback,
    ) -> Result<StaticHttpBlobApplyOutcome, DeltaSubstitutionError>
    where
        FPatch: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
        FFallback: FnMut(
            &BaseRelativeBlobEntry,
            &ZstdPatchFallbackReason,
        ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
    {
        if !self.zstd_patch_v1 {
            return apply_forced_fallback_blob(entry, &self.limits.patch_limits, receiver, &mut fetch_fallback_bytes);
        }
        let outcome = apply_static_http_blob_with_fallback(
            entry,
            &self.limits.patch_limits,
            |base_digest| receiver.retained.load_blob_by_raw_digest(base_digest),
            |pack, off, len| fetch_patch_bytes(pack, off, len),
            |blob_entry, reason| fetch_fallback_bytes(blob_entry, reason),
        )?;
        receiver.retained.retain_blob_by_raw_digest(entry.target_digest, outcome.bytes.clone());
        Ok(outcome)
    }

    /// Plan and execute a full [`BaseRelativeManifestV2`] substitution against
    /// `receiver`, coalescing HTTP byte ranges, decoding `ZstdPatchRange`
    /// entries with fail-closed verification, and automatically falling back
    /// to chunk/NAR payloads on any error.
    pub fn fetch_with_zstd_patch_manifest<FRange, FFallback>(
        &self,
        manifest: &BaseRelativeManifestV2,
        receiver: &mut DeltaReceiverState,
        mut fetch_http_range: FRange,
        mut fetch_fallback_bytes: FFallback,
    ) -> Result<ZstdPatchSubstitutionOutcome, DeltaSubstitutionError>
    where
        FRange: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
        FFallback: FnMut(
            &BaseRelativeBlobEntry,
            &ZstdPatchFallbackReason,
        ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
    {
        let plan = self.plan_zstd_patch_fetch(manifest, receiver)?;
        let (mut prefetched_patch_slices, mut prefetched_chunk_slices, mut wire_bytes) = if self.zstd_patch_v1 {
            execute_planned_http_ranges(&plan, &mut fetch_http_range)
        } else {
            (BTreeMap::new(), BTreeMap::new(), 0_u64)
        };

        let mut reconstructed_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut raw_bytes: u64 = 0;
        let mut patch_hits: u64 = 0;
        let mut fallback_count: u64 = 0;
        let mut fallback_reasons: Vec<(String, ZstdPatchFallbackReason)> = Vec::new();
        let elided_count = u64::try_from(manifest.elided_unchanged_paths.len()).unwrap_or(u64::MAX);

        for entry in &manifest.changed_blobs {
            raw_bytes = raw_bytes.saturating_add(entry.target_size);

            let resolved = self.resolve_substitution_plan(entry, receiver);
            let outcome = match resolved {
                SubstitutionPlan::DirectLocal { path, local_bytes, .. } => {
                    reconstructed_blobs.insert(path, local_bytes);
                    continue;
                }
                SubstitutionPlan::FullNar { .. } if !self.zstd_patch_v1 => {
                    apply_forced_fallback_blob(entry, &self.limits.patch_limits, receiver, &mut fetch_fallback_bytes)?
                }
                SubstitutionPlan::DeltaPatch { .. } | SubstitutionPlan::FullNar { .. } => {
                    let mut prefetched_patch = prefetched_patch_slices.remove(&entry.path);
                    let mut prefetched_chunk = prefetched_chunk_slices.remove(&entry.path);
                    self.fetch_blob_zstd_patch_or_fallback(
                        entry,
                        receiver,
                        |pack, off, len| match prefetched_patch.take() {
                            Some(result) => result,
                            None => fetch_http_range(pack, off, len),
                        },
                        |blob_entry, reason| {
                            if let Some(Ok(chunk_bytes)) = prefetched_chunk.take()
                                && (chunk_bytes.len() as u64) == blob_entry.target_size
                                && blake3_digest(&chunk_bytes) == blob_entry.target_digest
                            {
                                return Ok((chunk_bytes, StaticHttpBlobSource::ChunkPackFallback));
                            }
                            fetch_fallback_bytes(blob_entry, reason)
                        },
                    )?
                }
            };

            wire_bytes = wire_bytes.saturating_add(outcome.wire_bytes_consumed);
            match outcome.source {
                StaticHttpBlobSource::ZstdPatch => {
                    patch_hits = patch_hits.saturating_add(1);
                }
                StaticHttpBlobSource::ChunkPackFallback | StaticHttpBlobSource::FullNarFallback => {
                    fallback_count = fallback_count.saturating_add(1);
                    if let Some(reason) = outcome.fallback_reason {
                        fallback_reasons.push((entry.path.clone(), reason));
                    }
                }
            }
            reconstructed_blobs.insert(entry.path.clone(), outcome.bytes);
        }

        Ok(ZstdPatchSubstitutionOutcome {
            plan,
            reconstructed_blobs,
            wire_bytes,
            raw_bytes,
            patch_hits,
            elided_count,
            fallback_count,
            fallback_reasons,
        })
    }

    /// Async, bounded-parallel variant of [`Self::fetch_with_zstd_patch_manifest`].
    ///
    /// Resolves every entry into its explicit [`SubstitutionPlan`], then uses
    /// `tokio::try_join!` +
    /// `futures::stream::iter(...).buffer_unordered(MAX_DELTA_FETCH_CONCURRENCY)`
    /// to fetch independent HTTP ranges and pre-classified `FullNar` fallback blobs
    /// concurrently before applying and verifying all entries in deterministic order.
    pub async fn fetch_with_zstd_patch_manifest_async<FRange, RangeFut, FFallback, FallbackFut>(
        &self,
        manifest: &BaseRelativeManifestV2,
        receiver: &mut DeltaReceiverState,
        fetch_http_range: FRange,
        fetch_fallback_bytes: FFallback,
    ) -> Result<ZstdPatchSubstitutionOutcome, DeltaSubstitutionError>
    where
        FRange: Fn(String, u64, u64) -> RangeFut,
        RangeFut: Future<Output = Result<Vec<u8>, ZstdPatchError>>,
        FFallback: Fn(BaseRelativeBlobEntry, ZstdPatchFallbackReason) -> FallbackFut,
        FallbackFut: Future<Output = Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>>,
    {
        let plan = self.plan_zstd_patch_fetch(manifest, receiver)?;
        let resolved_plans = self.plan_manifest_substitutions(manifest, receiver);

        let planned_chunk_paths: BTreeSet<String> = if self.zstd_patch_v1 {
            plan.http_ranges
                .iter()
                .flat_map(|req| req.slices.iter())
                .filter(|slice| matches!(slice.kind, PlannedRangeKind::ChunkPack | PlannedRangeKind::FallbackChunkPack))
                .map(|slice| slice.blob_path.clone())
                .collect()
        } else {
            BTreeSet::new()
        };

        let direct_fallback_entries: Vec<(BaseRelativeBlobEntry, ZstdPatchFallbackReason)> = manifest
            .changed_blobs
            .iter()
            .zip(resolved_plans.iter())
            .filter_map(|(entry, sub_plan)| match sub_plan {
                SubstitutionPlan::FullNar { reason, .. } if !planned_chunk_paths.contains(&entry.path) => {
                    Some((entry.clone(), reason.clone()))
                }
                _ => None,
            })
            .collect();

        let range_fetch_fut = async {
            if self.zstd_patch_v1 {
                Ok::<_, DeltaSubstitutionError>(execute_planned_http_ranges_async(&plan, &fetch_http_range).await)
            } else {
                Ok((BTreeMap::new(), BTreeMap::new(), 0_u64))
            }
        };

        let fallback_fetch_fut = async {
            let fetched: Vec<(String, Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>)> =
                futures::stream::iter(direct_fallback_entries)
                    .map(|(entry, reason)| {
                        let path = entry.path.clone();
                        let fut = fetch_fallback_bytes(entry, reason);
                        async move { (path, fut.await) }
                    })
                    .buffer_unordered(MAX_DELTA_FETCH_CONCURRENCY)
                    .collect()
                    .await;
            let mut map: BTreeMap<String, (Vec<u8>, StaticHttpBlobSource)> = BTreeMap::new();
            for (path, res) in fetched {
                map.insert(path, res?);
            }
            Ok::<_, DeltaSubstitutionError>(map)
        };

        let ((mut prefetched_patch_slices, mut prefetched_chunk_slices, mut wire_bytes), mut prefetched_fallbacks) =
            tokio::try_join!(range_fetch_fut, fallback_fetch_fut)?;

        let mut reconstructed_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut raw_bytes: u64 = 0;
        let mut patch_hits: u64 = 0;
        let mut fallback_count: u64 = 0;
        let mut fallback_reasons: Vec<(String, ZstdPatchFallbackReason)> = Vec::new();
        let elided_count = u64::try_from(manifest.elided_unchanged_paths.len()).unwrap_or(u64::MAX);

        for (entry, resolved) in manifest.changed_blobs.iter().zip(resolved_plans.into_iter()) {
            raw_bytes = raw_bytes.saturating_add(entry.target_size);

            if let SubstitutionPlan::DirectLocal { path, local_bytes, .. } = resolved {
                reconstructed_blobs.insert(path, local_bytes);
                continue;
            }

            let mut prefetched_patch = prefetched_patch_slices.remove(&entry.path);
            let mut prefetched_chunk = prefetched_chunk_slices.remove(&entry.path);
            let mut prefetched_fb = prefetched_fallbacks.remove(&entry.path);

            // If a DeltaPatch entry failed to prefetch or needs fallback after decode failure,
            // resolve the downgrade fallback asynchronously before final verification.
            if let SubstitutionPlan::DeltaPatch { .. } = &resolved
                && prefetched_fb.is_none()
            {
                let patch_error = match prefetched_patch.as_ref() {
                    Some(Err(err)) => Some(ZstdPatchFallbackReason::HttpRangeFetchError {
                        detail: err.to_string(),
                    }),
                    None => Some(ZstdPatchFallbackReason::HttpRangeFetchError {
                        detail: "patch range not prefetched".to_owned(),
                    }),
                    Some(Ok(_)) => None,
                };
                if let Some(reason) = patch_error {
                    let _downgraded = resolved.clone().downgrade_to_full_nar(reason.clone());
                    let chunk_ok = matches!(
                        prefetched_chunk.as_ref(),
                        Some(Ok(chunk_bytes))
                            if (chunk_bytes.len() as u64) == entry.target_size
                                && blake3_digest(chunk_bytes) == entry.target_digest
                    );
                    if !chunk_ok {
                        prefetched_fb = Some(fetch_fallback_bytes(entry.clone(), reason).await?);
                    }
                }
            }

            let outcome = match resolved {
                SubstitutionPlan::DirectLocal { .. } => unreachable!("handled above"),
                SubstitutionPlan::FullNar { .. } if !self.zstd_patch_v1 => {
                    apply_forced_fallback_blob(entry, &self.limits.patch_limits, receiver, &mut |_e, _reason| {
                        prefetched_fb.take().ok_or_else(|| ZstdPatchError::FallbackFetchFailed {
                            detail: format!("missing prefetched fallback for '{}'", entry.path),
                        })
                    })?
                }
                SubstitutionPlan::DeltaPatch { .. } | SubstitutionPlan::FullNar { .. } => {
                    let mut fallback_needed: Option<ZstdPatchFallbackReason> = None;
                    let attempt = self.fetch_blob_zstd_patch_or_fallback(
                        entry,
                        receiver,
                        |pack, off, len| match prefetched_patch.take() {
                            Some(result) => result,
                            None => Err(ZstdPatchError::HttpRangeFetchFailed {
                                pack_rel_path: pack.to_owned(),
                                byte_offset: off,
                                byte_len: len,
                                detail: "range was not prefetched".to_owned(),
                            }),
                        },
                        |blob_entry, reason| {
                            if let Some(Ok(chunk_bytes)) = prefetched_chunk.take()
                                && (chunk_bytes.len() as u64) == blob_entry.target_size
                                && blake3_digest(&chunk_bytes) == blob_entry.target_digest
                            {
                                return Ok((chunk_bytes, StaticHttpBlobSource::ChunkPackFallback));
                            }
                            if let Some(fb) = prefetched_fb.take() {
                                return Ok(fb);
                            }
                            fallback_needed = Some(reason.clone());
                            Err(ZstdPatchError::FallbackFetchFailed {
                                detail: "deferred async fallback required".to_owned(),
                            })
                        },
                    );
                    match attempt {
                        Ok(outcome) => outcome,
                        Err(_) if fallback_needed.is_some() => {
                            let reason = fallback_needed.unwrap();
                            let fb = fetch_fallback_bytes(entry.clone(), reason.clone()).await?;
                            let mut fb_slot = Some(fb);
                            let mut outcome = apply_forced_fallback_blob(
                                entry,
                                &self.limits.patch_limits,
                                receiver,
                                &mut |_e, _r| {
                                    fb_slot.take().ok_or_else(|| ZstdPatchError::FallbackFetchFailed {
                                        detail: "fallback consumed".to_owned(),
                                    })
                                },
                            )?;
                            outcome.fallback_reason = Some(reason);
                            outcome
                        }
                        Err(err) => return Err(err),
                    }
                }
            };

            wire_bytes = wire_bytes.saturating_add(outcome.wire_bytes_consumed);
            match outcome.source {
                StaticHttpBlobSource::ZstdPatch => {
                    patch_hits = patch_hits.saturating_add(1);
                }
                StaticHttpBlobSource::ChunkPackFallback | StaticHttpBlobSource::FullNarFallback => {
                    fallback_count = fallback_count.saturating_add(1);
                    if let Some(reason) = outcome.fallback_reason {
                        fallback_reasons.push((entry.path.clone(), reason));
                    }
                }
            }
            reconstructed_blobs.insert(entry.path.clone(), outcome.bytes);
        }

        Ok(ZstdPatchSubstitutionOutcome {
            plan,
            reconstructed_blobs,
            wire_bytes,
            raw_bytes,
            patch_hits,
            elided_count,
            fallback_count,
            fallback_reasons,
        })
    }
}

type PrefetchedSlices = BTreeMap<String, Result<Vec<u8>, ZstdPatchError>>;

fn record_range_result(
    range_req: &crate::CoalescedHttpRangeRequest,
    fetch_result: Result<Vec<u8>, ZstdPatchError>,
    patch_slices: &mut PrefetchedSlices,
    chunk_slices: &mut PrefetchedSlices,
    gap_overhead_bytes: &mut u64,
) {
    match fetch_result {
        Ok(body) => {
            if (body.len() as u64) == range_req.byte_len {
                *gap_overhead_bytes = gap_overhead_bytes.saturating_add(range_req.gap_overhead_bytes);
            }
            for slice in &range_req.slices {
                let start = usize::try_from(slice.relative_offset_in_range).unwrap_or(usize::MAX);
                let end = start.saturating_add(usize::try_from(slice.byte_len).unwrap_or(usize::MAX));
                let slice_bytes = if start < body.len() {
                    body[start..end.min(body.len())].to_vec()
                } else {
                    Vec::new()
                };
                let target_map = match slice.kind {
                    PlannedRangeKind::ZstdPatch => &mut *patch_slices,
                    PlannedRangeKind::ChunkPack | PlannedRangeKind::FallbackChunkPack => &mut *chunk_slices,
                };
                target_map.insert(slice.blob_path.clone(), Ok(slice_bytes));
            }
        }
        Err(err) => {
            let detail = err.to_string();
            for slice in &range_req.slices {
                let target_map = match slice.kind {
                    PlannedRangeKind::ZstdPatch => &mut *patch_slices,
                    PlannedRangeKind::ChunkPack | PlannedRangeKind::FallbackChunkPack => &mut *chunk_slices,
                };
                target_map.insert(
                    slice.blob_path.clone(),
                    Err(ZstdPatchError::HttpRangeFetchFailed {
                        pack_rel_path: range_req.pack_rel_path.clone(),
                        byte_offset: range_req.byte_offset,
                        byte_len: range_req.byte_len,
                        detail: detail.clone(),
                    }),
                );
            }
        }
    }
}

fn execute_planned_http_ranges<FRange>(
    plan: &StaticHttpFetchPlan,
    fetch_http_range: &mut FRange,
) -> (PrefetchedSlices, PrefetchedSlices, u64)
where
    FRange: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
{
    let mut patch_slices: PrefetchedSlices = BTreeMap::new();
    let mut chunk_slices: PrefetchedSlices = BTreeMap::new();
    let mut gap_overhead_bytes: u64 = 0;

    for range_req in &plan.http_ranges {
        let fetch_result = fetch_http_range(&range_req.pack_rel_path, range_req.byte_offset, range_req.byte_len);
        record_range_result(range_req, fetch_result, &mut patch_slices, &mut chunk_slices, &mut gap_overhead_bytes);
    }

    (patch_slices, chunk_slices, gap_overhead_bytes)
}

async fn execute_planned_http_ranges_async<FRange, RangeFut>(
    plan: &StaticHttpFetchPlan,
    fetch_http_range: &FRange,
) -> (PrefetchedSlices, PrefetchedSlices, u64)
where
    FRange: Fn(String, u64, u64) -> RangeFut,
    RangeFut: Future<Output = Result<Vec<u8>, ZstdPatchError>>,
{
    let mut fetched: Vec<(usize, Result<Vec<u8>, ZstdPatchError>)> =
        futures::stream::iter(plan.http_ranges.iter().enumerate())
            .map(|(idx, range_req)| {
                let fut = fetch_http_range(range_req.pack_rel_path.clone(), range_req.byte_offset, range_req.byte_len);
                async move { (idx, fut.await) }
            })
            .buffer_unordered(MAX_DELTA_FETCH_CONCURRENCY)
            .collect()
            .await;
    fetched.sort_by_key(|(idx, _)| *idx);

    let mut patch_slices: PrefetchedSlices = BTreeMap::new();
    let mut chunk_slices: PrefetchedSlices = BTreeMap::new();
    let mut gap_overhead_bytes: u64 = 0;

    for (idx, fetch_result) in fetched {
        record_range_result(
            &plan.http_ranges[idx],
            fetch_result,
            &mut patch_slices,
            &mut chunk_slices,
            &mut gap_overhead_bytes,
        );
    }

    (patch_slices, chunk_slices, gap_overhead_bytes)
}

fn apply_forced_fallback_blob<FFallback>(
    entry: &BaseRelativeBlobEntry,
    limits: &ZstdPatchLimits,
    receiver: &mut DeltaReceiverState,
    fetch_fallback_bytes: &mut FFallback,
) -> Result<StaticHttpBlobApplyOutcome, DeltaSubstitutionError>
where
    FFallback: FnMut(
        &BaseRelativeBlobEntry,
        &ZstdPatchFallbackReason,
    ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
{
    let fallback_entry = BaseRelativeBlobEntry {
        path: entry.path.clone(),
        base_digest: entry.base_digest,
        target_digest: entry.target_digest,
        target_size: entry.target_size,
        strategy: StaticHttpBlobStrategy::FullNarFallback {
            nar_rel_path: crate::default_nar_fallback_rel_path(entry.target_digest),
            nar_size: entry.target_size,
        },
        fallback: entry.fallback.clone(),
    };
    let outcome = apply_static_http_blob_with_fallback(
        &fallback_entry,
        limits,
        |_base| None,
        |_pack, _off, _len| {
            Err(ZstdPatchError::FallbackFetchFailed {
                detail: "zstd_patch_v1 disabled".to_owned(),
            })
        },
        |_synthetic_entry, reason| fetch_fallback_bytes(entry, reason),
    )?;
    receiver.retained.retain_blob_by_raw_digest(entry.target_digest, outcome.bytes.clone());
    Ok(outcome)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaReceiverState {
    pub receiver_store: ClosureFixture,
    pub retained: RetainedContentStore,
}

impl Default for DeltaReceiverState {
    fn default() -> Self {
        Self {
            receiver_store: ClosureFixture {
                store_prefix: "/nix/store".to_owned(),
                outputs: Vec::new(),
            },
            retained: RetainedContentStore::default(),
        }
    }
}

impl DeltaReceiverState {
    pub async fn build_manifest_for(&self, sender: &ClosureFixture) -> Result<ReceiverManifest, ManifestError> {
        let case = BenchCase {
            name: "delta-substitution",
            sender: sender.clone(),
            receiver: new_receiver_manifest(&sender.store_prefix),
            receiver_store: self.receiver_store.clone(),
            receiver_frontiers: Vec::new(),
            receiver_lossy_frontiers: Vec::new(),
            receiver_probabilistic_frontiers: Vec::new(),
            frontier_complete_outputs: std::collections::HashSet::new(),
            expected_full_bytes: closure_full_transfer_bytes(sender),
            expected_coarse_bytes: closure_full_transfer_bytes(sender),
        };
        let mut manifest = build_receiver_manifest(&case).await?.manifest;
        for digest in self.retained.full_blobs.keys() {
            manifest_insert_known_blob(&mut manifest, *digest);
        }
        for digest in self.retained.chunks.keys() {
            manifest_insert_known_chunk(&mut manifest, *digest);
        }
        Ok(manifest)
    }

    pub fn local_blob_digests(&self) -> BTreeSet<[u8; 32]> {
        self.retained.local_blob_digests()
    }

    pub fn plan_zstd_patch_fetch(
        &self,
        manifest: &BaseRelativeManifestV2,
        limits: &StaticHttpFetchLimits,
    ) -> Result<StaticHttpFetchPlan, DeltaSubstitutionError> {
        DeltaSubstitutionClient::new().with_limits(limits.clone()).plan_zstd_patch_fetch(manifest, self)
    }

    /// Decode and cryptographically verify a raw `delta.v1` `zstd --patch-from`
    /// blob directly against a locally retained base blob, retaining the
    /// reconstructed target blob on success.
    pub fn apply_local_zstd_patch_delta(
        &mut self,
        base_digest: [u8; 32],
        delta_bytes: &[u8],
        limits: &ZstdPatchLimits,
    ) -> Result<Vec<u8>, DeltaSubstitutionError> {
        let base_bytes = self
            .retained
            .load_blob_by_raw_digest(base_digest)
            .ok_or_else(|| DeltaSubstitutionError::MissingRetainedBlob(B3Digest::from(&base_digest)))?;
        let reconstructed = decode_and_verify_zstd_patch_delta(&base_bytes, delta_bytes, limits)?;
        let target_digest = blake3_digest(&reconstructed);
        self.retained.retain_blob_by_raw_digest(target_digest, reconstructed.clone());
        Ok(reconstructed)
    }

    pub fn fetch_blob_zstd_patch_or_fallback<FPatch, FFallback>(
        &mut self,
        entry: &BaseRelativeBlobEntry,
        limits: &ZstdPatchLimits,
        fetch_patch_bytes: FPatch,
        fetch_fallback_bytes: FFallback,
    ) -> Result<StaticHttpBlobApplyOutcome, DeltaSubstitutionError>
    where
        FPatch: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
        FFallback: FnMut(
            &BaseRelativeBlobEntry,
            &ZstdPatchFallbackReason,
        ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
    {
        let fetch_limits = StaticHttpFetchLimits {
            patch_limits: *limits,
            ..StaticHttpFetchLimits::default()
        };
        DeltaSubstitutionClient::new().with_limits(fetch_limits).fetch_blob_zstd_patch_or_fallback(
            entry,
            self,
            fetch_patch_bytes,
            fetch_fallback_bytes,
        )
    }

    pub fn fetch_with_zstd_patch_manifest<FRange, FFallback>(
        &mut self,
        manifest: &BaseRelativeManifestV2,
        limits: &StaticHttpFetchLimits,
        fetch_http_range: FRange,
        fetch_fallback_bytes: FFallback,
    ) -> Result<ZstdPatchSubstitutionOutcome, DeltaSubstitutionError>
    where
        FRange: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
        FFallback: FnMut(
            &BaseRelativeBlobEntry,
            &ZstdPatchFallbackReason,
        ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>,
    {
        DeltaSubstitutionClient::new().with_limits(limits.clone()).fetch_with_zstd_patch_manifest(
            manifest,
            self,
            fetch_http_range,
            fetch_fallback_bytes,
        )
    }

    /// Resolve every changed blob in `manifest` into its compile-time [`SubstitutionPlan`].
    pub fn plan_manifest_substitutions(&self, manifest: &BaseRelativeManifestV2) -> Vec<SubstitutionPlan> {
        DeltaSubstitutionClient::new().plan_manifest_substitutions(manifest, self)
    }

    /// Async bounded-parallel substitution of a [`BaseRelativeManifestV2`] using
    /// `tokio::try_join!` + `buffer_unordered(MAX_DELTA_FETCH_CONCURRENCY)`.
    pub async fn fetch_with_zstd_patch_manifest_async<FRange, RangeFut, FFallback, FallbackFut>(
        &mut self,
        manifest: &BaseRelativeManifestV2,
        limits: &StaticHttpFetchLimits,
        fetch_http_range: FRange,
        fetch_fallback_bytes: FFallback,
    ) -> Result<ZstdPatchSubstitutionOutcome, DeltaSubstitutionError>
    where
        FRange: Fn(String, u64, u64) -> RangeFut,
        RangeFut: Future<Output = Result<Vec<u8>, ZstdPatchError>>,
        FFallback: Fn(BaseRelativeBlobEntry, ZstdPatchFallbackReason) -> FallbackFut,
        FallbackFut: Future<Output = Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError>>,
    {
        DeltaSubstitutionClient::new()
            .with_limits(limits.clone())
            .fetch_with_zstd_patch_manifest_async(manifest, self, fetch_http_range, fetch_fallback_bytes)
            .await
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentCatalog {
    pub full_blobs: HashMap<B3Digest, Vec<u8>>,
    pub chunks: HashMap<B3Digest, Vec<Vec<u8>>>,
}

impl ContentCatalog {
    pub fn insert_blob(&mut self, digest: B3Digest, bytes: Vec<u8>) {
        self.full_blobs.insert(digest, bytes);
    }

    pub fn insert_blob_by_raw_digest(&mut self, digest: [u8; 32], bytes: Vec<u8>) {
        self.full_blobs.insert(B3Digest::from(&digest), bytes);
    }

    pub fn insert_chunks(&mut self, digest: B3Digest, chunks: Vec<Vec<u8>>) {
        self.chunks.insert(digest, chunks);
    }

    pub fn insert_chunks_by_raw_digest(&mut self, digest: [u8; 32], chunks: Vec<Vec<u8>>) {
        self.chunks.insert(B3Digest::from(&digest), chunks);
    }

    /// Resolve verified fallback bytes for a [`BaseRelativeBlobEntry`] from
    /// chunk-pack slices or full-NAR blob storage in this catalog.
    pub fn fallback_bytes_for_entry(
        &self,
        entry: &BaseRelativeBlobEntry,
    ) -> Result<(Vec<u8>, StaticHttpBlobSource), ZstdPatchError> {
        let digest = B3Digest::from(&entry.target_digest);
        let prefer_chunks = matches!(entry.strategy, StaticHttpBlobStrategy::ChunkPackRange { .. })
            || matches!(entry.fallback, Some(StaticHttpFallbackSource::ChunkPackRange { .. }));
        if prefer_chunks {
            if let Some(chunks) = self.chunks.get(&digest) {
                let assembled = chunks.iter().flat_map(|chunk| chunk.iter().copied()).collect::<Vec<_>>();
                return Ok((assembled, StaticHttpBlobSource::ChunkPackFallback));
            }
            if let Some(bytes) = self.full_blobs.get(&digest) {
                return Ok((bytes.clone(), StaticHttpBlobSource::FullNarFallback));
            }
        } else {
            if let Some(bytes) = self.full_blobs.get(&digest) {
                return Ok((bytes.clone(), StaticHttpBlobSource::FullNarFallback));
            }
            if let Some(chunks) = self.chunks.get(&digest) {
                let assembled = chunks.iter().flat_map(|chunk| chunk.iter().copied()).collect::<Vec<_>>();
                return Ok((assembled, StaticHttpBlobSource::ChunkPackFallback));
            }
        }
        Err(ZstdPatchError::FallbackFetchFailed {
            detail: format!("fallback content missing from catalog for '{}'", entry.path),
        })
    }
}

#[derive(Debug, Clone)]
pub struct InMemoryDeltaAuthority {
    pub authority_prefix: String,
    pub support_delta: bool,
    pub sender: ClosureFixture,
    pub catalog: ContentCatalog,
    pub output_name: String,
    pub delta_path_info: PathInfo,
    pub full_artifact_path_info: PathInfo,
}

impl InMemoryDeltaAuthority {
    pub fn supports_zstd_patch_v1(&self) -> bool {
        self.support_delta
    }

    pub fn capabilities(&self) -> Option<DeltaCapabilityAdvertisement> {
        if !self.support_delta {
            return None;
        }
        Some(DeltaCapabilityAdvertisement {
            supported_versions: vec![crate::PROTOCOL_VERSION_V1],
            supported_chunk_profiles: vec![chunk_profile_wire_v1()],
            endpoints: DeltaHttpEndpoints::under_cache_authority(&self.authority_prefix),
        })
    }

    /// Execute a `manifest.v2` `zstd --patch-from` substitution against this
    /// authority's `ContentCatalog` fallback store and `receiver`'s retained
    /// base blobs, honoring `self.supports_zstd_patch_v1()`.
    pub fn substitute_zstd_patch_manifest<FRange>(
        &self,
        manifest: &BaseRelativeManifestV2,
        receiver: &mut DeltaReceiverState,
        limits: &StaticHttpFetchLimits,
        fetch_http_range: FRange,
    ) -> Result<ZstdPatchSubstitutionOutcome, DeltaSubstitutionError>
    where
        FRange: FnMut(&str, u64, u64) -> Result<Vec<u8>, ZstdPatchError>,
    {
        DeltaSubstitutionClient::new()
            .with_zstd_patch_v1(self.supports_zstd_patch_v1())
            .with_limits(limits.clone())
            .fetch_with_zstd_patch_manifest(manifest, receiver, fetch_http_range, |entry, _reason| {
                self.catalog.fallback_bytes_for_entry(entry)
            })
    }

    pub fn request_candidates(
        &self,
        request: &DeltaFetchRequest,
        client_offer: &NegotiationOffer,
    ) -> Result<Option<DeltaCandidateResponse>, DeltaSubstitutionError> {
        let Some(capabilities) = self.capabilities() else {
            return Ok(None);
        };
        if request.output_name != self.output_name {
            return Ok(None);
        }
        let negotiated = negotiate_protocol(client_offer, &capabilities.to_negotiation_offer())
            .map_err(DeltaSubstitutionError::Negotiation)?;
        Ok(Some(DeltaCandidateResponse {
            session_id: format!("session-{}", self.output_name),
            negotiated,
            sender: self.sender.clone(),
            output_name: self.output_name.clone(),
        }))
    }

    pub fn full_artifact_fetch(&self, request: &DeltaFetchRequest) -> Result<Option<PathInfo>, DeltaSubstitutionError> {
        if request.output_name != self.output_name {
            return Ok(None);
        }
        Ok(Some(self.full_artifact_path_info.clone()))
    }

    pub fn stream_missing<F>(
        &self,
        session_id: &str,
        has_set: &DeltaReceiverHasSet,
        mut on_frame: F,
    ) -> Result<DeltaTransferStats, DeltaSubstitutionError>
    where
        F: FnMut(DeltaTransferFrame) -> Result<(), DeltaSubstitutionError>,
    {
        assert!(!session_id.is_empty(), "session id must not be empty");
        let mut stats = DeltaTransferStats {
            peak_active_directory_windows: 1.min(MAX_ACTIVE_DIRECTORY_WINDOWS),
            ..DeltaTransferStats::default()
        };

        for output in &self.sender.outputs {
            if has_set.manifest.known_outputs.contains(&output.output_id) {
                continue;
            }
            stream_missing_node(&output.root, &has_set.manifest, &self.catalog, &mut stats, &mut on_frame)?;
        }

        on_frame(DeltaTransferFrame::FinalPathInfo {
            path_info: self.delta_path_info.clone(),
        })?;
        Ok(stats)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeltaSubstitutionError {
    #[error("negotiation failed: {0}")]
    Negotiation(NegotiationError),
    #[error("receiver manifest failed: {0}")]
    Manifest(ManifestError),
    #[error("missing sender blob bytes for {0}")]
    MissingSenderBlob(B3Digest),
    #[error("missing sender chunk bytes for {0}")]
    MissingSenderChunk(B3Digest),
    #[error("delta transfer ended without final PathInfo")]
    MissingFinalPathInfo,
    #[error("delta transfer missing required blob {0}")]
    MissingRetainedBlob(B3Digest),
    #[error("delta transfer missing required chunk {0}")]
    MissingRetainedChunk(B3Digest),
    #[error("reconstructed root does not match final PathInfo")]
    RootDigestMismatch,
    #[error("delta transfer pathinfo signatures are not trusted")]
    UntrustedPathInfo,
    #[error("ordinary fallback pathinfo signatures are not trusted")]
    UntrustedFallbackPathInfo,
    #[error("ordinary fallback artifact missing for request {0}")]
    MissingFallback(String),
    #[error("persisting attestation: {0}")]
    Attestation(String),
    #[error("zstd patch substitution failed: {0}")]
    ZstdPatch(#[from] ZstdPatchError),
    #[error("zstd patch manifest/core error: {0}")]
    ZstdPatchCore(#[from] ZstdPatchCoreError),
}

struct FallbackContext<'a> {
    authority: &'a InMemoryDeltaAuthority,
    request: &'a DeltaFetchRequest,
    trusted_keys: &'a [VerifyingKey],
    state_dir: &'a Path,
    store_dir: &'a str,
}

async fn full_artifact_fallback(
    ctx: &FallbackContext<'_>,
    reason: DeltaFallbackReason,
    full_transfer_bytes: u64,
) -> Result<DeltaFetchOutcome, DeltaSubstitutionError> {
    let FallbackContext {
        authority,
        request,
        trusted_keys,
        state_dir,
        store_dir,
    } = *ctx;
    debug_assert!(full_transfer_bytes > 0);
    let path_info = authority
        .full_artifact_fetch(request)?
        .ok_or_else(|| DeltaSubstitutionError::MissingFallback(request.output_name.clone()))?;
    verify_pathinfo_trusted(&path_info, trusted_keys).map_err(|_| DeltaSubstitutionError::UntrustedFallbackPathInfo)?;
    debug_assert!(!request.output_name.is_empty());
    let stored = persist_artifact_attestation(state_dir, store_dir, &path_info, &request.output_name, None)
        .await
        .map_err(|e| DeltaSubstitutionError::Attestation(format!("{e}")))?;
    Ok(DeltaFetchOutcome {
        acceptance: DeltaAcceptanceMode::FullArtifactFallback(reason),
        path_info,
        transferred_bytes: full_transfer_bytes,
        full_transfer_bytes,
        attestation_digest: stored.digest.to_hex(),
        stats: DeltaTransferStats {
            transferred_bytes: full_transfer_bytes,
            ..Default::default()
        },
    })
}

pub async fn substitute_from_authority(
    authority: &InMemoryDeltaAuthority,
    request: &DeltaFetchRequest,
    receiver: &mut DeltaReceiverState,
    client_offer: &NegotiationOffer,
    trusted_keys: &[VerifyingKey],
    state_dir: &Path,
    store_dir: &str,
) -> Result<DeltaFetchOutcome, DeltaSubstitutionError> {
    let fallback_ctx = FallbackContext {
        authority,
        request,
        trusted_keys,
        state_dir,
        store_dir,
    };
    let full_transfer_bytes = closure_full_transfer_bytes(&authority.sender);
    debug_assert!(full_transfer_bytes > 0);
    let Some(_capabilities) = authority.capabilities() else {
        return full_artifact_fallback(&fallback_ctx, DeltaFallbackReason::LegacyCache, full_transfer_bytes).await;
    };

    let candidate = match authority.request_candidates(request, client_offer) {
        Ok(Some(candidate)) => candidate,
        Ok(None) | Err(DeltaSubstitutionError::Negotiation(_)) => {
            return full_artifact_fallback(&fallback_ctx, DeltaFallbackReason::NegotiationFailed, full_transfer_bytes)
                .await;
        }
        Err(err) => return Err(err),
    };

    let manifest = receiver.build_manifest_for(&candidate.sender).await.map_err(DeltaSubstitutionError::Manifest)?;
    let has_set = DeltaReceiverHasSet { manifest };
    let (path_info, stats) = receive_delta_frames(authority, &candidate.session_id, &has_set, receiver)?;

    if ensure_fixture_content_available(&candidate.sender.outputs, &receiver.retained).is_none() {
        return Err(DeltaSubstitutionError::MissingFinalPathInfo);
    }
    let expected_root = output_root_node(&candidate.sender.outputs, &candidate.output_name)
        .ok_or(DeltaSubstitutionError::RootDigestMismatch)?;
    if expected_root != path_info.node {
        return Err(DeltaSubstitutionError::RootDigestMismatch);
    }

    if verify_pathinfo_trusted(&path_info, trusted_keys).is_err() {
        return full_artifact_fallback(&fallback_ctx, DeltaFallbackReason::UntrustedDeltaPathInfo, full_transfer_bytes)
            .await;
    }

    debug_assert!(!request.output_name.is_empty());
    let stored = persist_artifact_attestation(state_dir, store_dir, &path_info, &request.output_name, None)
        .await
        .map_err(|e| DeltaSubstitutionError::Attestation(format!("{e}")))?;
    Ok(DeltaFetchOutcome {
        acceptance: DeltaAcceptanceMode::Delta,
        path_info,
        transferred_bytes: stats.transferred_bytes,
        full_transfer_bytes,
        attestation_digest: stored.digest.to_hex(),
        stats,
    })
}

fn receive_delta_frames(
    authority: &InMemoryDeltaAuthority,
    session_id: &str,
    has_set: &DeltaReceiverHasSet,
    receiver: &mut DeltaReceiverState,
) -> Result<(PathInfo, DeltaTransferStats), DeltaSubstitutionError> {
    let mut final_path_info: Option<PathInfo> = None;
    debug_assert!(!session_id.is_empty());
    let stats = authority.stream_missing(session_id, has_set, |frame| {
        match frame {
            DeltaTransferFrame::Blob { digest, bytes } => {
                receiver.retained.retain_blob(digest, bytes);
            }
            DeltaTransferFrame::Chunk {
                parent_digest: _,
                chunk_digest,
                chunk_index: _,
                bytes,
            } => {
                receiver.retained.retain_chunk(chunk_digest, bytes);
            }
            DeltaTransferFrame::FinalPathInfo { path_info } => {
                final_path_info = Some(path_info);
            }
        }
        Ok(())
    })?;
    let path_info = final_path_info.ok_or(DeltaSubstitutionError::MissingFinalPathInfo)?;
    Ok((path_info, stats))
}

fn stream_missing_node<F>(
    node: &crate::ArtifactNode,
    manifest: &ReceiverManifest,
    catalog: &ContentCatalog,
    stats: &mut DeltaTransferStats,
    on_frame: &mut F,
) -> Result<(), DeltaSubstitutionError>
where
    F: FnMut(DeltaTransferFrame) -> Result<(), DeltaSubstitutionError>,
{
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        match current {
            crate::ArtifactNode::Directory(directory) => {
                let directory_digest = b3_digest_from_delta(directory.digest);
                if manifest_has_known_directory(manifest, directory_digest) {
                    continue;
                }
                for child in directory.children.iter().rev() {
                    stack.push(child);
                }
            }
            crate::ArtifactNode::Blob(blob) => {
                let blob_digest = b3_digest_from_delta(blob.digest);
                if manifest_has_known_blob(manifest, blob_digest) {
                    continue;
                }
                if blob.chunks.is_empty() {
                    let bytes = catalog
                        .full_blobs
                        .get(&blob_digest)
                        .cloned()
                        .ok_or(DeltaSubstitutionError::MissingSenderBlob(blob_digest))?;
                    stats.record_blob(bytes.len());
                    on_frame(DeltaTransferFrame::Blob {
                        digest: blob_digest,
                        bytes,
                    })?;
                    continue;
                }

                enum ChunkEmission {
                    NoneSent,
                    Sent,
                }
                let mut emission = ChunkEmission::NoneSent;
                for (chunk_index, chunk) in blob.chunks.iter().enumerate() {
                    let chunk_digest = b3_digest_from_delta(chunk.digest);
                    if manifest_has_known_chunk(manifest, chunk_digest) {
                        continue;
                    }
                    let chunk_bytes = catalog
                        .chunks
                        .get(&blob_digest)
                        .and_then(|chunks| chunks.get(chunk_index))
                        .cloned()
                        .ok_or(DeltaSubstitutionError::MissingSenderChunk(chunk_digest))?;
                    stats.record_chunk(chunk_bytes.len());
                    on_frame(DeltaTransferFrame::Chunk {
                        parent_digest: blob_digest,
                        chunk_digest,
                        chunk_index: chunk_index as u32,
                        bytes: chunk_bytes,
                    })?;
                    emission = ChunkEmission::Sent;
                }
                if matches!(emission, ChunkEmission::NoneSent) && !manifest_has_known_blob(manifest, blob_digest) {
                    let bytes = catalog
                        .full_blobs
                        .get(&blob_digest)
                        .cloned()
                        .ok_or(DeltaSubstitutionError::MissingSenderBlob(blob_digest))?;
                    stats.record_blob(bytes.len());
                    on_frame(DeltaTransferFrame::Blob {
                        digest: blob_digest,
                        bytes,
                    })?;
                }
            }
            crate::ArtifactNode::Symlink { .. } => {}
        }
    }
    Ok(())
}

fn ensure_fixture_content_available(outputs: &[OutputFixture], retained: &RetainedContentStore) -> Option<()> {
    for output in outputs {
        ensure_node_content_available(&output.root, retained)?;
    }
    Some(())
}

fn ensure_node_content_available(node: &crate::ArtifactNode, retained: &RetainedContentStore) -> Option<()> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        match current {
            crate::ArtifactNode::Directory(directory) => {
                for child in directory.children.iter().rev() {
                    stack.push(child);
                }
            }
            crate::ArtifactNode::Blob(blob) => {
                let blob_digest = b3_digest_from_delta(blob.digest);
                if retained.has_blob(&blob_digest) {
                    continue;
                }
                if blob.chunks.is_empty() {
                    return None;
                }
                for chunk in &blob.chunks {
                    let chunk_digest = b3_digest_from_delta(chunk.digest);
                    if !retained.has_chunk(&chunk_digest) {
                        return None;
                    }
                }
            }
            crate::ArtifactNode::Symlink { .. } => {}
        }
    }
    Some(())
}

fn output_root_node(outputs: &[OutputFixture], output_name: &str) -> Option<Node> {
    outputs
        .iter()
        .find(|output| output.output_id == output_name)
        .and_then(|output| fixture_node(&output.root))
}

fn fixture_node(node: &crate::ArtifactNode) -> Option<Node> {
    match node {
        crate::ArtifactNode::Directory(directory) => Some(Node::Directory {
            digest: b3_digest_from_delta(directory.digest),
            size: directory.children.len() as u64,
        }),
        crate::ArtifactNode::Blob(blob) => Some(Node::File {
            digest: b3_digest_from_delta(blob.digest),
            size: blob.size_bytes,
            executable: false,
        }),
        crate::ArtifactNode::Symlink { target } => Some(Node::Symlink {
            target: snix_castore::SymlinkTarget::try_from(target.as_str()).ok()?,
        }),
    }
}

fn compute_pathinfo_fingerprint(path_info: &PathInfo) -> String {
    let store_path_ref: StorePathRef = path_info.store_path.as_ref();
    let references = path_info.references.iter().map(|value| value.as_ref()).collect::<Vec<_>>();
    fingerprint(&store_path_ref, &path_info.nar_sha256, path_info.nar_size, references.iter())
}

fn verify_pathinfo_trusted(path_info: &PathInfo, trusted_keys: &[VerifyingKey]) -> Result<(), ()> {
    if trusted_keys.is_empty() {
        return Err(());
    }
    if path_info.signatures.is_empty() {
        return Err(());
    }
    let fingerprint = compute_pathinfo_fingerprint(path_info);
    let is_trusted = path_info.signatures.iter().any(|signature| {
        let signature_ref = signature.as_ref();
        trusted_keys.iter().any(|key| key.verify(&fingerprint, &signature_ref))
    });
    if is_trusted { Ok(()) } else { Err(()) }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use nix_compat::narinfo::Signature;
    use nix_compat::narinfo::SigningKey;
    use nix_compat::narinfo::parse_keypair;
    use nix_compat::store_path::StorePath;

    use super::*;
    use crate::ArtifactNode;
    use crate::BlobNode;
    use crate::ChunkRef;
    use crate::DirectoryNode;

    const TRUSTED_KEYPAIR: &str =
        "cache.example.com-1:cCta2MEsRNuYCgWYyeRXLyfoFpKhQJKn8gLMeXWAb7vIpRKKo/3JoxJ24OYa3DxT2JVV38KjK/1ywHWuMe2JEw==";

    fn parse_test_keypair(line: &str) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        parse_keypair(line).unwrap()
    }

    fn generated_untrusted_keypair() -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let dalek_signing = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let dalek_verifying = dalek_signing.verifying_key();
        (
            SigningKey::new("other-cache-1".to_owned(), dalek_signing),
            VerifyingKey::new("other-cache-1".to_owned(), dalek_verifying),
        )
    }

    fn digest_for(label: &str) -> B3Digest {
        blake3::hash(label.as_bytes()).into()
    }

    fn chunk(bytes: &[u8]) -> ChunkRef {
        ChunkRef {
            digest: blake3::hash(bytes).into(),
            size_bytes: bytes.len() as u64,
        }
    }

    fn chunked_blob(_label: &str, parts: &[&[u8]]) -> (ArtifactNode, Vec<Vec<u8>>) {
        let full = parts.iter().flat_map(|part| part.iter().copied()).collect::<Vec<_>>();
        let refs = parts.iter().map(|part| chunk(part)).collect::<Vec<_>>();
        (
            ArtifactNode::Blob(BlobNode {
                digest: blake3::hash(&full).into(),
                size_bytes: full.len() as u64,
                chunks: refs,
            }),
            parts.iter().map(|part| part.to_vec()).collect(),
        )
    }

    fn flat_blob(bytes: &[u8]) -> ArtifactNode {
        ArtifactNode::Blob(BlobNode {
            digest: blake3::hash(bytes).into(),
            size_bytes: bytes.len() as u64,
            chunks: Vec::new(),
        })
    }

    fn dir(label: &str, children: Vec<ArtifactNode>) -> ArtifactNode {
        ArtifactNode::Directory(DirectoryNode {
            digest: digest_for(&format!("dir:{label}")),
            children,
        })
    }

    fn fixture(output_id: &str, root: ArtifactNode) -> ClosureFixture {
        ClosureFixture {
            store_prefix: "/nix/store".to_owned(),
            outputs: vec![OutputFixture {
                output_id: output_id.to_owned(),
                root,
            }],
        }
    }

    fn store_path(name: &str, byte: u8) -> StorePath<String> {
        StorePath::from_name_and_digest_fixed(name, [byte; 20]).unwrap()
    }

    fn signed_path_info(
        store_path: StorePath<String>,
        root: &ArtifactNode,
        signing_key: &SigningKey<ed25519_dalek::SigningKey>,
    ) -> PathInfo {
        let mut path_info = PathInfo {
            store_path,
            node: fixture_node(root).expect("fixture node"),
            references: vec![],
            nar_size: crate::model::artifact_full_transfer_bytes(root),
            nar_sha256: [7u8; 32],
            signatures: vec![],
            deriver: None,
            ca: None,
        };
        let fingerprint = compute_pathinfo_fingerprint(&path_info);
        let signature: Signature<String> = signing_key.sign(fingerprint.as_bytes()).to_owned();
        path_info.signatures.push(signature);
        path_info
    }

    fn authority_for_sender(
        output_name: &str,
        sender: ClosureFixture,
        root: &ArtifactNode,
        catalog: ContentCatalog,
        delta_signing_key: &SigningKey<ed25519_dalek::SigningKey>,
        full_signing_key: &SigningKey<ed25519_dalek::SigningKey>,
    ) -> InMemoryDeltaAuthority {
        InMemoryDeltaAuthority {
            authority_prefix: "/cache.example.com".to_owned(),
            support_delta: true,
            sender,
            catalog,
            output_name: output_name.to_owned(),
            delta_path_info: signed_path_info(store_path(output_name, 9), root, delta_signing_key),
            full_artifact_path_info: signed_path_info(store_path(output_name, 9), root, full_signing_key),
        }
    }

    fn client_offer_v1() -> NegotiationOffer {
        NegotiationOffer::protocol_v1()
    }

    fn temp_state_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crunch-delta-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn http_endpoints_share_cache_authority() {
        let endpoints = DeltaHttpEndpoints::under_cache_authority("/binary-cache");
        assert!(endpoints.capability_path.starts_with("/binary-cache/"));
        assert!(endpoints.candidate_path.starts_with("/binary-cache/"));
        assert!(endpoints.has_set_path.starts_with("/binary-cache/"));
        assert!(endpoints.stream_path.starts_with("/binary-cache/"));
    }

    #[tokio::test]
    async fn finalized_ca_planning_uses_post_rewrite_bytes_only() {
        let final_parts = [b"hello ".as_slice(), b"/nix/store/final".as_slice()];
        let provisional_parts = [b"hello ".as_slice(), b"/nix/store/prov!".as_slice()];
        let (final_blob, final_chunk_bytes) = chunked_blob("final", &final_parts);
        let (provisional_blob, provisional_chunk_bytes) = chunked_blob("provisional", &provisional_parts);
        let sender = fixture("out", dir("final-root", vec![final_blob.clone()]));
        let receiver_store = fixture("local", dir("provisional-root", vec![provisional_blob.clone()]));
        let mut receiver = DeltaReceiverState {
            receiver_store,
            retained: RetainedContentStore::default(),
        };
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let mut catalog = ContentCatalog::default();
        let final_blob_digest = match &final_blob {
            ArtifactNode::Blob(blob) => blob.digest,
            _ => unreachable!(),
        };
        let final_blob_b3_digest = b3_digest_from_delta(final_blob_digest);
        catalog.insert_chunks(final_blob_b3_digest, final_chunk_bytes);
        catalog.insert_blob(final_blob_b3_digest, final_parts.concat());
        let authority = authority_for_sender(
            "out",
            sender.clone(),
            &sender.outputs[0].root,
            catalog,
            &trusted_signing,
            &trusted_signing,
        );

        // Seed retained store with provisional chunks only. If planning used pre-rewrite bytes,
        // it would incorrectly reuse them and transfer zero bytes.
        if let ArtifactNode::Blob(blob) = provisional_blob {
            receiver.retained.retain_blob(b3_digest_from_delta(blob.digest), provisional_parts.concat());
            for (index, part) in provisional_chunk_bytes.into_iter().enumerate() {
                receiver.retained.retain_chunk(b3_digest_from_delta(blob.chunks[index].digest), part);
            }
        }

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/final-out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("ca-finalized"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::Delta);
        assert!(outcome.transferred_bytes > 0, "post-rewrite bytes must trigger transfer");
    }

    #[tokio::test]
    async fn delta_transfer_reuses_v1_content_and_sends_only_missing_bytes() {
        let shared = b"shared-shared-shared-shared".repeat(8192);
        let changed = b"changed-changed-changed-changed".repeat(8192);
        let (sender_blob, sender_chunk_bytes) = chunked_blob("v2", &[shared.as_slice(), changed.as_slice()]);
        let (receiver_blob, receiver_chunk_bytes) =
            chunked_blob("v1", &[shared.as_slice(), b"old-old-old-old".repeat(8192).as_slice()]);
        let sender_root = dir("v2-root", vec![sender_blob.clone()]);
        let sender = fixture("out", sender_root.clone());
        let receiver_store = fixture("local", dir("v1-root", vec![receiver_blob.clone()]));
        let mut receiver = DeltaReceiverState {
            receiver_store,
            retained: RetainedContentStore::default(),
        };
        if let ArtifactNode::Blob(blob) = receiver_blob {
            receiver.retained.retain_blob(
                b3_digest_from_delta(blob.digest),
                [shared.clone(), b"old-old-old-old".repeat(8192)].concat(),
            );
            for (index, part) in receiver_chunk_bytes.into_iter().enumerate() {
                receiver.retained.retain_chunk(b3_digest_from_delta(blob.chunks[index].digest), part);
            }
        }

        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let mut catalog = ContentCatalog::default();
        let sender_blob_digest = match &sender_blob {
            ArtifactNode::Blob(blob) => blob.digest,
            _ => unreachable!(),
        };
        let sender_blob_b3_digest = b3_digest_from_delta(sender_blob_digest);
        catalog.insert_chunks(sender_blob_b3_digest, sender_chunk_bytes.clone());
        catalog.insert_blob(sender_blob_b3_digest, [shared.clone(), changed.clone()].concat());
        let authority =
            authority_for_sender("out", sender.clone(), &sender_root, catalog, &trusted_signing, &trusted_signing);

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("reuse-v1"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::Delta);
        assert_eq!(outcome.transferred_bytes, changed.len() as u64);
        assert!(outcome.transferred_bytes < outcome.full_transfer_bytes);
        assert_eq!(outcome.stats.streamed_chunk_count, 1);
    }

    #[tokio::test]
    async fn untrusted_delta_pathinfo_falls_back_per_policy() {
        let blob = flat_blob(b"trusted fallback body");
        let sender_root = dir("fallback-root", vec![blob.clone()]);
        let sender = fixture("out", sender_root.clone());
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let (untrusted_signing, _) = generated_untrusted_keypair();
        let mut catalog = ContentCatalog::default();
        if let ArtifactNode::Blob(blob) = &blob {
            catalog.insert_blob(b3_digest_from_delta(blob.digest), b"trusted fallback body".to_vec());
        }
        let authority =
            authority_for_sender("out", sender, &sender_root, catalog, &untrusted_signing, &trusted_signing);
        let mut receiver = DeltaReceiverState::default();

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("fallback-untrusted"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(
            outcome.acceptance,
            DeltaAcceptanceMode::FullArtifactFallback(DeltaFallbackReason::UntrustedDeltaPathInfo)
        );
        assert_eq!(outcome.transferred_bytes, outcome.full_transfer_bytes);
    }

    #[tokio::test]
    async fn legacy_cache_without_delta_endpoints_falls_back_to_full_artifact() {
        let blob = flat_blob(b"legacy-cache-body");
        let sender_root = dir("legacy-root", vec![blob.clone()]);
        let sender = fixture("out", sender_root.clone());
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let mut catalog = ContentCatalog::default();
        if let ArtifactNode::Blob(blob) = &blob {
            catalog.insert_blob(b3_digest_from_delta(blob.digest), b"legacy-cache-body".to_vec());
        }
        let mut authority =
            authority_for_sender("out", sender, &sender_root, catalog, &trusted_signing, &trusted_signing);
        authority.support_delta = false;
        let mut receiver = DeltaReceiverState::default();

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("legacy-cache"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::FullArtifactFallback(DeltaFallbackReason::LegacyCache));
        assert_eq!(outcome.transferred_bytes, outcome.full_transfer_bytes);
    }

    #[tokio::test]
    async fn interrupted_transfer_keeps_verified_chunks_and_discards_session_state() {
        let first = b"first-first-first-first".repeat(8192);
        let second = b"second-second-second-second".repeat(8192);
        let (sender_blob, sender_chunks) = chunked_blob("resume", &[first.as_slice(), second.as_slice()]);
        let sender_root = dir("resume-root", vec![sender_blob.clone()]);
        let sender = fixture("out", sender_root.clone());
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let mut catalog = ContentCatalog::default();
        let sender_blob_digest = match &sender_blob {
            ArtifactNode::Blob(blob) => blob.digest,
            _ => unreachable!(),
        };
        let sender_blob_b3_digest = b3_digest_from_delta(sender_blob_digest);
        catalog.insert_chunks(sender_blob_b3_digest, sender_chunks.clone());
        catalog.insert_blob(sender_blob_b3_digest, [first.clone(), second.clone()].concat());
        let authority =
            authority_for_sender("out", sender.clone(), &sender_root, catalog, &trusted_signing, &trusted_signing);
        let mut receiver = DeltaReceiverState::default();
        let request = DeltaFetchRequest {
            logical_path: "/nix/store/out".to_owned(),
            output_name: "out".to_owned(),
        };

        let candidate = authority.request_candidates(&request, &client_offer_v1()).unwrap().unwrap();
        let manifest = receiver.build_manifest_for(&candidate.sender).await.unwrap();
        let has_set = DeltaReceiverHasSet { manifest };
        let mut seen_first_chunk = false;
        let _ = authority.stream_missing(&candidate.session_id, &has_set, |frame| {
            if let DeltaTransferFrame::Chunk {
                chunk_digest, bytes, ..
            } = frame
            {
                receiver.retained.retain_chunk(chunk_digest, bytes);
                seen_first_chunk = true;
                return Err(DeltaSubstitutionError::MissingFinalPathInfo);
            }
            Ok(())
        });
        assert!(seen_first_chunk, "interrupted session must verify at least one chunk");
        assert_eq!(receiver.retained.chunks.len(), 1, "verified chunk must stay retained");

        let outcome = substitute_from_authority(
            &authority,
            &request,
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("resume"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::Delta);
        assert_eq!(outcome.stats.streamed_chunk_count, 1, "retry should send only remaining chunk");
    }

    #[tokio::test]
    async fn large_closure_streams_without_whole_closure_buffering() {
        let mut children = Vec::new();
        let mut catalog = ContentCatalog::default();
        for index in 0..16u32 {
            let part_a = vec![index as u8; 262_144];
            let part_b = vec![index.saturating_add(1) as u8; 262_144];
            let (blob, chunks) = chunked_blob(&format!("large-{index}"), &[part_a.as_slice(), part_b.as_slice()]);
            if let ArtifactNode::Blob(blob_node) = &blob {
                let blob_b3_digest = b3_digest_from_delta(blob_node.digest);
                catalog.insert_chunks(blob_b3_digest, chunks.clone());
                catalog.insert_blob(blob_b3_digest, [part_a, part_b].concat());
            }
            children.push(blob);
        }
        let sender_root = dir("large-root", children);
        let sender = fixture("out", sender_root.clone());
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let authority = authority_for_sender("out", sender, &sender_root, catalog, &trusted_signing, &trusted_signing);
        let mut receiver = DeltaReceiverState::default();

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("large-closure"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::Delta);
        assert!(outcome.stats.peak_active_directory_windows <= MAX_ACTIVE_DIRECTORY_WINDOWS);
        assert!(outcome.stats.peak_active_blob_windows <= MAX_ACTIVE_BLOB_WINDOWS);
        assert!(outcome.stats.peak_active_chunk_windows <= MAX_ACTIVE_CHUNK_WINDOWS);
        assert!(outcome.stats.peak_memory_bytes < outcome.full_transfer_bytes);
    }

    #[tokio::test]
    async fn substitution_adapter_keeps_async_store_and_network_in_shell() {
        let body = b"adapter-boundary-body";
        let blob = flat_blob(body);
        let sender_root = dir("adapter-root", vec![blob.clone()]);
        let sender = fixture("out", sender_root.clone());
        let (trusted_signing, trusted_verify) = parse_test_keypair(TRUSTED_KEYPAIR);
        let sender_blob_b3_digest = match &blob {
            ArtifactNode::Blob(blob_node) => b3_digest_from_delta(blob_node.digest),
            _ => unreachable!(),
        };
        let mut catalog = ContentCatalog::default();
        catalog.insert_blob(sender_blob_b3_digest, body.to_vec());
        let authority =
            authority_for_sender("out", sender.clone(), &sender_root, catalog, &trusted_signing, &trusted_signing);
        let mut receiver = DeltaReceiverState::default();

        let manifest = receiver.build_manifest_for(&sender).await.expect("manifest build should succeed");
        assert!(!manifest_has_known_blob(&manifest, sender_blob_b3_digest));

        let outcome = substitute_from_authority(
            &authority,
            &DeltaFetchRequest {
                logical_path: "/nix/store/out".to_owned(),
                output_name: "out".to_owned(),
            },
            &mut receiver,
            &client_offer_v1(),
            std::slice::from_ref(&trusted_verify),
            &temp_state_dir("adapter-boundary"),
            "/nix/store",
        )
        .await
        .unwrap();

        assert_eq!(outcome.acceptance, DeltaAcceptanceMode::Delta);
        assert_eq!(receiver.retained.full_blobs.get(&sender_blob_b3_digest), Some(&body.to_vec()));
    }

    #[test]
    fn zstd_patch_capability_advertisement_and_client_substitution_with_fallbacks() {
        let mut base = vec![0x3Cu8; 256 * 1024];
        for (idx, byte) in base.iter_mut().enumerate() {
            *byte = ((idx.wrapping_mul(31) ^ (idx >> 5)) & 0xFF) as u8;
        }
        let mut target = base.clone();
        for offset in (1024..target.len()).step_by(32 * 1024) {
            target[offset] ^= 0xA5;
        }

        let delta = crate::encode_zstd_patch_delta(&base, &target, &crate::ZstdPatchConfig::strict())
            .expect("encode strict zstd patch delta");
        let base_digest = blake3_digest(&base);
        let target_digest = blake3_digest(&target);

        let mut missing_base_target = base.clone();
        missing_base_target[0] ^= 0x55;
        let missing_base_digest = blake3_digest(b"absent-local-base");
        let missing_target_digest = blake3_digest(&missing_base_target);
        let missing_delta = crate::encode_zstd_patch_delta(
            b"absent-local-base",
            &missing_base_target,
            &crate::ZstdPatchConfig::default(),
        )
        .expect("encode delta for absent base");

        let mut elided = BTreeSet::new();
        elided.insert("lib/unchanged.so".to_owned());
        elided.insert("share/unchanged.dat".to_owned());

        let manifest = BaseRelativeManifestV2::new(
            blake3_digest(b"base-closure-v1"),
            blake3_digest(b"target-closure-v2"),
            elided,
            vec![
                BaseRelativeBlobEntry {
                    path: "bin/patched".to_owned(),
                    base_digest: Some(base_digest),
                    target_digest,
                    target_size: target.len() as u64,
                    strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                        pack_rel_path: "packs/delta.pack".to_owned(),
                        byte_offset: 0,
                        byte_len: delta.wire_len() as u64,
                        delta_header: delta.header.clone(),
                    },
                    fallback: Some(StaticHttpFallbackSource::FullNar {
                        nar_rel_path: "nar/patched.nar".to_owned(),
                        nar_size: target.len() as u64,
                    }),
                },
                BaseRelativeBlobEntry {
                    path: "bin/missing-base".to_owned(),
                    base_digest: Some(missing_base_digest),
                    target_digest: missing_target_digest,
                    target_size: missing_base_target.len() as u64,
                    strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                        pack_rel_path: "packs/delta.pack".to_owned(),
                        byte_offset: delta.wire_len() as u64,
                        byte_len: missing_delta.wire_len() as u64,
                        delta_header: missing_delta.header.clone(),
                    },
                    fallback: Some(StaticHttpFallbackSource::ChunkPackRange {
                        pack_rel_path: "packs/chunks.pack".to_owned(),
                        byte_offset: 0,
                        byte_len: missing_base_target.len() as u64,
                    }),
                },
            ],
        );

        let endpoints = DeltaHttpEndpoints::under_cache_authority("/binary-cache");
        assert_eq!(endpoints.zstd_patch_manifest_path(), "/binary-cache/delta/manifest.v2");
        let caps = DeltaCapabilityAdvertisement {
            supported_versions: vec![crate::PROTOCOL_VERSION_V1],
            supported_chunk_profiles: vec![chunk_profile_wire_v1()],
            endpoints,
        };
        assert!(caps.zstd_patch_v1());

        let mut catalog = ContentCatalog::default();
        catalog.insert_blob_by_raw_digest(target_digest, target.clone());
        catalog.insert_chunks_by_raw_digest(missing_target_digest, vec![missing_base_target.clone()]);

        let mut pack = Vec::new();
        pack.extend_from_slice(&delta.wire_bytes);
        pack.extend_from_slice(&missing_delta.wire_bytes);

        let mut receiver = DeltaReceiverState::default();
        receiver.retained.retain_blob_by_raw_digest(base_digest, base.clone());

        let client = DeltaSubstitutionClient::new();
        assert!(client.zstd_patch_v1);
        let outcome = client
            .fetch_with_zstd_patch_manifest(
                &manifest,
                &mut receiver,
                |pack_rel_path, off, len| {
                    let source = match pack_rel_path {
                        "packs/delta.pack" => pack.as_slice(),
                        "packs/chunks.pack" => missing_base_target.as_slice(),
                        other => {
                            return Err(ZstdPatchError::HttpRangeFetchFailed {
                                pack_rel_path: other.to_owned(),
                                byte_offset: off,
                                byte_len: len,
                                detail: "unknown pack".to_owned(),
                            });
                        }
                    };
                    Ok(source[off as usize..(off + len) as usize].to_vec())
                },
                |entry, _reason| catalog.fallback_bytes_for_entry(entry),
            )
            .expect("zstd patch substitution with mixed hit + missing-base fallback");

        assert_eq!(outcome.patch_hits, 1);
        assert_eq!(outcome.elided_count, 2);
        assert_eq!(outcome.fallback_count, 1);
        assert_eq!(outcome.fallback_reasons.len(), 1);
        assert_eq!(outcome.fallback_reasons[0].0, "bin/missing-base");
        assert_eq!(outcome.fallback_reasons[0].1, ZstdPatchFallbackReason::MissingLocalBase {
            required_base_digest: missing_base_digest,
        });
        assert_eq!(outcome.reconstructed_blobs.get("bin/patched"), Some(&target));
        assert_eq!(outcome.reconstructed_blobs.get("bin/missing-base"), Some(&missing_base_target));
        assert!(outcome.wire_bytes < outcome.raw_bytes);
        assert!(outcome.saved_bytes() > 200_000);

        // Direct local patch apply helper.
        let mut direct_receiver = DeltaReceiverState::default();
        direct_receiver.retained.retain_blob_by_raw_digest(base_digest, base.clone());
        let direct = direct_receiver
            .apply_local_zstd_patch_delta(base_digest, &delta.wire_bytes, &ZstdPatchLimits::default())
            .expect("direct local patch apply");
        assert_eq!(direct, target);
        assert_eq!(direct_receiver.retained.load_blob_by_raw_digest(target_digest), Some(target.clone()));

        // HTTP range error falls back cleanly without failing the manifest.
        let mut http_err_receiver = DeltaReceiverState::default();
        http_err_receiver.retained.retain_blob_by_raw_digest(base_digest, base.clone());
        let http_err_outcome = client
            .fetch_with_zstd_patch_manifest(
                &manifest,
                &mut http_err_receiver,
                |pack_rel_path, byte_offset, byte_len| {
                    Err(ZstdPatchError::HttpRangeFetchFailed {
                        pack_rel_path: pack_rel_path.to_owned(),
                        byte_offset,
                        byte_len,
                        detail: "simulated 503".to_owned(),
                    })
                },
                |entry, _reason| catalog.fallback_bytes_for_entry(entry),
            )
            .expect("HTTP error must fall back cleanly");
        assert_eq!(http_err_outcome.patch_hits, 0);
        assert_eq!(http_err_outcome.fallback_count, 2);
        assert_eq!(http_err_outcome.reconstructed_blobs.get("bin/patched"), Some(&target));
        assert!(matches!(
            &http_err_outcome.fallback_reasons[0],
            (path, ZstdPatchFallbackReason::HttpRangeFetchError { .. }) if path == "bin/patched"
        ));

        // Disabling zstd_patch_v1 bypasses delta ranges and falls back cleanly.
        let mut disabled_receiver = DeltaReceiverState::default();
        disabled_receiver.retained.retain_blob_by_raw_digest(base_digest, base);
        let disabled_outcome = DeltaSubstitutionClient::new()
            .with_zstd_patch_v1(false)
            .fetch_with_zstd_patch_manifest(
                &manifest,
                &mut disabled_receiver,
                |_pack, _off, _len| panic!("HTTP delta range must not be fetched when zstd_patch_v1 is disabled"),
                |entry, _reason| catalog.fallback_bytes_for_entry(entry),
            )
            .expect("disabled zstd_patch_v1 falls back cleanly");
        assert_eq!(disabled_outcome.patch_hits, 0);
        assert_eq!(disabled_outcome.fallback_count, 2);
        assert_eq!(disabled_outcome.reconstructed_blobs.get("bin/patched"), Some(&target));
    }

    #[test]
    fn substitution_plan_typestate_transitions_are_explicit_and_monotone() {
        let mut base = vec![0x42u8; 32 * 1024];
        for (idx, b) in base.iter_mut().enumerate() {
            *b = ((idx.wrapping_mul(37) ^ (idx >> 4)) & 0xFF) as u8;
        }
        let mut target = base.clone();
        target[128] ^= 0xFF;
        let base_digest = blake3_digest(&base);
        let target_digest = blake3_digest(&target);
        let delta = crate::encode_zstd_patch_delta(&base, &target, &crate::ZstdPatchConfig::default()).unwrap();

        let patch_entry = BaseRelativeBlobEntry {
            path: "bin/app".to_owned(),
            base_digest: Some(base_digest),
            target_digest,
            target_size: target.len() as u64,
            strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                pack_rel_path: "packs/delta.pack".to_owned(),
                byte_offset: 0,
                byte_len: delta.wire_len() as u64,
                delta_header: delta.header.clone(),
            },
            fallback: Some(StaticHttpFallbackSource::FullNar {
                nar_rel_path: "nar/app.nar".to_owned(),
                nar_size: target.len() as u64,
            }),
        };

        // 1. Empty receiver -> FullNar(MissingLocalBase).
        let empty_receiver = DeltaReceiverState::default();
        assert_eq!(SubstitutionPlan::resolve(&patch_entry, &empty_receiver, true), SubstitutionPlan::FullNar {
            path: "bin/app".to_owned(),
            target_digest,
            target_size: target.len() as u64,
            reason: ZstdPatchFallbackReason::MissingLocalBase {
                required_base_digest: base_digest,
            },
        });

        // 2. Receiver with base blob -> DeltaPatch; downgrading transitions monotonically to
        //    FullNar.
        let mut base_receiver = DeltaReceiverState::default();
        base_receiver.retained.retain_blob_by_raw_digest(base_digest, base.clone());
        let delta_plan = SubstitutionPlan::resolve(&patch_entry, &base_receiver, true);
        assert!(matches!(delta_plan, SubstitutionPlan::DeltaPatch {
            base_digest: bd,
            target_digest: td,
            ..
        } if bd == base_digest && td == target_digest));
        let downgraded = delta_plan.downgrade_to_full_nar(ZstdPatchFallbackReason::HttpRangeFetchError {
            detail: "503".to_owned(),
        });
        assert_eq!(downgraded, SubstitutionPlan::FullNar {
            path: "bin/app".to_owned(),
            target_digest,
            target_size: target.len() as u64,
            reason: ZstdPatchFallbackReason::HttpRangeFetchError {
                detail: "503".to_owned(),
            },
        });

        // 3. Disabling zstd_patch_v1 resolves directly to FullNar(StrategyRequestedFallback).
        assert_eq!(SubstitutionPlan::resolve(&patch_entry, &base_receiver, false), SubstitutionPlan::FullNar {
            path: "bin/app".to_owned(),
            target_digest,
            target_size: target.len() as u64,
            reason: ZstdPatchFallbackReason::StrategyRequestedFallback,
        });

        // 4. Receiver already holding verified target -> DirectLocal (cannot downgrade to FullNar).
        let mut local_receiver = DeltaReceiverState::default();
        local_receiver.retained.retain_blob_by_raw_digest(target_digest, target.clone());
        let direct = SubstitutionPlan::resolve(&patch_entry, &local_receiver, true);
        assert_eq!(direct, SubstitutionPlan::DirectLocal {
            path: "bin/app".to_owned(),
            target_digest,
            local_bytes: target.clone(),
        });
        assert_eq!(direct.clone().downgrade_to_full_nar(ZstdPatchFallbackReason::TargetDigestMismatch), direct);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn async_zstd_patch_manifest_fetches_ranges_and_fallbacks_in_parallel() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let mut base = vec![0x5Au8; 64 * 1024];
        for (idx, b) in base.iter_mut().enumerate() {
            *b = ((idx.wrapping_mul(17) ^ (idx >> 3)) & 0xFF) as u8;
        }
        let base_digest = blake3_digest(&base);

        let mut entries = Vec::new();
        let mut packs: HashMap<String, Vec<u8>> = HashMap::new();
        let mut catalog = ContentCatalog::default();
        let mut expected_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();

        // 4 independent DeltaPatch entries across distinct pack files (forcing 4 separate HTTP
        // ranges).
        for idx in 0..4u8 {
            let mut target = base.clone();
            target[(idx as usize) * 1024 + 7] ^= 0xC3;
            let target_digest = blake3_digest(&target);
            let delta = crate::encode_zstd_patch_delta(&base, &target, &crate::ZstdPatchConfig::strict()).unwrap();
            let pack_name = format!("packs/delta-{idx}.pack");
            packs.insert(pack_name.clone(), delta.wire_bytes.clone());
            catalog.insert_blob_by_raw_digest(target_digest, target.clone());
            let path = format!("bin/patched-{idx}");
            expected_blobs.insert(path.clone(), target.clone());
            entries.push(BaseRelativeBlobEntry {
                path,
                base_digest: Some(base_digest),
                target_digest,
                target_size: target.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: pack_name,
                    byte_offset: 0,
                    byte_len: delta.wire_len() as u64,
                    delta_header: delta.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: format!("nar/patched-{idx}.nar"),
                    nar_size: target.len() as u64,
                }),
            });
        }

        // 2 FullNar entries (missing local base, no chunk-pack fallback -> fetched concurrently via
        // try_join!).
        for idx in 0..2u8 {
            let mut target = base.clone();
            target[500 + (idx as usize)] ^= 0x99;
            let target_digest = blake3_digest(&target);
            let missing_base_bytes = format!("absent-base-{idx}").into_bytes();
            let missing_base_digest = blake3_digest(&missing_base_bytes);
            let dummy_delta =
                crate::encode_zstd_patch_delta(&missing_base_bytes, &target, &crate::ZstdPatchConfig::default())
                    .unwrap();
            catalog.insert_blob_by_raw_digest(target_digest, target.clone());
            let path = format!("bin/fallback-{idx}");
            expected_blobs.insert(path.clone(), target.clone());
            entries.push(BaseRelativeBlobEntry {
                path,
                base_digest: Some(missing_base_digest),
                target_digest,
                target_size: target.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: format!("packs/unused-{idx}.pack"),
                    byte_offset: 0,
                    byte_len: dummy_delta.wire_len() as u64,
                    delta_header: dummy_delta.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: format!("nar/fallback-{idx}.nar"),
                    nar_size: target.len() as u64,
                }),
            });
        }

        // 1 DirectLocal entry already retained on the receiver (zero remote I/O).
        let local_target = b"already-retained-local-blob-payload".to_vec();
        let local_target_digest = blake3_digest(&local_target);
        expected_blobs.insert("bin/direct-local".to_owned(), local_target.clone());
        entries.push(BaseRelativeBlobEntry {
            path: "bin/direct-local".to_owned(),
            base_digest: None,
            target_digest: local_target_digest,
            target_size: local_target.len() as u64,
            strategy: StaticHttpBlobStrategy::FullNarFallback {
                nar_rel_path: "nar/direct-local.nar".to_owned(),
                nar_size: local_target.len() as u64,
            },
            fallback: None,
        });

        let manifest = BaseRelativeManifestV2::new(
            blake3_digest(b"parallel-base"),
            blake3_digest(b"parallel-target"),
            BTreeSet::new(),
            entries,
        );

        let mut receiver = DeltaReceiverState::default();
        receiver.retained.retain_blob_by_raw_digest(base_digest, base.clone());
        receiver.retained.retain_blob_by_raw_digest(local_target_digest, local_target);

        let packs = Arc::new(packs);
        let catalog = Arc::new(catalog);
        let active = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let client = DeltaSubstitutionClient::new();
        let plans = client.plan_manifest_substitutions(&manifest, &receiver);
        assert_eq!(plans.iter().filter(|p| matches!(p, SubstitutionPlan::DeltaPatch { .. })).count(), 4);
        assert_eq!(plans.iter().filter(|p| matches!(p, SubstitutionPlan::FullNar { .. })).count(), 2);
        assert_eq!(plans.iter().filter(|p| matches!(p, SubstitutionPlan::DirectLocal { .. })).count(), 1);

        let outcome = client
            .fetch_with_zstd_patch_manifest_async(
                &manifest,
                &mut receiver,
                {
                    let packs = Arc::clone(&packs);
                    let active = Arc::clone(&active);
                    let max_in_flight = Arc::clone(&max_in_flight);
                    move |pack_rel_path, off, len| {
                        let packs = Arc::clone(&packs);
                        let active = Arc::clone(&active);
                        let max_in_flight = Arc::clone(&max_in_flight);
                        async move {
                            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                            max_in_flight.fetch_max(cur, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            let res = packs
                                .get(&pack_rel_path)
                                .map(|buf| buf[off as usize..(off + len) as usize].to_vec())
                                .ok_or_else(|| ZstdPatchError::HttpRangeFetchFailed {
                                    pack_rel_path,
                                    byte_offset: off,
                                    byte_len: len,
                                    detail: "unknown pack".to_owned(),
                                });
                            active.fetch_sub(1, Ordering::SeqCst);
                            res
                        }
                    }
                },
                {
                    let catalog = Arc::clone(&catalog);
                    let active = Arc::clone(&active);
                    let max_in_flight = Arc::clone(&max_in_flight);
                    move |entry, _reason| {
                        let catalog = Arc::clone(&catalog);
                        let active = Arc::clone(&active);
                        let max_in_flight = Arc::clone(&max_in_flight);
                        async move {
                            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                            max_in_flight.fetch_max(cur, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            let res = catalog.fallback_bytes_for_entry(&entry);
                            active.fetch_sub(1, Ordering::SeqCst);
                            res
                        }
                    }
                },
            )
            .await
            .expect("async parallel manifest substitution");

        assert_eq!(outcome.patch_hits, 4);
        assert_eq!(outcome.fallback_count, 2);
        assert_eq!(outcome.reconstructed_blobs, expected_blobs);
        assert!(outcome.wire_bytes < outcome.raw_bytes);
        let peak = max_in_flight.load(Ordering::SeqCst);
        assert!(peak > 1, "expected overlapping in-flight fetches > 1 across try_join!/buffer_unordered, got {peak}");
    }
}
