//! Compound V3 (Comet) absorb + discounted collateral purchase liquidation engine.
//!
//! Upgrades fractional cascade `buyCollateral` sizing to 7 tranches
//! (`[100%, 50%, 25%, 15%, 5%, 2%, 1%]`) with wallet-gas-budget awareness so high-baseFee
//! cascade blocks automatically fit inside a small ETH searcher wallet.

use crate::types::{FlashSource, SwapStep};
use crate::venues::encode::{MAX_BID_BPS, Step, executeCometLiquidationCall, to_abi_step};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

/// Canonical Ethereum mainnet Compound V3 Comets (all 6 markets).
pub const COMET_USDC: Address = address!("c3d688B66703497DAA19211EEdff47f25384cdc3");
pub const COMET_WETH: Address = address!("A17581A9E3356d9A858b789D68B4d866e593aE94");
pub const COMET_USDT: Address = address!("3Afdc9BCA9213A35503b077a6072F3D0d5AB0840");
pub const COMET_USDS: Address = address!("5D409e56D886231aDAf00c8775665AD0f9897b56");
pub const COMET_WBTC: Address = address!("e85Dc543813B8c2cFeaAc371517b925a166a9293");
pub const COMET_WSTETH: Address = address!("3D0bb1ccaB520A66e607822fC55BC921738fAFE3");

pub const ALL_COMETS: [Address; 6] = [COMET_USDC, COMET_USDT, COMET_USDS, COMET_WETH, COMET_WBTC, COMET_WSTETH];

/// Additional Comet collateral / base token addresses.
pub const TOKEN_USDS: Address = address!("dC035D45d973E3EC169d2276DDab16f1e407384F");
pub const TOKEN_TBTC: Address = address!("18084fbA666a33d37592fA2633fD49a74DD93a88");
pub const TOKEN_UNI: Address = address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984");
pub const TOKEN_COMP: Address = address!("c00e94Cb662C3520282E6f5717214004A7f26888");
pub const TOKEN_CBETH: Address = address!("Be9895146f7AF43049ca1c1AE358B0541Ea49704");

/// IComet.isLiquidatable(address) selector (0x042e02cf).
pub const SEL_IS_LIQUIDATABLE: [u8; 4] = [0x04, 0x2e, 0x02, 0xcf];
/// IComet.borrowBalanceOf(address) selector (0x374c49b4).
pub const SEL_BORROW_BALANCE_OF: [u8; 4] = [0x37, 0x4c, 0x49, 0xb4];
/// IComet.collateralBalanceOf(address,address) selector (0x5c2549ee).
pub const SEL_COLLATERAL_BALANCE_OF: [u8; 4] = [0x5c, 0x25, 0x49, 0xee];
/// IComet.getCollateralReserves(address) selector (0x9ff567f8).
pub const SEL_GET_COLLATERAL_RESERVES: [u8; 4] = [0x9f, 0xf5, 0x67, 0xf8];
/// IComet.getReserves() -> int256 selector (0x0902f1ac).
pub const SEL_GET_RESERVES: [u8; 4] = [0x09, 0x02, 0xf1, 0xac];
/// IComet.targetReserves() -> uint256 selector (0x32176c49).
pub const SEL_TARGET_RESERVES: [u8; 4] = [0x32, 0x17, 0x6c, 0x49];
/// IComet.isBuyPaused() -> bool selector (0xd8e5f611).
pub const SEL_IS_BUY_PAUSED: [u8; 4] = [0xd8, 0xe5, 0xf6, 0x11];
/// IComet.quoteCollateral(address,uint256) -> uint256 selector (0x7ac88ed1).
pub const SEL_QUOTE_COLLATERAL: [u8; 4] = [0x7a, 0xc8, 0x8e, 0xd1];

