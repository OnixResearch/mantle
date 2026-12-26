#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use super::plan::additional_mes_stage0_planned_executables;
use super::plan::binutils_component_authorizations;
use super::plan::planned_binutils_executables;
use super::*;
use crate::protected_exec::ProtectedSeccompAuditEvent;

#[derive(Debug, Clone, Copy)]
pub(super) struct TransitionAuditReports<'a> {
    pub(super) stage0_full: Option<&'a crate::stagex_stage0_full::Stage0FullInventoryReport>,
    pub(super) mes_m2: Option<&'a crate::stagex_mes::MesM2InventoryReport>,
    pub(super) mes_runtime: Option<&'a crate::stagex_mes_lib::MesRuntimeInventoryReport>,
    pub(super) tinycc_runtime: Option<&'a crate::stagex_tinycc::TccMesInventoryReport>,
    pub(super) tinycc27_runtime: Option<&'a crate::stagex_tinycc27::Tinycc27InventoryReport>,
    pub(super) make_runtime: Option<&'a crate::stagex_make::MakeInventoryReport>,
    pub(super) gnu_patch_runtime: Option<&'a crate::stagex_gnu_patch::GnuPatchInventoryReport>,
    pub(super) gzip_runtime: Option<&'a crate::stagex_gzip::GzipInventoryReport>,
    pub(super) tar_runtime: Option<&'a crate::stagex_tar::TarInventoryReport>,
    pub(super) sed_runtime: Option<&'a crate::stagex_sed::SedInventoryReport>,
    pub(super) bzip2_runtime: Option<&'a crate::stagex_bzip2::Bzip2InventoryReport>,
    pub(super) coreutils_runtime: Option<&'a crate::stagex_coreutils::CoreutilsInventoryReport>,
    pub(super) oyacc_runtime: Option<&'a crate::stagex_oyacc::OyaccInventoryReport>,
    pub(super) bash_runtime: Option<&'a crate::stagex_bash::BashInventoryReport>,
    pub(super) tcc_musl_prep_runtime: Option<&'a crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport>,
    pub(super) musl_runtime: Option<&'a crate::stagex_musl::MuslInventoryReport>,
    pub(super) tcc_musl_runtime: Option<&'a crate::stagex_tcc_musl::TccMuslInventoryReport>,
    pub(super) musl_pass2_runtime: Option<&'a crate::stagex_musl::MuslInventoryReport>,
    pub(super) tcc_musl_v2_runtime: Option<&'a crate::stagex_tcc_musl_v2::InventoryReport>,
    pub(super) tcc_selfhost_runtime: Option<&'a crate::stagex_tcc_selfhost::InventoryReport>,
    pub(super) musl_native_runtime: Option<&'a crate::stagex_musl_native::InventoryReport>,
    pub(super) m4_runtime: Option<&'a crate::stagex_m4::M4InventoryReport>,
    pub(super) diffutils_runtime: Option<&'a crate::stagex_diffutils::DiffutilsInventoryReport>,
    pub(super) grep_runtime: Option<&'a crate::stagex_grep::GrepInventoryReport>,
    pub(super) gawk_runtime: Option<&'a crate::stagex_gawk::GawkInventoryReport>,
    pub(super) bison_runtime: Option<&'a crate::stagex_bison::BisonInventoryReport>,
    pub(super) flex_runtime: Option<&'a crate::stagex_flex::FlexInventoryReport>,
    pub(super) bash_full_runtime: Option<&'a crate::stagex_bash_full::BashFullInventoryReport>,
    pub(super) binutils_runtime: Option<&'a crate::stagex_binutils::BinutilsInventoryReport>,
    pub(super) binutils_event_count: Option<usize>,
}

struct LateStageAuditSlices<'a> {
    m4: &'a [ProtectedSeccompAuditEvent],
    diffutils: &'a [ProtectedSeccompAuditEvent],
    grep: &'a [ProtectedSeccompAuditEvent],
    gawk: &'a [ProtectedSeccompAuditEvent],
    bison: &'a [ProtectedSeccompAuditEvent],
    flex: &'a [ProtectedSeccompAuditEvent],
    bash_full: &'a [ProtectedSeccompAuditEvent],
    binutils: &'a [ProtectedSeccompAuditEvent],
}

struct MidStageAuditSlices<'a> {
    bash: &'a [ProtectedSeccompAuditEvent],
    tcc_musl_prep: &'a [ProtectedSeccompAuditEvent],
    musl: &'a [ProtectedSeccompAuditEvent],
    tcc_musl: &'a [ProtectedSeccompAuditEvent],
    musl_pass2: &'a [ProtectedSeccompAuditEvent],
    tcc_musl_v2: &'a [ProtectedSeccompAuditEvent],
    tcc_selfhost: &'a [ProtectedSeccompAuditEvent],
    musl_native: &'a [ProtectedSeccompAuditEvent],
}

struct EarlyStageAuditSlices<'a> {
    before_make: &'a [ProtectedSeccompAuditEvent],
    make: &'a [ProtectedSeccompAuditEvent],
    gnu_patch: &'a [ProtectedSeccompAuditEvent],
    gzip: &'a [ProtectedSeccompAuditEvent],
    tar: &'a [ProtectedSeccompAuditEvent],
    sed: &'a [ProtectedSeccompAuditEvent],
    bzip2: &'a [ProtectedSeccompAuditEvent],
    coreutils: &'a [ProtectedSeccompAuditEvent],
    oyacc: &'a [ProtectedSeccompAuditEvent],
}

pub(super) fn validate_transition_audit(
    staged: &StagedTransitionPaths,
    reports: TransitionAuditReports<'_>,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected = transition_expected_audit_events(staged);
    if events.len() < EXPECTED_AUDIT_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "expected at least {EXPECTED_AUDIT_EVENT_COUNT} events, observed {}",
            events.len()
        )));
    }
    for (event, expected_event) in events.iter().take(EXPECTED_AUDIT_EVENT_COUNT).zip(expected.iter()) {
        validate_audit_event(event, expected_event)?;
    }
    let Some(stage0) = reports.stage0_full else {
        if has_only_empty_post_stage0_reports(&reports) && events.len() == EXPECTED_AUDIT_EVENT_COUNT {
            return Ok(());
        }
        return Err(StagexTransitionError::Audit(format!(
            "expected {EXPECTED_AUDIT_EVENT_COUNT} transition events without Stage0, Mes, or TinyCC; observed {}",
            events.len()
        )));
    };
    const STAGE0_PARENT_EVENT_COUNT: usize = 1;
    let mini_command_count = usize::try_from(stage0.mini.command_count)
        .map_err(|_| StagexTransitionError::Audit("Stage0 command count does not fit usize".to_string()))?;
    let mini_event_count = mini_command_count
        .checked_add(STAGE0_PARENT_EVENT_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("Stage0 mini event count overflow".to_string()))?;
    let stage0_events = &events[EXPECTED_AUDIT_EVENT_COUNT..];
    if stage0_events.len() < mini_event_count {
        return Err(StagexTransitionError::Audit(format!(
            "expected at least {mini_event_count} mini Stage0 events, observed {}",
            stage0_events.len()
        )));
    }
    validate_stage0_audit(staged, &stage0.mini, &stage0_events[..mini_event_count])?;
    let after_mini = &stage0_events[mini_event_count..];
    let (before_late, late) = split_late_stage_audit_slices(&reports, after_mini)?;
    let (before_mid, mid) = split_mid_stage_audit_slices(&reports, before_late)?;
    let early = split_early_stage_audit_slices(&reports, before_mid)?;
    validate_predecessor_audits(stage0, &reports, early.before_make)?;
    validate_archive_and_text_audits(&reports, &early)?;
    validate_coreutils_oyacc_bash_audits(&reports, &early, &mid)?;
    validate_musl_bootstrap_audits(&reports, &mid)?;
    validate_selfhost_musl_audits(&reports, &mid)?;
    validate_m4_and_diffutils_audits(&reports, &late)?;
    validate_parser_and_text_gnu_audits(&reports, &late)?;
    validate_shell_and_binutils_audits(&reports, &late)
}

fn has_only_empty_post_stage0_reports(reports: &TransitionAuditReports<'_>) -> bool {
    reports.mes_m2.is_none()
        && reports.mes_runtime.is_none()
        && reports.tinycc_runtime.is_none()
        && reports.tinycc27_runtime.is_none()
        && reports.make_runtime.is_none()
        && reports.gnu_patch_runtime.is_none()
        && reports.gzip_runtime.is_none()
        && reports.tar_runtime.is_none()
        && reports.sed_runtime.is_none()
        && reports.bzip2_runtime.is_none()
        && reports.coreutils_runtime.is_none()
        && reports.oyacc_runtime.is_none()
        && reports.bash_runtime.is_none()
        && reports.tcc_musl_prep_runtime.is_none()
        && reports.musl_runtime.is_none()
        && reports.tcc_musl_runtime.is_none()
        && reports.musl_pass2_runtime.is_none()
        && reports.tcc_musl_v2_runtime.is_none()
        && reports.tcc_selfhost_runtime.is_none()
        && reports.musl_native_runtime.is_none()
        && reports.m4_runtime.is_none()
        && reports.diffutils_runtime.is_none()
        && reports.grep_runtime.is_none()
        && reports.gawk_runtime.is_none()
        && reports.bison_runtime.is_none()
        && reports.flex_runtime.is_none()
        && reports.bash_full_runtime.is_none()
        && reports.binutils_runtime.is_none()
        && reports.binutils_event_count.is_none()
}

fn split_late_stage_audit_slices<'a>(
    reports: &TransitionAuditReports<'_>,
    after_mini: &'a [ProtectedSeccompAuditEvent],
) -> Result<(&'a [ProtectedSeccompAuditEvent], LateStageAuditSlices<'a>), StagexTransitionError> {
    let (before_binutils, binutils) =
        split_binutils_audit_suffix(reports.binutils_runtime, reports.binutils_event_count, after_mini)?;
    let (before_bash_full, bash_full) = split_optional_audit_suffix(
        reports.bash_full_runtime,
        before_binutils,
        "full Bash",
        bash_full_expected_event_count,
    )?;
    let (before_flex, flex) =
        split_optional_audit_suffix(reports.flex_runtime, before_bash_full, "GNU Flex", flex_expected_event_count)?;
    let (before_bison, bison) =
        split_optional_audit_suffix(reports.bison_runtime, before_flex, "GNU Bison", bison_expected_event_count)?;
    let (before_gawk, gawk) =
        split_optional_audit_suffix(reports.gawk_runtime, before_bison, "GNU Gawk", gawk_expected_event_count)?;
    let (before_grep, grep) =
        split_optional_audit_suffix(reports.grep_runtime, before_gawk, "GNU grep", grep_expected_event_count)?;
    let (before_diffutils, diffutils) = split_optional_audit_suffix(
        reports.diffutils_runtime,
        before_grep,
        "GNU diffutils",
        diffutils_expected_event_count,
    )?;
    let (before_m4, m4) =
        split_optional_audit_suffix(reports.m4_runtime, before_diffutils, "GNU M4", m4_expected_event_count)?;
    assert!(before_m4.len() <= after_mini.len());
    assert!(binutils.len() <= after_mini.len());
    Ok((before_m4, LateStageAuditSlices {
        m4,
        diffutils,
        grep,
        gawk,
        bison,
        flex,
        bash_full,
        binutils,
    }))
}

fn split_mid_stage_audit_slices<'a>(
    reports: &TransitionAuditReports<'_>,
    before_m4: &'a [ProtectedSeccompAuditEvent],
) -> Result<(&'a [ProtectedSeccompAuditEvent], MidStageAuditSlices<'a>), StagexTransitionError> {
    let (before_musl_native, musl_native) = split_optional_audit_suffix(
        reports.musl_native_runtime,
        before_m4,
        "native musl",
        musl_native_expected_event_count,
    )?;
    let (before_tcc_selfhost, tcc_selfhost) = split_optional_audit_suffix(
        reports.tcc_selfhost_runtime,
        before_musl_native,
        "TinyCC self-host",
        tcc_selfhost_expected_event_count,
    )?;
    let (before_tcc_musl_v2, tcc_musl_v2) = split_optional_audit_suffix(
        reports.tcc_musl_v2_runtime,
        before_tcc_selfhost,
        "TinyCC musl-v2",
        tcc_musl_v2_expected_event_count,
    )?;
    let (before_musl_pass2, musl_pass2) =
        split_optional_audit_suffix(reports.musl_pass2_runtime, before_tcc_musl_v2, "musl", musl_expected_event_count)?;
    let (before_tcc_musl, tcc_musl) = split_optional_audit_suffix(
        reports.tcc_musl_runtime,
        before_musl_pass2,
        "musl-linked TinyCC",
        tcc_musl_expected_event_count,
    )?;
    let (before_musl, musl) =
        split_optional_audit_suffix(reports.musl_runtime, before_tcc_musl, "musl", musl_expected_event_count)?;
    let (before_tcc_musl_prep, tcc_musl_prep) = split_optional_audit_suffix(
        reports.tcc_musl_prep_runtime,
        before_musl,
        "TinyCC musl-prep",
        tcc_musl_prep_expected_event_count,
    )?;
    let (before_bash, bash) =
        split_optional_audit_suffix(reports.bash_runtime, before_tcc_musl_prep, "bash", bash_expected_event_count)?;
    assert!(before_bash.len() <= before_m4.len());
    assert!(musl_native.len() <= before_m4.len());
    Ok((before_bash, MidStageAuditSlices {
        bash,
        tcc_musl_prep,
        musl,
        tcc_musl,
        musl_pass2,
        tcc_musl_v2,
        tcc_selfhost,
        musl_native,
    }))
}

fn split_early_stage_audit_slices<'a>(
    reports: &TransitionAuditReports<'_>,
    before_bash: &'a [ProtectedSeccompAuditEvent],
) -> Result<EarlyStageAuditSlices<'a>, StagexTransitionError> {
    let (before_oyacc, oyacc) =
        split_optional_audit_suffix(reports.oyacc_runtime, before_bash, "oyacc", oyacc_expected_event_count)?;
    let (before_coreutils, coreutils) = split_optional_audit_suffix(
        reports.coreutils_runtime,
        before_oyacc,
        "coreutils",
        coreutils_expected_event_count,
    )?;
    let (before_bzip2, bzip2) =
        split_optional_audit_suffix(reports.bzip2_runtime, before_coreutils, "bzip2", bzip2_expected_event_count)?;
    let (before_sed, sed) =
        split_optional_audit_suffix(reports.sed_runtime, before_bzip2, "GNU sed", sed_expected_event_count)?;
    let (before_tar, tar) =
        split_optional_audit_suffix(reports.tar_runtime, before_sed, "GNU tar", tar_expected_event_count)?;
    let (before_gzip, gzip) =
        split_optional_audit_suffix(reports.gzip_runtime, before_tar, "gzip", gzip_expected_event_count)?;
    let (before_gnu_patch, gnu_patch) = split_optional_audit_suffix(
        reports.gnu_patch_runtime,
        before_gzip,
        "GNU patch",
        gnu_patch_expected_event_count,
    )?;
    let (before_make, make) =
        split_optional_audit_suffix(reports.make_runtime, before_gnu_patch, "GNU Make", make_expected_event_count)?;
    assert!(before_make.len() <= before_bash.len());
    assert!(make.len() <= before_bash.len());
    Ok(EarlyStageAuditSlices {
        before_make,
        make,
        gnu_patch,
        gzip,
        tar,
        sed,
        bzip2,
        coreutils,
        oyacc,
    })
}

fn validate_predecessor_audits(
    stage0: &crate::stagex_stage0_full::Stage0FullInventoryReport,
    reports: &TransitionAuditReports<'_>,
    before_make: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    match (reports.mes_m2, reports.mes_runtime, reports.tinycc_runtime, reports.tinycc27_runtime) {
        (Some(mes_report), Some(runtime_report), Some(tinycc_report), tinycc27_report) => {
            validate_mes_and_tinycc_suffix(
                MesTinyccReports {
                    stage0,
                    mes_m2: mes_report,
                    mes_runtime: runtime_report,
                    tinycc: tinycc_report,
                    tinycc27: tinycc27_report,
                },
                before_make,
            )
        }
        (Some(mes_report), Some(runtime_report), None, None) => {
            let runtime_event_count = mes_runtime_event_count(runtime_report)?;
            let runtime_start = before_make.len().checked_sub(runtime_event_count).ok_or_else(|| {
                StagexTransitionError::Audit(format!(
                    "expected {runtime_event_count} trailing Mes runtime events, observed {}",
                    before_make.len()
                ))
            })?;
            let before_runtime = &before_make[..runtime_start];
            let mes_event_count = mes_m2_event_count(mes_report)?;
            let mes_start = before_runtime
                .len()
                .checked_sub(mes_event_count)
                .ok_or_else(|| StagexTransitionError::Audit("Mes event suffix exceeds audit".to_string()))?;
            validate_stage0_full_audit(stage0, &before_runtime[..mes_start])?;
            validate_mes_m2_audit(stage0, mes_report, &before_runtime[mes_start..])?;
            validate_mes_runtime_audit(stage0, mes_report, runtime_report, &before_make[runtime_start..])
        }
        (Some(mes_report), None, None, None) => {
            let mes_event_count = mes_m2_event_count(mes_report)?;
            let mes_start = before_make
                .len()
                .checked_sub(mes_event_count)
                .ok_or_else(|| StagexTransitionError::Audit("Mes event suffix exceeds audit".to_string()))?;
            validate_stage0_full_audit(stage0, &before_make[..mes_start])?;
            validate_mes_m2_audit(stage0, mes_report, &before_make[mes_start..])
        }
        (None, None, None, None) => validate_stage0_full_audit(stage0, before_make),
        _ => Err(StagexTransitionError::Audit(
            "Mes, TinyCC, or TinyCC 0.9.27 report exists without its predecessor report".to_string(),
        )),
    }
}

