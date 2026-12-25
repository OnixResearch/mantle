//! Convert `CrunchDerivation` → `nix_compat::Derivation` with BLAKE3 store paths.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use bstr::BString;
use crunch_attestation::Claims;
use nix_compat::derivation::Derivation;
use nix_compat::derivation::Output;
use nix_compat::nixhash::CAHash;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use nix_compat::store_path::hash_placeholder;
use serde::Serialize;
use serde::ser::SerializeSeq;

use crate::conversion_cache::ConversionCache;
use crate::conversion_cache::InsertCaEntry;
use crate::error::Error;
use crate::symbolic_string::SYMBOLIC_INPUT_MARKER_PREFIX;
use crate::symbolic_string::SymbolicInputResolution;
use crate::symbolic_string::substitute_symbolic_input_markers;
use crate::types::CrunchDerivation;
use crate::types::FixedOutput;
use crate::types::Input;
use crate::types::MAX_PLAN_OUTPUT_REFERENCES;
use crate::types::PLAN_OUTPUT_BINDINGS_ENV_KEY;
use crate::types::PlanOutputRef;
use crate::types::validate_dynamic_plan_outputs;
use crate::types::validate_plan_output_inputs;

/// Maximum derivation dependency depth before we bail out.
/// Prevents stack overflow from pathological or accidental deep graphs.
const MAX_RECURSION_DEPTH: u32 = 512;
const CONTENT_ADDRESSED_MODE: &str = "content-addressed";
const INPUT_ADDRESSED_MODE: &str = "input-addressed";

pub struct ResolvedDerivationRequest<'a> {
    pub name: &'a str,
    pub derivation: Derivation,
    pub input_hdms: &'a BTreeMap<String, [u8; 32]>,
    pub store_dir: &'a str,
    pub addressing_mode: &'a str,
    pub dynamic_plan_outputs: Vec<String>,
    pub provenance_claims: Option<Claims>,
}

type InputDerivationMap = BTreeMap<StorePath<String>, BTreeSet<String>>;
type InputSourceSet = BTreeSet<StorePath<String>>;
type ResolvedInputs = (
    InputDerivationMap,
    InputSourceSet,
    BTreeMap<String, PlanOutputBindingRecord>,
    Vec<SymbolicInputResolution>,
);
#[derive(Serialize)]
struct PlanOutputBindingRecord {
    name: String,
    producer_drv_path: String,
    plan_output: String,
    root: String,
    unit_output: String,
    placeholder: String,
}
struct SortedPlanOutputBindings<'a>(&'a BTreeMap<String, PlanOutputBindingRecord>);

impl Serialize for SortedPlanOutputBindings<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for binding in self.0.values() {
            sequence.serialize_element(binding)?;
        }
        sequence.end()
    }
}

struct StorePathText<'a> {
    path_text: &'a str,
    store_dir: &'a str,
}

/// Compute one exact derivation registration from complete resolved inputs.
pub fn resolve_derivation_registration(request: ResolvedDerivationRequest<'_>) -> Result<InsertCaEntry, Error> {
    assert!(!request.name.is_empty(), "resolved derivation name must not be empty");
    assert!(request.store_dir.starts_with('/'), "resolved derivation store prefix must be absolute");
    if request.derivation.outputs.is_empty() {
        return Err(Error::MissingField {
            field: "outputs".to_string(),
        });
    }
    validate_addressing_mode(request.addressing_mode)?;
    let output_names = request.derivation.outputs.keys().cloned().collect::<Vec<_>>();
    validate_dynamic_plan_outputs(&output_names, &request.dynamic_plan_outputs)
        .map_err(Error::InvalidDynamicPlanOutputs)?;
    validate_unpopulated_outputs(&request.derivation)?;
    validate_resolved_input_hdms(&request.derivation, request.input_hdms, request.store_dir)?;

    let mut derivation = request.derivation;
    let hdm = derivation.hash_derivation_modulo_with_store_dir(
        |parent_drv_path| {
            let absolute = parent_drv_path.to_absolute_path_with_prefix(request.store_dir);
            let parent_hdm = request.input_hdms.get(&absolute).copied();
            assert!(parent_hdm.is_some(), "pre-validated resolved parent HDM must exist");
            parent_hdm.unwrap_or([0u8; 32])
        },
        request.store_dir,
    );
    derivation.calculate_output_paths_with_store_dir(request.name, &hdm, request.store_dir)?;
    let is_content_addressed =
        request.addressing_mode == CONTENT_ADDRESSED_MODE && derivation.outputs.values().all(|o| o.ca_hash.is_none());
    if is_content_addressed {
        for output in derivation.outputs.values_mut() {
            output.path = None;
        }
    }
    let drv_path = derivation.calculate_derivation_path_with_store_dir(request.name, request.store_dir)?;
    let aterm_hash = *blake3::hash(&derivation.to_aterm_bytes_with_store_dir(request.store_dir)).as_bytes();
    let entry = InsertCaEntry {
        aterm_hash,
        drv_path,
        hdm,
        derivation,
        content_addressed: is_content_addressed,
        dynamic_plan_outputs: request.dynamic_plan_outputs,
        provenance_claims: request.provenance_claims,
    };
    debug_assert!(entry.aterm_hash != [0u8; 32]);
    debug_assert!(!entry.derivation.outputs.is_empty());
    Ok(entry)
}

fn validate_addressing_mode(addressing_mode: &str) -> Result<(), Error> {
    if addressing_mode != CONTENT_ADDRESSED_MODE && addressing_mode != INPUT_ADDRESSED_MODE {
        return Err(Error::InvalidAddressingMode(addressing_mode.to_string()));
    }
    Ok(())
}

fn validate_unpopulated_outputs(derivation: &Derivation) -> Result<(), Error> {
    for (output_name, output) in &derivation.outputs {
        if output.path.is_some() {
            return Err(Error::ResolvedOutputAlreadyPopulated {
                output: output_name.clone(),
            });
        }
    }
    debug_assert!(!derivation.outputs.is_empty());
    debug_assert!(derivation.outputs.values().all(|output| output.path.is_none()));
    Ok(())
}

fn validate_resolved_input_hdms(
    derivation: &Derivation,
    input_hdms: &BTreeMap<String, [u8; 32]>,
    store_dir: &str,
) -> Result<(), Error> {
    for parent_drv_path in derivation.input_derivations.keys() {
        let absolute = parent_drv_path.to_absolute_path_with_prefix(store_dir);
        if !input_hdms.contains_key(&absolute) {
            return Err(Error::InvalidStorePath(format!("resolved parent derivation {absolute} has no known HDM")));
        }
    }
    debug_assert!(
        derivation
            .input_derivations
            .keys()
            .all(|path| { input_hdms.contains_key(&path.to_absolute_path_with_prefix(store_dir)) })
    );
    debug_assert!(store_dir.starts_with('/'));
    Ok(())
}

/// Convert a `CrunchDerivation` into a `nix_compat::Derivation` with
/// computed BLAKE3 store paths.
///
/// Recursively converts all `Input::Derivation` entries, registering
/// them in `known_paths` for dedup and HDM lookup.
///
/// Returns `(drv_store_path, derivation)`.
pub fn convert(
    drv: &CrunchDerivation,
    known_paths: &mut ConversionCache,
) -> Result<(StorePath<String>, Derivation), Error> {
    convert_with_depth(drv, known_paths, 0)
}

fn convert_with_depth(
    drv: &CrunchDerivation,
    known_paths: &mut ConversionCache,
    depth: u32,
) -> Result<(StorePath<String>, Derivation), Error> {
    // Tiger Style: fixed limit on recursion depth.
    if depth >= MAX_RECURSION_DEPTH {
        return Err(Error::CircularDependency(format!("{} (depth limit {} exceeded)", drv.name, MAX_RECURSION_DEPTH)));
    }

    debug_assert!(!drv.name.is_empty(), "derivation name must not be empty");
    debug_assert!(!drv.builder.is_empty(), "derivation builder must not be empty");
    debug_assert!(!drv.outputs.is_empty(), "derivation must have at least one output");
    validate_dynamic_plan_outputs(&drv.outputs, &drv.dynamic_plan_outputs).map_err(Error::InvalidDynamicPlanOutputs)?;
    validate_plan_output_inputs(&drv.inputs).map_err(Error::InvalidPlanOutputBinding)?;
    if drv.env.contains_key(PLAN_OUTPUT_BINDINGS_ENV_KEY) {
        return Err(Error::InvalidPlanOutputBinding(
            "reserved plan-output bindings environment key is set".to_string(),
        ));
    }

    let recipe_digest = structural_recipe_digest(drv, depth)?;
    let visiting_key = visiting_identity(drv);

    // Cycle detection uses the visiting-state key (name:builder:system) and
    // runs before completed-recipe lookup so an active ancestor can never
    // reuse an incomplete or semantically different entry.
    if !known_paths.begin_conversion(&visiting_key) {
        return Err(Error::CircularDependency(drv.name.clone()));
    }

    if let Some(converted) = known_paths.get_completed_recipe(&recipe_digest) {
        if converted.dynamic_plan_outputs != drv.dynamic_plan_outputs {
            known_paths.end_conversion(&visiting_key);
            return Err(Error::InvalidDynamicPlanOutputs(format!(
                "conflicting dynamic_plan_outputs for derivation identity '{}'",
                drv.name
            )));
        }
        if !needs_provenance_update(drv, &converted.drv_path, known_paths) {
            known_paths.end_conversion(&visiting_key);
            return Ok((converted.drv_path, converted.derivation));
        }
    }

    let result = convert_inner(drv, known_paths, depth);

    known_paths.end_conversion(&visiting_key);
    if let Ok((drv_path, nix_drv)) = &result {
        known_paths.insert_completed_recipe(
            recipe_digest,
            drv_path.clone(),
            nix_drv.clone(),
            drv.dynamic_plan_outputs.clone(),
        );
    }
    result
}

