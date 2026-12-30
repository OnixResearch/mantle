//! Pure `#![no_std]` Tier-1 pure-Nickel content-addressed recipe validation
//! (`mantlepkgs.recipe.v1`) and deterministic content-addressed early-cutoff
//! rebuild planning.
//!
//! Directly contrasts Nix's input-addressed mass rebuild cascades with Mantle's
//! content-addressed early-cutoff: when an upstream build input changes
//! metadata or internal patches without altering its output/ABI BLAKE3 digest,
//! downstream dependents compute the identical CA build key and incur ZERO
//! rebuild cascade.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::CoreFailure;
use crate::Diagnostic;
use crate::is_supported_system;
use crate::manifest::ExactFieldCheck;
use crate::manifest::FieldPath;
use crate::manifest::require_equal;
use crate::manifest::require_text;
use crate::minify::BLAKE3_HEX_LEN;
use crate::minify::parse_blake3_hex;

pub const TIER1_RECIPE_SCHEMA: &str = "mantlepkgs.recipe.v1";
pub const CA_EARLY_CUTOFF_PLAN_SCHEMA: &str = "mantlepkgs-ca-early-cutoff-plan-v1";

pub const MAX_RECIPE_PATCHES: usize = 256;
pub const MAX_RECIPE_DEPS: usize = 512;
pub const MAX_RECIPE_ARGS: usize = 512;
pub const MAX_RECIPE_ENV_VARS: usize = 256;
pub const MAX_RECIPE_OUTPUTS: usize = 32;
pub const MAX_RECIPE_GRAPH_NODES: usize = 4_096;

const MAX_TOKEN_BYTES: usize = 128;
const MAX_URL_BYTES: usize = 2_048;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_ENV_VALUE_BYTES: usize = 16_384;

const RECIPE_INPUT_DOMAIN: &[u8] = b"mantlepkgs.recipe.input.v1\0";
const RECIPE_CA_KEY_DOMAIN: &[u8] = b"mantlepkgs.recipe.ca-key.v1\0";
const EARLY_CUTOFF_PLAN_DOMAIN: &[u8] = b"mantlepkgs.early-cutoff.plan.v1\0";

const FORBIDDEN_RECIPE_ENV_VARS: &[&str] = &[
    "PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "IFS",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
    "CREDENTIALS_DIRECTORY",
];
const FORBIDDEN_RECIPE_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_", "ASPEN_VAULT_IROH_"];
const RECIPE_SECRET_MARKERS: &[&str] = &[
    "sk-live-",
    "sk-proj-",
    "sk-ant-",
    "-----BEGIN ",
    "ghp_",
    "github_pat_",
    "AKIA",
];

/// One content-addressed source patch applied before building a recipe.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecipePatch {
    pub name: String,
    pub digest_blake3: String,
}

/// Content-addressed source specification for a Tier-1 pure-Nickel recipe.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeSourceSpec {
    pub url: String,
    pub digest_blake3: String,
    #[serde(default)]
    pub patches: Vec<RecipePatch>,
}

/// Dependency edge role for a Tier-1 recipe.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DependencyKind {
    Build,
    Runtime,
}

/// One declared dependency of a Tier-1 pure-Nickel CA recipe.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeDependency {
    pub name: String,
    pub kind: DependencyKind,
    pub resolved_output_blake3: String,
    #[serde(default)]
    pub abi_digest_blake3: Option<String>,
}

/// Pure-Nickel Tier-1 content-addressed package recipe (`mantlepkgs.recipe.v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1CaRecipe {
    pub schema: String,
    pub name: String,
    pub version: String,
    pub system: String,
    pub source: RecipeSourceSpec,
    pub builder: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub dependencies: Vec<RecipeDependency>,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub metadata_comment: Option<String>,
}

/// Observed output and optional ABI surface digest for one realized package.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaObservedArtifact {
    pub output_blake3: String,
    #[serde(default)]
    pub abi_digest_blake3: Option<String>,
}

impl CaObservedArtifact {
    /// Effective downstream interface digest: explicit ABI digest when present,
    /// otherwise the full content-addressed output BLAKE3 digest (fail-closed).
    #[must_use]
    pub fn effective_ca_digest(&self) -> &str {
        self.abi_digest_blake3.as_deref().unwrap_or(self.output_blake3.as_str())
    }
}

/// Per-package scheduling disposition under content-addressed early-cutoff.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum CaNodeDisposition {
    Unchanged,
    Rebuilt { reason: String },
    EarlyCutoffSkipped { cut_off_dependencies: Vec<String> },
}

/// Comparison of input-addressed (Nix) vs content-addressed (Mantle) rebuild
/// decisions for a single package in the DAG.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaNodeOutcome {
    pub name: String,
    pub input_addressed_rebuild: bool,
    pub content_addressed_rebuild: bool,
    pub disposition: CaNodeDisposition,
}

/// Input bundle for [`plan_ca_early_cutoff`].
#[derive(Clone, Debug)]
pub struct CaEarlyCutoffInput<'a> {
    pub before_recipes: &'a [Tier1CaRecipe],
    pub after_recipes: &'a [Tier1CaRecipe],
    pub before_artifacts: &'a BTreeMap<String, CaObservedArtifact>,
    pub after_artifacts: &'a BTreeMap<String, CaObservedArtifact>,
}

