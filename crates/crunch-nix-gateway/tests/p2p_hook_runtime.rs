#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crunch_nix_gateway::p2p_hook::{
    EXIT_ADMISSION_DENIED, HookDelegationReceipt, LinkCodeRecord, RpcRequest, StatusPayload,
    attestation_signing_payload, drv_path_hash, encode_hex, send_rpc, write_settings_wire,
};
use crunch_nix_gateway_core::build_hook::{
    SETTING_BUILDERS, SETTING_BUILDERS_USE_SUBSTITUTES, decode_wire_string, encode_wire_string,
};
use ed25519_dalek::{Signer, SigningKey};
use tempfile::TempDir;

const HOOK_BIN: &str = env!("CARGO_BIN_EXE_mantle-p2p-hook");

struct DaemonGuard {
    socket_path: PathBuf,
    child: Child,
}

impl DaemonGuard {
    fn spawn(socket_path: PathBuf, extra_args: &[&str]) -> Self {
        let mut cmd = Command::new(HOOK_BIN);
        cmd.arg(format!("--socket={}", socket_path.display()))
            .arg("daemon")
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().expect("spawn mantle-p2p-hook daemon");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if send_rpc(&socket_path, &RpcRequest::Status).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for daemon socket {}",
                socket_path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }

        Self { socket_path, child }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = send_rpc(&self.socket_path, &RpcRequest::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

fn run_cli_cmd(socket_path: &Path, args: &[&str]) -> Output {
    Command::new(HOOK_BIN)
        .arg(format!("--socket={}", socket_path.display()))
        .args(args)
        .output()
        .expect("run mantle-p2p-hook subcommand")
}

fn run_hook_with_wire_stdin(socket_path: &Path, hook_args: &[&str], wire_stdin: &[u8]) -> Output {
    let mut child = Command::new(HOOK_BIN)
        .arg(format!("--socket={}", socket_path.display()))
        .arg("hook")
        .args(hook_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mantle-p2p-hook hook");

    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(wire_stdin)
        .expect("write wire stdin");

    child.wait_with_output().expect("wait for hook process")
}

fn build_nix_hook_stream(settings: &[(String, String)], questions: &[&str]) -> Vec<u8> {
    let mut buf = Vec::new();
    write_settings_wire(&mut buf, settings).expect("encode settings wire");
    for q in questions {
        buf.extend_from_slice(&encode_wire_string(q).expect("encode try wire string"));
    }
    buf
}

fn sign_attestation(seed: [u8; 32], drv_path: &str, output_digest: [u8; 32]) -> (String, String) {
    let signing_key = SigningKey::from_bytes(&seed);
    let pubkey_hex = encode_hex(signing_key.verifying_key().as_bytes());
    let drv_hash = drv_path_hash(drv_path);
    let payload = attestation_signing_payload(&drv_hash, &output_digest);
    let sig = signing_key.sign(&payload);
    (pubkey_hex, encode_hex(&sig.to_bytes()))
}

#[test]
fn p2p_hook_prefer_here_declines_local_free_and_pool_offloads_with_quorum_admission() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("p2p-pool.sock");
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--relay=https://relay.onix.internal",
            "--lend",
            "--cpus=4",
            "--memory=8G",
            "--jobs=2",
        ],
    );

    let drv = "/nix/store/aaaa1111aaaa1111aaaa1111aaaa1111-demo.drv";
    let digest = [0x42u8; 32];
    let digest_hex = encode_hex(&digest);
    let (pk_aspen, sig_aspen) = sign_attestation([0x11u8; 32], drv, digest);
    let (pk_bob, sig_bob) = sign_attestation([0x22u8; 32], drv, digest);

    // Register two distinct-owner peers with real Ed25519 public keys.
    let reg_aspen = run_cli_cmd(
        &sock,
        &[
            "register-peer",
            "--worker-id=aspen3",
            "--owner=britton",
            "--system=x86_64-linux",
            "--feature=kvm",
            "--speed-milli=2400",
            "--physical-cores=16",
            "--free-slots=2",
            "--builder-uri=iroh://aspen3 x86_64-linux",
            &format!("--pubkey-hex={pk_aspen}"),
        ],
    );
    assert!(reg_aspen.status.success(), "{:?}", reg_aspen);

