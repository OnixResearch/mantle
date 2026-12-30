//! Pure generation ledger (`generations.json`), CAS fencing, and rollback metadata.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::HomeError;
use crate::schema::CredentialSpec;
use crate::schema::FileOwnershipMode;
use crate::schema::FilePermissions;
use crate::schema::MAX_CREDENTIALS;
use crate::schema::MAX_RELOAD_HOOKS;
use crate::schema::MAX_USER_UNITS;
use crate::schema::PackageSpec;
use crate::schema::check_count_bound;
use crate::schema::default_empty_credentials;
use crate::schema::default_empty_enabled_units;
use crate::schema::default_empty_packages;
use crate::schema::default_empty_reload_hooks;
use crate::schema::default_none_string;
use crate::schema::unit_relative_path;
use crate::schema::validate_blake3_hex;
use crate::schema::validate_enabled_user_units;
use crate::schema::validate_identifier;
use crate::schema::validate_relative_home_path;
use crate::schema::validate_reload_hook_argv;
use crate::schema::validate_unit_name;

pub const HOME_LEDGER_SCHEMA: &str = "mantle.home-ledger.v1";
pub const HOME_LEDGER_VERSION: u32 = 1;
pub const MAX_GENERATIONS: u32 = 1_024;

/// How a managed target is materialized on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MaterializationKind {
    RegularFile,
    Symlink,
}

/// Recorded state of one managed file in a generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedFileRecord {
    pub path: String,
    pub mode: FileOwnershipMode,
    pub materialization: MaterializationKind,
    pub blake3: String,
    #[serde(default = "default_none_u32", skip_serializing_if = "Option::is_none")]
    pub permissions: Option<u32>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub blob_blake3: Option<String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub reload_hook: Option<String>,
}

/// Recorded state of one managed systemd user unit in a generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedUnitRecord {
    pub unit_name: String,
    pub path: String,
    pub blake3: String,
    pub blob_blake3: String,
    pub permissions: u32,
}

/// Backup of a pre-existing target replaced under `--adopt` so rollback can restore it faithfully.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum BackupEntry {
    Absent,
    RegularFile { blob_blake3: String, permissions: u32 },
    Symlink { target: String },
}

/// One persisted `mantle home` generation entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeGeneration {
    pub generation: u64,
    #[serde(default = "default_none_u64", skip_serializing_if = "Option::is_none")]
    pub parent_generation: Option<u64>,
    pub user: String,
    pub manifest_blake3: String,
    #[serde(default = "default_empty_packages")]
    pub packages: Vec<PackageSpec>,
    #[serde(default = "default_empty_string_map", skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_bins: BTreeMap<String, String>,
    #[serde(default = "default_none_string", skip_serializing_if = "Option::is_none")]
    pub profile_dir: Option<String>,
    #[serde(default = "default_empty_managed_files")]
    pub files: BTreeMap<String, ManagedFileRecord>,
    #[serde(default = "default_empty_managed_units")]
    pub user_units: BTreeMap<String, ManagedUnitRecord>,
    #[serde(default = "default_empty_enabled_units", skip_serializing_if = "BTreeMap::is_empty")]
    pub enabled_user_units: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_empty_credentials")]
    pub credentials: BTreeMap<String, CredentialSpec>,
    #[serde(default = "default_empty_reload_hooks")]
    pub reload_hooks: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_empty_backups")]
    pub backup_blobs: BTreeMap<String, BackupEntry>,
    #[serde(default = "default_empty_strings", skip_serializing_if = "Vec::is_empty")]
    pub pending_hooks: Vec<String>,
    #[serde(default = "default_empty_strings", skip_serializing_if = "Vec::is_empty")]
    pub pending_credentials: Vec<String>,
    #[serde(default = "default_empty_strings", skip_serializing_if = "Vec::is_empty")]
    pub pending_units: Vec<String>,
}

/// Top-level `generations.json` ledger persisted under `<state_dir>`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeLedger {
    pub schema: String,
    pub version: u32,
    #[serde(default = "default_none_u64", skip_serializing_if = "Option::is_none")]
    pub active_generation: Option<u64>,
    pub next_generation: u64,
    #[serde(default = "default_empty_generations")]
    pub generations: BTreeMap<u64, HomeGeneration>,
}

/// Parsed compare-and-swap `--expect-generation` fence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GenerationExpectation {
    Any,
    Empty,
    Generation { generation: u64 },
}

