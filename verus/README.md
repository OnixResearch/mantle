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
2. `verus/midx_lookup_spec.rs`:
   - Overflow-free terminating `lower_bound` / `upper_bound` / `lookup_equal_range`
     soundness and completeness on sorted `.midx` key tables.
   - Fail-closed string-table offset bounds validation (`validate_midx_string_slice`).
3. `verus/aterm_stream_spec.rs`:
   - Terminating single-pass ATerm `.drv` quoted string unescape & RFC 8259 JSON
     body escape state machine (`is_json_safe_body`, zero unescaped control bytes /
     quotes / backslashes, bounded `<= 6×` output expansion).

## Running Verification

```bash
verus --crate-type=lib --no-cheating crates/crunch-rust-cache-core/src/quic_pool.rs
verus --no-cheating verus/midx_lookup_spec.rs
verus --no-cheating verus/aterm_stream_spec.rs
```
