//! Built-in fast venue math: exact integer math for UniV2 / ERC4626, closed-form f64 math for the
//! concentrated-liquidity, Curve and Balancer venues (single active range, no tick crossing).
//! Exact per-venue math from the venues lane plugs in through [`VenueMath`] without touching the search.

use super::{DEAD_EDGE_COST, VenueMath};
use crate::graph::Edge;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;

const P64: f64 = 18_446_744_073_709_551_616.0;
const P96: f64 = 79_228_162_514_264_337_593_543_950_336.0;
const E18: f64 = 1.0e18;
const DEAD: f64 = 1.0e9;
const PPM: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct FastVenueMath;

/// Lossy but monotone U256 -> f64.
#[inline]
pub fn u256_to_f64(x: U256) -> f64 {
    let l = x.as_limbs();
    (l[3] as f64) * (P64 * P64 * P64) + (l[2] as f64) * (P64 * P64) + (l[1] as f64) * P64 + (l[0] as f64)
}

/// Floor of a non-negative f64 as U256 (saturating, NaN -> 0).
#[inline]
pub fn f64_to_u256(x: f64) -> U256 {
    if !(x >= 1.0) {
        return U256::ZERO;
    }
    if x >= P64 * P64 * P64 * P64 {
        return U256::MAX;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let mant = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
    let shift = exp - 52;
    if shift >= 0 { U256::from(mant) << (shift as usize) } else { U256::from(mant >> ((-shift) as u32)) }
}

#[inline]
fn u128_sat(x: U256) -> u128 {
    x.saturating_to::<u128>()
}

#[inline]
fn v2_out_f64(s: &UniV2State, zfo: bool, x: f64) -> f64 {
    let (rin, rout) = if zfo { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
    if rin == 0 || rout == 0 || s.fee_ppm as u64 >= PPM || !(x > 0.0) {
        return 0.0;
    }
    let in_fee = x * ((PPM - s.fee_ppm as u64) as f64);
    let den = (rin as f64) * (PPM as f64) + in_fee;
    in_fee * (rout as f64) / den
}

#[inline]
fn v2_out(s: &UniV2State, zfo: bool, amount_in: U256) -> U256 {
    f64_to_u256(v2_out_f64(s, zfo, u256_to_f64(amount_in)))
}

const POW10_U128: [u128; 25] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
    100_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000,
];

#[inline]
fn erc4626_out_f64(s: &Erc4626State, zfo: bool, x: f64) -> f64 {
    if !(x > 0.0) || (zfo && !s.can_deposit()) || (!zfo && !s.can_redeem()) {
        return 0.0;
    }
    let d = s.decimals_offset();
    let idx = d as usize;
    let off = if idx < POW10_U128.len() { POW10_U128[idx] as f64 } else { 10f64.powi(d as i32) };
    let supply = u256_to_f64(s.total_supply) + off;
    let assets = u256_to_f64(s.total_assets) + 1.0;
    if zfo { x * supply / assets } else { x * assets / supply }
}

#[inline]
fn erc4626_out(s: &Erc4626State, zfo: bool, amount_in: U256) -> U256 {
    f64_to_u256(erc4626_out_f64(s, zfo, u256_to_f64(amount_in)))
}

/// Concentrated-liquidity single-range quote (numerically stable closed form).
#[inline]
fn cl_out(sqrt_x96: U256, liquidity: u128, fee_ppm: u32, zfo: bool, x: f64) -> f64 {
    let l = liquidity as f64;
    let s = u256_to_f64(sqrt_x96) / P96;
    if l <= 0.0 || !(s > 0.0) {
        return 0.0;
    }
    let xe = x * (1.0 - fee_ppm as f64 / PPM as f64);
    if zfo { xe * s * s / (1.0 + xe * s / l) } else { xe / (s * s + s * xe / l) }
}

#[inline]
fn cl_new_sqrt(sqrt_x96: U256, liquidity: u128, fee_ppm: u32, zfo: bool, x: f64) -> U256 {
    let l = liquidity as f64;
    let s = u256_to_f64(sqrt_x96) / P96;
    if l <= 0.0 || !(s > 0.0) {
        return sqrt_x96;
    }
    let xe = x * (1.0 - fee_ppm as f64 / PPM as f64);
    let s2 = if zfo { s / (1.0 + xe * s / l) } else { s + xe / l };
    f64_to_u256(s2 * P96)
}

fn stable_d(xp: &[f64; MAX_CURVE_COINS], n: usize, ann: f64) -> f64 {
    assert!(n >= 2 && n <= MAX_CURVE_COINS);
    let mut s = 0.0;
    for k in 0..n {
        s += xp[k];
    }
    if s <= 0.0 {
        return 0.0;
    }
    let nf = n as f64;
    let mut d = s;
    for _ in 0..MAX_NEWTON_ITERS {
        let mut dp = d;
        for k in 0..n {
            dp = dp * d / (xp[k] * nf);
        }
        let prev = d;
        d = (ann * s + dp * nf) * d / ((ann - 1.0) * d + (nf + 1.0) * dp);
        if (d - prev).abs() <= 1.0e-10 * d {
            break;
        }
    }
    d
}

fn stable_y(xp: &[f64; MAX_CURVE_COINS], n: usize, ann: f64, d: f64, i: usize, j: usize, x_new: f64) -> f64 {
    assert!(i != j && i < n && j < n);
    let nf = n as f64;
    let mut c = d;
    let mut s = 0.0;
    for k in 0..n {
        if k == j {
            continue;
        }
        let xk = if k == i { x_new } else { xp[k] };
        s += xk;
        c = c * d / (xk * nf);
    }
    c = c * d / (ann * nf);
    let b = s + d / ann;
    let mut y = d;
    for _ in 0..MAX_NEWTON_ITERS {
        let prev = y;
        y = (y * y + c) / (2.0 * y + b - d);
        if (y - prev).abs() <= 1.0e-10 * y {
            break;
        }
    }
    y
}

/// Stable-swap quote on scaled balances. `fee` is a fraction; `rates` are 1e18-scaled multipliers.
fn stable_out(
    bal: &[U256; MAX_CURVE_COINS],
    rates: &[U256; MAX_CURVE_COINS],
    n: usize,
    a_real: f64,
    fee: f64,
    i: usize,
    j: usize,
    x: f64,
) -> f64 {
    if n < 2 || n > MAX_CURVE_COINS || i >= n || j >= n || i == j {
        return 0.0;
    }
    let mut xp = [0.0f64; MAX_CURVE_COINS];
    for k in 0..n {
        xp[k] = u256_to_f64(bal[k]) * u256_to_f64(rates[k]) / E18;
        if xp[k] <= 0.0 {
            return 0.0;
        }
    }
    let ri = u256_to_f64(rates[i]);
    let rj = u256_to_f64(rates[j]);
    if ri <= 0.0 || rj <= 0.0 || !(a_real > 0.0) {
        return 0.0;
    }
    let ann = a_real * n as f64;
    let d = stable_d(&xp, n, ann);
    let y = stable_y(&xp, n, ann, d, i, j, xp[i] + x * ri / E18);
    let dy_xp = xp[j] - y;
    if dy_xp <= 0.0 {
        return 0.0;
    }
    dy_xp * E18 / rj * (1.0 - fee)
}

/// f64 quote for every venue that is not exact-integer; also the base of finite-difference spot rates.
pub fn quote_f64(pool: &PoolEntry, edge: &Edge, x: f64) -> f64 {
    let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
    match &pool.data {
        PoolData::UniV3(s) => cl_out(s.sqrt_price_x96, s.liquidity, s.fee_ppm, edge.zero_for_one, x),
        PoolData::UniV4(s) => cl_out(s.sqrt_price_x96, s.liquidity, s.effective_fee_ppm(), edge.zero_for_one, x),
        PoolData::CurveStable(c) => {
            let a = u256_to_f64(c.amp) / (c.amp_precision.max(1) as f64);
            stable_out(&c.balances, &c.rates, c.n_coins as usize, a, c.fee_1e10 as f64 / 1.0e10, i, j, x)
        }
        PoolData::CurveCrypto(c) => {
            // Constant-product on price-scaled balances (cheap approximation of the crypto invariant).
            let n = c.n_coins as usize;
            if n < 2 || n > MAX_CURVE_COINS || i >= n || j >= n || i == j {
                return 0.0;
            }
            let sc = |k: usize| u256_to_f64(c.precisions[k]) * u256_to_f64(c.price_scales[k]) / E18;
            let (si, sj) = (sc(i), sc(j));
            let (bi, bj) = (u256_to_f64(c.balances[i]) * si, u256_to_f64(c.balances[j]) * sj);
            if bi <= 0.0 || bj <= 0.0 || si <= 0.0 || sj <= 0.0 {
                return 0.0;
            }
            let dx = x * si;
            bj * dx / (bi + dx) / sj * (1.0 - c.fee_1e10 as f64 / 1.0e10)
        }
        PoolData::BalancerV2(b) => {
            let n = b.n_tokens as usize;
            if n < 2 || n > MAX_CURVE_COINS || i >= n || j >= n || i == j {
                return 0.0;
            }
            let fee = u256_to_f64(b.swap_fee) / E18;
            if b.is_stable {
                let a = u256_to_f64(b.amp) / 1000.0;
                stable_out(&b.balances, &b.scaling_factors, n, a, fee, i, j, x)
            } else {
                let (bi, bo) = (u256_to_f64(b.balances[i]), u256_to_f64(b.balances[j]));
                let (wi, wo) = (u256_to_f64(b.weights[i]), u256_to_f64(b.weights[j]));
                if bi <= 0.0 || bo <= 0.0 || wi <= 0.0 || wo <= 0.0 {
                    return 0.0;
                }
                let xe = x * (1.0 - fee);
                let y = xe / (bi + xe);
                -bo * ((wi / wo) * (-y).ln_1p()).exp_m1()
            }
        }
        PoolData::UniV2(s) => v2_out_f64(s, edge.zero_for_one, x),
        PoolData::RingV2(s) => {
            let out = v2_out_f64(&s.v2, edge.zero_for_one, x);
            let backing = if edge.zero_for_one { s.backing1 } else { s.backing0 };
            if out > backing as f64 { 0.0 } else { out }
        }
        PoolData::Erc4626(s) => erc4626_out_f64(s, edge.zero_for_one, x),
        PoolData::LitePsm(s) => u256_to_f64(crate::venues::psm::quote(s, edge.zero_for_one, f64_to_u256(x))),
    }
}

impl VenueMath for FastVenueMath {
    fn quote(&self, pool: &PoolEntry, edge: &Edge, amount_in: U256) -> U256 {
        if amount_in.is_zero() || !pool.active {
            return U256::ZERO;
        }
        match &pool.data {
            PoolData::UniV2(s) => v2_out(s, edge.zero_for_one, amount_in),
            PoolData::RingV2(s) => crate::venues::ring::quote(s, edge.zero_for_one, amount_in),
            PoolData::Erc4626(s) => erc4626_out(s, edge.zero_for_one, amount_in),
            PoolData::LitePsm(s) => crate::venues::psm::quote(s, edge.zero_for_one, amount_in),
            _ => f64_to_u256(quote_f64(pool, edge, u256_to_f64(amount_in))),
        }
    }

    fn apply(&self, pool: &mut PoolEntry, edge: &Edge, amount_in: U256, amount_out: U256) {
        let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
        match &mut pool.data {
            PoolData::UniV2(s) => {
                let (din, dout) = (u128_sat(amount_in), u128_sat(amount_out));
                if edge.zero_for_one {
                    s.reserve0 = s.reserve0.saturating_add(din);
                    s.reserve1 = s.reserve1.saturating_sub(dout);
                } else {
                    s.reserve1 = s.reserve1.saturating_add(din);
                    s.reserve0 = s.reserve0.saturating_sub(dout);
                }
            }
            PoolData::RingV2(s) => {
                // Reserves and backing move the same way (wrap in, unwrap out).
                let (din, dout) = (u128_sat(amount_in), u128_sat(amount_out));
                if edge.zero_for_one {
                    s.v2.reserve0 = s.v2.reserve0.saturating_add(din);
                    s.v2.reserve1 = s.v2.reserve1.saturating_sub(dout);
                    s.backing0 = s.backing0.saturating_add(din);
                    s.backing1 = s.backing1.saturating_sub(dout);
                } else {
                    s.v2.reserve1 = s.v2.reserve1.saturating_add(din);
                    s.v2.reserve0 = s.v2.reserve0.saturating_sub(dout);
                    s.backing1 = s.backing1.saturating_add(din);
                    s.backing0 = s.backing0.saturating_sub(dout);
                }
            }
            PoolData::UniV3(s) => {
                s.sqrt_price_x96 =
                    cl_new_sqrt(s.sqrt_price_x96, s.liquidity, s.fee_ppm, edge.zero_for_one, u256_to_f64(amount_in));
            }
            PoolData::UniV4(s) => {
                s.sqrt_price_x96 =
                    cl_new_sqrt(s.sqrt_price_x96, s.liquidity, s.effective_fee_ppm(), edge.zero_for_one, u256_to_f64(amount_in));
            }
            PoolData::CurveStable(c) => {
                assert!(i < MAX_CURVE_COINS && j < MAX_CURVE_COINS);
                c.balances[i] = c.balances[i].saturating_add(amount_in);
                c.balances[j] = c.balances[j].saturating_sub(amount_out);
            }
            PoolData::CurveCrypto(c) => {
                assert!(i < MAX_CURVE_COINS && j < MAX_CURVE_COINS);
                c.balances[i] = c.balances[i].saturating_add(amount_in);
                c.balances[j] = c.balances[j].saturating_sub(amount_out);
            }
            PoolData::BalancerV2(b) => {
                assert!(i < MAX_CURVE_COINS && j < MAX_CURVE_COINS);
                b.balances[i] = b.balances[i].saturating_add(amount_in);
                b.balances[j] = b.balances[j].saturating_sub(amount_out);
            }
            PoolData::LitePsm(s) => {
                // Same balance moves as venues::psm::apply, saturating instead of asserting.
                if edge.zero_for_one {
                    s.dai_balance = s.dai_balance.saturating_sub(u128_sat(amount_out));
                    s.gem_balance = s.gem_balance.saturating_add(u128_sat(amount_in));
                } else {
                    s.gem_balance = s.gem_balance.saturating_sub(u128_sat(amount_out));
                    s.dai_balance = s.dai_balance.saturating_add(u128_sat(crate::venues::psm::buy_gem_dai_cost(s, amount_out)));
                }
            }
            PoolData::Erc4626(s) => {
                if edge.zero_for_one {
                    s.total_assets = s.total_assets.saturating_add(amount_in);
                    s.total_supply = s.total_supply.saturating_add(amount_out);
                } else {
                    s.total_assets = s.total_assets.saturating_sub(amount_out);
                    s.total_supply = s.total_supply.saturating_sub(amount_in);
                }
            }
        }
    }

    fn spot_neg_log_rate(&self, pool: &PoolEntry, edge: &Edge) -> f64 {
        if !pool.active {
            return DEAD;
        }
        let rate = match &pool.data {
            PoolData::LitePsm(s) => crate::venues::psm::spot_rate(s, edge.zero_for_one),
            PoolData::UniV2(s) => {
                let (rin, rout) = if edge.zero_for_one { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                if rin == 0 || rout == 0 {
                    return DEAD;
                }
                (rout as f64 / rin as f64) * (1.0 - s.fee_ppm as f64 / PPM as f64)
            }
            PoolData::RingV2(r) => {
                let s = &r.v2;
                let (rin, rout) = if edge.zero_for_one { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                if rin == 0 || rout == 0 || !crate::venues::ring::tradable(r, edge.zero_for_one) {
                    return DEAD;
                }
                (rout as f64 / rin as f64) * (1.0 - s.fee_ppm as f64 / PPM as f64)
            }
            PoolData::UniV3(s) => cl_spot(s.sqrt_price_x96, s.liquidity, s.fee_ppm, edge.zero_for_one),
            PoolData::UniV4(s) => cl_spot(s.sqrt_price_x96, s.liquidity, s.effective_fee_ppm(), edge.zero_for_one),
            PoolData::Erc4626(s) => {
                if (edge.zero_for_one && !s.can_deposit()) || (!edge.zero_for_one && !s.can_redeem()) {
                    return DEAD;
                }
                let off = 10f64.powi(s.decimals_offset() as i32);
                let supply = u256_to_f64(s.total_supply) + off;
                let assets = u256_to_f64(s.total_assets) + 1.0;
                if s.total_assets.is_zero() && s.total_supply.is_zero() {
                    return DEAD;
                }
                if edge.zero_for_one { supply / assets } else { assets / supply }
            }
            PoolData::CurveStable(c) => {
                let i = edge.coin_i as usize;
                if i >= MAX_CURVE_COINS {
                    return DEAD;
                }
                let b = u256_to_f64(c.balances[i]);
                if b <= 0.0 {
                    return DEAD;
                }
                let dx = b * 1.0e-7;
                quote_f64(pool, edge, dx) / dx
            }
            PoolData::CurveCrypto(c) => {
                let i = edge.coin_i as usize;
                if i >= MAX_CURVE_COINS {
                    return DEAD;
                }
                let b = u256_to_f64(c.balances[i]);
                if b <= 0.0 {
                    return DEAD;
                }
                let dx = b * 1.0e-7;
                quote_f64(pool, edge, dx) / dx
            }
            PoolData::BalancerV2(c) => {
                let i = edge.coin_i as usize;
                if i >= MAX_CURVE_COINS {
                    return DEAD;
                }
                let b = u256_to_f64(c.balances[i]);
                if b <= 0.0 {
                    return DEAD;
                }
                let dx = b * 1.0e-7;
                quote_f64(pool, edge, dx) / dx
            }
        };
        if rate > 0.0 && rate.is_finite() {
            let c = -rate.ln();
            if c < DEAD_EDGE_COST { c } else { DEAD }
        } else {
            DEAD
        }
    }
}

#[inline]
fn cl_spot(sqrt_x96: U256, liquidity: u128, fee_ppm: u32, zfo: bool) -> f64 {
    let s = u256_to_f64(sqrt_x96) / P96;
    if liquidity == 0 || !(s > 0.0) {
        return 0.0;
    }
    let p = s * s;
    (if zfo { p } else { 1.0 / p }) * (1.0 - fee_ppm as f64 / PPM as f64)
}
