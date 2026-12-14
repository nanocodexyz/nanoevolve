//! Exact-integer cycle sizing (log-grid bracket + integer golden-section), overlay-aware simulation,
//! gas model and the Titan bid-share optimiser. No heap allocations; every loop is bounded.

use super::fast_math::{f64_to_u256, u256_to_f64};
use super::{StrategyParams, VenueMath};
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;

/// EIP-1153 transient-storage savings (tstore/tload replacing cold SSTORE/SLOAD guards).
pub const TRANSIENT_GAS_SAVINGS: u64 = 25_000;
/// Gas overhead of the flash-loan wrapper plus executor dispatch (recalibrated for EIP-1153).
pub const BASE_GAS: u64 = 105_000;
/// Short-route cold gas margin (0 after EIP-1153 recalibration; replaces inflated 260k margin).
pub const SHORT_ROUTE_COLD_GAS_MARGIN: u64 = 0;
/// Gas saved per consecutive UniV4 hop executed inside a single PoolManager.unlock batch.
pub const V4_BATCH_HOP_SAVINGS: u64 = 35_000;
/// Maximum parallel pools in a single convex split-order hop.
pub const MAX_SPLIT_LEGS: usize = 4;
/// Cap on any sized input (2^100 wei), keeps every profit representable as i128.
const MAX_SIZE_BITS: usize = 100;
const GOLDEN_NUM: u64 = 618;
const GOLDEN_DEN: u64 = 1000;
const BID_ITERS: usize = 32;
const SPLIT_OPT_ITERS: usize = 24;

