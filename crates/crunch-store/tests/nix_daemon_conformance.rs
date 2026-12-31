//! Declarative upstream `nix-daemon` wire-protocol conformance suite & expectation ratchet.
//!
//! Inspired by ekabuild's `conformance/upstream/expectations.toml`, every protocol negotiation
//! version, worker opcode, and security/framing boundary is registered in [`EXPECTATIONS`] with
//! an explicit [`ExpectationStatus`] and justification.
//!
//! Ratchet invariants:
//! - Any [`ExpectationStatus::Pass`] case that regresses FAILS the suite.
//! - Any [`ExpectationStatus::ExpectedUnsupported`] case that starts passing unexpectedly FAILS the
//!   suite, forcing explicit promotion to [`ExpectationStatus::Pass`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crunch_store::PathInfo;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use crunch_store::nix_daemon_server::DAEMON_VERSION;
use crunch_store::nix_daemon_server::NixDaemonSecurityPolicy;
use crunch_store::nix_daemon_server::NixDaemonServerConfig;
use crunch_store::nix_daemon_server::SERVER_PROTOCOL_VERSION;
use crunch_store::nix_daemon_server::STDERR_ERROR;
use crunch_store::nix_daemon_server::STDERR_LAST;
use crunch_store::nix_daemon_server::STDERR_NEXT;
use crunch_store::nix_daemon_server::UntrustedOptionPolicy;
use crunch_store::nix_daemon_server::WORKER_MAGIC_1;
use crunch_store::nix_daemon_server::WORKER_MAGIC_2;
use crunch_store::nix_daemon_server::is_restricted_setting;
use crunch_store::nix_daemon_server::is_untrusted_allowed_setting;
use crunch_store::nix_daemon_server::opcode;
use crunch_store::nix_daemon_server::start_nix_daemon_server;
use crunch_store::nix_daemon_server::start_nix_daemon_server_with_policy;
use crunch_store::nix_grpc_server::BuildDerivationHook;
use crunch_store::nix_grpc_server::BuildDerivationHookOutput;
use crunch_store::nix_grpc_server::BuildDerivationHookRequest;
use crunch_store::nix_grpc_server::WireBasicDerivation;
use crunch_store::nix_grpc_server::WireBasicDerivationOutput;
use crunch_store::nix_grpc_server::WireBuildResult;
use crunch_store::nix_grpc_server::WireUnkeyedValidPathInfo;
use crunch_store::nix_grpc_server::WireValidPathInfo;
use crunch_store::nix_grpc_server::encode_basic_derivation;
use crunch_store::nix_grpc_server::encode_unkeyed_valid_path_info;
use crunch_store::nix_grpc_server::encode_valid_path_info;
use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixbase32;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::build_ca_path_with_store_dir;
use sha2::Digest as _;
use sha2::Sha256;
use snix_castore::Node;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::net::unix::OwnedWriteHalf;
use tonic::Status;

const V123: u64 = (1 << 8) | 23;
const V133: u64 = (1 << 8) | 33;
const V135: u64 = (1 << 8) | 35;
const V137: u64 = (1 << 8) | 37;

// Upstream Nix obsolete/unimplemented opcodes tracked by the conformance ratchet.
const OP_HAS_SUBSTITUTES: u64 = 3;
const OP_QUERY_PATH_HASH: u64 = 4;
const OP_QUERY_REFERENCES: u64 = 5;
const OP_ADD_TO_STORE: u64 = 7;
const OP_ADD_TEXT_TO_STORE: u64 = 8;
const OP_SYNC_WITH_GC: u64 = 13;
const OP_QUERY_DERIVATION_OUTPUTS: u64 = 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectationStatus {
    Pass,
    ExpectedUnsupported,
}

