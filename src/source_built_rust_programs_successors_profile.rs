//! Translation of the selected run_rustc release profile and bootstrap's
//! original compiler-profile/default inheritance on the admitted musl host.
use super::RecipeWord;
use super::error;
use super::lit;
use super::resolve;
use crate::errors::RunError;
use crate::source_built_recipe::WordPart;
pub(super) struct Profile {
    pub arguments: Vec<RecipeWord>,
    pub incremental: bool,
    pub debug: bool,
}
fn data(text: &str) -> RecipeWord {
    RecipeWord {
        parts: vec![WordPart::LiteralData { text: text.into() }],
    }
}
#[derive(Clone, Copy)]
enum GroupKind {
    Standard,
    Compiler,
    Tools,
}

impl GroupKind {
    fn from_group(group: &str) -> Self {
        if group.starts_with("std-") {
            Self::Standard
        } else if group == "compiler" {
            Self::Compiler
        } else {
            Self::Tools
        }
    }
}

fn load_rust_profile(sources: &resolve::Sources) -> Result<toml::Value, RunError> {
    let mut selected = sources
        .policy
        .iter()
        .filter(|(path, _)| path.starts_with("src/bootstrap/defaults/") && path.ends_with(".compiler.toml"));
    let (path, text) = selected.next().ok_or_else(|| error("authenticated archive lacks original compiler profile"))?;
    if selected.next().is_some() {
        return Err(error("ambiguous original compiler profile"));
    }
    let profile = text
        .parse::<toml::Value>()
        .map_err(|reason| error(format!("original compiler profile {path}: {reason}")))?;
    profile.get("rust").cloned().ok_or_else(|| error("original compiler profile lacks rust table"))
}

fn profile_bool(rust: &toml::Value, key: &str) -> Result<Option<bool>, RunError> {
    match rust.get(key) {
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| error(format!("non-boolean original compiler option {key}"))),
        None => Ok(None),
    }
}

fn debug_profile_arguments(rust: &toml::Value, kind: GroupKind) -> Result<(Vec<RecipeWord>, String), RunError> {
    let is_debug_global = profile_bool(rust, "debug")?.unwrap_or(false);
    let assertions_key = match kind {
        GroupKind::Standard => "debug-assertions-std",
        GroupKind::Compiler => "debug-assertions",
        GroupKind::Tools => "debug-assertions-tools",
    };
    let has_assertions_fallback = profile_bool(rust, "debug-assertions")?.unwrap_or(is_debug_global);
    let has_debug_assertions = profile_bool(rust, assertions_key)?.unwrap_or(has_assertions_fallback);
    let overflow_key = match kind {
        GroupKind::Standard => "overflow-checks-std",
        GroupKind::Compiler | GroupKind::Tools => "overflow-checks",
    };
    let has_overflow_fallback = profile_bool(rust, "overflow-checks")?.unwrap_or(is_debug_global);
    let has_overflow_checks = profile_bool(rust, overflow_key)?.unwrap_or(has_overflow_fallback);
    let debuginfo_key = match kind {
        GroupKind::Standard => "debuginfo-level-std",
        GroupKind::Compiler => "debuginfo-level-rustc",
        GroupKind::Tools => "debuginfo-level-tools",
    };
    let debug_level = match rust.get(debuginfo_key).or_else(|| rust.get("debuginfo-level")) {
        Some(toml::Value::String(value)) => value.clone(),
        Some(toml::Value::Integer(value)) if (0..=2).contains(value) => value.to_string(),
        None => (if is_debug_global { "1" } else { "0" }).into(),
        _ => return Err(error("unclassified original debuginfo profile")),
    };
    let arguments = vec![
        lit(format!("-Cdebug-assertions={}", if has_debug_assertions { "on" } else { "off" })),
        lit(format!("-Coverflow-checks={}", if has_overflow_checks { "on" } else { "off" })),
        lit(format!("-Cdebuginfo={debug_level}")),
    ];
    Ok((arguments, debug_level))
}

fn append_profile_options(
    sources: &resolve::Sources,
    rust: &toml::Value,
    kind: GroupKind,
    arguments: &mut Vec<RecipeWord>,
) -> Result<(), RunError> {
    if profile_bool(rust, "frame-pointers")?.unwrap_or(false) {
        arguments.push(lit("-Cforce-frame-pointers=true"));
    }
    if profile_bool(rust, "rpath")?.unwrap_or(true) {
        arguments.extend([
            lit("-Clink-args=-Wl,-z,origin"),
            data("-Clink-args=-Wl,-rpath,$ORIGIN/../lib"),
        ]);
    }
    match kind {
        GroupKind::Standard => {
            arguments.push(lit("-Cprefer-dynamic"));
            arguments.push(lit("-Zinline-mir"));
        }
        GroupKind::Compiler => {
            let algorithm = sources
                .policy
                .values()
                .find(|text| text.contains("fn link_std_into_rustc_driver("))
                .ok_or_else(|| error("original bootstrap lacks std-into-driver decision"))?;
            if !algorithm.contains("!target.triple.ends_with(\"-windows-gnu\")") {
                return Err(error("unclassified original std-into-driver algorithm"));
            }
            // The authenticated musl host does not end in -windows-gnu: std is
            // linked into the driver, so bootstrap does not prefer dynamic here.
        }
        GroupKind::Tools => {}
    }
    let codegen_key = match kind {
        GroupKind::Standard => "codegen-units-std",
        GroupKind::Compiler | GroupKind::Tools => "codegen-units",
    };
    if let Some(units) = rust.get(codegen_key).or_else(|| rust.get("codegen-units")) {
        let units = units
            .as_integer()
            .filter(|value| *value > 0)
            .ok_or_else(|| error("original codegen unit option is not a positive integer"))?;
        arguments.push(lit(format!("-Ccodegen-units={units}")));
    }
    if let Some(lto) = rust.get("lto") {
        match lto.as_str() {
            Some("off") => arguments.push(lit("-Clto=off")),
            _ => return Err(error("selected original compiler profile changed LTO policy")),
        }
    }
    Ok(())
}

pub(super) fn select(
    sources: &resolve::Sources,
    version: &str,
    group: &str,
    stage_zero: bool,
) -> Result<Profile, RunError> {
    if version == "1.90.0" {
        return Ok(Profile {
            arguments: vec![
                lit("-Cdebug-assertions=off"),
                lit("-Coverflow-checks=off"),
                lit("-Cdebuginfo=0"),
                data("-Clink-args=-Wl,-rpath,$ORIGIN/../lib"),
            ],
            incremental: false,
            debug: false,
        });
    }
    let rust = load_rust_profile(sources)?;
    let kind = GroupKind::from_group(group);
    let (mut arguments, debug_level) = debug_profile_arguments(&rust, kind)?;
    append_profile_options(sources, &rust, kind, &mut arguments)?;
    Ok(Profile {
        arguments,
        incremental: stage_zero && profile_bool(&rust, "incremental")?.unwrap_or(false),
        debug: debug_level != "0" && debug_level != "none",
    })
}

#[cfg(test)]
#[path = "source_built_rust_programs_successors_profile_tests.rs"]
mod tests;
