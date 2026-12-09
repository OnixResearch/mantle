# Proposal: Adopt self-improving Kiln + Lattice + Labs loop

## Why

Mantle already has 37 active Cairn changes spanning Rust unit-plan build scripts,
interface-readiness pipelining, warm Rust workspaces, and distributed Rust
compilation, alongside a 78-crate Functional Core / Imperative Shell codebase.
Until now, Mantle lacked:

1. A `.cairn/claim-units.ncl` schema-v1 manifest, forcing `kiln-fleet` auto-scoping
   to fall back to heuristics instead of snapping Mantle's 78 crates and top-level
   units cleanly with generated/shared-append exclusions.
2. Typed Lattice Nickel workflows (`workflows/mantle-*.ncl`) to run parallel
   fail-closed verification, single-hypothesis Pareto hillclimbing, multi-model
   architectural arenas, and the outer Kiln factory loop.
3. A BLAKE3-pinned, fail-closed benchmark ratchet (`benchmarks/mantle-100x/`)
   with honest execution-class reporting instead of the legacy Bash+Python
   `.autoresearch/autoresearch.sh` script, which violated both the Lattice-First
   Orchestration Mandate and zero-Python/POSIX hygiene.
4. Systematic cross-repo reuse of our lab ecosystem (`compiler-lab`,
   `inference-lab`, `vein`, plus optional gated hooks for `research-lab`,
   `systems-lab`, and `environment-lab`) and data-driven upstream seam tracking.

This change establishes Mantle's self-improving Kiln + Lattice + Labs control
loop, unlocks `kiln-fleet` narrow auto-scoping across all Mantle Cairn changes,
retires legacy POSIX/Python `.autoresearch/autoresearch.sh`, and defines the
Wave-1 improvement targets and concrete Vein Rising-Tide upstream seams.

## What Changes

- Author 4 typed Lattice Nickel workflows (`workflows/mantle-100x-verify.ncl`,
  `workflows/mantle-hillclimb.ncl`, `workflows/mantle-arena.ncl`, and
  `workflows/mantle-factory-loop.ncl`) with thin atomic Nushell (`.nu`) leaf
  helpers and concise worker prompts, retiring legacy POSIX/Python
  `.autoresearch/autoresearch.sh`. r[self_improving_loop.lattice_workflows]
- Author a BLAKE3-pinned, fail-closed benchmark cohort and ratchet in
  `benchmarks/mantle-100x/` (`contract.ncl`, `cohort.ncl`, `report-contract.ncl`,
  `run.nu`) reusing `inference-lab`'s honest execution-class taxonomy
  (`bounded_contract_harness`, `live_host_probe`, `unavailable_lab_tool`),
  live `mantle` / `mantle-cas-http` probes, `vein` seam counts, and
  `compiler-lab` + `crates/mantle-rust-differential` parity checks.
  r[self_improving_loop.trusted_benchmark_ratchet]
- Add `.cairn/claim-units.ncl` matching Kiln's exact `schema_version = 1`
  contract tailored to Mantle's 78 `crates/*`, `src`, `workflows`, `benchmarks`,
  `adr`, `docs`, and `.cairn/changes/*`, with explicit `generated` and
  `shared_append` exclusions so `kiln-fleet` auto-scoping resolves narrow units
  deterministically for all Mantle Cairn changes.
  r[self_improving_loop.narrow_claim_fencing]
- Route Mantle's 4 highest-ROI Wave-1 Rust build targets through
  `workflows/mantle-factory-loop.ncl` into `mantle-arena.ncl` (architectural
  breakthroughs) or `mantle-hillclimb.ncl` (single-hypothesis Pareto tuning),
  recording negative memory in `mneme` and structured `kiln.failure-trace.v1`
  diagnostics on failures. r[self_improving_loop.wave1_routing]
- Record and enforce Vein cross-repo seam ceilings and track the top 3 concrete
  Rising-Tide upstream consolidation targets across `mantle`, `kiln`, `lattice`,
  `compiler-lab`, and `inference-lab` rather than leaving local workarounds.
  r[self_improving_loop.rising_tide_seams]

