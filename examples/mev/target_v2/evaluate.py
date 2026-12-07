#!/usr/bin/env python3
"""Evaluator for TigerStyle mevbot v2: ./evaluate.py <mode> <worktree> <scratch> <out.json>."""
import concurrent.futures, json, os, subprocess, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
RPCS = [u.strip() for u in os.environ.get("MEV_RPC", "http://127.0.0.1:8545").split(",") if u.strip()]
ENV = {**os.environ, "NO_PROXY": (os.environ.get("NO_PROXY", "") + ",100.64.0.0/10").lstrip(",")}

def report(out_path, **kw):
    Path(out_path).write_text(json.dumps(kw, indent=2) + "\n")
    sys.exit(0)

def main():
    if len(sys.argv) < 5:
        sys.exit("usage: evaluate.py <mode> <worktree> <scratch> <out.json>")
    mode, worktree, scratch, out_path = sys.argv[1:5]
    wt = Path(worktree).resolve()
    sc_dir = Path(scratch).resolve()
    sc_dir.mkdir(parents=True, exist_ok=True)
    engine = wt / "examples/mev/engine"
    params = wt / "examples/mev/target_v2/params.json"
    exec_json = wt / "examples/mev/contracts/out/FlashArb.json"

    # 1. Verify TigerStyle tests (including 0-alloc proof) and build mevbot
    t0 = time.time()
    t = subprocess.run(["cargo", "test", "--release", "--lib", "strategy", "--quiet"], cwd=engine, env=ENV, capture_output=True, text=True, timeout=300)
    if t.returncode != 0:
        report(out_path, ok=False, stage="test", score=0, feedback="strategy tests failed:\n" + (t.stdout + t.stderr)[-2500:])
    td = subprocess.run(["cargo", "test", "--release", "--lib", "dst::pipeline_dst::tests::smoke_calm", "--quiet"], cwd=engine, env=ENV, capture_output=True, text=True, timeout=300)
    if td.returncode != 0:
        report(out_path, ok=False, stage="dst", score=0, feedback="pipeline DST failed:\n" + (td.stdout + td.stderr)[-2500:])
    ta = subprocess.run(["cargo", "test", "--release", "--test", "pipeline_alloc", "--quiet"], cwd=engine, env=ENV, capture_output=True, text=True, timeout=300)
    if ta.returncode != 0:
        report(out_path, ok=False, stage="alloc", score=0, feedback="pipeline_alloc failed:\n" + (ta.stdout + ta.stderr)[-2500:])
    b = subprocess.run(["cargo", "build", "--release", "--bin", "mevbot", "--quiet"], cwd=engine, env=ENV, capture_output=True, text=True, timeout=300)
    if b.returncode != 0:
        report(out_path, ok=False, stage="build", score=0, feedback="cargo build failed:\n" + (b.stdout + b.stderr)[-2500:])
    if mode == "check":
        report(out_path, ok=True, stage="check", score=0, metrics={"build_s": round(time.time() - t0, 2)}, feedback="build + strategy tests passed")

    sc_file = HERE / ("holdout.json" if mode == "holdout" else "scenarios.json")
    scenarios = json.load(open(sc_file))["scenarios"]
    if mode == "quick":
        scenarios = scenarios[:4]
    bin_path = engine / "target/release/mevbot"

    def run_one(idx, sc):
        rot = idx % len(RPCS)
        rpc = ",".join(RPCS[rot:] + RPCS[:rot])
        p_out = sc_dir / f"sc_{idx}.json"
        last_err = ""
        for _attempt in range(2):
            r = subprocess.run([
                str(bin_path), "backtest",
                "--scenarios", str(sc_file),
                "--rpc", rpc,
                "--params", str(params),
                "--executor-json", str(exec_json),
                "--lookback", "64",
                "--only", sc["name"],
                "--out", str(p_out),
            ], cwd=wt, env=ENV, capture_output=True, text=True, timeout=240)
            if r.returncode == 0 and p_out.is_file():
                return json.load(open(p_out))["scenarios"][0]
            last_err = (r.stderr or r.stdout)[-500:].strip()
        return {"name": sc["name"], "error": last_err, "profit_eth": 0.0, "auction_eth": 0.0, "bid_eth": 0.0, "plan_us": 0, "verify_us": 0, "route_steps": 0, "landed": False, "verified": False}

    t_run = time.time()
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
        futs = [ex.submit(run_one, i, sc) for i, sc in enumerate(scenarios)]
        rows = [f.result() for f in futs]

    score = sum(float(r["auction_eth"]) for r in rows)
    total = sum(float(r["profit_eth"]) for r in rows)
    bids = sum(float(r["bid_eth"]) for r in rows)
    landed = sum(1 for r in rows if r.get("landed"))
    verified = sum(1 for r in rows if r.get("verified"))
    plans = sorted(int(r.get("plan_us", 0)) for r in rows)
    p50_us = plans[len(plans)//2] if plans else 0
    ref = next((r for r in rows if r["name"] == "b26559892-reference"), {})
    ref_gross = float(ref.get("profit_eth", 0.0)) + float(ref.get("bid_eth", 0.0))

    lines = [f"mode {mode}: {score:.6f} ETH expected landed ({total:.6f} ETH net, {total+bids:.4f} ETH gross) over {len(rows)} scenarios, {landed} landed, {verified} verified, p50 plan {p50_us} us ({time.time()-t_run:.1f}s)"]
    lines.append(f"{'scenario':<30} {'gross':>9} {'net':>9} {'landed':>9} {'bid':>9} {'rival':>9} {'steps':>5} {'plan_us':>8}")
    for r in rows:
        g = float(r["profit_eth"]) + float(r["bid_eth"])
        riv = f"{r['rival_bid_eth']:9.4f}" if r.get("rival_bid_eth") is not None else f"{'-':>9}"
        err = f"  ERR: {r['error'].splitlines()[-1][:120]}" if r.get("error") else ""
        lines.append(f"{r['name'][:30]:<30} {g:9.4f} {r['profit_eth']:9.4f} {r['auction_eth']:9.4f} {r['bid_eth']:9.4f} {riv} {r.get('route_steps',0):5d} {r.get('plan_us',0):8d}{err}")

    report(out_path, ok=True, stage="done", score=round(score, 9),
           scenarios={r["name"]: round(float(r["auction_eth"]), 9) for r in rows},
           metrics={
               "profit_before_auction": round(total, 6),
               "gross_eth": round(total + bids, 6),
               "ref_gross_eth": round(ref_gross, 6),
               "p50_plan_us": p50_us,
               "landed": landed,
               "verified": verified,
           },
           feedback="\n".join(lines))

if __name__ == "__main__":
    main()
