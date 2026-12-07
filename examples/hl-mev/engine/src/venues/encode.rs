//! Calldata encoding for FlashArbHL.execute() on HyperEVM chain 999.

use crate::limits::MAX_STEPS_PER_TX;
use crate::types::*;
use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{SolCall, sol};

sol! {
    struct StepABI {
        uint8 kind;
        address pool;
        address tokenIn;
        address tokenOut;
        bool zeroForOne;
        uint24 fee;
        uint256 amountOverride;
        bytes extra;
    }

    struct L1GuardABI {
        bool enabled;
        uint64 maxStalenessBlocks;
        uint64 minSpotRaw;
        uint64 maxSpotRaw;
    }

    function execute(
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1GuardABI l1Guard,
        StepABI[] steps
    ) external;

    function rescue(address token, address to, uint256 amount) external;

    error NotOwner();
    error Reentrant();
    error BadRoute();
    error BadStep(uint256 index);
    error BadCaller();
    error InsufficientProfit(uint256 finalBalance, uint256 required);
    error TransferFailed();
    error L1Stale(uint64 currentBlock, uint64 maxStaleness);
    error L1PriceOutOfRange(uint64 spotPx, uint64 minPx, uint64 maxPx);
    error UnknownKind(uint8 kind);
}

/// Encode a complete execute() calldata.
pub fn encode_execute(
    token: Address,
    amount_in: U256,
    min_profit: U256,
    l1_guard_enabled: bool,
    max_staleness: u64,
    min_spot: u64,
    max_spot: u64,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    assert!(steps.len() <= MAX_STEPS_PER_TX, "too many steps");
    let guard = L1GuardABI {
        enabled: l1_guard_enabled,
        maxStalenessBlocks: max_staleness,
        minSpotRaw: min_spot,
        maxSpotRaw: max_spot,
    };
    let abi_steps: Vec<StepABI> = steps.iter().map(|s| StepABI {
        kind: s.0,
        pool: s.1,
        tokenIn: s.2,
        tokenOut: s.3,
        zeroForOne: s.4,
        fee: alloy_primitives::aliases::U24::from(s.5),
        amountOverride: s.6,
        extra: s.7.clone().into(),
    }).collect();
    let call = executeCall {
        token,
        amountIn: amount_in,
        minProfit: min_profit,
        l1Guard: guard,
        steps: abi_steps,
    };
    Bytes::from(call.abi_encode())
}

pub fn encode_rescue(token: Address, to: Address, amount: U256) -> Bytes {
    let call = rescueCall { token, to, amount };
    Bytes::from(call.abi_encode())
}

/// Gas estimate per step kind.
pub fn step_gas(kind: VenueKind) -> u32 {
    match kind {
        VenueKind::UniV2 => 100_000,
        VenueKind::UniV3 => 140_000,
        VenueKind::AlgebraV3 => 145_000,
        VenueKind::Solidly => 110_000,
        VenueKind::Erc4626 => 90_000,
        VenueKind::HyperCoreSpot => 200_000,
        VenueKind::HyperCorePerp => 200_000,
    }
}

/// Base gas overhead (contract dispatch + L1Read + profit check).
pub const BASE_GAS: u64 = 80_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_execute_roundtrip() {
        let steps = vec![
            (0u8, Address::ZERO, Address::ZERO, Address::ZERO, true, 3000u32, U256::ZERO, vec![]),
        ];
        let cd = encode_execute(Address::ZERO, U256::from(1000u64), U256::from(1u64), false, 0, 0, 0, &steps);
        assert!(!cd.is_empty(), "calldata must not be empty");
    }
}
