# Specification: Authenticated Local and Fleet CAS Transport

## ADDED Requirements

### Requirement: Local mantle-cas binds a Unix domain socket with SO_PEERCRED caller authorization

r[mantle.cas_transport_auth.local_uds_peercred] Mantle MUST support binding
local `mantle-cas` to a private Unix domain socket (`--unix-socket <path>`)
that extracts kernel `SO_PEERCRED` caller credentials (`uid`, `gid`, `pid`) on
every accepted connection and evaluates an explicit UID/GID authorization
policy before servicing CAS reads or writes.

#### Scenario: Authorized local UID reads and writes CAS over Unix socket

- **GIVEN** `mantle-cas` is bound to a private Unix domain socket (`0660`/`0600`)
  with a peer policy authorizing the caller's UID/GID
- **WHEN** a local client connects over the Unix domain socket and requests a
  BLAKE3-verified CAS object or Bao range slice
- **THEN** `mantle-cas` MUST verify `SO_PEERCRED` credentials against the
  policy and serve the authenticated request without opening any TCP HTTP port.

#### Scenario: Unauthorized local UID is rejected before CAS dispatch

- **GIVEN** `mantle-cas` is bound to a Unix domain socket with an explicit
  UID/GID allowlist
- **WHEN** a process running under an unlisted UID connects to the socket (or
  attempts a write with a read-only UID role)
- **THEN** `mantle-cas` MUST reject the connection immediately with a typed
  peer-authorization denial and audit log entry before reading or mutating any
  CAS object.

### Requirement: LAN and fleet CAS transfers use mutual-Ed25519 Aspen IrohPeerMesh (`molten/mesh-pool/2`) and disallow unauthenticated HTTP CAS in production

r[mantle.cas_transport_auth.iroh_peer_mesh_fleet] Mantle MUST authenticate LAN
and fleet CAS transfers using mutual Ed25519 peer identities over Aspen
`IrohPeerMesh` (`molten/mesh-pool/2`) against a pinned fleet peer allowlist,
MUST verify Bao integrity on streamed CAS objects, and MUST forbid
unauthenticated loopback or LAN HTTP CAS listeners (`mantle-cas-http`) in
production profiles.

#### Scenario: Pinned fleet peer transfers CAS artifacts over `molten/mesh-pool/2`

- **GIVEN** two fleet hosts configured with pinned Ed25519 peer identities in
  Aspen `IrohPeerMesh` serving ALPN `molten/mesh-pool/2`
- **WHEN** one host fetches or pushes a CAS object or Bao range from the peer
- **THEN** both sides MUST mutually authenticate their Ed25519 peer identities
  against the pinned allowlist and verify the Bao/BLAKE3 root digest before
  admitting bytes into local CAS storage.

#### Scenario: Unpinned peer or production unauthenticated HTTP CAS fails closed

- **GIVEN** an unlisted Ed25519 peer attempts to connect to
  `molten/mesh-pool/2`, OR an operator attempts to bind an unauthenticated
  loopback/LAN `mantle-cas-http` TCP listener under a production profile
- **WHEN** Mantle validates the transport binding or incoming peer handshake
- **THEN** Mantle MUST reject the unpinned peer or refuse to bind the
  unauthenticated HTTP listener with a deterministic typed denial.