#[derive(Clone, Copy, Debug)]
struct ConformanceExpectation {
    id: &'static str,
    category: &'static str,
    status: ExpectationStatus,
    justification: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CaseOutcome {
    Passed,
    Unsupported(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RatchetSummary {
    total: usize,
    passed: usize,
    expected_unsupported: usize,
}

/// Declarative conformance expectation matrix for Mantle's `nix-daemon` worker protocol server.
const EXPECTATIONS: &[ConformanceExpectation] = &[
    // ── Protocol negotiation ─────────────────────────────────────────────────
    ConformanceExpectation {
        id: "handshake_1_23",
        category: "negotiation",
        status: ExpectationStatus::Pass,
        justification: "Minimum supported framed-NAR client protocol 1.23 omits daemon version and trust level.",
    },
    ConformanceExpectation {
        id: "handshake_1_33",
        category: "negotiation",
        status: ExpectationStatus::Pass,
        justification: "Protocol 1.33 includes daemon version string and omits trust level.",
    },
    ConformanceExpectation {
        id: "handshake_1_35",
        category: "negotiation",
        status: ExpectationStatus::Pass,
        justification: "Protocol 1.35 includes daemon version string and client trust level.",
    },
    ConformanceExpectation {
        id: "handshake_1_37",
        category: "negotiation",
        status: ExpectationStatus::Pass,
        justification: "Current highest worker protocol 1.37 negotiates cleanly with full BuildResult fields.",
    },
    // ── Worker opcodes ───────────────────────────────────────────────────────
    ConformanceExpectation {
        id: "op_is_valid_path",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 1 (IsValidPath) checks local store validity.",
    },
    ConformanceExpectation {
        id: "op_has_substitutes",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 3 (HasSubstitutes) is obsolete since protocol 1.12; superseded by QuerySubstitutablePaths (32).",
    },
    ConformanceExpectation {
        id: "op_query_path_hash",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 4 (QueryPathHash) is obsolete; superseded by QueryPathInfo (26).",
    },
    ConformanceExpectation {
        id: "op_query_references",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 5 (QueryReferences) is obsolete; superseded by QueryPathInfo (26).",
    },
    ConformanceExpectation {
        id: "op_query_referrers",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 6 (QueryReferrers) scans valid PathInfos referencing the queried store path.",
    },
    ConformanceExpectation {
        id: "op_add_to_store",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 7 (AddToStore) legacy path upload is deferred; modern clients use AddToStoreNar (39) and AddMultipleToStore (44).",
    },
    ConformanceExpectation {
        id: "op_add_text_to_store",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 8 (AddTextToStore) is obsolete since protocol 1.25; superseded by AddToStoreNar (39).",
    },
    ConformanceExpectation {
        id: "op_build_paths",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 9 (BuildPaths) realizes derivations via BuildDerivationHook and ensures store paths.",
    },
    ConformanceExpectation {
        id: "op_ensure_path",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 10 (EnsurePath) validates or substitutes a store path.",
    },
    ConformanceExpectation {
        id: "op_add_temp_root",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 11 (AddTempRoot) validates store path syntax and registers temporary root.",
    },
    ConformanceExpectation {
        id: "op_add_indirect_root",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 12 (AddIndirectRoot) accepts indirect GC root registrations.",
    },
    ConformanceExpectation {
        id: "op_sync_with_gc",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 13 (SyncWithGC) is deferred because Mantle GC is explicit and plan-bound.",
    },
    ConformanceExpectation {
        id: "op_find_roots",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 14 (FindRoots) returns active link -> store_path GC root mappings.",
    },
    ConformanceExpectation {
        id: "op_set_options",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 19 (SetOptions) parses connection options and enforces trust boundaries.",
    },
    ConformanceExpectation {
        id: "op_query_derivation_outputs",
        category: "opcode",
        status: ExpectationStatus::ExpectedUnsupported,
        justification: "Opcode 22 (QueryDerivationOutputs) is obsolete since protocol 1.22; superseded by QueryDerivationOutputMap (41).",
    },
    ConformanceExpectation {
        id: "op_query_path_info",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 26 (QueryPathInfo) returns UnkeyedValidPathInfo for valid paths and 0 for misses.",
    },
    ConformanceExpectation {
        id: "op_query_path_from_hash_part",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 29 (QueryPathFromHashPart) resolves 32-char nixbase32 digest prefixes.",
    },
    ConformanceExpectation {
        id: "op_query_substitutable_path_infos",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 30 (QuerySubstitutablePathInfos) probes configured substituters.",
    },
    ConformanceExpectation {
        id: "op_query_valid_paths",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 31 (QueryValidPaths) filters valid paths preserving request order.",
    },
    ConformanceExpectation {
        id: "op_query_substitutable_paths",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 32 (QuerySubstitutablePaths) reports paths available in substituters.",
    },
    ConformanceExpectation {
        id: "op_query_valid_derivers",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 33 (QueryValidDerivers) returns valid .drv paths matching the path deriver.",
    },
    ConformanceExpectation {
        id: "op_build_derivation",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 36 (BuildDerivation) executes BasicDerivation through BuildDerivationHook.",
    },
    ConformanceExpectation {
        id: "op_nar_from_path",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 38 (NarFromPath) streams raw byte-exact NAR payload.",
    },
    ConformanceExpectation {
        id: "op_add_to_store_nar",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 39 (AddToStoreNar) verifies NAR SHA-256/size and ingests into castore.",
    },
    ConformanceExpectation {
        id: "op_query_missing",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 40 (QueryMissing) partitions targets into build/substitute/unknown sets.",
    },
    ConformanceExpectation {
        id: "op_query_derivation_output_map",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 41 (QueryDerivationOutputMap) returns output name -> store path map from ATerm .drv.",
    },
    ConformanceExpectation {
        id: "op_add_multiple_to_store",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 44 (AddMultipleToStore) ingests framed multi-path NAR batches.",
    },
    ConformanceExpectation {
        id: "op_build_paths_with_results",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 46 (BuildPathsWithResults) builds derivation closures and returns KeyedBuildResults.",
    },
    ConformanceExpectation {
        id: "op_add_perm_root",
        category: "opcode",
        status: ExpectationStatus::Pass,
        justification: "Opcode 47 (AddPermRoot) validates target path, pins store root, and installs symlink atomically.",
    },
    // ── Negative security & protocol resilience ──────────────────────────────
    ConformanceExpectation {
        id: "sec_untrusted_repair_add_nar_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted repair-flag privilege escalation defense: untrusted clients cannot pass repair=true to AddToStoreNar.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_repair_add_multiple_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted repair-flag privilege escalation defense: untrusted clients cannot pass repair=true to AddMultipleToStore.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_repair_build_paths_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted clients cannot invoke BuildPaths in bmRepair mode.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_set_options_restricted_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted SetOptions overrides for non-allowlisted settings fail closed under opt-in Reject policy.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_set_options_warn_and_ignore",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted SetOptions overrides emit STDERR_NEXT warnings without applying under WarnAndIgnore.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_set_options_nixos_default_policy",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Default NixDaemonSecurityPolicy accepts real NixOS-style SetOptions payloads, preserves allowlisted timeout, and drops privileged keys.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_forged_sig_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted AddToStoreNar rejects forged or untrusted Ed25519 signatures (including x:AAAA).",
    },
    ConformanceExpectation {
        id: "sec_untrusted_valid_ed25519_sig_accepted",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted AddToStoreNar accepts paths carrying a cryptographically valid Ed25519 signature matching trusted_public_keys.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_ca_path_squatting_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted AddToStoreNar rejects fixed: CA path-squatting attempts and unverified text: CA claims.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_valid_fixed_ca_accepted",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted AddToStoreNar accepts valid fixed: CA paths whose content hash and computed CA store path match.",
    },
    ConformanceExpectation {
        id: "sec_untrusted_add_perm_root_rejected",
        category: "security",
        status: ExpectationStatus::Pass,
        justification: "Untrusted clients cannot register permanent GC roots via AddPermRoot.",
    },
    ConformanceExpectation {
        id: "sec_malformed_frame_length_rejected_daemon_alive",
        category: "resilience",
        status: ExpectationStatus::Pass,
        justification: "Oversized wire lengths and malformed framed streams drop only the bad client; daemon stays healthy.",
    },
    ConformanceExpectation {
        id: "sec_unknown_opcode_keeps_daemon_alive",
        category: "resilience",
        status: ExpectationStatus::Pass,
        justification: "Unknown opcodes emit STDERR_ERROR, close the desynced connection, and keep the listener serving.",
    },
];

fn evaluate_ratchet(
    expectations: &[ConformanceExpectation],
    outcomes: &BTreeMap<&'static str, CaseOutcome>,
) -> Result<RatchetSummary, Vec<String>> {
    let mut errors = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut passed = 0usize;
    let mut expected_unsupported = 0usize;

    for exp in expectations {
        if !seen_ids.insert(exp.id) {
            errors.push(format!("duplicate conformance expectation id '{}'", exp.id));
        }
        if exp.justification.trim().is_empty() {
            errors.push(format!("conformance case '{}' must provide a non-empty justification", exp.id));
        }
        let Some(outcome) = outcomes.get(exp.id) else {
            errors.push(format!("conformance case '{}' was never executed", exp.id));
            continue;
        };
        match (exp.status, outcome) {
            (ExpectationStatus::Pass, CaseOutcome::Passed) => {
                passed += 1;
            }
            (ExpectationStatus::Pass, CaseOutcome::Unsupported(msg)) => {
                errors
                    .push(format!("REGRESSION [{}] ({}): expected Pass, got Unsupported: {msg}", exp.id, exp.category));
            }
            (ExpectationStatus::Pass, CaseOutcome::Failed(msg)) => {
                errors.push(format!("REGRESSION [{}] ({}): expected Pass, failed: {msg}", exp.id, exp.category));
            }
            (ExpectationStatus::ExpectedUnsupported, CaseOutcome::Unsupported(_)) => {
                expected_unsupported += 1;
            }
            (ExpectationStatus::ExpectedUnsupported, CaseOutcome::Passed) => {
                errors.push(format!(
                    "RATCHET PROMOTION REQUIRED [{}] ({}): marked ExpectedUnsupported ({}) but PASSED — promote to ExpectationStatus::Pass",
                    exp.id, exp.category, exp.justification
                ));
            }
            (ExpectationStatus::ExpectedUnsupported, CaseOutcome::Failed(msg)) => {
                errors.push(format!(
                    "UNEXPECTED ERROR [{}] ({}): marked ExpectedUnsupported, failed with non-unsupported error: {msg}",
                    exp.id, exp.category
                ));
            }
        }
    }

    for id in outcomes.keys() {
        if !seen_ids.contains(id) {
            errors.push(format!("executed case '{id}' is missing from EXPECTATIONS table"));
        }
    }

    if errors.is_empty() {
        Ok(RatchetSummary {
            total: expectations.len(),
            passed,
            expected_unsupported,
        })
    } else {
        Err(errors)
    }
}

// ── Test harness helpers ─────────────────────────────────────────────────────

#[derive(Debug)]
struct TestAdmission;

impl StoreSourceLease for TestAdmission {}

impl StoreSourceAdmission for TestAdmission {
    fn admit(
        &self,
        _source: StoreSource<'_>,
        _store_prefix: &str,
    ) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
        Ok(Arc::new(Self))
    }
}

async fn open_test_store(dir: &Path) -> StoreHandle {
    let state_dir = dir.join("state");
    let output_dir = dir.join("output");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&output_dir).unwrap();
    StoreHandle::open(StoreConfig {
        backend: StoreBackend::Snix,
        state_dir,
        output_dir,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: "/nix/store".to_string(),
        base_state_dirs: Vec::new(),
        source_admission: Some(Arc::new(TestAdmission)),
    })
    .await
    .unwrap()
}

fn make_store_path(name: &str, seed: u8) -> StorePath<String> {
    let mut digest = [seed; 20];
    for (idx, b) in name.as_bytes().iter().enumerate().take(20) {
        digest[idx] ^= *b;
    }
    StorePath::from_name_and_digest_fixed(name, digest).unwrap()
}

fn full(sp: &StorePath<String>) -> String {
    format!("/nix/store/{sp}")
}

async fn put_file_path(
    store: &StoreHandle,
    name: &str,
    seed: u8,
    content: &[u8],
    references: Vec<StorePath<String>>,
    deriver: Option<StorePath<String>>,
) -> PathInfo {
    let mut writer = store.blob_service().open_write().await;
    writer.write_all(content).await.unwrap();
    let digest = writer.close().await.unwrap();
    let node = Node::File {
        digest,
        size: content.len() as u64,
        executable: false,
    };
    let mut nar = Vec::new();
    store.render_nar(&node, &mut nar).await.unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
    let signing_key = SigningKey::new("conformance-cache-1".to_string(), key);
    let mut pi = PathInfo {
        store_path: make_store_path(name, seed),
        node,
        references,
        nar_size: nar.len() as u64,
        nar_sha256: Sha256::digest(&nar).into(),
        signatures: Vec::new(),
        deriver,
        ca: None,
    };
    let mut narinfo = pi.to_narinfo();
    narinfo.add_signature_with_store_dir(&signing_key, store.store_dir());
    pi.signatures = narinfo.signatures.into_iter().map(|s| s.to_owned()).collect();
    store.pathinfo_service().put(pi.clone()).await.unwrap();
    pi
}

async fn render_nar(store: &StoreHandle, pi: &PathInfo) -> Vec<u8> {
    let mut nar = Vec::new();
    store.render_nar(&pi.node, &mut nar).await.unwrap();
    nar
}

fn wire_info(pi: &PathInfo) -> WireUnkeyedValidPathInfo {
    WireUnkeyedValidPathInfo {
        deriver: pi
            .deriver
            .as_ref()
            .map(|d| {
                let s = d.to_string();
                if s.ends_with(".drv") {
                    format!("/nix/store/{s}")
                } else {
                    format!("/nix/store/{s}.drv")
                }
            })
            .unwrap_or_default(),
        nar_hash_hex: data_encoding::HEXLOWER.encode(&pi.nar_sha256),
        references: pi.references.iter().map(|r| format!("/nix/store/{r}")).collect(),
        registration_time: 0,
        nar_size: pi.nar_size,
        ultimate: false,
        sigs: pi.signatures.iter().map(ToString::to_string).collect(),
        ca: String::new(),
    }
}

struct StubHook;

#[async_trait::async_trait]
impl BuildDerivationHook for StubHook {
    async fn build_derivation(&self, request: BuildDerivationHookRequest) -> Result<BuildDerivationHookOutput, Status> {
        let out_path = request.parsed_drv.outputs.first().map(|o| o.path.clone()).unwrap_or_default();
        Ok(BuildDerivationHookOutput {
            phases: vec!["buildPhase".to_string()],
            log_lines: vec![b"conformance-stub-built".to_vec()],
            result: WireBuildResult {
                status: 0,
                times_built: 1,
                start_time: 100,
                stop_time: 101,
                cpu_user_us: Some(42),
                built_outputs: BTreeMap::from([("out".to_string(), out_path)]),
                ..WireBuildResult::default()
            },
            outputs: Vec::new(),
        })
    }
}

// ── Minimal Nix worker-protocol wire helpers ─────────────────────────────────

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
    let rem = bytes.len() % 8;
    if rem != 0 {
        out.extend_from_slice(&[0u8; 8][..8 - rem]);
    }
}

