//! Compound V3 (Comet) absorb + discounted collateral purchase liquidation engine.
//!
//! Compound V3 separates liquidation into two phases that `FlashLiquidator.executeCometLiquidation`
//! executes atomically inside a single Morpho/Balancer flashloan:
//! 1. `Comet.absorb(absorber, underwaterAccounts)` pulls collateral into Comet's protocol reserves.
//! 2. `Comet.buyCollateral(asset, minAmount, baseAmount, recipient)` purchases that collateral at
//!    `discount = 1 - storeFrontPriceFactor * (1 - liquidationFactor)`.
//!
//! Even if another searcher already called `absorb`, any remaining Comet collateral reserve can
//! be bought directly with `absorbAccounts = []` whenever the store-front discount beats DEX fees!

use crate::types::{FlashSource, SwapStep};
use crate::venues::encode::{MAX_BID_BPS, Step, executeCometLiquidationCall, to_abi_step};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Ethereum mainnet Compound V3 Comets.
pub const COMET_USDC: Address = address!("c3d688B66703497DAA19211EEdff47f25384cdc3");
pub const COMET_WETH: Address = address!("A17581A9E3356d9A858b789D68B4d866e593aE94");
pub const COMET_USDT: Address = address!("3Afdc9BCA9213A35503b077a6072F3D0d5AB0840");

/// IComet.isLiquidatable(address) selector (0x042e02cf).
pub const SEL_IS_LIQUIDATABLE: [u8; 4] = [0x04, 0x2e, 0x02, 0xcf];
/// IComet.borrowBalanceOf(address) selector (0x374c49b4).
pub const SEL_BORROW_BALANCE_OF: [u8; 4] = [0x37, 0x4c, 0x49, 0xb4];
/// IComet.collateralBalanceOf(address,address) selector (0x5c2549ee).
pub const SEL_COLLATERAL_BALANCE_OF: [u8; 4] = [0x5c, 0x25, 0x49, 0xee];
/// IComet.getCollateralReserves(address) selector (0x9ff567f8).
pub const SEL_GET_COLLATERAL_RESERVES: [u8; 4] = [0x9f, 0xf5, 0x67, 0xf8];

/// Withdraw(address,address,uint256) event topic0.
pub const TOPIC_WITHDRAW: B256 = b256!("9b1bfa7fa9ee420a16e124f794c35ac9f90472acc99140eb2f6447c714cad8eb");
/// AbsorbCollateral(address,address,address,uint256,uint256) event topic0.
pub const TOPIC_ABSORB_COLLATERAL: B256 = b256!("9850ab1af75177e4a9201c65a2cf7976d5d28e40ef63494b44366f86b2f9412e");
/// BuyCollateral(address,address,uint256,uint256) event topic0.
pub const TOPIC_BUY_COLLATERAL: B256 = b256!("f891b2a411b0e66a5f0a6ff1368670fefa287a13f541eb633a386a1a9cc7046b");

pub const WAD: u128 = 1_000_000_000_000_000_000;

/// One monitored Compound V3 Comet collateral market / reserve slot.
#[derive(Clone, Copy, Debug, Default)]
pub struct CometCollateralSlot {
    pub comet: Address,
    pub base_asset: Address,
    pub collateral_asset: Address,
    pub base_decimals: u8,
    pub collateral_decimals: u8,
    /// Protocol collateral reserves currently available for `buyCollateral`.
    pub protocol_reserves: u128,
    /// Oracle prices (8-dec USD).
    pub base_price_e8: u128,
    pub collateral_price_e8: u128,
    /// Effective discount factor in WAD (e.g. `0.95e18` = 5% discount off oracle price).
    pub discount_factor_wad: u128,
    /// Optional underwater borrower to absorb atomically before buying collateral.
    pub absorb_borrower: Address,
    pub absorb_collateral: u128,
    pub active: bool,
}

/// Evaluated Compound V3 liquidation / collateral purchase plan.
#[derive(Clone, Copy, Debug)]
pub struct CometLiqPlan {
    pub comet: Address,
    pub base_asset: Address,
    pub collateral_asset: Address,
    pub absorb_borrower: Option<Address>,
    pub base_amount: U256,
    pub expected_collateral_out: U256,
}

