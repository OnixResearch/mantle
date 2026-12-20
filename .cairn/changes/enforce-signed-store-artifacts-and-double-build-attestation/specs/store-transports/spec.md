# Store Transports Signed Artifact Delta

## ADDED Requirements

### Requirement: Ed25519 build-authority signing for store ingestion and archive export

r[mantle.signed_store_artifacts.build_authority_signing] Mantle MUST sign every
store path ingested via `mantle store add-path` and every record exported via
`mantle store archive export` in production profiles using a configured Ed25519
build-authority signing key over domain-separated canonical `PathInfo` bytes
bound to the artifact's BLAKE3 and Bao root digests.

#### Scenario: Ingesting a local path emits a verifiable Ed25519 PathInfo and Bao signature

- **GIVEN** a production profile with an Ed25519 build-authority signing key
- **WHEN** the operator runs `mantle store add-path` on a local file or directory
- **THEN** Mantle MUST compute the canonical `PathInfo`, NAR SHA-256, BLAKE3
  digest, and Bao root digest and persist an Ed25519 signature over the
  domain-separated canonical signing payload
- **AND** exporting that store path via `mantle store archive export` MUST
  preserve the signature and BLAKE3/Bao root binding in archive metadata.

#### Scenario: Missing signing key in production profile fails closed

- **GIVEN** a production profile with no Ed25519 build-authority signing key configured
- **WHEN** `mantle store add-path` or `mantle store archive export` runs without
  an explicit non-production development profile
- **THEN** Mantle MUST fail closed with a deterministic typed denial before
  persisting unsigned `PathInfo` or writing an archive.

### Requirement: Production store imports, pulls, and CAS verify trusted keys fail-closed and ban `--trust-unsigned`

r[mantle.signed_store_artifacts.production_fail_closed] In production profiles,
`mantle store archive import`, `mantle store pull`, `mantle store serve-grpc`,
and `mantle-cas-http` MUST verify Ed25519 signatures and BLAKE3/Bao root
digests against a non-empty trusted public key set fail-closed, MUST reject
`--trust-unsigned`, and MUST NEVER silently treat an empty trusted-key list as
unsigned trust.

#### Scenario: Production import or pull rejects `--trust-unsigned`

- **GIVEN** a production profile
- **WHEN** a caller invokes `mantle store archive import --trust-unsigned`,
  `mantle store pull --trust-unsigned`, or starts `mantle-cas-http` with
  unsigned admission enabled
- **THEN** Mantle MUST fail closed with `TrustUnsignedBannedInProduction`
  before reading or admitting any remote or archive payload.

#### Scenario: Empty trusted key set or forged Bao root fails closed

- **GIVEN** a production profile with an empty trusted-key set or a payload
  whose recomputed BLAKE3/Bao root does not match the signed canonical metadata
- **WHEN** `mantle store archive import`, `mantle store pull`,
  `mantle store serve-grpc`, or `mantle-cas-http` validates the artifact
- **THEN** Mantle MUST reject the artifact with deterministic typed diagnostics
  and MUST NOT persist `PathInfo`, CAS objects, or materialized store outputs.

### Requirement: Anti-lockout break-glass local override is local-file-only and audit-logged

r[mantle.signed_store_artifacts.break_glass_local_override] Mantle MUST provide
an explicit `--break-glass-unsigned-local-only` override for offline local
recovery that accepts only local filesystem inputs, unconditionally refuses all
remote HTTP/HTTPS/S3/gRPC/Iroh peers, appends a structured local audit record
before admitting any path, and marks admitted paths as locally recovered rather
than build-authority signed.

#### Scenario: Local file recovery succeeds with mandatory audit record

- **GIVEN** an offline recovery console with an unsigned local archive file on
  disk and a writable local audit log
- **WHEN** the operator runs `mantle store archive import --break-glass-unsigned-local-only`
  against that local file path
- **THEN** Mantle MUST record a structured audit entry naming the operator UID,
  timestamp, local file path, store paths, and BLAKE3 digests before completing
  admission
- **AND** admitted paths MUST be marked as locally recovered unsigned artifacts
  that cannot be re-exported as signed build-authority outputs.

#### Scenario: Break-glass flag refuses any remote source or unwritable audit log

- **GIVEN** `--break-glass-unsigned-local-only` is supplied with any remote
  source (`http://`, `https://`, `s3://`, `grpc://`, or an Iroh peer/manifest)
  or when the local audit log cannot be durably written
- **WHEN** Mantle evaluates the admission policy
- **THEN** Mantle MUST fail closed with `BreakGlassRemoteForbidden` or
  `BreakGlassAuditWriteFailed` without reading remote payloads or mutating the
  local store.

### Requirement: Dual-key rotation overlap window prevents key-rollover lockout

r[mantle.signed_store_artifacts.dual_key_rotation_window] Mantle's trusted-key
configuration MUST support an explicit dual-key rollover window trusting both
`old_key` and `new_key` simultaneously during key rotation, enforcing monotonic
activation/expiry timestamps and explicit revocation so signing keys can rotate
without breaking store verification or requiring unsigned fallback.

#### Scenario: Both old and new keys verify during the configured overlap window

- **GIVEN** a trusted-key manifest containing both `old_key` (within its
  rollover `not_after` bound and unrevoked) and `new_key` (active)
- **WHEN** Mantle verifies artifacts signed by `old_key` and artifacts signed
  by `new_key`
- **THEN** both artifacts MUST verify cleanly and record the verifying key ID
  in structured verification output.

#### Scenario: Expired or revoked old key fails closed after cutover

- **GIVEN** a trusted-key manifest where `old_key` is past its `not_after`
  timestamp or listed in the revocation set while `new_key` remains active
- **WHEN** Mantle verifies an artifact signed solely by `old_key`
- **THEN** verification MUST fail closed with `KeyExpiredOrRevoked`
- **AND** artifacts signed by `new_key` MUST continue to verify cleanly.
