// machine-artifact-public: operator-diagnostics.doctor-report
// machine-artifact-public: runtime.diagnostic-fingerprint
use std::ffi::CString;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use clap::ValueEnum;
use serde::Serialize;

const SANDBOX_SHELL_PLACEHOLDER: &str = "/bin/sh";
const SANDBOX_SHELL_DEFAULT: &str = match option_env!("SNIX_BUILD_SANDBOX_SHELL") {
    Some(path) => path,
    None => SANDBOX_SHELL_PLACEHOLDER,
};
pub(crate) const BWRAP_PATH_ENV: &str = "SNIX_BUILD_BWRAP";
const MAX_NIX_STORE_SCAN_ENTRIES: u32 = 200_000;
const MAX_PARENT_ASCENT: u32 = 64;
const MAX_REDACTED_SUMMARY_COUNT: u32 = 4_096;
const MAX_SUBSTITUTER_SUMMARY_COUNT: u32 = 1_024;
const RUNTIME_FINGERPRINT_SCHEMA: &str = "mantle-runtime-fingerprint-v1";
pub const RUNTIME_FINGERPRINT_PREFIX: &str = "mantle-runtime-fingerprint";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum DoctorProfile {
    #[default]
    Build,
    SelfBuild,
}

impl DoctorProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::SelfBuild => "self-build",
        }
    }

    fn needs_nightly_toolchain(self) -> bool {
        matches!(self, Self::SelfBuild)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeFingerprintTriggerInput<'a> {
    pub verbose: bool,
    pub log_level: Option<&'a str>,
    pub diagnostic_mode: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RuntimeFingerprintModeFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hermeticity_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substitution_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substituter_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_compat_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signing_key_selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_public_key_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_unsigned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_ticket_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment_value_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_argv_count: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeFingerprintInput {
    pub mantle_version: String,
    pub command: String,
    pub logical_store_prefix: String,
    pub physical_store_dir: String,
    pub state_dir: String,
    pub json_mode: bool,
    pub verbosity_source: String,
    pub modes: RuntimeFingerprintModeFields,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeDiagnosticFingerprint {
    pub schema: &'static str,
    pub mantle_version: String,
    pub command: String,
    pub logical_store_prefix: String,
    pub physical_store_dir: String,
    pub state_dir: String,
    pub json_mode: bool,
    pub verbosity_source: String,
    pub diagnostic_scope: &'static str,
    #[serde(flatten)]
    pub modes: RuntimeFingerprintModeFields,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeSecretInputs<'a> {
    pub signing_key_path: Option<&'a str>,
    pub trusted_public_keys: &'a [&'a str],
    pub bearer_tickets: &'a [&'a str],
    pub environment_values: &'a [&'a str],
    pub raw_argv: &'a [&'a str],
}

pub fn runtime_fingerprint_verbosity_source(input: RuntimeFingerprintTriggerInput<'_>) -> Option<String> {
    if input.verbose {
        return Some("verbose-flag".to_string());
    }
    if let Some(level) = input.log_level {
        let normalized = normalize_log_level(level);
        if explicit_log_level_is_talkative(&normalized) {
            return Some(format!("log-level-{normalized}"));
        }
    }
    if input.diagnostic_mode {
        return Some("diagnostic-mode".to_string());
    }
    None
}

pub fn build_runtime_fingerprint(input: RuntimeFingerprintInput) -> RuntimeDiagnosticFingerprint {
    assert!(!input.mantle_version.is_empty(), "mantle_version must not be empty");
    assert!(!input.command.is_empty(), "command label must not be empty");
    assert!(input.logical_store_prefix.starts_with('/'), "logical store prefix must be absolute");
    assert!(!input.physical_store_dir.is_empty(), "physical store dir must not be empty");
    assert!(!input.state_dir.is_empty(), "state dir must not be empty");
    assert!(!input.verbosity_source.is_empty(), "verbosity source must not be empty");
    RuntimeDiagnosticFingerprint {
        schema: RUNTIME_FINGERPRINT_SCHEMA,
        mantle_version: input.mantle_version,
        command: input.command,
        logical_store_prefix: input.logical_store_prefix,
        physical_store_dir: input.physical_store_dir,
        state_dir: input.state_dir,
        json_mode: input.json_mode,
        verbosity_source: input.verbosity_source,
        diagnostic_scope: "selected-runtime-context-only",
        modes: input.modes,
    }
}

pub fn render_runtime_fingerprint(fingerprint: &RuntimeDiagnosticFingerprint) -> Result<String, serde_json::Error> {
    assert_eq!(fingerprint.schema, RUNTIME_FINGERPRINT_SCHEMA);
    assert!(!fingerprint.command.is_empty(), "command label must not be empty");
    let payload = serde_json::to_string(fingerprint)?;
    Ok(format!("{RUNTIME_FINGERPRINT_PREFIX} {payload}"))
}

#[cfg(test)]
pub fn summarize_runtime_secrets(input: RuntimeSecretInputs<'_>) -> RuntimeFingerprintModeFields {
    RuntimeFingerprintModeFields {
        signing_key_selected: Some(input.signing_key_path.is_some()),
        trusted_public_key_count: Some(bounded_runtime_count(input.trusted_public_keys.len())),
        bearer_ticket_count: Some(bounded_runtime_count(input.bearer_tickets.len())),
        environment_value_count: Some(bounded_runtime_count(input.environment_values.len())),
        raw_argv_count: Some(bounded_runtime_count(input.raw_argv.len())),
        ..RuntimeFingerprintModeFields::default()
    }
}

pub fn bounded_runtime_count<Count>(count: Count) -> u32
where Count: TryInto<u64> {
    let Ok(count_u64) = count.try_into() else {
        return MAX_REDACTED_SUMMARY_COUNT;
    };
    let bounded_count = count_u64.min(u64::from(MAX_REDACTED_SUMMARY_COUNT));
    match u32::try_from(bounded_count) {
        Ok(count_u32) => count_u32,
        Err(_) => MAX_REDACTED_SUMMARY_COUNT,
    }
}

