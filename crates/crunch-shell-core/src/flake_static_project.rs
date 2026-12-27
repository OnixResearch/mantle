#![forbid(unsafe_code)]

//! Pure `#![no_std]` static Nix flake project analyzer for zero-Nix `mantle migrate-flake`.
//!
//! Handles real-world multi-file Nix repositories without invoking `nix`, `iets`, or the network:
//! - Direct `mkShell` / `mkShellNoCC` / `craneLib.devShell` flakes
//! - `flake-parts` (`perSystem`) and `flake-utils` (`eachDefaultSystem`) flakes
//! - Multi-file devShell delegations (`nix/devShell.nix`, `nix/shell.nix`, `shell.nix`)
//! - `devenv.nix` (`packages = [...]`, `languages.<lang>.enable = true`, `env = { ... }`)
//! - Library / overlay / OS module flakes (`flake-utils`, `fenix`, `nix-darwin`)

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Serialize;

const MAX_FLAKE_FILE_BYTES: usize = 512 * 1024;
const MAX_AUX_FILES: usize = 8;
const MAX_TOOLS: usize = 256;
const MAX_LOCKED_INPUTS: usize = 128;
const MAX_ENV_VARS: usize = 128;

/// Static structural classification of a migrated Nix flake repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticFlakeKind {
    /// Flake declares a `devShells` / `devShell` / `mkShell` environment.
    DevShell,
    /// Repository declares a `devenv.nix` environment.
    Devenv,
    /// Flake exports `packages` / `apps` without a standalone `devShells` block.
    PackageFlake,
    /// Flake is a library, overlay, or NixOS/Darwin module collection (`lib`, `overlays`,
    /// `darwinModules`).
    LibraryModule,
}

impl StaticFlakeKind {
    /// Canonical lowercase label for environment provenance markers.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DevShell => "devshell",
            Self::Devenv => "devenv",
            Self::PackageFlake => "package_flake",
            Self::LibraryModule => "library_module",
        }
    }
}

/// Fail-closed error type for static Nix flake project analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticFlakeError {
    /// Neither `flake.nix` nor any auxiliary `.nix` source was provided.
    EmptyProject,
    /// Input exceeded the bounded memory limit.
    InputTooLarge { bytes: usize, max_bytes: usize },
    /// Too many auxiliary `.nix` files were passed.
    TooManyAuxFiles { count: usize, max: usize },
    /// Control character (NUL) detected in Nix source.
    ForbiddenControlByte,
    /// DevShell selector name is empty or unsafe.
    InvalidSelector,
}

impl core::fmt::Display for StaticFlakeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::EmptyProject => write!(f, "no flake.nix or auxiliary nix files provided"),
            Self::InputTooLarge { bytes, max_bytes } => {
                write!(f, "nix source size {bytes} bytes exceeds bound {max_bytes}")
            }
            Self::TooManyAuxFiles { count, max } => {
                write!(f, "auxiliary nix file count {count} exceeds bound {max}")
            }
            Self::ForbiddenControlByte => write!(f, "forbidden NUL byte in nix source"),
            Self::InvalidSelector => write!(f, "invalid devshell selector name"),
        }
    }
}

/// Sealed linear witness proving a Nix flake repository was analyzed statically with zero Nix
/// subprocesses and bounded resource usage.
///
/// ```compile_fail
/// use crunch_shell_core::flake_static_project::VerifiedStaticFlakeProject;
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedStaticFlakeProject>();
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_static_project::VerifiedStaticFlakeProject;
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedStaticFlakeProject>();
/// ```
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct VerifiedStaticFlakeProject {
    kind: StaticFlakeKind,
    selector: String,
    tools: Vec<String>,
    locked_inputs: Vec<String>,
    env_vars: BTreeMap<String, String>,
    hook: Option<String>,
    #[serde(skip)]
    _seal: (),
}

impl VerifiedStaticFlakeProject {
    /// Static classification of the analyzed flake repository.
    #[must_use]
    pub const fn kind(&self) -> StaticFlakeKind {
        self.kind
    }

    /// Resolved devShell selector name (e.g. `"default"`).
    #[must_use]
    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// Deterministically sorted nixpkgs tool / package attribute names extracted statically.
    #[must_use]
    pub fn tools(&self) -> &[String] {
        &self.tools
    }

    /// Deterministically sorted input names extracted from `flake.lock` or `inputs.*`.
    #[must_use]
    pub fn locked_inputs(&self) -> &[String] {
        &self.locked_inputs
    }

    /// Deterministically sorted environment variables extracted statically.
    #[must_use]
    pub fn env_vars(&self) -> &BTreeMap<String, String> {
        &self.env_vars
    }

