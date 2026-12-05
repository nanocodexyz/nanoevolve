#!/usr/bin/env python3
"""Builds scenarios.json and holdout.json: recent mainnet blocks whose victim (a large swap on a major
WETH pool) left a cross-pool price gap that a backrun can close.

  ./find_scenarios.py scan     # getLogs over sampled windows -> big swaps on the pool universe
  ./find_scenarios.py rank     # receipts + pool prices -> analytic post-victim price gap per candidate
  ./find_scenarios.py fork N   # replay the top N candidates on anvil forks with the baseline searcher
  ./find_scenarios.py select   # write scenarios.json (eval) and holdout.json (disjoint)

Intermediate files go to $MEV_FIND_DIR (default ~/.cache/mev-backrun-eval/find). RPCs: MEV_SCAN_RPCS
(comma-separated, round-robin, for logs and receipts) and MEV_FORK_RPC (anvil's fork URL, as in
evaluate.py). Archive state is identical across providers, so anvil's fork cache is too.
"""
import concurrent.futures
import json
import os
import random
import sys
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
WORK = os.path.expanduser(os.environ.get("MEV_FIND_DIR", "~/.cache/mev-backrun-eval/find"))
RPCS = os.environ.get("MEV_SCAN_RPCS", "https://eth.drpc.org").split(",")

