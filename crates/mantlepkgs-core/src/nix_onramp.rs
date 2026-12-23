//! Pure `#![no_std]` Nix ↔ Mantle interoperability routing and graduated Nix-user onramp planner.
//!
//! Zero filesystem, process, network, or environment I/O. Shell callers inspect a repository
//! and host environment to populate [`RepoNixFacts`], and this core deterministically computes:
//! 1. **Graduated Onramp Readiness ([`analyze_nix_onramp`])**: classifies any repository into
//!    Stages 0–3 (`Stage0Coexist` → `Stage1HybridShims` → `Stage2NativeMantle` → `Stage3ZeroNix`),
//!    scores native readiness (`0..=100`), separates native-ready capabilities from Nix-only
//!    passthrough features (e.g. `nixosConfigurations`, `darwinConfigurations`), and emits exact
//!    ordered migration commands sealed by a BLAKE3 plan digest.
//! 2. **Compat Routing Policy ([`decide_compat_route`])**: determines whether an unsupported `nix`
//!    subcommand falls back cleanly to an upstream `nix` binary (`CompatMode::Hybrid`) or fails
//!    closed with a Rosetta Stone hint (`CompatMode::Strict`).
//! 3. **Command Rosetta Stone ([`nix_command_rosetta_stone`])**: canonical Nix → Mantle mapping.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;

use crate::error::CoreFailure;
use crate::error::Diagnostic;
use crate::minify::BLAKE3_HEX_LEN;

pub const NIX_ONRAMP_PLAN_SCHEMA: &str = "mantle-nix-onramp-plan-v1";
pub const MAX_FLAKE_INPUTS: usize = 512;
pub const MAX_FLAKE_OUTPUTS: usize = 512;
pub const MAX_MIGRATION_STEPS: usize = 32;

const ONRAMP_PLAN_DOMAIN: &[u8] = b"mantle.nix.onramp.plan.v1\0";

/// Compatibility shim execution mode for `nix` / `nix-shell` / `devenv` shims.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompatMode {
    /// Handle supported commands natively in Mantle; transparently fall back to upstream `nix`
    /// (excluding shims to guarantee zero recursion) for legacy/NixOS-only commands.
    Hybrid,
    /// Strictly zero-Nix: never invoke upstream `nix`; fail closed with Mantle equivalents.
    Strict,
}

impl CompatMode {
    /// Parse `MANTLE_COMPAT_MODE` / `--mode` string cleanly.
    pub fn parse(raw: &str) -> Result<Self, CoreFailure> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hybrid" | "auto" | "" => Ok(Self::Hybrid),
            "strict" | "zero-nix" => Ok(Self::Strict),
            _ => Err(CoreFailure::from_diagnostic(Diagnostic::new(
                "nix-compat-mode-invalid",
                "mode",
                "compat mode must be 'hybrid' or 'strict'",
            ))),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Strict => "strict",
        }
    }
}

/// Whether an upstream non-shim `nix` executable is available on `$PATH`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpstreamNixPresence {
    Available,
    Absent,
}

/// Whether a `nix` subcommand has a native Mantle compat handler.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeSupportStatus {
    NativeSupported,
    RequiresUpstreamNix,
}

/// Pure routing outcome for a `nix` CLI invocation through a Mantle compat shim.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompatRouteDecision {
    RunNativeMantle,
    FallbackToUpstreamNix,
    FailClosedWithHint,
}

