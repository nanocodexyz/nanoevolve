// SPDX-License-Identifier: MIT
pragma solidity 0.8.30;

/// What the simulator tells the strategy about the moment it runs: right after the trigger
/// transaction, on the state it left.
struct Context {
    /// The deployed FlashArb, owned by the searcher.
    address executor;
    /// The account that sends the plan's transactions (and calls plan()).
    address searcher;
    /// The gas price (wei) the plan's transactions pay.
    uint256 gasPrice;
    /// Addresses that emitted logs in the trigger transaction.
    address[] touched;
    /// Hash of the trigger transaction.
    bytes32 trigger;
}

/// One transaction of a plan: a call from the searcher to the executor.
struct Call {
    bytes data;
    /// Gas limit; 0 means the simulator's estimate * 1.3 (a call whose estimate reverts is dropped).
    uint256 gas;
}

/// The strategy interface mevsim calls. plan() runs as a call from the searcher with a fixed
/// gas budget; its state changes are discarded. Emit Note to leave a message in the results.
interface IStrategy {
    event Note(string message);

    function plan(Context calldata ctx) external returns (Call[] memory calls);
}