## Impact

- **Narrow claim units:** `workflows`, `benchmarks`, `.cairn/claim-units.ncl`,
  `crates/mantle-rust-differential`
- **Additional scoped metadata/docs:** `.autoresearch/autoresearch.md` (retiring
  `.autoresearch/autoresearch.sh`), `AGENTS.md`, and
  `.cairn/changes/adopt-self-improving-kiln-lattice-loop/`.
- **Immediate consumer:** Mantle autonomous verification, Pareto hillclimbing,
  multi-model arena runs, and `kiln-fleet` Cairn auto-import across all 37
  active Mantle Cairn changes.
- **Immediate outcome:** `kiln-fleet` resolves narrow claim fences for Mantle
  changes without whole-repo `.` claims; every candidate change is verified
  fail-closed by `workflows/mantle-100x-verify.ncl` and `benchmarks/mantle-100x/run.nu`;
  zero `.sh` or `.py` orchestration remains in `.autoresearch/` or `workflows/`.
- **Durable capability:** Repeatable, tamper-evident, self-improving build-system
  engineering loop backed by Kiln claim fencing, Lattice DAG orchestration, and
  cross-repo lab verification.
- **Compatibility:** Existing Mantle CLI commands, store backends (`snix`,
  `casita`), offline Cargo builds, and unit-plan semantics remain unchanged.

## Wave-1 Highest-ROI Targets

`workflows/mantle-factory-loop.ncl` prioritizes Mantle's 4 highest-ROI Rust
compilation and distribution Cairn changes as Wave-1 work items:

1. `run-cargo-build-scripts-as-plan-units` — unlocks real crate graphs
   (`proc-macro2`, `serde`, `libc`, `-sys` crates) as sandboxed per-unit
   derivations with typed target facts, `OUT_DIR` outputs, and declared native
   inputs (routed to `mantle-arena.ncl`, then tuned via `mantle-hillclimb.ncl`).
2. `pipeline-rust-interface-readiness` — overlaps dependent crate analysis on
   admitted interface-ready phases behind explicit compiler/identity gates
   without promoting provisional metadata to completed PathInfo authority
   (routed to `mantle-arena.ncl`).
3. `reuse-warm-rust-workspaces` — retains resident compiler/query state across
   content-bound revisions under finite memory/process/lifetime budgets with
   authoritative check-and-link gates (routed to `mantle-arena.ncl`).
4. `distribute-rust-compilation-units` — dispatches ready ordinary Rust unit
   derivations across native worker pools under complete verified artifact
   barriers while preserving canonical unit identities (routed to
   `mantle-arena.ncl`, benchmarked against `benchmarks/mantle-100x/run.nu`).

## Rising-Tide Upstream Targets (Vein Audit)

A live cross-repo `vein` audit across `mantle`, `kiln`, `lattice`,
`compiler-lab`, and `inference-lab` (`4,610` files indexed, `58,636` units ->
`40` cross-repo seams across `148` clusters, `92` structural type clusters,
`114` repeated domain types) identified the top 3 concrete Rising-Tide
shared-abstraction seams and lab reuse targets:

1. **Shared `#![no_std]` Digest Validation & Canonical Length-Prefixed Framing**
   (Vein ROI #1 cluster `b95f0692d3fabfc9`: `ROI=1200.9`, `67` copies across `4`
   repos / `33` crates / `264` dup LOC; plus `000b543a680c6b7a` `frame` with `13`
   copies across `4` repos, `2d4c7d1790443249` `digest`/`domain_digest`, and
   structural `Blake3Hex`/`Identity`/`RemoteTransferDigest` cluster with `10`
   copies across `3` repos). Exact clones include
   `kiln-adapter-jj::is_lower_hex` <-> `mantle-cargo-build-bundle-core::is_hex`,
   `kiln-review-service::digest` <-> `crunch-release-core::domain_digest`, and
   `compiler-lab::is_digest` <-> `kiln-adapter-celld::is_blake3`. Upstream target:
   consolidate hex-digest validation and canonical BLAKE3 `Frame` hashing into a
   shared `#![no_std]` contract crate.