fn validate_archive_and_text_audits(
    reports: &TransitionAuditReports<'_>,
    early: &EarlyStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (reports.make_runtime, reports.tinycc27_runtime) {
        (Some(make), Some(tinycc27)) => validate_make_audit(tinycc27, make, early.make)?,
        (None, _) if early.make.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU Make report or events exist without TinyCC 0.9.27 authority".to_string(),
            ));
        }
    }
    match (reports.gnu_patch_runtime, reports.tinycc27_runtime, reports.make_runtime) {
        (Some(patch), Some(tinycc27), Some(_)) => validate_gnu_patch_audit(tinycc27, patch, early.gnu_patch)?,
        (None, _, _) if early.gnu_patch.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU patch report or events exist without TinyCC 0.9.27 and GNU Make authority".to_string(),
            ));
        }
    }
    match (reports.gzip_runtime, reports.tinycc27_runtime, reports.gnu_patch_runtime) {
        (Some(gzip), Some(tinycc27), Some(_)) => validate_gzip_audit(tinycc27, gzip, early.gzip)?,
        (None, _, _) if early.gzip.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "gzip report or events exist without TinyCC 0.9.27 and GNU patch authority".to_string(),
            ));
        }
    }
    match (reports.tar_runtime, reports.tinycc27_runtime, reports.gzip_runtime) {
        (Some(tar), Some(tinycc27), Some(_)) => validate_tar_audit(tinycc27, tar, early.tar)?,
        (None, _, _) if early.tar.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU tar report or events exist without TinyCC 0.9.27 and gzip authority".to_string(),
            ));
        }
    }
    match (reports.sed_runtime, reports.tinycc27_runtime, reports.tar_runtime) {
        (Some(sed), Some(tinycc27), Some(_)) => validate_sed_audit(tinycc27, sed, early.sed)?,
        (None, _, _) if early.sed.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU sed report or events exist without TinyCC 0.9.27 and GNU tar authority".to_string(),
            ));
        }
    }
    match (reports.bzip2_runtime, reports.tinycc27_runtime, reports.sed_runtime) {
        (Some(bzip2), Some(tinycc27), Some(sed)) => validate_bzip2_audit(tinycc27, sed, bzip2, early.bzip2)?,
        (None, _, _) if early.bzip2.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "bzip2 report or events exist without TinyCC 0.9.27 and GNU sed authority".to_string(),
            ));
        }
    }
    if reports.make_runtime.is_none() {
        assert!(early.make.is_empty());
    }
    if reports.bzip2_runtime.is_none() {
        assert!(early.bzip2.is_empty());
    }
    Ok(())
}

fn validate_coreutils_oyacc_bash_audits(
    reports: &TransitionAuditReports<'_>,
    early: &EarlyStageAuditSlices<'_>,
    mid: &MidStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (
        reports.coreutils_runtime,
        reports.tinycc27_runtime,
        reports.gnu_patch_runtime,
        reports.bzip2_runtime,
    ) {
        (Some(coreutils), Some(tinycc27), Some(patch), Some(_)) => {
            validate_coreutils_audit(tinycc27, patch, coreutils, early.coreutils)?;
        }
        (None, _, _, _) if early.coreutils.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "coreutils report or events exist without TinyCC 0.9.27, GNU patch, and bzip2 authority".to_string(),
            ));
        }
    }
    match (
        reports.oyacc_runtime,
        reports.tinycc27_runtime,
        reports.gnu_patch_runtime,
        reports.coreutils_runtime,
    ) {
        (Some(oyacc), Some(tinycc27), Some(patch), Some(_)) => {
            validate_oyacc_audit(tinycc27, patch, oyacc, early.oyacc)?;
        }
        (None, _, _, _) if early.oyacc.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "oyacc report or events exist without TinyCC 0.9.27, GNU patch, and coreutils authority".to_string(),
            ));
        }
    }
    match (reports.bash_runtime, reports.tinycc27_runtime, reports.oyacc_runtime) {
        (Some(bash), Some(tinycc27), Some(_)) => validate_bash_audit(tinycc27, bash, mid.bash)?,
        (None, _, _) if mid.bash.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "bash report or events exist without TinyCC 0.9.27 and oyacc authority".to_string(),
            ));
        }
    }
    if reports.coreutils_runtime.is_none() {
        assert!(early.coreutils.is_empty());
    }
    if reports.bash_runtime.is_none() {
        assert!(mid.bash.is_empty());
    }
    Ok(())
}

fn validate_musl_bootstrap_audits(
    reports: &TransitionAuditReports<'_>,
    mid: &MidStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (reports.tcc_musl_prep_runtime, reports.tinycc27_runtime, reports.bash_runtime) {
        (Some(prep), Some(tinycc27), Some(_)) => {
            validate_tcc_musl_prep_audit(tinycc27, prep, mid.tcc_musl_prep)?;
        }
        (None, _, _) if mid.tcc_musl_prep.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "TinyCC musl-prep report or events exist without TinyCC 0.9.27 and bash authority".to_string(),
            ));
        }
    }
    match (reports.musl_runtime, reports.tcc_musl_prep_runtime) {
        (Some(musl), Some(prep)) => validate_musl_audit(prep, musl, mid.musl)?,
        (None, _) if mid.musl.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "musl report or events exist without TinyCC musl-prep authority".to_string(),
            ));
        }
    }
    match (reports.tcc_musl_runtime, reports.tcc_musl_prep_runtime, reports.musl_runtime) {
        (Some(tcc_musl), Some(prep), Some(_)) => validate_tcc_musl_audit(prep, tcc_musl, mid.tcc_musl)?,
        (None, _, _) if mid.tcc_musl.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "musl-linked TinyCC report or events exist without musl-prep and musl authority".to_string(),
            ));
        }
    }
    if reports.tcc_musl_prep_runtime.is_none() {
        assert!(mid.tcc_musl_prep.is_empty());
    }
    if reports.tcc_musl_runtime.is_none() {
        assert!(mid.tcc_musl.is_empty());
    }
    Ok(())
}

fn validate_selfhost_musl_audits(
    reports: &TransitionAuditReports<'_>,
    mid: &MidStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (reports.musl_pass2_runtime, reports.tcc_musl_runtime) {
        (Some(musl_pass2), Some(tcc_musl)) => validate_musl_pass2_audit(tcc_musl, musl_pass2, mid.musl_pass2)?,
        (None, _) if mid.musl_pass2.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "second-musl report or events exist without musl-linked TinyCC authority".to_string(),
            ));
        }
    }
    match (reports.tcc_musl_v2_runtime, reports.tinycc_runtime) {
        (Some(v2), Some(tinycc)) => validate_tcc_musl_v2_audit(tinycc, v2, mid.tcc_musl_v2)?,
        (None, _) if mid.tcc_musl_v2.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "TinyCC musl-v2 report or events exist without TinyCC 0.9.26 authority".to_string(),
            ));
        }
    }
    match (reports.tcc_selfhost_runtime, reports.tcc_musl_v2_runtime, reports.tinycc_runtime) {
        (Some(selfhost), Some(v2), Some(tinycc)) => {
            validate_tcc_selfhost_audit(v2, tinycc, selfhost, mid.tcc_selfhost)?;
        }
        (None, _, _) if mid.tcc_selfhost.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "TinyCC self-host report or events exist without TinyCC musl-v2 authority".to_string(),
            ));
        }
    }
    match (reports.musl_native_runtime, reports.tcc_selfhost_runtime, reports.tcc_musl_v2_runtime) {
        (Some(native), Some(selfhost), Some(v2)) => {
            validate_musl_native_audit(selfhost, v2, native, mid.musl_native)?;
        }
        (None, _, _) if mid.musl_native.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "native musl report or events exist without self-hosted TinyCC and TinyCC musl-v2 authority"
                    .to_string(),
            ));
        }
    }
    if reports.musl_pass2_runtime.is_none() {
        assert!(mid.musl_pass2.is_empty());
    }
    if reports.musl_native_runtime.is_none() {
        assert!(mid.musl_native.is_empty());
    }
    Ok(())
}

fn validate_m4_and_diffutils_audits(
    reports: &TransitionAuditReports<'_>,
    late: &LateStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (reports.m4_runtime, reports.tcc_musl_v2_runtime, reports.musl_native_runtime) {
        (Some(m4), Some(v2), Some(_)) => validate_m4_audit(v2, m4, late.m4)?,
        (None, _, _) if late.m4.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU M4 report or events exist without TinyCC musl-v2 and native musl authority".to_string(),
            ));
        }
    }
    match (reports.diffutils_runtime, reports.tcc_musl_v2_runtime, reports.m4_runtime) {
        (Some(diffutils), Some(v2), Some(_)) => validate_diffutils_audit(v2, diffutils, late.diffutils)?,
        (None, _, _) if late.diffutils.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU diffutils report or events exist without TinyCC musl-v2 and protected GNU M4 completion"
                    .to_string(),
            ));
        }
    }
    if reports.m4_runtime.is_none() {
        assert!(late.m4.is_empty());
    }
    if reports.diffutils_runtime.is_none() {
        assert!(late.diffutils.is_empty());
    }
    Ok(())
}

fn validate_parser_and_text_gnu_audits(
    reports: &TransitionAuditReports<'_>,
    late: &LateStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (
        reports.grep_runtime,
        reports.tcc_musl_v2_runtime,
        reports.musl_native_runtime,
        reports.diffutils_runtime,
    ) {
        (Some(grep), Some(v2), Some(_), Some(_)) => validate_grep_audit(v2, grep, late.grep)?,
        (None, _, _, _) if late.grep.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU grep report or events exist without TinyCC musl-v2, native musl, and protected GNU diffutils completion"
                    .to_string(),
            ));
        }
    }
    match (reports.gawk_runtime, reports.tcc_musl_v2_runtime, reports.musl_native_runtime, reports.grep_runtime) {
        (Some(gawk), Some(v2), Some(_), Some(_)) => validate_gawk_audit(v2, gawk, late.gawk)?,
        (None, _, _, _) if late.gawk.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU Gawk report or events exist without TinyCC musl-v2, native musl, and protected GNU grep completion"
                    .to_string(),
            ));
        }
    }
    match (
        reports.bison_runtime,
        reports.tcc_musl_v2_runtime,
        reports.musl_native_runtime,
        reports.m4_runtime,
        reports.gawk_runtime,
    ) {
        (Some(bison), Some(v2), Some(_), Some(m4), Some(_)) => {
            validate_bison_audit(v2, m4, bison, late.bison)?;
        }
        (None, _, _, _, _) if late.bison.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU Bison report or events exist without TinyCC musl-v2, native musl, protected M4, and GNU Gawk completion"
                    .to_string(),
            ));
        }
    }
    match (
        reports.flex_runtime,
        reports.tcc_musl_v2_runtime,
        reports.musl_native_runtime,
        reports.m4_runtime,
        reports.bison_runtime,
    ) {
        (Some(flex), Some(v2), Some(_), Some(m4), Some(_)) => validate_flex_audit(v2, m4, flex, late.flex)?,
        (None, _, _, _, _) if late.flex.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "GNU Flex report or events exist without TinyCC musl-v2, native musl, protected M4, and GNU Bison completion"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_shell_and_binutils_audits(
    reports: &TransitionAuditReports<'_>,
    late: &LateStageAuditSlices<'_>,
) -> Result<(), StagexTransitionError> {
    match (
        reports.bash_full_runtime,
        reports.tcc_musl_v2_runtime,
        reports.musl_native_runtime,
        reports.make_runtime,
        reports.flex_runtime,
    ) {
        (Some(bash_full), Some(v2), Some(_), Some(make), Some(_)) => {
            validate_bash_full_audit(v2, make, bash_full, late.bash_full)?;
        }
        (None, _, _, _, _) if late.bash_full.is_empty() => {}
        _ => {
            return Err(StagexTransitionError::Audit(
                "full Bash report or events exist without TinyCC musl-v2, native musl, protected GNU Make, and GNU Flex completion"
                    .to_string(),
            ));
        }
    }
    match (reports.binutils_runtime, reports.bash_full_runtime) {
        (Some(binutils), Some(_)) => validate_binutils_audit(binutils, late.binutils),
        (None, _) if late.binutils.is_empty() => Ok(()),
        _ => Err(StagexTransitionError::Audit(
            "GNU binutils report or events exist without protected full Bash completion".to_string(),
        )),
    }
}

fn split_trailing_audit_suffix<'a>(
    events: &'a [ProtectedSeccompAuditEvent],
    event_count: usize,
    label: &str,
) -> Result<(&'a [ProtectedSeccompAuditEvent], &'a [ProtectedSeccompAuditEvent]), StagexTransitionError> {
    let start = events.len().checked_sub(event_count).ok_or_else(|| {
        StagexTransitionError::Audit(format!(
            "expected {event_count} trailing {label} events, observed {}",
            events.len()
        ))
    })?;
    assert_eq!(events.len().saturating_sub(start), event_count);
    assert!(start <= events.len());
    Ok((&events[..start], &events[start..]))
}

fn split_optional_audit_suffix<'a, R>(
    report: Option<&R>,
    events: &'a [ProtectedSeccompAuditEvent],
    label: &str,
    expected_count: impl FnOnce(&R) -> Result<usize, StagexTransitionError>,
) -> Result<(&'a [ProtectedSeccompAuditEvent], &'a [ProtectedSeccompAuditEvent]), StagexTransitionError> {
    let Some(report) = report else {
        return Ok((events, &events[events.len()..]));
    };
    let event_count = expected_count(report)?;
    split_trailing_audit_suffix(events, event_count, label)
}

fn split_binutils_audit_suffix<'a>(
    report: Option<&crate::stagex_binutils::BinutilsInventoryReport>,
    observed_event_count: Option<usize>,
    events: &'a [ProtectedSeccompAuditEvent],
) -> Result<(&'a [ProtectedSeccompAuditEvent], &'a [ProtectedSeccompAuditEvent]), StagexTransitionError> {
    let Some(report) = report else {
        if observed_event_count.is_some() {
            return Err(StagexTransitionError::Audit(
                "GNU binutils event count exists without a runtime report".to_string(),
            ));
        }
        return Ok((events, &[]));
    };
    let event_count = observed_event_count
        .ok_or_else(|| StagexTransitionError::Audit("GNU binutils runtime report lacks an event count".to_string()))?;
    if !binutils_event_count_within_bounds(report.protected_exec_event_count_bounds, event_count) {
        return Err(StagexTransitionError::Audit(format!(
            "GNU binutils event count is outside the accepted closure: observed {event_count}"
        )));
    }
    split_trailing_audit_suffix(events, event_count, "GNU binutils")
}

pub(super) fn binutils_event_count_within_bounds(count_bounds: [u32; 2], observed_count: usize) -> bool {
    assert!(count_bounds[0] > 0);
    assert!(count_bounds[0] <= count_bounds[1]);
    let Ok(observed_u32) = u32::try_from(observed_count) else {
        return false;
    };
    observed_u32 >= count_bounds[0] && observed_u32 <= count_bounds[1]
}

