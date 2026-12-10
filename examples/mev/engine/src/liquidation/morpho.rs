//! Morpho Blue liquidation math, market watchlist, and FlashLiquidator calldata encoding.
//!
//! Morpho Blue natively supports flash-liquidations via `IMorpho.liquidate(..., callbackData)`
//! which transfers seized collateral to the liquidator BEFORE pulling `repaidAssets` in
//! `onMorphoLiquidate` — zero flashloan fee and minimal gas.

use crate::types::SwapStep;
use crate::venues::encode::{
    MAX_BID_BPS, MarketParams, Step, executeMorphoLiquidationCall, to_abi_step,
};
use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy_sol_types::{SolCall, SolValue};

/// Canonical Morpho Blue singleton on Ethereum mainnet.
pub const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");
/// Morpho Blue AdaptiveCurveIRM on Ethereum mainnet.
pub const MORPHO_ADAPTIVE_IRM: Address = address!("870aC11D48B15DB9a138Cf899d20F13F79Ba00BC");

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Morpho Blue `ORACLE_PRICE_SCALE = 10^36`.
pub const ORACLE_PRICE_SCALE_U128_LO: u128 = 1_000_000_000_000_000_000; // squared = 1e36
/// Morpho Blue `LIQUIDATION_CURSOR = 0.3e18`.
pub const LIF_CURSOR_WAD: u128 = 300_000_000_000_000_000;
/// Morpho Blue `MAX_LIQUIDATION_INCENTIVE_FACTOR = 1.15e18`.
pub const MAX_LIF_WAD: u128 = 1_150_000_000_000_000_000;


/// One Morpho Blue isolated lending market.
#[derive(Clone, Copy, Debug)]
pub struct MorphoMarket {
    pub id: B256,
    pub loan_token: Address,
    pub collateral_token: Address,
    pub oracle: Address,
    pub irm: Address,
    pub lltv_wad: u128,
    /// Cached on-chain oracle price (scaled by 1e36: loan_token units per 1 collateral_token unit * 1e36).
    pub oracle_price_e36: U256,
    /// Total borrow assets & shares for share->asset conversion.
    pub total_borrow_assets: u128,
    pub total_borrow_shares: u128,
}

impl Default for MorphoMarket {
    fn default() -> Self {
        Self {
            id: B256::ZERO,
            loan_token: Address::ZERO,
            collateral_token: Address::ZERO,
            oracle: Address::ZERO,
            irm: Address::ZERO,
            lltv_wad: 0,
            oracle_price_e36: U256::ZERO,
            total_borrow_assets: 0,
            total_borrow_shares: 0,
        }
    }
}

impl MorphoMarket {
    /// Computes canonical Morpho Blue market ID: `keccak256(abi.encode(MarketParams))`.
    pub fn compute_id(
        loan_token: Address,
        collateral_token: Address,
        oracle: Address,
        irm: Address,
        lltv_wad: u128,
    ) -> B256 {
        let mp = MarketParams {
            loanToken: loan_token,
            collateralToken: collateral_token,
            oracle,
            irm,
            lltv: U256::from(lltv_wad),
        };
        keccak256(mp.abi_encode())
    }
}

/// One watched borrower position inside a Morpho Blue market.
#[derive(Clone, Copy, Debug, Default)]
pub struct MorphoPosition {
    pub market_idx: u16,
    pub borrower: Address,
    pub collateral: u128,
    pub borrow_shares: u128,
    pub active: bool,
}

/// Evaluated profitable Morpho Blue liquidation parameters.
#[derive(Clone, Copy, Debug)]
pub struct MorphoLiqPlan {
    pub market_idx: u16,
    pub borrower: Address,
    pub collateral_token: Address,
    pub loan_token: Address,
    pub seized_assets: U256,
    pub repaid_assets: U256,
    pub repaid_shares: U256,
    pub health_factor_wad: u128,
    pub lif_wad: u128,
}

/// Exact Morpho Blue liquidation incentive factor:
/// `LIF = min(1.15e18, WAD^2 / (WAD - 0.3 * (WAD - lltv)))`.
#[inline]
pub fn liquidation_incentive_factor(lltv_wad: u128) -> u128 {
    let lltv = lltv_wad.min(WAD);
    let penalty_gap = ((WAD - lltv) as u128).saturating_mul(LIF_CURSOR_WAD) / WAD;
    let denom = WAD.saturating_sub(penalty_gap).max(1);
    let raw = U256::from(WAD)
        .saturating_mul(U256::from(WAD))
        / U256::from(denom);
    raw.saturating_to::<u128>().min(MAX_LIF_WAD)
}

