//! Valantis Sovereign Pool / STEX (Staked HYPE / kHYPE / wstHYPE ALM) venue model on HyperEVM.
//!
//! Models Valantis SovereignPool reserves, ALM exchange rate (LST <-> WHYPE), dynamic swap fee,
//! withdrawal-queue instant liquidity limit, and real ERC-20 balance caps.
//!
//! FlashArbHL / FlashLiquidatorHL packed step kind = 7 (ValantisSTEX).

use crate::venues::oracle::{LEVELS, Ladder, QuotedPool};
use crate::venues::univ3::{f64_to_u256, u256_to_f64};
use alloy_primitives::{Address, U256};
use alloy_sol_types::sol;

sol! {
    /// Valantis SovereignPool read interface for Multicall3 discovery & hydration.
    function getReserves() external view returns (uint256 reserve0, uint256 reserve1);
    function sovereignVault() external view returns (address);
    function alm() external view returns (address);
    function swapFeeModule() external view returns (address);
    function defaultSwapFeeBips() external view returns (uint256);
    function isLocked() external view returns (bool);
}

/// Valantis STEX / SovereignPool state for instant quoting.
#[derive(Clone, Copy, Debug)]
pub struct ValantisStexState {
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// Sovereign reserves (also bounded by actual ERC-20 balanceOf(sovereignVault)).
    pub reserve0: U256,
    pub reserve1: U256,
    /// Swap fee in ppm (e.g. 500 = 5 bps; defaultSwapFeeBips * 100).
    pub fee_ppm: u32,
    /// STEX ALM exchange rate: token1 per token0 in WAD (1e18).
    /// When 0, falls back to reserve ratio / constant-product hybrid.
    pub exchange_rate_wad: U256,
    /// Additional ALM unstake/withdrawal fee in ppm when draining WHYPE side.
    pub withdrawal_fee_ppm: u32,
    pub is_locked: bool,
}

impl Default for ValantisStexState {
    fn default() -> Self {
        Self {
            pool: Address::ZERO,
            token0: Address::ZERO,
            token1: Address::ZERO,
            decimals0: 18,
            decimals1: 18,
            reserve0: U256::ZERO,
            reserve1: U256::ZERO,
            fee_ppm: 500,
            exchange_rate_wad: U256::from(1_000_000_000_000_000_000u128),
            withdrawal_fee_ppm: 0,
            is_locked: false,
        }
    }
}

/// Quote exact-in output on a Valantis STEX SovereignPool.
/// Strictly respects `is_locked`, swap + withdrawal fees, and real reserve caps.
pub fn quote(state: &ValantisStexState, zero_for_one: bool, amount_in: U256) -> U256 {
    if state.is_locked || amount_in.is_zero() {
        return U256::ZERO;
    }
    let total_fee_ppm = state.fee_ppm.saturating_add(state.withdrawal_fee_ppm);
    if total_fee_ppm >= 1_000_000 {
        return U256::ZERO;
    }
    let (res_in, res_out) = if zero_for_one {
        (state.reserve0, state.reserve1)
    } else {
        (state.reserve1, state.reserve0)
    };
    if res_out.is_zero() {
        return U256::ZERO;
    }

    let safe_out_cap = res_out.saturating_mul(U256::from(9950u64)) / U256::from(10_000u64);
    let net_in = amount_in.saturating_mul(U256::from(1_000_000u64 - total_fee_ppm as u64))
        / U256::from(1_000_000u64);

    let out = if !state.exchange_rate_wad.is_zero() {
        // STEX ALM oracle-pegged exchange rate with linear inventory utilization spread
        // as reserve utilization approaches 100%.
        let wad = U256::from(1_000_000_000_000_000_000u128);
        let dec_in = if zero_for_one { state.decimals0 } else { state.decimals1 };
        let dec_out = if zero_for_one { state.decimals1 } else { state.decimals0 };
        let rate = u256_to_f64(state.exchange_rate_wad) / u256_to_f64(wad);
        let dec_adj = 10f64.powi(dec_out as i32 - dec_in as i32);
        let base_out = if zero_for_one {
            u256_to_f64(net_in) * rate * dec_adj
        } else {
            u256_to_f64(net_in) / rate * dec_adj
        };
        let res_out_f = u256_to_f64(res_out);
        if !(base_out > 0.0 && base_out.is_finite() && res_out_f > 0.0) {
            return U256::ZERO;
        }
        // Conservative utilization spread: 0 at 0% util, up to 25 bps near reserve exhaustion
        let util = (base_out / res_out_f).min(1.0);
        let util_haircut = 1.0 - 0.0025 * util * util;
        f64_to_u256(base_out * util_haircut)
    } else {
        // Fallback constant-product quote if no explicit ALM exchange rate is set
        if res_in.is_zero() {
            return U256::ZERO;
        }
        net_in.saturating_mul(res_out) / res_in.saturating_add(net_in)
    };

    if out.is_zero() || out > safe_out_cap {
        return U256::ZERO;
    }
    out
}

