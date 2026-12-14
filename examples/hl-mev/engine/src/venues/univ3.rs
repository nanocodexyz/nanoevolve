//! Uniswap V3 / PRJX V3 / HyperSwap V3 / Laminar V3 / Nest CL / Ramses / Hybra exact multi-tick math.

use crate::types::UniV3State;
use alloy_primitives::U256;

#[allow(dead_code)]
const Q96: u128 = 1u128 << 96;
const P96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0;
const PPM: u64 = 1_000_000;

pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;
pub const MIN_SQRT_RATIO: u128 = 4_295_128_739;

/// Exact Uniswap V3 TickMath.getSqrtRatioAtTick(int24 tick) in pure U256 arithmetic.
/// Matches Solidity TickMath bit-for-bit across [-887272, 887272].
pub fn tick_to_sqrt_price_x96(tick: i32) -> U256 {
    let clamped = tick.clamp(MIN_TICK, MAX_TICK);
    let abs_tick = clamped.unsigned_abs();

    let mut ratio: U256 = if abs_tick & 0x1 != 0 {
        U256::from(0xfffcb933bd6fad37aa2d162d1a594001u128)
    } else {
        U256::from(1u128) << 128usize
    };

    const FACTORS: [(u32, u128); 19] = [
        (0x2, 0xfff97272373d413259a46990580e213a),
        (0x4, 0xfff2e50f5f656932ef12357cf3c7fdcc),
        (0x8, 0xffe5caca7e10e4e61c3624eaa0941cd0),
        (0x10, 0xffcb9843d60f6159c9db58835c926644),
        (0x20, 0xff973b41fa98c081472e6896dfb254c0),
        (0x40, 0xff2ea16466c96a3843ec78b326b52861),
        (0x80, 0xfe5dee046a99a2a811c461f1969c3053),
        (0x100, 0xfcbe86c7900a88aedcffc83b479aa3a4),
        (0x200, 0xf987a7253ac413176f2b074cf7815e54),
        (0x400, 0xf3392b0822b70005940c7a398e4b70f3),
        (0x800, 0xe7159475a2c29b7443b29c7fa6e889d9),
        (0x1000, 0xd097f3bdfd2022b8845ad8f792aa5825),
        (0x2000, 0xa9f746462d870fdf8a65dc1f90e061e5),
        (0x4000, 0x70d869a156d2a1b890bb3df62baf32f7),
        (0x8000, 0x31be135f97d08fd981231505542fcfa6),
        (0x10000, 0x9aa508b5b7a84e1c677de54f3e99bc9),
        (0x20000, 0x5d6af8dedb81196699c329225ee604),
        (0x40000, 0x2216e584f5fa1ea926041bedfe98),
        (0x80000, 0x48a170391f7dc42444e8fa2),
    ];

    for (bit, factor) in FACTORS {
        if abs_tick & bit != 0 {
            ratio = (ratio * U256::from(factor)) >> 128usize;
        }
    }

    if clamped > 0 {
        ratio = U256::MAX / ratio;
    }

    let rem = ratio & ((U256::from(1u64) << 32usize) - U256::from(1u64));
    (ratio >> 32usize) + if rem.is_zero() { U256::ZERO } else { U256::from(1u64) }
}

/// Approximate tick from sqrtPriceX96 (accurate to +-1 tick, refined by exact tick_to_sqrt_price_x96).
pub fn sqrt_price_x96_to_tick(sqrt_price_x96: U256) -> i32 {
    if sqrt_price_x96.is_zero() {
        return MIN_TICK;
    }
    let ratio = u256_to_f64(sqrt_price_x96) / P96_F64;
    if !(ratio.is_finite() && ratio > 0.0) {
        return MIN_TICK;
    }
    let mut t = (2.0 * ratio.ln() / 1.0001_f64.ln()).floor() as i32;
    t = t.clamp(MIN_TICK, MAX_TICK);
    while t < MAX_TICK && tick_to_sqrt_price_x96(t + 1) <= sqrt_price_x96 {
        t += 1;
    }
    while t > MIN_TICK && tick_to_sqrt_price_x96(t) > sqrt_price_x96 {
        t -= 1;
    }
    t
}