pub(super) fn validate_binutils_audit(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const EXPECTED_CONFIGURE_CLASS_COUNT: u32 = 9;
    const EXPECTED_COMPONENT_COUNT: u32 = 8;
    const EXPECTED_INSTALLED_TOOL_COUNT: u32 = 11;
    const EXPECTED_ARCHIVE_COUNT: u32 = 4;
    const EXPECTED_SED_INVOCATION_COUNTS: [u32; 3] = [4_891, 4_892, 4_893];
    let reported_event_count_bounds = [
        usize::try_from(report.protected_exec_event_count_bounds[0]).map_err(|_| {
            StagexTransitionError::Audit("GNU binutils lower event bound does not fit usize".to_string())
        })?,
        usize::try_from(report.protected_exec_event_count_bounds[1]).map_err(|_| {
            StagexTransitionError::Audit("GNU binutils upper event bound does not fit usize".to_string())
        })?,
    ];
    let sed_derived_event_count_bounds = binutils_event_count_bounds_from_sed_invocations(report.sed_invocation_count)?;
    if reported_event_count_bounds != crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS
        || !binutils_event_count_within_bounds(report.protected_exec_event_count_bounds, events.len())
        || events.len() < sed_derived_event_count_bounds[0]
        || events.len() > sed_derived_event_count_bounds[1]
    {
        return Err(StagexTransitionError::Audit(format!(
            "GNU binutils event count is not closed: bounds {:?}, sed bounds {:?}, observed {}",
            crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_EVENT_COUNT_BOUNDS,
            sed_derived_event_count_bounds,
            events.len()
        )));
    }
    if report.configure_class_count != EXPECTED_CONFIGURE_CLASS_COUNT
        || report.component_count != EXPECTED_COMPONENT_COUNT
        || report.installed_tool_count != EXPECTED_INSTALLED_TOOL_COUNT
        || report.archive_count != EXPECTED_ARCHIVE_COUNT
        || !EXPECTED_SED_INVOCATION_COUNTS.contains(&report.sed_invocation_count)
    {
        return Err(StagexTransitionError::Audit("GNU binutils report counts were substituted".to_string()));
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU binutils report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    validate_binutils_event_authorities(report, events)?;
    validate_binutils_critical_event_counts(report, events)?;
    validate_binutils_event_order(report, events)?;
    assert!(binutils_event_count_within_bounds(report.protected_exec_event_count_bounds, events.len()));
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

fn validate_binutils_event_authorities(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected = binutils_expected_exec_identities(report)?;
    for event in events {
        let identity = (event.resolved_host_path.clone(), event.digest_hex.clone());
        let has_valid_metadata = event.policy_decision == "allowed"
            && event.phase == "protected"
            && event.inventory_entry_id.as_deref().is_some_and(|id| id.starts_with("planned:"));
        if !has_valid_metadata || !expected.contains(&identity) {
            return Err(StagexTransitionError::Audit(format!(
                "unexpected GNU binutils protected exec identity: {} {}",
                event.resolved_host_path.display(),
                event.digest_hex
            )));
        }
    }
    assert!(!expected.is_empty());
    assert!(events.iter().all(|event| event.resolved_host_path.is_absolute()));
    Ok(())
}

fn binutils_expected_exec_identities(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
) -> Result<BTreeSet<(PathBuf, String)>, StagexTransitionError> {
    let binutils_stage = report
        .runtime_root
        .parent()
        .ok_or_else(|| StagexTransitionError::Audit("GNU binutils runtime root has no stage parent".to_string()))?;
    let transition_root = binutils_stage
        .parent()
        .ok_or_else(|| StagexTransitionError::Audit("GNU binutils stage has no transition parent".to_string()))?;
    if binutils_stage.file_name().and_then(|name| name.to_str()) != Some("binutils-stage") {
        return Err(StagexTransitionError::Audit("GNU binutils runtime root is outside binutils-stage".to_string()));
    }
    let paths = BinutilsStagePaths::from_transition_root(transition_root);
    let mut expected = planned_binutils_executables(&report.runtime_root)
        .into_iter()
        .map(|planned| (planned.path, planned.digest_hex))
        .collect::<BTreeSet<_>>();
    expected.extend(
        binutils_component_authorizations(&paths, "binutils-audit")
            .into_iter()
            .map(|authorization| (PathBuf::from(authorization.absolute_path), authorization.digest_blake3)),
    );
    assert!(report.runtime_root.is_absolute());
    assert!(expected.len() >= crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_UNIQUE_IDENTITY_COUNT);
    Ok(expected)
}

pub(super) fn binutils_event_count_bounds_from_sed_invocations(
    sed_invocation_count: u32,
) -> Result<[usize; 2], StagexTransitionError> {
    const LOWER_SED_INVOCATION_COUNT: u32 = 4_891;
    const MIDDLE_SED_INVOCATION_COUNT: u32 = 4_892;
    const UPPER_SED_INVOCATION_COUNT: u32 = 4_893;
    const LOWER_SED_EVENT_COUNT_BOUNDS: [usize; 2] = [73_991, 74_045];
    const MIDDLE_SED_EVENT_COUNT_BOUNDS: [usize; 2] = [74_008, 74_066];
    const UPPER_SED_EVENT_COUNT_BOUNDS: [usize; 2] = [74_010, 74_057];
    match sed_invocation_count {
        LOWER_SED_INVOCATION_COUNT => Ok(LOWER_SED_EVENT_COUNT_BOUNDS),
        MIDDLE_SED_INVOCATION_COUNT => Ok(MIDDLE_SED_EVENT_COUNT_BOUNDS),
        UPPER_SED_INVOCATION_COUNT => Ok(UPPER_SED_EVENT_COUNT_BOUNDS),
        other => Err(StagexTransitionError::Audit(format!(
            "GNU binutils sed invocation count is outside the closed set: {other}"
        ))),
    }
}

fn validate_binutils_critical_event_counts(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let mut counts = BTreeMap::new();
    for event in events {
        let identity = (event.resolved_host_path.clone(), event.digest_hex.clone());
        let count = counts.entry(identity).or_insert(0_u32);
        *count = count
            .checked_add(1)
            .ok_or_else(|| StagexTransitionError::Audit("GNU binutils identity count overflow".to_string()))?;
    }
    for ((label, relative, digest), (count_label, expected_count)) in
        crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLES
            .iter()
            .zip(crate::stagex_binutils::BINUTILS_GENERATED_EXECUTABLE_EVENT_COUNTS.iter())
    {
        if label != count_label {
            return Err(StagexTransitionError::Audit("GNU binutils generated count labels drifted".to_string()));
        }
        require_binutils_identity_count(&counts, &report.runtime_root.join(relative), digest, *expected_count)?;
    }
    for (relative, digest, expected_count) in crate::stagex_binutils::BINUTILS_FIXED_EXECUTABLE_EVENT_COUNTS {
        require_binutils_identity_count(&counts, &report.runtime_root.join(relative), digest, expected_count)?;
    }
    validate_binutils_sed_derived_identity_counts(report, &counts)?;
    require_binutils_predecessor_identities(report, &counts)?;
    if counts.len() != crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_UNIQUE_IDENTITY_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU binutils unique identity count is not closed: expected {}, observed {}",
            crate::stagex_binutils::BINUTILS_PROTECTED_EXEC_UNIQUE_IDENTITY_COUNT,
            counts.len()
        )));
    }
    let total_count: u64 = counts.values().map(|count| u64::from(*count)).sum();
    assert!(counts.values().all(|count| *count > 0));
    assert_eq!(u64::try_from(events.len()), Ok(total_count));
    Ok(())
}

fn validate_binutils_sed_derived_identity_counts(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    counts: &BTreeMap<(PathBuf, String), u32>,
) -> Result<(), StagexTransitionError> {
    const CONFIGURE_UTILITY_EVENT_OFFSET: u32 = 21;
    const SED_LAUNCHER_EVENT_OFFSET: u32 = 10;
    let configure_utility_count = report
        .sed_invocation_count
        .checked_add(CONFIGURE_UTILITY_EVENT_OFFSET)
        .ok_or_else(|| StagexTransitionError::Audit("configure utility event count overflow".to_string()))?;
    let sed_launcher_count = report
        .sed_invocation_count
        .checked_add(SED_LAUNCHER_EVENT_OFFSET)
        .ok_or_else(|| StagexTransitionError::Audit("sed launcher event count overflow".to_string()))?;
    require_binutils_identity_count(
        counts,
        &report.runtime_root.join("stagex-configure-utility"),
        crate::stagex_binutils::CONFIGURE_UTILITY_BLAKE3,
        configure_utility_count,
    )?;
    require_binutils_identity_count(
        counts,
        &report.runtime_root.join("stagex-sed-bridge-launcher"),
        crate::stagex_binutils::SED_BRIDGE_LAUNCHER_BLAKE3,
        sed_launcher_count,
    )?;
    assert!(configure_utility_count > sed_launcher_count);
    assert!(sed_launcher_count > report.sed_invocation_count);
    Ok(())
}

fn require_binutils_identity_count(
    counts: &BTreeMap<(PathBuf, String), u32>,
    path: &Path,
    digest: &str,
    expected_count: u32,
) -> Result<(), StagexTransitionError> {
    let observed = counts.get(&(path.to_path_buf(), digest.to_string())).copied().unwrap_or_default();
    if observed != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "GNU binutils exec count drifted for {}: expected {expected_count}, observed {observed}",
            path.display()
        )));
    }
    assert!(path.is_absolute());
    assert!(expected_count > 0);
    Ok(())
}

fn require_binutils_predecessor_identities(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    counts: &BTreeMap<(PathBuf, String), u32>,
) -> Result<(), StagexTransitionError> {
    let transition_root =
        report.runtime_root.parent().and_then(Path::parent).ok_or_else(|| {
            StagexTransitionError::Audit("GNU binutils runtime root has no transition root".to_string())
        })?;
    let paths = BinutilsStagePaths::from_transition_root(transition_root);
    require_binutils_non_coreutils_counts(report, counts, &paths)?;
    require_binutils_coreutils_counts(report, counts, &paths)?;
    assert!(paths.coreutils_bin.is_absolute());
    assert!(report.sed_invocation_count > 0);
    Ok(())
}

fn require_binutils_non_coreutils_counts(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    counts: &BTreeMap<(PathBuf, String), u32>,
    paths: &BinutilsStagePaths,
) -> Result<(), StagexTransitionError> {
    const TCC_COUNT: u32 = 1_423;
    const SED_COUNT_OFFSET: u32 = 125;
    let sed_count = report
        .sed_invocation_count
        .checked_add(SED_COUNT_OFFSET)
        .ok_or_else(|| StagexTransitionError::Audit("GNU sed child event count overflow".to_string()))?;
    for (path, expected_count) in [
        (&paths.tcc, TCC_COUNT),
        (&paths.sed, sed_count),
        (&paths.grep, 560),
        (&paths.diff, 107),
        (&paths.cmp, 36),
        (&paths.gawk, 52),
        (&paths.m4, 15),
        (&paths.bison, 9),
        (&paths.flex, 7),
        (&paths.make, 104),
    ] {
        require_binutils_path_count(counts, path, expected_count)?;
    }
    require_binutils_path_count_bounds(counts, &paths.bash, BINUTILS_BASH_COUNT_BOUNDS)?;
    assert_eq!(sed_count, report.sed_invocation_count + SED_COUNT_OFFSET);
    debug_assert!(paths.bash.is_absolute());
    debug_assert!(!counts.is_empty());
    Ok(())
}

fn require_binutils_coreutils_counts(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    counts: &BTreeMap<(PathBuf, String), u32>,
    paths: &BinutilsStagePaths,
) -> Result<(), StagexTransitionError> {
    const CHMOD_COUNT_BOUNDS: [u32; 2] = [993, 994];
    const CP_COUNT_BOUNDS: [u32; 2] = [104, 105];
    let sed = report.sed_invocation_count;
    let cat = sed
        .checked_add(4_738)
        .ok_or_else(|| StagexTransitionError::Audit("cat count overflow".to_string()))?;
    let mv = sed
        .checked_sub(4_463)
        .ok_or_else(|| StagexTransitionError::Audit("mv count underflow".to_string()))?;
    let rm = sed
        .checked_mul(2)
        .and_then(|count| count.checked_sub(1_504))
        .ok_or_else(|| StagexTransitionError::Audit("rm count overflow".to_string()))?;
    let rmdir = sed
        .checked_add(54)
        .ok_or_else(|| StagexTransitionError::Audit("rmdir count overflow".to_string()))?;
    let touch = sed
        .checked_sub(4_214)
        .ok_or_else(|| StagexTransitionError::Audit("touch count underflow".to_string()))?;
    let wc = sed
        .checked_mul(2)
        .and_then(|count| count.checked_add(748))
        .ok_or_else(|| StagexTransitionError::Audit("wc count overflow".to_string()))?;
    for (tool, expected_count) in [
        ("basename", 359),
        ("cat", cat),
        ("dirname", 1_267),
        ("echo", 17),
        ("expr", 364),
        ("head", sed),
        ("install", 175),
        ("ln", 45),
        ("ls", 28),
        ("mv", mv),
        ("rm", rm),
        ("rmdir", rmdir),
        ("sort", 36),
        ("touch", touch),
        ("tr", 23),
        ("wc", wc),
    ] {
        require_binutils_path_count(counts, &paths.coreutils_bin.join(tool), expected_count)?;
    }
    require_binutils_path_count_bounds(counts, &paths.coreutils_bin.join("chmod"), CHMOD_COUNT_BOUNDS)?;
    require_binutils_path_count_bounds(counts, &paths.coreutils_bin.join("cp"), CP_COUNT_BOUNDS)?;
    require_binutils_path_count_bounds(counts, &paths.coreutils_bin.join("mkdir"), BINUTILS_MKDIR_EXEC_COUNT_BOUNDS)?;
    assert!(cat > sed);
    assert!(wc > cat);
    Ok(())
}

fn require_binutils_path_count(
    counts: &BTreeMap<(PathBuf, String), u32>,
    path: &Path,
    expected_count: u32,
) -> Result<(), StagexTransitionError> {
    require_binutils_path_count_bounds(counts, path, [expected_count, expected_count])
}

pub(super) fn require_binutils_path_count_bounds(
    counts: &BTreeMap<(PathBuf, String), u32>,
    path: &Path,
    count_bounds: [u32; 2],
) -> Result<(), StagexTransitionError> {
    let matching = counts
        .iter()
        .filter(|((observed_path, _), _)| observed_path == path)
        .map(|(_, count)| *count)
        .collect::<Vec<_>>();
    if matching.len() != 1 || matching[0] < count_bounds[0] || matching[0] > count_bounds[1] {
        return Err(StagexTransitionError::Audit(format!(
            "GNU binutils exec count drifted for {}: bounds {:?}, observed {:?}",
            path.display(),
            count_bounds,
            matching
        )));
    }
    assert!(path.is_absolute());
    assert!(count_bounds[0] > 0);
    assert!(count_bounds[0] <= count_bounds[1]);
    Ok(())
}

pub(super) fn validate_binutils_event_order(
    report: &crate::stagex_binutils::BinutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let runtime = &report.runtime_root;
    let canonicalizer = runtime.join("stagex-elf-local-symbol-canonicalizer");
    let chew = runtime.join("source/bfd/doc/chew");
    let i386_gen = runtime.join("source/opcodes/i386-gen");
    let sysinfo = runtime.join("source/binutils/sysinfo");
    let install_bin = runtime.join("install-destdir/mantle/stagex/binutils-probe-output/bin");
    let positive = runtime.join("binutils-runtime-smoke/positive");
    let first_canonicalizer = first_binutils_event_index(events, &canonicalizer)?;
    let first_chew = first_binutils_event_index(events, &chew)?;
    let first_i386_gen = first_binutils_event_index(events, &i386_gen)?;
    let first_sysinfo = first_binutils_event_index(events, &sysinfo)?;
    let first_installed_as = first_binutils_event_index(events, &install_bin.join("as"))?;
    let first_installed_ld = first_binutils_event_index(events, &install_bin.join("ld"))?;
    let first_positive = first_binutils_event_index(events, &positive)?;
    if first_chew <= first_canonicalizer
        || first_i386_gen <= first_canonicalizer
        || first_sysinfo <= first_canonicalizer
        || first_positive <= first_installed_as
        || first_positive <= first_installed_ld
    {
        return Err(StagexTransitionError::Audit(
            "GNU binutils generated-child producer order was substituted".to_string(),
        ));
    }
    assert!(first_chew > first_canonicalizer);
    assert!(first_positive > first_installed_as);
    Ok(())
}

fn first_binutils_event_index(
    events: &[ProtectedSeccompAuditEvent],
    path: &Path,
) -> Result<usize, StagexTransitionError> {
    let index = events.iter().position(|event| event.resolved_host_path == path).ok_or_else(|| {
        StagexTransitionError::Audit(format!("missing GNU binutils exec event for {}", path.display()))
    })?;
    assert!(index < events.len());
    assert!(events[index].resolved_host_path.is_absolute());
    Ok(index)
}

