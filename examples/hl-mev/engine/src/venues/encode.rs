//! Calldata encoding for FlashArbHL.execute() & executeCoreWriter() on HyperEVM chain 999.
//! Supports full L1Read guards (0x0807 oraclePx, 0x0808 spotPx, 0x0809 blockNum, 0x080e bbo),
//! HIP-3 CoreWriter v1 perp orders & USD class transfers, and HIP-1 system-address bridge steps.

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
        uint64 minExpectedL1Block;
        uint32 spotAssetId;
        uint64 minSpotRaw;
        uint64 maxSpotRaw;
        uint32 oracleAssetId;
        uint64 minOracleRaw;
        uint64 maxOracleRaw;
        uint32 bboAssetId;
        uint64 minBboBidRaw;
        uint64 maxBboAskRaw;
    }

    function execute(
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1GuardABI l1Guard,
        StepABI[] steps
    ) external;

    function executeFlash(
        uint8 flashSource,
        address flashLender,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1GuardABI l1Guard,
        StepABI[] steps
    ) external;

    function executeCoreWriter(
        L1GuardABI l1Guard,
        bytes[] rawActions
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
    error L1OracleOutOfRange(uint64 oraclePx, uint64 minPx, uint64 maxPx);
    error L1BboOutOfRange(uint64 bidPx, uint64 askPx, uint64 minBid, uint64 maxAsk);
    error BadSystemAddress(address target);
    error CoreWriterFailed();
    error UnknownKind(uint8 kind);
    error UnknownFlashSource(uint8 source);
    function onMorphoFlashLoan(uint256 assets, bytes data) external;
    function executeOperation(address asset, uint256 amount, uint256 premium, address initiator, bytes params) external returns (bool);
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function hyperswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function uniswapV2Call(address sender, uint256 amount0, uint256 amount1, bytes data) external;
}

/// Full L1Read guard configuration across all 4 HyperEVM L1Read precompiles.
#[derive(Clone, Copy, Debug, Default)]
pub struct FullL1Guard {
    pub enabled: bool,
    pub max_staleness_blocks: u64,
    pub min_expected_l1_block: u64,
    pub spot_asset_id: u32,
    pub min_spot_raw: u64,
    pub max_spot_raw: u64,
    pub oracle_asset_id: u32,
    pub min_oracle_raw: u64,
    pub max_oracle_raw: u64,
    pub bbo_asset_id: u32,
    pub min_bbo_bid_raw: u64,
    pub max_bbo_ask_raw: u64,
}

impl From<FullL1Guard> for L1GuardABI {
    fn from(g: FullL1Guard) -> Self {
        Self {
            enabled: g.enabled,
            maxStalenessBlocks: g.max_staleness_blocks,
            minExpectedL1Block: g.min_expected_l1_block,
            spotAssetId: g.spot_asset_id,
            minSpotRaw: g.min_spot_raw,
            maxSpotRaw: g.max_spot_raw,
            oracleAssetId: g.oracle_asset_id,
            minOracleRaw: g.min_oracle_raw,
            maxOracleRaw: g.max_oracle_raw,
            bboAssetId: g.bbo_asset_id,
            minBboBidRaw: g.min_bbo_bid_raw,
            maxBboAskRaw: g.max_bbo_ask_raw,
        }
    }
}

/// Encode a complete execute() calldata with backward-compatible simple L1 guard params.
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
    let guard = FullL1Guard {
        enabled: l1_guard_enabled,
        max_staleness_blocks: max_staleness,
        spot_asset_id: 107,
        min_spot_raw: min_spot,
        max_spot_raw: max_spot,
        ..FullL1Guard::default()
    };
    encode_execute_guarded(token, amount_in, min_profit, guard, steps)
}

/// Encode execute() calldata with full L1Read (0x0807 oracle, 0x0808 spot, 0x0809 block, 0x080e BBO) guards.
pub fn encode_execute_guarded(
    token: Address,
    amount_in: U256,
    min_profit: U256,
    guard: FullL1Guard,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    assert!(steps.len() <= MAX_STEPS_PER_TX, "too many steps");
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
        l1Guard: guard.into(),
        steps: abi_steps,
    };
    Bytes::from(call.abi_encode())
}

