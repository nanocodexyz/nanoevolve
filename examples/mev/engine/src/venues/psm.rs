//! Exact Maker LitePSM (USDC <-> DAI) math.
//!
//! `sellGem(usr, gemAmt)` is exact-in on the gem side: `dai = gemAmt * to18 - fee` with
//! `fee = gemAmt * to18 * tin / WAD` (floored).
//! `buyGem(usr, gemAmt)` is exact-out on the gem side: the caller pays `gemAmt * to18 * (WAD + tout) / WAD`
//! DAI. The executor wants exact-in on DAI, so it buys the largest whole gem amount the DAI covers:
//! `gem = floor(daiIn * WAD / (to18 * (WAD + tout)))`. FlashArb.sol computes the same expression, and
//! DAI left over (less than one gem unit) stays in the executor.
//!
//! Both directions are capped by the PSM's actual liquidity (DAI held by the PSM / gem held by the pocket).

use crate::types::LitePsmState;
use alloy_primitives::{U256, aliases::U512};

const WAD: u128 = LitePsmState::WAD;

/// Gem -> DAI (`sellGem`). 0 when halted, empty or the PSM holds too little DAI.
pub fn quote_sell_gem(s: &LitePsmState, gem_in: U256) -> U256 {
    assert!(s.to18 != 0, "to18 must be set");
    if gem_in.is_zero() || !s.can_sell_gem() {
        return U256::ZERO;
    }
    let gross = U512::from(gem_in) * U512::from(s.to18);
    let fee = gross * U512::from(s.tin) / U512::from(WAD);
    let out = gross - fee;
    if out > U512::from(s.dai_balance) {
        return U256::ZERO;
    }
    let l = out.as_limbs();
    debug_assert!(l[2] == 0 && l[3] == 0);
    U256::from_limbs([l[0], l[1], 0, 0])
}

/// DAI -> gem (`buyGem` of the largest whole gem amount `dai_in` pays for). 0 when halted, the DAI
/// does not cover one gem unit, or the pocket holds too little gem.
pub fn quote_buy_gem(s: &LitePsmState, dai_in: U256) -> U256 {
    assert!(s.to18 != 0, "to18 must be set");
    if dai_in.is_zero() || !s.can_buy_gem() {
        return U256::ZERO;
    }
    let num = U512::from(dai_in) * U512::from(WAD);
    let den = U512::from(s.to18) * (U512::from(WAD) + U512::from(s.tout));
    let gem = num / den;
    if gem.is_zero() || gem > U512::from(s.gem_balance) {
        return U256::ZERO;
    }
    let l = gem.as_limbs();
    debug_assert!(l[2] == 0 && l[3] == 0);
    U256::from_limbs([l[0], l[1], 0, 0])
}

/// `zero_for_one` is gem -> DAI.
pub fn quote(s: &LitePsmState, zero_for_one: bool, amount_in: U256) -> U256 {
    if zero_for_one { quote_sell_gem(s, amount_in) } else { quote_buy_gem(s, amount_in) }
}

/// DAI paid for `gem` whole gem units by `buyGem` (the amount the executor actually spends).
pub fn buy_gem_dai_cost(s: &LitePsmState, gem: U256) -> U256 {
    let gross = U512::from(gem) * U512::from(s.to18);
    let fee = gross * U512::from(s.tout) / U512::from(WAD);
    let c = gross + fee;
    let l = c.as_limbs();
    assert!(l[2] == 0 && l[3] == 0, "cost overflow");
    U256::from_limbs([l[0], l[1], 0, 0])
}

/// Moves the balances by one swap. `amount_in` / `amount_out` are what the quote returned; the DAI side of
/// a buy is the exact cost of `amount_out` gem, not `amount_in` (the remainder never leaves the executor).
pub fn apply(s: &mut LitePsmState, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    assert!(amount_in <= U256::from(u128::MAX) && amount_out <= U256::from(u128::MAX), "swap amount exceeds u128");
    if zero_for_one {
        let (gem, dai) = (amount_in.to::<u128>(), amount_out.to::<u128>());
        assert!(dai <= s.dai_balance, "sellGem exceeds the PSM DAI");
        s.dai_balance -= dai;
        s.gem_balance = s.gem_balance.saturating_add(gem);
    } else {
        let gem = amount_out.to::<u128>();
        assert!(gem <= s.gem_balance, "buyGem exceeds the pocket gem");
        let dai_in = buy_gem_dai_cost(s, amount_out);
        assert!(dai_in <= amount_in, "buyGem costs more than the input");
        s.gem_balance -= gem;
        s.dai_balance = s.dai_balance.saturating_add(dai_in.to::<u128>());
    }
}