pub(super) fn diffutils_expected_event_count(
    report: &crate::stagex_diffutils::DiffutilsInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 24;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 26;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 6;
    if report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
    {
        return Err(StagexTransitionError::Audit("GNU diffutils command counts were substituted".to_string()));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU diffutils event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU diffutils event count does not fit usize".to_string()))?;
    assert_eq!(u32::try_from(count), Ok(EXPECTED_BUILD_COMMAND_COUNT + EXPECTED_SMOKE_COMMAND_COUNT));
    assert_eq!(report.source_compile_count, EXPECTED_SOURCE_COMPILE_COUNT);
    Ok(count)
}

fn validate_diffutils_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    report: &crate::stagex_diffutils::DiffutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 26;
    const SMOKE_EXECUTION_COUNT: usize = 6;
    let expected = diffutils_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU diffutils event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let diff = report_output_path(report, "diffutils-diff-2.7")?;
    let cmp = report_output_path(report, "diffutils-cmp-2.7")?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    let smoke_authorities = [
        (
            &diff,
            crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:diff",
        ),
        (
            &cmp,
            crate::stagex_diffutils::DIFFUTILS_CMP_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:cmp",
        ),
        (
            &diff,
            crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:diff",
        ),
        (
            &cmp,
            crate::stagex_diffutils::DIFFUTILS_CMP_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:cmp",
        ),
        (
            &diff,
            crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:diff",
        ),
        (
            &diff,
            crate::stagex_diffutils::DIFFUTILS_DIFF_BLAKE3,
            "planned:diffutils-materialization:exec:diffutils-smoke:diff",
        ),
    ];
    for (event, (path, digest, authorization_id)) in events[BUILD_EXECUTION_COUNT..].iter().zip(smoke_authorities) {
        validate_stage_event("coreutils", event, path, digest, authorization_id)?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU diffutils report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events[BUILD_EXECUTION_COUNT..].len(), SMOKE_EXECUTION_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn grep_expected_event_count(
    report: &crate::stagex_grep::GrepInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 2;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    const EXPECTED_EVENT_COUNT: usize = 5;
    if report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
    {
        return Err(StagexTransitionError::Audit("GNU grep command counts were substituted".to_string()));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU grep event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU grep event count does not fit usize".to_string()))?;
    if count != EXPECTED_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU grep event count is not closed: expected {EXPECTED_EVENT_COUNT}, observed {count}"
        )));
    }
    assert_eq!(count, EXPECTED_EVENT_COUNT);
    if !report.protected_exec_enforced {
        assert!(report.fallback_events.is_empty());
    }
    Ok(count)
}

fn validate_grep_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    report: &crate::stagex_grep::GrepInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 2;
    const SMOKE_EXECUTION_COUNT: usize = 3;
    let expected = grep_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU grep event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let grep = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "grep-2.4-runner")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU grep report lacks its native runner".to_string()))?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    for event in &events[BUILD_EXECUTION_COUNT..] {
        validate_stage_event(
            "coreutils",
            event,
            grep,
            crate::stagex_grep::GREP_RUNNER_BLAKE3,
            GREP_RUNNER_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU grep report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events[BUILD_EXECUTION_COUNT..].len(), SMOKE_EXECUTION_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn gawk_expected_event_count(
    report: &crate::stagex_gawk::GawkInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 17;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 7;
    const EXPECTED_EVENT_COUNT: usize = 24;
    if report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.negative_exit_code == 0
    {
        return Err(StagexTransitionError::Audit(
            "GNU Gawk command counts or negative result were substituted".to_string(),
        ));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU Gawk event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU Gawk event count does not fit usize".to_string()))?;
    if count != EXPECTED_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Gawk event count is not closed: expected {EXPECTED_EVENT_COUNT}, observed {count}"
        )));
    }
    assert_eq!(count, EXPECTED_EVENT_COUNT);
    assert_ne!(report.negative_exit_code, 0);
    Ok(count)
}

fn validate_gawk_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    report: &crate::stagex_gawk::GawkInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 17;
    const SMOKE_EXECUTION_COUNT: usize = 7;
    let expected = gawk_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Gawk event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let gawk = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "gawk-3.0.4")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU Gawk report lacks its executable".to_string()))?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    for event in &events[BUILD_EXECUTION_COUNT..] {
        validate_stage_event(
            "coreutils",
            event,
            gawk,
            crate::stagex_gawk::GAWK_BINARY_BLAKE3,
            GAWK_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU Gawk report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events[BUILD_EXECUTION_COUNT..].len(), SMOKE_EXECUTION_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn bison_expected_event_count(
    report: &crate::stagex_bison::BisonInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 56;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 57;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    const BISON_M4_CHILD_EVENT_COUNT: u32 = 1;
    const EXPECTED_EVENT_COUNT: usize = 61;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.negative_exit_code == 0
    {
        return Err(StagexTransitionError::Audit(
            "GNU Bison command counts or negative result were substituted".to_string(),
        ));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .and_then(|count| count.checked_add(BISON_M4_CHILD_EVENT_COUNT))
        .ok_or_else(|| StagexTransitionError::Audit("GNU Bison event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU Bison event count does not fit usize".to_string()))?;
    if count != EXPECTED_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Bison event count is not closed: expected {EXPECTED_EVENT_COUNT}, observed {count}"
        )));
    }
    assert_eq!(count, EXPECTED_EVENT_COUNT);
    assert_ne!(report.negative_exit_code, 0);
    Ok(count)
}

fn validate_bison_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    m4_report: &crate::stagex_m4::M4InventoryReport,
    report: &crate::stagex_bison::BisonInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 57;
    const SMOKE_WITH_CHILD_EVENT_COUNT: usize = 4;
    let expected = bison_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Bison event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let bison = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "bison-2.3")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU Bison report lacks its executable".to_string()))?;
    let m4 = m4_report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "m4-1.4.7")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU M4 report lacks its executable".to_string()))?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    let smoke = &events[BUILD_EXECUTION_COUNT..];
    let authorities = [
        (bison, crate::stagex_bison::BISON_BINARY_BLAKE3, BISON_CANONICAL_AUTHORIZATION_ID),
        (bison, crate::stagex_bison::BISON_BINARY_BLAKE3, BISON_CANONICAL_AUTHORIZATION_ID),
        (m4, crate::stagex_m4::M4_FINAL_BLAKE3, M4_CANONICAL_AUTHORIZATION_ID),
        (bison, crate::stagex_bison::BISON_BINARY_BLAKE3, BISON_CANONICAL_AUTHORIZATION_ID),
    ];
    for (event, (path, digest, authorization_id)) in smoke.iter().zip(authorities) {
        validate_stage_event("coreutils", event, path, digest, authorization_id)?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU Bison report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(smoke.len(), SMOKE_WITH_CHILD_EVENT_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn flex_expected_event_count(
    report: &crate::stagex_flex::FlexInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 21;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 25;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 4;
    const FLEX_M4_CHILD_EVENT_COUNT: u32 = 2;
    const EXPECTED_EVENT_COUNT: usize = 31;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.negative_exit_code == 0
    {
        return Err(StagexTransitionError::Audit(
            "GNU Flex command counts or negative result were substituted".to_string(),
        ));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .and_then(|count| count.checked_add(FLEX_M4_CHILD_EVENT_COUNT))
        .ok_or_else(|| StagexTransitionError::Audit("GNU Flex event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU Flex event count does not fit usize".to_string()))?;
    if count != EXPECTED_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Flex event count is not closed: expected {EXPECTED_EVENT_COUNT}, observed {count}"
        )));
    }
    assert_eq!(count, EXPECTED_EVENT_COUNT);
    assert_ne!(report.negative_exit_code, 0);
    Ok(count)
}

fn validate_flex_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    m4_report: &crate::stagex_m4::M4InventoryReport,
    report: &crate::stagex_flex::FlexInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 25;
    const SMOKE_WITH_CHILD_EVENT_COUNT: usize = 6;
    let expected = flex_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Flex event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let flex = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "flex-2.6.4")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU Flex report lacks its executable".to_string()))?;
    let consumer = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "flex-libfl-consumer")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU Flex report lacks its libfl consumer".to_string()))?;
    let m4 = m4_report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "m4-1.4.7")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU M4 report lacks its executable".to_string()))?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    let smoke = &events[BUILD_EXECUTION_COUNT..];
    let authorities = [
        (
            consumer,
            crate::stagex_flex::FLEX_LIBFL_CONSUMER_BLAKE3,
            FLEX_LIBFL_CONSUMER_CANONICAL_AUTHORIZATION_ID,
        ),
        (flex, crate::stagex_flex::FLEX_BINARY_BLAKE3, FLEX_CANONICAL_AUTHORIZATION_ID),
        (flex, crate::stagex_flex::FLEX_BINARY_BLAKE3, FLEX_CANONICAL_AUTHORIZATION_ID),
        (m4, crate::stagex_m4::M4_FINAL_BLAKE3, M4_CANONICAL_AUTHORIZATION_ID),
        (flex, crate::stagex_flex::FLEX_BINARY_BLAKE3, FLEX_CANONICAL_AUTHORIZATION_ID),
        (m4, crate::stagex_m4::M4_FINAL_BLAKE3, M4_CANONICAL_AUTHORIZATION_ID),
    ];
    for (event, (path, digest, authorization_id)) in smoke.iter().zip(authorities) {
        validate_stage_event("coreutils", event, path, digest, authorization_id)?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU Flex report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(smoke.len(), SMOKE_WITH_CHILD_EVENT_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn bash_full_expected_event_count(
    report: &crate::stagex_bash_full::BashFullInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 130;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 133;
    const EXPECTED_GENERATOR_COMMAND_COUNT: u32 = 40;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 5;
    const CHILD_EVENT_COUNT: u32 = 2;
    const EXPECTED_EVENT_COUNT: usize = 180;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.generator_command_count != EXPECTED_GENERATOR_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.negative_exit_code == 0
    {
        return Err(StagexTransitionError::Audit(
            "full Bash command counts or negative result were substituted".to_string(),
        ));
    }
    let count = report
        .build_command_count
        .checked_add(report.generator_command_count)
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .and_then(|count| count.checked_add(CHILD_EVENT_COUNT))
        .ok_or_else(|| StagexTransitionError::Audit("full Bash event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("full Bash event count does not fit usize".to_string()))?;
    if count != EXPECTED_EVENT_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "full Bash event count is not closed: expected {EXPECTED_EVENT_COUNT}, observed {count}"
        )));
    }
    assert_eq!(count, EXPECTED_EVENT_COUNT);
    assert_ne!(report.negative_exit_code, 0);
    Ok(count)
}

#[derive(Debug, Clone, Copy)]
struct BashFullEventBoundaries {
    generator_start: usize,
    shell_start: usize,
    smoke_start: usize,
}

fn bash_full_event_boundaries() -> Result<BashFullEventBoundaries, StagexTransitionError> {
    const GENERATOR_BUILD_EXECUTION_COUNT: usize = 2;
    const GENERATOR_RUN_EXECUTION_COUNT: usize = 40;
    const SHELL_BUILD_EXECUTION_COUNT: usize = 131;
    let generator_start = GENERATOR_BUILD_EXECUTION_COUNT;
    let shell_start = generator_start
        .checked_add(GENERATOR_RUN_EXECUTION_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("full Bash generator range overflow".to_string()))?;
    let smoke_start = shell_start
        .checked_add(SHELL_BUILD_EXECUTION_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("full Bash shell range overflow".to_string()))?;
    assert!(generator_start < shell_start);
    assert!(shell_start < smoke_start);
    Ok(BashFullEventBoundaries {
        generator_start,
        shell_start,
        smoke_start,
    })
}

