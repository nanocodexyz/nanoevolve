#!/usr/bin/env python3
"""Evaluator for the MEV example: ./evaluate.py <mode> <worktree> <scratch> <out.json>.

Modes: eval (scenarios.json, or the file MEV_SCENARIOS names), quick (its first QUICK scenarios),
check (build + forge tests), holdout (holdout.json).

Everything runs in mevsim (examples/mev/sim): Ethereum mainnet blocks replayed on evm2 over a forked
database, no anvil. Per scenario mevsim replays the block up to its trigger transaction, deploys the
candidate's FlashArb and Strategy from a fresh searcher account, calls Strategy.plan() with a fixed gas
budget, sends the returned calls from the searcher and measures the searcher's ETH + WETH. It keeps
replaying the block to find the competitor: the first later transaction that swapped on a pool the
plan swapped on, and what it paid the block's fee recipient.

Score = the sum over scenarios of the profit under the builder auction: a plan lands only if it paid
the fee recipient (priority fee + coinbase transfer) more than its competitor did; a plan that does
not land scores 0 for that scenario (bundles are all-or-nothing). A build or test failure fails the
candidate. Stdlib only.
"""
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
QUICK = 4
JOBS = os.environ.get("MEV_EVAL_JOBS", "4")
NO_PROXY = "100.64.0.0/10"


def report(out, **kw):
    with open(out, "w") as f:
        json.dump(kw, f)
    sys.exit(0)


def env():
    e = dict(os.environ)
    for k in ("NO_PROXY", "no_proxy"):
        e[k] = (e.get(k, "") + "," + NO_PROXY).strip(",")
    return e


def run(cmd, cwd, timeout, extra_env=None):
    e = env()
    e.update(extra_env or {})
    try:
        p = subprocess.run(cmd, cwd=cwd, env=e, capture_output=True, text=True, timeout=timeout)
        return p.returncode == 0, (p.stdout + p.stderr)[-6000:]
    except subprocess.TimeoutExpired:
        return False, f"timed out after {timeout} s: {' '.join(cmd)}"


def mevsim(worktree):
    """The simulator: MEVSIM if set, else built from the worktree (examples/mev/sim is protected,
    so it is the base commit's code) into a shared target dir."""
    if os.environ.get("MEVSIM"):
        return os.environ["MEVSIM"]
    target = os.path.expanduser("~/.cache/mevsim-target")
    ok, log = run(["cargo", "build", "--release", "--quiet"], os.path.join(worktree, "examples/mev/sim"), 1800,
                  {"CARGO_TARGET_DIR": target})
    if not ok:
        raise RuntimeError("building mevsim failed:\n" + log)
    return os.path.join(target, "release", "mevsim")


def scenario_file(mode):
    if mode == "holdout":
        return os.path.join(HERE, "holdout.json")
    return os.environ.get("MEV_SCENARIOS") or os.path.join(HERE, "scenarios.json")


def main():
    mode, worktree, scratch, out = sys.argv[1:5]
    os.makedirs(scratch, exist_ok=True)
    project = os.path.join(worktree, "examples/mev/searcher")
    ok, log = run(["forge", "build", "--root", project], project, 900)
    if not ok:
        report(out, ok=False, stage="build", score=0, feedback="forge build failed:\n" + log)
    rpc = os.environ.get("MEV_RPC", "").split(",")[0]
    if mode in ("check", "eval", "prepare") and os.environ.get("MEV_TESTS", "1") != "0" and rpc:
        ok, log = run(["forge", "test", "--root", project, "--fork-url", rpc,
                       "--fork-block-number", os.environ.get("MEV_TEST_BLOCK", "26562247")], project, 900)
        if not ok:
            report(out, ok=False, stage="test", score=0, feedback="forge test failed:\n" + log)
    if mode == "check":
        report(out, ok=True, stage="check", score=0, feedback="build and forge tests pass")
    try:
        sim = mevsim(worktree)
    except RuntimeError as e:
        report(out, ok=False, stage="mevsim", score=0, feedback=str(e))
    strat = os.path.join(scratch, "strategy")
    ok, log = run([sim, "pack", project, strat], project, 120)
    if not ok:
        report(out, ok=False, stage="pack", score=0, feedback="mevsim pack failed:\n" + log)
    scenarios = json.load(open(scenario_file(mode)))["scenarios"]
    names = [s["name"] for s in scenarios][:QUICK] if mode == "quick" else None
    result_path = os.path.join(scratch, "result.json")
    cmd = [sim, "run", "--strategy", strat, "--scenarios", scenario_file(mode), "--jobs", JOBS, "--out", result_path]
    if names:
        cmd += ["--only", ",".join(names)]
    t0 = time.time()
    ok, log = run(cmd, project, 3600)
    if not ok:
        report(out, ok=False, stage="mevsim", score=0, feedback="mevsim run failed:\n" + log)
    res = json.load(open(result_path))
    rows = [f"{'scenario':<30} {'profit ETH':>11} {'landed ETH':>11} {'our bid':>9} {'rival bid':>9} "
            f"{'sent':>4} {'drop':>4} {'rev':>3} {'plan gas':>10}"]
    for r in res["scenarios"]:
        bid = int(r.get("coinbase_wei") or 0) / 1e18
        rival = r.get("competitor") or {}
        rival_bid = f"{int(rival['coinbase_wei']) / 1e18:9.4f}" if rival else f"{'-':>9}"
        rows.append(f"{r['name'][:30]:<30} {r['profit_eth']:>11.6f} {r['auction_eth']:>11.6f} {bid:>9.4f} {rival_bid} "
                    f"{r['txs_sent']:>4} {r['txs_dropped']:>4} {r['txs_reverted']:>3} {r['plan_gas']:>10}")
    errors = [f"- {r['name']}: {r['error']}" for r in res["scenarios"] if r.get("error")]
    notes = [f"- {r['name']}: {' | '.join(r['notes'][:6])}" for r in res["scenarios"] if r.get("notes")]
    score = res["auction_eth"]
    feedback = (f"mode {mode}: {score:.6f} ETH after the builder auction ({res['total_eth']:.6f} ETH before it) over "
                f"{len(res['scenarios'])} scenarios, {res['landed']} landed, {time.time() - t0:.1f} s\n"
                + "\n".join(rows)
                + ("\nerrors:\n" + "\n".join(errors) if errors else "")
                + ("\nstrategy notes:\n" + "\n".join(notes) if notes else ""))
    report(out, ok=True, stage="done", score=round(score, 9),
           scenarios={r["name"]: round(r["auction_eth"], 9) for r in res["scenarios"]},
           metrics={"profit_before_auction": round(res["total_eth"], 9),
                    "landed": res["landed"],
                    "scenarios_profitable": res["profitable"],
                    "scenario_errors": res["errors"],
                    "bid_eth": round(sum(int(r.get("coinbase_wei") or 0) for r in res["scenarios"]) / 1e18, 9),
                    "plan_gas_max": max((r["plan_gas"] for r in res["scenarios"]), default=0),
                    "txs_sent": sum(r["txs_sent"] for r in res["scenarios"]),
                    "txs_dropped": sum(r["txs_dropped"] for r in res["scenarios"])},
           feedback=feedback)


if __name__ == "__main__":
    main()