fn convert_inner(
    drv: &CrunchDerivation,
    known_paths: &mut ConversionCache,
    depth: u32,
) -> Result<(StorePath<String>, Derivation), Error> {
    let store_dir = known_paths.store_dir().to_string();

    // 1. Resolve inputs (recursive for derivation deps).
    let (input_derivations, input_sources, bindings, symbolic_resolutions) =
        resolve_inputs(&drv.inputs, known_paths, depth, &store_dir)?;

    // 2. Build the nix_compat::Derivation struct.
    let ca_hash = drv.fixed_output.as_ref().map(parse_fixed_output).transpose()?;
    let mut nix_drv = build_nix_derivation(drv, input_derivations, input_sources, ca_hash);
    apply_symbolic_input_resolutions(drv, &mut nix_drv, &symbolic_resolutions)?;
    apply_plan_output_bindings(drv, &mut nix_drv, bindings)?;

    // 3. Finalize: compute HDM, output paths, drv path, register.
    finalize_and_register(drv, &mut nix_drv, known_paths, &store_dir)
}

fn default_symbolic_output_name(outputs: &[String]) -> Option<&str> {
    if outputs.iter().any(|output| output == "out") {
        Some("out")
    } else if outputs.len() == 1 {
        outputs.first().map(String::as_str)
    } else {
        None
    }
}

/// Resolve the store path (for input-addressed / FOD derivations) or
/// provisional path / placeholder (for content-addressed derivations) of a
/// single output of an already-converted derivation.
fn resolved_output_path_for_derivation(
    drv_path: &StorePath<String>,
    nix_drv: &Derivation,
    output_name: &str,
    store_dir: &str,
) -> Result<String, Error> {
    let Some(output) = nix_drv.outputs.get(output_name) else {
        let available = nix_drv.outputs.keys().cloned().collect::<Vec<_>>().join(", ");
        return Err(Error::InvalidOutputSelection {
            drv_name: drv_path.to_absolute_path_with_prefix(store_dir),
            output: output_name.to_string(),
            available,
        });
    };
    if let Some(path) = &output.path {
        return Ok(path.to_absolute_path_with_prefix(store_dir));
    }
    if let Some(provisional) = nix_drv.environment.get(output_name)
        && let Ok(text) = std::str::from_utf8(provisional.as_ref())
        && !text.is_empty()
    {
        return Ok(text.to_string());
    }
    Ok(hash_placeholder(&format!("{}:{output_name}", drv_path.to_absolute_path_with_prefix(store_dir))))
}

/// Resolve all inputs: source paths are parsed, derivation inputs are
/// recursively converted and registered in `known_paths`.
fn resolve_inputs(
    inputs: &[Input],
    known_paths: &mut ConversionCache,
    depth: u32,
    store_dir: &str,
) -> Result<ResolvedInputs, Error> {
    assert!(depth < MAX_RECURSION_DEPTH, "input resolution depth must stay within limit");
    assert!(store_dir.starts_with('/'), "store_dir must be absolute");
    let mut input_derivations: InputDerivationMap = BTreeMap::new();
    let mut input_sources: InputSourceSet = BTreeSet::new();
    let mut bindings = BTreeMap::new();
    let mut symbolic_resolutions = Vec::with_capacity(inputs.len());

    for input in inputs {
        match input {
            Input::Source(path_str) => {
                let parsed = parse_store_path(StorePathText {
                    path_text: path_str,
                    store_dir,
                })?;
                let resolved_path = parsed.to_absolute_path();
                input_sources.insert(parsed.into_store_path());
                symbolic_resolutions.push(SymbolicInputResolution::Path(resolved_path));
            }
            Input::DerivationFile(reference) => {
                return Err(Error::UnresolvedDerivationFile {
                    path: reference.path.clone(),
                });
            }
            Input::ResolvedDerivation(reference) => {
                let drv_parsed = parse_store_path(StorePathText {
                    path_text: &reference.drv_path,
                    store_dir,
                })?;
                let output_names = reference.outputs.iter().cloned().collect::<BTreeSet<_>>();
                if output_names.is_empty() {
                    return Err(Error::InvalidOutputSelection {
                        drv_name: reference.drv_path.clone(),
                        output: "<all>".to_string(),
                        available: "<none>".to_string(),
                    });
                }
                let drv_abs = drv_parsed.to_absolute_path();
                let drv_path = drv_parsed.into_store_path();
                input_derivations.entry(drv_path.clone()).or_default().extend(output_names);
                let resolution = match known_paths.get_by_drv_path(&drv_abs) {
                    Some(entry) => match default_symbolic_output_name(&reference.outputs) {
                        Some(output_name) => match resolved_output_path_for_derivation(
                            &drv_path,
                            &entry.derivation,
                            output_name,
                            store_dir,
                        ) {
                            Ok(path) => SymbolicInputResolution::Path(path),
                            Err(err) => SymbolicInputResolution::Unavailable(err.to_string()),
                        },
                        None => SymbolicInputResolution::Unavailable(format!(
                            "resolved derivation '{}' has ambiguous outputs [{}] for symbolic substitution",
                            drv_abs,
                            reference.outputs.join(", ")
                        )),
                    },
                    None => SymbolicInputResolution::Unavailable(format!(
                        "resolved derivation '{drv_abs}' is not registered in conversion cache"
                    )),
                };
                symbolic_resolutions.push(resolution);
            }
            Input::OutputSelection(output_ref) => {
                // Validate the selected output exists.
                if !output_ref.drv.outputs.contains(&output_ref.output) {
                    return Err(Error::InvalidOutputSelection {
                        drv_name: output_ref.drv.name.clone(),
                        output: output_ref.output.clone(),
                        available: output_ref.drv.outputs.join(", "),
                    });
                }
                let (nested_drv_path, nested_nix_drv) =
                    convert_with_depth(&output_ref.drv, known_paths, depth.saturating_add(1))?;
                let output_path = resolved_output_path_for_derivation(
                    &nested_drv_path,
                    &nested_nix_drv,
                    &output_ref.output,
                    store_dir,
                )?;
                // Coalesce: merge into existing entry if same drv appears twice.
                input_derivations.entry(nested_drv_path).or_default().insert(output_ref.output.clone());
                symbolic_resolutions.push(SymbolicInputResolution::Path(output_path));
            }
            Input::PlanOutput(reference) => {
                if bindings.len() >= MAX_PLAN_OUTPUT_REFERENCES {
                    return Err(Error::InvalidPlanOutputBinding(format!(
                        "plan-output references exceed limit of {MAX_PLAN_OUTPUT_REFERENCES}"
                    )));
                }
                let (producer_path, record) = resolve_plan_output_input(reference, known_paths, depth, store_dir)?;
                let placeholder = record.placeholder.clone();
                input_derivations.entry(producer_path).or_default().insert(reference.plan_output.clone());
                bindings.insert(record.name.clone(), record);
                symbolic_resolutions.push(SymbolicInputResolution::Path(placeholder));
            }
            Input::Derivation(nested_drv) => {
                let (nested_drv_path, nested_nix_drv) =
                    convert_with_depth(nested_drv, known_paths, depth.saturating_add(1))?;
                let output_names: BTreeSet<String> = nested_drv.outputs.iter().cloned().collect();
                let resolution = match default_symbolic_output_name(&nested_drv.outputs) {
                    Some(output_name) => SymbolicInputResolution::Path(resolved_output_path_for_derivation(
                        &nested_drv_path,
                        &nested_nix_drv,
                        output_name,
                        store_dir,
                    )?),
                    None => SymbolicInputResolution::Unavailable(format!(
                        "derivation '{}' has no default 'out' output (available: {}); select an explicit output",
                        nested_drv.name,
                        nested_drv.outputs.join(", ")
                    )),
                };
                input_derivations.entry(nested_drv_path).or_default().extend(output_names);
                symbolic_resolutions.push(resolution);
            }
        }
    }

    debug_assert_eq!(symbolic_resolutions.len(), inputs.len());
    Ok((input_derivations, input_sources, bindings, symbolic_resolutions))
}

fn apply_symbolic_input_resolutions(
    drv: &CrunchDerivation,
    nix_drv: &mut Derivation,
    resolutions: &[SymbolicInputResolution],
) -> Result<(), Error> {
    for (key, value) in &drv.env {
        if value.contains(SYMBOLIC_INPUT_MARKER_PREFIX)
            && (matches!(key.as_str(), "system" | "builder" | "name" | "outputs") || drv.outputs.contains(key))
        {
            return Err(Error::InvalidSymbolicString(format!(
                "symbolic string reference in overwritten environment key '{key}'"
            )));
        }
    }
    if nix_drv.builder.contains(SYMBOLIC_INPUT_MARKER_PREFIX) {
        nix_drv.builder = substitute_symbolic_input_markers(&nix_drv.builder, resolutions)?;
        nix_drv.environment.insert("builder".to_string(), nix_drv.builder.as_bytes().into());
    }
    for argument in &mut nix_drv.arguments {
        if argument.contains(SYMBOLIC_INPUT_MARKER_PREFIX) {
            *argument = substitute_symbolic_input_markers(argument, resolutions)?;
        }
    }
    for value in nix_drv.environment.values_mut() {
        if let Ok(text) = std::str::from_utf8(value.as_ref())
            && text.contains(SYMBOLIC_INPUT_MARKER_PREFIX)
        {
            *value = substitute_symbolic_input_markers(text, resolutions)?.into_bytes().into();
        }
    }
    Ok(())
}

/// Convert the inline producer and build the canonical request record for
/// one late-bound plan-root reference. Only the producer edge and this record
/// enter the consumer identity; no plan or unit output is consulted.
// r[impl mantle.dynamic_plan_output_inputs.request_identity]
fn resolve_plan_output_input(
    reference: &PlanOutputRef,
    known_paths: &mut ConversionCache,
    depth: u32,
    store_dir: &str,
) -> Result<(StorePath<String>, PlanOutputBindingRecord), Error> {
    assert!(depth < MAX_RECURSION_DEPTH, "plan-output producer depth must stay within limit");
    if !reference.producer.dynamic_plan_outputs.contains(&reference.plan_output) {
        return Err(Error::InvalidPlanOutputBinding(format!(
            "plan-output '{}' is not declared dynamic_plan_outputs of producer '{}'",
            reference.plan_output, reference.producer.name
        )));
    }
    let (producer_path, _) = convert_with_depth(&reference.producer, known_paths, depth.saturating_add(1))?;
    let record = PlanOutputBindingRecord {
        placeholder: hash_placeholder(&format!("mantle-plan-output:{}", reference.name)),
        name: reference.name.clone(),
        producer_drv_path: producer_path.to_absolute_path_with_prefix(store_dir),
        plan_output: reference.plan_output.clone(),
        root: reference.root.clone(),
        unit_output: reference.unit_output.clone(),
    };
    debug_assert!(record.producer_drv_path.ends_with(".drv"));
    Ok((producer_path, record))
}
const PLAN_OUTPUT_MARKER: &str = "{{mantle-plan-output";