    let reg_bob = run_cli_cmd(
        &sock,
        &[
            "register-peer",
            "--worker-id=peer-bob",
            "--owner=bob",
            "--system=x86_64-linux",
            "--feature=kvm",
            "--speed-milli=1800",
            "--physical-cores=8",
            "--free-slots=2",
            "--builder-uri=iroh://peer-bob x86_64-linux",
            &format!("--pubkey-hex={pk_bob}"),
        ],
    );
    assert!(reg_bob.status.success(), "{:?}", reg_bob);

    // Record cryptographically signed matching attestations from both distinct owners.
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv}"),
                "--builder=aspen3",
                &format!("--output-digest={digest_hex}"),
                &format!("--signature-hex={sig_aspen}"),
            ],
        )
        .status
        .success()
    );
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv}"),
                "--builder=peer-bob",
                &format!("--output-digest={digest_hex}"),
                &format!("--signature-hex={sig_bob}"),
            ],
        )
        .status
        .success()
    );

    // 1) HookPrefer::Here with free_slots_here = 1 MUST decline so Nix builds locally.
    let wire_local_free = build_nix_hook_stream(&[], &[&format!("try 1 x86_64-linux {drv} kvm")]);
    let out_here = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=here",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire_local_free,
    );
    assert!(out_here.status.success(), "{:?}", out_here);
    assert_eq!(String::from_utf8_lossy(&out_here.stderr), "# decline\n");

    // 2) HookPrefer::Pool with free_slots_here = 1 MUST offload and admit via 2-of-2 quorum.
    let out_pool = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire_local_free,
    );
    assert!(out_pool.status.success(), "{:?}", out_pool);
    assert_eq!(String::from_utf8_lossy(&out_pool.stderr), "# accept\n");

    let receipt: HookDelegationReceipt =
        serde_json::from_slice(&out_pool.stdout).expect("parse delegation receipt");
    assert_eq!(receipt.verdict, "admitted");
    assert_eq!(receipt.output_digest_hex.as_deref(), Some(digest_hex.as_str()));
    assert_eq!(
        receipt.assigned_workers,
        vec!["aspen3".to_string(), "peer-bob".to_string()]
    );
    assert_eq!(
        receipt.attesting_builders,
        vec!["aspen3".to_string(), "peer-bob".to_string()]
    );

    // 3) HookPrefer::Here with free_slots_here = 0 (local saturated) spills over to pool.
    let wire_saturated = build_nix_hook_stream(&[], &[&format!("try 0 x86_64-linux {drv} kvm")]);
    let out_spill = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=here",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire_saturated,
    );
    assert!(out_spill.status.success(), "{:?}", out_spill);
    assert_eq!(String::from_utf8_lossy(&out_spill.stderr), "# accept\n");

    // 4) Compatible distinct-owner workers with free_slots=0 yield `# postpone`.
    for (id, owner) in [("arm-a", "alice"), ("arm-b", "carol")] {
        assert!(
            run_cli_cmd(
                &sock,
                &[
                    "register-peer",
                    &format!("--worker-id={id}"),
                    &format!("--owner={owner}"),
                    "--system=aarch64-linux",
                    "--free-slots=0",
                ],
            )
            .status
            .success()
        );
    }
    let wire_busy = build_nix_hook_stream(
        &[],
        &["try 0 aarch64-linux /nix/store/dddd4444-arm.drv -"],
    );
    let out_busy = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire_busy,
    );
    assert!(out_busy.status.success(), "{:?}", out_busy);
    assert_eq!(String::from_utf8_lossy(&out_busy.stderr), "# postpone\n");
}