/// Lossy U256 -> f64.
#[inline]
pub fn u256_to_f64(x: U256) -> f64 {
    let l = x.as_limbs();
    let p64: f64 = 18_446_744_073_709_551_616.0;
    (l[3] as f64) * (p64 * p64 * p64) + (l[2] as f64) * (p64 * p64) + (l[1] as f64) * p64 + (l[0] as f64)
}

/// Result of a multi-tick V3 swap walk.
#[derive(Clone, Copy, Debug, Default)]
pub struct MultiTickSwapResult {
    pub amount_out: U256,
    pub amount_in_consumed: U256,
    pub end_sqrt_price_x96: U256,
    pub end_liquidity: u128,
    pub end_tick: i32,
    pub ticks_crossed: u16,
    pub exhausted_hydrated_window: bool,
}

/// Walk initialized ticks exactly when `state.tick_count > 0`.
/// Falls back to single-tick math only when `state.tick_count == 0` (unhydrated legacy tests).
pub fn quote_multi_tick(
    state: &UniV3State,
    zero_for_one: bool,
    amount_in: U256,
) -> MultiTickSwapResult {
    if state.sqrt_price_x96.is_zero() || amount_in.is_zero() || state.fee_ppm >= PPM as u32 {
        return MultiTickSwapResult::default();
    }
    let n_ticks = (state.tick_count as usize).min(state.ticks.len());
    if n_ticks == 0 {
        let out = quote_single_tick_raw(state, zero_for_one, amount_in);
        return MultiTickSwapResult {
            amount_out: out,
            amount_in_consumed: if out.is_zero() { U256::ZERO } else { amount_in },
            end_sqrt_price_x96: state.sqrt_price_x96,
            end_liquidity: state.liquidity,
            end_tick: state.tick,
            ticks_crossed: 0,
            exhausted_hydrated_window: false,
        };
    }

    let fee_factor = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    if fee_factor <= 0.0 {
        return MultiTickSwapResult::default();
    }

    let mut sqrt_p = u256_to_f64(state.sqrt_price_x96);
    let mut liq = state.liquidity;
    let mut cur_tick = state.tick;
    let mut rem_in = u256_to_f64(amount_in);
    let mut total_out = 0.0f64;
    let mut ticks_crossed = 0u16;
    let mut exhausted = false;

    // Ticks in state.ticks[..n_ticks] are sorted ascending by tick.
    // Find initial cursor index in sorted ticks.
    if zero_for_one {
        // Price moves DOWN: cross initialized ticks <= cur_tick in descending order.
        // Find rightmost index with ticks[idx].tick <= cur_tick (or tick_sqrt <= sqrt_p).
        let mut idx_opt = state.ticks[..n_ticks]
            .iter()
            .rposition(|te| te.tick <= cur_tick);

        let mut steps = 0usize;
        while rem_in > 1e-9 && steps <= n_ticks {
            steps += 1;
            let Some(idx) = idx_opt else {
                // Reached the bottom edge of the hydrated tick window; NEVER extrapolate phantom liquidity!
                exhausted = true;
                break;
            };
            let te = state.ticks[idx];
            let sqrt_target = u256_to_f64(tick_to_sqrt_price_x96(te.tick));
            if sqrt_target <= 0.0 || !sqrt_target.is_finite() {
                exhausted = true;
                break;
            }

            if liq > 0 && sqrt_p > sqrt_target {
                let liq_f = liq as f64;
                // Max token0 net input to move from sqrt_p down to sqrt_target:
                // dx_net = L * (1/sqrt_target - 1/sqrt_p) * Q96
                let dx_net_max = liq_f * P96_F64 * (1.0 / sqrt_target - 1.0 / sqrt_p);
                let dx_gross_max = dx_net_max / fee_factor;

                if rem_in < dx_gross_max {
                    // Partial step inside this tick range -> done!
                    let dx_net = rem_in * fee_factor;
                    let sqrt_new = liq_f * sqrt_p / (liq_f + dx_net * sqrt_p / P96_F64);
                    if sqrt_new > 0.0 && sqrt_new < sqrt_p {
                        let dy = liq_f * (sqrt_p - sqrt_new) / P96_F64;
                        total_out += dy.max(0.0);
                        sqrt_p = sqrt_new;
                        cur_tick = sqrt_price_x96_to_tick(f64_to_u256(sqrt_p));
                    }
                    rem_in = 0.0;
                    break;
                } else {
                    // Consume entire range down to sqrt_target and cross the tick!
                    let dy = liq_f * (sqrt_p - sqrt_target) / P96_F64;
                    total_out += dy.max(0.0);
                    rem_in = (rem_in - dx_gross_max).max(0.0);
                    sqrt_p = sqrt_target;
                }
            } else {
                // Zero-liquidity gap or already at boundary: snap sqrt_p down to sqrt_target.
                if sqrt_target < sqrt_p {
                    sqrt_p = sqrt_target;
                }
            }

            // Cross tick downward: liquidity -= liquidityNet
            let next_liq = (liq as i128).saturating_sub(te.liquidity_net);
            liq = if next_liq > 0 { next_liq as u128 } else { 0 };
            cur_tick = te.tick - 1;
            ticks_crossed = ticks_crossed.saturating_add(1);
            idx_opt = idx.checked_sub(1);
        }
    } else {
        // Price moves UP: cross initialized ticks > cur_tick in ascending order.
        let mut idx = state.ticks[..n_ticks]
            .iter()
            .position(|te| te.tick > cur_tick)
            .unwrap_or(n_ticks);

        let mut steps = 0usize;
        while rem_in > 1e-9 && steps <= n_ticks {
            steps += 1;
            if idx >= n_ticks {
                // Reached top edge of hydrated tick window; NEVER extrapolate phantom liquidity!
                exhausted = true;
                break;
            }
            let te = state.ticks[idx];
            let sqrt_target = u256_to_f64(tick_to_sqrt_price_x96(te.tick));
            if sqrt_target <= 0.0 || !sqrt_target.is_finite() {
                exhausted = true;
                break;
            }

            if liq > 0 && sqrt_target > sqrt_p {
                let liq_f = liq as f64;
                // Max token1 net input to move from sqrt_p up to sqrt_target:
                // dy_net = L * (sqrt_target - sqrt_p) / Q96
                let dy_net_max = liq_f * (sqrt_target - sqrt_p) / P96_F64;
                let dy_gross_max = dy_net_max / fee_factor;

                if rem_in < dy_gross_max {
                    let dy_net = rem_in * fee_factor;
                    let sqrt_new = sqrt_p + dy_net * P96_F64 / liq_f;
                    if sqrt_new > sqrt_p {
                        let dx = liq_f * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_new);
                        total_out += dx.max(0.0);
                        sqrt_p = sqrt_new;
                        cur_tick = sqrt_price_x96_to_tick(f64_to_u256(sqrt_p));
                    }
                    rem_in = 0.0;
                    break;
                } else {
                    let dx = liq_f * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_target);
                    total_out += dx.max(0.0);
                    rem_in = (rem_in - dy_gross_max).max(0.0);
                    sqrt_p = sqrt_target;
                }
            } else if sqrt_target > sqrt_p {
                sqrt_p = sqrt_target;
            }

            // Cross tick upward: liquidity += liquidityNet
            let next_liq = (liq as i128).saturating_add(te.liquidity_net);
            liq = if next_liq > 0 { next_liq as u128 } else { 0 };
            cur_tick = te.tick;
            ticks_crossed = ticks_crossed.saturating_add(1);
            idx += 1;
        }
    }

    let consumed = (u256_to_f64(amount_in) - rem_in).max(0.0);
    MultiTickSwapResult {
        amount_out: if total_out > 0.0 { f64_to_u256(total_out) } else { U256::ZERO },
        amount_in_consumed: f64_to_u256(consumed),
        end_sqrt_price_x96: f64_to_u256(sqrt_p),
        end_liquidity: liq,
        end_tick: cur_tick,
        ticks_crossed,
        exhausted_hydrated_window: exhausted,
    }
}

