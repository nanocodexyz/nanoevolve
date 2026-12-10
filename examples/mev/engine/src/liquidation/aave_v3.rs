//! Aave V3 liquidation math, close-factor rules, and FlashLiquidator calldata encoding.
//!
//! Uses Aave V3 mainnet close-factor rules:
//! - `HF >= 1.0`: healthy (not liquidatable).
//! - `0.95 <= HF < 1.0` and debt >= $2,000: 50% max close factor.
//! - `HF < 0.95` or debt < $2,000: 100% max close factor.

use crate::types::{FlashSource, SwapStep};
use crate::venues::encode::{MAX_BID_BPS, Step, executeAaveV3LiquidationCall, to_abi_step};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Aave V3 Pool on Ethereum mainnet.
pub const AAVE_V3_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
/// Canonical Aave V3 Oracle on Ethereum mainnet.
pub const AAVE_V3_ORACLE: Address = address!("54586bE62E3c3580375aE3723C145253060Ca0C2");
/// Canonical Aave V3 ProtocolDataProvider on Ethereum mainnet.
pub const AAVE_V3_PROTOCOL_DATA_PROVIDER: Address = address!("7B4EB56E7CD4b454BA8ff71E4518426369a138a3");

/// IPool.getUserAccountData(address) selector.
pub const SEL_GET_USER_ACCOUNT_DATA: [u8; 4] = [0xbf, 0x92, 0x85, 0x7c];
/// IProtocolDataProvider.getUserReserveData(address,address) selector.
pub const SEL_GET_USER_RESERVE_DATA: [u8; 4] = [0x28, 0xdd, 0x2d, 0x01];
/// IProtocolDataProvider.getReserveConfigurationData(address) selector.
pub const SEL_GET_RESERVE_CONFIG_DATA: [u8; 4] = [0x3e, 0x15, 0x01, 0x41];
/// IAaveOracle.getAssetPrice(address) selector.
pub const SEL_GET_ASSET_PRICE: [u8; 4] = [0xb3, 0x59, 0x6f, 0x07];

/// Borrow(address,address,address,uint256,uint8,uint256,uint16) event topic0.
pub const TOPIC_BORROW: B256 = b256!("b3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0");
/// Repay(address,address,address,uint256,bool) event topic0.
pub const TOPIC_REPAY: B256 = b256!("a534c8dbe71f871f9f3530e97a74601fea17b426cae02e1c5aee42c96c784051");
/// LiquidationCall(address,address,address,uint256,uint256,address,bool) event topic0.
pub const TOPIC_LIQUIDATION_CALL: B256 = b256!("e413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286");

/// Top Ethereum mainnet Aave V3 reserves: (asset, decimals, default_liq_threshold_bps, default_liq_bonus_bps).
pub const AAVE_TOP_RESERVES: &[(Address, u8, u16, u16)] = &[
    (super::oracle::TOKEN_WBTC, 8, 8500, 10500),
    (super::oracle::TOKEN_WETH, 18, 8400, 10500),
    (super::oracle::TOKEN_CBBTC, 8, 8500, 10750),
    (super::oracle::TOKEN_WSTETH, 18, 8200, 10600),
    (super::oracle::TOKEN_RETH, 18, 7850, 10800),
    (super::oracle::TOKEN_WEETH, 18, 8100, 10700),
    (super::oracle::TOKEN_USDC, 6, 7800, 10450),
    (super::oracle::TOKEN_USDT, 6, 7800, 10450),
    (super::oracle::TOKEN_DAI, 18, 7700, 10500),
];

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Aave V3 close factor jumps from 50% to 100% below HF = 0.95.
pub const CLOSE_FACTOR_HF_THRESHOLD_WAD: u128 = 950_000_000_000_000_000;
/// Dust debt threshold ($2,000 in 8-decimal USD base currency) allowing 100% close factor.
pub const FULL_LIQ_DEBT_USD_E8: u128 = 2_000 * 100_000_000;