#[test]
fn p2p_hook_equivocation_quarantines_peers_fail_closed_across_requests() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("equivocation.sock");
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
        ],
    );

    let drv1 = "/nix/store/bbbb2222bbbb2222bbbb2222bbbb2222-conflict.drv";
    let digest_honest = [0xAAu8; 32];
    let digest_rogue = [0xBBu8; 32];
    let (pk_a, sig_a) = sign_attestation([0x31u8; 32], drv1, digest_honest);
    let (pk_b, sig_b) = sign_attestation([0x32u8; 32], drv1, digest_rogue);

    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=peer-honest",
                "--owner=alice",
                "--system=x86_64-linux",
                "--free-slots=2",
                &format!("--pubkey-hex={pk_a}"),
            ],
        )
        .status
        .success()
    );
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=peer-rogue",
                "--owner=eve",
                "--system=x86_64-linux",
                "--free-slots=2",
                &format!("--pubkey-hex={pk_b}"),
            ],
        )
        .status
        .success()
    );

    // Divergent digests for the same derivation MUST trigger equivocation quarantine.
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv1}"),
                "--builder=peer-honest",
                &format!("--output-digest={}", encode_hex(&digest_honest)),
                &format!("--signature-hex={sig_a}"),
            ],
        )
        .status
        .success()
    );
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv1}"),
                "--builder=peer-rogue",
                &format!("--output-digest={}", encode_hex(&digest_rogue)),
                &format!("--signature-hex={sig_b}"),
            ],
        )
        .status
        .success()
    );

    let wire1 = build_nix_hook_stream(&[], &[&format!("try 0 x86_64-linux {drv1}")]);
    let out1 = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire1,
    );
    assert_eq!(out1.status.code(), Some(EXIT_ADMISSION_DENIED));
    assert_eq!(String::from_utf8_lossy(&out1.stderr), "# decline\n");

    let receipt: HookDelegationReceipt =
        serde_json::from_slice(&out1.stdout).expect("parse equivocation receipt");
    assert_eq!(receipt.verdict, "equivocation_quarantined");
    assert_eq!(
        receipt.conflicting_builders,
        vec!["peer-honest".to_string(), "peer-rogue".to_string()]
    );

    // Verify daemon status reflects persistent quarantine of both conflicting peers.
    let status_out = run_cli_cmd(&sock, &["status", "--json"]);
    assert!(status_out.status.success());
    let status: StatusPayload =
        serde_json::from_slice(&status_out.stdout).expect("parse status json");
    assert_eq!(
        status.quarantined,
        vec!["peer-honest".to_string(), "peer-rogue".to_string()]
    );

    // Add one clean peer; with the previous two quarantined, only 1 non-quarantined owner remains,
    // so a 2-of-2 quorum build MUST decline (`Nobody`) and never select quarantined peers.
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=peer-clean",
                "--owner=carol",
                "--system=x86_64-linux",
                "--free-slots=4",
            ],
        )
        .status
        .success()
    );
    let drv2 = "/nix/store/cccc3333cccc3333cccc3333cccc3333-next.drv";
    let wire2 = build_nix_hook_stream(&[], &[&format!("try 0 x86_64-linux {drv2}")]);
    let out2 = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
        ],
        &wire2,
    );
    assert!(out2.status.success(), "{:?}", out2);
    assert_eq!(String::from_utf8_lossy(&out2.stderr), "# decline\n");
    assert!(
        out2.stdout.is_empty(),
        "must not emit delegation receipt when no quorum exists"
    );
}

