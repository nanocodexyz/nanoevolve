//! Fluid Vaults (Instadapp) tick/branch liquidation scanner, profit math, and calldata encoder.
//!
//! Fluid Vaults aggregate borrower positions into discrete debt/collateral ratio ticks spaced by
//! 0.15% (`1.0015^tick`). When the top tick's ratio crosses `oracle_price * liquidation_threshold`,
//! anyone can call `vault.liquidate(debtAmt, debtPerColMin, to, absorb)` to repay debt and seize
//! collateral at `oracle_price * (1 - liquidation_penalty)`. Positions above `liquidation_max_limit`
//! can be absorbed atomically (`absorb = true`) into the active vault branch.

use super::abi::{FlashKind, executeFluidLiquidationCall, to_liq_abi_step};
use super::oracle::{TOKEN_CBBTC, TOKEN_USDC, TOKEN_USDT, TOKEN_WBTC, TOKEN_WEETH, TOKEN_WETH, TOKEN_WSTETH};
use crate::types::SwapStep;
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Fluid Liquidity singleton on Ethereum mainnet.
pub const FLUID_LIQUIDITY: Address = address!("52Aa899454998Be5b000Ad077a46Bbe360F4e497");
/// Canonical Fluid VaultFactory on Ethereum mainnet.
pub const FLUID_VAULT_FACTORY: Address = address!("324c5Dc1fC42c7a4D43d92df1eBA58a54d13Bf2d");
/// Canonical Fluid VaultResolver on Ethereum mainnet.
pub const FLUID_VAULT_RESOLVER: Address = address!("A5C3E16523eeeDDcC34706b0E6bE88b4c6EA95cC");
/// Sentinel address used by Fluid contracts for native ETH.
pub const FLUID_NATIVE_ETH: Address = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

// Canonical Ethereum mainnet Fluid T1 vaults (highest TVL collateral/debt pairs).
pub const FLUID_VAULT_ETH_USDC: Address = address!("eAbBfca72F8a8bf14C4ac59e69ECB2eB69F0811C");
pub const FLUID_VAULT_ETH_USDT: Address = address!("b4F3bf2d96139563777C0231899cE06EE95Cc946");
pub const FLUID_VAULT_WSTETH_ETH: Address = address!("A0F83Fc5885cEBc0420ce7C7b139Adc80c4F4D91");
pub const FLUID_VAULT_WSTETH_USDC: Address = address!("51197586F6A9e2571868b6ffaef308f3bdfEd3aE");
pub const FLUID_VAULT_WSTETH_USDT: Address = address!("1c2bB46f36561bc4F05A94BD50916496aa501078");
pub const FLUID_VAULT_WEETH_WSTETH: Address = address!("40D9b8417E6E1DcD358f04E3328bCEd061018A82");
pub const FLUID_VAULT_WBTC_USDC: Address = address!("6F72895Cf6904489Bcd862c941c3D02a3eE4f03e");
pub const FLUID_VAULT_WBTC_USDT: Address = address!("2281C492e1a189F84A43C54f1D70221E52451843");
pub const FLUID_VAULT_CBBTC_USDC: Address = address!("0C8C77B7FF4c2aF7F6CEBbe67350A490E3DD6cB3");
pub const FLUID_VAULT_CBBTC_USDT: Address = address!("3A0b7c8840D74D39552EF53F586dD8c3d1234C40");

/// LogLiquidate(address indexed liquidator, uint256 colAmt, uint256 debtAmt, address to) topic0.
pub const TOPIC_LOG_LIQUIDATE: B256 = b256!("3a9095b3c4601b03c173d4a57d7d0061731b0e143e1cf30e0182b87f9f26e4bc");
/// LogAbsorb(uint256 colAmt, uint256 debtAmt) topic0.
pub const TOPIC_LOG_ABSORB: B256 = b256!("9e05f8d04a2b7c7f57f10d35c4e24a08184569e5d19d7545a289566e2260740e");
/// IFluidOracle.getExchangeRateLiquidate() selector (0x859997b1).
pub const SEL_GET_EXCHANGE_RATE_LIQUIDATE: [u8; 4] = [0x85, 0x99, 0x97, 0xb1];
/// VaultResolver.getVaultEntireData(address) selector (0x2f13b34f).
pub const SEL_GET_VAULT_ENTIRE_DATA: [u8; 4] = [0x2f, 0x13, 0xb3, 0x4f];

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Fluid oracle & ratio precision: 1e27 (RAY).
pub const RAY: u128 = 1_000_000_000_000_000_000_000_000_000;
/// Fluid tick step base: 1.0015 scaled by 1e27.
pub const TICK_BASE_E27: u128 = 1_001_500_000_000_000_000_000_000_000;
/// Fractional liquidation tranches in bps so large Fluid branches fit DEX depth.
pub const FLUID_FRACTION_BPS: [u16; 5] = [10_000, 5_000, 2_500, 1_000, 500];

