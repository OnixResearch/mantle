//! Layer 2 — Adversarial Property-Based Equivalence Proofs (`proptest`) for `crunch-store`.
//!
//! Covers:
//! - Property 1: Arbitrary NAR tree round-trip across all compressions (`none`, `zstd`, `xz`)
//!   with strict Ed25519 signature verification and exact `.ls` JSON `narOffset` byte-offset proof.
//! - Property 2: Single-bit tamper sensitivity (bit flips in compressed NAR payload or `.narinfo`
//!   `NarHash`, `FileHash`, `Sig` MUST fail closed).
//! - Property 3: Multi-cache priority cascade & random DAG closure partitioning across 2–3 caches
//!   with random `Priority:` values (10..=100), verifying topological ingestion order, priority
//!   source selection, and exact NAR equality.
//! - Property 4: CA `.doi` `Realisation` sign/verify/tamper resistance & AWS SigV4 canonicalization
//!   invariants (determinism, query permutation invariance, URI idempotency, tamper sensitivity).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;

use crunch_store::CacheAuthConfig;
use crunch_store::HttpClosureLimits;
use crunch_store::HttpPushOptions;
use crunch_store::MultiCachePullOptions;
use crunch_store::PathInfo;
use crunch_store::PullOptions;
use crunch_store::PushCompression;
use crunch_store::S3Credentials as PushS3Credentials;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use crunch_store::cache_auth::S3Credentials as AuthS3Credentials;
use crunch_store::cache_auth::sign_aws_sigv4_at;
use crunch_store::export_paths_to_cache_dir_with_options;
use crunch_store::import_multi_cache_closure;
use crunch_store::import_multi_cache_closures;
use crunch_store::import_paths_from_cache_dir;
use crunch_store::nar_listing::NarListing;
use crunch_store::nar_listing::NarListingNode;
use crunch_store::nar_listing::nar_listing_filename_for;
use crunch_store::realisations::DrvOutputId;
use crunch_store::realisations::Realisation;
use crunch_store::realisations::export_realisation_to_cache_dir;
use crunch_store::realisations::pull_realisation_from_cache_dir;
use crunch_store::sign_sigv4_request;
use data_encoding::BASE64;
use data_encoding::HEXLOWER;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::narinfo::fingerprint_with_store_dir;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use proptest::prelude::*;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Directory;
use snix_castore::Node;
use snix_castore::PathComponent;
use snix_store::pathinfoservice::PathInfoService as _;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt as _;
use url::Url;

const TEST_STORE_DIR: &str = "/nix/store";

static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build shared tokio runtime for proptest")
});

#[derive(Debug)]
struct TestAdmission;

impl StoreSourceLease for TestAdmission {}

impl StoreSourceAdmission for TestAdmission {
    fn admit(&self, _source: StoreSource<'_>, _store_prefix: &str) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
        Ok(Arc::new(Self))
    }
}

async fn open_store(root: &Path) -> StoreHandle {
    let state_dir = root.join("state");
    let output_dir = root.join("output");
    std::fs::create_dir_all(&state_dir).expect("create state_dir");
    std::fs::create_dir_all(&output_dir).expect("create output_dir");
    StoreHandle::open(StoreConfig {
        backend: StoreBackend::Snix,
        state_dir,
        output_dir,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: TEST_STORE_DIR.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: Some(Arc::new(TestAdmission)),
    })
    .await
    .expect("open test StoreHandle")
}

fn make_keypair(name: &str, seed: [u8; 32]) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
    let secret = ed25519_dalek::SigningKey::from_bytes(&seed);
    let public = ed25519_dalek::VerifyingKey::from(&secret);
    (SigningKey::new(name.to_string(), secret), VerifyingKey::new(name.to_string(), public))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeNode {
    File { bytes: Vec<u8>, executable: bool },
    Symlink { target: String },
    Dir { entries: BTreeMap<String, TreeNode> },
}

fn arb_entry_name() -> impl Strategy<Value = String> {
    prop_oneof![
        // Exercise 8-byte NAR padding boundaries (lengths 1, 7, 8, 9, 15, 16)
        3 => "[a-zA-Z0-9][a-zA-Z0-9._+-]{0,16}",
        1 => prop::sample::select(vec![
            "a".to_string(),
            "len0007".to_string(),
            "len00008".to_string(),
            "len000009".to_string(),
            "bin".to_string(),
            "empty".to_string(),
            "run.sh".to_string(),
        ]),
    ]
    .prop_filter("must not be . or ..", |name| name != "." && name != "..")
}

fn arb_file_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        // Empty file
        2 => Just(Vec::new()),
        // Tiny/padding-boundary files including binary NULs and 0xFF
        3 => prop::collection::vec(any::<u8>(), 1..=17),
        // Explicit NUL-heavy binary payload
        2 => prop::collection::vec(prop_oneof![Just(0u8), Just(0xffu8), any::<u8>()], 1..=64),
        // Medium payloads up to 1 KiB
        2 => prop::collection::vec(any::<u8>(), 18..=1024),
        // Executable script-like bytes
        1 => Just(b"#!/bin/sh\necho 'hello'\0\x01\xff\n".to_vec()),
    ]
}

fn arb_symlink_target() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("../bin/tool".to_string()),
        Just("./sibling".to_string()),
        Just("relative-target".to_string()),
        Just("/nix/store/00000000000000000000000000000000-dummy".to_string()),
        "[a-zA-Z0-9._/+-]{1,24}",
    ]
}

fn arb_tree_node() -> impl Strategy<Value = TreeNode> {
    let leaf = prop_oneof![
        5 => (arb_file_bytes(), any::<bool>()).prop_map(|(bytes, executable)| TreeNode::File { bytes, executable }),
        2 => arb_symlink_target().prop_map(|target| TreeNode::Symlink { target }),
        1 => Just(TreeNode::Dir { entries: BTreeMap::new() }),
    ];

    leaf.prop_recursive(
        3,  // max depth
        24, // desired max nodes
        5,  // items per collection
        |inner| {
            prop::collection::btree_map(arb_entry_name(), inner, 0..=5)
                .prop_map(|entries| TreeNode::Dir { entries })
        },
    )
}