/// Deterministic comparison plan contrasting Nix input-addressed rebuild cascades
/// against Mantle content-addressed early-cutoff.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaEarlyCutoffPlan {
    pub schema: String,
    pub plan_digest_blake3: String,
    pub total_package_count: u32,
    pub ia_rebuild_count: u32,
    pub ca_rebuild_count: u32,
    pub early_cutoff_saved_count: u32,
    pub outcomes: Vec<CaNodeOutcome>,
}

/// Validate and canonicalize one pure-Nickel Tier-1 CA recipe (`mantlepkgs.recipe.v1`).
pub fn normalize_and_validate_recipe(recipe: &Tier1CaRecipe) -> Result<Tier1CaRecipe, CoreFailure> {
    let diagnostics = validate_recipe(recipe);
    if !diagnostics.is_empty() {
        return Err(CoreFailure::from_diagnostics(diagnostics));
    }
    let mut normalized = recipe.clone();
    normalized.dependencies.sort();
    normalized.outputs.sort();
    normalized.outputs.dedup();
    debug_assert!(!normalized.outputs.is_empty());
    Ok(normalized)
}

/// Compute the Nix-style input-addressed digest over the full normalized recipe
/// (including `metadata_comment`, patches, and declared dependency fields).
pub fn recipe_input_digest_blake3(recipe: &Tier1CaRecipe) -> Result<String, CoreFailure> {
    let normalized = normalize_and_validate_recipe(recipe)?;
    blake3_domain_json(RECIPE_INPUT_DOMAIN, &normalized, "recipe-input-digest-encode-failed")
}

/// Compute the Mantle content-addressed build key for `recipe` using ONLY its own
/// build semantics and the resolved CA/ABI BLAKE3 digests of its dependencies
/// (intentionally excluding non-semantic `metadata_comment` and upstream input hashes).
pub fn recipe_ca_build_key_blake3(
    recipe: &Tier1CaRecipe,
    resolved_dep_digests: &BTreeMap<String, String>,
) -> Result<String, CoreFailure> {
    let normalized = normalize_and_validate_recipe(recipe)?;
    let mut dep_bindings = BTreeMap::<(&str, DependencyKind), &str>::new();
    for dep in &normalized.dependencies {
        let resolved = resolved_dep_digests
            .get(dep.name.as_str())
            .map(String::as_str)
            .unwrap_or_else(|| dep.abi_digest_blake3.as_deref().unwrap_or(dep.resolved_output_blake3.as_str()));
        if parse_blake3_hex(resolved).is_none() {
            return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "invalid-dependency-ca-digest",
                &format!("dependencies.{}", dep.name),
                "resolved dependency CA digest must be 64 lowercase hex characters",
            )));
        }
        dep_bindings.insert((dep.name.as_str(), dep.kind), resolved);
    }

    #[derive(Serialize)]
    struct CaBuildKeyPayload<'a> {
        name: &'a str,
        version: &'a str,
        system: &'a str,
        source: &'a RecipeSourceSpec,
        builder: &'a str,
        args: &'a [String],
        env: &'a BTreeMap<String, String>,
        outputs: &'a [String],
        dep_digests: Vec<(&'a str, DependencyKind, &'a str)>,
    }

    let payload = CaBuildKeyPayload {
        name: normalized.name.as_str(),
        version: normalized.version.as_str(),
        system: normalized.system.as_str(),
        source: &normalized.source,
        builder: normalized.builder.as_str(),
        args: &normalized.args,
        env: &normalized.env,
        outputs: &normalized.outputs,
        dep_digests: dep_bindings.into_iter().map(|((name, kind), digest)| (name, kind, digest)).collect(),
    };
    blake3_domain_json(RECIPE_CA_KEY_DOMAIN, &payload, "recipe-ca-key-encode-failed")
}

/// Evaluate a package DAG transition from `before_recipes` to `after_recipes`,
/// computing both Nix input-addressed rebuilds and Mantle content-addressed
/// early-cutoff outcomes in deterministic topological order.
pub fn plan_ca_early_cutoff(input: &CaEarlyCutoffInput<'_>) -> Result<CaEarlyCutoffPlan, CoreFailure> {
    let before_map = index_and_validate_graph(input.before_recipes, "before_recipes")?;
    let after_map = index_and_validate_graph(input.after_recipes, "after_recipes")?;
    validate_observed_artifacts(input.before_artifacts, "before_artifacts")?;
    validate_observed_artifacts(input.after_artifacts, "after_artifacts")?;

    let topo_order = topological_sort_recipes(&after_map)?;
    let mut ia_rebuilt = BTreeSet::<String>::new();
    let mut ca_rebuilt = BTreeSet::<String>::new();
    let mut ca_digest_changed = BTreeSet::<String>::new();
    let mut outcomes = Vec::<CaNodeOutcome>::with_capacity(topo_order.len());

    for pkg_name in &topo_order {
        let Some(after_recipe) = after_map.get(pkg_name.as_str()) else {
            continue;
        };
        let before_recipe = before_map.get(pkg_name.as_str());
        let outcome = evaluate_single_node(after_recipe, before_recipe, input, &mut NodeEvalSets {
            ia_rebuilt: &mut ia_rebuilt,
            ca_rebuilt: &mut ca_rebuilt,
            ca_digest_changed: &mut ca_digest_changed,
        })?;
        outcomes.push(outcome);
    }

    let total_package_count = u32::try_from(outcomes.len()).unwrap_or(u32::MAX);
    let ia_rebuild_count = u32::try_from(ia_rebuilt.len()).unwrap_or(u32::MAX);
    let ca_rebuild_count = u32::try_from(ca_rebuilt.len()).unwrap_or(u32::MAX);
    let early_cutoff_saved_count = ia_rebuild_count.saturating_sub(ca_rebuild_count);

    let mut plan = CaEarlyCutoffPlan {
        schema: String::from(CA_EARLY_CUTOFF_PLAN_SCHEMA),
        plan_digest_blake3: String::new(),
        total_package_count,
        ia_rebuild_count,
        ca_rebuild_count,
        early_cutoff_saved_count,
        outcomes,
    };
    plan.plan_digest_blake3 = blake3_domain_json(EARLY_CUTOFF_PLAN_DOMAIN, &plan, "early-cutoff-plan-encode-failed")?;
    assert_eq!(plan.plan_digest_blake3.len(), BLAKE3_HEX_LEN);
    assert!(plan.ca_rebuild_count <= plan.ia_rebuild_count);
    Ok(plan)
}

