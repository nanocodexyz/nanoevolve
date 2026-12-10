#!/usr/bin/env python3
"""Capture real mainnet live-backrun scenarios + zero-arb control swaps from an archive node.

Usage:
  python3 examples/mev/target_live/capture.py [options]

Connects to a local archive Ethereum node (default MEV_RPC or http://127.0.0.1:8545) with
ProxyHandler({}) to bypass HTTP proxies, scans recent mainnet blocks for real
on-chain DEX backruns (victim tx[i] followed by rival backrun tx[i+1]), and
writes examples/mev/target_live/scenarios.json.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import os
import sys
import time
import urllib.request
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
DEFAULT_RPC = os.environ.get("MEV_RPC", "http://127.0.0.1:8545").split(",")[0].strip()
DEFAULT_OUT = HERE / "scenarios.json"

# Canonical DEX swap event topics (matching examples/mev/engine/src/main.rs & updater.rs)
SWAP_TOPICS: dict[str, str] = {
    "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822": "univ2",
    "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67": "univ3",
    "0x40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f": "univ4",
    "0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140": "curve_stable",
    "0xb2e76ae99761dc136e598d4a629bb347eccb9532a5f8bbd72c18467c3c34cc98": "curve_crypto",
    "0x143f1f8e861fbdeddd5b46e844b7d3ac7b86a122f36e8c463859ee6811b1f29c": "curve_tricrypto",
    "0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b": "balancer_v2",
}
ERC20_TRANSFER_TOPIC = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"

# Minimum rival builder payment (coinbase_transfer + priority_fee): 0.0001 ETH
MIN_RIVAL_PAY_WEI = 100_000_000_000_000  # 1e14 wei = 0.0001 ETH

# Known anchor block containing a real backrun at tx 7 -> 8
ANCHOR_BLOCK = 26595037
ANCHOR_VICTIM_IDX = 7


class RpcClient:
    """Minimal proxy-bypassing JSON-RPC client."""

    def __init__(self, url: str, timeout: float = 30.0) -> None:
        self.url = url
        self.timeout = timeout
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def call(self, method: str, params: list[Any]) -> Any:
        payload = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        ).encode("utf-8")
        req = urllib.request.Request(
            self.url,
            data=payload,
            headers={"Content-Type": "application/json"},
        )
        with self._opener.open(req, timeout=self.timeout) as resp:
            body = json.loads(resp.read().decode("utf-8"))
        if "error" in body:
            raise RuntimeError(f"RPC {method} error: {body['error']}")
        return body["result"]


def hex_to_int(v: str | int | None) -> int:
    if v is None:
        return 0
    if isinstance(v, int):
        return v
    return int(v, 16)


def decode_extra_data(hex_str: str) -> str:
    raw = bytes.fromhex(hex_str[2:] if hex_str.startswith("0x") else hex_str)
    if not raw:
        return ""
    try:
        text = raw.decode("utf-8")
        cleaned = "".join(ch if 32 <= ord(ch) < 127 else "" for ch in text).strip()
        return cleaned if cleaned else hex_str
    except UnicodeDecodeError:
        return hex_str


def sum_coinbase_transfers(call_node: dict[str, Any], miner_lower: str) -> int:
    """Recursively sum non-reverted ETH transfers to block.miner from callTracer output."""
    if not call_node or call_node.get("error"):
        return 0
    total = 0
    to_addr = (call_node.get("to") or "").lower()
    if to_addr == miner_lower:
        total += hex_to_int(call_node.get("value"))
    for child in call_node.get("calls") or []:
        total += sum_coinbase_transfers(child, miner_lower)
    return total


def extract_receipt_features(receipt: dict[str, Any]) -> dict[str, Any]:
    venues: set[str] = set()
    pools: set[str] = set()
    tokens: set[str] = set()
    swap_count = 0

    for log in receipt.get("logs") or []:
        topics = log.get("topics") or []
        if not topics:
            continue
        t0 = topics[0].lower()
        addr = (log.get("address") or "").lower()
        venue = SWAP_TOPICS.get(t0)
        if venue is not None:
            swap_count += 1
            venues.add(venue)
            if venue in ("univ4", "balancer_v2") and len(topics) >= 2:
                pools.add(f"{addr}:{topics[1].lower()}")
            else:
                pools.add(addr)
        elif t0 == ERC20_TRANSFER_TOPIC:
            tokens.add(addr)

    return {
        "status": hex_to_int(receipt.get("status")),
        "gas_used": hex_to_int(receipt.get("gasUsed")),
        "eff_gas_price": hex_to_int(receipt.get("effectiveGasPrice")),
        "venues": venues,
        "pools": pools,
        "tokens": tokens,
        "swap_count": swap_count,
    }


def scan_block(
    rpc_url: str,
    block_num: int,
    min_rival_pay_wei: int,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Scan a single block and return (backrun_candidates, control_candidates)."""
    rpc = RpcClient(rpc_url)
    blk = rpc.call("eth_getBlockByNumber", [hex(block_num), True])
    if not blk:
        return [], []
    receipts = rpc.call("eth_getBlockReceipts", [hex(block_num)])
    if not receipts:
        return [], []

    txs = blk.get("transactions") or []
    if len(txs) != len(receipts):
        return [], []

    miner_lower = (blk.get("miner") or "").lower()
    base_fee = hex_to_int(blk.get("baseFeePerGas"))
    extra_data = decode_extra_data(blk.get("extraData") or "0x")
    feats = [extract_receipt_features(r) for r in receipts]

    backruns: list[dict[str, Any]] = []
    controls: list[dict[str, Any]] = []

    # Precompute all pools touched by high-priority or multi-swap later txs to filter clean controls
    tx_priority_fees = [
        max(0, f["eff_gas_price"] - base_fee) * f["gas_used"] for f in feats
    ]

    for i in range(len(txs) - 1):
        fi = feats[i]
        fj = feats[i + 1]

        # Backrun pair check: tx[i] and tx[i+1] both succeed and emit swap logs
        if fi["status"] == 1 and fj["status"] == 1 and fi["swap_count"] > 0 and fj["swap_count"] > 0:
            from_i = (txs[i].get("from") or "").lower()
            from_j = (txs[i + 1].get("from") or "").lower()
            pool_overlap = fi["pools"] & fj["pools"]
            token_overlap = fi["tokens"] & fj["tokens"]

            # Must have different senders and overlapping pools (or >=2 shared tokens with multi-swap rival)
            if from_i != from_j and (pool_overlap or (len(token_overlap) >= 2 and fj["swap_count"] >= 2)):
                rival_prio = tx_priority_fees[i + 1]
                # Trace tx[i+1] for direct coinbase payment to block.miner
                try:
                    trace_j = rpc.call(
                        "debug_traceTransaction",
                        [txs[i + 1]["hash"], {"tracer": "callTracer"}],
                    )
                    rival_coinbase = sum_coinbase_transfers(trace_j, miner_lower)
                except Exception:
                    rival_coinbase = 0

                rival_pay = rival_coinbase + rival_prio
                if rival_pay >= min_rival_pay_wei and (rival_coinbase > 0 or rival_prio >= min_rival_pay_wei):
                    # Verify victim tx[i] is not itself a coinbase-paying searcher
                    try:
                        trace_i = rpc.call(
                            "debug_traceTransaction",
                            [txs[i]["hash"], {"tracer": "callTracer"}],
                        )
                        victim_coinbase = sum_coinbase_transfers(trace_i, miner_lower)
                    except Exception:
                        victim_coinbase = 0

                    if victim_coinbase == 0:
                        combined_venues = sorted(fi["venues"] | fj["venues"])
                        tx_short = txs[i]["hash"][2:6]
                        sc_id = f"live-b{block_num}-tx{i}-{tx_short}"
                        backruns.append(
                            {
                                "id": sc_id,
                                "name": sc_id,
                                "block": block_num,
                                "parent_block": block_num - 1,
                                "victim_tx_index": i,
                                "victim_tx_hash": txs[i]["hash"],
                                "victim": {"hash": txs[i]["hash"]},
                                "rival_tx_index": i + 1,
                                "rival_tx_hash": txs[i + 1]["hash"],
                                "rival_builder_pay_wei": rival_pay,
                                "rival_coinbase_wei": rival_coinbase,
                                "rival_priority_fee_wei": rival_prio,
                                "rival_gas_used": fj["gas_used"],
                                "base_fee_wei": base_fee,
                                "builder_extra_data": extra_data,
                                "swap_venues": combined_venues,
                                "shared_pools": len(pool_overlap),
                                "is_control": False,
                            }
                        )

    # Find at most 1 clean zero-arb control swap per block (retail swap with no rival touching its pools)
    for i in range(1, len(txs) - 1):
        fi = feats[i]
        if fi["status"] != 1 or fi["swap_count"] == 0 or fi["swap_count"] > 2:
            continue
        if not (fi["venues"] & {"univ2", "univ3", "univ4"}):
            continue
        # Retail-like gas price: priority fee <= 3 gwei
        eff_prio_per_gas = max(0, fi["eff_gas_price"] - base_fee)
        if eff_prio_per_gas > 3_000_000_000:
            continue
        # Ensure tx[i+1] does not share pools or tokens with tx[i], and no later tx touches tx[i]'s pools
        if fi["pools"] & feats[i + 1]["pools"]:
            continue
        later_pool_hit = any(
            (fi["pools"] & feats[k]["pools"]) for k in range(i + 1, min(len(txs), i + 25))
        )
        if later_pool_hit:
            continue
        # Ensure tx[i] itself does not pay coinbase
        try:
            trace_i = rpc.call(
                "debug_traceTransaction",
                [txs[i]["hash"], {"tracer": "callTracer"}],
            )
            if sum_coinbase_transfers(trace_i, miner_lower) > 0:
                continue
        except Exception:
            continue

        tx_short = txs[i]["hash"][2:6]
        sc_id = f"ctrl-b{block_num}-tx{i}-{tx_short}"
        controls.append(
            {
                "id": sc_id,
                "name": sc_id,
                "block": block_num,
                "parent_block": block_num - 1,
                "victim_tx_index": i,
                "victim_tx_hash": txs[i]["hash"],
                "victim": {"hash": txs[i]["hash"]},
                "rival_tx_index": None,
                "rival_tx_hash": None,
                "rival_builder_pay_wei": 0,
                "rival_coinbase_wei": 0,
                "rival_priority_fee_wei": 0,
                "rival_gas_used": 0,
                "base_fee_wei": base_fee,
                "builder_extra_data": extra_data,
                "swap_venues": sorted(fi["venues"]),
                "shared_pools": 0,
                "is_control": True,
            }
        )
        break

    return backruns, controls


