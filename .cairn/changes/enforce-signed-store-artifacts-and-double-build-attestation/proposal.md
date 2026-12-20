# Proposal: Enforce signed store artifacts and double-build attestation

## Why

Mantle's store ingestion, offline archive transport, binary-cache pulls, and
fleet CAS server currently leave critical supply-chain verification boundaries
optional or unauthenticated:

- `mantle store add-path` (`src/cli.rs`, `crates/crunch-store/src/ingest.rs`)
  ingests local trees into the content-addressed store without exposing or
  requiring an Ed25519 build-authority signing key covering canonical `PathInfo`
  plus the BLAKE3/Bao root digest.
- `mantle store archive export`, `mantle store archive import`,
  `mantle store pull`, and `mantle-cas-http` (`crates/crunch-store/src/archive.rs`,
  `crates/crunch-store/src/nix_grpc_server.rs`,
  `crates/crunch-rust-cache/src/cas_server.rs`) still allow `--trust-unsigned`
  (or implicit empty-keyset fallback) in production paths, allowing an attacker
  or misconfigured mirror to inject unverified store artifacts.
- Hardening signature checks without an explicit recovery and key-rotation
  mechanism risks self-inflicted operational lockout during Ed25519 key
  rollover or offline console recovery.
- Critical Trusted Computing Base (TCB) binaries (`aspen`, `aspen-vault`,
  `kiln`, `mantle`, `onix`, `tile-daemon`) lack an enforced SLSA 4+ hermetic
  reproducible double-build attestation gate proving byte-identical BLAKE3
  outputs across two independent hosts in network-isolated sandboxes.
- Local and LAN `mantle-cas` transfers rely on unauthenticated HTTP listeners
  (`mantle-cas-http` on loopback/Tailscale TCP), leaving local same-host users
  and unauthenticated LAN callers able to read or poison CAS state.

## What Changes

- **Ed25519 Build-Authority Signing on Store Ingest and Archive Transport**:
  require every store path ingested via `mantle store add-path` or exported via
  `mantle store archive export` in production profiles to carry an Ed25519
  signature over canonical `PathInfo` plus its BLAKE3/Bao root digest.
  r[mantle.signed_store_artifacts.build_authority_signing]
- **Fail-Closed Production Verification and `--trust-unsigned` Ban**:
  enforce fail-closed trusted-key verification across
  `mantle store archive import`, `mantle store pull`, `mantle store serve-grpc`,
  and `mantle-cas-http`, explicitly banning `--trust-unsigned` and empty-keyset
  fail-open fallbacks in production profiles.
  r[mantle.signed_store_artifacts.production_fail_closed]
- **Anti-Lockout Break-Glass Local Override**:
  introduce an explicit, local-file-only, audit-logged emergency flag
  `--break-glass-unsigned-local-only` that strictly refuses all remote
  HTTP/HTTPS/S3/gRPC/Iroh peers and writes a tamper-evident audit entry so
  offline console recovery never locks out local store repair while preventing
  remote unsigned admission.
  r[mantle.signed_store_artifacts.break_glass_local_override]
- **Dual-Key Rotation Overlap Window**:
  support a declarative dual-key trust window (`old_key + new_key` both trusted
  during rollover) with explicit activation/expiry bounds and deterministic
  cutover so Ed25519 signing-key rotation never causes fleet-wide artifact
  rejection or lockout.
  r[mantle.signed_store_artifacts.dual_key_rotation_window]
- **Hermetic Reproducible Double-Build Attestation (SLSA 4+)**:
  execute builds of the six critical TCB binaries (`aspen`, `aspen-vault`,
  `kiln`, `mantle`, `onix`, `tile-daemon`) inside network-isolated
  bubblewrap/microVM sandboxes on two independent hosts (distinct `HostId` and
  distinct signing keys), emitting a signed `DoubleBuildAttestation` only when
  both hosts produce byte-identical BLAKE3 outputs.
  r[mantle.double_build_attestation.hermetic_sandbox_isolation]
  r[mantle.double_build_attestation.byte_identical_emission]
- **Authenticated Local and Fleet CAS Transport**:
  add `SO_PEERCRED`-authenticated Unix domain socket binding for local
  `mantle-cas` alongside mutual-Ed25519 Aspen `IrohPeerMesh`
  (`molten/mesh-pool/2`) for LAN/fleet CAS transfers, eliminating
  unauthenticated loopback and LAN HTTP CAS exposure in production profiles.
  r[mantle.cas_transport_auth.local_uds_peercred]
  r[mantle.cas_transport_auth.iroh_peer_mesh_fleet]

