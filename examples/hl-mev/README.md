# hl-mev — HyperLiquid MEV Bot

TigerStyle zero-allocation MEV arbitrage engine for HyperLiquid's HyperEVM (chain 999), with deterministic simulation testing (DST), Solar-compiled on-chain executor, and nanoevolve integration. Covers **10 venues**: 7 EVM/HyperCore venues plus HIP-1 (native token bridge), HIP-2 (Hyperliquidity AMM), HIP-3 (builder-deployed perp DEXs), and HIP-4 (outcome markets).

## Architecture

```
                 ┌─────────────────────────────────────────────┐
                 │              Strategy Layer                 │
                 │  SPFA neg-cycle + direct 2/3-hop scan       │
                 │  HybridMath: f64 screening -> U256 exact    │
                 │  Golden-section optimal sizing              │
                 ├─────────────────────────────────────────────┤
                 │              Venue Quoters (10)             │
                 │  UniV2 | UniV3 | AlgebraV3 | Solidly |     │
                 │  ERC-4626 | HyperCore Spot | HyperCore Perp│
                 │  HIP-2 Hyperliquidity | HIP-3 Perp DEX     │
                 │  HIP-4 Outcome Markets                     │
                 ├─────────────────────────────────────────────┤
                 │          Pool Graph (zero-alloc)            │
                 │  512 pools, 128 tokens, 1024 edges          │
                 │  Adjacency lists, neg-log-rate edges        │
                 ├──────────┬──────────────────────────────────┤
                 │ Landing  │   Safety                         │
                 │ PGA model│   L1 staleness guard             │
                 │ JSONL PnL│   Loss cap, kill switch          │
                 ├──────────┴──────────────────────────────────┤
                 │              Execution                      │
                 │  FlashArbHL.sol (Solar, 5086 bytes runtime) │
                 │  CoreWriter 0x3333 + L1Read 0x0807-0x080e  │
                 └─────────────────────────────────────────────┘
```

## HIP-1: Native Token Bridge

HIP-1 is HyperLiquid's native token standard — HYPE and other native tokens live on HyperCore L1 and are bridgeable to HyperEVM as EVM-compatible ERC-20s. The engine:

- **Registry** (`hip1.rs`): static table of all native tokens (HYPE, PURR, UBTC, LHYPE, UETH, USDT0, etc.) keyed by EVM contract address and HyperCore token index.
- **Bridge encoding** (`encode_erc20_bridge_to_core`): encodes bridging calldata to the system address derived from the native token contract address (system addr = `keccak256(abi.encode(addr)) >> 12`).
- **CoreWriter SpotSend** (`encode_corewriter_spot_send`): encodes a `CoreWriter.spotSend` call targeting `0x3333...3333` for direct L1 spot transfers.
- **Dutch auction** (`DeployAuctionState`): tracks the HyperEVM gas auction (start/end gas, duration) and projects the current gas price for optimal timing.
- **Fault injection** (DST): L1Read staleness ticks test bridge latency and stale-price guards.

## HIP-2: Hyperliquidity (Automated Market Making)

HIP-2 is HyperLiquid's native on-chain AMM built on HyperCore liquidity. The engine models it as a geometric grid market maker:

- **Grid quoter** (`hip2.rs`): simulates the `n_orders x grid_spacing_bps` geometric order grid for both buy and sell. `quote()` walks grid levels from `ref_px_raw` outward; `apply_swap()` consumes inventory.
- **Tick rebalance** (`advance_tick`): models the 3-second tick interval rebalance — after `tick_interval_secs`, the reference price snaps to the latest oracle, shifting the entire grid.
- **Pre-rebalance edge** (`pre_rebalance_edge_bps`): detects when a stale HIP-2 grid is about to rebalance, exposing a cross-venue arb between the HIP-2 grid and other AMMs.
- **Live telemetry**: `hip-shadow` measured **526 active grids** at block 53277777.
- **Fault injection** (DST): HIP-2 tick drift scenarios inject late/missed ticks to verify the rebalance guard fires correctly.

## HIP-3: Builder-Deployed Perpetual DEXs

HIP-3 allows HyperCore builders to deploy their own perpetual DEX markets (custom fee tiers, oracle sources, funding rates). The engine:

- **DEX registry** (`Hip3DexId`): 10 known builder DEXs on mainnet — `xyz`, `flx`, `vntl`, `hyna`, `km`, `cash`, `para`, `mkts`, `io`, `abcd`.
- **Asset indexing** (`hip3_asset_id`): 32-bit asset ID packing DEX index (high 16 bits) + market index (low 16 bits) for O(1) cross-DEX comparison.
- **Perp quoter** (`hip3.rs`): orderbook-based quote (walks bid/ask levels for fill) with margin/OI cap guards, halt detection, and oracle-price deviation check.
- **Cross-DEX scanner** (`scan_hip3_opportunities`): detects when the same underlying asset trades at different marks or oracle prices across two HIP-3 DEXs (or vs. native HyperCore perps), or when a DEX mark diverges from the oracle by more than `oracle_band_bps`.
- **CoreWriter encoding**: `encode_corewriter_limit_order` and `encode_corewriter_usd_class_transfer` produce zero-alloc calldata for HIP-3 perp entries.
- **Live telemetry**: `hip-shadow` measured **342 markets across 10 DEXs** at block 53277777.
- **Fault injection** (DST): builder-perp funding rate spikes, margin limit violations, and perp halt injection.