fn quote_single_tick_raw(state: &UniV3State, zero_for_one: bool, amount_in: U256) -> U256 {
    if state.liquidity == 0 || state.sqrt_price_x96.is_zero() || amount_in.is_zero() || state.fee_ppm >= PPM as u32 {
        return U256::ZERO;
    }
    let sqrt_p = u256_to_f64(state.sqrt_price_x96);
    let liq = state.liquidity as f64;
    let fee_factor = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    let amt = u256_to_f64(amount_in) * fee_factor;

    let out = if zero_for_one {
        let sqrt_p_new = liq * sqrt_p / (liq + amt * sqrt_p / P96_F64);
        if sqrt_p_new <= 0.0 { return U256::ZERO; }
        liq * (sqrt_p - sqrt_p_new) / P96_F64
    } else {
        let sqrt_p_new = sqrt_p + amt * P96_F64 / liq;
        liq * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_p_new)
    };

    if out <= 0.0 { return U256::ZERO; }
    f64_to_u256(out)
}

/// Quote V3 exact-in swap. Automatically walks initialized ticks when `state.tick_count > 0`.
pub fn quote(state: &UniV3State, zero_for_one: bool, amount_in: U256) -> U256 {
    if state.tick_count > 0 {
        let res = quote_multi_tick(state, zero_for_one, amount_in);
        // If the swap exhausted all hydrated liquidity without consuming the full input,
        // return 0 so callers never treat an unfillable swap as executable at partial input!
        if res.exhausted_hydrated_window && res.amount_in_consumed < amount_in.saturating_mul(U256::from(99u64)) / U256::from(100u64) {
            return U256::ZERO;
        }
        res.amount_out
    } else {
        quote_single_tick_raw(state, zero_for_one, amount_in)
    }
}

