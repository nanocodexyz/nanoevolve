// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {IUniswapV3Pool} from "../src/FlashArbHL.sol";

/// @dev Static price sampling via eth_call overrides, never a live swap.
/// A quote always aborts before paying the pool. The full loan must also be
/// replayed: these quotes do not include post-callback gas or prove repayment.
contract LendingCurveHL {
    error Cost(uint256 input, uint256 output);

    function curve(address pool, bool forward, bool exactIn, uint256[] calldata quantities)
        external returns (uint256[2][] memory samples)
    {
        require(msg.sender == address(0) && tx.origin == address(0) && block.chainid == 999);
        require(quantities.length > 0 && quantities.length <= 20 && pool.code.length != 0);
        samples = new uint256[2][](quantities.length);
        for (uint256 i; i < quantities.length; ++i) {
            uint256 q = quantities[i];
            require(q > 0 && q <= type(uint128).max);
            uint256 start = gasleft();
            try IUniswapV3Pool(pool).swap{gas: 2_000_000}(
                address(this), forward, exactIn ? int256(q) : -int256(q),
                forward ? 4295128740 : 1461446703485210103287273052203988822378723970341, hex"01"
            ) returns (int256, int256) {
                revert("unexpected success");
            } catch (bytes memory reason) {
                uint256 used = start - gasleft();
                if (reason.length != 68 || bytes4(reason) != Cost.selector) break;
                uint256 input;
                uint256 output;
                assembly {
                    input := mload(add(reason, 36))
                    output := mload(add(reason, 68))
                }
                if ((exactIn ? input : output) != q) break;
                samples[i] = [exactIn ? output : input, used];
            }
        }
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata) external pure { _quote(a, b); }
    function hyperswapV3SwapCallback(int256 a, int256 b, bytes calldata) external pure { _quote(a, b); }
    function pancakeV3SwapCallback(int256 a, int256 b, bytes calldata) external pure { _quote(a, b); }
    function algebraSwapCallback(int256 a, int256 b, bytes calldata) external pure { _quote(a, b); }

    function _quote(int256 a, int256 b) private pure {
        require((a > 0 && b < 0) || (a < 0 && b > 0));
        revert Cost(uint256(a > 0 ? a : b), uint256(-(a > 0 ? b : a)));
    }
}
