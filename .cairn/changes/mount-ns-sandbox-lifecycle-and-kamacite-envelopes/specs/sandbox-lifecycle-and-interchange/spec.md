# Private Mount-NS FUSE Sandbox Lifecycle, `noble-admit-core`, and Kamacite Envelopes

## ADDED Requirements

### Requirement: Private Mount-NS + `PR_SET_PDEATHSIG(SIGKILL)` Sandbox Lifecycle
r[mantle.sandbox_lifecycle.private_mount_ns_pdeathsig]

Mantle MUST execute every sandboxed `snix-castore` FUSE mount (`src/zero_mat_fuse.rs`, `src/bao_range_fuse.rs`, `crates/crunch-store/src/lazy_fuse.rs`, and sandboxed `src/omnibin_fuse.rs`) together with `bwrap` (`crates/crunch-build/src/`) inside an unshared private mount namespace (`CLONE_NEWNS` + `MS_REC | MS_PRIVATE`) supervised by a helper process that installs `PR_SET_PDEATHSIG(SIGKILL)` and validates `getppid()` before mounting. Terminating `mantle` with `SIGKILL` (`kill -9`) MUST cause the Linux kernel to atomically tear down every sandbox FUSE mount in `0 ms` with zero entries ever appearing in or surviving in the host mount namespace (`/proc/self/mountinfo`). Mantle MUST NOT silently fall back to mounting sandbox FUSE trees in the host mount namespace.

#### Scenario: `kill -9` on `mantle` mid-build leaves zero orphaned FUSE mounts in host `/proc/self/mountinfo`
- GIVEN an active `mantle` build running `snix-castore` FUSE + `bwrap` inside the private mount-namespace supervisor
- WHEN `SIGKILL` (`kill -9`) is delivered directly to the parent `mantle` process mid-build
- THEN the kernel delivers `SIGKILL` to the supervisor via `PR_SET_PDEATHSIG(SIGKILL)`, tears down the private mount namespace immediately, and host `/proc/self/mountinfo` contains zero orphaned `snix-castore` FUSE mounts

#### Scenario: Disabled user namespaces fails closed instead of falling back to host-namespace FUSE
- GIVEN an environment where creating the unshared private mount namespace fails (`EPERM` / disabled user namespaces)
- WHEN `mantle` attempts to start a FUSE + `bwrap` build sandbox
- THEN `mantle` fails closed with an actionable namespace diagnostic and mounts zero FUSE trees in the host mount namespace

### Requirement: `noble-admit-core` Admission for `mantle store verify-tcb` and Header-Only Parser Ban
r[mantle.tcb_admit.noble_admit_core_verify_tcb]

`mantle store verify-tcb` (`crates/crunch-store/src/ingest.rs`) and `crates/crunch-attestation-core/src/fleet_seal_gate.rs` MUST verify `.npkg` v3 Fleet Security TCB containers exclusively through `noble-admit-core::VerifiedKernelHandle` (enforcing pinned root NIST SP 800-208 LMS verification, exact `exec_text == ELF64 PF_X` binding, and live `#![no_std]` `NoStdLeanKernel` CIC replay against consumer-pinned `meaning_closure_blake3`). Custom header-only `.npkg` parsers (such as `verify_npkg_v3_ca_envelope`) MUST be deleted and statically banned across Mantle via `clippy::disallowed_methods` and Octet lint rules.

#### Scenario: `mantle store verify-tcb` rejects forged code bytes or stale `meaning_closure_blake3`
- GIVEN a `.npkg` v3 container with valid header hashes whose embedded `NLD1` proof fails `NoStdLeanKernel` replay OR binds to a mismatched `meaning_closure_blake3`
- WHEN verified via `mantle store verify-tcb`
- THEN verification fails closed before admitting the container and reports the exact `noble-admit-core` denial reason

