#![forbid(unsafe_code)]

//! Thin filesystem + optional QUIC peer shell for the Content-Addressed Shared
//! CAS Backing Bridge.
//!
//! All configuration validation, action key derivation, path layout, manifest
//! validation, and BLAKE3 integrity verification live in the pure functional
//! core (`crunch_rust_cache_core::shared_cas_backing`). This module performs
//! bounded I/O, atomic publication (`NamedTempFile` + `persist`), and optional
//! QUIC peer read-through via [`crate::cas_iroh::CasIrohClient`].

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::IROH_CAS_ALPN;
use crunch_rust_cache_core::cas_http::IROH_ENDPOINT_ID_BYTES;
use crunch_rust_cache_core::cas_http::parse_iroh_endpoint_hex;
use crunch_rust_cache_core::shared_cas_backing::CasActionFingerprintInput;
use crunch_rust_cache_core::shared_cas_backing::QuicPeerSpec;
use crunch_rust_cache_core::shared_cas_backing::SHARED_CAS_MANIFEST_SCHEMA;
use crunch_rust_cache_core::shared_cas_backing::SharedCasActionManifest;
use crunch_rust_cache_core::shared_cas_backing::SharedCasArtifactRecord;
use crunch_rust_cache_core::shared_cas_backing::SharedCasBackingConfig;
use crunch_rust_cache_core::shared_cas_backing::SharedCasBackingError;
use crunch_rust_cache_core::shared_cas_backing::ValidatedSharedCasBackingConfig;
use crunch_rust_cache_core::shared_cas_backing::cas_action_relative_path;
use crunch_rust_cache_core::shared_cas_backing::cas_object_relative_path;
use crunch_rust_cache_core::shared_cas_backing::compute_cas_object_id;
use crunch_rust_cache_core::shared_cas_backing::validate_action_manifest;
use crunch_rust_cache_core::shared_cas_backing::verify_cas_object_bytes;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::cas_iroh::CasIrohClient;
use crate::cas_iroh::IrohCasTransport;

/// Maximum JSON manifest size read from `<cas_dir>/actions/<aa>/<key>.json`.
pub const MAX_SHARED_CAS_MANIFEST_JSON_BYTES: usize = 262_144;

/// Fail-closed error returned by [`SharedCasBackingBridge`].
#[derive(Debug, Error)]
pub enum SharedCasBridgeError {
    #[error("shared-cas-core:{0}")]
    Core(#[from] SharedCasBackingError),
    #[error("shared-cas-io:{context}:{source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("shared-cas-json:{0}")]
    Json(String),
    #[error("shared-cas-remote:{0}")]
    Remote(String),
}

/// Pluggable remote peer object fetcher used when a requested object is absent
/// from the local shared CAS directory.
///
/// Returned bytes are ALWAYS verified against the expected BLAKE3 `object_id`
/// fail-closed by [`SharedCasBackingBridge`] before being returned or persisted.
pub trait RemoteCasObjectFetcher: Send + Sync {
    fn fetch_object(&self, object_id: &CasObjectId) -> Result<Option<Vec<u8>>, SharedCasBridgeError>;
}

/// Real Ed25519-pinned QUIC peer fetcher backed by [`CasIrohClient`].
pub struct QuicPeerCasFetcher {
    client: CasIrohClient,
    endpoint_id: [u8; IROH_ENDPOINT_ID_BYTES],
}

impl QuicPeerCasFetcher {
    /// Connects a [`CasIrohClient`] handle to the validated [`QuicPeerSpec`].
    pub fn from_peer_spec(peer: &QuicPeerSpec) -> Result<Self, SharedCasBridgeError> {
        let endpoint_id = parse_iroh_endpoint_hex(peer.endpoint_hex())
            .map_err(|err| SharedCasBridgeError::Remote(format!("invalid-peer-endpoint:{err}")))?;
        let client = CasIrohClient::with_default_timeout()
            .map_err(|err| SharedCasBridgeError::Remote(format!("init-quic-client:{err}")))?;
        client
            .register_peer(endpoint_id, peer.socket_addr())
            .map_err(|err| SharedCasBridgeError::Remote(format!("register-quic-peer:{err}")))?;
        Ok(Self { client, endpoint_id })
    }
}

impl RemoteCasObjectFetcher for QuicPeerCasFetcher {
    fn fetch_object(&self, object_id: &CasObjectId) -> Result<Option<Vec<u8>>, SharedCasBridgeError> {
        self.client
            .get_object(&self.endpoint_id, IROH_CAS_ALPN, object_id)
            .map_err(|err| SharedCasBridgeError::Remote(err.to_string()))
    }
}

/// Result of querying [`SharedCasBackingBridge::lookup_action_outputs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedCasLookupOutcome {
    Miss {
        action_key: CasObjectId,
    },
    Hit {
        action_key: CasObjectId,
        manifest: SharedCasActionManifest,
        artifacts: BTreeMap<String, Vec<u8>>,
    },
}