    /// Optional static shell hook summary.
    #[must_use]
    pub fn hook(&self) -> Option<&str> {
        self.hook.as_deref()
    }
}

/// Analyze a Nix flake repository (`flake.nix`, bounded auxiliary `.nix` files, and optional
/// `flake.lock` JSON) purely statically with zero Nix subprocesses and zero network access.
pub fn analyze_static_flake_project(
    flake_nix: Option<&str>,
    aux_nix_files: &[(&str, &str)],
    flake_lock_json: Option<&str>,
    selector: &str,
) -> Result<VerifiedStaticFlakeProject, StaticFlakeError> {
    if aux_nix_files.len() > MAX_AUX_FILES {
        return Err(StaticFlakeError::TooManyAuxFiles {
            count: aux_nix_files.len(),
            max: MAX_AUX_FILES,
        });
    }
    let trimmed_sel = selector.trim();
    if trimmed_sel.is_empty()
        || trimmed_sel.len() > 64
        || !trimmed_sel.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(StaticFlakeError::InvalidSelector);
    }

    let mut combined_sources: Vec<(&str, &str)> = Vec::new();
    if let Some(src) = flake_nix {
        validate_nix_bytes(src)?;
        if !src.trim().is_empty() {
            combined_sources.push(("flake.nix", src));
        }
    }
    for &(label, src) in aux_nix_files {
        validate_nix_bytes(src)?;
        if !src.trim().is_empty() {
            combined_sources.push((label, src));
        }
    }
    if combined_sources.is_empty() {
        return Err(StaticFlakeError::EmptyProject);
    }

    let mut tool_set: BTreeSet<String> = BTreeSet::new();
    let mut env_vars: BTreeMap<String, String> = BTreeMap::new();
    let mut input_set: BTreeSet<String> = BTreeSet::new();

    // 1. Fast-path reuse of strict `flake_migrate::migrate_flake_nix` on any matching source.
    for &(_, src) in &combined_sources {
        if let Ok(strict_witness) = crate::flake_migrate::migrate_flake_nix(src, "migrated/flake") {
            for tool in strict_witness.tools() {
                insert_bounded(&mut tool_set, tool.source_attr.as_str(), MAX_TOOLS);
            }
            for pkg in strict_witness.pkgconfig_deps() {
                insert_bounded(&mut tool_set, pkg.source_attr.as_str(), MAX_TOOLS);
            }
            for (k, v) in strict_witness.env_vars() {
                if env_vars.len() < MAX_ENV_VARS {
                    env_vars.insert(k.clone(), v.clone());
                }
            }
        }
    }

    // 2. General multi-file static extraction across flake.nix, nix/devShell.nix, shell.nix,
    //    devenv.nix.
    let mut has_devenv = false;
    let mut has_devshell = false;
    let mut has_packages = false;

    for &(label, src) in &combined_sources {
        if label.ends_with("devenv.nix") || src.contains("devenv.shells") {
            has_devenv = true;
        }
        if src.contains("devShells")
            || src.contains("devShell")
            || src.contains("mkShell")
            || src.contains("craneLib.devShell")
            || label.ends_with("shell.nix")
            || label.ends_with("devShell.nix")
        {
            has_devshell = true;
        }
        if src.contains("packages") || src.contains("mkDerivation") || src.contains("buildRustPackage") {
            has_packages = true;
        }

        extract_tools_from_nix(src, &mut tool_set);
        extract_devenv_languages(src, &mut tool_set);
        extract_env_from_nix(src, &mut env_vars);
        extract_flake_input_names(src, &mut input_set);
    }

    if let Some(lock_json) = flake_lock_json
        && lock_json.len() <= MAX_FLAKE_FILE_BYTES
        && !lock_json.as_bytes().contains(&0)
    {
        extract_lock_nodes(lock_json, &mut input_set);
    }

    let kind = if has_devenv && !has_devshell {
        StaticFlakeKind::Devenv
    } else if has_devshell {
        StaticFlakeKind::DevShell
    } else if has_packages {
        StaticFlakeKind::PackageFlake
    } else {
        StaticFlakeKind::LibraryModule
    };

    if env_vars.len() < MAX_ENV_VARS {
        env_vars.insert("MANTLE_FLAKE_KIND".to_string(), kind.as_str().to_string());
    }
    if env_vars.len() < MAX_ENV_VARS {
        env_vars.insert("MANTLE_MIGRATED_STATIC".to_string(), "1".to_string());
    }
    let locked_inputs: Vec<String> = input_set.into_iter().collect();
    if !locked_inputs.is_empty() && env_vars.len() < MAX_ENV_VARS {
        let joined = locked_inputs.join(",");
        let truncated: String = joined.chars().take(512).collect();
        env_vars.insert("MANTLE_FLAKE_INPUTS".to_string(), truncated);
    }

    let tools: Vec<String> = tool_set.into_iter().collect();
    let hook = Some(format!(
        "# static zero-Nix migration (kind={}, tools={}, inputs={})",
        kind.as_str(),
        tools.len(),
        locked_inputs.len()
    ));

    Ok(VerifiedStaticFlakeProject {
        kind,
        selector: trimmed_sel.to_string(),
        tools,
        locked_inputs,
        env_vars,
        hook,
        _seal: (),
    })
}