struct NodeEvalSets<'a> {
    ia_rebuilt: &'a mut BTreeSet<String>,
    ca_rebuilt: &'a mut BTreeSet<String>,
    ca_digest_changed: &'a mut BTreeSet<String>,
}

fn evaluate_single_node(
    after_recipe: &Tier1CaRecipe,
    before_recipe: Option<&Tier1CaRecipe>,
    input: &CaEarlyCutoffInput<'_>,
    sets: &mut NodeEvalSets<'_>,
) -> Result<CaNodeOutcome, CoreFailure> {
    let (ia_own_changed, ca_own_changed) = detect_recipe_changes(before_recipe, after_recipe)?;
    let any_dep_ia_rebuilt = after_recipe.dependencies.iter().any(|dep| sets.ia_rebuilt.contains(dep.name.as_str()));
    let input_addressed_rebuild = ia_own_changed || any_dep_ia_rebuilt;
    if input_addressed_rebuild {
        sets.ia_rebuilt.insert(after_recipe.name.clone());
    }

    let changed_ca_deps: Vec<String> = after_recipe
        .dependencies
        .iter()
        .filter(|dep| sets.ca_digest_changed.contains(dep.name.as_str()))
        .map(|dep| dep.name.clone())
        .collect();
    let cutoff_deps: Vec<String> = after_recipe
        .dependencies
        .iter()
        .filter(|dep| {
            sets.ca_rebuilt.contains(dep.name.as_str()) && !sets.ca_digest_changed.contains(dep.name.as_str())
        })
        .map(|dep| dep.name.clone())
        .collect();

    let content_addressed_rebuild = ca_own_changed || !changed_ca_deps.is_empty();
    let disposition = if content_addressed_rebuild {
        record_rebuilt_node(after_recipe, ca_own_changed, &changed_ca_deps, input, sets)?
    } else if !cutoff_deps.is_empty() {
        CaNodeDisposition::EarlyCutoffSkipped {
            cut_off_dependencies: cutoff_deps,
        }
    } else {
        CaNodeDisposition::Unchanged
    };

    Ok(CaNodeOutcome {
        name: after_recipe.name.clone(),
        input_addressed_rebuild,
        content_addressed_rebuild,
        disposition,
    })
}

fn detect_recipe_changes(
    before_recipe: Option<&Tier1CaRecipe>,
    after_recipe: &Tier1CaRecipe,
) -> Result<(bool, bool), CoreFailure> {
    let Some(prev) = before_recipe else {
        return Ok((true, true));
    };
    let ia_changed = recipe_input_digest_blake3(prev)? != recipe_input_digest_blake3(after_recipe)?;
    let empty_overrides = BTreeMap::new();
    let ca_changed = recipe_ca_build_key_blake3(prev, &empty_overrides)?
        != recipe_ca_build_key_blake3(after_recipe, &empty_overrides)?;
    Ok((ia_changed, ca_changed))
}

fn record_rebuilt_node(
    after_recipe: &Tier1CaRecipe,
    ca_own_changed: bool,
    changed_ca_deps: &[String],
    input: &CaEarlyCutoffInput<'_>,
    sets: &mut NodeEvalSets<'_>,
) -> Result<CaNodeDisposition, CoreFailure> {
    sets.ca_rebuilt.insert(after_recipe.name.clone());
    let before_art = input.before_artifacts.get(after_recipe.name.as_str());
    let after_art = input.after_artifacts.get(after_recipe.name.as_str()).ok_or_else(|| {
        CoreFailure::from_diagnostic(Diagnostic::new(
            "missing-after-artifact-observation",
            &format!("after_artifacts.{}", after_recipe.name),
            "rebuilt package is missing observed output/ABI artifact digest",
        ))
    })?;
    let effective_changed = match before_art {
        None => true,
        Some(prev) => prev.effective_ca_digest() != after_art.effective_ca_digest(),
    };
    if effective_changed {
        sets.ca_digest_changed.insert(after_recipe.name.clone());
    }
    let reason = if ca_own_changed {
        String::from("own-recipe-ca-key-changed")
    } else {
        format!("dependency-abi-changed:{}", changed_ca_deps.join(","))
    };
    Ok(CaNodeDisposition::Rebuilt { reason })
}

fn index_and_validate_graph(
    recipes: &[Tier1CaRecipe],
    field_name: &str,
) -> Result<BTreeMap<String, Tier1CaRecipe>, CoreFailure> {
    if recipes.len() > MAX_RECIPE_GRAPH_NODES {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "recipe-graph-limit-exceeded",
            field_name,
            "recipe graph exceeds MAX_RECIPE_GRAPH_NODES",
        )));
    }
    let mut map = BTreeMap::new();
    for recipe in recipes {
        let normalized = normalize_and_validate_recipe(recipe)?;
        if map.insert(normalized.name.clone(), normalized).is_some() {
            return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "duplicate-recipe-name",
                field_name,
                "recipe graph contains duplicate package name",
            )));
        }
    }
    Ok(map)
}

