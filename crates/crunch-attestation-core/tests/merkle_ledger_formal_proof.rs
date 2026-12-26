#![forbid(unsafe_code)]

//! Frontier Leap F5 formal verification & Merkle transparency log proof suite:
//! - Exhaustive `6! = 720` permutation invariance check on canonical tree sorting + digesting
//! - Exhaustive `5! = 120` bijective relabeling & idempotence check on NSSA α-renaming
//! - Exhaustive `2^8 = 256` subset soundness check on multi-OS quorum decision predicate
//! - 1,024-entry RFC-6962 `MerkleReproLedger` exhaustive inclusion proofs (1,024/1,024), 60+
//!   consistency transitions, and 100/100 fail-closed adversarial attack rejections.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Instant;

use crunch_attestation_core::ArtifactAttestation;
use crunch_attestation_core::ArtifactFacts;
use crunch_attestation_core::Claims;
use crunch_attestation_core::Edge;
use crunch_attestation_core::EdgeKind;
use crunch_attestation_core::Node;
use crunch_attestation_core::NodeKind;
use crunch_attestation_core::SchemaVersion;
use crunch_attestation_core::artifact_attestation_canonical_digest;
use crunch_attestation_core::cross_os_quorum::CrossOsBuildAttestation;
use crunch_attestation_core::cross_os_quorum::CrossOsDigestBytes;
use crunch_attestation_core::cross_os_quorum::CrossOsKeyBytes;
use crunch_attestation_core::cross_os_quorum::CrossOsQuorumPolicy;
use crunch_attestation_core::cross_os_quorum::HostArch;
use crunch_attestation_core::cross_os_quorum::HostOsFamily;
use crunch_attestation_core::cross_os_quorum::TrustedBuilderEntry;
use crunch_attestation_core::cross_os_quorum::TrustedBuilderKeyring;
use crunch_attestation_core::cross_os_quorum::create_signed_attestation;
use crunch_attestation_core::cross_os_quorum::verify_cross_os_quorum;
use crunch_attestation_core::merkle_repro_ledger::LEAF_DOMAIN_PREFIX;
use crunch_attestation_core::merkle_repro_ledger::LedgerDigest;
use crunch_attestation_core::merkle_repro_ledger::LedgerError;
use crunch_attestation_core::merkle_repro_ledger::LedgerWitnessKind;
use crunch_attestation_core::merkle_repro_ledger::MERKLE_REPRO_LEDGER_SCHEMA_V1;
use crunch_attestation_core::merkle_repro_ledger::MerkleConsistencyProof;
use crunch_attestation_core::merkle_repro_ledger::MerkleInclusionProof;
use crunch_attestation_core::merkle_repro_ledger::MerkleReproLedger;
use crunch_attestation_core::merkle_repro_ledger::NODE_DOMAIN_PREFIX;
use crunch_attestation_core::merkle_repro_ledger::ReproLedgerEntry;
use crunch_attestation_core::merkle_repro_ledger::digest_to_hex;
use crunch_attestation_core::merkle_repro_ledger::hash_interior;
use crunch_attestation_core::merkle_repro_ledger::hash_leaf;
use crunch_attestation_core::merkle_repro_ledger::hash_leaf_bytes;
use crunch_attestation_core::merkle_repro_ledger::interior_preimage;
use crunch_attestation_core::merkle_repro_ledger::leaf_preimage;
use crunch_attestation_core::merkle_repro_ledger::verify_consistency_proof;
use crunch_attestation_core::merkle_repro_ledger::verify_inclusion_proof;
use crunch_attestation_core::merkle_repro_ledger::verify_inclusion_proof_for_leaf_digest;
use serde::Serialize;

const LEDGER_ENTRY_COUNT: usize = 1_024;

fn next_permutation(slice: &mut [usize]) -> bool {
    let n = slice.len();
    if n < 2 {
        return false;
    }
    let mut i = n - 2;
    while slice[i] >= slice[i + 1] {
        if i == 0 {
            return false;
        }
        i -= 1;
    }
    let mut j = n - 1;
    while slice[j] <= slice[i] {
        j -= 1;
    }
    slice.swap(i, j);
    slice[i + 1..].reverse();
    true
}