/// Withdraw(address,address,uint256) event topic0.
pub const TOPIC_WITHDRAW: B256 = b256!("9b1bfa7fa9ee420a16e124f794c35ac9f90472acc99140eb2f6447c714cad8eb");
/// AbsorbCollateral(address,address,address,uint256,uint256) event topic0.
pub const TOPIC_ABSORB_COLLATERAL: B256 = b256!("9850ab1af75177e4a9201c65a2cf7976d5d28e40ef63494b44366f86b2f9412e");
/// BuyCollateral(address,address,uint256,uint256) event topic0.
pub const TOPIC_BUY_COLLATERAL: B256 = b256!("f891b2a411b0e66a5f0a6ff1368670fefa287a13f541eb633a386a1a9cc7046b");

pub const WAD: u128 = 1_000_000_000_000_000_000;

/// Fractional cascade purchase tranches in bps: [100%, 50%, 25%, 15%, 5%, 2%, 1%].
pub const COMET_FRACTION_BPS: [u16; 7] = [10_000, 5_000, 2_500, 1_500, 500, 200, 100];

/// Wallet-gas-budget constraint for high-baseFee cascade blocks.
#[derive(Clone, Copy, Debug)]
pub struct CometGasBudget {
    /// Available searcher EOA ETH balance in wei (0 = unconstrained).
    pub wallet_eth_wei: u128,
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
    /// EIP-1559 maxFeePerGas buffer in bps (default 12_000 = 1.20x base_fee).
    pub max_fee_buffer_bps: u16,
    /// Gas limit headroom buffer in bps (default 12_500 = 1.25x estimated gas).
    pub gas_limit_buffer_bps: u16,
}

impl CometGasBudget {
    #[inline]
    pub const fn new(wallet_eth_wei: u128, base_fee_wei: u128, priority_fee_wei: u128) -> Self {
        Self {
            wallet_eth_wei,
            base_fee_wei,
            priority_fee_wei,
            max_fee_buffer_bps: 12_000,
            gas_limit_buffer_bps: 12_500,
        }
    }

    /// Computes EIP-1559 `maxFeePerGas` in wei matching `main.rs` builder submission rules.
    #[inline]
    pub fn max_fee_per_gas_wei(&self) -> u128 {
        self.base_fee_wei
            .saturating_mul(self.max_fee_buffer_bps as u128)
            / 10_000
            + self.priority_fee_wei
    }

    /// Returns the maximum gas limit affordable by `wallet_eth_wei` (u64::MAX when unconstrained).
    #[inline]
    pub fn max_affordable_gas_limit(&self) -> u64 {
        if self.wallet_eth_wei == 0 {
            return u64::MAX;
        }
        let max_fee = self.max_fee_per_gas_wei();
        if max_fee == 0 {
            return u64::MAX;
        }
        (self.wallet_eth_wei / max_fee).min(u64::MAX as u128) as u64
    }

    /// Returns true if `est_gas * gas_limit_buffer_bps / 10_000` fits inside `wallet_eth_wei`.
    #[inline]
    pub fn fits(&self, est_gas: u64) -> bool {
        if self.wallet_eth_wei == 0 {
            return true;
        }
        let gas_limit = (est_gas as u128).saturating_mul(self.gas_limit_buffer_bps as u128) / 10_000;
        let upfront_wei = gas_limit.saturating_mul(self.max_fee_per_gas_wei());
        upfront_wei <= self.wallet_eth_wei
    }
}

/// Estimates Comet liquidation gas dynamically based on absorb, hop count, and fractional tranche size.
/// Smaller fractional tranches cross fewer CL ticks during cascade blocks, sharply lowering upfront gas!
#[inline]
pub fn estimate_comet_gas(has_absorb: bool, swap_hops: usize, profit_hops: usize, frac_bps: u16) -> u64 {
    let base: u64 = 210_000;
    let absorb_gas: u64 = if has_absorb { 140_000 } else { 0 };
    let hop_gas: u64 = ((swap_hops + profit_hops) as u64).saturating_mul(85_000);
    let tick_surcharge: u64 = match frac_bps {
        8_000..=10_000 => 140_000,
        4_000..=7_999 => 75_000,
        2_000..=3_999 => 40_000,
        1_000..=1_999 => 20_000,
        _ => 0,
    };
    base.saturating_add(absorb_gas).saturating_add(hop_gas).saturating_add(tick_surcharge)
}