/// Tick/branch state for one Fluid Vault.
#[derive(Clone, Copy, Debug, Default)]
pub struct FluidTickBranch {
    /// Highest debt/collateral tick currently populated in the vault.
    pub top_tick: i32,
    /// Total debt in the active top branch (native debt token units).
    pub branch_debt: u128,
    /// Total collateral backing the active top branch (native collateral token units).
    pub branch_col: u128,
    /// Pre-computed liquidatable debt from VaultResolver (0 = infer from tick/branch math).
    pub liquidatable_debt: u128,
    /// Pre-computed liquidatable collateral from VaultResolver (0 = infer from penalty math).
    pub liquidatable_col: u128,
    /// Bad debt waiting in absorbed branch (requires `absorb = true`).
    pub absorbed_debt: u128,
    /// Collateral in absorbed branch.
    pub absorbed_col: u128,
}

/// One monitored Fluid Vault T1 liquidation slot.
#[derive(Clone, Copy, Debug, Default)]
pub struct FluidVaultSlot {
    pub vault: Address,
    pub debt_token: Address,
    pub col_token: Address,
    pub debt_decimals: u8,
    pub col_decimals: u8,
    pub oracle: Address,
    /// Oracle liquidation exchange price in 1e27 (native debt units per 1 native col unit * 1e27).
    pub oracle_price_e27: U256,
    /// Liquidation threshold in bps (e.g. 8500 = 85%).
    pub liquidation_threshold_bps: u16,
    /// Max liquidation limit in bps above which positions are absorbed (e.g. 9500 = 95%).
    pub liquidation_max_limit_bps: u16,
    /// Liquidation penalty / liquidator discount in bps (e.g. 200 = 2%).
    pub liquidation_penalty_bps: u16,
    pub branch: FluidTickBranch,
    pub active: bool,
}

/// Evaluated Fluid Vault liquidation plan ready for DEX routing & calldata encoding.
#[derive(Clone, Copy, Debug)]
pub struct FluidLiqPlan {
    pub vault: Address,
    pub debt_token: Address,
    pub col_token: Address,
    pub debt_amt: U256,
    pub expected_col_out: U256,
    /// Slippage bound: minimum debt/col ratio (1e27) accepted by `executeFluidLiquidation`.
    pub debt_per_col_min: U256,
    pub absorb: bool,
    pub effective_discount_bps: u16,
    pub health_factor_wad: u128,
}

/// Computes Fluid tick ratio `1.0015^tick` scaled by `1e27` via integer binary exponentiation.
/// Zero floating point, zero heap allocations. Clamps extreme ticks to `[-16383, 16383]`.
pub fn tick_to_ratio_e27(tick: i32) -> U256 {
    let ray = U256::from(RAY);
    let clamped = tick.clamp(-16_383, 16_383);
    let abs_tick = clamped.unsigned_abs();

    let mut acc = ray;
    let mut base = U256::from(TICK_BASE_E27);
    let mut exp = abs_tick;
    while exp > 0 {
        if (exp & 1) == 1 {
            acc = acc.saturating_mul(base) / ray;
        }
        exp >>= 1;
        if exp > 0 {
            base = base.saturating_mul(base) / ray;
        }
    }

    if clamped >= 0 {
        acc
    } else if acc.is_zero() {
        U256::ZERO
    } else {
        ray.saturating_mul(ray) / acc
    }
}