fn validate_observed_artifacts(
    artifacts: &BTreeMap<String, CaObservedArtifact>,
    field_name: &str,
) -> Result<(), CoreFailure> {
    for (pkg, art) in artifacts {
        if parse_blake3_hex(&art.output_blake3).is_none() {
            return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "invalid-observed-output-digest",
                &format!("{field_name}.{pkg}.output_blake3"),
                "observed output_blake3 must be 64 lowercase hex characters",
            )));
        }
        if let Some(abi) = &art.abi_digest_blake3
            && parse_blake3_hex(abi).is_none()
        {
            return Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "invalid-observed-abi-digest",
                &format!("{field_name}.{pkg}.abi_digest_blake3"),
                "observed abi_digest_blake3 must be 64 lowercase hex characters",
            )));
        }
    }
    Ok(())
}

fn topological_sort_recipes(recipes: &BTreeMap<String, Tier1CaRecipe>) -> Result<Vec<String>, CoreFailure> {
    let mut in_degree: BTreeMap<&str, usize> = recipes.keys().map(|name| (name.as_str(), 0)).collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for (name, recipe) in recipes {
        let mut unique_deps = BTreeSet::<&str>::new();
        for dep in &recipe.dependencies {
            if recipes.contains_key(dep.name.as_str()) && unique_deps.insert(dep.name.as_str()) {
                if let Some(deg) = in_degree.get_mut(name.as_str()) {
                    *deg = deg.saturating_add(1);
                }
                dependents.entry(dep.name.as_str()).or_default().push(name.as_str());
            }
        }
    }

    let mut ready: VecDeque<&str> = in_degree.iter().filter_map(|(&name, &deg)| (deg == 0).then_some(name)).collect();
    let mut ordered = Vec::with_capacity(recipes.len());

    while let Some(node) = ready.pop_front() {
        ordered.push(String::from(node));
        if let Some(children) = dependents.get(node) {
            let mut newly_ready = Vec::new();
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        newly_ready.push(child);
                    }
                }
            }
            newly_ready.sort();
            for child in newly_ready {
                ready.push_back(child);
            }
        }
    }

    if ordered.len() != recipes.len() {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "recipe-dependency-cycle",
            "dependencies",
            "recipe dependency graph contains a cycle",
        )));
    }
    Ok(ordered)
}

fn validate_recipe(recipe: &Tier1CaRecipe) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    require_equal(
        ExactFieldCheck {
            value: &recipe.schema,
            expected: TIER1_RECIPE_SCHEMA,
            path: "schema",
            code: "unsupported-recipe-schema",
        },
        &mut diagnostics,
    );
    validate_safe_token(&recipe.name, "name", &mut diagnostics);
    validate_version(&recipe.version, &mut diagnostics);
    if !is_supported_system(&recipe.system) {
        diagnostics.push(Diagnostic::new(
            "unsupported-system",
            "system",
            "recipe system is not supported by Mantlepkgs",
        ));
    }
    validate_source_spec(&recipe.source, &mut diagnostics);
    validate_builder_path(&recipe.builder, &mut diagnostics);
    validate_args(&recipe.args, &mut diagnostics);
    validate_env(&recipe.env, &mut diagnostics);
    validate_dependencies(&recipe.name, &recipe.dependencies, &mut diagnostics);
    validate_outputs(&recipe.outputs, &mut diagnostics);
    if let Some(comment) = &recipe.metadata_comment {
        require_text(comment, FieldPath("metadata_comment"), &mut diagnostics);
    }
    diagnostics.sort();
    diagnostics.dedup();
    diagnostics
}

fn validate_safe_token(value: &str, path: &str, diagnostics: &mut Vec<Diagnostic>) {
    let first_ok = value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric);
    let rest_ok = value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if value.is_empty() || value.len() > MAX_TOKEN_BYTES || !first_ok || !rest_ok || value.contains("..") {
        diagnostics.push(Diagnostic::new(
            "invalid-recipe-token",
            path,
            "token must match ^[A-Za-z0-9][A-Za-z0-9._-]*$ without '..'",
        ));
    }
}

fn validate_version(version: &str, diagnostics: &mut Vec<Diagnostic>) {
    if version.is_empty()
        || version.len() > MAX_TOKEN_BYTES
        || version.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        diagnostics.push(Diagnostic::new(
            "invalid-recipe-version",
            "version",
            "recipe version must be non-empty without whitespace or control characters",
        ));
    }
}

