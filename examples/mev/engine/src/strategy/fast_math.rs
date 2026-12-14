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
    if (l[2] | l[3]) == 0 {
        if l[1] == 0 {
            return l[0] as f64;
        }
        return (l[1] as f64) * P64 + (l[0] as f64);
    }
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
pub(super) fn v2_out_f64(s: &UniV2State, zfo: bool, x: f64) -> f64 {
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
    let cap = if zfo { s.max_deposit } else { s.max_redeem };
    if cap != U256::MAX && x > u256_to_f64(cap) {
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
    let cap = if zfo { s.max_deposit } else { s.max_redeem };
    if amount_in > cap {
        return U256::ZERO;
    }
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
    let nf = n as f64;
    let mut s = 0.0;
    let mut inv_xp_n = [0.0f64; MAX_CURVE_COINS];
    for k in 0..n {
        s += xp[k];
        inv_xp_n[k] = 1.0 / (xp[k] * nf);
    }
    if s <= 0.0 {
        return 0.0;
    }
    let ann_s = ann * s;
    let ann_m1 = ann - 1.0;
    let nf_p1 = nf + 1.0;
    let mut d = s;
    for _ in 0..MAX_NEWTON_ITERS {
        let mut dp = d;
        for k in 0..n {
            dp = dp * d * inv_xp_n[k];
        }
        let prev = d;
        d = (ann_s + dp * nf) * d / (ann_m1 * d + nf_p1 * dp);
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
    let b_minus_d = s + d / ann - d;
    let mut y = d;
    for _ in 0..MAX_NEWTON_ITERS {
        let prev = y;
        y = (y * y + c) / (2.0 * y + b_minus_d);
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
    if n < 2 || n > MAX_CURVE_COINS || i >= n || j >= n || i == j || !(a_real > 0.0) {
        return 0.0;
    }
    let mut xp = [0.0f64; MAX_CURVE_COINS];
    let mut ri = 0.0f64;
    let mut rj = 0.0f64;
    for k in 0..n {
        let rk = u256_to_f64(rates[k]);
        if k == i {
            ri = rk;
        } else if k == j {
            rj = rk;
        }
        xp[k] = u256_to_f64(bal[k]) * rk / E18;
        if xp[k] <= 0.0 {
            return 0.0;
        }
    }
    if ri <= 0.0 || rj <= 0.0 {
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
                if wi == wo {
                    bo * y
                } else {
                    -bo * ((wi / wo) * (-y).ln_1p()).exp_m1()
                }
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
        PoolData::FluidDex(s) => u256_to_f64(crate::venues::fluid::quote(s, edge.zero_for_one, f64_to_u256(x))),
        PoolData::Ekubo(s) => u256_to_f64(crate::venues::ekubo::quote(s, edge.zero_for_one, f64_to_u256(x))),
        PoolData::BalancerV3(s) => u256_to_f64(crate::venues::balancer_v3::quote(s, i, j, f64_to_u256(x))),
        PoolData::MaverickV2(s) => u256_to_f64(crate::venues::maverick_v2::quote(s, edge.zero_for_one, f64_to_u256(x))),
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
            PoolData::FluidDex(s) => crate::venues::fluid::quote(s, edge.zero_for_one, amount_in),
            PoolData::Ekubo(s) => crate::venues::ekubo::quote(s, edge.zero_for_one, amount_in),
            PoolData::BalancerV3(s) => crate::venues::balancer_v3::quote(s, edge.coin_i as usize, edge.coin_j as usize, amount_in),
            PoolData::MaverickV2(s) => crate::venues::maverick_v2::quote(s, edge.zero_for_one, amount_in),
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
                    if s.max_deposit != U256::MAX {
                        s.max_deposit = s.max_deposit.saturating_sub(amount_in);
                    }
                } else {
                    s.total_assets = s.total_assets.saturating_sub(amount_out);
                    s.total_supply = s.total_supply.saturating_sub(amount_in);
                    if s.max_redeem != U256::MAX {
                        s.max_redeem = s.max_redeem.saturating_sub(amount_in);
                    }
                }
            }
            PoolData::FluidDex(s) => crate::venues::fluid::apply(s, edge.zero_for_one, amount_in, amount_out),
            PoolData::Ekubo(s) => crate::venues::ekubo::apply(s, edge.zero_for_one, amount_in, amount_out),
            PoolData::BalancerV3(s) => crate::venues::balancer_v3::apply(s, i, j, amount_in, amount_out),
            PoolData::MaverickV2(s) => crate::venues::maverick_v2::apply(s, edge.zero_for_one, amount_in, amount_out),
        }
    }

    fn spot_neg_log_rate(&self, pool: &PoolEntry, edge: &Edge) -> f64 {
        if !pool.active {
            return DEAD;
        }
        let rate = match &pool.data {
            PoolData::LitePsm(s) => crate::venues::psm::spot_rate(s, edge.zero_for_one),
            PoolData::FluidDex(s) => crate::venues::fluid::spot_rate(s, edge.zero_for_one),
            PoolData::Ekubo(s) => crate::venues::ekubo::spot_rate(s, edge.zero_for_one),
            PoolData::BalancerV3(s) => crate::venues::balancer_v3::spot_rate(s, edge.coin_i as usize, edge.coin_j as usize),
            PoolData::MaverickV2(s) => crate::venues::maverick_v2::spot_rate(s, edge.zero_for_one),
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

/// ln(1.0001): sqrt(1.0001^tick) = exp(tick * LN_1P0001 / 2).
const LN_1P0001: f64 = 9.999500033330834e-5;

#[inline]
fn sqrt_at_tick_f64(tick: i32) -> f64 {
    (tick as f64 * (0.5 * LN_1P0001)).exp()
}

/// f64 mirror of the exact tick-walking exact-in swap (venues::univ3::swap_exact_in): walks the initialized ticks
/// of a concentrated-liquidity pool and returns the output amount. Relative error vs the exact integer swap is
/// ~1e-12; used for every search / sizing probe, while accepted trades are always re-quoted and applied exactly.
pub fn cl_walk_out_f64(
    sqrt_x96: U256,
    liquidity: u128,
    tick: i32,
    fee_ppm: u32,
    ticks: &[TickEntry],
    zfo: bool,
    x: f64,
) -> f64 {
    let n = ticks.len();
    let gamma = 1.0 - fee_ppm as f64 / PPM as f64;
    let mut s = u256_to_f64(sqrt_x96) / P96;
    if !(s > 0.0) || !(gamma > 0.0) || !(x > 0.0) {
        return 0.0;
    }
    if n == 0 {
        let l = liquidity as f64;
        if !(l > 0.0) {
            return 0.0;
        }
        if zfo {
            if MIN_SQRT_F > s {
                return 0.0;
            }
            let need = l * (1.0 / MIN_SQRT_F - 1.0 / s) / gamma;
            if x >= need {
                return l * (s - MIN_SQRT_F);
            }
            let xe = x * gamma;
            return xe * s * s / (1.0 + xe * s / l);
        } else {
            if MAX_SQRT_F < s {
                return 0.0;
            }
            let need = l * (MAX_SQRT_F - s) / gamma;
            if x >= need {
                return l * (1.0 / s - 1.0 / MAX_SQRT_F);
            }
            let xe = x * gamma;
            return xe / (s * s + s * xe / l);
        }
    }
    let mut liq = liquidity;
    let first_gt = ticks.partition_point(|t| t.tick <= tick);
    let mut cursor: isize = if zfo { first_gt as isize - 1 } else { first_gt as isize };
    let mut rem = x;
    let mut out = 0.0f64;
    for _ in 0..(n + 3) {
        let (tn, init) = if zfo {
            if cursor >= 0 { (ticks[cursor as usize].tick, true) } else { (MIN_TICK_F, false) }
        } else if (cursor as usize) < n {
            (ticks[cursor as usize].tick, true)
        } else {
            (MAX_TICK_F, false)
        };
        let tn = tn.clamp(MIN_TICK_F, MAX_TICK_F);
        let mut st = if init { sqrt_at_tick_f64(tn) } else if zfo { MIN_SQRT_F } else { MAX_SQRT_F };
        // A stale tick on the wrong side of the price would run the step backwards (exact code stops there).
        if zfo && st > s {
            if st > s * (1.0 + 1.0e-12) {
                break;
            }
            st = s;
        } else if !zfo && st < s {
            if st < s * (1.0 - 1.0e-12) {
                break;
            }
            st = s;
        }
        let l = liq as f64;
        if zfo {
            let need = l * (1.0 / st - 1.0 / s) / gamma;
            if rem >= need {
                out += l * (s - st);
                rem -= need;
            } else {
                let xe = rem * gamma;
                out += xe * s * s / (1.0 + xe * s / l);
                break;
            }
        } else {
            let need = l * (st - s) / gamma;
            if rem >= need {
                out += l * (1.0 / s - 1.0 / st);
                rem -= need;
            } else {
                let xe = rem * gamma;
                out += xe / (s * s + s * xe / l);
                break;
            }
        }
        s = st;
        if !init {
            break;
        }
        let net = ticks[cursor as usize].liquidity_net;
        let signed = if zfo {
            match net.checked_neg() {
                Some(d) => d,
                None => break,
            }
        } else {
            net
        };
        let next = if signed >= 0 {
            liq.checked_add(signed as u128)
        } else {
            liq.checked_sub(signed.unsigned_abs())
        };
        match next {
            Some(v) => liq = v,
            None => break,
        }
        cursor += if zfo { -1 } else { 1 };
        if !(rem > 0.0) {
            break;
        }
    }
    out
}

/// f64 tick-walking exact-in swap that also returns the post-swap `(sqrt_price_x96, liquidity, tick)` so
/// search-time multi-cycle re-optimization can advance CL state without running exact integer swaps.
pub fn cl_walk_state_f64(
    sqrt_x96: U256,
    liquidity: u128,
    tick: i32,
    fee_ppm: u32,
    ticks: &[TickEntry],
    zfo: bool,
    x: f64,
) -> (f64, U256, u128, i32) {
    let n = ticks.len();
    let gamma = 1.0 - fee_ppm as f64 / PPM as f64;
    let mut s = u256_to_f64(sqrt_x96) / P96;
    if !(s > 0.0) || !(gamma > 0.0) || !(x > 0.0) {
        return (0.0, sqrt_x96, liquidity, tick);
    }
    let mut liq = liquidity;
    let mut cur_tick = tick;
    let first_gt = ticks.partition_point(|t| t.tick <= tick);
    let mut cursor: isize = if zfo { first_gt as isize - 1 } else { first_gt as isize };
    let mut rem = x;
    let mut out = 0.0f64;
    for _ in 0..(n + 3) {
        let (tn, init) = if zfo {
            if cursor >= 0 { (ticks[cursor as usize].tick, true) } else { (MIN_TICK_F, false) }
        } else if (cursor as usize) < n {
            (ticks[cursor as usize].tick, true)
        } else {
            (MAX_TICK_F, false)
        };
        let tn = tn.clamp(MIN_TICK_F, MAX_TICK_F);
        let mut st = if init { sqrt_at_tick_f64(tn) } else if zfo { MIN_SQRT_F } else { MAX_SQRT_F };
        if zfo && st > s {
            if st > s * (1.0 + 1.0e-12) {
                break;
            }
            st = s;
        } else if !zfo && st < s {
            if st < s * (1.0 - 1.0e-12) {
                break;
            }
            st = s;
        }
        let l = liq as f64;
        if zfo {
            let need = l * (1.0 / st - 1.0 / s) / gamma;
            if rem >= need {
                out += l * (s - st);
                rem -= need;
            } else {
                let xe = rem * gamma;
                let denom = 1.0 + xe * s / l;
                out += xe * s * s / denom;
                s /= denom;
                let est = (2.0 * s.ln() / LN_1P0001).floor() as i32;
                cur_tick = est.clamp(tn, cur_tick.max(tn));
                break;
            }
        } else {
            let need = l * (st - s) / gamma;
            if rem >= need {
                out += l * (1.0 / s - 1.0 / st);
                rem -= need;
            } else {
                let xe = rem * gamma;
                out += xe / (s * s + s * xe / l);
                s += xe / l;
                let est = (2.0 * s.ln() / LN_1P0001).floor() as i32;
                let hi = tn.saturating_sub(1).max(MIN_TICK_F);
                cur_tick = est.clamp(cur_tick.min(hi), hi);
                break;
            }
        }
        s = st;
        if !init {
            cur_tick = tn;
            break;
        }
        let net = ticks[cursor as usize].liquidity_net;
        let signed = if zfo {
            match net.checked_neg() {
                Some(d) => d,
                None => break,
            }
        } else {
            net
        };
        let next = if signed >= 0 {
            liq.checked_add(signed as u128)
        } else {
            liq.checked_sub(signed.unsigned_abs())
        };
        match next {
            Some(v) => liq = v,
            None => break,
        }
        cur_tick = if zfo { tn.saturating_sub(1).max(MIN_TICK_F) } else { tn };
        cursor += if zfo { -1 } else { 1 };
        if !(rem > 0.0) {
            break;
        }
    }
    (out, f64_to_u256(s * P96), liq, cur_tick)
}

const MIN_TICK_F: i32 = -887_272;
const MAX_TICK_F: i32 = 887_272;
const MIN_SQRT_F: f64 = 5.421214631044935e-20;
const MAX_SQRT_F: f64 = 1.8446050711097758e+19;

#[inline]
pub(super) fn view_ticks(t: &[TickEntry; MAX_TICKS_PER_POOL], count: u16) -> &[TickEntry] {
    &t[..(count as usize).min(MAX_TICKS_PER_POOL)]
}

/// Search/sizing math: tick-walking f64 quotes for UniV3/UniV4 (the dominant cost of exact quoting), the wrapped
/// exact math for every other venue; apply and spot rates always delegate to the wrapped math.
pub struct HybridMath<'a, M: VenueMath>(pub &'a M);

/// Fast UniV2 exact-in quote directly from mutable reserves without constructing a `PoolEntry`.
#[inline]
pub fn v2_out_reserves(reserve0: u128, reserve1: u128, fee_ppm: u32, zfo: bool, amount_in: U256) -> U256 {
    let (rin, rout) = if zfo { (reserve0, reserve1) } else { (reserve1, reserve0) };
    if rin == 0 || rout == 0 || fee_ppm as u64 >= PPM || amount_in.is_zero() {
        return U256::ZERO;
    }
    let x = u256_to_f64(amount_in);
    let in_fee = x * ((PPM - fee_ppm as u64) as f64);
    let den = (rin as f64) * (PPM as f64) + in_fee;
    f64_to_u256(in_fee * (rout as f64) / den)
}

impl<M: VenueMath> VenueMath for HybridMath<'_, M> {
    #[inline]
    fn quote(&self, pool: &PoolEntry, edge: &Edge, amount_in: U256) -> U256 {
        match &pool.data {
            PoolData::UniV3(s) => {
                if amount_in.is_zero() || !pool.active {
                    return U256::ZERO;
                }
                f64_to_u256(cl_walk_out_f64(
                    s.sqrt_price_x96,
                    s.liquidity,
                    s.tick,
                    s.fee_ppm,
                    view_ticks(&s.ticks, s.tick_count),
                    edge.zero_for_one,
                    u256_to_f64(amount_in),
                ))
            }
            PoolData::UniV4(s) => {
                if amount_in.is_zero() || !pool.active {
                    return U256::ZERO;
                }
                f64_to_u256(cl_walk_out_f64(
                    s.sqrt_price_x96,
                    s.liquidity,
                    s.tick,
                    s.effective_fee_ppm(),
                    view_ticks(&s.ticks, s.tick_count),
                    edge.zero_for_one,
                    u256_to_f64(amount_in),
                ))
            }
            _ => self.0.quote(pool, edge, amount_in),
        }
    }

    #[inline]
    fn apply(&self, pool: &mut PoolEntry, edge: &Edge, amount_in: U256, amount_out: U256) {
        let safe_out = match &pool.data {
            PoolData::UniV3(_) | PoolData::UniV4(_) => amount_out.min(self.0.quote(pool, edge, amount_in)),
            _ => amount_out,
        };
        self.0.apply(pool, edge, amount_in, safe_out)
    }

    #[inline]
    fn spot_neg_log_rate(&self, pool: &PoolEntry, edge: &Edge) -> f64 {
        self.0.spot_neg_log_rate(pool, edge)
    }
}

#[cfg(test)]
mod hybrid_tests {
    use super::*;
    use crate::venues::univ3::{PoolView, get_sqrt_ratio_at_tick, swap_exact_in};

    /// The f64 tick walk tracks the exact integer swap across several initialized ticks, both directions.
    #[test]
    fn cl_walk_matches_exact_swap_across_ticks() {
        let ticks = [
            TickEntry { tick: -600, liquidity_net: 4_000_000_000_000_000_000 },
            TickEntry { tick: -120, liquidity_net: 2_500_000_000_000_000_000 },
            TickEntry { tick: -20, liquidity_net: -1_500_000_000_000_000_000 },
            TickEntry { tick: 60, liquidity_net: 3_000_000_000_000_000_000 },
            TickEntry { tick: 300, liquidity_net: -2_000_000_000_000_000_000 },
            TickEntry { tick: 900, liquidity_net: -6_000_000_000_000_000_000 },
        ];
        let cur_tick = 10;
        let sqrt = get_sqrt_ratio_at_tick(cur_tick) + U256::from(12_345_678u64);
        let liquidity = 5_000_000_000_000_000_000u128;
        let v = PoolView { sqrt_price_x96: sqrt, liquidity, tick: cur_tick, fee_ppm: 500, ticks: &ticks };
        for zfo in [true, false] {
            for exp in [12u32, 14, 16, 17, 18, 19, 20, 21] {
                let amt = U256::from(10u64).pow(U256::from(exp));
                let exact_res = swap_exact_in(&v, zfo, amt);
                let exact = u256_to_f64(exact_res.amount_out);
                let fast = cl_walk_out_f64(sqrt, liquidity, cur_tick, 500, &ticks, zfo, u256_to_f64(amt));
                let (fast_s, sq_s, liq_s, tk_s) =
                    cl_walk_state_f64(sqrt, liquidity, cur_tick, 500, &ticks, zfo, u256_to_f64(amt));
                assert_eq!(liq_s, exact_res.liquidity, "zfo={zfo} amt=1e{exp}: liquidity mismatch");
                assert!((tk_s - exact_res.tick).abs() <= 1, "zfo={zfo} amt=1e{exp}: tick mismatch {tk_s} vs {}", exact_res.tick);
                let sq_exact = u256_to_f64(exact_res.sqrt_price_x96);
                let sq_fast = u256_to_f64(sq_s);
                assert!(
                    (sq_exact - sq_fast).abs() <= 1e-9 * sq_exact.max(1.0) + 2.0,
                    "zfo={zfo} amt=1e{exp}: sqrt mismatch {sq_fast} vs {sq_exact}"
                );
                assert!(
                    (exact - fast_s).abs() <= 1e-9 * exact.max(1.0) + 2.0,
                    "zfo={zfo} amt=1e{exp}: state out mismatch exact={exact} fast_s={fast_s}"
                );
                assert!(
                    (exact - fast).abs() <= 1e-9 * exact.max(1.0) + 2.0,
                    "zfo={zfo} amt=1e{exp}: exact={exact} fast={fast}"
                );
            }
        }
    }
}