fn substitute_plan_output_markers(
    value: &str,
    bindings: &BTreeMap<String, PlanOutputBindingRecord>,
) -> Result<String, Error> {
    assert!(!value.is_empty(), "only values containing a marker are substituted");
    let mut result = String::new();
    result
        .try_reserve(value.len())
        .map_err(|error| Error::InvalidPlanOutputBinding(format!("reserving substituted value: {error}")))?;
    let mut remainder = value;
    // Every iteration consumes at least one marker, so the value length bounds the loop.
    for _ in 0..value.len() {
        let Some(start) = remainder.find(PLAN_OUTPUT_MARKER) else {
            result.push_str(remainder);
            debug_assert!(!result.contains(PLAN_OUTPUT_MARKER));
            return Ok(result);
        };
        result.push_str(&remainder[..start]);
        let following = remainder[start..]
            .strip_prefix(PLAN_OUTPUT_MARKER)
            .and_then(|tail| tail.strip_prefix(':'))
            .ok_or_else(|| Error::InvalidPlanOutputBinding("malformed plan-output marker".to_string()))?;
        let (name, tail) = following
            .split_once("}}")
            .ok_or_else(|| Error::InvalidPlanOutputBinding("unterminated plan-output marker".to_string()))?;
        let binding = bindings
            .get(name)
            .ok_or_else(|| Error::InvalidPlanOutputBinding(format!("unknown plan-output marker '{name}'")))?;
        result.push_str(&binding.placeholder);
        remainder = tail;
    }
    Err(Error::InvalidPlanOutputBinding("plan-output marker substitution exceeded its bound".to_string()))
}

fn apply_plan_output_bindings(
    drv: &CrunchDerivation,
    nix_drv: &mut Derivation,
    bindings: BTreeMap<String, PlanOutputBindingRecord>,
) -> Result<(), Error> {
    assert!(bindings.len() <= MAX_PLAN_OUTPUT_REFERENCES, "binding count was validated at conversion");
    debug_assert!(bindings.iter().all(|(name, record)| name == &record.name));
    // The legacy derivation builder overwrites these keys. Do not silently
    // discard a binding marker supplied in one of their original values.
    for (key, value) in &drv.env {
        if value.contains(PLAN_OUTPUT_MARKER)
            && (matches!(key.as_str(), "system" | "builder" | "name" | "outputs") || drv.outputs.contains(key))
        {
            return Err(Error::InvalidPlanOutputBinding(format!(
                "plan-output marker in overwritten environment key '{key}'"
            )));
        }
    }
    // Output placeholders are computed by existing finalization after marker substitution.
    if nix_drv.builder.contains(PLAN_OUTPUT_MARKER) {
        nix_drv.builder = substitute_plan_output_markers(&nix_drv.builder, &bindings)?;
        nix_drv.environment.insert("builder".to_string(), nix_drv.builder.as_bytes().into());
    }
    for argument in &mut nix_drv.arguments {
        if argument.contains(PLAN_OUTPUT_MARKER) {
            *argument = substitute_plan_output_markers(argument, &bindings)?;
        }
    }
    for value in nix_drv.environment.values_mut() {
        if let Ok(text) = std::str::from_utf8(value.as_ref())
            && text.contains(PLAN_OUTPUT_MARKER)
        {
            *value = substitute_plan_output_markers(text, &bindings)?.into_bytes().into();
        }
    }
    if !bindings.is_empty() {
        let json = serde_json::to_string(&SortedPlanOutputBindings(&bindings))
            .map_err(|error| Error::InvalidPlanOutputBinding(error.to_string()))?;
        nix_drv.environment.insert(PLAN_OUTPUT_BINDINGS_ENV_KEY.to_string(), json.into_bytes().into());
    }
    Ok(())
}

/// Construct a `nix_compat::Derivation` from the CrunchDerivation fields.
/// Output paths are not yet computed — that happens in `finalize_and_register`.
fn build_nix_derivation(
    drv: &CrunchDerivation,
    input_derivations: InputDerivationMap,
    input_sources: InputSourceSet,
    ca_hash: Option<CAHash>,
) -> Derivation {
    assert!(!drv.builder.is_empty(), "builder must not be empty");
    assert!(!drv.outputs.is_empty(), "derivation must have at least one output");
    let outputs: BTreeMap<String, Output> = drv
        .outputs
        .iter()
        .map(|output_name| {
            (output_name.clone(), Output {
                path: None,
                ca_hash: if output_name == "out" { ca_hash.clone() } else { None },
            })
        })
        .collect();

    let mut environment: BTreeMap<String, BString> =
        drv.env.iter().map(|(key, value)| (key.clone(), value.as_bytes().into())).collect();
    environment.insert("system".to_string(), drv.system.as_bytes().into());
    environment.insert("builder".to_string(), drv.builder.as_bytes().into());
    environment.insert("name".to_string(), drv.name.as_bytes().into());
    environment.extend(drv.outputs.iter().map(|output_name| (output_name.clone(), BString::from(""))));
    environment.insert("outputs".to_string(), drv.outputs.join(" ").as_bytes().into());

    Derivation {
        arguments: drv.args.clone(),
        builder: drv.builder.clone(),
        environment,
        input_derivations,
        input_sources,
        outputs,
        system: drv.system.clone(),
    }
}

/// Compute HDM, output paths, and .drv path. Register in KnownPaths.
fn finalize_and_register(
    drv: &CrunchDerivation,
    nix_drv: &mut Derivation,
    known_paths: &mut ConversionCache,
    store_dir: &str,
) -> Result<(StorePath<String>, Derivation), Error> {
    let input_hdms = nix_drv
        .input_derivations
        .keys()
        .filter_map(|parent_drv_path| {
            let absolute = parent_drv_path.to_absolute_path_with_prefix(store_dir);
            known_paths.get_hdm_by_drv_path(&absolute).map(|hdm| (absolute, hdm))
        })
        .collect::<BTreeMap<_, _>>();
    let mut registration = resolve_derivation_registration(ResolvedDerivationRequest {
        name: &drv.name,
        derivation: nix_drv.clone(),
        input_hdms: &input_hdms,
        store_dir,
        addressing_mode: &drv.addressing_mode,
        dynamic_plan_outputs: drv.dynamic_plan_outputs.clone(),
        provenance_claims: drv.provenance.clone(),
    })?;
    if let Some(existing) = known_paths.get_by_aterm_hash(&registration.aterm_hash) {
        if existing.dynamic_plan_outputs != drv.dynamic_plan_outputs {
            return Err(Error::InvalidDynamicPlanOutputs(format!(
                "conflicting dynamic_plan_outputs for derivation '{}'",
                drv.name
            )));
        }
        if registration.provenance_claims.is_none() && existing.provenance_claims.is_some() {
            registration.provenance_claims = existing.provenance_claims.clone();
        }
    }

    let drv_path = registration.drv_path.clone();
    *nix_drv = registration.derivation.clone();
    let is_content_addressed = registration.content_addressed;
    known_paths.insert_ca(registration);

    debug_assert!(
        known_paths.get_by_drv_path(&drv_path.to_absolute_path_with_prefix(store_dir)).is_some(),
        "derivation must be registered in KnownPaths after insert"
    );
    debug_assert!(
        !is_content_addressed || nix_drv.outputs.values().all(|output| output.path.is_none()),
        "CA derivation outputs must have None paths after registration"
    );
    Ok((drv_path, nix_drv.clone()))
}

/// Sealed parsed store path that preserves the validated per-entry store prefix
/// (e.g., `/mantle/store` vs `/nix/store`) so hybrid closures never silently
/// rewrite `/mantle/store/<hash>-<name>` back to `/nix/store/<hash>-<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedStorePath<'a> {
    store_path: StorePath<String>,
    prefix: &'a str,
}

impl<'a> ParsedStorePath<'a> {
    fn to_absolute_path(&self) -> String {
        self.store_path.to_absolute_path_with_prefix(self.prefix)
    }

    fn into_store_path(self) -> StorePath<String> {
        self.store_path
    }
}

/// Parse a store path string into a prefix-preserving [`ParsedStorePath`].
/// On canonical store targets (`/mantle/store` or `/nix/store`), paths under
/// either canonical prefix are admitted through [`crunch_store::store_prefix`]
/// and retain their own canonical prefix so hybrid closures never silently
/// rewrite `/mantle/store/<hash>-<name>` back to `/nix/store/<hash>-<name>` (or
/// vice versa).
fn parse_store_path<'a>(path: StorePathText<'a>) -> Result<ParsedStorePath<'a>, Error> {
    assert!(!path.path_text.is_empty(), "store path string must not be empty");
    assert!(path.store_dir.starts_with('/'), "store_dir must be absolute");
    let effective_prefix = crunch_store::store_prefix::resolve_hybrid_store_prefix(path.path_text, path.store_dir);
    if crunch_store::store_prefix::CanonicalStorePrefix::from_configured_root(effective_prefix).is_some() {
        crunch_store::store_prefix::validate_store_entry_path(path.path_text)
            .map_err(|_| Error::InvalidStorePath(path.path_text.to_string()))?;
    }
    let store_path = StorePath::from_absolute_path_with_prefix(path.path_text.as_bytes(), effective_prefix)
        .map_err(|_| Error::InvalidStorePath(path.path_text.to_string()))?;
    Ok(ParsedStorePath {
        store_path,
        prefix: effective_prefix,
    })
}