fn derived_digest(domain: &[u8], index: u64) -> LedgerDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&index.to_le_bytes());
    *hasher.finalize().as_bytes()
}

fn build_ledger_entry(index: u64) -> ReproLedgerEntry {
    let witness_kind = match index % 6 {
        0 => LedgerWitnessKind::CanonicalTree,
        1 => LedgerWitnessKind::PureArtifact,
        2 => LedgerWitnessKind::BitReproducibleBuild,
        3 => LedgerWitnessKind::CrossOsQuorum,
        4 => LedgerWitnessKind::DeterministicWasi,
        _ => LedgerWitnessKind::SelfHostedDdc,
    };
    ReproLedgerEntry {
        artifact_digest: derived_digest(b"mantle.f5.artifact.v1", index),
        input_tree_digest: derived_digest(b"mantle.f5.input-tree.v1", index),
        build_policy_digest: derived_digest(b"mantle.f5.build-policy.v1", index),
        os_quorum_digest: derived_digest(b"mantle.f5.os-quorum.v1", index),
        witness_kind,
    }
}

fn nssa_alpha_rename(regs: &[usize]) -> Vec<usize> {
    let mut env: Vec<usize> = Vec::new();
    let mut out = Vec::with_capacity(regs.len());
    for &reg in regs {
        if let Some(pos) = env.iter().position(|&seen| seen == reg) {
            out.push(pos);
        } else {
            let next_id = env.len();
            env.push(reg);
            out.push(next_id);
        }
    }
    out
}

fn make_node(node_id: &str, kind: NodeKind, label: &str, digest_idx: u64) -> Node {
    let mut attributes = BTreeMap::new();
    attributes.insert(String::from("label"), String::from(label));
    attributes.insert(String::from("digest"), digest_to_hex(&derived_digest(b"mantle.f5.node.v1", digest_idx)));
    Node {
        node_id: String::from(node_id),
        kind,
        attributes,
    }
}

fn run_exhaustive_720_permutation_invariance() -> (usize, usize, String) {
    let base_nodes: Vec<Node> = vec![
        make_node("node-artifact-root", NodeKind::Artifact, "out/bin/mantle", 0),
        make_node("node-source-a", NodeKind::Source, "src/lib.rs", 1),
        make_node("node-source-b", NodeKind::Source, "src/main.rs", 2),
        make_node("node-recipe-c", NodeKind::Recipe, "rustc-compile", 3),
        make_node("node-patch-d", NodeKind::Patch, "hermetic-patch", 4),
        make_node("node-artifact-e", NodeKind::Artifact, "out/lib/core.rlib", 5),
    ];

    let base_edges = vec![
        Edge {
            from_node_id: String::from("node-artifact-root"),
            kind: EdgeKind::ProducedBy,
            to_node_id: String::from("node-recipe-c"),
        },
        Edge {
            from_node_id: String::from("node-recipe-c"),
            kind: EdgeKind::BuildInput,
            to_node_id: String::from("node-source-a"),
        },
        Edge {
            from_node_id: String::from("node-recipe-c"),
            kind: EdgeKind::BuildInput,
            to_node_id: String::from("node-source-b"),
        },
    ];

    let base_entries: Vec<ReproLedgerEntry> = (0u64..6).map(build_ledger_entry).collect();

    let mut perm = [0usize, 1, 2, 3, 4, 5];
    let mut permutations_checked = 0usize;
    let mut divergences = 0usize;
    let mut reference_att_digest: Option<String> = None;
    let mut reference_tree_digest: Option<LedgerDigest> = None;

    loop {
        let permuted_nodes: Vec<Node> = perm.iter().map(|&idx| base_nodes[idx].clone()).collect();
        let mut permuted_entries: Vec<ReproLedgerEntry> = perm.iter().map(|&idx| base_entries[idx].clone()).collect();

        let att = ArtifactAttestation {
            schema_version: SchemaVersion::V1,
            claims: Claims {
                component_name: Some(String::from("mantle-f5-formal-perm")),
                ..Claims::default()
            },
            facts: ArtifactFacts {
                logical_path: String::from("/mantle/store/bin/mantle"),
                output_name: String::from("out"),
                content_digest: digest_to_hex(&derived_digest(b"mantle.f5.content.v1", 0)),
                store_layer: Some(String::from("base")),
            },
            subject_node_id: String::from("node-artifact-root"),
            nodes: permuted_nodes,
            edges: base_edges.clone(),
        };

        let att_digest = artifact_attestation_canonical_digest(att)
            .expect("canonical attestation digest must succeed")
            .to_hex();

        permuted_entries.sort();
        let mut tree_hasher = blake3::Hasher::new();
        tree_hasher.update(b"mantle.f5.canonical-sorted-tree.v1");
        for entry in &permuted_entries {
            tree_hasher.update(&hash_leaf(entry));
        }
        let tree_digest = *tree_hasher.finalize().as_bytes();

        match &reference_att_digest {
            None => reference_att_digest = Some(att_digest),
            Some(expected) if expected != &att_digest => divergences += 1,
            Some(_) => {}
        }
        match reference_tree_digest {
            None => reference_tree_digest = Some(tree_digest),
            Some(expected) if expected != tree_digest => divergences += 1,
            Some(_) => {}
        }

        permutations_checked += 1;
        if !next_permutation(&mut perm) {
            break;
        }
    }

    assert_eq!(permutations_checked, 720, "6! must equal exactly 720");
    assert_eq!(divergences, 0, "canonical sorting must have zero divergences across 720 permutations");

    (permutations_checked, divergences, reference_att_digest.expect("at least one permutation checked"))
}