/// Converts Morpho Blue borrow shares to borrow assets (rounding up, matching `SharesMathLib.toAssetsUp`).
#[inline]
pub fn borrow_shares_to_assets_up(
    borrow_shares: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
) -> U256 {
    if borrow_shares == 0 {
        return U256::ZERO;
    }
    const VIRTUAL_SHARES: u128 = 1_000_000;
    const VIRTUAL_ASSETS: u128 = 1;
    let num = U256::from(borrow_shares)
        .saturating_mul(U256::from(total_borrow_assets.saturating_add(VIRTUAL_ASSETS)));
    let den = U256::from(total_borrow_shares.saturating_add(VIRTUAL_SHARES));
    num.saturating_add(den - U256::from(1u64)) / den
}

/// Computes Morpho Blue health factor in WAD (`< WAD` means liquidatable).
pub fn compute_health_factor_wad(
    collateral: u128,
    borrow_assets: U256,
    oracle_price_e36: U256,
    lltv_wad: u128,
) -> u128 {
    if borrow_assets.is_zero() {
        return u128::MAX;
    }
    if collateral == 0 || oracle_price_e36.is_zero() || lltv_wad == 0 {
        return 0;
    }
    let scale_e36 = U256::from(ORACLE_PRICE_SCALE_U128_LO) * U256::from(ORACLE_PRICE_SCALE_U128_LO);
    // max_borrow = collateral * price / 1e36 * lltv / 1e18
    let coll_in_loan = U256::from(collateral).saturating_mul(oracle_price_e36) / scale_e36;
    let max_borrow = coll_in_loan.saturating_mul(U256::from(lltv_wad)) / U256::from(WAD);
    // hf_wad = max_borrow * 1e18 / borrow_assets
    (max_borrow.saturating_mul(U256::from(WAD)) / borrow_assets).saturating_to::<u128>()
}

/// Evaluates whether a Morpho Blue position is liquidatable under `oracle_price_e36`.
/// Returns `Some(MorphoLiqPlan)` with exact `seized_assets` and `repaid_assets` if HF < 1.0.
pub fn evaluate_position(
    market_idx: u16,
    market: &MorphoMarket,
    pos: &MorphoPosition,
    oracle_price_override: Option<U256>,
) -> Option<MorphoLiqPlan> {
    if !pos.active || pos.collateral == 0 || pos.borrow_shares == 0 {
        return None;
    }
    let price_e36 = oracle_price_override.unwrap_or(market.oracle_price_e36);
    if price_e36.is_zero() || market.lltv_wad == 0 {
        return None;
    }
    let borrow_assets = borrow_shares_to_assets_up(
        pos.borrow_shares,
        market.total_borrow_assets,
        market.total_borrow_shares,
    );
    if borrow_assets.is_zero() {
        return None;
    }
    let hf_wad = compute_health_factor_wad(pos.collateral, borrow_assets, price_e36, market.lltv_wad);
    if hf_wad >= WAD {
        return None;
    }

    let lif_wad = liquidation_incentive_factor(market.lltv_wad);
    let scale_e36 = U256::from(ORACLE_PRICE_SCALE_U128_LO) * U256::from(ORACLE_PRICE_SCALE_U128_LO);
    // Max collateral seizable if full debt is repaid:
    // seized_for_full_debt = borrow_assets * LIF * 1e36 / (1e18 * price_e36)
    let seized_for_full = borrow_assets
        .saturating_mul(U256::from(lif_wad))
        .saturating_mul(scale_e36)
        / (U256::from(WAD).saturating_mul(price_e36));

    let coll_u256 = U256::from(pos.collateral);
    let (seized_assets, repaid_assets, repaid_shares) = if seized_for_full <= coll_u256 {
        // Healthy enough collateral to cover 100% of borrow_shares with full LIF.
        (seized_for_full, borrow_assets, U256::from(pos.borrow_shares))
    } else {
        // Bad-debt boundary: seize 100% of collateral, repay proportional loan assets.
        let repaid = coll_u256
            .saturating_mul(price_e36)
            .saturating_mul(U256::from(WAD))
            / (U256::from(lif_wad).saturating_mul(scale_e36));
        if repaid.is_zero() {
            return None;
        }
        (coll_u256, repaid, U256::ZERO)
    };
    if seized_assets.is_zero() || repaid_assets.is_zero() {
        return None;
    }

    Some(MorphoLiqPlan {
        market_idx,
        borrower: pos.borrower,
        collateral_token: market.collateral_token,
        loan_token: market.loan_token,
        seized_assets,
        repaid_assets,
        repaid_shares,
        health_factor_wad: hf_wad,
        lif_wad,
    })
}

