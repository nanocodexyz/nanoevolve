//! Euler V2 EVK (Euler Vault Kit) reverse-Dutch-auction liquidation scanner and encoder.
//!
//! Euler V2 liquidations route through the Ethereum Vault Connector (EVC) and feature a dynamic
//! reverse-Dutch-auction discount:
//!   `discount = min(maxLiquidationDiscount, 1 - healthScore)`
//! where `healthScore = weightedCollateralValue / liabilityValue` (`< 1.0` = violator).
//! As a borrower's health deteriorates further below 1.0, the liquidator discount climbs smoothly
//! from 0% up to `maxLiquidationDiscount`, allowing the fastest searcher with the tightest DEX
//! execution to capture the liquidation as soon as `discount > swap_slippage + gas`.

use super::abi::{FlashKind, executeEulerV2LiquidationCall, to_liq_abi_step};
use crate::types::SwapStep;
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Euler V2 Ethereum Vault Connector (EVC) on Ethereum mainnet.
pub const EULER_V2_EVC: Address = address!("0C9a3dd6b8F28529d72d7f9cE918D493519EE383");
/// Canonical Euler V2 eVault Factory on Ethereum mainnet.
pub const EULER_V2_FACTORY: Address = address!("29a56a1b8214D9Cf7c5561811750D5cBDb45CC8e");
/// Canonical Euler V2 AccountLens on Ethereum mainnet.
pub const EULER_V2_ACCOUNT_LENS: Address = address!("16B4e71B4457F8295E09cA80e0a0B16a46F7a086");
/// Canonical Euler V2 VaultLens on Ethereum mainnet.
pub const EULER_V2_VAULT_LENS: Address = address!("0e839522083287E62794c4866008819609008982");

/// IEVault.checkLiquidation(address,address,address) -> (uint256 maxRepay, uint256 maxYield) selector.
pub const SEL_CHECK_LIQUIDATION: [u8; 4] = [0x9f, 0x3b, 0x73, 0x62];
/// IEVault.accountLiquidity(address,bool) -> (uint256 collateralValue, uint256 liabilityValue) selector.
pub const SEL_ACCOUNT_LIQUIDITY: [u8; 4] = [0x3d, 0x26, 0x93, 0x45];
/// IEVault.debtOf(address) -> uint256 selector (0xd001e341).
pub const SEL_DEBT_OF: [u8; 4] = [0xd0, 0x01, 0xe3, 0x41];
/// Borrow(address indexed account, uint256 assets) topic0.
pub const TOPIC_BORROW: B256 = b256!("c7f505b2f371ae2175ee4913f4499e1f2633a7b5936321eed1cdaeb6115181d2");
/// Liquidate(address indexed liquidator, address indexed violator, address collateral, uint256 repayAssets, uint256 yieldBalance) topic0.
pub const TOPIC_LIQUIDATE: B256 = b256!("d4b0f6b9711e5f70e3b7e49d80b04cc4c11c9f08a6c0f8f7be76b7f7e4312d4b");

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Maximum sane discount cap in bps (EVK config scale is 1e4).
pub const MAX_EVK_DISCOUNT_BPS: u16 = 9_500;

/// One monitored Euler V2 EVK borrower position across a liability vault & collateral vault pair.
#[derive(Clone, Copy, Debug, Default)]
pub struct EulerV2Position {
    pub evc: Address,
    pub liability_vault: Address,
    pub collateral_vault: Address,
    pub violator: Address,
    pub debt_token: Address,
    pub col_token: Address,
    pub debt_decimals: u8,
    pub col_decimals: u8,
    /// Violator's outstanding debt in underlying `debt_token` units.
    pub debt_assets: u128,
    /// Violator's debt shares inside `liability_vault` (0 = use `debt_assets` 1:1).
    pub debt_shares: u128,
    /// Total vault borrows & shares for exact share conversion (0 = 1:1).
    pub total_borrows: u128,
    pub total_borrow_shares: u128,
    /// Violator's collateral vault share balance (`eVault` shares).
    pub col_shares: u128,
    /// Underlying collateral assets backing `col_shares`.
    pub col_assets: u128,
    /// Oracle prices in WAD (1e18 unit-of-account per 1 full token).
    pub debt_price_e18: u128,
    pub col_price_e18: u128,
    /// Liquidation LTV configured on `liability_vault` for `collateral_vault` in bps (e.g. 8500 = 85%).
    pub liq_ltv_bps: u16,
    /// Vault `maxLiquidationDiscount` in bps (e.g. 1000 = 10%, 1500 = 15%).
    pub max_discount_bps: u16,
    /// EVK liquidation cool-off window in seconds (typically 1s).
    pub cool_off_secs: u64,
    /// Timestamp of the last EVC status check for this violator (0 = cool-off satisfied).
    pub last_status_check_ts: u64,
    pub active: bool,
}

