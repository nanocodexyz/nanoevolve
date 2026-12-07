# Evolve the TigerStyle Multi-Venue Mainnet MEV Pathfinder & Bidder

Goal: maximize expected landed ETH (score = auction_eth) across all 11 Ethereum mainnet historical scenarios (including b26559892-reference) while keeping real-mainnet planning latency ultra-low (< 5 ms/plan target) and strictly preserving TigerStyle invariants (strategy tests, pipeline_dst, and pipeline_alloc 0-allocation proof MUST ALL pass!).

## Editable files
- examples/mev/target_v2/params.json: StrategyParams genome (hot-reloaded live).
- examples/mev/engine/src/strategy/search.rs: whole-graph pathfinder (SPFA, direct 2/3-hop, touched scan, layered Bellman-Ford, beam search, whale-scale pass, multi-cycle post-trade stacking, route assembly).
- examples/mev/engine/src/strategy/sizing.rs: coarse grid + golden-section optimal sizing, gas cost estimation, and dynamic Titan builder auction bid-share optimizer.
- examples/mev/engine/src/strategy/fast_math.rs: HybridMath fast f64 tick-walking and screening math.
- examples/mev/engine/src/venues/mod.rs: ExactVenueMath edge rates and quoting across all 9 venues (UniV2, UniV3, UniV4, CurveStable, CurveCrypto, BalancerV2, ERC-4626, LitePSM USDC-A, Ring V2).

## High-leverage directions (general, NO scenario hardcoding!)
1. Shared Ring V2 fwToken backing & multi-cycle stacking accuracy: Ring V2 pairs share underlying fwToken backing; propagating backing deltas across stacked sub-cycles prevents evm2 trims/reverts and unlocks more profitable stacked cycles.
2. Deeper cross-venue 4-to-8-hop cycles across all 9 venues: exploit zero-fee LitePSM (USDC <-> DAI), Aerodrome Slipstream, CommunityV3, Curve, UniV3/V4, and Ring V2 together; rank and stack up to 16 cycles / 64 steps cleanly.
3. Beat rival builder bids cleanly: tune the dynamic bid-share optimizer (optimal_bid_bps, market_share, market_spread, base_bid_bps, max_bid_bps) so large whale arbs win contested slots instead of losing by 1-5% to rivals.
4. Cut real-mainnet 556-pool planning below 5 ms/plan: cache/incrementally refresh whale-scale edge rates for touched/dirty pools only, reduce redundant beam/stack probes, and keep ZERO heap allocations inside plan() (pipeline_alloc and plan_is_allocation_free MUST pass).