/// Computes the top-branch health factor in WAD (`< WAD` means liquidatable).
#[inline]
pub fn branch_health_factor_wad(slot: &FluidVaultSlot, oracle_price_e27: U256) -> u128 {
    if !slot.active || oracle_price_e27.is_zero() || slot.liquidation_threshold_bps == 0 {
        return u128::MAX;
    }
    let ray = U256::from(RAY);
    let ratio_e27 = if slot.branch.branch_debt > 0 && slot.branch.branch_col > 0 {
        U256::from(slot.branch.branch_debt).saturating_mul(ray) / U256::from(slot.branch.branch_col)
    } else if slot.branch.liquidatable_debt > 0 && slot.branch.liquidatable_col > 0 {
        U256::from(slot.branch.liquidatable_debt).saturating_mul(ray) / U256::from(slot.branch.liquidatable_col)
    } else {
        return u128::MAX;
    };
    if ratio_e27.is_zero() {
        return u128::MAX;
    }
    let threshold_ratio_e27 = oracle_price_e27.saturating_mul(U256::from(slot.liquidation_threshold_bps)) / U256::from(10_000u64);
    (threshold_ratio_e27.saturating_mul(U256::from(WAD)) / ratio_e27).saturating_to::<u128>()
}

/// Evaluates whether a Fluid Vault has liquidatable tick/branch debt at 100% size.
pub fn evaluate_vault(slot: &FluidVaultSlot, oracle_price_override_e27: Option<U256>) -> Option<FluidLiqPlan> {
    evaluate_vault_scaled(slot, oracle_price_override_e27, 10_000)
}

/// Evaluates a fractional tranche (`frac_bps` in `1..=10_000`) of a Fluid Vault's liquidatable branch.
pub fn evaluate_vault_scaled(
    slot: &FluidVaultSlot,
    oracle_price_override_e27: Option<U256>,
    frac_bps: u16,
) -> Option<FluidLiqPlan> {
    if !slot.active || slot.vault == Address::ZERO || frac_bps == 0 || frac_bps > 10_000 {
        return None;
    }
    let price_e27 = oracle_price_override_e27.unwrap_or(slot.oracle_price_e27);
    if price_e27.is_zero() || slot.liquidation_penalty_bps == 0 || slot.liquidation_penalty_bps >= 10_000 {
        return None;
    }

    let ray = U256::from(RAY);
    let hf_wad = branch_health_factor_wad(slot, price_e27);

    // Determine liquidatable debt & collateral from either explicit VaultResolver snapshot
    // (when no price override is active) or live branch ratio check under oracle override.
    let (avail_debt, avail_col, ratio_e27) = if oracle_price_override_e27.is_none() && slot.branch.liquidatable_debt > 0 {
        let d = U256::from(slot.branch.liquidatable_debt);
        let c = if slot.branch.liquidatable_col > 0 {
            U256::from(slot.branch.liquidatable_col)
        } else {
            U256::from(slot.branch.branch_col)
        };
        let r = if !c.is_zero() { d.saturating_mul(ray) / c } else { tick_to_ratio_e27(slot.branch.top_tick) };
        (d, c, r)
    } else if slot.branch.branch_debt > 0 && slot.branch.branch_col > 0 {
        if hf_wad >= WAD {
            return None;
        }
        let d = U256::from(slot.branch.branch_debt);
        let c = U256::from(slot.branch.branch_col);
        let r = d.saturating_mul(ray) / c;
        (d, c, r)
    } else {
        return None;
    };

    if avail_debt.is_zero() || avail_col.is_zero() {
        return None;
    }

    // Check whether bad-debt absorption is needed (ratio > liquidation_max_limit or existing absorbed debt).
    let max_limit_ratio_e27 = if slot.liquidation_max_limit_bps > 0 {
        price_e27.saturating_mul(U256::from(slot.liquidation_max_limit_bps)) / U256::from(10_000u64)
    } else {
        U256::MAX
    };
    let absorb = slot.branch.absorbed_debt > 0 || ratio_e27 > max_limit_ratio_e27;

    // Fluid liquidation pricing: liquidator pays `oracle_price * (1 - penalty)` per unit collateral.
    let discounted_debt_per_col_e27 =
        price_e27.saturating_mul(U256::from(10_000u16 - slot.liquidation_penalty_bps)) / U256::from(10_000u64);
    if discounted_debt_per_col_e27.is_zero() {
        return None;
    }

    let scaled_debt = avail_debt.saturating_mul(U256::from(frac_bps)) / U256::from(10_000u64);
    if scaled_debt.is_zero() {
        return None;
    }

    // col_out = debt_amt * 1e27 / discounted_debt_per_col_e27
    let raw_col_out = scaled_debt.saturating_mul(ray) / discounted_debt_per_col_e27;
    let (debt_amt, expected_col_out) = if raw_col_out <= avail_col {
        (scaled_debt, raw_col_out)
    } else {
        let capped_debt = avail_col.saturating_mul(discounted_debt_per_col_e27) / ray;
        (capped_debt, avail_col)
    };
    if debt_amt.is_zero() || expected_col_out.is_zero() {
        return None;
    }

    // Slippage bound: 99.5% of expected discounted debt/col ratio.
    let debt_per_col_min = discounted_debt_per_col_e27.saturating_mul(U256::from(995u64)) / U256::from(1_000u64);

    Some(FluidLiqPlan {
        vault: slot.vault,
        debt_token: slot.debt_token,
        col_token: slot.col_token,
        debt_amt,
        expected_col_out,
        debt_per_col_min,
        absorb,
        effective_discount_bps: slot.liquidation_penalty_bps,
        health_factor_wad: hf_wad,
    })
}