#[test]
fn p2p_hook_rewrites_builders_use_substitutes_true_in_nix_wire_settings() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("rewrite.sock");
    let wire_out_path = tmp.path().join("rewritten-settings.wire");
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
        ],
    );

    let drv = "/nix/store/eeee5555eeee5555eeee5555eeee5555-subst.drv";
    let digest_hex = encode_hex(&[0x77u8; 32]);

    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=worker-fast",
                "--owner=owner-a",
                "--system=x86_64-linux",
                "--speed-milli=3000",
                "--free-slots=2",
                "--builder-uri=iroh://worker-fast x86_64-linux",
            ],
        )
        .status
        .success()
    );
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=worker-second",
                "--owner=owner-b",
                "--system=x86_64-linux",
                "--speed-milli=1500",
                "--free-slots=2",
                "--builder-uri=iroh://worker-second x86_64-linux",
            ],
        )
        .status
        .success()
    );
    for builder in ["worker-fast", "worker-second"] {
        assert!(
            run_cli_cmd(
                &sock,
                &[
                    "record-result",
                    &format!("--drv={drv}"),
                    &format!("--builder={builder}"),
                    &format!("--output-digest={digest_hex}"),
                    "--verified",
                ],
            )
            .status
            .success()
        );
    }

    let original_settings = vec![
        (
            SETTING_BUILDERS.to_string(),
            "ssh-ng://legacy-static x86_64-linux".to_string(),
        ),
        (
            SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
            "false".to_string(),
        ),
        ("max-jobs".to_string(), "6".to_string()),
    ];
    let wire_stdin = build_nix_hook_stream(
        &original_settings,
        &[&format!("try 1 x86_64-linux {drv}")],
    );

    let out = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
            &format!("--rewritten-settings-wire-out={}", wire_out_path.display()),
        ],
        &wire_stdin,
    );
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "# accept\n");

    let expected_settings = vec![
        (
            SETTING_BUILDERS.to_string(),
            "iroh://worker-fast x86_64-linux".to_string(),
        ),
        (
            SETTING_BUILDERS_USE_SUBSTITUTES.to_string(),
            "true".to_string(),
        ),
        ("max-jobs".to_string(), "6".to_string()),
    ];

    let receipt: HookDelegationReceipt =
        serde_json::from_slice(&out.stdout).expect("parse delegation receipt");
    assert_eq!(receipt.rewritten_settings, expected_settings);

    // Also decode the binary 8-byte-padded Nix wire settings file written by the hook.
    let raw_wire = fs::read(&wire_out_path).expect("read rewritten wire file");
    let mut cursor = raw_wire.as_slice();
    let mut decoded_pairs = Vec::new();
    loop {
        let tag = u64::from_le_bytes(cursor[..8].try_into().expect("u64 tag"));
        cursor = &cursor[8..];
        if tag == 0 {
            break;
        }
        assert_eq!(tag, 1);
        let (k, used_k) = decode_wire_string(cursor).expect("decode setting key");
        cursor = &cursor[used_k..];
        let (v, used_v) = decode_wire_string(cursor).expect("decode setting value");
        cursor = &cursor[used_v..];
        decoded_pairs.push((k, v));
    }
    assert!(cursor.is_empty());
    assert_eq!(decoded_pairs, expected_settings);
}

