# Remote build pools

`mantle build --builder-pool NAME` dispatches ready build goals across the
endpoints of an operator-declared worker pool, supporting both same-host `stdio`
and multi-host Iroh 1.5.0 QUIC P2P (`/onix/mantle-remote-build/1`) transports.
This page describes the contract the current implementation enforces. It is an
experimental surface: every statement below is bounded by the non-claims at the
end.

## Command line

```bash
mantle build TARGET.ncl \
  --builder-pool native-pool \
  --builder-config remote-builders.ncl \
  --builder-ticket-fd worker-a=9 \
  --builder-ticket-fd worker-b=8 \
  --remote-binding-config remote-endpoint-binding.json \
  --store /path/to/store --state-dir /path/to/state
```

- `--builder-config` and at least one `--builder-ticket-fd` are required with
  `--builder-pool`. The ticket flag repeats per endpoint as `ENDPOINT=FD`; each
  FD must be caller-owned and already open in the invoking process.
- `--remote-binding-config` must resolve every selected endpoint's current
  binding by name.
- The clap surface rejects `--builder-pool` with `--builder`, `--watch`,
  `--impure`, `--strict-hermetic`, `--evaluation-stream`,
  `--compile-driver-runtime`, `--rust-wait-diagnostics`,
  `--offline-source-preflight`, and `--fix`. `run_build_command` repeats the
  watch, impure, and evaluation-stream checks for callers that bypass the CLI;
  client-side pool dispatch is no longer gated to Linux-only hosts so
  `aarch64-darwin` and `aarch64-linux` clients can submit and route remote
  builds across heterogeneous target triples.
- `--plan` is accepted with a pool: the evaluated pool must exist, every
  selected endpoint must resolve its current binding, and each transport
  program must match its declared BLAKE3 identity. Plan mode reads no ticket
  descriptors, opens no transport, uploads nothing, reserves nothing, and does
  not dispatch. The plan report does not render per-goal pool routes.

## Pool configuration

The configuration is an evaluated Nickel document owned by
`lib/remote-builders.ncl`:

```nickel
{
  pools = [{
    pool_id = "native-pool",
    endpoints = [{
      endpoint_id = "worker-a",
      transport = 'stdio,
      credential_reference = "worker-a-bearer",
      transport_program = "/run/current-system/sw/bin/mantle",
      transport_program_digest_blake3 = "<64 hex chars>",
      transport_args = [
        "--state-dir", "/var/lib/mantle/state",
        "--store", "/var/lib/mantle/store",
        "remote", "serve",
        "--endpoint-id", "worker-a",
        "--binding", "stdio-once",
        "--executor", "local-build",
        "--execution-state-dir", "/var/lib/mantle/worker-a",
      ],
      profile = {
        system = "x86_64-linux",
        sandbox_mode = 'practical,
        network_mode = 'none,
        worker_generation = 1,
        max_concurrency = 1,
        resource_inventory = {
          total = { cpu_units = 4, memory_bytes = 8589934592, scratch_bytes = 10737418240 },
        },
      },
      trusted_output_keys = [{
        public_key_name = "cache.example.com-1",
        public_key_base64 = "<key material>",
      }],
    }],
    session = { max_concurrency = 2, job_count_max = 8, session_bytes_max = 1048576 },
  }],
}
```

Admission rules enforced before dispatch:

- At most 64 endpoints per pool; endpoint ids and credential references must be
  unique across the pool. Each endpoint must declare at least one trusted output
  key, and its key names and key materials must each be unique within that
  endpoint.
- `transport` must be one of `stdio`, `ssh-stdio`, or `p2p`. Both `stdio` and
  `p2p` are wired directly into `RemotePoolExecutorFactory`
  (`src/remote_build/pool_factory.rs`) for `mantle build --builder-pool`.
  - `stdio` spawns the declared `transport_program` and reads a
    `ticket_id:secret` credential from the caller-owned `--builder-ticket-fd`.
  - `p2p` dispatches natively in-process over live Iroh 1.5.0 QUIC
    (`/onix/mantle-remote-build/1` + Bao CAS `/onix/store-blobs/1`) via
    `P2pPoolGoalExecutor` (`UnifiedMeshNode` + `RemoteBuildMeshClient` +
    `dispatch_p2p_routed_build`) with zero external subprocesses and zero SSH
    `nix copy`. A `p2p` endpoint declares
    `p2p_endpoint_uri = "iroh://<64-hex-endpoint-id>[?addr=<ip:port>...]"`,
    does not require `transport_program`, and enforces fail-closed validation of
    the worker URI/addresses, target triple, bounded RPC timeout (`1..=300s`),
    bounded frame/payload limits, and a JSON `RemoteBuildAdmissionToken`
    (`AttenuatedUcan` or `SignedCapabilityV1`) supplied via `--builder-ticket-fd`
    or a programmatic `P2pAdmissionTokenProvider` (never falling back to
    unauthenticated execution).
  - `ssh-stdio` remains admitted by configuration and route planning only and
    fails closed in `plan_pool_factory`.
