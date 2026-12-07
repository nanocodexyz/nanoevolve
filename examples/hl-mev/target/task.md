# hl-mev nanoevolve task

## Objective
Evolve `StrategyParams` to maximize net PnL (USD) on HyperLiquid EVM mainnet arbitrage across 7 venue types (UniV2, UniV3, AlgebraV3, Solidly, ERC-4626, HyperCore Spot, HyperCore Perp).

## Evaluation gates
1. **0-alloc proof**: hot path (plan + quote + encode) must allocate zero bytes
2. **DST deterministic**: 5 seeds × 100 ticks must produce identical digest on two runs
3. **Backtest score**: p99 planning latency < 1ms, max drawdown < $100

## Score
`net_pnl_usd` from backtest on eval scenarios.

## Holdout
`holdout.json`: 30 blocks not seen during evolution.

## Parameters
See `params.json` for the default StrategyParams.
Evolvable fields: min_profit_wei, max_priority_fee_gwei, screen_threshold, max_gas, cross_domain_haircut_bps, pga_bid_fraction.
