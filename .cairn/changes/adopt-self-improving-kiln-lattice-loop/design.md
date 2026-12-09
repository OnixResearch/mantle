# Design: Adopt self-improving Kiln + Lattice + Labs loop

## Overview

Mantle's self-improving engineering loop separates **declarative orchestration
and contracts** (Nickel `.ncl` + `#![no_std]` Rust cores) from **bounded
imperative execution** (compiled Rust CLIs and thin atomic Nushell `.nu` leaf
adapters). No Python or POSIX multi-stage orchestrator scripts are permitted.

## Architecture & Component Boundaries

### 1. Narrow Claim-Unit Manifest (`.cairn/claim-units.ncl`)

- Matches Kiln's `schema_version = 1` contract (`units`, `generated`,
  `shared_append` validated by an inline Nickel record contract).
- Declares `"crates/*"` so each of Mantle's 78 first-party crates resolves as an
  independent exclusive claim unit, plus top-level units (`src`, `workflows`,
  `benchmarks`, `adr`, `docs`, `lib`, `builders`, `config`, `contracts`,
  `bootstrap`, `tests`, `scripts`, `schemas`, `tools`, `examples`, `fixtures`,
  `mantlepkgs`, `nix`, `packages/*`, `patches`, `rust-cache`, `verus`,
  `workloads`, `cairn-policy`, `.cairn/changes/*`).
- Excludes generated outputs (`Cargo.lock`, `flake.lock`,
  `cairn-policy/generated/*`, `config/*/generated/*`, `docs/generated/*`,
  `*.generated.toml`, `*.generated.json`) from overlap conflicts, and allows
  multi-holder appends on `Cargo.toml`, `flake.nix`, `crates/*/src/lib.rs`, and
  `adr/README.md`.
- Enables `kiln-fleet`'s `inspect_cairn_change_checkout` auto-scoper to infer
  narrow concrete `permitted_paths` deterministically from `## Impact` and
  inline path references while rejecting `.`, `..`, wildcards, symlinks, and
  protected metadata directories fail-closed.

### 2. Typed Lattice Orchestration (`workflows/`)

Four Lattice Nickel DAGs mirror Kiln's proven self-improving loop topology while
binding strictly to Mantle's verification and build semantics:

1. `workflows/mantle-100x-verify.ncl` (7-node parallel fail-closed verification):
   - Preflight & candidate digest binding (`verify-100x-preflight.nu`).
   - Four parallel arms:
     - Arm 0: `#![no_std]` core boundaries + first-party Clippy `-D warnings` +
       `vein` cross-repo seam check (`verify-100x-quality.nu`).
     - Arm 1: `mantle-rust-differential` parity + `compiler-lab` differential
       oracle when present (`unavailable_lab_tool` non-claim otherwise)
       (`verify-100x-differential.nu`).
     - Arm 2: Trusted benchmark cohort `nu benchmarks/mantle-100x/run.nu`
       (`verify-100x-benchmarks.nu`).
     - Arm 3: `mantle doctor` + self-build canary proof
       (`verify-100x-selfbuild.nu`).
   - Collect `Merge(All)` -> fail-closed verdict emitting
     `MANTLE_100X_VERDICT=PASS|FAIL` (`verify-100x-verdict.nu`).
2. `workflows/mantle-hillclimb.ncl` (6-node single-hypothesis Pareto hillclimb):
   - Freezes baseline metrics and BLAKE3 digest of trusted harness/workflow
     files, creates an ephemeral `onix-worktree-gc` worktree, and acquires a
     narrow Kiln claim fence.
   - Runs one bounded hypothesis step -> merges -> invokes trusted
     `mantle-100x-verify` + ratchet score comparison -> enforces keep-or-revert,
     appending `decisions.tsv` and recording rejected hypotheses in `mneme`
     negative memory -> emits `HILLCLIMB_VERDICT=KEPT|REVERTED`.
   - Supersedes retired `.autoresearch/autoresearch.sh`.
3. `workflows/mantle-arena.ncl` (12-node multi-model architectural arena):
   - Targets high-leverage architectural Cairn changes (Wave-1 Rust unit-plan
     build scripts, interface-readiness pipelining, warm Rust workspaces,
     distributed Rust compilation, Casita store backend).
   - Evaluates isolated candidate worktrees through a trusted differential +
     benchmark judge, then verifies the winning graft cleanly before admission.
4. `workflows/mantle-factory-loop.ncl` (outer autonomous factory loop):
   - Polls `kiln-fleet` (`GET /v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true`),
     routes architectural changes to `mantle-arena.ncl` and perf tuning to
     `mantle-hillclimb.ncl`, emits `kiln.failure-trace.v1` on failures, and
     enqueues verified winners into Kiln's merge train.

### 3. Trusted Benchmark Cohort & Lab Integration (`benchmarks/mantle-100x/`)

