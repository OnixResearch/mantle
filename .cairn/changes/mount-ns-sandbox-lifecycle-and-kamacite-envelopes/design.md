## Context

Mantle's recent hardening commits (`91e92f92d`, `1ef983843`) added a stale FUSE reaper (`src/stale_fuse_reaper.rs`), monotone action-result policy checks, and POSIX symlink containment, while `crates/crunch-attestation-core/src/fleet_seal_gate.rs` and `crates/crunch-store/src/ingest.rs` introduced `mantle store verify-tcb` and `mantle_seal_verify` policy helpers. However, four architectural weaknesses remain:

1. **Host-Namespace FUSE Mounting:** Mounting `snix-castore` FUSE in the shared host mount namespace means any abrupt termination (`kill -9`, OOM-killer) leaves an unreachable transport-endpoint-not-connected FUSE mount behind until `stale_fuse_reaper` or `mantle doctor --repair` cleans it up.
2. **Header-Only `.npkg` Verification:** `verify_npkg_v3_ca_envelope` in `crates/crunch-attestation-core/src/fleet_seal_gate.rs` checks magic bytes, header hashes, and `NPTB` table structure without running live `#![no_std]` `NoStdLeanKernel` CIC replay or verifying `exec_text == ELF64 PF_X` against a consumer-pinned `meaning_closure_blake3`.
3. **JSON Canonicalization & Hand-Maintained Seal Policy:** `mantle-action-result`, `mantle.flake-replay.v1`, `mantle dag`, and `DoubleBuildSealRequest` / `SymlinkClass` rely on independent JSON encodings and hand-mirrored wire codes rather than Kamacite canonical Preserves (`kamacite-preserves-packed-canonical-v2`) and Kamacite `vein`-generated domain types.
4. **Unverified `onix-core` CLI Coupling:** `onix-core` systemd units invoke `mantle serve daemon`, `mantle mount omnibin`, `mantle store gc`, and pass `b3:` digests without build-time contract verification against `src/cli.rs`.

## Decisions

### Decision: Private Unshared Mount Namespace (`CLONE_NEWNS` + `MS_PRIVATE`) with `PR_SET_PDEATHSIG(SIGKILL)` for All Sandbox FUSE + `bwrap` Sessions

**Choice:** Wrap every `snix-castore` FUSE + `bwrap` sandbox execution (`src/zero_mat_fuse.rs`, `src/omnibin_fuse.rs`, `src/bao_range_fuse.rs`, `crates/crunch-store/src/lazy_fuse.rs`, `crates/crunch-build/src/`) inside a dedicated sandbox launcher process that:
1. Installs `prctl(PR_SET_PDEATHSIG, SIGKILL)` immediately on startup and checks `getppid() == expected_parent_pid` to close the fork/exec race window.
2. Calls `unshare(CLONE_NEWUSER | CLONE_NEWNS)` (or `CLONE_NEWNS` when privileged) and remounts `/` with `MS_REC | MS_PRIVATE` so zero mounts ever propagate to the host mount namespace.
3. Mounts the `snix-castore` FUSE tree exclusively inside that private mount namespace, spawns `bwrap` inside the same namespace, and forwards build exit status/artifacts back over an explicit IPC channel.

When the parent `mantle` process exits normally or is terminated with `SIGKILL` (`kill -9`), the Linux kernel immediately delivers `SIGKILL` to the sandbox launcher and tears down the private mount namespace and all FUSE mounts atomically in `0 ms`, leaving zero entries in the host `/proc/self/mountinfo`. Keep `src/stale_fuse_reaper.rs` strictly for cleaning up legacy pre-upgrade mounts and verifying zero host FUSE leaks in `mantle doctor`.

**Rationale:** Relying on user-space cleanup hooks or external reapers cannot prevent orphaned FUSE mounts under `SIGKILL` or OOM-kill. Binding FUSE lifetime directly to a private kernel mount namespace + `PR_SET_PDEATHSIG(SIGKILL)` moves teardown into the Linux kernel itself, making orphaned host FUSE mounts structurally impossible.

### Decision: Adopt `noble-admit-core` (`VerifiedKernelHandle`) for `mantle store verify-tcb` and Ban Header-Only `.npkg` Parsers

