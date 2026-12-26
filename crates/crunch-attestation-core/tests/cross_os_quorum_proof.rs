#![forbid(unsafe_code)]

//! Adversarial proof suite for Cross-OS Determinism Leap D5:
//! Cryptographic Multi-OS Reproducibility Quorum & Divergence Forensics Gate
//! (`VerifiedCrossOsQuorum`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Instant;

use crunch_attestation_core::cross_os_quorum::CROSS_OS_QUORUM_SCHEMA_V1;
use crunch_attestation_core::cross_os_quorum::CrossOsBuildAttestation;
use crunch_attestation_core::cross_os_quorum::CrossOsDigestBytes;
use crunch_attestation_core::cross_os_quorum::CrossOsKeyBytes;
use crunch_attestation_core::cross_os_quorum::CrossOsQuorumError;
use crunch_attestation_core::cross_os_quorum::CrossOsQuorumPolicy;
use crunch_attestation_core::cross_os_quorum::HostArch;
use crunch_attestation_core::cross_os_quorum::HostOsFamily;
use crunch_attestation_core::cross_os_quorum::TrustedBuilderEntry;
use crunch_attestation_core::cross_os_quorum::TrustedBuilderKeyring;
use crunch_attestation_core::cross_os_quorum::canonical_attestation_transcript;
use crunch_attestation_core::cross_os_quorum::create_signed_attestation;
use crunch_attestation_core::cross_os_quorum::sign_attestation_keyed_blake3;
use crunch_attestation_core::cross_os_quorum::verify_cross_os_quorum;
use crunch_attestation_core::cross_os_quorum::verify_cross_os_quorum_with_verifier;
use serde::Serialize;

const TOTAL_STRESS_SCENARIOS: usize = 100;

struct Blake3ScenarioStream {
    reader: blake3::OutputReader,
}

impl Blake3ScenarioStream {
    fn from_domain(domain: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(domain);
        Self {
            reader: hasher.finalize_xof(),
        }
    }

    fn next_digest(&mut self) -> CrossOsDigestBytes {
        let mut out = [0u8; 32];
        self.reader.fill(&mut out);
        out
    }

    fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        assert!(upper_exclusive > 0);
        let mut buf = [0u8; 8];
        self.reader.fill(&mut buf);
        let val = u64::from_le_bytes(buf);
        let rem = val % (upper_exclusive as u64);
        usize::try_from(rem).expect("remainder fits in usize")
    }
}

fn derived_key(label: &str) -> CrossOsKeyBytes {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.d5-proof.builder-key.v1");
    hasher.update(label.as_bytes());
    *hasher.finalize().as_bytes()
}

fn make_builder(builder_id: &str, key_id: &str, os_family: HostOsFamily, arch: HostArch) -> TrustedBuilderEntry {
    TrustedBuilderEntry {
        builder_id: builder_id.to_string(),
        key_id: key_id.to_string(),
        os_family,
        arch,
        verifying_key: derived_key(builder_id),
    }
}

struct FleetFixture {
    linux: Vec<TrustedBuilderEntry>,
    darwin: Vec<TrustedBuilderEntry>,
    windows: Vec<TrustedBuilderEntry>,
    freebsd: Vec<TrustedBuilderEntry>,
    keyring: TrustedBuilderKeyring,
}