def select_diverse_backruns(
    candidates: list[dict[str, Any]], target_count: int
) -> list[dict[str, Any]]:
    """Select diverse genuine backruns across blocks, venues, builders, and payment tiers."""
    # Sort deterministically: anchor first, then direct coinbase > 0, shared_pools > 0, higher pay
    def sort_key(c: dict[str, Any]) -> tuple[Any, ...]:
        is_anchor = 1 if (c["block"] == ANCHOR_BLOCK and c["victim_tx_index"] == ANCHOR_VICTIM_IDX) else 0
        has_cb = 1 if c["rival_coinbase_wei"] > 0 else 0
        has_pool = 1 if c["shared_pools"] > 0 else 0
        return (-is_anchor, -has_cb, -has_pool, -c["rival_builder_pay_wei"], c["block"], c["victim_tx_index"])

    ordered = sorted(candidates, key=sort_key)
    selected: list[dict[str, Any]] = []
    used_blocks: set[int] = set()
    venue_counts: dict[str, int] = {}
    builder_counts: dict[str, int] = {}

    # 1. Always take anchor first if present
    for c in ordered:
        if c["block"] == ANCHOR_BLOCK and c["victim_tx_index"] == ANCHOR_VICTIM_IDX:
            selected.append(c)
            used_blocks.add(c["block"])
            for v in c["swap_venues"]:
                venue_counts[v] = venue_counts.get(v, 0) + 1
            builder_counts[c["builder_extra_data"]] = builder_counts.get(c["builder_extra_data"], 0) + 1
            break

    # 2. Greedy diversity pass: prefer unseen venues, distinct blocks, direct coinbase, varied payment tiers
    def pay_tier(wei: int) -> str:
        eth = wei / 1e18
        if eth >= 0.01:
            return "large"
        if eth >= 0.001:
            return "medium"
        return "small"

    tier_counts: dict[str, int] = {}
    for c in selected:
        t = pay_tier(c["rival_builder_pay_wei"])
        tier_counts[t] = tier_counts.get(t, 0) + 1

    remaining = [c for c in ordered if c["block"] not in used_blocks]
    while len(selected) < target_count and remaining:
        best_idx = 0
        best_score = -1e9
        for idx, c in enumerate(remaining):
            if c["block"] in used_blocks:
                continue
            sc = 0.0
            if c["rival_coinbase_wei"] > 0:
                sc += 5.0
            if c["shared_pools"] > 0:
                sc += 3.0
            # Reward rarer venues
            for v in c["swap_venues"]:
                sc += 4.0 / (1.0 + venue_counts.get(v, 0))
            # Reward rarer builders
            sc += 2.0 / (1.0 + builder_counts.get(c["builder_extra_data"], 0))
            # Reward balanced payment tiers
            t = pay_tier(c["rival_builder_pay_wei"])
            sc += 3.0 / (1.0 + tier_counts.get(t, 0))
            if sc > best_score:
                best_score = sc
                best_idx = idx

        chosen = remaining.pop(best_idx)
        if chosen["block"] in used_blocks:
            continue
        selected.append(chosen)
        used_blocks.add(chosen["block"])
        for v in chosen["swap_venues"]:
            venue_counts[v] = venue_counts.get(v, 0) + 1
        builder_counts[chosen["builder_extra_data"]] = builder_counts.get(chosen["builder_extra_data"], 0) + 1
        t = pay_tier(chosen["rival_builder_pay_wei"])
        tier_counts[t] = tier_counts.get(t, 0) + 1

    selected.sort(key=lambda c: (c["block"], c["victim_tx_index"]))
    return selected


