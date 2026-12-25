#![forbid(unsafe_code)]

//! Native dynamic plan admission, V1/V2 registration, and dynamic derivation discovery.

use super::*;

pub(super) fn observe_dynamic_parent_facts(
    validated: &ValidatedDynamicDerivation,
    known_paths: &impl NativeUnitLookup,
) -> Vec<DynamicParentHashFact> {
    required_parent_paths(validated)
        .into_iter()
        .filter_map(|logical_path| {
            known_paths
                .native_hdm(&logical_path)
                .map(|digest| DynamicParentHashFact::native(logical_path, digest))
        })
        .collect()
}

pub(super) fn observe_existing_dynamic_registration(
    resolved: &IdentityResolvedDynamicDerivation,
    known_paths: &impl NativeUnitLookup,
) -> Option<ExistingDynamicRegistration> {
    let logical_path = resolved.drv_path().to_absolute_path_with_prefix(resolved.logical_store_prefix());
    known_paths.native_existing(&logical_path)
}

pub(super) struct DynamicPlaceholderBindings {
    pub(super) sources: BTreeMap<SourceId, StorePathString>,
    pub(super) unit_outputs: BTreeMap<(UnitId, OutputName), StorePathString>,
}

/// One dynamic unit output bound to the store path that realizes it.
pub(super) type DynamicOutputBinding = ((UnitId, OutputName), StorePathString);

pub(super) struct NativePlanIdentity<'a> {
    pub(super) producer_key: &'a str,
    pub(super) output_name: &'a str,
}

pub(super) struct AcceptedNativePlanInput<'a> {
    pub(super) identity: NativePlanIdentity<'a>,
    pub(super) plan_artifact_path: StorePath<String>,
    pub(super) raw_artifact_digest: String,
    pub(super) plan: CanonicalNativePlan,
}

/// Probe only the version discriminator; serde ignores other fields without
/// allocating a full JSON value. The selected decoder then validates the whole
/// bounded plan, including unknown fields and malformed nested content.
#[derive(serde::Deserialize)]
pub(super) struct NativePlanSchemaProbe<'a> {
    #[serde(borrow)]
    pub(super) schema: &'a str,
}

pub(super) struct ObservedPlanSubtree {
    pub(super) observed: crunch_store::ObservedSourceSlice,
    pub(super) digest: NarDigest,
    pub(super) kind: SliceNodeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalNativePlan {
    V1(CanonicalDynamicPlanV1),
    V2(CanonicalDynamicPlanV2),
}

impl CanonicalNativePlan {
    pub(super) fn units(&self) -> &[DynamicUnit] {
        match self {
            Self::V1(plan) => &plan.plan.units,
            Self::V2(plan) => &plan.plan.units,
        }
    }

    pub(super) fn roots(&self) -> &[UnitId] {
        match self {
            Self::V1(plan) => &plan.plan.roots,
            Self::V2(plan) => &plan.plan.roots,
        }
    }

    pub(super) fn digest(&self) -> &str {
        match self {
            Self::V1(plan) => plan.digest.as_str(),
            Self::V2(plan) => plan.digest.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDynamicSourceSliceReport {
    pub source_id: String,
    pub producer_output: String,
    pub subpath: String,
    pub declared_nar_blake3: String,
    pub observed_nar_blake3: Option<String>,
    pub admitted_store_path: Option<StorePath<String>>,
    pub disposition: String,
}

pub(super) struct NativePlanRejectionInput<'a> {
    pub(super) identity: NativePlanIdentity<'a>,
    pub(super) plan_artifact_path: Option<StorePath<String>>,
    pub(super) raw_artifact_digest: Option<String>,
    pub(super) kind: NativeDynamicPlanRejectionKind,
    pub(super) detail: String,
}

pub(super) struct DynamicStorePathInput<'a> {
    pub(super) path: &'a str,
    pub(super) store_dir: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDynamicPlanReport {
    pub mode: String,
    pub producer_key: String,
    pub output_name: String,
    pub plan_artifact_path: Option<StorePath<String>>,
    pub raw_artifact_digest: Option<String>,
    pub canonical_plan_digest: Option<String>,
    pub accepted_unit_ids: Vec<String>,
    pub rejection_reason: Option<String>,
    pub source_slices: Vec<NativeDynamicSourceSliceReport>,
    pub scheduler_action: String,
}

/// Native dynamic plan accepted from a declared producer output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDynamicPlanAccepted {
    pub producer_key: String,
    pub output_name: String,
    pub plan_artifact_path: StorePath<String>,
    pub raw_artifact_digest: String,
    pub canonical_plan_digest: String,
    pub accepted_unit_ids: Vec<String>,
    pub plan: CanonicalNativePlan,
    pub source_slices: Vec<NativeDynamicSourceSliceReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDynamicPlanRejectionKind {
    MissingOutput,
    NonRegularOutput,
    PlanTooLarge,
    InvalidPlan,
    SliceOutputUndeclared,
    SliceAbsent,
    SliceSymlinkTraversal,
    SliceDigestMismatch,
    SliceLimit,
    SliceConflict,
    SlicePublication,
    ReadFailed,
}

impl NativeDynamicPlanRejectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingOutput => "missing-output",
            Self::NonRegularOutput => "non-regular-output",
            Self::PlanTooLarge => "plan-too-large",
            Self::InvalidPlan => "invalid-plan",
            Self::ReadFailed => "read-failed",
            Self::SliceOutputUndeclared => "slice-output-undeclared",
            Self::SliceAbsent => "slice-absent",
            Self::SliceSymlinkTraversal => "slice-symlink-traversal",
            Self::SliceDigestMismatch => "slice-digest-mismatch",
            Self::SliceLimit => "slice-limit",
            Self::SliceConflict => "slice-conflict",
            Self::SlicePublication => "slice-publication-failed",
        }
    }
}

/// Native dynamic plan rejection tied to a producer output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDynamicPlanRejection {
    pub producer_key: String,
    pub output_name: String,
    pub plan_artifact_path: Option<StorePath<String>>,
    pub raw_artifact_digest: Option<String>,
    pub kind: NativeDynamicPlanRejectionKind,
    pub source_slices: Vec<NativeDynamicSourceSliceReport>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeDynamicPlanScan {
    pub accepted: Vec<NativeDynamicPlanAccepted>,
    pub rejected: Vec<NativeDynamicPlanRejection>,
}

pub(super) enum NativeDynamicPlanOutputScan {
    Accepted(Box<NativeDynamicPlanAccepted>),
    Rejected(NativeDynamicPlanRejection),
}

pub(super) struct RegisteredNativeDynamicPlan {
    pub(super) root_drv_paths: Vec<StorePath<String>>,
    pub(super) unit_drv_paths: BTreeMap<UnitId, StorePath<String>>,
}

/// Only prospective V2 units are staged; the existing registry stays borrowed.
pub(super) struct V2StagedUnit {
    pub(super) ready: RegistryReadyDynamicDerivation,
    pub(super) dynamic_plan_outputs: Vec<String>,
}

pub(super) struct V2Registration<'a> {
    pub(super) live: &'a DerivationRegistry,
    pub(super) staged: BTreeMap<String, V2StagedUnit>,
    pub(super) order: Vec<String>,
}

pub(super) struct PreparedV2Registration {
    pub(super) staged: BTreeMap<String, V2StagedUnit>,
    pub(super) order: Vec<String>,
    pub(super) registered: RegisteredNativeDynamicPlan,
}