fn validate_bash_full_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    make_report: &crate::stagex_make::MakeInventoryReport,
    report: &crate::stagex_bash_full::BashFullInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const SMOKE_WITH_CHILD_EVENT_COUNT: usize = 7;
    let expected = bash_full_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "full Bash event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let bash = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "bash-2.05b-full")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("full Bash report lacks its executable".to_string()))?;
    let make = make_report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "make-3.82")
        .map(|output| output.path.as_path())
        .ok_or_else(|| StagexTransitionError::Audit("GNU Make report lacks its executable".to_string()))?;
    let boundaries = bash_full_event_boundaries()?;
    validate_bash_full_build_events(events, &compiler, &report.generator_path, boundaries)?;
    let authorities = [
        (bash, crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3, BASH_FULL_CANONICAL_AUTHORIZATION_ID),
        (bash, crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3, BASH_FULL_CANONICAL_AUTHORIZATION_ID),
        (bash, crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3, BASH_FULL_CANONICAL_AUTHORIZATION_ID),
        (bash, crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3, BASH_FULL_CANONICAL_AUTHORIZATION_ID),
        (make, crate::stagex_make::MAKE_FINAL_BLAKE3, MAKE_CANONICAL_AUTHORIZATION_ID),
        (make, crate::stagex_make::MAKE_FINAL_BLAKE3, MAKE_CANONICAL_AUTHORIZATION_ID),
        (bash, crate::stagex_bash_full::BASH_FULL_BINARY_BLAKE3, BASH_FULL_CANONICAL_AUTHORIZATION_ID),
    ];
    for (event, (path, digest, authorization_id)) in events[boundaries.smoke_start..].iter().zip(authorities) {
        validate_stage_event("coreutils", event, path, digest, authorization_id)?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "full Bash report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events[boundaries.smoke_start..].len(), SMOKE_WITH_CHILD_EVENT_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

fn validate_bash_full_build_events(
    events: &[ProtectedSeccompAuditEvent],
    compiler: &Path,
    generator: &Path,
    boundaries: BashFullEventBoundaries,
) -> Result<(), StagexTransitionError> {
    for event in events[..boundaries.generator_start]
        .iter()
        .chain(events[boundaries.shell_start..boundaries.smoke_start].iter())
    {
        validate_stage_event(
            "coreutils",
            event,
            compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    for event in &events[boundaries.generator_start..boundaries.shell_start] {
        validate_stage_event(
            "coreutils",
            event,
            generator,
            crate::stagex_bash_full::BASH_FULL_GENERATOR_BLAKE3,
            BASH_FULL_GENERATOR_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    assert!(boundaries.generator_start < boundaries.shell_start);
    assert!(boundaries.shell_start < boundaries.smoke_start);
    Ok(())
}

pub(super) fn m4_expected_event_count(
    report: &crate::stagex_m4::M4InventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 29;
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 30;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 5;
    if report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
    {
        return Err(StagexTransitionError::Audit("GNU M4 command counts were substituted".to_string()));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU M4 event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU M4 event count does not fit usize".to_string()))?;
    assert_eq!(u32::try_from(count), Ok(EXPECTED_BUILD_COMMAND_COUNT + EXPECTED_SMOKE_COMMAND_COUNT));
    assert_eq!(report.source_compile_count, EXPECTED_SOURCE_COMPILE_COUNT);
    Ok(count)
}

fn validate_m4_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    report: &crate::stagex_m4::M4InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const BUILD_EXECUTION_COUNT: usize = 30;
    const SMOKE_EXECUTION_COUNT: usize = 5;
    let expected = m4_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "GNU M4 event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let compiler = report_output_path(v2, "tcc-musl-v2")?;
    let m4 = report_output_path(report, "m4-1.4.7")?;
    for event in &events[..BUILD_EXECUTION_COUNT] {
        validate_stage_event(
            "coreutils",
            event,
            &compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            TCC_MUSL_V2_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    for event in &events[BUILD_EXECUTION_COUNT..] {
        validate_stage_event(
            "coreutils",
            event,
            &m4,
            crate::stagex_m4::M4_FINAL_BLAKE3,
            M4_CANONICAL_AUTHORIZATION_ID,
        )?;
    }
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "GNU M4 report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events[BUILD_EXECUTION_COUNT..].len(), SMOKE_EXECUTION_COUNT);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn musl_native_expected_event_count(
    report: &crate::stagex_musl_native::InventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_ARCHIVE_COMMAND_COUNT: u32 = 1;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 2;
    const EXPECTED_EXECUTION_COMMAND_COUNT: u32 = 2;
    if report.archive_command_count != EXPECTED_ARCHIVE_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
        || report.execution_command_count != EXPECTED_EXECUTION_COMMAND_COUNT
        || report.selfhost_compile_count != crate::stagex_musl_native::SELFHOST_COMPILE_COUNT
        || report.predecessor_compile_count != crate::stagex_musl_native::PREDECESSOR_COMPILE_COUNT
    {
        return Err(StagexTransitionError::Audit("native musl command counts were substituted".to_string()));
    }
    let total = report
        .selfhost_compile_count
        .checked_add(report.predecessor_compile_count)
        .and_then(|value| value.checked_add(report.archive_command_count))
        .and_then(|value| value.checked_add(report.smoke_command_count))
        .and_then(|value| value.checked_add(report.execution_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("native musl event count overflow".to_string()))?;
    let count = usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("native musl event count does not fit usize".to_string()))?;
    assert!(total > EXPECTED_SMOKE_COMMAND_COUNT);
    assert!(report.selfhost_compile_count > 0);
    Ok(count)
}

fn validate_musl_native_audit(
    selfhost: &crate::stagex_tcc_selfhost::InventoryReport,
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    report: &crate::stagex_musl_native::InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const ARCHIVE_EXECUTIONS: usize = 1;
    let expected = musl_native_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "expected {expected} native musl events, observed {}",
            events.len()
        )));
    }
    let selfhost_path = report_output_path(selfhost, "tcc-musl-selfhost")?;
    let predecessor_path = report_output_path(v2, "tcc-musl-v2")?;
    let selfhost_count = usize::try_from(report.selfhost_compile_count)
        .map_err(|_| StagexTransitionError::Audit("native musl self-host count does not fit usize".to_string()))?;
    let predecessor_count = usize::try_from(report.predecessor_compile_count)
        .map_err(|_| StagexTransitionError::Audit("native musl predecessor count does not fit usize".to_string()))?;
    let build_count = selfhost_count
        .checked_add(predecessor_count)
        .ok_or_else(|| StagexTransitionError::Audit("native musl build count overflow".to_string()))?;
    validate_musl_native_build_events(
        &events[..build_count],
        &selfhost_path,
        &predecessor_path,
        (selfhost_count, predecessor_count),
    )?;
    let archive_index = build_count;
    validate_stage_event(
        "coreutils",
        &events[archive_index],
        &selfhost_path,
        crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
        "planned:tcc-musl-selfhost-build:exec:tcc-musl-selfhost-smoke:tcc",
    )?;
    let smoke_start = archive_index + ARCHIVE_EXECUTIONS;
    validate_musl_native_smoke_events(&events[smoke_start..], &selfhost_path, &predecessor_path, report)?;
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "native musl report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events.len(), expected);
    assert!(smoke_start < events.len());
    Ok(())
}

fn validate_musl_native_build_events(
    events: &[ProtectedSeccompAuditEvent],
    selfhost_path: &Path,
    predecessor_path: &Path,
    expected_counts: (usize, usize),
) -> Result<(), StagexTransitionError> {
    let (selfhost_count, predecessor_count) = expected_counts;
    let mut observed_selfhost = 0usize;
    let mut observed_predecessor = 0usize;
    for event in events {
        if event.executable_path == selfhost_path {
            validate_stage_event(
                "coreutils",
                event,
                selfhost_path,
                crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
                "planned:tcc-musl-selfhost-build:exec:tcc-musl-selfhost-smoke:tcc",
            )?;
            observed_selfhost += 1;
        } else if event.executable_path == predecessor_path {
            validate_stage_event(
                "coreutils",
                event,
                predecessor_path,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
                "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc",
            )?;
            observed_predecessor += 1;
        } else {
            return Err(StagexTransitionError::Audit(format!(
                "native musl build used undeclared executable {}",
                event.executable_path.display()
            )));
        }
    }
    if observed_selfhost != selfhost_count || observed_predecessor != predecessor_count {
        return Err(StagexTransitionError::Audit(
            "native musl compiler route counts do not match the report".to_string(),
        ));
    }
    assert_eq!(observed_selfhost, selfhost_count);
    assert_eq!(observed_predecessor, predecessor_count);
    Ok(())
}

fn validate_musl_native_smoke_events(
    smoke_events: &[ProtectedSeccompAuditEvent],
    selfhost_path: &Path,
    predecessor_path: &Path,
    report: &crate::stagex_musl_native::InventoryReport,
) -> Result<(), StagexTransitionError> {
    const SMOKE_EXECUTIONS: usize = 4;
    const SMOKE_COMPILE_OFFSET: usize = 0;
    const SMOKE_LINK_OFFSET: usize = 1;
    const SMOKE_EXECUTION_OFFSET: usize = 2;
    const SMOKE_NEGATIVE_OFFSET: usize = 3;
    let smoke_binary = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "musl-native-smoke-binary")
        .ok_or_else(|| StagexTransitionError::Audit("native musl report lacks smoke binary".to_string()))?;
    for event in [&smoke_events[SMOKE_COMPILE_OFFSET], &smoke_events[SMOKE_LINK_OFFSET]] {
        validate_stage_event(
            "coreutils",
            event,
            selfhost_path,
            crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
            "planned:tcc-musl-selfhost-build:exec:tcc-musl-selfhost-smoke:tcc",
        )?;
    }
    validate_stage_event(
        "coreutils",
        &smoke_events[SMOKE_EXECUTION_OFFSET],
        &smoke_binary.path,
        &smoke_binary.digest_blake3,
        "planned:musl-native-smoke:exec:musl-native-execution:binary",
    )?;
    validate_stage_event(
        "coreutils",
        &smoke_events[SMOKE_NEGATIVE_OFFSET],
        predecessor_path,
        crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc",
    )?;
    assert_eq!(smoke_events.len(), SMOKE_EXECUTIONS);
    assert!(smoke_binary.path.is_absolute());
    Ok(())
}

pub(super) fn tcc_selfhost_expected_event_count(
    report: &crate::stagex_tcc_selfhost::InventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COMMAND_COUNT: u32 = 13;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 1;
    if report.build_command_count != EXPECTED_BUILD_COMMAND_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
    {
        return Err(StagexTransitionError::Audit("TinyCC self-host command count was substituted".to_string()));
    }
    let count = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC self-host event count overflow".to_string()))?;
    let count = usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC self-host event count does not fit usize".to_string()))?;
    assert_eq!(count, 14);
    assert!(count > 0);
    Ok(count)
}

fn validate_tcc_selfhost_audit(
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    tinycc: &crate::stagex_tinycc::TccMesInventoryReport,
    report: &crate::stagex_tcc_selfhost::InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const V2_INITIAL_BUILD_EXECUTIONS: usize = 11;
    const TINYCC26_LINK_EXECUTIONS: usize = 1;
    const V2_CANONICAL_ARCHIVE_EXECUTIONS: usize = 1;
    let expected = tcc_selfhost_expected_event_count(report)?;
    if events.len() != expected {
        return Err(StagexTransitionError::Audit(format!(
            "TinyCC self-host event count is not closed: expected {expected}, observed {}",
            events.len()
        )));
    }
    let v2_compiler = report_output_path(v2, "tcc-musl-v2")?;
    let tinycc26 = report_output_path(tinycc, "tinycc-0.9.26")?;
    let selfhost = report_output_path(report, "tcc-musl-selfhost")?;
    for event in &events[..V2_INITIAL_BUILD_EXECUTIONS] {
        validate_stage_event(
            "coreutils",
            event,
            &v2_compiler,
            crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
            "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc",
        )?;
    }
    let tinycc26_index = V2_INITIAL_BUILD_EXECUTIONS;
    validate_stage_event(
        "coreutils",
        &events[tinycc26_index],
        &tinycc26,
        crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
        "planned:tinycc-final-materialization:exec:tcc-musl-v2-materialization:tinycc26",
    )?;
    let canonical_archive_index = tinycc26_index + TINYCC26_LINK_EXECUTIONS;
    validate_stage_event(
        "coreutils",
        &events[canonical_archive_index],
        &v2_compiler,
        crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
        "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc",
    )?;
    let smoke_index = canonical_archive_index + V2_CANONICAL_ARCHIVE_EXECUTIONS;
    validate_stage_event(
        "coreutils",
        &events[smoke_index],
        &selfhost,
        crate::stagex_tcc_selfhost::COMPILER_BLAKE3,
        "planned:tcc-musl-selfhost-build:exec:tcc-musl-selfhost-smoke:tcc",
    )?;
    if !report.protected_exec_enforced || !report.fallback_events.is_empty() {
        return Err(StagexTransitionError::Audit(
            "TinyCC self-host report lacks protected execution or contains fallback events".to_string(),
        ));
    }
    assert_eq!(events.len(), expected);
    assert!(events.iter().all(|event| event.policy_decision == "allowed"));
    Ok(())
}

pub(super) fn mes_m2_event_count(
    report: &crate::stagex_mes::MesM2InventoryReport,
) -> Result<usize, StagexTransitionError> {
    usize::try_from(report.command_count)
        .map_err(|_| StagexTransitionError::Audit("Mes command count does not fit usize".to_string()))?
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("Mes event count overflow".to_string()))
}

#[derive(Debug, Clone, Copy)]
struct MesTinyccReports<'a> {
    stage0: &'a crate::stagex_stage0_full::Stage0FullInventoryReport,
    mes_m2: &'a crate::stagex_mes::MesM2InventoryReport,
    mes_runtime: &'a crate::stagex_mes_lib::MesRuntimeInventoryReport,
    tinycc: &'a crate::stagex_tinycc::TccMesInventoryReport,
    tinycc27: Option<&'a crate::stagex_tinycc27::Tinycc27InventoryReport>,
}

fn validate_mes_and_tinycc_suffix(
    reports: MesTinyccReports<'_>,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let MesTinyccReports {
        stage0,
        mes_m2,
        mes_runtime,
        tinycc,
        tinycc27,
    } = reports;
    let mes_path = mes_m2
        .outputs
        .iter()
        .find(|output| output.artifact_id == "mes-m2")
        .ok_or_else(|| StagexTransitionError::Audit("mes-m2 report lacks output path".to_string()))?
        .path
        .as_path();
    let first_mes_index = events
        .iter()
        .position(|event| event.executable_path == mes_path)
        .ok_or_else(|| StagexTransitionError::Audit("protected audit never executed mes-m2".to_string()))?;
    let mes_event_count = mes_m2_event_count(mes_m2)?;
    let mes_end = first_mes_index
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("Mes audit end overflow".to_string()))?;
    let mes_start = mes_end
        .checked_sub(mes_event_count)
        .ok_or_else(|| StagexTransitionError::Audit("Mes audit prefix is too short".to_string()))?;
    let runtime_event_count = mes_runtime_event_count(mes_runtime)?;
    let runtime_end = mes_end
        .checked_add(runtime_event_count)
        .ok_or_else(|| StagexTransitionError::Audit("Mes runtime audit end overflow".to_string()))?;
    if runtime_end > events.len() {
        return Err(StagexTransitionError::Audit(format!(
            "Mes runtime audit ends at {runtime_end}, but only {} events are available",
            events.len()
        )));
    }
    validate_stage0_full_audit(stage0, &events[..mes_start])?;
    validate_mes_m2_audit(stage0, mes_m2, &events[mes_start..mes_end])?;
    validate_mes_runtime_audit(stage0, mes_m2, mes_runtime, &events[mes_end..runtime_end])?;
    let compiler_events = &events[runtime_end..];
    if let Some(tinycc27) = tinycc27 {
        let tinycc27_event_count = tinycc27_expected_event_count(tinycc27)?;
        let tinycc27_start = compiler_events.len().checked_sub(tinycc27_event_count).ok_or_else(|| {
            StagexTransitionError::Audit(format!(
                "expected {tinycc27_event_count} trailing TinyCC 0.9.27 events, observed {}",
                compiler_events.len()
            ))
        })?;
        validate_tinycc_audit(stage0, mes_m2, tinycc, &compiler_events[..tinycc27_start])?;
        return validate_tinycc27_audit(tinycc, tinycc27, &compiler_events[tinycc27_start..]);
    }
    validate_tinycc_audit(stage0, mes_m2, tinycc, compiler_events)
}

fn transition_expected_audit_events(
    staged: &StagedTransitionPaths,
) -> [ExpectedAuditEvent<'_>; EXPECTED_AUDIT_EVENT_COUNT] {
    [
        ExpectedAuditEvent {
            executable_path: &staged.seed,
            digest_blake3: HEX0_SEED_BLAKE3,
            inventory_entry_id: "stagex:seed:hex0".to_string(),
        },
        ExpectedAuditEvent {
            executable_path: &staged.reproduced_hex0,
            digest_blake3: HEX0_SEED_BLAKE3,
            inventory_entry_id: format!("promoted:{HEX0_REPRODUCTION_STAGE_ID}:{}", staged.reproduced_hex0.display()),
        },
        ExpectedAuditEvent {
            executable_path: &staged.kaem,
            digest_blake3: KAEM_OUTPUT_BLAKE3,
            inventory_entry_id: format!("promoted:{KAEM_MATERIALIZATION_STAGE_ID}:{}", staged.kaem.display()),
        },
    ]
}

fn validate_stage0_audit(
    staged: &StagedTransitionPaths,
    report: &crate::stagex_stage0::Stage0MiniInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const STAGE0_PARENT_EVENT_COUNT: usize = 1;
    let command_count = usize::try_from(report.command_count)
        .map_err(|_| StagexTransitionError::Audit("Stage0 command count does not fit usize".to_string()))?;
    let expected_event_count = command_count
        .checked_add(STAGE0_PARENT_EVENT_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("Stage0 audit event count overflow".to_string()))?;
    if events.len() != expected_event_count {
        return Err(StagexTransitionError::Audit(format!(
            "expected {expected_event_count} Stage0 events, observed {}",
            events.len()
        )));
    }
    let parent = ExpectedAuditEvent {
        executable_path: &staged.kaem,
        digest_blake3: KAEM_OUTPUT_BLAKE3,
        inventory_entry_id: format!("promoted:{KAEM_MATERIALIZATION_STAGE_ID}:{}", staged.kaem.display()),
    };
    validate_audit_event(&events[0], &parent)?;
    validate_stage0_child_events(stage0_sources_root(report)?, &events[STAGE0_PARENT_EVENT_COUNT..])
}

fn stage0_sources_root(
    report: &crate::stagex_stage0::Stage0MiniInventoryReport,
) -> Result<&Path, StagexTransitionError> {
    report
        .sources_root()
        .ok_or_else(|| StagexTransitionError::Audit("Stage0 materialization report lacks source root".to_string()))
}

fn validate_stage0_child_events(
    stage0_root: &Path,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let planned = crate::stagex_stage0::planned_stage0_executables(stage0_root);
    let by_path = planned.iter().map(|entry| (entry.path.as_path(), entry)).collect::<BTreeMap<_, _>>();
    let mut observed_paths = BTreeSet::new();
    for event in events {
        let expected = by_path.get(event.executable_path.as_path()).ok_or_else(|| {
            StagexTransitionError::Audit(format!(
                "Stage0 event used undeclared path {}",
                event.executable_path.display()
            ))
        })?;
        let expected_id = format!("planned:{}:{}", expected.source_stage_id, expected.authorization_id);
        let is_valid = event.policy_decision == "allowed"
            && event.resolved_host_path == expected.path
            && event.tracee_path == expected.path
            && event.digest_hex == expected.digest_blake3
            && event.inventory_entry_id.as_deref() == Some(expected_id.as_str());
        if !is_valid {
            return Err(StagexTransitionError::Audit(format!(
                "Stage0 event for {} did not match exact planned authority",
                expected.path.display()
            )));
        }
        observed_paths.insert(event.executable_path.clone());
    }
    for expected in &planned {
        if !observed_paths.contains(&expected.path) {
            return Err(StagexTransitionError::Audit(format!(
                "planned Stage0 executable was not observed: {}",
                expected.path.display()
            )));
        }
    }
    assert!(!events.is_empty());
    assert_eq!(observed_paths.len(), by_path.len());
    Ok(())
}

fn validate_stage0_full_audit(
    report: &crate::stagex_stage0_full::Stage0FullInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    if events.is_empty() {
        return Err(StagexTransitionError::Audit("full Stage0 audit has no events".to_string()));
    }
    let stage0_root = stage0_sources_root(&report.mini)?;
    let full_planned = crate::stagex_stage0_full::planned_stage0_full_executables(stage0_root);
    let authorities = crate::stagex_stage0::planned_stage0_executables(stage0_root)
        .into_iter()
        .map(|planned| {
            let inventory_id = format!("planned:{}:{}", planned.source_stage_id, planned.authorization_id);
            (planned.path, (planned.digest_blake3, inventory_id))
        })
        .chain(full_planned.iter().map(|planned| {
            let inventory_id = format!("planned:{}:{}", planned.source_stage_id, planned.authorization_id);
            (planned.path.clone(), (planned.digest_blake3.clone(), inventory_id))
        }))
        .collect::<BTreeMap<_, _>>();
    let mut observed_paths = BTreeSet::new();
    for event in events {
        let (expected_digest, expected_id) = authorities.get(&event.executable_path).ok_or_else(|| {
            StagexTransitionError::Audit(format!(
                "full Stage0 event used undeclared path {}",
                event.executable_path.display()
            ))
        })?;
        let is_valid = event.policy_decision == "allowed"
            && event.resolved_host_path == event.executable_path
            && event.tracee_path == event.executable_path
            && event.digest_hex == *expected_digest
            && event.inventory_entry_id.as_deref() == Some(expected_id.as_str());
        if !is_valid {
            return Err(StagexTransitionError::Audit(format!(
                "full Stage0 event for {} did not match exact planned authority",
                event.executable_path.display()
            )));
        }
        observed_paths.insert(event.executable_path.clone());
    }
    for planned in full_planned {
        if !observed_paths.contains(&planned.path) {
            return Err(StagexTransitionError::Audit(format!(
                "planned full Stage0 executable was not observed: {}",
                planned.path.display()
            )));
        }
    }
    assert!(!events.is_empty());
    assert!(observed_paths.len() <= authorities.len());
    Ok(())
}

