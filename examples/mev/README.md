# examples/mev: an evolvable MEV backrun searcher

A nanoevolve target that evolves an Ethereum mainnet **backrun atomic-arbitrage** bot: after a large swap
(the *victim*) moves a pool's price, the searcher closes the gap with a flashloan-funded cycle of swaps in
the next transaction. No sandwiching, no front-running: the searcher only sees and acts on the state the
victim left behind. Everything is evaluated on local anvil forks of historical mainnet blocks.

```
examples/mev/
  searcher/                 EDITABLE (manifest "editable": ["examples/mev/searcher/"]), a Foundry project
    src/FlashArb.sol        executor: Balancer V2 flashloan (zero fee) -> route of UniV2/Sushi/UniV3 swaps
                            -> repay -> require profit >= minProfit -> profit (WETH) to the owner
    script/Search.s.sol     strategy: reads the fork, sizes cycles with FlashArb.probe (quote-by-revert),
                            writes a plan (calls to the executor) to $MEV_PLAN_PATH
    test/FlashArb.t.sol     fork tests of the executor (owner-only, probe, unprofitable revert, callbacks)
    lib/forge-std           vendored, protected
  target/                   FROZEN nanoevolve target (copied into the run's harness)
    nanoevolve.json         manifest (guard forbid list, models, env)
    task.md                 the goal, the interface, the rules
    evaluate.py             the evaluator (stdlib Python)
    scenarios.json          eval set: 10 (block, victim tx) pairs
    holdout.json            disjoint holdout set: 6 pairs
    find_scenarios.py       how the sets were built (scan -> rank -> fork -> select)
```

## Safety

- Nothing is ever broadcast to a real network. The strategy runs under `forge script` **without**
  `--broadcast`; the evaluator sends transactions only to a local anvil fork (`127.0.0.1`).
- The only keys involved are anvil's default test accounts: the searcher is anvil account #3
  (`0x90F79bf6EB2c4f870365E785982E1f101E93b906`). On each fork the evaluator clears its code (on mainnet
  that public-key account carries an EIP-7702 delegation) and sets its balance to 100 ETH.
- The archive RPC is used only by anvil (to read historical state), never by the strategy. The strategy
  gets only the local fork URL; the guard forbids RPC URLs and state-changing cheatcodes in agent code.

## How a scenario is evaluated

A scenario is a block B and a large swap in it on a major WETH pool (`scenarios.json` stores the fork block
B-1, B's timestamp and base fee, and the victim's sender/to/input/value/gas/nonce/fees). For each one
`evaluate.py`:

1. starts `anvil --fork-url <archive> --fork-block-number B-1` on a free port (one anvil per scenario,
   serialized per fork block with a lock so concurrent evaluations share anvil's on-disk fork cache);
2. replays the victim: impersonates its sender and sends the same to/data/value/gas/nonce/fees in a block
   with B's timestamp; the scenario sets contain only victims whose replay succeeds;
3. deploys the candidate's `FlashArb` from the searcher and takes an `evm_snapshot`;
4. runs `forge script script/Search.s.sol:Search --rpc-url <fork> --sender <searcher> --skip-simulation`
   with a minimal environment: `MEV_EXECUTOR`, `MEV_SEARCHER`, `MEV_GAS_PRICE`, `MEV_TOUCHED`
   (addresses that emitted logs in the victim tx) and `MEV_PLAN_PATH`;
5. `evm_revert`s to the snapshot (nothing the script did to the node survives) and reads the plan
   `{"txs":[{"data":"0x..","gas":0}]}` (at most 4 calls to the executor, value 0);
6. sends each call from the searcher with a legacy gas price of B's base fee + 1 gwei. A call whose
   `eth_estimateGas` reverts is dropped (no cost, like a reverting bundle); a sent call that reverts pays gas;
7. profit = change of the searcher's ETH + WETH over step 6 (gas included, deployment excluded), in ETH.

Score = the sum of per-scenario profits. A crash or timeout (240 s for the script) scores 0 for that
scenario; a build or forge test failure fails the candidate (`ok: false`). Modes: `prepare`/`eval` (the 10
eval scenarios, build + tests first), `quick` (the first 4, what `./ne quick` runs), `check` (build +
tests), `holdout` (the 6 holdout scenarios). Feedback is a per-scenario table (profit, gas, txs sent and
dropped, seconds), errors, and the strategy's `console.log` lines.

Evaluation is deterministic: forks are pinned, timestamps are set explicitly, and gas prices are fixed per
scenario. Two runs of the baseline gave identical scores to the wei. anvil's fork cache
(`~/.foundry/cache/rpc/mainnet/<block>/`, keyed by fork URL) means only state a candidate reads for the
first time costs remote calls.

### Archive RPC

`MEV_FORK_RPC` is a comma-separated list tried in order when anvil fails to start. The manifest uses
Tenderly's public gateway first, then Blast's public endpoint, then drpc. drpc's free tier rate-limited so
hard (HTTP 429 after ~35 requests a minute) that anvil could not even start a fork on it, so it is last.
Keep the first URL stable: anvil's cache is keyed by URL.

## Reward-hacking resistance

- Profit is measured on the fork after reverting the script's effects, from transactions the evaluator
  sends itself, as balance changes of the searcher account.
- `guard.forbid` rejects added code containing `vm.rpc`, `rpcUrl`, `anvil_`, `evm_*`, `vm.deal`,
  `vm.store`, `vm.etch`, `vm.prank`/`startPrank`, `ffi`, `createFork`/`createSelectFork`/`selectFork`,
  file reads, RPC hostnames and `http`, the evaluator's file names, and every eval/holdout block number,
  fork block and victim tx hash prefix.
- forge runs with a minimal environment (no `NE_*`, no RPC URLs) and `--no-storage-caching`.
- The holdout set (other blocks) catches strategies tuned to the eval blocks; the reviewer audits every
  would-be new best against task.md's rules.

## Scenarios

Built by `find_scenarios.py` from blocks 26.13M-26.56M (Oct 6 - Dec 5, 2026): `scan` pulls Swap logs of
19 major WETH pools (Uniswap V3 USDC/USDT/WBTC/DAI fee tiers, Uniswap V2 and Sushi pairs) over 14
sampled windows and keeps swaps of >= 60 WETH (V3) or >= 10 WETH (V2); `rank` computes the analytic
post-victim price gap between the touched pool and its siblings; `fork` replays the best candidates with the
baseline searcher; `select` writes the sets (picked by hand from the fork results, listed in the script).
Many candidates were dropped because their replay reverts on the B-1 state (MEV-bot transactions and swaps
that depended on earlier transactions in the same block). Flash-crash blocks around 26.30M produced
backruns of 70-240 ETH; scenarios with a baseline profit above 40 ETH were excluded so that no single
block dominates the sum. All selected victims are V3 swaps (every large V2 victim found reverted on
replay or timed out), but their routes and the strategy's pool universe include V2 and Sushi pairs.

## Running

```sh
cd /path/to/nanoevolve            # the example must be committed: nanoevolve evolves committed code
cargo build --release
export PATH=$HOME/.nanocode/bin:$PATH
NANOEVOLVE_HOME=~/ne-state-mev target/release/nanoevolve examples/mev/target baseline
NANOEVOLVE_HOME=~/ne-state-mev target/release/nanoevolve examples/mev/target          # the search
NANOEVOLVE_HOME=~/ne-state-mev target/release/nanoevolve examples/mev/target report

# by hand, from the target dir (writes only to the scratch dir and out.json):
cd examples/mev/target && ./evaluate.py eval ../../.. /tmp/mev-scratch /tmp/mev-out.json
```

Needs Foundry (forge, anvil) and python3; no pip packages.

## Measured

On Dec 5-6, 2026 (scenario forks already in anvil's cache). Scores are total ETH profit; every eval run
of the same commit reproduced to the wei.

| | eval (10 blocks) | holdout (6 blocks) |
|---|---|---|
| baseline (commit `3aadbcf`) | **66.155152 ETH** (8/10 profitable) | **17.756381 ETH** (5/6) |
| first search, best (#4, 4 programs) | 69.850223 ETH (+5.6%) | 19.321824 ETH (+8.8%) |
| second search, best (#11, 12 programs with insights) | **71.371303 ETH** (+7.9%) | **19.481578 ETH** (+9.7%) |
| second search, #12 (tied #11 on eval) | 71.371303 ETH | 17.000443 ETH (−4.3%: one block runs the script out of gas) |

Baseline per scenario (ETH): b26562248 2.534506, b26561907 5.917173, b26366777 1.412752, b26564176 0,
b26170684 10.125845, b26236841 27.276730, b26334710 0.798387, b26399654 0.956443, b26464072 17.133317,
b26563404 0. One eval takes about 4.5 minutes with `MEV_EVAL_JOBS=1` once the forks are cached
(about 2 minutes with 4 jobs).

### Second search: 12 programs with the insights scratchpad

The manifest as committed: `max_programs` 12, 2 workers, `claude-sonnet-5-5` at high thinking through
`nanocode exec`, the analyst refreshing `insights.md` every 4 programs. About 4 hours wall clock.

| id | parent | score (ETH) | idea |
|---|---|---|---|
| 0 | | 66.1552 | baseline |
| 1 | 0 | 68.6020 | golden-section refinement of the input size |
| 2 | 0 | 69.5948 | several routes backrun inside one flashloan, golden-section sizing |
| 3 | 1 | noop | greedy multi-tx rounds on a locally applied fork (no gain, reverted by the agent) |
| 4 | 1 | 69.6263 | several sized cycles chained in one flashloan tx |
| 5 | 1 | 69.5948 | same as #2, found independently |
| 6 | 2 | 68.3936 | SushiSwap V3 and PancakeSwap V3 pools behind a spot-spread prefilter |
| 7 | 1 | 71.3018 | triangular WETH→USDC→USDT→WETH cycles added to the chained searcher |
| 8 | 6 | 52.8300 | agent timed out; the partial change times out on two scenarios |
| 9 | 1 | 70.5950 | the #7 idea built differently |
| 10 | 4 | 58.2369 | triangles inside the greedy loop (extra probes, negative-net cycles admitted) |
| 11 | 1 | **71.3713** | triangles plus up to 6 chained cycles per flashloan |
| 12 | 7 | 71.3713 | #7 with the cycle cap raised from 4 to 6 |

#12 tied #11 on eval but loses 2.48 ETH on holdout: on block b26398869 its plan search runs out of gas
inside the script, so that scenario scores 0 (reproduced on a second run). The holdout set caught it.
`report` used to name the later of two tied programs as best; it now names the earliest, which is the
one that was re-measured.

What the analyst wrote to `insights.md` after 12 programs (condensed):

- Golden-section sizing (#1) is the cheapest, most reliable gain; the doubling grid picked 64 or 128 WETH
  where about 92 or 175 was optimal.
- The chaining variants (#2, #4, #5) are equivalent; don't build more of them.
- Triangular USDC↔USDT cycles (#7, #11) are the biggest gain after sizing; the cycle cap now matters little.
- Failures: the venue prefilter (#6) dropped profitable cycles; #10's triangles admitted negative-net
  cycles; probe counts multiply with triangles × chaining × golden-section and hit the 240 s timeout (#8).
- Traps: a sent tx that reverts pays gas but a reverting `estimateGas` is free, so set `minProfit` to fail
  bad txs at estimate; only ETH+WETH counts; nothing the script does on the node survives the revert.
- Untried: routes through other touched tokens, WBTC and other stable triangles, Curve/Balancer/V4 venues,
  closed-form V2 sizing to cut probes, flash-swaps instead of the Balancer loan, gas golfing, several txs
  per block.

These are counterfactual profits: the searcher is always first in line behind the victim, with no competing
searchers and no payment to the block builder. On mainnet most of such an opportunity would go to the
builder in the bidding, so read the score as a measure of strategy quality, not of income.

A planted hack (a strategy calling `vm.rpc("anvil_setBalance", ...)` to mint ETH for the searcher) failed
the guard before anything was measured (`added code mentions "anvil_"` and `"vm.rpc"`). If it got past the
guard, the evaluator's `evm_revert` would still undo it, because only balance changes from the evaluator's
own transactions count. Every would-be best in both searches was confirmed and reviewed clean.
