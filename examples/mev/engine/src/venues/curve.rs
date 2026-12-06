//! Curve StableSwap, Curve CryptoSwap / Tricrypto, Balancer V2 (weighted + stable) and ERC-4626 math.
//!
//! StableSwap (and Balancer stable) use exact integer Newton iterations (bounded by
//! [ MAX_NEWTON_ITERS ]) that mirror the Vyper / Solidity reference implementations step by step.
//! CryptoSwap, Balancer weighted pools use f64 Newton / expm1 solvers with a conservative haircut
//! (the executor measures real balance deltas, so these quotes only rank and size routes).
//! No heap allocation anywhere: all state lives in fixed arrays.

use super::univ3::{mul_div, mul_div_up};
use crate::limits::{MAX_CURVE_COINS, MAX_NEWTON_ITERS};
use crate::types::{BalancerV2State, CurveCryptoState, CurveStableState, Erc4626State};
use alloy_primitives::U256;

const E18: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const E10: u64 = 10_000_000_000;
/// Curve CryptoSwap A multiplier: A() = A_whitepaper * N^N * 10_000.
const CRYPTO_A_MULTIPLIER: f64 = 10_000.0;
/// Relative haircut applied to every f64-solved quote so rounding can never overstate output.
const F64_HAIRCUT: f64 = 1e-9;

#[inline]
fn u(v: u64) -> U256 {
    U256::from(v)
}

/// Solves the StableSwap invariant D for balances xp (scaled to a common precision).
/// ann = A * n (in the same A-precision as a_prec). None if Newton fails to converge.
pub fn stable_get_d(xp: &[U256; MAX_CURVE_COINS], n: usize, ann: U256, a_prec: U256) -> Option<U256> {
    assert!((2..=MAX_CURVE_COINS).contains(&n));
    let mut s = U256::ZERO;
    for x in xp.iter().take(n) {
        s += *x;
    }
    if s.is_zero() {
        return Some(U256::ZERO);
    }
    let nn = u(n as u64);
    let mut d = s;
    for _ in 0..MAX_NEWTON_ITERS {
        let mut d_p = d;
        for x in xp.iter().take(n) {
            if x.is_zero() {
                return None;
            }
            d_p = mul_div(d_p, d, *x * nn)?;
        }
        let d_prev = d;
        let num = (ann * s / a_prec + d_p * nn) * d;
        let den = (ann.saturating_sub(a_prec)) * d / a_prec + (nn + u(1)) * d_p;
        if den.is_zero() {
            return None;
        }
        d = num / den;
        let diff = if d > d_prev { d - d_prev } else { d_prev - d };
        if diff <= u(1) {
            return Some(d);
        }
    }
    None
}

/// Solves for the new balance of coin j given coin i's new balance x (Curve get_y).
pub fn stable_get_y(i: usize, j: usize, x: U256, xp: &[U256; MAX_CURVE_COINS], n: usize, d: U256, ann: U256, a_prec: U256) -> Option<U256> {
    assert!(i != j && i < n && j < n && n <= MAX_CURVE_COINS);
    let nn = u(n as u64);
    let mut c = d;
    let mut s = U256::ZERO;
    for k in 0..n {
        if k == j {
            continue;
        }
        let xk = if k == i { x } else { xp[k] };
        if xk.is_zero() {
            return None;
        }
        s += xk;
        c = mul_div(c, d, xk * nn)?;
    }
    c = mul_div(c * d, a_prec, ann * nn)?;
    let b = s + d * a_prec / ann;
    let mut y = d;
    for _ in 0..MAX_NEWTON_ITERS {
        let y_prev = y;
        let den = (u(2) * y + b).checked_sub(d)?;
        y = (y * y + c) / den;
        let diff = if y > y_prev { y - y_prev } else { y_prev - y };
        if diff <= u(1) {
            return Some(y);
        }
    }
    None
}

/// Output of a StableSwap swap: tokens out in raw units and the fee taken (in coin j raw units).
#[derive(Clone, Copy, Debug)]
pub struct StableQuote {
    pub amount_out: U256,
    pub fee_raw: U256,
}

