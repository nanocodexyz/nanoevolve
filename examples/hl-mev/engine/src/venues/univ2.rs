//! Exact Uniswap V2 / HyperSwap V2 constant-product math.

use crate::types::UniV2State;
use alloy_primitives::{U256, aliases::U512};

const FEE_DENOM: u64 = 1_000_000;

pub fn quote(state: &UniV2State, zero_for_one: bool, amount_in: U256) -> U256 {
    let (rin, rout) = if zero_for_one {
        (state.reserve0, state.reserve1)
    } else {
        (state.reserve1, state.reserve0)
    };
    get_amount_out(amount_in, rin, rout, state.fee_ppm)
}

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
    let l = out.as_limbs();
    debug_assert!(l[2] == 0 && l[3] == 0);
    U256::from_limbs([l[0], l[1], 0, 0])
}

pub fn spot_rate(state: &UniV2State, zero_for_one: bool) -> f64 {
    let (rin, rout) = if zero_for_one {
        (state.reserve0, state.reserve1)
    } else {
        (state.reserve1, state.reserve0)
    };
    if rin == 0 || rout == 0 { return 0.0; }
    let fee_factor = (FEE_DENOM - state.fee_ppm as u64) as f64 / FEE_DENOM as f64;
    (rout as f64 / rin as f64) * fee_factor
}

pub fn apply(state: &mut UniV2State, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    assert!(amount_in <= U256::from(u128::MAX) && amount_out <= U256::from(u128::MAX));
    let (ain, aout) = (amount_in.to::<u128>(), amount_out.to::<u128>());
    let (rin, rout) = if zero_for_one {
        (&mut state.reserve0, &mut state.reserve1)
    } else {
        (&mut state.reserve1, &mut state.reserve0)
    };
    assert!(aout < *rout, "swap drains the reserve");
    *rin = rin.checked_add(ain).expect("reserve overflow");
    *rout -= aout;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_basic_swap() {
        let s = UniV2State { reserve0: 1_000_000_000_000_000_000_000, reserve1: 62_000_000_000, fee_ppm: 3000 };
        let out = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO);
        assert!(out < U256::from(62_000_000_000u128));
    }

    #[test]
    fn v2_zero_input() {
        let s = UniV2State { reserve0: 1000, reserve1: 1000, fee_ppm: 3000 };
        assert_eq!(quote(&s, true, U256::ZERO), U256::ZERO);
    }

    #[test]
    fn v2_spot_rate_positive() {
        let s = UniV2State { reserve0: 1_000_000, reserve1: 2_000_000, fee_ppm: 3000 };
        let r = spot_rate(&s, true);
        assert!(r > 1.9 && r < 2.0);
    }
}