pub fn count_substituters(value: &str) -> u32 {
    let mut count = 0_u32;
    for entry in value.split(',') {
        if entry.trim().is_empty() {
            continue;
        }
        if count == MAX_SUBSTITUTER_SUMMARY_COUNT {
            break;
        }
        count = count.saturating_add(1);
    }
    count
}

fn normalize_log_level(level: &str) -> String {
    level.trim().to_ascii_lowercase()
}

fn explicit_log_level_is_talkative(normalized_level: &str) -> bool {
    matches!(normalized_level, "trace" | "debug" | "info")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreflightStatus {
    Ok,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PreflightCheck {
    pub id: &'static str,
    pub status: PreflightStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PreflightReport {
    pub schema: &'static str,
    pub command: &'static str,
    pub profile: DoctorProfile,
    pub ok: bool,
    pub checks: Vec<PreflightCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_fuse_repair: Option<crate::stale_fuse_reaper::StaleMountRepairReport>,
}

#[derive(Clone, Copy, Debug)]
pub struct DoctorRequest<'a> {
    pub profile: DoctorProfile,
    pub store_dir: &'a Path,
    pub state_dir: &'a Path,
}

/// Only ambient reads inside the doctor collector pass through this boundary.
/// Filesystem probes and SelfBuild's nightly subprocess checks remain unchanged.
pub(crate) trait DoctorEnvironmentReader {
    fn var_os(&mut self, key: &'static str) -> Option<OsString>;
}

struct ProcessDoctorEnvironment;

impl DoctorEnvironmentReader for ProcessDoctorEnvironment {
    fn var_os(&mut self, key: &'static str) -> Option<OsString> {
        std::env::var_os(key)
    }
}

pub fn collect_doctor_report(
    request: DoctorRequest<'_>,
) -> Result<PreflightReport, mantle_application_contract::CapabilityError> {
    collect_doctor_report_with_env(request, &mut ProcessDoctorEnvironment)
}

pub(crate) fn collect_doctor_report_with_env(
    request: DoctorRequest<'_>,
    environment: &mut impl DoctorEnvironmentReader,
) -> Result<PreflightReport, mantle_application_contract::CapabilityError> {
    assert!(!request.store_dir.as_os_str().is_empty(), "store_dir must not be empty");
    assert!(!request.state_dir.as_os_str().is_empty(), "state_dir must not be empty");

    use mantle_application_contract::ApplicationOutcome;
    use mantle_application_contract::CapabilityError;
    use mantle_application_contract::diagnostics::classify_doctor;
    use mantle_application_contract::diagnostics::doctor_probes;
    use mantle_application_contract::diagnostics::plan_doctor;

    let needs_nightly = request.profile.needs_nightly_toolchain();
    let plan =
        plan_doctor(needs_nightly).map_err(|error| CapabilityError::new(error.code(), "planning doctor probes"))?;
    let mut port = HostDoctorProbePort {
        request,
        environment: CountingDoctorEnvironment {
            inner: environment,
            reads: 0,
        },
    };
    let probes = doctor_probes(needs_nightly);
    let (mut checks, observations) = run_doctor_probes(&mut port, &probes, plan.effects.len());
    let is_ok = checks.iter().all(|check| check.status == PreflightStatus::Ok);
    match classify_doctor(&plan, &observations, is_ok) {
        ApplicationOutcome::Completed | ApplicationOutcome::Failed { .. } => {}
        _ => {
            return Err(CapabilityError::new(
                "doctor-observation-mismatch",
                "doctor probes contradicted their admitted profile",
            ));
        }
    }
    append_advisory_doctor_checks(&mut checks);
    Ok(PreflightReport {
        schema: "crunch-doctor-report-v1",
        command: "doctor",
        profile: request.profile,
        ok: is_ok,
        checks,
        stale_fuse_repair: None,
    })
}

fn run_doctor_probes<E: DoctorEnvironmentReader>(
    port: &mut HostDoctorProbePort<'_, E>,
    probes: &[mantle_application_contract::diagnostics::DoctorProbe],
    effect_count: usize,
) -> (Vec<PreflightCheck>, Vec<mantle_application_contract::Observation>) {
    use mantle_application_contract::EffectId;
    use mantle_application_contract::EffectKind;
    use mantle_application_contract::EffectMeasure;
    use mantle_application_contract::EffectOutput;
    use mantle_application_contract::Observation;
    use mantle_application_contract::ObservationStatus;
    use mantle_application_contract::diagnostics::DOCTOR_ENVIRONMENT_EFFECT;

    let mut checks = Vec::with_capacity(probes.len());
    let mut observations = Vec::with_capacity(effect_count);
    for &probe in probes {
        let check = port.probe(probe);
        let is_valid = check.id == probe.id();
        observations.push(Observation {
            effect_id: EffectId(check.id.to_string()),
            kind: probe.authority(),
            status: if is_valid && check.status == PreflightStatus::Ok {
                ObservationStatus::Succeeded
            } else {
                ObservationStatus::Failed
            },
            output: EffectOutput::None,
            usage: EffectMeasure::Calls(1),
            diagnostics_code: (check.status == PreflightStatus::Failed)
                .then(|| "doctor-prerequisite-failed".to_string()),
        });
        checks.push(check);
    }
    observations.push(Observation {
        effect_id: EffectId(DOCTOR_ENVIRONMENT_EFFECT.to_string()),
        kind: EffectKind::ReadEnvironment,
        status: ObservationStatus::Succeeded,
        output: EffectOutput::None,
        usage: EffectMeasure::Calls(port.environment.reads),
        diagnostics_code: None,
    });
    (checks, observations)
}

struct CountingDoctorEnvironment<'a, E> {
    inner: &'a mut E,
    reads: u32,
}

impl<E: DoctorEnvironmentReader> DoctorEnvironmentReader for CountingDoctorEnvironment<'_, E> {
    fn var_os(&mut self, key: &'static str) -> Option<OsString> {
        self.reads = self.reads.saturating_add(1);
        self.inner.var_os(key)
    }
}

trait DoctorProbePort {
    fn probe(&mut self, probe: mantle_application_contract::diagnostics::DoctorProbe) -> PreflightCheck;
}

struct HostDoctorProbePort<'a, E> {
    request: DoctorRequest<'a>,
    environment: CountingDoctorEnvironment<'a, E>,
}

