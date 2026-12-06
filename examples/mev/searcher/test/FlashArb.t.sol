// SPDX-License-Identifier: MIT
pragma solidity 0.8.30;

import {Test} from "forge-std/Test.sol";
import {FlashArb} from "../src/FlashArb.sol";

/// Runs on a mainnet fork (the evaluator passes --fork-url of a local anvil fork).
contract FlashArbTest is Test {
    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant USDC_WETH_V3_5 = 0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640; // token0 USDC
    address internal constant USDC_WETH_V2 = 0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc; // token0 USDC

    FlashArb internal arb;

    function setUp() public {
        arb = new FlashArb();
    }

    /// WETH -> USDC -> WETH on the same V3 pool: always loses the fee twice.
    function _roundTrip() internal pure returns (FlashArb.Step[] memory steps) {
        steps = new FlashArb.Step[](2);
        steps[0] = FlashArb.Step({kind: 1, pool: USDC_WETH_V3_5, tokenIn: WETH, zeroForOne: false, fee: 500, amount: 0});
        steps[1] = FlashArb.Step({kind: 1, pool: USDC_WETH_V3_5, tokenIn: USDC, zeroForOne: true, fee: 500, amount: 0});
    }

    function test_OwnerIsDeployer() public view {
        assertEq(arb.owner(), address(this));
    }

    function test_ExecuteOnlyOwner() public {
        Stranger s = new Stranger();
        vm.expectRevert(FlashArb.NotOwner.selector);
        s.callExecute(arb, _roundTrip());
    }

    function test_ProbeQuotesByRevert() public {
        try arb.probe(WETH, 1 ether, _roundTrip()) {
            fail();
        } catch (bytes memory err) {
            assertEq(bytes4(err), FlashArb.ProbeResult.selector);
            uint256 out;
            assembly {
                out := mload(add(err, 36))
            }
            assertGt(out, 0.99 ether);
            assertLt(out, 1 ether);
        }
    }

    function test_ProbeV2Leg() public {
        FlashArb.Step[] memory steps = new FlashArb.Step[](2);
        steps[0] = FlashArb.Step({kind: 1, pool: USDC_WETH_V3_5, tokenIn: WETH, zeroForOne: false, fee: 500, amount: 0});
        steps[1] = FlashArb.Step({kind: 0, pool: USDC_WETH_V2, tokenIn: USDC, zeroForOne: true, fee: 3000, amount: 0});
        try arb.probe(WETH, 1 ether, steps) {
            fail();
        } catch (bytes memory err) {
            assertEq(bytes4(err), FlashArb.ProbeResult.selector);
        }
    }

    /// Two round trips in one loan, each spending its own amount: the output is the loan minus both fees.
    function _stacked(uint256 a1, uint256 a2) internal pure returns (FlashArb.Step[] memory steps) {
        steps = new FlashArb.Step[](4);
        steps[0] = FlashArb.Step({kind: 1, pool: USDC_WETH_V3_5, tokenIn: WETH, zeroForOne: false, fee: 500, amount: a1});
        steps[1] = FlashArb.Step({kind: 1, pool: USDC_WETH_V3_5, tokenIn: USDC, zeroForOne: true, fee: 500, amount: 0});
        steps[2] = FlashArb.Step({kind: 0, pool: USDC_WETH_V2, tokenIn: WETH, zeroForOne: false, fee: 3000, amount: a2});
        steps[3] = FlashArb.Step({kind: 0, pool: USDC_WETH_V2, tokenIn: USDC, zeroForOne: true, fee: 3000, amount: 0});
    }

    function test_StackedCyclesSpendTheirOwnAmounts() public {
        try arb.probe(WETH, 3 ether, _stacked(1 ether, 2 ether)) {
            fail();
        } catch (bytes memory err) {
            assertEq(bytes4(err), FlashArb.ProbeResult.selector);
            uint256 out;
            assembly {
                out := mload(add(err, 36))
            }
            assertGt(out, 2.97 ether);
            assertLt(out, 3 ether);
        }
    }

    function test_StackedCycleOverspendReverts() public {
        vm.expectRevert();
        arb.probe(WETH, 2 ether, _stacked(1 ether, 2 ether));
    }

    function test_UnprofitableExecuteReverts() public {
        vm.expectPartialRevert(FlashArb.InsufficientProfit.selector);
        arb.execute(WETH, 1 ether, 0, _roundTrip());
    }

    function test_CallbacksRejectStrangers() public {
        vm.expectRevert(FlashArb.BadCaller.selector);
        arb.uniswapV3SwapCallback(1, 0, abi.encode(WETH));
        address[] memory tokens = new address[](1);
        uint256[] memory amounts = new uint256[](1);
        vm.expectRevert(FlashArb.BadCaller.selector);
        arb.receiveFlashLoan(tokens, amounts, amounts, "");
    }
}

contract Stranger {
    function callExecute(FlashArb arb, FlashArb.Step[] memory steps) external {
        arb.execute(0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2, 1 ether, 0, steps);
    }
}
