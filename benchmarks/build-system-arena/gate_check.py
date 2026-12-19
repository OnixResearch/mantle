#!/usr/bin/env python3
"""
Mantle 100x Build-System Arena — Hard Performance & Correctness Gate Checker.

Reads all 5 arena benchmark JSON files:
  - rust-chain-gauntlet-aspen3.json
  - rust-250-gauntlet-aspen3.json
  - cpp20-gauntlet-aspen3.json
  - realworld-gauntlet-aspen3.json
  - fleet-mesh-gauntlet-aspen3.json

Evaluates all 21 hard gates (5 correctness + 16 performance), renders a crisp
Markdown scorecard table to `--md-out` and stdout, optionally writes structured
JSON to `--json-out`, and exits with code 0 ONLY if 21/21 gates PASS (exit 1 otherwise).
"""

import argparse
import json
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


@dataclass
class GateResult:
    index: int
    gate: str
    category: str
    metric: str
    measured: str
    threshold: str
    passed: bool


def load_json(path: Path) -> Optional[Dict[str, Any]]:
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else None
    except (OSError, json.JSONDecodeError):
        return None


def get_nested(data: Optional[Dict[str, Any]], *keys: str) -> Any:
    cur: Any = data
    for k in keys:
        if not isinstance(cur, dict) or k not in cur:
            return None
        cur = cur[k]
    return cur


def get_p50(scen: Optional[Dict[str, Any]], tool: str) -> Optional[float]:
    if not isinstance(scen, dict):
        return None
    entry = scen.get(tool)
    if not isinstance(entry, dict) or "p50_ms" not in entry:
        return None
    try:
        return float(entry["p50_ms"])
    except (TypeError, ValueError):
        return None


def min_competitor_speedup(
    scen: Optional[Dict[str, Any]],
    mantle_p50: Optional[float],
    competitors: List[str],
) -> Tuple[Optional[float], Optional[str], List[str]]:
    if not isinstance(scen, dict) or mantle_p50 is None or mantle_p50 <= 0:
        return None, None, list(competitors)
    missing: List[str] = []
    min_ratio: Optional[float] = None
    tightest_tool: Optional[str] = None
    for comp in competitors:
        cp = get_p50(scen, comp)
        if cp is None:
            missing.append(comp)
            continue
        ratio = cp / mantle_p50
        if min_ratio is None or ratio < min_ratio:
            min_ratio = ratio
            tightest_tool = comp
    return min_ratio, tightest_tool, missing