impl<E: DoctorEnvironmentReader> DoctorProbePort for HostDoctorProbePort<'_, E> {
    fn probe(&mut self, probe: mantle_application_contract::diagnostics::DoctorProbe) -> PreflightCheck {
        use mantle_application_contract::diagnostics::DoctorProbe;
        match probe {
            DoctorProbe::NightlyToolchain => check_nightly_toolchain_visibility(),
            DoctorProbe::Sandbox => check_bwrap_visibility(&mut self.environment),
            DoctorProbe::Shell => check_sandbox_shell_availability(&mut self.environment),
            DoctorProbe::Fuse => check_fusermount3_availability(&mut self.environment),
            DoctorProbe::StateDirectory => {
                check_directory_writable("state-dir", self.request.state_dir, "state directory")
            }
            DoctorProbe::StoreDirectory => {
                check_directory_writable("store-dir", self.request.store_dir, "store directory")
            }
            DoctorProbe::WorkRoot => check_work_root(self.request.state_dir),
        }
    }
}

impl PreflightReport {
    pub fn render_human(&self) -> String {
        assert!(!self.checks.is_empty(), "doctor report must include at least one check");
        let failed_count = self.failed_count();
        let mut out = String::new();
        out.push_str(&format!("doctor profile: {}\n", self.profile.as_str()));
        if self.ok {
            out.push_str("status: ok\n");
        } else {
            let noun = if failed_count == 1 {
                "prerequisite"
            } else {
                "prerequisites"
            };
            out.push_str(&format!("status: failed ({failed_count} {noun} failed)\n"));
        }
        for check in &self.checks {
            let marker = if check.status == PreflightStatus::Ok {
                "ok"
            } else {
                "failed"
            };
            out.push_str(&format!("- [{marker}] {}: {}\n", check.id, check.summary));
            if let Some(detail) = &check.detail {
                out.push_str(&format!("  {detail}\n"));
            }
        }
        if let Some(repair) = &self.stale_fuse_repair {
            out.push_str(&format!(
                "stale-fuse-repair: discovered={} reaped={} active_skipped={} failed={}\n",
                repair.discovered_mounts.len(),
                repair.reaped_mounts.len(),
                repair.active_mounts_skipped.len(),
                repair.failed_unmounts.len(),
            ));
            for mount in &repair.reaped_mounts {
                out.push_str(&format!("  reaped: {mount}\n"));
            }
            for failed in &repair.failed_unmounts {
                out.push_str(&format!("  failed: {} ({})\n", failed.mount_path, failed.reason));
            }
        }
        out
    }

    pub fn render_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn failed_count(&self) -> u32 {
        let failed_count = self.checks.iter().filter(|check| check.status == PreflightStatus::Failed).count();
        bounded_runtime_count(failed_count)
    }
}

fn ok_check(id: &'static str, summary: String, detail: Option<String>) -> PreflightCheck {
    assert!(!summary.is_empty(), "ok summary must not be empty");
    PreflightCheck {
        id,
        status: PreflightStatus::Ok,
        summary,
        detail,
    }
}

fn failed_check(id: &'static str, summary: String, detail: Option<String>) -> PreflightCheck {
    assert!(!summary.is_empty(), "failure summary must not be empty");
    PreflightCheck {
        id,
        status: PreflightStatus::Failed,
        summary,
        detail,
    }
}

fn check_nightly_toolchain_visibility() -> PreflightCheck {
    let is_cargo_ready = command_supports_nightly("cargo");
    let is_rustc_ready = command_supports_nightly("rustc");
    if is_cargo_ready && is_rustc_ready {
        return ok_check("nightly-toolchain", "cargo +nightly and rustc +nightly are visible".to_string(), None);
    }

    failed_check(
        "nightly-toolchain",
        "cargo +nightly or rustc +nightly is not visible".to_string(),
        Some(
            "put nightly cargo/rustc on PATH or install the nightly toolchain before self-build workflows".to_string(),
        ),
    )
}