### Requirement: Kamacite Canonical Preserves Envelopes for Action Results, Flake Replay, DAG, and Receipts
r[mantle.interchange.kamacite_preserves_envelopes]

Mantle MUST encode authoritative `mantle-action-result` (`crates/crunch-action-result-core/`, `crates/crunch-build/src/action_result.rs`, `crates/crunch-store/src/action_result.rs`), `mantle.flake-replay` (`src/debug_sandbox.rs`), `mantle dag`, and `verify-tcb` Rising-Tide receipt payloads (`crates/crunch-store/src/rising_tide_receipt.rs`) strictly as Kamacite canonical Preserves (`vein_envelope` + `kamacite-preserves-packed-canonical-v2` + `semantic-cutoff-cert-v1`) envelopes carrying mandatory non-empty `non_claims`. Verification MUST reject non-canonical Preserves bytes, unknown trailing fields, or missing `non_claims` fail-closed.

#### Scenario: Authoritative `mantle-action-result` and `mantle.flake-replay` round-trip under canonical Preserves
- GIVEN a build producing a `mantle-action-result` and `mantle.flake-replay` bundle encoded via Kamacite `vein_envelope` (`kamacite-preserves-packed-canonical-v2`) with explicit `non_claims`
- WHEN verified by `mantle` and Kamacite `semantic-cutoff-cert-v1` checks
- THEN canonical re-encoding produces byte-identical BLAKE3 digests, while any non-canonical byte sequence or omitted `non_claims` is rejected fail-closed

### Requirement: Single-Source Kamacite `MantleSealPolicy` and Symlink-Policy Parity
r[mantle.interchange.seal_policy_kamacite_parity]

`crates/crunch-attestation-core/src/fleet_seal_gate.rs`, `crates/crunch-gc-core/`, and `src/debug_sandbox.rs` MUST consume Kamacite `vein`-generated `#![no_std]` Rust domain types (`MantleSealPolicy`, `MantleGcLease`, `FlakeReplayRecord`, `MantleRemoteBuilders`) with verified schema BLAKE3 pins so `mantle_seal_verify` policy bitmasks and `SymlinkClass` wire codes match `noble-lang`'s `kernels/fleet/mantle_seal_verify.nssa` and `FleetMantleSealProof.lean` by construction.

#### Scenario: Symlink classification and seal-policy wire encoding match Kamacite schema BLAKE3 pin
- GIVEN a `DoubleBuildSealRequest` evaluated by `crates/crunch-attestation-core/src/fleet_seal_gate.rs` using Kamacite-generated `MantleSealPolicy`
- WHEN compared against the Kamacite schema BLAKE3 pin and `mantle_seal_verify.nssa` wire layout
- THEN every `SymlinkClass` code, reserved-zero bitmask check, and rejection code matches identically, and any schema digest drift fails CI at compile time

### Requirement: Locked `mantle` CLI/JSON Contract Schema Export for `onix-core`
r[mantle.cli_contract.locked_schema_export]

Mantle MUST export a locked `kamacite.cli-contract.v1` contract descriptor derived from `src/cli.rs` covering subcommands, flags (`serve daemon`, `mount omnibin`, `store gc`, `store verify-tcb`, `dag`), `b3:<64-hex>` digest grammars, and output envelope schemas, backed by a CI freshness check failing closed whenever `src/cli.rs` drifts from the locked contract consumed by `onix-core` Nickel evaluation.

#### Scenario: Undeclared `mantle` flag or malformed `b3:` digest fails contract freshness and `onix-core` eval
- GIVEN a change adding or renaming a flag on `mantle serve daemon`, `mantle mount omnibin`, or `mantle store gc` without updating the locked `kamacite.cli-contract.v1` schema (OR an `onix-core` config passing an invalid `b3:` digest)
- WHEN Mantle's CLI contract freshness test or `onix-core` Nickel evaluation executes
- THEN validation fails closed identifying the exact drifted subcommand, flag, or digest field