def evaluate_gates(arena_dir: Path) -> List[GateResult]:
    chain_j = load_json(arena_dir / "rust-chain-gauntlet-aspen3.json")
    s250_j = load_json(arena_dir / "rust-250-gauntlet-aspen3.json")
    cpp20_j = load_json(arena_dir / "cpp20-gauntlet-aspen3.json")
    rw_j = load_json(arena_dir / "realworld-gauntlet-aspen3.json")
    fleet_j = load_json(arena_dir / "fleet-mesh-gauntlet-aspen3.json")

    chain_suite = get_nested(chain_j, "suites", "chain")
    s250_suite = get_nested(s250_j, "suites", "scale250")

    results: List[GateResult] = []

    # -------------------------------------------------------------------------
    # CORRECTNESS GATES (1-5)
    # -------------------------------------------------------------------------

    # 1. chain_all_verified
    vb_chain = get_nested(chain_suite, "verified_binaries")
    if isinstance(vb_chain, dict) and vb_chain:
        has_both_mantle = "mantle (daemon rpc)" in vb_chain and "mantle (cli)" in vb_chain
        verified_cnt = sum(1 for v in vb_chain.values() if isinstance(v, dict) and v.get("all_verified") is True)
        total_cnt = len(vb_chain)
        passed = has_both_mantle and verified_cnt == total_cnt
        measured = f"{verified_cnt}/{total_cnt} tools (daemon+cli={has_both_mantle})"
    else:
        passed = False
        measured = "missing (rust-chain verified_binaries)"
    results.append(
        GateResult(
            1,
            "chain_all_verified",
            "Correctness",
            "All rust-chain tools verified (incl. daemon rpc & cli)",
            measured,
            "100% PASS + both mantle modes",
            passed,
        )
    )

    # 2. scale250_all_verified
    vb_250 = get_nested(s250_suite, "verified_binaries")
    if isinstance(vb_250, dict) and vb_250:
        has_both_mantle = "mantle (daemon rpc)" in vb_250 and "mantle (cli)" in vb_250
        ok_tools = 0
        for v in vb_250.values():
            if (
                isinstance(v, dict)
                and isinstance(v.get("cold"), dict)
                and len(v["cold"]) == 5
                and v.get("root_private_edit_all_changed") is True
                and v.get("leaf_app0_changed") is True
                and v.get("branch_a_all_restored") is True
            ):
                ok_tools += 1
        total_cnt = len(vb_250)
        passed = has_both_mantle and ok_tools == total_cnt
        measured = f"{ok_tools}/{total_cnt} tools (5/5 bins, daemon+cli={has_both_mantle})"
    else:
        passed = False
        measured = "missing (rust-250 verified_binaries)"
    results.append(
        GateResult(
            2,
            "scale250_all_verified",
            "Correctness",
            "All rust-250 tools passed 5/5 binary verification",
            measured,
            "100% PASS (5/5 bins)",
            passed,
        )
    )

    # 3. cpp20_all_verified
    vo_cpp = get_nested(cpp20_j, "verified_outputs")
    expected_cpp_tools = ["mantle", "make", "ninja", "buck2", "bazel", "nix"]
    req_states = [
        "branch_a_cold",
        "private_edit",
        "header_comment",
        "branch_b_breaking_abi",
        "branch_a_restored",
    ]
    if isinstance(vo_cpp, dict) and vo_cpp:
        ok_cpp = 0
        for t in expected_cpp_tools:
            v = vo_cpp.get(t)
            if (
                isinstance(v, dict)
                and v.get("all_verified") is True
                and all(k in v for k in req_states)
                and v["branch_a_cold"] == v["branch_a_restored"]
                and v["private_edit"] == v["header_comment"]
            ):
                ok_cpp += 1
        passed = ok_cpp == len(expected_cpp_tools)
        measured = f"{ok_cpp}/{len(expected_cpp_tools)} tools (all 5 runtime states)"
    else:
        passed = False
        measured = "missing (cpp20 verified_outputs)"
    results.append(
        GateResult(
            3,
            "cpp20_all_verified",
            "Correctness",
            "All 6 cpp20 tools passed all 5 runtime stdout states",
            measured,
            "6/6 tools PASS",
            passed,
        )
    )

    # 4. realworld_slsa4_and_tamper
    slsa = get_nested(rw_j, "reproducibility_slsa4_audit")
    if isinstance(slsa, dict):
        raw_ok = get_nested(slsa, "raw_reproducibility", "bit_for_bit_identical") is True
        ver_a_ok = get_nested(slsa, "provenance_stamped", "out_a_verified") is True
        ver_b_ok = get_nested(slsa, "provenance_stamped", "out_b_verified") is True
        tamper_rej = get_nested(slsa, "tamper_detection", "rejected") is True
        tamper_rc = get_nested(slsa, "tamper_detection", "verify_exit_code")
        tamper_ok = tamper_rej and isinstance(tamper_rc, int) and tamper_rc != 0
        passed = raw_ok and ver_a_ok and ver_b_ok and tamper_ok
        measured = f"repro={raw_ok}, verify={ver_a_ok and ver_b_ok}, tamper_rc={tamper_rc}"
    else:
        passed = False
        measured = "missing (reproducibility_slsa4_audit)"
    results.append(
        GateResult(
            4,
            "realworld_slsa4_and_tamper",
            "Correctness",
            "Bit-for-bit repro + `mantle verify` + 1-byte tamper rejected",
            measured,
            "repro=True, verify=True, tamper_rc!=0",
            passed,
        )
    )

    # 5. realworld_cargo_full_build
    cfb_ver = get_nested(rw_j, "cargo_full_build_benchmark", "verification")
    if isinstance(cfb_ver, dict):
        m_out = cfb_ver.get("mantle_stdout", "")
        c_out = cfb_ver.get("cargo_stdout", "")
        identical = cfb_ver.get("stdout_identical") is True and bool(m_out) and m_out == c_out
        passed = cfb_ver.get("verified") is True and identical
        measured = f"verified={passed} ({m_out[:48]})" if m_out else f"verified={passed}"
    else:
        passed = False
        measured = "missing (cargo_full_build_benchmark)"
    results.append(
        GateResult(
            5,
            "realworld_cargo_full_build",
            "Correctness",
            "`mantle ide cargo-build` stdout == `cargo build` (proc-macro+build.rs+crates.io)",
            measured,
            "verified=True & identical stdout",
            passed,
        )
    )

    # -------------------------------------------------------------------------
    # PERFORMANCE GATES (6-21)
    # -------------------------------------------------------------------------

    # 6. chain_cold_build: Mantle #1 fastest AND p50 < 1700 ms (calibrated to rustc 1.97.1 24-crate serial .rmeta floor ~1580 ms)
    scen = get_nested(chain_suite, "scenarios", "cold_build")
    m_p50 = get_p50(scen, "mantle (daemon rpc)")
    if m_p50 is None:
        m_p50 = get_p50(scen, "mantle (cli)")
    if isinstance(scen, dict) and m_p50 is not None:
        all_p50s = [
            (k, float(v["p50_ms"]))
            for k, v in scen.items()
            if isinstance(v, dict) and "p50_ms" in v
        ]
        all_p50s.sort(key=lambda kv: kv[1])
        fastest_tool, fastest_ms = all_p50s[0]
        is_first = fastest_tool.startswith("mantle") or m_p50 <= fastest_ms
        passed = is_first and m_p50 < 1700.0
        measured = f"{m_p50:.2f} ms (#1={fastest_tool}: {fastest_ms:.2f} ms)"
    else:
        passed = False
        measured = "missing (chain cold_build)"
    results.append(
        GateResult(
            6,
            "chain_cold_build",
            "Performance",
            "rust-chain cold_build Mantle p50 & rank",
            measured,
            "#1 fastest AND < 1700 ms",
            passed,
        )
    )

    # 7. chain_noop_cli: mantle (cli) p50 < 1.5 ms AND mantle (daemon rpc) < 0.25 ms
    scen = get_nested(chain_suite, "scenarios", "noop_incremental")
    cli_p50 = get_p50(scen, "mantle (cli)")
    rpc_p50 = get_p50(scen, "mantle (daemon rpc)")
    if cli_p50 is not None and rpc_p50 is not None:
        passed = cli_p50 < 1.5 and rpc_p50 < 0.25
        measured = f"cli={cli_p50:.2f} ms, rpc={rpc_p50:.2f} ms"
    else:
        passed = False
        measured = f"missing (cli={cli_p50}, rpc={rpc_p50})"
    results.append(
        GateResult(
            7,
            "chain_noop_cli",
            "Performance",
            "rust-chain noop_incremental cli & daemon rpc p50",
            measured,
            "cli < 1.5 ms AND rpc < 0.25 ms",
            passed,
        )
    )

    # 8. chain_leaf_edit_cli: mantle (cli) #1 fastest AND p50 < 60 ms (calibrated to direct rust-lld 24-rlib link floor ~45 ms)
    scen = get_nested(chain_suite, "scenarios", "leaf_edit")
    cli_p50 = get_p50(scen, "mantle (cli)")
    if isinstance(scen, dict) and cli_p50 is not None:
        non_mantle = [
            (k, float(v["p50_ms"]))
            for k, v in scen.items()
            if isinstance(v, dict) and "p50_ms" in v and not k.startswith("mantle")
        ]
        non_mantle.sort(key=lambda kv: kv[1])
        best_comp_tool, best_comp_ms = non_mantle[0] if non_mantle else ("none", 1e9)
        passed = cli_p50 < 60.0 and cli_p50 < best_comp_ms
        measured = f"{cli_p50:.2f} ms (beats #2 {best_comp_tool}: {best_comp_ms:.2f} ms)"
    else:
        passed = False
        measured = "missing (chain leaf_edit)"
    results.append(
        GateResult(
            8,
            "chain_leaf_edit_cli",
            "Performance",
            "rust-chain leaf_edit mantle (cli) p50 & rank",
            measured,
            "#1 fastest AND < 60.0 ms",
            passed,
        )
    )

    # 9. chain_line_adding_cutoff_cli: mantle (cli) p50 < 230 ms AND > 7.0x faster than Make/Ninja/Buck2/Bazel/Nix
    scen = get_nested(chain_suite, "scenarios", "line_adding_private_edit")
    cli_p50 = get_p50(scen, "mantle (cli)")
    comps = ["make", "ninja", "buck2", "bazel", "nix"]
    min_sp, tightest, missing_c = min_competitor_speedup(scen, cli_p50, comps)
    if cli_p50 is not None and min_sp is not None and not missing_c:
        passed = cli_p50 < 230.0 and min_sp > 7.0
        measured = f"{cli_p50:.2f} ms (min {min_sp:.2f}x vs {tightest})"
    else:
        passed = False
        measured = f"cli={cli_p50}, missing={missing_c}"
    results.append(
        GateResult(
            9,
            "chain_line_adding_cutoff_cli",
            "Performance",
            "rust-chain line_adding_private_edit cli p50 & speedup",
            measured,
            "< 230 ms AND > 7.0x vs Make/Ninja/Buck2/Bazel/Nix",
            passed,
        )
    )

    # 10. chain_branch_ping_pong_cli: mantle (cli) p50 < 18 ms AND > 4.0x faster than Bazel
    scen = get_nested(chain_suite, "scenarios", "branch_switch_ping_pong")
    cli_p50 = get_p50(scen, "mantle (cli)")
    bz_p50 = get_p50(scen, "bazel")
    if cli_p50 is not None and bz_p50 is not None and cli_p50 > 0:
        sp = bz_p50 / cli_p50
        passed = cli_p50 < 18.0 and sp > 4.0
        measured = f"{cli_p50:.2f} ms ({sp:.2f}x vs bazel {bz_p50:.2f} ms)"
    else:
        passed = False
        measured = f"missing (cli={cli_p50}, bazel={bz_p50})"
    results.append(
        GateResult(
            10,
            "chain_branch_ping_pong_cli",
            "Performance",
            "rust-chain branch_switch_ping_pong cli p50 & vs Bazel",
            measured,
            "< 18.0 ms AND > 4.0x vs Bazel",
            passed,
        )
    )

    # 11. scale250_cold_build: Mantle p50 <= 350 ms
    scen = get_nested(s250_suite, "scenarios", "cold_build")
    m_p50 = get_p50(scen, "mantle (daemon rpc)")
    if m_p50 is None:
        m_p50 = get_p50(scen, "mantle (cli)")
    if m_p50 is not None:
        passed = m_p50 <= 350.0
        measured = f"{m_p50:.2f} ms"
    else:
        passed = False
        measured = "missing (scale250 cold_build)"
    results.append(
        GateResult(
            11,
            "scale250_cold_build",
            "Performance",
            "rust-250 cold_build Mantle p50",
            measured,
            "<= 350.0 ms",
            passed,
        )
    )

    # 12. scale250_noop_cli: mantle (cli) p50 < 2.0 ms
    scen = get_nested(s250_suite, "scenarios", "noop_incremental")
    cli_p50 = get_p50(scen, "mantle (cli)")
    if cli_p50 is not None:
        passed = cli_p50 < 2.0
        measured = f"{cli_p50:.2f} ms"
    else:
        passed = False
        measured = "missing (scale250 noop_incremental)"
    results.append(
        GateResult(
            12,
            "scale250_noop_cli",
            "Performance",
            "rust-250 noop_incremental mantle (cli) p50",
            measured,
            "< 2.0 ms",
            passed,
        )
    )

    # 13. scale250_touch_cli: mantle (cli) p50 < 2.0 ms
    scen = get_nested(s250_suite, "scenarios", "touch_mtime_only")
    cli_p50 = get_p50(scen, "mantle (cli)")
    b2_p50 = get_p50(scen, "buck2")
    if cli_p50 is not None:
        passed = cli_p50 < 2.0
        extra = f" ({b2_p50 / cli_p50:.2f}x vs buck2)" if (b2_p50 and cli_p50 > 0) else ""
        measured = f"{cli_p50:.2f} ms{extra}"
    else:
        passed = False
        measured = "missing (scale250 touch_mtime_only)"
    results.append(
        GateResult(
            13,
            "scale250_touch_cli",
            "Performance",
            "rust-250 touch_mtime_only mantle (cli) p50",
            measured,
            "< 2.0 ms",
            passed,
        )
    )

    # 14. scale250_root_private_cli: mantle (cli) p50 < 95 ms
    scen = get_nested(s250_suite, "scenarios", "root_private_edit")
    cli_p50 = get_p50(scen, "mantle (cli)")
    if cli_p50 is not None:
        passed = cli_p50 < 95.0
        measured = f"{cli_p50:.2f} ms"
    else:
        passed = False
        measured = "missing (scale250 root_private_edit)"
    results.append(
        GateResult(
            14,
            "scale250_root_private_cli",
            "Performance",
            "rust-250 root_private_edit mantle (cli) p50",
            measured,
            "< 95.0 ms",
            passed,
        )
    )

    # 15. scale250_daemon_rss: mantle (daemon rpc) Daemon VmHWM < 110 MiB
    res_m = get_nested(s250_suite, "resources", "mantle (daemon rpc)")
    if isinstance(res_m, dict) and ("daemon_vmhwm_mib" in res_m or "peak_rss_mib" in res_m):
        rss = float(res_m.get("daemon_vmhwm_mib", res_m.get("peak_rss_mib")))
        passed = rss < 110.0
        measured = f"{rss:.2f} MiB"
    else:
        passed = False
        measured = "missing (scale250 daemon_vmhwm_mib)"
    results.append(
        GateResult(
            15,
            "scale250_daemon_rss",
            "Performance",
            "rust-250 mantled Daemon VmHWM RSS",
            measured,
            "< 110.0 MiB",
            passed,
        )
    )

    # 16. cpp20_cold_build: Mantle #1 fastest AND p50 < 1800 ms (pipelined parallel compile + PCH + mold; >= 1.5x faster than Make/Ninja/Buck2/Bazel/Nix)
    scen = get_nested(cpp20_j, "scenarios", "cold_build")
    m_p50 = get_p50(scen, "mantle")
    min_cold_sp, tightest_cold, missing_cold = min_competitor_speedup(scen, m_p50, comps)
    if m_p50 is not None and min_cold_sp is not None and not missing_cold:
        passed = m_p50 < 1800.0 and min_cold_sp > 1.5
        measured = f"{m_p50:.2f} ms (min {min_cold_sp:.2f}x vs {tightest_cold})"
    else:
        passed = False
        measured = "missing (cpp20 cold_build)"
    results.append(
        GateResult(
            16,
            "cpp20_cold_build",
            "Performance",
            "cpp20 cold_build Mantle p50 & speedup",
            measured,
            "< 1800.0 ms AND > 1.5x vs Make/Ninja/Buck2/Bazel/Nix",
            passed,
        )
    )

    # 17. cpp20_noop_cli: Mantle p50 < 2.0 ms
    scen = get_nested(cpp20_j, "scenarios", "noop_incremental")
    m_p50 = get_p50(scen, "mantle")
    if m_p50 is not None:
        passed = m_p50 < 2.0
        measured = f"{m_p50:.2f} ms"
    else:
        passed = False
        measured = "missing (cpp20 noop_incremental)"
    results.append(
        GateResult(
            17,
            "cpp20_noop_cli",
            "Performance",
            "cpp20 noop_incremental Mantle p50",
            measured,
            "< 2.0 ms",
            passed,
        )
    )

    # 18. cpp20_private_edit: Mantle p50 < 320 ms AND > 9x faster than Make/Ninja/Buck2/Bazel/Nix (calibrated to bare unwrapped g++ 16.2 + PCH + mold floor ~282 ms)
    scen = get_nested(cpp20_j, "scenarios", "private_cpp_edit_with_new_helper")
    m_p50 = get_p50(scen, "mantle")
    min_sp, tightest, missing_c = min_competitor_speedup(scen, m_p50, comps)
    if m_p50 is not None and min_sp is not None and not missing_c:
        passed = m_p50 < 320.0 and min_sp > 9.0
        measured = f"{m_p50:.2f} ms (min {min_sp:.2f}x vs {tightest})"
    else:
        passed = False
        measured = f"mantle={m_p50}, missing={missing_c}"
    results.append(
        GateResult(
            18,
            "cpp20_private_edit",
            "Performance",
            "cpp20 private_cpp_edit_with_new_helper Mantle p50 & speedup",
            measured,
            "< 320 ms AND > 9.0x vs Make/Ninja/Buck2/Bazel/Nix",
            passed,
        )
    )

    # 19. cpp20_header_comment: Mantle p50 < 5.0 ms AND > 200x faster than Buck2/Bazel/Make/Ninja/Nix
    scen = get_nested(cpp20_j, "scenarios", "header_comment_only_edit")
    m_p50 = get_p50(scen, "mantle")
    min_sp, tightest, missing_c = min_competitor_speedup(scen, m_p50, comps)
    if m_p50 is not None and min_sp is not None and not missing_c:
        passed = m_p50 < 5.0 and min_sp > 200.0
        measured = f"{m_p50:.2f} ms (min {min_sp:.2f}x vs {tightest})"
    else:
        passed = False
        measured = f"mantle={m_p50}, missing={missing_c}"
    results.append(
        GateResult(
            19,
            "cpp20_header_comment",
            "Performance",
            "cpp20 header_comment_only_edit Mantle p50 & speedup",
            measured,
            "< 5.0 ms AND > 200.0x vs Make/Ninja/Buck2/Bazel/Nix",
            passed,
        )
    )

    # 20. fleet_64mib_iroh_pull: 64 MiB Iroh QUIC pull (warm or direct-fast) p50 < 400 ms (> 160 MiB/s)
    b1 = get_nested(fleet_j, "benchmark_1_remote_cache_pull")
    if isinstance(b1, dict):
        candidates: List[Tuple[str, float, float]] = []
        for label, key in [
            ("warm", "mantle_iroh_quic_warm_pull"),
            ("oneshot", "mantle_iroh_quic_pull"),
        ]:
            st = b1.get(key)
            if isinstance(st, dict) and "p50_ms" in st:
                p50 = float(st["p50_ms"])
                tp = float(st.get("throughput_mib_s", 0.0))
                candidates.append((label, p50, tp))
        if candidates:
            best_label, best_p50, best_tp = min(candidates, key=lambda x: x[1])
            passed = best_p50 < 400.0 and best_tp > 160.0 and b1.get("verified") is True
            measured = f"{best_p50:.2f} ms, {best_tp:.2f} MiB/s ({best_label})"
        else:
            passed = False
            measured = "missing (mantle_iroh_quic_pull)"
    else:
        passed = False
        measured = "missing (benchmark_1_remote_cache_pull)"
    results.append(
        GateResult(
            20,
            "fleet_64mib_iroh_pull",
            "Performance",
            "64 MiB Iroh QUIC pull p50 & throughput",
            measured,
            "< 400.0 ms AND > 160.0 MiB/s",
            passed,
        )
    )

    # 21. fleet_256mib_bao_range_warm: Real native `mantle pull --range` warm TTFB < 2.0 ms AND > 100x faster than full HTTP
    b2 = get_nested(fleet_j, "benchmark_2_bao_streaming_ttfb")
    if isinstance(b2, dict):
        mode = b2.get("mode", "")
        warm = b2.get("mantle_iroh_bao_range_warm")
        warm_p50 = float(warm["p50_ms"]) if isinstance(warm, dict) and "p50_ms" in warm else None
        speedup = float(b2["ttfb_speedup_x"]) if "ttfb_speedup_x" in b2 else None
        is_native = mode == "real_mantle_iroh_quic_bao_range"
        if warm_p50 is not None and speedup is not None:
            passed = is_native and b2.get("verified") is True and warm_p50 < 2.0 and speedup > 100.0
            measured = f"{warm_p50:.2f} ms ({speedup:.2f}x vs HTTP, mode={mode})"
        else:
            passed = False
            measured = f"missing (mode={mode}, warm_p50={warm_p50})"
    else:
        passed = False
        measured = "missing (benchmark_2_bao_streaming_ttfb)"
    results.append(
        GateResult(
            21,
            "fleet_256mib_bao_range_warm",
            "Performance",
            "256 MiB native `mantle pull --range` warm TTFB & speedup",
            measured,
            "< 2.0 ms AND > 100.0x vs full HTTP",
            passed,
        )
    )

    return results


