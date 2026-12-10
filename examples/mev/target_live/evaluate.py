#!/usr/bin/env python3
"""Evaluator for real mainnet live-backrun replay benchmark (examples/mev/target_live).

Supports both:
  1. Standalone CLI:
       python3 examples/mev/target_live/evaluate.py [--rpc URL] [--scenarios FILE] [--params FILE] [--out FILE]
  2. nanoevolve 4-arg protocol:
       ./evaluate.py <mode> <worktree> <scratch> <out.json>

Measurement integrity (per AGENTS.md):
  - Counts every attempted scenario row in the denominator; errors/timeouts stay in
    the denominator as failures and are reported by class (never dropped).
  - Evaluates against the untouched release mevbot binary built locally.
  - Compares our verified bids and extractable profit directly against the real
    on-chain rival_builder_pay_wei from scenarios.json.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_RPC = os.environ.get("MEV_RPC", "http://127.0.0.1:8545")


def build_env() -> dict[str, str]:
    env = dict(os.environ)
    no_proxy_items = [
        p.strip()
        for p in env.get("NO_PROXY", "").split(",")
        if p.strip()
    ]
    for required in ("127.0.0.1", "localhost", "100.64.0.0/10"):
        if required not in no_proxy_items:
            no_proxy_items.append(required)
    env["NO_PROXY"] = ",".join(no_proxy_items)
    return env


def percentile(sorted_vals: list[int], pct: float) -> int:
    if not sorted_vals:
        return 0
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    idx = min(len(sorted_vals) - 1, max(0, math.ceil((pct / 100.0) * len(sorted_vals)) - 1))
    return sorted_vals[idx]


def classify_error(err: str) -> str:
    low = err.lower()
    if "timed out" in low or "timeout" in low:
        return "timeout"
    if "trigger not found" in low:
        return "trigger_not_found"
    if "connection" in low or "rpc" in low or "http" in low:
        return "rpc_error"
    return "runtime_error"


def build_mevbot(engine_dir: Path, env: dict[str, str], run_tests: bool) -> tuple[bool, str, str, float]:
    t0 = time.time()
    if run_tests:
        for stage, cmd in (
            ("test", ["cargo", "test", "--release", "--lib", "strategy", "--quiet"]),
            ("dst", ["cargo", "test", "--release", "--lib", "dst::pipeline_dst::tests::smoke_calm", "--quiet"]),
            ("alloc", ["cargo", "test", "--release", "--test", "pipeline_alloc", "--quiet"]),
        ):
            r = subprocess.run(cmd, cwd=engine_dir, env=env, capture_output=True, text=True, timeout=300)
            if r.returncode != 0:
                return False, stage, (r.stdout + r.stderr)[-2500:], time.time() - t0
    b = subprocess.run(
        ["cargo", "build", "--release", "--bin", "mevbot", "--quiet"],
        cwd=engine_dir,
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if b.returncode != 0:
        return False, "build", (b.stdout + b.stderr)[-2500:], time.time() - t0
    return True, "build", "", time.time() - t0


def evaluate_scenarios(
    wt: Path,
    sc_file: Path,
    params_file: Path,
    exec_json: Path,
    bin_path: Path,
    rpcs: list[str],
    scratch_dir: Path,
    env: dict[str, str],
    lookback: int,
    workers: int,
    mode: str,
) -> dict[str, Any]:
    doc = json.loads(sc_file.read_text(encoding="utf-8"))
    scenarios: list[dict[str, Any]] = list(doc["scenarios"])
    if mode == "quick":
        backruns = [s for s in scenarios if not s.get("is_control")][:4]
        controls = [s for s in scenarios if s.get("is_control")][:1]
        scenarios = backruns + controls

    scratch_dir.mkdir(parents=True, exist_ok=True)

    def run_one(idx: int, sc: dict[str, Any]) -> dict[str, Any]:
        rot = idx % len(rpcs)
        rpc_arg = ",".join(rpcs[rot:] + rpcs[:rot])
        p_out = scratch_dir / f"live_sc_{idx}.json"
        sc_name = sc.get("name") or sc["id"]
        last_err = ""
        for _attempt in range(2):
            try:
                r = subprocess.run(
                    [
                        str(bin_path),
                        "backtest",
                        "--scenarios",
                        str(sc_file),
                        "--rpc",
                        rpc_arg,
                        "--params",
                        str(params_file),
                        "--executor-json",
                        str(exec_json),
                        "--lookback",
                        str(lookback),
                        "--only",
                        sc_name,
                        "--out",
                        str(p_out),
                    ],
                    cwd=wt,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=240,
                )
                if r.returncode == 0 and p_out.is_file():
                    res = json.loads(p_out.read_text(encoding="utf-8"))["scenarios"][0]
                    return _score_row(sc, res)
                last_err = (r.stderr or r.stdout)[-500:].strip() or f"exit_code={r.returncode}"
            except subprocess.TimeoutExpired:
                last_err = "backtest timed out after 240s"
            except Exception as exc:
                last_err = str(exc)

        return _score_row(
            sc,
            {
                "name": sc_name,
                "block": sc["block"],
                "pools": 0,
                "edges": 0,
                "plan_us": 0,
                "verify_us": 0,
                "cycles_evaluated": 0,
                "route_steps": 0,
                "sim_gross_eth": 0.0,
                "profit_eth": 0.0,
                "auction_eth": 0.0,
                "bid_eth": 0.0,
                "rival_bid_eth": None,
                "gas_used": 0,
                "landed": False,
                "verified": False,
                "error": last_err,
            },
        )

    t_run = time.time()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(run_one, i, sc) for i, sc in enumerate(scenarios)]
        rows = [f.result() for f in futs]
    elapsed_s = time.time() - t_run

    return _aggregate(rows, mode, elapsed_s)


def _score_row(sc: dict[str, Any], bt: dict[str, Any]) -> dict[str, Any]:
    is_control = bool(sc.get("is_control", False))
    rival_pay_wei = int(sc.get("rival_builder_pay_wei", 0))
    rival_pay_eth = rival_pay_wei / 1e18

    verified = bool(bt.get("verified", False))
    profit_eth = float(bt.get("profit_eth", 0.0))
    bid_eth = float(bt.get("bid_eth", 0.0))
    gross_after_gas_eth = profit_eth + bid_eth
    err = bt.get("error")

    bid_wei = int(round(bid_eth * 1e18))
    gross_wei = int(round(gross_after_gas_eth * 1e18))

    if is_control:
        beats_rival_actual = False
        beats_rival_optimal = False
        actual_landed_net_eth = 0.0
        optimal_landed_net_eth = 0.0
    else:
        beats_rival_actual = verified and (bid_wei >= rival_pay_wei) and (profit_eth > 0.0)
        beats_rival_optimal = verified and (gross_wei > rival_pay_wei)
        actual_landed_net_eth = profit_eth if beats_rival_actual else 0.0
        optimal_landed_net_eth = (
            max(0.0, (gross_wei - rival_pay_wei) / 1e18) if beats_rival_optimal else 0.0
        )

    return {
        "id": sc["id"],
        "block": sc["block"],
        "is_control": is_control,
        "swap_venues": sc.get("swap_venues", []),
        "builder": sc.get("builder_extra_data", ""),
        "pools": int(bt.get("pools", 0)),
        "edges": int(bt.get("edges", 0)),
        "plan_us": int(bt.get("plan_us", 0)),
        "verify_us": int(bt.get("verify_us", 0)),
        "route_steps": int(bt.get("route_steps", 0)),
        "sim_gross_eth": float(bt.get("sim_gross_eth", 0.0)),
        "gross_after_gas_eth": gross_after_gas_eth,
        "profit_eth": profit_eth,
        "bid_eth": bid_eth,
        "rival_builder_pay_wei": rival_pay_wei,
        "rival_builder_pay_eth": rival_pay_eth,
        "verified": verified,
        "beats_rival_actual": beats_rival_actual,
        "beats_rival_optimal": beats_rival_optimal,
        "actual_landed_net_eth": actual_landed_net_eth,
        "optimal_landed_net_eth": optimal_landed_net_eth,
        "error": err,
        "error_class": classify_error(err) if err else None,
    }


def _aggregate(rows: list[dict[str, Any]], mode: str, elapsed_s: float) -> dict[str, Any]:
    backrun_rows = [r for r in rows if not r["is_control"]]
    control_rows = [r for r in rows if r["is_control"]]

    n_total = len(rows)
    n_backruns = len(backrun_rows)
    n_controls = len(control_rows)

    errors_by_class: dict[str, int] = {}
    for r in rows:
        if r["error_class"]:
            errors_by_class[r["error_class"]] = errors_by_class.get(r["error_class"], 0) + 1
    error_count = sum(errors_by_class.values())

    detected_backruns = sum(1 for r in backrun_rows if r["verified"])
    actual_landed = sum(1 for r in backrun_rows if r["beats_rival_actual"])
    optimal_landed = sum(1 for r in backrun_rows if r["beats_rival_optimal"])
    control_verified = sum(1 for r in control_rows if r["verified"])

    total_verified_net_eth = sum(r["profit_eth"] for r in backrun_rows if r["verified"])
    total_verified_gross_eth = sum(r["gross_after_gas_eth"] for r in backrun_rows if r["verified"])
    total_actual_landed_eth = sum(r["actual_landed_net_eth"] for r in backrun_rows)
    total_optimal_landed_eth = sum(r["optimal_landed_net_eth"] for r in backrun_rows)
    total_rival_pay_eth = sum(r["rival_builder_pay_eth"] for r in backrun_rows)

    plan_us_sorted = sorted(r["plan_us"] for r in rows)
    verify_us_sorted = sorted(r["verify_us"] for r in rows if r["verify_us"] > 0)
    p50_plan_us = percentile(plan_us_sorted, 50)
    p99_plan_us = percentile(plan_us_sorted, 99)
    max_plan_us = plan_us_sorted[-1] if plan_us_sorted else 0
    p50_verify_us = percentile(verify_us_sorted, 50)
    p99_verify_us = percentile(verify_us_sorted, 99)

    detection_rate = (detected_backruns / n_backruns) if n_backruns else 0.0
    actual_landing_rate = (actual_landed / n_backruns) if n_backruns else 0.0
    optimal_landing_rate = (optimal_landed / n_backruns) if n_backruns else 0.0
    control_fp_rate = (control_verified / n_controls) if n_controls else 0.0

    # Primary nanoevolve score: optimal rival-beating net ETH across backrun scenarios
    # (rewards both detecting real backruns and beating real mainnet rival builder payments).
    score = round(total_optimal_landed_eth, 9)

    lines = [
        f"target_live [{mode}] ({elapsed_s:.1f}s) | attempted={n_total} (backruns={n_backruns}, controls={n_controls}, errors={error_count})",
        f"  detection:  {detected_backruns}/{n_backruns} ({detection_rate*100:.1f}%) EVM-verified profitable backruns",
        f"  landing:    {actual_landed}/{n_backruns} ({actual_landing_rate*100:.1f}%) actual-bid beats rival ({total_actual_landed_eth:.6f} ETH net) | "
        f"{optimal_landed}/{n_backruns} ({optimal_landing_rate*100:.1f}%) optimal-bid beats rival ({total_optimal_landed_eth:.6f} ETH net)",
        f"  totals:     verified_gross={total_verified_gross_eth:.6f} ETH | verified_net={total_verified_net_eth:.6f} ETH | real_rival_pay={total_rival_pay_eth:.6f} ETH",
        f"  controls:   {control_verified}/{n_controls} ({control_fp_rate*100:.1f}%) control swaps verified",
        f"  latency:    plan_us p50={p50_plan_us} us, p99={p99_plan_us} us, max={max_plan_us} us "
        f"(<50ms: {'PASS' if p99_plan_us < 50_000 else 'FAIL'}, <100ms: {'PASS' if p99_plan_us < 100_000 else 'FAIL'})",
        "",
        f"{'id':<26} {'kind':<4} {'ver':<3} {'gross':>9} {'bid':>9} {'rival':>9} {'opt_net':>9} {'win':<4} {'stp':>3} {'plan_us':>8} {'ver_us':>8}",
    ]
    for r in rows:
        kind = "ctrl" if r["is_control"] else "back"
        ver = "Y" if r["verified"] else "N"
        win = "-" if r["is_control"] else ("ACT" if r["beats_rival_actual"] else ("OPT" if r["beats_rival_optimal"] else "NO"))
        err_s = f"  ERR[{r['error_class']}]: {r['error'].splitlines()[-1][:80]}" if r["error"] else ""
        lines.append(
            f"{r['id'][:26]:<26} {kind:<4} {ver:<3} "
            f"{r['gross_after_gas_eth']:9.5f} {r['bid_eth']:9.5f} {r['rival_builder_pay_eth']:9.5f} "
            f"{r['optimal_landed_net_eth']:9.5f} {win:<4} {r['route_steps']:3d} {r['plan_us']:8d} {r['verify_us']:8d}{err_s}"
        )

    return {
        "ok": True,
        "stage": "done",
        "score": score,
        "scenarios": {r["id"]: round(r["optimal_landed_net_eth"], 9) for r in rows},
        "metrics": {
            "total_attempted": n_total,
            "backrun_scenarios": n_backruns,
            "control_scenarios": n_controls,
            "error_count": error_count,
            "errors_by_class": errors_by_class,
            "detected_backruns": detected_backruns,
            "detection_rate": round(detection_rate, 4),
            "actual_bid_landed": actual_landed,
            "actual_landing_rate": round(actual_landing_rate, 4),
            "actual_landed_net_eth": round(total_actual_landed_eth, 6),
            "optimal_bid_landed": optimal_landed,
            "optimal_landing_rate": round(optimal_landing_rate, 4),
            "optimal_landed_net_eth": round(total_optimal_landed_eth, 6),
            "verified_gross_eth": round(total_verified_gross_eth, 6),
            "verified_net_eth": round(total_verified_net_eth, 6),
            "total_rival_builder_pay_eth": round(total_rival_pay_eth, 6),
            "control_verified": control_verified,
            "control_fp_rate": round(control_fp_rate, 4),
            "p50_plan_us": p50_plan_us,
            "p99_plan_us": p99_plan_us,
            "max_plan_us": max_plan_us,
            "p50_verify_us": p50_verify_us,
            "p99_verify_us": p99_verify_us,
            "within_50ms_p99": p99_plan_us < 50_000,
            "within_100ms_p99": p99_plan_us < 100_000,
            "elapsed_s": round(elapsed_s, 2),
        },
        "rows": rows,
        "feedback": "\n".join(lines),
    }


def is_nanoevolve_invocation(argv: list[str]) -> bool:
    return (
        len(argv) >= 5
        and not argv[1].startswith("-")
        and argv[1] in ("check", "quick", "full", "holdout", "confirm")
    )


def main() -> None:
    env = build_env()

    if is_nanoevolve_invocation(sys.argv):
        mode, worktree, scratch, out_path = sys.argv[1:5]
        wt = Path(worktree).resolve()
        sc_dir = Path(scratch).resolve()
        sc_file = HERE / "scenarios.json"
        params_file = wt / "examples/mev/target_v2/params.json"
        exec_json = wt / "examples/mev/contracts/out/FlashArb.json"
        engine_dir = wt / "examples/mev/engine"
        rpcs = [u.strip() for u in DEFAULT_RPC.split(",") if u.strip()]

        ok, stage, err_txt, build_s = build_mevbot(engine_dir, env, run_tests=True)
        if not ok:
            res = {"ok": False, "stage": stage, "score": 0, "feedback": f"{stage} failed:\n{err_txt}"}
            Path(out_path).write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
            sys.exit(0)
        if mode == "check":
            res = {
                "ok": True,
                "stage": "check",
                "score": 0,
                "metrics": {"build_s": round(build_s, 2)},
                "feedback": "build + strategy tests passed",
            }
            Path(out_path).write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
            sys.exit(0)

        bin_path = engine_dir / "target/release/mevbot"
        result = evaluate_scenarios(
            wt, sc_file, params_file, exec_json, bin_path, rpcs, sc_dir, env, lookback=64, workers=2, mode=mode
        )
        Path(out_path).write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
        print(result["feedback"])
        return

    # Standalone CLI mode
    ap = argparse.ArgumentParser(description="Evaluate mevbot on real mainnet live-backrun scenarios")
    ap.add_argument("--worktree", type=Path, default=HERE.parents[2], help="Repo worktree root")
    ap.add_argument("--scenarios", type=Path, default=HERE / "scenarios.json", help="Scenarios JSON file")
    ap.add_argument("--params", type=Path, default=None, help="Strategy params.json (default target_v2/params.json)")
    ap.add_argument("--rpc", default=DEFAULT_RPC, help="Comma-separated RPC URLs")
    ap.add_argument("--lookback", type=int, default=64, help="Discovery lookback blocks")
    ap.add_argument("--workers", type=int, default=2, help="Parallel backtest workers")
    ap.add_argument("--mode", default="full", choices=("full", "quick"), help="Evaluation mode")
    ap.add_argument("--skip-build", action="store_true", help="Skip cargo build if mevbot release binary exists")
    ap.add_argument("--out", type=Path, default=None, help="Optional path to write JSON report")
    args = ap.parse_args()

    wt = args.worktree.resolve()
    engine_dir = wt / "examples/mev/engine"
    params_file = (args.params or (wt / "examples/mev/target_v2/params.json")).resolve()
    exec_json = wt / "examples/mev/contracts/out/FlashArb.json"
    bin_path = engine_dir / "target/release/mevbot"
    rpcs = [u.strip() for u in args.rpc.split(",") if u.strip()]

    if not args.skip_build or not bin_path.is_file():
        ok, stage, err_txt, build_s = build_mevbot(engine_dir, env, run_tests=False)
        if not ok:
            sys.exit(f"{stage} failed ({build_s:.1f}s):\n{err_txt}")

    with tempfile.TemporaryDirectory(prefix="target_live_eval_") as tmp:
        result = evaluate_scenarios(
            wt,
            args.scenarios.resolve(),
            params_file,
            exec_json,
            bin_path,
            rpcs,
            Path(tmp),
            env,
            lookback=args.lookback,
            workers=args.workers,
            mode=args.mode,
        )

    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")

    print(result["feedback"])
    print("\n=== JSON SUMMARY ===")
    print(json.dumps({"score": result["score"], "metrics": result["metrics"]}, indent=2))


if __name__ == "__main__":
    main()