/// Deterministically decide how a compat shim routes one invocation.
#[must_use]
pub fn decide_compat_route(
    mode: CompatMode,
    support: NativeSupportStatus,
    upstream: UpstreamNixPresence,
) -> CompatRouteDecision {
    let decision = match (support, mode, upstream) {
        (NativeSupportStatus::NativeSupported, _, _) => CompatRouteDecision::RunNativeMantle,
        (NativeSupportStatus::RequiresUpstreamNix, CompatMode::Hybrid, UpstreamNixPresence::Available) => {
            CompatRouteDecision::FallbackToUpstreamNix
        }
        (NativeSupportStatus::RequiresUpstreamNix, CompatMode::Strict, _)
        | (NativeSupportStatus::RequiresUpstreamNix, CompatMode::Hybrid, UpstreamNixPresence::Absent) => {
            CompatRouteDecision::FailClosedWithHint
        }
    };
    assert!(
        mode != CompatMode::Strict || decision != CompatRouteDecision::FallbackToUpstreamNix,
        "strict zero-Nix mode must never fall back to upstream nix"
    );
    assert!(
        upstream != UpstreamNixPresence::Absent || decision != CompatRouteDecision::FallbackToUpstreamNix,
        "cannot fall back to upstream nix when absent"
    );
    decision
}

/// Graduated 4-stage Nix → Mantle adoption ladder.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnrampStage {
    /// Stage 0: Coexist with Nix untouched; accelerate builds via `rust-cache`, `eval-daemon`,
    /// `direnv`, and shared `/nix/store` binary caches.
    Stage0Coexist,
    /// Stage 1: Install loop-safe hybrid shims + teammate-safe dual-stack `.envrc` (`use mantle`
    /// with fallback to `use flake`).
    Stage1HybridShims,
    /// Stage 2: Native `mantle.ncl` + locked `mantlepkgs` catalog, with foreign `.drv` bridge and
    /// optional `flake.nix` shim for Nix-only teammates.
    Stage2NativeMantle,
    /// Stage 3: Strict zero-Nix mode (`MANTLE_COMPAT_MODE=strict`), zero upstream `nix` required.
    Stage3ZeroNix,
}

impl OnrampStage {
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Stage0Coexist => 0,
            Self::Stage1HybridShims => 1,
            Self::Stage2NativeMantle => 2,
            Self::Stage3ZeroNix => 3,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stage0Coexist => "Stage 0: Coexist & Accelerate Nix",
            Self::Stage1HybridShims => "Stage 1: Hybrid Shims & Dual-Stack Repo",
            Self::Stage2NativeMantle => "Stage 2: Native Mantlepkgs + Foreign .drv Bridge",
            Self::Stage3ZeroNix => "Stage 3: Zero-Nix Strict Mode",
        }
    }
}

/// Factual repository + host observation fed into [`analyze_nix_onramp`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepoNixFacts {
    pub repo_name: String,
    pub has_flake_nix: bool,
    pub has_flake_lock: bool,
    pub has_devenv_nix: bool,
    pub has_shell_nix: bool,
    pub has_default_nix: bool,
    pub has_envrc: bool,
    pub has_dual_mantle_envrc: bool,
    pub has_cargo_toml: bool,
    pub has_mantle_ncl: bool,
    pub has_devshell_lock: bool,
    pub has_upstream_nix: bool,
    pub compat_shims_installed: bool,
    pub compat_mode: Option<CompatMode>,
    pub has_rust_cache_daemon: bool,
    pub has_eval_daemon: bool,
    pub flake_input_names: Vec<String>,
    pub flake_output_kinds: Vec<String>,
}

/// One ordered, copy-pasteable onramp action.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OnrampStep {
    pub stage: OnrampStage,
    pub title: String,
    pub command: String,
    pub rationale: String,
}

/// Deterministic Nix → Mantle onramp readiness plan (`mantle-nix-onramp-plan-v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NixOnrampPlan {
    pub schema: String,
    pub plan_digest_blake3: String,
    pub repo_name: String,
    pub current_stage: OnrampStage,
    pub recommended_next_stage: OnrampStage,
    pub recommended_compat_mode: CompatMode,
    pub readiness_score_pct: u8,
    pub capabilities_ready: Vec<String>,
    pub hybrid_passthrough_items: Vec<String>,
    pub migration_steps: Vec<OnrampStep>,
}

/// One Nix → Mantle command equivalence row for the Rosetta Stone.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NixRosettaEntry {
    pub category: &'static str,
    pub nix_command: &'static str,
    pub mantle_command: &'static str,
    pub compat_mode: &'static str,
    pub notes: &'static str,
}

