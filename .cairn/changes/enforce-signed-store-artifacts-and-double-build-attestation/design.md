# Design: Enforce signed store artifacts and double-build attestation

## Context

Mantle's store and CAS subsystems already compute BLAKE3 and Bao digests and
carry foundational Ed25519 and quorum attestation primitives, but enforcement is
incomplete across four critical boundaries:

1. **Store ingest and archive transport**: `crates/crunch-store/src/ingest.rs`
   accepts an optional `signing_key` in `AddPathRequest`, yet `src/cli.rs`
   (`StoreAction::AddPath`) exposes no signing-key flag and does not require
   build-authority signing of canonical `PathInfo` + BLAKE3/Bao root digest.
   Meanwhile `crates/crunch-store/src/archive.rs`, `StoreAction::Pull`,
   `crates/crunch-store/src/nix_grpc_server.rs` (which currently derives
   `trust_unsigned: self.config.trusted_public_keys.is_empty()`), and
   `crates/crunch-rust-cache/src/cas_server.rs` (`mantle-cas-http`) still allow
   unsigned admission or `--trust-unsigned` without a production-profile gate.
2. **Operational continuity during key rotation and emergency recovery**:
   Enforcing fail-closed signatures everywhere without a dual-key trust overlap
   window (`old_key + new_key`) and a strictly local, audit-logged break-glass
   path risks locking operators out of local store recovery during key rollover
   or offline console rescue.
3. **Hermetic TCB reproducibility**: `crates/crunch-attestation-core` defines
   `BuilderBuildReceipt`, `evaluate_quorum`, `IndependentAgreementReport`, and
   `WitnessAttestation`, and `crates/crunch-build` drives bubblewrap sandboxes,
   but there is no dedicated `DoubleBuildAttestation` artifact or admission
   gate verifying byte-identical BLAKE3 outputs across two independent hosts in
   network-isolated bubblewrap/microVM sandboxes for the six TCB binaries
   (`aspen`, `aspen-vault`, `kiln`, `mantle`, `onix`, `tile-daemon`).
4. **CAS transport authentication**: `mantle cas-serve` binds an
   unauthenticated HTTP TCP listener (`mantle-cas-http`) on loopback or
   Tailscale alongside an optional `/onix/mantle-cas/1` QUIC listener, exposing
   local and LAN CAS operations to unauthenticated callers.

## Approach Review

| Area | Option | Disposition | Rationale |
| --- | --- | --- | --- |
| Store signing payload | Nix narinfo SHA-256 fingerprint only | Rejected | Omits BLAKE3/Bao root digest used by Mantle CAS and Iroh streaming |
| Store signing payload | Canonical `PathInfo` + BLAKE3/Bao root digest Ed25519 signature (domain-separated) | Selected | Binds store path, references, NAR size/SHA-256, CA metadata, and Bao root under one verifiable signature |
| Emergency recovery | Keep `--trust-unsigned` in production | Rejected | Allows accidental or malicious remote unsigned pulls/imports |
| Emergency recovery | Ban `--trust-unsigned` in production; add `--break-glass-unsigned-local-only` + dual-key overlap | Selected | Eliminates remote unsigned bypass while preventing local console or key-rollover lockout |
| TCB attestation | Single-host build receipt with witness post-check | Rejected | Cannot satisfy SLSA 4+ two-party independent hermetic reproduction |
| TCB attestation | Two independent hosts in network-isolated bubblewrap/microVM sandboxes -> signed `DoubleBuildAttestation` | Selected | Fails closed unless two distinct hosts and keys produce byte-identical BLAKE3 outputs |
| Local/fleet CAS | Unauthenticated loopback/Tailscale HTTP (`mantle-cas-http`) | Rejected | Vulnerable to same-host UID cross-talk and unauthenticated LAN callers |
| Local/fleet CAS | Local UDS (`SO_PEERCRED`) + mutual-Ed25519 Aspen `IrohPeerMesh` (`molten/mesh-pool/2`) | Selected | Kernel-enforced peer identity locally; mutual cryptographic identity across the fleet |

## Architecture and Component Ownership

### 1. Canonical Store Artifact Signing and Fail-Closed Verification

- **Pure core** (`crates/crunch-attestation-core` and pure admission helpers in
  `crates/crunch-store`):
  - Define domain-separated canonical signing bytes
    (`mantle.store-artifact-signature.v1`) binding: logical store prefix,
    store path, sorted references, `nar_size`, `nar_sha256`, `blake3_digest`,
    `bao_root_digest`, optional `deriver`, and optional `ca` identity.
  - Define a `TrustProfile` (`Production` vs `DevelopmentTest`) and a pure
    `SignatureAdmissionPolicy` evaluator returning typed denials
    (`TrustUnsignedBannedInProduction`, `EmptyTrustedKeySet`,
    `MissingSignature`, `UnknownKeyId`, `KeyExpiredOrRevoked`,
    `SignatureMismatch`, `BaoRootDigestMismatch`, `BreakGlassRemoteForbidden`).
  - Maintain a `DualKeyTrustSet` supporting an active key plus an explicit
    rollover window (`old_key` + `new_key` with `not_before_unix_s`,
    `not_after_unix_s`, and `revoked_key_ids`) so overlap verification is pure,
    deterministic, and bounded.
