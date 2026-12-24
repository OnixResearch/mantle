# Verus Formal Proofs

This directory and single-source verified crate modules define machine-checked
[Verus](https://verus-lang.github.io/verus/guide/) formal proofs verified with
`--no-cheating --rlimit 30` (zero `assume`, zero `admit`, zero `external_body`,
zero `assume_specification`, deterministic Z3 resource limit).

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
4. `crates/crunch-rust-cache-core/src/build_singularity.rs` (single-source dual-compiled
   with `vstd` into `crunch-rust-cache-core` and shared across Mantle's local watch
   daemon, ABI early-cutoff engine, zero-copy materializer, QUIC remote-exec router,
   FastCDC delta planner, and `.rmeta`-first fleet pipeliner):
   - ABI early-cutoff soundness & fail-closed invalidation (`AbiCutoffDigest`,
     `decide_abi_early_cutoff`, `theorem_abi_early_cutoff_fail_closed`,
     `theorem_abi_early_cutoff_artifact_independence`).
   - In-memory watch DAG dirty-frontier exact 3-way partition (`MAX_WATCH_NODES`,
     `WatchDagState`, `decide_watch_dag_action`,
     `theorem_watch_dag_action_exact_partition`).
   - Zero-copy materialization fail-closed BLAKE3 gate & priority order
     (`MaterializeStrategy`, `decide_materialize_strategy`,
     `theorem_materialize_strategy_soundness_and_priority`).
   - 0-RTT inline QUIC vs CDC remote vs local execution profitability & payload cap
     (`MAX_INLINE_QUIC_PAYLOAD_BYTES`, `decide_inline_quic_exec`,
     `theorem_inline_quic_exec_profitability_and_bounds`).
   - Overflow/underflow-free FastCDC delta transfer chunk conservation
     (`CdcPlanSummary`, `plan_cdc_delta_transfer`,
     `theorem_cdc_delta_transfer_conservation_and_extremes`).
   - `.rmeta`-first fleet pipelining fail-closed readiness
     (`RmetaPipelineAction`, `decide_rmeta_pipeline_action`,
     `theorem_rmeta_pipeline_exact_partition_and_fail_closed`).
5. `crates/crunch-rust-cache-core/src/determinism_proof.rs` (46 verified, 0 errors;
   single-source dual-compiled with `vstd` into `crunch-rust-cache-core` and verified
   under `--no-cheating --rlimit 30`, shared across Mantle's ABI canonicalizer, kernel
   sandbox admission gate, GNU `ar` walker, reproducibility quorum, deterministic Verus
   proof cache, crate-name path-safety validator, `.midx` bounds validator, and watch
   daemon overflow guard):
   - Rust ABI body-retention soundness (`AbiItemFlags`, `BodyRetentionDecision`,
     `decide_abi_body_retention`, `theorem_abi_body_retention_soundness`).
   - Kernel sandbox admission fail-closed gate (`SandboxFacts`, `SandboxDecision`,
     `decide_sandbox_admission`, `theorem_sandbox_admission_fail_closed`).
   - Pure-Rust GNU `ar` / `.rlib` deterministic header walker bounds & strict-progress
     termination (`AR_MAGIC_LEN`, `AR_HEADER_LEN`, `validate_ar_member_span`,
     `theorem_ar_member_span_bounds_and_termination`).
   - Cross-builder bit-for-bit reproducibility quorum soundness & symmetry
     (`ReproAttestation`, `ReproQuorumDecision`, `decide_repro_quorum`,
     `theorem_repro_quorum_soundness_and_symmetry`).
   - Deterministic Verus `--rlimit` proof cache soundness (`VerusDetReceiptFacts`,
     `VerusDetCacheAction`, `decide_deterministic_verus_cache`,
     `theorem_deterministic_verus_cache_soundness`).
   - Safe Rust crate-name validator with zero path-traversal/NUL bytes
     (`MAX_CRATE_NAME_LEN`, `validate_safe_crate_name`,
     `theorem_safe_crate_name_no_path_traversal`).
   - Overflow-free `.midx` record byte-offset bounds validator
     (`validate_midx_record_index`, `theorem_midx_record_index_bounds`).
   - Fail-closed GNU `ar` walker exhaustion verdict (`validate_ar_exhausted`,
     `theorem_ar_exhausted_fail_closed`).
   - Fail-closed watch-daemon overflow & depth guard (`should_mark_watch_overflow`,
     `theorem_watch_overflow_fail_closed`).
   - Strict `-O3` Rust ABI body-retention soundness preserving plain `pub` functions
     without `#[inline(never)]` (`decide_abi_body_retention_strict`,
     `theorem_strict_abi_pub_without_inline_never_preserved`).
6. `verus/midx_lookup_spec.rs`:
   - Overflow-free terminating `lower_bound` / `upper_bound` / `lookup_equal_range`
     soundness and completeness on sorted `.midx` key tables.
   - Fail-closed string-table offset bounds validation (`validate_midx_string_slice`).
7. `verus/aterm_stream_spec.rs`:
   - Terminating single-pass ATerm `.drv` quoted string unescape & RFC 8259 JSON
     body escape state machine (`is_json_safe_body`, zero unescaped control bytes /
     quotes / backslashes, bounded `<= 6×` output expansion).

## Running Verification

```bash
nix run .#proofs
# or directly (force fresh Z3 check):
nu benchmarks/bench.nu --proofs-only --no-proof-cache
```