/// Quote V3 exact-in swap with an explicit ERC-20 output token balance cap.
/// Returns `U256::ZERO` if the real pool balance cannot cover the quoted output.
pub fn quote_with_balance_cap(
    state: &UniV3State,
    zero_for_one: bool,
    amount_in: U256,
    max_token_out: Option<U256>,
) -> U256 {
    let out = quote(state, zero_for_one, amount_in);
    if out.is_zero() {
        return U256::ZERO;
    }
    match max_token_out {
        Some(cap) if cap.is_zero() => U256::ZERO,
        Some(cap) if out > cap => U256::ZERO,
        _ => out,
    }
}

/// Compute conservative maximum input raw units that stay within both:
/// 1) the hydrated tick window (if `tick_count > 0`), and
/// 2) the real ERC-20 output balance cap `max_token_out`.
pub fn max_input_for_output_cap(
    state: &UniV3State,
    zero_for_one: bool,
    max_token_out: U256,
) -> f64 {
    if max_token_out.is_zero() || state.sqrt_price_x96.is_zero() || state.fee_ppm >= PPM as u32 {
        return 0.0;
    }
    let fee_factor = (PPM - state.fee_ppm as u64) as f64 / PPM as f64;
    let out_cap = u256_to_f64(max_token_out);
    if !(out_cap > 0.0 && out_cap.is_finite()) {
        return 0.0;
    }

    // Upper bound from hydrated tick window (if available) by walking with huge input.
    let window_in = if state.tick_count > 0 {
        let res = quote_multi_tick(state, zero_for_one, U256::from(1u128 << 120));
        u256_to_f64(res.amount_in_consumed)
    } else {
        f64::INFINITY
    };

    // Upper bound from spot rate + output token balance cap.
    let rate = spot_rate(state, zero_for_one);
    if !(rate > 0.0 && rate.is_finite()) {
        return 0.0;
    }
    let bal_in = (out_cap / rate) * 1.05 / fee_factor.max(0.01);
    window_in.min(bal_in).max(0.0)
}

