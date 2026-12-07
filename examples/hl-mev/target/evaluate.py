#!/usr/bin/env python3
"""Nanoevolve evaluation gate for hl-mev.
Gates on:
  1. 0-alloc proof (cargo test --release alloc)
  2. DST deterministic (two runs, same digest)
  3. Backtest score on eval scenarios
"""
import json
import subprocess
import sys
import os

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ENGINE = os.path.join(ROOT, "engine")
TARGET = os.path.dirname(os.path.abspath(__file__))


def run(cmd, **kw):
    r = subprocess.run(cmd, capture_output=True, text=True, cwd=ENGINE, timeout=300, **kw)
    return r


def gate_alloc():
    """Zero-allocation hot path."""
    r = run(["cargo", "test", "--release", "alloc"])
    if r.returncode != 0:
        print("FAIL: alloc test failed")
        print(r.stderr[-500:] if r.stderr else "")
        return False
    print("PASS: 0-alloc")
    return True


def gate_dst():
    """DST deterministic: two runs with same seeds produce same digest."""
    digests = []
    for _ in range(2):
        r = run(["cargo", "run", "--release", "--", "dst", "--seeds", "5", "--ticks", "100"])
        if r.returncode != 0:
            print("FAIL: DST run failed")
            return False
        for line in r.stdout.splitlines():
            if line.startswith("digest:"):
                digests.append(line.split()[-1])
    if len(digests) < 2 or digests[0] != digests[1]:
        print(f"FAIL: DST non-deterministic: {digests}")
        return False
    print(f"PASS: DST deterministic ({digests[0]})")
    return True


def gate_backtest(params_path):
    """Backtest score on eval scenarios."""
    scenarios = os.path.join(TARGET, "scenarios.json")
    if not os.path.exists(scenarios):
        print("SKIP: no scenarios.json")
        return True
    r = run([
        "cargo", "run", "--release", "--",
        "backtest", "--scenarios", scenarios, "--params", params_path, "--json"
    ])
    if r.returncode != 0:
        print("FAIL: backtest failed")
        print(r.stderr[-500:] if r.stderr else "")
        return False
    metrics = json.loads(r.stdout)
    score = metrics.get("net_pnl_usd", 0.0)
    sharpe = metrics.get("sharpe_ratio", 0.0)
    p99 = metrics.get("p99_plan_us", 0)
    dd = metrics.get("max_drawdown_usd", 0.0)
    print(f"Backtest: net_pnl={score:.4f} sharpe={sharpe:.4f} p99={p99}us dd={dd:.4f}")

    # Hard gates
    if p99 > 1000:
        print("FAIL: p99 planning latency > 1ms")
        return False
    if dd > 100.0:
        print("FAIL: max drawdown > $100")
        return False
    print("PASS: backtest gates")
    return score, sharpe


def main():
    params_path = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.join(TARGET, "params.json")
    results = {}

    if not gate_alloc():
        json.dump({"score": -1e9, "pass": False, "reason": "alloc"}, sys.stdout)
        sys.exit(1)

    if not gate_dst():
        json.dump({"score": -1e9, "pass": False, "reason": "dst"}, sys.stdout)
        sys.exit(1)

    bt = gate_backtest(params_path)
    if bt is True:
        score, sharpe = 0.0, 0.0
    elif bt is False:
        json.dump({"score": -1e9, "pass": False, "reason": "backtest"}, sys.stdout)
        sys.exit(1)
    else:
        score, sharpe = bt

    result = {
        "score": score,
        "sharpe": sharpe,
        "pass": True,
    }
    json.dump(result, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