fn is_nix_only_output_kind(kind: &str) -> bool {
    matches!(
        kind,
        "nixosConfigurations"
            | "darwinConfigurations"
            | "homeConfigurations"
            | "nixosModules"
            | "darwinModules"
            | "homeManagerModules"
            | "overlays"
    )
}

fn classify_current_stage(facts: &RepoNixFacts) -> OnrampStage {
    if facts.has_mantle_ncl
        && !facts.has_flake_nix
        && (!facts.has_upstream_nix || facts.compat_mode == Some(CompatMode::Strict))
    {
        return OnrampStage::Stage3ZeroNix;
    }
    if facts.has_mantle_ncl {
        return OnrampStage::Stage2NativeMantle;
    }
    if facts.compat_shims_installed || facts.has_dual_mantle_envrc || facts.has_devshell_lock {
        return OnrampStage::Stage1HybridShims;
    }
    OnrampStage::Stage0Coexist
}

fn collect_readiness_signals(facts: &RepoNixFacts) -> (Vec<String>, Vec<String>, u8) {
    let mut ready = Vec::new();
    let mut passthrough = Vec::new();
    let mut score: u16 = 45;

    if facts.has_flake_nix || facts.has_devenv_nix || facts.has_shell_nix {
        ready.push(String::from("devShell fast entry (<20ms via mantle direnv & flake-devshell-bridge)"));
        score = score.saturating_add(15);
    }
    if facts.has_cargo_toml {
        ready.push(String::from("Cargo unit caching + build.rs partial eval via mantle-rustc-wrapper"));
        score = score.saturating_add(15);
    }
    if facts.has_mantle_ncl {
        ready.push(String::from("native mantle.ncl/crunch.ncl evaluation & build graph"));
        score = score.saturating_add(15);
    }
    if facts.has_flake_lock {
        ready.push(String::from("locked flake.lock metadata, NAR/hash parity, and /nix/store sharing"));
        score = score.saturating_add(10);
    }
    for kind in &facts.flake_output_kinds {
        if is_nix_only_output_kind(kind.as_str()) {
            passthrough.push(format!("flake output `{kind}` stays seamlessly delegated in Hybrid mode"));
            score = score.saturating_sub(8);
        }
    }
    passthrough.sort();
    passthrough.dedup();
    let clamped = u8::try_from(score.min(100)).unwrap_or(100);
    assert!(clamped <= 100);
    (ready, passthrough, clamped)
}

fn build_migration_steps(facts: &RepoNixFacts, recommended_mode: CompatMode, has_passthrough: bool) -> Vec<OnrampStep> {
    let mut steps = Vec::new();
    if facts.has_cargo_toml && !facts.has_rust_cache_daemon {
        steps.push(OnrampStep {
            stage: OnrampStage::Stage0Coexist,
            title: String::from("Accelerate Cargo builds with shared Mantle Rust cache"),
            command: String::from("eval \"$(mantle rust-cache activate --format bash)\""),
            rationale: String::from("Zero changes to flake.nix; caches per-crate rustc + build.rs outputs."),
        });
    }
    if !facts.compat_shims_installed {
        steps.push(OnrampStep {
            stage: OnrampStage::Stage1HybridShims,
            title: String::from("Install loop-safe hybrid Nix compat shims"),
            command: format!("mantle compat install --mode {}", recommended_mode.as_str()),
            rationale: String::from(
                "Runs supported nix/devenv commands natively in Mantle and passes legacy commands to upstream nix.",
            ),
        });
    }
    if (facts.has_flake_nix || facts.has_devenv_nix) && !facts.has_mantle_ncl {
        steps.push(OnrampStep {
            stage: OnrampStage::Stage2NativeMantle,
            title: String::from("Migrate devShell to mantle.ncl with teammate-safe dual .envrc"),
            command: String::from("mantle migrate-flake --output mantle.ncl --dual-envrc"),
            rationale: String::from(
                "Generates mantle.ncl and updates .envrc to use Mantle when installed while falling back to `use flake`.",
            ),
        });
    }
    if facts.has_mantle_ncl && !has_passthrough && facts.compat_mode != Some(CompatMode::Strict) {
        steps.push(OnrampStep {
            stage: OnrampStage::Stage3ZeroNix,
            title: String::from("Enable strict zero-Nix mode"),
            command: String::from("mantle compat install --mode strict --force"),
            rationale: String::from("Repository has zero Nix-only outputs; ready for 100% zero-Nix execution."),
        });
    }
    if steps.is_empty() {
        steps.push(OnrampStep {
            stage: OnrampStage::Stage2NativeMantle,
            title: String::from("Verify Nix ↔ Mantle interop health"),
            command: String::from("mantle setup && mantle status"),
            rationale: String::from("All recommended onramp layers for this repository are already in place."),
        });
    }
    assert!(!steps.is_empty());
    assert!(steps.len() <= MAX_MIGRATION_STEPS);
    steps
}

