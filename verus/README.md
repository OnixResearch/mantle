# Verus Formal Proofs

This directory and single-source verified crate modules define machine-checked
[Verus](https://verus-lang.github.io/verus/guide/) formal proofs verified with
`--no-cheating` (zero `assume`, zero `admit`, zero `external_body`, zero
`assume_specification`).

## Verified Modules

1. `crates/crunch-rust-cache-core/src/quic_pool.rs` (single-source dual-compiled
   with `vstd` into `crunch-rust-cache-core` and executed directly by `CasIrohClient`):
   - Master inductive invariant (`wf`): strict bounded capacity (`len <= 64`),
     pairwise-unique `(Ed25519 endpoint_id, IPv4, port, ALPN)` keys, zero `conn_id`
     aliasing, monotonic LRU clock.
   - Cryptographic pin soundness & completeness on `lookup_and_touch`.
   - Exact LRU minimality on capacity eviction (`insert_or_replace`).
   - Compare-and-swap race-free stale eviction (`evict_matching`).
   - Peer re-registration address mismatch eviction (`evict_endpoint_mismatch`).
   - Fail-closed integrity & bounded termination (`decide_next_rpc_action`,
     `theorem_rpc_bounded_termination_and_zero_handshake_warm_hit`: 0 handshakes on
     warm pool hit, fail-closed + quarantine on integrity error, at most 2 attempts
     and at most 1 QUIC handshake dial per logical RPC).
2. `crates/crunch-rust-cache-core/src/nix_accel.rs` (single-source dual-compiled
   with `vstd` into `crunch-rust-cache-core` and executed directly by `src/nix_accel_cmd.rs`):
   - Content-addressed Nix-eval cache LRU (`EvalCacheIndex` bounded `<= 256`,
     unique 512-bit input+expr keys, exact LRU minimality, fail-closed `decide_eval_cache_action`).
   - Transparent `cache.nixos.org` -> Aspen LAN QUIC pull-through (`decide_pull_through_action`,
     `theorem_never_publish_unverified_to_aspen`: zero unverified/unsigned/SHA-256-mismatched
     bytes can ever enter Aspen CAS).
   - Cold-flake auto-locking devShell freshness (`decide_devshell_autolock`,
     `theorem_autolock_never_serves_stale`: any bit change in `flake.nix`, `flake.lock`,
     `attr`, or `system` forces atomic re-lock).
3. `crates/crunch-rust-cache-core/src/rising_tide.rs` (single-source dual-compiled
   with `vstd` into `crunch-rust-cache-core` and shared across Mantle, Aspen CAS,
   `fast-daemon`, and `mantle-fast`):
   - Sound, complete, strictly increasing sorted `u32` posting-list intersection
     (`intersect_sorted_u32`) powering `.midx` v2 trigram search.
   - Bounded immutable `.drv` JSON LRU cache (`DrvCacheIndex`, `len <= 64`).
   - Path-traversal-proof Aspen QUIC keyed route validators (`validate_nixbase32_hash_32`,
     `validate_hex_digest_64`).
   - Zero-spawn persistent-socket batch RPC budget (`BatchFrameBudget`).
   - Pooled-QUIC fleet `RUSTC_WRAPPER` fail-closed admission (`decide_rustc_fleet_action`).
   - Content-addressed Verus `--no-cheating` proof cache invalidation
     (`theorem_verus_proof_cache_invalidates_on_any_mutation`).
4. `verus/midx_lookup_spec.rs`:
   - Overflow-free terminating `lower_bound` / `upper_bound` / `lookup_equal_range`
     soundness and completeness on sorted `.midx` key tables.
   - Fail-closed string-table offset bounds validation (`validate_midx_string_slice`).
5. `verus/aterm_stream_spec.rs`:
   - Terminating single-pass ATerm `.drv` quoted string unescape & RFC 8259 JSON
     body escape state machine (`is_json_safe_body`, zero unescaped control bytes /
     quotes / backslashes, bounded `<= 6×` output expansion).

## Running Verification

```bash
nix run .#proofs
# or directly (force fresh Z3 check):
nu benchmarks/bench.nu --proofs-only --no-proof-cache
```