fn put_strs(out: &mut Vec<u8>, items: &[String]) {
    put_u64(out, items.len() as u64);
    for item in items {
        put_str(out, item);
    }
}

fn put_framed(out: &mut Vec<u8>, data: &[u8], chunk: usize) {
    for piece in data.chunks(chunk) {
        put_u64(out, piece.len() as u64);
        out.extend_from_slice(piece);
    }
    put_u64(out, 0);
}

async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).await?;
    Ok(u64::from_le_bytes(buf))
}

async fn read_string<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<String> {
    let len = usize::try_from(read_u64(r).await?).map_err(|_| io::Error::other("len overflow"))?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let rem = len % 8;
    if rem != 0 {
        let mut pad = [0u8; 8];
        r.read_exact(&mut pad[..8 - rem]).await?;
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

async fn read_strings<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<String>> {
    let count = usize::try_from(read_u64(r).await?).map_err(|_| io::Error::other("count overflow"))?;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_string(r).await?);
    }
    Ok(out)
}

struct WireClient {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
    version: u64,
    daemon_version: Option<String>,
    trust: Option<u64>,
}

impl WireClient {
    async fn connect(socket: &Path, client_version: u64) -> io::Result<Self> {
        let stream = UnixStream::connect(socket).await?;
        let (rh, wh) = stream.into_split();
        let mut client = Self {
            r: BufReader::new(rh),
            w: wh,
            version: client_version,
            daemon_version: None,
            trust: None,
        };
        client.send_u64(WORKER_MAGIC_1).await?;
        let magic2 = read_u64(&mut client.r).await?;
        if magic2 != WORKER_MAGIC_2 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("bad magic2 {magic2:#x}")));
        }
        let server_ver = read_u64(&mut client.r).await?;
        if server_ver != SERVER_PROTOCOL_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unexpected server ver {server_ver:#x}")));
        }
        let negotiated = client_version.min(server_ver);
        client.version = negotiated;
        let mut out = Vec::new();
        put_u64(&mut out, client_version);
        put_u64(&mut out, 0); // cpu affinity
        put_u64(&mut out, 0); // reserve space
        client.send(&out).await?;
        let minor = negotiated & 0xff;
        if minor >= 33 {
            client.daemon_version = Some(read_string(&mut client.r).await?);
        }
        if minor >= 35 {
            client.trust = Some(read_u64(&mut client.r).await?);
        }
        let last = read_u64(&mut client.r).await?;
        if last != STDERR_LAST {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("expected STDERR_LAST, got {last:#x}")));
        }
        Ok(client)
    }

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.w.write_all(bytes).await?;
        self.w.flush().await
    }

    async fn send_u64(&mut self, v: u64) -> io::Result<()> {
        self.send(&v.to_le_bytes()).await
    }

    async fn drain_stderr(&mut self) -> Result<Vec<String>, String> {
        let mut logs = Vec::new();
        loop {
            let tag = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
            match tag {
                STDERR_LAST => return Ok(logs),
                STDERR_NEXT => logs.push(read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?),
                STDERR_ERROR => {
                    if (self.version & 0xff) >= 26 {
                        let _typ = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let _lvl = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let _name = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let msg = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let _pos = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let _traces = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        return Err(msg);
                    } else {
                        let msg = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        let _status = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                        return Err(msg);
                    }
                }
                other => return Err(format!("unexpected stderr tag {other:#x}")),
            }
        }
    }

    async fn probe_unsupported_opcode(socket: &Path, op: u64) -> CaseOutcome {
        let Ok(mut client) = Self::connect(socket, V137).await else {
            return CaseOutcome::Failed("failed to connect for unsupported opcode probe".to_string());
        };
        if let Err(err) = client.send_u64(op).await {
            return CaseOutcome::Failed(format!("failed sending opcode {op}: {err}"));
        }
        match client.drain_stderr().await {
            Ok(_) => CaseOutcome::Passed,
            Err(msg) if msg.contains("invalid or unsupported worker operation") => CaseOutcome::Unsupported(msg),
            Err(msg) => CaseOutcome::Failed(msg),
        }
    }
}

