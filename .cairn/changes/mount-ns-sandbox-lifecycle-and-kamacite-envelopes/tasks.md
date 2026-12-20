# Tasks: Private Mount-NS Sandbox Lifecycle, `noble-admit-core`, and Kamacite Envelopes

## Phase 1: Private Mount-NS + `PR_SET_PDEATHSIG(SIGKILL)` Sandbox Lifecycle

- [ ] [serial] T1.1 Implement a private mount-namespace (`CLONE_NEWNS` + `MS_REC | MS_PRIVATE`) sandbox supervisor installing `PR_SET_PDEATHSIG(SIGKILL)` (with `getppid()` race check) before mounting `snix-castore` FUSE and launching `bwrap` across `src/zero_mat_fuse.rs`, `src/bao_range_fuse.rs`, `crates/crunch-store/src/lazy_fuse.rs`, and `crates/crunch-build/src/`. r[mantle.sandbox_lifecycle.private_mount_ns_pdeathsig]
- [ ] [serial] T1.2 Wire `src/omnibin_fuse.rs` sandboxed execution paths to use the private mount-namespace supervisor and scope `src/stale_fuse_reaper.rs` + `src/operator_diagnostics.rs` strictly to legacy recovery and zero-leak verification, rejecting any silent fallback to host-namespace sandbox FUSE mounts. r[mantle.sandbox_lifecycle.private_mount_ns_pdeathsig]
- [ ] [parallel] T1.3 Add `SIGKILL` (`kill -9`) fault-injection integration tests proving that killing `mantle` mid-build triggers immediate `0 ms` kernel teardown with zero surviving `snix-castore` FUSE entries in host `/proc/self/mountinfo`. r[mantle.sandbox_lifecycle.private_mount_ns_pdeathsig]

## Phase 2: `noble-admit-core` Adoption & Ban on Header-Only `.npkg` Parsers

- [ ] [serial] T2.1 Replace `verify_npkg_v3_ca_envelope` in `crates/crunch-attestation-core/src/fleet_seal_gate.rs` and wire `mantle store verify-tcb` (`crates/crunch-store/src/ingest.rs`) through `noble-admit-core::VerifiedKernelHandle` with pinned root LMS verification, exact `ELF64 PF_X` binding, and live `NoStdLeanKernel` CIC replay against pinned `meaning_closure_blake3`. r[mantle.tcb_admit.noble_admit_core_verify_tcb]
- [ ] [serial] T2.2 Add workspace `clippy::disallowed_methods` and Octet lint rules banning custom `.npkg` header-only parsers and raw `PROT_EXEC` mappings, plus negative tests rejecting tampered code bytes, `.unpkg`, legacy v1/v2, `DEV_CI_LMS_PUBKEY_BLAKE3`, and stale `meaning_closure_blake3`. r[mantle.tcb_admit.noble_admit_core_verify_tcb]

## Phase 3: Kamacite Canonical Preserves Envelopes & Policy Parity

- [ ] [serial] T3.1 Adopt Kamacite `vein`-generated `#![no_std]` Rust domain types (`MantleSealPolicy`, `MantleGcLease`, `FlakeReplayRecord`, `MantleRemoteBuilders`) across `crates/crunch-attestation-core/src/fleet_seal_gate.rs`, `crates/crunch-gc-core/`, and `src/debug_sandbox.rs`, eliminating hand-maintained `SymlinkClass` and wire-code duplicates. r[mantle.interchange.seal_policy_kamacite_parity]
- [ ] [serial] T3.2 Encode authoritative `mantle-action-result` (`crates/crunch-action-result-core/`, `crates/crunch-build/src/action_result.rs`, `crates/crunch-store/src/action_result.rs`), `mantle.flake-replay` (`src/debug_sandbox.rs`), `mantle dag`, `mantle_seal_verify` policy, and Rising-Tide receipts (`crates/crunch-store/src/rising_tide_receipt.rs`) as canonical Kamacite Preserves (`vein_envelope` + `kamacite-preserves-packed-canonical-v2` + `semantic-cutoff-cert-v1`) envelopes carrying mandatory explicit `non_claims`. r[mantle.interchange.kamacite_preserves_envelopes] r[mantle.interchange.seal_policy_kamacite_parity]
- [ ] [parallel] T3.3 Add canonical Preserves round-trip, non-canonical byte rejection, empty-`non_claims` rejection, and `SymlinkClass` / `MantleSealPolicy` cross-schema parity tests. r[mantle.interchange.kamacite_preserves_envelopes] r[mantle.interchange.seal_policy_kamacite_parity]

## Phase 4: Locked `mantle` CLI/JSON Contract Schema Export & Gate Closeout

- [ ] [serial] T4.1 Generate and lock the `kamacite.cli-contract.v1` schema from `src/cli.rs` covering `serve daemon`, `mount omnibin`, `store gc`, `store verify-tcb`, `dag`, and `b3:` digest formats, adding a CI freshness gate failing on undeclared CLI flag or digest grammar drift. r[mantle.cli_contract.locked_schema_export]
- [ ] [serial] T4.2 Run `cairn validate --root .`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, workspace unit/integration/SIGKILL tests, Octet lint audit, and `nix flake check --offline`. r[mantle.sandbox_lifecycle.private_mount_ns_pdeathsig] r[mantle.tcb_admit.noble_admit_core_verify_tcb] r[mantle.interchange.kamacite_preserves_envelopes] r[mantle.interchange.seal_policy_kamacite_parity] r[mantle.cli_contract.locked_schema_export]