WETH = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"
TOKENS = {"USDC": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "USDT": "0xdac17f958d2ee523a2206206994597c13d831ec7",
          "DAI": "0x6b175474e89094c44da98b954eedeac495271d0f", "WBTC": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599"}
# The pool universe: (address, kind, quote token, fee in ppm, label). Every pool pairs WETH with the quote.
POOLS = [
    ("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640", "v3", "USDC", 500, "univ3-usdc-5"),
    ("0x8ad599c3a0ff1de082011efddc58f1908eb6e6d8", "v3", "USDC", 3000, "univ3-usdc-30"),
    ("0xe0554a476a092703abdb3ef35c80e0d76d32939f", "v3", "USDC", 100, "univ3-usdc-1"),
    ("0x7bea39867e4169dbe237d55c8242a8f2fcdcc387", "v3", "USDC", 10000, "univ3-usdc-100"),
    ("0x11b815efb8f581194ae79006d24e0d814b7697f6", "v3", "USDT", 500, "univ3-usdt-5"),
    ("0x4e68ccd3e89f51c3074ca5072bbac773960dfa36", "v3", "USDT", 3000, "univ3-usdt-30"),
    ("0xc7bbec68d12a0d1830360f8ec58fa599ba1b0e9b", "v3", "USDT", 100, "univ3-usdt-1"),
    ("0x4585fe77225b41b697c938b018e2ac67ac5a20c0", "v3", "WBTC", 500, "univ3-wbtc-5"),
    ("0xcbcdf9626bc03e24f779434178a73a0b4bad62ed", "v3", "WBTC", 3000, "univ3-wbtc-30"),
    ("0x60594a405d53811d3bc4766596efd80fd545a270", "v3", "DAI", 500, "univ3-dai-5"),
    ("0xc2e9f25be6257c210d7adf0d4cd6e3e881ba25f8", "v3", "DAI", 3000, "univ3-dai-30"),
    ("0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc", "v2", "USDC", 3000, "univ2-usdc"),
    ("0x0d4a11d5eeaac28ec3f61d100daf4d40471f1852", "v2", "USDT", 3000, "univ2-usdt"),
    ("0xa478c2975ab1ea89e8196811f51a7b7ade33eb11", "v2", "DAI", 3000, "univ2-dai"),
    ("0xbb2b8038a1640196fbe3e38816f3e67cba72d940", "v2", "WBTC", 3000, "univ2-wbtc"),
    ("0x397ff1542f962076d0bfe58ea045ffa2d347aca0", "v2", "USDC", 3000, "sushi-usdc"),
    ("0x06da0fd433c1a5d7a4faa01111c044910a184553", "v2", "USDT", 3000, "sushi-usdt"),
    ("0xc3d03e4f041fd4cd388c549ee2a29a9e5075882f", "v2", "DAI", 3000, "sushi-dai"),
    ("0xceff51756c56ceffca006cd410b03ffc46dd3a58", "v2", "WBTC", 3000, "sushi-wbtc"),
]
BY_ADDR = {p[0]: p for p in POOLS}
V2_SWAP = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"
V2_SYNC = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1"
V3_SWAP = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
MIN_WETH = {"v3": 60 * 10**18, "v2": 10 * 10**18}

_n = [0]


def rpc(method, params, url=None, tries=8):
    for attempt in range(tries):
        u = url or RPCS[_n[0] % len(RPCS)]
        _n[0] += 1
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        req = urllib.request.Request(u, data=body, headers={"Content-Type": "application/json", "User-Agent": "curl/8"})
        try:
            with urllib.request.urlopen(req, timeout=45) as r:
                resp = json.loads(r.read())
            if "error" in resp:
                raise RuntimeError(str(resp["error"])[:200])
            return resp["result"]
        except Exception as e:
            err = e
            time.sleep(min(30, 1.5 * 2**attempt) * (0.5 + random.random()))
    raise RuntimeError(f"{method} failed: {err}")


def save(name, obj):
    os.makedirs(WORK, exist_ok=True)
    with open(os.path.join(WORK, name), "w") as f:
        json.dump(obj, f, indent=1)


def load(name):
    return json.load(open(os.path.join(WORK, name)))


def s256(h):
    v = int(h, 16)
    return v - 2**256 if v >= 2**255 else v


def weth_amount(pool, data):
    """|WETH| moved by a Swap log of a universe pool."""
    addr, kind, quote, _, _ = pool
    weth_is_0 = WETH < TOKENS[quote]
    words = [data[2 + 64 * i: 2 + 64 * (i + 1)] for i in range((len(data) - 2) // 64)]
    if kind == "v3":
        a0, a1 = s256(words[0]), s256(words[1])
        return abs(a0 if weth_is_0 else a1)
    a0in, a1in, a0out, a1out = (int(w, 16) for w in words[:4])
    return (a0in + a0out) if weth_is_0 else (a1in + a1out)


def scan(windows=14, size=4000, days=60):
    latest = int(rpc("eth_blockNumber", []), 16)
    lo = latest - days * 7200
    starts = [lo + i * (latest - 2000 - size - lo) // (windows - 1) for i in range(windows)]
    found, done = {}, []
    if os.path.exists(os.path.join(WORK, "scan.json")):
        prev = load("scan.json")
        latest, done = prev["latest"], prev.get("done", [])
        found = {c["tx"]: c for c in prev["candidates"]}
        lo = latest - days * 7200
        starts = [lo + i * (latest - 2000 - size - lo) // (windows - 1) for i in range(windows)]
    for s in starts:
        for a in range(s, s + size, 2000):
            if a in done:
                continue
            for lg in get_logs(a, a + 1999):
                pool = BY_ADDR.get(lg["address"].lower())
                if not pool:
                    continue
                amt = weth_amount(pool, lg["data"])
                if amt >= MIN_WETH[pool[1]]:
                    h = lg["transactionHash"]
                    prev = found.get(h)
                    if not prev or prev["weth"] < amt / 1e18:
                        found[h] = {"tx": h, "block": int(lg["blockNumber"], 16), "pool": pool[0],
                                    "label": pool[4], "weth": amt / 1e18, "kind": pool[1]}
            done.append(a)
            print(f"window {a}: {len(found)} candidates", flush=True)
            save("scan.json", {"latest": latest, "done": done,
                               "candidates": sorted(found.values(), key=lambda c: -c["weth"])})


def get_logs(a, b):
    """Swap logs of the universe in [a, b]; halves the range when a provider refuses it."""
    try:
        return rpc("eth_getLogs", [{"fromBlock": hex(a), "toBlock": hex(b), "address": [p[0] for p in POOLS],
                                    "topics": [[V2_SWAP, V3_SWAP]]}], tries=3)
    except RuntimeError:
        if b - a < 50:
            raise
        m = (a + b) // 2
        return get_logs(a, m) + get_logs(m + 1, b)


def price_from_v3(sqrt_hex):
    return (int(sqrt_hex, 16) / 2**96) ** 2  # token1 per token0 (raw units)


def pool_price(pool, block):
    """token1/token0 raw price at block (end of block)."""
    addr, kind = pool[0], pool[1]
    if kind == "v3":
        r = rpc("eth_call", [{"to": addr, "data": "0x3850c7bd"}, hex(block)])
        return price_from_v3("0x" + r[2:66])
    r = rpc("eth_call", [{"to": addr, "data": "0x0902f1ac"}, hex(block)])
    r0, r1 = int(r[2:66], 16), int(r[66:130], 16)
    return r1 / r0 if r0 else 0.0


def analyze(c):
    tx = rpc("eth_getTransactionByHash", [c["tx"]])
    rec = rpc("eth_getTransactionReceipt", [c["tx"]])
    if rec["status"] != "0x1" or not tx.get("to") or tx["type"] not in ("0x0", "0x2"):
        return None
    post = {}  # pool -> price right after the victim (from its own logs)
    for lg in rec["logs"]:
        a = lg["address"].lower()
        if a not in BY_ADDR:
            continue
        t0 = lg["topics"][0]
        if t0 == V3_SWAP:
            post[a] = price_from_v3("0x" + lg["data"][2 + 128: 2 + 192])
        elif t0 == V2_SYNC:
            r0, r1 = int(lg["data"][2:66], 16), int(lg["data"][66:130], 16)
            post[a] = r1 / r0 if r0 else 0.0
    quote = BY_ADDR[c["pool"]][2]
    pools = [p for p in POOLS if p[2] == quote]
    prices, fees = {}, {}
    for p in pools:
        prices[p[0]] = post[p[0]] if p[0] in post else pool_price(p, c["block"] - 1)
        fees[p[0]] = p[3] / 1e6
    best = (-1.0, None, None)
    for a in prices:
        for b in prices:
            if a != b and prices[a] and prices[b]:
                gap = prices[a] / prices[b] - 1 - fees[a] - fees[b]
                if gap > best[0]:
                    best = (gap, BY_ADDR[a][4], BY_ADDR[b][4])
    nonce_ok = int(rpc("eth_getTransactionCount", [tx["from"], hex(c["block"] - 1)]), 16) == int(tx["nonce"], 16)
    hdr = rpc("eth_getBlockByNumber", [hex(c["block"]), False])
    c = dict(c, gap=best[0], gap_pools=[best[1], best[2]], nonce_ok=nonce_ok,
             index=int(tx["transactionIndex"], 16), timestamp=int(hdr["timestamp"], 16),
             base_fee=int(hdr["baseFeePerGas"], 16),
             victim={k: tx.get(k) for k in ("hash", "from", "to", "input", "value", "gas", "nonce", "gasPrice",
                                             "maxFeePerGas", "maxPriorityFeePerGas")})
    if tx["type"] == "0x0":
        c["victim"]["maxFeePerGas"] = c["victim"]["maxPriorityFeePerGas"] = None
    return c


# Contracts of searcher bots whose own transactions check conditions that a replay breaks (and that are
# not users to backrun anyway).
BOTS = {"0x51c72848c68a965f66fa7a88855f9f7784502a7f", "0x0000000000bbf5c5fd284e657f01bd000933c96d"}


def rank(per_label=16, per_window=3):
    cands = load("scan.json")["candidates"]
    try:
        old = {c["tx"]: c for c in load("ranked.json")}
    except Exception:
        old = {}
    # The largest swaps, at most per_label per pool (so V2 victims are not crowded out by V3 size) and
    # per_window per pool and 2000-block window (so one volatile hour does not fill the set).
    per, win, picked = {}, {}, []
    for c in cands:
        w = (c["label"], c["block"] // 2000)
        if per.get(c["label"], 0) < per_label and win.get(w, 0) < per_window:
            per[c["label"]] = per.get(c["label"], 0) + 1
            win[w] = win.get(w, 0) + 1
            picked.append(c)
    out = list(old.values())
    picked = [c for c in picked if c["tx"] not in old]
    with concurrent.futures.ThreadPoolExecutor(6) as ex:
        for r in ex.map(lambda c: _safe(analyze, c), picked):
            if r:
                out.append(r)
                print(f"{r['label']:<16} {r['weth']:>8.1f} WETH gap {r['gap'] * 1e4:>7.1f} bps nonce_ok={r['nonce_ok']} "
                      f"idx={r['index']}", flush=True)
    out.sort(key=lambda c: -c["gap"])
    save("ranked.json", out)


def _safe(f, *a):
    try:
        return f(*a)
    except Exception as e:
        print("skip:", e, flush=True)
        return None


def to_scenario(c, i):
    return {"name": f"b{c['block']}-{c['label']}-{c['tx'][2:6]}", "block": c["block"], "fork_block": c["block"] - 1,
            "timestamp": c["timestamp"], "base_fee": c["base_fee"], "pool_label": c["label"],
            "victim": c["victim"],
            "note": f"{c['weth']:.1f} WETH swap on {c['label']} (tx index {c['index']}); analytic post-victim gap "
                    f"{c['gap'] * 1e4:.1f} bps after fees between {c['gap_pools'][0]} and {c['gap_pools'][1]}"}


def fork(n, jobs=4):
    sys.path.insert(0, HERE)
    import evaluate as ev
    ranked = [c for c in load("ranked.json") if c["nonce_ok"] and c["victim"]["to"].lower() not in BOTS]
    # The top of the gap ranking, plus some with small or no gaps so that scenarios mix easy and hard.
    pos, win = [], {}
    for c in ranked:  # at most 3 per 2000-block window, so one volatile hour does not fill the set
        w = c["block"] // 2000
        if c["gap"] > 0 and win.get(w, 0) < 3 and len(pos) < n:
            win[w] = win.get(w, 0) + 1
            pos.append(c)
    neg = [c for c in ranked if c["gap"] <= 0][: max(2, n // 4)]
    todo = pos + neg
    done = {}
    try:
        done = {r["scenario"]["victim"]["hash"]: r for r in load("forked.json")
                if "infrastructure" not in r["error"] and "timed out" not in r["error"]
                and "reverted on chain" not in r["error"]}
    except Exception:
        pass
    scratch = os.path.join(WORK, "scratch")
    os.makedirs(scratch, exist_ok=True)
    project = ev.prepare_project(os.path.abspath(os.path.join(HERE, "../../..")), scratch)
    ok, log = ev.build(project)
    assert ok, log
    bytecode = json.load(open(os.path.join(project, "out/FlashArb.sol/FlashArb.json")))["bytecode"]["object"]

    def one(c):
        sc = to_scenario(c, 0)
        if c["tx"] in done:
            return done[c["tx"]]
        t = time.time()
        r = ev.evaluate_scenario(sc, project, bytecode, scratch)
        r.update(scenario=sc, gap=c["gap"], kind=c["kind"], secs=round(time.time() - t, 1))
        print(f"{sc['name']:<34} profit {r['profit_eth']:.6f} ETH gap {c['gap'] * 1e4:.1f} bps "
              f"{r['secs']} s {r['error'][:120]}", flush=True)
        return r

    with concurrent.futures.ThreadPoolExecutor(jobs) as ex:
        for r in ex.map(one, todo):
            done[r["scenario"]["victim"]["hash"]] = r
            save("forked.json", list(done.values()))


MAX_BASELINE_ETH = 40
# The sets as built (block, victim tx hash prefix), picked by hand from forked.json: quick mode's first four
# mix three profitable scenarios with one where the baseline finds nothing, both sets mix sizes, and a
# few zero-baseline scenarios leave room for routes the baseline does not try. Empty lists fall back to
# the automatic split below.
PICK_EVAL = ["26562248", "26561907", "26366777", "26564176", "26170684", "26236841", "26334710", "26399654",
             "26464072", "26563404"]
PICK_HOLDOUT = ["26235788", "26366217", "26398869", "26529495", "26564125", "26334495"]


def select(n_eval=10, n_hold=6):
    if PICK_EVAL:
        rows = {str(r["scenario"]["block"]): r for r in load("forked.json") if not r["error"]}
        return write_sets([rows[b] for b in PICK_EVAL], [rows[b] for b in PICK_HOLDOUT])
    # Replayable, no harness errors, and no outliers from flash-crash blocks (they would dominate the sum).
    rows = [r for r in load("forked.json") if not r["error"] and r["profit_eth"] <= MAX_BASELINE_ETH]
    rows.sort(key=lambda r: r["scenario"]["block"])
    prof = [r for r in rows if r["profit_eth"] > 0]
    zero = [r for r in rows if r["profit_eth"] <= 0]
    # Alternate profitable scenarios between the sets (and a few unprofitable ones for headroom).
    ev_set, ho_set = [], []
    for i, r in enumerate(prof):
        (ev_set if i % 8 not in (1, 4, 6) else ho_set).append(r)
    for i, r in enumerate(zero):
        (ev_set if i % 2 == 0 else ho_set).append(r)
    ev_set, ho_set = ev_set[:n_eval], ho_set[:n_hold]
    # Quick mode evaluates the first four eval scenarios: put two profitable ones up front.
    ev_set.sort(key=lambda r: (r["profit_eth"] <= 0, r["scenario"]["block"]))
    head = [r for r in ev_set if r["profit_eth"] > 0][:3] + [r for r in ev_set if r["profit_eth"] <= 0][:1]
    ev_set = head + sorted([r for r in ev_set if r not in head], key=lambda r: r["scenario"]["block"])
    write_sets(ev_set, ho_set)


def write_sets(ev_set, ho_set):
    for name, rows_, path in (("eval", ev_set, "scenarios.json"), ("holdout", ho_set, "holdout.json")):
        scs = []
        for r in rows_:
            sc = dict(r["scenario"])
            sc["name"] = f"b{sc['block']}-{sc['pool_label']}-{sc['victim']['hash'][2:6]}"
            sc["note"] += f"; baseline profit when built: {r['profit_eth']:.6f} ETH"
            scs.append(sc)
        with open(os.path.join(HERE, path), "w") as f:
            json.dump({"description": f"MEV backrun {name} set built by find_scenarios.py", "scenarios": scs}, f,
                      indent=1)
        print(name, [(s["name"], round(r["profit_eth"], 5)) for s, r in zip(scs, rows_)])


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "scan":
        scan()
    elif cmd == "rank":
        rank()
    elif cmd == "fork":
        fork(int(sys.argv[2]) if len(sys.argv) > 2 else 24, int(os.environ.get("MEV_FIND_JOBS", "4")))
    elif cmd == "select":
        select()