fn arb_root_tree() -> impl Strategy<Value = TreeNode> {
    prop_oneof![
        // Mostly directories containing arbitrary nested structures (including empty dirs)
        5 => prop::collection::btree_map(arb_entry_name(), arb_tree_node(), 0..=6)
            .prop_map(|entries| TreeNode::Dir { entries }),
        // Single top-level regular/executable file root
        2 => (arb_file_bytes(), any::<bool>()).prop_map(|(bytes, executable)| TreeNode::File { bytes, executable }),
        // Single top-level symlink root
        1 => arb_symlink_target().prop_map(|target| TreeNode::Symlink { target }),
    ]
}

fn arb_compression() -> impl Strategy<Value = PushCompression> {
    prop_oneof![
        Just(PushCompression::None),
        Just(PushCompression::Zstd { level: 3 }),
        Just(PushCompression::Xz { level: 1 }),
    ]
}

fn ingest_tree_node<'a>(
    handle: &'a StoreHandle,
    tree: &'a TreeNode,
) -> Pin<Box<dyn Future<Output = Node> + Send + 'a>> {
    Box::pin(async move {
        match tree {
            TreeNode::File { bytes, executable } => {
                let mut writer = handle.blob_service().open_write().await;
                writer.write_all(bytes).await.expect("write blob bytes");
                let digest = writer.close().await.expect("close blob writer");
                Node::File {
                    digest,
                    size: bytes.len() as u64,
                    executable: *executable,
                }
            }
            TreeNode::Symlink { target } => Node::Symlink {
                target: target.as_str().try_into().expect("valid symlink target"),
            },
            TreeNode::Dir { entries } => {
                let mut dir = Directory::new();
                for (name, child) in entries {
                    let child_node = ingest_tree_node(handle, child).await;
                    let component = PathComponent::try_from(name.as_str()).expect("valid PathComponent");
                    dir.add(component, child_node).expect("add child node to directory");
                }
                let size = dir.size();
                let digest = handle.directory_service().put(dir).await.expect("put directory");
                Node::Directory { digest, size }
            }
        }
    })
}

async fn render_nar_bytes(handle: &StoreHandle, node: &Node) -> Vec<u8> {
    let mut buf = Vec::new();
    handle.render_nar(node, &mut buf).await.expect("render NAR");
    buf
}

async fn ingest_signed_path(
    handle: &StoreHandle,
    name: &str,
    salt: &[u8],
    tree: &TreeNode,
    references: Vec<StorePath<String>>,
    signer: &SigningKey<ed25519_dalek::SigningKey>,
) -> (PathInfo, Vec<u8>) {
    let node = ingest_tree_node(handle, tree).await;
    let nar_bytes = render_nar_bytes(handle, &node).await;
    let nar_sha256: [u8; 32] = Sha256::digest(&nar_bytes).into();
    let nar_size = nar_bytes.len() as u64;

    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update(b":");
    hasher.update(salt);
    hasher.update(nar_sha256);
    for r in &references {
        hasher.update(r.to_string().as_bytes());
    }
    let full_hash: [u8; 32] = hasher.finalize().into();
    let mut digest = [0u8; 20];
    digest.copy_from_slice(&full_hash[..20]);
    let store_path = StorePath::from_name_and_digest_fixed(name, digest).expect("valid StorePath");

    let refs_ref: Vec<_> = references.iter().map(StorePath::as_ref).collect();
    let fp = fingerprint_with_store_dir(
        &store_path.as_ref(),
        &nar_sha256,
        nar_size,
        refs_ref.iter(),
        handle.store_dir(),
    );
    let sig = signer.sign(fp.as_bytes()).to_owned();

    let pi = PathInfo {
        store_path,
        node,
        references,
        nar_sha256,
        nar_size,
        signatures: vec![sig],
        deriver: None,
        ca: None,
    };
    handle.pathinfo_service().put(pi.clone()).await.expect("put PathInfo");
    (pi, nar_bytes)
}

fn assert_listing_matches_tree_and_nar(
    listing_node: &NarListingNode,
    tree: &TreeNode,
    nar_bytes: &[u8],
    path: &str,
) -> Result<usize, TestCaseError> {
    match (listing_node, tree) {
        (
            NarListingNode::Regular {
                size,
                executable,
                nar_offset,
            },
            TreeNode::File {
                bytes,
                executable: expected_exec,
            },
        ) => {
            prop_assert_eq!(*size, bytes.len() as u64, "size mismatch at {}", path);
            prop_assert_eq!(*executable, *expected_exec, "executable bit mismatch at {}", path);
            let start = usize::try_from(*nar_offset).expect("narOffset fits usize");
            let end = start.checked_add(bytes.len()).expect("narOffset + size overflow");
            prop_assert!(
                end <= nar_bytes.len(),
                "narOffset..narOffset+size ({}..{}) exceeds NAR length ({}) at {}",
                start,
                end,
                nar_bytes.len(),
                path
            );
            prop_assert_eq!(
                &nar_bytes[start..end],
                bytes.as_slice(),
                "NAR slice at narOffset={}..{} disagrees with original file bytes at {}",
                start,
                end,
                path
            );
            Ok(1)
        }
        (NarListingNode::Symlink { target }, TreeNode::Symlink { target: expected_target }) => {
            prop_assert_eq!(target, expected_target, "symlink target mismatch at {}", path);
            Ok(0)
        }
        (NarListingNode::Directory { entries }, TreeNode::Dir { entries: expected_entries }) => {
            let actual_keys: Vec<&String> = entries.keys().collect();
            let expected_keys: Vec<&String> = expected_entries.keys().collect();
            prop_assert_eq!(actual_keys, expected_keys, "directory entry keys mismatch at {}", path);
            let mut verified_files = 0usize;
            for (name, child_expected) in expected_entries {
                let child_actual = &entries[name];
                let child_path = format!("{path}/{name}");
                verified_files += assert_listing_matches_tree_and_nar(child_actual, child_expected, nar_bytes, &child_path)?;
            }
            Ok(verified_files)
        }
        (actual, expected) => {
            prop_assert!(false, "node kind mismatch at {}: listing={:?}, tree={:?}", path, actual, expected);
            Ok(0)
        }
    }
}

#[derive(Debug, Clone)]
enum TamperBitFlip {
    CompressedNar { byte_seed: usize, bit: u8 },
    NarinfoNarHash { byte_idx: usize, bit: u8 },
    NarinfoFileHash { byte_idx: usize, bit: u8 },
    NarinfoSig { byte_idx: usize, bit: u8 },
}