- **Pure contracts (`.ncl`):** `contract.ncl` defines schema
  `mantle.100x-benchmark.v1`, explicit ratchet thresholds (eval latency,
  cold/warm build wall-clock, warm speedup ratio, differential parity rate,
  Vein seam cluster ceiling), and the honest execution-class taxonomy borrowed
  from `inference-lab` (`bounded_contract_harness`, `live_host_probe`,
  `unavailable_lab_tool`). `cohort.ncl` pins checked-in Mantle fixtures and
  calibrated ceilings. `report-contract.ncl` validates emitted JSON fail-closed.
- **Atomic Nushell runner (`run.nu`):** Computes a BLAKE3 trusted-tools digest
  over `contract.ncl`, `cohort.ncl`, and `run.nu`; runs real `mantle doctor`,
  `mantle eval`, cold `mantle build --no-substitute` in a disposable store/state
  dir, warm `mantle build` asserting `local_hit` and identical `nar_sha256`,
  optional live `mantle-cas-http` (`100.110.43.11:7780`) health probe, `vein`
  seam count, and `compiler-lab` differential probe (explicitly reporting
  `unavailable_lab_tool` rather than faking results if absent).
- **Hard correctness gates outside soft scores:** Following `inference-lab`
  evidence rules, a faster candidate that regresses differential parity,
  `nar_sha256` identity, `#![no_std]` boundaries, or Clippy `-D warnings` is
  disqualified regardless of latency gain.

### 4. Rising-Tide Seam Elimination Strategy

Rather than duplicating helpers locally in Mantle, Vein cross-repo audits feed
narrow upstream Cairn/Kiln work items:
- Consolidate the 67-copy digest/hex-validation + BLAKE3 `Frame` cluster
  (`b95f0692d3fabfc9`, `000b543a680c6b7a`) into a shared `#![no_std]` crate.
- Replace mirrored wire/identity code in `kiln/crates/kiln-adapter-mantle`
  (`2f4f5d4763c3ffd8`, `ba243a6e431f0cab`) with a direct dependency on
  `mantle-build-contract`.
- Extract shared bounded-token, path-containment, and UTF-8 truncation helpers
  (`247b889057f0c5cc`, `943e01010a7d749d`) across `mantle`, `kiln`, `lattice`,
  and `compiler-lab`.
- Any Lattice orchestration limitation discovered during `lattice import` or
  execution is fixed upstream in `OnixResearch/lattice` with regression tests.

## Deterministic Ordering & Failure Behavior

- All workflow verdict checks, benchmark report fields, and manifest unit lists
  follow deterministic ordering and fail closed on missing metrics, negative
  timings, digest tampering, contract violations, or unavailable required gates.
- Optional external probes (`mantle-cas-http`, `compiler-lab`, `research-lab`,
  `systems-lab`, `environment-lab`) never collapse into zero or pass; they emit
  explicit non-collapsing status tags (`unavailable_lab_tool`,
  `unavailable_service`) so downstream judges distinguish absent tooling from
  passing proofs.
- Hillclimb runs MUST verify the BLAKE3 trusted-tools digest before evaluating a
  candidate so a candidate patch cannot weaken the benchmark or verifier.

## Rejected Alternatives

- **Retaining `.autoresearch/autoresearch.sh` (Bash + Python):** Rejected
  because it violates both Mantle's Lattice-First Orchestration Mandate and the
  zero-Python/POSIX discipline, lacks typed DAG/Merge semantics, and does not
  pin trusted verification tools by BLAKE3 digest.
- **Whole-repo `.` claims for autonomous Mantle runs:** Rejected because whole-repo
  claims serialize unrelated work across Mantle's 78 crates and hit Kiln's 20m
  whole-repo cap; `.cairn/claim-units.ncl` enables parallel crate-level claims.
- **Collapsing missing lab tools into skipped/zero pass:** Rejected because it
  violates `inference-lab` and Mantle evidence rules ("No proof, no claim").

## Risks & Claim Boundaries

- **Risk: Benchmark noise on shared hosts.** Mitigated via disposable store/state
  directories, isolated Cargo target dirs, warm-hit `nar_sha256` verification,
  and explicit headroom in initial cohort ceilings.
- **Risk: Stale `cairn-policy` or workflow drift.** Mitigated by validating
  `cairn validate --root .`, `nickel export .cairn/claim-units.ncl`,
  `lattice import`, `lattice authority inspect`, and `nu --ide-check` on every
  change.
- **Non-claims:** Passing `workflows/mantle-100x-verify.ncl` and
  `benchmarks/mantle-100x/run.nu` proves only the checked cohort, selected unit
  suites, and declared ratchets; it does NOT claim self-hosting fixed-point
  proof, Cargo-free bootstrap parity, or unmeasured lab tool execution.
