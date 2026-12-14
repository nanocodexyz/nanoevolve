//! Exact, zero-allocation Maverick V2 discrete price-bin AMM math.
//!
//! Each bin k spans [s_l, s_u] where s_l = 1.0001^(k * tick_spacing / 2) and
//! s_u = 1.0001^((k + 1) * tick_spacing / 2). Inside a bin with reserves (A, B),
//! virtual liquidity L satisfies (A + L / s_u) * (B + L * s_l) = L^2.
//! Supports directional asymmetric fees (fee_a_in, fee_b_in in 1e18 WAD) and multi-bin traversal.

use crate::limits::MAX_MAVERICK_BINS;
use crate::types::{MaverickBinEntry, MaverickV2State};
use crate::venues::univ3::{MAX_TICK, MIN_TICK, get_sqrt_ratio_at_tick};
use alloy_primitives::U256;

const P96: f64 = 79_228_162_514_264_337_593_543_950_336.0;
const WAD_F: f64 = 1.0e18;

#[inline]
fn bin_sqrt_bounds(tick: i32, tick_spacing: i32) -> Option<(f64, f64)> {
    if tick_spacing <= 0 {
        return None;
    }
    let t_lo = tick.checked_mul(tick_spacing)?;
    let t_hi = tick.checked_add(1)?.checked_mul(tick_spacing)?;
    if t_lo < MIN_TICK || t_hi > MAX_TICK || t_lo >= t_hi {
        return None;
    }
    let sl = f64::from(get_sqrt_ratio_at_tick(t_lo)) / P96;
    let su = f64::from(get_sqrt_ratio_at_tick(t_hi)) / P96;
    if sl > 0.0 && su > sl && sl.is_finite() && su.is_finite() { Some((sl, su)) } else { None }
}

/// Exact Maverick V2 virtual liquidity L solving (A + L/su) * (B + L*sl) = L^2.
#[inline]
fn bin_liquidity(res_a: f64, res_b: f64, sl: f64, su: f64) -> f64 {
    if res_a <= 0.0 && res_b <= 0.0 {
        return 0.0;
    }
    let a = 1.0 - sl / su;
    if !(a > 0.0) {
        return 0.0;
    }
    let b = 0.5 * (res_a * sl + res_b / su);
    let c = res_a * res_b;
    (b + (b * b + a * c).sqrt()) / a
}

#[inline]
fn scale_factor(dec: u8) -> f64 {
    if dec < 18 { 10.0_f64.powi((18 - dec) as i32) } else { 1.0 }
}

#[inline]
fn f64_to_u256(v: f64) -> U256 {
    if !(v >= 1.0) || !v.is_finite() {
        return U256::ZERO;
    }
    if v >= 3.4e38 {
        return U256::from(u128::MAX);
    }
    U256::from(v as u128)
}

#[derive(Clone, Copy, Debug)]
pub struct MaverickSwapResult {
    pub amount_out: U256,
    pub active_tick: i32,
}

