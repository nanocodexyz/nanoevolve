//! Exact-integer cycle sizing (log-grid bracket + integer golden-section), overlay-aware simulation,
//! gas model and the Titan bid-share optimiser. No heap allocations; every loop is bounded.

use super::fast_math::{f64_to_u256, u256_to_f64};
use super::{StrategyParams, VenueMath};
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;

/// Gas overhead of the flash-loan wrapper plus executor dispatch.
pub const BASE_GAS: u64 = 130_000;
/// Cap on any sized input (2^100 wei), keeps every profit representable as i128.
const MAX_SIZE_BITS: usize = 100;
const GOLDEN_NUM: u64 = 618;
const GOLDEN_DEN: u64 = 1000;
const BID_ITERS: usize = 32;

#[inline]
pub fn step_gas(kind: VenueKind) -> u32 {
    match kind {
        VenueKind::UniV2 => 100_000,
        VenueKind::UniV3 => 140_000,
        VenueKind::UniV4 => 120_000,
        VenueKind::CurveStable => 160_000,
        VenueKind::CurveCrypto => 200_000,
        VenueKind::BalancerV2 => 130_000,
        VenueKind::Erc4626 => 90_000,
        VenueKind::LitePsm => 90_000,
        // wrap + V2 swap + unwrap
        VenueKind::RingV2 => 220_000,
        VenueKind::FluidDex => 145_000,
    }
}

/// Pool state as seen by the planner: overlay (post-trade virtual state) first, graph second.
#[inline]
pub fn pool_state<'a>(
    graph: &'a PoolGraph,
    overlay: &'a [Option<PoolEntry>; MAX_POOLS],
    pid: PoolId,
) -> &'a PoolEntry {
    let idx = pid.0 as usize;
    debug_assert!(idx < MAX_POOLS);
    match &overlay[idx] {
        Some(p) => p,
        None => graph.pool(pid),
    }
}

/// Run `x` through the cycle's edges on overlay-aware state; returns the final amount.
/// Pools within one cycle are distinct (enforced when candidates are built), so no apply is needed.
pub fn simulate_cycle<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    edges: &[u16],
    x: U256,
) -> U256 {
    assert!(!edges.is_empty() && edges.len() <= MAX_HOPS);
    let mut amt = x;
    for &ei in edges {
        let e = &graph.edges[ei as usize];
        amt = math.quote(pool_state(graph, overlay, e.pool_id), e, amt);
        if amt.is_zero() {
            return U256::ZERO;
        }
    }
    amt
}

#[inline]
fn to_i128(x: U256) -> i128 {
    let v = x.saturating_to::<u128>();
    i128::try_from(v).unwrap_or(i128::MAX)
}

#[inline]
fn profit_of(x: U256, out: U256) -> i128 {
    to_i128(out).saturating_sub(to_i128(x))
}

#[derive(Clone, Copy, Debug)]
pub struct Sized {
    pub amount_in: U256,
    pub amount_out: U256,
    pub profit: i128,
    pub evals: u32,
}

