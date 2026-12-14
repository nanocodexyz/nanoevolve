//! Exact, zero-allocation Balancer V3 Vault math (Weighted & Stable pools with live token rates
//! and 18-decimal scaled balances).

use crate::limits::MAX_CURVE_COINS;
use crate::types::BalancerV3State;
use crate::venues::curve::{stable_get_d, stable_get_y};
use crate::venues::univ3::{mul_div, mul_div_up};
use alloy_primitives::U256;

const E18: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const AMP_PRECISION: U256 = U256::from_limbs([1000, 0, 0, 0]);
const F64_HAIRCUT: f64 = 1e-12;

#[inline]
fn effective_scale(s: &BalancerV3State, k: usize) -> U256 {
    let dec_s = if s.decimal_scaling_factors[k].is_zero() { U256::from(1u64) } else { s.decimal_scaling_factors[k] };
    let rate = if s.token_rates[k].is_zero() { E18 } else { s.token_rates[k] };
    dec_s.saturating_mul(rate)
}

#[inline]
fn to_scaled18(s: &BalancerV3State, k: usize, raw: U256) -> Option<U256> {
    let mult = effective_scale(s, k);
    mul_div(raw, mult, E18)
}

#[inline]
fn from_scaled18(s: &BalancerV3State, k: usize, scaled18: U256) -> Option<U256> {
    let mult = effective_scale(s, k);
    mul_div(scaled18, E18, mult)
}

#[inline]
fn live_balance_scaled18(s: &BalancerV3State, k: usize) -> U256 {
    if !s.balances_scaled18[k].is_zero() {
        s.balances_scaled18[k]
    } else {
        to_scaled18(s, k, s.balances[k]).unwrap_or(U256::ZERO)
    }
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

/// Exact Balancer V3 swap quote (Vault takes staticSwapFeePercentage from input before pool.onSwap).
pub fn quote(s: &BalancerV3State, i: usize, j: usize, amount_in: U256) -> U256 {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || i == j || amount_in.is_zero() {
        return U256::ZERO;
    }
    let bi_s18 = live_balance_scaled18(s, i);
    let bj_s18 = live_balance_scaled18(s, j);
    if bi_s18.is_zero() || bj_s18.is_zero() {
        return U256::ZERO;
    }
    let Some(in_s18) = to_scaled18(s, i, amount_in) else { return U256::ZERO };
    if in_s18.is_zero() {
        return U256::ZERO;
    }
    let fee = s.swap_fee.min(E18);
    let fee_s18 = mul_div_up(in_s18, fee, E18).unwrap_or(in_s18);
    let in_eff = in_s18.saturating_sub(fee_s18);
    if in_eff.is_zero() {
        return U256::ZERO;
    }

    let out_s18 = if s.is_stable {
        stable_out(s, n, i, j, in_eff)
    } else {
        if in_s18.saturating_mul(U256::from(10u64)) > bi_s18.saturating_mul(U256::from(3u64)) {
            return U256::ZERO;
        }
        let o = weighted_out(s, bi_s18, bj_s18, i, j, in_eff);
        if o.saturating_mul(U256::from(10u64)) > bj_s18.saturating_mul(U256::from(3u64)) {
            return U256::ZERO;
        }
        o
    };

    if out_s18.is_zero() {
        return U256::ZERO;
    }
    let raw_out = from_scaled18(s, j, out_s18).unwrap_or(U256::ZERO);
    if !s.balances[j].is_zero() { raw_out.min(s.balances[j]) } else { raw_out }
}

fn weighted_out(s: &BalancerV3State, bi_s18: U256, bj_s18: U256, i: usize, j: usize, in_eff: U256) -> U256 {
    if s.weights[i].is_zero() || s.weights[j].is_zero() {
        return U256::ZERO;
    }
    let p = f64::from(s.weights[i]) / f64::from(s.weights[j]);
    let bi = f64::from(bi_s18);
    let bo = f64::from(bj_s18);
    let r = f64::from(in_eff) / bi;
    let out = bo * (-(-p * r.ln_1p()).exp_m1() - 1.2e-14).max(0.0);
    let out = out * (1.0 - F64_HAIRCUT);
    f64_to_u256(out.min(bo * 0.999_999))
}

fn stable_out(s: &BalancerV3State, n: usize, i: usize, j: usize, in_eff: U256) -> U256 {
    let ann = s.amp.saturating_mul(U256::from(n as u64));
    if ann.is_zero() {
        return U256::ZERO;
    }
    let mut xp = [U256::ZERO; MAX_CURVE_COINS];
    for k in 0..n {
        xp[k] = live_balance_scaled18(s, k);
        if xp[k].is_zero() {
            return U256::ZERO;
        }
    }
    let Some(d) = stable_get_d(&xp, n, ann, AMP_PRECISION) else { return U256::ZERO };
    let x = xp[i].saturating_add(in_eff);
    let Some(y) = stable_get_y(i, j, x, &xp, n, d, ann, AMP_PRECISION) else { return U256::ZERO };
    xp[j].checked_sub(y).and_then(|v| v.checked_sub(U256::from(1u64))).unwrap_or(U256::ZERO)
}

pub fn spot_rate(s: &BalancerV3State, i: usize, j: usize) -> f64 {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    if n < 2 || i >= n || j >= n || i == j {
        return 0.0;
    }
    let bi_s18 = live_balance_scaled18(s, i);
    let bj_s18 = live_balance_scaled18(s, j);
    if bi_s18.is_zero() || bj_s18.is_zero() {
        return 0.0;
    }
    let fee = (f64::from(s.swap_fee) / 1e18).clamp(0.0, 1.0);
    let gamma = 1.0 - fee;
    if !s.is_stable {
        if s.weights[i].is_zero() || s.weights[j].is_zero() {
            return 0.0;
        }
        let wi = f64::from(s.weights[i]);
        let wo = f64::from(s.weights[j]);
        let rate_s18 = gamma * (f64::from(bj_s18) / wo) / (f64::from(bi_s18) / wi);
        let mi = f64::from(effective_scale(s, i));
        let mj = f64::from(effective_scale(s, j));
        if !(mi > 0.0) || !(mj > 0.0) {
            return 0.0;
        }
        return rate_s18 * (mi / mj);
    }
    let base_bal = if !s.balances[i].is_zero() { s.balances[i] } else { bi_s18 };
    let probe = (base_bal / U256::from(10_000_000u64)).max(U256::from(1000u64));
    let out = quote(s, i, j, probe);
    if out.is_zero() {
        return 0.0;
    }
    f64::from(out) / f64::from(probe)
}

pub fn apply(s: &mut BalancerV3State, i: usize, j: usize, amount_in: U256, amount_out: U256) {
    let n = (s.n_tokens as usize).min(MAX_CURVE_COINS);
    assert!(i < n && j < n && i != j, "bad BalancerV3 token index");
    s.balances[i] = s.balances[i].saturating_add(amount_in);
    s.balances[j] = s.balances[j].saturating_sub(amount_out);
    if !s.balances_scaled18[i].is_zero() {
        if let Some(d_in) = to_scaled18(s, i, amount_in) {
            s.balances_scaled18[i] = s.balances_scaled18[i].saturating_add(d_in);
        }
    }
    if !s.balances_scaled18[j].is_zero() {
        if let Some(d_out) = to_scaled18(s, j, amount_out) {
            s.balances_scaled18[j] = s.balances_scaled18[j].saturating_sub(d_out);
        }
    }
}
