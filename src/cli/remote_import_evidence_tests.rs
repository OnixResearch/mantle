#![forbid(unsafe_code)]

use super::*;

/// Build one imported remote output with the given evidence fields.
fn output(logical_path: &str, signing_key_id: &str, attestation_digest: &str) -> remote_build::RemoteImportedOutput {
    remote_build::RemoteImportedOutput {
        name: "out".to_string(),
        logical_path: logical_path.to_string(),
        path_info_signing_key_id: signing_key_id.to_string(),
        artifact_attestation_digest_blake3: attestation_digest.to_string(),
        artifact_attestation_path: "/tmp/attestation.json".to_string(),
    }
}

#[test]
fn a_fully_evidenced_output_passes_the_predicate() {
    assert!(is_evidenced_remote_output(&output("/mantle/store/aaa", "outer-key", "digest")));
}

#[test]
fn an_output_missing_any_evidence_field_fails_the_predicate() {
    assert!(!is_evidenced_remote_output(&output("", "outer-key", "digest")));
    assert!(!is_evidenced_remote_output(&output("/mantle/store/aaa", "", "digest")));
    assert!(!is_evidenced_remote_output(&output("/mantle/store/aaa", "outer-key", "")));
}

#[test]
fn missing_requested_remote_outputs_are_rejected() {
    let report = remote_build::RemoteClientBuildReport {
        schema: "mantle-remote-client-build-report-v1".to_string(),
        builder: "local-builder".to_string(),
        store_prefix: "/mantle/store".to_string(),
        priority_decisions: Vec::new(),
        imported: Vec::new(),
    };
    let plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Build).unwrap();
    assert!(classify_remote_build_imports(&report, &plan, 1).is_err());
}
