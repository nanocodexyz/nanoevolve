//! Exact, zero-allocation math for Fluid DexT1 pools (collateral + debt constant-product reserves).
//!
//! Fluid DexT1 stores collateral and debt real/imaginary reserves normalized to 1e12 precision
//! (returned by `FluidDexReservesResolver.getAllPoolsReservesAdjusted()`). Both sides share the same
//! marginal price when active, so their imaginary reserves sum linearly and the real-reserve cap
//! bounds maximum output per swap.

use crate::types::FluidDexState;
use alloy_primitives::U256;

const FEE_DENOM: u128 = 1_000_000;

#[inline]
fn pow10_u256(exp: u8) -> U256 {
    match exp {
        0 => U256::from(1u64),
        1 => U256::from(10u64),
        2 => U256::from(100u64),
        3 => U256::from(1_000u64),
        4 => U256::from(10_000u64),
        5 => U256::from(100_000u64),
        6 => U256::from(1_000_000u64),
        7 => U256::from(10_000_000u64),
        8 => U256::from(100_000_000u64),
        9 => U256::from(1_000_000_000u64),
        10 => U256::from(10_000_000_000u64),
        11 => U256::from(100_000_000_000u64),
        12 => U256::from(1_000_000_000_000u64),
        _ => U256::from(10u64).pow(U256::from(exp.min(30))),
    }
}

/// Converts a raw token amount with `dec` decimals into Fluid's internal 1e12 scale (floor).
#[inline]
fn to_1e12(amount: U256, dec: u8) -> U256 {
    if dec == 12 {
        amount
    } else if dec > 12 {
        amount / pow10_u256(dec - 12)
    } else {
        amount.saturating_mul(pow10_u256(12 - dec))
    }
}

/// Converts a Fluid 1e12-scaled amount back to raw token units with `dec` decimals (floor).
#[inline]
fn from_1e12(amount_12: U256, dec: u8) -> U256 {
    if dec == 12 {
        amount_12
    } else if dec > 12 {
        amount_12.saturating_mul(pow10_u256(dec - 12))
    } else {
        amount_12 / pow10_u256(12 - dec)
    }
}

/// Fluid DexT1 reverts with DexT1__TokenReservesTooLow (51006) when the output token real
/// reserve falls below 1/10_000 of the opposite real reserve valued at centerPrice. Requiring a
/// 1/1_000 (10 bps) floor against spot i_out / i_in gives a 10x margin against range-edge
/// centerPrice skew while keeping all healthy active pools quotable.
const MIN_RESERVE_RATIO_DENOM: u128 = 1_000;

#[inline]
fn reserve_ratio_ok(r_in: u128, r_out: u128, i_in: u128, i_out: u128) -> bool {
    if r_out == 0 || i_in == 0 || i_out == 0 {
        return false;
    }
    if r_in == 0 {
        return true;
    }
    let lhs = U256::from(r_out)
        .saturating_mul(U256::from(i_in))
        .saturating_mul(U256::from(MIN_RESERVE_RATIO_DENOM));
    let rhs = U256::from(r_in).saturating_mul(U256::from(i_out));
    lhs >= rhs
}

/// Active combined imaginary reserves (ri, ro) and real reserves (r_in, r_out_cap) in 1e12 units.
#[inline]
fn active_reserves(s: &FluidDexState, zfo: bool) -> (u128, u128, u128, u128) {
    let (col_ri, col_ro, col_rin, col_cap) = if zfo {
        (s.col_i0, s.col_i1, s.col_r0, s.col_r1)
    } else {
        (s.col_i1, s.col_i0, s.col_r1, s.col_r0)
    };
    let (debt_ri, debt_ro, debt_rin, debt_cap) = if zfo {
        (s.debt_i0, s.debt_i1, s.debt_r0, s.debt_r1)
    } else {
        (s.debt_i1, s.debt_i0, s.debt_r1, s.debt_r0)
    };
    let has_col = s.col_i0 > 0
        && s.col_i1 > 0
        && col_cap > 0
        && reserve_ratio_ok(col_rin, col_cap, col_ri, col_ro);
    let has_debt = s.debt_i0 > 0
        && s.debt_i1 > 0
        && debt_cap > 0
        && reserve_ratio_ok(debt_rin, debt_cap, debt_ri, debt_ro);
    let ri = (if has_col { col_ri } else { 0 }).saturating_add(if has_debt { debt_ri } else { 0 });
    let ro = (if has_col { col_ro } else { 0 }).saturating_add(if has_debt { debt_ro } else { 0 });
    let r_in = (if has_col { col_rin } else { 0 }).saturating_add(if has_debt { debt_rin } else { 0 });
    let cap = (if has_col { col_cap } else { 0 }).saturating_add(if has_debt { debt_cap } else { 0 });
    (ri, ro, r_in, cap)
}

