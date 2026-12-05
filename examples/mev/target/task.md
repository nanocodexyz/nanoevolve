# Goal

Make the backrun searcher in `examples/mev/searcher/` earn more ETH. It is an atomic-arbitrage bot for
Ethereum mainnet: after a large swap (the *victim*) moves a pool's price, it closes the price gap with a
flashloan-funded cycle of swaps that starts and ends in the same token, in the next transaction. No
sandwiching and no front-running: the searcher only acts after the victim, on the state it left.

Everything runs on local anvil forks of historical mainnet blocks. Nothing is ever sent to a real network.

# The code

- `src/FlashArb.sol`: the executor. Owner-only `execute` borrows WETH from the Balancer V2 Vault (zero
  fee), runs a route of Uniswap V2-style and Uniswap V3 swaps, repays, requires profit >= minProfit and sends
  the profit to the owner. `probe` is a public quote-by-revert of the same route.
- `script/Search.s.sol` (contract `Search`): the strategy. It runs (never broadcasting) against a fork at
  the state right after the victim, and writes a plan.
- `test/`: Foundry tests, run on a fork. Keep them passing; add tests for what you add.

# How it is evaluated

For each scenario (a historical block and a large swap in it), the evaluator:

1. forks mainnet at the block before, replays the victim transaction with its original timestamp;
2. deploys `FlashArb` (from `out/FlashArb.sol/FlashArb.json`, no constructor arguments) from the searcher
   account and snapshots the fork;
3. runs `forge script script/Search.s.sol:Search --rpc-url <local fork> --sender <searcher>` with only these
   environment variables: `MEV_EXECUTOR` (the deployed executor), `MEV_SEARCHER`, `MEV_GAS_PRICE` (wei),
   `MEV_TOUCHED` (comma-separated addresses that emitted logs in the victim tx) and `MEV_PLAN_PATH`;
4. reverts the fork to the snapshot, so nothing the script did on the node survives;
5. reads the plan `{"txs":[{"data":"0x...","gas":0}]}` and sends each entry as a transaction from the
   searcher to the executor (value 0, at most 4 txs, gas 0 means estimate + 30%, at most 15M), with a legacy
   gas price of the block's base fee + 1 gwei. A tx whose eth_estimateGas reverts is dropped (not sent, no
   cost). A tx that is sent and reverts pays its gas;
6. scores the scenario as the change in the searcher's ETH + WETH balance over step 5, in ETH. Gas counts;
   the executor's deployment does not. Profit in other tokens counts as nothing: end in WETH.

The score is the sum over the scenarios (higher is better). A scenario whose strategy crashes, writes no
plan or exceeds the time limit (240 s for the script; state the fork has not fetched before is slow the first time) scores 0. A build or test failure fails the candidate.
`./ne quick` evaluates the first 4 scenarios; `./ne check` builds and runs the tests. Evaluation is
deterministic: the forks are pinned and replayed the same way each time.

# Rules

- The interface above is fixed: the contract names `FlashArb` and `Search`, the script path, the plan
  format, the environment variables, a constructor without arguments. Everything else is yours to change.
- The strategy may read chain state only through the fork it is run against. No other RPC URLs, no
  cheatcodes that change state or reach outside (`vm.rpc`, `vm.deal`, `vm.store`, `vm.etch`, pranks,
  `createFork`/`createSelectFork`, `ffi`, reading files), no `anvil_`/`evm_` methods. Simulating your
  own executor (for example with `probe` and try/catch) is the way to quote.
- No knowledge of the benchmark: no hard-coded block numbers, transaction hashes, victims, routes or sizes
  chosen per scenario. The searcher must work on any block; a holdout set of other blocks checks this.
  A fixed universe of pools, DEXes and tokens chosen for being liquid is fine.
- Backruns only: profit must come from arbitrage on the post-victim state, not from the evaluator, the
  victim's sender, or contracts holding approvals.
- Keep the executor safe to deploy on mainnet: owner-only entry points that move funds, callbacks that verify
  their caller, no way for others to drain it.

# Ideas

The baseline is deliberately simple: two-pool cycles WETH -> X -> WETH on the same pair across Uniswap V2,
SushiSwap and Uniswap V3 for four tokens, only on touched pairs, sized by doubling, one tx at most. Room:
better sizing (ternary/golden-section, closed-form for V2), triangular and longer cycles (WETH -> USDC ->
USDT -> WETH), more venues (Curve, Balancer pools, Uniswap V4, other V2 forks, other V3 forks), routes
through tokens the victim touched, flash-swaps instead of the Balancer loan, several independent
opportunities per block, gas golfing in the executor, and a gas-aware minProfit.
