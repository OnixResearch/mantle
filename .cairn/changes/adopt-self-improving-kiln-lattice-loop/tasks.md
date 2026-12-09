# Tasks: Adopt self-improving Kiln + Lattice + Labs loop

Implementation and verification tasks for Mantle's self-improving Kiln + Lattice
+ Labs control loop. Check off tasks only after captured command evidence passes.

## Phase 1: Claim Fencing & Legacy Hygiene

- [ ] [task:L1][serial] Add `.cairn/claim-units.ncl` matching Kiln's `schema_version = 1` contract for Mantle's 78 `crates/*`, `src`, `workflows`, `benchmarks`, `adr`, `docs`, and `.cairn/changes/*`, with `generated` and `shared_append` lists; verify with `nickel export .cairn/claim-units.ncl`. r[self_improving_loop.narrow_claim_fencing]
- [ ] [task:L2][after:L1][parallel] Retire tracked legacy POSIX/Python `.autoresearch/autoresearch.sh`, record explicit supersession pointing to `workflows/mantle-hillclimb.ncl` in `.autoresearch/autoresearch.md`, and add concise workflow/manifest pointers to `AGENTS.md` without removing any safety, evidence, Rising-Tide, or Lattice-First mandates. r[self_improving_loop.lattice_workflows]

## Phase 2: Trusted Benchmark Cohort & Lattice Workflows

- [ ] [task:L3][after:L1][parallel] Author `benchmarks/mantle-100x/` (`contract.ncl`, `cohort.ncl`, `report-contract.ncl`, `run.nu`) with BLAKE3 trusted-tools pinning, real cold/warm `mantle build` (`local_hit` + identical `nar_sha256`), `mantle eval`, `mantle doctor`, `vein` seam count, and honest `unavailable_lab_tool` reporting for optional `compiler-lab` / `mantle-cas-http` probes; calibrate ceilings from real baseline execution. r[self_improving_loop.trusted_benchmark_ratchet]
- [ ] [task:L4][after:L1][parallel] Author the 4 typed Lattice Nickel workflows (`workflows/mantle-100x-verify.ncl`, `workflows/mantle-hillclimb.ncl`, `workflows/mantle-arena.ncl`, `workflows/mantle-factory-loop.ncl`), atomic Nushell leaf scripts (`workflows/scripts/*.nu`), and worker prompts (`workflows/prompts/*.md`) with zero `.sh` or `.py` files. r[self_improving_loop.lattice_workflows] r[self_improving_loop.wave1_routing]

## Phase 3: Positive & Negative Verification Gates

- [ ] [task:L5][after:L3][after:L4][parallel] Validate all 4 Lattice workflows with `lattice import` and `lattice authority inspect`, syntax-check all `workflows/scripts/*.nu` and `benchmarks/mantle-100x/run.nu`, and verify `benchmarks/mantle-100x/run.nu` fails closed on tampered digests, ratchet regressions, or mismatched `nar_sha256`. r[self_improving_loop.lattice_workflows] r[self_improving_loop.trusted_benchmark_ratchet]
- [ ] [task:L6][after:L2][after:L3][parallel] Run `vein` cross-repo seam audit across `mantle`, `kiln`, `lattice`, `compiler-lab`, and `inference-lab`, verify `crates/mantle-rust-differential` tests and Clippy `-D warnings` with `--locked`, and verify negative-control handling when an optional lab binary is absent (`unavailable_lab_tool`). r[self_improving_loop.rising_tide_seams] r[self_improving_loop.trusted_benchmark_ratchet]
- [ ] [task:L7][after:L5][after:L6][serial] Run `cairn validate --root .` and verify `.cairn/changes/adopt-self-improving-kiln-lattice-loop/` passes all structural Cairn checks and resolves narrow units (`workflows`, `benchmarks`, `crates/mantle-rust-differential`) via Kiln's auto-scoper. r[self_improving_loop.narrow_claim_fencing]

## Phase 4: Wave-1 Autonomous Execution & Rising-Tide Follow-ups

- [ ] [task:L8][after:L7][serial] Dispatch Mantle's 4 Wave-1 highest-ROI targets (`run-cargo-build-scripts-as-plan-units`, `pipeline-rust-interface-readiness`, `reuse-warm-rust-workspaces`, `distribute-rust-compilation-units`) through `workflows/mantle-factory-loop.ncl` and record real `decisions.tsv`, `mneme` negative-memory, and `kiln.failure-trace.v1` evidence. r[self_improving_loop.wave1_routing]
- [ ] [task:L9][after:L7][parallel] Open narrow upstream Rising-Tide changes for the top 3 Vein seams: shared `#![no_std]` digest/BLAKE3 framing (`b95f0692d3fabfc9`), `kiln-adapter-mantle` direct dependency on `mantle-build-contract` (`2f4f5d4763c3ffd8`), and shared bounded-token/path-containment/UTF-8 truncation helpers (`247b889057f0c5cc`). r[self_improving_loop.rising_tide_seams]