/// Exact output of swapping `amount_in` through a Fluid DexT1 pool (0 if unquotable or exceeds real cap).
pub fn quote(s: &FluidDexState, zfo: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() || s.fee_ppm >= FEE_DENOM as u32 {
        return U256::ZERO;
    }
    let (ri, ro, r_in, cap) = active_reserves(s, zfo);
    if ri == 0 || ro == 0 || cap == 0 {
        return U256::ZERO;
    }
    let (dec_in, dec_out) = if zfo { (s.dec0, s.dec1) } else { (s.dec1, s.dec0) };
    let amt_12 = to_1e12(amount_in, dec_in);
    if amt_12.is_zero() {
        return U256::ZERO;
    }
    let fee_keep = U256::from(FEE_DENOM - u128::from(s.fee_ppm));
    let amt_net = amt_12.saturating_mul(fee_keep) / U256::from(FEE_DENOM);
    if amt_net.is_zero() {
        return U256::ZERO;
    }
    let ri_u = U256::from(ri);
    let ro_u = U256::from(ro);
    let denom = ri_u.saturating_add(amt_net);
    if denom.is_zero() {
        return U256::ZERO;
    }
    let out_12 = amt_net.saturating_mul(ro_u) / denom;
    if out_12.is_zero() || out_12 >= U256::from(cap) {
        return U256::ZERO;
    }
    let amt_net_u128 = amt_net.saturating_to::<u128>();
    let out_12_u128 = out_12.saturating_to::<u128>();
    if !reserve_ratio_ok(
        r_in.saturating_add(amt_net_u128),
        cap.saturating_sub(out_12_u128),
        ri.saturating_add(amt_net_u128),
        ro.saturating_sub(out_12_u128),
    ) {
        return U256::ZERO;
    }
    from_1e12(out_12, dec_out)
}

/// Marginal raw-unit rate (token_out per token_in, after fee) for Bellman-Ford edge weights.
pub fn spot_rate(s: &FluidDexState, zfo: bool) -> f64 {
    if s.fee_ppm >= FEE_DENOM as u32 {
        return 0.0;
    }
    let (ri, ro, _, cap) = active_reserves(s, zfo);
    if ri == 0 || ro == 0 || cap == 0 {
        return 0.0;
    }
    let (dec_in, dec_out) = if zfo { (s.dec0, s.dec1) } else { (s.dec1, s.dec0) };
    let dec_scale = 10f64.powi(i32::from(dec_out) - i32::from(dec_in));
    (ro as f64 / ri as f64) * (1.0 - f64::from(s.fee_ppm) / (FEE_DENOM as f64)) * dec_scale
}

