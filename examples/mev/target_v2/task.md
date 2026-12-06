# Evolve the TigerStyle Multi-Venue Mainnet MEV Pathfinder & Bidder

Goal: maximize **expected landed ETH (`score = auction_eth`)** across all 11 Ethereum mainnet historical scenarios (including the 104 WETH `b26559892-reference` multi-venue arbitrage block) while keeping planning latency ultra-low (microseconds to low milliseconds) and strictly preserving TigerStyle zero-allocation invariants (`plan_is_allocation_free` MUST pass!).

## Editable files
- `examples/mev/target_v2/params.json`: `StrategyParams` genome (hot-reloaded live!).
- `examples/mev/engine/src/strategy/search.rs`: whole-graph pathfinder (SPFA, direct 2/3-hop, touched scan, layered Bellman-Ford, beam search, multi-cycle post-trade stacking, route assembly).
- `examples/mev/engine/src/strategy/sizing.rs`: coarse grid + golden-section optimal sizing, gas cost estimation, and dynamic Titan builder auction bid-share optimizer.
- `examples/mev/engine/src/venues/mod.rs`: liquidity-aware `ExactVenueMath` edge rates and quoting.

## High-leverage directions (general, NO scenario hardcoding!)
1. **Close the 104 WETH `b26559892-reference` gap**: find deeper 4-to-8-hop cross-venue cycles across UniV2, UniV3, UniV4, Curve Stable/Crypto/Tricrypto, Balancer V2, and ERC-4626 vaults; stack up to 16 cycles / 64 steps in one atomic Morpho flashloan tx; avoid re-using exhausted pools while allowing repeated profitable passes across refreshed state.
2. **Beat rival builder bids cleanly**: tune the dynamic bid-share optimizer (`optimal_bid_bps` and `market_share`/`market_spread`/`base_bid_bps`/`max_bid_bps`) — notice when gross profit is large (>2 ETH), bidding 88-96% wins fiercely contested rival slots (`b26399654`, `b26563404`, `b26559892`, `b26529495`) instead of losing to a rival by 5%!
3. **Eliminate missed opportunities on 30bps pools (`b26564176`) and large WBTC/stablecoin moves**: ensure candidate probe sizes (`0.02`, `0.5`, `5.0`, `50.0` WETH) and beam/Bellman-Ford potentials surface deep-liquidity 2-hop and multi-hop cycles even when small dust pools exist.
4. **Stay blazingly fast & TigerStyle**: ZERO heap allocations inside `plan()`, explicit loop bounds from `crate::limits`, keep `p50_plan_us` low.
