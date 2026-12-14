//! Exact, zero-allocation Ekubo Core concentrated-liquidity math (Q64.128 sqrt ratios,
//! 1.000001 tick base, Q0.64 swap fees, multi-tick traversal).

use crate::limits::MAX_TICKS_PER_POOL;
use crate::types::{EkuboState, TickEntry};
use crate::venues::univ3::{mul_div, mul_div_up, narrow};
use alloy_primitives::{Address, B256, U256, aliases::U512, keccak256, uint};
use alloy_sol_types::SolValue;

pub const MIN_TICK: i32 = -88_727_200;
pub const MAX_TICK: i32 = 88_727_200;
pub const Q128: U256 = U256::from_limbs([0, 0, 1, 0]);
pub const Q64: U256 = U256::from_limbs([0, 1, 0, 0]);

/// Ekubo pool id = keccak256(abi.encode(token0, token1, config)).
pub fn pool_id(token0: Address, token1: Address, config: B256) -> B256 {
    assert!(token0 < token1, "Ekubo tokens must be sorted");
    keccak256((token0, token1, config).abi_encode())
}

/// Exact sqrt(1.000001^tick) in Q64.128 fixed point (2^128 = 1.0).
pub fn tick_to_sqrt_ratio_x128(tick: i32) -> U256 {
    let t = tick.clamp(MIN_TICK, MAX_TICK);
    let abs = t.unsigned_abs();
    let mut ratio: U256 = if abs & 0x1 != 0 {
        uint!(0xfffff79c8499329c7cbb2510d893283b_U256)
    } else {
        Q128
    };
    macro_rules! step {
        ($bit:expr, $c:expr) => {
            if abs & $bit != 0 {
                ratio = narrow((U512::from(ratio) * U512::from($c)) >> 128).unwrap_or(U256::ZERO);
            }
        };
    }
    step!(0x2, uint!(0xffffef390978c398134b4ff3764fe410_U256));
    step!(0x4, uint!(0xffffde72140b00a354bd3dc828e976c9_U256));
    step!(0x8, uint!(0xffffbce42c7be6c998ad6318193c0b18_U256));
    step!(0x10, uint!(0xffff79c86a8f6150a32d9778eceef97c_U256));
    step!(0x20, uint!(0xfffef3911b7cff24ba1b3dbb5f8f5974_U256));
    step!(0x40, uint!(0xfffde72350725cc4ea8feece3b5f13c8_U256));
    step!(0x80, uint!(0xfffbce4b06c196e9247ac87695d53c60_U256));
    step!(0x100, uint!(0xfff79ca7a4d1bf1ee8556cea23cdbaa5_U256));
    step!(0x200, uint!(0xffef3995a5b6a6267530f207142a5764_U256));
    step!(0x400, uint!(0xffde7444b28145508125d10077ba83b8_U256));
    step!(0x800, uint!(0xffbceceeb791747f10df216f2e53ec57_U256));
    step!(0x1000, uint!(0xff79eb706b9a64c6431d76e63531e929_U256));
    step!(0x2000, uint!(0xfef41d1a5f2ae3a20676bec6f7f9459a_U256));
    step!(0x4000, uint!(0xfde95287d26d81bea159c37073122c73_U256));
    step!(0x8000, uint!(0xfbd701c7cbc4c8a6bb81efd232d1e4e7_U256));
    step!(0x10000, uint!(0xf7bf5211c72f5185f372aeb1d48f937e_U256));
    step!(0x20000, uint!(0xefc2bf59df33ecc28125cf78ec4f167f_U256));
    step!(0x40000, uint!(0xe08d35706200796273f0b3a981d90cfd_U256));
    step!(0x80000, uint!(0xc4f76b68947482dc198a48a54348c4ed_U256));
    step!(0x100000, uint!(0x978bcb9894317807e5fa4498eee7c0fa_U256));
    step!(0x200000, uint!(0x59b63684b86e9f486ec54727371ba6ca_U256));
    step!(0x400000, uint!(0x1f703399d88f6aa83a28b22d4a1f56e3_U256));
    step!(0x800000, uint!(0x3dc5dac7376e20fc8679758d1bcdcfc_U256));
    step!(0x1000000, uint!(0xee7e32d61fdb0a5e622b820f681d0_U256));
    step!(0x2000000, uint!(0xde2ee4bc381afa7089aa84bb66_U256));
    step!(0x4000000, uint!(0xc0d55d4d7152c25fb139_U256));
    if t > 0 {
        if ratio.is_zero() {
            return U256::MAX;
        }
        let num = U512::from(1u8) << 256;
        narrow(num / U512::from(ratio)).unwrap_or(U256::MAX)
    } else {
        ratio
    }
}