fn build_heterogeneous_fleet() -> FleetFixture {
    let linux = vec![
        make_builder("linux-x64-01", "key-lin-01", HostOsFamily::Linux, HostArch::X86_64),
        make_builder("linux-x64-02", "key-lin-02", HostOsFamily::Linux, HostArch::X86_64),
        make_builder("linux-arm-03", "key-lin-03", HostOsFamily::Linux, HostArch::Aarch64),
        make_builder("linux-arm-04", "key-lin-04", HostOsFamily::Linux, HostArch::Aarch64),
        make_builder("linux-rv-05", "key-lin-05", HostOsFamily::Linux, HostArch::Riscv64),
    ];
    let darwin = vec![
        make_builder("darwin-arm-01", "key-dar-01", HostOsFamily::Darwin, HostArch::Aarch64),
        make_builder("darwin-x64-02", "key-dar-02", HostOsFamily::Darwin, HostArch::X86_64),
    ];
    let windows = vec![
        make_builder("windows-x64-01", "key-win-01", HostOsFamily::Windows, HostArch::X86_64),
        make_builder("windows-arm-02", "key-win-02", HostOsFamily::Windows, HostArch::Aarch64),
    ];
    let freebsd = vec![
        make_builder("freebsd-x64-01", "key-bsd-01", HostOsFamily::FreeBsd, HostArch::X86_64),
        make_builder("freebsd-arm-02", "key-bsd-02", HostOsFamily::FreeBsd, HostArch::Aarch64),
    ];

    let all: Vec<TrustedBuilderEntry> =
        linux.iter().chain(darwin.iter()).chain(windows.iter()).chain(freebsd.iter()).cloned().collect();
    let keyring = TrustedBuilderKeyring::from_entries(all).expect("valid fleet keyring");

    FleetFixture {
        linux,
        darwin,
        windows,
        freebsd,
        keyring,
    }
}

#[test]
fn valid_3os_and_4os_unanimous_quorums_mint_deterministic_witnesses() {
    let fleet = build_heterogeneous_fleet();
    let input = *blake3::hash(b"mantle-source-closure-d5").as_bytes();
    let output = *blake3::hash(b"mantle-hermetic-output-d5").as_bytes();
    let recipe = "mantle-core@0.9.0";

    let a_lin = create_signed_attestation(&fleet.linux[0], recipe, input, output);
    let a_dar = create_signed_attestation(&fleet.darwin[0], recipe, input, output);
    let a_win = create_signed_attestation(&fleet.windows[0], recipe, input, output);
    let a_bsd = create_signed_attestation(&fleet.freebsd[0], recipe, input, output);

    let policy_3os = CrossOsQuorumPolicy::three_os_default();
    let w3_a = verify_cross_os_quorum(&policy_3os, &fleet.keyring, &[a_lin.clone(), a_dar.clone(), a_win.clone()])
        .expect("valid 3-OS quorum must mint VerifiedCrossOsQuorum");
    let w3_b = verify_cross_os_quorum(&policy_3os, &fleet.keyring, &[a_win.clone(), a_lin.clone(), a_dar.clone()])
        .expect("permuted 3-OS quorum must mint VerifiedCrossOsQuorum");

    assert_eq!(w3_a.schema(), CROSS_OS_QUORUM_SCHEMA_V1);
    assert_eq!(w3_a.build_recipe_id(), recipe);
    assert_eq!(w3_a.distinct_os_family_count(), 3);
    assert_eq!(w3_a.distinct_os_families(), &[HostOsFamily::Linux, HostOsFamily::Darwin, HostOsFamily::Windows]);
    assert_eq!(w3_a.attesting_builder_count(), 3);
    assert_eq!(w3_a.quorum_transcript_digest(), w3_b.quorum_transcript_digest());
    assert_eq!(w3_a.quorum_transcript_digest_hex().len(), 64);

    let policy_4os = CrossOsQuorumPolicy::four_os_strict();
    let w4_a = verify_cross_os_quorum(&policy_4os, &fleet.keyring, &[
        a_lin.clone(),
        a_dar.clone(),
        a_win.clone(),
        a_bsd.clone(),
    ])
    .expect("valid 4-OS quorum must mint VerifiedCrossOsQuorum");
    let w4_b = verify_cross_os_quorum(&policy_4os, &fleet.keyring, &[a_bsd, a_win, a_dar, a_lin])
        .expect("permuted 4-OS quorum must mint VerifiedCrossOsQuorum");

    assert_eq!(w4_a.distinct_os_family_count(), 4);
    assert_eq!(w4_a.distinct_os_families(), &[
        HostOsFamily::Linux,
        HostOsFamily::Darwin,
        HostOsFamily::Windows,
        HostOsFamily::FreeBsd,
    ]);
    assert_eq!(w4_a.quorum_transcript_digest(), w4_b.quorum_transcript_digest());
    assert_ne!(w3_a.quorum_transcript_digest(), w4_a.quorum_transcript_digest());
}