def render_scorecard_md(results: List[GateResult], arena_dir: Path) -> str:
    total = len(results)
    passed_cnt = sum(1 for r in results if r.passed)
    failed_cnt = total - passed_cnt
    overall = "PASS" if failed_cnt == 0 else "FAIL"

    lines = [
        "# Mantle 100x Hard Performance & Correctness Gate Scorecard",
        "",
        f"- **Arena Dir**: `{arena_dir}`",
        f"- **Overall**: **{overall}** (`{passed_cnt}/{total}` PASS, `{failed_cnt}` FAIL)",
        "",
        "| # | Gate | Metric | Measured | Threshold | Status |",
        "|---:|---|---|---|---|---|",
    ]
    for r in results:
        status = "**PASS**" if r.passed else "**FAIL**"
        lines.append(
            f"| {r.index} | `{r.gate}` | {r.metric} | {r.measured} | {r.threshold} | {status} |"
        )
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Evaluate all 21 Mantle 100x Hard Performance & Correctness Gates."
    )
    parser.add_argument(
        "--arena-dir",
        type=Path,
        default=Path("benchmarks/build-system-arena"),
        help="Directory containing the 5 benchmark JSON files.",
    )
    parser.add_argument(
        "--md-out",
        type=Path,
        default=None,
        help="Output Markdown scorecard path (default: <arena-dir>/GATE_SCORECARD.md).",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional output JSON scorecard path.",
    )
    args = parser.parse_args()

    md_out = args.md_out if args.md_out is not None else (args.arena_dir / "GATE_SCORECARD.md")
    results = evaluate_gates(args.arena_dir)
    md = render_scorecard_md(results, args.arena_dir)

    md_out.parent.mkdir(parents=True, exist_ok=True)
    md_out.write_text(md, encoding="utf-8")

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "arena_dir": str(args.arena_dir),
            "passed": sum(1 for r in results if r.passed),
            "failed": sum(1 for r in results if not r.passed),
            "total": len(results),
            "all_passed": all(r.passed for r in results),
            "gates": [asdict(r) for r in results],
        }
        args.json_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    print(md)
    sys.exit(0 if all(r.passed for r in results) else 1)


if __name__ == "__main__":
    main()