/// Encode executeCoreWriter() calldata for batched HIP-3 perp orders & USD class transfers with L1Read guards.
pub fn encode_execute_core_writer(guard: FullL1Guard, raw_actions: &[Vec<u8>]) -> Bytes {
    assert!(!raw_actions.is_empty() && raw_actions.len() <= MAX_STEPS_PER_TX);
    let call = executeCoreWriterCall {
        l1Guard: guard.into(),
        rawActions: raw_actions.iter().map(|a| Bytes::from(a.clone())).collect(),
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
        VenueKind::Quoted => 170_000,
        VenueKind::UniV2 => 100_000,
        VenueKind::UniV3 => 140_000,
        VenueKind::AlgebraV3 => 145_000,
        VenueKind::Solidly => 110_000,
        VenueKind::Erc4626 => 90_000,
        VenueKind::HyperCoreSpot => 200_000,
        VenueKind::HyperCorePerp => 200_000,
        VenueKind::Hip2Hyperliquidity => 180_000,
        VenueKind::Hip3Perp => 210_000,
        VenueKind::Hip4Outcome => 220_000,
    }
}


/// Verified HyperEVM (chain 999) Morpho Blue singleton (0 bps flash loan).
pub const MORPHO_BLUE_ADDR: Address = alloy_primitives::address!("0x68e37dE8d93d3496ae143F2E900490f6280C57cD");
/// Verified HyperEVM (chain 999) HyperLend Aave V3 Pool (4 bps flashLoanSimple).
pub const HYPERLEND_POOL_ADDR: Address = alloy_primitives::address!("0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b");
/// HyperLend Aave V3 flashLoanSimple premium in bps (verified live on chain 999).
pub const HYPERLEND_FEE_BPS: u64 = 4;

/// Multi-source flash-loan funding mode for FlashArbHL.executeFlash().
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashSource {
    SelfFunded = 0,
    MorphoBlue = 1,
    HyperLend = 2,
    CallbackV3 = 3,
    CallbackV2 = 4,
}

impl FlashSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SelfFunded => "self",
            Self::MorphoBlue => "morpho_0bps",
            Self::HyperLend => "hyperlend_4bps",
            Self::CallbackV3 => "callback_v3_0bps",
            Self::CallbackV2 => "callback_v2_0bps",
        }
    }

    pub const fn default_lender(self) -> Address {
        match self {
            Self::MorphoBlue => MORPHO_BLUE_ADDR,
            Self::HyperLend => HYPERLEND_POOL_ADDR,
            _ => Address::ZERO,
        }
    }
}

/// Live available flash-loan liquidity for a single token on HyperEVM (zero-alloc, Copy).
#[derive(Clone, Copy, Debug, Default)]
pub struct FlashLiquidity {
    pub morpho_available: U256,
    pub hyperlend_available: U256,
}

/// Zero-alloc optimal flash-loan source selector:
/// 1) CallbackV3 / CallbackV2 (0 bps, lowest gas) for pure EVM >=2-step cycles starting on V3/Algebra/V2.
/// 2) MorphoBlue (0 bps, ~$33M+ liquidity) for any route needing upfront capital.
/// 3) HyperLend (4 bps, ~$28M+ liquidity incl. 758 UETH) when Morpho lacks depth.
/// 4) SelfFunded fallback.
pub fn select_flash_source(
    first_step_kind: VenueKind,
    step_count: usize,
    is_pure_evm_cycle: bool,
    amount_in: U256,
    liq: FlashLiquidity,
) -> FlashSource {
    if is_pure_evm_cycle && step_count >= 2 {
        match first_step_kind {
            VenueKind::UniV3 | VenueKind::AlgebraV3 => return FlashSource::CallbackV3,
            VenueKind::UniV2 => return FlashSource::CallbackV2,
            _ => {}
        }
    }
    if liq.morpho_available >= amount_in && !amount_in.is_zero() {
        return FlashSource::MorphoBlue;
    }
    if liq.hyperlend_available >= amount_in && !amount_in.is_zero() {
        return FlashSource::HyperLend;
    }
    FlashSource::SelfFunded
}