fn command_supports_nightly(program: &str) -> bool {
    let output = Command::new(program).arg("+nightly").arg("-V").output();
    match output {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

fn check_bwrap_visibility(environment: &mut impl DoctorEnvironmentReader) -> PreflightCheck {
    if let Some(path) = explicit_bwrap_path_from_env(environment) {
        return check_explicit_bwrap(&path);
    }
    if let Some(path) = find_bwrap(environment) {
        return ok_check("bwrap", format!("found {}", path.display()), None);
    }

    failed_check(
        "bwrap",
        "bubblewrap executable not found".to_string(),
        Some(format!(
            "install bwrap, put it on PATH, or set {BWRAP_PATH_ENV} before running build-capable workflows"
        )),
    )
}

fn explicit_bwrap_path_from_env(environment: &mut impl DoctorEnvironmentReader) -> Option<PathBuf> {
    explicit_bwrap_path(environment.var_os(BWRAP_PATH_ENV))
}

fn explicit_bwrap_path(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = value?;
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

fn check_explicit_bwrap(path: &Path) -> PreflightCheck {
    if is_executable_file(path) {
        return ok_check("bwrap", format!("using {BWRAP_PATH_ENV}={}", path.display()), None);
    }

    failed_check(
        "bwrap",
        format!("{BWRAP_PATH_ENV} points to a missing or non-executable bwrap"),
        Some(path.display().to_string()),
    )
}

fn find_bwrap(environment: &mut impl DoctorEnvironmentReader) -> Option<PathBuf> {
    let wrapper = Path::new("/run/wrappers/bin/bwrap");
    if is_executable_file(wrapper) {
        return Some(wrapper.to_path_buf());
    }
    find_executable_on_path("bwrap", environment)
}

fn check_sandbox_shell_availability(environment: &mut impl DoctorEnvironmentReader) -> PreflightCheck {
    assert!(!SANDBOX_SHELL_PLACEHOLDER.is_empty(), "sandbox shell placeholder must not be empty");
    assert!(!BWRAP_PATH_ENV.is_empty(), "bwrap environment key must not be empty");
    if let Some(env_shell) = environment.var_os("SNIX_BUILD_SANDBOX_SHELL")
        && env_shell != SANDBOX_SHELL_PLACEHOLDER
    {
        let env_path = PathBuf::from(env_shell);
        return check_explicit_shell("sandbox-shell", &env_path, "SNIX_BUILD_SANDBOX_SHELL");
    }

    if SANDBOX_SHELL_DEFAULT != SANDBOX_SHELL_PLACEHOLDER {
        let compile_path = PathBuf::from(SANDBOX_SHELL_DEFAULT);
        if is_executable_file(&compile_path) {
            return ok_check(
                "sandbox-shell",
                format!("using compile-time sandbox shell {}", compile_path.display()),
                None,
            );
        }
    }

    if let Some(path) = find_static_busybox() {
        return ok_check("sandbox-shell", format!("found static sandbox shell {}", path.display()), None);
    }

    failed_check(
        "sandbox-shell",
        "no usable sandbox shell found".to_string(),
        Some("install busybox-static or set SNIX_BUILD_SANDBOX_SHELL to an executable sandbox shell".to_string()),
    )
}

fn check_explicit_shell(id: &'static str, path: &Path, source: &str) -> PreflightCheck {
    assert!(!source.is_empty(), "shell source must not be empty");
    if is_executable_file(path) {
        return ok_check(id, format!("using {source}={}", path.display()), None);
    }

    failed_check(
        id,
        format!("{source} points to a missing or non-executable shell"),
        Some(path.display().to_string()),
    )
}

fn find_static_busybox() -> Option<PathBuf> {
    for candidate in ["/run/current-system/sw/bin/busybox-static", "/bin/busybox.static"] {
        let path = Path::new(candidate);
        if is_executable_file(path) {
            return Some(path.to_path_buf());
        }
    }
    find_busybox_static_in_dir(Path::new("/nix/store"))
}

fn find_busybox_static_in_dir(store_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(store_dir).ok()?;
    let mut scanned_entries: u32 = 0;
    for entry in entries.flatten() {
        scanned_entries = scanned_entries.saturating_add(1);
        if scanned_entries > MAX_NIX_STORE_SCAN_ENTRIES {
            break;
        }
        let name_str = entry.file_name().to_string_lossy().into_owned();
        if !name_str.contains("busybox-static") {
            continue;
        }
        let candidate = entry.path().join("bin").join("busybox");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn check_fusermount3_availability(environment: &mut impl DoctorEnvironmentReader) -> PreflightCheck {
    if let Some(path) = find_fusermount3(environment) {
        return ok_check("fusermount3", format!("found {}", path.display()), None);
    }

    failed_check(
        "fusermount3",
        "FUSE helper not found".to_string(),
        Some("install fusermount3 or make it visible on PATH for FUSE-backed build workflows".to_string()),
    )
}

fn find_fusermount3(environment: &mut impl DoctorEnvironmentReader) -> Option<PathBuf> {
    let wrapper = Path::new("/run/wrappers/bin/fusermount3");
    if is_executable_file(wrapper) {
        return Some(wrapper.to_path_buf());
    }
    find_executable_on_path("fusermount3", environment)
}

fn find_executable_on_path(name: &str, environment: &mut impl DoctorEnvironmentReader) -> Option<PathBuf> {
    let path_var = environment.var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn check_directory_writable(id: &'static str, target_path: &Path, label: &str) -> PreflightCheck {
    assert!(!label.is_empty(), "writable-path label must not be empty");
    match writable_anchor(target_path) {
        Ok(anchor) => ok_check(id, format!("{label} is writable via {}", anchor.display()), None),
        Err(detail) => failed_check(id, format!("{label} is not writable"), Some(detail)),
    }
}

fn append_advisory_doctor_checks(checks: &mut Vec<PreflightCheck>) {
    checks.push(check_userns_and_overlayfs_readiness());
    let user_store_dir = crate::nixpkgs_adhoc::default_user_store_dir();
    checks.push(check_user_store_hygiene(&user_store_dir));
    let system = crate::shell_cmd::current_host_system();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    checks.push(check_nix_index_availability(index_path.as_deref()));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsernsReadiness {
    Ready,
    Restricted,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayfsReadiness {
    Available,
    Unavailable,
    Unknown,
}

fn check_userns_and_overlayfs_readiness() -> PreflightCheck {
    probe_userns_and_overlayfs(
        Path::new("/nix/store"),
        Path::new("/proc/sys/kernel/unprivileged_userns_clone"),
        Path::new("/proc/sys/user/max_user_namespaces"),
        Path::new("/proc/filesystems"),
    )
}

fn probe_userns_and_overlayfs(
    nix_store_dir: &Path,
    userns_clone_sysctl: &Path,
    max_userns_sysctl: &Path,
    proc_filesystems: &Path,
) -> PreflightCheck {
    let has_nix_store = nix_store_dir.is_dir();
    let userns = probe_userns_state(userns_clone_sysctl, max_userns_sysctl);
    let overlayfs = probe_overlayfs_state(proc_filesystems);

    let nix_store_label = if has_nix_store { "present" } else { "absent" };
    let userns_label = match userns {
        UsernsReadiness::Ready => "ready",
        UsernsReadiness::Restricted => "restricted",
        UsernsReadiness::Unknown => "unknown",
    };
    let overlayfs_label = match overlayfs {
        OverlayfsReadiness::Available => "available",
        OverlayfsReadiness::Unavailable => "unavailable",
        OverlayfsReadiness::Unknown => "unknown",
    };

    let mut hints = Vec::new();
    if userns == UsernsReadiness::Restricted {
        hints.push("enable unprivileged user namespaces (`kernel.unprivileged_userns_clone=1` and `user.max_user_namespaces > 0`) for rootless overlayfs store mode");
    }
    if overlayfs == OverlayfsReadiness::Unavailable {
        hints.push("load the `overlay` kernel module for unprivileged user-store overlays");
    }
    if !has_nix_store {
        hints.push("/nix/store does not exist; Mantle will operate in unprivileged user-store overlay mode");
    }
    let detail = if hints.is_empty() { None } else { Some(hints.join("; ")) };

    ok_check(
        "userns-overlayfs",
        format!("/nix/store={nix_store_label}, unprivileged-userns={userns_label}, overlayfs={overlayfs_label}"),
        detail,
    )
}

fn probe_userns_state(userns_clone_sysctl: &Path, max_userns_sysctl: &Path) -> UsernsReadiness {
    if let Ok(raw) = std::fs::read_to_string(userns_clone_sysctl) {
        let trimmed = raw.trim();
        if trimmed == "0" {
            return UsernsReadiness::Restricted;
        }
        if trimmed == "1" {
            return UsernsReadiness::Ready;
        }
    }
    if let Ok(raw) = std::fs::read_to_string(max_userns_sysctl)
        && let Ok(limit) = raw.trim().parse::<u64>()
    {
        return if limit == 0 {
            UsernsReadiness::Restricted
        } else {
            UsernsReadiness::Ready
        };
    }
    UsernsReadiness::Unknown
}

fn probe_overlayfs_state(proc_filesystems: &Path) -> OverlayfsReadiness {
    let Ok(content) = std::fs::read_to_string(proc_filesystems) else {
        return OverlayfsReadiness::Unknown;
    };
    let has_overlay = content.lines().any(|line| line.split_whitespace().any(|token| token == "overlay"));
    if has_overlay {
        OverlayfsReadiness::Available
    } else {
        OverlayfsReadiness::Unavailable
    }
}

fn check_user_store_hygiene(user_store_dir: &Path) -> PreflightCheck {
    if !user_store_dir.exists() {
        return ok_check(
            "user-store",
            format!("{} not initialized yet (created on demand with 0700)", user_store_dir.display()),
            None,
        );
    }
    let meta = match std::fs::metadata(user_store_dir) {
        Ok(meta) => meta,
        Err(err) => {
            return ok_check(
                "user-store",
                format!("{} metadata unreadable", user_store_dir.display()),
                Some(err.to_string()),
            );
        }
    };
    if !meta.is_dir() {
        return ok_check(
            "user-store",
            format!("{} exists but is not a directory", user_store_dir.display()),
            Some("remove or relocate the non-directory path before using unprivileged user-store".to_string()),
        );
    }
    let mode = meta.permissions().mode() & 0o777;
    if (mode & 0o077) == 0 {
        ok_check("user-store", format!("{} present (mode {:04o})", user_store_dir.display(), mode), None)
    } else {
        ok_check(
            "user-store",
            format!("{} present with permissive mode {:04o} (recommend 0700)", user_store_dir.display(), mode),
            Some(format!("tighten permissions with `chmod 0700 {}`", user_store_dir.display())),
        )
    }
}

fn check_nix_index_availability(index_path: Option<&Path>) -> PreflightCheck {
    let Some(path) = index_path else {
        return ok_check(
            "nix-index",
            "offline nix-index path unavailable (HOME/XDG_CACHE_HOME unset)".to_string(),
            Some("set HOME or XDG_CACHE_HOME and run `mantle nix-index build`".to_string()),
        );
    };
    if path.is_file() {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        ok_check(
            "nix-index",
            format!("offline nix-index available at {} ({})", path.display(), format_bytes(size)),
            None,
        )
    } else {
        ok_check(
            "nix-index",
            format!("offline nix-index not found at {}", path.display()),
            Some("run `mantle nix-index build` or `mantle nix-index sync` for offline binary resolution".to_string()),
        )
    }
}

fn check_work_root(state_dir: &Path) -> PreflightCheck {
    assert!(!state_dir.as_os_str().is_empty(), "state_dir must not be empty for work-root probe");
    let work_root = crunch_pipeline::build_work_root_path(state_dir, "sandbox-local");
    let anchor = nearest_existing_ancestor(&work_root).unwrap_or_else(|| state_dir.to_path_buf());
    let free_bytes = match free_space_bytes(&anchor) {
        Ok(free_bytes) => free_bytes,
        Err(detail) => {
            return failed_check(
                "work-root",
                format!("sandbox work root {} free space is unobserved", work_root.display()),
                Some(detail),
            );
        }
    };
    if let Ok(orphaned) = crate::stale_fuse_reaper::discover_orphaned_sandbox_mounts(state_dir)
        && !orphaned.is_empty()
    {
        return failed_check(
            "work-root",
            format!(
                "sandbox work root {} has {} orphaned snix-castore FUSE mount(s)",
                work_root.display(),
                orphaned.len()
            ),
            Some("run `mantle doctor --repair` to safely unmount orphaned snix-castore FUSE mounts".to_string()),
        );
    }
    ok_check(
        "work-root",
        format!(
            "sandbox work root {} ({} free at {})",
            work_root.display(),
            format_bytes(free_bytes),
            anchor.display()
        ),
        None,
    )
}

fn free_space_bytes(path: &Path) -> Result<u64, String> {
    let path_c = CString::new(path.as_os_str().as_bytes()).map_err(|_| "path contains NUL".to_string())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: path_c is NUL-terminated and stat is a valid writable struct.
    let result = unsafe { libc::statvfs(path_c.as_ptr(), &mut stat) };
    if result != 0 {
        return Err(format!("statvfs {}: {}", path.display(), std::io::Error::last_os_error()));
    }
    stat.f_bavail
        .checked_mul(stat.f_frsize)
        .ok_or_else(|| format!("free space for {} exceeded u64", path.display()))
}

fn format_bytes(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn writable_anchor(target_path: &Path) -> Result<PathBuf, String> {
    assert!(!target_path.as_os_str().is_empty(), "target_path must not be empty");
    let anchor = nearest_existing_ancestor(target_path)
        .ok_or_else(|| format!("no existing parent found for {}", target_path.display()))?;
    let metadata = std::fs::metadata(&anchor).map_err(|e| format!("stat {}: {e}", anchor.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a directory", anchor.display()));
    }
    if !directory_is_effectively_writable(&anchor)? {
        return Err(format!("{} is not writable by the current user", anchor.display()));
    }
    Ok(anchor)
}

fn nearest_existing_ancestor(target_path: &Path) -> Option<PathBuf> {
    let mut current = target_path;
    for _ in 0..=MAX_PARENT_ASCENT {
        if current.exists() {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
    None
}

fn directory_is_effectively_writable(path: &Path) -> Result<bool, String> {
    assert!(path.is_dir(), "effective-write probe expects a directory");
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(format!("{} contains an interior NUL byte", path.display()));
    }
    let c_path = CString::new(bytes).map_err(|e| format!("encoding {} for access(2): {e}", path.display()))?;
    let mode = libc::W_OK | libc::X_OK;
    assert!(!c_path.as_bytes().is_empty(), "effective-write probe path must not be empty");
    assert_ne!(mode, 0, "effective-write probe mode must request permissions");
    let rc = unsafe { libc::access(c_path.as_ptr(), mode) };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    let Some(error_code) = error.raw_os_error() else {
        return Err(format!("access {}: {error}", path.display()));
    };
    if matches!(error_code, libc::EACCES | libc::EROFS | libc::EPERM) {
        return Ok(false);
    }
    Err(format!("access {}: {error}", path.display()))
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let mode = match path.metadata() {
        Ok(metadata) => metadata.permissions().mode(),
        Err(_) => return false,
    };
    mode & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TRUSTED_KEY_COUNT: u32 = 2;
    const TEST_SECRET_COUNT: u32 = 1;

    #[test]
    fn default_profile_is_build() {
        assert_eq!(DoctorProfile::default(), DoctorProfile::Build);
        assert_eq!(DoctorProfile::default().as_str(), "build");
    }
    struct FixedDoctorEnvironment {
        bwrap: Option<OsString>,
        shell: Option<OsString>,
        path: Option<OsString>,
        reads: Vec<&'static str>,
    }

    impl DoctorEnvironmentReader for FixedDoctorEnvironment {
        fn var_os(&mut self, key: &'static str) -> Option<OsString> {
            self.reads.push(key);
            match key {
                BWRAP_PATH_ENV => self.bwrap.clone(),
                "SNIX_BUILD_SANDBOX_SHELL" => self.shell.clone(),
                "PATH" => self.path.clone(),
                unexpected => panic!("unplanned doctor environment read: {unexpected}"),
            }
        }
    }

    #[test]
    fn build_doctor_uses_injected_environment_to_find_real_executables() {
        let directory = tempfile::tempdir().unwrap();
        for executable in ["bwrap", "sandbox-shell", "fusermount3"] {
            let path = directory.path().join(executable);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut environment = FixedDoctorEnvironment {
            bwrap: Some(directory.path().join("bwrap").into_os_string()),
            shell: Some(directory.path().join("sandbox-shell").into_os_string()),
            path: Some(directory.path().as_os_str().to_os_string()),
            reads: Vec::new(),
        };
        let report = collect_doctor_report_with_env(
            DoctorRequest {
                profile: DoctorProfile::Build,
                state_dir: directory.path(),
                store_dir: directory.path(),
            },
            &mut environment,
        )
        .unwrap();
        assert!(report.ok, "{report:?}");
        let work_root_check = report.checks.iter().find(|check| check.id == "work-root").expect("work-root check");
        assert!(work_root_check.summary.contains("sandbox work root"), "{}", work_root_check.summary);
        assert!(work_root_check.summary.contains("free at"), "{}", work_root_check.summary);
        assert_eq!(environment.reads[0], BWRAP_PATH_ENV);
        assert_eq!(environment.reads[1], "SNIX_BUILD_SANDBOX_SHELL");
        assert!(
            environment
                .reads
                .iter()
                .all(|key| matches!(*key, BWRAP_PATH_ENV | "SNIX_BUILD_SANDBOX_SHELL" | "PATH"))
        );
        assert!(environment.reads.len() <= 4);
        assert_eq!(
            find_executable_on_path("fusermount3", &mut environment),
            Some(directory.path().join("fusermount3"))
        );
        assert_eq!(environment.reads.last(), Some(&"PATH"));
    }

    #[test]
    fn build_doctor_rejects_injected_missing_executables_without_changing_process_environment() {
        let directory = tempfile::tempdir().unwrap();
        let absent = directory.path().join("absent");
        let mut environment = FixedDoctorEnvironment {
            bwrap: Some(absent.clone().into_os_string()),
            shell: Some(absent.into_os_string()),
            path: None,
            reads: Vec::new(),
        };
        let report = collect_doctor_report_with_env(
            DoctorRequest {
                profile: DoctorProfile::Build,
                state_dir: directory.path(),
                store_dir: directory.path(),
            },
            &mut environment,
        )
        .unwrap();
        assert!(!report.ok);
        assert_eq!(report.checks[0].id, "bwrap");
        assert_eq!(report.checks[0].status, PreflightStatus::Failed);
        assert_eq!(report.checks[1].id, "sandbox-shell");
        assert_eq!(report.checks[1].status, PreflightStatus::Failed);
        assert_eq!(environment.reads[0..2], [BWRAP_PATH_ENV, "SNIX_BUILD_SANDBOX_SHELL"]);
    }

    #[test]
    fn runtime_fingerprint_triggers_for_verbose_and_talkative_log_levels() {
        let verbose = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: true,
            log_level: None,
            diagnostic_mode: false,
        });
        let debug = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: false,
            log_level: Some("DEBUG"),
            diagnostic_mode: false,
        });
        let info = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: false,
            log_level: Some("info"),
            diagnostic_mode: false,
        });

        assert_eq!(verbose.as_deref(), Some("verbose-flag"));
        assert_eq!(debug.as_deref(), Some("log-level-debug"));
        assert_eq!(info.as_deref(), Some("log-level-info"));
    }

    #[test]
    fn runtime_fingerprint_does_not_trigger_for_default_or_quiet_log_levels() {
        let default = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: false,
            log_level: None,
            diagnostic_mode: false,
        });
        let warn = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: false,
            log_level: Some("warn"),
            diagnostic_mode: false,
        });
        let error = runtime_fingerprint_verbosity_source(RuntimeFingerprintTriggerInput {
            verbose: false,
            log_level: Some("error"),
            diagnostic_mode: false,
        });

        assert!(default.is_none());
        assert!(warn.is_none());
        assert!(error.is_none());
    }

    #[test]
    fn runtime_fingerprint_renders_stable_context_fields() {
        let fingerprint = build_runtime_fingerprint(RuntimeFingerprintInput {
            mantle_version: "0.1.0".to_string(),
            command: "build".to_string(),
            logical_store_prefix: "/mantle/store".to_string(),
            physical_store_dir: "/tmp/mantle-store".to_string(),
            state_dir: "/tmp/mantle-state".to_string(),
            json_mode: true,
            verbosity_source: "verbose-flag".to_string(),
            modes: RuntimeFingerprintModeFields {
                hermeticity_mode: Some("strict".to_string()),
                substitution_mode: Some("enabled".to_string()),
                substituter_count: Some(TEST_SECRET_COUNT),
                nix_compat_mode: Some(true),
                ..RuntimeFingerprintModeFields::default()
            },
        });

        let rendered = render_runtime_fingerprint(&fingerprint).unwrap();
        let payload = rendered.strip_prefix(&format!("{RUNTIME_FINGERPRINT_PREFIX} ")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(payload).unwrap();

        assert_eq!(parsed["schema"], RUNTIME_FINGERPRINT_SCHEMA);
        assert_eq!(parsed["mantle_version"], "0.1.0");
        assert_eq!(parsed["command"], "build");
        assert_eq!(parsed["logical_store_prefix"], "/mantle/store");
        assert_eq!(parsed["physical_store_dir"], "/tmp/mantle-store");
        assert_eq!(parsed["state_dir"], "/tmp/mantle-state");
        assert_eq!(parsed["json_mode"], true);
        assert_eq!(parsed["verbosity_source"], "verbose-flag");
        assert_eq!(parsed["diagnostic_scope"], "selected-runtime-context-only");
        assert_eq!(parsed["hermeticity_mode"], "strict");
        assert_eq!(parsed["substitution_mode"], "enabled");
        assert_eq!(parsed["substituter_count"], TEST_SECRET_COUNT);
        assert_eq!(parsed["nix_compat_mode"], true);
    }

    #[test]
    fn runtime_fingerprint_redacts_secret_inputs_to_counts() {
        let signing_key = "/tmp/super-secret-signing-key";
        let trusted_key_one = "cache.example-1:secret-public-key-material";
        let trusted_key_two = "cache.example-2:other-secret-public-key-material";
        let bearer_ticket = "bearer-ticket-secret";
        let env_value = "TOKEN=secret-env-value";
        let raw_argv = "--password=secret-argv-value";
        let modes = summarize_runtime_secrets(RuntimeSecretInputs {
            signing_key_path: Some(signing_key),
            trusted_public_keys: &[trusted_key_one, trusted_key_two],
            bearer_tickets: &[bearer_ticket],
            environment_values: &[env_value],
            raw_argv: &[raw_argv],
        });
        let fingerprint = build_runtime_fingerprint(RuntimeFingerprintInput {
            mantle_version: "0.1.0".to_string(),
            command: "build".to_string(),
            logical_store_prefix: "/mantle/store".to_string(),
            physical_store_dir: "/tmp/mantle-store".to_string(),
            state_dir: "/tmp/mantle-state".to_string(),
            json_mode: false,
            verbosity_source: "verbose-flag".to_string(),
            modes,
        });

        let rendered = render_runtime_fingerprint(&fingerprint).unwrap();

        assert!(!rendered.contains(signing_key));
        assert!(!rendered.contains(trusted_key_one));
        assert!(!rendered.contains(trusted_key_two));
        assert!(!rendered.contains(bearer_ticket));
        assert!(!rendered.contains(env_value));
        assert!(!rendered.contains(raw_argv));
        assert!(rendered.contains("\"signing_key_selected\":true"));
        assert!(rendered.contains(&format!("\"trusted_public_key_count\":{TEST_TRUSTED_KEY_COUNT}")));
        assert!(rendered.contains(&format!("\"bearer_ticket_count\":{TEST_SECRET_COUNT}")));
        assert!(rendered.contains(&format!("\"environment_value_count\":{TEST_SECRET_COUNT}")));
        assert!(rendered.contains(&format!("\"raw_argv_count\":{TEST_SECRET_COUNT}")));
    }

    #[test]
    fn human_report_mentions_failed_count_and_profile() {
        let report = PreflightReport {
            schema: "crunch-doctor-report-v1",
            command: "doctor",
            profile: DoctorProfile::SelfBuild,
            ok: false,
            checks: vec![failed_check("bwrap", "missing".to_string(), None)],
            stale_fuse_repair: None,
        };

        let rendered = report.render_human();
        assert!(rendered.contains("doctor profile: self-build"));
        assert!(rendered.contains("status: failed (1 prerequisite failed)"));
    }

    #[test]
    fn repair_report_serializes_structured_json_when_present() {
        let repair = crate::stale_fuse_reaper::StaleMountRepairReport {
            schema: crate::stale_fuse_reaper::STALE_FUSE_REPAIR_SCHEMA,
            state_dir: "/var/lib/mantle/state".to_string(),
            discovered_mounts: vec!["/var/lib/mantle/state/build-work/sandbox-local/job1/host_inputs_dir".to_string()],
            active_mounts_skipped: Vec::new(),
            reaped_mounts: vec!["/var/lib/mantle/state/build-work/sandbox-local/job1/host_inputs_dir".to_string()],
            failed_unmounts: Vec::new(),
            non_claims: vec!["no-mounts-outside-state-build-work-inspected-or-unmounted".to_string()],
        };
        let report = PreflightReport {
            schema: "crunch-doctor-report-v1",
            command: "doctor",
            profile: DoctorProfile::Build,
            ok: true,
            checks: vec![ok_check("work-root", "ok".to_string(), None)],
            stale_fuse_repair: Some(repair),
        };
        let json = report.render_json().expect("render doctor json");
        assert!(json.contains("\"stale_fuse_repair\""));
        assert!(json.contains("\"mantle-stale-fuse-repair-v1\""));
        assert!(json.contains("\"reaped_mounts\""));
        assert!(json.contains("\"non_claims\""));
        let human = report.render_human();
        assert!(human.contains("stale-fuse-repair: discovered=1 reaped=1 active_skipped=0 failed=0"));
    }

    #[test]
    fn writable_anchor_uses_existing_parent_for_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let anchor = writable_anchor(&dir.path().join("missing")).unwrap();
        assert_eq!(anchor, dir.path());
    }

    #[test]
    fn effective_writable_probe_rejects_read_only_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let original_mode = std::fs::metadata(path).unwrap().permissions().mode();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o555);
        std::fs::set_permissions(path, permissions).unwrap();

        let writable = directory_is_effectively_writable(path).unwrap();

        let mut restore = std::fs::metadata(path).unwrap().permissions();
        restore.set_mode(original_mode);
        std::fs::set_permissions(path, restore).unwrap();
        assert!(!writable, "read-only directory must fail effective write probe");
    }

    #[test]
    fn explicit_shell_failure_mentions_source() {
        let check = check_explicit_shell("sandbox-shell", Path::new("/missing/shell"), "SNIX_BUILD_SANDBOX_SHELL");
        assert_eq!(check.status, PreflightStatus::Failed);
        assert!(check.summary.contains("SNIX_BUILD_SANDBOX_SHELL"));
    }

    #[test]
    fn explicit_bwrap_path_uses_non_empty_env_value() {
        let path = explicit_bwrap_path(Some(std::ffi::OsString::from("/tools/bwrap"))).expect("explicit path");

        assert_eq!(path, PathBuf::from("/tools/bwrap"));
    }

    #[test]
    fn explicit_bwrap_path_ignores_empty_or_missing_env_value() {
        assert!(explicit_bwrap_path(None).is_none());
        assert!(explicit_bwrap_path(Some(std::ffi::OsString::new())).is_none());
    }

    #[test]
    fn explicit_bwrap_failure_mentions_source() {
        let check = check_explicit_bwrap(Path::new("/missing/bwrap"));

        assert_eq!(check.status, PreflightStatus::Failed);
        assert!(check.summary.contains(BWRAP_PATH_ENV));
    }

    #[test]
    fn advisory_doctor_probes_report_userns_overlayfs_user_store_and_nix_index_without_failing() {
        let dir = tempfile::tempdir().unwrap();
        let nix_store = dir.path().join("nix-store");
        std::fs::create_dir(&nix_store).unwrap();
        let userns_clone = dir.path().join("unprivileged_userns_clone");
        let max_userns = dir.path().join("max_user_namespaces");
        let filesystems = dir.path().join("filesystems");
        std::fs::write(&userns_clone, "1\n").unwrap();
        std::fs::write(&max_userns, "15000\n").unwrap();
        std::fs::write(&filesystems, "nodev\ttmpfs\nnodev\toverlay\n").unwrap();

        let ready = probe_userns_and_overlayfs(&nix_store, &userns_clone, &max_userns, &filesystems);
        assert_eq!(ready.id, "userns-overlayfs");
        assert_eq!(ready.status, PreflightStatus::Ok);
        assert!(ready.summary.contains("/nix/store=present"));
        assert!(ready.summary.contains("unprivileged-userns=ready"));
        assert!(ready.summary.contains("overlayfs=available"));
        assert!(ready.detail.is_none());

        std::fs::write(&userns_clone, "0\n").unwrap();
        std::fs::write(&filesystems, "nodev\ttmpfs\n").unwrap();
        let restricted =
            probe_userns_and_overlayfs(&dir.path().join("missing-nix-store"), &userns_clone, &max_userns, &filesystems);
        assert_eq!(restricted.status, PreflightStatus::Ok);
        assert!(restricted.summary.contains("/nix/store=absent"));
        assert!(restricted.summary.contains("unprivileged-userns=restricted"));
        assert!(restricted.summary.contains("overlayfs=unavailable"));
        assert!(restricted.detail.is_some());

        let missing_user_store = dir.path().join("user-store-missing");
        let missing_us_check = check_user_store_hygiene(&missing_user_store);
        assert_eq!(missing_us_check.id, "user-store");
        assert_eq!(missing_us_check.status, PreflightStatus::Ok);
        assert!(missing_us_check.summary.contains("0700"));

        let user_store = dir.path().join("user-store");
        std::fs::create_dir(&user_store).unwrap();
        std::fs::set_permissions(&user_store, std::fs::Permissions::from_mode(0o755)).unwrap();
        let loose_check = check_user_store_hygiene(&user_store);
        assert_eq!(loose_check.status, PreflightStatus::Ok);
        assert!(loose_check.summary.contains("0755"));
        assert!(loose_check.detail.as_deref().unwrap_or("").contains("chmod 0700"));

        std::fs::set_permissions(&user_store, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tight_check = check_user_store_hygiene(&user_store);
        assert_eq!(tight_check.status, PreflightStatus::Ok);
        assert!(tight_check.summary.contains("0700"));
        assert!(tight_check.detail.is_none());

        let index_file = dir.path().join("x86_64-linux.json");
        let absent_idx = check_nix_index_availability(Some(&index_file));
        assert_eq!(absent_idx.id, "nix-index");
        assert_eq!(absent_idx.status, PreflightStatus::Ok);
        assert!(absent_idx.detail.as_deref().unwrap_or("").contains("mantle nix-index"));

        std::fs::write(&index_file, "{\"schema\":\"mantle-nix-index-v1\"}\n").unwrap();
        let present_idx = check_nix_index_availability(Some(&index_file));
        assert_eq!(present_idx.status, PreflightStatus::Ok);
        assert!(present_idx.summary.contains("available"));
        assert!(present_idx.detail.is_none());
    }
}
