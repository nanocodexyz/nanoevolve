// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {FlashArbHL, IERC20} from "../src/FlashArbHL.sol";

/// @dev State override for eth_call only. Never deploy or approve this test harness.
/// Each trial starts from the same AMM state, even when a previous trial succeeded.
contract FlashProbeHL {
    IERC20 private constant WHYPE = IERC20(0x5555555555555555555555555555555555555555);

    struct Observation {
        bool success;
        uint256 gasSpent;
        uint256 delta;
        bytes4 reason;
    }

    function probe(bytes[] calldata routes, uint256[] calldata budgets)
        external
        returns (Observation[] memory out)
    {
        require(routes.length > 0 && routes.length <= 4 && budgets.length == routes.length);
        FlashArbHL executor = new FlashArbHL();
        out = new Observation[](routes.length);
        for (uint256 i; i < routes.length; ++i) {
            require(budgets[i] <= 3000000 && bytes4(routes[i][:4]) == FlashArbHL.executeFlash.selector);
            (bool success, bytes memory result) = address(this).call(
                abi.encodeCall(this.measure, (address(executor), routes[i], budgets[i]))
            );
            require(!success && result.length == 128);
            out[i] = abi.decode(result, (Observation));
        }
    }

    function measure(address executor, bytes calldata route, uint256 budget) external {
        require(msg.sender == address(this));
        // Count a cold balance read, the entire call and the final read. No refund
        // credit. The caller adds tx intrinsic gas and checks the total vs the cap.
        uint256 start = gasleft();
        uint256 beforeBalance = WHYPE.balanceOf(executor);
        require(beforeBalance == 0);
        (bool ok, bytes memory reason) = executor.call{gas: budget}(route);
        uint256 delta = WHYPE.balanceOf(executor) - beforeBalance;
        Observation memory obs = Observation(ok, start - gasleft(), delta, bytes4(reason));
        bytes memory result = abi.encode(obs);
        // Always roll back the swaps, token movements and warm slots between trials.
        assembly {
            revert(add(result, 32), mload(result))
        }
    }
}