/// Encodes `FlashLiquidator.executeMorphoLiquidation(...)` calldata.
/// Exactly one of `seized_assets` or `repaid_shares` must be non-zero (matching Morpho Blue).
pub fn encode_execute_morpho_liquidation(
    market: &MorphoMarket,
    borrower: Address,
    seized_assets: U256,
    repaid_shares: U256,
    min_profit: U256,
    bid_bps: u16,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
) -> Bytes {
    assert!(bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(
        seized_assets.is_zero() != repaid_shares.is_zero(),
        "Morpho liquidate requires exactly one of seized_assets or repaid_shares"
    );
    assert!(!swap_steps.is_empty(), "liquidation requires collateral->loan swap steps");

    let mp = MarketParams {
        loanToken: market.loan_token,
        collateralToken: market.collateral_token,
        oracle: market.oracle,
        irm: market.irm,
        lltv: U256::from(market.lltv_wad),
    };
    let abi_swap: Vec<Step> = swap_steps.iter().map(to_abi_step).collect();
    let abi_profit: Vec<Step> = profit_steps.iter().map(to_abi_step).collect();
    let call = executeMorphoLiquidationCall {
        market: mp,
        borrower,
        seizedAssets: seized_assets,
        repaidShares: repaid_shares,
        minProfit: min_profit,
        bidBps: U256::from(bid_bps),
        swapSteps: abi_swap,
        profitSteps: abi_profit,
    };
    Bytes::from(call.abi_encode())
}

/// Canonical high-TVL Ethereum mainnet Morpho Blue markets for default monitoring.
pub fn mainnet_seed_markets() -> [MorphoMarket; 4] {
    use super::oracle::{TOKEN_CBBTC, TOKEN_USDC, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
    let configs = [
        // wstETH / WETH 94.5% LLTV
        (
            TOKEN_WETH,
            TOKEN_WSTETH,
            address!("2a01EB9496094dA03c4E364Def50f5aD1280AD72"),
            MORPHO_ADAPTIVE_IRM,
            945_000_000_000_000_000u128,
        ),
        // wstETH / USDC 86% LLTV
        (
            TOKEN_USDC,
            TOKEN_WSTETH,
            address!("48F7E36EB6B826B2dF4B2E630B62Cd25e89E40e2"),
            MORPHO_ADAPTIVE_IRM,
            860_000_000_000_000_000u128,
        ),
        // WBTC / USDC 86% LLTV
        (
            TOKEN_USDC,
            TOKEN_WBTC,
            address!("Dddd770BADd886dF3864029e4B373B5F6316ea2E"),
            MORPHO_ADAPTIVE_IRM,
            860_000_000_000_000_000u128,
        ),
        // cbBTC / USDC 86% LLTV
        (
            TOKEN_USDC,
            TOKEN_CBBTC,
            address!("A6D6950c9F177F1De7f7757FB33539e3Ec60182a"),
            MORPHO_ADAPTIVE_IRM,
            860_000_000_000_000_000u128,
        ),
    ];
    configs.map(|(loan, coll, oracle, irm, lltv)| MorphoMarket {
        id: MorphoMarket::compute_id(loan, coll, oracle, irm, lltv),
        loan_token: loan,
        collateral_token: coll,
        oracle,
        irm,
        lltv_wad: lltv,
        oracle_price_e36: U256::ZERO,
        total_borrow_assets: 0,
        total_borrow_shares: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lif_matches_morpho_blue_spec() {
        // 86% LLTV => denom = 1 - 0.3 * 0.14 = 0.958 => LIF = 1 / 0.958 = 1.0438413361169102...
        let lif_86 = liquidation_incentive_factor(860_000_000_000_000_000);
        assert!(lif_86 > 1_043_800_000_000_000_000 && lif_86 < 1_043_900_000_000_000_000, "lif_86={lif_86}");
        // Very low LLTV caps at 1.15e18
        let lif_50 = liquidation_incentive_factor(500_000_000_000_000_000);
        assert_eq!(lif_50, MAX_LIF_WAD);
    }

    #[test]
    fn underwater_morpho_position_evaluates_seized_and_repaid() {
        let mut market = mainnet_seed_markets()[0]; // wstETH / WETH 94.5% LLTV
        market.total_borrow_assets = 1_000 * WAD;
        market.total_borrow_shares = 1_000 * WAD;
        // 1 wstETH = 1.10 WETH (1.10e36)
        let scale_e36 = U256::from(WAD) * U256::from(WAD);
        market.oracle_price_e36 = scale_e36 * U256::from(110u64) / U256::from(100u64);

        // Collateral = 10 wstETH (worth 11 WETH, max_borrow = 10.395 WETH), debt = 10.5 WETH -> underwater!
        let pos = MorphoPosition {
            market_idx: 0,
            borrower: address!("1234567890123456789012345678901234567890"),
            collateral: 10 * WAD,
            borrow_shares: 10_500_000_000_000_000_000,
            active: true,
        };
        let plan = evaluate_position(0, &market, &pos, None).expect("must be liquidatable");
        assert!(plan.health_factor_wad < WAD);
        assert!(plan.seized_assets > U256::ZERO && plan.seized_assets <= U256::from(pos.collateral));
        assert!(plan.repaid_assets > U256::ZERO);
    }
}