/// Analyze a repository's Nix footprint and emit a deterministic, BLAKE3-sealed onramp plan.
pub fn analyze_nix_onramp(facts: &RepoNixFacts) -> Result<NixOnrampPlan, CoreFailure> {
    if facts.repo_name.is_empty() {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "nix-onramp-repo-name-empty",
            "repo_name",
            "repo_name must not be empty",
        )));
    }
    if facts.flake_input_names.len() > MAX_FLAKE_INPUTS {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "nix-onramp-inputs-exceeded",
            "flake_input_names",
            "flake input count exceeds MAX_FLAKE_INPUTS",
        )));
    }
    if facts.flake_output_kinds.len() > MAX_FLAKE_OUTPUTS {
        return Err(CoreFailure::from_diagnostic(Diagnostic::new(
            "nix-onramp-outputs-exceeded",
            "flake_output_kinds",
            "flake output count exceeds MAX_FLAKE_OUTPUTS",
        )));
    }

    let current_stage = classify_current_stage(facts);
    let (capabilities_ready, hybrid_passthrough_items, readiness_score_pct) = collect_readiness_signals(facts);
    let has_passthrough = !hybrid_passthrough_items.is_empty();
    let recommended_compat_mode = if has_passthrough || (facts.has_flake_nix && !facts.has_mantle_ncl) {
        CompatMode::Hybrid
    } else {
        CompatMode::Strict
    };
    let recommended_next_stage = match current_stage {
        OnrampStage::Stage0Coexist => OnrampStage::Stage1HybridShims,
        OnrampStage::Stage1HybridShims => OnrampStage::Stage2NativeMantle,
        OnrampStage::Stage2NativeMantle if has_passthrough => OnrampStage::Stage2NativeMantle,
        OnrampStage::Stage2NativeMantle => OnrampStage::Stage3ZeroNix,
        OnrampStage::Stage3ZeroNix => OnrampStage::Stage3ZeroNix,
    };
    let migration_steps = build_migration_steps(facts, recommended_compat_mode, has_passthrough);

    let mut plan = NixOnrampPlan {
        schema: String::from(NIX_ONRAMP_PLAN_SCHEMA),
        plan_digest_blake3: String::new(),
        repo_name: facts.repo_name.clone(),
        current_stage,
        recommended_next_stage,
        recommended_compat_mode,
        readiness_score_pct,
        capabilities_ready,
        hybrid_passthrough_items,
        migration_steps,
    };
    let canonical = serde_json::to_vec(&plan).map_err(|_| {
        CoreFailure::from_diagnostic(Diagnostic::new(
            "nix-onramp-encode-failed",
            "plan",
            "canonical JSON encode failed",
        ))
    })?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(ONRAMP_PLAN_DOMAIN);
    hasher.update(&canonical);
    plan.plan_digest_blake3 = String::from(hasher.finalize().to_hex().as_str());
    assert_eq!(plan.plan_digest_blake3.len(), BLAKE3_HEX_LEN);
    assert!(plan.readiness_score_pct <= 100);
    Ok(plan)
}

