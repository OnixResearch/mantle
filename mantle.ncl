# Canonical unified Mantle repository manifest (`mantle.repo.v1`) for OnixResearch/mantle.
#
# Replaces fragmented `flake.nix`, `devenv.nix`, and ad-hoc CI scripts with a
# single zero-Nix, typechecked Nickel source of truth unifying:
# - `devShell` (directly importing `mantle.devshell.ncl`)
# - `packages` (`mantle`, `mantle-rustc-wrapper`, `mantle-p2p-hook`)
# - `checks` (`tcb_ratchet`, `nix_elimination_ratchet`, `repro_gate`, `dominance_proof`)
# - `ratchets` (zero-headroom ceilings across Nix files, TCB sinks, Verus proofs, devShell latency)
# - `workflows` (reusable Lattice verification & ratchet workflows)
#
# Validate:
#   nickel typecheck lib/repo_manifest.ncl mantle.ncl
#   nickel export mantle.ncl

let { MantleRepoManifest, .. } = import "lib/repo_manifest.ncl" in
let devshell = import "mantle.devshell.ncl" in

{
  schema = "mantle.repo.v1",

  repo = {
    org = "OnixResearch",
    name = "mantle",
    edition = "2024",
  },

  devShell = devshell,

  packages = {
    mantle = {
      bin = "mantle",
      crate = "mantle",
      arch = "x86_64-linux",
      store_prefix = "/mantle/store",
      hermetic_sandbox = true,
    },
    mantle-rustc-wrapper = {
      bin = "mantle-rustc-wrapper",
      crate = "crunch-rustc-wrapper",
      arch = "x86_64-linux",
      store_prefix = "/mantle/store",
      hermetic_sandbox = true,
    },
    mantle-p2p-hook = {
      bin = "mantle-p2p-hook",
      crate = "crunch-nix-gateway",
      arch = "x86_64-linux",
      store_prefix = "/mantle/store",
      hermetic_sandbox = true,
    },
  },

  checks = {
    tcb_ratchet = {
      command = ["nu", "benchmarks/tcb_ratchet.nu"],
      timeout_secs = 60,
      nix_invocations_cap = 0,
      description = "Monotonic Subtractive TCB Ratchet Gate (8/8 checks)",
    },
    nix_elimination_ratchet = {
      command = ["nu", "benchmarks/nix_elimination_ratchet.nu", "--json"],
      timeout_secs = 60,
      nix_invocations_cap = 0,
      description = "Monotonic Nix-Elimination Ratchet Gate (4/4 checks, 0 Nix invocations)",
    },
    repro_gate = {
      command = ["nu", "benchmarks/dominance_proof.nu", "--mode", "adversarial-repro", "--ratchet", "--json"],
      timeout_secs = 300,
      nix_invocations_cap = 0,
      description = "Adversarial Determinism, ABI Soundness & Hermetic Sandbox Proof Gate (6/6 proofs)",
    },
    dominance_proof = {
      command = ["nu", "benchmarks/dominance_proof.nu", "--mode", "all", "--ratchet", "--json"],
      timeout_secs = 450,
      nix_invocations_cap = 0,
      description = "Mantle vs Nix 5-Axis Dominance Proof Pack & Monotonic Baseline Ratchet",
    },
  },

  ratchets = {
    max_nix_files = 15,
    max_allow_suppressions = 0,
    max_remove_dir_all_sites = 1,
    min_verus_proofs = 197,
    max_devshell_wall_ms = 1000,
  },

  workflows = [
    {
      name = "mantle-nix-elimination-ratchet",
      repo = "OnixResearch/kiln",
      path = "workflows/mantle-nix-elimination-ratchet.ncl",
    },
    {
      name = "mantle-dominance-proof",
      repo = "OnixResearch/kiln",
      path = "workflows/mantle-dominance-proof.ncl",
    },
    {
      name = "mantle-ratchet-master",
      repo = "OnixResearch/kiln",
      path = "workflows/mantle-ratchet-master.ncl",
    },
  ],
} | MantleRepoManifest
