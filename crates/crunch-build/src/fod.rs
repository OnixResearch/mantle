//! Fixed-output derivation hash verification and per-FOD network isolation planning.

use std::net::IpAddr;

use nix_compat::derivation::Derivation;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use snix_castore::Node;

use crate::Error;
pub(crate) use crate::pasta_netns::FodNetworkIsolationMode;
pub(crate) use crate::pasta_netns::PastaFodPlan;
use crate::pasta_netns::PastaIsolationReport;
use crate::pasta_netns::PastaNetnsError;
use crate::pasta_netns::STANDARD_PROXY_ENV_FAMILIES;
use crate::pasta_netns::plan_pasta_fod_launch;

const UNKNOWN_FOD_DRV_NAME: &str = "<unnamed>";

/// Returns `true` when `derivation` is a fixed-output derivation (every declared
/// output carries a content-addressed fixed hash).
pub(crate) fn is_fixed_output_derivation(derivation: &Derivation) -> bool {
    !derivation.outputs.is_empty() && derivation.outputs.values().all(nix_compat::derivation::Output::is_fixed)
}

/// Extract any UTF-8 standard proxy environment variables declared on `derivation`.
pub(crate) fn extract_derivation_proxy_env(derivation: &Derivation) -> Result<Vec<(String, String)>, PastaNetnsError> {
    let mut env_vars = Vec::new();
    for (lower, upper) in STANDARD_PROXY_ENV_FAMILIES {
        for key in [lower, upper] {
            if let Some(raw) = derivation.environment.get(key) {
                let bytes: &[u8] = raw.as_ref();
                let value = std::str::from_utf8(bytes).map_err(|_| PastaNetnsError::InvalidProxyUrl {
                    env_var: key.to_string(),
                    detail: "proxy environment variable is not valid UTF-8".to_string(),
                })?;
                if !value.trim().is_empty() {
                    env_vars.push((key.to_string(), value.to_string()));
                }
            }
        }
    }
    Ok(env_vars)
}

/// Compute the default fail-closed `PastaIsolationReport` for a fixed-output derivation.
pub(crate) fn default_fod_isolation_report(derivation: &Derivation) -> Result<PastaIsolationReport, PastaNetnsError> {
    let drv_name = fod_derivation_name(derivation);
    if !is_fixed_output_derivation(derivation) {
        return Err(PastaNetnsError::NotFixedOutputDerivation { drv_name });
    }
    let proxy_env = extract_derivation_proxy_env(derivation)?;
    PastaIsolationReport::from_mode_and_env(&FodNetworkIsolationMode::default(), &proxy_env, &[])
}

/// Build a `PastaFodPlan` for executing a fixed-output derivation inside a per-FOD
/// `pasta` network namespace (or explicitly unisolated host mode).
///
/// Rejects non-FOD derivations fail-closed with `PastaNetnsError::NotFixedOutputDerivation`.
/// Merges `host_proxy_env` with any proxy environment variables declared directly on the
/// derivation (derivation values override host values for the same key).
pub(crate) fn plan_fod_pasta_isolation(
    derivation: &Derivation,
    mode: &FodNetworkIsolationMode,
    host_proxy_env: &[(String, String)],
    dns_servers: &[IpAddr],
    command_and_args: &[String],
) -> Result<PastaFodPlan, PastaNetnsError> {
    let drv_name = fod_derivation_name(derivation);
    if !is_fixed_output_derivation(derivation) {
        return Err(PastaNetnsError::NotFixedOutputDerivation { drv_name });
    }

    let mut merged_env = host_proxy_env.to_vec();
    merged_env.extend(extract_derivation_proxy_env(derivation)?);

    let launch_spec = plan_pasta_fod_launch(mode, &merged_env, dns_servers, command_and_args)?;
    Ok(PastaFodPlan::from_launch_spec(drv_name, launch_spec))
}

fn fod_derivation_name(derivation: &Derivation) -> String {
    derivation
        .environment
        .get("name")
        .and_then(|value| std::str::from_utf8(value.as_ref()).ok())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| UNKNOWN_FOD_DRV_NAME.to_string())
}

/// Inputs required to verify a fixed-output derivation hash.
pub(crate) struct FodHashVerification<'a> {
    pub(crate) drv_name: &'a str,
    pub(crate) output_name: &'a str,
    pub(crate) expected_ca: &'a CAHash,
    pub(crate) nar_sha256: &'a [u8; 32],
    pub(crate) node: &'a Node,
}