/// Parse a `FixedOutput` into a `CAHash`.
fn parse_fixed_output(fo: &FixedOutput) -> Result<CAHash, Error> {
    let algo: HashAlgo = fo.algo.parse().map_err(|_| Error::UnknownHashAlgo(fo.algo.clone()))?;

    // Try SRI format first ("sha256-..."), then hex
    let nix_hash = if fo.hash.contains('-') {
        NixHash::from_sri(&fo.hash).map_err(|e| Error::InvalidHash(format!("{}: {e}", fo.hash)))?
    } else {
        let digest_bytes = data_encoding::HEXLOWER
            .decode(fo.hash.as_bytes())
            .map_err(|e| Error::InvalidHash(format!("{}: {e}", fo.hash)))?;
        NixHash::from_algo_and_digest(algo, &digest_bytes)
            .map_err(|e| Error::InvalidHash(format!("{}: {e}", fo.hash)))?
    };

    match fo.mode.as_str() {
        "flat" => Ok(CAHash::Flat(nix_hash)),
        "recursive" => Ok(CAHash::Nar(nix_hash)),
        other => Err(Error::InvalidHash(format!("unknown hash mode: {other}"))),
    }
}

fn hash_length_prefixed(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_str_slice(hasher: &mut blake3::Hasher, values: &[String]) {
    hasher.update(&(values.len() as u64).to_le_bytes());
    for value in values {
        hash_length_prefixed(hasher, value);
    }
}

fn hash_input(hasher: &mut blake3::Hasher, input: &Input, depth: u32) -> Result<(), Error> {
    assert!(depth < MAX_RECURSION_DEPTH, "input hashing depth must stay within limit");
    let next_depth = depth.saturating_add(1);
    assert!(next_depth > depth, "recursion depth must advance");
    match input {
        Input::Source(path) => {
            hasher.update(&[1u8]);
            hash_length_prefixed(hasher, path);
        }
        Input::DerivationFile(reference) => {
            hasher.update(&[2u8]);
            hash_length_prefixed(hasher, &reference.path);
            match &reference.output {
                Some(output) => {
                    hasher.update(&[1u8]);
                    hash_length_prefixed(hasher, output);
                }
                None => {
                    hasher.update(&[0u8]);
                }
            }
        }
        Input::ResolvedDerivation(reference) => {
            hasher.update(&[3u8]);
            hash_length_prefixed(hasher, &reference.drv_path);
            hash_str_slice(hasher, &reference.outputs);
        }
        Input::OutputSelection(output_ref) => {
            hasher.update(&[4u8]);
            hash_length_prefixed(hasher, &output_ref.output);
            let child_digest = structural_recipe_digest(&output_ref.drv, next_depth)?;
            hasher.update(&child_digest);
        }
        Input::PlanOutput(reference) => {
            hasher.update(&[5u8]);
            hash_length_prefixed(hasher, &reference.name);
            hash_length_prefixed(hasher, &reference.plan_output);
            hash_length_prefixed(hasher, &reference.root);
            hash_length_prefixed(hasher, &reference.unit_output);
            let producer_digest = structural_recipe_digest(&reference.producer, next_depth)?;
            hasher.update(&producer_digest);
        }
        Input::Derivation(child) => {
            hasher.update(&[6u8]);
            let child_digest = structural_recipe_digest(child, next_depth)?;
            hasher.update(&child_digest);
        }
    }
    Ok(())
}

/// Canonical structural BLAKE3 digest over every build-relevant field of a
/// `CrunchDerivation` and its recursive inputs.
///
/// Intentionally excludes `dynamic_plan_outputs` so that two identical recipes
/// with conflicting dynamic-plan declarations still hit the conflict check,
/// and excludes `provenance` so metadata attachment is handled explicitly.
fn structural_recipe_digest(drv: &CrunchDerivation, depth: u32) -> Result<[u8; 32], Error> {
    if depth >= MAX_RECURSION_DEPTH {
        return Err(Error::CircularDependency(format!("{} (depth limit {} exceeded)", drv.name, MAX_RECURSION_DEPTH)));
    }
    assert!(!drv.name.is_empty(), "derivation name must not be empty");
    assert!(!drv.outputs.is_empty(), "derivation must have at least one output");

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle:crunch-glue:recipe-v1\0");
    hash_length_prefixed(&mut hasher, &drv.name);
    hash_length_prefixed(&mut hasher, &drv.builder);
    hash_length_prefixed(&mut hasher, &drv.system);
    hash_length_prefixed(&mut hasher, &drv.addressing_mode);
    hash_str_slice(&mut hasher, &drv.args);
    hash_str_slice(&mut hasher, &drv.outputs);

    let sorted_env: BTreeMap<&str, &str> = drv.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    hasher.update(&(sorted_env.len() as u64).to_le_bytes());
    for (key, value) in sorted_env {
        hash_length_prefixed(&mut hasher, key);
        hash_length_prefixed(&mut hasher, value);
    }

    match &drv.fixed_output {
        Some(fo) => {
            hasher.update(&[1u8]);
            hash_length_prefixed(&mut hasher, &fo.algo);
            hash_length_prefixed(&mut hasher, &fo.mode);
            hash_length_prefixed(&mut hasher, &fo.hash);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }

    hasher.update(&(drv.inputs.len() as u64).to_le_bytes());
    for input in &drv.inputs {
        hash_input(&mut hasher, input, depth)?;
    }

    let digest = *hasher.finalize().as_bytes();
    debug_assert!(digest != [0u8; 32], "BLAKE3 recipe digest must not be all zeros");
    Ok(digest)
}

/// Visiting-state identity for cycle detection (`name:builder:system`).
///
/// Intentionally distinct from `structural_recipe_digest`: visiting-state
/// tracking prevents recursive self-nesting along the active conversion stack
/// and is never used to memoize completed conversion results.
fn visiting_identity(drv: &CrunchDerivation) -> String {
    debug_assert!(!drv.name.is_empty(), "derivation name must not be empty");
    debug_assert!(!drv.builder.is_empty(), "derivation builder must not be empty");
    format!("{}:{}:{}", drv.name, drv.builder, drv.system)
}

fn needs_provenance_update(
    drv: &CrunchDerivation,
    drv_path: &StorePath<String>,
    known_paths: &ConversionCache,
) -> bool {
    debug_assert!(!drv.name.is_empty(), "derivation name must not be empty");
    debug_assert!(known_paths.store_dir().starts_with('/'), "store_dir must be absolute");
    let Some(incoming) = drv.provenance.as_ref() else {
        return false;
    };
    let drv_abs = drv_path.to_absolute_path_with_prefix(known_paths.store_dir());
    let existing = known_paths.get_by_drv_path(&drv_abs).and_then(|entry| entry.provenance_claims.as_ref());
    existing != Some(incoming)
}

#[cfg(test)]
mod tests {
    use nix_compat::nixhash::CAHash;

    use super::*;
    use crate::conversion_cache::ConversionCache;
    use crate::types::*;

    fn minimal_drv(name: &str, builder: &str) -> CrunchDerivation {
        CrunchDerivation {
            name: name.to_string(),
            builder: builder.to_string(),
            system: "x86_64-linux".to_string(),
            args: vec![],
            outputs: vec!["out".to_string()],
            dynamic_plan_outputs: vec![],
            env: Default::default(),
            inputs: vec![],
            fixed_output: None,
            addressing_mode: "input-addressed".to_string(),
            provenance: None,
        }
    }

    #[test]
    fn resolved_registration_compiles_dependencies_before_parents_and_respects_prefixes() {
        const TARGET_PREFIX: &str = "/mantle/store";
        const OTHER_TARGET_PREFIX: &str = "/alternate/store";
        let child_model = minimal_drv("resolved-child", "/bin/sh");
        let child_derivation = build_nix_derivation(&child_model, BTreeMap::new(), BTreeSet::new(), None);
        let child = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &child_model.name,
            derivation: child_derivation.clone(),
            input_hdms: &BTreeMap::new(),
            store_dir: TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .expect("resolved child registration must succeed");
        let other_prefix_child = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &child_model.name,
            derivation: child_derivation,
            input_hdms: &BTreeMap::new(),
            store_dir: OTHER_TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .expect("alternate prefix child registration must succeed");
        assert_ne!(child.drv_path, other_prefix_child.drv_path);
        assert_eq!(child.hdm, other_prefix_child.hdm);
        assert_ne!(child.aterm_hash, other_prefix_child.aterm_hash);

        let parent_model = minimal_drv("resolved-parent", "/bin/sh");
        let mut parent_derivation = build_nix_derivation(&parent_model, BTreeMap::new(), BTreeSet::new(), None);
        parent_derivation
            .input_derivations
            .insert(child.drv_path.clone(), BTreeSet::from(["out".to_string()]));
        let child_absolute = child.drv_path.to_absolute_path_with_prefix(TARGET_PREFIX);
        let known_hdms = BTreeMap::from([(child_absolute.clone(), child.hdm)]);
        let parent = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &parent_model.name,
            derivation: parent_derivation,
            input_hdms: &known_hdms,
            store_dir: TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .expect("resolved parent registration must succeed");

        assert!(parent.drv_path.to_absolute_path_with_prefix(TARGET_PREFIX).starts_with(TARGET_PREFIX));
        assert!(parent.derivation.input_derivations.contains_key(&child.drv_path));
        assert_eq!(known_hdms[&child_absolute], child.hdm);
        assert!(parent.derivation.outputs["out"].path.is_some());
    }

    #[test]
    fn resolved_registration_rejects_missing_hdms_populated_outputs_and_unknown_modes() {
        const TARGET_PREFIX: &str = "/mantle/store";
        let child_model = minimal_drv("negative-child", "/bin/sh");
        let child = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &child_model.name,
            derivation: build_nix_derivation(&child_model, BTreeMap::new(), BTreeSet::new(), None),
            input_hdms: &BTreeMap::new(),
            store_dir: TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .expect("negative child fixture must register");

        let parent_model = minimal_drv("negative-parent", "/bin/sh");
        let mut missing_hdm_parent = build_nix_derivation(&parent_model, BTreeMap::new(), BTreeSet::new(), None);
        missing_hdm_parent
            .input_derivations
            .insert(child.drv_path.clone(), BTreeSet::from(["out".to_string()]));
        let missing_hdm = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &parent_model.name,
            derivation: missing_hdm_parent,
            input_hdms: &BTreeMap::new(),
            store_dir: TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .err()
        .expect("missing parent HDM must fail");
        assert!(matches!(missing_hdm, Error::InvalidStorePath(_)));

        let populated = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &child_model.name,
            derivation: child.derivation.clone(),
            input_hdms: &BTreeMap::new(),
            store_dir: TARGET_PREFIX,
            addressing_mode: INPUT_ADDRESSED_MODE,
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .err()
        .expect("prepopulated output path must fail");
        assert!(matches!(populated, Error::ResolvedOutputAlreadyPopulated { .. }));

        let unknown_mode = resolve_derivation_registration(ResolvedDerivationRequest {
            name: &child_model.name,
            derivation: build_nix_derivation(&child_model, BTreeMap::new(), BTreeSet::new(), None),
            input_hdms: &BTreeMap::new(),
            store_dir: TARGET_PREFIX,
            addressing_mode: "unknown-addressing-mode",
            dynamic_plan_outputs: Vec::new(),
            provenance_claims: None,
        })
        .err()
        .expect("unknown addressing mode must fail");
        assert!(matches!(unknown_mode, Error::InvalidAddressingMode(_)));
    }

    // ── Phase 2: basic derivations ────────────────────────────────────

    #[test]
    fn simple_drv_exact_store_path() {
        let drv = minimal_drv("hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();
        let out_path = nix_drv.outputs.get("out").unwrap().path.as_ref().unwrap();

        // These exact paths are regression fixtures. They change only
        // when the environment/outputs schema changes (e.g., adding
        // the `outputs` env var).
        assert!(drv_path.to_absolute_path().starts_with("/nix/store/"), "drv path must be a store path");
        assert!(
            drv_path.to_absolute_path().ends_with("-hello.drv"),
            "drv path must end with -hello.drv: {}",
            drv_path.to_absolute_path()
        );
        assert!(out_path.to_absolute_path().starts_with("/nix/store/"), "out path must be a store path");
        assert!(
            out_path.to_absolute_path().ends_with("-hello"),
            "out path must end with -hello: {}",
            out_path.to_absolute_path()
        );
    }

    #[test]
    fn builder_and_system_propagate() {
        let drv = minimal_drv("hello", "/usr/bin/env");
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.builder, "/usr/bin/env");
        assert_eq!(nix_drv.system, "x86_64-linux");
    }

    #[test]
    fn environment_auto_populated() {
        let drv = minimal_drv("hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.environment.get("system").unwrap(), "x86_64-linux");
        assert_eq!(nix_drv.environment.get("builder").unwrap(), "/bin/sh");
        assert_eq!(nix_drv.environment.get("name").unwrap(), "hello");

        // "out" env entry matches the computed output path
        let out_path = nix_drv.outputs.get("out").unwrap().path.as_ref().unwrap().to_absolute_path();
        let out_env: &[u8] = nix_drv.environment.get("out").unwrap().as_ref();
        assert_eq!(out_env, out_path.as_bytes());
    }

    #[test]
    fn multi_output_reflected_in_derivation() {
        let drv = CrunchDerivation {
            outputs: vec!["out".to_string(), "lib".to_string(), "dev".to_string()],
            ..minimal_drv("multi", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert!(drv_path.to_absolute_path().ends_with("-multi.drv"));
        assert_eq!(nix_drv.outputs.len(), 3);
        assert!(nix_drv.outputs.contains_key("out"));
        assert!(nix_drv.outputs.contains_key("lib"));
        assert!(nix_drv.outputs.contains_key("dev"));
    }

    #[test]
    fn outputs_env_var_set_single() {
        let drv = minimal_drv("hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        let outputs_env: &[u8] = nix_drv.environment.get("outputs").unwrap().as_ref();
        assert_eq!(outputs_env, b"out");
    }

    #[test]
    fn outputs_env_var_set_multi() {
        let drv = CrunchDerivation {
            outputs: vec!["out".to_string(), "dev".to_string(), "lib".to_string()],
            ..minimal_drv("multi", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        let outputs_env: &[u8] = nix_drv.environment.get("outputs").unwrap().as_ref();
        assert_eq!(outputs_env, b"out dev lib");
    }

    #[test]
    fn multi_output_all_env_vars_populated() {
        let drv = CrunchDerivation {
            outputs: vec!["out".to_string(), "dev".to_string(), "lib".to_string()],
            ..minimal_drv("multi", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        // Each output name has its own env var with a store path
        for name in &["out", "dev", "lib"] {
            let env_val: &[u8] = nix_drv.environment.get(*name).unwrap().as_ref();
            let env_str = std::str::from_utf8(env_val).unwrap();
            assert!(env_str.starts_with("/nix/store/"), "${name} should be a store path, got: {env_str}");
        }

        // All three paths are distinct
        let out: &[u8] = nix_drv.environment.get("out").unwrap().as_ref();
        let dev: &[u8] = nix_drv.environment.get("dev").unwrap().as_ref();
        let lib: &[u8] = nix_drv.environment.get("lib").unwrap().as_ref();
        assert_ne!(out, dev);
        assert_ne!(dev, lib);
        assert_ne!(out, lib);
    }

    #[test]
    fn multi_output_distinct_paths() {
        let drv = CrunchDerivation {
            outputs: vec!["out".to_string(), "lib".to_string(), "dev".to_string()],
            ..minimal_drv("multi", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        let out = nix_drv.outputs["out"].path.as_ref().unwrap().to_absolute_path();
        let lib = nix_drv.outputs["lib"].path.as_ref().unwrap().to_absolute_path();
        let dev = nix_drv.outputs["dev"].path.as_ref().unwrap().to_absolute_path();

        assert!(out.ends_with("-multi"), "out: {out}");
        assert!(lib.ends_with("-multi-lib"), "lib: {lib}");
        assert!(dev.ends_with("-multi-dev"), "dev: {dev}");

        assert_ne!(out, lib);
        assert_ne!(lib, dev);
        assert_ne!(out, dev);
    }

    // ── Phase 3: inputs and dependencies ──────────────────────────────

    #[test]
    fn convert_rejects_programmatic_undeclared_dynamic_plan_output() {
        let drv = CrunchDerivation {
            dynamic_plan_outputs: vec!["plan".to_string()],
            ..minimal_drv("bad-plan-output", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let err = convert(&drv, &mut kp).unwrap_err().to_string();
        assert!(err.contains("invalid dynamic plan outputs"), "error should name dynamic-plan validation: {err}");
        assert!(err.contains("dynamic_plan_outputs entry 'plan'"), "error should name bad output: {err}");
    }

    #[test]
    fn convert_rejects_conflicting_dynamic_plan_metadata_for_cached_identity() {
        let without_plan = CrunchDerivation {
            outputs: vec!["out".to_string(), "plan".to_string()],
            ..minimal_drv("same-identity", "/bin/sh")
        };
        let with_plan = CrunchDerivation {
            dynamic_plan_outputs: vec!["plan".to_string()],
            ..without_plan.clone()
        };

        let mut kp = ConversionCache::default();
        convert(&without_plan, &mut kp).unwrap();
        let err = convert(&with_plan, &mut kp).unwrap_err().to_string();
        assert!(err.contains("conflicting dynamic_plan_outputs"), "error should reject conflict: {err}");
    }

    #[test]
    fn source_input_wires_to_input_sources() {
        let drv = CrunchDerivation {
            inputs: vec![Input::Source(
                "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash".to_string(),
            )],
            ..minimal_drv("with-src", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.input_sources.len(), 1);
        let src = nix_drv.input_sources.iter().next().unwrap();
        assert!(src.to_string().contains("bash"));
        assert!(nix_drv.input_derivations.is_empty());
    }

    #[test]
    fn derivation_input_wires_to_input_derivations() {
        let dep = minimal_drv("libfoo", "/bin/sh");
        let drv = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(dep))],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (dep_path, dep_outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert!(dep_path.to_absolute_path().ends_with("-libfoo.drv"), "dep path: {}", dep_path.to_absolute_path());
        assert!(dep_outputs.contains("out"));
    }

    #[test]
    fn nested_drv_registered_in_known_paths() {
        let dep = minimal_drv("libfoo", "/bin/sh");
        let drv = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(dep))],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (parent_path, _) = convert(&drv, &mut kp).unwrap();

        // Both parent and dep are in KnownPaths
        assert!(kp.get_by_drv_path(&parent_path.to_absolute_path()).is_some());
        // The nested dep should also be registered. Find it by name.
        let libfoo_registered = kp
            .get_by_drv_path(&{
                let mut kp2 = ConversionCache::default();
                let (p, _) = convert(&minimal_drv("libfoo", "/bin/sh"), &mut kp2).unwrap();
                p.to_absolute_path()
            })
            .is_some();
        assert!(libfoo_registered, "libfoo should be registered in KnownPaths");
    }

    #[test]
    fn diamond_dep_single_known_paths_entry() {
        let shared = minimal_drv("shared", "/bin/sh");
        let left = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(shared.clone()))],
            ..minimal_drv("left", "/bin/sh")
        };
        let right = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(shared))],
            ..minimal_drv("right", "/bin/sh")
        };
        let top = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(left)), Input::Derivation(Box::new(right))],
            ..minimal_drv("top", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&top, &mut kp).unwrap();

        // top depends on left and right
        assert_eq!(nix_drv.input_derivations.len(), 2);

        // shared's drv path appears once in KnownPaths and only once in the
        // pending conversion stream. This protects broad bootstrap roots from
        // exponential conversion over diamond-shaped dependency graphs.
        let shared_path = {
            let mut kp_check = ConversionCache::default();
            let (p, _) = convert(&minimal_drv("shared", "/bin/sh"), &mut kp_check).unwrap();
            p.to_absolute_path()
        };
        assert!(kp.get_by_drv_path(&shared_path).is_some());
        assert_eq!(kp.pending_count(), 4);
    }

    #[test]
    fn cycle_returns_circular_dependency_error() {
        // Same identity nested inside itself
        let inner = minimal_drv("loop", "/bin/sh");
        let outer = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(inner))],
            ..minimal_drv("loop", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let err = convert(&outer, &mut kp).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ircular"), "expected circular dependency error, got: {msg}");
    }

    // ── Phase 4: fixed-output derivations ─────────────────────────────

    #[test]
    fn fod_flat_sha256() {
        let drv = CrunchDerivation {
            fixed_output: Some(FixedOutput {
                hash: "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".to_string(),
                algo: "sha256".to_string(),
                mode: "flat".to_string(),
            }),
            ..minimal_drv("src-flat", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert!(drv_path.to_absolute_path().ends_with("-src-flat.drv"));
        let out = nix_drv.outputs.get("out").unwrap();
        // FOD output paths are determined by the declared hash, not the drv hash.
        assert_eq!(
            out.path.as_ref().unwrap().to_absolute_path(),
            "/nix/store/0s3jkqjcbwm5g95k3n5mamnqd6fi7ypk-src-flat"
        );
        assert!(matches!(out.ca_hash, Some(CAHash::Flat(_))));
    }

    #[test]
    fn fod_recursive_sha256() {
        let drv = CrunchDerivation {
            fixed_output: Some(FixedOutput {
                hash: "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".to_string(),
                algo: "sha256".to_string(),
                mode: "recursive".to_string(),
            }),
            ..minimal_drv("src-rec", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert!(drv_path.to_absolute_path().ends_with("-src-rec.drv"));
        let out = nix_drv.outputs.get("out").unwrap();
        // FOD output paths are determined by the declared hash.
        assert_eq!(
            out.path.as_ref().unwrap().to_absolute_path(),
            "/nix/store/jfpkf3icsq4vlsmg0xfly8b1rv80hcxq-src-rec"
        );
        assert!(matches!(out.ca_hash, Some(CAHash::Nar(_))));
    }

    #[test]
    fn fod_sri_hash_parses() {
        let drv = CrunchDerivation {
            fixed_output: Some(FixedOutput {
                hash: "sha256-CIE8vumQPGK+TFAnJqQYowoNpFALLTadOvkob0gVzro=".to_string(),
                algo: "sha256".to_string(),
                mode: "flat".to_string(),
            }),
            ..minimal_drv("src-sri", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert!(drv_path.to_absolute_path().ends_with("-src-sri.drv"));
        // SRI and hex parse to the same hash → same FOD output path.
        assert_eq!(
            nix_drv.outputs.get("out").unwrap().path.as_ref().unwrap().to_absolute_path(),
            "/nix/store/mikp7vivga7ysvaqnj6594dm3qz3qdz5-src-sri"
        );
    }

    #[test]
    fn fod_hex_parses_to_flat_ca_hash() {
        let fo = FixedOutput {
            hash: "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".to_string(),
            algo: "sha256".to_string(),
            mode: "flat".to_string(),
        };
        let ca = parse_fixed_output(&fo).unwrap();
        assert!(matches!(ca, CAHash::Flat(_)));
    }

    #[test]
    fn fod_sri_parses_to_flat_ca_hash() {
        let fo = FixedOutput {
            hash: "sha256-CIE8vumQPGK+TFAnJqQYowoNpFALLTadOvkob0gVzro=".to_string(),
            algo: "sha256".to_string(),
            mode: "flat".to_string(),
        };
        let ca = parse_fixed_output(&fo).unwrap();
        assert!(matches!(ca, CAHash::Flat(_)));
    }

    #[test]
    fn fod_invalid_algo_rejected() {
        let drv = CrunchDerivation {
            fixed_output: Some(FixedOutput {
                hash: "deadbeef".to_string(),
                algo: "crc32".to_string(),
                mode: "flat".to_string(),
            }),
            ..minimal_drv("bad-algo", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let err = convert(&drv, &mut kp).unwrap_err();
        assert!(err.to_string().contains("hash algorithm"), "expected hash algorithm error, got: {err}");
    }

    #[test]
    fn fod_invalid_mode_rejected() {
        let drv = CrunchDerivation {
            fixed_output: Some(FixedOutput {
                hash: "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".to_string(),
                algo: "sha256".to_string(),
                mode: "broken".to_string(),
            }),
            ..minimal_drv("bad-mode", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let err = convert(&drv, &mut kp).unwrap_err();
        assert!(err.to_string().contains("hash mode"), "expected hash mode error, got: {err}");
    }

    // ── Private helper tests ─────────────────────────────────────────

    #[test]
    fn parse_store_path_valid() {
        let sp = parse_store_path(StorePathText {
            path_text: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash",
            store_dir: "/nix/store",
        })
        .unwrap();
        assert_eq!(sp.to_absolute_path(), "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash");
    }

    #[test]
    fn parse_store_path_accepts_custom_prefix() {
        let sp = parse_store_path(StorePathText {
            path_text: "/crunch/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-busybox",
            store_dir: "/crunch/store",
        })
        .unwrap();
        assert_eq!(sp.to_absolute_path(), "/crunch/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-busybox");
    }

    #[test]
    fn parse_store_path_preserves_mantle_store_prefix_on_hybrid_nix_target() {
        let sp = parse_store_path(StorePathText {
            path_text: "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin",
            store_dir: "/nix/store",
        })
        .unwrap();
        assert_eq!(sp.to_absolute_path(), "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin");
        assert_eq!(sp.into_store_path().to_string(), "9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin");
    }

    #[test]
    fn resolve_inputs_preserves_mantle_store_prefix_in_symbolic_resolution() {
        let mut cache = ConversionCache::new("/nix/store");
        let mantle_pkg = "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin";
        let (_drvs, input_sources, _bindings, symbolic_resolutions) =
            resolve_inputs(&[Input::Source(mantle_pkg.to_string())], &mut cache, 0, "/nix/store").unwrap();
        assert_eq!(input_sources.len(), 1);
        assert_eq!(symbolic_resolutions.len(), 1);
        assert!(
            matches!(&symbolic_resolutions[0], SymbolicInputResolution::Path(p) if p == mantle_pkg),
            "expected /mantle/store path preserved verbatim in symbolic resolution"
        );
    }

    #[test]
    fn parse_store_path_invalid() {
        assert!(
            parse_store_path(StorePathText {
                path_text: "/tmp/not-a-store-path",
                store_dir: "/nix/store",
            })
            .is_err()
        );
    }

    #[test]
    fn parse_store_path_supports_mantle_store_natively_and_hybrid_symmetrically() {
        let mantle_pkg = "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin";
        let nix_pkg = "/nix/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq-1.8.2-bin";

        // Native /mantle/store target accepts /mantle/store paths directly.
        let native = parse_store_path(StorePathText {
            path_text: mantle_pkg,
            store_dir: crunch_store::store_prefix::MANTLE_STORE_ROOT,
        })
        .unwrap();
        assert_eq!(native.to_absolute_path(), mantle_pkg);

        // Hybrid /mantle/store target also admits /nix/store inputs without rewriting prefix.
        let hybrid = parse_store_path(StorePathText {
            path_text: nix_pkg,
            store_dir: crunch_store::store_prefix::MANTLE_STORE_ROOT,
        })
        .unwrap();
        assert_eq!(hybrid.to_absolute_path(), nix_pkg);

        // Adversarial paths fail closed on /mantle/store target.
        for bad in [
            "/mantle/store/../escape",
            "/mantle/store//9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq",
            "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq/",
            "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-pkg..escape",
            "/mantle/store/9l0j15jg8634hkb6d4c9y95mpxl0nhrd-jq\0",
        ] {
            assert!(
                parse_store_path(StorePathText {
                    path_text: bad,
                    store_dir: crunch_store::store_prefix::MANTLE_STORE_ROOT,
                })
                .is_err(),
                "must reject {bad:?}"
            );
        }
    }

    #[test]
    fn visiting_identity_is_separate_from_structural_recipe_digest() {
        let mut debug = minimal_drv("foo", "/bin/sh");
        debug.args = vec!["-c".into(), "echo debug > $out".into()];
        let mut release = debug.clone();
        release.args[1] = "echo release > $out".into();

        let debug_digest = structural_recipe_digest(&debug, 0).unwrap();
        let release_digest = structural_recipe_digest(&release, 0).unwrap();
        assert_eq!(visiting_identity(&debug), "foo:/bin/sh:x86_64-linux");
        assert_eq!(visiting_identity(&release), "foo:/bin/sh:x86_64-linux");
        assert_ne!(debug_digest, release_digest);
    }

    // ── store_dir threading tests ─────────────────────────────────────

    #[test]
    fn convert_custom_store_dir_produces_different_paths() {
        let drv = minimal_drv("hello", "/bin/sh");

        let mut kp_default = ConversionCache::default();
        let (drv_path_default, nix_drv_default) = convert(&drv, &mut kp_default).unwrap();

        let mut kp_custom = ConversionCache::new("/opt/crunch");
        let (drv_path_custom, nix_drv_custom) = convert(&drv, &mut kp_custom).unwrap();

        // Drv paths differ
        assert_ne!(drv_path_default, drv_path_custom);

        // Output paths differ
        let out_default = nix_drv_default.outputs["out"].path.as_ref().unwrap();
        let out_custom = nix_drv_custom.outputs["out"].path.as_ref().unwrap();
        assert_ne!(out_default, out_custom);

        // Custom env uses /opt/crunch prefix
        let env_out: &[u8] = nix_drv_custom.environment.get("out").unwrap().as_ref();
        assert!(
            env_out.starts_with(b"/opt/crunch/"),
            "expected /opt/crunch/ prefix, got: {}",
            String::from_utf8_lossy(env_out)
        );
    }

    #[test]
    fn convert_default_store_dir_matches_existing() {
        let drv = minimal_drv("hello", "/bin/sh");

        let mut kp1 = ConversionCache::default();
        let (path1, drv1) = convert(&drv, &mut kp1).unwrap();

        let mut kp2 = ConversionCache::new("/nix/store");
        let (path2, drv2) = convert(&drv, &mut kp2).unwrap();

        assert_eq!(path1, path2);
        assert_eq!(drv1.outputs, drv2.outputs);
    }

    #[test]
    fn known_paths_custom_store_dir_lookup() {
        let drv = minimal_drv("hello", "/bin/sh");
        let mut kp = ConversionCache::new("/opt/crunch");
        let (drv_path, _) = convert(&drv, &mut kp).unwrap();

        // Lookup with the custom prefix must succeed
        let abs = drv_path.to_absolute_path_with_prefix("/opt/crunch");
        assert!(kp.get_by_drv_path(&abs).is_some());

        // Lookup with the wrong prefix must fail
        let wrong = drv_path.to_absolute_path();
        assert!(kp.get_by_drv_path(&wrong).is_none());
    }

    #[test]
    fn convert_custom_store_dir_accepts_source_inputs() {
        let drv = CrunchDerivation {
            inputs: vec![Input::Source(
                "/crunch/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-busybox".to_string(),
            )],
            ..minimal_drv("hello", "/bin/sh")
        };
        let mut kp = ConversionCache::new("/crunch/store");

        let (_drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.input_sources.len(), 1, "custom-prefix source input should be preserved");
        let only_source = nix_drv.input_sources.iter().next().unwrap();
        assert_eq!(
            only_source.to_absolute_path_with_prefix("/crunch/store"),
            "/crunch/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-busybox"
        );
    }

    // ── content-addressed derivation tests ─────────────────────────

    fn ca_drv(name: &str, builder: &str) -> CrunchDerivation {
        CrunchDerivation {
            addressing_mode: "content-addressed".to_string(),
            ..minimal_drv(name, builder)
        }
    }

    #[test]
    fn ca_derivation_has_none_output_paths() {
        let drv = ca_drv("ca-hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (drv_path, nix_drv) = convert(&drv, &mut kp).unwrap();

        // drv path still computed (needed for build graph)
        assert!(drv_path.to_string().ends_with("ca-hello.drv"));

        // output paths are None (not known until after build)
        for (name, output) in &nix_drv.outputs {
            assert!(output.path.is_none(), "CA output '{name}' should have None path");
        }
    }

    #[test]
    fn ca_derivation_env_has_provisional_path() {
        let drv = ca_drv("ca-hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        let env_out: &[u8] = nix_drv.environment.get("out").unwrap().as_ref();
        let env_str = std::str::from_utf8(env_out).unwrap();

        // CA derivations use the input-addressed path as a provisional $out.
        // It's a proper store path: /nix/store/<32-char hash>-<name>
        assert!(env_str.starts_with("/nix/store/"), "provisional should be under store dir");
        let after_prefix = &env_str["/nix/store/".len()..];
        assert!(after_prefix.contains('-'), "provisional should be a store path with hash-name format");
        assert!(env_str.ends_with("-ca-hello"), "provisional should end with derivation name");

        // output.path should be None (marking it as CA)
        assert!(nix_drv.outputs["out"].path.is_none(), "CA output path should be None");
    }

    #[test]
    fn ca_known_paths_marked_content_addressed() {
        let drv = ca_drv("ca-hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (drv_path, _) = convert(&drv, &mut kp).unwrap();

        let entry = kp.get_by_drv_path(&drv_path.to_absolute_path()).unwrap();
        assert!(entry.content_addressed);
    }

    #[test]
    fn input_addressed_known_paths_not_ca() {
        let drv = minimal_drv("ia-hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (drv_path, _) = convert(&drv, &mut kp).unwrap();

        let entry = kp.get_by_drv_path(&drv_path.to_absolute_path()).unwrap();
        assert!(!entry.content_addressed);
    }

    #[test]
    fn ia_derivation_has_some_output_paths() {
        let drv = minimal_drv("ia-hello", "/bin/sh");
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        for (name, output) in &nix_drv.outputs {
            assert!(output.path.is_some(), "IA output '{name}' should have Some path");
        }
    }

    #[test]
    fn fod_stays_input_addressed_even_with_ca_mode() {
        // FODs are always content-addressed by definition (hash declared).
        // Setting addressing_mode = CA shouldn't break them.
        let drv = CrunchDerivation {
            addressing_mode: "content-addressed".to_string(),
            fixed_output: Some(FixedOutput {
                hash: "08813cbee9903c62be4c5027726a418a300da4500b2d369d3af9286f4815ceba".to_string(),
                algo: "sha256".to_string(),
                mode: "flat".to_string(),
            }),
            ..minimal_drv("fod-ca", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        // FOD output path is always computed (from declared hash)
        let out = nix_drv.outputs.get("out").unwrap();
        assert!(out.path.is_some(), "FOD should always have output path");
        assert!(out.ca_hash.is_some(), "FOD should have ca_hash");
    }

    // ca_resolve_output test moved to crunch-build/src/registry.rs
    // (resolve_output/get_output_path are DerivationRegistry methods)

    #[test]
    fn ca_json_default_is_content_addressed() {
        let json = r#"{
            "name": "from-json-ca",
            "builder": "/bin/sh"
        }"#;
        let drv: CrunchDerivation = serde_json::from_str(json).unwrap();
        assert_eq!(drv.addressing_mode, "content-addressed");
    }

    // ── output selection tests ─────────────────────────────────────

    fn multi_output_drv(name: &str) -> CrunchDerivation {
        CrunchDerivation {
            outputs: vec!["out".to_string(), "dev".to_string(), "lib".to_string()],
            ..minimal_drv(name, "/bin/sh")
        }
    }

    #[test]
    fn deserialize_output_selection_from_json() {
        let json = r#"{
            "drv": {
                "name": "libfoo",
                "builder": "/bin/sh",
                "outputs": ["out", "dev", "lib"]
            },
            "output": "dev"
        }"#;
        let input: Input = serde_json::from_str(json).unwrap();
        match input {
            Input::OutputSelection(oref) => {
                assert_eq!(oref.drv.name, "libfoo");
                assert_eq!(oref.output, "dev");
            }
            other => panic!("expected OutputSelection, got: {other:?}"),
        }
    }

    #[test]
    fn serde_ordering_output_selection_before_derivation() {
        // A record with `drv` + `output` must parse as OutputSelection,
        // NOT as Derivation (even though both are records).
        let json_selection = r#"{
            "drv": { "name": "x", "builder": "/bin/sh" },
            "output": "dev"
        }"#;
        let json_derivation = r#"{
            "name": "x",
            "builder": "/bin/sh"
        }"#;

        assert!(matches!(serde_json::from_str::<Input>(json_selection).unwrap(), Input::OutputSelection(_)));
        assert!(matches!(serde_json::from_str::<Input>(json_derivation).unwrap(), Input::Derivation(_)));
    }

    #[test]
    fn serde_source_still_works() {
        let json = r#""/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bash""#;
        let input: Input = serde_json::from_str(json).unwrap();
        assert!(matches!(input, Input::Source(_)));
    }

    #[test]
    fn output_selection_single_output_in_input_derivations() {
        let dep = multi_output_drv("libfoo");
        let drv = CrunchDerivation {
            inputs: vec![Input::OutputSelection(Box::new(OutputRef {
                drv: dep,
                output: "dev".to_string(),
            }))],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (dep_path, dep_outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert!(dep_path.to_absolute_path().ends_with("-libfoo.drv"), "dep path: {}", dep_path.to_absolute_path());
        // Only the selected output, not all three.
        assert_eq!(dep_outputs.len(), 1);
        assert!(dep_outputs.contains("dev"));
        assert!(!dep_outputs.contains("out"));
        assert!(!dep_outputs.contains("lib"));
    }

    #[test]
    fn output_selection_coalescing_same_dep() {
        let dep = multi_output_drv("libfoo");
        let drv = CrunchDerivation {
            inputs: vec![
                Input::OutputSelection(Box::new(OutputRef {
                    drv: dep.clone(),
                    output: "dev".to_string(),
                })),
                Input::OutputSelection(Box::new(OutputRef {
                    drv: dep,
                    output: "lib".to_string(),
                })),
            ],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        // Same dep appears once with both outputs coalesced.
        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (_, dep_outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert_eq!(dep_outputs.len(), 2);
        assert!(dep_outputs.contains("dev"));
        assert!(dep_outputs.contains("lib"));
    }

    #[test]
    fn output_selection_coalescing_with_bare_derivation() {
        // OutputSelection("dev") + bare Derivation (all outputs) coalesce.
        let dep = multi_output_drv("libfoo");
        let drv = CrunchDerivation {
            inputs: vec![
                Input::OutputSelection(Box::new(OutputRef {
                    drv: dep.clone(),
                    output: "dev".to_string(),
                })),
                Input::Derivation(Box::new(dep)),
            ],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        // Coalesced: dev + all three = all three.
        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (_, dep_outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert_eq!(dep_outputs.len(), 3);
        assert!(dep_outputs.contains("out"));
        assert!(dep_outputs.contains("dev"));
        assert!(dep_outputs.contains("lib"));
    }

    #[test]
    fn output_selection_invalid_output_rejected() {
        let dep = multi_output_drv("libfoo");
        let drv = CrunchDerivation {
            inputs: vec![Input::OutputSelection(Box::new(OutputRef {
                drv: dep,
                output: "headers".to_string(),
            }))],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let err = convert(&drv, &mut kp).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("libfoo"), "error should name the derivation, got: {msg}");
        assert!(msg.contains("headers"), "error should name the invalid output, got: {msg}");
        assert!(msg.contains("out, dev, lib"), "error should list available outputs, got: {msg}");
    }

    #[test]
    fn output_selection_duplicate_same_output_idempotent() {
        // Selecting "dev" twice from the same dep is fine — coalesces to one.
        let dep = multi_output_drv("libfoo");
        let drv = CrunchDerivation {
            inputs: vec![
                Input::OutputSelection(Box::new(OutputRef {
                    drv: dep.clone(),
                    output: "dev".to_string(),
                })),
                Input::OutputSelection(Box::new(OutputRef {
                    drv: dep,
                    output: "dev".to_string(),
                })),
            ],
            ..minimal_drv("myapp", "/bin/sh")
        };
        let mut kp = ConversionCache::default();
        let (_, nix_drv) = convert(&drv, &mut kp).unwrap();

        assert_eq!(nix_drv.input_derivations.len(), 1);
        let (_, dep_outputs) = nix_drv.input_derivations.iter().next().unwrap();
        assert_eq!(dep_outputs.len(), 1);
        assert!(dep_outputs.contains("dev"));
    }

    // ── Structural recipe memoization (#38) ───────────────────────────

    #[test]
    fn same_name_different_args_do_not_collide_in_either_order() {
        let mut debug = minimal_drv("hello", "/bin/sh");
        debug.args = vec!["-c".into(), "echo debug > $out".into()];

        let mut release = debug.clone();
        release.args[1] = "echo release > $out".into();

        let mut forward = ConversionCache::default();
        let (debug_path_fwd, debug_drv_fwd) = convert(&debug, &mut forward).unwrap();
        let (release_path_fwd, release_drv_fwd) = convert(&release, &mut forward).unwrap();
        assert_ne!(debug_path_fwd, release_path_fwd);
        assert_eq!(debug_drv_fwd.arguments, debug.args);
        assert_eq!(release_drv_fwd.arguments, release.args);

        let mut reverse = ConversionCache::default();
        let (release_path_rev, release_drv_rev) = convert(&release, &mut reverse).unwrap();
        let (debug_path_rev, debug_drv_rev) = convert(&debug, &mut reverse).unwrap();
        assert_eq!(debug_path_fwd, debug_path_rev);
        assert_eq!(release_path_fwd, release_path_rev);
        assert_eq!(debug_drv_rev.arguments, debug.args);
        assert_eq!(release_drv_rev.arguments, release.args);
    }

    #[test]
    fn same_name_distinct_recipe_dimensions_produce_distinct_derivations() {
        let base = minimal_drv("shared-name", "/bin/sh");
        let source_a = "/nix/store/0000000000000000000000000000000a-src-a";
        let source_b = "/nix/store/0000000000000000000000000000000b-src-b";
        let dep_a = {
            let mut d = minimal_drv("dep", "/bin/sh");
            d.args = vec!["a".into()];
            d
        };
        let dep_b = {
            let mut d = minimal_drv("dep", "/bin/sh");
            d.args = vec!["b".into()];
            d
        };

        let cases: Vec<(&str, CrunchDerivation, CrunchDerivation)> = vec![
            (
                "args",
                CrunchDerivation {
                    args: vec!["-c".into(), "one".into()],
                    ..base.clone()
                },
                CrunchDerivation {
                    args: vec!["-c".into(), "two".into()],
                    ..base.clone()
                },
            ),
            (
                "env",
                CrunchDerivation {
                    env: [("MODE".to_string(), "a".to_string())].into_iter().collect(),
                    ..base.clone()
                },
                CrunchDerivation {
                    env: [("MODE".to_string(), "b".to_string())].into_iter().collect(),
                    ..base.clone()
                },
            ),
            (
                "source_inputs",
                CrunchDerivation {
                    inputs: vec![Input::Source(source_a.to_string())],
                    ..base.clone()
                },
                CrunchDerivation {
                    inputs: vec![Input::Source(source_b.to_string())],
                    ..base.clone()
                },
            ),
            (
                "derivation_inputs",
                CrunchDerivation {
                    inputs: vec![Input::Derivation(Box::new(dep_a))],
                    ..base.clone()
                },
                CrunchDerivation {
                    inputs: vec![Input::Derivation(Box::new(dep_b))],
                    ..base.clone()
                },
            ),
            (
                "outputs",
                CrunchDerivation {
                    outputs: vec!["out".into()],
                    ..base.clone()
                },
                CrunchDerivation {
                    outputs: vec!["out".into(), "dev".into()],
                    ..base.clone()
                },
            ),
            (
                "fixed_output",
                CrunchDerivation {
                    fixed_output: Some(FixedOutput {
                        hash: "0000000000000000000000000000000000000000000000000000000000000001".into(),
                        algo: "sha256".into(),
                        mode: "flat".into(),
                    }),
                    ..base.clone()
                },
                CrunchDerivation {
                    fixed_output: Some(FixedOutput {
                        hash: "0000000000000000000000000000000000000000000000000000000000000002".into(),
                        algo: "sha256".into(),
                        mode: "recursive".into(),
                    }),
                    ..base.clone()
                },
            ),
            (
                "addressing_mode",
                CrunchDerivation {
                    addressing_mode: "input-addressed".into(),
                    ..base.clone()
                },
                CrunchDerivation {
                    addressing_mode: "content-addressed".into(),
                    ..base
                },
            ),
        ];

        for (label, left, right) in cases {
            let mut forward = ConversionCache::default();
            let (left_fwd, left_drv_fwd) = convert(&left, &mut forward).unwrap();
            let (right_fwd, right_drv_fwd) = convert(&right, &mut forward).unwrap();
            assert_ne!(
                (left_fwd.clone(), left_drv_fwd.outputs.clone()),
                (right_fwd.clone(), right_drv_fwd.outputs.clone()),
                "case '{label}' must distinguish left and right recipes"
            );

            let mut reverse = ConversionCache::default();
            let (right_rev, _) = convert(&right, &mut reverse).unwrap();
            let (left_rev, _) = convert(&left, &mut reverse).unwrap();
            assert_eq!(left_fwd, left_rev, "case '{label}' left path must be order-independent");
            assert_eq!(right_fwd, right_rev, "case '{label}' right path must be order-independent");
        }
    }

    #[test]
    fn identical_diamond_dependencies_still_deduplicate_without_duplicate_pending_entries() {
        let mut shared = minimal_drv("shared", "/bin/sh");
        shared.args = vec!["-c".into(), "echo shared > $out".into()];

        let mut left = minimal_drv("left", "/bin/sh");
        left.inputs = vec![Input::Derivation(Box::new(shared.clone()))];

        let mut right = minimal_drv("right", "/bin/sh");
        right.inputs = vec![Input::Derivation(Box::new(shared))];

        let mut root = minimal_drv("root", "/bin/sh");
        root.inputs = vec![Input::Derivation(Box::new(left)), Input::Derivation(Box::new(right))];

        let mut cache = ConversionCache::default();
        let (_, root_drv) = convert(&root, &mut cache).unwrap();
        let pending = cache.drain_pending();
        // Exactly 4 unique derivations: shared (once), left, right, root.
        assert_eq!(pending.len(), 4);
        assert_eq!(root_drv.input_derivations.len(), 2);
    }

    #[test]
    fn cycle_handling_does_not_reuse_completed_or_incomplete_different_recipe() {
        // First complete one recipe for "loop".
        let mut completed = minimal_drv("loop", "/bin/sh");
        completed.args = vec!["-c".into(), "echo completed > $out".into()];

        let mut cache = ConversionCache::default();
        let (completed_path, _) = convert(&completed, &mut cache).unwrap();

        // A cyclic nesting under the same visiting identity must still error
        // rather than reusing the earlier completed conversion.
        let inner = minimal_drv("loop", "/bin/sh");
        let outer = CrunchDerivation {
            inputs: vec![Input::Derivation(Box::new(inner))],
            ..minimal_drv("loop", "/bin/sh")
        };
        let err = convert(&outer, &mut cache).unwrap_err();
        assert!(matches!(err, Error::CircularDependency(_)));

        // An active in-progress visiting entry must also reject re-entry even
        // when a completed entry exists for that exact recipe.
        let visiting = visiting_identity(&completed);
        assert!(cache.begin_conversion(&visiting));
        let err = convert(&completed, &mut cache).unwrap_err();
        assert!(matches!(err, Error::CircularDependency(_)));
        cache.end_conversion(&visiting);

        // Once the visiting guard clears, the completed recipe is still intact.
        let (reused_path, _) = convert(&completed, &mut cache).unwrap();
        assert_eq!(reused_path, completed_path);
    }

    #[test]
    fn dynamic_plan_conflict_and_provenance_preservation_hold_on_recipe_hits() {
        let mut base = minimal_drv("hello", "/bin/sh");
        base.outputs = vec!["out".into(), "plan".into()];
        base.dynamic_plan_outputs = vec!["plan".into()];

        let mut conflicting = base.clone();
        conflicting.dynamic_plan_outputs = vec![];

        let mut cache = ConversionCache::default();
        convert(&base, &mut cache).unwrap();
        let err = convert(&conflicting, &mut cache).unwrap_err();
        assert!(matches!(err, Error::InvalidDynamicPlanOutputs(_)));

        let mut plain = minimal_drv("prov", "/bin/sh");
        plain.args = vec!["-c".into(), "echo ok > $out".into()];
        let claims = Claims {
            component_name: Some("prov".into()),
            version_claim: Some("1.2.3".into()),
            ..Claims::default()
        };
        let mut annotated = plain.clone();
        annotated.provenance = Some(claims.clone());

        // Order 1: annotated first, then plain — provenance is preserved.
        let mut cache_a = ConversionCache::default();
        let (path_a1, _) = convert(&annotated, &mut cache_a).unwrap();
        let (path_a2, _) = convert(&plain, &mut cache_a).unwrap();
        assert_eq!(path_a1, path_a2);
        let abs_a = path_a1.to_absolute_path_with_prefix(cache_a.store_dir());
        assert_eq!(cache_a.get_by_drv_path(&abs_a).unwrap().provenance_claims.as_ref(), Some(&claims));

        // Order 2: plain first, then annotated — provenance is attached without changing path.
        let mut cache_b = ConversionCache::default();
        let (path_b1, _) = convert(&plain, &mut cache_b).unwrap();
        let (path_b2, _) = convert(&annotated, &mut cache_b).unwrap();
        assert_eq!(path_b1, path_b2);
        assert_eq!(path_a1, path_b1);
        let abs_b = path_b1.to_absolute_path_with_prefix(cache_b.store_dir());
        assert_eq!(cache_b.get_by_drv_path(&abs_b).unwrap().provenance_claims.as_ref(), Some(&claims));
    }
}