/// Marginal rate (out per in, raw units): gem -> DAI is `to18 (1 - tin)`, DAI -> gem is `1 / (to18 (1 + tout))`.
pub fn spot_rate(s: &LitePsmState, zero_for_one: bool) -> f64 {
    if s.to18 == 0 {
        return 0.0;
    }
    let to18 = s.to18 as f64;
    if zero_for_one {
        if !s.can_sell_gem() || s.dai_balance == 0 {
            return 0.0;
        }
        to18 * (1.0 - s.tin as f64 / WAD as f64)
    } else {
        if !s.can_buy_gem() || s.gem_balance == 0 {
            return 0.0;
        }
        1.0 / (to18 * (1.0 + s.tout as f64 / WAD as f64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Address;

    fn state(tin: u128, tout: u128) -> LitePsmState {
        LitePsmState { tin, tout, gem_balance: 3_000_000_000 * 1_000_000, dai_balance: 800_000_000 * WAD, to18: 1_000_000_000_000, pocket: Address::with_last_byte(9) }
    }

    #[test]
    fn free_psm_is_exactly_one_to_one() {
        let s = state(0, 0);
        assert_eq!(quote(&s, true, U256::from(1_234_567u64)), U256::from(1_234_567u128 * 1_000_000_000_000));
        assert_eq!(quote(&s, false, U256::from(1_234_567u128 * 1_000_000_000_000)), U256::from(1_234_567u64));
        // Less than one gem unit of DAI buys nothing.
        assert_eq!(quote(&s, false, U256::from(999_999_999_999u64)), U256::ZERO);
        // Dust stays with the caller.
        assert_eq!(quote(&s, false, U256::from(1_234_567u128 * 1_000_000_000_000 + 999_999_999_999)), U256::from(1_234_567u64));
    }

    #[test]
    fn fees_round_like_the_contract() {
        // tin = 0.1%: 1000 USDC -> 999 DAI exactly; tout = 0.1%: 1001 DAI buys 1000 USDC.
        let s = state(WAD / 1000, WAD / 1000);
        assert_eq!(quote(&s, true, U256::from(1_000_000_000u64)), U256::from(999u128 * WAD));
        assert_eq!(quote(&s, false, U256::from(1_001u128 * WAD)), U256::from(1_000_000_000u64));
        assert_eq!(quote(&s, false, U256::from(1_001u128 * WAD - 1)), U256::from(999_999_999u64));
        assert_eq!(buy_gem_dai_cost(&s, U256::from(1_000_000_000u64)), U256::from(1_001u128 * WAD));
    }

    #[test]
    fn halted_and_capacity() {
        let mut s = state(LitePsmState::HALTED, 0);
        assert_eq!(quote(&s, true, U256::from(1_000_000u64)), U256::ZERO);
        assert_eq!(spot_rate(&s, true), 0.0);
        assert!(quote(&s, false, U256::from(1_000_000_000_000_000_000u128)) > U256::ZERO);
        s.tin = 0;
        s.tout = LitePsmState::HALTED;
        assert_eq!(quote(&s, false, U256::from(1_000_000_000_000_000_000u128)), U256::ZERO);
        assert!(quote(&s, true, U256::from(1_000_000u64)) > U256::ZERO);
        // Over the PSM DAI balance: the contract would revert, so the quote is 0.
        s.tout = 0;
        s.dai_balance = 10 * WAD;
        assert_eq!(quote(&s, true, U256::from(10_000_001u64)), U256::ZERO);
        assert_eq!(quote(&s, true, U256::from(10_000_000u64)), U256::from(10 * WAD));
        s.gem_balance = 5_000_000;
        assert_eq!(quote(&s, false, U256::from(6u128 * WAD)), U256::ZERO);
        assert_eq!(quote(&s, false, U256::from(5u128 * WAD)), U256::from(5_000_000u64));
    }

    #[test]
    fn apply_moves_balances_and_keeps_rate() {
        let mut s = state(WAD / 10_000, WAD / 5_000);
        let r0 = spot_rate(&s, true);
        let gem_in = U256::from(50_000_000_000u64);
        let out = quote(&s, true, gem_in);
        apply(&mut s, true, gem_in, out);
        assert_eq!(s.dai_balance, 800_000_000 * WAD - out.to::<u128>());
        assert_eq!(s.gem_balance, 3_000_000_000 * 1_000_000 + 50_000_000_000);
        assert_eq!(spot_rate(&s, true), r0);
        let dai_in = U256::from(20_000u128 * WAD);
        let gem_out = quote(&s, false, dai_in);
        let (g0, d0) = (s.gem_balance, s.dai_balance);
        apply(&mut s, false, dai_in, gem_out);
        assert_eq!(s.gem_balance, g0 - gem_out.to::<u128>());
        assert_eq!(s.dai_balance, d0 + buy_gem_dai_cost(&s, gem_out).to::<u128>());
        // Round trip through fees never gains.
        let back = quote(&state(WAD / 10_000, WAD / 5_000), false, quote(&state(WAD / 10_000, WAD / 5_000), true, gem_in));
        assert!(back < gem_in);
    }

    #[test]
    fn spot_matches_quotes() {
        let s = state(WAD / 2_000, WAD / 3_000);
        let sell = f64::from(quote(&s, true, U256::from(1_000_000_000u64))) / 1e9;
        assert!((spot_rate(&s, true) / sell - 1.0).abs() < 1e-12);
        let buy = f64::from(quote(&s, false, U256::from(1_000_000u128 * WAD))) / (1_000_000.0 * 1e18);
        assert!((spot_rate(&s, false) / buy - 1.0).abs() < 1e-9);
    }
}