fn run_exhaustive_120_nssa_alpha_rename_checks() -> (usize, usize) {
    let stream = [4usize, 1, 4, 2, 0, 3, 1, 2, 4, 0];
    let canonical_once = nssa_alpha_rename(&stream);
    let canonical_twice = nssa_alpha_rename(&canonical_once);
    assert_eq!(canonical_once, canonical_twice, "alpha-renaming must be idempotent");

    let mut bij = [0usize, 1, 2, 3, 4];
    let mut bijections_checked = 0usize;
    let mut failures = 0usize;

    loop {
        let relabeled: Vec<usize> = stream.iter().map(|&r| bij[r] * 17 + 100).collect();
        let renamed = nssa_alpha_rename(&relabeled);
        let renamed_twice = nssa_alpha_rename(&renamed);
        if renamed != canonical_once || renamed_twice != renamed {
            failures += 1;
        }
        bijections_checked += 1;
        if !next_permutation(&mut bij) {
            break;
        }
    }

    assert_eq!(bijections_checked, 120, "5! must equal exactly 120");
    assert_eq!(failures, 0, "NSSA alpha-renaming must be invariant across all 120 bijections");
    (bijections_checked, failures)
}

fn run_exhaustive_256_quorum_subset_soundness() -> (usize, usize, usize, usize) {
    let builder_specs: [(&str, &str, HostOsFamily, HostArch, bool); 8] = [
        ("linux-honest-1", "k-lin-1", HostOsFamily::Linux, HostArch::X86_64, true),
        ("linux-honest-2", "k-lin-2", HostOsFamily::Linux, HostArch::Aarch64, true),
        ("darwin-honest-1", "k-dar-1", HostOsFamily::Darwin, HostArch::Aarch64, true),
        ("windows-honest-1", "k-win-1", HostOsFamily::Windows, HostArch::X86_64, true),
        ("freebsd-honest-1", "k-bsd-1", HostOsFamily::FreeBsd, HostArch::X86_64, true),
        ("darwin-divergent-2", "k-dar-2", HostOsFamily::Darwin, HostArch::X86_64, false),
        ("windows-divergent-2", "k-win-2", HostOsFamily::Windows, HostArch::Aarch64, false),
        ("freebsd-divergent-2", "k-bsd-2", HostOsFamily::FreeBsd, HostArch::Aarch64, false),
    ];

    let input_digest: CrossOsDigestBytes = derived_digest(b"mantle.f5.quorum-input.v1", 1);
    let honest_output: CrossOsDigestBytes = derived_digest(b"mantle.f5.quorum-output.v1", 1);
    let mut divergent_output = honest_output;
    divergent_output[0] ^= 0x01;

    let mut keyring_entries = Vec::with_capacity(8);
    let mut all_attestations: Vec<(CrossOsBuildAttestation, HostOsFamily, bool)> = Vec::with_capacity(8);

    for (idx, (builder_id, key_id, os_family, arch, is_honest)) in builder_specs.iter().enumerate() {
        let key: CrossOsKeyBytes = derived_digest(b"mantle.f5.quorum-key.v1", idx as u64 + 1);
        let entry = TrustedBuilderEntry {
            builder_id: (*builder_id).to_string(),
            key_id: (*key_id).to_string(),
            os_family: *os_family,
            arch: *arch,
            verifying_key: key,
        };
        let out_digest = if *is_honest { honest_output } else { divergent_output };
        let att = create_signed_attestation(&entry, "mantle-f5-recipe", input_digest, out_digest);
        keyring_entries.push(entry);
        all_attestations.push((att, *os_family, *is_honest));
    }

    let keyring = TrustedBuilderKeyring::from_entries(keyring_entries).expect("valid 8-builder keyring");
    let policy = CrossOsQuorumPolicy {
        min_distinct_os_families: 3,
        min_total_builders: 3,
        required_os_families: BTreeSet::new(),
    };

    let mut total_subsets = 0usize;
    let mut valid_admits = 0usize;
    let mut false_admits = 0usize;
    let mut false_rejects = 0usize;

    for mask in 0u16..256 {
        let mut subset = Vec::new();
        let mut os_families = BTreeSet::new();
        let mut has_honest = false;
        let mut has_divergent = false;

        for (bit, (att, os_family, is_honest)) in all_attestations.iter().enumerate() {
            if (mask & (1u16 << bit)) != 0 {
                subset.push(att.clone());
                os_families.insert(*os_family);
                if *is_honest {
                    has_honest = true;
                } else {
                    has_divergent = true;
                }
            }
        }

        let unanimous = has_honest ^ has_divergent;
        let expected_admit = os_families.len() >= 3 && subset.len() >= 3 && unanimous;

        let actual_admit = verify_cross_os_quorum(&policy, &keyring, &subset).is_ok();
        if expected_admit && actual_admit {
            valid_admits += 1;
        } else if !expected_admit && actual_admit {
            false_admits += 1;
        } else if expected_admit && !actual_admit {
            false_rejects += 1;
        }
        total_subsets += 1;
    }

    assert_eq!(total_subsets, 256, "2^8 must equal exactly 256 subsets");
    assert_eq!(false_admits, 0, "multi-OS quorum gate must have zero false admits");
    assert_eq!(false_rejects, 0, "multi-OS quorum gate must have zero false rejects");
    assert!(valid_admits > 0, "must exercise non-trivial valid quorum subsets");

    (total_subsets, valid_admits, false_admits, false_rejects)
}