pub fn spot_rate(state: &UniV3State, zero_for_one: bool) -> f64 {
    if state.liquidity == 0 || state.sqrt_price_x96.is_zero() || state.fee_ppm >= PPM as u32 { return 0.0; }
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
    use crate::limits::MAX_TICKS_PER_POOL;
    use crate::types::TickEntry;

    #[test]
    fn v3_basic_quote() {
        let s = UniV3State {
            sqrt_price_x96: U256::from(624607383579466980352684u128),
            liquidity: 7884846926189727712,
            tick: -235027,
            fee_ppm: 500,
            tick_spacing: 10,
            tick_count: 0,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        };
        let out = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO, "V3 quote must be positive");
    }

    #[test]
    fn v3_zero_liquidity() {
        let s = UniV3State::default();
        assert_eq!(quote(&s, true, U256::from(1000u64)), U256::ZERO);
    }

    #[test]
    fn tick_math_matches_uniswap_v3_constants() {
        // tick 0 => exactly 2^96
        assert_eq!(tick_to_sqrt_price_x96(0), U256::from(1u128 << 96));
        assert_eq!(sqrt_price_x96_to_tick(U256::from(1u128 << 96)), 0);
        // MIN_TICK => 4295128739
        assert_eq!(tick_to_sqrt_price_x96(MIN_TICK), U256::from(4_295_128_739u128));
        // MAX_TICK => 1461446703485210103287273052203988822378723970342
        let max_expected = U256::from_str_radix("1461446703485210103287273052203988822378723970342", 10).unwrap();
        assert_eq!(tick_to_sqrt_price_x96(MAX_TICK), max_expected);
        // Round-trip at several negative and positive ticks
        for t in [-235_027, -1000, -1, 1, 1000, 200_000] {
            let sp = tick_to_sqrt_price_x96(t);
            assert_eq!(sqrt_price_x96_to_tick(sp), t, "roundtrip failed for tick {t}");
        }
    }

    #[test]
    fn multi_tick_walk_crosses_liquidity_cliff_and_caps_empty_window() {
        // Pool at tick 0 (price = 1.0) with concentrated position in [-100, 100] of L = 1e18
        // and a thin wider position in [-1000, 1000] of L = 1e16.
        let mut ticks = [TickEntry::default(); MAX_TICKS_PER_POOL];
        ticks[0] = TickEntry { tick: -1000, liquidity_net: 10_000_000_000_000_000i128 };
        ticks[1] = TickEntry { tick: -100, liquidity_net: 1_000_000_000_000_000_000i128 };
        ticks[2] = TickEntry { tick: 100, liquidity_net: -1_000_000_000_000_000_000i128 };
        ticks[3] = TickEntry { tick: 1000, liquidity_net: -10_000_000_000_000_000i128 };

        let active_l = 1_010_000_000_000_000_000u128;
        let state = UniV3State {
            sqrt_price_x96: tick_to_sqrt_price_x96(0),
            liquidity: active_l,
            tick: 0,
            fee_ppm: 500,
            tick_spacing: 10,
            tick_count: 4,
            ticks,
        };

        // Small swap stays inside [-100, 100] -> matches single-tick closely
        let small = U256::from(1_000_000_000_000_000u128); // 0.001 token
        let single_small = quote_single_tick_raw(&state, true, small);
        let multi_small = quote(&state, true, small);
        assert!(multi_small > U256::ZERO);
        let diff_bps = (u256_to_f64(single_small) - u256_to_f64(multi_small)).abs() / u256_to_f64(single_small) * 10_000.0;
        assert!(diff_bps < 1.0, "small trade should match single-tick: diff={diff_bps}bps");

        // Medium swap crosses tick -100 into the 100x thinner liquidity band -> MUCH less output than 1-tick illusion!
        let medium = U256::from(5_200_000_000_000_000u128); // ~0.0052 > ~0.0050 capacity of [-100, 0]
        let res_med = quote_multi_tick(&state, true, medium);
        let single_med = quote_single_tick_raw(&state, true, medium);
        assert!(res_med.ticks_crossed >= 1, "expected tick crossing");
        assert!(res_med.amount_out < single_med, "multi-tick must show worse slippage past cliff");

        // Huge swap exhausts all hydrated ticks -> quote() returns 0 (never extrapolates phantom liquidity!)
        let huge = U256::from(1_000_000_000_000_000_000u128);
        let res_huge = quote_multi_tick(&state, true, huge);
        assert!(res_huge.exhausted_hydrated_window);
        assert_eq!(quote(&state, true, huge), U256::ZERO);

        // Balance cap enforcement
        assert_eq!(
            quote_with_balance_cap(&state, true, small, Some(multi_small - U256::from(1u64))),
            U256::ZERO
        );
        assert_eq!(
            quote_with_balance_cap(&state, true, small, Some(multi_small + U256::from(1u64))),
            multi_small
        );
    }
}