fn mes_m2_planned_authorities(stage0_root: &Path, mes_m2_path: &Path) -> BTreeMap<PathBuf, (String, String)> {
    let mes_inventory_id = format!("planned:{MES_M2_STAGE_ID}:exec:mes-m2-smoke:mes-m2");
    let authorities = crate::stagex_stage0::planned_stage0_executables(stage0_root)
        .into_iter()
        .map(|planned| {
            let inventory_id = format!("planned:{}:{}", planned.source_stage_id, planned.authorization_id);
            (planned.path, (planned.digest_blake3, inventory_id))
        })
        .chain(crate::stagex_stage0_full::planned_stage0_full_executables(stage0_root).into_iter().map(|planned| {
            let inventory_id = format!("planned:{}:{}", planned.source_stage_id, planned.authorization_id);
            (planned.path, (planned.digest_blake3, inventory_id))
        }))
        .chain(additional_mes_stage0_planned_executables(stage0_root).into_iter().map(|planned| {
            let inventory_id = format!("planned:{}:{}", planned.source_stage_id, planned.authorization_id);
            (planned.path, (planned.digest_hex, inventory_id))
        }))
        .chain(std::iter::once((
            mes_m2_path.to_path_buf(),
            (crate::stagex_mes::MES_M2_BLAKE3.to_string(), mes_inventory_id),
        )))
        .collect::<BTreeMap<_, _>>();
    assert!(mes_m2_path.is_absolute());
    assert!(!authorities.is_empty());
    authorities
}

fn validate_mes_m2_audit(
    stage0: &crate::stagex_stage0_full::Stage0FullInventoryReport,
    report: &crate::stagex_mes::MesM2InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const MES_PARENT_EVENT_COUNT: usize = 1;
    let command_count = usize::try_from(report.command_count)
        .map_err(|_| StagexTransitionError::Audit("Mes command count does not fit usize".to_string()))?;
    let expected_event_count = command_count
        .checked_add(MES_PARENT_EVENT_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("Mes event count overflow".to_string()))?;
    if events.len() != expected_event_count {
        return Err(StagexTransitionError::Audit(format!(
            "expected exactly {expected_event_count} mes-m2 events, observed {}",
            events.len()
        )));
    }
    let stage0_root = stage0_sources_root(&stage0.mini)?;
    let mes_m2_path = report
        .outputs
        .iter()
        .find(|output| output.artifact_id == "mes-m2")
        .ok_or_else(|| StagexTransitionError::Audit("Mes report lacks mes-m2 output".to_string()))?
        .path
        .clone();
    let authorities = mes_m2_planned_authorities(stage0_root, &mes_m2_path);
    let mut observed_paths = BTreeSet::new();
    for event in events {
        let (expected_digest, expected_id) = authorities.get(&event.executable_path).ok_or_else(|| {
            StagexTransitionError::Audit(format!(
                "mes-m2 event used undeclared path {}",
                event.executable_path.display()
            ))
        })?;
        let is_valid = event.policy_decision == "allowed"
            && event.resolved_host_path == event.executable_path
            && event.tracee_path == event.executable_path
            && event.digest_hex == *expected_digest
            && event.inventory_entry_id.as_deref() == Some(expected_id.as_str());
        if !is_valid {
            return Err(StagexTransitionError::Audit(format!(
                "mes-m2 event for {} did not match exact planned authority",
                event.executable_path.display()
            )));
        }
        observed_paths.insert(event.executable_path.clone());
    }
    validate_mes_m2_required_paths(stage0_root, &mes_m2_path, &observed_paths)?;
    assert_eq!(events.len(), expected_event_count);
    assert!(observed_paths.len() <= authorities.len());
    Ok(())
}

fn validate_mes_m2_required_paths(
    stage0_root: &Path,
    mes_m2_path: &Path,
    observed_paths: &BTreeSet<PathBuf>,
) -> Result<(), StagexTransitionError> {
    let required_artifacts = [
        "stage0-kaem",
        "stage0-m1",
        "stage0-hex2",
        "stage0-full-m2-planet",
        "stage0-full-blood-elf",
        "stage0-full-mkdir",
        "stage0-full-cp",
    ];
    for artifact_id in required_artifacts {
        let path = stage0_artifact_path(stage0_root, artifact_id)?;
        if !observed_paths.contains(&path) {
            return Err(StagexTransitionError::Audit(format!(
                "mes-m2 stage did not observe required executable {artifact_id} at {}",
                path.display()
            )));
        }
    }
    if !observed_paths.contains(mes_m2_path) {
        return Err(StagexTransitionError::Audit("mes-m2 smoke executable was not observed".to_string()));
    }
    assert!(mes_m2_path.is_absolute());
    assert!(observed_paths.len() > required_artifacts.len());
    Ok(())
}

pub(super) fn mes_runtime_event_count(
    report: &crate::stagex_mes_lib::MesRuntimeInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXEC_EVENTS_PER_COMPILE: u32 = 2;
    let compile_events = report
        .source_compile_count
        .checked_mul(EXEC_EVENTS_PER_COMPILE)
        .ok_or_else(|| StagexTransitionError::Audit("Mes runtime compile event count overflow".to_string()))?;
    let total = report
        .nyacc_command_count
        .checked_add(compile_events)
        .ok_or_else(|| StagexTransitionError::Audit("Mes runtime event count overflow".to_string()))?;
    let count = usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("Mes runtime event count does not fit usize".to_string()))?;
    assert!(total >= report.nyacc_command_count);
    assert!(count > 0);
    Ok(count)
}

fn validate_mes_runtime_audit(
    stage0: &crate::stagex_stage0_full::Stage0FullInventoryReport,
    mes_m2: &crate::stagex_mes::MesM2InventoryReport,
    runtime: &crate::stagex_mes_lib::MesRuntimeInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_event_count = mes_runtime_event_count(runtime)?;
    if events.len() != expected_event_count {
        return Err(StagexTransitionError::Audit(format!(
            "expected exactly {expected_event_count} Mes runtime events, observed {}",
            events.len()
        )));
    }
    let mes_path = mes_m2
        .outputs
        .iter()
        .find(|output| output.artifact_id == "mes-m2")
        .ok_or_else(|| StagexTransitionError::Audit("mes-m2 report lacks executable output".to_string()))?
        .path
        .clone();
    let stage0_root = stage0_sources_root(&stage0.mini)?;
    let m1_path = stage0_artifact_path(stage0_root, "stage0-m1")?;
    const EXEC_EVENTS_PER_COMPILE: usize = 2;
    let mes_expected = ExpectedAuditEvent {
        executable_path: &mes_path,
        digest_blake3: crate::stagex_mes::MES_M2_BLAKE3,
        inventory_entry_id: "planned:mes-m2-materialization:exec:mes-m2-smoke:mes-m2".to_string(),
    };
    let m1_digest = crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == "stage0-m1")
        .ok_or_else(|| StagexTransitionError::Audit("Stage0 M1 identity missing".to_string()))?
        .digest_blake3;
    let m1_expected = ExpectedAuditEvent {
        executable_path: &m1_path,
        digest_blake3: m1_digest,
        inventory_entry_id: "planned:stage0-m1:exec:stage0-m1".to_string(),
    };
    let nyacc_count = usize::try_from(runtime.nyacc_command_count)
        .map_err(|_| StagexTransitionError::Audit("NYACC command count does not fit usize".to_string()))?;
    for event in &events[..nyacc_count] {
        validate_audit_event(event, &mes_expected)?;
    }
    let compile_events = &events[nyacc_count..];
    let (compile_event_pairs, remainder) = compile_events.as_chunks::<EXEC_EVENTS_PER_COMPILE>();
    for pair in compile_event_pairs {
        validate_audit_event(&pair[0], &mes_expected)?;
        validate_audit_event(&pair[1], &m1_expected)?;
    }
    if !remainder.is_empty() {
        return Err(StagexTransitionError::Audit("Mes runtime compile events do not form mes-m2/M1 pairs".to_string()));
    }
    let expected_compile_count = usize::try_from(runtime.source_compile_count)
        .map_err(|_| StagexTransitionError::Audit("Mes runtime compile count does not fit usize".to_string()))?;
    let observed_compile_count = compile_events.len() / EXEC_EVENTS_PER_COMPILE;
    if observed_compile_count != expected_compile_count {
        return Err(StagexTransitionError::Audit(format!(
            "Mes runtime compile event pairs {observed_compile_count} do not match report count {}",
            runtime.source_compile_count
        )));
    }
    assert_eq!(events.len(), expected_event_count);
    assert_eq!(observed_compile_count, expected_compile_count);
    Ok(())
}

struct TinyccAuditPaths {
    mes: PathBuf,
    tcc_mes: PathBuf,
    boot0: PathBuf,
    final_alias: PathBuf,
}

fn tinycc_audit_paths(
    mes_m2: &crate::stagex_mes::MesM2InventoryReport,
    tinycc: &crate::stagex_tinycc::TccMesInventoryReport,
) -> Result<TinyccAuditPaths, StagexTransitionError> {
    let mes = report_output_path(mes_m2, "mes-m2")?;
    let tcc_mes = report_output_path(tinycc, "tcc-mes")?;
    let boot0 = report_output_path(tinycc, "tcc-boot0")?;
    let final_binary_path = report_output_path(tinycc, "tinycc-0.9.26")?;
    let final_alias = final_binary_path
        .parent()
        .ok_or_else(|| StagexTransitionError::Audit("final TinyCC path has no parent".to_string()))?
        .join("tcc");
    assert!(mes.is_absolute());
    assert!(final_alias.is_absolute());
    Ok(TinyccAuditPaths {
        mes,
        tcc_mes,
        boot0,
        final_alias,
    })
}

type PlannedAuthorityEntry = (PathBuf, (String, String));

fn tinycc_stage0_authorities(stage0_root: &Path) -> Result<Vec<PlannedAuthorityEntry>, StagexTransitionError> {
    let entries = ["stage0-m1", "stage0-hex2"]
        .into_iter()
        .map(|artifact_id| {
            let path = stage0_artifact_path(stage0_root, artifact_id)?;
            let expected = crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES
                .iter()
                .find(|expected| expected.artifact_id == artifact_id)
                .ok_or_else(|| {
                    StagexTransitionError::Audit(format!("TinyCC Stage0 executable identity missing: {artifact_id}"))
                })?;
            Ok((
                path,
                (
                    expected.digest_blake3.to_string(),
                    format!("planned:{}:exec:{}", expected.source_stage_id, expected.artifact_id),
                ),
            ))
        })
        .collect::<Result<Vec<_>, StagexTransitionError>>()?;
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|(path, _)| path.is_absolute()));
    Ok(entries)
}

fn tinycc_planned_authorities(
    stage0_root: &Path,
    paths: &TinyccAuditPaths,
) -> Result<BTreeMap<PathBuf, (String, String)>, StagexTransitionError> {
    let stage0_entries = tinycc_stage0_authorities(stage0_root)?;
    let blood_path = stage0_artifact_path(stage0_root, "stage0-full-blood-elf")?;
    let blood_digest = crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == "stage0-full-blood-elf")
        .ok_or_else(|| StagexTransitionError::Audit("full Stage0 blood-elf identity missing".to_string()))?
        .digest_blake3
        .to_string();
    let static_entries = [
        (
            paths.mes.clone(),
            (
                crate::stagex_mes::MES_M2_BLAKE3.to_string(),
                "planned:mes-m2-materialization:exec:mes-m2-smoke:mes-m2".to_string(),
            ),
        ),
        (blood_path, (blood_digest, "planned:stage0-full-blood-elf:exec:stage0-full-blood-elf".to_string())),
        (
            paths.tcc_mes.clone(),
            (
                crate::stagex_tinycc::TCC_MES_BLAKE3.to_string(),
                "planned:tinycc-mes-materialization:exec:tinycc-runtime-refresh:tcc-mes".to_string(),
            ),
        ),
        (
            paths.boot0.clone(),
            (
                crate::stagex_tinycc::TCC_BOOT0_BLAKE3.to_string(),
                "planned:tinycc-boot0-materialization:exec:tinycc-boot0-smoke:tcc-boot0".to_string(),
            ),
        ),
        (
            paths.final_alias.clone(),
            (
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3.to_string(),
                "planned:tinycc-final-materialization:exec:tinycc-final-smoke:tinycc".to_string(),
            ),
        ),
    ];
    let authorities = stage0_entries.into_iter().chain(static_entries).collect::<BTreeMap<_, _>>();
    assert!(!authorities.is_empty());
    assert!(authorities.contains_key(&paths.final_alias));
    Ok(authorities)
}

fn validate_tinycc_audit(
    stage0: &crate::stagex_stage0_full::Stage0FullInventoryReport,
    mes_m2: &crate::stagex_mes::MesM2InventoryReport,
    tinycc: &crate::stagex_tinycc::TccMesInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_event_count = tinycc_expected_event_count(
        tinycc.compile_command_count,
        tinycc.runtime_refresh_command_count,
        tinycc.boot0_command_count,
        tinycc.final_command_count,
    )?;
    validate_observed_event_count("TinyCC", expected_event_count, events.len())?;
    let stage0_root = stage0_sources_root(&stage0.mini)?;
    let paths = tinycc_audit_paths(mes_m2, tinycc)?;
    let authorities = tinycc_planned_authorities(stage0_root, &paths)?;
    let mut observed = BTreeSet::new();
    for event in events {
        let (expected_digest, expected_id) = authorities.get(&event.executable_path).ok_or_else(|| {
            StagexTransitionError::Audit(format!(
                "TinyCC event used undeclared path {}",
                event.executable_path.display()
            ))
        })?;
        let is_valid = event.policy_decision == "allowed"
            && event.resolved_host_path == event.executable_path
            && event.tracee_path == event.executable_path
            && event.digest_hex == *expected_digest
            && event.inventory_entry_id.as_deref() == Some(expected_id.as_str());
        if !is_valid {
            return Err(StagexTransitionError::Audit(format!(
                "TinyCC event for {} did not match exact planned authority",
                event.executable_path.display()
            )));
        }
        observed.insert(event.executable_path.clone());
    }
    for required in [&paths.mes, &paths.tcc_mes, &paths.boot0, &paths.final_alias] {
        if !observed.contains(required) {
            return Err(StagexTransitionError::Audit(format!(
                "TinyCC audit did not observe required executable {}",
                required.display()
            )));
        }
    }
    assert!(!events.is_empty());
    assert!(observed.len() <= authorities.len());
    Ok(())
}

fn validate_tinycc27_audit(
    tinycc: &crate::stagex_tinycc::TccMesInventoryReport,
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = tinycc27_expected_event_count(tinycc27)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "TinyCC 0.9.27 protected audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let tinycc26_binary = report_output_path(tinycc, "tinycc-0.9.26")?;
    let tinycc26_alias = tinycc26_binary
        .parent()
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC 0.9.26 path has no parent".to_string()))?
        .join("tcc");
    let tinycc27_alias = report_output_path(tinycc27, "tinycc27-alias")?;
    let predecessor_count = tinycc27_predecessor_event_count(tinycc27)?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < predecessor_count {
            (
                &tinycc26_alias,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
                "planned:tinycc-final-materialization:exec:tinycc-final-smoke:tinycc",
            )
        } else {
            (
                &tinycc27_alias,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )
        };
        validate_stage_event("TinyCC 0.9.27", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(predecessor_count < expected_count);
    Ok(())
}

pub(super) fn validate_stage_event(
    stage_label: &str,
    event: &ProtectedSeccompAuditEvent,
    expected_path: &Path,
    expected_digest: &str,
    expected_inventory_id: &str,
) -> Result<(), StagexTransitionError> {
    let is_valid = event.policy_decision == "allowed"
        && event.executable_path == expected_path
        && event.tracee_path == expected_path
        && event.resolved_host_path == expected_path
        && event.digest_hex == expected_digest
        && event.inventory_entry_id.as_deref() == Some(expected_inventory_id);
    if !is_valid {
        return Err(StagexTransitionError::Audit(format!(
            "{stage_label} event for {} did not match exact planned authority",
            event.executable_path.display()
        )));
    }
    assert_eq!(event.executable_path, expected_path);
    assert_eq!(event.digest_hex, expected_digest);
    Ok(())
}

pub(super) fn validate_observed_event_count(
    stage_label: &str,
    expected_count: usize,
    observed_count: usize,
) -> Result<(), StagexTransitionError> {
    if observed_count != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "{stage_label} protected audit expected {expected_count} events, observed {observed_count}"
        )));
    }
    assert!(expected_count > 0);
    assert_eq!(observed_count, expected_count);
    Ok(())
}