fn validate_nix_bytes(src: &str) -> Result<(), StaticFlakeError> {
    if src.len() > MAX_FLAKE_FILE_BYTES {
        return Err(StaticFlakeError::InputTooLarge {
            bytes: src.len(),
            max_bytes: MAX_FLAKE_FILE_BYTES,
        });
    }
    if src.as_bytes().contains(&0) {
        return Err(StaticFlakeError::ForbiddenControlByte);
    }
    Ok(())
}

fn insert_bounded(set: &mut BTreeSet<String>, value: &str, max: usize) {
    if set.len() < max && is_safe_pkg_ident(value) {
        set.insert(value.to_string());
    }
}

fn is_safe_pkg_ident(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    let first = s.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return false;
    }
    !matches!(
        s,
        "let"
            | "in"
            | "with"
            | "pkgs"
            | "lib"
            | "self"
            | "inputs"
            | "system"
            | "config"
            | "true"
            | "false"
            | "null"
            | "if"
            | "then"
            | "else"
            | "inherit"
            | "import"
            | "builtins"
            | "final"
            | "prev"
            | "stdenv"
            | "callPackage"
            | "mkShell"
            | "mkShellNoCC"
            | "optionals"
            | "optional"
            | "packages"
            | "buildInputs"
            | "nativeBuildInputs"
            | "inputsFrom"
            | "default"
            | "overlay"
            | "overlays"
            | "devShells"
            | "devShell"
            | "checks"
            | "formatter"
            | "perSystem"
    )
}

fn strip_line_comment(line: &str) -> &str {
    let mut in_quote = false;
    for (idx, b) in line.bytes().enumerate() {
        if b == b'"' {
            in_quote = !in_quote;
        } else if b == b'#' && !in_quote {
            return &line[..idx];
        }
    }
    line
}

fn extract_tools_from_nix(src: &str, out: &mut BTreeSet<String>) {
    let mut cleaned = String::with_capacity(src.len());
    for line in src.lines() {
        cleaned.push_str(strip_line_comment(line));
        cleaned.push('\n');
    }

    // Pattern A: explicit `pkgs.<ident>` references anywhere in the file.
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i + 5 < bytes.len() {
        if &bytes[i..i + 5] == b"pkgs." && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) {
            let start = i + 5;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-' || bytes[end] == b'_')
            {
                end += 1;
            }
            if end > start {
                insert_bounded(out, &cleaned[start..end], MAX_TOOLS);
            }
            i = end;
            continue;
        }
        i += 1;
    }

    // Pattern B: `packages = with pkgs; [ ... ]` / `buildInputs = [ ... ]` / `nativeBuildInputs = [ ...
    // ]`.
    for anchor in ["packages", "buildInputs", "nativeBuildInputs", "checkInputs"] {
        let mut search_from = 0;
        while let Some(rel_pos) = cleaned[search_from..].find(anchor) {
            let pos = search_from + rel_pos + anchor.len();
            search_from = pos;
            let tail = &cleaned[pos..];
            let Some(eq_pos) = tail.find('=') else {
                break;
            };
            if eq_pos > 24 || tail[..eq_pos].contains(';') || tail[..eq_pos].contains('\n') {
                continue;
            }
            let after_eq = &tail[eq_pos + 1..];
            let Some(open_pos) = after_eq.find('[') else {
                continue;
            };
            if open_pos > 48 || after_eq[..open_pos].contains(';') && !after_eq[..open_pos].contains("with") {
                continue;
            }
            let list_body = &after_eq[open_pos + 1..];
            let mut depth = 1usize;
            let mut close_idx = None;
            for (k, ch) in list_body.char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            close_idx = Some(k);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(end_idx) = close_idx else {
                continue;
            };
            for tok in
                list_body[..end_idx].split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
            {
                let candidate = tok.strip_prefix("pkgs.").unwrap_or(tok);
                if !candidate.contains('.') {
                    insert_bounded(out, candidate, MAX_TOOLS);
                }
            }
        }
    }
}