fn run_swap(
    bins: &mut [MaverickBinEntry],
    active_tick: i32,
    tick_spacing: i32,
    fee_wad: u64,
    dec0: u8,
    dec1: u8,
    zero_for_one: bool,
    amount_in: U256,
) -> MaverickSwapResult {
    let fee_f = (fee_wad as f64) / WAD_F;
    if bins.is_empty() || tick_spacing <= 0 || amount_in.is_zero() || !(fee_f < 1.0) {
        return MaverickSwapResult { amount_out: U256::ZERO, active_tick };
    }
    let gamma = (1.0 - fee_f).max(0.0);
    let sa_scale = scale_factor(dec0);
    let sb_scale = scale_factor(dec1);
    let (in_scale, out_scale) = if zero_for_one { (sa_scale, sb_scale) } else { (sb_scale, sa_scale) };

    let mut rem_scaled = f64::from(amount_in) * in_scale;
    let mut total_out_scaled = 0.0_f64;
    let mut cur_tick = active_tick;

    let n = bins.len();
    let mut idx_opt: Option<usize> = if zero_for_one {
        let pos = bins.partition_point(|b| b.tick <= active_tick);
        pos.checked_sub(1)
    } else {
        let pos = bins.partition_point(|b| b.tick < active_tick);
        if pos < n { Some(pos) } else { None }
    };

    for _ in 0..MAX_MAVERICK_BINS {
        if !(rem_scaled > 0.0) {
            break;
        }
        let Some(idx) = idx_opt else { break };
        let b = &mut bins[idx];
        cur_tick = b.tick;
        let res_a = (b.reserve_a as f64) * sa_scale;
        let res_b = (b.reserve_b as f64) * sb_scale;
        let avail_out = if zero_for_one { res_b } else { res_a };
        if avail_out > 0.0 {
            let Some((sl, su)) = bin_sqrt_bounds(b.tick, tick_spacing) else { break };
            let l = bin_liquidity(res_a, res_b, sl, su);
            if l > 0.0 {
                let in_after_fee = rem_scaled * gamma;
                if zero_for_one {
                    let max_in_net = (l / sl - l / su - res_a).max(0.0);
                    if in_after_fee >= max_in_net {
                        let gross_used = if gamma > 0.0 { (max_in_net / gamma).min(rem_scaled) } else { rem_scaled };
                        rem_scaled = (rem_scaled - gross_used).max(0.0);
                        total_out_scaled += res_b;
                        b.reserve_a = b.reserve_a.saturating_add((gross_used / sa_scale) as u128);
                        b.reserve_b = 0;
                    } else {
                        let dy = (in_after_fee * (res_b + l * sl)) / (res_a + in_after_fee + l / su);
                        let dy = dy.min(res_b);
                        total_out_scaled += dy;
                        b.reserve_a = b.reserve_a.saturating_add((rem_scaled / sa_scale) as u128);
                        b.reserve_b = b.reserve_b.saturating_sub((dy / sb_scale) as u128);
                        break;
                    }
                } else {
                    let max_in_net = (l * (su - sl) - res_b).max(0.0);
                    if in_after_fee >= max_in_net {
                        let gross_used = if gamma > 0.0 { (max_in_net / gamma).min(rem_scaled) } else { rem_scaled };
                        rem_scaled = (rem_scaled - gross_used).max(0.0);
                        total_out_scaled += res_a;
                        b.reserve_b = b.reserve_b.saturating_add((gross_used / sb_scale) as u128);
                        b.reserve_a = 0;
                    } else {
                        let dy = (in_after_fee * (res_a + l / su)) / (res_b + in_after_fee + l * sl);
                        let dy = dy.min(res_a);
                        total_out_scaled += dy;
                        b.reserve_b = b.reserve_b.saturating_add((rem_scaled / sb_scale) as u128);
                        b.reserve_a = b.reserve_a.saturating_sub((dy / sa_scale) as u128);
                        break;
                    }
                }
            }
        }
        idx_opt = if zero_for_one {
            idx.checked_sub(1)
        } else if idx + 1 < n {
            Some(idx + 1)
        } else {
            None
        };
    }

    let raw_out = total_out_scaled / out_scale;
    MaverickSwapResult { amount_out: f64_to_u256(raw_out * (1.0 - 1e-12)), active_tick: cur_tick }
}

pub fn quote(s: &MaverickV2State, zero_for_one: bool, amount_in: U256) -> U256 {
    let bc = (s.bin_count as usize).min(MAX_MAVERICK_BINS);
    if bc == 0 {
        return U256::ZERO;
    }
    let mut scratch = s.bins;
    let fee = if zero_for_one { s.fee_a_in } else { s.fee_b_in };
    run_swap(&mut scratch[..bc], s.active_tick, s.tick_spacing, fee, s.dec0, s.dec1, zero_for_one, amount_in).amount_out
}

pub fn spot_rate(s: &MaverickV2State, zero_for_one: bool) -> f64 {
    let bc = (s.bin_count as usize).min(MAX_MAVERICK_BINS);
    if bc == 0 || s.tick_spacing <= 0 {
        return 0.0;
    }
    let fee_f = (if zero_for_one { s.fee_a_in } else { s.fee_b_in } as f64) / WAD_F;
    if !(fee_f < 1.0) {
        return 0.0;
    }
    let gamma = 1.0 - fee_f;
    let sa_scale = scale_factor(s.dec0);
    let sb_scale = scale_factor(s.dec1);
    let bins = &s.bins[..bc];
    let bin = if zero_for_one {
        let pos = bins.partition_point(|b| b.tick <= s.active_tick);
        bins[..pos].iter().rev().find(|b| b.reserve_b > 0)
    } else {
        let pos = bins.partition_point(|b| b.tick < s.active_tick);
        bins[pos..].iter().find(|b| b.reserve_a > 0)
    };
    let Some(b) = bin else { return 0.0 };
    let Some((sl, su)) = bin_sqrt_bounds(b.tick, s.tick_spacing) else { return 0.0 };
    let res_a = (b.reserve_a as f64) * sa_scale;
    let res_b = (b.reserve_b as f64) * sb_scale;
    let l = bin_liquidity(res_a, res_b, sl, su);
    if !(l > 0.0) {
        return 0.0;
    }
    let rate_scaled = if zero_for_one {
        gamma * (res_b + l * sl) / (res_a + l / su)
    } else {
        gamma * (res_a + l / su) / (res_b + l * sl)
    };
    if zero_for_one {
        rate_scaled * (sa_scale / sb_scale)
    } else {
        rate_scaled * (sb_scale / sa_scale)
    }
}

pub fn apply(s: &mut MaverickV2State, zero_for_one: bool, amount_in: U256, _amount_out: U256) {
    let bc = (s.bin_count as usize).min(MAX_MAVERICK_BINS);
    if bc == 0 {
        return;
    }
    let fee = if zero_for_one { s.fee_a_in } else { s.fee_b_in };
    let res = run_swap(&mut s.bins[..bc], s.active_tick, s.tick_spacing, fee, s.dec0, s.dec1, zero_for_one, amount_in);
    s.active_tick = res.active_tick;
}
