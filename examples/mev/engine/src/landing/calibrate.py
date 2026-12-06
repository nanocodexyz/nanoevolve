#!/usr/bin/env python3
"""One-time builder-auction calibration against recent mainnet blocks.

Usage: MEV_CALIB_RPC=<archive/full node JSON-RPC url> [MEV_CALIB_FIRST=<block>] python3 -I calibrate.py [N_BLOCKS]
(the RPC url is read from the environment on purpose: no endpoint is committed to the repo).

For the last N blocks (default 30) it measures:
  * builder market share (fee recipient / extraData identity),
  * the winning bid: the builder's final payment tx to the proposer (wei),
  * total priority fees per block and the largest single-tx priority payout (price of a top slot).
Output is written as integers in wei to calibration.json next to this script.
"""
import json, os, sys, urllib.request

URL = os.environ.get("MEV_CALIB_RPC")
if not URL:
    sys.exit("set MEV_CALIB_RPC")
N = int(sys.argv[1]) if len(sys.argv) > 1 else 30
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def rpc(method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(URL, data=body, headers={"content-type": "application/json"})
    return json.loads(opener.open(req, timeout=60).read())["result"]


def classify(extra):
    e = extra.lower()
    for k, name in (("titan", "titan"), ("quasar", "quasar"), ("buildernet", "buildernet"),
                    ("beaver", "beaverbuild"), ("rsync", "rsync"), ("flashbots", "flashbots")):
        if k in e:
            return name
    return "other"


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))]


head = int(rpc("eth_blockNumber", []), 16)
first = int(os.environ["MEV_CALIB_FIRST"]) if os.environ.get("MEV_CALIB_FIRST") else head - N
last = first + N - 1
assert last < head, "range must end before the head"
rows = []
for n in range(first, last + 1):
    b = rpc("eth_getBlockByNumber", [hex(n), True])
    receipts = rpc("eth_getBlockReceipts", [hex(n)])
    extra = bytes.fromhex(b["extraData"][2:]).decode("utf8", "replace")
    miner = b["miner"].lower()
    base = int(b["baseFeePerGas"], 16)
    prio, top = 0, 0
    for r in receipts:
        p = (int(r["effectiveGasPrice"], 16) - base) * int(r["gasUsed"], 16)
        prio += p
        top = max(top, p)
    txs = b["transactions"]
    pay = int(txs[-1]["value"], 16) if txs and txs[-1]["from"].lower() == miner else 0
    rows.append({"n": n, "builder": classify(extra), "prio": prio, "top": top, "pay": pay})

out = {"first_block": first, "last_block": last, "blocks": N, "share_bps": {}, "wei": {}}
for name in sorted(set(r["builder"] for r in rows)):
    out["share_bps"][name] = round(10000 * sum(1 for r in rows if r["builder"] == name) / N)
pays = [r["pay"] for r in rows if r["pay"] > 0]
for label, xs in (("proposer_payment", pays), ("block_priority", [r["prio"] for r in rows]),
                  ("top_tx_payout", [r["top"] for r in rows])):
    out["wei"][label] = {"n": len(xs), **{"p%d" % int(q * 100): pct(xs, q) for q in (0.1, 0.5, 0.9)}}
print(json.dumps(out, indent=1))
with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "calibration.json"), "w") as f:
    json.dump(out, f, indent=1)
