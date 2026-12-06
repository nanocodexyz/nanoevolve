#!/usr/bin/env python3
import json, os, subprocess, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
ENGINE = ROOT / "examples/mev/engine"
SCENARIOS = ROOT / "examples/mev/target/scenarios.json"
PARAMS = ROOT / "examples/mev/target_v2/params.json"
RPC = os.environ.get("MEV_RPC", "http://100.98.161.1:8545,http://100.86.159.3:8545,http://100.82.229.47:8545")
ENV = {**os.environ, "NO_PROXY": (os.environ.get("NO_PROXY", "") + ",100.64.0.0/10").lstrip(",")}

def fail(msg):
    print(json.dumps({"score": 0.0, "metrics": {}, "error": msg}))
    sys.exit(0)

# 1. Enforce TigerStyle strategy tests (including zero-allocation check) and build release mevbot
t = subprocess.run(["cargo", "test", "--release", "--lib", "strategy::tests::plan_is_allocation_free", "--quiet"], cwd=ENGINE, env=ENV, capture_output=True, text=True)
if t.returncode != 0:
    fail("zero-alloc test failed: " + (t.stderr or t.stdout)[-1000:])
b = subprocess.run(["cargo", "build", "--release", "--bin", "mevbot", "--quiet"], cwd=ENGINE, env=ENV, capture_output=True, text=True)
if b.returncode != 0:
    fail("cargo build failed: " + (b.stderr or b.stdout)[-1000:])

# 2. Run cached backtest over all 11 eval scenarios
with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
    out_path = tf.name
try:
    r = subprocess.run([
        str(ENGINE / "target/release/mevbot"), "backtest",
        "--scenarios", str(SCENARIOS),
        "--rpc", RPC,
        "--params", str(PARAMS),
        "--lookback", "16",
        "--out", out_path,
    ], cwd=ROOT, env=ENV, capture_output=True, text=True, timeout=300)
    if r.returncode != 0:
        fail("backtest failed: " + (r.stderr or r.stdout)[-1000:])
    data = json.load(open(out_path))
finally:
    try: os.unlink(out_path)
    except OSError: pass

ref = next((s for s in data["scenarios"] if s["name"] == "b26559892-reference"), {})
ref_gross = float(ref.get("profit_eth", 0.0)) + float(ref.get("bid_eth", 0.0))
print(json.dumps({
    "score": round(float(data["auction_eth"]), 6),
    "metrics": {
        "auction_eth": round(float(data["auction_eth"]), 6),
        "total_eth": round(float(data["total_eth"]), 6),
        "ref_gross_eth": round(ref_gross, 6),
        "p50_plan_us": int(data["p50_plan_us"]),
        "verified": int(data["verified"]),
        "landed": int(data["landed"]),
    },
    "summary": f"expected_landed={data['auction_eth']:.4f} ETH, net={data['total_eth']:.4f} ETH, ref_gross={ref_gross:.4f} ETH, p50={data['p50_plan_us']}us, landed={data['landed']}/11",
}))