const NIX_ROSETTA_ENTRIES: &[NixRosettaEntry] = &[
    NixRosettaEntry {
        category: "DevShells",
        nix_command: "nix develop",
        mantle_command: "mantle develop (or `mantle direnv export`)",
        compat_mode: "Native zero-Nix",
        notes: "<20ms cached activation from flake.lock or mantle.ncl",
    },
    NixRosettaEntry {
        category: "DevShells",
        nix_command: "nix shell nixpkgs#rg -c rg",
        mantle_command: "mantle try rg -- rg",
        compat_mode: "Native zero-Nix",
        notes: "Auto-resolves binary names via local nix-index (<10ms)",
    },
    NixRosettaEntry {
        category: "DevShells",
        nix_command: "nix run nixpkgs#jq -- --version",
        mantle_command: "mantle try jq -- jq --version",
        compat_mode: "Native zero-Nix",
        notes: "Ephemeral store realization without mutating profile",
    },
    NixRosettaEntry {
        category: "Discovery",
        nix_command: "nix search nixpkgs ripgrep",
        mantle_command: "mantle search ripgrep",
        compat_mode: "Native zero-Nix",
        notes: "Queries local nix-index + store in <10ms",
    },
    NixRosettaEntry {
        category: "Store",
        nix_command: "nix path-info -S /nix/store/...",
        mantle_command: "mantle tree /nix/store/...",
        compat_mode: "Native zero-Nix",
        notes: "Also works via `nix store path-info` & `nix path-info`",
    },
    NixRosettaEntry {
        category: "Store",
        nix_command: "nix why-depends <pkg> <dep>",
        mantle_command: "mantle why <pkg> (or `nix why-depends`)",
        compat_mode: "Native zero-Nix",
        notes: "Pure-Rust local /nix/store reference BFS",
    },
    NixRosettaEntry {
        category: "Store",
        nix_command: "nix derivation show /nix/store/...drv",
        mantle_command: "mantle compat nix derivation show ...drv",
        compat_mode: "Native zero-Nix",
        notes: "Pure-Rust ATerm .drv parser emitting Nix JSON",
    },
    NixRosettaEntry {
        category: "Store",
        nix_command: "nix copy --from/--to <url> <paths>",
        mantle_command: "mantle rust-cache cas-push-store / nix copy",
        compat_mode: "Native zero-Nix",
        notes: "Supports HTTP binary caches + Ed25519 Iroh QUIC LAN mesh",
    },
    NixRosettaEntry {
        category: "Hashes",
        nix_command: "nix hash path / nix-prefetch-url",
        mantle_command: "mantle compat nix hash / mantle build --fix-hashes",
        compat_mode: "Native zero-Nix",
        notes: "Exact SRI sha256/sha512/blake3 + NAR parity",
    },
    NixRosettaEntry {
        category: "Profiles",
        nix_command: "nix profile list|install|remove",
        mantle_command: "mantle profile list|install|remove",
        compat_mode: "Native zero-Nix",
        notes: "Shared /nix/store closures with atomic generations",
    },
    NixRosettaEntry {
        category: "Build",
        nix_command: "nix build /nix/store/...drv",
        mantle_command: "mantle foreign-import + mantle build",
        compat_mode: "Native zero-Nix",
        notes: "Builds legacy Nix .drv files directly in Mantle sandbox",
    },
    NixRosettaEntry {
        category: "Flakes/NixOS",
        nix_command: "nix build .#nixosConfigurations.host...",
        mantle_command: "mantle compat nix (Hybrid passthrough)",
        compat_mode: "Hybrid fallback",
        notes: "Automatically delegates to upstream nix when present",
    },
    NixRosettaEntry {
        category: "Migration",
        nix_command: "flake.nix + .envrc (use flake)",
        mantle_command: "mantle migrate-flake --output mantle.ncl --dual-envrc",
        compat_mode: "Coexistence",
        notes: "Teammates on Mantle get <20ms shells; Nix teammates unaffected",
    },
];

