# hl-mev

Read-only research tools for [HyperEVM](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/hyperevm) (chain 999), HyperCore and Ethereum. The CLI does not need signing keys and rejects `--send` and `--key-hex`. An RPC URL is not a private bundle relay. Do not deploy, fund or approve the test contracts.

## Build and test

From this directory, use [Solar](https://github.com/paradigmxyz/solar) 0.3.1 and jq for the Solidity fixtures. Compiled artifacts are checked in.

```bash
bash contracts/build_solar.sh
cd engine
cargo build --release --locked
cargo test --release --locked
cargo test --release --test hl_alloc
BIN=./target/release/hl-mev
"$BIN" dst --seeds 25 --ticks 500
"$BIN" hl-eth-dst --seeds 50 --ticks 1000
```

The examples below run from `engine/`. Put all logs and pool catalogs outside this checkout. Network commands are observational: a quote, a successful call, and a mined transaction are different results.

## HyperEVM flash swaps

```bash
"$BIN" flash-shadow --blocks 60 --data-dir /tmp/hl-observe
```

Set `--blocks 0` to follow the head. Optional `--pool-file` is a JSON array of pool addresses. `--max-pools` bounds discovery; use a larger catalog only after checking coverage, missed blocks, request size and provider quotas. The sampler requires state overrides, Multicall3, and the HyperEVM next-block call environment. A historical tag on the [official RPC](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/hyperevm/json-rpc) is not evidence of a historical state read.

- [Discovery](engine/src/live/discovery.rs) seeds pools and reads factory, token and fee data. [Snapshots](engine/src/live/snapshot.rs) read pool state and the parent hash in one call. A missing quote, fee or reserve invalidates the edge for that sample.
- [Cycles](engine/src/live/cycles.rs) precomputes token paths and ranks up to four-hop WHYPE loops. Single-range models propose sizes only. The fee floor is the entire gas limit times the maximum **per-gas** fee, plus one wei. A swap callback still pays the pool's swap fee even if there is no separate loan premium.
- [FlashArbHL](contracts/src/FlashArbHL.sol) supports V2/V3 callbacks, Morpho Blue and the HyperLend pool. [FlashProbeHL](contracts/test/FlashProbeHL.sol) creates the executor inside an `eth_call` and rolls back each alternative separately. A successful call measures the executor's WHYPE delta, not a wallet transfer.
- [The observer](engine/src/live/observe.rs) writes `flash_shadow.jsonl`. Samples and trials record every route attempt. Paper accounting selects at most one same-state preflight per burst, commits to its calldata before seeing the next state, and charges the full fee cap even on failures and missing observations. The next completed state is **not** a prediction of ordering within the next block. Deduplicate by the paper decision, not the number of quotes.
- [Receipt accounting](engine/src/landing/settle.rs) is separate from paper accounting. A submission is not a fill. A receipt must match the sender, hash, recipient and canonical block. Subtract actual gas once, including the priority fee. The journal preserves unresolved submissions across restarts.

## Historical HyperLend and Morpho Blue auction replay

```bash
"$BIN" lend-replay --tx "$CONFIRMED_TX" --rpc "$HYPEREVM_ARCHIVE" --evm2
```

Use an archive with historical state, `eth_getStorageAt`, and both state and block overrides on `eth_call`. The optional `--evm2` check also needs `debug_traceCall` with a prestate tracer. For additional conversion or repayment pools pass `--pool-file` (a JSON array of at most 256 addresses). Pool token order and liquidity are read on the historical parent. Catalog selection is not a historical discovery test.

1. [Read the receipt](engine/src/oev/archive.rs) for a single liquidation, a single published RedStone price update and a single auction settlement. Reconcile hashes, log order, the adapter's packed price and timestamp, and the parent hash. The account is known from the receipt. The oracle adapter and lending protocol are identified separately. An incomplete or zero auction payment is not a usable comparison. Replay **parent state plus the observed price**, not every other transaction in the block.
2. [HyperLend](contracts/test/LendingProbeHL.sol) uses a Morpho flash loan bounded by actual available liquidity and variable debt. [Morpho Blue](contracts/test/BlueProbeHL.sol) uses the protocol's native collateral-first liquidation callback: accrue interest, check health, sell the released collateral, then return the debt. No second loan is needed. A reverted preview measures amounts and rounding. Both support underlying collateral and USDC, USDT0 or WHYPE debt. WHYPE debt repays directly from sale proceeds, excluding unused principal. This is a counterfactual on an already known event, not a signal feed.
3. [Measure](contracts/test/LendingCurveHL.sol) up to 20 slices per pool. Split non-WHYPE collateral into WHYPE with exact input, then acquire the debt token using exact output. [The local planner](engine/src/oev/route.rs) searches both legs under a shared gas budget. On Morpho, it also chooses a liquidation fraction and rechecks the chosen amount in a separate preview. The planner never uses the winner's size, routing or bid to size its own offer.
4. The diagnostic offer is 90% of modeled surplus after a 3,000,000 gas reserve at 30 gwei. The loan body has a separate 2,600,000 gas cap. Replay the exact allocation and check token balances, repayment and the residual after unwrapping the hypothetical bid. The probe retains the native bid: it does not submit or settle an auction. The remaining gas is an allowance for the wrapper, not proof that a complete auction transaction fits.
5. Compare against the observed charges **after** planning. Reject discrepancies, prior relevant events, over-cap historical gas prices and insufficient offers. `above_observed_bid` does not establish timely delivery, bidder eligibility, acceptance or revenue. The optional [local replay](engine/src/oev/replay.rs) checks every output word against a chain-999 evm2 execution. Its latency excludes RPC, hydration and routing.

There is no authenticated [auction connection](https://github.com/redstone-finance/redstone-evm-examples/tree/main/oev) in this example. The lending probes require a zero origin and are not production callbacks. All probe contracts are test fixtures for call overrides, not on-chain deployment artifacts.

## Ethereum and HyperCore

```bash
"$BIN" hl-eth-live --eth-rpc "$ETH_RPC" --ticks 10 --data-dir /tmp/hl-basis
"$BIN" hip-shadow --blocks 3
```

- The [basis observer](engine/src/cross_chain/coordinator.rs) uses a common base quantity in exchange lots. [Stable quotes](engine/src/cross_chain/quote.rs) use QuoterV2 across ticks, including a WETH-to-stable conversion when needed. Compare with complete, fresh book depth. Include taker fees, funding, gas, adverse execution and an exit reserve. The logged entry spread is **not** a closed position. A HyperEVM flash loan cannot finance an asynchronous Ethereum trade or HyperCore margin.
- [HIP telemetry](engine/src/live/hip.rs) rotates real order-book requests. Matched HIP-3 symbols are screens, not proofs of identical contracts. For HIP-4 the two sides of a single outcome share liquidity; inspect different outcomes of a question and include the fallback in a complete YES set. Prices are gross top-of-book only. The spot universe does not identify active HIP-2 grids. Missing or stale books stay missing.
- Neither observation mode is a position manager. Blocking additions to an unreconciled pair cannot close the original exposure. Long cross-chain stress runs can still violate the mark-to-market inventory bound. Do not infer live readiness from short DST runs. The CLI and proofs do not use the legacy `sim::check_profit` placeholder; it is not an EVM verifier.

## Offline models

The packed scenario evaluator, synthetic fault worlds, and HIP-1/2/3/4 fixtures are separate from the live observers. The backtest's fill and profit model is not on-chain accounting. From `engine/`:

```bash
python3 ../target/evaluate.py
"$BIN" backtest --scenarios ../target/holdout.json --params ../target/params.json --json
```

The allocation tests cover the bounded inner planners, not HTTP, tracing, EVM execution or serialization. Keep all evaluations, including failures, and compare matching task sets and builds.
