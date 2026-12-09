# Specification: Self-improving Kiln + Lattice + Labs loop

## ADDED Requirements

### Requirement: Typed Lattice workflows govern Mantle's self-improving loop

r[self_improving_loop.lattice_workflows] Mantle MUST orchestrate its
verification, Pareto hillclimbing, multi-model architectural arena, and outer
factory loop through typed Lattice Nickel DAGs (`workflows/mantle-100x-verify.ncl`,
`workflows/mantle-hillclimb.ncl`, `workflows/mantle-arena.ncl`, and
`workflows/mantle-factory-loop.ncl`) calling compiled Rust CLIs and thin atomic
Nushell (`.nu`) leaf helpers. Legacy POSIX/Python orchestrator scripts such as
`.autoresearch/autoresearch.sh` MUST be retired and MUST NOT be reintroduced in
`workflows/` or `.autoresearch/`.

#### Scenario: Verification DAG fails closed when any parallel arm fails

- GIVEN a candidate revision evaluated by `workflows/mantle-100x-verify.ncl`
- WHEN any verification arm (quality/Vein, differential parity, trusted
  benchmarks, or self-build canary) exits non-zero or violates its contract
- THEN the merge and verdict nodes MUST fail closed with
  `MANTLE_100X_VERDICT=FAIL`
- AND the candidate MUST NOT be admitted to Kiln's merge train

#### Scenario: Hillclimb loop enforces trusted-tools digest and keep-or-revert

- GIVEN a single-hypothesis candidate evaluated by `workflows/mantle-hillclimb.ncl`
- WHEN the candidate modifies trusted benchmark or verification scripts or
  regresses any correctness or ratchet floor
- THEN the BLAKE3 trusted-tools check or verdict gate MUST reject the candidate
  with `HILLCLIMB_VERDICT=REVERTED`
- AND the rejected hypothesis MUST be recorded in `decisions.tsv` and negative
  memory without mutating the base branch

### Requirement: Trusted benchmark cohort enforces BLAKE3 pinning and honest execution classes

r[self_improving_loop.trusted_benchmark_ratchet] `benchmarks/mantle-100x/` MUST
define typed Nickel contracts (`contract.ncl`, `cohort.ncl`,
`report-contract.ncl`) and a pure Nushell runner (`run.nu`) that pins trusted
harness files by BLAKE3 digest, executes real `mantle doctor`, `mantle eval`,
cold `mantle build --no-substitute`, and warm `mantle build` (verifying
`local_hit` and matching `nar_sha256`), and classifies every probe with honest
non-collapsing execution classes (`bounded_contract_harness`, `live_host_probe`,
`unavailable_lab_tool`).

#### Scenario: Warm build verifies cache hit and identical artifact identity

- GIVEN a disposable store and state directory created by
  `benchmarks/mantle-100x/run.nu`
- WHEN a cold `mantle build --no-substitute` succeeds and is followed by a warm
  `mantle build` on the pinned fixture
- THEN the warm build MUST report a local cache hit with an identical
  `nar_sha256` digest
- AND the emitted JSON report MUST pass `benchmarks/mantle-100x/report-contract.ncl`

#### Scenario: Unavailable lab binary produces explicit non-claim instead of fake pass

- GIVEN a host where an optional lab binary (such as `compiler-lab`) or remote
  service (`mantle-cas-http`) is absent or unreachable
- WHEN `benchmarks/mantle-100x/run.nu` executes its probe suite
- THEN the report MUST record an explicit `unavailable_lab_tool` or
  `unavailable_service` status with zero fabricated timings
- AND hard local correctness and ratchet gates MUST still be enforced fail-closed

### Requirement: Narrow claim-unit manifest unlocks Kiln auto-scoping