fn validate_source_spec(source: &RecipeSourceSpec, diagnostics: &mut Vec<Diagnostic>) {
    let url_scheme_ok = source.url.starts_with("https://")
        || source.url.starts_with("git+https://")
        || source.url.starts_with("file://");
    let url_chars_ok = !source.url.is_empty()
        && source.url.len() <= MAX_URL_BYTES
        && !source.url.chars().any(|ch| ch.is_control() || ch.is_whitespace());
    if !url_scheme_ok || !url_chars_ok {
        diagnostics.push(Diagnostic::new(
            "invalid-source-url",
            "source.url",
            "source url must use https://, git+https://, or file:// with no whitespace or control chars",
        ));
    }
    if RECIPE_SECRET_MARKERS.iter().any(|marker| source.url.contains(marker)) {
        diagnostics.push(Diagnostic::new(
            "secret-marker-in-source-url",
            "source.url",
            "source url contains a forbidden secret marker",
        ));
    }
    if let Some(file_path) = source.url.strip_prefix("file://")
        && (file_path.contains('\\') || file_path.split('/').any(|seg| seg == ".."))
    {
        diagnostics.push(Diagnostic::new(
            "unsafe-file-source-url",
            "source.url",
            "file:// source url must not contain '..' traversal or backslashes",
        ));
    }
    if parse_blake3_hex(&source.digest_blake3).is_none() {
        diagnostics.push(Diagnostic::new(
            "invalid-blake3-digest",
            "source.digest_blake3",
            "source digest_blake3 must be 64 lowercase hexadecimal characters",
        ));
    }
    if source.patches.len() > MAX_RECIPE_PATCHES {
        diagnostics.push(Diagnostic::new(
            "patch-limit-exceeded",
            "source.patches",
            "source patch count exceeds MAX_RECIPE_PATCHES",
        ));
    }
    for (idx, patch) in source.patches.iter().enumerate() {
        validate_safe_token(&patch.name, &format!("source.patches[{idx}].name"), diagnostics);
        if parse_blake3_hex(&patch.digest_blake3).is_none() {
            diagnostics.push(Diagnostic::new(
                "invalid-blake3-digest",
                &format!("source.patches[{idx}].digest_blake3"),
                "patch digest_blake3 must be 64 lowercase hexadecimal characters",
            ));
        }
    }
}

fn validate_builder_path(builder: &str, diagnostics: &mut Vec<Diagnostic>) {
    let bad_chars = builder.is_empty()
        || !builder.starts_with('/')
        || builder.len() > MAX_PATH_BYTES
        || builder.contains('\\')
        || builder.chars().any(char::is_control);
    let bad_segments = builder
        .strip_prefix('/')
        .is_none_or(|rest| rest.is_empty() || rest.split('/').any(|s| s.is_empty() || s == "." || s == ".."));
    if bad_chars || bad_segments {
        diagnostics.push(Diagnostic::new(
            "unsafe-builder-path",
            "builder",
            "builder must be a clean normalized absolute path without traversal or control characters",
        ));
    }
}

fn validate_args(args: &[String], diagnostics: &mut Vec<Diagnostic>) {
    if args.len() > MAX_RECIPE_ARGS {
        diagnostics.push(Diagnostic::new("arg-limit-exceeded", "args", "recipe arg count exceeds MAX_RECIPE_ARGS"));
    }
    for (idx, arg) in args.iter().enumerate() {
        if arg.chars().any(char::is_control) {
            diagnostics.push(Diagnostic::new(
                "invalid-recipe-arg",
                &format!("args[{idx}]"),
                "recipe arg must not contain control characters",
            ));
        }
        if RECIPE_SECRET_MARKERS.iter().any(|marker| arg.contains(marker)) {
            diagnostics.push(Diagnostic::new(
                "secret-marker-in-arg",
                &format!("args[{idx}]"),
                "recipe arg contains a forbidden secret marker",
            ));
        }
    }
}

fn validate_env(env: &BTreeMap<String, String>, diagnostics: &mut Vec<Diagnostic>) {
    if env.len() > MAX_RECIPE_ENV_VARS {
        diagnostics.push(Diagnostic::new("env-limit-exceeded", "env", "recipe env count exceeds MAX_RECIPE_ENV_VARS"));
    }
    for (key, value) in env {
        let mut bytes = key.bytes();
        let valid_ident = bytes.next().is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_ident || key.len() > MAX_TOKEN_BYTES {
            diagnostics.push(Diagnostic::new(
                "invalid-env-name",
                &format!("env.{key}"),
                "recipe env var name must match ^[A-Za-z_][A-Za-z0-9_]*$",
            ));
        }
        if FORBIDDEN_RECIPE_ENV_VARS.contains(&key.as_str())
            || FORBIDDEN_RECIPE_ENV_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        {
            diagnostics.push(Diagnostic::new(
                "forbidden-env-var",
                &format!("env.{key}"),
                "recipe env var is forbidden by security policy",
            ));
        }
        if value.len() > MAX_ENV_VALUE_BYTES || value.chars().any(char::is_control) {
            diagnostics.push(Diagnostic::new(
                "invalid-env-value",
                &format!("env.{key}"),
                "recipe env value exceeds limit or contains control characters",
            ));
        }
        if RECIPE_SECRET_MARKERS.iter().any(|marker| value.contains(marker)) {
            diagnostics.push(Diagnostic::new(
                "secret-marker-in-env",
                &format!("env.{key}"),
                "recipe env value contains a forbidden secret marker",
            ));
        }
    }
}