#[inline]
fn pow10_u256(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Evaluates available collateral to buy (existing protocol reserves + optional absorbable collateral)
/// at Comet's store-front discounted price.
pub fn evaluate_slot(slot: &CometCollateralSlot, coll_price_override_e8: Option<u128>, base_price_override_e8: Option<u128>) -> Option<CometLiqPlan> {
    if !slot.active || slot.comet == Address::ZERO {
        return None;
    }
    let avail_coll = slot.protocol_reserves.saturating_add(if slot.absorb_borrower != Address::ZERO { slot.absorb_collateral } else { 0 });
    if avail_coll == 0 {
        return None;
    }
    let c_price = coll_price_override_e8.unwrap_or(slot.collateral_price_e8);
    let b_price = base_price_override_e8.unwrap_or(slot.base_price_e8);
    if c_price == 0 || b_price == 0 || slot.discount_factor_wad == 0 || slot.discount_factor_wad >= WAD {
        return None;
    }

    let c_scale = pow10_u256(slot.collateral_decimals);
    let b_scale = pow10_u256(slot.base_decimals);

    // Base token cost to purchase `avail_coll` at discounted oracle price:
    // base_amount = avail_coll * c_price * discount_factor_wad * b_scale / (c_scale * b_price * WAD)
    let base_amount = U256::from(avail_coll).saturating_mul(U256::from(c_price)).saturating_mul(U256::from(slot.discount_factor_wad)).saturating_mul(b_scale)
        / (c_scale.saturating_mul(U256::from(b_price)).saturating_mul(U256::from(WAD)));
    if base_amount.is_zero() {
        return None;
    }

    Some(CometLiqPlan {
        comet: slot.comet,
        base_asset: slot.base_asset,
        collateral_asset: slot.collateral_asset,
        absorb_borrower: (slot.absorb_borrower != Address::ZERO && slot.absorb_collateral > 0).then_some(slot.absorb_borrower),
        base_amount,
        expected_collateral_out: U256::from(avail_coll),
    })
}

/// Encodes `FlashLiquidator.executeCometLiquidation(...)` calldata.
pub fn encode_execute_comet_liquidation(
    flash_source: FlashSource,
    comet: Address,
    collateral_asset: Address,
    base_asset: Address,
    absorb_accounts: &[Address],
    base_amount: U256,
    min_collateral_amount: U256,
    min_profit: U256,
    bid_bps: u16,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
) -> Bytes {
    assert!(bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(!base_amount.is_zero(), "base_amount must be > 0");
    assert!(!swap_steps.is_empty(), "Comet liquidation requires swap steps");
    let abi_swap: Vec<Step> = swap_steps.iter().map(to_abi_step).collect();
    let abi_profit: Vec<Step> = profit_steps.iter().map(to_abi_step).collect();
    let call = executeCometLiquidationCall {
        flashSource: flash_source as u8,
        comet,
        collateralAsset: collateral_asset,
        baseAsset: base_asset,
        absorbAccounts: absorb_accounts.to_vec(),
        baseAmount: base_amount,
        minCollateralAmount: min_collateral_amount,
        minProfit: min_profit,
        bidBps: U256::from(bid_bps),
        swapSteps: abi_swap,
        profitSteps: abi_profit,
    };
    Bytes::from(call.abi_encode())
}

/// Canonical Ethereum mainnet Compound V3 collateral slots to monitor for discounted reserves.
pub fn mainnet_seed_slots() -> [CometCollateralSlot; 4] {
    use super::oracle::{TOKEN_USDC, TOKEN_USDT, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
    [
        CometCollateralSlot {
            comet: COMET_USDC,
            base_asset: TOKEN_USDC,
            collateral_asset: TOKEN_WETH,
            base_decimals: 6,
            collateral_decimals: 18,
            protocol_reserves: 0,
            base_price_e8: 1_0000_0000,
            collateral_price_e8: 0,
            discount_factor_wad: 950_000_000_000_000_000, // ~5% discount
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: true,
        },
        CometCollateralSlot {
            comet: COMET_USDC,
            base_asset: TOKEN_USDC,
            collateral_asset: TOKEN_WBTC,
            base_decimals: 6,
            collateral_decimals: 8,
            protocol_reserves: 0,
            base_price_e8: 1_0000_0000,
            collateral_price_e8: 0,
            discount_factor_wad: 950_000_000_000_000_000,
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: true,
        },
        CometCollateralSlot {
            comet: COMET_WETH,
            base_asset: TOKEN_WETH,
            collateral_asset: TOKEN_WSTETH,
            base_decimals: 18,
            collateral_decimals: 18,
            protocol_reserves: 0,
            base_price_e8: 0,
            collateral_price_e8: 0,
            discount_factor_wad: 970_000_000_000_000_000, // ~3% discount
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: true,
        },
        CometCollateralSlot {
            comet: COMET_USDT,
            base_asset: TOKEN_USDT,
            collateral_asset: TOKEN_WETH,
            base_decimals: 6,
            collateral_decimals: 18,
            protocol_reserves: 0,
            base_price_e8: 1_0000_0000,
            collateral_price_e8: 0,
            discount_factor_wad: 950_000_000_000_000_000,
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: true,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{TOKEN_USDC, TOKEN_WETH};
    use super::*;

    #[test]
    fn comet_discounted_collateral_purchase_valuates_correctly() {
        let slot = CometCollateralSlot {
            comet: COMET_USDC,
            base_asset: TOKEN_USDC,
            collateral_asset: TOKEN_WETH,
            base_decimals: 6,
            collateral_decimals: 18,
            protocol_reserves: 5 * WAD, // 5 WETH sitting in Comet reserves
            base_price_e8: 1_0000_0000,
            collateral_price_e8: 3000_0000_0000,          // $3,000
            discount_factor_wad: 950_000_000_000_000_000, // 5% discount -> $2,850/ETH
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: true,
        };
        let plan = evaluate_slot(&slot, None, None).expect("must price Comet reserve buy");
        assert_eq!(plan.expected_collateral_out, U256::from(5 * WAD));
        // 5 * $2,850 = 14,250 USDC (6 dec)
        assert_eq!(plan.base_amount, U256::from(14_250_000_000u128));
    }
}