/// One watched Aave V3 borrower position (primary collateral + primary debt pair).
#[derive(Clone, Copy, Debug, Default)]
pub struct AavePosition {
    pub borrower: Address,
    pub collateral_asset: Address,
    pub debt_asset: Address,
    pub collateral_decimals: u8,
    pub debt_decimals: u8,
    /// Collateral balance in native token units.
    pub collateral_balance: u128,
    /// Debt balance in native token units.
    pub debt_balance: u128,
    /// Asset prices in Aave base currency (USD * 1e8).
    pub collateral_price_e8: u128,
    pub debt_price_e8: u128,
    /// Weighted liquidation threshold in bps (e.g. 8250 = 82.5%).
    pub liq_threshold_bps: u16,
    /// Liquidation bonus in bps (e.g. 10500 = 5% bonus).
    pub liq_bonus_bps: u16,
    /// Optional total account HF from `getUserAccountData` (WAD) when borrower holds multi-asset basket.
    pub account_hf_wad: u128,
    pub active: bool,
}

/// Evaluated Aave V3 liquidation plan.
#[derive(Clone, Copy, Debug)]
pub struct AaveLiqPlan {
    pub borrower: Address,
    pub collateral_asset: Address,
    pub debt_asset: Address,
    pub debt_to_cover: U256,
    pub expected_seized_collateral: U256,
    pub health_factor_wad: u128,
    pub close_factor_bps: u16,
}

