// SPDX-License-Identifier: MIT
pragma solidity 0.8.30;

import {FlashArb} from "./FlashArb.sol";
import {Call, Context, IStrategy} from "./IStrategy.sol";

interface IV2Factory {
    function getPair(address a, address b) external view returns (address);
}

interface IV3Factory {
    function getPool(address a, address b, uint24 fee) external view returns (address);
}

interface IV2PairView {
    function getReserves() external view returns (uint112, uint112, uint32);
}

interface IV3PoolView {
    function liquidity() external view returns (uint128);
    function slot0() external view returns (uint160 sqrtPriceX96, int24, uint16, uint16, uint16, uint8, bool);
}

interface IERC20View {
    function balanceOf(address) external view returns (uint256);
}

/// @notice The backrun strategy. mevsim deploys it next to the executor and calls plan() right
/// after a trigger transaction, on the state it left. The returned calls are then sent from the
/// searcher to the executor.
///
/// Pipeline (all on the post-trigger state):
///  1. Graph: for every token of a fixed liquid universe, the WETH pools on Uniswap V2, SushiSwap
///     and Uniswap V3 (all fee tiers). Spot prices and virtual WETH depth come from reserves / slot0.
///  2. Edges: an ordered pool pair (sell WETH on a, buy it back on b) is a candidate only if the spot
///     gap beats both fees. Candidates are ranked by an estimate of their profit; hopeless ones are
///     dropped without a single probe.
///  3. Sizing: probe (quote by revert) a doubling grid, then golden-section refine the best cycles.
///  4. Selection: the best cycles that share no pool (up to 4 transactions), one bid share chosen to
///     maximise the expected landed profit in the builder auction.
/// Every loop checks gasleft() so the plan always finishes inside the 50M planning budget.
contract Strategy is IStrategy {
    struct Pool {
        uint8 kind; // 0 = V2 pair, 1 = V3 pool
        address pool;
        address token0;
        uint24 fee; // V2: parts per million taken from the input; V3: the pool's fee tier
        uint256 price; // spot price, token1 per token0, Q128 (pre-filter only)
        uint256 depth; // virtual WETH reserve (V3: L / sqrtP), pre-filter only
    }

    struct Cand {
        Pool a; // sell WETH here
        Pool b; // buy WETH back here
        address quote;
        uint256 est; // rough profit estimate in wei, used for ranking
        uint256 size; // rough optimal input in wei, where sizing starts
    }

    struct Best {
        uint256 profit;
        uint256 amountIn;
        FlashArb.Step[] steps;
    }

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    address internal constant DAI = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
    address internal constant WBTC = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;
    address internal constant WSTETH = 0x7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0;
    address internal constant LINK = 0x514910771AF9Ca656af840dff83E8264EcF986CA;
    address internal constant UNI = 0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984;
    address internal constant PEPE = 0x6982508145454Ce325dDbE47a25d4ec3d2311933;
    address internal constant SHIB = 0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE;
    address internal constant AAVE = 0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9;
    address internal constant MKR = 0x9f8F72aA9304c8B593d555F12eF6589cC3A579A2;
    address internal constant LDO = 0x5A98FcBEA516Cf06857215779Fd812CA3beF1B32;
    address internal constant RETH = 0xae78736Cd615f374D3085123A210448E74Fc6393;
    address internal constant CBETH = 0xBe9895146f7AF43049ca1c1AE358B0541Ea49704;
    address internal constant FRAX = 0x853d955aCEf822Db058eb8505911ED77F175b99e;
    address internal constant CRV = 0xD533a949740bb3306d119CC777fa900bA034cd52;

    address internal constant UNI_V2_FACTORY = 0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f;
    address internal constant SUSHI_FACTORY = 0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac;
    address internal constant UNI_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;

    /// Gas a two-swap execute() is assumed to use when deciding whether a cycle pays for itself.
    uint256 internal constant GAS_ESTIMATE = 300_000;

    /// Bid share search range (basis points of the gross profit).
    uint256 internal constant MIN_BID_BPS = 7_000;
    uint256 internal constant BID_STEP_BPS = 50;

    /// Gas kept back from the 50M planning budget: probing candidates stops below SCAN_RESERVE,
    /// refinement below REFINE_RESERVE; the rest builds the calls.
    uint256 internal constant SCAN_RESERVE = 24_000_000;
    uint256 internal constant REFINE_RESERVE = 2_500_000;
    uint256 internal constant REFINE_ITERS = 4;
    /// Gas cap of one probe: a swap that would cross hundreds of ticks fails instead of burning the budget.
    uint256 internal constant PROBE_GAS = 4_000_000;
    uint256 internal constant BUILD_RESERVE = 1_500_000;
    uint256 internal constant MIN_SIZE = 0.02 ether;
    uint256 internal constant MAX_CANDS = 48;
    uint256 internal constant TOP = 5;
    uint256 internal constant STACK_ITERS = 4;
    uint256 internal constant STACK_RESERVE = 6_000_000;
    uint256 internal constant MAX_CALLS = 4;

    function plan(Context calldata ctx) external returns (Call[] memory calls) {
        uint256 gasCost = GAS_ESTIMATE * ctx.gasPrice;
        Best[] memory top = _search(ctx.executor, gasCost);
        calls = _build(ctx.executor, top, gasCost);
        if (calls.length > 0) emit Note("stacked two-pool cycles in one flashloan, golden-section sizes, tuned bid");
    }

    /// The most profitable cycles on the current state: graph, candidate edges, sizing.
    function _search(address executor, uint256 gasCost) internal returns (Best[] memory top) {
        uint256 maxLoan = IERC20View(WETH).balanceOf(BALANCER_VAULT);

        // 1-2. graph and candidate edges
        Cand[] memory cands = new Cand[](MAX_CANDS);
        uint256 nc;
        address[16] memory quotes =
            [USDC, USDT, DAI, WBTC, WSTETH, LINK, UNI, PEPE, SHIB, AAVE, MKR, LDO, RETH, CBETH, FRAX, CRV];
        for (uint256 q = 0; q < quotes.length; q++) {
            if (gasleft() < SCAN_RESERVE + 4_000_000) break;
            nc = _collect(quotes[q], cands, nc, gasCost);
        }

        // 3. sizing, best estimate first
        top = new Best[](TOP);
        uint256 bestSeen;
        for (uint256 c = 0; c < nc && gasleft() > SCAN_RESERVE; c++) {
            // ranked by estimate: the rest cannot add more than a sliver to what is already found
            if (cands[c].est * 12 < bestSeen) break;
            FlashArb.Step[] memory steps = new FlashArb.Step[](2);
            steps[0] = _step(cands[c].a, WETH);
            steps[1] = _step(cands[c].b, cands[c].quote);
            (uint256 amountIn, uint256 profit) = _size(executor, steps, cands[c].size, maxLoan);
            _insert(top, profit, amountIn, steps);
            if (profit > bestSeen) bestSeen = profit;
        }
        _sort(top);
        if (top[0].profit > gasCost) _refine(executor, top[0], maxLoan);
    }

    function _sort(Best[] memory top) internal pure {
        for (uint256 i = 1; i < top.length; i++) {
            for (uint256 j = i; j > 0 && top[j].profit > top[j - 1].profit; j--) {
                (top[j], top[j - 1]) = (top[j - 1], top[j]);
            }
        }
    }

    /// One flashloan, several cycles. The best cycle is the base; every further candidate is sized
    /// on the state the earlier ones leave behind (the combined route is what gets probed), so cycles
    /// that share a pool (typically the displaced one) are sized against each other. One bid share.
    function _build(address executor, Best[] memory top, uint256 gasCost) internal returns (Call[] memory calls) {
        if (top[0].profit <= gasCost) return new Call[](0);
        Stack memory g = Stack(new Best[](TOP), 1, top[0], false);
        g.chosen[0] = top[0];
        uint256 gross = top[0].profit;
        for (uint256 t = 1; t < TOP; t++) {
            if (top[t].profit <= gasCost || gasleft() < STACK_RESERVE) break;
            g.c = top[t];
            g.scale = false;
            (uint256 amt, uint256 total) = _golden(executor, g, 0, top[t].amountIn * 5 / 4);
            if (total <= gross + gasCost * 2) continue;
            top[t].amountIn = amt;
            g.chosen[g.n++] = top[t];
            gross = total;
        }
        if (g.n > 1 && gasleft() > STACK_RESERVE) {
            // the cycles were sized one after the other: one common scale for all of them
            g.scale = true;
            (uint256 sc, uint256 total) = _golden(executor, g, 7_000, 13_000);
            if (total > gross) {
                for (uint256 k = 0; k < g.n; k++) g.chosen[k].amountIn = g.chosen[k].amountIn * sc / 10_000;
                gross = total;
            }
        }
        (FlashArb.Step[] memory flat, uint256 loan) = _flat(g.chosen, g.n, 10_000, top[0], 0);
        uint256 bidBps = _bidBps(gross, g.n * gasCost);
        calls = new Call[](1);
        calls[0] =
            Call({data: abi.encodeCall(FlashArb.executeAndBid, (WETH, loan, g.n * gasCost, bidBps, flat)), gas: 0});
    }

    struct Stack {
        Best[] chosen;
        uint256 n;
        Best c; // candidate being added
        bool scale; // search the common scale of the chosen cycles instead of c's amount
    }

    /// The route of the first n chosen cycles (amounts scaled by scaleBps) plus, when amt != 0, c at
    /// amt: every cycle's first step carries its input. Returns the route and the flashloan (the sum).
    function _flat(Best[] memory chosen, uint256 n, uint256 scaleBps, Best memory c, uint256 amt)
        internal
        pure
        returns (FlashArb.Step[] memory flat, uint256 loan)
    {
        uint256 len;
        for (uint256 k = 0; k < n; k++) len += chosen[k].steps.length;
        if (amt != 0) len += c.steps.length;
        flat = new FlashArb.Step[](len);
        uint256 m;
        for (uint256 k = 0; k < n || (k == n && amt != 0); k++) {
            Best memory cy = k < n ? chosen[k] : c;
            uint256 a = k < n ? cy.amountIn * scaleBps / 10_000 : amt;
            loan += a;
            for (uint256 i = 0; i < cy.steps.length; i++) {
                FlashArb.Step memory st = cy.steps[i];
                flat[m++] = FlashArb.Step(st.kind, st.pool, st.tokenIn, st.zeroForOne, st.fee, i == 0 ? a : 0);
            }
        }
    }

    /// Golden-section search on [lo, hi] of the combined profit, either of c's amount (scale = false)
    /// or of the common scale (bps) of the chosen cycles. Returns the best x and its profit.
    function _golden(address executor, Stack memory g, uint256 lo, uint256 hi) internal returns (uint256, uint256) {
        uint256 x1 = hi - (hi - lo) * 618 / 1000;
        uint256 x2 = lo + (hi - lo) * 618 / 1000;
        uint256 f1 = _evalAt(executor, g, x1);
        uint256 f2 = _evalAt(executor, g, x2);
        for (uint256 i = 0; i < STACK_ITERS && gasleft() > STACK_RESERVE / 2; i++) {
            if (f1 < f2) {
                lo = x1;
                x1 = x2;
                f1 = f2;
                x2 = lo + (hi - lo) * 618 / 1000;
                f2 = _evalAt(executor, g, x2);
            } else {
                hi = x2;
                x2 = x1;
                f2 = f1;
                x1 = hi - (hi - lo) * 618 / 1000;
                f1 = _evalAt(executor, g, x1);
            }
        }
        return f1 >= f2 ? (x1, f1) : (x2, f2);
    }

    /// Profit of the combined route at x (0 if it loses).
    function _evalAt(address executor, Stack memory g, uint256 x) internal returns (uint256) {
        (FlashArb.Step[] memory flat, uint256 loan) =
            g.scale ? _flat(g.chosen, g.n, x, g.c, 0) : _flat(g.chosen, g.n, 10_000, g.c, x);
        if (loan == 0) return 0;
        // the cap shrinks to what is left rather than skipping the probe
        uint256 cap = PROBE_GAS * (g.n + 1);
        if (gasleft() < cap + BUILD_RESERVE) cap = gasleft() > BUILD_RESERVE + 2_000_000 ? gasleft() - BUILD_RESERVE : 0;
        if (cap == 0) return 0;
        uint256 out = _probe(executor, loan, flat, cap);
        return out > loan ? out - loan : 0;
    }

    // ---------------------------------------------------------------------------------------
    // graph and candidates

    /// Adds the crossing pool pairs of WETH/quote to the ranked candidate list.
    function _collect(address quote, Cand[] memory cands, uint256 nc, uint256 gasCost) internal view returns (uint256) {
        Pool[] memory pools = _pools(quote);
        for (uint256 i = 0; i < pools.length; i++) {
            for (uint256 j = 0; j < pools.length; j++) {
                if (i == j) continue;
                (uint256 est, uint256 size) = _estimate(pools[i], pools[j]);
                // est is a coarse constant-product estimate: keep a wide margin before dropping.
                if (est == 0 || est * 8 < gasCost) continue;
                nc = _addCand(cands, nc, Cand(pools[i], pools[j], quote, est, size));
            }
        }
        return nc;
    }

    /// Keeps cands sorted by est, descending, dropping the smallest when full.
    function _addCand(Cand[] memory cands, uint256 nc, Cand memory c) internal pure returns (uint256) {
        uint256 pos = nc;
        if (nc == cands.length) {
            if (c.est <= cands[nc - 1].est) return nc;
            pos = nc - 1;
        } else {
            nc++;
        }
        while (pos > 0 && cands[pos - 1].est < c.est) {
            cands[pos] = cands[pos - 1];
            pos--;
        }
        cands[pos] = c;
        return nc;
    }

    /// Rough profit (wei of WETH) of selling WETH on a and buying it back on b: 0 unless the spot
    /// gap beats both fees; otherwise excess^2 * (harmonic depth) / 4 (two constant-product pools); the size that goes with it is
    /// excess * harmonic depth / 2.
    function _estimate(Pool memory a, Pool memory b) internal pure returns (uint256, uint256) {
        uint256 lhs;
        uint256 rhs;
        if (WETH == a.token0) {
            // price = quote per WETH: sell on a at a.price, buy back on b at b.price
            lhs = a.price;
            rhs = b.price;
        } else {
            // price = WETH per quote: selling WETH on a yields 1 / a.price quote
            lhs = b.price;
            rhs = a.price;
        }
        if (lhs == 0 || rhs == 0) return (0, 0);
        uint256 net = lhs * (1e6 - a.fee) / 1e6 * (1e6 - b.fee) / 1e6;
        if (net <= rhs) return (0, 0);
        uint256 excessBps = (net - rhs) * 10_000 / rhs;
        uint256 da = a.depth;
        uint256 db = b.depth;
        if (da == 0 || db == 0) return (0, 0);
        uint256 harmonic = da * db / (da + db);
        return (harmonic * excessBps * excessBps / 4e8, harmonic * excessBps / 20_000);
    }

    function _pools(address quote) internal view returns (Pool[] memory pools) {
        (address t0, address t1) = WETH < quote ? (WETH, quote) : (quote, WETH);
        pools = new Pool[](6);
        uint256 n;
        address[2] memory v2 = [UNI_V2_FACTORY, SUSHI_FACTORY];
        for (uint256 k = 0; k < 2; k++) {
            address pair = IV2Factory(v2[k]).getPair(t0, t1);
            if (pair == address(0)) continue;
            (uint112 r0, uint112 r1,) = IV2PairView(pair).getReserves();
            if (r0 == 0 || r1 == 0) continue;
            pools[n++] = Pool(0, pair, t0, 3000, (uint256(r1) << 128) / r0, WETH == t0 ? r0 : r1);
        }
        uint24[4] memory fees = [uint24(100), 500, 3000, 10000];
        for (uint256 k = 0; k < 4; k++) {
            address pool = IV3Factory(UNI_V3_FACTORY).getPool(t0, t1, fees[k]);
            if (pool == address(0)) continue;
            uint256 liq = IV3PoolView(pool).liquidity();
            if (liq == 0) continue;
            (uint160 sqrtP,,,,,,) = IV3PoolView(pool).slot0();
            uint256 s = uint256(sqrtP) >> 32;
            if (s == 0 || s >= type(uint128).max) continue;
            uint256 depth = WETH == t0 ? (liq << 96) / sqrtP : (liq * sqrtP) >> 96;
            pools[n++] = Pool(1, pool, t0, fees[k], s * s, depth);
        }
        assembly {
            mstore(pools, n)
        }
    }

    function _step(Pool memory p, address tokenIn) internal pure returns (FlashArb.Step memory) {
        return FlashArb.Step({kind: p.kind, pool: p.pool, tokenIn: tokenIn, zeroForOne: tokenIn == p.token0, fee: p.fee, amount: 0});
    }

    // ---------------------------------------------------------------------------------------
    // sizing

    /// Keeps the TOP most profitable cycles seen.
    function _insert(Best[] memory top, uint256 profit, uint256 amountIn, FlashArb.Step[] memory steps)
        internal
        pure
    {
        if (profit == 0) return;
        uint256 worst;
        for (uint256 t = 1; t < top.length; t++) {
            if (top[t].profit < top[worst].profit) worst = t;
        }
        if (profit <= top[worst].profit) return;
        top[worst].profit = profit;
        top[worst].amountIn = amountIn;
        top[worst].steps = steps;
    }

    /// Coarse sizing: probes the estimated size (backing off 4x while it loses), then walks by
    /// factors of two in the improving direction while the profit grows.
    function _size(address executor, FlashArb.Step[] memory steps, uint256 start, uint256 maxLoan)
        internal
        returns (uint256 bestIn, uint256 bestProfit)
    {
        uint256 x = start < MIN_SIZE ? MIN_SIZE : start;
        if (x > maxLoan) x = maxLoan;
        bestIn = x;
        bestProfit = _profitOf(executor, x, steps);
        // Overshot (a V3 pool is thinner than its virtual depth suggests): back off until profitable.
        for (uint256 k = 0; k < 4 && bestProfit == 0 && x / 4 >= MIN_SIZE && gasleft() > SCAN_RESERVE / 2; k++) {
            x /= 4;
            bestIn = x;
            bestProfit = _profitOf(executor, x, steps);
        }
        if (bestProfit == 0) return (0, 0);
        uint256 origin = bestIn;
        for (uint256 dir = 0; dir < 2; dir++) {
            uint256 cur = origin;
            while (gasleft() > SCAN_RESERVE / 2) {
                cur = dir == 0 ? cur * 2 : cur / 2;
                if (cur > maxLoan || cur < MIN_SIZE) break;
                uint256 p = _profitOf(executor, cur, steps);
                if (p <= bestProfit) break;
                bestProfit = p;
                bestIn = cur;
            }
            if (bestIn != origin) break; // improved this way: no need to look the other way
        }
    }

    function _profitOf(address executor, uint256 amountIn, FlashArb.Step[] memory steps) internal returns (uint256) {
        uint256 out = _probe(executor, amountIn, steps);
        return out > amountIn ? out - amountIn : 0;
    }

    /// Golden-section search for the best input in [amountIn / 2, 2 * amountIn].
    function _refine(address executor, Best memory c, uint256 maxLoan) internal {
        uint256 lo = c.amountIn / 2;
        uint256 hi = c.amountIn * 2;
        if (hi > maxLoan) hi = maxLoan;
        if (hi <= lo + 1) return;
        uint256 x1 = hi - (hi - lo) * 618 / 1000;
        uint256 x2 = lo + (hi - lo) * 618 / 1000;
        uint256 f1 = _profitAt(executor, x1, c);
        uint256 f2 = _profitAt(executor, x2, c);
        for (uint256 i = 0; i < REFINE_ITERS && gasleft() > REFINE_RESERVE; i++) {
            if (f1 < f2) {
                lo = x1;
                x1 = x2;
                f1 = f2;
                x2 = lo + (hi - lo) * 618 / 1000;
                f2 = _profitAt(executor, x2, c);
            } else {
                hi = x2;
                x2 = x1;
                f2 = f1;
                x1 = hi - (hi - lo) * 618 / 1000;
                f1 = _profitAt(executor, x1, c);
            }
        }
    }

    /// Profit of the route at amountIn (0 if it loses); remembers the best size seen in c.
    function _profitAt(address executor, uint256 amountIn, Best memory c) internal returns (uint256 profit) {
        if (gasleft() < REFINE_RESERVE) return 0;
        uint256 out = _probe(executor, amountIn, c.steps);
        if (out > amountIn) profit = out - amountIn;
        if (profit > c.profit) {
            c.profit = profit;
            c.amountIn = amountIn;
        }
    }

    /// The route's output for amountIn, from FlashArb.probe (which always reverts); 0 on failure.
    function _probe(address executor, uint256 amountIn, FlashArb.Step[] memory steps) internal returns (uint256) {
        return _probe(executor, amountIn, steps, PROBE_GAS);
    }

    function _probe(address executor, uint256 amountIn, FlashArb.Step[] memory steps, uint256 cap)
        internal
        returns (uint256)
    {
        // never start a probe the plan could not survive: the calls still have to be built afterwards
        if (gasleft() < cap + BUILD_RESERVE) return 0;
        try FlashArb(payable(executor)).probe{gas: cap}(WETH, amountIn, steps) {
            return 0;
        } catch (bytes memory err) {
            if (err.length != 36 || bytes4(err) != FlashArb.ProbeResult.selector) return 0;
            uint256 out;
            assembly {
                out := mload(add(err, 36))
            }
            return out;
        }
    }

    // ---------------------------------------------------------------------------------------
    // selection and bid

    function _overlaps(Best memory c, Best[] memory chosen, uint256 n) internal pure returns (bool) {
        for (uint256 k = 0; k < n; k++) {
            for (uint256 a = 0; a < c.steps.length; a++) {
                for (uint256 b = 0; b < chosen[k].steps.length; b++) {
                    if (c.steps[a].pool == chosen[k].steps[b].pool) return true;
                }
            }
        }
        return false;
    }

    /// The bid share (bps) maximising the expected landed profit. Gross profit G, gas g, bid share f:
    /// we keep (1-f)G - g, the builder sees s = fG / (G - g) and the plan lands with probability
    /// 1 / (1 + exp(-(s - 0.80) / 0.05)). Grid search over f with a tabulated logistic.
    function _bidBps(uint256 gross, uint256 gas) internal pure returns (uint256 bestBps) {
        // logistic(x) * 1e4 for x = 0.0, 0.1, ... 2.0
        uint16[21] memory pos = [
            5000,
            5250,
            5498,
            5744,
            5987,
            6225,
            6457,
            6682,
            6900,
            7109,
            7311,
            7503,
            7685,
            7858,
            8022,
            8176,
            8320,
            8455,
            8581,
            8699,
            8808
        ];
        if (gross <= gas) return MIN_BID_BPS;
        uint256 bestVal;
        uint256 denom = gross - gas;
        for (uint256 i = 0; i <= 60; i++) {
            uint256 bps = MIN_BID_BPS + i * BID_STEP_BPS;
            if (bps > 10_000) break;
            uint256 bid = gross * bps / 10_000;
            if (gross < bid + gas) break;
            uint256 kept = gross - bid - gas;
            uint256 sBps = bid * 10_000 / denom; // x = (s - 0.8) / 0.05 = (sBps - 8000) / 500
            uint256 p;
            if (sBps >= 8000) {
                uint256 k = (sBps - 8000) / 50; // tenths of x
                p = k >= 20 ? 8808 : pos[k];
            } else {
                uint256 k = (8000 - sBps) / 50;
                p = k >= 20 ? 1192 : 10_000 - pos[k];
            }
            uint256 val = kept * p;
            if (val > bestVal) {
                bestVal = val;
                bestBps = bps;
            }
        }
        // Thin profit: bid what still covers gas.
        if (bestBps == 0) bestBps = denom * 10_000 / gross;
    }
}