#[test]
fn p2p_hook_status_json_and_link_code_create_redeem_revoke_roundtrip() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("status-link.sock");
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--relay=https://relay.example.invalid",
            "--lend",
            "--cpus=8",
            "--memory=16G",
            "--jobs=4",
        ],
    );

    // 1) Initial status --json
    let st1 = run_cli_cmd(&sock, &["status", "--json"]);
    assert!(st1.status.success(), "{:?}", st1);
    let parsed1: StatusPayload = serde_json::from_slice(&st1.stdout).expect("parse status 1");
    assert_eq!(parsed1.group, "wheel");
    assert_eq!(parsed1.quorum_min_builders, 2);
    assert_eq!(
        parsed1.relay.as_deref(),
        Some("https://relay.example.invalid")
    );
    let lend = parsed1.lend.expect("lend config present");
    assert_eq!(lend.cpus, 8);
    assert_eq!(lend.memory, "16G");
    assert_eq!(lend.jobs, 4);
    assert_eq!(parsed1.active_link_codes, 0);

    // 2) Create single-use 10m link code
    let created_out = run_cli_cmd(&sock, &["link", "create", "--json"]);
    assert!(created_out.status.success(), "{:?}", created_out);
    let code1: LinkCodeRecord =
        serde_json::from_slice(&created_out.stdout).expect("parse created link code");
    assert!(code1.code.starts_with("mantle-link-"));
    assert!(code1.expires_at_unix >= code1.created_at_unix);
    assert!(code1.expires_at_unix - code1.created_at_unix <= 600);
    assert!(code1.redeemed_by.is_none());
    assert!(!code1.revoked);

    // 3) Redeem once succeeds; second redeem fails closed (single-use)
    let redeem_ok = run_cli_cmd(
        &sock,
        &["link", "redeem", &code1.code, "--peer=laptop-1", "--json"],
    );
    assert!(redeem_ok.status.success(), "{:?}", redeem_ok);
    let redeemed: LinkCodeRecord =
        serde_json::from_slice(&redeem_ok.stdout).expect("parse redeemed record");
    assert_eq!(redeemed.redeemed_by.as_deref(), Some("laptop-1"));

    let redeem_replay = run_cli_cmd(&sock, &["link", "redeem", &code1.code, "--peer=laptop-2"]);
    assert!(
        !redeem_replay.status.success(),
        "single-use link code MUST reject replay"
    );

    // 4) Create second code, revoke it, verify redeem fails closed
    let created2_out = run_cli_cmd(&sock, &["link", "create", "--json"]);
    assert!(created2_out.status.success());
    let code2: LinkCodeRecord =
        serde_json::from_slice(&created2_out.stdout).expect("parse second link code");
    assert_ne!(code1.code, code2.code);

    let revoke_out = run_cli_cmd(&sock, &["link", "revoke", &code2.code, "--json"]);
    assert!(revoke_out.status.success(), "{:?}", revoke_out);
    let revoked: LinkCodeRecord =
        serde_json::from_slice(&revoke_out.stdout).expect("parse revoked record");
    assert!(revoked.revoked);

    let redeem_revoked = run_cli_cmd(&sock, &["link", "redeem", &code2.code, "--peer=laptop-3"]);
    assert!(
        !redeem_revoked.status.success(),
        "revoked link code MUST reject redemption"
    );

    // 5) Final status --json confirms 0 active link codes, 2 total
    let st2 = run_cli_cmd(&sock, &["status", "--json"]);
    assert!(st2.status.success());
    let parsed2: StatusPayload = serde_json::from_slice(&st2.stdout).expect("parse status 2");
    assert_eq!(parsed2.active_link_codes, 0);
    assert_eq!(parsed2.total_link_codes, 2);
}

#[test]
fn p2p_hook_trusted_fleet_and_fail_closed_cli_boundaries() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("trusted-fleet.sock");

    // Startup fail-closed checks mirroring `modules/p2p-builder-pool/default.nix` assertions.
    let bad_quorum = Command::new(HOOK_BIN)
        .args([
            &format!("--socket={}", sock.display()),
            "daemon",
            "--admission-mode=quorum",
            "--quorum-min-builders=1",
        ])
        .output()
        .expect("run bad quorum");
    assert!(!bad_quorum.status.success());

    let bad_fleet = Command::new(HOOK_BIN)
        .args([
            &format!("--socket={}", sock.display()),
            "daemon",
            "--admission-mode=trusted-fleet",
        ])
        .output()
        .expect("run bad trusted-fleet");
    assert!(!bad_fleet.status.success());

    let bad_lend = Command::new(HOOK_BIN)
        .args([
            &format!("--socket={}", sock.display()),
            "daemon",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--lend",
            "--cpus=4",
            "--jobs=8",
        ])
        .output()
        .expect("run bad lend");
    assert!(!bad_lend.status.success());

    // Valid trusted-fleet daemon with explicit key allowlist.
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=trusted-fleet",
            "--quorum-min-builders=2",
            "--trusted-builder-key=aspen3",
        ],
    );

    let drv = "/nix/store/ffff6666ffff6666ffff6666ffff6666-fleet.drv";
    let digest = [0x99u8; 32];
    let digest_hex = encode_hex(&digest);
    let (pk_aspen, _sig_aspen) = sign_attestation([0x55u8; 32], drv, digest);

    assert!(
        run_cli_cmd(
            &sock,
            &[
                "register-peer",
                "--worker-id=aspen3",
                "--owner=britton",
                "--system=x86_64-linux",
                "--free-slots=2",
                &format!("--pubkey-hex={pk_aspen}"),
            ],
        )
        .status
        .success()
    );

    // Bad signature MUST fail closed with denied_unverified_signature.
    let bad_sig = encode_hex(&[0x00u8; 64]);
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv}"),
                "--builder=aspen3",
                &format!("--output-digest={digest_hex}"),
                &format!("--signature-hex={bad_sig}"),
            ],
        )
        .status
        .success()
    );

    let wire = build_nix_hook_stream(&[], &[&format!("try 0 x86_64-linux {drv}")]);
    let out_bad_sig = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=trusted-fleet",
            "--quorum-min-builders=2",
            "--trusted-builder-key=aspen3",
            "--local-system=x86_64-linux",
        ],
        &wire,
    );
    assert_eq!(out_bad_sig.status.code(), Some(EXIT_ADMISSION_DENIED));
    let receipt_bad: HookDelegationReceipt =
        serde_json::from_slice(&out_bad_sig.stdout).expect("parse bad sig receipt");
    assert_eq!(receipt_bad.verdict, "denied_unverified_signature");

    // Valid Ed25519 signature from allowlisted `aspen3` on a clean drv is admitted.
    let drv_ok = "/nix/store/99997777999977779999777799997777-fleet-ok.drv";
    let (_, sig_ok) = sign_attestation([0x55u8; 32], drv_ok, digest);
    assert!(
        run_cli_cmd(
            &sock,
            &[
                "record-result",
                &format!("--drv={drv_ok}"),
                "--builder=aspen3",
                &format!("--output-digest={digest_hex}"),
                &format!("--signature-hex={sig_ok}"),
            ],
        )
        .status
        .success()
    );

    let wire_ok = build_nix_hook_stream(&[], &[&format!("try 0 x86_64-linux {drv_ok}")]);
    let out_ok = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=pool",
            "--admission-mode=trusted-fleet",
            "--quorum-min-builders=2",
            "--trusted-builder-key=aspen3",
            "--local-system=x86_64-linux",
        ],
        &wire_ok,
    );
    assert!(out_ok.status.success(), "{:?}", out_ok);
    assert_eq!(String::from_utf8_lossy(&out_ok.stderr), "# accept\n");
    let receipt_ok: HookDelegationReceipt =
        serde_json::from_slice(&out_ok.stdout).expect("parse ok receipt");
    assert_eq!(receipt_ok.verdict, "admitted");
    assert_eq!(receipt_ok.attesting_builders, vec!["aspen3".to_string()]);
}