pub fn stable_quote(s: &CurveStableState, i: usize, j: usize, dx: U256) -> StableQuote {
    let zero = StableQuote { amount_out: U256::ZERO, fee_raw: U256::ZERO };
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || i == j || dx.is_zero() {
        return zero;
    }
    let a_prec = u(s.amp_precision.max(1));
    let ann = s.amp * u(n as u64);
    if ann.is_zero() {
        return zero;
    }
    let mut xp = [U256::ZERO; MAX_CURVE_COINS];
    for k in 0..n {
        if s.rates[k].is_zero() {
            return zero;
        }
        xp[k] = s.balances[k] * s.rates[k] / E18;
    }
    let Some(d) = stable_get_d(&xp, n, ann, a_prec) else { return zero };
    let x = xp[i] + dx * s.rates[i] / E18;
    let Some(y) = stable_get_y(i, j, x, &xp, n, d, ann, a_prec) else { return zero };
    let Some(dy) = xp[j].checked_sub(y).and_then(|v| v.checked_sub(u(1))) else { return zero };
    let fee = dy * u(s.fee_1e10) / u(E10);
    let out_xp = dy - fee;
    StableQuote { amount_out: out_xp * E18 / s.rates[j], fee_raw: fee * E18 / s.rates[j] }
}

pub fn stable_apply(s: &mut CurveStableState, i: usize, j: usize, dx: U256, dy: U256) {
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    assert!(i < n && j < n && i != j, "bad coin index");
    // Re-derive the fee so half of it (the admin cut) leaves the tracked balance like on chain.
    let fee_half = stable_quote(s, i, j, dx).fee_raw / u(2);
    s.balances[i] += dx;
    let leave = dy + fee_half;
    s.balances[j] = s.balances[j].saturating_sub(leave);
}

/// Marginal rate (out/in raw, after fee) from a small probe trade (balance_i / 1e7, at least 1000 units).
pub fn stable_spot_rate(s: &CurveStableState, i: usize, j: usize) -> f64 {
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n {
        return 0.0;
    }
    let probe = (s.balances[i] / u(10_000_000)).max(u(1000));
    let q = stable_quote(s, i, j, probe);
    if q.amount_out.is_zero() {
        return 0.0;
    }
    f64::from(q.amount_out) / f64::from(probe)
}

// ------------------------------------------------------------------------------------------------
// CryptoSwap / Tricrypto (f64 Newton on the invariant, D tracked in the state)
// ------------------------------------------------------------------------------------------------

/// A_whitepaper = A() / (A_MULTIPLIER * N^N), the A of K = A K0 gamma^2 / (gamma + 1 - K0)^2.
#[inline]
fn crypto_a_eff(amp: U256, n: usize) -> f64 {
    f64::from(amp) / (CRYPTO_A_MULTIPLIER * (n as f64).powi(n as i32))
}

fn crypto_xp(s: &CurveCryptoState, n: usize) -> Option<[f64; MAX_CURVE_COINS]> {
    let mut xp = [0.0f64; MAX_CURVE_COINS];
    for k in 0..n {
        let v = mul_div(s.balances[k] * s.precisions[k], s.price_scales[k], E18)?;
        xp[k] = f64::from(v);
    }
    Some(xp)
}

/// Invariant residual with D normalised to 1: F = K S + P - K - (1/N)^N.
fn crypto_f(x: &[f64; MAX_CURVE_COINS], n: usize, a_eff: f64, g: f64) -> f64 {
    let mut p = 1.0f64;
    let mut sum = 0.0f64;
    for v in x.iter().take(n) {
        p *= *v;
        sum += *v;
    }
    let nf = n as f64;
    let k0 = nf.powi(n as i32) * p;
    let g1k0 = g + 1.0 - k0;
    let k = a_eff * k0 * g * g / (g1k0 * g1k0);
    k * sum + p - k - (1.0 / nf).powi(n as i32)
}

/// Solves D for the xp balances by bisection on the (monotone) residual: 64 iterations.
fn crypto_solve_d(xp: &[f64; MAX_CURVE_COINS], n: usize, a_eff: f64, g: f64) -> f64 {
    let mut sum = 0.0;
    for v in xp.iter().take(n) {
        sum += *v;
    }
    let (mut lo, mut hi) = (sum * 0.01, sum * 1.5);
    let mut x = [0.0f64; MAX_CURVE_COINS];
    for _ in 0..MAX_NEWTON_ITERS + 64 {
        let mid = 0.5 * (lo + hi);
        for k in 0..n {
            x[k] = xp[k] / mid;
        }
        // For D too small relative to the balances the residual is positive; flip direction on sign.
        let f = crypto_f(&x, n, a_eff, g);
        if f > 0.0 { lo = mid } else { hi = mid }
    }
    0.5 * (lo + hi)
}