/// Selects the subset of `COMET_FRACTION_BPS` tranches whose gas footprint fits within `budget`.
/// Zero heap allocation.
pub fn select_affordable_fractions(
    has_absorb: bool,
    swap_hops: usize,
    profit_hops: usize,
    budget: &CometGasBudget,
) -> ([u16; 7], usize) {
    let mut out = [0u16; 7];
    let mut n = 0usize;
    for &frac in &COMET_FRACTION_BPS {
        let est = estimate_comet_gas(has_absorb, swap_hops, profit_hops, frac);
        if budget.fits(est) {
            out[n] = frac;
            n += 1;
        }
    }
    (out, n)
}

/// One monitored Compound V3 Comet collateral market / reserve slot.
#[derive(Clone, Copy, Debug)]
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
    /// Fallback discount factor in WAD when exact on-chain `quoteCollateral` is unavailable.
    pub discount_factor_wad: u128,
    /// Live on-chain buy-eligibility: `!isBuyPaused() && getReserves() < targetReserves()`.
    pub buy_open: bool,
    /// Exact on-chain `quoteCollateral(collateral, exact_quote_base_unit)` when refreshed live.
    pub exact_quote_base_unit: u128,
    pub exact_quote_col_out: u128,
    /// Optional underwater borrower to absorb atomically before buying collateral.
    pub absorb_borrower: Address,
    pub absorb_collateral: u128,
    pub active: bool,
}