fn validate_dependencies(recipe_name: &str, deps: &[RecipeDependency], diagnostics: &mut Vec<Diagnostic>) {
    if deps.len() > MAX_RECIPE_DEPS {
        diagnostics.push(Diagnostic::new(
            "dependency-limit-exceeded",
            "dependencies",
            "recipe dependency count exceeds MAX_RECIPE_DEPS",
        ));
    }
    let mut seen = BTreeSet::<(&str, DependencyKind)>::new();
    for (idx, dep) in deps.iter().enumerate() {
        let base = format!("dependencies[{idx}]");
        validate_safe_token(&dep.name, &format!("{base}.name"), diagnostics);
        if dep.name == recipe_name {
            diagnostics.push(Diagnostic::new("self-dependency", &base, "recipe must not depend on itself"));
        }
        if !seen.insert((dep.name.as_str(), dep.kind)) {
            diagnostics.push(Diagnostic::new(
                "duplicate-dependency",
                &base,
                "recipe repeats a dependency with the same kind",
            ));
        }
        if parse_blake3_hex(&dep.resolved_output_blake3).is_none() {
            diagnostics.push(Diagnostic::new(
                "invalid-blake3-digest",
                &format!("{base}.resolved_output_blake3"),
                "dependency resolved_output_blake3 must be 64 lowercase hexadecimal characters",
            ));
        }
        if let Some(abi) = &dep.abi_digest_blake3
            && parse_blake3_hex(abi).is_none()
        {
            diagnostics.push(Diagnostic::new(
                "invalid-blake3-digest",
                &format!("{base}.abi_digest_blake3"),
                "dependency abi_digest_blake3 must be 64 lowercase hexadecimal characters",
            ));
        }
    }
}

fn validate_outputs(outputs: &[String], diagnostics: &mut Vec<Diagnostic>) {
    if outputs.is_empty() {
        diagnostics.push(Diagnostic::new("missing-output", "outputs", "recipe must declare at least one output"));
    }
    if outputs.len() > MAX_RECIPE_OUTPUTS {
        diagnostics.push(Diagnostic::new(
            "output-limit-exceeded",
            "outputs",
            "recipe outputs count exceeds MAX_RECIPE_OUTPUTS",
        ));
    }
    let mut seen = BTreeSet::<&str>::new();
    for (idx, output) in outputs.iter().enumerate() {
        let path = format!("outputs[{idx}]");
        validate_safe_token(output, &path, diagnostics);
        if !seen.insert(output.as_str()) {
            diagnostics.push(Diagnostic::new("duplicate-output", &path, "recipe repeats an output name"));
        }
    }
}