- **Shell adapters**:
  - `mantle store add-path` (`src/cli.rs`, `crates/crunch-store/src/ingest.rs`):
    compute `nar_sha256`, `nar_blake3`, and `bao_root` in one bounded pass,
    accept `--signing-key <path>` (or configured build-authority signer), and
    require a valid Ed25519 signature in production profiles before persisting
    `PathInfo`.
  - `mantle store archive export` / `import` (`crates/crunch-store/src/archive.rs`):
    preserve both Nix-compatible signatures and the canonical
    `PathInfo` + BLAKE3/Bao signature record in archive metadata; reject
    unsigned records and `--trust-unsigned` in production profiles before
    ingesting payload bytes.
  - `mantle store pull`, `mantle store serve-grpc`, and `mantle-cas-http`:
    remove implicit empty-keyset fail-open (`trusted_public_keys.is_empty()`
    MUST deny, never fall back to `trust_unsigned: true`), reject
    `--trust-unsigned` in production profiles, and verify canonical Ed25519
    signatures + BLAKE3/Bao roots fail-closed.

### 2. Anti-Lockout Break-Glass Local Override & Dual-Key Rollover

- **`--break-glass-unsigned-local-only`**:
  - Accepted only when the input source is a verified local filesystem path
    (or local stdin pipe for offline archive recovery) and MUST reject any
    remote transport (`http://`, `https://`, `s3://`, `grpc://`, Iroh peer
    IDs, or fleet peer manifests) before reading any bytes.
  - Every invocation MUST append a structured JSONL audit record (timestamp,
    invoking UID/PID, operator reason if provided, local input path, store
    path(s), BLAKE3 digest(s), and `authority = "break-glass-unsigned-local"`)
    to the tamper-evident local audit log before completing admission; audit
    write failure fails closed.
  - Paths admitted via break-glass MUST be tagged as locally recovered unsigned
    artifacts so they are never silently re-exported or advertised as
    build-authority-signed artifacts.
- **Dual-Key Rotation Overlap Window**:
  - Trusted-key manifests accept both `old_key` and `new_key` simultaneously
    during an operator-configured overlap window.
  - Signing switches to `new_key` once all fleet verifiers carry
    `{old_key, new_key}`; once historical artifacts are re-signed or drained
    and the overlap window ends (or `old_key` is revoked), `old_key` fails
    closed without ever requiring an unsigned fallback.

### 3. Hermetic Reproducible Double-Build Attestation (SLSA 4+)

- **Pure core** (`crates/crunch-attestation-core/src/double_build.rs`):
  - Define `DoubleBuildAttestationV1` (`mantle.double-build-attestation.v1`)
    extending the existing `quorum.rs` / `release.rs` vocabulary.
  - Enumerate the mandatory critical TCB binary target set:
    `aspen`, `aspen-vault`, `kiln`, `mantle`, `onix`, `tile-daemon`.
  - Require two independent `HostBuildEvidence` records with:
    - distinct `HostId` values and distinct Ed25519 builder verifying keys,
    - identical pinned source revision and derivation/input digest,
    - explicit sandbox hermeticity claims (`network_isolated: true`,
      `sandbox_kind: Bubblewrap | MicroVm`, fixed locale/epoch/path
      normalization),
    - byte-identical output `blake3_digest` (and `bao_root_digest` + output
      size).
  - Pure verifier `evaluate_double_build(...)` emits a signed
    `DoubleBuildAttestationV1` ONLY when all invariants hold; any single-bit
    BLAKE3 mismatch, duplicate host or key, missing network-isolation flag, or
    invalid per-host signature returns a typed `DoubleBuildError` and emits no
    attestation.
- **Shell runner** (`crates/crunch-build`, `crates/crunch-attestation`):
  - Orchestrate independent sandboxed builds across 2 hosts, collect signed
    per-host build receipts, verify byte-identity in the pure core, and write
    the co-signed `DoubleBuildAttestationV1` sidecar bound to the release
    store path.

### 4. Authenticated Local and Fleet CAS Transport

- **Local `mantle-cas` UDS + `SO_PEERCRED`** (`crates/crunch-rust-cache`):
  - Support `--unix-socket <path>` with `0660`/`0600` private permissions and
    kernel `SO_PEERCRED` inspection (`uid`, `gid`, `pid`) on every accepted
    connection.
  - Pure peer authorization policy checks caller UID/GID allowlists (and
    optional read-only vs read-write role split) before dispatching `GET`/`PUT`
    or Bao range requests; unauthorized peers are closed immediately with an
    audit log entry.