**Choice:** Replace `verify_npkg_v3_ca_envelope` in `crates/crunch-attestation-core/src/fleet_seal_gate.rs` with `noble-admit-core::VerifiedKernelHandle` (and its verification-only non-mapping admission mode where execution is not requested) inside `mantle store verify-tcb` (`crates/crunch-store/src/ingest.rs`) and `mantle_seal_verify` admission. Configure `clippy::disallowed_methods` and Octet lint rules across Mantle's workspace to ban custom `.npkg` header-only parsers and raw `PROT_EXEC` mappings.

**Rationale:** Header-only parsing cannot detect a proof delta that fails `NoStdLeanKernel` CIC replay or a swapped `meaning_closure_blake3`. Sharing `noble-admit-core` with `OnixOS` and `noble-lang` guarantees identical, fail-closed cryptographic and proof-replay enforcement across every fleet host.

### Decision: Standardize `mantle-action-result`, `mantle.flake-replay`, `mantle dag`, and `mantle_seal_verify` on Kamacite Canonical Preserves (`vein_envelope` + `semantic-cutoff-cert-v1`)

**Choice:** Adopt Kamacite `vein`-generated `#![no_std]` Rust domain types (`MantleSealPolicy`, `MantleGcLease`, `FlakeReplayRecord`, `MantleRemoteBuilders`) in `crates/crunch-attestation-core/`, `crates/crunch-action-result-core/`, `crates/crunch-gc-core/`, and `src/debug_sandbox.rs`, replacing hand-coded `SymlinkClass` / wire-code duplicates with the single Kamacite schema shared with `noble-lang`'s `kernels/fleet/mantle_seal_verify.nssa` and Lean 4 `FleetMantleSealProof.lean`. Encode authoritative `mantle-action-result`, `mantle.flake-replay`, `mantle dag`, Rising-Tide verify-tcb receipts (`crates/crunch-store/src/rising_tide_receipt.rs`), and `mantle_seal_verify` policy envelopes strictly as canonical `kamacite-preserves-packed-canonical-v2` (`vein_envelope` + `semantic-cutoff-cert-v1`) payloads carrying mandatory explicit `non_claims`, retaining derived `--json` output strictly for human/CLI compatibility.

**Rationale:** Eliminates JSON canonicalization ambiguity across signed action results and replay bundles, prevents `SymlinkClass` or policy-bitmask drift between Mantle Rust code and `noble-lang` proved kernels, and plugs Mantle build artifacts directly into Kamacite's semantic early-cutoff verification pipeline.

### Decision: Export Locked `mantle` CLI/JSON Contract Schema for Compile-Time `onix-core` Checking

**Choice:** Generate and lock a `kamacite.cli-contract.v1` descriptor directly from `src/cli.rs` (covering `serve daemon`, `mount omnibin`, `store gc`, `store verify-tcb`, `dag`, `debug`, and exact `b3:<64-hex>` digest formats) with a CI freshness test failing whenever `src/cli.rs` changes a flag, subcommand, or digest grammar without updating the locked contract.

**Rationale:** Allows `onix-core` Nickel evaluation to catch invalid `mantle` flags or wrong digest prefixes in milliseconds at build time before any host activation.

## Risks / Trade-offs

- **User-Namespace Availability on Restricted Kernels:** `unshare(CLONE_NEWUSER | CLONE_NEWNS)` requires unprivileged user namespaces (which `bwrap` already requires on Linux). Mitigation: reuse the exact existing `bwrap` user-namespace preflight diagnostics in `src/errors.rs` and `src/operator_diagnostics.rs`, failing closed with actionable `sysctl` remediation if user namespaces are disabled rather than silently falling back to host-namespace FUSE mounts.
- **Persistent Operator-Facing Mounts (`mantle mount omnibin`):** Interactive operator mounts intentionally live in the caller's mount namespace until explicitly unmounted. Mitigation: clearly distinguish ephemeral build/test sandboxes (`zero_mat_fuse`, `bao_range_fuse`, `lazy_fuse` + `bwrap`, which MUST run in private mount namespaces with `PR_SET_PDEATHSIG(SIGKILL)`) from explicit foreground operator `mount omnibin` sessions, while ensuring `mount omnibin --ephemeral` / sandboxed execution also uses private mount namespaces.
- **Transitioning Existing Stored JSON Action Results & Flake-Replay Bundles:** Existing caches may contain legacy JSON `mantle.flake-replay.v1` or `mantle-action-result` files. Mitigation: make canonical Preserves (`kamacite-preserves-packed-canonical-v2`) the sole authoritative signing/verification format, support explicit deterministic conversion via `kamacite-validate migrate-preserves`, and reject unsigned or non-canonical bytes fail-closed.