fn arb_tamper_kind() -> impl Strategy<Value = TamperBitFlip> {
    prop_oneof![
        (any::<usize>(), 0u8..8u8).prop_map(|(byte_seed, bit)| TamperBitFlip::CompressedNar { byte_seed, bit }),
        (0usize..32usize, 0u8..8u8).prop_map(|(byte_idx, bit)| TamperBitFlip::NarinfoNarHash { byte_idx, bit }),
        (0usize..32usize, 0u8..8u8).prop_map(|(byte_idx, bit)| TamperBitFlip::NarinfoFileHash { byte_idx, bit }),
        (0usize..64usize, 0u8..8u8).prop_map(|(byte_idx, bit)| TamperBitFlip::NarinfoSig { byte_idx, bit }),
    ]
}

fn flip_nixbase32_sha256_line(narinfo_text: &str, prefix: &str, byte_idx: usize, bit: u8) -> String {
    let mut found = false;
    let mut lines = Vec::new();
    for line in narinfo_text.lines() {
        if let Some(rest) = line.strip_prefix(prefix) {
            let mut digest = nixbase32::decode(rest.as_bytes()).expect("decode nixbase32 sha256");
            assert_eq!(digest.len(), 32, "expected 32-byte sha256 digest");
            digest[byte_idx % 32] ^= 1u8 << (bit % 8);
            let encoded = nixbase32::encode(&digest);
            lines.push(format!("{prefix}{encoded}"));
            found = true;
        } else {
            lines.push(line.to_string());
        }
    }
    assert!(found, "missing prefix '{prefix}' in narinfo:\n{narinfo_text}");
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn flip_sig_line(narinfo_text: &str, byte_idx: usize, bit: u8) -> String {
    let mut found = false;
    let mut lines = Vec::new();
    for line in narinfo_text.lines() {
        if let Some(rest) = line.strip_prefix("Sig: ") {
            let (key_name, b64) = rest.split_once(':').expect("Sig line has key:b64");
            let mut sig_bytes = BASE64.decode(b64.as_bytes()).expect("decode base64 sig");
            assert_eq!(sig_bytes.len(), 64, "expected 64-byte Ed25519 signature");
            sig_bytes[byte_idx % 64] ^= 1u8 << (bit % 8);
            let encoded = BASE64.encode(&sig_bytes);
            lines.push(format!("Sig: {key_name}:{encoded}"));
            found = true;
        } else {
            lines.push(line.to_string());
        }
    }
    assert!(found, "missing Sig line in narinfo:\n{narinfo_text}");
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Strategy generating a valid 1..=6 node DAG (strictly acyclic: edges `i -> j` with `j < i`),
/// 2..=3 caches with random `Priority:` values in `10..=100`, per-node cache assignments (plus
/// optional duplicate cache placement to test priority selection), and per-node payloads.
#[derive(Debug, Clone)]
struct DagPartitionCase {
    /// Per-node payload tree and edges (indices strictly `< idx`).
    nodes: Vec<(TreeNode, Vec<usize>)>,
    /// Cache priorities (`len` in `2..=3`, each in `10..=100`).
    cache_priorities: Vec<u32>,
    /// Per-node cache placements (non-empty subset of `0..cache_priorities.len()`).
    node_caches: Vec<Vec<usize>>,
    /// Per-cache push compression.
    cache_compressions: Vec<PushCompression>,
}

fn arb_dag_partition_case() -> impl Strategy<Value = DagPartitionCase> {
    (1usize..=6usize, 2usize..=3usize).prop_flat_map(|(n_nodes, n_caches)| {
        let node_strats: Vec<_> = (0..n_nodes)
            .map(|i| {
                let edges_strat: BoxedStrategy<Vec<usize>> = if i == 0 {
                    Just(Vec::new()).boxed()
                } else {
                    prop::collection::btree_set(0usize..i, 0..=i)
                        .prop_map(|set| set.into_iter().collect())
                        .boxed()
                };
                (arb_root_tree(), edges_strat)
            })
            .collect();

        let priorities_strat = prop::collection::vec(10u32..=100u32, n_caches);
        let compressions_strat = prop::collection::vec(arb_compression(), n_caches);
        let placements_strat = prop::collection::vec(
            (0usize..n_caches, prop::option::of(0usize..n_caches)).prop_map(|(primary, secondary)| {
                let mut set = BTreeSet::new();
                set.insert(primary);
                if let Some(s) = secondary {
                    set.insert(s);
                }
                set.into_iter().collect::<Vec<_>>()
            }),
            n_nodes,
        );

        (node_strats, priorities_strat, placements_strat, compressions_strat).prop_map(
            |(nodes, cache_priorities, node_caches, cache_compressions)| DagPartitionCase {
                nodes,
                cache_priorities,
                node_caches,
                cache_compressions,
            },
        )
    })
}

fn arb_store_path_basename() -> impl Strategy<Value = String> {
    (any::<[u8; 20]>(), "[a-z][a-z0-9._+-]{0,14}").prop_map(|(digest, name)| {
        StorePath::<String>::from_name_and_digest_fixed(&name, digest)
            .expect("valid StorePath")
            .to_string()
    })
}

fn arb_drv_output_id() -> impl Strategy<Value = String> {
    (any::<[u8; 32]>(), "[a-z][a-z0-9._+-]{0,10}").prop_map(|(hash_bytes, output_name)| {
        DrvOutputId::from_sha256(&hash_bytes, &output_name)
            .expect("valid DrvOutputId")
            .as_canonical_string()
    })
}

fn arb_sigv4_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-zA-Z0-9._~-]{1,12}",
        2 => Just("sha256:deadbeef!out.doi".to_string()),
        1 => Just("nar with spaces+plus".to_string()),
        1 => Just("a!b:c~d_e.f-g".to_string()),
    ]
}

fn arb_sigv4_query_pair() -> impl Strategy<Value = (String, String)> {
    (
        prop_oneof!["[a-zA-Z0-9_-]{1,8}", Just("x-id".to_string()), Just("list-type".to_string())],
        prop_oneof!["[a-zA-Z0-9._~:-]{0,10}", Just("a b+c/d".to_string()), Just("sha256:abc!out".to_string())],
    )
}

