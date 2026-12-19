# Universal 5-Language Polyglot Monorepo Gauntlet (16 Targets)

- **Host**: `aspen3` (32 CPUs)
- **Repeats**: 3 (median wall ms)
- **Mantle Mode**: `cli`
- **Languages**: Zig (`libzigcore.so`), C/GCC (`libczigadapter.so`), Go (3 pkgs + `go_svc`), TypeScript/Node (4 modules), Python (4 modules), Config + Polyglot Aggregator

| Stage | mantle | make | ninja | buck2 | bazel | nix |
|---|---:|---:|---:|---:|---:|---:|
| `cold_build` | 2244.8 ms | 2228.0 ms | 2229.6 ms | 2284.3 ms | 4813.0 ms | 4269.4 ms |
| `noop_incremental` | 7.2 ms | 2.6 ms | 1.9 ms | 31.6 ms | 110.2 ms | 19.8 ms |
| `zig_private_edit` | 46.2 ms | 106.6 ms | 104.0 ms | 2015.3 ms | 2066.1 ms | 2007.6 ms |
| `go_private_edit` | 97.1 ms | 110.9 ms | 114.5 ms | 1889.2 ms | 1914.7 ms | 1940.1 ms |
| `ts_private_edit` | 47.1 ms | 189.9 ms | 203.0 ms | 80.1 ms | 144.9 ms | 271.9 ms |
| `python_private_edit` | 33.6 ms | 145.0 ms | 143.9 ms | 50.3 ms | 101.9 ms | 227.6 ms |
| `branch_switch_ping_pong` | 7.3 ms | 206.4 ms | 218.0 ms | 2276.7 ms | 2316.9 ms | 17.5 ms |

## Mantle Early-Cutoff & `.cas/polyglot/` Action Counts

| Stage | Executed | CAS Hits | Early-Cutoff Skipped | Unchanged Skipped |
|---|---:|---:|---:|---:|
| `cold_build` | 16 | 0 | 0 | 0 |
| `noop_incremental` | 0 | 0 | 0 | 16 |
| `zig_private_edit` | 1 | 0 | 2 | 13 |
| `go_private_edit` | 1 | 0 | 1 | 14 |
| `ts_private_edit` | 1 | 0 | 4 | 11 |
| `python_private_edit` | 1 | 0 | 4 | 11 |
| `branch_switch_ping_pong` | 0 | 10 | 0 | 6 |