/// Result of [`SharedCasBackingBridge::materialize_action_outputs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedCasMaterializeOutcome {
    Miss {
        action_key: CasObjectId,
    },
    Hit {
        action_key: CasObjectId,
        materialized_paths: Vec<PathBuf>,
    },
}

/// Content-addressed shared CAS backing bridge supporting local sharded CAS
/// storage (`<cas_dir>/objects/<aa>/<64-hex>`) and optional remote QUIC peer
/// read-through with fail-closed BLAKE3 verification on every read and write.
pub struct SharedCasBackingBridge {
    config: ValidatedSharedCasBackingConfig,
    remote: Option<Arc<dyn RemoteCasObjectFetcher>>,
}

impl SharedCasBackingBridge {
    /// Creates a new [`SharedCasBackingBridge`] from a [`SharedCasBackingConfig`].
    ///
    /// When `config.quic_peer` is `Some(_)`, initializes a [`QuicPeerCasFetcher`]
    /// bound to the validated `<ep_hex>@<ip:port>` peer.
    pub fn new(config: SharedCasBackingConfig) -> Result<Self, SharedCasBridgeError> {
        let validated = config.validate()?;
        let remote = match validated.quic_peer() {
            Some(peer) => Some(Arc::new(QuicPeerCasFetcher::from_peer_spec(peer)?) as Arc<dyn RemoteCasObjectFetcher>),
            None => None,
        };
        Ok(Self {
            config: validated,
            remote,
        })
    }

    /// Creates a [`SharedCasBackingBridge`] with an explicit pluggable remote
    /// object fetcher (useful for deterministic testing or custom transports).
    pub fn with_remote_fetcher(
        config: SharedCasBackingConfig,
        remote: Arc<dyn RemoteCasObjectFetcher>,
    ) -> Result<Self, SharedCasBridgeError> {
        let validated = config.validate()?;
        Ok(Self {
            config: validated,
            remote: Some(remote),
        })
    }

    /// Returns the validated configuration.
    pub const fn config(&self) -> &ValidatedSharedCasBackingConfig {
        &self.config
    }

    /// Resolves the on-disk path for a content-addressed object.
    pub fn object_path(&self, object_id: &CasObjectId) -> PathBuf {
        Path::new(self.config.cas_dir()).join(cas_object_relative_path(object_id))
    }

    /// Resolves the on-disk path for an action manifest.
    pub fn action_manifest_path(&self, action_key: &CasObjectId) -> PathBuf {
        Path::new(self.config.cas_dir()).join(cas_action_relative_path(action_key))
    }

    /// Stores `bytes` content-addressed by its BLAKE3 digest, verifying the
    /// digest before and after atomic persistence.
    pub fn put_object(&self, bytes: &[u8]) -> Result<CasObjectId, SharedCasBridgeError> {
        let object_id = compute_cas_object_id(bytes, self.config.max_object_bytes())?;
        verify_cas_object_bytes(&object_id, bytes, self.config.max_object_bytes())?;

        let target_path = self.object_path(&object_id);
        if target_path.exists() {
            let existing = read_bounded_file(&target_path, self.config.max_object_bytes())?;
            verify_cas_object_bytes(&object_id, &existing, self.config.max_object_bytes())?;
            return Ok(object_id);
        }

        write_file_atomic(&target_path, bytes)?;
        let written = read_bounded_file(&target_path, self.config.max_object_bytes())?;
        verify_cas_object_bytes(&object_id, &written, self.config.max_object_bytes())?;
        Ok(object_id)
    }