/// Evaluated Euler V2 reverse-Dutch-auction liquidation plan.
#[derive(Clone, Copy, Debug)]
pub struct EulerV2LiqPlan {
    pub evc: Address,
    pub liability_vault: Address,
    pub violator: Address,
    pub collateral_vault: Address,
    pub max_repay_shares: U256,
    pub min_yield_balance: U256,
    pub debt_token: Address,
    pub col_token: Address,
    pub debt_amt: U256,
    pub expected_col_out: U256,
    pub health_score_wad: u128,
    pub discount_bps: u16,
}

#[inline]
fn pow10_u256(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Computes Euler V2 health score in WAD (`weighted_collateral_value / liability_value`).
/// `< WAD` means violator is liquidatable.
pub fn compute_health_score_wad(
    col_assets: u128,
    debt_assets: u128,
    col_decimals: u8,
    debt_decimals: u8,
    col_price_e18: u128,
    debt_price_e18: u128,
    liq_ltv_bps: u16,
) -> u128 {
    if debt_assets == 0 {
        return u128::MAX;
    }
    if col_assets == 0 || col_price_e18 == 0 || debt_price_e18 == 0 || liq_ltv_bps == 0 {
        return 0;
    }
    let c_scale = pow10_u256(col_decimals);
    let d_scale = pow10_u256(debt_decimals);
    let col_val = U256::from(col_assets).saturating_mul(U256::from(col_price_e18)) / c_scale;
    let weighted_col_val = col_val.saturating_mul(U256::from(liq_ltv_bps)) / U256::from(10_000u64);
    let debt_val = U256::from(debt_assets).saturating_mul(U256::from(debt_price_e18)) / d_scale;
    if debt_val.is_zero() {
        return u128::MAX;
    }
    (weighted_col_val.saturating_mul(U256::from(WAD)) / debt_val).saturating_to::<u128>()
}

/// EVK reverse-Dutch-auction discount formula:
/// `discount_bps = min(max_discount_bps, floor((1 - health_score) * 10_000))`.
#[inline]
pub fn compute_reverse_dutch_discount_bps(health_score_wad: u128, max_discount_bps: u16) -> u16 {
    if health_score_wad >= WAD || max_discount_bps == 0 {
        return 0;
    }
    let deficit_wad = WAD - health_score_wad;
    let raw_bps = ((deficit_wad.saturating_mul(10_000)) / WAD) as u16;
    raw_bps.min(max_discount_bps).min(MAX_EVK_DISCOUNT_BPS)
}

/// Evaluates whether an Euler V2 borrower is liquidatable at `now_ts` under optional price overrides.
pub fn evaluate_position(
    pos: &EulerV2Position,
    now_ts: u64,
    col_price_override_e18: Option<u128>,
    debt_price_override_e18: Option<u128>,
) -> Option<EulerV2LiqPlan> {
    if !pos.active || pos.liability_vault == Address::ZERO || pos.collateral_vault == Address::ZERO || pos.violator == Address::ZERO {
        return None;
    }
    if pos.debt_assets == 0 || pos.col_assets == 0 {
        return None;
    }
    // Enforce EVK liquidation cool-off window when a recent status check timestamp is known.
    if pos.last_status_check_ts > 0 && now_ts < pos.last_status_check_ts.saturating_add(pos.cool_off_secs) {
        return None;
    }

    let c_price = col_price_override_e18.unwrap_or(pos.col_price_e18);
    let d_price = debt_price_override_e18.unwrap_or(pos.debt_price_e18);
    if c_price == 0 || d_price == 0 {
        return None;
    }

    let hs_wad = compute_health_score_wad(
        pos.col_assets,
        pos.debt_assets,
        pos.col_decimals,
        pos.debt_decimals,
        c_price,
        d_price,
        pos.liq_ltv_bps,
    );
    if hs_wad >= WAD {
        return None;
    }

    let discount_bps = compute_reverse_dutch_discount_bps(hs_wad, pos.max_discount_bps);
    if discount_bps == 0 {
        return None;
    }

    let c_scale = pow10_u256(pos.col_decimals);
    let d_scale = pow10_u256(pos.debt_decimals);
    let factor_denom = U256::from(10_000u16 - discount_bps);

    // Collateral needed to repay full debt with reverse-Dutch discount:
    // seized_col = debt_assets * debt_price * c_scale * 10_000 / (d_scale * col_price * (10_000 - discount_bps))
    let raw_seized_col = U256::from(pos.debt_assets)
        .saturating_mul(U256::from(d_price))
        .saturating_mul(c_scale)
        .saturating_mul(U256::from(10_000u64))
        / (d_scale.saturating_mul(U256::from(c_price)).saturating_mul(factor_denom));

    let col_cap = U256::from(pos.col_assets);
    let (debt_amt, expected_col_out) = if raw_seized_col <= col_cap {
        (U256::from(pos.debt_assets), raw_seized_col)
    } else {
        // Bad-debt boundary: seize 100% of collateral, repay proportional debt.
        let capped_debt = col_cap
            .saturating_mul(U256::from(c_price))
            .saturating_mul(d_scale)
            .saturating_mul(factor_denom)
            / (c_scale.saturating_mul(U256::from(d_price)).saturating_mul(U256::from(10_000u64)));
        (capped_debt, col_cap)
    };
    if debt_amt.is_zero() || expected_col_out.is_zero() {
        return None;
    }

    // Convert debt_amt to liability vault shares (rounding up).
    let max_repay_shares = if pos.total_borrows > 0 && pos.total_borrow_shares > 0 {
        let num = debt_amt.saturating_mul(U256::from(pos.total_borrow_shares));
        let den = U256::from(pos.total_borrows);
        num.saturating_add(den - U256::from(1u64)) / den
    } else if pos.debt_shares > 0 {
        debt_amt.saturating_mul(U256::from(pos.debt_shares)) / U256::from(pos.debt_assets)
    } else {
        debt_amt
    };

    // Convert expected_col_out to collateral vault shares with 99.5% minYieldBalance slippage guard.
    let expected_yield_shares = if pos.col_shares > 0 {
        expected_col_out.saturating_mul(U256::from(pos.col_shares)) / U256::from(pos.col_assets)
    } else {
        expected_col_out
    };
    let min_yield_balance = expected_yield_shares.saturating_mul(U256::from(995u64)) / U256::from(1_000u64);

    let evc = if pos.evc == Address::ZERO { EULER_V2_EVC } else { pos.evc };

    Some(EulerV2LiqPlan {
        evc,
        liability_vault: pos.liability_vault,
        violator: pos.violator,
        collateral_vault: pos.collateral_vault,
        max_repay_shares,
        min_yield_balance,
        debt_token: pos.debt_token,
        col_token: pos.col_token,
        debt_amt,
        expected_col_out,
        health_score_wad: hs_wad,
        discount_bps,
    })
}

/// Encodes `FlashLiquidator.executeEulerV2Liquidation(...)` calldata matching the shared ABI contract.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_euler_v2_liquidation(
    evc: Address,
    liability_vault: Address,
    violator: Address,
    collateral_vault: Address,
    max_repay_shares: U256,
    min_yield_balance: U256,
    debt_token: Address,
    col_token: Address,
    debt_amt: U256,
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(evc != Address::ZERO, "evc must be non-zero");
    assert!(liability_vault != Address::ZERO && collateral_vault != Address::ZERO, "vaults must be non-zero");
    assert!(!debt_amt.is_zero(), "debt_amt must be > 0");
    assert!(!swap_steps.is_empty(), "Euler V2 liquidation requires swap steps");
    let call = executeEulerV2LiquidationCall {
        evc,
        liabilityVault: liability_vault,
        violator,
        collateralVault: collateral_vault,
        maxRepayShares: max_repay_shares,
        minYieldBalance: min_yield_balance,
        debtToken: debt_token,
        colToken: col_token,
        debtAmt: debt_amt,
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        profitSteps: profit_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{TOKEN_USDC, TOKEN_WETH};
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn reverse_dutch_auction_discount_scales_monotonically_and_caps_at_max() {
        assert_eq!(compute_reverse_dutch_discount_bps(WAD, 1_500), 0);
        assert_eq!(compute_reverse_dutch_discount_bps(990_000_000_000_000_000, 1_500), 100); // HS=0.99 -> 1%
        assert_eq!(compute_reverse_dutch_discount_bps(950_000_000_000_000_000, 1_500), 500); // HS=0.95 -> 5%
        assert_eq!(compute_reverse_dutch_discount_bps(800_000_000_000_000_000, 1_500), 1_500); // HS=0.80 -> capped at 15%
    }

    #[test]
    fn euler_v2_position_respects_cooloff_and_computes_seized_yield() {
        let pos = EulerV2Position {
            evc: EULER_V2_EVC,
            liability_vault: address!("797DD80692c3b2dAdabCe8e30C07fDE5307D48a9"),
            collateral_vault: address!("D8b27CF359b7D15710a5BE299AF6e7Bf904984C2"),
            violator: address!("5555555555555555555555555555555555555555"),
            debt_token: TOKEN_USDC,
            col_token: TOKEN_WETH,
            debt_decimals: 6,
            col_decimals: 18,
            debt_assets: 26_000_000_000, // 26,000 USDC
            debt_shares: 25_000_000_000,
            total_borrows: 260_000_000_000,
            total_borrow_shares: 250_000_000_000,
            col_shares: 10 * WAD,
            col_assets: 10 * WAD,        // 10 WETH
            debt_price_e18: WAD,         // $1
            col_price_e18: 2_900 * WAD,  // $2,900 -> weighted @ 85% = $24,650 -> HS = 0.9480 -> discount = 5.19%
            liq_ltv_bps: 8500,
            max_discount_bps: 1500,
            cool_off_secs: 2,
            last_status_check_ts: 1_700_000_000,
            active: true,
        };

        // Inside cool-off window -> must return None
        assert!(evaluate_position(&pos, 1_700_000_001, None, None).is_none());

        // After cool-off -> liquidatable with ~519 bps discount
        let plan = evaluate_position(&pos, 1_700_000_002, None, None).expect("must liquidate post cool-off");
        assert_eq!(plan.discount_bps, 519);
        assert_eq!(plan.debt_amt, U256::from(26_000_000_000u128));
        assert_eq!(plan.max_repay_shares, U256::from(25_000_000_000u128));
        // 26,000 / (2,900 * (1 - 0.0519)) ≈ 9.456 WETH
        assert!(plan.expected_col_out > U256::from(9_400_000_000_000_000_000u128));
        assert!(plan.expected_col_out <= U256::from(10 * WAD));
    }

    #[test]
    fn encode_execute_euler_v2_liquidation_roundtrips() {
        let step = SwapStep {
            kind: VenueKind::UniV3,
            pool: address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_USDC,
            fee: 500,
            tick_spacing: 10,
            ..SwapStep::default()
        };
        let cd = encode_execute_euler_v2_liquidation(
            EULER_V2_EVC,
            address!("797DD80692c3b2dAdabCe8e30C07fDE5307D48a9"),
            address!("5555555555555555555555555555555555555555"),
            address!("D8b27CF359b7D15710a5BE299AF6e7Bf904984C2"),
            U256::from(25_000_000_000u128),
            U256::from(9_400_000_000_000_000_000u128),
            TOKEN_USDC,
            TOKEN_WETH,
            U256::from(26_000_000_000u128),
            FlashKind::UniV4,
            &[step],
            &[],
            U256::from(1_000_000_000_000_000u128),
            U256::from(8_500u64),
        );
        assert_eq!(&cd[..4], &executeEulerV2LiquidationCall::SELECTOR);
        let dec = executeEulerV2LiquidationCall::abi_decode(&cd).expect("decodes cleanly");
        assert_eq!(dec.evc, EULER_V2_EVC);
        assert_eq!(dec.flashKind, FlashKind::UniV4 as u8);
        assert_eq!(dec.maxRepayShares, U256::from(25_000_000_000u128));
    }
}