/// Concise summary row for `mantle home generations`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GenerationSummary {
    pub generation: u64,
    pub active: bool,
    pub parent_generation: Option<u64>,
    pub user: String,
    pub manifest_blake3: String,
    pub immutable_count: u32,
    pub reactive_count: u32,
    pub seeded_count: u32,
    pub file_count: u32,
    pub unit_count: u32,
    pub package_count: u32,
    pub credential_count: u32,
}

impl HomeLedger {
    /// Construct a fresh empty ledger starting at generation 1.
    pub fn empty() -> Self {
        Self {
            schema: HOME_LEDGER_SCHEMA.to_string(),
            version: HOME_LEDGER_VERSION,
            active_generation: None,
            next_generation: 1,
            generations: BTreeMap::new(),
        }
    }

    /// Borrow the currently active generation, if any.
    pub fn active(&self) -> Option<&HomeGeneration> {
        let active_id = self.active_generation?;
        self.generations.get(&active_id)
    }

    /// Validate structural and cryptographic ledger invariants.
    pub fn validate(&self) -> Result<(), HomeError> {
        if self.schema != HOME_LEDGER_SCHEMA {
            return Err(HomeError::InvalidLedger {
                reason: format!("expected schema '{HOME_LEDGER_SCHEMA}', got '{}'", self.schema),
            });
        }
        if self.version != HOME_LEDGER_VERSION {
            return Err(HomeError::InvalidLedger {
                reason: format!("expected version {HOME_LEDGER_VERSION}, got {}", self.version),
            });
        }
        if self.next_generation == 0 {
            return Err(HomeError::InvalidLedger {
                reason: String::from("next_generation must be >= 1"),
            });
        }
        let is_within_bound = u32::try_from(self.generations.len()).is_ok_and(|count| count <= MAX_GENERATIONS);
        if !is_within_bound {
            return Err(HomeError::BoundExceeded {
                field: String::from("ledger.generations"),
                limit: MAX_GENERATIONS,
            });
        }
        if let Some(active_id) = self.active_generation
            && !self.generations.contains_key(&active_id)
        {
            return Err(HomeError::InvalidLedger {
                reason: format!("active_generation {active_id} is missing from generations map"),
            });
        }
        for (&key, record) in &self.generations {
            validate_generation_entry(key, record, self.next_generation)?;
        }
        Ok(())
    }

    /// Evict the oldest non-active generations until at most `max_entries` remain.
    pub fn prune_oldest_non_active(&mut self, max_entries: u32) -> Vec<u64> {
        let Ok(limit) = usize::try_from(max_entries) else {
            return Vec::new();
        };
        let to_prune = self.generations.len().saturating_sub(limit);
        let mut pruned = Vec::with_capacity(to_prune);
        for _ in 0..to_prune {
            let oldest = self.generations.keys().copied().find(|&gen_id| Some(gen_id) != self.active_generation);
            let Some(victim) = oldest else {
                break;
            };
            let _ = self.generations.remove(&victim);
            pruned.push(victim);
        }
        pruned
    }
}

/// Parse `--expect-generation <N|empty>` into a typed `GenerationExpectation`.
pub fn parse_generation_expectation(raw: &str) -> Result<GenerationExpectation, HomeError> {
    if raw == "empty" {
        return Ok(GenerationExpectation::Empty);
    }
    let parsed = raw.parse::<u64>().map_err(|_| HomeError::InvalidGenerationExpectation { value: raw.to_string() })?;
    if parsed == 0 {
        return Err(HomeError::InvalidGenerationExpectation { value: raw.to_string() });
    }
    Ok(GenerationExpectation::Generation { generation: parsed })
}

/// Enforce the compare-and-swap generation fence before mutating state.
pub fn check_expected_generation(expectation: GenerationExpectation, actual: Option<u64>) -> Result<(), HomeError> {
    match expectation {
        GenerationExpectation::Any => Ok(()),
        GenerationExpectation::Empty => match actual {
            None => Ok(()),
            Some(_) => Err(HomeError::GenerationMismatch { expected: None, actual }),
        },
        GenerationExpectation::Generation { generation } => {
            if actual == Some(generation) {
                Ok(())
            } else {
                Err(HomeError::GenerationMismatch {
                    expected: Some(generation),
                    actual,
                })
            }
        }
    }
}