/// Canonical Nix → Mantle command equivalence Rosetta Stone.
#[must_use]
pub const fn nix_command_rosetta_stone() -> &'static [NixRosettaEntry] {
    NIX_ROSETTA_ENTRIES
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn base_facts() -> RepoNixFacts {
        RepoNixFacts {
            repo_name: String::from("demo-repo"),
            has_flake_nix: true,
            has_flake_lock: true,
            has_devenv_nix: false,
            has_shell_nix: false,
            has_default_nix: false,
            has_envrc: true,
            has_dual_mantle_envrc: false,
            has_cargo_toml: true,
            has_mantle_ncl: false,
            has_devshell_lock: false,
            has_upstream_nix: true,
            compat_shims_installed: false,
            compat_mode: None,
            has_rust_cache_daemon: false,
            has_eval_daemon: false,
            flake_input_names: vec![String::from("nixpkgs"), String::from("crane")],
            flake_output_kinds: vec![String::from("devShells"), String::from("packages")],
        }
    }

    #[test]
    fn analyzes_cargo_flake_as_stage0_with_clear_next_steps() {
        let plan = analyze_nix_onramp(&base_facts()).expect("plan ok");
        assert_eq!(plan.current_stage, OnrampStage::Stage0Coexist);
        assert_eq!(plan.recommended_next_stage, OnrampStage::Stage1HybridShims);
        assert_eq!(plan.recommended_compat_mode, CompatMode::Hybrid);
        assert!(plan.readiness_score_pct >= 80);
        assert!(plan.hybrid_passthrough_items.is_empty());
        assert!(plan.migration_steps.iter().any(|s| s.command.contains("migrate-flake")));
        assert_eq!(plan.plan_digest_blake3.len(), BLAKE3_HEX_LEN);
    }

    #[test]
    fn keeps_nixos_fleet_repo_in_hybrid_mode_and_flags_passthrough_outputs() {
        let mut facts = base_facts();
        facts.has_mantle_ncl = true;
        facts.compat_shims_installed = true;
        facts.compat_mode = Some(CompatMode::Hybrid);
        facts.flake_output_kinds.push(String::from("nixosConfigurations"));
        facts.flake_output_kinds.push(String::from("darwinConfigurations"));

        let plan = analyze_nix_onramp(&facts).expect("plan ok");
        assert_eq!(plan.current_stage, OnrampStage::Stage2NativeMantle);
        assert_eq!(plan.recommended_next_stage, OnrampStage::Stage2NativeMantle);
        assert_eq!(plan.recommended_compat_mode, CompatMode::Hybrid);
        assert_eq!(plan.hybrid_passthrough_items.len(), 2);
    }

    #[test]
    fn compat_routing_enforces_hybrid_fallback_and_strict_zero_nix() {
        assert_eq!(
            decide_compat_route(
                CompatMode::Hybrid,
                NativeSupportStatus::NativeSupported,
                UpstreamNixPresence::Available
            ),
            CompatRouteDecision::RunNativeMantle
        );
        assert_eq!(
            decide_compat_route(
                CompatMode::Hybrid,
                NativeSupportStatus::RequiresUpstreamNix,
                UpstreamNixPresence::Available
            ),
            CompatRouteDecision::FallbackToUpstreamNix
        );
        assert_eq!(
            decide_compat_route(
                CompatMode::Hybrid,
                NativeSupportStatus::RequiresUpstreamNix,
                UpstreamNixPresence::Absent
            ),
            CompatRouteDecision::FailClosedWithHint
        );
        assert_eq!(
            decide_compat_route(
                CompatMode::Strict,
                NativeSupportStatus::RequiresUpstreamNix,
                UpstreamNixPresence::Available
            ),
            CompatRouteDecision::FailClosedWithHint
        );
        assert!(nix_command_rosetta_stone().len() >= 10);
    }
}
