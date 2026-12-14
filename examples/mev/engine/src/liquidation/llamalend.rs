//! Curve Llamalend & crvUSD Controller hard-liquidation scanner and calldata encoder.
//!
//! Unlike traditional lending protocols that only liquidate during sharp crashes, Curve LLAMMA
//! soft-liquidates collateral back and forth across bands — causing borrower health to decay
//! continuously even in quiet/sideways markets until `controller.health(user, true) < 0`, at which
//! point permissionless hard-liquidation (`controller.liquidate(user, min_x)`) becomes profitable.

use super::abi::{FlashKind, executeLlamalendLiquidationCall, to_liq_abi_step};
use super::oracle::{TOKEN_CRV, TOKEN_CRVUSD, TOKEN_SFRXETH, TOKEN_TBTC, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
use crate::types::SwapStep;
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Curve crvUSD ControllerFactory on Ethereum mainnet.
pub const CRVUSD_CONTROLLER_FACTORY: Address = address!("C9332fdCB1C491Dcc683bAe86Fe3cb70360738BC");
/// Canonical Curve Llamalend OneWayLendingFactory on Ethereum mainnet.
pub const LLAMALEND_ONEWAY_FACTORY: Address = address!("eA6876DDE9e3467564acBeE1Ed5bac88783205E0");

// Canonical Ethereum mainnet crvUSD minting controllers.
pub const CRVUSD_CTRL_WSTETH: Address = address!("100dAa78fC509Db39Ef7D04DE0c1ABD299f4C6CE");
pub const CRVUSD_CTRL_WBTC: Address = address!("4e59541306910aD6dC1daC0AC9dFB29bD9F15c67");
pub const CRVUSD_CTRL_WETH: Address = address!("A920De414eA4Ab66b97dA1bFE9e6EcA7d4219635");
pub const CRVUSD_CTRL_SFRXETH: Address = address!("8472A9A7632b173c8Cf3a86D3afec50c35548e76");
pub const CRVUSD_CTRL_TBTC: Address = address!("1C91Da0223c763d2e0173243eAdaA0A2ea47E704");

// High-activity Ethereum mainnet Llamalend OneWay controllers.
pub const LLAMALEND_CTRL_CRV_LONG: Address = address!("EdA215b7666936DEd834f76f3fBC6F323295110A");
pub const LLAMALEND_CTRL_WETH_LONG: Address = address!("1E0165DbD2019441aB7927C018701f3138114D71");
pub const LLAMALEND_CTRL_WBTC_LONG: Address = address!("CAEC110C784c9DF37240a8Ce096D352A75922DeA");

/// Controller.health(address,bool) -> int256 selector (0x8b44c91f).
pub const SEL_HEALTH_FULL: [u8; 4] = [0x8b, 0x44, 0xc9, 0x1f];
/// Controller.tokens_to_liquidate(address,uint256) -> uint256 selector (0x22784819).
pub const SEL_TOKENS_TO_LIQUIDATE: [u8; 4] = [0x22, 0x78, 0x48, 0x19];
/// Controller.user_state(address) -> uint256[4] selector (0xa780c42a).
pub const SEL_USER_STATE: [u8; 4] = [0xa7, 0x80, 0xc4, 0x2a];
/// Controller.liquidation_discount() -> uint256 selector (0x1d1f0793).
pub const SEL_LIQUIDATION_DISCOUNT: [u8; 4] = [0x1d, 0x1f, 0x07, 0x93];
/// Controller.amm_price() -> uint256 selector (0x158ef93e).
pub const SEL_AMM_PRICE: [u8; 4] = [0x15, 0x8e, 0xf9, 0x3e];

/// Borrow(address indexed user, uint256 collateral_increase, uint256 loan_increase) topic0.
pub const TOPIC_BORROW: B256 = b256!("e1979fe4c35e0cef342fef5668e2c8e7a7e9f5d5d1ca8fee0ac6c427fa4153af");
/// Repay(address indexed user, uint256 collateral_decrease, uint256 loan_decrease) topic0.
pub const TOPIC_REPAY: B256 = b256!("77c6871227e5d2dec8dadd5354f78453203e22e669cd0ec4c19d9a8c5edb31d0");
/// Liquidate(address indexed liquidator, address indexed user, uint256 collateral_received, uint256 stablecoin_received, uint256 debt) topic0.
pub const TOPIC_LIQUIDATE: B256 = b256!("642dd4d37ddd32036b9797cec464c0045dd2118c549066ae6b0f88e32240c2d0");

pub const WAD: u128 = 1_000_000_000_000_000_000;

/// Metadata and live oracle state for one Curve Llamalend / crvUSD Controller.
#[derive(Clone, Copy, Debug, Default)]
pub struct LlamalendController {
    pub controller: Address,
    pub amm: Address,
    pub col_token: Address,
    pub debt_token: Address,
    pub col_decimals: u8,
    pub debt_decimals: u8,
    /// Controller liquidation discount in WAD (e.g. 0.06e18 = 6% for WETH/WBTC, 0.10e18 = 10% for CRV).
    pub liquidation_discount_wad: u128,
    /// Current oracle price in WAD (1e18 debt token units per 1 full collateral token unit).
    pub oracle_price_e18: u128,
    pub active: bool,
}

/// One watched borrower inside a Curve Llamalend / crvUSD Controller.
#[derive(Clone, Copy, Debug, Default)]
pub struct LlamalendPosition {
    pub controller_idx: u16,
    pub user: Address,
    /// Remaining collateral token `y` held in LLAMMA bands (native collateral units).
    pub collateral_y: u128,
    /// Already soft-liquidated stablecoin/borrowed token `x` held in LLAMMA bands (native debt units).
    pub stablecoin_x: u128,
    /// Total outstanding debt (native debt units).
    pub debt: u128,
    /// Signed health in WAD from `controller.health(user, true)`. Negative (`< 0`) = hard-liquidatable!
    pub health_wad: i128,
    pub has_cached_health: bool,
    /// Exact `tokens_to_liquidate(user, 1e18)` when fetched live (0 = infer `debt - stablecoin_x`).
    pub tokens_to_liquidate: u128,
    pub active: bool,
}

/// Evaluated Curve Llamalend hard-liquidation plan.
#[derive(Clone, Copy, Debug)]
pub struct LlamalendLiqPlan {
    pub controller: Address,
    pub user: Address,
    /// Minimum stablecoin `x` expected from LLAMMA (slippage guard against band sandwiching).
    pub min_x: U256,
    pub debt_token: Address,
    pub col_token: Address,
    /// Net debt tokens liquidator must supply (flashloan amount).
    pub debt_amt: U256,
    /// Expected collateral `y` seized by liquidator.
    pub expected_col_out: U256,
    pub health_wad: i128,
    pub expected_bonus_bps: u16,
}

#[inline]
fn pow10_u256(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Computes signed Curve Llamalend health in WAD:
/// `health = ((col_y * oracle_price * (1 - liq_discount) + stable_x) - debt) / debt * WAD`.
/// Negative (`< 0`) indicates the position is eligible for permissionless hard liquidation.
pub fn compute_health_wad(
    collateral_y: u128,
    stablecoin_x: u128,
    debt: u128,
    col_decimals: u8,
    debt_decimals: u8,
    oracle_price_e18: u128,
    liquidation_discount_wad: u128,
) -> i128 {
    if debt == 0 {
        return i128::MAX;
    }
    let c_scale = pow10_u256(col_decimals);
    let d_scale = pow10_u256(debt_decimals);
    let keep_wad = WAD.saturating_sub(liquidation_discount_wad.min(WAD));

    // col_val_in_debt = col_y * oracle_price_e18 * d_scale * keep_wad / (c_scale * WAD * WAD)
    let col_val_debt = U256::from(collateral_y)
        .saturating_mul(U256::from(oracle_price_e18))
        .saturating_mul(d_scale)
        .saturating_mul(U256::from(keep_wad))
        / (c_scale.saturating_mul(U256::from(WAD)).saturating_mul(U256::from(WAD)));
    let total_val = col_val_debt.saturating_add(U256::from(stablecoin_x));
    let debt_u = U256::from(debt);

    if total_val >= debt_u {
        let diff = total_val - debt_u;
        let h = (diff.saturating_mul(U256::from(WAD)) / debt_u).saturating_to::<u128>();
        h.min(i128::MAX as u128) as i128
    } else {
        let diff = debt_u - total_val;
        let h = (diff.saturating_mul(U256::from(WAD)) / debt_u).saturating_to::<u128>();
        -(h.min(i128::MAX as u128) as i128)
    }
}

/// Evaluates whether a Curve Llamalend / crvUSD borrower is hard-liquidatable (`health < 0`).
pub fn evaluate_position(
    ctrl: &LlamalendController,
    pos: &LlamalendPosition,
    oracle_price_override_e18: Option<u128>,
) -> Option<LlamalendLiqPlan> {
    if !ctrl.active || !pos.active || ctrl.controller == Address::ZERO || pos.user == Address::ZERO {
        return None;
    }
    if pos.debt == 0 || pos.collateral_y == 0 {
        return None;
    }
    let price_e18 = oracle_price_override_e18.unwrap_or(ctrl.oracle_price_e18);
    if price_e18 == 0 {
        return None;
    }

    let health_wad = if oracle_price_override_e18.is_none() && pos.has_cached_health {
        pos.health_wad
    } else {
        compute_health_wad(
            pos.collateral_y,
            pos.stablecoin_x,
            pos.debt,
            ctrl.col_decimals,
            ctrl.debt_decimals,
            price_e18,
            ctrl.liquidation_discount_wad,
        )
    };

    if health_wad >= 0 {
        return None;
    }

    // Net debt supplied by liquidator = debt - stablecoin_x (or exact on-chain tokens_to_liquidate).
    let debt_amt_u128 = if oracle_price_override_e18.is_none() && pos.tokens_to_liquidate > 0 {
        pos.tokens_to_liquidate
    } else {
        pos.debt.saturating_sub(pos.stablecoin_x)
    };
    if debt_amt_u128 == 0 {
        return None;
    }

    // Check raw collateral value at spot price vs net debt_amt to estimate gross bonus bps.
    let c_scale = pow10_u256(ctrl.col_decimals);
    let d_scale = pow10_u256(ctrl.debt_decimals);
    let spot_col_in_debt = U256::from(pos.collateral_y)
        .saturating_mul(U256::from(price_e18))
        .saturating_mul(d_scale)
        / (c_scale.saturating_mul(U256::from(WAD)));
    let debt_amt = U256::from(debt_amt_u128);
    if spot_col_in_debt <= debt_amt {
        // Underwater past bad-debt boundary: no positive liquidation surplus.
        return None;
    }
    let bonus_bps = ((spot_col_in_debt - debt_amt).saturating_mul(U256::from(10_000u64)) / debt_amt)
        .saturating_to::<u16>();

    // Slippage guard on stablecoin_x pulled from LLAMMA during liquidation (99.5%).
    let min_x = U256::from(pos.stablecoin_x).saturating_mul(U256::from(995u64)) / U256::from(1_000u64);

    Some(LlamalendLiqPlan {
        controller: ctrl.controller,
        user: pos.user,
        min_x,
        debt_token: ctrl.debt_token,
        col_token: ctrl.col_token,
        debt_amt,
        expected_col_out: U256::from(pos.collateral_y),
        health_wad,
        expected_bonus_bps: bonus_bps,
    })
}

/// Encodes `FlashLiquidator.executeLlamalendLiquidation(...)` calldata matching the shared ABI contract.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_llamalend_liquidation(
    controller: Address,
    user: Address,
    min_x: U256,
    debt_token: Address,
    col_token: Address,
    debt_amt: U256,
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(controller != Address::ZERO, "controller must be non-zero");
    assert!(!debt_amt.is_zero(), "debt_amt must be > 0");
    assert!(!swap_steps.is_empty(), "Llamalend liquidation requires swap steps");
    let call = executeLlamalendLiquidationCall {
        controller,
        user,
        minX: min_x,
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

const fn seed_ctrl(
    controller: Address,
    col_token: Address,
    debt_token: Address,
    col_decimals: u8,
    debt_decimals: u8,
    liquidation_discount_wad: u128,
) -> LlamalendController {
    LlamalendController {
        controller,
        amm: Address::ZERO,
        col_token,
        debt_token,
        col_decimals,
        debt_decimals,
        liquidation_discount_wad,
        oracle_price_e18: 0,
        active: true,
    }
}

/// Canonical Ethereum mainnet crvUSD & Llamalend controllers.
pub fn mainnet_seed_controllers() -> Vec<LlamalendController> {
    const DISC_6: u128 = 60_000_000_000_000_000;  // 6%
    const DISC_7: u128 = 70_000_000_000_000_000;  // 7%
    const DISC_10: u128 = 100_000_000_000_000_000; // 10%
    vec![
        seed_ctrl(CRVUSD_CTRL_WSTETH, TOKEN_WSTETH, TOKEN_CRVUSD, 18, 18, DISC_6),
        seed_ctrl(CRVUSD_CTRL_WBTC, TOKEN_WBTC, TOKEN_CRVUSD, 8, 18, DISC_6),
        seed_ctrl(CRVUSD_CTRL_WETH, TOKEN_WETH, TOKEN_CRVUSD, 18, 18, DISC_6),
        seed_ctrl(CRVUSD_CTRL_SFRXETH, TOKEN_SFRXETH, TOKEN_CRVUSD, 18, 18, DISC_7),
        seed_ctrl(CRVUSD_CTRL_TBTC, TOKEN_TBTC, TOKEN_CRVUSD, 18, 18, DISC_7),
        seed_ctrl(LLAMALEND_CTRL_CRV_LONG, TOKEN_CRV, TOKEN_CRVUSD, 18, 18, DISC_10),
        seed_ctrl(LLAMALEND_CTRL_WETH_LONG, TOKEN_WETH, TOKEN_CRVUSD, 18, 18, DISC_6),
        seed_ctrl(LLAMALEND_CTRL_WBTC_LONG, TOKEN_WBTC, TOKEN_CRVUSD, 8, 18, DISC_6),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn llamalend_negative_health_triggers_profitable_liquidation_with_soft_liq_x() {
        let mut ctrl = mainnet_seed_controllers()[2]; // crvUSD WETH controller, 6% discount
        ctrl.oracle_price_e18 = 3_000 * WAD; // $3,000 / WETH

        // Borrower has 5 WETH remaining in LLAMMA + 6,000 crvUSD soft-liquidated, debt = 20,500 crvUSD.
        // Discounted value = 5 * 3000 * 0.94 + 6000 = 14,100 + 6,000 = 20,100 < 20,500 -> health = -1.95% (< 0)!
        // Yet spot value of 5 WETH = 15,000 crvUSD vs net debt 20,500 - 6,000 = 14,500 crvUSD -> +500 crvUSD (~3.45%) bonus!
        let pos = LlamalendPosition {
            controller_idx: 2,
            user: address!("3333333333333333333333333333333333333333"),
            collateral_y: 5 * WAD,
            stablecoin_x: 6_000 * WAD,
            debt: 20_500 * WAD,
            health_wad: 0,
            has_cached_health: false,
            tokens_to_liquidate: 0,
            active: true,
        };
        let plan = evaluate_position(&ctrl, &pos, None).expect("negative health must liquidate");
        assert!(plan.health_wad < 0);
        assert_eq!(plan.debt_amt, U256::from(14_500 * WAD));
        assert_eq!(plan.expected_col_out, U256::from(5 * WAD));
        assert_eq!(plan.expected_bonus_bps, 344); // 500 / 14500 = 3.448%
        assert_eq!(plan.min_x, U256::from(5_970 * WAD));

        // Healthy borrower (higher price $3,200 -> discounted = 15040 + 6000 = 21040 > 20500) returns None
        assert!(evaluate_position(&ctrl, &pos, Some(3_200 * WAD)).is_none());
    }

    #[test]
    fn encode_execute_llamalend_liquidation_roundtrips() {
        let step = SwapStep {
            kind: VenueKind::CurveCrypto,
            pool: address!("4eBdF703948ddCEA3B11f675B4D1Fba9d2414A14"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_CRVUSD,
            curve_i: 1,
            curve_j: 0,
            ..SwapStep::default()
        };
        let user = address!("4444444444444444444444444444444444444444");
        let cd = encode_execute_llamalend_liquidation(
            CRVUSD_CTRL_WETH,
            user,
            U256::from(5_970 * WAD),
            TOKEN_CRVUSD,
            TOKEN_WETH,
            U256::from(14_500 * WAD),
            FlashKind::BalancerV2,
            &[step],
            &[],
            U256::from(10_000_000_000_000_000u128),
            U256::from(9_000u64),
        );
        assert_eq!(&cd[..4], &executeLlamalendLiquidationCall::SELECTOR);
        let decoded = executeLlamalendLiquidationCall::abi_decode(&cd).expect("decodes cleanly");
        assert_eq!(decoded.controller, CRVUSD_CTRL_WETH);
        assert_eq!(decoded.user, user);
        assert_eq!(decoded.debtAmt, U256::from(14_500 * WAD));
        assert_eq!(decoded.flashKind, FlashKind::BalancerV2 as u8);
    }
}