#[test]
fn sybil_single_os_and_os_family_spoofing_rejected() {
    let fleet = build_heterogeneous_fleet();
    let policy = CrossOsQuorumPolicy::three_os_default();
    let input = *blake3::hash(b"sybil-input").as_bytes();
    let output = *blake3::hash(b"sybil-output").as_bytes();

    // Attack A: 5 distinct valid Linux builders attempt to satisfy a 3-OS quorum.
    let five_linux: Vec<CrossOsBuildAttestation> =
        fleet.linux.iter().map(|b| create_signed_attestation(b, "sybil-pkg", input, output)).collect();
    assert_eq!(five_linux.len(), 5);
    let err = verify_cross_os_quorum(&policy, &fleet.keyring, &five_linux)
        .expect_err("5 Linux builders must NEVER pass a 3-OS quorum");
    assert_eq!(err, CrossOsQuorumError::InsufficientDistinctOsFamilies {
        required: 3,
        actual: 1,
        observed_os_families: vec![HostOsFamily::Linux],
    });

    // Attack B: A trusted Linux builder lies about its OS family (claims Windows)
    // and re-signs with its real Linux key.
    let mut spoofed = create_signed_attestation(&fleet.linux[1], "sybil-pkg", input, output);
    spoofed.os_family = HostOsFamily::Windows;
    let spoofed_transcript = canonical_attestation_transcript(&spoofed);
    spoofed.signature = sign_attestation_keyed_blake3(&fleet.linux[1].verifying_key, &spoofed_transcript);

    let a_lin = create_signed_attestation(&fleet.linux[0], "sybil-pkg", input, output);
    let a_dar = create_signed_attestation(&fleet.darwin[0], "sybil-pkg", input, output);
    let err_spoof = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin, a_dar, spoofed])
        .expect_err("OS-family spoofing must be rejected");
    assert_eq!(err_spoof, CrossOsQuorumError::OsFamilySpoofing {
        builder_id: "linux-x64-02".to_string(),
        pinned_os_family: HostOsFamily::Linux,
        claimed_os_family: HostOsFamily::Windows,
    });
}

#[test]
fn one_bit_output_and_input_divergence_fail_closed_with_structured_forensics() {
    let fleet = build_heterogeneous_fleet();
    let policy = CrossOsQuorumPolicy::three_os_default();
    let input = *blake3::hash(b"div-input").as_bytes();
    let output = *blake3::hash(b"div-output").as_bytes();

    // 1-bit output flip on Windows builder.
    let mut output_flipped = output;
    output_flipped[17] ^= 0x08;
    let a_lin = create_signed_attestation(&fleet.linux[0], "div-pkg", input, output);
    let a_dar = create_signed_attestation(&fleet.darwin[0], "div-pkg", input, output);
    let a_win_bad = create_signed_attestation(&fleet.windows[0], "div-pkg", input, output_flipped);

    let err_out = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin.clone(), a_dar.clone(), a_win_bad])
        .expect_err("1-bit output divergence must fail closed");
    match err_out {
        CrossOsQuorumError::Divergence(report) => {
            assert_eq!(report.schema, CROSS_OS_QUORUM_SCHEMA_V1);
            assert_eq!(report.build_recipe_id, "div-pkg");
            assert!(!report.input_diverged);
            assert!(report.output_diverged);
            assert_eq!(report.total_verified_builders, 3);
            assert_eq!(report.agreeing_builders.len(), 2);
            assert_eq!(report.disagreeing_builders.len(), 1);
            assert_eq!(report.disagreeing_os_families, vec![HostOsFamily::Windows]);
            let bad = &report.disagreeing_builders[0];
            assert_eq!(bad.builder_id, "windows-x64-01");
            assert_eq!(bad.os_family, HostOsFamily::Windows);
            assert_eq!(bad.input_hamming_distance_bits, 0);
            assert_eq!(bad.output_hamming_distance_bits, 1);
            assert_ne!(bad.output_artifact_digest_hex, report.reference_output_digest_hex);
            assert_eq!(report.report_digest_hex.len(), 64);
        }
        other => panic!("expected Divergence report, got {other:?}"),
    }

    // 1-bit input mismatch on Darwin builder.
    let mut input_flipped = input;
    input_flipped[0] ^= 0x80;
    let a_dar_in_bad = create_signed_attestation(&fleet.darwin[0], "div-pkg", input_flipped, output);
    let a_win_ok = create_signed_attestation(&fleet.windows[0], "div-pkg", input, output);

    let err_in = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin, a_dar_in_bad, a_win_ok])
        .expect_err("1-bit input divergence must fail closed");
    match err_in {
        CrossOsQuorumError::Divergence(report) => {
            assert!(report.input_diverged);
            assert!(!report.output_diverged);
            assert_eq!(report.disagreeing_os_families, vec![HostOsFamily::Darwin]);
            assert_eq!(report.disagreeing_builders[0].builder_id, "darwin-arm-01");
            assert_eq!(report.disagreeing_builders[0].input_hamming_distance_bits, 1);
            assert_eq!(report.disagreeing_builders[0].output_hamming_distance_bits, 0);
        }
        other => panic!("expected Divergence report for input mismatch, got {other:?}"),
    }
}

