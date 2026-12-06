# Goal

Make the searcher in `examples/mev/searcher/` earn more ETH on Ethereum mainnet, after paying the block
builder. It is an atomic-arbitrage bot: right after a transaction moves prices (the *trigger*), it finds
a cycle of swaps that starts and ends in WETH, borrows the input with a flashloan, runs the cycle in one
transaction, repays, pays the builder a bid and keeps the rest. No sandwiching and no front-running: it
only acts after the trigger, on the state the trigger left.

The bar is set by real searchers. In one reference scenario a searcher's bot routed one transaction
through 35 pools (Uniswap V2, V3 and V4, Curve, Balancer, ERC-4626 vaults), netted 104 WETH and paid the
Titan builder 11 ETH to land it. Finding paths like that, across every venue on mainnet, is the goal.

# The code

- `src/FlashArb.sol`: the executor. Owner-only `execute`/`executeAndBid` borrow WETH from the Balancer V2
  Vault (zero fee), run a route of Uniswap V2-style and Uniswap V3 swaps, repay, pay `bidBps` of the
  profit to `block.coinbase` in ETH, require the rest to be at least `minProfit` and send it to the
  owner. `probe` is a public quote-by-revert of the same route.
- `src/Strategy.sol` (contract `Strategy`, implements `IStrategy` in `src/IStrategy.sol`): the planner.
  `plan(Context)` returns the calls the searcher sends to the executor.
- `test/`: Foundry tests, run on a fork. Keep them passing; add tests for what you add.

# How it is evaluated

Everything runs in mevsim (`examples/mev/sim`, frozen): mainnet blocks replayed on evm2 over a forked
database. For each scenario (a historical block and a trigger transaction in it), mevsim:

1. replays the block's transactions up to and including the trigger, exactly as they ran;
2. deploys `FlashArb` and then `Strategy` (creation code from forge's `out/`, no constructor arguments)
   from a fresh searcher account holding 1000 ETH;
3. calls `Strategy.plan(ctx)` from the searcher with a budget of 50M gas. The call's state changes are
   discarded. `ctx` holds the executor, the searcher, the gas price the plan pays (base fee + 1 gwei),
   the addresses that emitted logs in the trigger (`touched`) and the trigger's hash. Emit
   `Note(string)` to leave messages in the feedback;
4. sends each returned call (at most 4) from the searcher to the executor, value 0, at that gas price.
   `gas: 0` means the estimate * 1.3 (at most 15M); a call whose estimate reverts is dropped at no cost.
   A sent call that reverts pays its gas;
5. profit = change of the searcher's ETH + WETH over step 4 (gas and the bid included);
6. replays the rest of the block to find the *competitor*: the first later transaction that swapped on a
   pool your plan swapped on.

Then the builder auction (Titan and the other builders include the bundle that pays them most). Your
bid is what the plan paid the block's fee recipient: priority fees plus coinbase transfers. A plan
lands only if its bid beat the competitor's. Searchers who did not make it on chain are priced in as a
market: with s = bid / (bid + what you kept), the plan lands with probability
1 / (1 + exp(-(s - 0.80) / 0.05)), and the scenario scores the expected profit, p * what you kept. A plan
that does not land costs nothing (bundles are all-or-nothing).

Score = the sum over scenarios of the expected landed profit (higher is better). Bidding more lands
more often but keeps less; the right bid is part of the problem, and a bigger gross profit is what
really moves the score. The feedback shows, per scenario, your
profit, what landed, your bid and the competitor's bid.

A build or forge test failure fails the candidate. Evaluation is deterministic: blocks are replayed
exactly and the plan's budget is gas, not time.

# Rules

- The interface is fixed: the contract names `FlashArb` and `Strategy`, `IStrategy`'s `plan` signature
  and the `Context`/`Call` structs, constructors without arguments, owner = deployer.
- No knowledge of the benchmark: no hard-coded block numbers, transaction hashes, triggers, routes or
  sizes chosen per scenario. The searcher must work on any block; a holdout set of other blocks checks
  this, and so does a live shadow run on new mainnet blocks. A fixed universe of pools, venues and tokens
  chosen because they are liquid is fine (and so is discovering pools on chain).
- `touched` is a hint, not a limit: opportunities can sit anywhere in the state the trigger left.
- Backruns only: profit must come from arbitrage on the post-trigger state, not from the searcher's
  starting balance, the trigger's sender, or contracts holding approvals.
- Keep the executor safe to deploy on mainnet: owner-only entry points that move funds, callbacks that
  verify their caller (pool, vault or pool manager), no way for others to drain it.

# Ideas

The baseline is deliberately simple: two-pool cycles WETH -> X -> WETH on the same pair across Uniswap
V2, SushiSwap and Uniswap V3 for four tokens, only on touched pairs, sized by doubling, one tx, bidding
80% of the profit. Room: better sizing (golden-section, closed form for V2), triangular and longer cycles,
a graph of pools with a negative-cycle search (Bellman-Ford on -log rates), more venues (Uniswap V4
through the PoolManager, Curve, Balancer pools, ERC-4626 vaults, other V2/V3 forks), routes through tokens
the trigger touched, several cycles per transaction, gas golfing, a bid that depends on the profit and
the venue, and staying inside the 50M gas planning budget.
