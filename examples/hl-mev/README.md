# hl-mev — HyperLiquid MEV Bot

TigerStyle zero-allocation MEV arbitrage engine for HyperLiquid's HyperEVM (chain 999), with deterministic simulation testing (DST), Solar-compiled on-chain executor, and nanoevolve integration.

## Architecture

```
                 ┌─────────────────────────────────────────────┐
                 │              Strategy Layer                 │
                 │  SPFA neg-cycle + direct 2/3-hop scan       │
                 │  HybridMath: f64 screening → U256 exact     │
                 │  Golden-section optimal sizing               │
                 ├─────────────────────────────────────────────┤
                 │              Venue Quoters (7)               │
                 │  UniV2 │ UniV3 │ AlgebraV3 │ Solidly │      │
                 │  ERC-4626 │ HyperCore Spot │ HyperCore Perp │
                 ├─────────────────────────────────────────────┤
                 │          Pool Graph (zero-alloc)             │
                 │  512 pools, 128 tokens, 1024 edges           │
                 │  Adjacency lists, neg-log-rate edges         │
                 ├──────────┬──────────────────────────────────┤
                 │ Landing  │   Safety                          │
                 │ PGA model│   L1 staleness guard              │
                 │ JSONL PnL│   Loss cap, kill switch           │
                 ├──────────┴──────────────────────────────────┤
                 │              Execution                       │
                 │  FlashArbHL.sol (Solar-compiled, 3626 bytes) │
                 │  CoreWriter 0x3333 + L1Read 0x0807-0x080e    │
                 └─────────────────────────────────────────────┘
```

## Zero allocations

The hot path (plan → screen → quote → size → encode) allocates exactly **0 bytes**. Verified by `CountingAlloc` in `tests/hl_alloc.rs`.

All state lives in pre-allocated fixed-size arrays:
- `PoolGraph`: `[Option<PoolEntry>; 512]`, `[Edge; 1024]`
- `SearchArena`: `[f64; 128]` distances, `[u16; 128]` predecessors, `[CandidateCycle; 64]`
- `TickEntry`, `BookLevel`: stack arrays, no Vec

## DST (Deterministic Simulation Testing)

`dst/` runs seeded xoshiro256++ PRNG through a full simulated world:
- Synthetic 8-token, 12-pool market
- Fault injection: RPC timeouts, L1 staleness, CoreWriter drops, PGA spikes, reorgs, kill switch
- Invariant checking every tick
- Deterministic digest: same seeds always produce same hash

```bash
cargo run --release -- dst --seeds 25 --ticks 500
# digest: 0x28f57c7024dfdb5a  (must match across runs)
```

## Contract

`contracts/src/FlashArbHL.sol` — owner-gated multi-venue executor:
- UniV2, UniV3, AlgebraV3, Solidly swap support
- ERC-4626 vault deposit/redeem
- CoreWriter (`0x3333...3333`) for HyperCore spot integration
- L1Read precompile guards (`0x0807`–`0x080e`)
- Strict profit guard: reverts if output ≤ input

Built with Solar 0.3.1: **3,626 bytes initcode**, **3,560 bytes runtime**.

## Commands

```bash
# Build
cargo build --release

# Test (34 tests: 32 unit + 2 alloc)
cargo test --release

# DST
cargo run --release -- dst --seeds 25 --ticks 500

# Pack scenarios from mainnet data
cargo run --release -- pack \
  --data-dir /tmp/hl_mainnet_data \
  --out-eval target/scenarios.json \
  --out-holdout target/holdout.json

# Backtest
cargo run --release -- backtest --scenarios target/scenarios.json

# Shadow (live, read-only)
cargo run --release -- shadow --blocks 10
```

## Nanoevolve

`target/` contains the nanoevolve integration:
- `params.json` — default StrategyParams
- `evaluate.py` — gates: 0-alloc + DST deterministic + backtest score
- `nanoevolve.json` — evolution config (population 20, 50 generations)
- `scenarios.json` / `holdout.json` — packed eval/holdout blocks

Evolvable parameters: `min_profit_wei`, `max_priority_fee_gwei`, `screen_threshold`, `max_gas`, `cross_domain_haircut_bps`, `pga_bid_fraction`.

## Measured numbers

| Metric | Value |
|--------|-------|
| Solar contract size | 3,626 / 3,560 bytes (init/runtime) |
| Hot path allocations | 0 (verified by `hl_alloc` CountingAlloc) |
| DST digest (25 seeds × 500 ticks) | `0xac80e0a82f32067e` (0 invariant violations) |
| Eval backtest (40 HyperEVM mainnet blocks) | $266.87 net PnL (4.29 HYPE), 46/70 won (65.7%), $7.61 max DD, p50 48 μs, p99 329 μs |
| Holdout backtest (30 HyperEVM mainnet blocks) | $32.54 net PnL (0.52 HYPE), 44/60 won (73.3%), $7.10 max DD, p50 46 μs, p99 437 μs |
| Live shadow (5 HyperEVM blocks, 40 pools) | 60–157 μs plan latency, live `eth_getBlockReceipts` + HyperCore `l2Book` |
| Test count | 44 (42 unit/evm2/DST + 2 0-alloc) |
| Pool types | 7 venues (UniV2, UniV3, AlgebraV3, Solidly, ERC-4626, HyperCore Spot, HyperCore Perp) |
| Graph limits | 128 tokens max, 512 pools max, 1,024 edges max |
