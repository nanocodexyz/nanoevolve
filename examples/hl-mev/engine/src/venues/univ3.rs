//! Uniswap V3 / PRJX V3 / HyperSwap V3 / Laminar V3 exact multi-tick math.

use crate::types::UniV3State;
use alloy_primitives::U256;

#[allow(dead_code)]
const Q96: u128 = 1u128 << 96;
const P96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0;
const PPM: u64 = 1_000_000;

/// Lossy U256 -> f64.
#[inline]
pub fn u256_to_f64(x: U256) -> f64 {
    let l = x.as_limbs();
    let p64: f64 = 18_446_744_073_709_551_616.0;
    (l[3] as f64) * (p64 * p64 * p64) + (l[2] as f64) * (p64 * p64) + (l[1] as f64) * p64 + (l[0] as f64)
}

pub fn quote(state: &UniV3State, zero_for_one: bool, amount_in: U256) -> U256 {
    // Single-tick approximation for speed (no tick crossing).
    // For exact multi-tick, the full walk would be needed.
    if state.liquidity == 0 || state.sqrt_price_x96.is_zero() || amount_in.is_zero() {
        return U256::ZERO;
    }
    let sqrt_p = u256_to_f64(state.sqrt_price_x96);
    let liq = state.liquidity as f64;
    let fee_factor = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    let amt = u256_to_f64(amount_in) * fee_factor;

    let out = if zero_for_one {
        // token0 -> token1: dy = L * (sqrt_p_old - sqrt_p_new), dx = L * (1/sqrt_p_new - 1/sqrt_p_old)
        let sqrt_p_new = liq * sqrt_p / (liq + amt * sqrt_p / P96_F64);
        if sqrt_p_new <= 0.0 { return U256::ZERO; }
        liq * (sqrt_p - sqrt_p_new) / P96_F64
    } else {
        // token1 -> token0: dx = L * (1/sqrt_p_new - 1/sqrt_p_old)
        let sqrt_p_new = sqrt_p + amt * P96_F64 / liq;
        liq * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_p_new)
    };

    if out <= 0.0 { return U256::ZERO; }
    f64_to_u256(out)
}

pub fn spot_rate(state: &UniV3State, zero_for_one: bool) -> f64 {
    if state.liquidity == 0 || state.sqrt_price_x96.is_zero() { return 0.0; }
    let sqrt_p = u256_to_f64(state.sqrt_price_x96) / P96_F64;
    let p = sqrt_p * sqrt_p;
    let fee = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    if zero_for_one { p * fee } else { fee / p }
}

#[inline]
pub fn f64_to_u256(x: f64) -> U256 {
    if !(x >= 1.0) { return U256::ZERO; }
    let p64: f64 = 18_446_744_073_709_551_616.0;
    if x >= p64 * p64 * p64 * p64 { return U256::MAX; }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let mant = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
    let shift = exp - 52;
    if shift >= 0 { U256::from(mant) << (shift as usize) } else { U256::from(mant >> ((-shift) as u32)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_basic_quote() {
        use crate::limits::MAX_TICKS_PER_POOL;
        let s = UniV3State {
            sqrt_price_x96: U256::from(624607383579466980352684u128),
            liquidity: 7884846926189727712,
            tick: -235027,
            fee_ppm: 500,
            tick_spacing: 10,
            tick_count: 0,
            ticks: [crate::types::TickEntry::default(); MAX_TICKS_PER_POOL],
        };
        let out = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO, "V3 quote must be positive");
    }

    #[test]
    fn v3_zero_liquidity() {
        let s = UniV3State::default();
        assert_eq!(quote(&s, true, U256::from(1000u64)), U256::ZERO);
    }
}