pub(super) fn tinycc27_predecessor_event_count(
    report: &crate::stagex_tinycc27::Tinycc27InventoryReport,
) -> Result<usize, StagexTransitionError> {
    let count = report
        .runtime_command_count
        .checked_add(report.build_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC 0.9.27 predecessor count overflow".to_string()))?;
    usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC 0.9.27 predecessor count does not fit usize".to_string()))
}

pub(super) fn tinycc27_expected_event_count(
    report: &crate::stagex_tinycc27::Tinycc27InventoryReport,
) -> Result<usize, StagexTransitionError> {
    let command_count = report
        .runtime_command_count
        .checked_add(report.build_command_count)
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC 0.9.27 command count overflow".to_string()))?;
    usize::try_from(command_count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC 0.9.27 command count does not fit usize".to_string()))
}

fn validate_tcc_musl_v2_audit(
    tinycc: &crate::stagex_tinycc::TccMesInventoryReport,
    v2: &crate::stagex_tcc_musl_v2::InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = tcc_musl_v2_expected_event_count(v2)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "TinyCC musl-v2 audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let build_end = usize::try_from(v2.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC musl-v2 build count does not fit usize".to_string()))?;
    let positive_index = build_end
        .checked_add(3)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC musl-v2 positive index overflow".to_string()))?;
    let tinycc_path = report_output_path(tinycc, "tinycc-0.9.26")?;
    let compiler_path = report_output_path(v2, "tcc-musl-v2")?;
    let positive_path = report_output_path(v2, "tcc-musl-v2-positive-binary")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < build_end {
            (
                &tinycc_path,
                crate::stagex_tinycc::TINYCC_FINAL_BLAKE3,
                "planned:tinycc-final-materialization:exec:tcc-musl-v2-materialization:tinycc26",
            )
        } else if index == positive_index {
            (
                &positive_path,
                crate::stagex_tcc_musl_v2::POSITIVE_BINARY_BLAKE3,
                "planned:tcc-musl-v2-smoke:exec:tcc-musl-v2-execution:positive",
            )
        } else {
            (
                &compiler_path,
                crate::stagex_tcc_musl_v2::COMPILER_BLAKE3,
                "planned:tcc-musl-v2-materialization:exec:tcc-musl-v2-smoke:tcc",
            )
        };
        validate_stage_event("coreutils", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert_eq!(positive_index, 7);
    Ok(())
}

pub(super) fn tcc_musl_v2_expected_event_count(
    report: &crate::stagex_tcc_musl_v2::InventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COUNT: u32 = 4;
    const EXPECTED_SMOKE_COUNT: u32 = 5;
    if report.build_command_count != EXPECTED_BUILD_COUNT || report.smoke_command_count != EXPECTED_SMOKE_COUNT {
        return Err(StagexTransitionError::Audit(
            "TinyCC musl-v2 report has substituted build or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC musl-v2 event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("TinyCC musl-v2 event count does not fit usize".to_string()))
}

fn validate_musl_pass2_audit(
    tcc_musl: &crate::stagex_tcc_musl::TccMuslInventoryReport,
    musl_pass2: &crate::stagex_musl::MuslInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = musl_expected_event_count(musl_pass2)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "second-musl audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let compiler_path = report_output_path(tcc_musl, "tcc-musl")?;
    for event in events {
        validate_stage_event(
            "coreutils",
            event,
            &compiler_path,
            crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
            "planned:tcc-musl-materialization:exec:tcc-musl-smoke:tcc",
        )?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(expected_count > 1);
    Ok(())
}

fn validate_tcc_musl_audit(
    prep: &crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
    tcc_musl: &crate::stagex_tcc_musl::TccMuslInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = tcc_musl_expected_event_count(tcc_musl)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "musl-linked TinyCC audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let build_end = usize::try_from(tcc_musl.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("musl-linked TinyCC build count does not fit usize".to_string()))?;
    let prep_path = report_output_path(prep, "tcc-musl-prep")?;
    let compiler_path = report_output_path(tcc_musl, "tcc-musl")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < build_end {
            (
                &prep_path,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
                "planned:tcc-musl-prep-materialization:exec:tcc-musl-prep-smoke:tcc",
            )
        } else {
            (
                &compiler_path,
                crate::stagex_tcc_musl::TCC_MUSL_FINAL_BLAKE3,
                "planned:tcc-musl-materialization:exec:tcc-musl-smoke:tcc",
            )
        };
        validate_stage_event("coreutils", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert_eq!(build_end, 2);
    Ok(())
}

pub(super) fn tcc_musl_expected_event_count(
    report: &crate::stagex_tcc_musl::TccMuslInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COUNT: u32 = 2;
    const EXPECTED_SMOKE_COUNT: u32 = 4;
    if report.build_command_count != EXPECTED_BUILD_COUNT || report.smoke_command_count != EXPECTED_SMOKE_COUNT {
        return Err(StagexTransitionError::Audit(
            "musl-linked TinyCC report has substituted build or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("musl-linked TinyCC event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("musl-linked TinyCC event count does not fit usize".to_string()))
}

fn validate_musl_audit(
    prep: &crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
    musl: &crate::stagex_musl::MuslInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = musl_expected_event_count(musl)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "musl protected audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let prep_path = report_output_path(prep, "tcc-musl-prep")?;
    for event in events {
        validate_stage_event(
            "coreutils",
            event,
            &prep_path,
            crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
            "planned:tcc-musl-prep-materialization:exec:tcc-musl-prep-smoke:tcc",
        )?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(expected_count > 0);
    Ok(())
}

pub(super) fn musl_expected_event_count(
    report: &crate::stagex_musl::MuslInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const FIRST_FORMAT: &str = "mantle-stagex-musl-1.1.24-inventory-v1";
    const SECOND_FORMAT: &str = "mantle-stagex-musl-1.1.24-pass2-inventory-v1";
    const FIRST_HELPER_COUNT: u32 = 24;
    const FIRST_SOURCE_COMPILE_COUNT: u32 = 215;
    const SECOND_HELPER_COUNT: u32 = 28;
    const SECOND_SOURCE_COMPILE_COUNT: u32 = 219;
    const EXPECTED_CRT_COMPILE_COUNT: u32 = 3;
    const EXPECTED_ARCHIVE_COUNT: u32 = 1;
    const EXPECTED_SMOKE_COUNT: u32 = 3;
    let (expected_helper_count, expected_source_compile_count) = match report.format {
        FIRST_FORMAT => (FIRST_HELPER_COUNT, FIRST_SOURCE_COMPILE_COUNT),
        SECOND_FORMAT => (SECOND_HELPER_COUNT, SECOND_SOURCE_COMPILE_COUNT),
        other => {
            return Err(StagexTransitionError::Audit(format!("musl report has unsupported format {other}")));
        }
    };
    if report.helper_count != expected_helper_count
        || report.source_compile_count != expected_source_compile_count
        || report.crt_compile_count != EXPECTED_CRT_COMPILE_COUNT
        || report.archive_command_count != EXPECTED_ARCHIVE_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "musl report has substituted helper, compile, archive, or smoke counts".to_string(),
        ));
    }
    let total = report
        .source_compile_count
        .checked_add(report.crt_compile_count)
        .and_then(|count| count.checked_add(report.archive_command_count))
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("musl event count overflow".to_string()))?;
    usize::try_from(total).map_err(|_| StagexTransitionError::Audit("musl event count does not fit usize".to_string()))
}

fn validate_tcc_musl_prep_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    prep: &crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = tcc_musl_prep_expected_event_count(prep)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "TinyCC musl-prep audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let build_end = usize::try_from(prep.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC musl-prep build count does not fit usize".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let prep_path = report_output_path(prep, "tcc-musl-prep")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < build_end {
            (
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )
        } else {
            (
                &prep_path,
                crate::stagex_tcc_musl_prep::TCC_MUSL_PREP_FINAL_BLAKE3,
                "planned:tcc-musl-prep-materialization:exec:tcc-musl-prep-smoke:tcc",
            )
        };
        validate_stage_event("coreutils", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert_eq!(build_end, 2);
    Ok(())
}

pub(super) fn tcc_musl_prep_expected_event_count(
    report: &crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_BUILD_COUNT: u32 = 2;
    const EXPECTED_SMOKE_COUNT: u32 = 3;
    if report.build_command_count != EXPECTED_BUILD_COUNT || report.smoke_command_count != EXPECTED_SMOKE_COUNT {
        return Err(StagexTransitionError::Audit(
            "TinyCC musl-prep report has substituted build or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC musl-prep event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("TinyCC musl-prep event count does not fit usize".to_string()))
}

fn validate_bash_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    bash: &crate::stagex_bash::BashInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = bash_expected_event_count(bash)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "bash protected audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let build_end = usize::try_from(bash.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("bash build count does not fit usize".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let bash_path = report_output_path(bash, "bash-2.05b")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < build_end {
            (
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )
        } else {
            (
                &bash_path,
                crate::stagex_bash::BASH_FINAL_BLAKE3,
                "planned:bash-materialization:exec:bash-smoke:bash",
            )
        };
        validate_stage_event("coreutils", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert_eq!(build_end, 93);
    Ok(())
}

pub(super) fn bash_expected_event_count(
    report: &crate::stagex_bash::BashInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_HELPER_COUNT: u32 = 10;
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 92;
    const EXPECTED_BUILD_COUNT: u32 = 93;
    const EXPECTED_SMOKE_COUNT: u32 = 3;
    if report.helper_count != EXPECTED_HELPER_COUNT
        || report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "bash report has substituted helper, compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("bash event count overflow".to_string()))?;
    usize::try_from(total).map_err(|_| StagexTransitionError::Audit("bash event count does not fit usize".to_string()))
}

fn validate_oyacc_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    patch: &crate::stagex_gnu_patch::GnuPatchInventoryReport,
    oyacc: &crate::stagex_oyacc::OyaccInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = oyacc_expected_event_count(oyacc)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "oyacc protected audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let patch_end = usize::try_from(oyacc.patch_command_count)
        .map_err(|_| StagexTransitionError::Audit("oyacc patch count does not fit usize".to_string()))?;
    let build_count = usize::try_from(oyacc.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("oyacc build count does not fit usize".to_string()))?;
    let build_end = patch_end
        .checked_add(build_count)
        .ok_or_else(|| StagexTransitionError::Audit("oyacc build boundary overflow".to_string()))?;
    let patch_path = report_output_path(patch, "gnu-patch-2.5.9")?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let yacc_path = report_output_path(oyacc, "oyacc-6.6")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < patch_end {
            (
                &patch_path,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
                "planned:gnu-patch-materialization:exec:gnu-patch-smoke:patch",
            )
        } else if index < build_end {
            (
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )
        } else {
            (
                &yacc_path,
                crate::stagex_oyacc::OYACC_FINAL_BLAKE3,
                "planned:oyacc-materialization:exec:oyacc-smoke:yacc",
            )
        };
        validate_stage_event("coreutils", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(patch_end < build_end);
    Ok(())
}

pub(super) fn oyacc_expected_event_count(
    report: &crate::stagex_oyacc::OyaccInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_PATCH_COUNT: u32 = 2;
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 13;
    const EXPECTED_BUILD_COUNT: u32 = 14;
    const EXPECTED_SMOKE_COUNT: u32 = 2;
    if report.patch_command_count != EXPECTED_PATCH_COUNT
        || report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "oyacc report has substituted patch, compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .patch_command_count
        .checked_add(report.build_command_count)
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("oyacc event count overflow".to_string()))?;
    usize::try_from(total).map_err(|_| StagexTransitionError::Audit("oyacc event count does not fit usize".to_string()))
}

fn validate_coreutils_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    patch: &crate::stagex_gnu_patch::GnuPatchInventoryReport,
    coreutils: &crate::stagex_coreutils::CoreutilsInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = coreutils_expected_event_count(coreutils)?;
    if events.len() != expected_count {
        return Err(StagexTransitionError::Audit(format!(
            "coreutils protected audit expected {expected_count} events, observed {}",
            events.len()
        )));
    }
    let patch_end = usize::try_from(coreutils.patch_command_count)
        .map_err(|_| StagexTransitionError::Audit("coreutils patch count does not fit usize".to_string()))?;
    let build_count = usize::try_from(coreutils.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("coreutils build count does not fit usize".to_string()))?;
    let build_end = patch_end
        .checked_add(build_count)
        .ok_or_else(|| StagexTransitionError::Audit("coreutils build boundary overflow".to_string()))?;
    let patch_path = report_output_path(patch, "gnu-patch-2.5.9")?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let smoke = coreutils_smoke_audit_authority(coreutils)?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < patch_end {
            (
                &patch_path,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
                "planned:gnu-patch-materialization:exec:gnu-patch-smoke:patch".to_string(),
            )
        } else if index < build_end {
            (
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27".to_string(),
            )
        } else {
            let smoke_index = index.saturating_sub(build_end);
            let (name, path, digest) = smoke.get(smoke_index).ok_or_else(|| {
                StagexTransitionError::Audit(format!("undeclared coreutils smoke event index {smoke_index}"))
            })?;
            (path, digest.as_str(), format!("planned:coreutils-materialization:exec:coreutils-smoke:{name}"))
        };
        validate_stage_event("coreutils", event, path, digest, &inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(patch_end < build_end);
    Ok(())
}

pub(super) fn coreutils_expected_event_count(
    report: &crate::stagex_coreutils::CoreutilsInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_PATCH_COUNT: u32 = 8;
    const EXPECTED_LIBRARY_COMPILE_COUNT: u32 = 96;
    const EXPECTED_ARCHIVE_COUNT: u32 = 1;
    const EXPECTED_UTILITY_COMPILE_COUNT: u32 = 34;
    const EXPECTED_UTILITY_LINK_COUNT: u32 = 25;
    const EXPECTED_BUILD_COUNT: u32 = 156;
    const EXPECTED_SMOKE_COUNT: u32 = 6;
    let has_expected_counts = report.patch_command_count == EXPECTED_PATCH_COUNT
        && report.library_compile_count == EXPECTED_LIBRARY_COMPILE_COUNT
        && report.archive_command_count == EXPECTED_ARCHIVE_COUNT
        && report.utility_source_compile_count == EXPECTED_UTILITY_COMPILE_COUNT
        && report.utility_link_count == EXPECTED_UTILITY_LINK_COUNT
        && report.build_command_count == EXPECTED_BUILD_COUNT
        && report.smoke_command_count == EXPECTED_SMOKE_COUNT;
    if !has_expected_counts {
        return Err(StagexTransitionError::Audit(
            "coreutils report has substituted patch, compile, archive, link, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .patch_command_count
        .checked_add(report.build_command_count)
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("coreutils event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("coreutils event count does not fit usize".to_string()))
}

fn coreutils_smoke_audit_authority(
    report: &crate::stagex_coreutils::CoreutilsInventoryReport,
) -> Result<Vec<(&'static str, PathBuf, String)>, StagexTransitionError> {
    let sequence = ["mkdir", "echo", "cp", "cat", "test", "cp"];
    let mut authority = Vec::with_capacity(sequence.len());
    for name in sequence {
        let artifact_id = format!("coreutils-{name}");
        let output = report.outputs.iter().find(|output| output.artifact_id == artifact_id).ok_or_else(|| {
            StagexTransitionError::Audit(format!("coreutils report lacks smoke executable {artifact_id}"))
        })?;
        authority.push((name, output.path.clone(), output.digest_blake3.clone()));
    }
    assert_eq!(authority.len(), sequence.len());
    assert!(authority.iter().all(|(_, path, _)| path.is_absolute()));
    Ok(authority)
}

fn validate_bzip2_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    sed: &crate::stagex_sed::SedInventoryReport,
    bzip2: &crate::stagex_bzip2::Bzip2InventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = bzip2_expected_event_count(bzip2)?;
    validate_observed_event_count("bzip2", expected_count, events.len())?;
    let rewrite_end = usize::try_from(bzip2.rewrite_command_count)
        .map_err(|_| StagexTransitionError::Audit("bzip2 rewrite count does not fit usize".to_string()))?;
    let build_count = usize::try_from(bzip2.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("bzip2 build count does not fit usize".to_string()))?;
    let build_end = rewrite_end
        .checked_add(build_count)
        .ok_or_else(|| StagexTransitionError::Audit("bzip2 build boundary overflow".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let sed_path = report_output_path(sed, "sed-4.0.9")?;
    let bzip2_path = report_output_path(bzip2, "bzip2-1.0.8")?;
    for (index, event) in events.iter().enumerate() {
        let (path, digest, inventory_id) = if index < rewrite_end {
            (&sed_path, crate::stagex_sed::SED_FINAL_BLAKE3, "planned:sed-materialization:exec:sed-smoke:sed")
        } else if index < build_end {
            (
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )
        } else {
            (
                &bzip2_path,
                crate::stagex_bzip2::BZIP2_FINAL_BLAKE3,
                "planned:bzip2-materialization:exec:bzip2-smoke:bzip2",
            )
        };
        validate_stage_event("bzip2", event, path, digest, inventory_id)?;
    }
    assert_eq!(events.len(), expected_count);
    assert!(build_end < expected_count);
    Ok(())
}

pub(super) fn bzip2_expected_event_count(
    report: &crate::stagex_bzip2::Bzip2InventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_REWRITE_COUNT: u32 = 3;
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 9;
    const EXPECTED_BUILD_COUNT: u32 = 11;
    const EXPECTED_SMOKE_COUNT: u32 = 4;
    if report.rewrite_command_count != EXPECTED_REWRITE_COUNT
        || report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != EXPECTED_BUILD_COUNT
        || report.smoke_command_count != EXPECTED_SMOKE_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "bzip2 report has substituted rewrite, compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .rewrite_command_count
        .checked_add(report.build_command_count)
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("bzip2 event count overflow".to_string()))?;
    usize::try_from(total).map_err(|_| StagexTransitionError::Audit("bzip2 event count does not fit usize".to_string()))
}

fn validate_sed_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    sed: &crate::stagex_sed::SedInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = sed_expected_event_count(sed)?;
    validate_observed_event_count("GNU sed", expected_count, events.len())?;
    let build_count = usize::try_from(sed.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("GNU sed build count does not fit usize".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let sed_path = report_output_path(sed, "sed-4.0.9")?;
    for (index, event) in events.iter().enumerate() {
        if index < build_count {
            validate_stage_event(
                "GNU sed",
                event,
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )?;
        } else {
            validate_stage_event(
                "GNU sed",
                event,
                &sed_path,
                crate::stagex_sed::SED_FINAL_BLAKE3,
                "planned:sed-materialization:exec:sed-smoke:sed",
            )?;
        }
    }
    assert_eq!(events.len(), expected_count);
    assert!(build_count < expected_count);
    Ok(())
}

pub(super) fn sed_expected_event_count(
    report: &crate::stagex_sed::SedInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 13;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    let expected_build_count = report
        .source_compile_count
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("GNU sed build count overflow".to_string()))?;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != expected_build_count
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "GNU sed report has substituted compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU sed event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("GNU sed event count does not fit usize".to_string()))
}

fn validate_tar_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    tar: &crate::stagex_tar::TarInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = tar_expected_event_count(tar)?;
    validate_observed_event_count("GNU tar", expected_count, events.len())?;
    let build_count = usize::try_from(tar.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("GNU tar build count does not fit usize".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let tar_path = report_output_path(tar, "tar-1.12")?;
    for (index, event) in events.iter().enumerate() {
        if index < build_count {
            validate_stage_event(
                "GNU tar",
                event,
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )?;
        } else {
            validate_stage_event(
                "GNU tar",
                event,
                &tar_path,
                crate::stagex_tar::TAR_FINAL_BLAKE3,
                "planned:tar-materialization:exec:tar-smoke:tar",
            )?;
        }
    }
    assert_eq!(events.len(), expected_count);
    assert!(build_count < expected_count);
    Ok(())
}

pub(super) fn tar_expected_event_count(
    report: &crate::stagex_tar::TarInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 29;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 4;
    let expected_build_count = report
        .source_compile_count
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("GNU tar build count overflow".to_string()))?;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != expected_build_count
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "GNU tar report has substituted compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU tar event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("GNU tar event count does not fit usize".to_string()))
}

fn validate_gzip_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    gzip: &crate::stagex_gzip::GzipInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = gzip_expected_event_count(gzip)?;
    validate_observed_event_count("gzip", expected_count, events.len())?;
    let generator_build_count = usize::try_from(gzip.generator_build_command_count)
        .map_err(|_| StagexTransitionError::Audit("gzip generator build count does not fit usize".to_string()))?;
    let generator_run_count = usize::try_from(gzip.generator_run_command_count)
        .map_err(|_| StagexTransitionError::Audit("gzip generator run count does not fit usize".to_string()))?;
    let generator_run_end = generator_build_count
        .checked_add(generator_run_count)
        .ok_or_else(|| StagexTransitionError::Audit("gzip generator boundary overflow".to_string()))?;
    let build_count = usize::try_from(gzip.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("gzip build count does not fit usize".to_string()))?;
    let build_end = generator_run_end
        .checked_add(build_count)
        .ok_or_else(|| StagexTransitionError::Audit("gzip build boundary overflow".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let makecrc_path = report_output_path(gzip, "gzip-makecrc")?;
    let gzip_path = report_output_path(gzip, "gzip-1.2.4")?;
    let gunzip_path = report_output_path(gzip, "gunzip-1.2.4")?;
    for (index, event) in events.iter().enumerate() {
        if index < generator_build_count || (index >= generator_run_end && index < build_end) {
            validate_stage_event(
                "gzip",
                event,
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )?;
        } else if index < generator_run_end {
            validate_stage_event(
                "gzip",
                event,
                &makecrc_path,
                crate::stagex_gzip::GZIP_MAKECRC_BLAKE3,
                "planned:gzip-generator-materialization:exec:gzip-generator-execution:makecrc",
            )?;
        } else if index < build_end.saturating_add(GZIP_GZIP_SMOKE_EVENT_COUNT) {
            validate_stage_event(
                "gzip",
                event,
                &gzip_path,
                crate::stagex_gzip::GZIP_FINAL_BLAKE3,
                "planned:gzip-materialization:exec:gzip-smoke:gzip",
            )?;
        } else {
            validate_stage_event(
                "gzip",
                event,
                &gunzip_path,
                crate::stagex_gzip::GZIP_FINAL_BLAKE3,
                "planned:gzip-materialization:exec:gzip-smoke:gunzip",
            )?;
        }
    }
    assert_eq!(events.len(), expected_count);
    assert!(build_end < expected_count);
    Ok(())
}

pub(super) fn gzip_expected_event_count(
    report: &crate::stagex_gzip::GzipInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 14;
    const EXPECTED_GENERATOR_COMMAND_COUNT: u32 = 1;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 4;
    let expected_build_count = report
        .source_compile_count
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("gzip build count overflow".to_string()))?;
    let has_expected_counts = report.source_compile_count == EXPECTED_SOURCE_COMPILE_COUNT
        && report.generator_build_command_count == EXPECTED_GENERATOR_COMMAND_COUNT
        && report.generator_run_command_count == EXPECTED_GENERATOR_COMMAND_COUNT
        && report.build_command_count == expected_build_count
        && report.smoke_command_count == EXPECTED_SMOKE_COMMAND_COUNT;
    if !has_expected_counts {
        return Err(StagexTransitionError::Audit(
            "gzip report has substituted generator, compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .generator_build_command_count
        .checked_add(report.generator_run_command_count)
        .and_then(|count| count.checked_add(report.build_command_count))
        .and_then(|count| count.checked_add(report.smoke_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("gzip event count overflow".to_string()))?;
    usize::try_from(total).map_err(|_| StagexTransitionError::Audit("gzip event count does not fit usize".to_string()))
}

fn validate_gnu_patch_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    patch: &crate::stagex_gnu_patch::GnuPatchInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    let expected_count = gnu_patch_expected_event_count(patch)?;
    validate_observed_event_count("GNU patch", expected_count, events.len())?;
    let build_count = usize::try_from(patch.build_command_count)
        .map_err(|_| StagexTransitionError::Audit("GNU patch build count does not fit usize".to_string()))?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let patch_path = report_output_path(patch, "gnu-patch-2.5.9")?;
    for (index, event) in events.iter().enumerate() {
        if index < build_count {
            validate_stage_event(
                "GNU patch",
                event,
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )?;
        } else {
            validate_stage_event(
                "GNU patch",
                event,
                &patch_path,
                crate::stagex_gnu_patch::GNU_PATCH_FINAL_BLAKE3,
                "planned:gnu-patch-materialization:exec:gnu-patch-smoke:patch",
            )?;
        }
    }
    assert_eq!(events.len(), expected_count);
    assert!(build_count < expected_count);
    Ok(())
}

pub(super) fn gnu_patch_expected_event_count(
    report: &crate::stagex_gnu_patch::GnuPatchInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SOURCE_COMPILE_COUNT: u32 = 19;
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    let expected_build_count = report
        .source_compile_count
        .checked_add(1)
        .ok_or_else(|| StagexTransitionError::Audit("GNU patch build count overflow".to_string()))?;
    if report.source_compile_count != EXPECTED_SOURCE_COMPILE_COUNT
        || report.build_command_count != expected_build_count
        || report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT
    {
        return Err(StagexTransitionError::Audit(
            "GNU patch report has substituted compile, build, or smoke counts".to_string(),
        ));
    }
    let total = report
        .build_command_count
        .checked_add(report.smoke_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU patch event count overflow".to_string()))?;
    usize::try_from(total)
        .map_err(|_| StagexTransitionError::Audit("GNU patch event count does not fit usize".to_string()))
}

fn validate_make_audit(
    tinycc27: &crate::stagex_tinycc27::Tinycc27InventoryReport,
    make: &crate::stagex_make::MakeInventoryReport,
    events: &[ProtectedSeccompAuditEvent],
) -> Result<(), StagexTransitionError> {
    const MAKE_VERSION_OFFSET: usize = 0;
    const MAKE_RECIPE_OFFSET: usize = 1;
    const RECIPE_RUNNER_OFFSET: usize = 2;
    const MAKE_MALFORMED_OFFSET: usize = 3;
    let expected_count = make_expected_event_count(make)?;
    validate_observed_event_count("GNU Make", expected_count, events.len())?;
    let predecessor_count = make_predecessor_event_count(make)?;
    let tinycc27_path = report_output_path(tinycc27, "tinycc27-alias")?;
    let make_path = report_output_path(make, "make-3.82")?;
    let runner_path = report_output_path(make, "make-recipe-runner")?;
    for (index, event) in events.iter().enumerate() {
        if index < predecessor_count {
            validate_stage_event(
                "GNU Make",
                event,
                &tinycc27_path,
                crate::stagex_tinycc27::TINYCC27_FINAL_BLAKE3,
                "planned:tinycc27-materialization:exec:tinycc27-smoke:tinycc27",
            )?;
            continue;
        }
        let smoke_offset = index.saturating_sub(predecessor_count);
        match smoke_offset {
            MAKE_VERSION_OFFSET | MAKE_RECIPE_OFFSET | MAKE_MALFORMED_OFFSET => validate_stage_event(
                "GNU Make",
                event,
                &make_path,
                crate::stagex_make::MAKE_FINAL_BLAKE3,
                "planned:make-materialization:exec:make-smoke:make",
            )?,
            RECIPE_RUNNER_OFFSET => validate_stage_event(
                "GNU Make",
                event,
                &runner_path,
                crate::stagex_make::MAKE_RECIPE_RUNNER_BLAKE3,
                "planned:make-recipe-runner-materialization:exec:make-smoke:recipe-runner",
            )?,
            _ => {
                return Err(StagexTransitionError::Audit(format!(
                    "GNU Make audit has undeclared smoke offset {smoke_offset}"
                )));
            }
        }
    }
    assert_eq!(events.len(), expected_count);
    assert!(predecessor_count < expected_count);
    Ok(())
}

pub(super) fn make_predecessor_event_count(
    report: &crate::stagex_make::MakeInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_RECIPE_RUNNER_COMMAND_COUNT: u32 = 1;
    if report.recipe_runner_command_count != EXPECTED_RECIPE_RUNNER_COMMAND_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Make recipe-runner command count is {}, expected {EXPECTED_RECIPE_RUNNER_COMMAND_COUNT}",
            report.recipe_runner_command_count
        )));
    }
    let count = report
        .recipe_runner_command_count
        .checked_add(report.build_command_count)
        .ok_or_else(|| StagexTransitionError::Audit("GNU Make predecessor count overflow".to_string()))?;
    usize::try_from(count)
        .map_err(|_| StagexTransitionError::Audit("GNU Make predecessor count does not fit usize".to_string()))
}

pub(super) fn make_expected_event_count(
    report: &crate::stagex_make::MakeInventoryReport,
) -> Result<usize, StagexTransitionError> {
    const EXPECTED_SMOKE_COMMAND_COUNT: u32 = 3;
    if report.smoke_command_count != EXPECTED_SMOKE_COMMAND_COUNT {
        return Err(StagexTransitionError::Audit(format!(
            "GNU Make smoke command count is {}, expected {EXPECTED_SMOKE_COMMAND_COUNT}",
            report.smoke_command_count
        )));
    }
    let predecessor_count = make_predecessor_event_count(report)?;
    let smoke_count = usize::try_from(report.smoke_command_count)
        .map_err(|_| StagexTransitionError::Audit("GNU Make smoke count does not fit usize".to_string()))?;
    predecessor_count
        .checked_add(smoke_count)
        .and_then(|count| count.checked_add(MAKE_RECIPE_CHILD_EVENT_COUNT))
        .ok_or_else(|| StagexTransitionError::Audit("GNU Make expected event count overflow".to_string()))
}

pub(super) fn tinycc_expected_event_count(
    compile_command_count: u32,
    runtime_refresh_command_count: u32,
    boot0_command_count: u32,
    final_command_count: u32,
) -> Result<usize, StagexTransitionError> {
    let command_count = compile_command_count
        .checked_add(runtime_refresh_command_count)
        .and_then(|count| count.checked_add(boot0_command_count))
        .and_then(|count| count.checked_add(final_command_count))
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC reported command count overflow".to_string()))?;
    usize::try_from(command_count)
        .map_err(|_| StagexTransitionError::Audit("TinyCC command count does not fit usize".to_string()))?
        .checked_add(TINYCC_LINK_CHILD_EVENT_COUNT)
        .ok_or_else(|| StagexTransitionError::Audit("TinyCC expected event count overflow".to_string()))
}

trait StageOutputReport {
    const REPORT_LABEL: &'static str;
    fn find_output_path(&self, artifact_id: &str) -> Option<&Path>;
}

macro_rules! impl_stage_output_report {
    ($(($ty:path, $label:literal)),+ $(,)?) => {
        $(
            impl StageOutputReport for $ty {
                const REPORT_LABEL: &'static str = $label;

                fn find_output_path(&self, artifact_id: &str) -> Option<&Path> {
                    self.outputs
                        .iter()
                        .find(|output| output.artifact_id == artifact_id)
                        .map(|output| output.path.as_path())
                }
            }
        )+
    };
}

impl_stage_output_report!(
    (crate::stagex_mes::MesM2InventoryReport, "Mes"),
    (crate::stagex_tinycc::TccMesInventoryReport, "TinyCC"),
    (crate::stagex_tinycc27::Tinycc27InventoryReport, "TinyCC 0.9.27"),
    (crate::stagex_tcc_musl_v2::InventoryReport, "TinyCC musl-v2"),
    (crate::stagex_tcc_selfhost::InventoryReport, "TinyCC self-host"),
    (crate::stagex_m4::M4InventoryReport, "GNU M4"),
    (crate::stagex_diffutils::DiffutilsInventoryReport, "GNU diffutils"),
    (crate::stagex_tcc_musl::TccMuslInventoryReport, "musl-linked TinyCC"),
    (crate::stagex_tcc_musl_prep::TccMuslPrepInventoryReport, "TinyCC musl-prep"),
    (crate::stagex_bash::BashInventoryReport, "bash"),
    (crate::stagex_oyacc::OyaccInventoryReport, "oyacc"),
    (crate::stagex_bzip2::Bzip2InventoryReport, "bzip2"),
    (crate::stagex_sed::SedInventoryReport, "GNU sed"),
    (crate::stagex_tar::TarInventoryReport, "GNU tar"),
    (crate::stagex_gzip::GzipInventoryReport, "gzip"),
    (crate::stagex_gnu_patch::GnuPatchInventoryReport, "GNU patch"),
    (crate::stagex_make::MakeInventoryReport, "GNU Make"),
);

fn report_output_path<R: StageOutputReport>(report: &R, artifact_id: &str) -> Result<PathBuf, StagexTransitionError> {
    report
        .find_output_path(artifact_id)
        .map(Path::to_path_buf)
        .ok_or_else(|| StagexTransitionError::Audit(format!("{} report lacks output {artifact_id}", R::REPORT_LABEL)))
}

fn stage0_artifact_path(root: &Path, artifact_id: &str) -> Result<PathBuf, StagexTransitionError> {
    if let Some(expected) = crate::stagex_stage0::STAGE0_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == artifact_id)
    {
        return Ok(root.join(expected.relative_path));
    }
    if let Some(expected) = crate::stagex_stage0_full::STAGE0_FULL_EXPECTED_EXECUTABLES
        .iter()
        .find(|expected| expected.artifact_id == artifact_id)
    {
        return Ok(root.join(expected.relative_path));
    }
    Err(StagexTransitionError::Audit(format!("unknown Stage0 artifact {artifact_id}")))
}

pub(super) fn validate_audit_event(
    event: &ProtectedSeccompAuditEvent,
    expected: &ExpectedAuditEvent<'_>,
) -> Result<(), StagexTransitionError> {
    let expected_id = Some(expected.inventory_entry_id.as_str());
    let is_valid = event.policy_decision == "allowed"
        && event.executable_path == expected.executable_path
        && event.resolved_host_path == expected.executable_path
        && event.digest_hex == expected.digest_blake3
        && event.inventory_entry_id.as_deref() == expected_id;
    if is_valid {
        return Ok(());
    }
    Err(StagexTransitionError::Audit(format!(
        "event for {} did not match its path, digest, source stage, or allow decision",
        expected.executable_path.display()
    )))
}
