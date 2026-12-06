//! Exact Uniswap V2 / SushiSwap constant-product math and the closed-form optimal two-pool size.

use crate::types::UniV2State;
use alloy_primitives::{U256, aliases::U512};

const FEE_DENOM: u64 = 1_000_000;
/// V2 reserves are uint112 on chain.
const MAX_RESERVE: u128 = (1u128 << 112) - 1;

#[inline]
fn reserves(state: &UniV2State, zero_for_one: bool) -> (u128, u128) {
    if zero_for_one { (state.reserve0, state.reserve1) } else { (state.reserve1, state.reserve0) }
}

/// amountOut = amountIn * (1e6 - fee) * reserveOut / (reserveIn * 1e6 + amountIn * (1e6 - fee)), floored.
pub fn get_amount_out(amount_in: U256, reserve_in: u128, reserve_out: u128, fee_ppm: u32) -> U256 {
    assert!((fee_ppm as u64) < FEE_DENOM, "fee too large");
    if amount_in.is_zero() || reserve_in == 0 || reserve_out == 0 {
        return U256::ZERO;
    }
    let gamma = U512::from(FEE_DENOM - fee_ppm as u64);
    let with_fee = U512::from(amount_in) * gamma;
    let num = with_fee * U512::from(reserve_out);
    let den = U512::from(reserve_in) * U512::from(FEE_DENOM) + with_fee;
    let out = num / den;
    // out < reserve_out <= u128::MAX by construction.
    let l = out.as_limbs();
    debug_assert!(l[2] == 0 && l[3] == 0);
    U256::from_limbs([l[0], l[1], 0, 0])
}

pub fn quote(state: &UniV2State, zero_for_one: bool, amount_in: U256) -> U256 {
    let (rin, rout) = reserves(state, zero_for_one);
    get_amount_out(amount_in, rin, rout, state.fee_ppm)
}

/// Applies a swap to the reserves (fees stay in the pool, like the real pair).
pub fn apply(state: &mut UniV2State, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    assert!(amount_in <= U256::from(u128::MAX) && amount_out <= U256::from(u128::MAX), "swap amount exceeds u128");
    let (ain, aout) = (amount_in.to::<u128>(), amount_out.to::<u128>());
    let (rin, rout) = if zero_for_one { (&mut state.reserve0, &mut state.reserve1) } else { (&mut state.reserve1, &mut state.reserve0) };
    assert!(aout < *rout, "swap drains the reserve");
    *rin = rin.checked_add(ain).expect("reserve overflow");
    *rout -= aout;
}

/// Marginal rate (out per in, raw units, after fee).
pub fn spot_rate(state: &UniV2State, zero_for_one: bool) -> f64 {
    let (rin, rout) = reserves(state, zero_for_one);
    if rin == 0 || rout == 0 {
        return 0.0;
    }
    (1.0 - state.fee_ppm as f64 / 1e6) * (rout as f64) / (rin as f64)
}