fn encode_set_options_req(overrides: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    put_u64(&mut out, opcode::SET_OPTIONS);
    for v in [0u64, 0, 0, 3, 4, 0, 0, 0, 0, 0, 8, 1] {
        put_u64(&mut out, v);
    }
    put_u64(&mut out, overrides.len() as u64);
    for (k, v) in overrides {
        put_str(&mut out, k);
        put_str(&mut out, v);
    }
    out
}

#[tokio::test]
async fn upstream_nix_daemon_conformance_ratchet() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_store = open_test_store(&tmp.path().join("cache-store")).await;
    let cached_pi = put_file_path(&cache_store, "cached-1.0", 0x10, b"from-substituter\n", vec![], None).await;
    let cache_cfg = crunch_store::nix_cache_server::NixCacheServerConfig::for_store(
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        &cache_store,
    );
    let cache = crunch_store::nix_cache_server::spawn_nix_cache_server(Arc::new(cache_store), cache_cfg)
        .await
        .unwrap();

    let src_store = open_test_store(&tmp.path().join("src-store")).await;
    let upload_nar_pi = put_file_path(&src_store, "uploaded-nar-1.0", 0x20, b"nar-upload", vec![], None).await;
    let upload_nar_bytes = render_nar(&src_store, &upload_nar_pi).await;
    let batch_a = put_file_path(&src_store, "batch-a-1.0", 0x21, b"batch-a", vec![], None).await;
    let batch_b =
        put_file_path(&src_store, "batch-b-1.0", 0x22, b"batch-b", vec![batch_a.store_path.clone()], None).await;
    let batch_a_nar = render_nar(&src_store, &batch_a).await;
    let batch_b_nar = render_nar(&src_store, &batch_b).await;

    let store = open_test_store(&tmp.path().join("daemon-store")).await;
    let dep_pi = put_file_path(&store, "dep-1.0", 0x30, b"dep-content", vec![], None).await;
    let drv_sp = make_store_path("pkg-1.0.drv", 0x31);
    let out_sp = make_store_path("pkg-1.0", 0x32);
    let drv = Derivation {
        outputs: BTreeMap::from([("out".to_string(), Output {
            path: Some(out_sp.clone()),
            ca_hash: None,
        })]),
        system: "x86_64-linux".to_string(),
        builder: "/bin/sh".to_string(),
        arguments: vec!["-c".to_string(), "echo pkg > $out".to_string()],
        environment: BTreeMap::from([("out".to_string(), full(&out_sp).into())]),
        ..Derivation::default()
    };
    let _drv_pi = put_file_path(&store, "pkg-1.0.drv", 0x31, &drv.to_aterm_bytes(), vec![], None).await;
    let pkg_pi =
        put_file_path(&store, "pkg-1.0", 0x32, b"pkg-content", vec![dep_pi.store_path.clone()], Some(drv_sp.clone()))
            .await;
    let pkg_nar = render_nar(&store, &pkg_pi).await;
    let missing_sp = make_store_path("missing-1.0", 0x3f);

    let verifying_key = VerifyingKey::new(
        "conformance-cache-1".to_string(),
        ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]).verifying_key(),
    );
    let daemon_cfg = NixDaemonServerConfig {
        socket_path: tmp.path().join("conformance.sock"),
        substituters: vec![cache.base_url()],
        trusted_public_keys: vec![verifying_key.to_string()],
        ..NixDaemonServerConfig::default()
    };
    let hook: Arc<dyn BuildDerivationHook> = Arc::new(StubHook);
    let handle = start_nix_daemon_server(store, daemon_cfg, Some(Arc::clone(&hook))).await.unwrap();
    let sock = handle.socket_path().to_path_buf();

    let mut outcomes: BTreeMap<&'static str, CaseOutcome> = BTreeMap::new();

    // ── 1. Protocol negotiation (1.23, 1.33, 1.35, 1.37) ─────────────────────
    {
        let c123 = WireClient::connect(&sock, V123).await.unwrap();
        outcomes.insert(
            "handshake_1_23",
            if c123.version == V123 && c123.daemon_version.is_none() && c123.trust.is_none() {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("bad 1.23 handshake: ver={:#x}", c123.version))
            },
        );

        let c133 = WireClient::connect(&sock, V133).await.unwrap();
        outcomes.insert(
            "handshake_1_33",
            if c133.version == V133 && c133.daemon_version.as_deref() == Some(DAEMON_VERSION) && c133.trust.is_none() {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed("bad 1.33 handshake".to_string())
            },
        );

        let c135 = WireClient::connect(&sock, V135).await.unwrap();
        outcomes.insert(
            "handshake_1_35",
            if c135.version == V135 && c135.daemon_version.as_deref() == Some(DAEMON_VERSION) && c135.trust == Some(1) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed("bad 1.35 handshake".to_string())
            },
        );

        let c137 = WireClient::connect(&sock, V137).await.unwrap();
        outcomes.insert(
            "handshake_1_37",
            if c137.version == V137 && c137.daemon_version.as_deref() == Some(DAEMON_VERSION) && c137.trust == Some(1) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed("bad 1.37 handshake".to_string())
            },
        );
    }

    // ── 2. Implemented opcodes on trusted 1.37 client ────────────────────────
    let mut client = WireClient::connect(&sock, V137).await.unwrap();

    // SetOptions (19)
    client.send(&encode_set_options_req(&[("timeout", "45"), ("max-silent-time", "15")])).await.unwrap();
    outcomes.insert("op_set_options", match client.drain_stderr().await {
        Ok(logs) if logs.is_empty() => CaseOutcome::Passed,
        Ok(logs) => CaseOutcome::Failed(format!("unexpected logs: {logs:?}")),
        Err(e) => CaseOutcome::Failed(e),
    });

    // IsValidPath (1)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::IS_VALID_PATH);
        put_str(&mut req, &full(&pkg_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let hit = read_u64(&mut client.r).await.unwrap();
        let mut req2 = Vec::new();
        put_u64(&mut req2, opcode::IS_VALID_PATH);
        put_str(&mut req2, &full(&missing_sp));
        client.send(&req2).await.unwrap();
        client.drain_stderr().await.unwrap();
        let miss = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_is_valid_path",
            if hit == 1 && miss == 0 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("hit={hit} miss={miss}"))
            },
        );
    }

    // QueryReferrers (6)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_REFERRERS);
        put_str(&mut req, &full(&dep_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let refs = read_strings(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_referrers",
            if refs == vec![full(&pkg_pi.store_path)] {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("unexpected referrers: {refs:?}"))
            },
        );
    }

    // BuildPaths (9)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_PATHS);
        put_strs(&mut req, &[format!("{}!out", full(&drv_sp)), full(&dep_pi.store_path)]);
        put_u64(&mut req, 0);
        client.send(&req).await.unwrap();
        let logs = client.drain_stderr().await.unwrap();
        let ok = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_build_paths",
            if ok == 1 && !logs.is_empty() {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("ok={ok} logs={logs:?}"))
            },
        );
    }

    // QuerySubstitutablePaths (32)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_SUBSTITUTABLE_PATHS);
        put_strs(&mut req, &[full(&cached_pi.store_path), full(&missing_sp)]);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let found = read_strings(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_substitutable_paths",
            if found == vec![full(&cached_pi.store_path)] {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("found={found:?}"))
            },
        );
    }

    // QuerySubstitutablePathInfos (30)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_SUBSTITUTABLE_PATH_INFOS);
        put_u64(&mut req, 1);
        put_str(&mut req, &full(&cached_pi.store_path));
        put_str(&mut req, "");
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let count = read_u64(&mut client.r).await.unwrap();
        let path = read_string(&mut client.r).await.unwrap();
        let _deriver = read_string(&mut client.r).await.unwrap();
        let _refs = read_strings(&mut client.r).await.unwrap();
        let _dl = read_u64(&mut client.r).await.unwrap();
        let nar_size = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_substitutable_path_infos",
            if count == 1 && path == full(&cached_pi.store_path) && nar_size == cached_pi.nar_size {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("count={count} path={path} nar_size={nar_size}"))
            },
        );
    }

    // QueryMissing (40)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_MISSING);
        put_strs(&mut req, &[full(&cached_pi.store_path), full(&missing_sp)]);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let _will_build = read_strings(&mut client.r).await.unwrap();
        let will_sub = read_strings(&mut client.r).await.unwrap();
        let unknown = read_strings(&mut client.r).await.unwrap();
        let _dl = read_u64(&mut client.r).await.unwrap();
        let nar_sz = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_missing",
            if will_sub == vec![full(&cached_pi.store_path)]
                && unknown == vec![full(&missing_sp)]
                && nar_sz == cached_pi.nar_size
            {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("sub={will_sub:?} unknown={unknown:?}"))
            },
        );
    }

    // EnsurePath (10)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ENSURE_PATH);
        put_str(&mut req, &full(&cached_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let ok = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_ensure_path",
            if ok == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("ok={ok}"))
            },
        );
    }

    // AddTempRoot (11)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TEMP_ROOT);
        put_str(&mut req, &full(&pkg_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let ok = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_add_temp_root",
            if ok == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("ok={ok}"))
            },
        );
    }

    // AddIndirectRoot (12)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_INDIRECT_ROOT);
        put_str(&mut req, &tmp.path().join("indirect-link").to_string_lossy());
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let ok = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_add_indirect_root",
            if ok == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("ok={ok}"))
            },
        );
    }

    // AddPermRoot (47)
    let perm_root_link = tmp.path().join("perm-root-link");
    let perm_root_str = perm_root_link.to_string_lossy().into_owned();
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&pkg_pi.store_path));
        put_str(&mut req, &perm_root_str);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let returned = read_string(&mut client.r).await.unwrap();
        let target = std::fs::read_link(&perm_root_link).ok();
        outcomes.insert(
            "op_add_perm_root",
            if returned == perm_root_str && target == Some(PathBuf::from(full(&pkg_pi.store_path))) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("returned={returned} target={target:?}"))
            },
        );
    }

    // FindRoots (14)
    {
        client.send_u64(opcode::FIND_ROOTS).await.unwrap();
        client.drain_stderr().await.unwrap();
        let count = read_u64(&mut client.r).await.unwrap();
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let link = read_string(&mut client.r).await.unwrap();
            let target = read_string(&mut client.r).await.unwrap();
            map.insert(link, target);
        }
        outcomes.insert(
            "op_find_roots",
            if map.get(&perm_root_str).map(String::as_str) == Some(full(&pkg_pi.store_path).as_str()) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("roots={map:?}"))
            },
        );
    }

    // QueryPathInfo (26)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_PATH_INFO);
        put_str(&mut req, &full(&pkg_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let valid = read_u64(&mut client.r).await.unwrap();
        let deriver = read_string(&mut client.r).await.unwrap();
        let nar_hash = read_string(&mut client.r).await.unwrap();
        let refs = read_strings(&mut client.r).await.unwrap();
        let _reg_time = read_u64(&mut client.r).await.unwrap();
        let nar_size = read_u64(&mut client.r).await.unwrap();
        let _ultimate = read_u64(&mut client.r).await.unwrap();
        let _sigs = read_strings(&mut client.r).await.unwrap();
        let _ca = read_string(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_path_info",
            if valid == 1
                && deriver == full(&drv_sp)
                && nar_hash == data_encoding::HEXLOWER.encode(&pkg_pi.nar_sha256)
                && refs == vec![full(&dep_pi.store_path)]
                && nar_size == pkg_pi.nar_size
            {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("valid={valid} deriver={deriver} nar_size={nar_size}"))
            },
        );
    }

    // QueryPathFromHashPart (29)
    {
        let hash_part = nixbase32::encode(pkg_pi.store_path.digest());
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_PATH_FROM_HASH_PART);
        put_str(&mut req, &hash_part);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let found = read_string(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_path_from_hash_part",
            if found == full(&pkg_pi.store_path) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("found={found}"))
            },
        );
    }

    // QueryValidPaths (31)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_VALID_PATHS);
        put_strs(&mut req, &[full(&pkg_pi.store_path), full(&missing_sp), full(&dep_pi.store_path)]);
        put_u64(&mut req, 0);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let valid = read_strings(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_valid_paths",
            if valid == vec![full(&pkg_pi.store_path), full(&dep_pi.store_path)] {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("valid={valid:?}"))
            },
        );
    }

    // QueryValidDerivers (33)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_VALID_DERIVERS);
        put_str(&mut req, &full(&pkg_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let derivers = read_strings(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_query_valid_derivers",
            if derivers == vec![full(&drv_sp)] {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("derivers={derivers:?}"))
            },
        );
    }

    // BuildDerivation (36)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_DERIVATION);
        put_str(&mut req, &full(&drv_sp));
        encode_basic_derivation(&mut req, &WireBasicDerivation {
            outputs: vec![WireBasicDerivationOutput {
                name: "out".to_string(),
                path: full(&out_sp),
                hash_algo: String::new(),
                hash: String::new(),
            }],
            input_srcs: vec![],
            platform: "x86_64-linux".to_string(),
            builder: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "echo ok > $out".to_string()],
            env: BTreeMap::from([("out".to_string(), full(&out_sp))]),
        })
        .unwrap();
        put_u64(&mut req, 0);
        client.send(&req).await.unwrap();
        let _logs = client.drain_stderr().await.unwrap();
        let status = read_u64(&mut client.r).await.unwrap();
        let _err = read_string(&mut client.r).await.unwrap();
        let _times = read_u64(&mut client.r).await.unwrap();
        let _nondet = read_u64(&mut client.r).await.unwrap();
        let _start = read_u64(&mut client.r).await.unwrap();
        let _stop = read_u64(&mut client.r).await.unwrap();
        let has_user = read_u64(&mut client.r).await.unwrap();
        if has_user != 0 {
            let _ = read_u64(&mut client.r).await.unwrap();
        }
        let has_sys = read_u64(&mut client.r).await.unwrap();
        if has_sys != 0 {
            let _ = read_u64(&mut client.r).await.unwrap();
        }
        let n_out = read_u64(&mut client.r).await.unwrap();
        for _ in 0..n_out {
            let _id = read_string(&mut client.r).await.unwrap();
            let _json = read_string(&mut client.r).await.unwrap();
        }
        outcomes.insert(
            "op_build_derivation",
            if status == 0 && n_out == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("status={status} n_out={n_out}"))
            },
        );
    }

    // NarFromPath (38)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::NAR_FROM_PATH);
        put_str(&mut req, &full(&pkg_pi.store_path));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let mut got = vec![0u8; usize::try_from(pkg_pi.nar_size).unwrap()];
        client.r.read_exact(&mut got).await.unwrap();
        outcomes.insert(
            "op_nar_from_path",
            if got == pkg_nar {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed("NAR byte mismatch".to_string())
            },
        );
    }

    // AddToStoreNar (39)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
        put_str(&mut req, &full(&upload_nar_pi.store_path));
        encode_unkeyed_valid_path_info(&mut req, &wire_info(&upload_nar_pi)).unwrap();
        put_u64(&mut req, 0);
        put_u64(&mut req, 0);
        put_framed(&mut req, &upload_nar_bytes, 31);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();

        let mut check = Vec::new();
        put_u64(&mut check, opcode::IS_VALID_PATH);
        put_str(&mut check, &full(&upload_nar_pi.store_path));
        client.send(&check).await.unwrap();
        client.drain_stderr().await.unwrap();
        let valid = read_u64(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_add_to_store_nar",
            if valid == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed("uploaded path not valid".to_string())
            },
        );
    }

    // QueryDerivationOutputMap (41)
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_DERIVATION_OUTPUT_MAP);
        put_str(&mut req, &full(&drv_sp));
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();
        let count = read_u64(&mut client.r).await.unwrap();
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let k = read_string(&mut client.r).await.unwrap();
            let v = read_string(&mut client.r).await.unwrap();
            map.insert(k, v);
        }
        outcomes.insert(
            "op_query_derivation_output_map",
            if map.get("out").map(String::as_str) == Some(full(&out_sp).as_str()) {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("map={map:?}"))
            },
        );
    }

    // AddMultipleToStore (44)
    {
        let mut payload = Vec::new();
        put_u64(&mut payload, 2);
        encode_valid_path_info(&mut payload, &WireValidPathInfo {
            path: full(&batch_a.store_path),
            info: wire_info(&batch_a),
        })
        .unwrap();
        payload.extend_from_slice(&batch_a_nar);
        encode_valid_path_info(&mut payload, &WireValidPathInfo {
            path: full(&batch_b.store_path),
            info: wire_info(&batch_b),
        })
        .unwrap();
        payload.extend_from_slice(&batch_b_nar);

        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_MULTIPLE_TO_STORE);
        put_u64(&mut req, 0);
        put_u64(&mut req, 0);
        put_framed(&mut req, &payload, 64);
        client.send(&req).await.unwrap();
        client.drain_stderr().await.unwrap();

        let mut check = Vec::new();
        put_u64(&mut check, opcode::QUERY_VALID_PATHS);
        put_strs(&mut check, &[full(&batch_a.store_path), full(&batch_b.store_path)]);
        put_u64(&mut check, 0);
        client.send(&check).await.unwrap();
        client.drain_stderr().await.unwrap();
        let valid = read_strings(&mut client.r).await.unwrap();
        outcomes.insert(
            "op_add_multiple_to_store",
            if valid == vec![full(&batch_a.store_path), full(&batch_b.store_path)] {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("valid={valid:?}"))
            },
        );
    }

    // BuildPathsWithResults (46)
    {
        let derived = format!("{}!out", full(&drv_sp));
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_PATHS_WITH_RESULTS);
        put_strs(&mut req, std::slice::from_ref(&derived));
        put_u64(&mut req, 0);
        client.send(&req).await.unwrap();
        let _logs = client.drain_stderr().await.unwrap();
        let count = read_u64(&mut client.r).await.unwrap();
        let key = read_string(&mut client.r).await.unwrap();
        let status = read_u64(&mut client.r).await.unwrap();
        let _err = read_string(&mut client.r).await.unwrap();
        let _times = read_u64(&mut client.r).await.unwrap();
        let _nondet = read_u64(&mut client.r).await.unwrap();
        let _start = read_u64(&mut client.r).await.unwrap();
        let _stop = read_u64(&mut client.r).await.unwrap();
        if read_u64(&mut client.r).await.unwrap() != 0 {
            let _ = read_u64(&mut client.r).await.unwrap();
        }
        if read_u64(&mut client.r).await.unwrap() != 0 {
            let _ = read_u64(&mut client.r).await.unwrap();
        }
        let n_out = read_u64(&mut client.r).await.unwrap();
        for _ in 0..n_out {
            let _id = read_string(&mut client.r).await.unwrap();
            let _json = read_string(&mut client.r).await.unwrap();
        }
        outcomes.insert(
            "op_build_paths_with_results",
            if count == 1 && key == derived && status == 0 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("count={count} key={key} status={status}"))
            },
        );
    }

    drop(client);

    // ── 3. ExpectedUnsupported upstream opcodes (ratcheted) ──────────────────
    for (id, op) in [
        ("op_has_substitutes", OP_HAS_SUBSTITUTES),
        ("op_query_path_hash", OP_QUERY_PATH_HASH),
        ("op_query_references", OP_QUERY_REFERENCES),
        ("op_add_to_store", OP_ADD_TO_STORE),
        ("op_add_text_to_store", OP_ADD_TEXT_TO_STORE),
        ("op_sync_with_gc", OP_SYNC_WITH_GC),
        ("op_query_derivation_outputs", OP_QUERY_DERIVATION_OUTPUTS),
    ] {
        outcomes.insert(id, WireClient::probe_unsupported_opcode(&sock, op).await);
    }

    // ── 4. Resilience checks (malformed frame length + unknown opcode) ───────
    {
        // Oversized wire string length (above 64 MiB) + oversized framed chunk (> 1 GiB)
        let mut bad1 = WireClient::connect(&sock, V137).await.unwrap();
        let mut bad_str = Vec::new();
        put_u64(&mut bad_str, opcode::IS_VALID_PATH);
        put_u64(&mut bad_str, u64::MAX);
        bad1.send(&bad_str).await.unwrap();
        let mut byte = [0u8; 1];
        let n1 = bad1.r.read(&mut byte).await.unwrap();

        let mut bad2 = WireClient::connect(&sock, V137).await.unwrap();
        let mut bad_frame = Vec::new();
        put_u64(&mut bad_frame, opcode::ADD_MULTIPLE_TO_STORE);
        put_u64(&mut bad_frame, 0);
        put_u64(&mut bad_frame, 0);
        put_u64(&mut bad_frame, 2 * 1024 * 1024 * 1024); // > 1 GiB
        bad2.send(&bad_frame).await.unwrap();
        let n2 = bad2.r.read(&mut byte).await.unwrap();

        let mut probe = WireClient::connect(&sock, V137).await.unwrap();
        let mut req = Vec::new();
        put_u64(&mut req, opcode::IS_VALID_PATH);
        put_str(&mut req, &full(&pkg_pi.store_path));
        probe.send(&req).await.unwrap();
        probe.drain_stderr().await.unwrap();
        let alive = read_u64(&mut probe.r).await.unwrap();
        outcomes.insert(
            "sec_malformed_frame_length_rejected_daemon_alive",
            if n1 == 0 && n2 == 0 && alive == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("n1={n1} n2={n2} alive={alive}"))
            },
        );
    }

    {
        let mut unk = WireClient::connect(&sock, V137).await.unwrap();
        unk.send_u64(0xdead).await.unwrap();
        let err = unk.drain_stderr().await.unwrap_err();
        let mut byte = [0u8; 1];
        let eof = unk.r.read(&mut byte).await.unwrap();
        let mut fresh = WireClient::connect(&sock, V137).await.unwrap();
        let mut req = Vec::new();
        put_u64(&mut req, opcode::IS_VALID_PATH);
        put_str(&mut req, &full(&pkg_pi.store_path));
        fresh.send(&req).await.unwrap();
        fresh.drain_stderr().await.unwrap();
        let alive = read_u64(&mut fresh.r).await.unwrap();
        outcomes.insert(
            "sec_unknown_opcode_keeps_daemon_alive",
            if err.contains("57005") && eof == 0 && alive == 1 {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(format!("err={err} eof={eof} alive={alive}"))
            },
        );
    }

    handle.shutdown().await.unwrap();
    cache.shutdown().await.unwrap();

    // ── 5. Security boundary checks on UNTRUSTED daemon instances ────────────
    let untrusted_store = Arc::new(open_test_store(&tmp.path().join("untrusted-store")).await);
    let reject_cfg = NixDaemonServerConfig {
        socket_path: tmp.path().join("untrusted-reject.sock"),
        trusted: true,
        ..NixDaemonServerConfig::default()
    };
    let reject_policy = NixDaemonSecurityPolicy {
        trusted_uids: Some(vec![]), // peer UID allowed to connect, but NOT trusted
        untrusted_option_policy: UntrustedOptionPolicy::Reject,
        ..NixDaemonSecurityPolicy::default()
    };
    let reject_handle = start_nix_daemon_server_with_policy(
        Arc::clone(&untrusted_store),
        reject_cfg,
        Some(Arc::clone(&hook)),
        reject_policy,
    )
    .await
    .unwrap();

    let mut uclient = WireClient::connect(reject_handle.socket_path(), V137).await.unwrap();
    assert_eq!(uclient.trust, Some(2));

    // Untrusted repair=true on AddToStoreNar
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
        put_str(&mut req, &full(&upload_nar_pi.store_path));
        encode_unkeyed_valid_path_info(&mut req, &wire_info(&upload_nar_pi)).unwrap();
        put_u64(&mut req, 1); // repair = true
        put_u64(&mut req, 0);
        put_framed(&mut req, &upload_nar_bytes, 64);
        uclient.send(&req).await.unwrap();
        let res = uclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_repair_add_nar_rejected", match res {
            Err(msg) if msg.contains("repair") => CaseOutcome::Passed,
            other => CaseOutcome::Failed(format!("expected repair error, got {other:?}")),
        });
    }

    // Untrusted repair=true on AddMultipleToStore
    {
        let mut payload = Vec::new();
        put_u64(&mut payload, 0);
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_MULTIPLE_TO_STORE);
        put_u64(&mut req, 1); // repair = true
        put_u64(&mut req, 0);
        put_framed(&mut req, &payload, 64);
        uclient.send(&req).await.unwrap();
        let res = uclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_repair_add_multiple_rejected", match res {
            Err(msg) if msg.contains("repair") => CaseOutcome::Passed,
            other => CaseOutcome::Failed(format!("expected repair error, got {other:?}")),
        });
    }

    // Untrusted bmRepair on BuildPaths
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::BUILD_PATHS);
        put_strs(&mut req, &[full(&dep_pi.store_path)]);
        put_u64(&mut req, 1); // bmRepair
        uclient.send(&req).await.unwrap();
        let res = uclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_repair_build_paths_rejected", match res {
            Err(msg) if msg.contains("repair") => CaseOutcome::Passed,
            other => CaseOutcome::Failed(format!("expected repair build error, got {other:?}")),
        });
    }

    // Untrusted restricted SetOptions overrides rejected (every core restricted setting)
    {
        let required_restricted = [
            "substituters",
            "extra-substituters",
            "trusted-public-keys",
            "extra-trusted-public-keys",
            "extra-sandbox-paths",
            "sandbox",
            "builders",
            "post-build-hook",
        ];
        let mut all_rejected = true;
        let mut failure = String::new();
        for key in required_restricted {
            assert!(is_restricted_setting(key), "{key} must be restricted");
            assert!(!is_untrusted_allowed_setting(key), "{key} must not be allowlisted");
            uclient.send(&encode_set_options_req(&[(key, "attacker-val")])).await.unwrap();
            match uclient.drain_stderr().await {
                Err(msg) if msg.contains(key) => {}
                other => {
                    all_rejected = false;
                    failure = format!("restricted setting '{key}' was not rejected: {other:?}");
                    break;
                }
            }
        }
        outcomes.insert(
            "sec_untrusted_set_options_restricted_rejected",
            if all_rejected {
                CaseOutcome::Passed
            } else {
                CaseOutcome::Failed(failure)
            },
        );
    }

    // Untrusted AddPermRoot rejected
    {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, &full(&pkg_pi.store_path));
        put_str(&mut req, &tmp.path().join("untrusted-perm").to_string_lossy());
        uclient.send(&req).await.unwrap();
        let res = uclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_add_perm_root_rejected", match res {
            Err(msg) if msg.contains("not privileged") => CaseOutcome::Passed,
            other => CaseOutcome::Failed(format!("expected privilege error, got {other:?}")),
        });
    }

    drop(uclient);
    reject_handle.shutdown().await.unwrap();

    // Untrusted SetOptions under WarnAndIgnore + default NixDaemonSecurityPolicy + ingest trust gate
    {
        let warn_cfg = NixDaemonServerConfig {
            socket_path: tmp.path().join("untrusted-warn.sock"),
            trusted: false,
            ..NixDaemonServerConfig::default()
        };
        let default_policy = NixDaemonSecurityPolicy {
            trusted_public_keys: vec![verifying_key.to_string()],
            ..NixDaemonSecurityPolicy::default()
        };
        assert_eq!(default_policy.untrusted_option_policy, UntrustedOptionPolicy::WarnAndIgnore);
        let warn_handle = start_nix_daemon_server_with_policy(
            Arc::clone(&untrusted_store),
            warn_cfg,
            Some(Arc::clone(&hook)),
            default_policy,
        )
        .await
        .unwrap();
        let mut wclient = WireClient::connect(warn_handle.socket_path(), V137).await.unwrap();
        assert_eq!(wclient.trust, Some(2));

        wclient
            .send(&encode_set_options_req(&[("substituters", "https://evil.example"), ("sandbox", "false")]))
            .await
            .unwrap();
        let res = wclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_set_options_warn_and_ignore", match res {
            Ok(warnings)
                if warnings.len() == 2
                    && warnings.iter().any(|w| w.contains("substituters"))
                    && warnings.iter().any(|w| w.contains("sandbox")) =>
            {
                CaseOutcome::Passed
            }
            other => CaseOutcome::Failed(format!("expected 2 STDERR_NEXT warnings, got {other:?}")),
        });

        // Real NixOS-style SetOptions payload succeeds under default policy, preserves timeout=42, drops
        // privileged keys.
        wclient
            .send(&encode_set_options_req(&[
                ("substituters", "https://cache.nixos.org"),
                ("trusted-public-keys", "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="),
                ("sandbox", "true"),
                ("system-features", "nixos-test benchmark big-parallel kvm"),
                ("require-sigs", "true"),
                ("trusted-users", "root"),
                ("timeout", "42"),
            ]))
            .await
            .unwrap();
        let nixos_res = wclient.drain_stderr().await;
        outcomes.insert("sec_untrusted_set_options_nixos_default_policy", match nixos_res {
            Ok(warnings)
                if warnings.len() == 6
                    && warnings.iter().all(|w| !w.contains("timeout"))
                    && warnings.iter().any(|w| w.contains("substituters"))
                    && warnings.iter().any(|w| w.contains("trusted-users")) =>
            {
                CaseOutcome::Passed
            }
            other => CaseOutcome::Failed(format!("unexpected NixOS SetOptions outcome: {other:?}")),
        });

        // Untrusted forged signature (`x:AAAA` and wrong-key Ed25519) rejected.
        {
            let mut forged_info = wire_info(&upload_nar_pi);
            forged_info.sigs = vec!["x:AAAA".to_string()];
            let mut req = Vec::new();
            put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req, &full(&upload_nar_pi.store_path));
            encode_unkeyed_valid_path_info(&mut req, &forged_info).unwrap();
            put_u64(&mut req, 0);
            put_u64(&mut req, 0);
            put_framed(&mut req, &upload_nar_bytes, 64);
            wclient.send(&req).await.unwrap();
            let res_forged = wclient.drain_stderr().await;

            let rogue_sk = ed25519_dalek::SigningKey::from_bytes(&[0x55u8; 32]);
            let rogue_signer = SigningKey::new("conformance-cache-1".to_string(), rogue_sk);
            let mut rogue_narinfo = upload_nar_pi.to_narinfo();
            rogue_narinfo.signatures.clear();
            rogue_narinfo.add_signature_with_store_dir(&rogue_signer, "/nix/store");
            let mut wrong_key_info = wire_info(&upload_nar_pi);
            wrong_key_info.sigs = rogue_narinfo.signatures.iter().map(ToString::to_string).collect();
            let mut req2 = Vec::new();
            put_u64(&mut req2, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req2, &full(&upload_nar_pi.store_path));
            encode_unkeyed_valid_path_info(&mut req2, &wrong_key_info).unwrap();
            put_u64(&mut req2, 0);
            put_u64(&mut req2, 0);
            put_framed(&mut req2, &upload_nar_bytes, 64);
            wclient.send(&req2).await.unwrap();
            let res_wrong_key = wclient.drain_stderr().await;

            outcomes.insert("sec_untrusted_forged_sig_rejected", match (res_forged, res_wrong_key) {
                (Err(e1), Err(e2)) if e1.contains("signature") && e2.contains("signature") => CaseOutcome::Passed,
                other => CaseOutcome::Failed(format!("expected forged sig rejections, got {other:?}")),
            });
        }

        // Untrusted valid Ed25519 signature matching trusted_public_keys accepted.
        {
            let mut req = Vec::new();
            put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req, &full(&upload_nar_pi.store_path));
            encode_unkeyed_valid_path_info(&mut req, &wire_info(&upload_nar_pi)).unwrap();
            put_u64(&mut req, 0);
            put_u64(&mut req, 0);
            put_framed(&mut req, &upload_nar_bytes, 64);
            wclient.send(&req).await.unwrap();
            let add_res = wclient.drain_stderr().await;
            let mut check = Vec::new();
            put_u64(&mut check, opcode::IS_VALID_PATH);
            put_str(&mut check, &full(&upload_nar_pi.store_path));
            wclient.send(&check).await.unwrap();
            wclient.drain_stderr().await.unwrap();
            let valid = read_u64(&mut wclient.r).await.unwrap();
            outcomes.insert("sec_untrusted_valid_ed25519_sig_accepted", match add_res {
                Ok(_) if valid == 1 => CaseOutcome::Passed,
                other => CaseOutcome::Failed(format!("add_res={other:?} valid={valid}")),
            });
        }

        // Untrusted fixed: CA path-squatting & unverified ca=text:... rejected.
        let ca_nar_sha256: [u8; 32] = Sha256::digest(&batch_a_nar).into();
        let recursive_ca = CAHash::Nar(NixHash::Sha256(ca_nar_sha256));
        let ca_wire_info = WireUnkeyedValidPathInfo {
            deriver: String::new(),
            nar_hash_hex: data_encoding::HEXLOWER.encode(&ca_nar_sha256),
            references: Vec::new(),
            registration_time: 0,
            nar_size: batch_a_nar.len() as u64,
            ultimate: false,
            sigs: Vec::new(),
            ca: recursive_ca.to_nix_nixbase32_string(),
        };
        {
            let squatted_sp = make_store_path("conformance-ca-1.0", 0xfe);
            let mut req = Vec::new();
            put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req, &full(&squatted_sp));
            encode_unkeyed_valid_path_info(&mut req, &ca_wire_info).unwrap();
            put_u64(&mut req, 0);
            put_u64(&mut req, 0);
            put_framed(&mut req, &batch_a_nar, 64);
            wclient.send(&req).await.unwrap();
            let squat_res = wclient.drain_stderr().await;

            let fake_text_info = WireUnkeyedValidPathInfo {
                ca: CAHash::Text([0x22u8; 32]).to_nix_nixbase32_string(),
                ..ca_wire_info.clone()
            };
            let mut req2 = Vec::new();
            put_u64(&mut req2, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req2, &full(&squatted_sp));
            encode_unkeyed_valid_path_info(&mut req2, &fake_text_info).unwrap();
            put_u64(&mut req2, 0);
            put_u64(&mut req2, 0);
            put_framed(&mut req2, &batch_a_nar, 64);
            wclient.send(&req2).await.unwrap();
            let text_res = wclient.drain_stderr().await;

            outcomes.insert("sec_untrusted_ca_path_squatting_rejected", match (squat_res, text_res) {
                (Err(e1), Err(e2)) if e1.contains("store path mismatch") && e2.contains("mismatch") => {
                    CaseOutcome::Passed
                }
                other => CaseOutcome::Failed(format!("expected CA rejections, got {other:?}")),
            });
        }

        // Untrusted valid fixed: CA with matching hash + computed CA store path accepted.
        {
            let valid_ca_sp: StorePath<String> = build_ca_path_with_store_dir(
                "conformance-ca-1.0",
                &recursive_ca,
                Vec::<String>::new(),
                false,
                "/nix/store",
            )
            .unwrap();
            let mut req = Vec::new();
            put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
            put_str(&mut req, &full(&valid_ca_sp));
            encode_unkeyed_valid_path_info(&mut req, &ca_wire_info).unwrap();
            put_u64(&mut req, 0);
            put_u64(&mut req, 0);
            put_framed(&mut req, &batch_a_nar, 64);
            wclient.send(&req).await.unwrap();
            let add_res = wclient.drain_stderr().await;
            let mut check = Vec::new();
            put_u64(&mut check, opcode::IS_VALID_PATH);
            put_str(&mut check, &full(&valid_ca_sp));
            wclient.send(&check).await.unwrap();
            wclient.drain_stderr().await.unwrap();
            let valid = read_u64(&mut wclient.r).await.unwrap();
            outcomes.insert("sec_untrusted_valid_fixed_ca_accepted", match add_res {
                Ok(_) if valid == 1 => CaseOutcome::Passed,
                other => CaseOutcome::Failed(format!("add_res={other:?} valid={valid}")),
            });
        }

        drop(wclient);
        warn_handle.shutdown().await.unwrap();
    }

    // ── 6. Enforce declarative conformance ratchet ───────────────────────────
    let summary = evaluate_ratchet(EXPECTATIONS, &outcomes).unwrap_or_else(|errs| {
        panic!("nix-daemon conformance ratchet failed ({} violation(s)):\n{}", errs.len(), errs.join("\n"));
    });
    assert_eq!(summary.total, 46);
    assert_eq!(summary.passed, 39);
    assert_eq!(summary.expected_unsupported, 7);
}