#[inline]
pub fn step_gas(kind: VenueKind) -> u32 {
    match kind {
        VenueKind::UniV2 => 100_000,
        VenueKind::UniV3 => 130_000,
        VenueKind::UniV4 => 110_000,
        VenueKind::CurveStable => 160_000,
        VenueKind::CurveCrypto => 200_000,
        VenueKind::BalancerV2 => 130_000,
        VenueKind::Erc4626 => 90_000,
        VenueKind::LitePsm => 90_000,
        // wrap + V2 swap + unwrap
        VenueKind::RingV2 => 220_000,
        VenueKind::FluidDex => 135_000,
        // Singleton Core + transient flash accounting
        VenueKind::Ekubo => 75_000,
        // Singleton Vault + transient unlock accounting
        VenueKind::BalancerV3 => 95_000,
        // Discrete bin traversal
        VenueKind::MaverickV2 => 115_000,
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


/// One leg of a convex multi-pool split hop.
#[derive(Clone, Copy, Debug, Default)]
pub struct SplitLeg {
    pub edge_idx: u16,
    pub amount_in: U256,
    pub amount_out: U256,
}

/// Output of optimize_split_hop: 1..=MAX_SPLIT_LEGS parallel legs whose inputs sum to total_in.
#[derive(Clone, Copy, Debug)]
pub struct SplitHopResult {
    pub leg_count: usize,
    pub legs: [SplitLeg; MAX_SPLIT_LEGS],
    pub total_in: U256,
    pub total_out: U256,
    pub single_best_out: U256,
    pub evals: u32,
}

impl Default for SplitHopResult {
    fn default() -> Self {
        Self {
            leg_count: 0,
            legs: [SplitLeg::default(); MAX_SPLIT_LEGS],
            total_in: U256::ZERO,
            total_out: U256::ZERO,
            single_best_out: U256::ZERO,
            evals: 0,
        }
    }
}

/// Convex multi-pool split-order optimizer across up to MAX_SPLIT_LEGS (4) parallel pools
/// sharing the same (from_token, to_token) pair.
///
/// Uses KKT marginal-rate equalization via strictly monotone pairwise flow transfer from the
/// lowest-marginal active pool to the highest-marginal pool. Zero heap allocations; bounded loops;
/// guarantees total_out >= single_best_out and exact conservation sum(amount_in) == total_in.
pub fn optimize_split_hop<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    candidate_edges: &[u16],
    total_in: U256,
    min_gain_per_extra_leg: U256,
) -> SplitHopResult {
    let mut res = SplitHopResult { total_in, ..Default::default() };
    if candidate_edges.is_empty() || total_in.is_zero() {
        return res;
    }

    let probe_q = (total_in / U256::from(4u64)).max(U256::from(1u64));
    let mut sel_edges = [0u16; MAX_SPLIT_LEGS];
    let mut sel_pools = [PoolId(u16::MAX); MAX_SPLIT_LEGS];
    let mut sel_scores = [U256::ZERO; MAX_SPLIT_LEGS];
    let mut k = 0usize;

    for &ei in candidate_edges {
        if (ei as usize) >= graph.edge_count {
            continue;
        }
        let e = &graph.edges[ei as usize];
        if !e.active {
            continue;
        }
        let pool = pool_state(graph, overlay, e.pool_id);
        if !pool.active {
            continue;
        }
        let mut dup = false;
        for j in 0..k {
            if sel_pools[j] == e.pool_id {
                dup = true;
                break;
            }
        }
        if dup {
            continue;
        }
        let q = math.quote(pool, e, probe_q);
        res.evals += 1;
        if q.is_zero() {
            continue;
        }
        if k < MAX_SPLIT_LEGS {
            sel_edges[k] = ei;
            sel_pools[k] = e.pool_id;
            sel_scores[k] = q;
            k += 1;
        } else {
            let mut worst = 0usize;
            for j in 1..MAX_SPLIT_LEGS {
                if sel_scores[j] < sel_scores[worst] {
                    worst = j;
                }
            }
            if q > sel_scores[worst] {
                sel_edges[worst] = ei;
                sel_pools[worst] = e.pool_id;
                sel_scores[worst] = q;
            }
        }
    }

    if k == 0 {
        return res;
    }

    let mut best_single_idx = 0usize;
    let mut best_single_out = U256::ZERO;
    for i in 0..k {
        let e = &graph.edges[sel_edges[i] as usize];
        let o = math.quote(pool_state(graph, overlay, e.pool_id), e, total_in);
        res.evals += 1;
        if o > best_single_out {
            best_single_out = o;
            best_single_idx = i;
        }
    }
    res.single_best_out = best_single_out;

    if k == 1 || total_in < U256::from(100u64) {
        res.leg_count = 1;
        res.legs[0] = SplitLeg { edge_idx: sel_edges[best_single_idx], amount_in: total_in, amount_out: best_single_out };
        res.total_out = best_single_out;
        return res;
    }

    let mut alloc = [U256::ZERO; MAX_SPLIT_LEGS];
    let mut outs = [U256::ZERO; MAX_SPLIT_LEGS];
    let eq_share = total_in / U256::from(k as u64);
    let eq_rem = total_in - eq_share * U256::from(k as u64);
    let mut eq_sum = U256::ZERO;
    for i in 0..k {
        alloc[i] = if i == best_single_idx { eq_share + eq_rem } else { eq_share };
        let e = &graph.edges[sel_edges[i] as usize];
        outs[i] = math.quote(pool_state(graph, overlay, e.pool_id), e, alloc[i]);
        res.evals += 1;
        eq_sum = eq_sum.saturating_add(outs[i]);
    }
    if best_single_out > eq_sum {
        for i in 0..k {
            alloc[i] = U256::ZERO;
            outs[i] = U256::ZERO;
        }
        alloc[best_single_idx] = total_in;
        outs[best_single_idx] = best_single_out;
    }

    let h_base = (total_in / U256::from(2048u64)).max(U256::from(1u64));
    let quote_i = |idx: usize, x: U256, evals: &mut u32| -> U256 {
        if x.is_zero() {
            return U256::ZERO;
        }
        let e = &graph.edges[sel_edges[idx] as usize];
        *evals += 1;
        math.quote(pool_state(graph, overlay, e.pool_id), e, x)
    };

    for _iter in 0..SPLIT_OPT_ITERS {
        let mut p_hi = 0usize;
        let mut m_hi = -1.0_f64;
        let mut p_lo = 0usize;
        let mut m_lo = f64::INFINITY;
        let mut has_lo = false;

        for i in 0..k {
            if alloc[i] < total_in {
                let h = h_base.min(total_in - alloc[i]);
                let o_up = quote_i(i, alloc[i] + h, &mut res.evals);
                let mr = u256_to_f64(o_up.saturating_sub(outs[i])) / u256_to_f64(h);
                if mr > m_hi {
                    m_hi = mr;
                    p_hi = i;
                }
            }
            if !alloc[i].is_zero() {
                let hb = h_base.min(alloc[i]);
                let o_dn = quote_i(i, alloc[i] - hb, &mut res.evals);
                let mr = u256_to_f64(outs[i].saturating_sub(o_dn)) / u256_to_f64(hb);
                if mr < m_lo {
                    m_lo = mr;
                    p_lo = i;
                    has_lo = true;
                }
            }
        }

        if !has_lo || p_hi == p_lo || !(m_hi > m_lo * 1.0001) {
            break;
        }

        let max_d = alloc[p_lo];
        let cur_pair = outs[p_hi].saturating_add(outs[p_lo]);
        let mut lo_d = U256::ZERO;
        let mut hi_d = max_d;
        let mut best_d = U256::ZERO;
        let mut best_pair = cur_pair;
        let mut best_o_hi = outs[p_hi];
        let mut best_o_lo = outs[p_lo];

        for _b in 0..8 {
            if hi_d <= lo_d + U256::from(1u64) {
                break;
            }
            let mid = lo_d + (hi_d - lo_d) / U256::from(2u64);
            if mid.is_zero() {
                break;
            }
            let xh = alloc[p_hi] + mid;
            let xl = alloc[p_lo] - mid;
            let oh = quote_i(p_hi, xh, &mut res.evals);
            let ol = quote_i(p_lo, xl, &mut res.evals);
            let pair = oh.saturating_add(ol);
            if pair > best_pair {
                best_pair = pair;
                best_d = mid;
                best_o_hi = oh;
                best_o_lo = ol;
            }
            let hm = h_base.min(xl.max(U256::from(1u64))).min((total_in - xh).max(U256::from(1u64)));
            let mh = if xh + hm <= total_in {
                let oh2 = quote_i(p_hi, xh + hm, &mut res.evals);
                u256_to_f64(oh2.saturating_sub(oh)) / u256_to_f64(hm)
            } else {
                0.0
            };
            let ml = if xl >= hm {
                let ol2 = quote_i(p_lo, xl - hm, &mut res.evals);
                u256_to_f64(ol.saturating_sub(ol2)) / u256_to_f64(hm)
            } else {
                f64::INFINITY
            };
            if mh > ml {
                lo_d = mid;
            } else {
                hi_d = mid;
            }
        }

        let oh_full = quote_i(p_hi, alloc[p_hi] + max_d, &mut res.evals);
        if oh_full > best_pair {
            best_pair = oh_full;
            best_d = max_d;
            best_o_hi = oh_full;
            best_o_lo = U256::ZERO;
        }

        if best_d.is_zero() || best_pair <= cur_pair {
            break;
        }
        alloc[p_hi] += best_d;
        alloc[p_lo] -= best_d;
        outs[p_hi] = best_o_hi;
        outs[p_lo] = best_o_lo;
    }

    let min_leg = total_in / U256::from(50u64);
    let mut dust = U256::ZERO;
    let mut main_idx = best_single_idx;
    let mut main_amt = U256::ZERO;
    for i in 0..k {
        if alloc[i] > main_amt {
            main_amt = alloc[i];
            main_idx = i;
        }
    }
    for i in 0..k {
        if i != main_idx && !alloc[i].is_zero() && alloc[i] < min_leg {
            dust += alloc[i];
            alloc[i] = U256::ZERO;
            outs[i] = U256::ZERO;
        }
    }
    if !dust.is_zero() {
        alloc[main_idx] += dust;
        outs[main_idx] = quote_i(main_idx, alloc[main_idx], &mut res.evals);
    }

    let mut legs = [SplitLeg::default(); MAX_SPLIT_LEGS];
    let mut lc = 0usize;
    let mut sum_out = U256::ZERO;
    for i in 0..k {
        if !alloc[i].is_zero() && !outs[i].is_zero() {
            legs[lc] = SplitLeg { edge_idx: sel_edges[i], amount_in: alloc[i], amount_out: outs[i] };
            sum_out = sum_out.saturating_add(outs[i]);
            lc += 1;
        }
    }
    let extra_legs = lc.saturating_sub(1);
    let required_gain = min_gain_per_extra_leg.saturating_mul(U256::from(extra_legs as u64));
    if lc <= 1 || sum_out <= best_single_out.saturating_add(required_gain) {
        res.leg_count = 1;
        res.legs[0] = SplitLeg { edge_idx: sel_edges[best_single_idx], amount_in: total_in, amount_out: best_single_out };
        res.total_out = best_single_out;
        return res;
    }

    for i in 1..lc {
        let key = legs[i];
        let mut j = i;
        while j > 0 && legs[j - 1].amount_in < key.amount_in {
            legs[j] = legs[j - 1];
            j -= 1;
        }
        legs[j] = key;
    }

    res.leg_count = lc;
    res.legs = legs;
    res.total_out = sum_out;
    res
}