## Impact

- **Immediate consumers**: `mantle` store CLI (`store add-path`,
  `store archive export/import`, `store pull`, `store serve-grpc`),
  `mantle-cas` (`cas-serve`, `cas-fetch`, `cas-push`, `serve mesh`), and Onix
  release pipelines building the critical TCB binary cohort.
- **Affected crates and files**:
  - `crates/crunch-store/src/ingest.rs`, `crates/crunch-store/src/archive.rs`,
    `crates/crunch-store/src/nix_cache_server.rs`,
    `crates/crunch-store/src/nix_grpc_server.rs`,
    `crates/crunch-store/src/capability.rs`
  - `crates/crunch-attestation-core/src/quorum.rs`,
    `crates/crunch-attestation-core/src/release.rs`,
    `crates/crunch-attestation-core/src/double_build.rs` (new),
    `crates/crunch-attestation/src/`
  - `crates/crunch-build/src/orchestrate.rs`,
    `crates/crunch-rust-cache/src/cas_server.rs`,
    `crates/crunch-rust-cache/src/cas_iroh.rs`,
    `crates/mantle-iroh-mesh/src/store_mesh.rs`
  - `src/cli.rs`, `src/build_plan.rs`, `src/self_build.rs`,
    `src/rust_cache_fleet.rs`
- **Affected specs**: delta updates to `store-transports` and
  `release-provenance`, plus a new `cas-transport-auth` capability spec.
- **Compatibility**: development/test profiles retain bounded explicit opt-ins;
  production profiles fail closed when `--trust-unsigned` or unauthenticated
  HTTP CAS is requested, while `--break-glass-unsigned-local-only` and dual-key
  rollover preserve zero-lockout recovery and smooth key rotation.
- **Testing**: unit and property tests for canonical signing payloads,
  dual-key overlap windows, break-glass remote-peer refusal, double-build
  byte-identity verification, `SO_PEERCRED` socket peer rejection, mutual
  Ed25519 `molten/mesh-pool/2` handshake verification, and end-to-end CLI
  positive/negative fixtures.

## Scope

This change defines the canonical signing contract for store paths and archives,
the production `--trust-unsigned` ban, the local-only audit-logged break-glass
override, dual-key trust-store rollover, the SLSA 4+ `DoubleBuildAttestation`
schema and verification gate for the six critical TCB binaries, and the
`SO_PEERCRED` UDS plus mutual-Ed25519 `IrohPeerMesh` (`molten/mesh-pool/2`) CAS
transport boundary.

## Out of Scope

- Replacing Nix narinfo compatibility signatures in external public mirrors
  outside Mantle's own build-authority keyset.
- Hardware HSM or TPM key-custody daemon implementation (owned by `aspen-vault`;
  Mantle consumes signing interfaces and public-key manifests).
- Generalizing double-build attestation to non-TCB leaf packages before the six
  critical TCB binaries pass end-to-end verification.
- Changing underlying BLAKE3/Bao hash algorithms or `mantle-store-archive-v1`
  frame framing beyond additive versioned signature/attestation metadata.

## Success Criteria

- `mantle store add-path` and `mantle store archive export` emit verifiable
  Ed25519 signatures over canonical `PathInfo` + BLAKE3/Bao root digest.
- `mantle store archive import`, `mantle store pull`, `mantle store serve-grpc`,
  and `mantle-cas-http` reject unsigned artifacts and reject `--trust-unsigned`
  in production profiles with deterministic typed denials.
- `--break-glass-unsigned-local-only` permits local-file recovery while writing
  an audit record and unconditionally rejecting any remote URL, HTTP, S3, gRPC,
  or Iroh peer source.
- During a configured dual-key rotation window, artifacts signed by either
  `old_key` or `new_key` verify cleanly; after expiry/revocation, `old_key`
  signatures fail closed.
- `DoubleBuildAttestation` is emitted for `aspen`, `aspen-vault`, `kiln`,
  `mantle`, `onix`, and `tile-daemon` only when two distinct hosts running
  network-isolated sandboxes produce byte-identical BLAKE3 digests, and fails
  closed on any single-bit mismatch or host reuse.
- Local `mantle-cas` authenticates callers over a `SO_PEERCRED` Unix domain
  socket and fleet CAS transfers authenticate mutually over Aspen `IrohPeerMesh`
  (`molten/mesh-pool/2`), with unauthenticated loopback/LAN HTTP CAS disabled
  in production profiles.