/// Greatest tick in [MIN_TICK, MAX_TICK] with tick_to_sqrt_ratio_x128(tick) <= sqrt_ratio_x128.
pub fn sqrt_ratio_x128_to_tick(sqrt_ratio_x128: U256) -> i32 {
    if sqrt_ratio_x128 <= tick_to_sqrt_ratio_x128(MIN_TICK) {
        return MIN_TICK;
    }
    if sqrt_ratio_x128 >= tick_to_sqrt_ratio_x128(MAX_TICK) {
        return MAX_TICK;
    }
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK);
    for _ in 0..30 {
        if lo >= hi {
            break;
        }
        let mid = lo + (hi - lo + 1) / 2;
        if tick_to_sqrt_ratio_x128(mid) <= sqrt_ratio_x128 {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

#[inline]
fn amount0_delta(mut sa: U256, mut sb: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    if sa > sb {
        core::mem::swap(&mut sa, &mut sb);
    }
    if sa.is_zero() || sb.is_zero() || liquidity == 0 {
        return Some(U256::ZERO);
    }
    let diff = sb - sa;
    let num = U512::from(liquidity) * U512::from(diff);
    let num_q: U512 = num << 128;
    let denom = U512::from(sa) * U512::from(sb);
    if denom.is_zero() {
        return None;
    }
    let q = if round_up {
        let (q0, r0) = (num_q / denom, num_q % denom);
        if r0.is_zero() { q0 } else { q0 + U512::from(1u8) }
    } else {
        num_q / denom
    };
    narrow(q)
}

#[inline]
fn amount1_delta(mut sa: U256, mut sb: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    if sa > sb {
        core::mem::swap(&mut sa, &mut sb);
    }
    if liquidity == 0 {
        return Some(U256::ZERO);
    }
    let num = U512::from(liquidity) * U512::from(sb - sa);
    let q = if round_up {
        let mask: U512 = (U512::from(1u8) << 128) - U512::from(1u8);
        let rem_bits: U512 = num & mask;
        (num >> 128) + if rem_bits.is_zero() { U512::ZERO } else { U512::from(1u8) }
    } else {
        num >> 128
    };
    narrow(q)
}

#[inline]
fn next_sqrt_from_input(sqrt_p: U256, liquidity: u128, amount_in: U256, zero_for_one: bool) -> Option<U256> {
    if sqrt_p.is_zero() || liquidity == 0 {
        return None;
    }
    if amount_in.is_zero() {
        return Some(sqrt_p);
    }
    if zero_for_one {
        let lq: U512 = U512::from(liquidity) << 128;
        let prod = U512::from(amount_in) * U512::from(sqrt_p);
        let denom = lq.checked_add(prod)?;
        let num = lq.checked_mul(U512::from(sqrt_p))?;
        let (q, r) = (num / denom, num % denom);
        narrow(if r.is_zero() { q } else { q + U512::from(1u8) })
    } else {
        let delta = narrow((U512::from(amount_in) << 128) / U512::from(liquidity))?;
        sqrt_p.checked_add(delta)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EkuboSwapResult {
    pub amount_out: U256,
    pub sqrt_ratio_x128: U256,
    pub liquidity: u128,
    pub tick: i32,
}

/// Exact multi-tick swap simulation for Ekubo Core.
pub fn swap_exact_in(s: &EkuboState, zero_for_one: bool, amount_in: U256) -> EkuboSwapResult {
    let mut sqrt_p = s.sqrt_ratio_x128;
    let mut liq = s.liquidity;
    let mut tick = s.tick;
    let mut remaining = amount_in;
    let mut total_out = U256::ZERO;

    if sqrt_p.is_zero() || remaining.is_zero() || s.fee_x64 == u64::MAX {
        return EkuboSwapResult { amount_out: U256::ZERO, sqrt_ratio_x128: sqrt_p, liquidity: liq, tick };
    }

    let tc = (s.tick_count as usize).min(MAX_TICKS_PER_POOL);
    let ticks: &[TickEntry] = &s.ticks[..tc];
    let fee_comp = Q64 - U256::from(s.fee_x64);
    let min_sqrt = tick_to_sqrt_ratio_x128(MIN_TICK);
    let max_sqrt = tick_to_sqrt_ratio_x128(MAX_TICK);

    let mut cur_idx: Option<usize> = if zero_for_one {
        let pos = ticks.partition_point(|e| e.tick <= tick);
        pos.checked_sub(1)
    } else {
        let pos = ticks.partition_point(|e| e.tick <= tick);
        if pos < tc { Some(pos) } else { None }
    };

    for _ in 0..(MAX_TICKS_PER_POOL + 2) {
        if remaining.is_zero() {
            break;
        }
        let (target_tick, target_sqrt, has_tick) = match cur_idx {
            Some(idx) => {
                let tt = ticks[idx].tick;
                (tt, tick_to_sqrt_ratio_x128(tt), true)
            }
            None => {
                if zero_for_one {
                    (MIN_TICK, min_sqrt, false)
                } else {
                    (MAX_TICK, max_sqrt, false)
                }
            }
        };

        if liq > 0 {
            let rem_less_fee = mul_div(remaining, fee_comp, Q64).unwrap_or(U256::ZERO);
            let max_in_to_target = if zero_for_one {
                amount0_delta(target_sqrt, sqrt_p, liq, true)
            } else {
                amount1_delta(sqrt_p, target_sqrt, liq, true)
            };

            let reach_target = match max_in_to_target {
                Some(m) => rem_less_fee >= m,
                None => false,
            };

            if reach_target {
                let amt_in_net = max_in_to_target.unwrap();
                let amt_in_gross = mul_div_up(amt_in_net, Q64, fee_comp).unwrap_or(remaining).min(remaining);
                let amt_out = if zero_for_one {
                    amount1_delta(target_sqrt, sqrt_p, liq, false).unwrap_or(U256::ZERO)
                } else {
                    amount0_delta(sqrt_p, target_sqrt, liq, false).unwrap_or(U256::ZERO)
                };
                remaining = remaining.saturating_sub(amt_in_gross);
                total_out = total_out.saturating_add(amt_out);
                sqrt_p = target_sqrt;
            } else {
                let Some(next_s) = next_sqrt_from_input(sqrt_p, liq, rem_less_fee, zero_for_one) else {
                    break;
                };
                let next_s = if zero_for_one { next_s.max(target_sqrt) } else { next_s.min(target_sqrt) };
                let amt_out = if zero_for_one {
                    amount1_delta(next_s, sqrt_p, liq, false).unwrap_or(U256::ZERO)
                } else {
                    amount0_delta(sqrt_p, next_s, liq, false).unwrap_or(U256::ZERO)
                };
                total_out = total_out.saturating_add(amt_out);
                sqrt_p = next_s;
                tick = sqrt_ratio_x128_to_tick(sqrt_p);
                break;
            }
        } else {
            sqrt_p = target_sqrt;
        }

        if !has_tick {
            tick = target_tick;
            break;
        }
        let idx = cur_idx.unwrap();
        let net = ticks[idx].liquidity_net;
        if zero_for_one {
            liq = if net >= 0 { liq.saturating_sub(net as u128) } else { liq.saturating_add(net.unsigned_abs()) };
            tick = target_tick.saturating_sub(1);
            cur_idx = idx.checked_sub(1);
        } else {
            liq = if net >= 0 { liq.saturating_add(net as u128) } else { liq.saturating_sub(net.unsigned_abs()) };
            tick = target_tick;
            cur_idx = if idx + 1 < tc { Some(idx + 1) } else { None };
        }
    }

    EkuboSwapResult { amount_out: total_out, sqrt_ratio_x128: sqrt_p, liquidity: liq, tick }
}

#[inline]
pub fn quote(s: &EkuboState, zero_for_one: bool, amount_in: U256) -> U256 {
    swap_exact_in(s, zero_for_one, amount_in).amount_out
}

#[inline]
pub fn spot_rate(s: &EkuboState, zero_for_one: bool) -> f64 {
    if s.liquidity == 0 || s.sqrt_ratio_x128.is_zero() {
        return 0.0;
    }
    let p128 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0_f64;
    let sp = f64::from(s.sqrt_ratio_x128) / p128;
    if !(sp > 0.0) || !sp.is_finite() {
        return 0.0;
    }
    let price = sp * sp;
    let fee = (s.fee_x64 as f64) / 18_446_744_073_709_551_616.0_f64;
    let gamma = (1.0 - fee).max(0.0);
    if zero_for_one { price * gamma } else { gamma / price }
}

#[inline]
pub fn apply(s: &mut EkuboState, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    let r = swap_exact_in(s, zero_for_one, amount_in);
    debug_assert!(amount_out <= r.amount_out, "Ekubo applied output exceeds exact quote");
    s.sqrt_ratio_x128 = r.sqrt_ratio_x128;
    s.liquidity = r.liquidity;
    s.tick = r.tick;
}