pub fn crypto_quote(s: &CurveCryptoState, i: usize, j: usize, dx: U256) -> U256 {
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || i == j || dx.is_zero() || s.d.is_zero() || s.gamma.is_zero() {
        return U256::ZERO;
    }
    let Some(xp) = crypto_xp(s, n) else { return U256::ZERO };
    let a_eff = crypto_a_eff(s.amp, n);
    let g = f64::from(s.gamma) / 1e18;
    let d = f64::from(s.d);
    let Some(dx_xp) = mul_div(dx * s.precisions[i], s.price_scales[i], E18) else { return U256::ZERO };
    let mut x = [0.0f64; MAX_CURVE_COINS];
    for k in 0..n {
        x[k] = xp[k] / d;
    }
    x[i] += f64::from(dx_xp) / d;
    // F is increasing in y = x_j and F(y_old) > 0 after coin i grew: bracket the root below y_old by
    // halving, then bisect (bounded, monotone, immune to the invariant's extreme local curvature).
    let y_old = xp[j] / d;
    let mut hi = y_old;
    let mut lo = y_old * 0.5;
    let mut bracketed = false;
    for _ in 0..MAX_NEWTON_ITERS {
        x[j] = lo;
        if crypto_f(&x, n, a_eff, g) < 0.0 {
            bracketed = true;
            break;
        }
        hi = lo;
        lo *= 0.5;
    }
    x[j] = hi;
    if !bracketed || crypto_f(&x, n, a_eff, g) < 0.0 {
        return U256::ZERO;
    }
    for _ in 0..MAX_NEWTON_ITERS {
        let mid = 0.5 * (lo + hi);
        x[j] = mid;
        if crypto_f(&x, n, a_eff, g) < 0.0 { lo = mid } else { hi = mid }
    }
    // Round against the trader by the f64 noise floor of the invariant residual.
    let y = hi + 2e-13;
    if !(y > 0.0) || y >= y_old {
        return U256::ZERO;
    }
    let dy_xp = (y_old - y) * d;
    // Back to raw coin-j units: / (price_scale_j * precision_j / 1e18).
    let scale = f64::from(s.price_scales[j]) / 1e18 * f64::from(s.precisions[j]);
    let mut dy = dy_xp / scale;
    dy *= 1.0 - s.fee_1e10 as f64 / E10 as f64;
    dy *= 1.0 - F64_HAIRCUT;
    f64_to_u256(dy)
}

pub fn crypto_apply(s: &mut CurveCryptoState, i: usize, j: usize, dx: U256, dy: U256) {
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    assert!(i < n && j < n && i != j, "bad coin index");
    s.balances[i] += dx;
    s.balances[j] = s.balances[j].saturating_sub(dy);
    // Fees accrue to the pool: re-solve D from the new balances.
    if let (Some(xp), true) = (crypto_xp(s, n), !s.gamma.is_zero()) {
        let a_eff = crypto_a_eff(s.amp, n);
        let g = f64::from(s.gamma) / 1e18;
        let d = crypto_solve_d(&xp, n, a_eff, g);
        if d.is_finite() && d > 0.0 {
            s.d = f64_to_u256(d);
        }
    }
}

