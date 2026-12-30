#![forbid(unsafe_code)]
#![no_std]
#![feature(register_tool)]
#![register_tool(tigerstyle)]

//! Pure, deterministic functional core for `mantle home`.
//!
//! Validates `mantle.home-manifest.v1` manifests, computes canonical BLAKE3
//! identities, plans fail-closed 3-tier home reconciliation (`immutable`,
//! `reactive`, `seeded`) with early-cutoff reactive hook selection, and plans
//! deterministic generation rollbacks with zero host I/O.

extern crate alloc;

pub mod doctor;
pub mod error;
pub mod import_hm;
pub mod ledger;
pub mod nickel_render;
pub mod planner;
pub mod schema;
pub mod snapshot;

#[cfg(test)]
mod tests;

pub use doctor::DoctorCheck;
pub use doctor::DoctorCheckStatus;
pub use doctor::DoctorObservation;
pub use doctor::DoctorReport;
pub use doctor::DoctorStatus;
pub use doctor::DoctorSummary;
pub use doctor::EXPECTED_BLOB_MODE;
pub use doctor::EXPECTED_LEDGER_MODE;
pub use doctor::EXPECTED_STATE_DIR_MODE;
pub use doctor::HOME_DOCTOR_SCHEMA;
pub use doctor::LedgerHealth;
pub use doctor::PermissionViolation;
pub use doctor::evaluate_doctor;
pub use error::HomeError;
pub use import_hm::HM_IMPORT_MAX_FILE_BYTES;
pub use import_hm::HM_IMPORT_MAX_STORE_ASSET_BYTES;
pub use import_hm::HmEntryDisposition;
pub use import_hm::HmImportBuild;
pub use import_hm::HmImportSummary;
pub use import_hm::HmImportedFile;
pub use import_hm::HmSkipReason;
pub use import_hm::HmSkippedEntry;
pub use import_hm::INLINE_STORE_FILE_THRESHOLD_BYTES;
pub use import_hm::MAX_SECRET_MARKER_LEN;
pub use import_hm::NIRI_RELOAD_HOOK;
pub use import_hm::ONIX_THEME_SEED_HOOK;
pub use import_hm::build_imported_manifest;
pub use import_hm::classify_hm_entry;
pub use import_hm::contains_plaintext_secret_marker;
pub use import_hm::contains_plaintext_secret_marker_bytes;
pub use import_hm::default_reload_hook_argv;
pub use import_hm::is_store_backed_path;
pub use import_hm::is_systemd_wants_dir;
pub use nickel_render::render_manifest_nickel;

/// Alias for `HomeError` used by external callers referencing `HomeCoreError`.
pub type HomeCoreError = HomeError;
pub use ledger::BackupEntry;
pub use ledger::GenerationExpectation;
pub use ledger::GenerationSummary;
pub use ledger::HOME_LEDGER_SCHEMA;
pub use ledger::HOME_LEDGER_VERSION;
pub use ledger::HomeGeneration;
pub use ledger::HomeLedger;
pub use ledger::MAX_GENERATIONS;
pub use ledger::ManagedFileRecord;
pub use ledger::ManagedUnitRecord;
pub use ledger::MaterializationKind;
pub use ledger::check_expected_generation;
pub use ledger::parse_generation_expectation;
pub use ledger::summarize_generations;
pub use planner::ApplyTargetKind;
pub use planner::ConflictPolicy;
pub use planner::ConflictReason;
pub use planner::DiffEntry;
pub use planner::DriftKind;
pub use planner::HomeApplyPlan;
pub use planner::HomeConflict;
pub use planner::HomeDiffReport;
pub use planner::HomeRollbackPlan;
pub use planner::HomeStatusReport;
pub use planner::PlanAction;
pub use planner::PlannedFileAction;
pub use planner::PlannedUnitAction;
pub use planner::RollbackFileAction;
pub use planner::RollbackUnitAction;
pub use planner::ScheduledReloadHook;
pub use planner::TierCounts;
pub use planner::plan_home_apply;
pub use planner::plan_home_diff;
pub use planner::plan_home_rollback;
pub use planner::plan_home_status;
pub use planner::resolve_rollback_target_id;
pub use schema::BLAKE3_HEX_LEN;
pub use schema::CredentialProvider;
pub use schema::CredentialSpec;
pub use schema::DEFAULT_IMMUTABLE_MODE;
pub use schema::DEFAULT_REACTIVE_MODE;
pub use schema::DEFAULT_SEEDED_MODE;
pub use schema::DEFAULT_UNIT_MODE;
pub use schema::FileOwnershipMode;
pub use schema::FilePermissions;
pub use schema::HOME_MANIFEST_SCHEMA;
pub use schema::HOME_MANIFEST_VERSION;
pub use schema::HOME_PROFILE_REL_PATH;
pub use schema::HomeFileSpec;
pub use schema::HomeManifest;
pub use schema::MAX_CONTENT_BYTES;
pub use schema::MAX_CREDENTIALS;
pub use schema::MAX_ENABLED_UNIT_TARGETS;
pub use schema::MAX_FILES;
pub use schema::MAX_HOOK_ARG_BYTES;
pub use schema::MAX_HOOK_ARGS;
pub use schema::MAX_IDENTIFIER_BYTES;
pub use schema::MAX_PACKAGES;
pub use schema::MAX_PATH_BYTES;
pub use schema::MAX_PATH_DEPTH;
pub use schema::MAX_PERMISSION_MODE;
pub use schema::MAX_RELOAD_HOOKS;
pub use schema::MAX_SOURCE_ASSET_BYTES;
pub use schema::MAX_UNIT_BYTES;
pub use schema::MAX_USER_UNITS;
pub use schema::NamedPackage;
pub use schema::PackageSpec;
pub use schema::SYSTEMD_USER_UNIT_DIR;
pub use schema::content_blake3;
pub use schema::is_systemd_drop_in_dir;
pub use schema::is_valid_systemd_user_drop_in_path;
pub use schema::unit_relative_path;
pub use schema::unit_wants_relative_path;
pub use schema::validate_blake3_hex;
pub use schema::validate_relative_home_path;
pub use schema::validate_reload_hook_argv;
pub use schema::validate_systemd_target_name;
pub use schema::validate_unit_name;
pub use snapshot::FsEntryState;
pub use snapshot::FsSnapshot;
pub use snapshot::SourceFileInfo;