/// Verify that a fixed-output derivation produced the expected hash.
///
/// Flat mode: hash the raw file bytes with the declared algorithm.
/// NAR mode: hash the NAR serialization with the declared algorithm.
/// Text mode: equivalent to NAR sha256 for verification purposes.
pub(crate) async fn verify_fod_hash(
    req: &FodHashVerification<'_>,
    store: &crunch_store::BuildStore,
) -> Result<(), Error> {
    // Tiger Style: assert preconditions.
    debug_assert!(!req.drv_name.is_empty(), "drv_name must not be empty for FOD verification");
    debug_assert!(!req.output_name.is_empty(), "output_name must not be empty for FOD verification");

    match req.expected_ca {
        CAHash::Flat(expected_hash) => verify_flat_fod_hash(req.drv_name, expected_hash, req.node, store).await,
        CAHash::Nar(NixHash::Sha256(expected_digest)) | CAHash::Text(expected_digest) => {
            if req.nar_sha256 != expected_digest {
                let expected_h = NixHash::Sha256(*expected_digest);
                let actual_h = NixHash::Sha256(*req.nar_sha256);
                return Err(Error::FodHashMismatch {
                    name: req.drv_name.to_string(),
                    expected_sri: crate::fetcher::nix_hash_to_sri(&expected_h),
                    actual_sri: crate::fetcher::nix_hash_to_sri(&actual_h),
                });
            }
            Ok(())
        }
        CAHash::Nar(expected_hash) => {
            let actual = store
                .nar_hash(req.node, expected_hash.algo())
                .await
                .map_err(|error| Error::Store(format!("hashing fixed-output NAR: {error}")))?;
            if actual.digest_as_bytes() != expected_hash.digest_as_bytes() {
                return Err(Error::FodHashMismatch {
                    name: req.drv_name.to_string(),
                    expected_sri: crate::fetcher::nix_hash_to_sri(expected_hash),
                    actual_sri: crate::fetcher::nix_hash_to_sri(&actual),
                });
            }
            Ok(())
        }
    }
}