fn extract_devenv_languages(src: &str, out: &mut BTreeSet<String>) {
    let mappings: &[(&str, &[&str])] = &[
        ("languages.rust.enable", &["rustc", "cargo"]),
        ("languages.zig.enable", &["zig"]),
        ("languages.python.enable", &["python3"]),
        ("languages.go.enable", &["go"]),
        ("languages.javascript.enable", &["nodejs"]),
        ("languages.typescript.enable", &["nodejs"]),
        ("languages.c.enable", &["gcc"]),
        ("languages.cplusplus.enable", &["gcc", "clang"]),
        ("languages.nix.enable", &["nickel"]),
        ("rust-overlay", &["rustc", "cargo"]),
        ("fenix", &["rustc", "cargo"]),
        ("crane", &["rustc", "cargo"]),
        ("zig-overlay", &["zig"]),
    ];
    for &(needle, tools) in mappings {
        if src.contains(needle) {
            for &t in tools {
                insert_bounded(out, t, MAX_TOOLS);
            }
        }
    }
}

fn extract_env_from_nix(src: &str, env_vars: &mut BTreeMap<String, String>) {
    for raw_line in src.lines() {
        if env_vars.len() >= MAX_ENV_VARS {
            break;
        }
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("export ")
            && let Some((k, v)) = rest.split_once('=')
        {
            let key = k.trim();
            let val = v.trim().trim_end_matches(';').trim_matches('"').trim_matches('\'');
            if is_safe_env_key(key) && !val.is_empty() && !val.contains('$') && !val.contains('`') && val.len() <= 256 {
                env_vars.insert(key.to_string(), val.to_string());
            }
        }
    }
}

fn is_safe_env_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && (key.as_bytes()[0].is_ascii_uppercase() || key.as_bytes()[0] == b'_')
        && key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn extract_flake_input_names(src: &str, inputs: &mut BTreeSet<String>) {
    for raw_line in src.lines() {
        let line = strip_line_comment(raw_line).trim();
        if let Some(rest) = line.strip_prefix("inputs.") {
            let name: String =
                rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
            if !name.is_empty() && inputs.len() < MAX_LOCKED_INPUTS {
                inputs.insert(name);
            }
        }
    }
}

fn extract_lock_nodes(lock_json: &str, inputs: &mut BTreeSet<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(lock_json) else {
        return;
    };
    let Some(nodes) = val.get("nodes").and_then(serde_json::Value::as_object) else {
        return;
    };
    for key in nodes.keys() {
        if key != "root" && !key.is_empty() && key.len() <= 64 && inputs.len() < MAX_LOCKED_INPUTS {
            inputs.insert(key.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_library_flake_like_flake_utils_without_devshell() {
        let flake = r#"
        {
          description = "Pure Nix flake utility functions";
          inputs.systems.url = "github:nix-systems/default";
          outputs = { self, systems }: { lib = import ./lib.nix { defaultSystems = import systems; }; };
        }
        "#;
        let lock = r#"{"nodes":{"root":{"inputs":{"systems":"systems"}},"systems":{}}}"#;
        let witness = analyze_static_flake_project(Some(flake), &[], Some(lock), "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::LibraryModule);
        assert_eq!(witness.locked_inputs(), &["systems"]);
        assert_eq!(witness.env_vars().get("MANTLE_FLAKE_KIND").map(String::as_str), Some("library_module"));
    }

    #[test]
    fn analyzes_multifile_ghostty_and_devenv_patterns() {
        let flake = r#"
        {
          inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
          inputs.zig.url = "github:mitchellh/zig-overlay";
          outputs = { self, nixpkgs, ... }: { devShells.default = import ./nix/devShell.nix; };
        }
        "#;
        let aux_devshell = r#"
        { pkgs }:
        pkgs.mkShell {
          packages = with pkgs; [ zig pkg-config gtk4 ];
          shellHook = ''
            export GHOSTTY_LOG="info"
          '';
        }
        "#;
        let witness =
            analyze_static_flake_project(Some(flake), &[("nix/devShell.nix", aux_devshell)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::DevShell);
        assert!(witness.tools().iter().any(|t| t == "zig"));
        assert!(witness.tools().iter().any(|t| t == "gtk4"));
        assert_eq!(witness.env_vars().get("GHOSTTY_LOG").map(String::as_str), Some("info"));
    }

    #[test]
    fn rejects_empty_and_nul_inputs_fail_closed() {
        assert_eq!(analyze_static_flake_project(None, &[], None, "default"), Err(StaticFlakeError::EmptyProject));
        assert_eq!(
            analyze_static_flake_project(Some("a\0b"), &[], None, "default"),
            Err(StaticFlakeError::ForbiddenControlByte)
        );
        assert_eq!(
            analyze_static_flake_project(Some("{}"), &[], None, "../evil"),
            Err(StaticFlakeError::InvalidSelector)
        );
    }
}