/// Applies a swap to the pool's collateral and debt reserves proportionally to active imaginary depth.
pub fn apply(s: &mut FluidDexState, zfo: bool, amount_in: U256, amount_out: U256) {
    let (dec_in, dec_out) = if zfo { (s.dec0, s.dec1) } else { (s.dec1, s.dec0) };
    let din_12 = to_1e12(amount_in, dec_in).saturating_to::<u128>();
    let dout_12 = to_1e12(amount_out, dec_out).saturating_to::<u128>();
    if din_12 == 0 && dout_12 == 0 {
        return;
    }
    let col_cap = if zfo { s.col_r1 } else { s.col_r0 };
    let debt_cap = if zfo { s.debt_r1 } else { s.debt_r0 };
    let has_col = s.col_i0 > 0 && s.col_i1 > 0 && col_cap > 0;
    let has_debt = s.debt_i0 > 0 && s.debt_i1 > 0 && debt_cap > 0;
    let (col_in, col_out, debt_in, debt_out) = match (has_col, has_debt) {
        (true, false) => (din_12, dout_12, 0, 0),
        (false, true) => (0, 0, din_12, dout_12),
        (true, true) => {
            let ci = if zfo { s.col_i0 } else { s.col_i1 };
            let di = if zfo { s.debt_i0 } else { s.debt_i1 };
            let tot = ci.saturating_add(di).max(1);
            let cin = (U256::from(din_12).saturating_mul(U256::from(ci)) / U256::from(tot)).saturating_to::<u128>();
            let cout = (U256::from(dout_12).saturating_mul(U256::from(ci)) / U256::from(tot)).saturating_to::<u128>();
            (cin, cout, din_12.saturating_sub(cin), dout_12.saturating_sub(cout))
        }
        (false, false) => return,
    };
    if zfo {
        if has_col {
            s.col_r0 = s.col_r0.saturating_add(col_in);
            s.col_i0 = s.col_i0.saturating_add(col_in);
            s.col_r1 = s.col_r1.saturating_sub(col_out);
            s.col_i1 = s.col_i1.saturating_sub(col_out);
        }
        if has_debt {
            s.debt_r0 = s.debt_r0.saturating_add(debt_in);
            s.debt_i0 = s.debt_i0.saturating_add(debt_in);
            s.debt_r1 = s.debt_r1.saturating_sub(debt_out);
            s.debt_i1 = s.debt_i1.saturating_sub(debt_out);
        }
    } else {
        if has_col {
            s.col_r1 = s.col_r1.saturating_add(col_in);
            s.col_i1 = s.col_i1.saturating_add(col_in);
            s.col_r0 = s.col_r0.saturating_sub(col_out);
            s.col_i0 = s.col_i0.saturating_sub(col_out);
        }
        if has_debt {
            s.debt_r1 = s.debt_r1.saturating_add(debt_in);
            s.debt_i1 = s.debt_i1.saturating_add(debt_in);
            s.debt_r0 = s.debt_r0.saturating_sub(debt_out);
            s.debt_i0 = s.debt_i0.saturating_sub(debt_out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_mainnet_usdc_usdt_debt_only_swaps() {
        // Fluid USDC/USDT (0x667701e5...f9b) reserves at mainnet block 26_603_560 -> Swap in 26_603_561.
        let s_560 = FluidDexState {
            col_r0: 0,
            col_r1: 0,
            col_i0: 0,
            col_i1: 0,
            debt_r0: 10_798_158_241_918_917_361,
            debt_r1: 28_075_075_637_831_978_713,
            debt_i0: 25_895_210_493_096_700_634_044,
            debt_i1: 25_912_487_403_378_009_201_511,
            fee_ppm: 10,
            dec0: 6,
            dec1: 6,
            native_eth: false,
        };
        assert_eq!(quote(&s_560, true, U256::from(1_350_933_820u64)), U256::from(1_351_821_554u64));

        // Fluid USDC/USDT reserves at mainnet block 26_603_572 -> Swap in 26_603_573.
        let s_572 = FluidDexState {
            col_r0: 0,
            col_r1: 0,
            col_i0: 0,
            col_i1: 0,
            debt_r0: 10_799_512_286_071_608_277,
            debt_r1: 28_073_732_525_473_666_374,
            debt_i0: 25_895_219_726_300_819_694_896,
            debt_i1: 25_912_493_939_425_615_092_762,
            fee_ppm: 10,
            dec0: 6,
            dec1: 6,
            native_eth: false,
        };
        assert_eq!(quote(&s_572, false, U256::from(12_000_000_000u64)), U256::from(11_991_874_889u64));
    }

    #[test]
    fn skewed_pool_blocks_draining_direction_but_allows_refill() {
        // Mainnet 0xc0652bdd (ETH/osETH) at block 26563403: r0=0.624 ETH, r1=5741 osETH (ratio ~0.00010).
        let s = FluidDexState {
            col_r0: 623_675_000_000,
            col_r1: 5_741_020_000_000_000,
            col_i0: 1_078_950_000_000_000_000,
            col_i1: 1_000_000_000_000_000_000,
            debt_r0: 0,
            debt_r1: 0,
            debt_i0: 0,
            debt_i1: 0,
            fee_ppm: 300,
            dec0: 18,
            dec1: 18,
            native_eth: true,
        };
        assert_eq!(spot_rate(&s, false), 0.0);
        assert_eq!(quote(&s, false, U256::from(10_000_000_000_000_000u128)), U256::ZERO);
        assert!(spot_rate(&s, true) > 0.0);
        assert!(quote(&s, true, U256::from(1_000_000_000_000_000_000u128)) > U256::ZERO);
    }

    #[test]
    fn enforces_real_reserve_cap_and_updates_dual_col_debt() {
        // Fluid wstETH/ETH (0x0b1a513e...9e7) snapshot with both collateral and debt active.
        let mut s = FluidDexState {
            col_r0: 3_915_943_663_204_276,
            col_r1: 13_714_809_997_516_290,
            col_i0: 19_814_467_512_153_306_008,
            col_i1: 24_789_090_988_908_829_620,
            debt_r0: 3_497_862_013_650_830,
            debt_r1: 12_250_555_967_974_836,
            debt_i0: 17_698_989_471_255_520_218,
            debt_i1: 22_142_500_679_193_109_957,
            fee_ppm: 100,
            dec0: 18,
            dec1: 18,
            native_eth: true,
        };
        let r_before = spot_rate(&s, true);
        assert!(r_before > 1.24 && r_before < 1.26, "wstETH/ETH rate={r_before}");
        // Huge swap exceeding real ETH reserves (~25,965 ETH) must return 0.
        let huge = U256::from(100_000u128) * U256::from(1_000_000_000_000_000_000u128);
        assert_eq!(quote(&s, true, huge), U256::ZERO);
        // Normal 10 wstETH swap succeeds and decreases marginal rate after apply.
        let ten = U256::from(10u128) * U256::from(1_000_000_000_000_000_000u128);
        let out = quote(&s, true, ten);
        assert!(out > U256::from(12u128) * U256::from(1_000_000_000_000_000_000u128));
        apply(&mut s, true, ten, out);
        assert!(spot_rate(&s, true) < r_before);
    }
}
