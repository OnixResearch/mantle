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

pub mod error;
pub mod ledger;
pub mod planner;
pub mod schema;
pub mod snapshot;

#[cfg(test)]
mod tests;

pub use error::HomeError;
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
pub use schema::HomeFileSpec;
pub use schema::HomeManifest;
pub use schema::MAX_CONTENT_BYTES;
pub use schema::MAX_CREDENTIALS;
pub use schema::MAX_FILES;
pub use schema::MAX_HOOK_ARG_BYTES;
pub use schema::MAX_HOOK_ARGS;
pub use schema::MAX_IDENTIFIER_BYTES;
pub use schema::MAX_PACKAGES;
pub use schema::MAX_PATH_BYTES;
pub use schema::MAX_PATH_DEPTH;
pub use schema::MAX_PERMISSION_MODE;
pub use schema::MAX_RELOAD_HOOKS;
pub use schema::MAX_UNIT_BYTES;
pub use schema::MAX_USER_UNITS;
pub use schema::NamedPackage;
pub use schema::PackageSpec;
pub use schema::SYSTEMD_USER_UNIT_DIR;
pub use schema::content_blake3;
pub use schema::unit_relative_path;
pub use schema::validate_blake3_hex;
pub use schema::validate_relative_home_path;
pub use schema::validate_reload_hook_argv;
pub use schema::validate_unit_name;
pub use snapshot::FsEntryState;
pub use snapshot::FsSnapshot;
pub use snapshot::SourceFileInfo;