/// Find the input maximising `out - in` for the cycle: coarse geometric grid (early exit once past the
/// peak), then integer golden-section on the bracket around the best grid point.
/// Returns None when no positive-profit size exists in [min_trade, max_in].
pub fn size_cycle<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    edges: &[u16],
    min_in: U256,
    max_in: U256,
    p: &StrategyParams,
) -> Option<Sized> {
    let iters = p.sizing_iters as usize;
    let grid_n = p.sizing_grid_points as usize;
    assert!(iters <= MAX_SIZING_ITERS && (2..=16).contains(&grid_n));
    let cap = (U256::from(1u64) << MAX_SIZE_BITS) - U256::from(1u64);
    let hi = max_in.min(cap);
    let lo = min_in.max(U256::from(1u64));
    if hi < lo {
        return None;
    }
    let mut evals = 0u32;
    let mut best_x = U256::ZERO;
    let mut best_out = U256::ZERO;
    let mut best_p = i128::MIN;

    // ---- coarse geometric grid ----
    let mut xs = [U256::ZERO; 16];
    let lo_f = u256_to_f64(lo);
    let hi_f = u256_to_f64(hi);
    let step = if grid_n > 1 && hi_f > lo_f { (hi_f / lo_f).powf(1.0 / (grid_n as f64 - 1.0)) } else { 1.0 };
    let mut cur_f = lo_f;
    let mut best_i = 0usize;
    let mut used = 0usize;
    for i in 0..grid_n {
        let x = if i == 0 {
            lo
        } else if i == grid_n - 1 {
            hi
        } else {
            cur_f = cur_f * step;
            f64_to_u256(cur_f).clamp(lo, hi)
        };
        xs[i] = x;
        used = i + 1;
        let out = simulate_cycle(graph, overlay, math, edges, x);
        evals += 1;
        let pr = profit_of(x, out);
        if pr > best_p {
            best_p = pr;
            best_x = x;
            best_out = out;
            best_i = i;
        }
        // Concave profit: two grid points past the peak means the peak is bracketed.
        // Only early-break unprofitable cycles once x >= 0.1 WETH so high-unit tokens (e.g. 8-dec WBTC)
        // are never dropped due to tiny-probe integer rounding.
        if i >= best_i + 2 && best_p > 0 {
            break;
        }
        if i >= best_i + 3 && best_p <= 0 && x >= U256::from(100_000_000_000_000_000u128) {
            break;
        }
    }
    if best_p <= 0 {
        return None;
    }

    // ---- integer golden-section inside [xs[best_i-1], xs[best_i+1]] ----
    let mut a = if best_i == 0 { xs[0] } else { xs[best_i - 1] };
    let mut b = if best_i + 1 < used { xs[best_i + 1] } else { xs[best_i] };
    if b > a + U256::from(4u64) && iters > 0 {
        let gnum = U256::from(GOLDEN_NUM);
        let gden = U256::from(GOLDEN_DEN);
        let mut c = b - (b - a) * gnum / gden;
        let mut d = a + (b - a) * gnum / gden;
        let mut oc = simulate_cycle(graph, overlay, math, edges, c);
        let mut od = simulate_cycle(graph, overlay, math, edges, d);
        evals += 2;
        let mut fc = profit_of(c, oc);
        let mut fd = profit_of(d, od);
        for (x, o, f) in [(c, oc, fc), (d, od, fd)] {
            if f > best_p {
                best_p = f;
                best_x = x;
                best_out = o;
            }
        }
        for _ in 0..iters {
            if b <= a + U256::from(4u64) || c >= d {
                break;
            }
            if fc >= fd {
                b = d;
                d = c;
                fd = fc;
                od = oc;
                c = b - (b - a) * gnum / gden;
                oc = simulate_cycle(graph, overlay, math, edges, c);
                evals += 1;
                fc = profit_of(c, oc);
                if fc > best_p {
                    best_p = fc;
                    best_x = c;
                    best_out = oc;
                }
            } else {
                a = c;
                c = d;
                fc = fd;
                oc = od;
                d = a + (b - a) * gnum / gden;
                od = simulate_cycle(graph, overlay, math, edges, d);
                evals += 1;
                fd = profit_of(d, od);
                if fd > best_p {
                    best_p = fd;
                    best_x = d;
                    best_out = od;
                }
            }
        }
    }
    assert!(best_p > 0 && best_x >= lo && best_x <= hi);
    Some(Sized { amount_in: best_x, amount_out: best_out, profit: best_p, evals })
}

/// Win probability of a bid share (in bps): logistic around `market_share` with scale `market_spread`.
#[inline]
pub fn p_land(share_bps: f64, p: &StrategyParams) -> f64 {
    1.0 / (1.0 + (-(share_bps - p.market_share) / p.market_spread).exp())
}

/// Bid share (bps of gross profit) maximising `P_land(s) * (gross * (1 - s) - gas)` on
/// [base_bid_bps, max_bid_bps]. The objective is log-concave, so integer ternary search is exact.
pub fn optimal_bid_bps(gross: f64, gas: f64, p: &StrategyParams) -> u16 {
    assert!(p.base_bid_bps <= p.max_bid_bps && p.max_bid_bps <= 10_000);
    let value = |s: i32| -> f64 {
        let sf = s as f64;
        p_land(sf, p) * (gross * (1.0 - sf / 10_000.0) - gas)
    };
    let (mut a, mut b) = (p.base_bid_bps as i32, p.max_bid_bps as i32);
    for _ in 0..BID_ITERS {
        if b - a <= 2 {
            break;
        }
        let m1 = a + (b - a) / 3;
        let m2 = b - (b - a) / 3;
        let (v1, v2) = (value(m1), value(m2));
        // Ties only occur on underflowed plateaus: step toward the sigmoid centre.
        let go_right = if v1 == v2 { ((m1 + m2) as f64) * 0.5 < p.market_share } else { v1 < v2 };
        if go_right {
            a = m1;
        } else {
            b = m2;
        }
    }
    let mut best = a;
    let mut best_v = value(a);
    for s in (a + 1)..=b {
        let v = value(s);
        if v > best_v {
            best_v = v;
            best = s;
        }
    }
    assert!(best >= p.base_bid_bps as i32 && best <= p.max_bid_bps as i32);
    best as u16
}

/// Gas-aware bid: the executor pays `bps` of the realised gross, the builder then sees
/// share = bid / (bid + kept) with kept = gross*(1-bps) - gas, i.e. share = bps*gross/(gross-gas).
/// Substituting u = share turns the problem into the gas-free one on net = gross - gas, solved
/// exactly by [optimal_bid_bps]; the bps to send is u*net/gross, clamped to the admissible range.
pub fn optimal_bid_bps_net(gross: f64, gas: f64, p: &StrategyParams) -> u16 {
    let net = gross - gas;
    if !(net > 0.0) || !(gross > 0.0) || !(gas >= 0.0) {
        return optimal_bid_bps(gross, gas, p);
    }
    let u = optimal_bid_bps(net, 0.0, p) as f64;
    let s = (u * net / gross).round() as i32;
    let best = s.clamp(p.base_bid_bps as i32, p.max_bid_bps as i32);
    assert!(best >= p.base_bid_bps as i32 && best <= p.max_bid_bps as i32);
    best as u16
}