pub fn spot_rate(state: &ValantisStexState, zero_for_one: bool) -> f64 {
    if state.is_locked {
        return 0.0;
    }
    let total_fee_ppm = state.fee_ppm.saturating_add(state.withdrawal_fee_ppm);
    if total_fee_ppm >= 1_000_000 {
        return 0.0;
    }
    let res_out = if zero_for_one { state.reserve1 } else { state.reserve0 };
    if res_out.is_zero() {
        return 0.0;
    }
    let fee_mult = 1.0 - total_fee_ppm as f64 / 1_000_000.0;
    if !state.exchange_rate_wad.is_zero() {
        let rate = u256_to_f64(state.exchange_rate_wad) / 1e18;
        let dec_adj = 10f64.powi(if zero_for_one {
            state.decimals1 as i32 - state.decimals0 as i32
        } else {
            state.decimals0 as i32 - state.decimals1 as i32
        });
        if zero_for_one { rate * dec_adj * fee_mult } else { (1.0 / rate) * dec_adj * fee_mult }
    } else {
        let res_in = if zero_for_one { state.reserve0 } else { state.reserve1 };
        if res_in.is_zero() { return 0.0; }
        (u256_to_f64(res_out) / u256_to_f64(res_in)) * fee_mult
    }
}

/// Convert Valantis STEX state into a QuotedPool depth ladder for PoolGraph integration.
pub fn to_quoted_pool(state: &ValantisStexState) -> QuotedPool {
    let build = |zfo: bool| -> Ladder {
        let dec_in = if zfo { state.decimals0 } else { state.decimals1 };
        let unit = 10u128.pow(dec_in.saturating_sub(1) as u32).max(1);
        let mults = [1u128, 3, 10, 30, 60, 120, 240, 500, 1000, 2000];
        let mut l = Ladder::default();
        for i in 0..LEVELS {
            let inp = unit.saturating_mul(mults[i]);
            let out = quote(state, zfo, U256::from(inp));
            if out.is_zero() {
                break;
            }
            l.inputs[i] = inp;
            l.outputs[i] = out.try_into().unwrap_or(0);
        }
        l
    };
    QuotedPool { forward: build(true), reverse: build(false) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valantis_stex_lst_exchange_rate_and_reserve_cap() {
        let wad = 1_000_000_000_000_000_000u128;
        let s = ValantisStexState {
            pool: Address::with_last_byte(0x77),
            token0: Address::with_last_byte(0x01), // stHYPE
            token1: Address::with_last_byte(0x02), // WHYPE
            decimals0: 18,
            decimals1: 18,
            reserve0: U256::from(2_000u128 * wad),
            reserve1: U256::from(500u128 * wad),
            fee_ppm: 500,             // 5 bps
            exchange_rate_wad: U256::from(1_040_000_000_000_000_000u128), // 1.04 WHYPE per stHYPE
            withdrawal_fee_ppm: 100,  // 1 bp
            is_locked: false,
        };
        // Swap 10 stHYPE -> ~10.39 WHYPE
        let out = quote(&s, true, U256::from(10u128 * wad));
        let out_h = u256_to_f64(out) / 1e18;
        assert!(out_h > 10.35 && out_h < 10.40, "out_h={out_h}");

        // Exceeding 500 WHYPE reserve returns 0
        assert_eq!(quote(&s, true, U256::from(600u128 * wad)), U256::ZERO);

        // Locked pool returns 0
        let locked = ValantisStexState { is_locked: true, ..s };
        assert_eq!(quote(&locked, true, U256::from(10u128 * wad)), U256::ZERO);
    }
}