/// Produce deterministic sorted summary rows for all retained generations.
pub fn summarize_generations(ledger: &HomeLedger) -> Result<Vec<GenerationSummary>, HomeError> {
    ledger.validate()?;
    let mut rows = Vec::with_capacity(ledger.generations.len());
    for record in ledger.generations.values() {
        let mut immutable_count: u32 = 0;
        let mut reactive_count: u32 = 0;
        let mut seeded_count: u32 = 0;
        for file in record.files.values() {
            match file.mode {
                FileOwnershipMode::Immutable => immutable_count = immutable_count.saturating_add(1),
                FileOwnershipMode::Reactive => reactive_count = reactive_count.saturating_add(1),
                FileOwnershipMode::Seeded => seeded_count = seeded_count.saturating_add(1),
            }
        }
        rows.push(GenerationSummary {
            generation: record.generation,
            active: ledger.active_generation == Some(record.generation),
            parent_generation: record.parent_generation,
            user: record.user.clone(),
            manifest_blake3: record.manifest_blake3.clone(),
            immutable_count,
            reactive_count,
            seeded_count,
            file_count: count_to_u32(record.files.len(), "generation.files")?,
            unit_count: count_to_u32(record.user_units.len(), "generation.user_units")?,
            package_count: count_to_u32(record.packages.len(), "generation.packages")?,
            credential_count: count_to_u32(record.credentials.len(), "generation.credentials")?,
        });
    }
    Ok(rows)
}

fn validate_generation_entry(key: u64, record: &HomeGeneration, next_generation: u64) -> Result<(), HomeError> {
    if key == 0 || key != record.generation {
        return Err(HomeError::InvalidLedger {
            reason: format!("generation key {key} does not match record generation {}", record.generation),
        });
    }
    if key >= next_generation {
        return Err(HomeError::InvalidLedger {
            reason: format!("generation {key} is >= next_generation {next_generation}"),
        });
    }
    validate_blake3_hex("generation.manifest_blake3", &record.manifest_blake3)?;
    validate_ledger_profile_bins(&record.profile_bins)?;
    validate_ledger_profile_dir(record.profile_dir.as_deref())?;
    validate_ledger_files(&record.files)?;
    validate_ledger_units(&record.user_units)?;
    validate_enabled_user_units(&record.enabled_user_units, &record.user_units)?;
    validate_ledger_backups(&record.backup_blobs)?;
    validate_ledger_reload_hooks(&record.reload_hooks)?;
    validate_ledger_pending_ids("ledger.pending_hooks", &record.pending_hooks, MAX_RELOAD_HOOKS)?;
    validate_ledger_pending_ids("ledger.pending_credentials", &record.pending_credentials, MAX_CREDENTIALS)?;
    validate_ledger_pending_units(&record.pending_units)?;
    Ok(())
}

fn validate_ledger_profile_bins(profile_bins: &BTreeMap<String, String>) -> Result<(), HomeError> {
    for (bin_name, target_path) in profile_bins {
        if bin_name.is_empty()
            || bin_name == "."
            || bin_name == ".."
            || bin_name.contains('/')
            || bin_name.contains('\\')
            || bin_name.contains('\0')
            || bin_name.chars().any(char::is_control)
        {
            return Err(HomeError::InvalidLedger {
                reason: format!("invalid profile_bins entry name '{bin_name}'"),
            });
        }
        if !target_path.starts_with('/')
            || target_path.contains('\0')
            || target_path.chars().any(char::is_control)
            || target_path.split('/').any(|seg| seg == "..")
        {
            return Err(HomeError::InvalidLedger {
                reason: format!("invalid profile_bins target '{target_path}' for '{bin_name}'"),
            });
        }
    }
    Ok(())
}

fn validate_ledger_profile_dir(profile_dir: Option<&str>) -> Result<(), HomeError> {
    if let Some(dir) = profile_dir
        && (!dir.starts_with('/')
            || dir.contains('\0')
            || dir.chars().any(char::is_control)
            || dir.split('/').any(|seg| seg == ".."))
    {
        return Err(HomeError::InvalidLedger {
            reason: format!("invalid profile_dir '{dir}'"),
        });
    }
    Ok(())
}

fn validate_ledger_pending_units(pending_units: &[String]) -> Result<(), HomeError> {
    check_count_bound(pending_units.len(), MAX_USER_UNITS, "ledger.pending_units")?;
    for unit_name in pending_units {
        validate_unit_name(unit_name)?;
    }
    Ok(())
}