#[derive(Debug, Serialize)]
struct AdversarialAttackSummary {
    leaf_1bit_flip_rejected: usize,
    sibling_1bit_flip_rejected: usize,
    second_preimage_spoof_rejected: usize,
    history_rewrite_and_rollback_rejected: usize,
    split_view_forgery_rejected: usize,
    total_attacks: usize,
    total_rejected: usize,
    bypasses: usize,
}

#[derive(Debug, Serialize)]
struct Duel17ProofJson {
    schema: &'static str,
    permutations_checked: usize,
    permutation_divergences: usize,
    canonical_attestation_digest: String,
    nssa_bijections_checked: usize,
    nssa_alpha_failures: usize,
    quorum_subsets_checked: usize,
    quorum_valid_admits: usize,
    quorum_false_admits: usize,
    quorum_false_rejects: usize,
    ledger_entries: usize,
    ledger_root_digest_hex: String,
    inclusion_proofs_verified: usize,
    max_inclusion_proof_depth: usize,
    consistency_transitions_verified: usize,
    max_consistency_proof_nodes: usize,
    adversarial: AdversarialAttackSummary,
    elapsed_ms: f64,
}

#[test]
fn formal_merkle_ledger_full_proof_suite() {
    let t0 = Instant::now();

    // (a) Exhaustive 6! = 720 permutation invariance + 5! = 120 NSSA alpha-renaming checks.
    let (permutations_checked, permutation_divergences, canonical_attestation_digest) =
        run_exhaustive_720_permutation_invariance();
    let (nssa_bijections_checked, nssa_alpha_failures) = run_exhaustive_120_nssa_alpha_rename_checks();

    // (b) Exhaustive 2^8 = 256 multi-OS quorum subset soundness check.
    let (quorum_subsets_checked, quorum_valid_admits, quorum_false_admits, quorum_false_rejects) =
        run_exhaustive_256_quorum_subset_soundness();

    // (c) 1,024-entry MerkleReproLedger inclusion, consistency, and adversarial rejection proof.
    let mut ledger = MerkleReproLedger::empty();
    let mut historical_roots: Vec<LedgerDigest> = Vec::with_capacity(LEDGER_ENTRY_COUNT);
    for idx in 0..LEDGER_ENTRY_COUNT {
        let assigned = ledger.append(build_ledger_entry(idx as u64)).expect("append valid entry");
        assert_eq!(assigned, idx as u64);
        historical_roots.push(ledger.root_digest());
    }

    let final_head = ledger.tree_head();
    assert_eq!(final_head.schema, MERKLE_REPRO_LEDGER_SCHEMA_V1);
    assert_eq!(final_head.tree_size, LEDGER_ENTRY_COUNT as u64);
    let final_root = final_head.root_digest;

    // Verify 100% of all 1,024 leaf inclusion proofs in the 1,024-entry ledger.
    let mut inclusion_proofs_verified = 0usize;
    let mut max_inclusion_proof_depth = 0usize;
    for idx in 0..LEDGER_ENTRY_COUNT {
        let proof = ledger.generate_inclusion_proof(idx as u64).expect("inclusion proof generation");
        assert!(proof.audit_path.len() <= 10, "log2(1024) == 10 max audit depth");
        let witness = verify_inclusion_proof(&ledger.entries()[idx], &proof, &final_root)
            .expect("valid inclusion proof must mint VerifiedLedgerInclusion");
        assert_eq!(witness.schema(), MERKLE_REPRO_LEDGER_SCHEMA_V1);
        assert_eq!(witness.leaf_index(), idx as u64);
        assert_eq!(witness.tree_size(), LEDGER_ENTRY_COUNT as u64);
        assert_eq!(witness.root_digest(), &final_root);
        max_inclusion_proof_depth = max_inclusion_proof_depth.max(witness.proof_depth());
        inclusion_proofs_verified += 1;
    }
    assert_eq!(inclusion_proofs_verified, LEDGER_ENTRY_COUNT);
    assert_eq!(max_inclusion_proof_depth, 10);

    // Verify 65 distinct tree-size consistency transitions (powers of 2, odd sizes, consecutive,
    // identity).
    let transition_pairs: Vec<(u64, u64)> = vec![
        // Powers of two
        (1, 2),
        (2, 4),
        (4, 8),
        (8, 16),
        (16, 32),
        (32, 64),
        (64, 128),
        (128, 256),
        (256, 512),
        (512, 1024),
        // Powers of two to full log & odd targets
        (1, 1024),
        (2, 1024),
        (4, 1024),
        (8, 1024),
        (16, 1024),
        (64, 1024),
        (256, 1024),
        (1, 1023),
        (2, 777),
        (4, 513),
        (8, 999),
        (32, 511),
        (128, 513),
        (256, 769),
        (512, 1023),
        // Odd / non-power-of-two transitions
        (3, 5),
        (3, 7),
        (5, 13),
        (7, 15),
        (7, 1024),
        (9, 33),
        (13, 65),
        (17, 255),
        (31, 63),
        (33, 777),
        (63, 129),
        (127, 511),
        (255, 513),
        (333, 666),
        (511, 513),
        (513, 1023),
        (513, 1024),
        (777, 1024),
        (999, 1024),
        // Consecutive single-entry appends across boundaries
        (2, 3),
        (3, 4),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 8),
        (8, 9),
        (15, 16),
        (16, 17),
        (63, 64),
        (64, 65),
        (255, 256),
        (256, 257),
        (511, 512),
        (512, 513),
        (1022, 1023),
        (1023, 1024),
        // Identity transitions
        (1, 1),
        (7, 7),
        (512, 512),
        (1024, 1024),
    ];

    let mut consistency_transitions_verified = 0usize;
    let mut max_consistency_proof_nodes = 0usize;
    for &(old_size, new_size) in &transition_pairs {
        let proof =
            ledger.generate_consistency_proof_between(old_size, new_size).expect("consistency proof generation");
        let old_root = historical_roots[usize::try_from(old_size - 1).expect("fits")];
        let new_root = historical_roots[usize::try_from(new_size - 1).expect("fits")];
        let witness = verify_consistency_proof(&old_root, old_size, &new_root, new_size, &proof)
            .expect("valid consistency proof must mint VerifiedLedgerConsistency");
        assert_eq!(witness.old_size(), old_size);
        assert_eq!(witness.new_size(), new_size);
        assert_eq!(witness.old_root(), &old_root);
        assert_eq!(witness.new_root(), &new_root);
        max_consistency_proof_nodes = max_consistency_proof_nodes.max(witness.proof_nodes());
        consistency_transitions_verified += 1;
    }
    assert!(consistency_transitions_verified >= 60);

    // Adversarial Attack Suite (100 attacks across 5 classes — 0 bypasses tolerated!).
    let mut bypasses = 0usize;

    // 1) 1-bit leaf flip (32 attacks across indices & fields).
    let mut leaf_1bit_flip_rejected = 0usize;
    let leaf_attack_indices = [
        0usize, 1, 2, 7, 15, 31, 63, 127, 255, 511, 512, 777, 1000, 1021, 1022, 1023,
    ];
    for &idx in &leaf_attack_indices {
        let proof = ledger.generate_inclusion_proof(idx as u64).expect("proof");
        // Attack A: flip 1 bit in artifact_digest.
        let mut mutated_a = ledger.entries()[idx].clone();
        mutated_a.artifact_digest[idx % 32] ^= 1u8 << (idx % 8);
        match verify_inclusion_proof(&mutated_a, &proof, &final_root) {
            Err(LedgerError::InclusionRootMismatch { .. }) => leaf_1bit_flip_rejected += 1,
            Ok(_) | Err(_) => bypasses += 1,
        }
        // Attack B: flip 1 bit in os_quorum_digest.
        let mut mutated_b = ledger.entries()[idx].clone();
        mutated_b.os_quorum_digest[(idx + 13) % 32] ^= 1u8 << ((idx + 3) % 8);
        match verify_inclusion_proof(&mutated_b, &proof, &final_root) {
            Err(LedgerError::InclusionRootMismatch { .. }) => leaf_1bit_flip_rejected += 1,
            Ok(_) | Err(_) => bypasses += 1,
        }
    }
    assert_eq!(leaf_1bit_flip_rejected, 32);

    // 2) 1-bit sibling flip (20 attacks covering every depth 0..10 on two distinct indices).
    let mut sibling_1bit_flip_rejected = 0usize;
    for &idx in &[0usize, 777usize] {
        let base_proof = ledger.generate_inclusion_proof(idx as u64).expect("proof");
        assert_eq!(base_proof.audit_path.len(), 10);
        for depth in 0..10 {
            let mut tampered = base_proof.clone();
            tampered.audit_path[depth][(depth * 3) % 32] ^= 1u8 << (depth % 8);
            match verify_inclusion_proof(&ledger.entries()[idx], &tampered, &final_root) {
                Err(LedgerError::InclusionRootMismatch { .. }) => sibling_1bit_flip_rejected += 1,
                Ok(_) | Err(_) => bypasses += 1,
            }
        }
    }
    assert_eq!(sibling_1bit_flip_rejected, 20);

    // 3) Leaf-as-interior second-preimage spoof (16 attacks).
    let mut second_preimage_spoof_rejected = 0usize;
    for pair_idx in 0..16usize {
        let left_leaf = ledger.leaf_digests()[pair_idx * 2];
        let right_leaf = ledger.leaf_digests()[pair_idx * 2 + 1];
        let real_parent = hash_interior(&left_leaf, &right_leaf);

        // Attempt to craft raw leaf bytes `left || right` to mimic an interior node.
        let mut concat_children = Vec::with_capacity(64);
        concat_children.extend_from_slice(&left_leaf);
        concat_children.extend_from_slice(&right_leaf);
        let spoof_leaf_preimage = leaf_preimage(&concat_children);
        let real_node_preimage = interior_preimage(&left_leaf, &right_leaf);
        assert_eq!(spoof_leaf_preimage[0], LEAF_DOMAIN_PREFIX);
        assert_eq!(real_node_preimage[0], NODE_DOMAIN_PREFIX);
        assert_ne!(spoof_leaf_preimage.as_slice(), real_node_preimage.as_slice());

        let spoof_leaf_digest = hash_leaf_bytes(&concat_children);
        assert_ne!(spoof_leaf_digest, real_parent);

        // Try to present the spoofed leaf digest as an inclusion proof for the 2-leaf subtree root.
        let spoof_proof = MerkleInclusionProof {
            leaf_index: 0,
            tree_size: 1,
            audit_path: Vec::new(),
        };
        match verify_inclusion_proof_for_leaf_digest(&spoof_leaf_digest, &spoof_proof, &real_parent) {
            Err(LedgerError::InclusionRootMismatch { .. }) => second_preimage_spoof_rejected += 1,
            Ok(_) | Err(_) => bypasses += 1,
        }
    }
    assert_eq!(second_preimage_spoof_rejected, 16);

    // 4) History rewrite & rollback attacks (16 attacks: 8 historical rewrites + 8 rollbacks).
    let mut history_rewrite_and_rollback_rejected = 0usize;
    let rewrite_cases: [(usize, u64, u64); 8] = [
        (0, 8, 64),
        (3, 16, 128),
        (15, 32, 256),
        (31, 64, 512),
        (77, 128, 1024),
        (255, 512, 1024),
        (511, 513, 1024),
        (776, 777, 1024),
    ];
    for &(rewrite_idx, old_size, new_size) in &rewrite_cases {
        let honest_old_root = historical_roots[usize::try_from(old_size - 1).expect("fits")];
        // Build a rewritten ledger that secretly modifies `rewrite_idx` inside the historical prefix.
        let mut rewritten = MerkleReproLedger::empty();
        for i in 0..usize::try_from(new_size).expect("fits") {
            let mut entry = build_ledger_entry(i as u64);
            if i == rewrite_idx {
                entry.artifact_digest[0] ^= 0x80;
            }
            rewritten.append(entry).expect("append rewritten");
        }
        let rewritten_new_root = rewritten.root_digest();
        let forged_proof = rewritten.generate_consistency_proof(old_size).expect("rewritten consistency proof");
        match verify_consistency_proof(&honest_old_root, old_size, &rewritten_new_root, new_size, &forged_proof) {
            Err(LedgerError::ConsistencyOldRootMismatch { .. } | LedgerError::ConsistencyNewRootMismatch { .. }) => {
                history_rewrite_and_rollback_rejected += 1;
            }
            Ok(_) | Err(_) => bypasses += 1,
        }
    }
    // 8 Rollback attacks (old_size > new_size or old_size == 0).
    let rollback_cases: [(u64, u64); 8] = [
        (0, 1024),
        (0, 1),
        (2, 1),
        (16, 15),
        (64, 32),
        (512, 256),
        (1024, 1023),
        (1024, 0),
    ];
    for &(old_size, new_size) in &rollback_cases {
        let bogus_proof = MerkleConsistencyProof {
            old_size,
            new_size,
            consistency_path: Vec::new(),
        };
        match verify_consistency_proof(&final_root, old_size, &final_root, new_size, &bogus_proof) {
            Err(LedgerError::InvalidTreeSizeRange { .. }) => history_rewrite_and_rollback_rejected += 1,
            Ok(_) | Err(_) => bypasses += 1,
        }
    }
    assert_eq!(history_rewrite_and_rollback_rejected, 16);

    // 5) Split-view root forgery attacks (16 attacks: 8 diverging forks + 8 tampered path / forged new
    //    roots).
    let mut split_view_forgery_rejected = 0usize;
    let split_sizes: [(u64, u64); 8] = [
        (4, 16),
        (7, 32),
        (16, 64),
        (33, 128),
        (64, 256),
        (127, 512),
        (256, 777),
        (512, 1024),
    ];
    for &(old_size, new_size) in &split_sizes {
        let honest_old_root = historical_roots[usize::try_from(old_size - 1).expect("fits")];
        let honest_new_root = historical_roots[usize::try_from(new_size - 1).expect("fits")];
        let honest_proof = ledger.generate_consistency_proof_between(old_size, new_size).expect("honest proof");

        // Attack A: Present honest proof against a split-view forged new_root (1-bit flipped).
        let mut forged_new_root = honest_new_root;
        forged_new_root[usize::try_from(old_size % 32).expect("fits")] ^= 0x01;
        match verify_consistency_proof(&honest_old_root, old_size, &forged_new_root, new_size, &honest_proof) {
            Err(LedgerError::ConsistencyNewRootMismatch { .. }) => split_view_forgery_rejected += 1,
            Ok(_) | Err(_) => bypasses += 1,
        }

        // Attack B: Tamper with a node inside the consistency proof path.
        let mut tampered_proof = honest_proof.clone();
        assert!(!tampered_proof.consistency_path.is_empty());
        tampered_proof.consistency_path[0][0] ^= 0x04;
        match verify_consistency_proof(&honest_old_root, old_size, &honest_new_root, new_size, &tampered_proof) {
            Err(LedgerError::ConsistencyOldRootMismatch { .. } | LedgerError::ConsistencyNewRootMismatch { .. }) => {
                split_view_forgery_rejected += 1;
            }
            Ok(_) | Err(_) => bypasses += 1,
        }
    }
    assert_eq!(split_view_forgery_rejected, 16);

    let total_rejected = leaf_1bit_flip_rejected
        + sibling_1bit_flip_rejected
        + second_preimage_spoof_rejected
        + history_rewrite_and_rollback_rejected
        + split_view_forgery_rejected;
    assert_eq!(total_rejected, 100);
    assert_eq!(bypasses, 0, "ZERO adversarial bypasses allowed");

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let payload = Duel17ProofJson {
        schema: MERKLE_REPRO_LEDGER_SCHEMA_V1,
        permutations_checked,
        permutation_divergences,
        canonical_attestation_digest,
        nssa_bijections_checked,
        nssa_alpha_failures,
        quorum_subsets_checked,
        quorum_valid_admits,
        quorum_false_admits,
        quorum_false_rejects,
        ledger_entries: LEDGER_ENTRY_COUNT,
        ledger_root_digest_hex: digest_to_hex(&final_root),
        inclusion_proofs_verified,
        max_inclusion_proof_depth,
        consistency_transitions_verified,
        max_consistency_proof_nodes,
        adversarial: AdversarialAttackSummary {
            leaf_1bit_flip_rejected,
            sibling_1bit_flip_rejected,
            second_preimage_spoof_rejected,
            history_rewrite_and_rollback_rejected,
            split_view_forgery_rejected,
            total_attacks: 100,
            total_rejected,
            bypasses,
        },
        elapsed_ms,
    };

    let json = serde_json::to_string(&payload).expect("serialize DUEL_17_JSON");
    println!("DUEL_17_JSON:{json}");
}