#[test]
fn ratchet_rejects_unexpected_pass_and_regression() {
    let mini = [
        ConformanceExpectation {
            id: "must_pass",
            category: "opcode",
            status: ExpectationStatus::Pass,
            justification: "Implemented opcode must remain passing.",
        },
        ConformanceExpectation {
            id: "expected_unsupported",
            category: "opcode",
            status: ExpectationStatus::ExpectedUnsupported,
            justification: "Deferred opcode tracked by ratchet.",
        },
    ];

    // Baseline clean
    let clean = BTreeMap::from([
        ("must_pass", CaseOutcome::Passed),
        ("expected_unsupported", CaseOutcome::Unsupported("unsupported".to_string())),
    ]);
    let summary = evaluate_ratchet(&mini, &clean).unwrap();
    assert_eq!(summary, RatchetSummary {
        total: 2,
        passed: 1,
        expected_unsupported: 1,
    });

    // Regression on Pass case must fail
    let regressed = BTreeMap::from([
        ("must_pass", CaseOutcome::Failed("broken".to_string())),
        ("expected_unsupported", CaseOutcome::Unsupported("unsupported".to_string())),
    ]);
    let errs = evaluate_ratchet(&mini, &regressed).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("REGRESSION [must_pass]")), "{errs:?}");

    // Unexpected pass on ExpectedUnsupported must fail (forcing promotion)
    let promoted = BTreeMap::from([
        ("must_pass", CaseOutcome::Passed),
        ("expected_unsupported", CaseOutcome::Passed),
    ]);
    let errs = evaluate_ratchet(&mini, &promoted).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("RATCHET PROMOTION REQUIRED [expected_unsupported]")), "{errs:?}");
}