- The session policy must be bounded: `max_concurrency` 1..=1024,
  `job_count_max` 1..=1_000_000, `session_bytes_max` 1..=1 TiB.
- A session with `max_concurrency > 1` requires at least one endpoint to declare
  a resource inventory; legacy endpoints with unknown inventory cannot fit a
  concurrent session.
- Every selected endpoint needs a current binding and an owned ticket
  descriptor. Ticket uses remain per admitted goal under the existing ticket
  policy; a pool selection does not consume one use for the whole session.
- For `stdio` and `ssh-stdio`, `transport_program` is measured against its
  declared BLAKE3 identity at admission. Nothing is resolved through `PATH`.
  For `p2p`, `p2p_endpoint_uri` is validated fail-closed against canonical
  64-hex Ed25519 endpoint IDs and bounded socket addresses (if `transport_program`
  is also declared on a `p2p` endpoint, its BLAKE3 identity is still verified).

## Execution and outputs

Each ready goal travels to one endpoint as the resolved derivation closure plus
the concrete request. Dependencies contribute their built output paths, not
their `.drv` paths. Content-addressed derivations are supported: a resolved
action carries its own action path, and dependent goals resolve realized CA
outputs from the closure.

The receiver rebuilds the closure registry, verifies the request's plan
identity, and executes the action in its local sandbox. The client then:

- validates the signed result against the admitted output keys (full key
  material, not the name alone);
- verifies expected outputs, NAR size and SHA-256, and the declared content
  address before ingesting;
- exports only admitted outputs to the client's physical store and lets the
  ordinary goal/store path persist PathInfo;
- records one bounded `pool_goal_observations` entry per completed goal
  (endpoint, worker generation, job/attempt/fence, trusted output key names).
  The field is omitted from ordinary local JSON.

## Resources

`--remote-resource-requirements <json>` applies the operator's canonical
quantified requirement to every pool goal (it previously required the
single-builder `--builder` path). The requirement travels in the concrete
request and the Worker's placement facts.

Placement subtracts the endpoint's live resource leases from its declared
`profile.resource_inventory` before comparing a goal's request. An endpoint
that declares no inventory has unknown capacity, so a quantified goal is never
placed there by inference. Dispatch admission then reserves the lease under the
coordinator guard; a snapshot that no longer fits fails the admission instead of
fabricating capacity.

## Fallback

`fallback_policy = 'always` admits local execution when placement fails before
dispatch (no fitting endpoint or capacity unavailable after the bounded wait).
`never` and `trusted-only` (the default) fail closed instead. Local fallback
uses the ordinary sandbox build path with the same watch cancellation as a
direct local build: a cancellation that arrives during the fallback goal
reaches the sandbox and its child teardown instead of waiting for the goal.

## Failures

A completion for an attempt the coordinator no longer owns (the job moved to a
newer fence) is rejected before its outputs are exported, so a stale attempt
cannot materialize bytes or release the successor's reservation.

A failed exchange (transport death, build failure, untrusted key, invalid
output) settles its attempt as a retryable failure and releases the endpoint
concurrency slot before the executor returns. Retry and timeout budgets are the
existing remote attempt policy; pool mode adds no speculative retries and no
autoscaling.

Re-running a goal whose coordinator job already reached a terminal attempt is
not retried by a later invocation; that is the existing attempt-policy
boundary.

## Cancellation

Pool builds install an operator-cancellation handler. `SIGINT` or `SIGTERM`
requests owned cancellation; the Worker stops scheduling new pool goals and
terminates the in-flight transport's process group. The client observes child
teardown, the executor's settlement guard fails the admitted attempt, and the
endpoint concurrency slot is released. A follow-up goal on the same endpoint is
admitted normally.

Cancellation is not a placement failure: it is never retried on another
endpoint. A cancellation that arrives before a goal is dispatched refuses that
goal with `remote-pool:cancelled-before-dispatch`.

## Iroh QUIC P2P Transport & Shared Quorum Rust Cache

`UnifiedMeshNode` (`mantle-iroh-mesh`) serves two additional fleet protocols on
the same Ed25519 allowlist-gated Iroh 1.5.0 `Endpoint` + `Router` alongside
`/onix/store-blobs/1`, `/onix/store-lookup/1`, `iroh-gossip`, and
`/onix/eval-cache/1`:

- **P2P Remote Build (`/onix/mantle-remote-build/1`)**:
  - **Attenuated admission**: every build submission carries either a
    holder-signed UCAN presentation (`AttenuatedUcanAdmissionHook` delegating
    fail-closed to `src/remote_build/attenuated_admission::admit_presented_grant`)
    or an Ed25519-signed attenuated `SignedBuildCapabilityV1` (enforcing issuer
    trust root, holder/worker binding, validity window, target allowlist,
    capacity cap, optional action-digest scope, and single-use replay nonce).
    Unauthorized, expired, tampered, over-privileged, or replayed tokens fail
    closed before pulling inputs or invoking the executor.
  - **Target-triple, live capacity, and Bao CAS warmth routing**
    (`crunch_remote_core::p2p_protocol::select_p2p_build_worker`): queries live
    `WorkerLiveStatus` over `/onix/mantle-remote-build/1` and routes strictly
    by exact target triple (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`),
    live remaining `Capacity`, cached output availability, and Bao CAS input
    blob warmth. Workers with a mismatched target triple are never selected and
    also reject direct submissions fail-closed.
  - **Bao-verified CAS streaming & signed `RemoteBuildReceiptV1`**: workers pull
    missing input closures on demand over `/onix/store-blobs/1` using Bao
    Merkle chunk verification, execute the bounded action, publish outputs into
    Bao CAS, and return an Ed25519-signed `RemoteBuildReceiptV1` (`action_id`,
    `input_digest`, `output_digest`, `worker_node_id`, `target_triple`,
    `cache_hit`, `duration_ms`, `issued_unix_s`, `signature_hex`). Clients
    verify the worker signature and pull/re-verify every output chunk via Bao
    CAS before accepting the result; corrupted Bao chunks fail closed.
- **Shared Quorum `crunch-rustc-wrapper` Cache (`/onix/rust-cache/1`)**:
  - `WrapperResultSourceKind::IrohMesh` (`iroh://<64-hex-endpoint-id>[?addr=<ip:port>]`)
    and `IrohMeshRustResultSource` wire `crunch-rustc-wrapper` / `RustCache`
    lookup, publication, and Ed25519 quorum attestation sync directly over live
    Iroh QUIC (`/onix/rust-cache/1` + Bao-verified `/onix/store-blobs/1`).
  - Remote `.rlib`/`.rmeta` cache hits fail closed on untrusted/unsigned
    envelopes, corrupted Bao chunks, BLAKE3 mismatches, or multi-builder
    reproducibility divergence.

## Verified behavior

The current test suites cover: single-goal and diamond dispatch, CA leaf and
diamond graphs, exact execution counts, overlapping worker lifetimes, the
global `--jobs` bound, the pool session `max_concurrency` bound, queueing when
endpoints are at capacity, cancellation with transport-child teardown, worker
death mid-exchange, tampered output bytes, untrusted output keys, ambiguous
configured keys, revoked bindings, missing source inputs, duplicate completion
refusal, cache hits on a second build, admitted pre-dispatch local fallback
(including cancellation during the fallback goal), byte-identical outputs against local and single-builder builds, a malformed
ticket credential rejected before dispatch, a live source input uploaded from
the client store backend, a declared resource requirement placed only within a
declared inventory, a stale completion rejected after a newer-fence
reassignment (no outputs exported), a returned `mantle-plan-v1` chain (two
dependent units built through the pool), and multi-node loopback Iroh 1.5.0
QUIC end-to-end tests covering `/onix/mantle-remote-build/1` (target-triple
routing across `x86_64-linux` and `aarch64-linux`, Bao CAS warmth routing,
holder-attenuated UCAN and signed-capability admission, Bao chunk corruption
fail-closed rejection, signed `RemoteBuildReceiptV1` verification, and
second-client remote cache hits without re-execution), live multi-endpoint
`RemotePoolExecutorFactory` (`RemoteTransportMode::P2p`) tests against running
`RemoteBuildMeshHandler` Iroh 1.5.0 QUIC endpoints (end-to-end execution + Bao
CAS output verification + verified cache hit on a second call, fail-closed
rejection on expired/caveat-denied/malformed UCAN and mismatched target triples,
ephemeral runtime `Drop` safety in both async and sync contexts, and
`plan_pool_factory` config/FD wiring), plus `/onix/rust-cache/1` shared quorum
`.rlib`/`.rmeta` cache hits and untrusted/divergent fail-closed rejections.

## Non-claims

- `ssh-stdio` is admitted by configuration and route planning but remains
  unwired in `plan_pool_factory` and unproven end to end here.
- CLI `mantle build --builder-pool` supplies one static JSON
  `RemoteBuildAdmissionToken` per P2P endpoint via `--builder-ticket-fd`;
  multi-goal CLI sessions against workers enforcing single-use replay nonces
  require a per-goal `P2pAdmissionTokenProvider` rather than reusing one static
  FD token across multiple goals.
- Multi-node Iroh QUIC P2P tests exercise distinct live `iroh 1.5.0` endpoints
  over loopback; they prove wire protocol, allowlist/UCAN admission, routing,
  Bao Merkle chunk verification, receipt signing, pool-factory dispatch, and
  quorum cache hits, not WAN NAT traversal, cross-host network latency, or
  cross-machine physical determinism.
- Dynamic-plan re-admission is covered for one two-unit chain; larger plans,
  multi-root plans, and per-goal placement observations are not.
- Stale-fence, unknown-future-fence, and lease overcommit rules are covered by
  the coordinator/resource tests the executor uses, but not by a pool-specific
  two-attempt scenario.
- A successful pool build is not a release, self-hosting, distributed
  determinism, or physical-target claim.