def select_controls(
    controls: list[dict[str, Any]], used_blocks: set[int], target_count: int
) -> list[dict[str, Any]]:
    """Select zero-arb control swaps from blocks not already used by backruns."""
    eligible = [c for c in controls if c["block"] not in used_blocks]
    eligible.sort(key=lambda c: (c["block"], c["victim_tx_index"]))
    if len(eligible) <= target_count:
        return eligible
    # Spread evenly across the scanned range
    step = len(eligible) / target_count
    return [eligible[int(i * step)] for i in range(target_count)]


def main() -> None:
    ap = argparse.ArgumentParser(description="Capture real mainnet live-backrun scenarios")
    ap.add_argument("--rpc", default=DEFAULT_RPC, help="Archive node RPC URL")
    ap.add_argument("--start-block", type=int, default=26595000, help="Start block (inclusive)")
    ap.add_argument("--end-block", type=int, default=26595780, help="End block (inclusive)")
    ap.add_argument("--stride", type=int, default=3, help="Block stride (scans ~260 blocks by default)")
    ap.add_argument("--backruns", type=int, default=12, help="Target number of backrun scenarios (10-15)")
    ap.add_argument("--controls", type=int, default=3, help="Target number of zero-arb control swaps (2-3)")
    ap.add_argument("--min-pay-wei", type=int, default=MIN_RIVAL_PAY_WEI, help="Minimum rival payment in wei")
    ap.add_argument("--workers", type=int, default=12, help="Concurrent RPC worker threads")
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT, help="Output scenarios.json path")
    args = ap.parse_args()

    blocks = list(range(args.start_block, args.end_block + 1, max(1, args.stride)))
    if ANCHOR_BLOCK not in blocks and args.start_block <= ANCHOR_BLOCK <= args.end_block:
        blocks.append(ANCHOR_BLOCK)
    blocks = sorted(set(blocks))

    t0 = time.time()
    print(
        f"Scanning {len(blocks)} mainnet blocks ({blocks[0]}..{blocks[-1]}, stride={args.stride}) via {args.rpc} ...",
        file=sys.stderr,
    )

    all_backruns: list[dict[str, Any]] = []
    all_controls: list[dict[str, Any]] = []
    errors = 0

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = {
            ex.submit(scan_block, args.rpc, b, args.min_pay_wei): b for b in blocks
        }
        done = 0
        for fut in concurrent.futures.as_completed(futs):
            done += 1
            b = futs[fut]
            try:
                brs, ctrls = fut.result()
                all_backruns.extend(brs)
                all_controls.extend(ctrls)
            except Exception as e:
                errors += 1
                print(f"  block {b} error: {e}", file=sys.stderr)
            if done % 50 == 0 or done == len(blocks):
                print(
                    f"  progress {done}/{len(blocks)} blocks ({time.time() - t0:.1f}s): "
                    f"{len(all_backruns)} backrun candidates, {len(all_controls)} control candidates, {errors} errors",
                    file=sys.stderr,
                )

    selected_backruns = select_diverse_backruns(all_backruns, args.backruns)
    used_blocks = {c["block"] for c in selected_backruns}
    selected_controls = select_controls(all_controls, used_blocks, args.controls)

    scenarios = selected_backruns + selected_controls
    doc = {
        "description": (
            f"Real mainnet live-backrun replay benchmark: {len(selected_backruns)} verified on-chain "
            f"DEX backruns + {len(selected_controls)} zero-arb control swaps captured from blocks "
            f"{blocks[0]}..{blocks[-1]}"
        ),
        "captured_at_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "scan_range": {
            "start_block": blocks[0],
            "end_block": blocks[-1],
            "blocks_scanned": len(blocks),
            "stride": args.stride,
            "total_backrun_candidates": len(all_backruns),
            "total_control_candidates": len(all_controls),
        },
        "scenarios": scenarios,
    }

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")

    print(
        f"\nWrote {len(scenarios)} scenarios ({len(selected_backruns)} backruns + {len(selected_controls)} controls) "
        f"to {args.out} in {time.time() - t0:.1f}s",
        file=sys.stderr,
    )
    print(f"{'id':<26} {'type':<7} {'tx':>7} {'rival_eth':>10} {'cb_eth':>10} {'builder':<20} {'venues'}")
    for s in scenarios:
        kind = "control" if s["is_control"] else "backrun"
        tx_pair = f"{s['victim_tx_index']}->{s['rival_tx_index']}" if not s["is_control"] else str(s["victim_tx_index"])
        print(
            f"{s['id']:<26} {kind:<7} {tx_pair:>7} "
            f"{s['rival_builder_pay_wei'] / 1e18:10.6f} {s['rival_coinbase_wei'] / 1e18:10.6f} "
            f"{s['builder_extra_data'][:20]:<20} {','.join(s['swap_venues'])}"
        )


if __name__ == "__main__":
    main()