r[self_improving_loop.narrow_claim_fencing] Mantle MUST maintain
`.cairn/claim-units.ncl` conforming to Kiln's `schema_version = 1` contract,
declaring `crates/*` and top-level units (`src`, `workflows`, `benchmarks`,
`adr`, `docs`, `.cairn/changes/*`, and repository subsystems), `generated`
exclusions (`Cargo.lock`, `flake.lock`, `cairn-policy/generated/*`), and
`shared_append` files (`Cargo.toml`, `flake.nix`, `crates/*/src/lib.rs`).

#### Scenario: Kiln auto-scoper infers narrow units from Cairn impact declarations

- GIVEN `.cairn/claim-units.ncl` and a Cairn change listing narrow repo units
  under `## Impact`
- WHEN `kiln-fleet` inspects the checkout during Cairn auto-import
- THEN it MUST snap referenced paths to narrow concrete claim units rather than
  falling back to a whole-repo `.` claim
- AND generated lockfiles and policy exports MUST be excluded from overlap conflicts

#### Scenario: Invalid or protected paths are rejected fail-closed

- GIVEN a Cairn document referencing wildcards, parent traversal, or protected
  metadata paths
- WHEN claim-unit path inference evaluates the candidate references
- THEN unsafe or wildcard candidates MUST be rejected fail-closed
- AND no broad wildcard or metadata write scope MUST be granted

### Requirement: Factory loop routes Wave-1 Rust build targets cleanly

r[self_improving_loop.wave1_routing] `workflows/mantle-factory-loop.ncl` MUST
consume actionable Mantle work from `kiln-fleet`, route architectural Wave-1
Cairn targets (`run-cargo-build-scripts-as-plan-units`,
`pipeline-rust-interface-readiness`, `reuse-warm-rust-workspaces`,
`distribute-rust-compilation-units`) to `workflows/mantle-arena.ncl` and
bounded performance tuning to `workflows/mantle-hillclimb.ncl`, and emit
`kiln.failure-trace.v1` diagnostics on failed runs.

#### Scenario: Architectural Cairn change routes to multi-model arena

- GIVEN an actionable Wave-1 architectural work item returned by `kiln-fleet`
- WHEN `workflows/mantle-factory-loop.ncl` classifies the item
- THEN it MUST dispatch the work to `workflows/mantle-arena.ncl` with isolated
  candidate worktrees and narrow claim fences
- AND only a verified winner passing `workflows/mantle-100x-verify.ncl` MUST be
  enqueued for merge

#### Scenario: Failed factory run records structured failure trace

- GIVEN a candidate run that fails verification, differential parity, or build
  execution
- WHEN the factory loop handles the non-zero verdict
- THEN it MUST emit a `kiln.failure-trace.v1` failure artifact and record
  negative memory
- AND it MUST NOT enqueue the failed candidate into Kiln's merge train

### Requirement: Vein seam audits drive upstream Rising-Tide consolidation

r[self_improving_loop.rising_tide_seams] Verification and benchmark workflows
MUST run `vein` seam checks against Mantle and track concrete cross-repo
Rising-Tide consolidation targets (digest validation & BLAKE3 framing,
`kiln-adapter-mantle` <-> `mantle-build-contract` wire unification, and bounded
identifier/path-token helpers) upstream instead of adding permanent local
workarounds.

#### Scenario: Seam regression trips fail-closed ceiling

- GIVEN a candidate patch that introduces duplicated cross-repo or workspace
  boilerplate exceeding the configured `vein` seam ceiling
- WHEN `workflows/mantle-100x-verify.ncl` or `benchmarks/mantle-100x/run.nu`
  runs the `vein` check
- THEN the seam ratchet MUST fail closed and report the offending seam cluster
- AND the failure MUST be surfaced for upstream or shared-core extraction

#### Scenario: Upstream defect triggers Rising-Tide fix instead of local workaround

- GIVEN an orchestration or contract defect exposed in `lattice`, `kiln`,
  `compiler-lab`, or `vein`
- WHEN Mantle workflows encounter the defect
- THEN the loop MUST surface the exact upstream reproduction rather than
  introducing a silent Python/POSIX fallback or permanent local monkey-patch