#[inline]
fn pow10_u256(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Computes the effective Aave V3 health factor in WAD (u128::MAX for inactive or zero-debt positions).
/// Zero heap allocations; used for eviction ranking and risk ordering.
#[inline]
pub fn position_health_factor_wad(pos: &AavePosition) -> u128 {
    if !pos.active || pos.debt_balance == 0 {
        return u128::MAX;
    }
    if pos.account_hf_wad > 0 {
        return pos.account_hf_wad;
    }
    if pos.collateral_balance == 0 || pos.collateral_price_e8 == 0 || pos.debt_price_e8 == 0 {
        return u128::MAX;
    }
    let c_scale = pow10_u256(pos.collateral_decimals);
    let d_scale = pow10_u256(pos.debt_decimals);
    let coll_usd_e8 = U256::from(pos.collateral_balance).saturating_mul(U256::from(pos.collateral_price_e8)) / c_scale;
    let debt_usd_e8 = U256::from(pos.debt_balance).saturating_mul(U256::from(pos.debt_price_e8)) / d_scale;
    if debt_usd_e8.is_zero() {
        return u128::MAX;
    }
    let weighted_coll = coll_usd_e8.saturating_mul(U256::from(pos.liq_threshold_bps)) / U256::from(10_000u64);
    (weighted_coll.saturating_mul(U256::from(WAD)) / debt_usd_e8).saturating_to::<u128>()
}

/// Evaluates whether an Aave V3 borrower is liquidatable under optional price overrides (8-dec USD).
pub fn evaluate_position(pos: &AavePosition, coll_price_override_e8: Option<u128>, debt_price_override_e8: Option<u128>) -> Option<AaveLiqPlan> {
    if !pos.active || pos.collateral_balance == 0 || pos.debt_balance == 0 {
        return None;
    }
    let c_price = coll_price_override_e8.unwrap_or(pos.collateral_price_e8);
    let d_price = debt_price_override_e8.unwrap_or(pos.debt_price_e8);
    if c_price == 0 || d_price == 0 || pos.liq_bonus_bps <= 10_000 {
        return None;
    }

    let c_scale = pow10_u256(pos.collateral_decimals);
    let d_scale = pow10_u256(pos.debt_decimals);

    let coll_usd_e8 = U256::from(pos.collateral_balance).saturating_mul(U256::from(c_price)) / c_scale;
    let debt_usd_e8 = U256::from(pos.debt_balance).saturating_mul(U256::from(d_price)) / d_scale;
    if debt_usd_e8.is_zero() {
        return None;
    }

    // Recompute HF under any oracle price override; fall back to cached account_hf_wad if no override.
    let hf_wad = if coll_price_override_e8.is_some() || debt_price_override_e8.is_some() || pos.account_hf_wad == 0 {
        let weighted_coll = coll_usd_e8.saturating_mul(U256::from(pos.liq_threshold_bps)) / U256::from(10_000u64);
        (weighted_coll.saturating_mul(U256::from(WAD)) / debt_usd_e8).saturating_to::<u128>()
    } else {
        pos.account_hf_wad
    };

    if hf_wad >= WAD {
        return None;
    }

    let close_factor_bps: u16 = if hf_wad < CLOSE_FACTOR_HF_THRESHOLD_WAD || debt_usd_e8 < U256::from(FULL_LIQ_DEBT_USD_E8) { 10_000 } else { 5_000 };

    let max_debt_cover = U256::from(pos.debt_balance).saturating_mul(U256::from(close_factor_bps)) / U256::from(10_000u64);
    if max_debt_cover.is_zero() {
        return None;
    }

    // Collateral needed to cover max_debt_cover with liquidation bonus:
    // seized = debt_to_cover * debt_price * c_scale * bonus_bps / (d_scale * coll_price * 10_000)
    let raw_seized = max_debt_cover.saturating_mul(U256::from(d_price)).saturating_mul(c_scale).saturating_mul(U256::from(pos.liq_bonus_bps))
        / (d_scale.saturating_mul(U256::from(c_price)).saturating_mul(U256::from(10_000u64)));

    let coll_cap = U256::from(pos.collateral_balance);
    let (debt_to_cover, expected_seized_collateral) = if raw_seized <= coll_cap {
        (max_debt_cover, raw_seized)
    } else {
        // Cap debt_to_cover so we never request more collateral than the borrower holds.
        let capped_debt = coll_cap.saturating_mul(U256::from(c_price)).saturating_mul(d_scale).saturating_mul(U256::from(10_000u64))
            / (c_scale.saturating_mul(U256::from(d_price)).saturating_mul(U256::from(pos.liq_bonus_bps)));
        (capped_debt, coll_cap)
    };
    if debt_to_cover.is_zero() || expected_seized_collateral.is_zero() {
        return None;
    }

    Some(AaveLiqPlan {
        borrower: pos.borrower,
        collateral_asset: pos.collateral_asset,
        debt_asset: pos.debt_asset,
        debt_to_cover,
        expected_seized_collateral,
        health_factor_wad: hf_wad,
        close_factor_bps,
    })
}

/// Encodes `FlashLiquidator.executeAaveV3Liquidation(...)` calldata.
pub fn encode_execute_aave_v3_liquidation(
    flash_source: FlashSource,
    collateral_asset: Address,
    debt_asset: Address,
    borrower: Address,
    debt_to_cover: U256,
    min_profit: U256,
    bid_bps: u16,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
) -> Bytes {
    assert!(bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(!debt_to_cover.is_zero(), "debt_to_cover must be > 0");
    assert!(!swap_steps.is_empty(), "Aave liquidation requires swap steps");
    let abi_swap: Vec<Step> = swap_steps.iter().map(to_abi_step).collect();
    let abi_profit: Vec<Step> = profit_steps.iter().map(to_abi_step).collect();
    let call = executeAaveV3LiquidationCall {
        flashSource: flash_source as u8,
        collateralAsset: collateral_asset,
        debtAsset: debt_asset,
        borrower,
        debtToCover: debt_to_cover,
        minProfit: min_profit,
        bidBps: U256::from(bid_bps),
        swapSteps: abi_swap,
        profitSteps: abi_profit,
    };
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{TOKEN_USDC, TOKEN_WETH};
    use super::*;

    #[test]
    fn aave_v3_close_factor_50_vs_100_percent() {
        let base_pos = AavePosition {
            borrower: address!("1111111111111111111111111111111111111111"),
            collateral_asset: TOKEN_WETH,
            debt_asset: TOKEN_USDC,
            collateral_decimals: 18,
            debt_decimals: 6,
            collateral_balance: 10 * WAD,        // 10 WETH
            debt_balance: 25_000_000_000,        // 25,000 USDC
            collateral_price_e8: 3000_0000_0000, // $3000 -> coll=$30k, weighted @ 82.5% = $24,750 -> HF=0.99
            debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8250,
            liq_bonus_bps: 10500, // 5% bonus
            account_hf_wad: 0,
            active: true,
        };
        // HF = 24750/25000 = 0.99 -> 50% close factor
        let p50 = evaluate_position(&base_pos, None, None).expect("liquidatable at HF 0.99");
        assert_eq!(p50.close_factor_bps, 5_000);
        assert_eq!(p50.debt_to_cover, U256::from(12_500_000_000u128));

        // Oracle drop to $2700 -> weighted=$22,275 -> HF=0.891 < 0.95 -> 100% close factor
        let p100 = evaluate_position(&base_pos, Some(2700_0000_0000), None).expect("liquidatable at HF 0.89");
        assert_eq!(p100.close_factor_bps, 10_000);
        assert!(p100.debt_to_cover > p50.debt_to_cover);
    }
}