## HIP-4: Outcome Markets

HIP-4 is HyperLiquid's binary prediction/outcome market layer. Each outcome has YES and NO tokens that sum to $1 at settlement. The engine:

- **Outcome quoter** (`hip4.rs`): dual-sided book (YES asks + NO asks); `quote()` fills the cheaper side; `apply_swap()` consumes levels.
- **Parity scanner** (`scan_hip4_opportunities`): detects when `yes_ask + no_ask < 1.0 - fee` (profitable complete-set buy) or when a YES/NO ask is severely dislocated from implied probability.
- **Barrier scanner**: detects outcome markets near expiry where probability should approach 0 or 1 but the book shows the opposite.
- **Outcome metadata** (`Hip4OutcomeMeta`): tracks expiry timestamp, settlement oracle, halt flag; `hip4_outcome_address()` derives the EVM token address from the outcome ID.
- **Live telemetry**: `hip-shadow` measured **322 active outcome markets** at block 53277777.
- **Fault injection** (DST): outcome settlement events, halt injection, and expired-market guards.

## Zero allocations

The hot path (plan -> screen -> quote -> size -> encode) allocates exactly **0 bytes** across all 10 venues including HIP-1/2/3/4. Verified by `CountingAlloc` in `tests/hl_alloc.rs`.

All state lives in pre-allocated fixed-size arrays:
- `PoolGraph`: `[Option<PoolEntry>; 512]`, `[Edge; 1024]`
- `SearchArena`: `[f64; 128]` distances, `[u16; 128]` predecessors, `[CandidateCycle; 64]`
- `TickEntry`, `BookLevel`: stack arrays, no Vec
- `Hip3SignalSet`, `Hip4SignalSet`: fixed-capacity signal buffers

## DST (Deterministic Simulation Testing)

`dst/` runs seeded xoshiro256++ PRNG through a full simulated world:
- Synthetic 8-token, 12-pool market covering all 10 venue types
- Fault injection: RPC timeouts, L1 staleness, CoreWriter drops, PGA spikes, reorgs, kill switch
- **HIP-1**: L1Read stale ticks, bridge latency, Dutch auction decay
- **HIP-2**: tick drift, stale-grid rebalance, pre-rebalance arb expiry
- **HIP-3**: builder-perp funding/margin limits, perp halt injection
- **HIP-4**: outcome settlement events, halt flag, expired-market parity guards
- Invariant checking every tick (0 violations)
- Deterministic digest: same seeds always produce same hash

```bash
cargo run --release -- dst --seeds 25 --ticks 500
# digest: 0x9dad517c125a2b0e  (identical across runs, 0 violations)
```

## Contract

`contracts/src/FlashArbHL.sol` — owner-gated multi-venue executor compiled with Solar 0.3.1:
- UniV2, UniV3, AlgebraV3, Solidly swap support
- ERC-4626 vault deposit/redeem
- CoreWriter (`0x3333...3333`) for HyperCore spot integration (HIP-1/HIP-3)
- L1Read precompile guards (`0x0807`–`0x080e`)
- Strict profit guard: reverts if output <= input
- **5,152 bytes initcode**, **5,086 bytes runtime**

## Commands

```bash
# Build
CARGO_TARGET_DIR=/tmp/hl_target cargo build --release

# Test (63 tests: 60 unit/evm2/DST + 3 alloc including HIP-1/2/3/4)
CARGO_TARGET_DIR=/tmp/hl_target cargo test --release

# DST
CARGO_TARGET_DIR=/tmp/hl_target cargo run --release -- dst --seeds 25 --ticks 500

# HIP shadow (live telemetry against mainnet)
CARGO_TARGET_DIR=/tmp/hl_target cargo run --release -- hip-shadow --blocks 7

# Shadow (live read-only backtest)
CARGO_TARGET_DIR=/tmp/hl_target cargo run --release -- shadow --blocks 10

# Backtest
CARGO_TARGET_DIR=/tmp/hl_target cargo run --release -- backtest --scenarios target/scenarios.json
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
| Solar contract size (FlashArbHL) | 5,152 / 5,086 bytes (init/runtime) |
| Hot path allocations | 0 (verified by `hl_alloc` CountingAlloc — all 10 venues including HIP-1/2/3/4) |
| Tests | 63 passed, 0 failed (60 unit/evm2/DST + 3 zero-alloc) |
| DST digest (25 seeds x 500 ticks) | `0x9dad517c125a2b0e` (0 invariant violations, identical across runs) |
| Eval backtest (40 HyperEVM mainnet blocks) | \$266.87 net PnL, 46/70 won (65.7%), \$7.61 max DD, p50 62 us, p99 212 us |
| Holdout backtest (30 HyperEVM mainnet blocks) | \$32.54 net PnL, 44/60 won (73.3%), \$7.10 max DD, p50 61 us, p99 4195 us |
| Live hip-shadow (7 blocks, block 53277777) | HIP-3: 342 markets / 10 DEXs, HIP-4: 322 outcomes, HIP-2: 526 grids, 38 us plan latency |
| Pool types | 10 venues (UniV2, UniV3, AlgebraV3, Solidly, ERC-4626, HyperCore Spot, HyperCore Perp, HIP-2, HIP-3, HIP-4) |
| Graph limits | 128 tokens max, 512 pools max, 1,024 edges max |
