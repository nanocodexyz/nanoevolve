//! Ring V2 pairs: Uniswap V2 over Few Wrapped Tokens, registered on the underlying tokens (the executor wraps
//! the input and unwraps the output around the swap, both 1:1).
//!
//! A fwToken redeems only against the underlying it holds and most of its supply is unbacked, so the pair's
//! reserves overstate what can be taken out: the output of a swap is capped by the backing of the token
//! unwrapped (a quote above it is 0, the unwrap would revert). The input side adds backing when wrapped.

use super::univ2;
use crate::types::RingV2State;
use alloy_primitives::U256;

/// Backing below this share of the pool's output reserve (1 in 100) is not worth a route slot: the edge is dead
/// for search weights (exact quotes still honour any backing).
pub const MIN_BACKING_SHARE_DIV: u128 = 100;

#[inline]
fn backing_out(s: &RingV2State, zero_for_one: bool) -> u128 {
    if zero_for_one { s.backing1 } else { s.backing0 }
}

/// Pair output for `amount_in` underlying, 0 when it exceeds the backing of the unwrapped token.
pub fn quote(s: &RingV2State, zero_for_one: bool, amount_in: U256) -> U256 {
    let out = univ2::quote(&s.v2, zero_for_one, amount_in);
    if out > U256::from(backing_out(s, zero_for_one)) { U256::ZERO } else { out }
}

/// Moves reserves like a V2 swap, wraps `amount_in` into the input backing and unwraps `amount_out` from the output's.
pub fn apply(s: &mut RingV2State, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    univ2::apply(&mut s.v2, zero_for_one, amount_in, amount_out);
    let (din, dout) = (amount_in.saturating_to::<u128>(), amount_out.saturating_to::<u128>());
    if zero_for_one {
        s.backing0 = s.backing0.saturating_add(din);
        s.backing1 = s.backing1.saturating_sub(dout);
    } else {
        s.backing1 = s.backing1.saturating_add(din);
        s.backing0 = s.backing0.saturating_sub(dout);
    }
}

/// V2 marginal rate, 0 when the output token's backing is (almost) empty.
pub fn spot_rate(s: &RingV2State, zero_for_one: bool) -> f64 {
    if !tradable(s, zero_for_one) {
        return 0.0;
    }
    univ2::spot_rate(&s.v2, zero_for_one)
}

/// Whether the direction has enough backing to be a search edge at all.
#[inline]
pub fn tradable(s: &RingV2State, zero_for_one: bool) -> bool {
    let reserve_out = if zero_for_one { s.v2.reserve1 } else { s.v2.reserve0 };
    let backing = backing_out(s, zero_for_one);
    backing > 0 && backing >= reserve_out / MIN_BACKING_SHARE_DIV
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(backing0: u128, backing1: u128) -> RingV2State {
        RingV2State { v2: crate::types::UniV2State { reserve0: 1_000_000, reserve1: 2_000_000, fee_ppm: 3000 }, backing0, backing1, ..Default::default() }
    }

    #[test]
    fn quote_is_the_v2_quote_until_the_backing_runs_out() {
        let full = state(u128::MAX, u128::MAX);
        let out = quote(&full, true, U256::from(10_000u64));
        assert_eq!(out, univ2::quote(&full.v2, true, U256::from(10_000u64)));
        assert!(!out.is_zero());
        let capped = state(u128::MAX, out.to::<u128>());
        assert_eq!(quote(&capped, true, U256::from(10_000u64)), out, "exactly the backing is payable");
        let short = state(u128::MAX, out.to::<u128>() - 1);
        assert!(quote(&short, true, U256::from(10_000u64)).is_zero(), "one wei over the backing is not");
        // The other direction is capped by the other token's backing.
        assert!(!quote(&short, false, U256::from(10_000u64)).is_zero());
        assert!(quote(&state(0, u128::MAX), false, U256::from(10_000u64)).is_zero());
    }

    #[test]
    fn apply_moves_reserves_and_both_backings() {
        let mut s = state(500, 900_000);
        let out = quote(&s, true, U256::from(10_000u64));
        apply(&mut s, true, U256::from(10_000u64), out);
        assert_eq!(s.v2.reserve0, 1_010_000);
        assert_eq!(s.v2.reserve1, 2_000_000 - out.to::<u128>());
        assert_eq!(s.backing0, 10_500);
        assert_eq!(s.backing1, 900_000 - out.to::<u128>());
        let back = quote(&s, false, U256::from(1_000u64));
        apply(&mut s, false, U256::from(1_000u64), back);
        assert_eq!(s.backing1, 900_000 - out.to::<u128>() + 1_000);
    }

    #[test]
    fn spot_rate_is_dead_without_meaningful_backing() {
        assert!(spot_rate(&state(u128::MAX, u128::MAX), true) > 0.0);
        assert_eq!(spot_rate(&state(u128::MAX, 0), true), 0.0);
        // 1% of the 2_000_000 output reserve is the threshold.
        assert_eq!(spot_rate(&state(u128::MAX, 19_999), true), 0.0);
        assert!(spot_rate(&state(u128::MAX, 20_000), true) > 0.0);
    }
}
