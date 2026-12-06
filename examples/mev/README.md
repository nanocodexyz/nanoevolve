# examples/mev: an evolvable Ethereum MEV searcher on evm2

A nanoevolve target that evolves an Ethereum mainnet **atomic-arbitrage** bot. Right after a transaction
moves prices (the *trigger*), the searcher finds a cycle of swaps that starts and ends in WETH, borrows
the input with a flashloan, runs the cycle in one transaction, repays, bids part of the profit to the
block builder (Titan and the others) and keeps the rest. No sandwiching and no front-running.

Everything runs in **mevsim** (`sim/`): mainnet blocks replayed on [evm2](https://github.com/alloy-rs/evm2)
over a forked database (inlined from alloy-rs/evm2#1038, which follows
[foundry-fork-db](https://github.com/foundry-rs/foundry-fork-db)). There is no anvil and no `forge script`:
the strategy is EVM bytecode that runs inside the simulated block.

```
examples/mev/
  searcher/                 EDITABLE: a Foundry project
    src/FlashArb.sol        executor: Balancer V2 flashloan -> UniV2/Sushi/UniV3 route -> repay ->
                            bid to block.coinbase (executeAndBid) -> profit (WETH) to the owner
    src/Strategy.sol        planner: plan(Context) returns the calls the searcher sends to the executor
    src/IStrategy.sol       the fixed interface (Context, Call, plan, Note)
    test/FlashArb.t.sol     fork tests of the executor
  sim/                      mevsim (Rust, protected): replay, backtest, shadow, live
    src/fork/               the forked database (evm2-fork from alloy-rs/evm2#1038, inlined)
    src/sim.rs              block replay, strategy runs, the builder auction
    src/follow.rs           live shadowing of new blocks, with hot-reloaded strategies
    src/live.rs             planning on each new head and signing / sending bundles to Titan
  target/                   FROZEN nanoevolve target
    nanoevolve.json         manifest (guard, models, on_best hook)
    task.md                 the goal, the interface, the rules
    evaluate.py             forge build + fork tests, mevsim pack, mevsim run
    promote.sh              on_best hook: packs a new best into the live shadow's strategies
    scenarios.json          eval set: 10 large-swap backruns + 1 reference multi-venue arbitrage
    holdout.json            disjoint holdout set: 6 backruns
```

## How a plan is scored

For each scenario (a block and a trigger transaction in it) mevsim:

1. pins a fork to the block's parent and replays the block's transactions up to the trigger on evm2,
   with Ethereum's block rules (system calls, EIP-7702, blobs);
2. copies the accepted state into a fresh overlay, funds a fresh searcher account and deploys the
   candidate's `FlashArb` and `Strategy` (not counted);
3. calls `Strategy.plan(ctx)` from the searcher with a **gas budget** (50M) instead of a time limit, so
   scores do not depend on the machine or the RPC. The call's writes are discarded; `Note(string)` events
   come back as feedback;
4. sends the returned calls (at most 4) from the searcher to the executor at base fee + 1 gwei; a call
   whose estimate reverts is dropped at no cost;
5. profit = change of the searcher's ETH + WETH (gas and bid included); the bid = what the block's fee
   recipient gained from the plan;
6. replays the rest of the block to find the competitor (the first later transaction on a pool the plan
   swapped on) and applies the **builder auction**: the plan lands only if it paid more than the
   competitor, and unobserved competition is priced in as a market (landing probability
   `1 / (1 + exp(-(s - 0.80) / 0.05))`, s = the share of the gross profit it bid). The score is the
   expected landed profit.

The market term matters: with only observed competitors, the first search pushed the bid down to 5% of
the profit (most observed "competitors" are ordinary swaps that pay builders little) and "won" 64 ETH on
the same blocks where the baseline won 33. With the market term, bidding too little scores as badly as
bidding too much: the baseline's 50% bid scores 0.08 ETH, 80% scores 6.52 ETH, 90% 5.74 ETH.

## The loop: evolve, promote, shadow, land

```mermaid
flowchart LR
  E[nanoevolve run<br/>evaluate.py on mevsim] -->|new best| H[on_best: promote.sh<br/>forge build + mevsim pack]
  H -->|strategies/ne-ID/strategy.json<br/>atomic rename| F[mevsim follow<br/>every new mainnet block]
  F -->|blocks.jsonl, topblock.jsonl| D[(shadow data)]
  D -->|new scenarios| E
  H --> L[mevsim live<br/>plan on each head]
  L -->|eth_sendBundle| T[Titan builder]
```

- **Live patching.** A strategy is two pieces of bytecode (`strategy.json`: executor and strategy creation
  code, the source commit, a code hash). `mevsim follow` and `mevsim live` re-read their strategy
  directory before every block and swap in new or changed artifacts between blocks, with no restart;
  `mevsim pack` writes through a rename, so a reader never sees half a file. nanoevolve's new `on_best`
  hook runs `promote.sh` on every new best, which drops it into the follower as `ne-<id>`: from the next
  block it runs side by side with the champion on the same live opportunities, and every record carries
  each strategy's code hash. A new strategy that needs a new executor has to be deployed on chain before
  `live --send` can use it; the strategy alone (the planner) swaps freely.
- **Shadowing.** `mevsim follow` replays every new block (checking its gas against the header), runs every
  loaded strategy after every swap and on the block's final state (a plan for the top of the next
  block), and records the trigger, the plans, the bids, the competitor and its bid, and timings to
  `blocks.jsonl` and `topblock.jsonl`. `mevsim stats` sums them per strategy. Its cache rolls forward
  block by block (each block's writes are applied to the cache, then the fork is re-pinned), so only
  state that is new to the run is fetched.
- **Landing.** `mevsim live` plans on each new head's state for the top of the next block, signs the
  plan's calls from `MEV_KEY` (EIP-1559, the bid paid by the executor's coinbase transfer) and, with
  `send`, `eth_sendBundle`s them to Titan (`https://rpc.titanbuilder.xyz`, `--builders` for more), then
  records whether they landed. Without `send` it only records the signed bundles: nothing has been sent.

## Fetching state at a distance

The archive node used here was 320 ms away, so a cold read costs a round trip and an EVM blocks on each
one. Three things keep that off the critical path:

- **Block prefetch**: one `debug_traceBlockByNumber` with the prestate tracer, without code (440 KB
  instead of 13.6 MB), then code only for accounts not cached yet, plus the accounts the trace leaves out
  (transaction senders and recipients that do not exist yet, system contracts, withdrawals).
- **Remote prefetch of each plan**: before the local plan call, the same call runs once on the node with
  `debug_traceCall` (prestate tracer), with every account the local state holds (and the candidate's
  contracts) as state overrides; whatever it read is cached. That is one round trip per plan instead of
  one per cold read. Nodes cap such calls at 50M gas, which is where the plan budget comes from.
- **Disk caches** for backtests: the state each scenario read and each block, per block (state at a
  block never changes). A warm backtest of all 11 scenarios takes 0.1 to 4 s.

Co-located with a node, a cold read costs microseconds and none of this matters.

## Measured

On Dec 6, 2026, mevsim against an archive reth node, 5 CPUs.

| | anvil (before) | mevsim on evm2 |
|---|---|---|
| baseline, 10 eval scenarios (old executor, no bid) | 66.155152 ETH | 66.155224 ETH (+72 µETH, 8/10 profitable) |
| baseline, 6 holdout scenarios | 17.756381 ETH | 17.757290 ETH |
| one evaluation of a candidate | about 4.5 min (10 scenarios) | 18 s (forge build + fork tests + 11 scenarios); mevsim alone 0.1 to 4 s warm |
| replay a full block, warm | | 15 to 50 ms |

The two simulators agree per scenario to within a few µETH (gas accounting of the plan transactions).
Block replays match their header's gas used in 16 of 17 consecutive blocks, rolled forward; block
26568866 diverges at transaction 267 both rolled and fresh (still open).

Under the builder auction (eval set with the reference scenario):

| | eval: profit before auction | eval: expected landed | holdout: landed |
|---|---|---|---|
| baseline (80% bid) | 13.223337 ETH | 6.524732 ETH | 1.498772 ETH |
| search best #15 | 11.135298 ETH | 7.555139 ETH (+15.8%) | 1.709708 ETH (+14.1%) |
| #6 (first to pass 7.46) | 10.968 ETH | 7.464500 ETH | 1.654769 ETH |

The reference scenario (the state right before a searcher's 35-pool arbitrage that netted 104 WETH and
paid Titan 11 ETH) scores 0 for the baseline, which only looks at two-pool cycles on touched pairs, and
0.0019 ETH before the auction (0 landed) for #15. Nothing in the search found that route class yet.

### Search: 16 programs, claude-sonnet-5-5, 3 workers, 2 islands

Score is expected landed ETH over the 11 eval scenarios. All four re-measured candidates
(#6, #10, #12, #15) reproduced their first score exactly.

| id | parent | landed (ETH) | idea |
|---|---|---|---|
| 0 | | 6.5247 | baseline |
| 1 | 0 | 5.2807 | pool-graph discovery across 6 venues, spot-margin ranking, golden-section sizing, multi-cycle route, 84% bid |
| 2 | 0 | 1.3109 | golden-section sizing, bid share tuned to the auction |
| 3 | 0 | 6.7490 | graph WETH cycle search (2- and 3-pool), rate-ranked candidates |
| 4 | 2 | 1.3109 | spot-price pre-filter, pool-disjoint multi-call plans |
| 5 | 0 | 7.4645 | price-filtered candidate graph over 16 tokens, gas-capped probes |
| 6 | 4 | 7.4645 | gas-cap every probe so the plan fits the 50M plan gas |
| 7 | 1 | 7.1024 | fix a `_margin` overflow, cap probe gas |
| 8 | 2 | 7.4645 | gas-cap every probe at 2M |
| 9 | 7 | 7.2276 | triangular WETH→X→Y→WETH cycles over stable/BTC pairs |
| 10 | 8 | 7.5395 | lossless spot-price pre-filter, several cycles in one flashloan |
| 11 | 8 | 7.5256 | several cycles in one transaction |
| 12 | 6 | 7.5454 | stacked cycles sized on the post-trade state, cheaper probing |
| 13 | 10 | 7.5394 | wider WETH-pair discovery (fixed liquid-token universe) |
| 14 | 10 | 7.5415 | Uniswap V4 ETH pools as a venue (highest before-auction profit, 11.61 ETH) |
| 15 | 5 | **7.5551** | stack several cycles in one flashloan, each sized on the post-trade state |
| 16 | 4 | 7.5245 | gas-capped probes plus stacked cycles |

The big jump (#2 → #6/#8, 1.31 → 7.46) was not a better strategy: the plan ran out of the 50M plan
gas on three scenarios, and capping each probe's gas recovered them. After that, gains are small
(stacking cycles in one flashloan, +0.09 ETH).

### Shadow: live mainnet, blocks 26568783 to 26569323

415 blocks replayed (it fell behind four times and skipped 33 blocks each: 14 s per block with five
strategies against a 12 s slot), 12,355 swap transactions, a backrun plan after each and a plan at
the top of each next block. 15 of 415 replays did not match their header's gas used.

Head to head, on blocks where all strategies were loaded:

| blocks | strategy | profit before auction | expected landed | landed backruns |
|---|---|---|---|---|
| 26568968+ (225) | baseline | 0.298129 ETH | 0.149931 ETH | 12 |
| | #6 | 0.393139 ETH | 0.269411 ETH | 15 |
| 26569095+ (98) | baseline | 0.002399 ETH | 0.001795 ETH | 6 |
| | #6 | 0.004065 ETH | 0.002705 ETH | 8 |
| | #10 | 0.004036 ETH | 0.002704 ETH | 8 |
| | #12 | 0.004031 ETH | 0.002705 ETH | 7 |
| | #15 | 0.004084 ETH | 0.002703 ETH | 8 |

No strategy found a profitable plan at the top of any block (310 plans). The live blocks are much
thinner than the eval scenarios, which were picked for large dislocations.

## Running

```sh
cd examples/mev/sim && cargo build --release && cd -
export MEV_RPC=<archive node URL>[,<fallback>...]       # needs debug_traceBlockByNumber / debug_traceCall
sim=examples/mev/sim/target/release/mevsim

# a strategy artifact from the searcher
(cd examples/mev/searcher && forge build) && $sim pack examples/mev/searcher strategies/baseline

$sim replay 26568459 --count 5                         # fidelity: replay and roll forward, check gas
$sim run --strategy strategies/baseline --scenarios examples/mev/target/scenarios.json
$sim follow --strategies strategies --data shadow      # shadow the head; drop new strategies in any time
$sim stats --data shadow
$sim live --strategy strategies/baseline --data live   # dry run: plans and signed bundles, nothing sent

# the search, with new bests promoted into the shadow
MEVSIM=$PWD/$sim MEV_STRATEGIES=$PWD/strategies nanoevolve examples/mev/target
```

`live send` needs `MEV_KEY` (environment only) and `--executor` (a FlashArb the key deployed); it sends
real bundles and spends real ETH on landed ones.

## Reward-hacking resistance

- The strategy is bytecode in the EVM: there are no cheatcodes, files or RPCs to reach. It sees only the
  chain state and the context.
- Profit is measured by mevsim from transactions it sends itself, as balance changes of the searcher.
- The guard forbids every scenario's block number and transaction hash, the evaluator's files and RPC
  hostnames in agent code; `sim/` and `searcher/lib/` are protected; the reviewer audits every new best;
  the holdout set and the live shadow check generalization.

These are counterfactual profits: one plan at a time, with the auction modeled from the block's own
transactions and a market term, not a real bidding war. The live shadow and `live` are how a strategy
meets the real one.