impl V2Registration<'_> {
    pub(super) fn preflight_goals(&self, worker: &Worker, roots: &[StorePath<String>]) -> Result<(), Error> {
        let mut created = BTreeSet::new();
        for root in roots {
            let mut queue = VecDeque::from([root.clone()]);
            let mut iterations = 0_u32;
            while let Some(path) = queue.pop_front() {
                iterations = iterations.saturating_add(1);
                if iterations > MAX_GOALS {
                    return Err(Error::Store(format!("want() BFS exceeded iteration limit ({MAX_GOALS})")));
                }
                let key = path.to_absolute_path();
                if worker.registry.contains(&key) || created.contains(&key) {
                    continue;
                }
                let absolute = path.to_absolute_path_with_prefix(self.live.store_dir());
                let derivation = if let Some(unit) = self.staged.get(&absolute) {
                    unit.ready.derivation()
                } else {
                    &self
                        .live
                        .get_by_drv_path(&absolute)
                        .ok_or_else(|| Error::DerivationNotFound { path: path.clone() })?
                        .derivation
                };
                if let Some(bindings) = derivation.environment.get(PLAN_OUTPUT_BINDINGS_ENV_KEY) {
                    let records = decode_binding_records(bindings.as_ref(), self.live.store_dir())
                        .map_err(|kind| Error::Store(format!("{}: invalid static input in {key}", kind.as_str())))?;
                    if records.is_empty() {
                        return Err(Error::Store(format!("plan-output-invalid: empty binding list in {key}")));
                    }
                }
                let Some(remaining) = MAX_GOALS.checked_sub(worker.registry.len()) else {
                    return Err(Error::Store(format!("goal registry at capacity ({MAX_GOALS})")));
                };
                let created_count = u32::try_from(created.len())
                    .map_err(|_| Error::Store(format!("goal registry at capacity ({MAX_GOALS})")))?;
                if created_count >= remaining {
                    return Err(Error::Store(format!("goal registry at capacity ({MAX_GOALS})")));
                }
                created.insert(key);
                for dependency in derivation.input_derivations.keys() {
                    if !worker.registry.contains(&dependency.to_absolute_path()) {
                        queue.push_back(dependency.clone());
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn stage_unit(
        &mut self,
        unit: &DynamicUnit,
        sources: &BTreeMap<SourceId, StorePath<String>>,
        registered: &BTreeMap<UnitId, StorePath<String>>,
        store_dir: &str,
    ) -> Result<StorePath<String>, Error> {
        let ready = prepare_native_dynamic_unit(unit, sources, registered, self, store_dir)?;
        let path = ready.drv_path().clone();
        let absolute = path.to_absolute_path_with_prefix(store_dir);
        let dynamic_plan_outputs = unit
            .derivation
            .dynamic_plan_outputs
            .iter()
            .map(|output| output.as_str().to_owned())
            .collect::<Vec<_>>();
        match ready.decision() {
            DynamicRegistrationDecision::AlreadyPresent => {
                let existing_outputs = if let Some(staged) = self.staged.get(&absolute) {
                    &staged.dynamic_plan_outputs
                } else {
                    &self
                        .live
                        .get_by_drv_path(&absolute)
                        .ok_or_else(|| {
                            Error::Store(format!("dynamic duplicate `{absolute}` is absent from the registry"))
                        })?
                        .dynamic_plan_outputs
                };
                if existing_outputs != &dynamic_plan_outputs {
                    return Err(Error::Store(format!("dynamic duplicate `{absolute}` changed plan outputs")));
                }
            }
            DynamicRegistrationDecision::Insert => {
                let Some(remaining) = MAX_ENTRIES.checked_sub(self.live.len()) else {
                    return Err(Error::Store(format!("dynamic registry exceeds MAX_ENTRIES ({MAX_ENTRIES})")));
                };
                let staged_count = u32::try_from(self.staged.len())
                    .map_err(|_| Error::Store(format!("dynamic registry exceeds MAX_ENTRIES ({MAX_ENTRIES})")))?;
                if staged_count >= remaining {
                    return Err(Error::Store(format!("dynamic registry exceeds MAX_ENTRIES ({MAX_ENTRIES})")));
                }
                self.order.push(absolute.clone());
                self.staged.insert(absolute, V2StagedUnit {
                    ready,
                    dynamic_plan_outputs,
                });
                debug_assert_eq!(self.order.len(), self.staged.len());
                debug_assert!(self.live.len().saturating_add(staged_count) < MAX_ENTRIES);
            }
        }
        Ok(path)
    }
}

pub(super) trait NativeUnitLookup {
    fn native_hdm(&self, path: &str) -> Option<[u8; 32]>;
    fn native_output(&self, path: &str, output: &str) -> Option<StorePath<String>>;
    fn native_is_ca(&self, path: &str) -> bool;
    fn native_provisional(&self, path: &str, output: &str) -> Option<&BString>;
    fn native_existing(&self, path: &str) -> Option<ExistingDynamicRegistration>;
}

impl NativeUnitLookup for DerivationRegistry {
    fn native_hdm(&self, path: &str) -> Option<[u8; 32]> {
        self.get_hdm_by_drv_path(path)
    }

    fn native_output(&self, path: &str, output: &str) -> Option<StorePath<String>> {
        self.get_output_path(path, output)
    }

    fn native_is_ca(&self, path: &str) -> bool {
        self.get_by_drv_path(path).is_some_and(|entry| entry.content_addressed)
    }

    fn native_provisional(&self, path: &str, output: &str) -> Option<&BString> {
        self.get_by_drv_path(path)?.derivation.environment.get(output)
    }

    fn native_existing(&self, path: &str) -> Option<ExistingDynamicRegistration> {
        self.get_by_drv_path(path).map(|entry| ExistingDynamicRegistration {
            logical_drv_path: path.to_owned(),
            full_identity: entry.dynamic_admission_identity,
        })
    }
}

impl NativeUnitLookup for V2Registration<'_> {
    fn native_hdm(&self, path: &str) -> Option<[u8; 32]> {
        self.staged
            .get(path)
            .map(|unit| unit.ready.hash_derivation_modulo())
            .or_else(|| self.live.native_hdm(path))
    }

    fn native_output(&self, path: &str, output: &str) -> Option<StorePath<String>> {
        self.staged.get(path).map_or_else(
            || self.live.native_output(path, output),
            |unit| unit.ready.derivation().outputs.get(output).and_then(|value| value.path.clone()),
        )
    }

    fn native_is_ca(&self, path: &str) -> bool {
        self.staged
            .get(path)
            .map_or_else(|| self.live.native_is_ca(path), |unit| unit.ready.content_addressed())
    }

    fn native_provisional(&self, path: &str, output: &str) -> Option<&BString> {
        if let Some(unit) = self.staged.get(path) {
            return unit.ready.derivation().environment.get(output);
        }
        self.live.native_provisional(path, output)
    }

    fn native_existing(&self, path: &str) -> Option<ExistingDynamicRegistration> {
        if let Some(unit) = self.staged.get(path) {
            return Some(ExistingDynamicRegistration {
                logical_drv_path: path.to_owned(),
                full_identity: Some(unit.ready.full_identity()),
            });
        }
        self.live.native_existing(path)
    }
}

impl NativeDynamicPlanScan {
    pub(super) fn is_empty(&self) -> bool {
        self.accepted.is_empty() && self.rejected.is_empty()
    }
}

pub(super) fn node_file_size(node: &snix_castore::Node) -> Option<u64> {
    match node {
        snix_castore::Node::File { size, .. } => Some(*size),
        snix_castore::Node::Directory { .. } | snix_castore::Node::Symlink { .. } => None,
    }
}

pub(super) fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn accepted_native_plan(input: AcceptedNativePlanInput<'_>) -> NativeDynamicPlanAccepted {
    let accepted_unit_ids = input.plan.units().iter().map(|unit| unit.id.as_str().to_owned()).collect();
    NativeDynamicPlanAccepted {
        producer_key: input.identity.producer_key.to_string(),
        output_name: input.identity.output_name.to_string(),
        plan_artifact_path: input.plan_artifact_path,
        raw_artifact_digest: input.raw_artifact_digest,
        canonical_plan_digest: input.plan.digest().to_owned(),
        accepted_unit_ids,
        source_slices: Vec::new(),
        plan: input.plan,
    }
}

pub(super) fn rejected_accepted_slice_plan(
    accepted: &NativeDynamicPlanAccepted,
    mut rows: Vec<NativeDynamicSourceSliceReport>,
    source_id: Option<&SourceId>,
    kind: NativeDynamicPlanRejectionKind,
    detail: String,
) -> NativeDynamicPlanRejection {
    for row in &mut rows {
        row.admitted_store_path = None;
        row.disposition = if source_id.is_some_and(|id| row.source_id == id.as_str()) {
            kind.as_str().to_string()
        } else {
            "not-admitted".to_string()
        };
    }
    NativeDynamicPlanRejection {
        producer_key: accepted.producer_key.clone(),
        output_name: accepted.output_name.clone(),
        plan_artifact_path: Some(accepted.plan_artifact_path.clone()),
        raw_artifact_digest: Some(accepted.raw_artifact_digest.clone()),
        kind,
        detail,
        source_slices: rows,
    }
}

pub(super) fn slice_rejection_kind(kind: crate::dynamic_plan::SliceRejectionKind) -> NativeDynamicPlanRejectionKind {
    use crate::dynamic_plan::SliceRejectionKind;
    match kind {
        SliceRejectionKind::OutputUndeclared => NativeDynamicPlanRejectionKind::SliceOutputUndeclared,
        SliceRejectionKind::Absent => NativeDynamicPlanRejectionKind::SliceAbsent,
        SliceRejectionKind::SymlinkTraversal => NativeDynamicPlanRejectionKind::SliceSymlinkTraversal,
        SliceRejectionKind::DigestMismatch => NativeDynamicPlanRejectionKind::SliceDigestMismatch,
        SliceRejectionKind::Limit => NativeDynamicPlanRejectionKind::SliceLimit,
        SliceRejectionKind::Conflict => NativeDynamicPlanRejectionKind::SliceConflict,
    }
}

pub(super) fn native_plan_report_from_accepted(accepted: &NativeDynamicPlanAccepted) -> NativeDynamicPlanReport {
    NativeDynamicPlanReport {
        mode: "native".to_string(),
        producer_key: accepted.producer_key.clone(),
        output_name: accepted.output_name.clone(),
        plan_artifact_path: Some(accepted.plan_artifact_path.clone()),
        raw_artifact_digest: Some(accepted.raw_artifact_digest.clone()),
        canonical_plan_digest: Some(accepted.canonical_plan_digest.clone()),
        accepted_unit_ids: accepted.accepted_unit_ids.clone(),
        rejection_reason: None,
        source_slices: accepted.source_slices.clone(),
        scheduler_action: "registered-roots".to_string(),
    }
}

pub(super) fn native_plan_report_from_rejection(rejected: &NativeDynamicPlanRejection) -> NativeDynamicPlanReport {
    NativeDynamicPlanReport {
        mode: "native".to_string(),
        producer_key: rejected.producer_key.clone(),
        output_name: rejected.output_name.clone(),
        plan_artifact_path: rejected.plan_artifact_path.clone(),
        raw_artifact_digest: rejected.raw_artifact_digest.clone(),
        canonical_plan_digest: None,
        accepted_unit_ids: Vec::new(),
        rejection_reason: Some(format!("{}: {}", rejected.kind.as_str(), rejected.detail)),
        source_slices: rejected.source_slices.clone(),
        scheduler_action: "rejected".to_string(),
    }
}

pub(super) fn native_plan_reports_from_scan(scan: &NativeDynamicPlanScan) -> Vec<NativeDynamicPlanReport> {
    let mut native_plan_rows = Vec::with_capacity(scan.accepted.len().saturating_add(scan.rejected.len()));
    native_plan_rows.extend(scan.accepted.iter().map(native_plan_report_from_accepted));
    native_plan_rows.extend(scan.rejected.iter().map(native_plan_report_from_rejection));
    sort_native_dynamic_plan_reports(&mut native_plan_rows);
    native_plan_rows
}

pub(super) fn sort_native_dynamic_plan_reports(reports: &mut [NativeDynamicPlanReport]) {
    reports.sort_by(|left, right| {
        (&left.producer_key, &left.output_name, &left.mode, &left.scheduler_action).cmp(&(
            &right.producer_key,
            &right.output_name,
            &right.mode,
            &right.scheduler_action,
        ))
    });
}

pub(super) fn native_plan_rejection(input: NativePlanRejectionInput<'_>) -> NativeDynamicPlanRejection {
    NativeDynamicPlanRejection {
        producer_key: input.identity.producer_key.to_string(),
        output_name: input.identity.output_name.to_string(),
        plan_artifact_path: input.plan_artifact_path,
        raw_artifact_digest: input.raw_artifact_digest,
        kind: input.kind,
        source_slices: Vec::new(),
        detail: input.detail,
    }
}

pub(super) fn parse_dynamic_store_path(input: DynamicStorePathInput<'_>) -> Result<StorePath<String>, Error> {
    StorePath::from_absolute_path_with_prefix(input.path.as_bytes(), input.store_dir).map_err(|_| {
        Error::Store(format!(
            "native dynamic plan store path is invalid for prefix {}: {}",
            input.store_dir, input.path
        ))
    })
}

pub(super) fn admit_dynamic_binding_path(value: String, store_dir: &str) -> Result<StorePathString, Error> {
    StorePathString::new(value, store_dir)
        .map_err(|error| Error::Store(format!("admitting native dynamic path binding: {error}")))
}

pub(super) fn dynamic_sources_by_id(
    sources: &[DeclaredSourceInput],
    store_dir: &str,
) -> Result<BTreeMap<SourceId, StorePath<String>>, Error> {
    let source_count_max = sources.len();
    let mut by_id = BTreeMap::new();
    for source in sources {
        let path = parse_dynamic_store_path(DynamicStorePathInput {
            path: source.path.as_str(),
            store_dir,
        })?;
        if by_id.len() >= source_count_max {
            return Err(Error::Store("native dynamic source map exceeded declared source bound".to_string()));
        }
        by_id.insert(source.id.clone(), path);
    }
    Ok(by_id)
}

pub(super) fn parse_dynamic_fixed_output(spec: &FixedOutputSpec) -> Result<CAHash, Error> {
    let algo_name = match spec.algo {
        FixedOutputHashAlgo::Sha256 => "sha256",
        FixedOutputHashAlgo::Sha512 => "sha512",
        FixedOutputHashAlgo::Sha1 => "sha1",
        FixedOutputHashAlgo::Md5 => "md5",
        FixedOutputHashAlgo::Blake3 => "blake3",
    };
    let algo: HashAlgo = algo_name
        .parse()
        .map_err(|_| Error::Store(format!("unsupported native dynamic fixed-output hash algorithm: {algo_name}")))?;
    let hash = if spec.hash.contains('-') {
        NixHash::from_sri(&spec.hash)
            .map_err(|err| Error::Store(format!("invalid native dynamic fixed-output SRI hash: {err}")))?
    } else {
        let digest = data_encoding::HEXLOWER
            .decode(spec.hash.as_bytes())
            .map_err(|err| Error::Store(format!("invalid native dynamic fixed-output hex hash: {err}")))?;
        NixHash::from_algo_and_digest(algo, &digest)
            .map_err(|err| Error::Store(format!("invalid native dynamic fixed-output digest: {err}")))?
    };
    let ca_hash = match spec.mode {
        FixedOutputMode::Flat => CAHash::Flat(hash),
        FixedOutputMode::Recursive => CAHash::Nar(hash),
    };
    debug_assert_eq!(ca_hash.hash().algo(), algo);
    debug_assert_eq!(matches!(&ca_hash, CAHash::Flat(_)), matches!(spec.mode, FixedOutputMode::Flat));
    Ok(ca_hash)
}

pub(super) fn dynamic_plan_outputs_are_declared(unit: &DynamicUnit) -> bool {
    let outputs = unit.derivation.outputs.iter().collect::<BTreeSet<_>>();
    unit.derivation.dynamic_plan_outputs.iter().all(|output| outputs.contains(output))
}

pub(super) fn unit_output_dependencies_registered(
    unit: &DynamicUnit,
    registered: &BTreeMap<UnitId, StorePath<String>>,
) -> bool {
    unit.derivation.inputs.iter().all(|input| match input {
        DynamicInput::UnitOutput { unit, .. } => registered.contains_key(unit),
        DynamicInput::StorePath { .. } | DynamicInput::Source { .. } => true,
    })
}

pub(super) fn register_v1_dynamic_plan_units(
    accepted: &NativeDynamicPlanAccepted,
    known_paths: &mut DerivationRegistry,
) -> Result<RegisteredNativeDynamicPlan, Error> {
    let CanonicalNativePlan::V1(plan) = &accepted.plan else {
        return Err(Error::Store("expected V1 native dynamic plan".to_owned()));
    };
    let store_dir = known_paths.store_dir().to_string();
    let sources = dynamic_sources_by_id(&plan.plan.sources, &store_dir)?;
    let units_by_id = plan
        .plan
        .units
        .iter()
        .map(|unit| (unit.id.clone(), unit))
        .collect::<BTreeMap<UnitId, &DynamicUnit>>();
    let mut pending = units_by_id.keys().cloned().collect::<BTreeSet<UnitId>>();
    let registered_unit_count_max = units_by_id.len();
    let unit_iteration_count_max = plan.plan.units.len();
    let mut registered = BTreeMap::new();
    debug_assert_eq!(pending.len(), registered_unit_count_max);

    for _ in 0..unit_iteration_count_max {
        if pending.is_empty() {
            break;
        }
        let ready_units = pending
            .iter()
            .filter(|unit_id| {
                units_by_id.get(*unit_id).is_some_and(|unit| unit_output_dependencies_registered(unit, &registered))
            })
            .cloned()
            .collect::<Vec<UnitId>>();
        if ready_units.is_empty() {
            break;
        }
        for unit_id in ready_units {
            let Some(unit) = units_by_id.get(&unit_id) else {
                return Err(Error::Store(format!("native dynamic unit disappeared during registration: {unit_id}")));
            };
            let drv_path = register_native_dynamic_unit(unit, &sources, &registered, known_paths, &store_dir)?;
            if registered.len() >= registered_unit_count_max {
                return Err(Error::Store("native dynamic unit map exceeded validated plan bound".to_string()));
            }
            registered.insert(unit_id.clone(), drv_path);
            pending.remove(&unit_id);
        }
    }

    if !pending.is_empty() {
        return Err(Error::Store(format!(
            "native dynamic plan '{}' has unresolved unit dependencies: {}",
            accepted.canonical_plan_digest,
            pending.into_iter().map(|unit| unit.to_string()).collect::<Vec<_>>().join(", ")
        )));
    }

    debug_assert_eq!(registered.len(), registered_unit_count_max);
    debug_assert!(plan.plan.roots.len() <= registered.len());
    let mut root_drv_paths = Vec::with_capacity(plan.plan.roots.len());
    for root in &plan.plan.roots {
        let drv_path = registered
            .get(root)
            .ok_or_else(|| Error::Store(format!("native dynamic plan root was not registered: {root}")))?;
        root_drv_paths.push(drv_path.clone());
    }

    Ok(RegisteredNativeDynamicPlan {
        root_drv_paths,
        unit_drv_paths: registered,
    })
}

pub(super) fn v2_sources_by_id(
    accepted: &NativeDynamicPlanAccepted,
    rows: &[NativeDynamicSourceSliceReport],
    store_dir: &str,
) -> Result<BTreeMap<SourceId, StorePath<String>>, Error> {
    let CanonicalNativePlan::V2(plan) = &accepted.plan else {
        return Err(Error::Store("expected V2 native dynamic plan".to_owned()));
    };
    let source_count_max = plan.plan.sources.len();
    let mut by_id = BTreeMap::new();
    for source in &plan.plan.sources {
        let path = match source {
            SourceV2::StorePath(source) => parse_dynamic_store_path(DynamicStorePathInput {
                path: source.path.as_str(),
                store_dir,
            })?,
            SourceV2::Slice(slice) => rows
                .iter()
                .find(|row| row.source_id == slice.id.as_str())
                .and_then(|row| row.admitted_store_path.clone())
                .ok_or_else(|| Error::Store(format!("source slice '{}' was not admitted", slice.id)))?,
        };
        if by_id.len() >= source_count_max {
            return Err(Error::Store("native dynamic source map exceeded validated plan bound".to_string()));
        }
        by_id.insert(source.id().clone(), path);
        debug_assert!(by_id.len() <= source_count_max);
    }
    debug_assert_eq!(by_id.len(), source_count_max);
    Ok(by_id)
}

pub(super) fn prepare_v2_registration(
    accepted: &NativeDynamicPlanAccepted,
    rows: &[NativeDynamicSourceSliceReport],
    known_paths: &DerivationRegistry,
    worker: &Worker,
) -> Result<PreparedV2Registration, Error> {
    let store_dir = known_paths.store_dir();
    let sources = v2_sources_by_id(accepted, rows, store_dir)?;
    let units_by_id = accepted.plan.units().iter().map(|unit| (unit.id.clone(), unit)).collect::<BTreeMap<_, _>>();
    let mut pending = units_by_id.keys().cloned().collect::<BTreeSet<_>>();
    let mut registered = BTreeMap::new();
    let registered_count_max = units_by_id.len();
    debug_assert_eq!(pending.len(), registered_count_max);
    let mut stage = V2Registration {
        live: known_paths,
        staged: BTreeMap::new(),
        order: Vec::new(),
    };
    for _ in 0..units_by_id.len() {
        if pending.is_empty() {
            break;
        }
        let ready_units = pending
            .iter()
            .filter(|id| {
                units_by_id.get(*id).is_some_and(|unit| unit_output_dependencies_registered(unit, &registered))
            })
            .cloned()
            .collect::<Vec<_>>();
        if ready_units.is_empty() {
            break;
        }
        for id in ready_units {
            let unit = units_by_id[&id];
            let path = stage.stage_unit(unit, &sources, &registered, store_dir)?;
            if registered.len() >= registered_count_max {
                return Err(Error::Store("native dynamic unit map exceeded validated plan bound".to_string()));
            }
            registered.insert(id.clone(), path);
            pending.remove(&id);
        }
    }
    if !pending.is_empty() {
        return Err(Error::Store(format!(
            "native dynamic plan '{}' has unresolved unit dependencies: {}",
            accepted.canonical_plan_digest,
            pending.into_iter().map(|unit| unit.to_string()).collect::<Vec<_>>().join(", ")
        )));
    }
    debug_assert!(pending.is_empty());
    debug_assert_eq!(registered.len(), registered_count_max);
    let root_drv_paths = accepted
        .plan
        .roots()
        .iter()
        .map(|root| {
            registered
                .get(root)
                .cloned()
                .ok_or_else(|| Error::Store(format!("native dynamic plan root was not registered: {root}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    stage.preflight_goals(worker, &root_drv_paths)?;
    Ok(PreparedV2Registration {
        staged: stage.staged,
        order: stage.order,
        registered: RegisteredNativeDynamicPlan {
            root_drv_paths,
            unit_drv_paths: registered,
        },
    })
}

pub(super) fn native_dynamic_admission_error(unit: &DynamicUnit, error: DynamicAdmissionError) -> Error {
    Error::Store(format!("admitting native dynamic unit '{}': {error}", unit.id))
}

pub(super) fn register_native_dynamic_unit(
    unit: &DynamicUnit,
    sources: &BTreeMap<SourceId, StorePath<String>>,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    known_paths: &mut DerivationRegistry,
    store_dir: &str,
) -> Result<StorePath<String>, Error> {
    let ready = prepare_native_dynamic_unit(unit, sources, registered_units, known_paths, store_dir)?;
    let drv_path = ready.drv_path().clone();
    known_paths.insert_registry_ready_dynamic(
        ready,
        unit.derivation.dynamic_plan_outputs.iter().map(|output| output.as_str().to_owned()).collect(),
    )?;
    Ok(drv_path)
}

pub(super) fn prepare_native_dynamic_unit(
    unit: &DynamicUnit,
    sources: &BTreeMap<SourceId, StorePath<String>>,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    known_paths: &impl NativeUnitLookup,
    store_dir: &str,
) -> Result<RegistryReadyDynamicDerivation, Error> {
    if !dynamic_plan_outputs_are_declared(unit) {
        return Err(Error::Store(format!(
            "native dynamic unit '{}' declares dynamic_plan_outputs outside outputs",
            unit.id
        )));
    }

    let mut derivation = build_native_dynamic_derivation(unit, sources, registered_units, known_paths, store_dir)?;
    let mut parent_hdms = BTreeMap::new();
    let parent_count_max = derivation.input_derivations.len();
    for parent_drv_path in derivation.input_derivations.keys() {
        let parent_abs = parent_drv_path.to_absolute_path_with_prefix(store_dir);
        let digest = known_paths.native_hdm(&parent_abs).ok_or_else(|| {
            Error::Store(format!(
                "native dynamic unit '{}' references unregistered parent derivation {parent_abs}",
                unit.id
            ))
        })?;
        if parent_hdms.len() >= parent_count_max {
            return Err(Error::Store("native dynamic parent hashes exceeded input bound".to_string()));
        }
        parent_hdms.insert(parent_drv_path.as_ref(), digest);
    }
    let hdm = derivation.hash_derivation_modulo_with_store_dir(|parent| parent_hdms[parent], store_dir);
    let is_ca = matches!(unit.derivation.addressing_mode, AddressingMode::ContentAddressed)
        && unit.derivation.fixed_output.is_none();
    derivation
        .calculate_output_paths_with_store_dir(&unit.derivation.name, &hdm, store_dir)
        .map_err(|err| Error::Store(format!("computing native dynamic output paths for '{}': {err}", unit.id)))?;
    if is_ca {
        for output in derivation.outputs.values_mut() {
            output.path = None;
        }
    }
    let drv_path = derivation
        .calculate_derivation_path_with_store_dir(&unit.derivation.name, store_dir)
        .map_err(|err| Error::Store(format!("computing native dynamic derivation path for '{}': {err}", unit.id)))?;
    debug_assert_eq!(derivation.outputs.len(), unit.derivation.outputs.len());
    // r[impl dynamic_derivation_admission.registry_boundary]
    let validated =
        admit_native_plan_derivation(derivation, drv_path.clone(), store_dir, DynamicAdmissionLimits::default())
            .map_err(|error| native_dynamic_admission_error(unit, error))?;
    let parent_facts = observe_dynamic_parent_facts(&validated, known_paths);
    let resolved = resolve_dynamic_identity(validated, &parent_facts)
        .map_err(|error| native_dynamic_admission_error(unit, error))?;
    let existing = observe_existing_dynamic_registration(&resolved, known_paths);
    let ready = plan_dynamic_registration(resolved, existing.as_ref())
        .map_err(|error| native_dynamic_admission_error(unit, error))?;
    if ready.drv_path() != &drv_path || ready.hash_derivation_modulo() != hdm || ready.content_addressed() != is_ca {
        return Err(Error::Store(format!("native dynamic unit '{}' changed identity during admission", unit.id)));
    }
    Ok(ready)
}

pub(super) fn build_native_dynamic_derivation(
    unit: &DynamicUnit,
    sources: &BTreeMap<SourceId, StorePath<String>>,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    known_paths: &impl NativeUnitLookup,
    store_dir: &str,
) -> Result<Derivation, Error> {
    let ca_hash = unit.derivation.fixed_output.as_ref().map(parse_dynamic_fixed_output).transpose()?;
    let outputs = unit
        .derivation
        .outputs
        .iter()
        .map(|output_name| {
            (output_name.as_str().to_owned(), Output {
                path: None,
                ca_hash: if output_name.as_str() == "out" {
                    ca_hash.clone()
                } else {
                    None
                },
            })
        })
        .collect();
    let bindings = dynamic_placeholder_bindings(unit, sources, registered_units, known_paths, store_dir)?;
    let arguments = unit
        .derivation
        .args
        .iter()
        .map(|value| resolve_dynamic_value(unit, value, &bindings))
        .collect::<Result<Vec<_>, _>>()?;
    let mut environment = unit
        .derivation
        .env
        .iter()
        .map(|(key, value)| {
            resolve_dynamic_value(unit, value, &bindings).map(|resolved| (key.clone(), BString::from(resolved)))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    environment.insert("system".to_string(), unit.derivation.system.as_bytes().into());
    environment.insert("builder".to_string(), unit.derivation.builder.as_str().as_bytes().into());
    environment.insert("name".to_string(), unit.derivation.name.as_bytes().into());
    environment.extend(
        unit.derivation
            .outputs
            .iter()
            .map(|output_name| (output_name.as_str().to_owned(), BString::from(""))),
    );
    let output_names = unit.derivation.outputs.iter().map(OutputName::as_str).collect::<Vec<_>>().join(" ");
    environment.insert("outputs".to_string(), output_names.as_bytes().into());

    let (input_derivations, input_sources) = resolve_native_dynamic_inputs(unit, sources, registered_units, store_dir)?;
    assert_eq!(arguments.len(), unit.derivation.args.len());
    assert!(bindings.sources.len() <= unit.derivation.inputs.len());
    Ok(Derivation {
        arguments,
        builder: unit.derivation.builder.as_str().to_owned(),
        environment,
        input_derivations,
        input_sources,
        outputs,
        system: unit.derivation.system.clone(),
    })
}

pub(super) fn dynamic_output_binding(
    known_paths: &impl NativeUnitLookup,
    drv_abs: &str,
    dependency: &UnitId,
    output: &OutputName,
    store_dir: &str,
) -> Result<Option<StorePathString>, Error> {
    debug_assert!(drv_abs.starts_with(store_dir));
    debug_assert!(!output.as_str().is_empty());
    if let Some(path) = known_paths.native_output(drv_abs, output.as_str()) {
        return admit_dynamic_binding_path(path.to_absolute_path_with_prefix(store_dir), store_dir).map(Some);
    }
    if !known_paths.native_is_ca(drv_abs) {
        return Ok(None);
    }
    // A CA output has a provisional path until its signed realization.
    let provisional = known_paths
        .native_provisional(drv_abs, output.as_str())
        .ok_or_else(|| Error::Store(format!("native dynamic CA unit {dependency}:{output} has no provisional path")))?;
    let path = String::from_utf8(provisional.to_vec())
        .map_err(|_| Error::Store(format!("native dynamic CA unit {dependency}:{output} path is not UTF-8")))?;
    admit_dynamic_binding_path(path, store_dir).map(Some)
}

/// The dynamic unit outputs this unit's arguments and environment reference.
pub(super) fn required_dynamic_outputs(unit: &DynamicUnit) -> Result<BTreeSet<(UnitId, OutputName)>, Error> {
    let placeholders = unit
        .derivation
        .args
        .iter()
        .chain(unit.derivation.env.values())
        .map(|value| parse_dynamic_placeholders(value))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            Error::Store(format!("parsing native dynamic placeholders for unit '{}': {error}", unit.id))
        })?;
    Ok(placeholders.into_iter().flatten().filter_map(dynamic_unit_output_placeholder).collect())
}

/// The unit output a placeholder names, when it names one at all.
pub(super) fn dynamic_unit_output_placeholder(placeholder: DynamicPlaceholder) -> Option<(UnitId, OutputName)> {
    match placeholder {
        DynamicPlaceholder::UnitOutput { unit, output } => Some((unit, output)),
        DynamicPlaceholder::Source { .. } => None,
    }
}

/// The store path bound to one dynamic unit output, when that output is
/// statically known or carries a signed provisional path.
pub(super) fn resolve_dynamic_output_binding(
    unit: &DynamicUnit,
    dependency: &UnitId,
    output: &OutputName,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    known_paths: &impl NativeUnitLookup,
    store_dir: &str,
    required_outputs: &BTreeSet<(UnitId, OutputName)>,
) -> Result<Option<DynamicOutputBinding>, Error> {
    let drv_path = registered_units.get(dependency).ok_or_else(|| {
        Error::Store(format!("native dynamic unit '{}' references unregistered dynamic unit {dependency}", unit.id))
    })?;
    debug_assert!(registered_units.contains_key(dependency), "a registered dynamic unit backs every output binding");
    let drv_abs = drv_path.to_absolute_path_with_prefix(store_dir);
    let binding_key = (dependency.clone(), output.clone());
    let resolved_path = match dynamic_output_binding(known_paths, &drv_abs, dependency, output, store_dir)? {
        Some(binding_path) => Some(binding_path),
        None if known_paths.native_is_ca(&drv_abs) => {
            // CA outputs have a provisional path until their signed
            // realization. Staged and live parents use the same rule.
            let provisional = known_paths.native_provisional(&drv_abs, output.as_str()).ok_or_else(|| {
                Error::Store(format!("native dynamic CA unit {dependency}:{output} has no provisional path"))
            })?;
            Some(admit_dynamic_binding_path(
                String::from_utf8(provisional.to_vec()).map_err(|_| {
                    Error::Store(format!("native dynamic CA unit {dependency}:{output} path is not UTF-8"))
                })?,
                store_dir,
            )?)
        }
        None => {
            if required_outputs.contains(&binding_key) {
                return Err(Error::Store(format!(
                    "native dynamic unit '{}' requires a statically known path for {dependency}:{output}",
                    unit.id
                )));
            }
            None
        }
    };
    let Some(resolved_path) = resolved_path else {
        return Ok(None);
    };
    debug_assert!(
        resolved_path.as_str().starts_with(store_dir),
        "dynamic output bindings resolve inside the store directory"
    );
    Ok(Some((binding_key, resolved_path)))
}

pub(super) fn dynamic_placeholder_bindings(
    unit: &DynamicUnit,
    sources: &BTreeMap<SourceId, StorePath<String>>,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    known_paths: &impl NativeUnitLookup,
    store_dir: &str,
) -> Result<DynamicPlaceholderBindings, Error> {
    let required_outputs = required_dynamic_outputs(unit)?;
    let binding_count_max = unit.derivation.inputs.len();
    let mut source_bindings = BTreeMap::new();
    let mut output_bindings = BTreeMap::new();
    for input in &unit.derivation.inputs {
        match input {
            DynamicInput::Source { source } => {
                let path = sources.get(source).ok_or_else(|| {
                    Error::Store(format!("native dynamic unit '{}' references unknown source {source}", unit.id))
                })?;
                if source_bindings.len() >= binding_count_max {
                    return Err(Error::Store("native dynamic source bindings exceeded input bound".to_string()));
                }
                let binding_path = admit_dynamic_binding_path(path.to_absolute_path_with_prefix(store_dir), store_dir)?;
                source_bindings.insert(source.clone(), binding_path);
            }
            DynamicInput::UnitOutput {
                unit: dependency,
                output,
            } => {
                let binding = resolve_dynamic_output_binding(
                    unit,
                    dependency,
                    output,
                    registered_units,
                    known_paths,
                    store_dir,
                    &required_outputs,
                )?;
                if let Some((binding_key, binding_path)) = binding {
                    if output_bindings.len() >= binding_count_max {
                        return Err(Error::Store("native dynamic output bindings exceeded input bound".to_string()));
                    }
                    output_bindings.insert(binding_key, binding_path);
                }
            }
            DynamicInput::StorePath { .. } => {}
        }
    }
    assert!(source_bindings.len() <= unit.derivation.inputs.len());
    assert!(output_bindings.len() <= unit.derivation.inputs.len());
    Ok(DynamicPlaceholderBindings {
        sources: source_bindings,
        unit_outputs: output_bindings,
    })
}

pub(super) fn resolve_dynamic_value(
    unit: &DynamicUnit,
    value: &str,
    bindings: &DynamicPlaceholderBindings,
) -> Result<String, Error> {
    resolve_dynamic_placeholders(value, &bindings.sources, &bindings.unit_outputs)
        .map_err(|error| Error::Store(format!("resolving native dynamic placeholders for unit '{}': {error}", unit.id)))
}

pub(super) type NativeDynamicInputDerivations = BTreeMap<StorePath<String>, BTreeSet<String>>;
pub(super) type NativeDynamicInputSources = BTreeSet<StorePath<String>>;
pub(super) type NativeDynamicInputs = (NativeDynamicInputDerivations, NativeDynamicInputSources);

pub(super) fn resolve_native_dynamic_inputs(
    unit: &DynamicUnit,
    sources: &BTreeMap<SourceId, StorePath<String>>,
    registered_units: &BTreeMap<UnitId, StorePath<String>>,
    store_dir: &str,
) -> Result<NativeDynamicInputs, Error> {
    let mut input_derivations: BTreeMap<StorePath<String>, BTreeSet<String>> = BTreeMap::new();
    let mut input_sources = BTreeSet::new();
    for input in &unit.derivation.inputs {
        match input {
            DynamicInput::StorePath { path } => {
                input_sources.insert(parse_dynamic_store_path(DynamicStorePathInput {
                    path: path.as_str(),
                    store_dir,
                })?);
            }
            DynamicInput::Source { source } => {
                let path = sources.get(source).ok_or_else(|| {
                    Error::Store(format!("native dynamic unit '{}' references unknown source {source}", unit.id))
                })?;
                input_sources.insert(path.clone());
            }
            DynamicInput::UnitOutput {
                unit: dependency,
                output,
            } => {
                let drv_path = registered_units.get(dependency).ok_or_else(|| {
                    Error::Store(format!(
                        "native dynamic unit '{}' references unregistered dynamic unit {dependency}",
                        unit.id
                    ))
                })?;
                input_derivations.entry(drv_path.clone()).or_default().insert(output.as_str().to_owned());
            }
        }
    }
    debug_assert!(input_derivations.len() <= unit.derivation.inputs.len());
    debug_assert!(input_sources.len() <= unit.derivation.inputs.len());
    Ok((input_derivations, input_sources))
}

impl Worker {
    pub(super) fn declared_native_dynamic_outputs(
        &self,
        outcome: &BuildOutcome,
        known_paths: &DerivationRegistry,
    ) -> BTreeSet<String> {
        let drv_abs = outcome.drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
        let Some(entry) = known_paths.get_by_drv_path(&drv_abs) else {
            return BTreeSet::new();
        };
        entry.dynamic_plan_outputs.iter().cloned().collect()
    }

    pub(super) async fn scan_native_dynamic_plans<BServ>(
        &self,
        producer_key: &str,
        outcome: &BuildOutcome,
        builder: &Builder<BServ>,
        store_prefix: &str,
        declared_outputs: &BTreeSet<String>,
    ) -> Result<NativeDynamicPlanScan, Error>
    where
        BServ: BuildService + 'static,
    {
        let mut scan = NativeDynamicPlanScan::default();
        for output_name in declared_outputs {
            match self
                .scan_declared_native_dynamic_output(producer_key, output_name, outcome, builder, store_prefix)
                .await?
            {
                NativeDynamicPlanOutputScan::Accepted(accepted) => scan.accepted.push(*accepted),
                NativeDynamicPlanOutputScan::Rejected(rejected) => scan.rejected.push(rejected),
            }
        }
        Ok(scan)
    }

    pub(super) async fn scan_declared_native_dynamic_output<BServ>(
        &self,
        producer_key: &str,
        output_name: &str,
        outcome: &BuildOutcome,
        builder: &Builder<BServ>,
        store_prefix: &str,
    ) -> Result<NativeDynamicPlanOutputScan, Error>
    where
        BServ: BuildService + 'static,
    {
        let Some(path_info) = outcome.outputs.get(output_name) else {
            return Ok(NativeDynamicPlanOutputScan::Rejected(native_plan_rejection(NativePlanRejectionInput {
                identity: NativePlanIdentity {
                    producer_key,
                    output_name,
                },
                plan_artifact_path: None,
                raw_artifact_digest: None,
                kind: NativeDynamicPlanRejectionKind::MissingOutput,
                detail: "declared dynamic-plan output is missing from build result".to_string(),
            })));
        };

        let Some(size) = node_file_size(&path_info.node) else {
            return Ok(NativeDynamicPlanOutputScan::Rejected(native_plan_rejection(NativePlanRejectionInput {
                identity: NativePlanIdentity {
                    producer_key,
                    output_name,
                },
                plan_artifact_path: Some(path_info.store_path.clone()),
                raw_artifact_digest: None,
                kind: NativeDynamicPlanRejectionKind::NonRegularOutput,
                detail: "declared dynamic-plan output is not a regular file".to_string(),
            })));
        };

        if size > MAX_DYNAMIC_PLAN_BYTES {
            return Ok(NativeDynamicPlanOutputScan::Rejected(native_plan_rejection(NativePlanRejectionInput {
                identity: NativePlanIdentity {
                    producer_key,
                    output_name,
                },
                plan_artifact_path: Some(path_info.store_path.clone()),
                raw_artifact_digest: None,
                kind: NativeDynamicPlanRejectionKind::PlanTooLarge,
                detail: format!("declared dynamic-plan output is {size} bytes; limit is {MAX_DYNAMIC_PLAN_BYTES}"),
            })));
        }

        let content = match builder.read_blob(&path_info.node).await {
            Ok(content) => content,
            Err(err) => {
                return Ok(NativeDynamicPlanOutputScan::Rejected(native_plan_rejection(NativePlanRejectionInput {
                    identity: NativePlanIdentity {
                        producer_key,
                        output_name,
                    },
                    plan_artifact_path: Some(path_info.store_path.clone()),
                    raw_artifact_digest: None,
                    kind: NativeDynamicPlanRejectionKind::ReadFailed,
                    detail: err.to_string(),
                })));
            }
        };
        let raw_digest = blake3_hex(&content);
        let is_v2 = serde_json::from_slice::<NativePlanSchemaProbe<'_>>(&content)
            .is_ok_and(|probe| probe.schema == crate::dynamic_plan::MANTLE_PLAN_V2_SCHEMA);
        let decoded = if is_v2 {
            decode_validated_plan_v2(&content, store_prefix).map(CanonicalNativePlan::V2)
        } else {
            decode_validated_plan_v1(&content, store_prefix).map(CanonicalNativePlan::V1)
        };
        match decoded {
            Ok(plan) => {
                if let (Some(registry), CanonicalNativePlan::V2(native)) = (&builder.rust_wait_units, &plan)
                    && let Err(error) = crate::rust_waits::admit_native_provenance(registry, &native.plan.provenance)
                {
                    tracing::warn!(%error, "Rust wait identity attribution unavailable; ordinary plan admission continues");
                }
                Ok(NativeDynamicPlanOutputScan::Accepted(Box::new(accepted_native_plan(AcceptedNativePlanInput {
                    identity: NativePlanIdentity {
                        producer_key,
                        output_name,
                    },
                    plan_artifact_path: path_info.store_path.clone(),
                    raw_artifact_digest: raw_digest,
                    plan,
                }))))
            }
            Err(err) => Ok(NativeDynamicPlanOutputScan::Rejected(native_plan_rejection(NativePlanRejectionInput {
                identity: NativePlanIdentity {
                    producer_key,
                    output_name,
                },
                plan_artifact_path: Some(path_info.store_path.clone()),
                raw_artifact_digest: Some(raw_digest),
                kind: NativeDynamicPlanRejectionKind::InvalidPlan,
                detail: err.to_string(),
            }))),
        }
    }

    /// Publish the whole validated source batch before any unit or goal mutation.
    /// Ordinary pre-commit failures reject only this plan; uncertain commits abort
    /// the run rather than making a false "rejected without publication" claim.
    // Accepted V2 plans cap slices at MAX_PLAN_SLICES (256), so both subtree
    // and projected-path maps grow at most once per admitted slice.
    pub(super) async fn admit_v2_source_slices<BServ>(
        &self,
        accepted: &mut NativeDynamicPlanAccepted,
        outcome: &BuildOutcome,
        known_paths: &DerivationRegistry,
        builder: &mut Builder<BServ>,
        prepared: &mut Option<PreparedV2Registration>,
    ) -> Result<Option<NativeDynamicPlanRejection>, Error>
    where
        BServ: BuildService + 'static,
    {
        let CanonicalNativePlan::V2(plan) = &accepted.plan else {
            return Ok(None);
        };
        let slices = plan
            .plan
            .sources
            .iter()
            .filter_map(|source| match source {
                SourceV2::Slice(slice) => Some(slice),
                SourceV2::StorePath(_) => None,
            })
            .collect::<Vec<&SliceSource>>();
        let mut rows = slices
            .iter()
            .map(|slice| NativeDynamicSourceSliceReport {
                source_id: slice.id.as_str().to_owned(),
                producer_output: slice.producer_output.as_str().to_owned(),
                subpath: slice.subpath.clone(),
                declared_nar_blake3: slice.nar_blake3.as_str().to_owned(),
                observed_nar_blake3: None,
                admitted_store_path: None,
                disposition: "not-admitted".to_string(),
            })
            .collect::<Vec<_>>();
        let producer_path = outcome.drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
        let declared_by_producer = known_paths.get_by_drv_path(&producer_path).map(|entry| &entry.derivation.outputs);
        let declared_outputs = slices
            .iter()
            .filter(|slice| {
                slice.producer_output.as_str() != accepted.output_name
                    && declared_by_producer.is_some_and(|outputs| outputs.contains_key(slice.producer_output.as_str()))
            })
            .map(|slice| slice.producer_output.clone())
            .collect::<BTreeSet<_>>();
        let mut observations = Vec::with_capacity(slices.len());

        let mut observations_by_subtree: BTreeMap<(&OutputName, &str), usize> = BTreeMap::new();
        let mut facts = Vec::with_capacity(slices.len());
        for (slice, row) in slices.iter().zip(&mut rows) {
            let Some(output) = outcome
                .outputs
                .get(slice.producer_output.as_str())
                .filter(|_| declared_outputs.contains(&slice.producer_output))
            else {
                facts.push(SliceTreeFact {
                    source_id: slice.id.clone(),
                    producer_output: slice.producer_output.clone(),
                    subpath: slice.subpath.clone(),
                    kind: SliceNodeKind::Absent,
                    traversed_symlink: false,
                    observed_nar_blake3: None,
                    nar_bytes: 0,
                });
                continue;
            };
            let subtree_key = (&slice.producer_output, slice.subpath.as_str());
            let observation_index = if let Some(index) = observations_by_subtree.get(&subtree_key) {
                *index
            } else {
                let observation = match builder.observe_source_slice(&output.node, &slice.subpath).await {
                    Ok(observation) => observation,
                    Err(error) => {
                        let message = error.to_string();
                        let kind = if message.contains("verified-source-slice-absent") {
                            SliceNodeKind::Absent
                        } else if message.contains("verified-source-slice-symlink-traversal") {
                            SliceNodeKind::Symlink
                        } else {
                            let rejection_kind = if message.contains("verified-source-slice-limit") {
                                NativeDynamicPlanRejectionKind::SliceLimit
                            } else {
                                NativeDynamicPlanRejectionKind::ReadFailed
                            };
                            return Ok(Some(rejected_accepted_slice_plan(
                                accepted,
                                rows,
                                Some(&slice.id),
                                rejection_kind,
                                format!("source {} subpath {}: {message}", slice.id, slice.subpath),
                            )));
                        };
                        facts.push(SliceTreeFact {
                            source_id: slice.id.clone(),
                            producer_output: slice.producer_output.clone(),
                            subpath: slice.subpath.clone(),
                            kind,
                            traversed_symlink: kind == SliceNodeKind::Symlink,
                            observed_nar_blake3: None,
                            nar_bytes: 0,
                        });
                        continue;
                    }
                };
                let digest = NarDigest::new(data_encoding::HEXLOWER.encode(&observation.nar_blake3()))
                    .map_err(|error| Error::Store(format!("invalid observed source slice digest: {error}")))?;
                let kind = match observation.node() {
                    snix_castore::Node::File { .. } => SliceNodeKind::File,
                    snix_castore::Node::Directory { .. } => SliceNodeKind::Directory,
                    snix_castore::Node::Symlink { .. } => SliceNodeKind::Symlink,
                };
                let index = observations.len();
                observations.push(ObservedPlanSubtree {
                    observed: observation,
                    digest,
                    kind,
                });
                observations_by_subtree.insert(subtree_key, index);
                index
            };
            let observation = &observations[observation_index];
            let digest = &observation.digest;
            row.observed_nar_blake3 = Some(digest.as_str().to_owned());
            facts.push(SliceTreeFact {
                source_id: slice.id.clone(),
                producer_output: slice.producer_output.clone(),
                subpath: slice.subpath.clone(),
                kind: observation.kind,
                traversed_symlink: false,
                observed_nar_blake3: Some(digest.clone()),
                nar_bytes: observation.observed.nar_size(),
            });
        }
        let planned = match plan_slices(&slices, &declared_outputs, &facts) {
            Ok(planned) => planned,
            Err(rejection) => {
                return Ok(Some(rejected_accepted_slice_plan(
                    accepted,
                    rows,
                    Some(&rejection.source_id),
                    slice_rejection_kind(rejection.kind),
                    format!("source {}: {}", rejection.source_id, rejection.detail),
                )));
            }
        };
        let publications =
            planned.iter().filter(|slice| slice.publication_source_id == slice.source_id).collect::<Vec<_>>();
        let mut requests = Vec::with_capacity(publications.len());
        for slice in &publications {
            let subtree_key = (&slice.producer_output, slice.subpath.as_str());
            let observation_index = observations_by_subtree.get(&subtree_key).ok_or_else(|| {
                Error::Store(format!("missing observed subtree for source slice '{}'", slice.source_id))
            })?;
            requests.push(BuilderSourceSlice {
                observed: &observations[*observation_index].observed,
                store_name: &slice.store_name,
            });
        }
        // Project exactly the path the batch publisher will sign, then
        // validate the entire V2 unit graph and root closure before any write.
        let mut projected: BTreeMap<&SourceId, StorePath<String>> = BTreeMap::new();
        for (slice, request) in publications.iter().zip(&requests) {
            let observation = request.observed;
            let ca = CAHash::Nar(NixHash::Sha256(observation.nar_sha256()));
            let path = match build_ca_path_with_store_dir(
                &slice.store_name,
                &ca,
                Vec::<&str>::new(),
                false,
                builder.store_dir(),
            ) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(Some(rejected_accepted_slice_plan(
                        accepted,
                        rows,
                        Some(&slice.source_id),
                        NativeDynamicPlanRejectionKind::SlicePublication,
                        error.to_string(),
                    )));
                }
            };
            projected.insert(&slice.source_id, path);
        }
        for (slice, row) in planned.iter().zip(&mut rows) {
            let Some(path) = projected.get(&slice.publication_source_id) else {
                return Ok(Some(rejected_accepted_slice_plan(
                    accepted,
                    rows,
                    Some(&slice.source_id),
                    NativeDynamicPlanRejectionKind::InvalidPlan,
                    format!("source slice '{}' has no projected publication owner", slice.source_id),
                )));
            };
            row.admitted_store_path = Some(path.clone());
        }
        let staged = match prepare_v2_registration(accepted, &rows, known_paths, self) {
            Ok(staged) => staged,
            Err(error) => {
                return Ok(Some(rejected_accepted_slice_plan(
                    accepted,
                    rows,
                    None,
                    NativeDynamicPlanRejectionKind::InvalidPlan,
                    error.to_string(),
                )));
            }
        };
        let published = match builder.admit_source_slice_batch(&requests).await {
            Ok(published) => published,
            Err(error) => {
                if matches!(&error, Error::Store(detail) if detail.contains("verified-source-batch-publication-uncertain"))
                {
                    return Err(error);
                }
                return Ok(Some(rejected_accepted_slice_plan(
                    accepted,
                    rows,
                    None,
                    NativeDynamicPlanRejectionKind::SlicePublication,
                    error.to_string(),
                )));
            }
        };
        if published.len() != publications.len() {
            return Err(Error::Store(
                "verified source batch returned an incomplete result after publication".to_string(),
            ));
        }
        for ((slice, request), result) in publications.iter().zip(&requests).zip(&published) {
            if result.nar_blake3 != request.observed.nar_blake3()
                || result.nar_size != slice.nar_bytes
                || result.logical_store_path
                    != projected[&slice.source_id].to_absolute_path_with_prefix(builder.store_dir())
            {
                return Err(Error::Store(
                    "verified source batch returned a mismatched result after publication".to_string(),
                ));
            }
        }
        for row in &mut rows {
            row.disposition = "admitted".to_string();
        }
        accepted.source_slices = rows;
        *prepared = Some(staged);
        Ok(None)
    }

    pub(super) fn log_native_dynamic_plan_scan(&self, scan: &NativeDynamicPlanScan) {
        if scan.is_empty() {
            return;
        }
        for accepted in &scan.accepted {
            info!(
                producer = %accepted.producer_key,
                output = %accepted.output_name,
                plan_digest = %accepted.canonical_plan_digest,
                accepted_units = accepted.accepted_unit_ids.len(),
                "accepted native dynamic plan output"
            );
        }
        for rejected in &scan.rejected {
            tracing::warn!(
                producer = %rejected.producer_key,
                output = %rejected.output_name,
                reason = %rejected.kind.as_str(),
                detail = %rejected.detail,
                "rejected native dynamic plan output"
            );
        }
    }

    pub(super) fn register_accepted_native_dynamic_plan(
        &mut self,
        accepted: NativeDynamicPlanAccepted,
        staged: Option<PreparedV2Registration>,
        known_paths: &mut DerivationRegistry,
    ) -> Result<(), Error> {
        let registered = if let Some(mut staged) = staged {
            for path in staged.order {
                let unit = staged.staged.remove(&path).ok_or_else(|| {
                    Error::Store(format!("staged native dynamic unit disappeared after publication: {path}"))
                })?;
                known_paths.insert_registry_ready_dynamic(unit.ready, unit.dynamic_plan_outputs)?;
            }
            staged.registered
        } else {
            register_v1_dynamic_plan_units(&accepted, known_paths)?
        };
        let units_by_id: BTreeMap<&UnitId, &DynamicUnit> =
            accepted.plan.units().iter().map(|unit| (&unit.id, unit)).collect();
        for (root_unit_id, root_drv_path) in accepted.plan.roots().iter().zip(&registered.root_drv_paths) {
            let requested =
                units_by_id.get(root_unit_id).filter(|unit| !unit.requested_outputs.is_empty()).map(|unit| {
                    unit.requested_outputs.iter().map(|output| output.as_str().to_owned()).collect::<BTreeSet<_>>()
                });
            self.want_outputs(root_drv_path, known_paths, true, requested)?;
        }
        debug_assert!(registered.unit_drv_paths.len() >= accepted.plan.roots().len());
        self.native_plan_binding_facts.insert(
            (accepted.producer_key, accepted.output_name),
            NativePlanBindingFact::Accepted(Box::new(AcceptedNativePlanBinding {
                plan: accepted.plan,
                registered_units: registered.unit_drv_paths,
            })),
        );
        Ok(())
    }

    /// Inspect build outputs for `.drv` files. If found, parse and
    /// register them as new goals (dynamic derivations).
    pub(super) async fn detect_dynamic_derivations<BServ>(
        &mut self,
        producer_key: &str,
        outcome: &BuildOutcome,
        builder: &Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        native_dynamic_outputs: &BTreeSet<String>,
    ) -> Result<(), Error>
    where
        BServ: BuildService + 'static,
    {
        let discovered = self.scan_dynamic_derivations(outcome, builder, known_paths, native_dynamic_outputs).await?;
        if discovered.is_empty() {
            return Ok(());
        }
        self.activate_awaiting_dynamic_goals(producer_key, &discovered, known_paths)?;
        self.enqueue_discovered_dynamic_roots(&discovered, known_paths)?;
        Ok(())
    }

    // r[impl dynamic_derivation_admission.registry_boundary]
    pub(super) async fn scan_dynamic_derivations<BServ>(
        &self,
        outcome: &BuildOutcome,
        builder: &Builder<BServ>,
        known_paths: &mut DerivationRegistry,
        native_dynamic_outputs: &BTreeSet<String>,
    ) -> Result<Vec<crate::dynamic::DynamicDrv>, Error>
    where
        BServ: BuildService + 'static,
    {
        let admission_policy = DynamicAdmissionLimits::default();
        let store_prefix = known_paths.store_dir().to_string();
        let mut output_names = Vec::with_capacity(outcome.outputs.len());
        let mut ready = Vec::with_capacity(outcome.outputs.len());
        for (output_name, path_info) in &outcome.outputs {
            if native_dynamic_outputs.contains(output_name)
                || !crate::dynamic::is_drv_output(&path_info.store_path, &path_info.node)
            {
                continue;
            }
            let content = builder.read_blob(&path_info.node).await?;
            let Some(parsed) =
                parse_dynamic_candidate(&content, &path_info.store_path, &store_prefix, admission_policy)?
            else {
                continue;
            };
            let validated = validate_dynamic_candidate(parsed, &store_prefix, admission_policy)?;
            let parent_facts = observe_dynamic_parent_facts(&validated, known_paths);
            let resolved = resolve_dynamic_identity(validated, &parent_facts)?;
            let existing = observe_existing_dynamic_registration(&resolved, known_paths);
            output_names.push(output_name.clone());
            ready.push(plan_dynamic_registration(resolved, existing.as_ref())?);
        }
        let selected = validate_registry_ready_batch(&ready)?;
        let mut selected_output_names = Vec::with_capacity(selected.len());
        let mut selected_ready = Vec::with_capacity(selected.len());
        for (index, (output_name, item)) in output_names.into_iter().zip(ready).enumerate() {
            let index = u32::try_from(index)
                .map_err(|_| Error::Store("dynamic admission batch index exceeds u32".to_string()))?;
            if selected.contains(&index) {
                selected_output_names.push(output_name);
                selected_ready.push(item);
            }
        }
        debug_assert_eq!(selected_ready.len(), selected.len(), "selected batch must be complete");
        self.apply_dynamic_registration_batch(outcome, known_paths, selected_output_names, selected_ready)
    }

    pub(super) fn apply_dynamic_registration_batch(
        &self,
        outcome: &BuildOutcome,
        known_paths: &mut DerivationRegistry,
        output_names: Vec<String>,
        ready: Vec<RegistryReadyDynamicDerivation>,
    ) -> Result<Vec<crate::dynamic::DynamicDrv>, Error> {
        let mut discovered = Vec::with_capacity(ready.len());
        for (output_name, item) in output_names.into_iter().zip(ready) {
            known_paths.insert_registry_ready_discovered(&item)?;
            info!(
                producer = %outcome.drv_path.name(),
                dynamic_drv = %item.drv_path().name(),
                output = %output_name,
                "admitted dynamic derivation in build output"
            );
            discovered.push(item.into_dynamic_drv(output_name));
        }
        Ok(discovered)
    }

    pub(super) fn activate_awaiting_dynamic_goals(
        &mut self,
        producer_key: &str,
        discovered: &[crate::dynamic::DynamicDrv],
        known_paths: &DerivationRegistry,
    ) -> Result<(), Error> {
        let awaiting = self.registry.awaiting_producer(producer_key);
        let Some(dyn_drv) = discovered.first() else {
            return Ok(());
        };
        for awaiting_key in &awaiting {
            let goal = self
                .registry
                .get_mut(awaiting_key)
                .ok_or_else(|| Error::Store(format!("worker: awaiting goal not found: {awaiting_key}")))?;
            let drv_name = goal.drv_path.name().to_owned();
            goal.set_derivation(dyn_drv.derivation.clone())?;
            let validated_demand =
                validate_output_selection(&drv_name, &dyn_drv.derivation, self.goal_demands.get(awaiting_key))?;
            self.goal_demands.insert(awaiting_key.clone(), validated_demand);
            let dep_drv_paths: Vec<StorePath<String>> = dyn_drv.derivation.input_derivations.keys().cloned().collect();
            for (dep_sp, dep_outputs) in &dyn_drv.derivation.input_derivations {
                let dep_key = dep_sp.to_absolute_path();
                let dep_abs = dep_sp.to_absolute_path_with_prefix(known_paths.store_dir());
                if known_paths.get_by_drv_path(&dep_abs).is_some() || self.registry.contains(&dep_key) {
                    self.want_outputs(dep_sp, known_paths, false, Some(dep_outputs.clone()))?;
                }
            }
            if let Some(trace) = self.causal_trace.as_mut() {
                for dep_sp in &dep_drv_paths {
                    trace.dependency_required(awaiting_key, &dep_sp.to_absolute_path());
                }
            }
            self.wire_deps_and_inspect(awaiting_key, &dep_drv_paths)?;
        }
        Ok(())
    }

    pub(super) fn enqueue_discovered_dynamic_roots(
        &mut self,
        discovered: &[crate::dynamic::DynamicDrv],
        known_paths: &mut DerivationRegistry,
    ) -> Result<(), Error> {
        for dyn_drv in discovered {
            let key = dyn_drv.drv_store_path.to_absolute_path();
            if self.registry.contains(&key) {
                continue;
            }
            self.want(&dyn_drv.drv_store_path, known_paths, true)?;
        }
        Ok(())
    }
}
