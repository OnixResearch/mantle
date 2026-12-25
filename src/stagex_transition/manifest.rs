#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;

use crunch_bootstrap_core::LineageManifest;

use super::*;

pub(super) fn validate_stage0_optional_inputs(
    source_bundle_path: Option<&Path>,
    answers_path: Option<&Path>,
) -> Result<(), StagexTransitionError> {
    if source_bundle_path.is_some() == answers_path.is_some() {
        return Ok(());
    }
    Err(StagexTransitionError::InvalidInput(
        "Stage0 source bundle and answers path must be supplied together".to_string(),
    ))
}

pub(super) fn validate_transition_manifest_fields(manifest: &LineageManifest) -> Result<String, StagexTransitionError> {
    if manifest.seed.seed_bytes_len != HEX0_SEED_BYTES || manifest.seed.seed_digest.hex_value != HEX0_SEED_BLAKE3 {
        return Err(StagexTransitionError::InvalidInput(
            "transition manifest does not bind the audited 229-byte hex0 seed".to_string(),
        ));
    }
    let sources: BTreeMap<&str, &str> = manifest
        .source_artifacts
        .iter()
        .map(|source| (source.id.as_str(), source.digest.hex_value.as_str()))
        .collect();
    require_manifest_digest(&sources, "hex0-source", HEX0_SOURCE_BLAKE3)?;
    require_manifest_digest(&sources, "kaem-minimal-source", KAEM_SOURCE_BLAKE3)?;
    require_manifest_digest(&sources, "kaem-smoke-script", EMPTY_KAEM_SMOKE_SOURCE_BLAKE3)?;
    require_manifest_digest(
        &sources,
        "stage0-source-bundle",
        crate::stagex_sources::STAGEX_SOURCE_BUNDLE_MANIFEST_BLAKE3,
    )?;
    for (artifact_id, digest_blake3) in crate::stagex_sources::expected_stagex_source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    require_manifest_digest(&sources, "stage0-amd64-answers", crate::stagex_stage0_full::STAGE0_ANSWERS_BLAKE3)?;
    require_manifest_digest(&sources, "stage0-after-script", EMPTY_KAEM_SMOKE_SOURCE_BLAKE3)?;
    for (artifact_id, digest_blake3) in crate::stagex_mes_sources::expected_mes_source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tinycc::tinycc_source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    let (tinycc27_source_id, tinycc27_source_blake3) = crate::stagex_tinycc27::source_artifact_digest();
    require_manifest_digest(&sources, tinycc27_source_id, tinycc27_source_blake3)?;
    for (artifact_id, digest_blake3) in crate::stagex_make::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    let (gnu_patch_source_id, gnu_patch_source_blake3) = crate::stagex_gnu_patch::source_artifact_digest();
    require_manifest_digest(&sources, gnu_patch_source_id, gnu_patch_source_blake3)?;
    for (artifact_id, digest_blake3) in crate::stagex_gzip::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tar::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_sed::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_bzip2::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_coreutils::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_oyacc::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_bash::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tcc_musl_prep::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_musl::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tcc_musl::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_musl::pass2_source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tcc_musl_v2::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_tcc_selfhost::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_musl_native::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_m4::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_diffutils::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_grep::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_gawk::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    for (artifact_id, digest_blake3) in crate::stagex_bison::source_artifact_digests() {
        require_manifest_digest(&sources, artifact_id, digest_blake3)?;
    }
    let generated: BTreeMap<&str, &str> = manifest
        .generated_artifacts
        .iter()
        .map(|artifact| (artifact.id.as_str(), artifact.digest.hex_value.as_str()))
        .collect();
    require_manifest_digest(&generated, "hex0-reproduced", HEX0_SEED_BLAKE3)?;
    require_manifest_digest(&generated, "kaem-0", KAEM_OUTPUT_BLAKE3)?;
    for expected in crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES {
        if expected.artifact_id == "stage0-hex0-copy" {
            continue;
        }
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "mes-m2", crate::stagex_mes::MES_M2_BLAKE3)?;
    require_manifest_digest(&generated, "mes", crate::stagex_mes::MES_M2_BLAKE3)?;
    for expected in crate::stagex_mes_lib::MES_RUNTIME_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_tinycc::TINYCC_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_tinycc27::TINYCC27_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_make::MAKE_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_gnu_patch::GNU_PATCH_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_gzip::GZIP_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_tar::TAR_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_sed::SED_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "bzip2-configured-source",
        crate::stagex_bzip2::BZIP2_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_bzip2::BZIP2_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "coreutils-configured-source",
        crate::stagex_coreutils::COREUTILS_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_coreutils::COREUTILS_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "oyacc-configured-source",
        crate::stagex_oyacc::OYACC_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_oyacc::OYACC_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "bash-configured-source", crate::stagex_bash::BASH_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_bash::BASH_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "tcc-musl-prep-configured-source",
        crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "musl-configured-source", crate::stagex_musl::MUSL_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_musl::MUSL_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "tcc-musl-configured-source",
        crate::stagex_tcc_musl::TCC_MUSL_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_tcc_musl::TCC_MUSL_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "musl-pass2-configured-source",
        crate::stagex_musl::MUSL_PASS2_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_musl::MUSL_PASS2_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "tcc-musl-v2-configured-source",
        crate::stagex_tcc_musl_v2::CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_tcc_musl_v2::EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    for expected in crate::stagex_tcc_selfhost::EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "musl-native-configured-source",
        crate::stagex_musl_native::CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_musl_native::EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "m4-configured-source", crate::stagex_m4::M4_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_m4::M4_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "diffutils-configured-source",
        crate::stagex_diffutils::DIFFUTILS_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_diffutils::DIFFUTILS_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "grep-configured-source", crate::stagex_grep::GREP_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_grep::GREP_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "gawk-configured-source", crate::stagex_gawk::GAWK_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_gawk::GAWK_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        "bison-configured-source",
        crate::stagex_bison::BISON_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_bison::BISON_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(&generated, "flex-configured-source", crate::stagex_flex::FLEX_CONFIGURED_SOURCE_BLAKE3)?;
    for expected in crate::stagex_flex::FLEX_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    require_manifest_digest(
        &generated,
        crate::stagex_bash_full::BASH_FULL_GENERATOR_ARTIFACT_ID,
        crate::stagex_bash_full::BASH_FULL_GENERATOR_BLAKE3,
    )?;
    require_manifest_digest(
        &generated,
        crate::stagex_bash_full::BASH_FULL_GENERATED_TREE_ARTIFACT_ID,
        crate::stagex_bash_full::BASH_FULL_GENERATED_TREE_BLAKE3,
    )?;
    require_manifest_digest(
        &generated,
        crate::stagex_bash_full::BASH_FULL_CONFIGURED_SOURCE_ARTIFACT_ID,
        crate::stagex_bash_full::BASH_FULL_CONFIGURED_SOURCE_BLAKE3,
    )?;
    for expected in crate::stagex_bash_full::BASH_FULL_EXPECTED_OUTPUTS {
        require_manifest_digest(&generated, expected.artifact_id, expected.digest_blake3)?;
    }
    let patches: BTreeMap<&str, &str> =
        manifest.patches.iter().map(|patch| (patch.id.as_str(), patch.digest.hex_value.as_str())).collect();
    require_manifest_digest(&patches, "tinycc-0.9.27-stagex-patch", crate::stagex_tinycc27::TINYCC27_PATCH_BLAKE3)?;
    require_manifest_digest(&patches, "make-3.82-stagex-patch", crate::stagex_make::MAKE_PATCH_BLAKE3)?;
    let assumption_ids: BTreeSet<&str> = manifest.environment_assumptions.iter().map(|item| item.id.as_str()).collect();
    if !assumption_ids.contains("linux-kernel") || !assumption_ids.contains("mantle-orchestrator") {
        return Err(StagexTransitionError::InvalidInput(
            "transition manifest omits kernel or orchestrator assumptions".to_string(),
        ));
    }
    Ok(crate::stagex_sources::STAGEX_SOURCE_BUNDLE_MANIFEST_BLAKE3.to_string())
}

fn require_manifest_digest(
    entries: &BTreeMap<&str, &str>,
    id: &str,
    expected_digest: &str,
) -> Result<(), StagexTransitionError> {
    if entries.get(id).copied() == Some(expected_digest) {
        return Ok(());
    }
    Err(StagexTransitionError::InvalidInput(format!(
        "transition manifest has missing or substituted digest for {id}"
    )))
}

pub(super) fn update_length_bound_bytes(
    hasher: &mut blake3::Hasher,
    bytes: &[u8],
) -> Result<(), StagexTransitionError> {
    let length = u64::try_from(bytes.len())
        .map_err(|_| StagexTransitionError::InvalidInput("source length exceeds u64".to_string()))?;
    hasher.update(&length.to_le_bytes());
    hasher.update(bytes);
    Ok(())
}
