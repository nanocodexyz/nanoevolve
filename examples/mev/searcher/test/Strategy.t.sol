// SPDX-License-Identifier: MIT
pragma solidity 0.8.30;

import {Test} from "forge-std/Test.sol";
import {Strategy} from "../src/Strategy.sol";
import {Context} from "../src/IStrategy.sol";
import {FlashArb} from "../src/FlashArb.sol";

/// Exposes the strategy's internals.
contract StrategyHarness is Strategy {
    function estimate(Pool memory a, Pool memory b) external pure returns (uint256 est, uint256 size) {
        return _estimate(a, b);
    }

    function bidBps(uint256 gross, uint256 gas) external pure returns (uint256) {
        return _bidBps(gross, gas);
    }

    function addCand(Cand[] memory cands, uint256 nc, Cand memory c) external pure returns (uint256, Cand[] memory) {
        nc = _addCand(cands, nc, c);
        return (nc, cands);
    }
}

/// Runs on a mainnet fork (the evaluator passes --fork-url of a local anvil fork).
contract StrategyTest is Test {
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    StrategyHarness internal s;

    function setUp() public {
        s = new StrategyHarness();
    }

    function _pool(uint24 fee, uint256 price, uint256 depth) internal pure returns (Strategy.Pool memory p) {
        // WETH is token0, so price is quote per WETH
        p = Strategy.Pool({kind: 0, pool: address(1), token0: WETH, fee: fee, price: price, depth: depth});
    }

    function test_NoEstimateWithoutGapBeyondFees() public view {
        (uint256 est,) = s.estimate(_pool(3000, 1000 << 128, 1000 ether), _pool(3000, 1004 << 128, 1000 ether));
        assertEq(est, 0); // 0.4% gap < 0.6% in fees
    }

    function test_EstimateWhenGapBeatsFees() public view {
        (uint256 est, uint256 size) = s.estimate(_pool(500, 1020 << 128, 1000 ether), _pool(500, 1000 << 128, 1000 ether));
        assertGt(est, 0);
        assertGt(size, 0);
        assertLt(size, 1000 ether);
        // the reverse direction (buy at the pricey pool, sell at the cheap one) is no cycle
        (uint256 rev,) = s.estimate(_pool(500, 1000 << 128, 1000 ether), _pool(500, 1020 << 128, 1000 ether));
        assertEq(rev, 0);
    }

    function test_BidShareStaysInRange() public view {
        uint256 bps = s.bidBps(10 ether, 0.01 ether);
        assertGe(bps, 7000);
        assertLe(bps, 10_000);
        assertLe(10 ether * bps / 10_000 + 0.01 ether, 10 ether);
    }

    function test_CandidatesStaySortedAndBounded() public view {
        Strategy.Cand[] memory cands = new Strategy.Cand[](3);
        uint256 nc;
        uint256[5] memory ests = [uint256(5), 9, 1, 7, 3];
        for (uint256 i = 0; i < ests.length; i++) {
            Strategy.Cand memory c;
            c.est = ests[i];
            (nc, cands) = s.addCand(cands, nc, c);
        }
        assertEq(nc, 3);
        assertEq(cands[0].est, 9);
        assertEq(cands[1].est, 7);
        assertEq(cands[2].est, 5);
    }

    function test_PlanStaysInsideTheBudget() public {
        address[] memory touched = new address[](0);
        FlashArb arb = new FlashArb();
        Context memory ctx = Context({
            executor: address(arb),
            searcher: address(this),
            gasPrice: 20 gwei,
            touched: touched,
            trigger: bytes32(0)
        });
        uint256 g = gasleft();
        s.plan(ctx);
        assertLt(g - gasleft(), 50_000_000);
    }
}