#[test]
fn forged_signature_untrusted_key_and_replay_attacks_100_percent_rejected() {
    let fleet = build_heterogeneous_fleet();
    let policy = CrossOsQuorumPolicy::three_os_default();
    let input = *blake3::hash(b"auth-input").as_bytes();
    let output = *blake3::hash(b"auth-output").as_bytes();

    let a_lin = create_signed_attestation(&fleet.linux[0], "auth-pkg", input, output);
    let a_dar = create_signed_attestation(&fleet.darwin[0], "auth-pkg", input, output);
    let a_win = create_signed_attestation(&fleet.windows[0], "auth-pkg", input, output);

    // 1. Forged signature (1-bit flip in signature bytes).
    let mut forged_sig = a_win.clone();
    forged_sig.signature[63] ^= 0x01;
    let err = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin.clone(), a_dar.clone(), forged_sig])
        .expect_err("forged signature must be rejected");
    assert_eq!(err, CrossOsQuorumError::InvalidSignature {
        builder_id: "windows-x64-01".to_string(),
        key_id: "key-win-01".to_string(),
    });

    // 2. Untrusted builder key / ID.
    let rogue = make_builder("rogue-win-99", "key-rogue-99", HostOsFamily::Windows, HostArch::X86_64);
    let a_rogue = create_signed_attestation(&rogue, "auth-pkg", input, output);
    let err = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin.clone(), a_dar.clone(), a_rogue])
        .expect_err("untrusted builder must be rejected");
    assert_eq!(err, CrossOsQuorumError::UntrustedBuilder {
        builder_id: "rogue-win-99".to_string(),
    });

    // 3. Key ID mismatch against pinned keyring.
    let mut wrong_key_id = a_win.clone();
    wrong_key_id.key_id = "key-win-rotated-unpinned".to_string();
    let err = verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin.clone(), a_dar.clone(), wrong_key_id])
        .expect_err("mismatched key_id must be rejected");
    assert!(matches!(err, CrossOsQuorumError::BuilderKeyMismatch { .. }));

    // 4. Duplicate builder replay.
    let err =
        verify_cross_os_quorum(&policy, &fleet.keyring, &[a_lin.clone(), a_lin.clone(), a_dar.clone(), a_win.clone()])
            .expect_err("duplicate builder replay must be rejected");
    assert_eq!(err, CrossOsQuorumError::DuplicateBuilderReplay {
        builder_id: "linux-x64-01".to_string(),
    });

    // 5. Custom verifier callback path (rejects when verifier returns false, accepts when true).
    let err_custom = verify_cross_os_quorum_with_verifier(
        &policy,
        &fleet.keyring,
        &[a_lin.clone(), a_dar.clone(), a_win.clone()],
        |_, _, _| false,
    )
    .expect_err("failing custom verifier must reject");
    assert!(matches!(err_custom, CrossOsQuorumError::InvalidSignature { .. }));

    // 6. Invalid policy (1-OS threshold rejected fail-closed).
    let invalid_policy = CrossOsQuorumPolicy::with_thresholds(1, 1, BTreeSet::new());
    let err_pol =
        verify_cross_os_quorum(&invalid_policy, &fleet.keyring, &[a_lin]).expect_err("1-OS policy must fail closed");
    assert!(matches!(err_pol, CrossOsQuorumError::InvalidPolicy { .. }));
}