async fn verify_flat_fod_hash(
    drv_name: &str,
    expected_hash: &NixHash,
    node: &Node,
    store: &crunch_store::BuildStore,
) -> Result<(), Error> {
    debug_assert!(!drv_name.is_empty(), "drv_name must not be empty for flat FOD verification");
    let digest = match node {
        Node::File {
            digest,
            executable: false,
            ..
        } => digest,
        Node::File { executable: true, .. } => {
            return Err(Error::FodFlatExecutable {
                name: drv_name.to_string(),
            });
        }
        _ => {
            return Err(Error::FodFlatNotFile {
                name: drv_name.to_string(),
            });
        }
    };

    let actual = store
        .hash_blob(digest, expected_hash.algo())
        .await
        .map_err(|error| Error::Store(format!("hashing fixed-output blob: {error}")))?;
    if actual.digest_as_bytes() != expected_hash.digest_as_bytes() {
        return Err(Error::FodHashMismatch {
            name: drv_name.to_string(),
            expected_sri: crate::fetcher::nix_hash_to_sri(expected_hash),
            actual_sri: crate::fetcher::nix_hash_to_sri(&actual),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nix_compat::nixhash::CAHash;
    use nix_compat::nixhash::HashAlgo;
    use nix_compat::nixhash::NixHash;
    use snix_castore::blobservice::BlobService;
    use snix_castore::blobservice::MemoryBlobService;
    use snix_castore::directoryservice::RedbDirectoryService;
    use snix_castore::directoryservice::RedbDirectoryServiceConfig;
    use tokio::io::AsyncWriteExt;

    use super::*;

    async fn insert_blob(bs: &MemoryBlobService, data: &[u8]) -> (snix_castore::B3Digest, Node) {
        let mut writer = bs.open_write().await;
        writer.write_all(data).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = Node::File {
            digest,
            size: data.len() as u64,
            executable: false,
        };
        (digest, node)
    }

    fn expected_hash(data: &[u8], algo: HashAlgo) -> NixHash {
        use digest::Digest;
        match algo {
            HashAlgo::Md5 => {
                let h: [u8; 16] = md5::Md5::digest(data).into();
                NixHash::Md5(h)
            }
            HashAlgo::Sha1 => {
                let h: [u8; 20] = sha1::Sha1::digest(data).into();
                NixHash::Sha1(h)
            }
            HashAlgo::Sha256 => {
                let h: [u8; 32] = sha2::Sha256::digest(data).into();
                NixHash::Sha256(h)
            }
            HashAlgo::Sha512 => {
                let h: [u8; 64] = sha2::Sha512::digest(data).into();
                NixHash::Sha512(Box::new(h))
            }
            HashAlgo::Blake3 => {
                let h = blake3::hash(data);
                NixHash::Blake3(*h.as_bytes())
            }
        }
    }

    fn tmp_ds() -> RedbDirectoryService {
        RedbDirectoryService::new_temporary("test".to_string(), RedbDirectoryServiceConfig::default()).unwrap()
    }

    async fn verify_fod_hash(
        drv_name: &str,
        output_name: &str,
        expected_ca: &CAHash,
        _nar_size: u64,
        nar_sha256: &[u8; 32],
        node: &Node,
        blob_service: &MemoryBlobService,
        directory_service: &RedbDirectoryService,
    ) -> Result<(), Error> {
        let parts = crate::test_support::pipeline_store_parts(blob_service.clone(), directory_service.clone());
        super::verify_fod_hash(
            &super::FodHashVerification {
                drv_name,
                output_name,
                expected_ca,
                nar_sha256,
                node,
            },
            &parts.build_store,
        )
        .await
    }

    async fn nar_hash(
        node: &Node,
        algorithm: HashAlgo,
        blob_service: MemoryBlobService,
        directory_service: RedbDirectoryService,
    ) -> Result<NixHash, Error> {
        let parts = crate::test_support::pipeline_store_parts(blob_service, directory_service);
        parts
            .build_store
            .nar_hash(node, algorithm)
            .await
            .map_err(|error| Error::Store(format!("test NAR hash: {error}")))
    }

    fn dummy_b3() -> snix_castore::B3Digest {
        snix_castore::B3Digest::from(&[0u8; 32])
    }

    #[tokio::test]
    async fn flat_sha256_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"hello world";
        let (_, node) = insert_blob(&bs, data).await;
        let hash = expected_hash(data, HashAlgo::Sha256);
        let ca = CAHash::Flat(hash);
        let nar_sha256 = [0u8; 32]; // unused for flat

        verify_fod_hash("test-drv", "out", &ca, 0, &nar_sha256, &node, &bs, &ds)
            .await
            .expect("matching flat sha256 should pass");
    }

    #[tokio::test]
    async fn flat_executable_output_is_rejected_before_publication() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"executable payload";
        let (_, mut node) = insert_blob(&bs, data).await;
        if let Node::File { executable, .. } = &mut node {
            *executable = true;
        }
        let ca = CAHash::Flat(expected_hash(data, HashAlgo::Sha256));

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodFlatExecutable { .. }));
    }

    #[tokio::test]
    async fn nar_executable_output_has_a_distinct_identity() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"#!/bin/sh\necho hi";
        let (_, mut executable_node) = insert_blob(&bs, data).await;
        if let Node::File { executable, .. } = &mut executable_node {
            *executable = true;
        }
        let executable_hash = nar_hash(&executable_node, HashAlgo::Sha256, bs.clone(), tmp_ds()).await.unwrap();
        let NixHash::Sha256(executable_digest) = executable_hash else {
            panic!("expected sha256 NAR digest");
        };
        let ca = CAHash::Nar(NixHash::Sha256(executable_digest));

        verify_fod_hash("test-drv", "out", &ca, 0, &executable_digest, &executable_node, &bs, &ds)
            .await
            .expect("matching executable NAR should pass");

        let mut plain_node = executable_node.clone();
        if let Node::File { executable, .. } = &mut plain_node {
            *executable = false;
        }
        let plain_hash = nar_hash(&plain_node, HashAlgo::Sha256, bs.clone(), tmp_ds()).await.unwrap();
        assert_ne!(plain_hash, NixHash::Sha256(executable_digest), "executable bit must change NAR identity");
    }

    #[tokio::test]
    async fn flat_sha256_mismatch() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"hello world";
        let (_, node) = insert_blob(&bs, data).await;
        let wrong = NixHash::Sha256([0xab; 32]);
        let ca = CAHash::Flat(wrong);

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodHashMismatch { .. }));
    }

    #[tokio::test]
    async fn flat_sha1_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"sha1 test content";
        let (_, node) = insert_blob(&bs, data).await;
        let hash = expected_hash(data, HashAlgo::Sha1);
        let ca = CAHash::Flat(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching flat sha1 should pass");
    }

    #[tokio::test]
    async fn flat_sha512_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"sha512 test content";
        let (_, node) = insert_blob(&bs, data).await;
        let hash = expected_hash(data, HashAlgo::Sha512);
        let ca = CAHash::Flat(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching flat sha512 should pass");
    }

    #[tokio::test]
    async fn flat_md5_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"md5 test content";
        let (_, node) = insert_blob(&bs, data).await;
        let hash = expected_hash(data, HashAlgo::Md5);
        let ca = CAHash::Flat(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching flat md5 should pass");
    }

    #[tokio::test]
    async fn flat_rejects_directory_node() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let node = Node::Directory {
            digest: dummy_b3(),
            size: 0,
        };
        let hash = NixHash::Sha256([0; 32]);
        let ca = CAHash::Flat(hash);

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodFlatNotFile { .. }));
    }

    #[tokio::test]
    async fn flat_rejects_symlink_node() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let node = Node::Symlink {
            target: snix_castore::SymlinkTarget::try_from("target").unwrap(),
        };
        let hash = NixHash::Sha256([0; 32]);
        let ca = CAHash::Flat(hash);

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodFlatNotFile { .. }));
    }

    #[tokio::test]
    async fn nar_sha256_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let expected = [0x42u8; 32];
        let ca = CAHash::Nar(NixHash::Sha256(expected));
        let node = Node::Directory {
            digest: dummy_b3(),
            size: 0,
        };

        verify_fod_hash("test-drv", "out", &ca, 100, &expected, &node, &bs, &ds)
            .await
            .expect("matching NAR sha256 should pass");
    }

    #[tokio::test]
    async fn nar_sha256_mismatch() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let expected = [0x42u8; 32];
        let actual = [0x00u8; 32];
        let ca = CAHash::Nar(NixHash::Sha256(expected));
        let node = Node::Directory {
            digest: dummy_b3(),
            size: 0,
        };

        let err = verify_fod_hash("test-drv", "out", &ca, 100, &actual, &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodHashMismatch { .. }));
    }

    #[tokio::test]
    async fn text_sha256_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let expected = [0x42u8; 32];
        let ca = CAHash::Text(expected);
        let node = Node::Directory {
            digest: dummy_b3(),
            size: 0,
        };

        verify_fod_hash("test-drv", "out", &ca, 100, &expected, &node, &bs, &ds)
            .await
            .expect("matching text sha256 should pass");
    }

    #[tokio::test]
    async fn flat_empty_blob() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"";
        let (_, node) = insert_blob(&bs, data).await;
        let hash = expected_hash(data, HashAlgo::Sha256);
        let ca = CAHash::Flat(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("empty blob flat sha256 should pass");
    }

    #[tokio::test]
    async fn flat_large_blob() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        // 256KB — larger than the 64KB read buffer
        let data = vec![0xffu8; 256 * 1024];
        let (_, node) = insert_blob(&bs, &data).await;
        let hash = expected_hash(&data, HashAlgo::Sha256);
        let ca = CAHash::Flat(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("large blob should hash correctly across buffer boundaries");
    }

    // --- NAR non-sha256 tests ---

    #[tokio::test]
    async fn nar_sha1_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar sha1 test";
        let (_, node) = insert_blob(&bs, data).await;

        let hash = nar_hash(&node, HashAlgo::Sha1, bs.clone(), ds.clone()).await.unwrap();
        let ca = CAHash::Nar(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching NAR sha1 should pass");
    }

    #[tokio::test]
    async fn nar_sha1_mismatch() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar sha1 test";
        let (_, node) = insert_blob(&bs, data).await;

        let ca = CAHash::Nar(NixHash::Sha1([0xaa; 20]));

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodHashMismatch { .. }));
    }

    #[tokio::test]
    async fn nar_md5_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar md5 test";
        let (_, node) = insert_blob(&bs, data).await;

        let hash = nar_hash(&node, HashAlgo::Md5, bs.clone(), ds.clone()).await.unwrap();
        let ca = CAHash::Nar(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching NAR md5 should pass");
    }

    #[tokio::test]
    async fn nar_md5_mismatch() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar md5 test";
        let (_, node) = insert_blob(&bs, data).await;

        let ca = CAHash::Nar(NixHash::Md5([0xbb; 16]));

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodHashMismatch { .. }));
    }

    #[tokio::test]
    async fn nar_sha512_match() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar sha512 test";
        let (_, node) = insert_blob(&bs, data).await;

        let hash = nar_hash(&node, HashAlgo::Sha512, bs.clone(), ds.clone()).await.unwrap();
        let ca = CAHash::Nar(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds)
            .await
            .expect("matching NAR sha512 should pass");
    }

    #[tokio::test]
    async fn nar_sha512_mismatch() {
        let bs = MemoryBlobService::default();
        let ds = tmp_ds();
        let data = b"nar sha512 test";
        let (_, node) = insert_blob(&bs, data).await;

        let ca = CAHash::Nar(NixHash::Sha512(Box::new([0xcc; 64])));

        let err = verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &node, &bs, &ds).await.unwrap_err();
        assert!(matches!(err, Error::FodHashMismatch { .. }));
    }

    #[tokio::test]
    async fn nar_sha1_directory_node() {
        use snix_castore::Directory;
        use snix_castore::directoryservice::DirectoryService;

        let bs = MemoryBlobService::default();
        let ds = tmp_ds();

        let (digest_a, _) = insert_blob(&bs, b"file-a-content").await;
        let (digest_b, _) = insert_blob(&bs, b"file-b-content").await;

        let mut dir = Directory::new();
        dir.add("a.txt".try_into().unwrap(), Node::File {
            digest: digest_a,
            size: 14,
            executable: false,
        })
        .unwrap();
        dir.add("b.txt".try_into().unwrap(), Node::File {
            digest: digest_b,
            size: 14,
            executable: false,
        })
        .unwrap();

        let dir_digest = dir.digest();
        let dir_size = dir.size();
        ds.put(dir).await.unwrap();

        let dir_node = Node::Directory {
            digest: dir_digest,
            size: dir_size,
        };

        let hash = nar_hash(&dir_node, HashAlgo::Sha1, bs.clone(), ds.clone()).await.unwrap();
        let ca = CAHash::Nar(hash);

        verify_fod_hash("test-drv", "out", &ca, 0, &[0; 32], &dir_node, &bs, &ds)
            .await
            .expect("matching NAR sha1 on directory should pass");
    }

    fn sample_fod_derivation() -> Derivation {
        use std::collections::BTreeMap;
        use std::collections::BTreeSet;

        use nix_compat::derivation::Output;

        let mut outputs = BTreeMap::new();
        outputs.insert("out".to_string(), Output {
            path: None,
            ca_hash: Some(CAHash::Flat(NixHash::Sha256([0x11; 32]))),
        });
        let mut environment = BTreeMap::new();
        environment.insert("name".to_string(), "source-tarball".into());
        Derivation {
            arguments: Vec::new(),
            builder: "builtin:fetchurl".to_string(),
            environment,
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            outputs,
            system: "builtin".to_string(),
        }
    }

    #[test]
    fn fod_pasta_plan_isolates_fixed_output_and_rejects_ordinary_derivation() {
        let fod_drv = sample_fod_derivation();
        let host_env = vec![("HTTPS_PROXY".to_string(), "http://127.0.0.1:8118".to_string())];
        let plan = plan_fod_pasta_isolation(&fod_drv, &FodNetworkIsolationMode::default(), &host_env, &[], &[
            "builtin:fetchurl".to_string(),
        ])
        .expect("FOD derivation should produce a PastaFodPlan");

        assert_eq!(plan.action_name, "source-tarball");
        assert!(plan.report.isolated_netns);
        assert_eq!(plan.report.forwarded_loopback_ports, vec![8118]);
        assert!(plan.report.abstract_socket_mitigation.isolated_netns);

        let err = plan.resolve(Some(std::ffi::OsStr::new("/nonexistent/pasta-bin-dir"))).unwrap_err();
        assert!(matches!(err, PastaNetnsError::PastaBinaryNotFound { .. }));

        let mut non_fod = sample_fod_derivation();
        non_fod.outputs.get_mut("out").unwrap().ca_hash = None;
        let err =
            plan_fod_pasta_isolation(&non_fod, &FodNetworkIsolationMode::default(), &[], &[], &["/bin/sh".to_string()])
                .unwrap_err();
        assert_eq!(err, PastaNetnsError::NotFixedOutputDerivation {
            drv_name: "source-tarball".to_string(),
        });
    }
}