/// Encodes `FlashLiquidator.executeFluidLiquidation(...)` calldata matching the shared ABI contract.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_fluid_liquidation(
    vault: Address,
    debt_amt: U256,
    debt_per_col_min: U256,
    debt_token: Address,
    col_token: Address,
    absorb: bool,
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(vault != Address::ZERO, "Fluid vault must be non-zero");
    assert!(!debt_amt.is_zero(), "debt_amt must be > 0");
    assert!(!swap_steps.is_empty(), "Fluid liquidation requires swap steps");
    let call = executeFluidLiquidationCall {
        vault,
        debtAmt: debt_amt,
        debtPerColMin: debt_per_col_min,
        debtToken: debt_token,
        colToken: col_token,
        absorb,
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        profitSteps: profit_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

const fn seed_vault(
    vault: Address,
    col_token: Address,
    debt_token: Address,
    col_decimals: u8,
    debt_decimals: u8,
    liq_threshold_bps: u16,
    liq_max_limit_bps: u16,
    liq_penalty_bps: u16,
) -> FluidVaultSlot {
    FluidVaultSlot {
        vault,
        debt_token,
        col_token,
        debt_decimals,
        col_decimals,
        oracle: Address::ZERO,
        oracle_price_e27: U256::ZERO,
        liquidation_threshold_bps: liq_threshold_bps,
        liquidation_max_limit_bps: liq_max_limit_bps,
        liquidation_penalty_bps: liq_penalty_bps,
        branch: FluidTickBranch {
            top_tick: 0,
            branch_debt: 0,
            branch_col: 0,
            liquidatable_debt: 0,
            liquidatable_col: 0,
            absorbed_debt: 0,
            absorbed_col: 0,
        },
        active: true,
    }
}

/// Canonical Ethereum mainnet Fluid Vault T1 watchlist (top-TVL ETH, LST, and BTC vaults).
pub fn mainnet_seed_vaults() -> Vec<FluidVaultSlot> {
    vec![
        seed_vault(FLUID_VAULT_ETH_USDC, TOKEN_WETH, TOKEN_USDC, 18, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_ETH_USDT, TOKEN_WETH, TOKEN_USDT, 18, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_WSTETH_ETH, TOKEN_WSTETH, TOKEN_WETH, 18, 18, 9500, 9700, 100),
        seed_vault(FLUID_VAULT_WSTETH_USDC, TOKEN_WSTETH, TOKEN_USDC, 18, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_WSTETH_USDT, TOKEN_WSTETH, TOKEN_USDT, 18, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_WEETH_WSTETH, TOKEN_WEETH, TOKEN_WSTETH, 18, 18, 9400, 9600, 100),
        seed_vault(FLUID_VAULT_WBTC_USDC, TOKEN_WBTC, TOKEN_USDC, 8, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_WBTC_USDT, TOKEN_WBTC, TOKEN_USDT, 8, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_CBBTC_USDC, TOKEN_CBBTC, TOKEN_USDC, 8, 6, 8500, 9200, 200),
        seed_vault(FLUID_VAULT_CBBTC_USDT, TOKEN_CBBTC, TOKEN_USDT, 8, 6, 8500, 9200, 200),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn tick_to_ratio_matches_fluid_1_0015_progression() {
        let r0 = tick_to_ratio_e27(0);
        assert_eq!(r0, U256::from(RAY));

        // 1 tick = 1.0015e27
        let r1 = tick_to_ratio_e27(1);
        assert_eq!(r1, U256::from(TICK_BASE_E27));

        // Negative tick is inverse of positive tick within 1e-18
        let r_pos = tick_to_ratio_e27(100);
        let r_neg = tick_to_ratio_e27(-100);
        let prod = r_pos.saturating_mul(r_neg) / U256::from(RAY);
        let diff = if prod > U256::from(RAY) { prod - U256::from(RAY) } else { U256::from(RAY) - prod };
        assert!(diff < U256::from(10_000u64), "r_pos*r_neg deviated by {diff}");
    }

    #[test]
    fn fluid_vault_evaluates_discount_and_absorb_flag() {
        let mut slot = mainnet_seed_vaults()[0]; // ETH/USDC, 85% threshold, 92% max limit, 2% penalty
        // 1 WETH (1e18) = 3,000 USDC (3_000e6) -> native ratio = 3_000e6 / 1e18 = 3e-9 -> * 1e27 = 3e18
        slot.oracle_price_e27 = U256::from(3_000_000_000_000_000_000u128);
        // Branch holds 10 WETH collateral, 26,000 USDC debt -> LTV = 86.67% > 85% (liquidatable, < 92% -> absorb=false)
        slot.branch.branch_col = 10 * WAD;
        slot.branch.branch_debt = 26_000_000_000;

        let plan = evaluate_vault(&slot, None).expect("must be liquidatable at 86.67% LTV");
        assert!(!plan.absorb);
        assert_eq!(plan.effective_discount_bps, 200);
        assert!(plan.health_factor_wad < WAD);
        // At 2% penalty, discounted price = 2940 USDC/ETH -> 26,000 USDC seizes ~8.8435 WETH
        let expected_approx = U256::from(8_843_537_414_965_986_394u128);
        let diff = if plan.expected_col_out > expected_approx {
            plan.expected_col_out - expected_approx
        } else {
            expected_approx - plan.expected_col_out
        };
        assert!(diff < U256::from(1_000_000_000u64), "col_out={}", plan.expected_col_out);

        // Drop oracle price to $2,700 -> LTV = 26000/27000 = 96.3% > 92% max limit -> absorb=true!
        let plan_abs = evaluate_vault(&slot, Some(U256::from(2_700_000_000_000_000_000u128))).expect("must trigger absorb");
        assert!(plan_abs.absorb);

        // Fractional 50% tranche halves debt_amt
        let plan_half = evaluate_vault_scaled(&slot, None, 5_000).expect("half tranche");
        assert_eq!(plan_half.debt_amt, plan.debt_amt / U256::from(2u64));
    }

    #[test]
    fn encode_execute_fluid_liquidation_roundtrips_calldata() {
        let step = SwapStep {
            kind: VenueKind::UniV3,
            pool: address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_USDC,
            fee: 500,
            tick_spacing: 10,
            ..SwapStep::default()
        };
        let cd = encode_execute_fluid_liquidation(
            FLUID_VAULT_ETH_USDC,
            U256::from(26_000_000_000u128),
            U256::from(2_925_000_000_000_000_000u128),
            TOKEN_USDC,
            TOKEN_WETH,
            true,
            FlashKind::FlashAuto,
            &[step],
            &[],
            U256::from(100_000_000_000_000u128),
            U256::from(8_500u64),
        );
        assert_eq!(&cd[..4], &executeFluidLiquidationCall::SELECTOR);
        let decoded = executeFluidLiquidationCall::abi_decode(&cd).expect("decodes cleanly");
        assert_eq!(decoded.vault, FLUID_VAULT_ETH_USDC);
        assert_eq!(decoded.debtAmt, U256::from(26_000_000_000u128));
        assert!(decoded.absorb);
        assert_eq!(decoded.flashKind, FlashKind::FlashAuto as u8);
        assert_eq!(decoded.swapSteps.len(), 1);
    }
}