/// Floor integer square root of a U512 (Newton from a power-of-two upper bound, <= 10 + bits/64
/// iterations; bounded by an assertion).
pub fn isqrt(n: U512) -> U512 {
    if n.is_zero() {
        return U512::ZERO;
    }
    let bits = n.bit_len();
    let mut x = U512::from(1u8) << bits.div_ceil(2);
    let mut iters = 0;
    loop {
        iters += 1;
        assert!(iters <= crate::limits::MAX_NEWTON_ITERS, "isqrt did not converge");
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Closed-form optimal input for a two-pool cycle X -> Y on pool A, Y -> X on pool B.
///
/// With out(x) = K x / (M + N x): K = ga gb aOut bOut, M = aIn bIn 1e12, N = ga (bIn 1e6 + gb aOut)
/// (ga, gb the fee multipliers in ppm), the profit out(x) - x peaks at x* = (sqrt(K M) - M) / N.
/// The integer candidate is refined against the exact floored quotes (x*-1, x*, x*+1).
/// Returns (amount_in, profit); (0, 0) when the cycle is not profitable.
pub fn optimal_two_hop(a: &UniV2State, a_zero_for_one: bool, b: &UniV2State, b_zero_for_one: bool) -> (U256, U256) {
    let (a_in, a_out) = reserves(a, a_zero_for_one);
    let (b_in, b_out) = reserves(b, b_zero_for_one);
    if a_in == 0 || a_out == 0 || b_in == 0 || b_out == 0 {
        return (U256::ZERO, U256::ZERO);
    }
    if a_in > MAX_RESERVE || a_out > MAX_RESERVE || b_in > MAX_RESERVE || b_out > MAX_RESERVE {
        return (U256::ZERO, U256::ZERO);
    }
    let ga = U512::from(FEE_DENOM - a.fee_ppm as u64);
    let gb = U512::from(FEE_DENOM - b.fee_ppm as u64);
    let e6 = U512::from(FEE_DENOM);
    let k = ga * gb * U512::from(a_out) * U512::from(b_out);
    let m = U512::from(a_in) * U512::from(b_in) * e6 * e6;
    if k <= m {
        return (U256::ZERO, U256::ZERO);
    }
    let Some(km) = k.checked_mul(m) else { return (U256::ZERO, U256::ZERO) };
    let n = ga * (U512::from(b_in) * e6 + gb * U512::from(a_out));
    let root = isqrt(km);
    if root <= m {
        return (U256::ZERO, U256::ZERO);
    }
    let x_star = (root - m) / n;
    let x_star_u256 = {
        let l = x_star.as_limbs();
        if l[2] != 0 || l[3] != 0 || l[4..].iter().any(|v| *v != 0) {
            return (U256::ZERO, U256::ZERO);
        }
        U256::from_limbs([l[0], l[1], 0, 0])
    };
    let mut best = (U256::ZERO, U256::ZERO);
    for delta in [-1i8, 0, 1] {
        let x = match delta {
            -1 => x_star_u256.saturating_sub(U256::from(1u8)),
            0 => x_star_u256,
            _ => x_star_u256 + U256::from(1u8),
        };
        if x.is_zero() {
            continue;
        }
        let y = get_amount_out(x, a_in, a_out, a.fee_ppm);
        let z = get_amount_out(y, b_in, b_out, b.fee_ppm);
        if z > x && z - x > best.1 {
            best = (x, z - x);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(r0: u128, r1: u128) -> UniV2State {
        UniV2State { reserve0: r0, reserve1: r1, fee_ppm: 3000 }
    }

    #[test]
    fn known_vector() {
        // 1 WETH into a 1000 WETH / 2,000,000 USDC(6dp... raw) pool with 0.3% fee.
        let out = get_amount_out(U256::from(10u128.pow(18)), 1000 * 10u128.pow(18), 2_000_000 * 10u128.pow(6), 3000);
        // 997e15*2e12 / (1e21 + 997e15) = 1.9940...e9 -> floor
        assert_eq!(out, U256::from(1_992_013_962u64));
    }

    #[test]
    fn apply_keeps_invariant_growing() {
        let mut s = st(5_000_000_000_000_000_000_000, 9_000_000_000_000_000_000_000);
        let k0 = U256::from(s.reserve0) * U256::from(s.reserve1);
        let ain = U256::from(10u128.pow(20));
        let out = quote(&s, true, ain);
        apply(&mut s, true, ain, out);
        assert!(U256::from(s.reserve0) * U256::from(s.reserve1) >= k0);
    }

    #[test]
    fn optimal_two_hop_is_the_integer_optimum() {
        // Pool A prices Y cheap (1 X = 2100 Y), pool B prices Y dear (1 X = 1900 Y).
        let a = st(1_000 * 10u128.pow(18), 2_100_000 * 10u128.pow(18));
        let b = st(1_900_000 * 10u128.pow(18), 1_000 * 10u128.pow(18));
        let (x, profit) = optimal_two_hop(&a, true, &b, true);
        assert!(!x.is_zero() && !profit.is_zero());
        let eval = |x: U256| {
            let y = quote(&a, true, x);
            let z = quote(&b, true, y);
            z.saturating_sub(x)
        };
        assert_eq!(eval(x), profit);
        // Brute-force neighbourhood: no nearby size does better.
        for k in 1..60u128 {
            let off = U256::from(k) * U256::from(10u128.pow(14));
            assert!(eval(x + off) <= profit);
            assert!(eval(x - off) <= profit);
        }
        for d in 1..4u64 {
            assert!(eval(x + U256::from(d)) <= profit && eval(x - U256::from(d)) <= profit);
        }
        // The opposite direction is not profitable.
        assert_eq!(optimal_two_hop(&a, false, &b, false), (U256::ZERO, U256::ZERO));
    }

    #[test]
    fn isqrt_exact() {
        for v in [0u128, 1, 2, 3, 4, 15, 16, 17, u64::MAX as u128, u128::MAX] {
            let r = isqrt(U512::from(v));
            assert!(r * r <= U512::from(v));
            assert!((r + U512::from(1u8)) * (r + U512::from(1u8)) > U512::from(v));
        }
    }
}