#[test]
fn p2p_hook_decodes_nix_2x_binary_try_wire_protocol() {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("nix2x-wire.sock");
    let _daemon = DaemonGuard::spawn(
        sock.clone(),
        &[
            "--group=wheel",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
        ],
    );

    // Exact Nix 2.34.8 HookInstance binary wire format:
    //   settings preamble: u64(1) key val ... u64(0)
    //   try question:      wire_string("try") + u64(am_willing) + wire_string(system)
    //                      + wire_string(drv_path) + u64(feature_count) + wire_string(feat)...
    let mut wire = Vec::new();
    wire.extend_from_slice(&1u64.to_le_bytes());
    wire.extend_from_slice(&encode_wire_string("builders-use-substitutes").expect("encode key"));
    wire.extend_from_slice(&encode_wire_string("false").expect("encode val"));
    wire.extend_from_slice(&0u64.to_le_bytes());

    wire.extend_from_slice(&encode_wire_string("try").expect("encode try verb"));
    wire.extend_from_slice(&1u64.to_le_bytes()); // amWilling = 1 (local slot free)
    wire.extend_from_slice(&encode_wire_string("x86_64-linux").expect("encode system"));
    wire.extend_from_slice(
        &encode_wire_string("/nix/store/2xdgrcmi2ncn4wna2zvfzls53jdyzrzs-hook-wire-probe.drv")
            .expect("encode drv"),
    );
    wire.extend_from_slice(&1u64.to_le_bytes()); // 1 required feature
    wire.extend_from_slice(&encode_wire_string("kvm").expect("encode feature"));

    let out = run_hook_with_wire_stdin(
        &sock,
        &[
            "--prefer=here",
            "--admission-mode=quorum",
            "--quorum-min-builders=2",
            "--local-system=x86_64-linux",
            "3", // trailing verbosity arg appended by nix-daemon
        ],
        &wire,
    );
    assert!(
        out.status.success(),
        "Nix 2.x binary try wire must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "# decline\n");
}
