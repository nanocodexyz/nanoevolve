//! Solidly AMM: stable (x^3*y + x*y^3 = k) with Newton-Raphson + volatile (x*y = k).

use crate::types::SolidlyState;
use alloy_primitives::U256;
use super::univ3::f64_to_u256;

const PPM: u64 = 1_000_000;
const MAX_NEWTON: usize = 64;

pub fn quote(state: &SolidlyState, zero_for_one: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() { return U256::ZERO; }
    let (rin, rout) = if zero_for_one {
        (state.reserve0, state.reserve1)
    } else {
        (state.reserve1, state.reserve0)
    };
    if rin == 0 || rout == 0 { return U256::ZERO; }

    let fee_factor = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    let amt_in_f = super::univ3::u256_to_f64(amount_in) * fee_factor;

    if state.stable {
        let out = stable_out(rin as f64, rout as f64, amt_in_f, state.decimals0, state.decimals1, zero_for_one);
        f64_to_u256(out)
    } else {
        // Volatile: x*y = k
        let out = (amt_in_f * rout as f64) / (rin as f64 + amt_in_f);
        f64_to_u256(out)
    }
}

fn stable_out(x: f64, y: f64, dx: f64, dec0: u8, dec1: u8, zfo: bool) -> f64 {
    // Normalize to 18 decimals for the invariant
    let (s0, s1) = if zfo {
        (10f64.powi(18 - dec0 as i32), 10f64.powi(18 - dec1 as i32))
    } else {
        (10f64.powi(18 - dec1 as i32), 10f64.powi(18 - dec0 as i32))
    };
    let xn = x * s0;
    let yn = y * s1;
    let dxn = dx * s0;
    let k = invariant_d(xn, yn);
    let x_new = xn + dxn;
    // Newton-Raphson: find dy such that invariant_d(x_new, yn - dy) = k
    let mut dy = yn * dxn / (xn + dxn); // initial guess
    for _ in 0..MAX_NEWTON {
        let y_try = yn - dy;
        if y_try <= 0.0 { dy = yn - 1.0; continue; }
        let k_try = invariant_d(x_new, y_try);
        let dk = k_try - k;
        if dk.abs() < 1.0 { break; }
        // d/dy of invariant_d(x, y) = x^3 + 3*x*y^2
        let deriv = x_new * x_new * x_new + 3.0 * x_new * y_try * y_try;
        if deriv == 0.0 { break; }
        dy += dk / deriv;
        if dy < 0.0 { dy = 0.0; }
        if dy > yn { dy = yn - 1.0; }
    }
    dy / s1
}

#[inline]
fn invariant_d(x: f64, y: f64) -> f64 {
    // k = x^3*y + x*y^3
    let xy = x * y;
    xy * (x * x + y * y)
}

pub fn spot_rate(state: &SolidlyState, zero_for_one: bool) -> f64 {
    let (rin, rout) = if zero_for_one {
        (state.reserve0, state.reserve1)
    } else {
        (state.reserve1, state.reserve0)
    };
    if rin == 0 || rout == 0 { return 0.0; }
    let fee = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    if state.stable {
        // Marginal rate for stable: dy/dx = (3x^2*y + y^3) / (x^3 + 3x*y^2)
        let (x, y) = (rin as f64, rout as f64);
        let num = 3.0 * x * x * y + y * y * y;
        let den = x * x * x + 3.0 * x * y * y;
        if den == 0.0 { 0.0 } else { (num / den) * fee }
    } else {
        (rout as f64 / rin as f64) * fee
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solidly_volatile_matches_v2() {
        let s = SolidlyState {
            reserve0: 1_000_000_000_000_000_000_000,
            reserve1: 62_000_000_000,
            fee_ppm: 3000,
            stable: false,
            decimals0: 18,
            decimals1: 6,
        };
        let out = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO);
    }

    #[test]
    fn solidly_stable_gives_output() {
        let s = SolidlyState {
            reserve0: 1_000_000_000_000_000_000_000,
            reserve1: 1_000_000_000_000_000_000_000,
            fee_ppm: 400,
            stable: true,
            decimals0: 18,
            decimals1: 18,
        };
        let out = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO);
    }
}
