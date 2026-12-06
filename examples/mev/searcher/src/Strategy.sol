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
}

interface IERC20View {
    function balanceOf(address) external view returns (uint256);
}

/// @notice The backrun strategy. mevsim deploys it next to the executor and calls plan() right
/// after a trigger transaction, on the state it left. The returned calls are then sent from the
/// searcher to the executor.
///
/// Baseline (deliberately simple): two-pool cycles WETH -> X -> WETH between pools of the same pair
/// on Uniswap V2, SushiSwap and Uniswap V3 (all fee tiers), for X in {USDC, USDT, DAI, WBTC}, only
/// for pairs where a pool was touched by the trigger. Sizing is a coarse doubling grid. At most one
/// transaction (the single best cycle) is sent, bidding 80% of its profit to the builder.
contract Strategy is IStrategy {
    struct Pool {
        uint8 kind; // 0 = V2 pair, 1 = V3 pool
        address pool;
        address token0;
        uint24 fee; // V2: parts per million taken from the input; V3: the pool's fee tier (informational)
    }

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    address internal constant DAI = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
    address internal constant WBTC = 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599;

    address internal constant UNI_V2_FACTORY = 0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f;
    address internal constant SUSHI_FACTORY = 0xC0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac;
    address internal constant UNI_V3_FACTORY = 0x1F98431c8aD98523631AE4a59f267346ea31F984;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;

    /// Gas a two-swap execute() is assumed to use when deciding whether a cycle pays for itself.
    uint256 internal constant GAS_ESTIMATE = 300_000;

    /// Share of the profit bid to the block builder (basis points). Builders such as Titan include
    /// the bundle that pays them most; a backrun that bids less than a competitor does not land.
    uint256 internal constant BID_BPS = 8_000;

    struct Best {
        uint256 profit;
        uint256 amountIn;
        FlashArb.Step[] steps;
    }

    function plan(Context calldata ctx) external returns (Call[] memory calls) {
        uint256 maxLoan = IERC20View(WETH).balanceOf(BALANCER_VAULT);
        address[4] memory quotes = [USDC, USDT, DAI, WBTC];

        Best memory best;
        for (uint256 q = 0; q < quotes.length; q++) {
            Pool[] memory pools = _pools(WETH, quotes[q]);
            if (!_anyTouched(pools, ctx.touched)) continue;
            _scanPair(ctx.executor, pools, quotes[q], maxLoan, best);
        }

        uint256 gasCost = GAS_ESTIMATE * ctx.gasPrice;
        if (best.profit <= gasCost) return new Call[](0);
        calls = new Call[](1);
        calls[0] = Call({
            data: abi.encodeCall(FlashArb.executeAndBid, (WETH, best.amountIn, gasCost, BID_BPS, best.steps)),
            gas: 0
        });
        emit Note("one two-pool cycle");
    }

    /// Every ordered pair of pools (buy X on one, sell it on the other).
    function _scanPair(address executor, Pool[] memory pools, address quote, uint256 maxLoan, Best memory best)
        internal
    {
        for (uint256 i = 0; i < pools.length; i++) {
            for (uint256 j = 0; j < pools.length; j++) {
                if (i == j) continue;
                FlashArb.Step[] memory steps = new FlashArb.Step[](2);
                steps[0] = _step(pools[i], WETH);
                steps[1] = _step(pools[j], quote);
                (uint256 amountIn, uint256 profit) = _size(executor, steps, maxLoan);
                if (profit > best.profit) {
                    best.profit = profit;
                    best.amountIn = amountIn;
                    best.steps = steps;
                }
            }
        }
    }

    /// Coarse sizing: doubles the input from 0.25 WETH while the profit grows.
    function _size(address executor, FlashArb.Step[] memory steps, uint256 maxLoan)
        internal
        returns (uint256 bestIn, uint256 bestProfit)
    {
        for (uint256 amountIn = 0.25 ether; amountIn <= maxLoan; amountIn *= 2) {
            uint256 out = _probe(executor, amountIn, steps);
            if (out <= amountIn || out - amountIn <= bestProfit) break;
            bestProfit = out - amountIn;
            bestIn = amountIn;
        }
    }

    /// The route's output for amountIn, from FlashArb.probe (which always reverts); 0 on failure.
    function _probe(address executor, uint256 amountIn, FlashArb.Step[] memory steps) internal returns (uint256) {
        try FlashArb(payable(executor)).probe(WETH, amountIn, steps) {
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

    function _pools(address a, address b) internal view returns (Pool[] memory pools) {
        (address t0, address t1) = a < b ? (a, b) : (b, a);
        pools = new Pool[](6);
        uint256 n;
        address[2] memory v2 = [UNI_V2_FACTORY, SUSHI_FACTORY];
        for (uint256 k = 0; k < 2; k++) {
            address pair = IV2Factory(v2[k]).getPair(t0, t1);
            if (pair == address(0)) continue;
            (uint112 r0, uint112 r1,) = IV2PairView(pair).getReserves();
            if (r0 == 0 || r1 == 0) continue;
            pools[n++] = Pool(0, pair, t0, 3000);
        }
        uint24[4] memory fees = [uint24(100), 500, 3000, 10000];
        for (uint256 k = 0; k < 4; k++) {
            address pool = IV3Factory(UNI_V3_FACTORY).getPool(t0, t1, fees[k]);
            if (pool == address(0) || IV3PoolView(pool).liquidity() == 0) continue;
            pools[n++] = Pool(1, pool, t0, fees[k]);
        }
        assembly {
            mstore(pools, n)
        }
    }

    function _step(Pool memory p, address tokenIn) internal pure returns (FlashArb.Step memory) {
        return FlashArb.Step({kind: p.kind, pool: p.pool, tokenIn: tokenIn, zeroForOne: tokenIn == p.token0, fee: p.fee});
    }

    function _anyTouched(Pool[] memory pools, address[] calldata touched) internal pure returns (bool) {
        for (uint256 i = 0; i < pools.length; i++) {
            for (uint256 j = 0; j < touched.length; j++) {
                if (pools[i].pool == touched[j]) return true;
            }
        }
        return false;
    }
}