2. **Eliminate Kiln <-> Mantle Build-Contract Wire Duplication**
   (Vein exact cluster `2f4f5d4763c3ffd8`: `EXACT ROI=81.0` `observation_identity`
   and `ba243a6e431f0cab`: `ROI=56.5` `validate_observation`, plus exact clones
   of `request_identity`, `strictly_sorted`, `Frame::count`, `Frame::part`, and
   structural duplicates of `CacheKind` and `FodMismatch` between
   `kiln/crates/kiln-adapter-mantle/src/wire.rs` and
   `mantle/crates/mantle-build-contract/src/{identity,admission,model}.rs`).
   Upstream target: make `kiln-adapter-mantle` consume `mantle-build-contract`
   directly instead of mirroring wire identity/validation logic.
3. **Shared Bounded Identifier/Path-Token Guards & Lab Verification Reuse**
   (Vein ROI #2 & #3 clusters `247b889057f0c5cc`: `ROI=376.4`, `24` copies
   across `3` repos / `17` crates, and `943e01010a7d749d`: `ROI=135.6`, `13`
   copies across `3` repos; plus `7`-copy `4`-repo structural provenance cluster
   `Artifact`/`FilePin`/`EvidenceReference`/`RustExecutionArtifactDigest`, and
   exact clones `is_bounded_token` <-> `bounded_identity` and
   `truncate_utf8_bytes` <-> `truncate_utf8`). Upstream target: extract shared
   `#![no_std]` bounded-token / path-containment / UTF-8 truncation helpers, and
   wire lab reuse directly into Mantle's loop:
   - `compiler-lab`: differential compiler oracle (`rustc`/`clif`/native lanes +
     failure replay reduction) paired with `crates/mantle-rust-differential`.
   - `inference-lab`: honest execution-class taxonomy
     (`bounded_contract_harness`, `live_host_probe`, `unavailable_lab_tool`),
     non-collapsing outcomes, and hard correctness gates outside soft scores.
   - `vein`: continuous cross-repo seam-cluster ceiling enforcement in
     `workflows/mantle-100x-verify.ncl` and `benchmarks/mantle-100x/run.nu`.
   - `research-lab`, `systems-lab`, `environment-lab`: optional hypothesis
     discovery (Datalog/Egglog) and bounded fault-replay hooks gated strictly
     behind explicit `unavailable_lab_tool` non-claims whenever absent on host.

## Non-Goals

- Changing Mantle's core store format, derivation hashing, or default offline
  Cargo / unit-plan build semantics in this change.
- Introducing Python or POSIX shell multi-stage orchestrators.
- Silently substituting synthetic or cached numbers when a live host tool or
  lab binary (`compiler-lab`, `mantle-cas-http`, `research-lab`, `systems-lab`,
  `environment-lab`) is unavailable; unavailable tools MUST report an explicit
  `unavailable_lab_tool` or `unavailable_service` non-claim.
- Claiming that authoring workflows or passing a benchmark cohort proves
  self-hosting, fixed-point reproducibility, or full Cargo workspace parity.

## Success Criteria

- `.cairn/claim-units.ncl` typechecks with Nickel and matches Kiln's
  `schema_version = 1` contract so `kiln-fleet` auto-scoping resolves narrow
  concrete units for this change (`benchmarks`, `crates/mantle-rust-differential`,
  `workflows`) and existing Mantle Cairn changes.
- All 4 Lattice workflows (`workflows/mantle-{100x-verify,hillclimb,arena,factory-loop}.ncl`)
  pass `lattice import` and `lattice authority inspect`, and all `.nu` leaf
  helpers pass Nushell syntax checks.
- `nu benchmarks/mantle-100x/run.nu` executes real baseline measurements,
  verifies BLAKE3 trusted-tools digests, validates output against
  `benchmarks/mantle-100x/report-contract.ncl`, and fails closed on regressions.
- `.autoresearch/autoresearch.sh` is removed with zero `.sh` files remaining
  under `.autoresearch/` or `workflows/`.
- `cairn validate --root .` exits 0 with this change present.