/// Exact flash-loan fee in input-token wei (rounds up like Aave V3 / HyperLend).
pub fn flash_fee_wei(source: FlashSource, amount_in: U256) -> U256 {
    match source {
        FlashSource::HyperLend => {
            if amount_in.is_zero() {
                U256::ZERO
            } else {
                (amount_in * U256::from(HYPERLEND_FEE_BPS) + U256::from(9_999u64)) / U256::from(10_000u64)
            }
        }
        _ => U256::ZERO,
    }
}

/// Extra gas overhead for the chosen flash-loan funding path.
pub const fn flash_gas_overhead(source: FlashSource) -> u32 {
    match source {
        FlashSource::SelfFunded => 0,
        FlashSource::CallbackV3 => 15_000,
        FlashSource::CallbackV2 => 20_000,
        FlashSource::MorphoBlue => 55_000,
        FlashSource::HyperLend => 120_000,
    }
}

/// Encode FlashArbHL.executeFlash() calldata.
pub fn encode_execute_flash(
    source: FlashSource,
    lender: Address,
    token: Address,
    amount_in: U256,
    min_profit: U256,
    guard: FullL1Guard,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    assert!(!steps.is_empty() && steps.len() <= MAX_STEPS_PER_TX, "bad step count");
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
    let call = executeFlashCall {
        flashSource: source as u8,
        flashLender: lender,
        token,
        amountIn: amount_in,
        minProfit: min_profit,
        l1Guard: guard.into(),
        steps: abi_steps,
    };
    Bytes::from(call.abi_encode())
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
        assert!(cd.len() > 64);
    }

    #[test]
    fn flash_source_selection_and_fee() {
        let liq = FlashLiquidity {
            morpho_available: U256::from(1000u64),
            hyperlend_available: U256::from(5000u64),
        };
        assert_eq!(select_flash_source(VenueKind::UniV3, 2, true, U256::from(500u64), liq), FlashSource::CallbackV3);
        assert_eq!(select_flash_source(VenueKind::AlgebraV3, 2, true, U256::from(500u64), liq), FlashSource::CallbackV3);
        assert_eq!(select_flash_source(VenueKind::UniV2, 2, true, U256::from(500u64), liq), FlashSource::CallbackV2);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(800u64), liq), FlashSource::MorphoBlue);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(2000u64), liq), FlashSource::HyperLend);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(9000u64), liq), FlashSource::SelfFunded);
        assert_eq!(flash_fee_wei(FlashSource::MorphoBlue, U256::from(10_000u64)), U256::ZERO);
        assert_eq!(flash_fee_wei(FlashSource::HyperLend, U256::from(10_000u64)), U256::from(4u64));
        let steps = vec![
            (1u8, Address::ZERO, Address::ZERO, Address::ZERO, true, 500u32, U256::ZERO, vec![]),
            (1u8, Address::ZERO, Address::ZERO, Address::ZERO, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd = encode_execute_flash(FlashSource::MorphoBlue, MORPHO_BLUE_ADDR, Address::ZERO, U256::from(1000u64), U256::from(1u64), FullL1Guard::default(), &steps);
        assert!(cd.len() > 128);
    }

    #[test]
    fn encode_hip3_core_writer_batch() {
        let guard = FullL1Guard {
            enabled: true,
            oracle_asset_id: 110_000,
            min_oracle_raw: 340_000_000,
            max_oracle_raw: 350_000_000,
            bbo_asset_id: 110_000,
            min_bbo_bid_raw: 344_000_000,
            max_bbo_ask_raw: 346_000_000,
            ..FullL1Guard::default()
        };
        let xfer = crate::venues::hip3::encode_corewriter_usd_class_transfer(1_000_000_000, true).to_vec();
        let ord = crate::venues::hip3::encode_corewriter_limit_order(110_000, true, 345_600_000, 1_000_000, false, 1, 42).to_vec();
        let cd = encode_execute_core_writer(guard, &[xfer, ord]);
        assert!(cd.len() > 256);
    }
}
