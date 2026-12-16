//! Commit-derivation (`mantle.vcs.commit-derivation.v1`) contract admission fixtures.

use std::collections::BTreeMap;

use crunch_source_core::COMMIT_DERIVATION_DOMAIN_V1;
use crunch_source_core::COMMIT_DERIVATION_SCHEMA_V1;
use crunch_source_core::CommitDerivationMode;
use crunch_source_core::CommitDerivationTopology;
use crunch_source_core::CommitDerivationV1;
use crunch_source_core::FodInferenceProvenance;
use crunch_source_core::MAX_COMMIT_DERIVATION_PARENTS;
use crunch_source_core::admit_commit_derivation;
use crunch_source_core::commit_derivation_id;
use crunch_source_core::is_canonical_blake3_hex;
use crunch_source_core::validate_commit_derivation;

fn hex_of(ch: char) -> String {
    ch.to_string().repeat(64)
}

fn linear_hermetic() -> CommitDerivationV1 {
    CommitDerivationV1 {
        schema_version: String::from(COMMIT_DERIVATION_SCHEMA_V1),
        parent_tree_ids: vec![hex_of('1')],
        mode: CommitDerivationMode::HermeticRecipe,
        recipe_digest: hex_of('2'),
        tool_closure_digest: hex_of('3'),
        fod_provenance: None,
    }
}

fn fod_derivation() -> CommitDerivationV1 {
    let mut sampler_params = BTreeMap::new();
    sampler_params.insert(String::from("temperature"), String::from("0.2"));
    sampler_params.insert(String::from("top_p"), String::from("0.95"));
    CommitDerivationV1 {
        schema_version: String::from(COMMIT_DERIVATION_SCHEMA_V1),
        parent_tree_ids: vec![hex_of('a')],
        mode: CommitDerivationMode::FodInference,
        recipe_digest: hex_of('b'),
        tool_closure_digest: hex_of('c'),
        fod_provenance: Some(FodInferenceProvenance {
            expected_tree_id: hex_of('d'),
            prompt_digest: hex_of('e'),
            model_weights_blake3: hex_of('f'),
            sampler_params,
            seed: 42,
        }),
    }
}

#[test]
fn commit_derivation_topologies_and_modes_admit_deterministically() {
    let mut root = linear_hermetic();
    root.parent_tree_ids.clear();
    let root_admitted = admit_commit_derivation(&root).admitted.expect("root admits");
    assert_eq!(root_admitted.topology(), CommitDerivationTopology::Root);
    assert!(is_canonical_blake3_hex(root_admitted.drv_id.as_str()));

    let linear_id_1 = commit_derivation_id(&linear_hermetic()).expect("linear hashes");
    let linear_id_2 = commit_derivation_id(&linear_hermetic()).expect("linear hashes deterministically");
    assert_eq!(linear_id_1, linear_id_2);

    let mut merge = linear_hermetic();
    merge.parent_tree_ids = vec![hex_of('1'), hex_of('4'), hex_of('a')];
    let merge_admitted = admit_commit_derivation(&merge).admitted.expect("merge admits");
    assert_eq!(merge_admitted.topology(), CommitDerivationTopology::Merge { parent_count: 3 });

    let mut pijul = linear_hermetic();
    pijul.mode = CommitDerivationMode::PijulResidual;
    let pijul_id = commit_derivation_id(&pijul).expect("pijul admits");
    assert_ne!(pijul_id, linear_id_1);

    let fod = fod_derivation();
    let fod_id = commit_derivation_id(&fod).expect("pinned fod admits");
    assert_ne!(fod_id, pijul_id);
}

#[test]
fn commit_derivation_drv_id_matches_canonical_domain_separated_framing() {
    fn ref_part(hasher: &mut blake3::Hasher, value: &[u8]) {
        let len = u64::try_from(value.len()).expect("length fits u64");
        hasher.update(&len.to_le_bytes());
        hasher.update(value);
    }
    fn ref_field(hasher: &mut blake3::Hasher, label: &str, value: &[u8]) {
        ref_part(hasher, label.as_bytes());
        ref_part(hasher, value);
    }

    let mut h = blake3::Hasher::new();
    h.update(COMMIT_DERIVATION_DOMAIN_V1);
    ref_field(&mut h, "schema_version", b"mantle.vcs.commit-derivation.v1");
    ref_field(&mut h, "parent_tree_id_count", &1u64.to_le_bytes());
    ref_field(&mut h, "parent_tree_id", hex_of('1').as_bytes());
    ref_field(&mut h, "mode", b"hermetic_recipe");
    ref_field(&mut h, "recipe_digest", hex_of('2').as_bytes());
    ref_field(&mut h, "tool_closure_digest", hex_of('3').as_bytes());
    ref_field(&mut h, "has_fod_provenance", &[0]);
    let expected = h.finalize().to_hex().to_string();

    let actual = commit_derivation_id(&linear_hermetic()).expect("linear drv_id");
    assert_eq!(actual.as_str(), expected);
}

#[test]
fn rejects_unsorted_duplicate_and_oversized_parents() {
    let mut unsorted = linear_hermetic();
    unsorted.parent_tree_ids = vec![hex_of('b'), hex_of('a')];
    let diags = validate_commit_derivation(&unsorted).expect_err("unsorted fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-parent-unsorted"));

    let mut dup = linear_hermetic();
    dup.parent_tree_ids = vec![hex_of('b'), hex_of('a'), hex_of('b')];
    let diags = validate_commit_derivation(&dup).expect_err("duplicate fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-parent-duplicate"));
    assert!(diags.iter().any(|d| d.code == "commit-derivation-parent-unsorted"));

    let mut oversized = linear_hermetic();
    oversized.parent_tree_ids = (0..=MAX_COMMIT_DERIVATION_PARENTS)
        .map(|idx| format!("{idx:064x}"))
        .collect();
    let diags = validate_commit_derivation(&oversized).expect_err("oversized fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-parent-bound"));
}

#[test]
fn rejects_unpinned_fod_uppercase_hex_and_unknown_json_fields() {
    let mut unpinned = linear_hermetic();
    unpinned.mode = CommitDerivationMode::FodInference;
    let diags = validate_commit_derivation(&unpinned).expect_err("unpinned fod fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-fod-unpinned"));

    let mut upper_expected = fod_derivation();
    upper_expected.fod_provenance.as_mut().expect("fod").expected_tree_id = hex_of('D');
    let diags = validate_commit_derivation(&upper_expected).expect_err("uppercase expected fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-fod-expected-tree-invalid"));

    let mut bad_schema = linear_hermetic();
    bad_schema.schema_version = String::from("mantle.vcs.commit-derivation.v2");
    let diags = validate_commit_derivation(&bad_schema).expect_err("bad schema fails");
    assert!(diags.iter().any(|d| d.code == "commit-derivation-schema-unsupported"));

    let unknown_field = format!(
        "{{\"schema_version\":\"mantle.vcs.commit-derivation.v1\",\"parent_tree_ids\":[],\"mode\":\"hermetic_recipe\",\"recipe_digest\":\"{}\",\"tool_closure_digest\":\"{}\",\"rogue\":1}}",
        hex_of('2'),
        hex_of('3')
    );
    assert!(serde_json::from_str::<CommitDerivationV1>(&unknown_field).is_err());
}
