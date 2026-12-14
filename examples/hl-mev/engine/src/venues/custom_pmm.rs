//! Custom PMM / Oracle Ladder venue model on HyperEVM (chain 999).
//!
//! Covers:
//! - 0xb9fa3bdfa88da2dc78c20ca03472e043992c6671 (WHYPE / USDT0 PMM ladder)
//! - 0xed2ef1b02f2d82d238d6af17e6404a4977b0fefa (WHYPE / USDC PMM ladder)
//! - Generic PMM pools using DODO-style (oracle i, slippage k, base/quote reserves) or quoteLadder.
//!
//! FlashArbHL / FlashLiquidatorHL packed step kind = 6 (CustomPMM).

use crate::limits::addrs;
use crate::venues::oracle::{HYPE_USDC, HYPE_USDT, LEVELS, Ladder, QuotedPool};
use crate::venues::univ3::{f64_to_u256, u256_to_f64};
use alloy_primitives::{Address, U256};

/// Verified CustomPMM pools on HyperEVM mainnet (chain 999).
pub const CUSTOM_PMM_POOLS: &[(&str, Address, Address, Address)] = &[
    ("CustomPMM-WHYPE/USDT0", HYPE_USDT, addrs::WHYPE, addrs::USDT0),
    ("CustomPMM-WHYPE/USDC", HYPE_USDC, addrs::WHYPE, addrs::USDC),
];

/// Generic CustomPMM pool state supporting both piecewise-linear quote ladders and
/// parametric PMM (oracle price `i`, slippage factor `k`, real ERC-20 reserves).
#[derive(Clone, Copy, Debug)]
pub struct CustomPmmState {
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// Real ERC-20 balances held by the PMM contract (hard output cap).
    pub balance0: U256,
    pub balance1: U256,
    /// Optional on-chain quoteLadder curves (preferred when populated).
    pub quoted: QuotedPool,
    pub has_ladder: bool,
    /// Parametric PMM fallback: oracle price token1 per token0 (human units).
    pub oracle_px_t1_per_t0: f64,
    /// Slippage coefficient k in [0, 1] (0 = flat oracle quote, 1 = constant product).
    pub k: f64,
    /// Spread / fee in ppm.
    pub fee_ppm: u32,
}

impl Default for CustomPmmState {
    fn default() -> Self {
        Self {
            pool: Address::ZERO,
            token0: Address::ZERO,
            token1: Address::ZERO,
            decimals0: 18,
            decimals1: 6,
            balance0: U256::ZERO,
            balance1: U256::ZERO,
            quoted: QuotedPool::default(),
            has_ladder: false,
            oracle_px_t1_per_t0: 0.0,
            k: 0.1,
            fee_ppm: 500,
        }
    }
}

/// Quote exact-in output on a CustomPMM pool, strictly capped by real ERC-20 token balance.
pub fn quote(state: &CustomPmmState, zero_for_one: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() || state.fee_ppm >= 1_000_000 {
        return U256::ZERO;
    }
    let bal_out = if zero_for_one { state.balance1 } else { state.balance0 };
    if bal_out.is_zero() {
        return U256::ZERO;
    }
    let safe_cap = bal_out.saturating_mul(U256::from(9950u64)) / U256::from(10_000u64);

    let raw_out = if state.has_ladder {
        state.quoted.side(zero_for_one).quote(amount_in)
    } else {
        if !(state.oracle_px_t1_per_t0 > 0.0 && state.oracle_px_t1_per_t0.is_finite()) {
            return U256::ZERO;
        }
        let dec_in = if zero_for_one { state.decimals0 } else { state.decimals1 };
        let dec_out = if zero_for_one { state.decimals1 } else { state.decimals0 };
        let scale_in = 10f64.powi(dec_in as i32);
        let scale_out = 10f64.powi(dec_out as i32);
        let dx = u256_to_f64(amount_in) / scale_in;
        let res_out = u256_to_f64(bal_out) / scale_out;
        if !(dx > 0.0 && res_out > 0.0) {
            return U256::ZERO;
        }
        let fee_mult = 1.0 - state.fee_ppm as f64 / 1_000_000.0;
        let px = if zero_for_one {
            state.oracle_px_t1_per_t0
        } else {
            1.0 / state.oracle_px_t1_per_t0
        };
        let ideal_out = dx * px * fee_mult;
        // Parametric PMM impact: out = ideal_out / (1 + k * ideal_out / res_out)
        let k = state.k.clamp(0.0, 1.0);
        let out_human = ideal_out / (1.0 + k * (ideal_out / res_out));
        if !(out_human > 0.0 && out_human.is_finite()) {
            return U256::ZERO;
        }
        f64_to_u256(out_human * scale_out)
    };

    if raw_out.is_zero() || raw_out > safe_cap {
        return U256::ZERO;
    }
    raw_out
}

pub fn spot_rate(state: &CustomPmmState, zero_for_one: bool) -> f64 {
    let bal_out = if zero_for_one { state.balance1 } else { state.balance0 };
    if bal_out.is_zero() || state.fee_ppm >= 1_000_000 {
        return 0.0;
    }
    if state.has_ladder {
        return state.quoted.side(zero_for_one).rate();
    }
    if !(state.oracle_px_t1_per_t0 > 0.0 && state.oracle_px_t1_per_t0.is_finite()) {
        return 0.0;
    }
    let dec_scale = 10f64.powi(state.decimals1 as i32 - state.decimals0 as i32);
    let fee_mult = 1.0 - state.fee_ppm as f64 / 1_000_000.0;
    if zero_for_one {
        state.oracle_px_t1_per_t0 * dec_scale * fee_mult
    } else {
        (1.0 / (state.oracle_px_t1_per_t0 * dec_scale)) * fee_mult
    }
}

/// Sample a parametric CustomPMM state into a QuotedPool ladder for PoolGraph routing.
pub fn to_quoted_pool(state: &CustomPmmState) -> QuotedPool {
    if state.has_ladder {
        return state.quoted;
    }
    let build_side = |zfo: bool| -> Ladder {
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
    QuotedPool {
        forward: build_side(true),
        reverse: build_side(false),
    }
}

#[inline]
pub fn is_custom_pmm_pool(addr: Address) -> bool {
    addr == HYPE_USDT || addr == HYPE_USDC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_pmm_parametric_quote_and_balance_cap() {
        let s = CustomPmmState {
            pool: HYPE_USDC,
            token0: addrs::WHYPE,
            token1: addrs::USDC,
            decimals0: 18,
            decimals1: 6,
            balance0: U256::from(5_000u128 * 10u128.pow(18)),
            balance1: U256::from(100_000u128 * 1_000_000), // 100k USDC
            has_ladder: false,
            oracle_px_t1_per_t0: 40.0,
            k: 0.2,
            fee_ppm: 500,
            ..Default::default()
        };
        // Sell 10 WHYPE -> ~400 USDC minus 5bps fee & tiny PMM impact
        let out = quote(&s, true, U256::from(10u128 * 10u128.pow(18)));
        let out_usdc = u256_to_f64(out) / 1e6;
        assert!(out_usdc > 398.0 && out_usdc < 400.0, "out_usdc={out_usdc}");

        // Selling 10,000 WHYPE (> 100k USDC balance) must return 0 (hard ERC-20 cap)
        assert_eq!(quote(&s, true, U256::from(10_000u128 * 10u128.pow(18))), U256::ZERO);

        // QuotedPool conversion works seamlessly
        let qp = to_quoted_pool(&s);
        assert!(qp.forward.rate() > 0.0);
        assert!(qp.reverse.rate() > 0.0);
    }
}