fn validate_ledger_files(files: &BTreeMap<String, ManagedFileRecord>) -> Result<(), HomeError> {
    for (path, rec) in files {
        if path != &rec.path {
            return Err(HomeError::InvalidLedger {
                reason: format!("file key '{path}' does not match record path '{}'", rec.path),
            });
        }
        validate_relative_home_path("ledger.files", path)?;
        validate_blake3_hex("ledger.files.blake3", &rec.blake3)?;
        if let Some(blob) = &rec.blob_blake3 {
            validate_blake3_hex("ledger.files.blob_blake3", blob)?;
        }
        if let Some(mode) = rec.permissions {
            validate_ledger_permissions(path, mode)?;
        }
        if let Some(hook) = &rec.reload_hook {
            validate_identifier("ledger.files.reload_hook", hook)?;
        }
    }
    Ok(())
}

fn validate_ledger_units(units: &BTreeMap<String, ManagedUnitRecord>) -> Result<(), HomeError> {
    for (unit_name, rec) in units {
        if unit_name != &rec.unit_name {
            return Err(HomeError::InvalidLedger {
                reason: format!("unit key '{unit_name}' does not match record unit_name '{}'", rec.unit_name),
            });
        }
        validate_unit_name(unit_name)?;
        let expected_path = unit_relative_path(unit_name);
        if rec.path != expected_path {
            return Err(HomeError::InvalidLedger {
                reason: format!("unit '{unit_name}' path '{}' does not match canonical '{expected_path}'", rec.path),
            });
        }
        validate_ledger_permissions(&rec.path, rec.permissions)?;
        validate_blake3_hex("ledger.user_units.blake3", &rec.blake3)?;
        validate_blake3_hex("ledger.user_units.blob_blake3", &rec.blob_blake3)?;
    }
    Ok(())
}

fn validate_ledger_backups(backups: &BTreeMap<String, BackupEntry>) -> Result<(), HomeError> {
    for (path, entry) in backups {
        validate_relative_home_path("ledger.backup_blobs", path)?;
        match entry {
            BackupEntry::Absent => {}
            BackupEntry::RegularFile {
                blob_blake3,
                permissions,
            } => {
                validate_blake3_hex("ledger.backup_blobs.blob_blake3", blob_blake3)?;
                validate_ledger_permissions(path, *permissions)?;
            }
            BackupEntry::Symlink { target } => {
                if target.is_empty() || target.contains('\0') || target.chars().any(char::is_control) {
                    return Err(HomeError::InvalidLedger {
                        reason: format!("backup_blobs '{path}' symlink target is empty or contains control characters"),
                    });
                }
            }
        }
    }
    Ok(())
}

fn validate_ledger_reload_hooks(hooks: &BTreeMap<String, Vec<String>>) -> Result<(), HomeError> {
    check_count_bound(hooks.len(), MAX_RELOAD_HOOKS, "ledger.reload_hooks")?;
    for (name, argv) in hooks {
        validate_identifier("ledger.reload_hooks.name", name)?;
        validate_reload_hook_argv(name, argv)?;
    }
    Ok(())
}

fn validate_ledger_pending_ids(field: &str, ids: &[String], limit: u32) -> Result<(), HomeError> {
    check_count_bound(ids.len(), limit, field)?;
    for id in ids {
        validate_identifier(field, id)?;
    }
    Ok(())
}

fn validate_ledger_permissions(path: &str, mode: u32) -> Result<(), HomeError> {
    FilePermissions::from_mode(mode).map_err(|_| HomeError::InvalidPermissions {
        path: path.to_string(),
        reason: format!("mode 0o{mode:o} must be within 0o001..=0o777"),
    })?;
    Ok(())
}

fn count_to_u32(len: usize, field: &str) -> Result<u32, HomeError> {
    u32::try_from(len).map_err(|_| HomeError::BoundExceeded {
        field: field.to_string(),
        limit: u32::MAX,
    })
}

fn default_none_u32() -> Option<u32> {
    None
}

fn default_none_u64() -> Option<u64> {
    None
}

fn default_empty_managed_files() -> BTreeMap<String, ManagedFileRecord> {
    BTreeMap::new()
}

fn default_empty_managed_units() -> BTreeMap<String, ManagedUnitRecord> {
    BTreeMap::new()
}

fn default_empty_backups() -> BTreeMap<String, BackupEntry> {
    BTreeMap::new()
}

fn default_empty_generations() -> BTreeMap<u64, HomeGeneration> {
    BTreeMap::new()
}

fn default_empty_strings() -> Vec<String> {
    Vec::new()
}

fn default_empty_string_map() -> BTreeMap<String, String> {
    BTreeMap::new()
}