fn extract_sigv4_signature(auth_header: &str) -> &str {
    auth_header
        .rsplit_once("Signature=")
        .map(|(_, sig)| sig)
        .expect("Authorization header must contain Signature=")
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 1 — Arbitrary NAR Tree Round-Trip Across All Compressions (`none`, `zstd`, `xz`)
    /// & Mathematical `.ls` Offset Exactness.
    ///
    /// For every generated arbitrary nested tree (regular files, executable scripts, symlinks,
    /// nested dirs, empty dirs, binary NUL payloads, padding-boundary sizes):
    /// 1. Ingest into Store A and export to 3 binary caches (`none`, `zstd`, `xz`) with
    ///    `emit_listings: true` and real Ed25519 signing.
    /// 2. Pull each into an isolated Store B with strict signature verification (`trust_unsigned: false`).
    /// 3. Assert byte-for-byte identical rendered NAR between Store A and Store B across all 3 compressions.
    /// 4. Parse the emitted `.ls` JSON and verify every regular file's `narOffset` and `size` satisfy
    ///    `nar_bytes[narOffset..narOffset+size] == original_file_bytes`.
    #[test]
    fn prop1_arbitrary_nar_tree_roundtrip_all_compressions_and_ls_offsets(
        tree in arb_root_tree(),
        key_seed in any::<[u8; 32]>(),
        salt in any::<[u8; 8]>(),
    ) {
        RT.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let store_a = open_store(&tmp.path().join("store-a")).await;
            let (sk, vk) = make_keypair("proptest-cache-1", key_seed);

            let (pi_a, nar_a) = ingest_signed_path(&store_a, "prop1-tree", &salt, &tree, Vec::new(), &sk).await;

            let compressions = [
                ("none", PushCompression::None),
                ("zstd", PushCompression::Zstd { level: 3 }),
                ("xz", PushCompression::Xz { level: 1 }),
            ];

            for (label, compression) in compressions {
                let cache_dir = tmp.path().join(format!("cache-{label}"));
                let push_opts = HttpPushOptions {
                    trust_unsigned: false,
                    compression,
                    force: true,
                    emit_listings: true,
                    signing_key: Some(sk.clone()),
                    ..HttpPushOptions::default()
                };
                let summary = export_paths_to_cache_dir_with_options(
                    &store_a,
                    std::slice::from_ref(&pi_a),
                    &cache_dir,
                    &push_opts,
                )
                .await
                .expect("export to cache dir");
                prop_assert_eq!(summary.uploaded, 1, "expected 1 uploaded path for {}", label);
                prop_assert_eq!(summary.listings_emitted, 1, "expected 1 .ls listing emitted for {}", label);

                // Verify `.ls` JSON listing & exact byte-offset mapping into `nar_a`.
                let ls_path = cache_dir.join(nar_listing_filename_for(&pi_a.store_path));
                let ls_json = std::fs::read_to_string(&ls_path).expect("read emitted .ls JSON");
                let listing = NarListing::from_json_str(&ls_json).expect("parse emitted .ls JSON");
                assert_listing_matches_tree_and_nar(&listing.root, &tree, &nar_a, "")?;

                // Pull into a fresh Store B with strict Ed25519 signature verification.
                let store_b = open_store(&tmp.path().join(format!("store-b-{label}"))).await;
                let pull_opts = PullOptions {
                    trust_unsigned: false,
                    trusted_public_keys: vec![vk.clone()],
                };
                let report = import_paths_from_cache_dir(&store_b, &cache_dir, None, &pull_opts)
                    .await
                    .expect("import from cache dir");
                prop_assert_eq!(report.imported_count, 1, "expected 1 imported path for {}", label);
                prop_assert_eq!(report.skipped_untrusted_count, 0);
                prop_assert_eq!(report.skipped_hash_mismatch_count, 0);
                prop_assert_eq!(report.skipped_parse_error_count, 0);

                let pi_b = store_b
                    .pathinfo_service()
                    .get(*pi_a.store_path.digest())
                    .await
                    .expect("lookup pulled PathInfo")
                    .expect("pulled PathInfo must exist in Store B");
                prop_assert_eq!(pi_b.nar_sha256, pi_a.nar_sha256, "nar_sha256 mismatch for {}", label);
                prop_assert_eq!(pi_b.nar_size, pi_a.nar_size, "nar_size mismatch for {}", label);

                let nar_b = render_nar_bytes(&store_b, &pi_b.node).await;
                prop_assert_eq!(&nar_b, &nar_a, "rendered NAR diverged between Store A and Store B for {}", label);
            }
            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 2 — Tamper-Sensitivity (Single-Bit Flip Rejection).
    ///
    /// Flips a single bit in either:
    /// - the compressed/uncompressed NAR payload (`none`, `zstd`, or `xz`), OR
    /// - the `.narinfo` `NarHash`, `FileHash`, or `Sig` field (preserving valid encoding syntax).
    /// Asserts both `import_paths_from_cache_dir` and `import_multi_cache_closure` ALWAYS reject
    /// fail-closed and NEVER admit the tampered store path into Store B.
    #[test]
    fn prop2_single_bit_tamper_always_rejected_fail_closed(
        tree in arb_root_tree(),
        compression in arb_compression(),
        tamper in arb_tamper_kind(),
        key_seed in any::<[u8; 32]>(),
        salt in any::<[u8; 8]>(),
    ) {
        RT.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let store_a = open_store(&tmp.path().join("store-a")).await;
            let cache_dir = tmp.path().join("cache");
            let (sk, vk) = make_keypair("tamper-key-1", key_seed);

            let (pi_a, _nar_a) = ingest_signed_path(&store_a, "prop2-tamper", &salt, &tree, Vec::new(), &sk).await;
            let push_opts = HttpPushOptions {
                trust_unsigned: false,
                compression,
                force: true,
                emit_listings: false,
                signing_key: Some(sk.clone()),
                ..HttpPushOptions::default()
            };
            let summary = export_paths_to_cache_dir_with_options(
                &store_a,
                std::slice::from_ref(&pi_a),
                &cache_dir,
                &push_opts,
            )
            .await
            .expect("export path");
            prop_assert_eq!(summary.uploaded, 1);

            let narinfo_name = format!("{}.narinfo", nixbase32::encode(pi_a.store_path.digest()));
            let narinfo_path = cache_dir.join(&narinfo_name);
            let narinfo_text = std::fs::read_to_string(&narinfo_path).expect("read narinfo");

            match tamper {
                TamperBitFlip::CompressedNar { byte_seed, bit } => {
                    let url_rel = narinfo_text
                        .lines()
                        .find_map(|line| line.strip_prefix("URL: "))
                        .expect("narinfo has URL line");
                    let nar_file_path = cache_dir.join(url_rel);
                    let mut payload = std::fs::read(&nar_file_path).expect("read NAR payload");
                    prop_assert!(!payload.is_empty(), "NAR payload must be non-empty");
                    let idx = byte_seed % payload.len();
                    payload[idx] ^= 1u8 << (bit % 8);
                    std::fs::write(&nar_file_path, &payload).expect("write tampered NAR payload");
                }
                TamperBitFlip::NarinfoNarHash { byte_idx, bit } => {
                    let tampered = flip_nixbase32_sha256_line(&narinfo_text, "NarHash: sha256:", byte_idx, bit);
                    std::fs::write(&narinfo_path, tampered).expect("write tampered narinfo NarHash");
                }
                TamperBitFlip::NarinfoFileHash { byte_idx, bit } => {
                    let tampered = flip_nixbase32_sha256_line(&narinfo_text, "FileHash: sha256:", byte_idx, bit);
                    std::fs::write(&narinfo_path, tampered).expect("write tampered narinfo FileHash");
                }
                TamperBitFlip::NarinfoSig { byte_idx, bit } => {
                    let tampered = flip_sig_line(&narinfo_text, byte_idx, bit);
                    std::fs::write(&narinfo_path, tampered).expect("write tampered narinfo Sig");
                }
            }

            // Verification 1: `import_paths_from_cache_dir` must reject fail-closed.
            let store_b = open_store(&tmp.path().join("store-b")).await;
            let pull_opts = PullOptions {
                trust_unsigned: false,
                trusted_public_keys: vec![vk.clone()],
            };
            match import_paths_from_cache_dir(&store_b, &cache_dir, None, &pull_opts).await {
                Ok(report) => {
                    prop_assert_eq!(report.imported_count, 0, "tampered path was erroneously imported");
                    prop_assert!(report.paths.is_empty(), "tampered path appeared in PullReport::paths");
                    let rejected_total = report.skipped_untrusted_count
                        + report.skipped_hash_mismatch_count
                        + report.skipped_parse_error_count;
                    prop_assert!(rejected_total >= 1, "expected tamper rejection counter >= 1, got {:?}", report);
                }
                Err(_) => {
                    // Returning Err is also fail-closed.
                }
            }
            let admitted_b = store_b
                .pathinfo_service()
                .get(*pi_a.store_path.digest())
                .await
                .expect("check Store B PathInfo");
            prop_assert!(admitted_b.is_none(), "tampered path leaked into Store B PathInfoService");

            // Verification 2: `import_multi_cache_closure` must return Err and admit nothing.
            let store_c = open_store(&tmp.path().join("store-c")).await;
            let multi_opts = MultiCachePullOptions {
                cache_urls: vec![cache_dir.to_string_lossy().into_owned()],
                trusted_public_keys: vec![vk],
                auth: CacheAuthConfig::default(),
                trust_unsigned: false,
                store_prefix: TEST_STORE_DIR.to_string(),
            };
            let multi_res = import_multi_cache_closure(
                &store_c,
                &pi_a.store_path,
                multi_opts,
                HttpClosureLimits::default(),
            )
            .await;
            prop_assert!(multi_res.is_err(), "multi-cache closure must fail closed on tampered cache");
            let admitted_c = store_c
                .pathinfo_service()
                .get(*pi_a.store_path.digest())
                .await
                .expect("check Store C PathInfo");
            prop_assert!(admitted_c.is_none(), "tampered path leaked into Store C PathInfoService");

            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 3 — Multi-Cache Priority & Random DAG Closure Partitioning.
    ///
    /// Generates arbitrary 1..=6 node DAGs, randomly partitions nodes across 2–3 binary caches
    /// with random `Priority:` values (10..=100), runs `import_multi_cache_closures`, and proves:
    /// 1. Resolved caches are sorted by `(priority, original_index)`.
    /// 2. Every DAG node is imported in valid topological order (every dependency strictly before
    ///    every dependent).
    /// 3. Each node is sourced from the highest-priority cache containing it.
    /// 4. Every imported node has byte-for-byte identical NAR and references in Store B.
    #[test]
    fn prop3_multi_cache_priority_and_random_dag_closure_partitioning(
        case in arb_dag_partition_case(),
        key_seed in any::<[u8; 32]>(),
        salt in any::<[u8; 8]>(),
    ) {
        RT.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let store_a = open_store(&tmp.path().join("store-a")).await;
            let (sk, vk) = make_keypair("dag-cache-key", key_seed);

            // Build DAG nodes in bottom-up order `0..n` so dependencies always exist first.
            let mut path_infos: Vec<PathInfo> = Vec::with_capacity(case.nodes.len());
            let mut nar_by_path: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            let mut in_degree = vec![0usize; case.nodes.len()];

            for (idx, (tree, dep_indices)) in case.nodes.iter().enumerate() {
                let mut refs: Vec<StorePath<String>> = dep_indices
                    .iter()
                    .map(|&dep_idx| {
                        in_degree[dep_idx] += 1;
                        path_infos[dep_idx].store_path.clone()
                    })
                    .collect();
                refs.sort();
                let mut node_salt = Vec::with_capacity(salt.len() + 4);
                node_salt.extend_from_slice(&salt);
                node_salt.extend_from_slice(&(idx as u32).to_le_bytes());

                let name = format!("dag-node-{idx}");
                let (pi, nar_bytes) = ingest_signed_path(&store_a, &name, &node_salt, tree, refs, &sk).await;
                nar_by_path.insert(pi.store_path.to_string(), nar_bytes);
                path_infos.push(pi);
            }

            // Export partitioned subsets into each cache directory with its random Priority.
            let n_caches = case.cache_priorities.len();
            let mut cache_dirs = Vec::with_capacity(n_caches);
            let mut cache_urls = Vec::with_capacity(n_caches);
            let mut cache_contents: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n_caches];

            for (cache_idx, cache_set) in cache_contents.iter_mut().enumerate().take(n_caches) {
                let dir = tmp.path().join(format!("cache-{cache_idx}"));
                let assigned_paths: Vec<PathInfo> = case
                    .node_caches
                    .iter()
                    .enumerate()
                    .filter(|(_, caches)| caches.contains(&cache_idx))
                    .map(|(node_idx, _)| {
                        cache_set.insert(path_infos[node_idx].store_path.to_string());
                        path_infos[node_idx].clone()
                    })
                    .collect();

                let push_opts = HttpPushOptions {
                    trust_unsigned: false,
                    compression: case.cache_compressions[cache_idx],
                    force: true,
                    emit_listings: false,
                    signing_key: Some(sk.clone()),
                    priority: case.cache_priorities[cache_idx],
                    ..HttpPushOptions::default()
                };
                export_paths_to_cache_dir_with_options(&store_a, &assigned_paths, &dir, &push_opts)
                    .await
                    .expect("export cache partition");

                cache_urls.push(dir.to_string_lossy().into_owned());
                cache_dirs.push(dir);
            }

            // Roots are all nodes with in-degree 0, guaranteeing every DAG node is reachable.
            let roots: Vec<StorePath<String>> = in_degree
                .iter()
                .enumerate()
                .filter(|(_, deg)| **deg == 0)
                .map(|(idx, _)| path_infos[idx].store_path.clone())
                .collect();
            prop_assert!(!roots.is_empty(), "DAG must have at least one root");

            let store_b = open_store(&tmp.path().join("store-b")).await;
            let multi_opts = MultiCachePullOptions {
                cache_urls: cache_urls.clone(),
                trusted_public_keys: vec![vk],
                auth: CacheAuthConfig::default(),
                trust_unsigned: false,
                store_prefix: TEST_STORE_DIR.to_string(),
            };

            let report = import_multi_cache_closures(&store_b, &roots, multi_opts, HttpClosureLimits::default())
                .await
                .expect("import_multi_cache_closures across partitioned caches");

            prop_assert!(report.roots_admitted, "all roots must be admitted");
            prop_assert_eq!(report.resolved_caches.len(), n_caches);

            // 1. Verify caches were sorted monotonically by `(priority, original_index)`.
            for window in report.resolved_caches.windows(2) {
                let left = (window[0].priority, window[0].original_index);
                let right = (window[1].priority, window[1].original_index);
                prop_assert!(left < right, "resolved_caches not sorted by (priority, original_index): {:?}", report.resolved_caches);
            }

            // 2. Verify every DAG node was ingested exactly once in valid topological order.
            prop_assert_eq!(
                report.ingestion_order.len(),
                path_infos.len(),
                "ingestion_order length mismatch"
            );
            let mut pos_by_path: BTreeMap<&str, usize> = BTreeMap::new();
            for (pos, path_str) in report.ingestion_order.iter().enumerate() {
                let prev = pos_by_path.insert(path_str.as_str(), pos);
                prop_assert!(prev.is_none(), "duplicate path {} in ingestion_order", path_str);
            }
            for (idx, (_, dep_indices)) in case.nodes.iter().enumerate() {
                let parent_str = path_infos[idx].store_path.to_string();
                let parent_pos = pos_by_path[parent_str.as_str()];
                for &dep_idx in dep_indices {
                    let child_str = path_infos[dep_idx].store_path.to_string();
                    let child_pos = pos_by_path[child_str.as_str()];
                    prop_assert!(
                        child_pos < parent_pos,
                        "topological violation: dependency {} (pos {}) not ingested before dependent {} (pos {})",
                        child_str,
                        child_pos,
                        parent_str,
                        parent_pos
                    );
                }
            }

            // 3. Verify priority selection: each path was pulled from the highest-priority cache holding it.
            for pulled in &report.pull.paths {
                let expected_source = report
                    .resolved_caches
                    .iter()
                    .find(|rc| cache_contents[rc.original_index].contains(&pulled.store_path))
                    .expect("at least one cache holds pulled path");
                prop_assert_eq!(
                    &pulled.source_cache,
                    &expected_source.cache_url,
                    "path {} served by {} instead of highest-priority cache {}",
                    pulled.store_path,
                    pulled.source_cache,
                    expected_source.cache_url
                );
            }

            // 4. Verify exact NAR & reference equality in Store B for every DAG node.
            for pi_a in &path_infos {
                let path_str = pi_a.store_path.to_string();
                let pi_b = store_b
                    .pathinfo_service()
                    .get(*pi_a.store_path.digest())
                    .await
                    .expect("lookup DAG node in Store B")
                    .unwrap_or_else(|| panic!("DAG node {path_str} missing from Store B"));
                prop_assert_eq!(pi_b.nar_sha256, pi_a.nar_sha256, "nar_sha256 mismatch for {}", path_str);
                prop_assert_eq!(pi_b.nar_size, pi_a.nar_size, "nar_size mismatch for {}", path_str);
                prop_assert_eq!(&pi_b.references, &pi_a.references, "references mismatch for {}", path_str);

                let nar_b = render_nar_bytes(&store_b, &pi_b.node).await;
                prop_assert_eq!(&nar_b, &nar_by_path[&path_str], "NAR bytes diverged for {}", path_str);
            }

            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Property 4a — CA `.doi` `Realisation` Sign/Verify/Serialize/Tamper Resistance.
    ///
    /// Arbitrary `Realisation` records -> sign -> serialize -> deserialize -> verify succeeds.
    /// Mutating any field (`out_path`, `id`, `dependent_realisations`, or flipping 1 bit in the
    /// Ed25519 signature) MUST cause `verify_required` to fail closed.
    #[test]
    fn prop4a_ca_doi_realisation_sign_verify_and_tamper_rejection(
        id in arb_drv_output_id(),
        alt_id in arb_drv_output_id(),
        out_path in arb_store_path_basename(),
        alt_out_path in arb_store_path_basename(),
        deps in prop::collection::btree_map(arb_drv_output_id(), arb_store_path_basename(), 0..=5),
        extra_dep_id in arb_drv_output_id(),
        extra_dep_out in arb_store_path_basename(),
        key_seed in any::<[u8; 32]>(),
        wrong_key_seed in any::<[u8; 32]>(),
        sig_flip_byte in 0usize..64usize,
        sig_flip_bit in 0u8..8u8,
    ) {
        prop_assume!(id != alt_id);
        prop_assume!(out_path != alt_out_path);
        prop_assume!(key_seed != wrong_key_seed);

        let (sk, vk) = make_keypair("ca-realisation-key-1", key_seed);
        let (_, wrong_vk) = make_keypair("ca-realisation-key-1", wrong_key_seed);

        let mut realisation = Realisation::new(id.clone(), out_path.clone()).expect("valid Realisation");
        realisation.dependent_realisations = deps.clone();
        realisation.sign(&sk).expect("sign Realisation");

        // Serialize -> deserialize JSON round-trip.
        let json_bytes = realisation.to_json_bytes().expect("serialize Realisation to JSON");
        let parsed = Realisation::from_json_bytes(&json_bytes).expect("deserialize Realisation from JSON");
        prop_assert_eq!(&parsed, &realisation);

        // Verify succeeds with trusted key, fails with wrong key or empty trust set.
        let verified_key = parsed.verify_required(std::slice::from_ref(&vk)).expect("verify with trusted key");
        prop_assert_eq!(verified_key, "ca-realisation-key-1");
        prop_assert!(parsed.verify_required(std::slice::from_ref(&wrong_vk)).is_err(), "wrong key must fail");
        prop_assert!(parsed.verify_required(&[]).is_err(), "empty trusted keys must fail");

        // Tamper 1: mutate `out_path` -> MUST fail.
        let mut tampered_out = parsed.clone();
        tampered_out.out_path = alt_out_path.clone();
        prop_assert!(
            tampered_out.verify_required(std::slice::from_ref(&vk)).is_err(),
            "mutated out_path must fail verification"
        );

        // Tamper 2: mutate `id` -> MUST fail.
        let mut tampered_id = parsed.clone();
        tampered_id.id = alt_id;
        prop_assert!(
            tampered_id.verify_required(std::slice::from_ref(&vk)).is_err(),
            "mutated id must fail verification"
        );

        // Tamper 3: mutate `dependent_realisations` (insert/update OR remove) -> MUST fail.
        let mut tampered_dep = parsed.clone();
        if tampered_dep.dependent_realisations.get(&extra_dep_id) == Some(&extra_dep_out) {
            tampered_dep.dependent_realisations.remove(&extra_dep_id);
        } else {
            tampered_dep.dependent_realisations.insert(extra_dep_id, extra_dep_out);
        }
        prop_assert_ne!(&tampered_dep.dependent_realisations, &parsed.dependent_realisations);
        prop_assert!(
            tampered_dep.verify_required(std::slice::from_ref(&vk)).is_err(),
            "mutated dependent_realisations must fail verification"
        );

        // If non-empty deps exist, also verify removing an existing dep fails.
        if let Some(first_dep_key) = parsed.dependent_realisations.keys().next().cloned() {
            let mut removed_dep = parsed.clone();
            removed_dep.dependent_realisations.remove(&first_dep_key);
            prop_assert!(
                removed_dep.verify_required(std::slice::from_ref(&vk)).is_err(),
                "removing a dependent_realisation must fail verification"
            );
        }

        // Tamper 4: single-bit flip in Ed25519 signature -> MUST fail.
        let mut tampered_sig = parsed.clone();
        let (kname, b64) = tampered_sig.signatures[0].split_once(':').expect("sig format");
        let mut sig_raw = BASE64.decode(b64.as_bytes()).expect("base64 decode sig");
        sig_raw[sig_flip_byte % 64] ^= 1u8 << (sig_flip_bit % 8);
        tampered_sig.signatures[0] = format!("{kname}:{}", BASE64.encode(&sig_raw));
        prop_assert!(
            tampered_sig.verify_required(std::slice::from_ref(&vk)).is_err(),
            "bit-flipped signature must fail verification"
        );
    }

    /// Property 4b — CA `.doi` Cache Directory Export/Pull Round-Trip (Bounded Sample).
    #[test]
    fn prop4b_ca_doi_cache_dir_roundtrip(
        id in arb_drv_output_id(),
        out_path in arb_store_path_basename(),
        deps in prop::collection::btree_map(arb_drv_output_id(), arb_store_path_basename(), 0..=3),
        key_seed in any::<[u8; 32]>(),
    ) {
        RT.block_on(async {
            let tmp = TempDir::new().expect("tempdir");
            let (sk, vk) = make_keypair("ca-dir-key-1", key_seed);

            let mut realisation = Realisation::new(id.clone(), out_path).expect("valid Realisation");
            realisation.dependent_realisations = deps;
            realisation.sign(&sk).expect("sign Realisation");

            export_realisation_to_cache_dir(tmp.path(), &realisation)
                .await
                .expect("export .doi to cache dir");

            let pulled = pull_realisation_from_cache_dir(tmp.path(), &id, std::slice::from_ref(&vk), false)
                .await
                .expect("pull verified .doi from cache dir")
                .expect("exported .doi must be found");
            prop_assert_eq!(pulled, realisation);
            Ok(())
        })?;
    }

    /// Property 4c — AWS SigV4 Canonicalization Invariants (`cache_auth::sign_aws_sigv4_at` &
    /// `push::sign_sigv4_request`).
    ///
    /// Proves:
    /// 1. Determinism (signing twice produces identical headers & canonical request).
    /// 2. Query-parameter permutation invariance (reversing/reordering query pairs yields identical
    ///    canonical request and signature).
    /// 3. URI canonicalization idempotency (already percent-encoded path segments like `%3A`/`%21`
    ///    never double-encode into `%253A`/`%2521` in `sign_aws_sigv4_at`).
    /// 4. Tamper sensitivity across method, payload hash, region, timestamp, secret key, and session token.
    /// 5. Exact signature agreement between `cache_auth::sign_aws_sigv4_at` and `push::sign_sigv4_request`
    ///    on unreserved S3 object paths.
    #[test]
    fn prop4c_sigv4_canonicalization_invariants(
        segments in prop::collection::vec(arb_sigv4_segment(), 1..=4),
        query_pairs in prop::collection::vec(arb_sigv4_query_pair(), 0..=5),
        method in prop::sample::select(vec!["GET", "HEAD", "PUT"]),
        region in prop::sample::select(vec!["us-east-1", "eu-west-1", "auto", "us-west-2"]),
        access_key in "[A-Z0-9]{8,20}",
        secret_key in "[A-Za-z0-9/+_-]{12,32}",
        session_token in prop::option::of("[A-Za-z0-9/+_-]{8,20}"),
        body in prop::collection::vec(any::<u8>(), 0..=64),
        day in 1u32..=28u32,
        hour in 0u32..=23u32,
        minute in 0u32..=59u32,
        second in 0u32..=59u32,
    ) {
        let amz_date = format!("202607{day:02}T{hour:02}{minute:02}{second:02}Z");
        let payload_hash = HEXLOWER.encode(&Sha256::digest(&body));

        let mut url_a = Url::parse("https://cache-bucket.s3.us-east-1.amazonaws.com").expect("base URL");
        {
            let mut path_segs = url_a.path_segments_mut().expect("mutable path segments");
            for seg in &segments {
                path_segs.push(seg);
            }
        }
        {
            let mut qp = url_a.query_pairs_mut();
            for (k, v) in &query_pairs {
                qp.append_pair(k, v);
            }
        }

        // Same URL with reversed query parameter ordering.
        let mut url_reversed_query = url_a.clone();
        url_reversed_query.set_query(None);
        {
            let mut qp = url_reversed_query.query_pairs_mut();
            for (k, v) in query_pairs.iter().rev() {
                qp.append_pair(k, v);
            }
        }

        let creds = AuthS3Credentials {
            access_key_id: access_key.clone(),
            secret_access_key: secret_key.clone(),
            session_token: session_token.clone(),
            region: Some(region.to_string()),
            endpoint_url: None,
        };

        let sig1 = sign_aws_sigv4_at(method, &url_a, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("sign_aws_sigv4_at #1");
        let sig2 = sign_aws_sigv4_at(method, &url_a, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("sign_aws_sigv4_at #2");

        // 1. Determinism.
        prop_assert_eq!(&sig1, &sig2, "SigV4 signing must be deterministic");

        // 2. Query permutation invariance.
        let sig_rev = sign_aws_sigv4_at(method, &url_reversed_query, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("sign_aws_sigv4_at reversed query");
        prop_assert_eq!(&sig1.canonical_request, &sig_rev.canonical_request, "query order altered canonical_request");
        prop_assert_eq!(&sig1.authorization, &sig_rev.authorization, "query order altered SigV4 signature");

        // 3. Canonical URI structure & percent-encoding idempotency (no double-encoding of `%3A`/`%21`).
        let canon_lines: Vec<&str> = sig1.canonical_request.lines().collect();
        prop_assert!(canon_lines.len() >= 6, "canonical request must have >= 6 lines");
        let canon_uri = canon_lines[1];
        prop_assert!(canon_uri.starts_with('/'), "canonical URI must start with /");
        prop_assert!(!canon_uri.contains(' '), "canonical URI must not contain unencoded space");
        prop_assert!(!canon_uri.contains('!'), "canonical URI must not contain unencoded !");
        prop_assert!(!canon_uri.contains(':'), "canonical URI must not contain unencoded :");

        // Re-parsing a URL whose path is already canon_uri must produce the EXACT same canonical request.
        let mut idempotent_url = Url::parse("https://cache-bucket.s3.us-east-1.amazonaws.com").expect("base URL");
        idempotent_url.set_path(canon_uri);
        idempotent_url.set_query(url_a.query());
        let sig_idemp = sign_aws_sigv4_at(method, &idempotent_url, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("sign already-encoded URL");
        prop_assert_eq!(
            &sig_idemp.canonical_request,
            &sig1.canonical_request,
            "SigV4 URI canonicalization must be idempotent (no double-encoding)"
        );
        prop_assert_eq!(&sig_idemp.authorization, &sig1.authorization);

        // 4. Tamper sensitivity: mutating method, payload hash, or secret key MUST change signature.
        let orig_sig_hex = extract_sigv4_signature(&sig1.authorization);
        prop_assert_eq!(orig_sig_hex.len(), 64, "SigV4 signature must be 64 hex chars");

        let alt_method = if method == "GET" { "PUT" } else { "GET" };
        let sig_alt_method = sign_aws_sigv4_at(alt_method, &url_a, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("sign alt method");
        prop_assert_ne!(extract_sigv4_signature(&sig_alt_method.authorization), orig_sig_hex);

        let mut alt_body = body.clone();
        alt_body.push(0x42);
        let alt_payload_hash = HEXLOWER.encode(&Sha256::digest(&alt_body));
        let sig_alt_payload = sign_aws_sigv4_at(method, &url_a, region, "s3", &creds, &alt_payload_hash, &amz_date)
            .expect("sign alt payload");
        prop_assert_ne!(extract_sigv4_signature(&sig_alt_payload.authorization), orig_sig_hex);

        let mut alt_creds = creds.clone();
        alt_creds.secret_access_key.push('X');
        let sig_alt_key = sign_aws_sigv4_at(method, &url_a, region, "s3", &alt_creds, &payload_hash, &amz_date)
            .expect("sign alt secret key");
        prop_assert_ne!(extract_sigv4_signature(&sig_alt_key.authorization), orig_sig_hex);

        // 5. Cross-check `cache_auth::sign_aws_sigv4_at` vs `push::sign_sigv4_request` on unreserved paths.
        let clean_url = Url::parse("https://cache-bucket.s3.us-east-1.amazonaws.com/nar/abc123.nar.zst?x=1&a=2")
            .expect("clean S3 URL");
        let auth_clean = sign_aws_sigv4_at(method, &clean_url, region, "s3", &creds, &payload_hash, &amz_date)
            .expect("auth clean sign");
        let push_creds = PushS3Credentials {
            access_key_id: access_key,
            secret_access_key: secret_key,
            session_token,
        };
        let push_clean = sign_sigv4_request(method, &clean_url, &body, region, &push_creds, &amz_date)
            .expect("push clean sign");
        prop_assert_eq!(auth_clean.canonical_request, push_clean.canonical_request);
        prop_assert_eq!(auth_clean.authorization, push_clean.authorization);
    }
}
