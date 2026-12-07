//! KittenSwap AlgebraV3: UniV3 math with dynamic fee from globalState.

use crate::types::{AlgebraV3State, UniV3State};
use super::univ3;
use alloy_primitives::U256;

pub fn quote(state: &AlgebraV3State, zero_for_one: bool, amount_in: U256) -> U256 {
    // AlgebraV3 uses the same concentrated liquidity math as UniV3,
    // but the fee comes from globalState (dynamic_fee_ppm) instead of the pool's immutable fee.
    let effective = UniV3State {
        sqrt_price_x96: state.v3.sqrt_price_x96,
        liquidity: state.v3.liquidity,
        tick: state.v3.tick,
        fee_ppm: state.dynamic_fee_ppm,
        tick_spacing: state.v3.tick_spacing,
        tick_count: state.v3.tick_count,
        ticks: state.v3.ticks,
    };
    univ3::quote(&effective, zero_for_one, amount_in)
}

pub fn spot_rate(state: &AlgebraV3State, zero_for_one: bool) -> f64 {
    let effective = UniV3State {
        fee_ppm: state.dynamic_fee_ppm,
        ..state.v3
    };
    univ3::spot_rate(&effective, zero_for_one)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;
    use crate::limits::MAX_TICKS_PER_POOL;

    #[test]
    fn algebra_uses_dynamic_fee() {
        let s = AlgebraV3State {
            v3: UniV3State {
                sqrt_price_x96: U256::from(624607383579466980352684u128),
                liquidity: 7884846926189727712,
                tick: -235027,
                fee_ppm: 500,  // immutable fee (ignored)
                tick_spacing: 60,
                tick_count: 0,
                ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
            },
            dynamic_fee_ppm: 10000,  // higher dynamic fee
        };
        let out_high_fee = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        let s_low = AlgebraV3State { dynamic_fee_ppm: 500, ..s };
        let out_low_fee = quote(&s_low, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out_low_fee > out_high_fee, "lower fee should give more output");
    }
}