pub fn crypto_spot_rate(s: &CurveCryptoState, i: usize, j: usize) -> f64 {
    let n = (s.n_coins as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || s.balances[i].is_zero() {
        return 0.0;
    }
    let probe = (s.balances[i] / u(10_000_000)).max(u(1000));
    let out = crypto_quote(s, i, j, probe);
    if out.is_zero() {
        return 0.0;
    }
    f64::from(out) / f64::from(probe)
}

#[inline]
fn f64_to_u256(v: f64) -> U256 {
    if !(v > 0.0) || !v.is_finite() {
        return U256::ZERO;
    }
    if v >= 3.4e38 {
        return U256::from(u128::MAX);
    }
    U256::from(v as u128)
}

// ------------------------------------------------------------------------------------------------
// Balancer V2
// ------------------------------------------------------------------------------------------------

/// Balancer swap fee is a 1e18 fraction charged on the amount in.
#[inline]
fn bal_fee_f64(s: &BalancerV2State) -> f64 {
    f64::from(s.swap_fee) / 1e18
}

pub fn balancer_quote(s: &BalancerV2State, i: usize, j: usize, amount_in: U256) -> U256 {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || i == j || amount_in.is_zero() || s.balances[i].is_zero() || s.balances[j].is_zero() {
        return U256::ZERO;
    }
    let fee = s.swap_fee.min(E18);
    let in_eff = amount_in - mul_div_up(amount_in, fee, E18).unwrap_or(amount_in);
    if s.is_stable {
        balancer_stable_out(s, n, i, j, in_eff)
    } else {
        balancer_weighted_out(s, i, j, in_eff)
    }
}

fn balancer_weighted_out(s: &BalancerV2State, i: usize, j: usize, in_eff: U256) -> U256 {
    if s.weights[i].is_zero() || s.weights[j].is_zero() {
        return U256::ZERO;
    }
    let p = f64::from(s.weights[i]) / f64::from(s.weights[j]);
    let bi = f64::from(s.balances[i]);
    let bo = f64::from(s.balances[j]);
    // out = Bo * (1 - (Bi / (Bi + x))^p) = -Bo * expm1(-p * ln(1 + x / Bi)): exact near x -> 0.
    let r = f64::from(in_eff) / bi;
    // Balancer's fixed-point powUp is off by up to 1e-14 (absolute) on the power; round against the trader.
    let out = bo * (-(-p * r.ln_1p()).exp_m1() - 1.2e-14).max(0.0);
    // Balancer caps a swap at 30% of the out balance for weighted pools and rounds down.
    let out = out * (1.0 - F64_HAIRCUT);
    f64_to_u256(out.min(bo * 0.999_999))
}

fn balancer_stable_out(s: &BalancerV2State, n: usize, i: usize, j: usize, in_eff: U256) -> U256 {
    // amp is A * 1000 (AMP_PRECISION); invariant identical to Curve with A_PRECISION = 1000.
    let a_prec = u(1000);
    let ann = s.amp * u(n as u64);
    if ann.is_zero() {
        return U256::ZERO;
    }
    let mut xp = [U256::ZERO; MAX_CURVE_COINS];
    for k in 0..n {
        if s.scaling_factors[k].is_zero() {
            return U256::ZERO;
        }
        xp[k] = s.balances[k] * s.scaling_factors[k];
    }
    let Some(d) = stable_get_d(&xp, n, ann, a_prec) else { return U256::ZERO };
    let x = xp[i] + in_eff * s.scaling_factors[i];
    let Some(y) = stable_get_y(i, j, x, &xp, n, d, ann, a_prec) else { return U256::ZERO };
    let Some(dy) = xp[j].checked_sub(y).and_then(|v| v.checked_sub(u(1))) else { return U256::ZERO };
    dy / s.scaling_factors[j]
}

pub fn balancer_apply(s: &mut BalancerV2State, i: usize, j: usize, amount_in: U256, amount_out: U256) {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    assert!(i < n && j < n && i != j, "bad token index");
    s.balances[i] += amount_in;
    s.balances[j] = s.balances[j].saturating_sub(amount_out);
}

pub fn balancer_spot_rate(s: &BalancerV2State, i: usize, j: usize) -> f64 {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || s.balances[i].is_zero() || s.balances[j].is_zero() {
        return 0.0;
    }
    let gamma = 1.0 - bal_fee_f64(s);
    if !s.is_stable {
        if s.weights[i].is_zero() || s.weights[j].is_zero() {
            return 0.0;
        }
        let wi = f64::from(s.weights[i]);
        let wo = f64::from(s.weights[j]);
        return gamma * (f64::from(s.balances[j]) / wo) / (f64::from(s.balances[i]) / wi);
    }
    let probe = (s.balances[i] / u(10_000_000)).max(u(1000));
    let out = balancer_quote(s, i, j, probe);
    if out.is_zero() {
        return 0.0;
    }
    f64::from(out) / f64::from(probe)
}

// ------------------------------------------------------------------------------------------------
// ERC-4626
// ------------------------------------------------------------------------------------------------

#[inline]
fn offset_pow(s: &Erc4626State) -> U256 {
    let off = s.decimals_offset();
    assert!(off <= 30, "virtual offset too large");
    U256::from(10u64).pow(U256::from(off))
}

/// convertToShares (floor): assets * (totalSupply + 10^offset) / (totalAssets + 1).
pub fn erc4626_convert_to_shares(s: &Erc4626State, assets: U256) -> U256 {
    if !s.can_deposit() { return U256::ZERO; }
    mul_div(assets, s.total_supply + offset_pow(s), s.total_assets + u(1)).unwrap_or(U256::ZERO)
}

/// convertToAssets (floor): shares * (totalAssets + 1) / (totalSupply + 10^offset).
pub fn erc4626_convert_to_assets(s: &Erc4626State, shares: U256) -> U256 {
    if !s.can_redeem() { return U256::ZERO; }
    mul_div(shares, s.total_assets + u(1), s.total_supply + offset_pow(s)).unwrap_or(U256::ZERO)
}

/// zero_for_one: deposit assets for shares; otherwise redeem shares for assets.
pub fn erc4626_quote(s: &Erc4626State, zero_for_one: bool, amount_in: U256) -> U256 {
    if zero_for_one { erc4626_convert_to_shares(s, amount_in) } else { erc4626_convert_to_assets(s, amount_in) }
}

pub fn erc4626_apply(s: &mut Erc4626State, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    if zero_for_one {
        s.total_assets += amount_in;
        s.total_supply += amount_out;
    } else {
        s.total_supply = s.total_supply.saturating_sub(amount_in);
        s.total_assets = s.total_assets.saturating_sub(amount_out);
    }
}

pub fn erc4626_spot_rate(s: &Erc4626State, zero_for_one: bool) -> f64 {
    if (zero_for_one && !s.can_deposit()) || (!zero_for_one && !s.can_redeem()) { return 0.0; }
    let ta = f64::from(s.total_assets + u(1));
    let ts = f64::from(s.total_supply + offset_pow(s));
    if zero_for_one { ts / ta } else { ta / ts }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TokenId;

    fn pool3(a: u64, bal: [u128; 3]) -> CurveStableState {
        // 3pool-like: DAI (18), USDC (6), USDT (6); A = 2000 (A_PRECISION 1), fee 4 bps.
        let mut s = CurveStableState { n_coins: 3, amp: u(a), amp_precision: 1, fee_1e10: 4_000_000, flags: 0, ..Default::default() };
        let decs = [18u32, 6, 6];
        for k in 0..3 {
            s.coins[k] = TokenId(k as u16);
            s.balances[k] = U256::from(bal[k]);
            s.rates[k] = U256::from(10u64).pow(U256::from(36 - decs[k]));
        }
        s
    }


    /// Curve 3pool at mainnet block 26_570_000 (balances, A, fee read on chain; get_dy via eth_call).
    #[test]
    fn stable_matches_mainnet_3pool_get_dy() {
        let s = pool3_chain();
        let cases: [(usize, usize, u128, u128); 5] = [
            (1, 0, 1000 * 10u128.pow(6), 999_840_582_844_834_521_291),
            (0, 1, 250_000 * 10u128.pow(18), 249_961_600_424),
            (2, 1, 5_000_000 * 10u128.pow(6), 4_992_990_941_979),
            (1, 2, 30_000_000 * 10u128.pow(6), 30_007_437_470_701),
            (0, 2, 1_000_000 * 10u128.pow(18), 1_000_803_812_018),
        ];
        for (i, j, dx, dy) in cases {
            let q = stable_quote(&s, i, j, U256::from(dx));
            // Pools differ in whether the fee is rounded in xp or in raw units: never above chain, within 1 wei.
            let chain = U256::from(dy);
            assert!(q.amount_out <= chain && chain - q.amount_out <= u(1), "i={i} j={j} dx={dx}: ours {} chain {chain}", q.amount_out);
        }
    }

    fn pool3_chain() -> CurveStableState {
        let mut s = CurveStableState { n_coins: 3, amp: u(4000), amp_precision: 1, fee_1e10: 1_500_000, ..Default::default() };
        let bals: [u128; 3] = [24_316_732_378_195_697_531_843_861, 24_497_341_236_773, 112_015_074_587_726];
        let decs = [18u32, 6, 6];
        for k in 0..3 {
            s.coins[k] = TokenId(k as u16);
            s.balances[k] = U256::from(bals[k]);
            s.rates[k] = U256::from(10u64).pow(U256::from(36 - decs[k]));
        }
        s
    }


    /// Tricrypto-NG USDC/WBTC/WETH at mainnet block 26_570_000.
    fn tricrypto_chain() -> CurveCryptoState {
        let mut s = CurveCryptoState { n_coins: 3, amp: u(821_254), gamma: U256::from(33_227_107_850_500u64), fee_1e10: 27_598_640, ..Default::default() };
        let bals: [u128; 3] = [1_113_002_261_568, 2_544_902_356, 796_865_993_138_263_108_731];
        let precisions: [u64; 3] = [1_000_000_000_000, 10_000_000_000, 1];
        let ps: [u128; 3] = [1_000_000_000_000_000_000, 43_916_352_214_078_835_626_047, 1_398_373_491_506_133_215_493];
        for k in 0..3 {
            s.coins[k] = TokenId(k as u16);
            s.balances[k] = U256::from(bals[k]);
            s.precisions[k] = u(precisions[k]);
            s.price_scales[k] = U256::from(ps[k]);
        }
        s.d = U256::from(3_344_946_597_288_820_496_256_602u128);
        s
    }

    #[test]
    fn crypto_matches_mainnet_tricrypto_get_dy() {
        let s = tricrypto_chain();
        // D must be a fixed point of the invariant: re-solving from balances reproduces the chain's D.
        let xp = crypto_xp(&s, 3).unwrap();
        let d = crypto_solve_d(&xp, 3, crypto_a_eff(s.amp, 3), f64::from(s.gamma) / 1e18);
        let rel = (d - f64::from(s.d)).abs() / f64::from(s.d);
        assert!(rel < 1e-6, "D solve rel err {rel}");
        let cases: [(usize, usize, u128, u128); 6] = [
            (0, 2, 1000 * 10u128.pow(6), 713_157_699_219_112_031),
            (2, 0, 500_000_000_000_000_000, 697_168_365),
            (1, 2, 10u128.pow(6), 313_117_186_426_174_263),
            (2, 1, 2_000_000_000_000_000_000, 6_351_090),
            (0, 1, 100_000 * 10u128.pow(6), 210_301_511),
            (2, 0, 200 * 10u128.pow(18), 223_444_817_356),
        ];
        for (i, j, dx, dy) in cases {
            let ours = f64::from(crypto_quote(&s, i, j, U256::from(dx)));
            let rel = (ours - dy as f64).abs() / dy as f64;
            // The pool's fee is dynamic (it grows with the post-trade imbalance) while the state carries one
            // flat fee: the invariant solve itself is exact, the fee model allows 0.2% on a 100k-USD trade.
            assert!(rel < 2e-3, "i={i} j={j} dx={dx}: ours {ours} chain {dy} rel {rel}");
        }
    }


    /// Balancer 80 BAL / 20 WETH (0x5c6ee3...0014) at block 26_570_000 vs Vault.queryBatchSwap.
    #[test]
    fn balancer_weighted_matches_mainnet_query_batch_swap() {
        let mut s = BalancerV2State { n_tokens: 2, swap_fee: U256::from(10_000_000_000_000_000u64), ..Default::default() };
        s.balances[0] = U256::from(27_446_419_037_723_096_525_094_724u128);
        s.balances[1] = U256::from(539_881_450_669_169_717_889u128);
        s.weights[0] = U256::from(800_000_000_000_000_000u64);
        s.weights[1] = U256::from(200_000_000_000_000_000u64);
        let cases: [(usize, usize, u128, u128); 4] = [
            (1, 0, 10u128.pow(18), 12_567_970_343_278_071_045_636),
            (1, 0, 50 * 10u128.pow(18), 595_375_093_684_878_869_663_915),
            (0, 1, 100 * 10u128.pow(18), 7_789_399_635_085_304),
            (1, 0, 10u128.pow(15), 12_582_356_311_502_954_653),
        ];
        for (i, j, amt, chain) in cases {
            let ours = f64::from(balancer_quote(&s, i, j, U256::from(amt)));
            let rel = (ours - chain as f64) / chain as f64;
            assert!(rel <= 1e-12 && rel > -1e-8, "i={i} j={j} amt={amt}: ours {ours} chain {chain} rel {rel}");
        }
    }

    #[test]
    fn stable_balanced_pool_is_near_one_to_one() {
        let s = pool3(2000, [100_000_000 * 10u128.pow(18), 100_000_000 * 10u128.pow(6), 100_000_000 * 10u128.pow(6)]);
        // 1000 USDC -> DAI, balanced pool: ~ 999.6 DAI after the 4 bps fee, tiny slippage.
        let q = stable_quote(&s, 1, 0, U256::from(1000 * 10u64.pow(6)));
        let out = f64::from(q.amount_out) / 1e18;
        assert!(out > 999.5 && out < 999.7, "out {out}");
        // Round trip loses roughly two fees.
        let back = stable_quote(&s, 0, 1, q.amount_out);
        let back_usdc = f64::from(back.amount_out) / 1e6;
        assert!(back_usdc > 999.0 && back_usdc < 999.3, "back {back_usdc}");
    }

    #[test]
    fn stable_imbalanced_pool_prices_scarce_coin_higher() {
        // Plenty of USDT, little USDC: buying USDC with USDT costs more than 1 USDT each... i.e.
        // 1000 USDT buys < 1000 USDC, and the reverse trade is > 1:1 before fees.
        let s = pool3(2000, [100_000_000 * 10u128.pow(18), 10_000_000 * 10u128.pow(6), 190_000_000 * 10u128.pow(6)]);
        let usdc_for_usdt = f64::from(stable_quote(&s, 2, 1, U256::from(10_000 * 10u64.pow(6))).amount_out) / 1e6;
        assert!(usdc_for_usdt < 9_996.0 && usdc_for_usdt > 9_000.0, "{usdc_for_usdt}");
        let usdt_for_usdc = f64::from(stable_quote(&s, 1, 2, U256::from(10_000 * 10u64.pow(6))).amount_out) / 1e6;
        assert!(usdt_for_usdc > 10_000.0, "{usdt_for_usdc}");
    }

    #[test]
    fn stable_d_is_invariant_and_get_y_inverts() {
        let s = pool3(2000, [90_000_000 * 10u128.pow(18), 110_000_000 * 10u128.pow(6), 95_000_000 * 10u128.pow(6)]);
        let mut xp = [U256::ZERO; MAX_CURVE_COINS];
        for k in 0..3 {
            xp[k] = s.balances[k] * s.rates[k] / E18;
        }
        let ann = s.amp * u(3);
        let d = stable_get_d(&xp, 3, ann, u(1)).unwrap();
        // y for the unchanged x_i must return the current x_j (+-1).
        let y = stable_get_y(0, 1, xp[0], &xp, 3, d, ann, u(1)).unwrap();
        let diff = if y > xp[1] { y - xp[1] } else { xp[1] - y };
        assert!(diff <= u(2), "diff {diff}");
        // Sum <= D * ... sanity: D is between sum/ (something) and sum.
        let sum = xp[0] + xp[1] + xp[2];
        assert!(d <= sum);
    }

    #[test]
    fn stable_apply_updates_balances_and_worsens_price() {
        let mut s = pool3(2000, [100_000_000 * 10u128.pow(18), 100_000_000 * 10u128.pow(6), 100_000_000 * 10u128.pow(6)]);
        let before = stable_spot_rate(&s, 1, 0) / 1e12;
        let dx = U256::from(5_000_000 * 10u64.pow(6));
        let q = stable_quote(&s, 1, 0, dx);
        stable_apply(&mut s, 1, 0, dx, q.amount_out);
        let after = stable_spot_rate(&s, 1, 0) / 1e12;
        assert!(after < before, "{after} >= {before}");
    }

    #[test]
    fn crypto_symmetric_pool_prices_and_monotone() {
        // Two-coin symmetric CryptoSwap at price scale 1: A_wp*N^N = 4*... use A() = 400_000 (= 10 * 4 * 10000).
        let mut s = CurveCryptoState { n_coins: 2, amp: u(400_000), gamma: U256::from(145_000_000_000_000u64), fee_1e10: 3_000_000, ..Default::default() };
        for k in 0..2 {
            s.coins[k] = TokenId(k as u16);
            s.balances[k] = U256::from(1_000_000u128 * 10u128.pow(18));
            s.precisions[k] = u(1);
            s.price_scales[k] = E18;
        }
        s.d = U256::from(2_000_000u128 * 10u128.pow(18));
        let small = crypto_quote(&s, 0, 1, U256::from(10u128.pow(18)));
        let r = f64::from(small) / 1e18;
        assert!(r > 0.9985 && r < 1.0, "r {r}");
        let mut last = U256::ZERO;
        for k in 1..20u128 {
            let o = crypto_quote(&s, 0, 1, U256::from(k * 20_000 * 10u128.pow(18)));
            assert!(o > last);
            last = o;
        }
        let mut s2 = s;
        let dx = U256::from(100_000u128 * 10u128.pow(18));
        let o = crypto_quote(&s2, 0, 1, dx);
        crypto_apply(&mut s2, 0, 1, dx, o);
        assert!(crypto_spot_rate(&s2, 0, 1) < crypto_spot_rate(&s, 0, 1));
        assert!(s2.d >= s.d - s.d / U256::from(1_000_000u64), "D must not shrink");
    }

    #[test]
    fn balancer_weighted_5050_matches_constant_product() {
        let mut s = BalancerV2State { n_tokens: 2, swap_fee: U256::from(3_000_000_000_000_000u64), ..Default::default() };
        s.balances[0] = U256::from(1_000u128 * 10u128.pow(18));
        s.balances[1] = U256::from(2_000_000u128 * 10u128.pow(18));
        s.weights[0] = U256::from(5u64 * 10u64.pow(17));
        s.weights[1] = U256::from(5u64 * 10u64.pow(17));
        let dx = U256::from(10u128.pow(18));
        let out = balancer_quote(&s, 0, 1, dx);
        let in_eff = 0.997e18f64;
        let expect = 2_000_000e18 * in_eff / (1_000e18 + in_eff);
        let got = f64::from(out);
        assert!((got - expect).abs() / expect < 1e-8, "{got} vs {expect}");
        // 80/20: out = Bo (1 - (Bi/(Bi+x))^(0.8/0.2))
        s.weights[0] = U256::from(8u64 * 10u64.pow(17));
        s.weights[1] = U256::from(2u64 * 10u64.pow(17));
        let out = f64::from(balancer_quote(&s, 0, 1, dx));
        let exp2 = 2_000_000e18 * (1.0 - (1_000e18f64 / (1_000e18 + in_eff)).powf(4.0));
        assert!((out - exp2).abs() / exp2 < 1e-8, "{out} vs {exp2}");
    }

    #[test]
    fn balancer_stable_near_parity() {
        let mut s = BalancerV2State { n_tokens: 2, is_stable: true, amp: U256::from(1_000_000u64), swap_fee: U256::from(100_000_000_000_000u64), ..Default::default() };
        s.balances[0] = U256::from(5_000_000u128 * 10u128.pow(18));
        s.balances[1] = U256::from(5_000_000u128 * 10u128.pow(6));
        s.scaling_factors[0] = u(1);
        s.scaling_factors[1] = U256::from(10u64.pow(12));
        let out = balancer_quote(&s, 0, 1, U256::from(1000u128 * 10u128.pow(18)));
        let usdc = f64::from(out) / 1e6;
        assert!(usdc > 999.8 && usdc < 999.95, "{usdc}");
    }

    #[test]
    fn erc4626_roundtrip_never_gains() {
        let mut s = Erc4626State { total_assets: U256::from(1_050_000u128 * 10u128.pow(18)), total_supply: U256::from(1_000_000u128 * 10u128.pow(18)), virtual_offset: 0, ..Default::default() };
        let assets = U256::from(1_000u128 * 10u128.pow(18));
        let shares = erc4626_convert_to_shares(&s, assets);
        let back = erc4626_convert_to_assets(&s, shares);
        assert!(back <= assets && assets - back <= u(2));
        assert!(f64::from(shares) / 1e18 > 952.3 && f64::from(shares) / 1e18 < 952.4);
        erc4626_apply(&mut s, true, assets, shares);
        assert_eq!(s.total_assets, U256::from(1_051_000u128 * 10u128.pow(18)));
        // Offset 6 makes the share price start near 1:10^6.
        let s6 = Erc4626State { total_assets: U256::ZERO, total_supply: U256::ZERO, virtual_offset: 6, ..Default::default() };
        assert_eq!(erc4626_convert_to_shares(&s6, u(1000)), u(1_000_000_000));
    }
}