fn blake3_domain_json<T: Serialize>(domain: &[u8], value: &T, err_code: &str) -> Result<String, CoreFailure> {
    let canonical = serde_json::to_vec(value).map_err(|_| {
        CoreFailure::from_diagnostic(Diagnostic::new(err_code, "encode", "canonical JSON serialization failed"))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&canonical);
    let digest = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(digest.len(), BLAKE3_HEX_LEN);
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::SUPPORTED_SYSTEM_X86_64_LINUX;

    fn hex(ch: char) -> String {
        core::iter::repeat_n(ch, BLAKE3_HEX_LEN).collect()
    }

    fn make_recipe(name: &str, deps: Vec<(&str, char)>, comment: Option<&str>) -> Tier1CaRecipe {
        Tier1CaRecipe {
            schema: String::from(TIER1_RECIPE_SCHEMA),
            name: String::from(name),
            version: String::from("1.0.0"),
            system: String::from(SUPPORTED_SYSTEM_X86_64_LINUX),
            source: RecipeSourceSpec {
                url: format!("https://sources.onix.computer/{name}-1.0.0.tar.zst"),
                digest_blake3: hex('1'),
                patches: Vec::new(),
            },
            builder: String::from("/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-builder/bin/build"),
            args: vec![String::from("--release")],
            env: BTreeMap::from([(String::from("CARGO_INCREMENTAL"), String::from("0"))]),
            dependencies: deps
                .into_iter()
                .map(|(dep_name, digest_ch)| RecipeDependency {
                    name: String::from(dep_name),
                    kind: DependencyKind::Runtime,
                    resolved_output_blake3: hex(digest_ch),
                    abi_digest_blake3: Some(hex(digest_ch)),
                })
                .collect(),
            outputs: vec![String::from("out")],
            metadata_comment: comment.map(String::from),
        }
    }

    fn build_twelve_package_dag(glibc_comment: Option<&str>, glibc_patch: Option<RecipePatch>) -> Vec<Tier1CaRecipe> {
        let mut glibc = make_recipe("glibc", Vec::new(), glibc_comment);
        if let Some(patch) = glibc_patch {
            glibc.source.patches.push(patch);
        }
        let openssl = make_recipe("openssl", vec![("glibc", 'a')], None);
        let leaves = [
            "curl", "git", "ripgrep", "fd", "nushell", "mantle", "jq", "zstd", "openssh", "pkgconf",
        ];
        let mut dag = vec![glibc, openssl];
        for leaf in leaves {
            dag.push(make_recipe(leaf, vec![("openssl", 'b')], None));
        }
        dag
    }

    fn build_artifacts(glibc_abi: char, openssl_abi: char) -> BTreeMap<String, CaObservedArtifact> {
        let mut map = BTreeMap::from([
            (String::from("glibc"), CaObservedArtifact {
                output_blake3: hex('a'),
                abi_digest_blake3: Some(hex(glibc_abi)),
            }),
            (String::from("openssl"), CaObservedArtifact {
                output_blake3: hex('b'),
                abi_digest_blake3: Some(hex(openssl_abi)),
            }),
        ]);
        for leaf in [
            "curl", "git", "ripgrep", "fd", "nushell", "mantle", "jq", "zstd", "openssh", "pkgconf",
        ] {
            map.insert(String::from(leaf), CaObservedArtifact {
                output_blake3: hex('c'),
                abi_digest_blake3: Some(hex('c')),
            });
        }
        map
    }

    #[test]
    fn valid_tier1_recipe_normalizes_and_hashes_deterministically() {
        let mut first = make_recipe("ripgrep", vec![("openssl", 'b'), ("glibc", 'a')], None);
        first.outputs = vec![String::from("out"), String::from("man")];

        let mut second = make_recipe("ripgrep", vec![("glibc", 'a'), ("openssl", 'b')], None);
        second.outputs = vec![String::from("man"), String::from("out")];

        let n1 = normalize_and_validate_recipe(&first).expect("first normalizes");
        let n2 = normalize_and_validate_recipe(&second).expect("second normalizes");
        assert_eq!(n1, n2);
        assert_eq!(
            recipe_input_digest_blake3(&first).expect("first input digest"),
            recipe_input_digest_blake3(&second).expect("second input digest")
        );

        // Non-semantic metadata comment changes input-addressed digest, NOT CA build key!
        let mut commented = second.clone();
        commented.metadata_comment = Some(String::from("updated maintainer metadata"));
        assert_ne!(
            recipe_input_digest_blake3(&second).expect("base input"),
            recipe_input_digest_blake3(&commented).expect("commented input")
        );
        assert_eq!(
            recipe_ca_build_key_blake3(&second, &BTreeMap::new()).expect("base ca key"),
            recipe_ca_build_key_blake3(&commented, &BTreeMap::new()).expect("commented ca key")
        );
    }

    #[test]
    fn invalid_tier1_recipe_fails_closed_on_schema_system_paths_env_and_secrets() {
        let mut bad = make_recipe("demo", vec![("demo", 'a')], None);
        bad.schema = String::from("wrong.schema");
        bad.system = String::from("riscv64-linux");
        bad.source.url = String::from("http://insecure.example/src.tar.gz");
        bad.source.digest_blake3 = String::from("not-hex");
        bad.builder = String::from("/mantle/store/../bin/sh");
        bad.env.insert(String::from("LD_PRELOAD"), String::from("/tmp/evil.so"));
        bad.env.insert(String::from("API_KEY"), String::from("sk-live-supersecret"));
        bad.outputs = vec![String::from("out"), String::from("out")];

        let err = normalize_and_validate_recipe(&bad).expect_err("invalid recipe must fail closed");
        let codes: BTreeSet<&str> = err.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains("unsupported-recipe-schema"));
        assert!(codes.contains("unsupported-system"));
        assert!(codes.contains("invalid-source-url"));
        assert!(codes.contains("invalid-blake3-digest"));
        assert!(codes.contains("unsafe-builder-path"));
        assert!(codes.contains("forbidden-env-var"));
        assert!(codes.contains("secret-marker-in-env"));
        assert!(codes.contains("self-dependency"));
        assert!(codes.contains("duplicate-output"));
    }

    #[test]
    fn early_cutoff_eliminates_downstream_rebuild_cascade_when_abi_is_unchanged() {
        let before = build_twelve_package_dag(Some("glibc release 1"), None);
        let after = build_twelve_package_dag(
            Some("glibc release 2 — internal comment & non-ABI security hardening patch"),
            Some(RecipePatch {
                name: String::from("internal-comment-fix.patch"),
                digest_blake3: hex('9'),
            }),
        );
        let before_artifacts = build_artifacts('a', 'b');
        // After rebuilding glibc with its internal patch, glibc's ABI digest remains `hex('a')`.
        let mut after_artifacts = build_artifacts('a', 'b');
        after_artifacts.get_mut("glibc").expect("glibc artifact").output_blake3 = hex('f');

        let plan = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after,
            before_artifacts: &before_artifacts,
            after_artifacts: &after_artifacts,
        })
        .expect("early-cutoff plan must succeed");

        assert_eq!(plan.schema, CA_EARLY_CUTOFF_PLAN_SCHEMA);
        assert_eq!(plan.total_package_count, 12);
        // Nix input-addressed model rebuilds ALL 12 packages (glibc + openssl + 10 leaves).
        assert_eq!(plan.ia_rebuild_count, 12);
        // Mantle content-addressed early-cutoff rebuilds ONLY glibc (1/12)!
        assert_eq!(plan.ca_rebuild_count, 1);
        assert_eq!(plan.early_cutoff_saved_count, 11);

        let by_name: BTreeMap<&str, &CaNodeOutcome> = plan.outcomes.iter().map(|o| (o.name.as_str(), o)).collect();
        assert!(by_name["glibc"].content_addressed_rebuild);
        assert!(!by_name["openssl"].content_addressed_rebuild);
        assert_eq!(by_name["openssl"].disposition, CaNodeDisposition::EarlyCutoffSkipped {
            cut_off_dependencies: vec![String::from("glibc")],
        });
        for leaf in [
            "curl", "git", "ripgrep", "fd", "nushell", "mantle", "jq", "zstd", "openssh", "pkgconf",
        ] {
            assert!(by_name[leaf].input_addressed_rebuild, "Nix IA would rebuild leaf {leaf}");
            assert!(!by_name[leaf].content_addressed_rebuild, "Mantle CA early-cutoff must NOT rebuild leaf {leaf}");
            assert_eq!(by_name[leaf].disposition, CaNodeDisposition::Unchanged);
        }
    }

    #[test]
    fn abi_change_propagates_fail_closed_and_cuts_off_at_second_hop_boundary() {
        let before = build_twelve_package_dag(Some("v1"), None);
        let after = build_twelve_package_dag(
            Some("v2-abi-bump"),
            Some(RecipePatch {
                name: String::from("abi-bump.patch"),
                digest_blake3: hex('8'),
            }),
        );
        let before_artifacts = build_artifacts('a', 'b');

        // Case 1: glibc ABI breaks (`'a'` -> `'d'`), openssl absorbs it so openssl ABI stays `'b'`.
        // Result: glibc + openssl rebuild (2/12), all 10 leaf packages cut off (10/12 saved)!
        let after_second_hop_cutoff = build_artifacts('d', 'b');
        let plan_hop2 = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after,
            before_artifacts: &before_artifacts,
            after_artifacts: &after_second_hop_cutoff,
        })
        .expect("hop2 plan ok");
        assert_eq!(plan_hop2.ia_rebuild_count, 12);
        assert_eq!(plan_hop2.ca_rebuild_count, 2);
        assert_eq!(plan_hop2.early_cutoff_saved_count, 10);

        // Case 2: BOTH glibc ABI (`'d'`) AND openssl ABI (`'e'`) change -> ALL 12 rebuild fail-closed!
        let after_full_abi_break = build_artifacts('d', 'e');
        let plan_full = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after,
            before_artifacts: &before_artifacts,
            after_artifacts: &after_full_abi_break,
        })
        .expect("full abi break plan ok");
        assert_eq!(plan_full.ia_rebuild_count, 12);
        assert_eq!(plan_full.ca_rebuild_count, 12);
        assert_eq!(plan_full.early_cutoff_saved_count, 0);
    }

    #[test]
    fn metadata_comment_and_abi_preserving_dep_output_churn_trigger_zero_ca_rebuilds() {
        // 1. Changing ONLY metadata_comment triggers IA rebuild, NOT CA rebuild.
        let before = build_twelve_package_dag(Some("maintainer note v1"), None);
        let after_comment_only = build_twelve_package_dag(Some("maintainer note v2"), None);
        let artifacts = build_artifacts('a', 'b');
        let comment_plan = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after_comment_only,
            before_artifacts: &artifacts,
            after_artifacts: &artifacts,
        })
        .expect("comment-only plan ok");
        assert_eq!(comment_plan.ia_rebuild_count, 12);
        assert_eq!(comment_plan.ca_rebuild_count, 0);
        assert_eq!(comment_plan.early_cutoff_saved_count, 12);

        // 2. Changing a dep's resolved_output_blake3 while abi_digest_blake3 stays identical triggers IA
        //    rebuild, NOT CA rebuild.
        let mut after_dep_output_churn = before.clone();
        after_dep_output_churn[1].dependencies[0].resolved_output_blake3 = hex('f');
        assert_eq!(after_dep_output_churn[1].dependencies[0].abi_digest_blake3, Some(hex('a')));
        let churn_plan = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after_dep_output_churn,
            before_artifacts: &artifacts,
            after_artifacts: &artifacts,
        })
        .expect("dep output churn plan ok");
        // openssl + 10 leaves = 11 IA rebuilds, 0 CA rebuilds!
        assert_eq!(churn_plan.ia_rebuild_count, 11);
        assert_eq!(churn_plan.ca_rebuild_count, 0);
        assert_eq!(churn_plan.early_cutoff_saved_count, 11);
    }

    #[test]
    fn args_control_chars_and_secrets_and_file_url_traversal_fail_closed() {
        let mut bad_args = make_recipe("args-check", Vec::new(), None);
        bad_args.args = vec![
            String::from("--flag\n--injected"),
            String::from("--token=ghp_0123456789"),
        ];
        let err_args = normalize_and_validate_recipe(&bad_args).expect_err("bad args must fail");
        let arg_codes: BTreeSet<&str> = err_args.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(arg_codes.contains("invalid-recipe-arg"));
        assert!(arg_codes.contains("secret-marker-in-arg"));

        let mut bad_url_secret = make_recipe("url-secret", Vec::new(), None);
        bad_url_secret.source.url = String::from("https://ghp_secret123@example.com/src.tar.zst");
        let err_url_secret = normalize_and_validate_recipe(&bad_url_secret).expect_err("secret in url must fail");
        assert!(err_url_secret.diagnostics.iter().any(|d| d.code == "secret-marker-in-source-url"));

        let mut bad_file_url = make_recipe("file-traversal", Vec::new(), None);
        bad_file_url.source.url = String::from("file:///mantle/sources/../../etc/passwd");
        let err_file_url = normalize_and_validate_recipe(&bad_file_url).expect_err("file:// traversal must fail");
        assert!(err_file_url.diagnostics.iter().any(|d| d.code == "unsafe-file-source-url"));
    }

    #[test]
    fn cycle_and_missing_after_artifact_fail_closed() {
        let cyclic = vec![
            make_recipe("alpha", vec![("beta", 'a')], None),
            make_recipe("beta", vec![("alpha", 'b')], None),
        ];
        let err = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &cyclic,
            after_recipes: &cyclic,
            before_artifacts: &BTreeMap::new(),
            after_artifacts: &BTreeMap::new(),
        })
        .expect_err("cyclic recipe graph must fail closed");
        assert_eq!(err.diagnostics[0].code, "recipe-dependency-cycle");

        let before = vec![make_recipe("glibc", Vec::new(), Some("v1"))];
        let mut after = vec![make_recipe("glibc", Vec::new(), Some("v2"))];
        after[0].version = String::from("1.0.1");
        let missing = plan_ca_early_cutoff(&CaEarlyCutoffInput {
            before_recipes: &before,
            after_recipes: &after,
            before_artifacts: &BTreeMap::new(),
            after_artifacts: &BTreeMap::new(),
        })
        .expect_err("rebuilt package without observed artifact must fail closed");
        assert_eq!(missing.diagnostics[0].code, "missing-after-artifact-observation");
    }
}
