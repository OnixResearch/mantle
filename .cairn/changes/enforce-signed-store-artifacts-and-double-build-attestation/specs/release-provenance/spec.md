# Release Provenance Double-Build Attestation Delta

## ADDED Requirements

### Requirement: Critical TCB binaries execute in network-isolated sandboxes across two independent hosts

r[mantle.double_build_attestation.hermetic_sandbox_isolation] Mantle MUST build
each critical TCB binary (`aspen`, `aspen-vault`, `kiln`, `mantle`, `onix`,
`tile-daemon`) inside a network-isolated bubblewrap or microVM sandbox on two
independent hosts with distinct `HostId` identities and distinct Ed25519
builder signing keys over the same pinned source revision and derivation input
digest.

#### Scenario: Two distinct hermetic hosts submit valid build evidence

- **GIVEN** two independent hosts (`host-a` and `host-b`) with distinct
  `HostId` values and distinct Ed25519 builder keys each execute a build of a
  TCB target (`aspen`, `aspen-vault`, `kiln`, `mantle`, `onix`, or
  `tile-daemon`) in a network-isolated bubblewrap or microVM sandbox over the
  same pinned source commit and derivation digest
- **WHEN** Mantle collects both signed `HostBuildEvidence` receipts
- **THEN** both receipts MUST pass host-distinctness, key-distinctness,
  network-isolation, and pinned-input validation.

#### Scenario: Same-host reuse or non-isolated sandbox fails closed

- **GIVEN** two build receipts that share the same `HostId`, share the same
  Ed25519 verifying key, differ in pinned source/derivation digest, or omit
  network-isolated bubblewrap/microVM sandbox proof
- **WHEN** Mantle evaluates double-build admission
- **THEN** evaluation MUST fail closed with a typed `DoubleBuildError` and MUST
  NOT emit a `DoubleBuildAttestation`.

### Requirement: Signed DoubleBuildAttestation (SLSA 4+) is emitted only on byte-identical BLAKE3 outputs

r[mantle.double_build_attestation.byte_identical_emission] Mantle MUST emit a
signed `DoubleBuildAttestation` (`mantle.double-build-attestation.v1`) for a
critical TCB binary ONLY when both independent hosts produce byte-identical
BLAKE3 output digests (and matching Bao root digest and output byte length);
any single-bit divergence MUST fail closed with no attestation emitted.

#### Scenario: Byte-identical BLAKE3 outputs emit a signed DoubleBuildAttestation

- **GIVEN** valid `HostBuildEvidence` receipts from two distinct hermetic hosts
  for any critical TCB binary (`aspen`, `aspen-vault`, `kiln`, `mantle`,
  `onix`, or `tile-daemon`) whose output BLAKE3 digests, Bao root digests, and
  byte lengths match exactly
- **WHEN** `evaluate_double_build` runs and signs the attestation
- **THEN** Mantle MUST emit a canonical `DoubleBuildAttestationV1` binding the
  target name, pinned source/derivation digests, both host receipts, both
  Ed25519 builder signatures, sandbox isolation class, and the agreed BLAKE3
  and Bao root digests.

#### Scenario: Any output digest divergence fails closed without attestation

- **GIVEN** valid signed receipts from two distinct hermetic hosts for a TCB
  binary whose output BLAKE3 digests differ by even one bit
- **WHEN** `evaluate_double_build` evaluates the pair
- **THEN** evaluation MUST fail closed with `OutputDigestMismatch` naming both
  host IDs and both BLAKE3 digests
- **AND** Mantle MUST NOT write or sign a `DoubleBuildAttestation` or promote
  the artifact as SLSA 4+ verified.