impl Default for CometCollateralSlot {
    fn default() -> Self {
        Self {
            comet: Address::ZERO,
            base_asset: Address::ZERO,
            collateral_asset: Address::ZERO,
            base_decimals: 0,
            collateral_decimals: 0,
            protocol_reserves: 0,
            base_price_e8: 0,
            collateral_price_e8: 0,
            discount_factor_wad: 0,
            buy_open: true,
            exact_quote_base_unit: 0,
            exact_quote_col_out: 0,
            absorb_borrower: Address::ZERO,
            absorb_collateral: 0,
            active: false,
        }
    }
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

/// Evaluates available collateral to buy at full size (`frac_bps = 10_000`).
pub fn evaluate_slot(slot: &CometCollateralSlot, coll_price_override_e8: Option<u128>, base_price_override_e8: Option<u128>) -> Option<CometLiqPlan> {
    evaluate_slot_scaled(slot, coll_price_override_e8, base_price_override_e8, 10_000)
}

/// Evaluates a fractional tranche (`frac_bps` in `1..=10_000`) of Comet collateral reserves.
pub fn evaluate_slot_scaled(
    slot: &CometCollateralSlot,
    coll_price_override_e8: Option<u128>,
    base_price_override_e8: Option<u128>,
    frac_bps: u16,
) -> Option<CometLiqPlan> {
    if !slot.active || slot.comet == Address::ZERO || frac_bps == 0 || frac_bps > 10_000 {
        return None;
    }
    let has_absorb = slot.absorb_borrower != Address::ZERO && slot.absorb_collateral > 0;
    if !slot.buy_open && !has_absorb {
        return None;
    }
    let total_avail = slot.protocol_reserves.saturating_add(if has_absorb { slot.absorb_collateral } else { 0 });
    if total_avail == 0 {
        return None;
    }
    let target_coll = U256::from(total_avail).saturating_mul(U256::from(frac_bps)) / U256::from(10_000u64);
    if target_coll.is_zero() {
        return None;
    }

    let base_amount = if coll_price_override_e8.is_none()
        && base_price_override_e8.is_none()
        && slot.exact_quote_base_unit > 0
        && slot.exact_quote_col_out > 0
    {
        target_coll.saturating_mul(U256::from(slot.exact_quote_base_unit)) / U256::from(slot.exact_quote_col_out)
    } else {
        let c_price = coll_price_override_e8.unwrap_or(slot.collateral_price_e8);
        let b_price = base_price_override_e8.unwrap_or(slot.base_price_e8);
        if c_price == 0 || b_price == 0 || slot.discount_factor_wad == 0 || slot.discount_factor_wad >= WAD {
            return None;
        }
        let c_scale = pow10_u256(slot.collateral_decimals);
        let b_scale = pow10_u256(slot.base_decimals);
        target_coll.saturating_mul(U256::from(c_price)).saturating_mul(U256::from(slot.discount_factor_wad)).saturating_mul(b_scale)
            / (c_scale.saturating_mul(U256::from(b_price)).saturating_mul(U256::from(WAD)))
    };

    let min_base = if slot.base_asset == super::oracle::TOKEN_WETH || slot.base_asset == super::oracle::TOKEN_WSTETH {
        U256::from(5_000_000_000_000_000u128)
    } else if slot.base_decimals == 8 {
        U256::from(10_000u128)
    } else {
        U256::from(10u128) * pow10_u256(slot.base_decimals)
    };
    if base_amount < min_base {
        return None;
    }

    Some(CometLiqPlan {
        comet: slot.comet,
        base_asset: slot.base_asset,
        collateral_asset: slot.collateral_asset,
        absorb_borrower: has_absorb.then_some(slot.absorb_borrower),
        base_amount,
        expected_collateral_out: target_coll,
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

const fn seed_slot(comet: Address, base_asset: Address, collateral_asset: Address, base_decimals: u8, collateral_decimals: u8, base_price_e8: u128, discount_factor_wad: u128) -> CometCollateralSlot {
    CometCollateralSlot {
        comet, base_asset, collateral_asset, base_decimals, collateral_decimals,
        protocol_reserves: 0, base_price_e8, collateral_price_e8: 0, discount_factor_wad,
        buy_open: false, exact_quote_base_unit: 0, exact_quote_col_out: 0,
        absorb_borrower: Address::ZERO, absorb_collateral: 0, active: true,
    }
}

/// Canonical Ethereum mainnet Compound V3 collateral slots across all major Comets (18 highest-volume slots).
pub fn mainnet_seed_slots() -> [CometCollateralSlot; 18] {
    use super::oracle::{TOKEN_CBBTC, TOKEN_LINK, TOKEN_RETH, TOKEN_USDC, TOKEN_USDT, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
    const D95: u128 = 950_000_000_000_000_000;
    const D97: u128 = 970_000_000_000_000_000;
    const USD1: u128 = 1_0000_0000;
    [
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_WETH,   6, 18, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_WBTC,   6,  8, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_WSTETH, 6, 18, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_CBBTC,  6,  8, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_TBTC,   6, 18, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_LINK,   6, 18, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_UNI,    6, 18, USD1, D95),
        seed_slot(COMET_USDC, TOKEN_USDC, TOKEN_COMP,   6, 18, USD1, D95),
        seed_slot(COMET_USDT, TOKEN_USDT, TOKEN_WETH,   6, 18, USD1, D95),
        seed_slot(COMET_USDT, TOKEN_USDT, TOKEN_WBTC,   6,  8, USD1, D95),
        seed_slot(COMET_USDT, TOKEN_USDT, TOKEN_WSTETH, 6, 18, USD1, D95),
        seed_slot(COMET_USDT, TOKEN_USDT, TOKEN_CBBTC,  6,  8, USD1, D95),
        seed_slot(COMET_USDT, TOKEN_USDT, TOKEN_COMP,   6, 18, USD1, D95),
        seed_slot(COMET_USDS, TOKEN_USDS, TOKEN_WETH,  18, 18, USD1, D95),
        seed_slot(COMET_USDS, TOKEN_USDS, TOKEN_WSTETH,18, 18, USD1, D95),
        seed_slot(COMET_USDS, TOKEN_USDS, TOKEN_CBBTC, 18,  8, USD1, D95),
        seed_slot(COMET_WETH, TOKEN_WETH, TOKEN_WSTETH,18, 18,    0, D97),
        seed_slot(COMET_WETH, TOKEN_WETH, TOKEN_RETH,  18, 18,    0, D97),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{TOKEN_USDC, TOKEN_WETH};
    use super::*;

    #[test]
    fn comet_discounted_collateral_purchase_valuates_correctly() {
        let slot = CometCollateralSlot {
            comet: COMET_USDC, base_asset: TOKEN_USDC, collateral_asset: TOKEN_WETH,
            base_decimals: 6, collateral_decimals: 18, protocol_reserves: 5 * WAD,
            base_price_e8: 1_0000_0000, collateral_price_e8: 3000_0000_0000,
            discount_factor_wad: 950_000_000_000_000_000, buy_open: true,
            exact_quote_base_unit: 0, exact_quote_col_out: 0,
            absorb_borrower: Address::ZERO, absorb_collateral: 0, active: true,
        };
        let plan = evaluate_slot(&slot, None, None).expect("must price Comet reserve buy");
        assert_eq!(plan.expected_collateral_out, U256::from(5 * WAD));
        assert_eq!(plan.base_amount, U256::from(14_250_000_000u128));

        // 1% cascade tranche (100 bps -> 0.05 WETH for 142.50 USDC)
        let frac1 = evaluate_slot_scaled(&slot, None, None, 100).expect("1% cascade tranche");
        assert_eq!(frac1.expected_collateral_out, U256::from(50_000_000_000_000_000u128));
        assert_eq!(frac1.base_amount, U256::from(142_500_000u128));
    }

    #[test]
    fn comet_skips_when_buy_not_open_and_uses_exact_quote_when_available() {
        let mut slot = CometCollateralSlot {
            comet: COMET_USDC, base_asset: TOKEN_USDC, collateral_asset: TOKEN_WETH,
            base_decimals: 6, collateral_decimals: 18, protocol_reserves: 2 * WAD,
            base_price_e8: 1_0000_0000, collateral_price_e8: 3000_0000_0000,
            discount_factor_wad: 950_000_000_000_000_000, buy_open: false,
            exact_quote_base_unit: 1_000_000_000, exact_quote_col_out: 400_000_000_000_000_000,
            absorb_borrower: Address::ZERO, absorb_collateral: 0, active: true,
        };
        assert!(evaluate_slot(&slot, None, None).is_none());
        slot.buy_open = true;
        let plan = evaluate_slot(&slot, None, None).expect("open slot uses exact quote");
        assert_eq!(plan.base_amount, U256::from(5_000_000_000u128));
    }

    #[test]
    fn dust_comet_reserve_is_filtered() {
        let slot = CometCollateralSlot {
            comet: COMET_USDC, base_asset: TOKEN_USDC, collateral_asset: TOKEN_WETH,
            base_decimals: 6, collateral_decimals: 18, protocol_reserves: 1_000_000_000_000_000,
            base_price_e8: 1_0000_0000, collateral_price_e8: 3000_0000_0000,
            discount_factor_wad: 950_000_000_000_000_000, buy_open: true,
            exact_quote_base_unit: 0, exact_quote_col_out: 0,
            absorb_borrower: Address::ZERO, absorb_collateral: 0, active: true,
        };
        assert!(evaluate_slot(&slot, None, None).is_none());
    }

    #[test]
    fn wallet_gas_budget_filters_cascade_tranches_under_high_base_fee() {
        assert_eq!(COMET_FRACTION_BPS, [10_000, 5_000, 2_500, 1_500, 500, 200, 100]);
        // Small wallet with 0.08 ETH during a 150 gwei cascade spike:
        // maxFeePerGas = 150 * 1.2 = 180 gwei -> max affordable gas limit = 0.08e18 / 180e9 = 444,444 gas.
        // With gas_limit_buffer = 1.25x, max estimated gas = 355,555 gas.
        // 1-hop reserve buy (no absorb):
        //   100% -> 210k + 85k + 140k = 435k (too big!)
        //   50%  -> 210k + 85k + 75k  = 370k (too big!)
        //   25%  -> 210k + 85k + 40k  = 335k (fits!)
        //   5%/2%/1% -> 295k (fits!)
        let budget = CometGasBudget::new(80_000_000_000_000_000, 150_000_000_000, 0);
        let (fracs, n) = select_affordable_fractions(false, 1, 0, &budget);
        assert_eq!(&fracs[..n], &[2_500, 1_500, 500, 200, 100]);
        assert!(!budget.fits(estimate_comet_gas(false, 1, 0, 10_000)));
        assert!(budget.fits(estimate_comet_gas(false, 1, 0, 100)));
    }
}