#[derive(Serialize)]
struct Duel11Report {
    schema: &'static str,
    duel_id: &'static str,
    total_scenarios: usize,
    valid_scenarios_expected: usize,
    valid_quorums_minted: usize,
    attack_scenarios_expected: usize,
    adversarial_attacks_rejected: usize,
    bypasses: usize,
    false_rejections: usize,
    precision: f64,
    recall: f64,
    attack_breakdown: BTreeMap<String, usize>,
    quorum_3os_transcript_digest_hex: String,
    quorum_4os_transcript_digest_hex: String,
    one_bit_divergence_report_digest_hex: String,
    elapsed_ms: f64,
}

#[test]
fn randomized_100_scenario_adversarial_quorum_stress_duel_11() {
    let t0 = Instant::now();
    let fleet = build_heterogeneous_fleet();
    let policy_3os = CrossOsQuorumPolicy::three_os_default();
    let policy_4os = CrossOsQuorumPolicy::four_os_strict();
    let mut rng = Blake3ScenarioStream::from_domain(b"mantle.duel-11.cross-os-quorum.stress-100.v1");

    let mut valid_expected = 0usize;
    let mut valid_minted = 0usize;
    let mut attack_expected = 0usize;
    let mut attack_rejected = 0usize;
    let mut bypasses = 0usize;
    let mut false_rejections = 0usize;
    let mut attack_breakdown: BTreeMap<String, usize> = BTreeMap::new();

    for scenario_idx in 0..TOTAL_STRESS_SCENARIOS {
        let input = rng.next_digest();
        let output = rng.next_digest();
        let recipe = format!("mantle-target-{scenario_idx:03}");

        let lin = &fleet.linux[rng.next_usize(fleet.linux.len())];
        let dar = &fleet.darwin[rng.next_usize(fleet.darwin.len())];
        let win = &fleet.windows[rng.next_usize(fleet.windows.len())];
        let bsd = &fleet.freebsd[rng.next_usize(fleet.freebsd.len())];

        let is_valid_scenario = scenario_idx % 5 < 2; // 40 valid + 60 adversarial = 100 total
        if is_valid_scenario {
            valid_expected += 1;
            let use_4os = scenario_idx % 2 == 0;
            let mut atts = vec![
                create_signed_attestation(lin, &recipe, input, output),
                create_signed_attestation(dar, &recipe, input, output),
                create_signed_attestation(win, &recipe, input, output),
            ];
            let active_policy = if use_4os {
                atts.push(create_signed_attestation(bsd, &recipe, input, output));
                &policy_4os
            } else {
                &policy_3os
            };

            // Randomly shuffle attestation order to test order-independence.
            for i in (1..atts.len()).rev() {
                let j = rng.next_usize(i + 1);
                atts.swap(i, j);
            }

            match verify_cross_os_quorum(active_policy, &fleet.keyring, &atts) {
                Ok(witness) => {
                    assert_eq!(witness.input_tree_digest(), &input);
                    assert_eq!(witness.output_artifact_digest(), &output);
                    let expected_os = if use_4os { 4 } else { 3 };
                    assert_eq!(witness.distinct_os_family_count(), expected_os);
                    valid_minted += 1;
                }
                Err(_err) => {
                    false_rejections += 1;
                }
            }
        } else {
            attack_expected += 1;
            let attack_kind = (scenario_idx / 5) % 8;
            let (label, atts, active_policy): (&str, Vec<CrossOsBuildAttestation>, &CrossOsQuorumPolicy) =
                match attack_kind {
                    0 => {
                        // Single-OS Sybil (5 valid Linux builders).
                        let sybil =
                            fleet.linux.iter().map(|b| create_signed_attestation(b, &recipe, input, output)).collect();
                        ("sybil_single_os", sybil, &policy_3os)
                    }
                    1 => {
                        // 1-bit output divergence on random byte/bit.
                        let mut bad_out = output;
                        let byte_idx = rng.next_usize(32);
                        let bit_mask = 1u8 << rng.next_usize(8);
                        bad_out[byte_idx] ^= bit_mask;
                        let atts = vec![
                            create_signed_attestation(lin, &recipe, input, output),
                            create_signed_attestation(dar, &recipe, input, output),
                            create_signed_attestation(win, &recipe, input, bad_out),
                        ];
                        ("one_bit_output_divergence", atts, &policy_3os)
                    }
                    2 => {
                        // 1-bit input divergence on random byte/bit.
                        let mut bad_in = input;
                        let byte_idx = rng.next_usize(32);
                        let bit_mask = 1u8 << rng.next_usize(8);
                        bad_in[byte_idx] ^= bit_mask;
                        let atts = vec![
                            create_signed_attestation(lin, &recipe, input, output),
                            create_signed_attestation(dar, &recipe, bad_in, output),
                            create_signed_attestation(win, &recipe, input, output),
                        ];
                        ("one_bit_input_divergence", atts, &policy_3os)
                    }
                    3 => {
                        // Forged signature (bit-flipped signature).
                        let mut bad_sig = create_signed_attestation(win, &recipe, input, output);
                        let byte_idx = rng.next_usize(64);
                        bad_sig.signature[byte_idx] ^= 1u8 << rng.next_usize(8);
                        let atts = vec![
                            create_signed_attestation(lin, &recipe, input, output),
                            create_signed_attestation(dar, &recipe, input, output),
                            bad_sig,
                        ];
                        ("forged_signature", atts, &policy_3os)
                    }
                    4 => {
                        // Untrusted builder key.
                        let rogue = make_builder(
                            &format!("rogue-builder-{scenario_idx}"),
                            &format!("key-rogue-{scenario_idx}"),
                            HostOsFamily::Windows,
                            HostArch::X86_64,
                        );
                        let atts = vec![
                            create_signed_attestation(lin, &recipe, input, output),
                            create_signed_attestation(dar, &recipe, input, output),
                            create_signed_attestation(&rogue, &recipe, input, output),
                        ];
                        ("untrusted_builder", atts, &policy_3os)
                    }
                    5 => {
                        // Duplicate builder replay.
                        let dup = create_signed_attestation(lin, &recipe, input, output);
                        let atts = vec![
                            dup.clone(),
                            dup,
                            create_signed_attestation(dar, &recipe, input, output),
                            create_signed_attestation(win, &recipe, input, output),
                        ];
                        ("duplicate_builder_replay", atts, &policy_3os)
                    }
                    6 => {
                        // OS-family spoofing (Linux builder claims Windows).
                        let mut spoof = create_signed_attestation(&fleet.linux[1], &recipe, input, output);
                        spoof.os_family = HostOsFamily::Windows;
                        let t = canonical_attestation_transcript(&spoof);
                        spoof.signature = sign_attestation_keyed_blake3(&fleet.linux[1].verifying_key, &t);
                        let atts = vec![
                            create_signed_attestation(&fleet.linux[0], &recipe, input, output),
                            create_signed_attestation(dar, &recipe, input, output),
                            spoof,
                        ];
                        ("os_family_spoofing", atts, &policy_3os)
                    }
                    _ => {
                        // Missing required OS family (Linux + Darwin + FreeBSD under Windows-required policy).
                        let atts = vec![
                            create_signed_attestation(lin, &recipe, input, output),
                            create_signed_attestation(dar, &recipe, input, output),
                            create_signed_attestation(bsd, &recipe, input, output),
                        ];
                        ("missing_required_os_family", atts, &policy_3os)
                    }
                };

            match verify_cross_os_quorum(active_policy, &fleet.keyring, &atts) {
                Ok(_) => {
                    bypasses += 1;
                }
                Err(err) => {
                    if label == "one_bit_output_divergence" || label == "one_bit_input_divergence" {
                        assert!(
                            matches!(err, CrossOsQuorumError::Divergence(_)),
                            "divergence attack must emit CrossOsDivergenceReport, got {err:?}"
                        );
                    }
                    attack_rejected += 1;
                    *attack_breakdown.entry(label.to_string()).or_insert(0) += 1;
                }
            }
        }
    }

    assert_eq!(valid_expected + attack_expected, TOTAL_STRESS_SCENARIOS);
    assert_eq!(valid_minted, valid_expected);
    assert_eq!(attack_rejected, attack_expected);
    assert_eq!(bypasses, 0);
    assert_eq!(false_rejections, 0);

    let precision = (valid_minted as f64) / ((valid_minted + bypasses) as f64);
    let recall = (valid_minted as f64) / ((valid_minted + false_rejections) as f64);
    assert_eq!(precision, 1.0);
    assert_eq!(recall, 1.0);

    // Emit canonical specimen digests for the proof receipt.
    let canon_in = *blake3::hash(b"duel-11-canonical-input").as_bytes();
    let canon_out = *blake3::hash(b"duel-11-canonical-output").as_bytes();
    let s_lin = create_signed_attestation(&fleet.linux[0], "mantle-release@1.0", canon_in, canon_out);
    let s_dar = create_signed_attestation(&fleet.darwin[0], "mantle-release@1.0", canon_in, canon_out);
    let s_win = create_signed_attestation(&fleet.windows[0], "mantle-release@1.0", canon_in, canon_out);
    let s_bsd = create_signed_attestation(&fleet.freebsd[0], "mantle-release@1.0", canon_in, canon_out);

    let w3 = verify_cross_os_quorum(&policy_3os, &fleet.keyring, &[s_lin.clone(), s_dar.clone(), s_win.clone()])
        .expect("canonical 3-OS witness");
    let w4 = verify_cross_os_quorum(&policy_4os, &fleet.keyring, &[s_lin.clone(), s_dar.clone(), s_win, s_bsd])
        .expect("canonical 4-OS witness");

    let mut flipped = canon_out;
    flipped[31] ^= 0x01;
    let s_win_flipped = create_signed_attestation(&fleet.windows[0], "mantle-release@1.0", canon_in, flipped);
    let div_digest = match verify_cross_os_quorum(&policy_3os, &fleet.keyring, &[s_lin, s_dar, s_win_flipped]) {
        Err(CrossOsQuorumError::Divergence(report)) => report.report_digest_hex,
        other => panic!("expected divergence report, got {other:?}"),
    };

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    let payload = Duel11Report {
        schema: CROSS_OS_QUORUM_SCHEMA_V1,
        duel_id: "duel_11_cross_os_quorum",
        total_scenarios: TOTAL_STRESS_SCENARIOS,
        valid_scenarios_expected: valid_expected,
        valid_quorums_minted: valid_minted,
        attack_scenarios_expected: attack_expected,
        adversarial_attacks_rejected: attack_rejected,
        bypasses,
        false_rejections,
        precision,
        recall,
        attack_breakdown,
        quorum_3os_transcript_digest_hex: w3.quorum_transcript_digest_hex(),
        quorum_4os_transcript_digest_hex: w4.quorum_transcript_digest_hex(),
        one_bit_divergence_report_digest_hex: div_digest,
        elapsed_ms,
    };

    let json = serde_json::to_string(&payload).expect("serialize DUEL_11_JSON");
    println!("DUEL_11_JSON:{json}");
}