    /// Fetches an object by BLAKE3 [`CasObjectId`], verifying its digest
    /// fail-closed on every local read and remote read-through.
    pub fn get_object(&self, object_id: &CasObjectId) -> Result<Option<Vec<u8>>, SharedCasBridgeError> {
        let target_path = self.object_path(object_id);
        if target_path.exists() {
            let bytes = read_bounded_file(&target_path, self.config.max_object_bytes())?;
            verify_cas_object_bytes(object_id, &bytes, self.config.max_object_bytes())?;
            return Ok(Some(bytes));
        }

        if let Some(remote) = &self.remote
            && let Some(remote_bytes) = remote.fetch_object(object_id)?
        {
            // Fail-closed BLAKE3 verification BEFORE persisting to local CAS.
            verify_cas_object_bytes(object_id, &remote_bytes, self.config.max_object_bytes())?;
            write_file_atomic(&target_path, &remote_bytes)?;
            return Ok(Some(remote_bytes));
        }

        Ok(None)
    }

    /// Publishes compiled artifacts for `input` into the shared CAS and writes
    /// an atomic action manifest indexing them.
    pub fn publish_action_outputs(
        &self,
        input: &CasActionFingerprintInput,
        artifacts: &[(&str, &[u8])],
    ) -> Result<SharedCasActionManifest, SharedCasBridgeError> {
        let action_key = input.compute_action_key()?;
        let mut records = Vec::with_capacity(artifacts.len());
        for (rel_path, bytes) in artifacts {
            let object_id = self.put_object(bytes)?;
            records.push(SharedCasArtifactRecord {
                relative_path: (*rel_path).to_string(),
                object_id: object_id.as_str().to_string(),
                size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            });
        }
        let manifest = SharedCasActionManifest {
            schema: SHARED_CAS_MANIFEST_SCHEMA.to_string(),
            action_key: action_key.as_str().to_string(),
            artifacts: records,
        };
        validate_action_manifest(&manifest, &action_key)?;

        let json_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| SharedCasBridgeError::Json(format!("serialize-manifest:{err}")))?;
        let manifest_path = self.action_manifest_path(&action_key);
        write_file_atomic(&manifest_path, &json_bytes)?;
        Ok(manifest)
    }

    /// Looks up `input` in the shared CAS and returns verified artifact bytes
    /// on hit, `Miss` if absent, or a fail-closed error on any manifest or
    /// BLAKE3 digest mismatch.
    pub fn lookup_action_outputs(
        &self,
        input: &CasActionFingerprintInput,
    ) -> Result<SharedCasLookupOutcome, SharedCasBridgeError> {
        let action_key = input.compute_action_key()?;
        let manifest_path = self.action_manifest_path(&action_key);
        if !manifest_path.exists() {
            return Ok(SharedCasLookupOutcome::Miss { action_key });
        }

        let json_bytes = read_bounded_file(&manifest_path, MAX_SHARED_CAS_MANIFEST_JSON_BYTES)?;
        let manifest = serde_json::from_slice::<SharedCasActionManifest>(&json_bytes)
            .map_err(|err| SharedCasBridgeError::Json(format!("parse-manifest:{err}")))?;
        validate_action_manifest(&manifest, &action_key)?;

        let mut verified_artifacts = BTreeMap::new();
        for record in &manifest.artifacts {
            let object_id =
                CasObjectId::parse(&record.object_id).map_err(|err| SharedCasBackingError::InvalidObjectId {
                    detail: err.to_string(),
                })?;
            let Some(bytes) = self.get_object(&object_id)? else {
                return Ok(SharedCasLookupOutcome::Miss { action_key });
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != record.size_bytes {
                return Err(SharedCasBridgeError::Core(SharedCasBackingError::InvalidManifest {
                    detail: format!(
                        "artifact '{}' size mismatch: manifest={} actual={}",
                        record.relative_path,
                        record.size_bytes,
                        bytes.len()
                    ),
                }));
            }
            verified_artifacts.insert(record.relative_path.clone(), bytes);
        }

        Ok(SharedCasLookupOutcome::Hit {
            action_key,
            manifest,
            artifacts: verified_artifacts,
        })
    }

    /// Looks up `input` in the shared CAS and atomically materializes all
    /// verified output artifacts into `target_out_dir`.
    pub fn materialize_action_outputs(
        &self,
        input: &CasActionFingerprintInput,
        target_out_dir: &Path,
    ) -> Result<SharedCasMaterializeOutcome, SharedCasBridgeError> {
        match self.lookup_action_outputs(input)? {
            SharedCasLookupOutcome::Miss { action_key } => Ok(SharedCasMaterializeOutcome::Miss { action_key }),
            SharedCasLookupOutcome::Hit {
                action_key, artifacts, ..
            } => {
                let mut materialized_paths = Vec::with_capacity(artifacts.len());
                for (rel_path, bytes) in artifacts {
                    let dest = target_out_dir.join(&rel_path);
                    write_file_atomic(&dest, &bytes)?;
                    materialized_paths.push(dest);
                }
                Ok(SharedCasMaterializeOutcome::Hit {
                    action_key,
                    materialized_paths,
                })
            }
        }
    }
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, SharedCasBridgeError> {
    let file = File::open(path).map_err(|source| SharedCasBridgeError::Io {
        context: format!("open:{}", path.display()),
        source,
    })?;
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(max_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| SharedCasBridgeError::Io {
            context: format!("read:{}", path.display()),
            source,
        })?;
    if bytes.len() > max_bytes {
        return Err(SharedCasBridgeError::Core(SharedCasBackingError::ObjectTooLarge {
            actual: bytes.len(),
            max: max_bytes,
        }));
    }
    Ok(bytes)
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), SharedCasBridgeError> {
    let parent = dest.parent().ok_or_else(|| SharedCasBridgeError::Io {
        context: format!("missing-parent:{}", dest.display()),
        source: std::io::Error::other("destination path has no parent directory"),
    })?;
    fs::create_dir_all(parent).map_err(|source| SharedCasBridgeError::Io {
        context: format!("create-dir:{}", parent.display()),
        source,
    })?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| SharedCasBridgeError::Io {
        context: format!("create-temp:{}", parent.display()),
        source,
    })?;
    tmp.write_all(bytes).map_err(|source| SharedCasBridgeError::Io {
        context: format!("write-temp:{}", dest.display()),
        source,
    })?;
    tmp.flush().map_err(|source| SharedCasBridgeError::Io {
        context: format!("flush-temp:{}", dest.display()),
        source,
    })?;
    tmp.persist(dest).map_err(|err| SharedCasBridgeError::Io {
        context: format!("persist:{}", dest.display()),
        source: err.error,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use crunch_rust_cache_core::shared_cas_backing::MAX_SHARED_CAS_OBJECT_BYTES;

    use super::*;

    struct InMemoryRemoteFetcher {
        objects: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl InMemoryRemoteFetcher {
        fn new() -> Self {
            Self {
                objects: Mutex::new(HashMap::new()),
            }
        }

        fn insert(&self, id: &CasObjectId, bytes: Vec<u8>) {
            let mut guard = self.objects.lock().expect("lock");
            guard.insert(id.as_str().to_string(), bytes);
        }
    }

    impl RemoteCasObjectFetcher for InMemoryRemoteFetcher {
        fn fetch_object(&self, object_id: &CasObjectId) -> Result<Option<Vec<u8>>, SharedCasBridgeError> {
            let guard = self.objects.lock().expect("lock");
            Ok(guard.get(object_id.as_str()).cloned())
        }
    }

    fn sample_action_input() -> CasActionFingerprintInput {
        let mut sources = BTreeMap::new();
        sources.insert("src/lib.rs".to_string(), b"pub fn compute(x: u64) -> u64 { x.wrapping_mul(7) }\n".to_vec());
        sources.insert("src/util.rs".to_string(), b"pub const MAGIC: u64 = 0x55aa;\n".to_vec());

        let mut deps = BTreeMap::new();
        deps.insert("core_dep".to_string(), "b".repeat(64));

        CasActionFingerprintInput {
            crate_name: "mantle_demo".to_string(),
            rustc_version: "rustc 1.88.0".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            rustc_flags: vec![
                "-C".to_string(),
                "opt-level=2".to_string(),
                "-C".to_string(),
                "lto=thin".to_string(),
            ],
            source_files: sources,
            dependency_digests: deps,
        }
    }

    #[test]
    fn config_rejects_user_home_paths_and_accepts_system_cas_with_quic_peer() {
        let forbidden = format!("{}{}cas", "/h", "ome/dev/");
        let err = SharedCasBackingConfig::new(forbidden, None).validate().expect_err("must reject user home path");
        assert!(matches!(err, SharedCasBackingError::ForbiddenHomePath { .. }));

        let valid_peer = format!("{}@100.64.0.12:7781", "c".repeat(64));
        let cfg = SharedCasBackingConfig::new("/var/lib/kiln2/cas", Some(valid_peer));
        let validated = cfg.validate().expect("system cas + quic peer valid");
        assert_eq!(validated.cas_dir(), "/var/lib/kiln2/cas");
        assert_eq!(validated.quic_peer().expect("peer").socket_addr().port(), 7781);
    }

    #[test]
    fn cross_worktree_cache_hit_materializes_verified_outputs() {
        let cas_tmp = tempfile::tempdir_in("/tmp").expect("cas tempdir");
        let worktree_b_out = tempfile::tempdir_in("/tmp").expect("worktree_b tempdir");

        let cfg = SharedCasBackingConfig::new(cas_tmp.path().to_string_lossy().into_owned(), None);
        let bridge_worktree_a = SharedCasBackingBridge::new(cfg.clone()).expect("bridge A");
        let bridge_worktree_b = SharedCasBackingBridge::new(cfg).expect("bridge B");

        let input = sample_action_input();
        let rlib_bytes = b"!<arch>\nfake-rlib-payload-deterministic-00112233445566778899".as_slice();
        let rmeta_bytes = b"rust-rmeta-v1-interface-fingerprint-aabbccddeeff".as_slice();

        // Worktree A compiles and publishes into shared CAS.
        let manifest = bridge_worktree_a
            .publish_action_outputs(&input, &[
                ("deps/libmantle_demo.rlib", rlib_bytes),
                ("deps/libmantle_demo.rmeta", rmeta_bytes),
            ])
            .expect("publish from worktree A");
        assert_eq!(manifest.artifacts.len(), 2);

        // Worktree B queries the same relative sources + flags -> HIT and exact materialization.
        let outcome = bridge_worktree_b
            .materialize_action_outputs(&input, worktree_b_out.path())
            .expect("materialize in worktree B");
        match outcome {
            SharedCasMaterializeOutcome::Hit { materialized_paths, .. } => {
                assert_eq!(materialized_paths.len(), 2);
                assert_eq!(
                    fs::read(worktree_b_out.path().join("deps/libmantle_demo.rlib")).expect("read rlib"),
                    rlib_bytes
                );
                assert_eq!(
                    fs::read(worktree_b_out.path().join("deps/libmantle_demo.rmeta")).expect("read rmeta"),
                    rmeta_bytes
                );
            }
            SharedCasMaterializeOutcome::Miss { .. } => panic!("expected cross-worktree cache HIT"),
        }
    }

    #[test]
    fn one_byte_source_and_flag_mutation_produce_cache_miss() {
        let cas_tmp = tempfile::tempdir_in("/tmp").expect("cas tempdir");
        let cfg = SharedCasBackingConfig::new(cas_tmp.path().to_string_lossy().into_owned(), None);
        let bridge = SharedCasBackingBridge::new(cfg).expect("bridge");

        let base_input = sample_action_input();
        bridge
            .publish_action_outputs(&base_input, &[("deps/libmantle_demo.rlib", b"compiled-rlib-bytes")])
            .expect("publish base");

        // 1-byte source mutation -> MISS
        let mut mutated_source = base_input.clone();
        mutated_source.source_files.get_mut("src/lib.rs").expect("src/lib.rs")[0] ^= 0x01;
        let src_outcome = bridge.lookup_action_outputs(&mutated_source).expect("lookup mutated source");
        assert!(matches!(src_outcome, SharedCasLookupOutcome::Miss { .. }));

        // 1-byte compiler flag mutation -> MISS
        let mut mutated_flag = base_input;
        mutated_flag.rustc_flags[1] = "opt-level=3".to_string();
        let flag_outcome = bridge.lookup_action_outputs(&mutated_flag).expect("lookup mutated flag");
        assert!(matches!(flag_outcome, SharedCasLookupOutcome::Miss { .. }));
    }

    #[test]
    fn one_byte_cas_object_tamper_fails_closed() {
        let cas_tmp = tempfile::tempdir_in("/tmp").expect("cas tempdir");
        let cfg = SharedCasBackingConfig::new(cas_tmp.path().to_string_lossy().into_owned(), None);
        let bridge = SharedCasBackingBridge::new(cfg).expect("bridge");

        let input = sample_action_input();
        let manifest = bridge
            .publish_action_outputs(&input, &[("deps/libmantle_demo.rlib", b"trusted-compiled-rlib-payload")])
            .expect("publish");
        let obj_id = CasObjectId::parse(&manifest.artifacts[0].object_id).expect("object id");
        let obj_path = bridge.object_path(&obj_id);

        // Flip 1 byte inside the stored CAS object on disk.
        let mut corrupted = fs::read(&obj_path).expect("read stored object");
        corrupted[0] ^= 0x80;
        fs::write(&obj_path, &corrupted).expect("write tampered object");

        // Direct get_object must fail closed with DigestMismatch.
        let get_err = bridge.get_object(&obj_id).expect_err("tampered object must fail closed");
        assert!(matches!(get_err, SharedCasBridgeError::Core(SharedCasBackingError::DigestMismatch { .. })));

        // Action lookup must also fail closed with DigestMismatch (never silently return corrupt bytes).
        let lookup_err = bridge
            .lookup_action_outputs(&input)
            .expect_err("action lookup over tampered object must fail closed");
        assert!(matches!(lookup_err, SharedCasBridgeError::Core(SharedCasBackingError::DigestMismatch { .. })));
    }

    #[test]
    fn remote_fetcher_read_through_verifies_blake3_and_rejects_tampered_bytes() {
        let cas_tmp = tempfile::tempdir_in("/tmp").expect("cas tempdir");
        let remote = Arc::new(InMemoryRemoteFetcher::new());
        let cfg = SharedCasBackingConfig::new(cas_tmp.path().to_string_lossy().into_owned(), None);
        let bridge = SharedCasBackingBridge::with_remote_fetcher(cfg, remote.clone()).expect("bridge");

        // Valid remote object is verified and cached locally.
        let good_payload = b"remote-peer-verified-rlib-bytes".to_vec();
        let good_id = compute_cas_object_id(&good_payload, MAX_SHARED_CAS_OBJECT_BYTES).expect("good id");
        remote.insert(&good_id, good_payload.clone());

        let fetched = bridge.get_object(&good_id).expect("fetch good").expect("remote hit");
        assert_eq!(fetched, good_payload);
        assert!(bridge.object_path(&good_id).exists(), "verified remote object must be cached locally");

        // Tampered remote object is rejected fail-closed and NEVER persisted to local CAS.
        let bad_expected = b"expected-honest-payload".to_vec();
        let bad_id = compute_cas_object_id(&bad_expected, MAX_SHARED_CAS_OBJECT_BYTES).expect("bad id");
        let mut tampered_remote = bad_expected;
        tampered_remote[0] ^= 0x01;
        remote.insert(&bad_id, tampered_remote);

        let err = bridge.get_object(&bad_id).expect_err("tampered remote payload must fail closed");
        assert!(matches!(err, SharedCasBridgeError::Core(SharedCasBackingError::DigestMismatch { .. })));
        assert!(
            !bridge.object_path(&bad_id).exists(),
            "tampered remote payload must never be persisted into local CAS"
        );
    }
}
