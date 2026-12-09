#![forbid(unsafe_code)]

//! Focused differential corpus & honest-verdict parity tests for the Mantle 100x
//! benchmark cohort (`benchmarks/mantle-100x/`).

use std::collections::BTreeSet;

use mantle_rust_differential::fixtures;
use mantle_rust_differential_core::Digest;
use mantle_rust_differential_core::Expected;
use mantle_rust_differential_core::Identity;
use mantle_rust_differential_core::Observation;
use mantle_rust_differential_core::Status;
use mantle_rust_differential_core::Verdict;
use mantle_rust_differential_core::compare;

const CANONICAL_FIXTURE_IDS: [&str; 4] = ["chain", "wide", "proc-macro", "generated"];
const MIN_STEPS_PER_FIXTURE: usize = 23;

#[test]
fn canonical_differential_corpus_digests_and_edit_replays_are_deterministic() {
    let first_pass: Vec<_> = CANONICAL_FIXTURE_IDS
        .into_iter()
        .map(|id| fixtures::generate(id).expect("canonical fixture must generate"))
        .collect();
    let second_pass: Vec<_> = CANONICAL_FIXTURE_IDS
        .into_iter()
        .map(|id| fixtures::generate(id).expect("canonical fixture must generate deterministically"))
        .collect();

    let digest_1 = blake3::hash(&serde_json::to_vec(&first_pass).expect("corpus serializable")).to_hex();
    let digest_2 = blake3::hash(&serde_json::to_vec(&second_pass).expect("corpus serializable")).to_hex();
    assert_eq!(digest_1, digest_2, "canonical differential corpus must be byte-for-byte deterministic");

    for fixture in &first_pass {
        assert!(
            fixture.steps.len() >= MIN_STEPS_PER_FIXTURE,
            "fixture {} had {} steps, expected at least {}",
            fixture.id,
            fixture.steps.len(),
            MIN_STEPS_PER_FIXTURE,
        );
        let mut step_ids = BTreeSet::new();
        let mut has_success = false;
        let mut has_rejected = false;
        let mut reconstructed = fixtures::Snapshot::new();

        for step in &fixture.steps {
            assert!(step_ids.insert(step.id.as_str()), "duplicate step id {} in {}", step.id, fixture.id);
            for edit in &step.edits {
                assert_eq!(edit.before, reconstructed.get(&edit.path).cloned());
                match &edit.after {
                    Some(bytes) => {
                        reconstructed.insert(edit.path.clone(), bytes.clone());
                    }
                    None => {
                        reconstructed.remove(&edit.path);
                    }
                }
            }
            assert_eq!(
                reconstructed, step.snapshot,
                "edit replay failed to reconstruct postimage for {}:{}",
                fixture.id, step.id,
            );
            assert_eq!(
                fixtures::identity(&reconstructed),
                step.digest,
                "reconstructed postimage digest mismatch for {}:{}",
                fixture.id,
                step.id,
            );
            match step.expected.status {
                Status::Success => {
                    has_success = true;
                    assert!(step.expected.program_stdout.is_some());
                }
                Status::Rejected => {
                    has_rejected = true;
                    assert!(!step.expected.diagnostic_codes.is_empty());
                }
                other => panic!("unexpected fixture status {other:?} in {}:{}", fixture.id, step.id),
            }
        }
        assert!(has_success, "fixture {} must include success steps", fixture.id);
        assert!(has_rejected, "fixture {} must include rejected negative steps", fixture.id);
    }
}

#[test]
fn differential_verdict_accepts_exact_parity_and_rejects_faked_success() {
    let fixture = fixtures::generate("chain").expect("chain fixture must generate");
    let cold_step = &fixture.steps[0];
    let expected = &cold_step.expected;
    assert_eq!(expected.status, Status::Success);

    let accepted_output = Identity {
        role: "fixture-app:bin".into(),
        digest: Digest::from_slice(b"deterministic-fixture-app-binary"),
    };
    let clean_obs = Observation {
        status: Status::Success,
        units: Vec::new(),
        program_stdout: expected.program_stdout.clone(),
        program_stderr: Some(Vec::new()),
        accepted_outputs: vec![accepted_output.clone()],
        complete: true,
        teardown_complete: true,
        ice: false,
    };
    let campaign_obs = clean_obs.clone();

    assert_eq!(compare(&campaign_obs, &clean_obs, expected), Verdict::Equivalent);

    // Mutating stdout must fail closed as Mismatch (never silently Equivalent).
    let mut drifted = campaign_obs.clone();
    drifted.program_stdout = Some(b"999\n".to_vec());
    assert_eq!(compare(&drifted, &clean_obs, expected), Verdict::Mismatch);

    // Marking capture incomplete must fail closed as HarnessError.
    let mut incomplete = campaign_obs;
    incomplete.complete = false;
    assert_eq!(compare(&incomplete, &clean_obs, expected), Verdict::HarnessError);

    // A step expecting Rejection must never pass when both observations claim Success.
    let broken_expected = Expected {
        status: Status::Rejected,
        diagnostic_codes: vec!["E0425".into()],
        diagnostic_messages: vec!["cannot find value `missing_value` in this scope".into()],
        program_stdout: None,
    };
    assert_eq!(compare(&clean_obs, &clean_obs, &broken_expected), Verdict::Mismatch);
}