- **Fleet CAS over Aspen `IrohPeerMesh` (`molten/mesh-pool/2`)**
  (`crates/crunch-rust-cache/src/cas_iroh.rs`,
  `crates/mantle-iroh-mesh/src/store_mesh.rs`):
  - Authenticate LAN and fleet CAS transfers mutually via Ed25519 peer
    identities over ALPN `molten/mesh-pool/2` using pinned fleet peer
    allowlists (Aspen `IrohPeerMesh`), verifying Bao proofs on streamed chunks.
  - In production profiles, disallow binding unauthenticated loopback or LAN
    `mantle-cas-http` TCP listeners; require local UDS (`SO_PEERCRED`) and/or
    mutual-Ed25519 `molten/mesh-pool/2`.

## Decisions

### Decision: Ban `--trust-unsigned` in production profiles while preserving local-only break-glass

**Choice:** Production profiles unconditionally reject `--trust-unsigned` and
empty trusted-key configurations across `store archive import`, `store pull`,
`store serve-grpc`, and `mantle-cas-http`. Emergency unsigned admission is
permitted only through `--break-glass-unsigned-local-only`, which refuses all
remote transports and requires a successful tamper-evident local audit write.

**Rationale:** Keeping `--trust-unsigned` available in production creates an
easy bypass for remote substitution and mirror poisoning. Separating remote
transport from offline local recovery preserves anti-lockout resilience without
compromising network trust boundaries.

### Decision: Sign canonical `PathInfo` + BLAKE3/Bao root digest alongside Nix compatibility metadata

**Choice:** Domain-separate Mantle's build-authority Ed25519 signature
(`mantle.store-artifact-signature.v1`) over canonical `PathInfo` plus both
`nar_sha256` and BLAKE3/Bao root digests, while preserving existing Nix
narinfo signatures for backward compatibility with Nix consumers.

**Rationale:** Mantle's CAS, Iroh mesh, and archive streaming verify content
via BLAKE3 and Bao trees. Signing only SHA-256 NAR fingerprints leaves Bao
outboard roots unbound; signing both binds every Mantle and Nix transport path
to one cryptographic root of trust.

### Decision: Require two distinct hosts and network-isolated sandboxes for `DoubleBuildAttestation`

**Choice:** `DoubleBuildAttestationV1` requires two distinct `HostId`s, two
distinct Ed25519 builder keys, explicit bubblewrap or microVM network
isolation, and exact BLAKE3 byte-identity across all six TCB binaries
(`aspen`, `aspen-vault`, `kiln`, `mantle`, `onix`, `tile-daemon`).

**Rationale:** Re-running a build twice on the same host or key does not detect
host compromise or host-specific build contamination. Enforcing host and key
distinctness in the pure core prevents accidental single-host self-attestation.

### Decision: Replace unauthenticated HTTP CAS with `SO_PEERCRED` UDS locally and `molten/mesh-pool/2` on the fleet

**Choice:** Local `mantle-cas` binds a Unix domain socket enforcing
`SO_PEERCRED` UID/GID policy, while LAN/fleet transfers use mutual-Ed25519
Aspen `IrohPeerMesh` (`molten/mesh-pool/2`). Plain HTTP CAS is restricted to
explicit non-production dev/test profiles.

**Rationale:** Loopback TCP provides no kernel-enforced caller UID identity,
and LAN/Tailscale HTTP lacks mutual peer authentication. Combining
`SO_PEERCRED` locally with `molten/mesh-pool/2` across hosts closes both
exposures with zero ambient bearer tokens.

## Risks / Trade-offs

- **Key-rollover coordination**: If operators expire `old_key` before all fleet
  nodes receive `new_key`, pulls will fail closed. Mitigated by requiring an
  explicit dual-key overlap window and pre-cutover fleet verification check.
- **Reproducibility nondeterminism in TCB builds**: Embedded timestamps,
  hostnames, absolute build paths, or linker ordering in any of the six TCB
  binaries will cause `DoubleBuildAttestation` to fail closed. Mitigated by
  fixing toolchain/env normalization inside the hermetic sandbox and surfacing
  structured diff diagnostics on digest mismatch.
- **`SO_PEERCRED` portability boundary**: `SO_PEERCRED` is Linux/Unix-specific;
  pure authorization logic stays platform-neutral in core crates while socket
  credential extraction is isolated behind a narrow `#[cfg(unix)]` shell
  adapter (matching Mantle's existing `crates/crunch-rust-cache` pattern) and
  non-Unix targets fail closed rather than bypassing caller identity checks.
- **Legacy HTTP CAS consumers**: Existing scripts targeting `mantle-cas-http`
  on `:7780` must migrate to the UDS socket or `molten/mesh-pool/2` before
  enabling the production profile; mitigated by phased rollout and explicit
  profile gating.
