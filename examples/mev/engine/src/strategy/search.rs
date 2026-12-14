//! Whole-graph planner: SPFA gate, direct 2/3-hop scans, touched-edge scan, hop-layered Bellman-Ford,
//! potential-guided beam, sized multi-cycle stacking on a sparse overlay, and route/bid assembly.
//!
//! `plan()` performs ZERO heap allocations: all scratch is in the caller's [`SearchArena`] and every loop
//! is bounded by a constant from [`crate::limits`].

use super::fast_math::{HybridMath, cl_walk_out_f64, cl_walk_state_f64, f64_to_u256, u256_to_f64, v2_out_f64, v2_out_reserves, view_ticks};
use super::sizing::{
    BASE_GAS, MAX_SPLIT_LEGS, SHORT_ROUTE_COLD_GAS_MARGIN, V4_BATCH_HOP_SAVINGS, optimal_bid_bps_net,
    optimize_split_hop, pool_state, simulate_cycle, size_cycle, step_gas,
};
use crate::venues::encode::{FLAG_NATIVE, FLAG_SPLIT_LEG, FLAG_V4_NATIVE, apply_v4_batch_flags};
use super::{
    CAND_DEAD, CAND_FRESH, CAND_SIZED, CAND_USED, CandidateCycle, DEAD_EDGE_COST, LAYER_TOP_K, MAX_BEAM_WIDTH,
    MAX_RESIZES_CAP, NO_EDGE, SearchArena, SelectedCycle, StrategyParams, VenueMath,
};
use crate::graph::{Edge, PoolGraph};
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;
use std::time::Instant;

const INF: f64 = f64::INFINITY;
/// A node relaxed more often than this during the gate is treated as "negative cycle suspected".
const SPFA_RELAX_CAP: u16 = MAX_BELLMAN_ITERS as u16;
const SPFA_EPS: f64 = 1.0e-9;
/// Candidates that touch a pool changed this block are ranked ahead of equal-cost ones.
const TOUCHED_BONUS: f64 = 1.0e-3;
/// Hard bound on stacking-loop iterations (>= candidates + resizes + accepts).
/// Upper bound on search+stack rounds inside one `plan()`.
const MAX_PASSES: usize = 12;
/// Stacking progress carried across passes.
#[derive(Clone, Copy)]
struct StackState {
    applied: usize,
    steps_used: usize,
    resizes_left: usize,
    max_cycles: usize,
    epoch: u16,
}
const STACK_ITER_CAP: usize = MAX_CANDIDATES + MAX_RESIZES_CAP + MAX_CYCLES_PER_PLAN;

#[inline(always)]
fn usable(e: &Edge, cost: f64) -> bool {
    e.active && cost < DEAD_EDGE_COST
}

#[inline]
fn fnv(sig: u64, v: u16) -> u64 {
    (sig ^ (v as u64 + 1)).wrapping_mul(0x0000_0100_0000_01b3)
}

/// Single funnel every search strategy feeds: validates the chain is a simple WETH-anchored cycle
/// over distinct pools, recomputes its cost from edge rates, and inserts it into the candidate set.
#[inline]
fn probe_cycle_ro<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    edges: &[u16],
    amount_in: U256,
) -> U256 {
    let mut amt_u = amount_in;
    let mut amt_f = 0.0f64;
    let mut in_f = false;
    for &ei in edges {
        let e = &graph.edges[ei as usize];
        let pool = pool_state(graph, overlay, e.pool_id);
        if !pool.active {
            return U256::ZERO;
        }
        match &pool.data {
            PoolData::UniV2(s) => {
                let x = if in_f { amt_f } else { u256_to_f64(amt_u) };
                amt_f = v2_out_f64(s, e.zero_for_one, x);
                if !(amt_f >= 1.0) {
                    return U256::ZERO;
                }
                in_f = true;
            }
            PoolData::UniV3(s) => {
                let x = if in_f { amt_f } else { u256_to_f64(amt_u) };
                amt_f = cl_walk_out_f64(
                    s.sqrt_price_x96,
                    s.liquidity,
                    s.tick,
                    s.fee_ppm,
                    view_ticks(&s.ticks, s.tick_count),
                    e.zero_for_one,
                    x,
                );
                if !(amt_f >= 1.0) {
                    return U256::ZERO;
                }
                in_f = true;
            }
            PoolData::UniV4(s) => {
                let x = if in_f { amt_f } else { u256_to_f64(amt_u) };
                amt_f = cl_walk_out_f64(
                    s.sqrt_price_x96,
                    s.liquidity,
                    s.tick,
                    s.effective_fee_ppm(),
                    view_ticks(&s.ticks, s.tick_count),
                    e.zero_for_one,
                    x,
                );
                if !(amt_f >= 1.0) {
                    return U256::ZERO;
                }
                in_f = true;
            }
            _ => {
                let x = if in_f { f64_to_u256(amt_f) } else { amt_u };
                amt_u = math.quote(pool, e, x);
                if amt_u.is_zero() {
                    return U256::ZERO;
                }
                in_f = false;
            }
        }
    }
    if in_f { f64_to_u256(amt_f) } else { amt_u }
}

fn consider<M: VenueMath>(
    graph: &PoolGraph,
    math: &M,
    arena_cands: &mut super::CandidateSet,
    touched_mark: &[bool; MAX_POOLS],
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    eff: &[f64; MAX_EDGES],
    weth: TokenId,
    edges: &[u16],
    thr: f64,
    probe_mode: u8,
) -> bool {
    let is_spot = probe_mode == 2;
    let n = edges.len();
    if n < 2 || n > MAX_HOPS {
        return false;
    }
    let mut cost = 0.0f64;
    let mut spot_cost = 0.0f64;
    let mut any_overlay = false;
    let mut cur = weth;
    let mut toks = [0u16; MAX_HOPS];
    let mut pools = [0u16; MAX_HOPS];
    let mut sig = 0xcbf2_9ce4_8422_2325u64;
    let mut touched = false;
    for (k, &ei) in edges.iter().enumerate() {
        if ei as usize >= graph.edge_count {
            return false;
        }
        let e = &graph.edges[ei as usize];
        if !usable(e, eff[ei as usize]) || e.from_token != cur {
            return false;
        }
        for q in 0..k {
            if pools[q] == e.pool_id.0 {
                return false;
            }
        }
        let last = k + 1 == n;
        if last {
            if e.to_token != weth {
                return false;
            }
        } else {
            if e.to_token == weth {
                return false;
            }
            for q in 0..k {
                if toks[q] == e.to_token.0 {
                    return false;
                }
            }
        }
        toks[k] = e.to_token.0;
        pools[k] = e.pool_id.0;
        touched |= touched_mark[e.pool_id.0 as usize];
        any_overlay |= overlay[e.pool_id.0 as usize].is_some();
        cost += eff[ei as usize];
        spot_cost += e.neg_log_rate;
        sig = fnv(sig, ei);
        cur = e.to_token;
    }
    if !(cost < -thr) {
        return false;
    }
    // O(1) de-duplicate BEFORE any upper-bound math or probe quotes (heap cutoff only tightens within a pass).
    if arena_cands.check_and_mark_seen(sig) {
        return false;
    }
    // Exact concavity bound: profit(1000 WETH) <= 1000 * (exp(-ub_cost) - 1) on spot pass or un-overlayed cycles.
    // For 0 < x <= 0.05, x * (1 + 0.55 * x) >= exp(x) - 1 without calling libm::exp.
    if is_spot || !any_overlay {
        let ub_cost = if is_spot { cost } else { spot_cost };
        if ub_cost < 0.0 {
            let ub = if ub_cost >= -0.05 {
                let x = -ub_cost;
                1000.0 * x * (1.0 + 0.55 * x)
            } else {
                1000.0 * ((-ub_cost).exp() - 1.0)
            };
            if !arena_cands.accepts(-ub) {
                return false;
            }
        } else {
            return false;
        }
    }
    // Probe 2 WETH first; expand to 50/300/1000 WETH on deep pools via concavity bounds,
    // or fall back to 0.25/0.05/0.001 WETH on medium/small pools.
    let p2 = U256::from(2_000_000_000_000_000_000u128);
    let g2 = probe_cycle_ro(graph, overlay, math, edges, p2).saturating_sub(p2);
    let best_probe = if !g2.is_zero() {
        let g2_eth = super::fast_math::u256_to_f64(g2) / 1e18;
        let p3 = U256::from(50_000_000_000_000_000_000u128);
        let g3 = if arena_cands.accepts(-(25.0 * g2_eth)) {
            probe_cycle_ro(graph, overlay, math, edges, p3).saturating_sub(p3)
        } else {
            U256::ZERO
        };
        let mut best = g2.max(g3);
        if g3 < g2 && arena_cands.accepts(-(6.0 * g2_eth)) {
            let pm12 = U256::from(12_000_000_000_000_000_000u128);
            let gm12 = probe_cycle_ro(graph, overlay, math, edges, pm12).saturating_sub(pm12);
            best = best.max(gm12);
        }
        if g3 > g2.saturating_mul(U256::from(2u64)) {
            let g3_eth = super::fast_math::u256_to_f64(g3) / 1e18;
            if arena_cands.accepts(-(6.0 * g3_eth)) {
                let p4 = U256::from(300_000_000_000_000_000_000u128);
                let g4 = probe_cycle_ro(graph, overlay, math, edges, p4).saturating_sub(p4);
                best = best.max(g4);
                if g4 < g3 && arena_cands.accepts(-(3.0 * g3_eth)) {
                    let pm120 = U256::from(120_000_000_000_000_000_000u128);
                    let gm120 = probe_cycle_ro(graph, overlay, math, edges, pm120).saturating_sub(pm120);
                    best = best.max(gm120);
                } else if g4 > g3.saturating_mul(U256::from(2u64)) {
                    let g4_eth = super::fast_math::u256_to_f64(g4) / 1e18;
                    if arena_cands.accepts(-(3.4 * g4_eth)) {
                        let p5 = U256::from(1_000_000_000_000_000_000_000u128);
                        let g5 = probe_cycle_ro(graph, overlay, math, edges, p5).saturating_sub(p5);
                        best = best.max(g5);
                    }
                }
            }
        }
        best
    } else if probe_mode == 0 {
        return false;
    } else if probe_mode == 1 {
        let pm5 = U256::from(500_000_000_000_000_000u128);
        let gm5 = probe_cycle_ro(graph, overlay, math, edges, pm5).saturating_sub(pm5);
        if !gm5.is_zero() {
            gm5
        } else {
            let pm = U256::from(250_000_000_000_000_000u128);
            let gm = probe_cycle_ro(graph, overlay, math, edges, pm).saturating_sub(pm);
            if gm.is_zero() { return false; }
            gm
        }
    } else {
        let ex = if cost >= -0.7 { (-cost).exp() - 1.0 } else { 1.0 };
        let ub25 = 0.25 * ex;
        let pm = U256::from(250_000_000_000_000_000u128);
        let gm = if arena_cands.accepts(-ub25) {
            probe_cycle_ro(graph, overlay, math, edges, pm).saturating_sub(pm)
        } else {
            U256::ZERO
        };
        if !gm.is_zero() {
            gm
        } else {
            let ub05 = 0.05 * ex;
            if !arena_cands.accepts(-ub05) {
                return false;
            }
            let p1 = U256::from(50_000_000_000_000_000u128);
            let g1 = probe_cycle_ro(graph, overlay, math, edges, p1).saturating_sub(p1);
            if !g1.is_zero() {
                g1
            } else {
                let ub001 = 0.001 * ex;
                if !arena_cands.accepts(-ub001) {
                    return false;
                }
                let p0 = U256::from(1_000_000_000_000_000u128);
                let g0 = probe_cycle_ro(graph, overlay, math, edges, p0).saturating_sub(p0);
                if g0.is_zero() { return false; }
                g0
            }
        }
    };
    let rank_cost = -(super::fast_math::u256_to_f64(best_probe) / 1e18);
    if !arena_cands.accepts(rank_cost) {
        return false;
    }
    let mut cand = CandidateCycle::EMPTY;
    cand.len = n as u8;
    cand.state = CAND_FRESH;
    cand.touched = touched;
    cand.cost = rank_cost;
    cand.sig = sig;
    cand.edges[..n].copy_from_slice(edges);
    let bucket = ((pools[0] as u32) << 16) | (pools[n - 1] as u32);
    arena_cands.insert_bucketed(cand, bucket)
}

pub fn plan<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    params: &StrategyParams,
    math: &M,
    arena: &mut SearchArena,
) -> PlanOutput {
    let t0 = Instant::now();
    // Search, ranking and sizing probe through the tick-walking f64 hybrid; accepted cycles are re-quoted and
    // applied with the exact `math`, so planned amounts and routes stay exact-integer.
    let hy = HybridMath(math);
    let p = params.clamped();
    assert!(graph.token_count <= MAX_TOKENS && graph.edge_count <= MAX_EDGES && graph.pool_count <= MAX_POOLS);
    assert!(ctx.touched_count <= MAX_TOUCHED_POOLS);
    assert!(arena.dirty_count == 0, "overlay must be clean between plans");

    let mut out = PlanOutput::default();
    out.pools_scanned = graph.pool_count as u32;
    arena.cands.reset(p.max_candidates as usize);
    arena.selected_count = 0;
    for i in 0..ctx.touched_count {
        arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
    }

    let mut evaluated = 0u32;
    if let Some(weth) = graph.find_token(crate::limits::addrs::WETH) {
        let mut st = StackState {
            applied: 0,
            steps_used: 0,
            resizes_left: p.max_resizes as usize,
            max_cycles: p.max_cycles_per_tx as usize,
            epoch: 0,
        };
        arena.scale_cache_len = 0;
        for e in 0..graph.edge_count {
            arena.eff[e] = graph.edges[e].neg_log_rate;
        }
        // Fast idle-block gate on spot rates (~7 us on quiet blocks): skip everything if no negative cycle exists.
        let gate_ok = !(p.spfa_gate && spfa_converged(graph, arena));
        if gate_ok {
            let step_bound_init = is_deep_plan(st.max_cycles);
            compute_token_units(graph, &hy, arena, weth, step_bound_init);
            // Multi-pass: each pass searches at liquidity-aware scales (deep -> spot) so dust pools
            // cannot poison shortest-path/beam searches, then stacks and reprices dirty pools.
            // Multi-round unified-scale search with step reservation:
            // - Round 0: (25 WETH, 5 WETH) unified discovery; reserves step headroom for deeper rounds.
            // - Round 1 (only when Round 0 stacked cycles): post-overlay 5 WETH scale pass so dust pools cannot
            //   hide newly exposed medium/deep arbs; skipped with zero overhead on small/noisy blocks.
            // - Subsequent rounds: spot discovery with dirty-edge repricing fills remaining steps to MAX_STEPS_PER_TX.
            let step_bound = is_deep_plan(st.max_cycles);
            let base_dens = if step_bound { 48 } else { 44 };
            evaluated += run_search_passes(graph, ctx, &p, math, &hy, arena, &mut st, weth, step_bound, base_dens, 6, false);
            if step_bound && arena.selected_count >= 2 {
                let mut total_gross = U256::ZERO;
                for i in 0..arena.selected_count {
                    let sc = &arena.selected[i];
                    if sc.amount_out > sc.amount_in {
                        total_gross = total_gross.saturating_add(sc.amount_out - sc.amount_in);
                    }
                }
                let high_val = total_gross >= U256::from(500_000_000_000_000_000u128);
                let big_val = total_gross >= U256::from(2_000_000_000_000_000_000u128);
                if big_val || (high_val && st.steps_used >= 52) {
                    evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, 0, 6, false);
                }
                if big_val {
                    evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, MAX_STEPS_PER_TX, 6, false);
                    evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, base_dens, 8, false);
                    if st.applied >= st.max_cycles {
                        evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, base_dens, 6, true);
                        evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, 0, 6, true);
                        evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, MAX_STEPS_PER_TX, 6, true);
                        evaluated += try_alt_ordering(graph, ctx, &p, math, &hy, arena, &mut st, weth, base_dens, 8, true);
                    }
                }
                let capped = st.steps_used >= 52;
                if arena.selected_count >= 5 && (high_val || big_val) {
                    evaluated += lns_polish_step_capped(graph, ctx, &p, math, &hy, arena, &mut st, weth, capped, high_val, big_val);
                }
                if high_val {
                    if p.max_hops < 5 && st.applied < st.max_cycles && st.resizes_left > 0 {
                        evaluated += five_hop_topup(graph, ctx, &p, math, &hy, arena, &mut st, weth);
                    }
                    let mut spliced = false;
                    if arena.selected_count >= 2 {
                        let (se, did_splice) = splice_weth_bridge_cycles(graph, ctx, &p, math, &hy, arena, &mut st, weth);
                        evaluated += se;
                        spliced = did_splice;
                    }
                    if st.steps_used >= 52 && arena.selected_count >= 4 {
                        evaluated += ruin_exact_marginal_step_capped(graph, ctx, &p, math, &hy, arena, &mut st, weth);
                    }
                    if spliced && st.steps_used >= 52 && arena.selected_count >= 2 {
                        let (se2, _) = splice_weth_bridge_cycles(graph, ctx, &p, math, &hy, arena, &mut st, weth);
                        evaluated += se2;
                    }
                }
            }
            if step_bound && arena.selected_count >= 1 {
                let steps_before_fin = st.steps_used;
                let coalesced = if arena.selected_count >= 2 {
                    coalesce_duplicate_cycles(graph, ctx, math, arena, &mut st)
                } else {
                    false
                };
                if arena.selected_count >= 2 {
                    let (oe, _) = reoptimize_selected(graph, ctx, &p, math, &hy, arena, &mut st, 0, 12, 16384);
                    evaluated += oe;
                }
                if (coalesced || st.steps_used < steps_before_fin) && st.steps_used + 2 <= MAX_STEPS_PER_TX && st.applied < st.max_cycles && st.resizes_left > 0 {
                    evaluated += post_freed_refill(graph, ctx, &p, math, &hy, arena, &mut st, weth);
                }
                evaluated += polish_unshared_exact(graph, ctx, &p, math, arena);
                let mut steps_before_pol = 0usize;
                for i in 0..arena.selected_count {
                    steps_before_pol += arena.selected[i].len as usize;
                }
                if arena.selected_count >= 2 {
                    evaluated += polish_shared_exact::<M, false>(graph, ctx, &p, math, arena);
                }
                // Strictly-monotonic post-polish structural & fine-ratio refinement (zero-regression guarantee).
                let mut total_gross_post = U256::ZERO;
                let mut steps_after_pol = 0usize;
                for i in 0..arena.selected_count {
                    let sc = &arena.selected[i];
                    steps_after_pol += sc.len as usize;
                    if sc.amount_out > sc.amount_in {
                        total_gross_post = total_gross_post.saturating_add(sc.amount_out - sc.amount_in);
                    }
                }
                let run_post_polish = total_gross_post >= U256::from(500_000_000_000_000_000u128);
                if run_post_polish && arena.selected_count >= 2 {
                    evaluated += post_polish_refine(
                        graph, ctx, &p, math, &hy, arena, &mut st, weth, steps_before_pol, steps_after_pol,
                    );
                } else if arena.selected_count >= 2 && total_gross_post >= U256::from(50_000_000_000_000_000u128) {
                    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
                    let snap_sel = arena.selected;
                    let snap_m = arena.selected_count;
                    let snap_net = exact_selected_net(graph, gas_price, arena);
                    let snap_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
                    evaluated += polish_shared_exact::<M, true>(graph, ctx, &p, math, arena);
                    if arena.selected_count < snap_m {
                        evaluated += polish_unshared_exact(graph, ctx, &p, math, arena);
                    }
                    let cur_net = exact_selected_net(graph, gas_price, arena);
                    let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
                    if cur_net <= snap_net || cur_full.net <= snap_full.net {
                        arena.selected = snap_sel;
                        arena.selected_count = snap_m;
                    }
                }
            }
        }
        if arena.selected_count >= 2 {
            evaluated += enforce_tx_gas_cap(graph, ctx, &p, math, arena);
        }
        out.cycles_evaluated = evaluated;
    }

    // Reset overlay and touched_mark BEFORE route assembly / split-hop / multi-root search
    // so optimize_split_hop and search_non_weth_roots always quote against clean pre-trade pool state.
    for i in 0..arena.dirty_count {
        arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
    }
    for i in 0..ctx.touched_count {
        arena.touched_mark[ctx.touched_pools[i].0 as usize] = false;
    }
    arena.reset_overlay();

    if arena.selected_count > 0 {
        assemble_route(graph, ctx, &p, math, arena, &mut out);
    }
    // Multi-root cycle search (USDC, USDT, WBTC) so non-WETH cycles are never missed.
    if out.route_count < MAX_CALLS_PER_PLAN {
        evaluated += search_non_weth_roots(graph, ctx, &p, math, arena, &mut out);
    }
    out.cycles_evaluated = evaluated;
    out.plan_us = t0.elapsed().as_micros() as u64;
    out
}

/// Re-price every edge of an overlay-dirty pool from its post-trade state into arena.eff.
fn reprice_dirty_edges<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena) {
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        if let Some(pool) = &arena.overlay[e.pool_id.0 as usize] {
            arena.eff[i] = if pool.active && e.active { math.spot_neg_log_rate(pool, e) } else { 1.0e9 };
        }
    }
}

/// Estimate the raw token amount equivalent to 1 WETH for every token within 2 hops of WETH.
/// Zero allocation, O(E) bounded by MAX_EDGES. Prefers deep pools (10 WETH quote >= 5x 1 WETH quote)
/// so dust pools cannot distort token unit scales.
fn compute_token_units<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, hop3: bool) {
    let tc = graph.token_count;
    for t in 0..tc {
        arena.tok_unit[t] = U256::ZERO;
        arena.tok_deep[t] = false;
    }
    let one_weth = U256::from(1_000_000_000_000_000_000u128);
    let ten_weth = U256::from(10_000_000_000_000_000_000u128);
    let w = weth.0 as usize;
    arena.tok_unit[w] = one_weth;
    arena.tok_deep[w] = true;

    // Hop 1: direct WETH -> token edges
    for &ei in graph.outgoing_edges(weth) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token == weth {
            continue;
        }
        let pool = graph.pool(e.pool_id);
        if !pool.active {
            continue;
        }
        let out1 = math.quote(pool, e, one_weth);
        if out1.is_zero() {
            continue;
        }
        let out10 = math.quote(pool, e, ten_weth);
        let is_deep = out10 >= out1.saturating_mul(U256::from(5u64));
        let v = e.to_token.0 as usize;
        if (is_deep && !arena.tok_deep[v]) || (is_deep == arena.tok_deep[v] && out1 > arena.tok_unit[v]) {
            arena.tok_unit[v] = out1;
            arena.tok_deep[v] = is_deep;
        }
    }

    // Hop 2: propagate 1-WETH unit to tokens not yet reached directly from WETH, preferring deep pools.
    let mut hop1_reached = [false; MAX_TOKENS];
    for t in 0..tc {
        hop1_reached[t] = !arena.tok_unit[t].is_zero();
    }
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        if !e.active || e.from_token == weth || e.to_token == weth {
            continue;
        }
        let u = e.from_token.0 as usize;
        let v = e.to_token.0 as usize;
        if !hop1_reached[u] || hop1_reached[v] {
            continue;
        }
        let unit_u = arena.tok_unit[u];
        let pool = graph.pool(e.pool_id);
        if !pool.active {
            continue;
        }
        let out1 = math.quote(pool, e, unit_u);
        if out1.is_zero() {
            continue;
        }
        let is_deep = arena.tok_deep[u];
        if (is_deep && !arena.tok_deep[v]) || (is_deep == arena.tok_deep[v] && out1 > arena.tok_unit[v]) {
            arena.tok_unit[v] = out1;
            arena.tok_deep[v] = is_deep;
        }
    }

    // Hops 3..=5: propagate 1-WETH unit to deep tokens (ERC-4626 / Curve / stablecoin chains).
    if !hop3 {
        return;
    }
    let mut prev_reached = [false; MAX_TOKENS];
    for _hop in 3..=5 {
        for t in 0..tc {
            prev_reached[t] = !arena.tok_unit[t].is_zero();
        }
        let mut any_new = false;
        for i in 0..graph.edge_count {
            let e = &graph.edges[i];
            if !e.active || e.from_token == weth || e.to_token == weth {
                continue;
            }
            let u = e.from_token.0 as usize;
            let v = e.to_token.0 as usize;
            if !prev_reached[u] || prev_reached[v] {
                continue;
            }
            let unit_u = arena.tok_unit[u];
            let pool = graph.pool(e.pool_id);
            if !pool.active {
                continue;
            }
            let out1 = math.quote(pool, e, unit_u);
            if out1.is_zero() {
                continue;
            }
            let is_deep = arena.tok_deep[u];
            if (is_deep && !arena.tok_deep[v]) || (is_deep == arena.tok_deep[v] && out1 > arena.tok_unit[v]) {
                arena.tok_unit[v] = out1;
                arena.tok_deep[v] = is_deep;
                any_new = true;
            }
        }
        if !any_new {
            break;
        }
    }
}

/// Re-price every active edge in arena.eff using its real quoted rate at scale_num / scale_den WETH
/// (measured on the current overlay state). Pools without depth at this scale suffer steep slippage
/// or return 0 (DEAD_EDGE_COST), keeping dust pools out of shortest-path and beam search.
#[inline]
fn edge_cost_at_scale<M: VenueMath>(
    pool: &PoolEntry,
    e: &Edge,
    math: &M,
    unit: U256,
    unit_f: f64,
    scale_den: u128,
    num: U256,
    den: U256,
    scale_f: f64,
    is_overlay: bool,
) -> f64 {
    if !e.active || !pool.active {
        return DEAD_EDGE_COST;
    }
    if unit.is_zero() {
        return if is_overlay { math.spot_neg_log_rate(pool, e) } else { e.neg_log_rate };
    }
    match &pool.data {
        PoolData::UniV2(s) => {
            let in_f = unit_f * scale_f;
            let (rin, rout) = if e.zero_for_one { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
            if !(in_f >= 1.0) || rin == 0 || rout == 0 || s.fee_ppm >= 1_000_000 {
                return DEAD_EDGE_COST;
            }
            let fee_num = (1_000_000u64 - s.fee_ppm as u64) as f64;
            let r = (rout as f64) * fee_num / ((rin as f64) * 1_000_000.0 + in_f * fee_num);
            if !(r > 0.0 && r * in_f >= 1.0 && r.is_finite()) {
                return DEAD_EDGE_COST;
            }
            let c = -r.ln();
            return if c.is_finite() { c } else { DEAD_EDGE_COST };
        }
        PoolData::UniV3(s) => {
            let in_f = unit_f * scale_f;
            if !(in_f >= 1.0) {
                return DEAD_EDGE_COST;
            }
            let out_f = cl_walk_out_f64(
                s.sqrt_price_x96,
                s.liquidity,
                s.tick,
                s.fee_ppm,
                view_ticks(&s.ticks, s.tick_count),
                e.zero_for_one,
                in_f,
            );
            let r = if out_f >= 1.0 { out_f / in_f } else { 0.0 };
            let c = if r > 0.0 && r.is_finite() { -r.ln() } else { DEAD_EDGE_COST };
            return if c.is_finite() { c } else { DEAD_EDGE_COST };
        }
        PoolData::UniV4(s) => {
            let in_f = unit_f * scale_f;
            if !(in_f >= 1.0) {
                return DEAD_EDGE_COST;
            }
            let out_f = cl_walk_out_f64(
                s.sqrt_price_x96,
                s.liquidity,
                s.tick,
                s.effective_fee_ppm(),
                view_ticks(&s.ticks, s.tick_count),
                e.zero_for_one,
                in_f,
            );
            let r = if out_f >= 1.0 { out_f / in_f } else { 0.0 };
            let c = if r > 0.0 && r.is_finite() { -r.ln() } else { DEAD_EDGE_COST };
            return if c.is_finite() { c } else { DEAD_EDGE_COST };
        }
        _ => {}
    }
    let amt_in = if scale_den == 1 { unit.saturating_mul(num) } else { unit.saturating_mul(num) / den };
    if amt_in.is_zero() {
        return DEAD_EDGE_COST;
    }
    let amt_out = math.quote(pool, e, amt_in);
    if amt_out.is_zero() {
        return DEAD_EDGE_COST;
    }
    let in_f = u256_to_f64(amt_in);
    let out_f = u256_to_f64(amt_out);
    let r = out_f / in_f;
    let c = if r > 0.0 && r.is_finite() { -r.ln() } else { DEAD_EDGE_COST };
    if c.is_finite() { c } else { DEAD_EDGE_COST }
}

fn reprice_at_scale<M: VenueMath>(
    graph: &PoolGraph,
    math: &M,
    arena: &mut SearchArena,
    scale_num: u128,
    scale_den: u128,
    only_overlay: bool,
) {
    assert!(scale_num > 0 && scale_den > 0);
    let num = U256::from(scale_num);
    let den = U256::from(scale_den);
    let scale_f = (scale_num as f64) / (scale_den as f64);
    let ec = graph.edge_count;

    let mut overlay_only = only_overlay;
    let mut cache_fill_slot: Option<usize> = None;
    if !only_overlay {
        let mut hit_slot = None;
        for s in 0..arena.scale_cache_len {
            if arena.scale_cache_key[s] == (scale_num, scale_den) {
                hit_slot = Some(s);
                break;
            }
        }
        if let Some(slot) = hit_slot {
            arena.eff[..ec].copy_from_slice(&arena.scale_cache_eff[slot][..ec]);
            if arena.dirty_count == 0 {
                return;
            }
            overlay_only = true;
        } else if arena.scale_cache_len < arena.scale_cache_key.len() {
            let slot = arena.scale_cache_len;
            arena.scale_cache_key[slot] = (scale_num, scale_den);
            arena.scale_cache_len += 1;
            cache_fill_slot = Some(slot);
        }
    }

    let mut tok_unit_f = [0.0f64; MAX_TOKENS];
    if !overlay_only {
        for t in 0..graph.token_count {
            let u = arena.tok_unit[t];
            if !u.is_zero() {
                tok_unit_f[t] = u256_to_f64(u);
            }
        }
    }
    for i in 0..ec {
        let e = &graph.edges[i];
        let ov = &arena.overlay[e.pool_id.0 as usize];
        if overlay_only && ov.is_none() {
            continue;
        }
        let from_idx = e.from_token.0 as usize;
        let unit = arena.tok_unit[from_idx];
        let unit_f = if overlay_only {
            if unit.is_zero() { 0.0 } else { u256_to_f64(unit) }
        } else {
            tok_unit_f[from_idx]
        };
        if let Some(slot) = cache_fill_slot {
            let base_pool = graph.pool(e.pool_id);
            let base_cost = edge_cost_at_scale(base_pool, e, math, unit, unit_f, scale_den, num, den, scale_f, false);
            arena.scale_cache_eff[slot][i] = base_cost;
            arena.eff[i] = match ov {
                Some(ov_pool) => edge_cost_at_scale(ov_pool, e, math, unit, unit_f, scale_den, num, den, scale_f, true),
                None => base_cost,
            };
        } else {
            let pool = match ov {
                Some(ov_pool) => ov_pool,
                None => graph.pool(e.pool_id),
            };
            arena.eff[i] = edge_cost_at_scale(pool, e, math, unit, unit_f, scale_den, num, den, scale_f, ov.is_some());
        }
    }
}

/// Deep multi-cycle planning mode (enabled for high-capacity multi-cycle configs such as 16..32 cycles/tx).
#[inline]
const fn is_deep_plan(max_cycles: usize) -> bool {
    max_cycles >= 16
}

/// Fill arena.cands using all enabled strategies. Returns nothing: candidates live in the arena.
fn search_candidates<M: VenueMath>(graph: &PoolGraph, math: &M, p: &StrategyParams, arena: &mut SearchArena, weth: TokenId, has_touched: bool, probe_mode: u8) {
    let tc = graph.token_count;
    let thr = p.min_neg_log_threshold;
    let maxh = p.max_hops as usize;
    let deep = is_deep_plan((p.max_cycles_per_tx as usize).min(MAX_CYCLES_PER_PLAN));
    let top_k = if deep { 8 } else { 4 };
    assert!((weth.0 as usize) < tc);
    prepare_weth_maps(graph, arena, weth, top_k);
    if p.enable_direct {
        direct_scan(graph, math, arena, weth, thr, maxh, top_k, probe_mode);
    }
    let need_bk = (p.enable_beam || has_touched) && maxh >= 3;
    if need_bk {
        backward_potentials(graph, arena, weth, maxh);
    }
    if has_touched && maxh >= 5 {
        forward_potentials(graph, arena, weth, maxh);
    }
    if has_touched {
        touched_scan(graph, math, arena, weth, thr, maxh, deep, probe_mode);
    }
    if p.enable_bellman {
        if deep {
            layered_bellman_ford_topk(graph, math, arena, weth, thr, maxh, probe_mode);
        } else {
            layered_bellman_ford(graph, math, arena, weth, thr, maxh, probe_mode);
        }
    }
    if p.enable_beam && maxh >= 3 {
        beam_search(graph, math, arena, weth, thr, maxh, p.beam_width as usize, probe_mode);
    }
}

/// One pass over all edges: best direct WETH->token edge (fwd1) and the two best token->WETH edges
/// over distinct pools (back1/back2).
fn prepare_weth_maps(graph: &PoolGraph, arena: &mut SearchArena, weth: TokenId, top_k: usize) {
    assert!((2..=8).contains(&top_k));
    let last = top_k - 1;
    let tc = graph.token_count;
    for t in 0..tc {
        arena.fwd1[t] = NO_EDGE;
        arena.fwd_top[t][..top_k].fill(NO_EDGE);
        arena.back1[t] = NO_EDGE;
        arena.back2[t] = NO_EDGE;
        arena.back_top[t][..top_k].fill(NO_EDGE);
    }
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        let ec = arena.eff[i];
        if !usable(e, ec) {
            continue;
        }
        if e.from_token == weth && e.to_token != weth {
            let t = e.to_token.0 as usize;
            let slots = &mut arena.fwd_top[t];
            let mut same_pos = None;
            for k in 0..top_k {
                if slots[k] != NO_EDGE && graph.edges[slots[k] as usize].pool_id == e.pool_id {
                    same_pos = Some(k);
                    break;
                }
            }
            if let Some(sp) = same_pos {
                if ec < arena.eff[slots[sp] as usize] {
                    slots[sp] = i as u16;
                    let mut k = sp;
                    while k > 0 && arena.eff[slots[k] as usize] < arena.eff[slots[k - 1] as usize] {
                        slots.swap(k, k - 1);
                        k -= 1;
                    }
                }
            } else if slots[last] == NO_EDGE || ec < arena.eff[slots[last] as usize] {
                slots[last] = i as u16;
                let mut k = last;
                while k > 0 && (slots[k - 1] == NO_EDGE || arena.eff[slots[k] as usize] < arena.eff[slots[k - 1] as usize]) {
                    slots.swap(k, k - 1);
                    k -= 1;
                }
            }
            arena.fwd1[t] = slots[0];
        } else if e.to_token == weth && e.from_token != weth {
            let t = e.from_token.0 as usize;
            let slots = &mut arena.back_top[t];
            let mut same_pos = None;
            for k in 0..top_k {
                if slots[k] != NO_EDGE && graph.edges[slots[k] as usize].pool_id == e.pool_id {
                    same_pos = Some(k);
                    break;
                }
            }
            if let Some(sp) = same_pos {
                if ec < arena.eff[slots[sp] as usize] {
                    slots[sp] = i as u16;
                    let mut k = sp;
                    while k > 0 && arena.eff[slots[k] as usize] < arena.eff[slots[k - 1] as usize] {
                        slots.swap(k, k - 1);
                        k -= 1;
                    }
                }
            } else if slots[last] == NO_EDGE || ec < arena.eff[slots[last] as usize] {
                slots[last] = i as u16;
                let mut k = last;
                while k > 0 && (slots[k - 1] == NO_EDGE || arena.eff[slots[k] as usize] < arena.eff[slots[k - 1] as usize]) {
                    slots.swap(k, k - 1);
                    k -= 1;
                }
            }
            arena.back1[t] = slots[0];
            arena.back2[t] = slots[1];
        }
    }
}

/// SPFA from a virtual all-zero source over the whole graph. Returns true iff it provably converged
/// (queue drained within budget with no suspicious relax counts), i.e. no negative cycle exists.
fn spfa_converged(graph: &PoolGraph, arena: &mut SearchArena) -> bool {
    let tc = graph.token_count;
    let qcap = MAX_TOKENS * 2;
    for t in 0..tc {
        arena.dist[t] = 0.0;
        arena.in_queue[t] = true;
        arena.relax_count[t] = 0;
        arena.queue[t] = t as u16;
    }
    let (mut head, mut tail, mut qlen) = (0usize, tc % qcap, tc);
    let budget = MAX_BELLMAN_ITERS * graph.edge_count.max(1);
    let mut work = 0usize;
    while qlen > 0 {
        if work >= budget {
            return false;
        }
        let u = arena.queue[head] as usize;
        head = (head + 1) % qcap;
        qlen -= 1;
        arena.in_queue[u] = false;
        let du = arena.dist[u];
        let adj = graph.outgoing_edges(TokenId(u as u16));
        work += adj.len() + 1;
        for &ei in adj {
            let e = &graph.edges[ei as usize];
            let ec = arena.eff[ei as usize];
            if !usable(e, ec) {
                continue;
            }
            let v = e.to_token.0 as usize;
            let nd = du + ec;
            if nd < arena.dist[v] - SPFA_EPS {
                arena.dist[v] = nd;
                arena.relax_count[v] += 1;
                if arena.relax_count[v] > SPFA_RELAX_CAP {
                    return false;
                }
                if !arena.in_queue[v] {
                    assert!(qlen < MAX_TOKENS);
                    arena.in_queue[v] = true;
                    arena.queue[tail] = v as u16;
                    tail = (tail + 1) % qcap;
                    qlen += 1;
                }
            }
        }
    }
    true
}

/// Direct 2-hop (WETH->A->WETH) and 3-hop (WETH->A->B->WETH) scans: the classic single-swap backruns.
fn direct_scan<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, top_k: usize, probe_mode: u8) {
    let adj_w = graph.outgoing_edges(weth);
    for &e1i in adj_w {
        let e1 = &graph.edges[e1i as usize];
        if !usable(e1, arena.eff[e1i as usize]) || e1.to_token == weth {
            continue;
        }
        let a = e1.to_token;
        let c1 = arena.eff[e1i as usize];
        for &e2i in graph.outgoing_edges(a) {
            let e2 = &graph.edges[e2i as usize];
            if !usable(e2, arena.eff[e2i as usize]) || e2.pool_id == e1.pool_id {
                continue;
            }
            let c2 = c1 + arena.eff[e2i as usize];
            if e2.to_token == weth {
                if c2 < -thr {
                    consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &[e1i, e2i], thr, probe_mode);
                }
                continue;
            }
            if maxh < 3 {
                continue;
            }
            let b = e2.to_token.0 as usize;
            for &be in &arena.back_top[b][..top_k] {
                if be == NO_EDGE || !(c2 + arena.eff[be as usize] < -thr) {
                    break;
                }
                let e3 = &graph.edges[be as usize];
                if e3.pool_id == e1.pool_id || e3.pool_id == e2.pool_id {
                    continue;
                }
                consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &[e1i, e2i, be], thr, probe_mode);
            }
        }
    }
}

/// Backward Bellman-Ford over the edge array: bk_dist[v] = cheapest <= maxh-hop walk v -> WETH.
fn backward_potentials(graph: &PoolGraph, arena: &mut SearchArena, weth: TokenId, maxh: usize) {
    let tc = graph.token_count;
    for t in 0..tc {
        arena.bk_dist[t] = INF;
        arena.bk_edge[t] = NO_EDGE;
        arena.bk_hops[t] = 0;
    }
    arena.bk_dist[weth.0 as usize] = 0.0;
    for _pass in 0..MAX_BELLMAN_ITERS {
        let mut changed = false;
        for i in 0..graph.edge_count {
            let e = &graph.edges[i];
            let ec = arena.eff[i];
            if !usable(e, ec) || e.from_token == weth {
                continue;
            }
            let to = e.to_token.0 as usize;
            let dt = arena.bk_dist[to];
            if dt == INF {
                continue;
            }
            let hops = arena.bk_hops[to] as usize + 1;
            if hops > maxh - 1 {
                continue;
            }
            let nd = ec + dt;
            let f = e.from_token.0 as usize;
            if nd < arena.bk_dist[f] - 1.0e-12 {
                arena.bk_dist[f] = nd;
                arena.bk_edge[f] = i as u16;
                arena.bk_hops[f] = hops as u8;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Forward Bellman-Ford over the edge array: fwd_dist[u] = cheapest <= (maxh-1)-hop walk WETH -> ... -> u.
fn forward_potentials(graph: &PoolGraph, arena: &mut SearchArena, weth: TokenId, maxh: usize) {
    let tc = graph.token_count;
    for t in 0..tc {
        arena.fwd_dist[t] = INF;
        arena.fwd_edge[t] = NO_EDGE;
        arena.fwd_hops[t] = 0;
    }
    arena.fwd_dist[weth.0 as usize] = 0.0;
    for _pass in 0..MAX_BELLMAN_ITERS {
        let mut changed = false;
        for i in 0..graph.edge_count {
            let e = &graph.edges[i];
            let ec = arena.eff[i];
            if !usable(e, ec) || e.to_token == weth {
                continue;
            }
            let from = e.from_token.0 as usize;
            let df = arena.fwd_dist[from];
            if df == INF {
                continue;
            }
            let hops = arena.fwd_hops[from] as usize + 1;
            if hops > maxh - 1 {
                continue;
            }
            let nd = df + ec;
            let to = e.to_token.0 as usize;
            if nd < arena.fwd_dist[to] - 1.0e-12 {
                arena.fwd_dist[to] = nd;
                arena.fwd_edge[to] = i as u16;
                arena.fwd_hops[to] = hops as u8;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Cycles through edges of pools touched this block: WETH -> ... -> u -(touched)-> v -> ... -> WETH,
/// pairing both top direct WETH->u entries and multi-hop forward-potential entries with direct and backward-potential exits.
fn touched_scan<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, deep: bool, probe_mode: u8) {
    let mut tmp = [0u16; MAX_HOPS];
    let max_entries = if deep { 6 } else { 3 };
    let max_exits = if deep { 8 } else { 3 };
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        if !usable(e, arena.eff[i]) || !arena.touched_mark[e.pool_id.0 as usize] {
            continue;
        }
        const WETH_ENTRY: [u16; 1] = [NO_EDGE];
        let entries: &[u16] = if e.from_token == weth {
            &WETH_ENTRY
        } else {
            &arena.fwd_top[e.from_token.0 as usize][..max_entries]
        };
        let entry_cnt = entries.len();
        let ec = arena.eff[i];
        let to_idx = e.to_token.0 as usize;
        let bk_to = arena.bk_dist[to_idx];
        for ei_slot in 0..entry_cnt {
            let mut n = 0usize;
            let mut c_pre = ec;
            if e.from_token != weth {
                let f = entries[ei_slot];
                if f == NO_EDGE {
                    break;
                }
                if graph.edges[f as usize].pool_id == e.pool_id {
                    continue;
                }
                c_pre += arena.eff[f as usize];
                tmp[n] = f;
                n += 1;
            }
            tmp[n] = i as u16;
            n += 1;
            if e.to_token == weth {
                if c_pre < -thr {
                    consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..n], thr, probe_mode);
                }
                continue;
            }
            // Direct exits v -> WETH over top distinct pools (sorted ascending by eff cost)
            if n < maxh {
                for &be in &arena.back_top[to_idx][..max_exits] {
                    if be == NO_EDGE || !(c_pre + arena.eff[be as usize] < -thr) {
                        break;
                    }
                    tmp[n] = be;
                    consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..n + 1], thr, probe_mode);
                }
            }
            // Multi-hop backward-potential exit v -> ... -> WETH
            if bk_to == INF || !(c_pre + bk_to < -thr) {
                continue;
            }
            let mut bn = n;
            let mut t = e.to_token;
            let mut ok = true;
            for _ in 0..MAX_HOPS {
                if t == weth {
                    break;
                }
                let be = arena.bk_edge[t.0 as usize];
                if be == NO_EDGE || bn >= maxh {
                    ok = false;
                    break;
                }
                tmp[bn] = be;
                bn += 1;
                t = graph.edges[be as usize].to_token;
            }
            if ok && t == weth {
                consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..bn], thr, probe_mode);
            }
        }
        // Multi-hop forward-potential entry (active in 5-hop appended pass): WETH -> ... -> u -(touched)-> v -> ... -> WETH
        let from_idx = e.from_token.0 as usize;
        let fh = arena.fwd_hops[from_idx] as usize;
        let fd = arena.fwd_dist[from_idx];
        if maxh >= 5 && e.from_token != weth && fh >= 2 && fh + 1 <= maxh && fd < INF {
            let mut prefix = [0u16; MAX_HOPS];
            let mut cur_t = e.from_token;
            let mut ok = true;
            for step in (0..fh).rev() {
                let fe = arena.fwd_edge[cur_t.0 as usize];
                if fe == NO_EDGE {
                    ok = false;
                    break;
                }
                if graph.edges[fe as usize].pool_id == e.pool_id {
                    ok = false;
                    break;
                }
                prefix[step] = fe;
                cur_t = graph.edges[fe as usize].from_token;
            }
            if ok && cur_t == weth {
                for step in 0..fh {
                    tmp[step] = prefix[step];
                }
                tmp[fh] = i as u16;
                let n = fh + 1;
                let c_pre = fd + ec;
                if e.to_token == weth {
                    if c_pre < -thr {
                        consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..n], thr, probe_mode);
                    }
                } else {
                    if n < maxh {
                        for &be in &arena.back_top[to_idx][..max_exits] {
                            if be == NO_EDGE || !(c_pre + arena.eff[be as usize] < -thr) {
                                break;
                            }
                            tmp[n] = be;
                            consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..n + 1], thr, probe_mode);
                        }
                    }
                    if bk_to != INF && c_pre + bk_to < -thr {
                        let mut bn = n;
                        let mut t = e.to_token;
                        let mut bok = true;
                        for _ in 0..MAX_HOPS {
                            if t == weth {
                                break;
                            }
                            let be = arena.bk_edge[t.0 as usize];
                            if be == NO_EDGE || bn >= maxh {
                                bok = false;
                                break;
                            }
                            tmp[bn] = be;
                            bn += 1;
                            t = graph.edges[be as usize].to_token;
                        }
                        if bok && t == weth {
                            consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..bn], thr, probe_mode);
                        }
                    }
                }
            }
        }
    }
}

/// Hop-layered Bellman-Ford from WETH: exact cheapest k-hop walk to every token for k <= maxh, and
/// every edge back into WETH is closed against the layer before it (diverse candidates per layer).
fn layered_bellman_ford<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, probe_mode: u8) {
    let tc = graph.token_count;
    let w = weth.0 as usize;
    assert!(maxh <= MAX_HOPS);
    for t in 0..tc {
        arena.layer_dist[0][t] = INF;
        arena.layer_edge[0][t] = NO_EDGE;
    }
    arena.layer_dist[0][w] = 0.0;
    let mut tmp = [0u16; MAX_HOPS];
    for k in 1..=maxh {
        let is_last = k == maxh;
        if !is_last {
            for t in 0..tc {
                arena.layer_dist[k][t] = INF;
                arena.layer_edge[k][t] = NO_EDGE;
            }
        }
        let (prev_layers, cur_layers) = arena.layer_dist.split_at_mut(k);
        let prev = &prev_layers[k - 1];
        let cur = &mut cur_layers[0];
        let mut any = false;
        for u in 0..tc {
            let d = prev[u];
            if d == INF {
                continue;
            }
            for &ei in graph.outgoing_edges(TokenId(u as u16)) {
                let e = &graph.edges[ei as usize];
                let v = e.to_token.0 as usize;
                if is_last && v != w {
                    continue;
                }
                let ec = arena.eff[ei as usize];
                if !usable(e, ec) {
                    continue;
                }
                let nd = d + ec;
                if v == w {
                    if k >= 2 && nd < -thr {
                        // Rebuild the prefix path (layers k-1 .. 1) and close with this edge.
                        let mut t = u;
                        let mut ok = true;
                        for j in (1..k).rev() {
                            let pe = arena.layer_edge[j][t];
                            if pe == NO_EDGE {
                                ok = false;
                                break;
                            }
                            tmp[j - 1] = pe;
                            t = graph.edges[pe as usize].from_token.0 as usize;
                        }
                        if ok && t == w {
                            tmp[k - 1] = ei;
                            consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..k], thr, probe_mode);
                        }
                    }
                    continue;
                }
                if nd < cur[v] {
                    cur[v] = nd;
                    arena.layer_edge[k][v] = ei;
                    any = true;
                }
            }
        }
        if !any {
            break;
        }
    }
}

/// Top-K hop-layered Bellman-Ford from WETH (deep mode): keeps up to LAYER_TOP_K distinct-last-pool
/// cheapest k-hop walks per token so dominant pools cannot shadow alternative multi-hop paths or cause
/// closing-edge pool collisions.
fn layered_bellman_ford_topk<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, probe_mode: u8) {
    let tc = graph.token_count;
    let w = weth.0 as usize;
    assert!(maxh <= MAX_HOPS);
    for t in 0..tc {
        arena.layer_dist_k[0][t] = [INF; LAYER_TOP_K];
        arena.layer_edge_k[0][t] = [NO_EDGE; LAYER_TOP_K];
        arena.layer_prev_k[0][t] = [0; LAYER_TOP_K];
    }
    arena.layer_dist_k[0][w][0] = 0.0;
    let mut tmp = [0u16; MAX_HOPS];
    for k in 1..=maxh {
        let is_last = k == maxh;
        if !is_last {
            for t in 0..tc {
                arena.layer_dist_k[k][t] = [INF; LAYER_TOP_K];
                arena.layer_edge_k[k][t] = [NO_EDGE; LAYER_TOP_K];
                arena.layer_prev_k[k][t] = [0; LAYER_TOP_K];
            }
        }
        let mut any = false;
        for u in 0..tc {
            if arena.layer_dist_k[k - 1][u][0] == INF {
                continue;
            }
            let out_edges = graph.outgoing_edges(TokenId(u as u16));
            for s in 0..LAYER_TOP_K {
                let d = arena.layer_dist_k[k - 1][u][s];
                if d == INF {
                    break;
                }
                let prev_edge = if k >= 2 { arena.layer_edge_k[k - 1][u][s] } else { NO_EDGE };
                let prev_pool = if prev_edge != NO_EDGE { Some(graph.edges[prev_edge as usize].pool_id) } else { None };
                for &ei in out_edges {
                    let e = &graph.edges[ei as usize];
                    let v = e.to_token.0 as usize;
                    if is_last && v != w {
                        continue;
                    }
                    let ec = arena.eff[ei as usize];
                    if !usable(e, ec) {
                        continue;
                    }
                    if prev_pool == Some(e.pool_id) {
                        continue;
                    }
                    let nd = d + ec;
                    if v == w {
                        if k >= 2 && nd < -thr {
                            let mut t = u;
                            let mut slot = s;
                            let mut ok = true;
                            for j in (1..k).rev() {
                                let pe = arena.layer_edge_k[j][t][slot];
                                if pe == NO_EDGE {
                                    ok = false;
                                    break;
                                }
                                tmp[j - 1] = pe;
                                slot = arena.layer_prev_k[j][t][slot] as usize;
                                t = graph.edges[pe as usize].from_token.0 as usize;
                            }
                            if ok && t == w {
                                tmp[k - 1] = ei;
                                consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..k], thr, probe_mode);
                            }
                        }
                        continue;
                    }
                    // Insert into top-K walks at (k, v), deduplicated by last-edge pool_id.
                    let dists = &mut arena.layer_dist_k[k][v];
                    if nd >= dists[LAYER_TOP_K - 1] {
                        continue;
                    }
                    let edges = &mut arena.layer_edge_k[k][v];
                    let prevs = &mut arena.layer_prev_k[k][v];
                    let mut same_slot = None;
                    for q in 0..LAYER_TOP_K {
                        if edges[q] != NO_EDGE && graph.edges[edges[q] as usize].pool_id == e.pool_id {
                            same_slot = Some(q);
                            break;
                        }
                    }
                    if let Some(sq) = same_slot {
                        if nd < dists[sq] {
                            dists[sq] = nd;
                            edges[sq] = ei;
                            prevs[sq] = s as u8;
                            let mut q = sq;
                            while q > 0 && dists[q] < dists[q - 1] {
                                dists.swap(q, q - 1);
                                edges.swap(q, q - 1);
                                prevs.swap(q, q - 1);
                                q -= 1;
                            }
                            any = true;
                        }
                    } else if nd < dists[LAYER_TOP_K - 1] {
                        let last = LAYER_TOP_K - 1;
                        dists[last] = nd;
                        edges[last] = ei;
                        prevs[last] = s as u8;
                        let mut q = last;
                        while q > 0 && dists[q] < dists[q - 1] {
                            dists.swap(q, q - 1);
                            edges.swap(q, q - 1);
                            prevs.swap(q, q - 1);
                            q -= 1;
                        }
                        any = true;
                    }
                }
            }
        }
        if !any {
            break;
        }
    }
}

/// Beam search from WETH ranked by (cost so far + backward potential of the frontier token); nodes that
/// cannot possibly close below the threshold are pruned, so the beam only follows promising chains.
fn beam_search<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, width: usize, probe_mode: u8) {
    assert!((1..=MAX_BEAM_WIDTH).contains(&width));
    let mut cur_len = 1usize;
    arena.beam_cur[0] = super::BeamNode::EMPTY;
    arena.beam_cur[0].tok = weth.0;
    let mut tmp = [0u16; MAX_HOPS];
    let mut tok_cnts = [0u8; MAX_TOKENS];
    let tok_cap = if width >= 96 {
        if probe_mode == 2 { 6u8 } else { 10u8 }
    } else if width >= 48 {
        if probe_mode == 2 { 4u8 } else { 6u8 }
    } else {
        3u8
    };
    let tc = graph.token_count;
    for depth in 0..maxh {
        let mut next_len = 0usize;
        tok_cnts[..tc].fill(0);
        for bi in 0..cur_len {
            let node = arena.beam_cur[bi];
            let nlen = node.len as usize;
            for &ei in graph.outgoing_edges(TokenId(node.tok)) {
                let e = &graph.edges[ei as usize];
                let ec = arena.eff[ei as usize];
                if !usable(e, ec) {
                    continue;
                }
                let nc = node.cost + ec;
                let v = e.to_token;
                if v == weth {
                    if nlen >= 1 && nc < -thr {
                        tmp[..nlen].copy_from_slice(&node.edges[..nlen]);
                        tmp[nlen] = ei;
                        consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..nlen + 1], thr, probe_mode);
                    }
                    continue;
                }
                if depth + 1 >= maxh {
                    continue;
                }
                let bk = arena.bk_dist[v.0 as usize];
                if bk == INF {
                    continue;
                }
                let score = nc + bk;
                if !(score < -thr) {
                    continue;
                }
                if next_len == width && score >= arena.beam_next[next_len - 1].score {
                    continue;
                }
                // simple-path check against the node's chain
                let mut dup = false;
                for q in 0..nlen {
                    let pe = &graph.edges[node.edges[q] as usize];
                    if pe.to_token == v || pe.pool_id == e.pool_id {
                        dup = true;
                        break;
                    }
                }
                if dup {
                    continue;
                }
                // Limit per-token fanout in beam_next so one token with many pools cannot crowd out others.
                let v_idx = v.0 as usize;
                if tok_cnts[v_idx] >= tok_cap {
                    let mut ws = next_len;
                    for q in (0..next_len).rev() {
                        if arena.beam_next[q].tok == v.0 {
                            ws = q;
                            break;
                        }
                    }
                    assert!(ws < next_len);
                    if score >= arena.beam_next[ws].score {
                        continue;
                    }
                    let mut pos = ws;
                    while pos > 0 && arena.beam_next[pos - 1].score > score {
                        arena.beam_next[pos] = arena.beam_next[pos - 1];
                        pos -= 1;
                    }
                    let mut nn = node;
                    nn.tok = v.0;
                    nn.len = (nlen + 1) as u8;
                    nn.cost = nc;
                    nn.score = score;
                    nn.edges[nlen] = ei;
                    arena.beam_next[pos] = nn;
                    continue;
                }
                if next_len == width {
                    let evicted = arena.beam_next[width - 1].tok as usize;
                    tok_cnts[evicted] = tok_cnts[evicted].saturating_sub(1);
                }
                let mut pos = if next_len < width { next_len } else { width - 1 };
                while pos > 0 && arena.beam_next[pos - 1].score > score {
                    arena.beam_next[pos] = arena.beam_next[pos - 1];
                    pos -= 1;
                }
                let mut nn = node;
                nn.tok = v.0;
                nn.len = (nlen + 1) as u8;
                nn.cost = nc;
                nn.score = score;
                nn.edges[nlen] = ei;
                arena.beam_next[pos] = nn;
                tok_cnts[v_idx] = tok_cnts[v_idx].saturating_add(1);
                if next_len < width {
                    next_len += 1;
                }
            }
        }
        if next_len == 0 {
            break;
        }
        std::mem::swap(&mut arena.beam_cur, &mut arena.beam_next);
        cur_len = next_len;
    }
}

/// Size the best candidates and stack them greedily (lazy greedy on post-trade overlay state).
/// Returns the number of sizings performed.
fn stack_cycles<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    fast: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    pass: usize,
    reserve_steps: usize,
    tail_floor_wei: i128,
    tail_frac_div: i128,
    density_from_steps: usize,
    cycle_evict: bool,
) -> (u32, bool) {
    let n = arena.cands.len;
    assert!(n >= 1 && n <= MAX_CANDIDATES);
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return (0, false);
    }

    // Rank: lowest cost first (plus density-ranked quota once steps fill up in step-bound mode).
    let step_bound = is_deep_plan(st.max_cycles);
    let k_cap = if !step_bound && pass >= 3 { (p.size_top_k as usize / 2).max(8) } else { p.size_top_k as usize };
    let k = k_cap.min(n);
    let k_gross = if step_bound && st.steps_used >= 16 && k < n { (k * 2) / 3 } else { k };
    for i in 0..n {
        arena.order[i] = i as u16;
        arena.cands.items[i].state = CAND_DEAD;
    }
    for r in 0..k_gross {
        let mut best = r;
        let mut best_key = INF;
        for j in r..n {
            let c = &arena.cands.items[arena.order[j] as usize];
            let key = if c.touched { c.cost - TOUCHED_BONUS } else { c.cost };
            if key < best_key {
                best_key = key;
                best = j;
            }
        }
        arena.order.swap(r, best);
    }
    for r in k_gross..k {
        let mut best = r;
        let mut best_key = INF;
        for j in r..n {
            let c = &arena.cands.items[arena.order[j] as usize];
            let base_k = if c.touched { c.cost - TOUCHED_BONUS } else { c.cost };
            let key = base_k / (c.len as f64).max(1.0);
            if key < best_key {
                best_key = key;
                best = j;
            }
        }
        arena.order.swap(r, best);
    }

    let mut evaluated = 0u32;
    let mult = p.min_profit_gas_mult;
    // Fresh sizing of the top-K on clean state.
    for r in 0..k {
        let ci = arena.order[r] as usize;
        let len = arena.cands.items[ci].len as usize;
        let mut gas = 0u32;
        if mult <= 1.0 {
            let mut seen_p = [PoolId(u16::MAX); MAX_HOPS];
            let mut seen_n = 0usize;
            for q in 0..len {
                let e = &graph.edges[arena.cands.items[ci].edges[q] as usize];
                let pid = e.pool_id;
                let mut warm = arena.overlay[pid.0 as usize].is_some();
                if !warm {
                    for s in 0..seen_n {
                        if seen_p[s] == pid {
                            warm = true;
                            break;
                        }
                    }
                    if !warm && seen_n < MAX_HOPS {
                        seen_p[seen_n] = pid;
                        seen_n += 1;
                    }
                }
                gas = gas.saturating_add(exact_step_gas(graph.pool(pid).kind, warm) as u32);
            }
        } else {
            for q in 0..len {
                let e = &graph.edges[arena.cands.items[ci].edges[q] as usize];
                gas += step_gas(graph.pool(e.pool_id).kind);
            }
        }
        let edges = arena.cands.items[ci].edges;
        let sized = size_cycle(graph, &arena.overlay, fast, &edges[..len], min_in, max_in, p);
        evaluated += 1;
        let c = &mut arena.cands.items[ci];
        c.gas = gas;
        if let Some(s) = sized {
            let cost = (gas as u128).saturating_mul(gas_price) as f64 * mult;
            let net = s.profit.saturating_sub(cost as i128);
            if net > 0 {
                c.amount_in = s.amount_in;
                c.amount_out = s.amount_out;
                c.net = net;
                c.state = CAND_SIZED;
                c.sized_epoch = st.applied as u16;
            }
        }
    }

    // Lazy-greedy stacking.
    let max_cycles = st.max_cycles;
    let mut resizes_left = st.resizes_left;
    let mut steps_used = st.steps_used;
    let mut applied = st.applied;
    let mut stacked_net: i128 = 0;
    let mut epoch = st.epoch;
    let step_bound = is_deep_plan(max_cycles);
    let mut evict_left: usize = if step_bound { if reserve_steps == MAX_STEPS_PER_TX { 40 } else { 12 } } else { 0 };
    let mut cleared_pools = [PoolId(0); MAX_STEPS_PER_TX];
    let mut cleared_count: usize = 0;

    if epoch > 0 {
        for i in 0..n {
            if arena.cands.items[i].state == CAND_SIZED {
                arena.cands.items[i].sized_epoch = epoch;
            }
        }
    }
    for i in 0..arena.selected_count {
        let sc = &arena.selected[i];
        stacked_net = stacked_net.saturating_add(profit_wei_i128(sc.amount_in, sc.amount_out));
    }
    let mut hit_reserve = false;
    for _iter in 0..STACK_ITER_CAP {
        if applied >= max_cycles && (!cycle_evict || !step_bound || evict_left == 0) {
            break;
        }
        let use_density = steps_used >= density_from_steps && (!cycle_evict || applied < max_cycles);
        let mut best: Option<usize> = None;
        let mut best_score = 0i128;
        let mut best_net = 0i128;
        for i in 0..n {
            let c = &arena.cands.items[i];
            if c.state != CAND_SIZED || c.net <= 0 {
                continue;
            }
            let score = if use_density { c.net / (c.len as i128).max(1) } else { c.net };
            if score > best_score || (score == best_score && c.net > best_net) {
                best_score = score;
                best_net = c.net;
                best = Some(i);
            }
        }
        let Some(bi) = best else { break };
        if steps_used >= reserve_steps {
            let dyn_floor = if tail_frac_div > 0 { stacked_net / tail_frac_div } else { 0 };
            if best_net < tail_floor_wei.max(dyn_floor) {
                hit_reserve = true;
                break;
            }
        }
        let len = arena.cands.items[bi].len as usize;
        let edges = arena.cands.items[bi].edges;
        // Check staleness before eviction so we never evict using an outdated candidate estimate.
        let sized_ep = arena.cands.items[bi].sized_epoch;
        let mut stale = false;
        for q in 0..len {
            let pid = graph.edges[edges[q] as usize].pool_id.0 as usize;
            if arena.pool_epoch[pid] > sized_ep {
                stale = true;
                break;
            }
        }
        if stale {
            if resizes_left == 0 {
                arena.cands.items[bi].state = CAND_DEAD;
                continue;
            }
            resizes_left -= 1;
            evaluated += 1;
            let sized = size_cycle(graph, &arena.overlay, fast, &edges[..len], min_in, max_in, p);
            if mult <= 1.0 {
                let mut g = 0u32;
                let mut seen_p = [PoolId(u16::MAX); MAX_HOPS];
                let mut seen_n = 0usize;
                for q in 0..len {
                    let pid = graph.edges[edges[q] as usize].pool_id;
                    let mut warm = arena.overlay[pid.0 as usize].is_some();
                    if !warm {
                        for s in 0..seen_n {
                            if seen_p[s] == pid {
                                warm = true;
                                break;
                            }
                        }
                        if !warm && seen_n < MAX_HOPS {
                            seen_p[seen_n] = pid;
                            seen_n += 1;
                        }
                    }
                    g = g.saturating_add(exact_step_gas(graph.pool(pid).kind, warm) as u32);
                }
                arena.cands.items[bi].gas = g;
            }
            let gas_cost = (arena.cands.items[bi].gas as u128).saturating_mul(gas_price) as f64 * mult;
            let c = &mut arena.cands.items[bi];
            c.sized_epoch = epoch;
            match sized {
                Some(s) if s.profit.saturating_sub(gas_cost as i128) > 0 => {
                    c.amount_in = s.amount_in;
                    c.amount_out = s.amount_out;
                    c.net = s.profit.saturating_sub(gas_cost as i128);
                }
                _ => c.state = CAND_DEAD,
            }
            continue; // lazy: re-pick the best after refreshing this one
        }
        if steps_used + len > MAX_STEPS_PER_TX || (cycle_evict && applied >= max_cycles) {
            if evict_left == 0 || arena.selected_count == 0 {
                arena.cands.items[bi].state = CAND_DEAD;
                continue;
            }
            evict_left -= 1;
            let cand_in = arena.cands.items[bi].amount_in;
            let cand_gas_wei = (arena.cands.items[bi].gas as i128).saturating_mul(gas_price as i128);
            let (ev_evals, evicted) = try_knapsack_evict(
                graph,
                ctx,
                math,
                fast,
                arena,
                &edges,
                len,
                cand_in,
                best_net,
                cand_gas_wei,
                min_in,
                max_in,
                max_cycles,
                &mut applied,
                &mut steps_used,
                &mut stacked_net,
                &mut epoch,
                &mut cleared_pools,
                &mut cleared_count,
            );
            evaluated += ev_evals;
            arena.cands.items[bi].state = if evicted { CAND_USED } else { CAND_DEAD };
            continue;
        }
        // The first cycle must also pay for the flash-loan wrapper gas.
        if applied == 0 {
            let wrapper = (BASE_GAS as u128).saturating_mul(gas_price) as f64 * mult;
            if (best_net as f64) <= wrapper {
                break;
            }
        }
        // Verify exact profitability before mutating overlay so rejected cycles never leave dirty state.
        let amount_in = arena.cands.items[bi].amount_in;
        let mut leg_outs = [U256::ZERO; MAX_HOPS];
        let mut amt = amount_in;
        for q in 0..len {
            let e = graph.edges[edges[q] as usize];
            let outq = math.quote(pool_state(graph, &arena.overlay, e.pool_id), &e, amt);
            leg_outs[q] = outq;
            amt = outq;
            if amt.is_zero() {
                break;
            }
        }
        if amt <= amount_in {
            arena.cands.items[bi].state = CAND_DEAD;
            continue;
        }
        // accept: apply to overlay (O(hops), zero alloc) and record
        epoch = epoch.saturating_add(1);
        let mut cur_in = amount_in;
        for q in 0..len {
            let e = graph.edges[edges[q] as usize];
            let pid = e.pool_id.0 as usize;
            let outq = leg_outs[q];
            if arena.overlay[pid].is_none() {
                assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                arena.overlay[pid] = Some(*graph.pool(e.pool_id));
                arena.dirty_pools[arena.dirty_count] = e.pool_id;
                arena.dirty_count += 1;
            }
            if let Some(slot) = arena.overlay[pid].as_mut() {
                math.apply(slot, &e, cur_in, outq);
                arena.pool_epoch[pid] = epoch;
            }
            cur_in = outq;
        }
        let si = arena.selected_count;
        assert!(si < MAX_CYCLES_PER_PLAN);
        arena.selected[si] = SelectedCycle { len: len as u8, edges, amount_in, amount_out: amt };
        arena.selected_count += 1;
        stacked_net = stacked_net.saturating_add(profit_wei_i128(amount_in, amt));
        arena.cands.items[bi].state = CAND_USED;
        applied += 1;
        steps_used += len;
    }
    for ci in 0..cleared_count {
        let raw = cleared_pools[ci].0 as usize;
        if arena.overlay[raw].is_none() {
            arena.pool_epoch[raw] = 0;
        }
    }
    st.applied = applied;
    st.steps_used = steps_used;
    st.resizes_left = resizes_left;
    st.epoch = epoch;
    let _ = (simulate_cycle::<M>, BASE_GAS);
    (evaluated, hit_reserve)
}

/// Exact-replay 1-for-1 / 1-for-2 knapsack eviction when the 64-step ceiling blocks a stronger cycle.
/// Zero heap allocations; commits only on strict exact-math total net profit improvement.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn try_knapsack_evict<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    math: &M,
    fast: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    cand_edges: &[u16; MAX_HOPS],
    cand_len: usize,
    cand_in: U256,
    cand_net: i128,
    cand_gas_wei: i128,
    min_in: U256,
    max_in: U256,
    max_cycles: usize,
    applied: &mut usize,
    steps_used: &mut usize,
    stacked_net: &mut i128,
    epoch: &mut u16,
    cleared_pools: &mut [PoolId; MAX_STEPS_PER_TX],
    cleared_count: &mut usize,
) -> (u32, bool) {
    let m = arena.selected_count;
    let need = (*steps_used + cand_len).saturating_sub(MAX_STEPS_PER_TX);
    let need_cycles = (*applied + 1).saturating_sub(max_cycles);
    if m == 0 || (need == 0 && need_cycles == 0) {
        return (0, false);
    }
    let gas_price = (ctx.base_fee_wei + ctx.priority_fee_wei) as i128;

    let mut sel_net = [0i128; MAX_CYCLES_PER_PLAN];
    let mut sel_gas = [0i128; MAX_CYCLES_PER_PLAN];
    let mut sel_len = [0usize; MAX_CYCLES_PER_PLAN];
    let mut shares_cand = [false; MAX_CYCLES_PER_PLAN];
    let mut old_total_net: i128 = 0;

    for i in 0..m {
        let sc = &arena.selected[i];
        let l = sc.len as usize;
        sel_len[i] = l;
        let mut g: u64 = 0;
        let mut sh = false;
        for q in 0..l {
            let pid = graph.edges[sc.edges[q] as usize].pool_id;
            g = g.saturating_add(step_gas(graph.pool(pid).kind) as u64);
            if !sh {
                for cq in 0..cand_len {
                    if graph.edges[cand_edges[cq] as usize].pool_id == pid {
                        sh = true;
                        break;
                    }
                }
            }
        }
        let gw = (g as i128).saturating_mul(gas_price);
        let ni = profit_wei_i128(sc.amount_in, sc.amount_out).saturating_sub(gw);
        sel_gas[i] = gw;
        sel_net[i] = ni;
        shares_cand[i] = sh;
        old_total_net = old_total_net.saturating_add(ni);
    }

    let mut sets: [(usize, usize, usize, i128, bool); 12] = [(usize::MAX, usize::MAX, usize::MAX, i128::MAX, false); 12];
    let mut nsets = 0usize;
    let push_set = |sets: &mut [(usize, usize, usize, i128, bool); 12], nsets: &mut usize, a: usize, b: usize, c: usize, net: i128, sh: bool| {
        if *nsets >= sets.len() || a == usize::MAX {
            return;
        }
        for k in 0..*nsets {
            if sets[k].0 == a && sets[k].1 == b && sets[k].2 == c {
                return;
            }
        }
        sets[*nsets] = (a, b, c, net, sh);
        *nsets += 1;
    };

    let mut best1 = usize::MAX;
    let mut best1_net = i128::MAX;
    let mut best1_sh = usize::MAX;
    let mut best1_sh_net = i128::MAX;
    let mut best1_dens = usize::MAX;
    let mut best1_dens_score = i128::MAX;
    for i in 0..m {
        if need_cycles <= 1 && sel_len[i] >= need {
            if sel_net[i] < best1_net {
                best1_net = sel_net[i];
                best1 = i;
            }
            if shares_cand[i] && sel_net[i] < best1_sh_net {
                best1_sh_net = sel_net[i];
                best1_sh = i;
            }
            let dens = sel_net[i] / (sel_len[i] as i128).max(1);
            if dens < best1_dens_score {
                best1_dens_score = dens;
                best1_dens = i;
            }
        }
    }
    if best1 != usize::MAX {
        push_set(&mut sets, &mut nsets, best1, usize::MAX, usize::MAX, best1_net, shares_cand[best1]);
    }
    if best1_sh != usize::MAX {
        push_set(&mut sets, &mut nsets, best1_sh, usize::MAX, usize::MAX, best1_sh_net, true);
    }
    if best1_dens != usize::MAX {
        push_set(&mut sets, &mut nsets, best1_dens, usize::MAX, usize::MAX, sel_net[best1_dens], shares_cand[best1_dens]);
    }
    // Also consider up to 2 additional shared-pool single-cycle victims (e.g. a larger cycle draining cand's pool).
    let mut extra_sh = 0usize;
    for i in 0..m {
        if need_cycles <= 1 && shares_cand[i] && sel_len[i] >= need && i != best1 && i != best1_sh && extra_sh < 2 {
            push_set(&mut sets, &mut nsets, i, usize::MAX, usize::MAX, sel_net[i], true);
            extra_sh += 1;
        }
    }
    let mut best2 = (usize::MAX, usize::MAX);
    let mut best2_net = i128::MAX;
    let mut best2_sh = false;
    let mut best2_cp = (usize::MAX, usize::MAX);
    let mut best2_cp_net = i128::MAX;
    let mut best2_dens = (usize::MAX, usize::MAX);
    let mut best2_dens_score = i128::MAX;
    let mut best2_dens_net = i128::MAX;
    let mut best2_dens_sh = false;
    for i in 0..m {
        for j in (i + 1)..m {
            let pair_len = sel_len[i] + sel_len[j];
            if need_cycles <= 2 && pair_len >= need {
                let s = sel_net[i].saturating_add(sel_net[j]);
                let sh = shares_cand[i] || shares_cand[j];
                if s < best2_net {
                    best2_net = s;
                    best2 = (i, j);
                    best2_sh = sh;
                }
                if sh && s < best2_cp_net {
                    best2_cp_net = s;
                    best2_cp = (i, j);
                }
                let pd = s / (pair_len as i128).max(1);
                if pd < best2_dens_score {
                    best2_dens_score = pd;
                    best2_dens = (i, j);
                    best2_dens_net = s;
                    best2_dens_sh = sh;
                }
            }
        }
    }
    if best2.0 != usize::MAX && (best1 == usize::MAX || best2_net < best1_net) {
        push_set(&mut sets, &mut nsets, best2.0, best2.1, usize::MAX, best2_net, best2_sh);
    }
    if best2_cp.0 != usize::MAX {
        push_set(&mut sets, &mut nsets, best2_cp.0, best2_cp.1, usize::MAX, best2_cp_net, true);
    }
    if best2_dens.0 != usize::MAX {
        push_set(&mut sets, &mut nsets, best2_dens.0, best2_dens.1, usize::MAX, best2_dens_net, best2_dens_sh);
    }
    if need >= 5 && m >= 3 {
        // Cheapest 3-cycle eviction (e.g. three 2-hop dust cycles to fit a 6-8 hop cycle).
        let mut ord = [0usize; MAX_CYCLES_PER_PLAN];
        for i in 0..m {
            ord[i] = i;
        }
        // Selection sort for top-6 cheapest cycles (m <= 32, zero alloc).
        let lim = m.min(6);
        for a in 0..lim {
            let mut min_k = a;
            for b in (a + 1)..m {
                if sel_net[ord[b]] < sel_net[ord[min_k]] {
                    min_k = b;
                }
            }
            ord.swap(a, min_k);
        }
        let mut best3 = (usize::MAX, usize::MAX, usize::MAX);
        let mut best3_net = i128::MAX;
        let mut best3_sh = false;
        for a in 0..lim {
            for b in (a + 1)..lim {
                for c in (b + 1)..lim {
                    let (i, j, k) = (ord[a], ord[b], ord[c]);
                    if sel_len[i] + sel_len[j] + sel_len[k] >= need {
                        let s = sel_net[i].saturating_add(sel_net[j]).saturating_add(sel_net[k]);
                        if s < best3_net {
                            best3_net = s;
                            best3 = (i, j, k);
                            best3_sh = shares_cand[i] || shares_cand[j] || shares_cand[k];
                        }
                    }
                }
            }
        }
        if best3.0 != usize::MAX && best3_net < best1_net.min(best2_net) {
            push_set(&mut sets, &mut nsets, best3.0, best3.1, best3.2, best3_net, best3_sh);
        }
    }

    let mut evals: u32 = 0;
    let mut win_e1 = usize::MAX;
    let mut win_e2 = usize::MAX;
    let mut win_e3 = usize::MAX;
    let mut win_cand_in = U256::ZERO;
    let mut win_total_net = old_total_net;

    const EVICT_MULTS_SH: [u64; 12] = [25, 50, 75, 100, 150, 225, 350, 600, 1000, 2000, 4000, 8000];
    const EVICT_REFINE: [u64; 4] = [75, 88, 114, 133];

    for si in 0..nsets {
        let (e1, e2, e3, rem_net, sh) = sets[si];
        // For non-shared victims, cand cannot grow beyond its current size; for shared victims,
        // cand was sized on a drained pool and may unlock 10x-100x more profit once the victim is removed.
        if !sh && rem_net >= cand_net.saturating_mul(2) {
            continue;
        }
        let mut d = 0usize;
        for i in 0..m {
            if i == e1 || i == e2 || i == e3 {
                continue;
            }
            let sc = &arena.selected[i];
            for q in 0..(sc.len as usize) {
                let pid = graph.edges[sc.edges[q] as usize].pool_id;
                let raw = pid.0 as usize;
                if arena.opt_pool_idx[raw] == u8::MAX {
                    arena.opt_pool_idx[raw] = d as u8;
                    arena.opt_pids[d] = pid;
                    arena.opt_work[d] = Some(*graph.pool(pid));
                    d += 1;
                }
            }
        }
        for q in 0..cand_len {
            let pid = graph.edges[cand_edges[q] as usize].pool_id;
            let raw = pid.0 as usize;
            if arena.opt_pool_idx[raw] == u8::MAX {
                arena.opt_pool_idx[raw] = d as u8;
                arena.opt_pids[d] = pid;
                arena.opt_work[d] = Some(*graph.pool(pid));
                d += 1;
            }
        }

        let mut total_net: i128 = 0;
        for i in 0..m {
            if i == e1 || i == e2 || i == e3 {
                continue;
            }
            let sc = arena.selected[i];
            let l = sc.len as usize;
            let mut leg_outs = [U256::ZERO; MAX_HOPS];
            let mut amt = sc.amount_in;
            for q in 0..l {
                let e = &graph.edges[sc.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let outq = match arena.opt_work[li].as_ref() {
                    Some(pool) => fast.quote(pool, e, amt),
                    None => U256::ZERO,
                };
                leg_outs[q] = outq;
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            evals += 1;
            let ni = profit_wei_i128(sc.amount_in, amt).saturating_sub(sel_gas[i]);
            if amt > sc.amount_in && ni > 0 {
                let mut cur_in = sc.amount_in;
                for q in 0..l {
                    let e = &graph.edges[sc.edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = leg_outs[q];
                    if let Some(pool) = arena.opt_work[li].as_mut() {
                        fast.apply(pool, e, cur_in, outq);
                    }
                    cur_in = outq;
                }
                total_net = total_net.saturating_add(ni);
            }
        }

        let mut best_c_in = U256::ZERO;
        let mut best_c_net: i128 = 0;
        let mults: &[u64] = if sh { &EVICT_MULTS_SH } else { &[100] };
        let mut last_try = U256::ZERO;
        for &mul in mults {
            let try_in = if mul == 100 {
                cand_in
            } else {
                (cand_in.saturating_mul(U256::from(mul)) / U256::from(100u64)).clamp(min_in, max_in)
            };
            if try_in.is_zero() || try_in == last_try {
                continue;
            }
            last_try = try_in;
            let mut amt = try_in;
            for q in 0..cand_len {
                let e = &graph.edges[cand_edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let outq = match arena.opt_work[li].as_ref() {
                    Some(pool) => fast.quote(pool, e, amt),
                    None => U256::ZERO,
                };
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            evals += 1;
            let cn = profit_wei_i128(try_in, amt).saturating_sub(cand_gas_wei);
            if amt > try_in && cn > best_c_net {
                best_c_net = cn;
                best_c_in = try_in;
            }
        }
        if sh {
            const SH_ANCHORS_WETH: [u128; 4] = [1, 5, 25, 100];
            for &aw in &SH_ANCHORS_WETH {
                let try_in = U256::from(aw.saturating_mul(1_000_000_000_000_000_000u128)).clamp(min_in, max_in);
                if try_in.is_zero() || try_in == best_c_in {
                    continue;
                }
                let mut amt = try_in;
                for q in 0..cand_len {
                    let e = &graph.edges[cand_edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = match arena.opt_work[li].as_ref() {
                        Some(pool) => fast.quote(pool, e, amt),
                        None => U256::ZERO,
                    };
                    amt = outq;
                    if amt.is_zero() {
                        break;
                    }
                }
                evals += 1;
                let cn = profit_wei_i128(try_in, amt).saturating_sub(cand_gas_wei);
                if amt > try_in && cn > best_c_net {
                    best_c_net = cn;
                    best_c_in = try_in;
                }
            }
        }
        if sh && !best_c_in.is_zero() && total_net.saturating_add(best_c_net.saturating_mul(2)) > win_total_net {
            let anchor = best_c_in;
            for &mul in &EVICT_REFINE {
                let try_in = (anchor.saturating_mul(U256::from(mul)) / U256::from(100u64)).clamp(min_in, max_in);
                if try_in.is_zero() || try_in == best_c_in {
                    continue;
                }
                let mut amt = try_in;
                for q in 0..cand_len {
                    let e = &graph.edges[cand_edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = match arena.opt_work[li].as_ref() {
                        Some(pool) => fast.quote(pool, e, amt),
                        None => U256::ZERO,
                    };
                    amt = outq;
                    if amt.is_zero() {
                        break;
                    }
                }
                evals += 1;
                let cn = profit_wei_i128(try_in, amt).saturating_sub(cand_gas_wei);
                if amt > try_in && cn > best_c_net {
                    best_c_net = cn;
                    best_c_in = try_in;
                }
            }
        }

        for k in 0..d {
            arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
        }

        if best_c_net > 0 {
            let trial_net = total_net.saturating_add(best_c_net);
            if trial_net > win_total_net {
                win_total_net = trial_net;
                win_e1 = e1;
                win_e2 = e2;
                win_e3 = e3;
                win_cand_in = best_c_in;
            }
        }
    }

    if win_e1 == usize::MAX || win_cand_in.is_zero() {
        return (evals, false);
    }

    // Verify exact-math improvement in opt_work BEFORE mutating arena.overlay.
    let mut d = 0usize;
    for i in 0..m {
        if i == win_e1 || i == win_e2 || i == win_e3 {
            continue;
        }
        let sc = &arena.selected[i];
        for q in 0..(sc.len as usize) {
            let pid = graph.edges[sc.edges[q] as usize].pool_id;
            let raw = pid.0 as usize;
            if arena.opt_pool_idx[raw] == u8::MAX {
                arena.opt_pool_idx[raw] = d as u8;
                arena.opt_pids[d] = pid;
                arena.opt_work[d] = Some(*graph.pool(pid));
                d += 1;
            }
        }
    }
    for q in 0..cand_len {
        let pid = graph.edges[cand_edges[q] as usize].pool_id;
        let raw = pid.0 as usize;
        if arena.opt_pool_idx[raw] == u8::MAX {
            arena.opt_pool_idx[raw] = d as u8;
            arena.opt_pids[d] = pid;
            arena.opt_work[d] = Some(*graph.pool(pid));
            d += 1;
        }
    }

    let mut new_sel = [SelectedCycle::EMPTY; MAX_CYCLES_PER_PLAN];
    let mut new_m = 0usize;
    let mut new_steps = 0usize;
    let mut new_stacked: i128 = 0;
    let mut exact_total_net: i128 = 0;

    for i in 0..m {
        if i == win_e1 || i == win_e2 || i == win_e3 {
            continue;
        }
        let sc = arena.selected[i];
        let l = sc.len as usize;
        let mut leg_outs = [U256::ZERO; MAX_HOPS];
        let mut amt = sc.amount_in;
        for q in 0..l {
            let e = &graph.edges[sc.edges[q] as usize];
            let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
            let outq = match arena.opt_work[li].as_ref() {
                Some(pool) => math.quote(pool, e, amt),
                None => U256::ZERO,
            };
            leg_outs[q] = outq;
            amt = outq;
            if amt.is_zero() {
                break;
            }
        }
        let ni = profit_wei_i128(sc.amount_in, amt).saturating_sub(sel_gas[i]);
        if amt > sc.amount_in && ni > 0 {
            let mut cur_in = sc.amount_in;
            for q in 0..l {
                let e = &graph.edges[sc.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let outq = leg_outs[q];
                if let Some(pool) = arena.opt_work[li].as_mut() {
                    math.apply(pool, e, cur_in, outq);
                }
                cur_in = outq;
            }
            new_sel[new_m] = SelectedCycle { len: sc.len, edges: sc.edges, amount_in: sc.amount_in, amount_out: amt };
            new_m += 1;
            new_steps += l;
            new_stacked = new_stacked.saturating_add(profit_wei_i128(sc.amount_in, amt));
            exact_total_net = exact_total_net.saturating_add(ni);
        }
    }

    let mut leg_outs = [U256::ZERO; MAX_HOPS];
    let mut amt = win_cand_in;
    for q in 0..cand_len {
        let e = &graph.edges[cand_edges[q] as usize];
        let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
        let outq = match arena.opt_work[li].as_ref() {
            Some(pool) => math.quote(pool, e, amt),
            None => U256::ZERO,
        };
        leg_outs[q] = outq;
        amt = outq;
        if amt.is_zero() {
            break;
        }
    }
    let cand_exact_net = profit_wei_i128(win_cand_in, amt).saturating_sub(cand_gas_wei);
    if amt > win_cand_in && cand_exact_net > 0 {
        let mut cur_in = win_cand_in;
        for q in 0..cand_len {
            let e = &graph.edges[cand_edges[q] as usize];
            let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
            let outq = leg_outs[q];
            if let Some(pool) = arena.opt_work[li].as_mut() {
                math.apply(pool, e, cur_in, outq);
            }
            cur_in = outq;
        }
        new_sel[new_m] = SelectedCycle {
            len: cand_len as u8,
            edges: *cand_edges,
            amount_in: win_cand_in,
            amount_out: amt,
        };
        new_m += 1;
        new_steps += cand_len;
        new_stacked = new_stacked.saturating_add(profit_wei_i128(win_cand_in, amt));
        exact_total_net = exact_total_net.saturating_add(cand_exact_net);
    }

    if exact_total_net <= old_total_net || new_m == 0 || new_m > max_cycles || new_steps > MAX_STEPS_PER_TX {
        for k in 0..d {
            arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
        }
        return (evals, false);
    }

    let mut old_dirty = [PoolId(0); MAX_STEPS_PER_TX];
    let old_dirty_n = arena.dirty_count;
    for k in 0..old_dirty_n {
        old_dirty[k] = arena.dirty_pools[k];
        arena.overlay[old_dirty[k].0 as usize] = None;
    }
    arena.dirty_count = 0;
    *epoch = epoch.saturating_add(1);

    for k in 0..d {
        let pid = arena.opt_pids[k];
        let raw = pid.0 as usize;
        arena.opt_pool_idx[raw] = u8::MAX;
        // Only mark pools touched by the surviving new_sel cycles as dirty in overlay.
        let mut used = false;
        'outer: for i in 0..new_m {
            let sc = &new_sel[i];
            for q in 0..(sc.len as usize) {
                if graph.edges[sc.edges[q] as usize].pool_id == pid {
                    used = true;
                    break 'outer;
                }
            }
        }
        if used {
            assert!(arena.dirty_count < MAX_STEPS_PER_TX);
            arena.overlay[raw] = arena.opt_work[k];
            arena.dirty_pools[arena.dirty_count] = pid;
            arena.dirty_count += 1;
            arena.pool_epoch[raw] = *epoch;
        }
    }

    for k in 0..old_dirty_n {
        let pid = old_dirty[k];
        let raw = pid.0 as usize;
        if arena.overlay[raw].is_none() {
            arena.pool_epoch[raw] = *epoch;
            if *cleared_count < MAX_STEPS_PER_TX {
                cleared_pools[*cleared_count] = pid;
                *cleared_count += 1;
            }
        }
    }

    for i in 0..new_m {
        arena.selected[i] = new_sel[i];
    }
    arena.selected_count = new_m;
    *applied = new_m;
    *steps_used = new_steps;
    *stacked_net = new_stacked;
    (evals, true)
}

/// Copy only the mutable reserve/price fields between two snapshots of the same pool,
/// avoiding multi-KB `TickEntry` array copies inside search-time re-optimization probes.
#[inline]
fn copy_pool_mutable(dst: &mut PoolEntry, src: &PoolEntry) {
    debug_assert_eq!(dst.id, src.id);
    match (&mut dst.data, &src.data) {
        (PoolData::UniV2(d), PoolData::UniV2(s)) => {
            d.reserve0 = s.reserve0;
            d.reserve1 = s.reserve1;
        }
        (PoolData::RingV2(d), PoolData::RingV2(s)) => {
            d.v2.reserve0 = s.v2.reserve0;
            d.v2.reserve1 = s.v2.reserve1;
            d.backing0 = s.backing0;
            d.backing1 = s.backing1;
        }
        (PoolData::UniV3(d), PoolData::UniV3(s)) => {
            d.sqrt_price_x96 = s.sqrt_price_x96;
            d.liquidity = s.liquidity;
            d.tick = s.tick;
        }
        (PoolData::UniV4(d), PoolData::UniV4(s)) => {
            d.sqrt_price_x96 = s.sqrt_price_x96;
            d.liquidity = s.liquidity;
            d.tick = s.tick;
        }
        (PoolData::CurveStable(d), PoolData::CurveStable(s)) => {
            d.balances = s.balances;
        }
        (PoolData::CurveCrypto(d), PoolData::CurveCrypto(s)) => {
            d.balances = s.balances;
            d.price_scales = s.price_scales;
            d.d = s.d;
        }
        (PoolData::BalancerV2(d), PoolData::BalancerV2(s)) => {
            d.balances = s.balances;
        }
        (PoolData::Erc4626(d), PoolData::Erc4626(s)) => {
            d.total_assets = s.total_assets;
            d.total_supply = s.total_supply;
        }
        (PoolData::LitePsm(d), PoolData::LitePsm(s)) => {
            d.gem_balance = s.gem_balance;
            d.dai_balance = s.dai_balance;
        }
        (PoolData::FluidDex(d), PoolData::FluidDex(s)) => {
            d.col_r0 = s.col_r0;
            d.col_r1 = s.col_r1;
            d.col_i0 = s.col_i0;
            d.col_i1 = s.col_i1;
            d.debt_r0 = s.debt_r0;
            d.debt_r1 = s.debt_r1;
            d.debt_i0 = s.debt_i0;
            d.debt_i1 = s.debt_i1;
        }
        _ => *dst = *src,
    }
}

/// Per-crossed-initialized-tick gas overhead on Uniswap V3/V4 (cold ticks[] SLOAD/SSTORE + bitmap).
const TICK_CROSS_GAS: u64 = 25_000;

/// Venue-calibrated EIP-2929 cold/warm per-step gas matching FlashArb.sol execution paths.
#[inline]
fn exact_step_gas(kind: VenueKind, warm: bool) -> u64 {
    match (kind, warm) {
        (VenueKind::UniV2, false) => 95_000,
        (VenueKind::UniV2, true) => 60_000,
        (VenueKind::UniV3, false) => 118_000,
        (VenueKind::UniV3, true) => 76_000,
        (VenueKind::UniV4, false) => 135_000,
        (VenueKind::UniV4, true) => 90_000,
        (VenueKind::CurveStable, false) => 210_000,
        (VenueKind::CurveStable, true) => 150_000,
        (VenueKind::CurveCrypto, false) => 360_000,
        (VenueKind::CurveCrypto, true) => 265_000,
        (VenueKind::BalancerV2, false) => 175_000,
        (VenueKind::BalancerV2, true) => 125_000,
        (VenueKind::Erc4626, false) => 100_000,
        (VenueKind::Erc4626, true) => 68_000,
        (VenueKind::LitePsm, false) => 95_000,
        (VenueKind::LitePsm, true) => 62_000,
        (VenueKind::RingV2, false) => 210_000,
        (VenueKind::RingV2, true) => 145_000,
        (VenueKind::FluidDex, false) => 135_000,
        (VenueKind::FluidDex, true) => 100_000,
        (VenueKind::Ekubo, false) => 75_000,
        (VenueKind::Ekubo, true) => 48_000,
        (VenueKind::BalancerV3, false) => 95_000,
        (VenueKind::BalancerV3, true) => 62_000,
        (VenueKind::MaverickV2, false) => 115_000,
        (VenueKind::MaverickV2, true) => 75_000,
    }
}

/// Count initialized ticks crossed between initial and post-trade pool states on UniV3/UniV4.
#[inline]
fn count_crossed_ticks(init_pool: &PoolEntry, post_pool: &PoolEntry) -> u64 {
    match (&init_pool.data, &post_pool.data) {
        (PoolData::UniV3(a), PoolData::UniV3(b)) => {
            if a.tick == b.tick {
                return 0;
            }
            let (lo, hi) = if a.tick < b.tick { (a.tick, b.tick) } else { (b.tick, a.tick) };
            let mut c = 0u64;
            for k in 0..(a.tick_count as usize) {
                let t = a.ticks[k].tick;
                if t > lo && t <= hi {
                    c += 1;
                }
            }
            c
        }
        (PoolData::UniV4(a), PoolData::UniV4(b)) => {
            if a.tick == b.tick {
                return 0;
            }
            let (lo, hi) = if a.tick < b.tick { (a.tick, b.tick) } else { (b.tick, a.tick) };
            let mut c = 0u64;
            for k in 0..(a.tick_count as usize) {
                let t = a.ticks[k].tick;
                if t > lo && t <= hi {
                    c += 1;
                }
            }
            c
        }
        _ => 0,
    }
}

/// Replay arena.selected into arena.overlay without mutating selection (zero allocations).
fn sync_overlay_exact<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena) {
    arena.reset_overlay();
    let m = arena.selected_count;
    for i in 0..m {
        let sc = arena.selected[i];
        let l = sc.len as usize;
        let mut amt = sc.amount_in;
        for q in 0..l {
            let e = &graph.edges[sc.edges[q] as usize];
            let raw = e.pool_id.0 as usize;
            if arena.overlay[raw].is_none() {
                assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                arena.overlay[raw] = Some(*graph.pool(e.pool_id));
                arena.dirty_pools[arena.dirty_count] = e.pool_id;
                arena.dirty_count += 1;
            }
            let pool = arena.overlay[raw].as_mut().expect("overlay slot initialized");
            let outq = math.quote(pool, e, amt);
            if outq.is_zero() {
                break;
            }
            math.apply(pool, e, amt, outq);
            amt = outq;
        }
    }
}

/// Exact total net profit (wei after calibrated EIP-2929 venue + tick-crossing gas) across all selected cycles.
fn exact_selected_net(graph: &PoolGraph, gas_price: u128, arena: &SearchArena) -> i128 {
    let mut seen = [PoolId(0); MAX_STEPS_PER_TX];
    let mut seen_n = 0usize;
    let mut total_gross: i128 = 0;
    let mut total_gas: u64 = 0;
    for i in 0..arena.selected_count {
        let sc = &arena.selected[i];
        total_gross = total_gross.saturating_add(profit_wei_i128(sc.amount_in, sc.amount_out));
        for q in 0..(sc.len as usize) {
            let pid = graph.edges[sc.edges[q] as usize].pool_id;
            let mut warm = false;
            for k in 0..seen_n {
                if seen[k] == pid {
                    warm = true;
                    break;
                }
            }
            if !warm && seen_n < MAX_STEPS_PER_TX {
                seen[seen_n] = pid;
                seen_n += 1;
            }
            total_gas = total_gas.saturating_add(exact_step_gas(graph.pool(pid).kind, warm));
        }
    }
    for k in 0..seen_n {
        let pid = seen[k];
        if let Some(post) = &arena.overlay[pid.0 as usize] {
            let ticks = count_crossed_ticks(graph.pool(pid), post);
            total_gas = total_gas.saturating_add(ticks.saturating_mul(TICK_CROSS_GAS));
        }
    }
    let gc = (total_gas as u128).saturating_mul(gas_price);
    let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
    total_gross.saturating_sub(gw)
}

#[derive(Clone, Copy)]
struct FullNetStats {
    net: i128,
    gas: u64,
    cold_pools: u16,
    cold_toks: u16,
}

/// Directional gas-risk commit guard for post-polish structural passes.
/// Gas-neutral/gas-reducing improvements commit strictly on exact_selected_net and full-replay net;
/// gas/cold-slot-increasing changes require a proportional unmodelled-EVM-gas margin.
#[inline]
fn struct_accept(
    cur_net: i128,
    best_net: i128,
    cur: FullNetStats,
    best: FullNetStats,
    gas_price: u128,
) -> bool {
    if cur_net <= best_net {
        return false;
    }
    let gas_inc = cur.gas.saturating_sub(best.gas);
    let pool_inc = cur.cold_pools.saturating_sub(best.cold_pools) as u64;
    let tok_inc = cur.cold_toks.saturating_sub(best.cold_toks) as u64;
    if gas_inc == 0 && pool_inc == 0 && tok_inc == 0 {
        return cur.net > best.net;
    }
    let extra_gas = gas_inc
        .max(100_000)
        .saturating_add(pool_inc.saturating_mul(50_000))
        .saturating_add(tok_inc.saturating_mul(25_000))
        .min(250_000);
    let margin = (extra_gas as u128)
        .saturating_mul(gas_price)
        .min(i128::MAX as u128) as i128;
    cur.net > best.net.saturating_add(margin)
}

/// Full exact replay net profit (wei) with per-step crossed-tick gas and cold non-WETH token gas.
/// Used as a strict high-base-fee commit guard for post-polish structural passes (zero allocations).
fn exact_selected_net_full<M: VenueMath>(
    graph: &PoolGraph,
    gas_price: u128,
    math: &M,
    arena: &mut SearchArena,
    weth: TokenId,
) -> FullNetStats {
    const PER_STEP_TICK_GAS: u64 = 32_000;
    const COLD_TOKEN_GAS: u64 = 25_000;
    arena.reset_overlay();
    let mut seen_pools = [PoolId(0); MAX_STEPS_PER_TX];
    let mut seen_pn = 0usize;
    let mut seen_toks = [TokenId(0); MAX_STEPS_PER_TX];
    let mut seen_tn = 0usize;
    let mut total_gross: i128 = 0;
    let mut total_gas: u64 = 0;
    let m = arena.selected_count;
    for i in 0..m {
        let sc = arena.selected[i];
        let l = sc.len as usize;
        let mut amt = sc.amount_in;
        for q in 0..l {
            let e = &graph.edges[sc.edges[q] as usize];
            let pid = e.pool_id;
            let raw = pid.0 as usize;
            let mut warm_p = false;
            for k in 0..seen_pn {
                if seen_pools[k] == pid {
                    warm_p = true;
                    break;
                }
            }
            if !warm_p && seen_pn < MAX_STEPS_PER_TX {
                seen_pools[seen_pn] = pid;
                seen_pn += 1;
            }
            total_gas = total_gas.saturating_add(exact_step_gas(graph.pool(pid).kind, warm_p));
            for tok in [e.from_token, e.to_token] {
                if tok != weth {
                    let mut warm_t = false;
                    for k in 0..seen_tn {
                        if seen_toks[k] == tok {
                            warm_t = true;
                            break;
                        }
                    }
                    if !warm_t && seen_tn < MAX_STEPS_PER_TX {
                        seen_toks[seen_tn] = tok;
                        seen_tn += 1;
                        total_gas = total_gas.saturating_add(COLD_TOKEN_GAS);
                    }
                }
            }
            if arena.overlay[raw].is_none() {
                assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                arena.overlay[raw] = Some(*graph.pool(pid));
                arena.dirty_pools[arena.dirty_count] = pid;
                arena.dirty_count += 1;
            }
            let pool = arena.overlay[raw].as_mut().expect("overlay slot initialized");
            let pre_tick = match &pool.data {
                PoolData::UniV3(s) => Some(s.tick),
                PoolData::UniV4(s) => Some(s.tick),
                _ => None,
            };
            let outq = math.quote(pool, e, amt);
            if outq.is_zero() {
                amt = U256::ZERO;
                break;
            }
            math.apply(pool, e, amt, outq);
            if let Some(t0) = pre_tick {
                let t1 = match &pool.data {
                    PoolData::UniV3(s) => s.tick,
                    PoolData::UniV4(s) => s.tick,
                    _ => t0,
                };
                if t0 != t1 {
                    let (lo, hi) = if t0 < t1 { (t0, t1) } else { (t1, t0) };
                    let ticks_crossed = match &graph.pool(pid).data {
                        PoolData::UniV3(s) => {
                            let mut c = 0u64;
                            for k in 0..(s.tick_count as usize) {
                                let t = s.ticks[k].tick;
                                if t > lo && t <= hi { c += 1; }
                            }
                            c
                        }
                        PoolData::UniV4(s) => {
                            let mut c = 0u64;
                            for k in 0..(s.tick_count as usize) {
                                let t = s.ticks[k].tick;
                                if t > lo && t <= hi { c += 1; }
                            }
                            c
                        }
                        _ => 0,
                    };
                    total_gas = total_gas.saturating_add(ticks_crossed.saturating_mul(PER_STEP_TICK_GAS));
                }
            }
            amt = outq;
        }
        total_gross = total_gross.saturating_add(profit_wei_i128(sc.amount_in, amt));
    }
    let gc = (total_gas as u128).saturating_mul(gas_price);
    let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
    FullNetStats {
        net: total_gross.saturating_sub(gw),
        gas: total_gas,
        cold_pools: seen_pn as u16,
        cold_toks: seen_tn as u16,
    }
}

/// Same as exact_selected_net, reading post-trade ticks from arena.opt_work (used in polish_shared_exact).
fn exact_selected_net_opt(graph: &PoolGraph, gas_price: u128, arena: &SearchArena) -> i128 {
    let mut seen = [PoolId(0); MAX_STEPS_PER_TX];
    let mut seen_n = 0usize;
    let mut total_gross: i128 = 0;
    let mut total_gas: u64 = 0;
    for i in 0..arena.selected_count {
        let sc = &arena.selected[i];
        total_gross = total_gross.saturating_add(profit_wei_i128(sc.amount_in, sc.amount_out));
        for q in 0..(sc.len as usize) {
            let pid = graph.edges[sc.edges[q] as usize].pool_id;
            let mut warm = false;
            for k in 0..seen_n {
                if seen[k] == pid {
                    warm = true;
                    break;
                }
            }
            if !warm && seen_n < MAX_STEPS_PER_TX {
                seen[seen_n] = pid;
                seen_n += 1;
            }
            total_gas = total_gas.saturating_add(exact_step_gas(graph.pool(pid).kind, warm));
        }
    }
    for k in 0..seen_n {
        let pid = seen[k];
        let li = arena.opt_pool_idx[pid.0 as usize];
        if li != u8::MAX {
            if let Some(post) = &arena.opt_work[li as usize] {
                let ticks = count_crossed_ticks(graph.pool(pid), post);
                total_gas = total_gas.saturating_add(ticks.saturating_mul(TICK_CROSS_GAS));
            }
        }
    }
    let gc = (total_gas as u128).saturating_mul(gas_price);
    let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
    total_gross.saturating_sub(gw)
}

/// Reset the sparse overlay and replay `arena.selected[0..arena.selected_count]` with exact math.
/// Drops any cycle whose replayed net profit is non-positive; zero heap allocations.
fn rebuild_overlay_exact<M: VenueMath>(
    graph: &PoolGraph,
    gas_price: u128,
    math: &M,
    arena: &mut SearchArena,
    st: &mut StackState,
) -> i128 {
    arena.reset_overlay();
    st.epoch = st.epoch.saturating_add(1);
    let m = arena.selected_count;
    let mut out_m = 0usize;
    let mut steps = 0usize;
    let mut total_net: i128 = 0;
    for i in 0..m {
        let sc = arena.selected[i];
        let l = sc.len as usize;
        let mut leg_outs = [U256::ZERO; MAX_HOPS];
        let mut amt = sc.amount_in;
        let mut g: u64 = 0;
        for q in 0..l {
            let e = &graph.edges[sc.edges[q] as usize];
            g = g.saturating_add(step_gas(graph.pool(e.pool_id).kind) as u64);
            let pool = pool_state(graph, &arena.overlay, e.pool_id);
            let outq = math.quote(pool, e, amt);
            leg_outs[q] = outq;
            amt = outq;
            if amt.is_zero() {
                break;
            }
        }
        let gc = (g as u128).saturating_mul(gas_price);
        let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
        let ni = profit_wei_i128(sc.amount_in, amt).saturating_sub(gw);
        if amt > sc.amount_in && ni > 0 {
            let mut cur_in = sc.amount_in;
            for q in 0..l {
                let e = &graph.edges[sc.edges[q] as usize];
                let raw = e.pool_id.0 as usize;
                if arena.overlay[raw].is_none() {
                    assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                    arena.overlay[raw] = Some(*graph.pool(e.pool_id));
                    arena.dirty_pools[arena.dirty_count] = e.pool_id;
                    arena.dirty_count += 1;
                }
                let outq = leg_outs[q];
                let pool = arena.overlay[raw].as_mut().expect("overlay slot initialized");
                math.apply(pool, e, cur_in, outq);
                arena.pool_epoch[raw] = st.epoch;
                cur_in = outq;
            }
            arena.selected[out_m] = SelectedCycle { len: sc.len, edges: sc.edges, amount_in: sc.amount_in, amount_out: amt };
            out_m += 1;
            steps += l;
            total_net = total_net.saturating_add(ni);
        }
    }
    arena.selected_count = out_m;
    st.applied = out_m;
    st.steps_used = steps;
    total_net
}

/// Multi-round liquidity-aware cycle search, stacking, joint re-optimization, and post-cap refill.
fn run_search_passes<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
    step_bound: bool,
    density_from_steps: usize,
    base_bcap: u8,
    cycle_evict: bool,
) -> u32 {
    const ROUND0_SCALES_DEEP: [(u128, u128); 4] = [(300, 1), (100, 1), (25, 1), (5, 1)];
    const ROUND0_SCALES_STD: [(u128, u128); 2] = [(25, 1), (5, 1)];
    const ROUND1_SCALES_DEEP: [(u128, u128); 3] = [(100, 1), (25, 1), (5, 1)];
    const ROUND1_SCALES_STD: [(u128, u128); 1] = [(5, 1)];
    const ROUND2_SCALES_DEEP: [(u128, u128); 3] = [(2, 1), (1, 1), (1, 4)];
    const ROUND2_SCALES_STD: [(u128, u128); 2] = [(1, 1), (1, 4)];

    let pass_limit = if step_bound { MAX_PASSES } else { 10 };
    let mut evaluated = 0u32;
    let mut eff_scale: (u128, u128) = (0, 0);
    let mut full_evict_passes = 0usize;
    let mut diverse_spot_tried = false;
    let mut force_diverse_spot = false;

    for pass in 0..pass_limit {
        let mut cur_gross = U256::ZERO;
        if pass == 1 || pass == 2 {
            for i in 0..arena.selected_count {
                let sc = &arena.selected[i];
                cur_gross = cur_gross.saturating_add(sc.amount_out.saturating_sub(sc.amount_in));
            }
        }
        let is_post_scale_pass = pass == 1 && arena.selected_count > 0 && cur_gross >= U256::from(500_000_000_000_000_000u128);
        let is_mid_scale_pass = step_bound
            && ((pass == 2 && arena.selected_count > 0 && cur_gross >= U256::from(500_000_000_000_000_000u128))
                || (pass == 1 && !is_post_scale_pass));
        let is_spot_pass = pass >= 1 && !is_post_scale_pass && !is_mid_scale_pass;
        let use_diverse_spot = force_diverse_spot && is_spot_pass;
        force_diverse_spot = false;
        let bucket_cap: u8 = if step_bound && (!is_spot_pass || use_diverse_spot) { base_bcap } else { 0 };
        let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
        arena.cands.reset_with_bucket_cap(p.max_candidates as usize, bucket_cap);
        for i in 0..arena.dirty_count {
            arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
        }
        if !is_spot_pass {
            let scales: &[(u128, u128)] = if pass == 0 {
                if step_bound { &ROUND0_SCALES_DEEP } else { &ROUND0_SCALES_STD }
            } else if is_post_scale_pass {
                if step_bound { &ROUND1_SCALES_DEEP } else { &ROUND1_SCALES_STD }
            } else if cur_gross >= U256::from(5_000_000_000_000_000_000u128) {
                &ROUND2_SCALES_DEEP
            } else {
                &ROUND2_SCALES_STD
            };
            for &(sn, sd) in scales {
                let only_overlay = eff_scale == (sn, sd);
                reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                eff_scale = (sn, sd);
                let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                }
            }
        } else {
            if eff_scale != (0, 0) {
                for e in 0..graph.edge_count {
                    arena.eff[e] = graph.edges[e].neg_log_rate;
                }
                eff_scale = (0, 0);
            }
            if arena.dirty_count > 0 {
                reprice_dirty_edges(graph, hy, arena);
            }
            if p.spfa_gate && spfa_converged(graph, arena) {
                if arena.dirty_count > 0 {
                    for i in 0..arena.dirty_count {
                        arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                    }
                    for i in 0..ctx.touched_count {
                        arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                    }
                }
                break;
            }
            search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
        }
        if arena.dirty_count > 0 {
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
            }
            for i in 0..ctx.touched_count {
                arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
            }
        }
        if arena.cands.len == 0 {
            if is_spot_pass {
                break;
            }
            continue;
        }
        let before = arena.selected_count;
        let (reserve_steps, tail_floor_wei, tail_frac_div): (usize, i128, i128) = if step_bound {
            if pass == 0 {
                (48, 30_000_000_000_000_000, 20)
            } else if is_post_scale_pass {
                (80, 15_000_000_000_000_000, 32)
            } else if is_mid_scale_pass {
                (116, 8_000_000_000_000_000, 64)
            } else {
                (MAX_STEPS_PER_TX, 0, 0)
            }
        } else if pass == 0 {
            (44, 30_000_000_000_000_000, 0)
        } else if is_post_scale_pass {
            (52, 15_000_000_000_000_000, 0)
        } else {
            (MAX_STEPS_PER_TX, 0, 0)
        };
        let epoch_before = st.epoch;
        let (sevals, _hit_reserve) = stack_cycles(graph, ctx, p, math, hy, arena, st, pass, reserve_steps, tail_floor_wei, tail_frac_div, density_from_steps, cycle_evict);
        evaluated += sevals;
        let changed = st.epoch != epoch_before;
        let added = arena.selected_count > before;
        if changed && arena.selected_count >= 2 {
            let (sweeps, cap) = if step_bound { (8, 3072) } else { (4, 512) };
            let new_from = if added { before } else { 0 };
            let (opt_evals, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, new_from, sweeps, cap);
            evaluated += opt_evals;
        }
        if st.resizes_left == 0 || (st.applied >= st.max_cycles && (!cycle_evict || !step_bound)) {
            break;
        }
        if !changed && is_spot_pass {
            let mut total_gross = U256::ZERO;
            for i in 0..arena.selected_count {
                let sc = &arena.selected[i];
                if sc.amount_out > sc.amount_in {
                    total_gross = total_gross.saturating_add(sc.amount_out - sc.amount_in);
                }
            }
            if step_bound
                && !diverse_spot_tried
                && st.steps_used + 2 <= MAX_STEPS_PER_TX
                && total_gross >= U256::from(500_000_000_000_000_000u128)
            {
                diverse_spot_tried = true;
                force_diverse_spot = true;
                continue;
            }
            break;
        }
        if st.steps_used + 2 > MAX_STEPS_PER_TX || (cycle_evict && st.applied >= st.max_cycles) {
            if step_bound && full_evict_passes < 2 && (changed || (full_evict_passes == 0 && !is_spot_pass)) {
                full_evict_passes += 1;
            } else {
                break;
            }
        }
    }
    if step_bound && arena.selected_count >= 2 {
        let steps_before_opt = st.steps_used;
        let near_cap = steps_before_opt + 4 >= MAX_STEPS_PER_TX;
        let (f_sweeps, f_cap) = if near_cap { (10, 8192) } else { (8, 4096) };
        let (opt_evals, committed) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, f_sweeps, f_cap);
        evaluated += opt_evals;
        let freed_steps = st.steps_used < steps_before_opt && st.steps_used + 2 <= MAX_STEPS_PER_TX;
        let has_room = st.steps_used + 2 <= MAX_STEPS_PER_TX;
        let mut total_gross = U256::ZERO;
        for i in 0..arena.selected_count {
            let sc = &arena.selected[i];
            if sc.amount_out > sc.amount_in {
                total_gross = total_gross.saturating_add(sc.amount_out - sc.amount_in);
            }
        }
        let high_val = total_gross >= U256::from(500_000_000_000_000_000u128);
        let deep_room_refill = has_room && high_val;
        let cap_evict_refill = near_cap && high_val;
        if (deep_room_refill || cap_evict_refill || (near_cap && committed))
            && st.applied < st.max_cycles
            && st.resizes_left > 0
        {
            const REFILL_SCALES: [(u128, u128); 4] = [(25, 1), (5, 1), (1, 1), (1, 4)];
            let refill_rounds = if deep_room_refill || cap_evict_refill || freed_steps { 2usize } else { 1usize };
            let refill_bcap: u8 = if deep_room_refill || cap_evict_refill { base_bcap } else { 0 };
            for refill in 0..refill_rounds {
                let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
                arena.cands.reset_with_bucket_cap(p.max_candidates as usize, refill_bcap);
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
                }
                if deep_room_refill || cap_evict_refill {
                    let rscales: &[(u128, u128)] = if refill == 0 { &REFILL_SCALES } else { &[(1, 1)] };
                    for &(sn, sd) in rscales {
                        let only_overlay = eff_scale == (sn, sd);
                        reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                        eff_scale = (sn, sd);
                        let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                        if !(p.spfa_gate && spfa_converged(graph, arena)) {
                            search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                        }
                    }
                } else if refill == 0 {
                    let only_overlay = eff_scale == (1, 1);
                    reprice_at_scale(graph, hy, arena, 1, 1, only_overlay);
                    eff_scale = (1, 1);
                    if !(p.spfa_gate && spfa_converged(graph, arena)) {
                        search_candidates(graph, hy, p, arena, weth, had_touched, 1u8);
                    }
                }
                if eff_scale != (0, 0) {
                    for e in 0..graph.edge_count {
                        arena.eff[e] = graph.edges[e].neg_log_rate;
                    }
                    eff_scale = (0, 0);
                }
                if arena.dirty_count > 0 {
                    reprice_dirty_edges(graph, hy, arena);
                }
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
                }
                if arena.dirty_count > 0 {
                    for i in 0..arena.dirty_count {
                        arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                    }
                    for i in 0..ctx.touched_count {
                        arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                    }
                }
                if arena.cands.len == 0 {
                    break;
                }
                let epoch_before = st.epoch;
                let (sevals, _) = stack_cycles(graph, ctx, p, math, hy, arena, st, MAX_PASSES + refill, MAX_STEPS_PER_TX, 0, 0, 0, false);
                evaluated += sevals;
                if st.epoch == epoch_before {
                    break;
                }
                if arena.selected_count >= 2 {
                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                    evaluated += oe;
                }
                if st.applied >= st.max_cycles || st.resizes_left == 0 || ((freed_steps || deep_room_refill) && st.steps_used + 2 > MAX_STEPS_PER_TX) {
                    break;
                }
            }
        }
    }
    evaluated
}

/// Portfolio alternative: re-run full search passes with an alternate density switch point.
/// Commits only if exact total net profit strictly beats the incumbent plan; zero heap allocs.
fn try_alt_ordering<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
    alt_density_from: usize,
    alt_bcap: u8,
    cycle_evict: bool,
) -> u32 {
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let saved_sel = arena.selected;
    let saved_m = arena.selected_count;
    let saved_st = *st;
    let saved_net = exact_selected_net(graph, gas_price, arena);
    let saved_full = if cycle_evict {
        exact_selected_net_full(graph, gas_price, math, arena, weth)
    } else {
        FullNetStats { net: 0, gas: 0, cold_pools: 0, cold_toks: 0 }
    };

    arena.reset_overlay();
    arena.selected_count = 0;
    let mut alt_st = StackState {
        applied: 0,
        steps_used: 0,
        resizes_left: p.max_resizes as usize,
        max_cycles: p.max_cycles_per_tx as usize,
        epoch: saved_st.epoch.saturating_add(1),
    };
    let evals = run_search_passes(graph, ctx, p, math, hy, arena, &mut alt_st, weth, true, alt_density_from, alt_bcap, cycle_evict);

    let alt_net = exact_selected_net(graph, gas_price, arena);
    let accept = if cycle_evict {
        let alt_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
        alt_net > saved_net && alt_full.net > saved_full.net
    } else {
        alt_net > saved_net
    };
    if accept {
        *st = alt_st;
    } else {
        arena.selected = saved_sel;
        arena.selected_count = saved_m;
        *st = saved_st;
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    }
    evals
}

/// Zero-allocation Large Neighborhood Search (ruin-and-recreate) polish for high-value plans.
/// Commits only on strict exact-math total net profit improvement.
fn lns_polish_step_capped<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
    step_capped: bool,
    high_val: bool,
    big_val: bool,
) -> u32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RuinKind {
        LowDensity,
        LongOnly,
        Contested,
        HotPool,
        HotPool2,
        TopValuePool,
        TopValuePool2,
        TopValuePool3,
        TopTwoValuePools,
        GrossWorst,
    }
    const LNS_SCALES_BIG: [(u128, u128); 4] = [(100, 1), (25, 1), (5, 1), (1, 1)];
    const LNS_SCALES_STD: [(u128, u128); 3] = [(25, 1), (5, 1), (1, 1)];
    const LNS_SCALES_R1: [(u128, u128); 2] = [(1, 1), (1, 4)];
    const LNS_MOVES_CAPPED: [(usize, RuinKind, usize, u8); 9] = [
        (16, RuinKind::LowDensity, 0, 6),
        (28, RuinKind::LowDensity, 0, 6),
        (20, RuinKind::HotPool, 0, 6),
        (18, RuinKind::LongOnly, 0, 6),
        (20, RuinKind::Contested, 0, 6),
        (16, RuinKind::GrossWorst, 0, 6),
        (24, RuinKind::LowDensity, MAX_STEPS_PER_TX, 6),
        (20, RuinKind::HotPool2, 0, 6),
        (36, RuinKind::LowDensity, 0, 6),
    ];
    const LNS_MOVES_OPEN: [(usize, RuinKind, usize, u8); 4] = [
        (20, RuinKind::Contested, 0, 6),
        (24, RuinKind::HotPool, 0, 6),
        (20, RuinKind::GrossWorst, MAX_STEPS_PER_TX, 6),
        (20, RuinKind::HotPool2, 0, 6),
    ];

    const LNS_MOVES_CAPPED_PASS2: [(usize, RuinKind, usize, u8); 4] = [
        (16, RuinKind::LowDensity, 0, 6),
        (20, RuinKind::HotPool, 0, 6),
        (20, RuinKind::HotPool2, 0, 6),
        (24, RuinKind::Contested, 0, 6),
    ];
    // Strictly monotonic wider-bucket polish appended after the proven bucket_cap=6 passes.
    const LNS_MOVES_CAPPED_WIDE: [(usize, RuinKind, usize, u8); 4] = [
        (20, RuinKind::HotPool, 0, 8),
        (28, RuinKind::LowDensity, 0, 8),
        (20, RuinKind::Contested, 0, 8),
        (20, RuinKind::HotPool2, 0, 8),
    ];
    const LNS_MOVES_OPEN_WIDE: [(usize, RuinKind, usize, u8); 2] = [
        (20, RuinKind::Contested, 0, 8),
        (24, RuinKind::HotPool, 0, 8),
    ];

    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut best_sel = arena.selected;
    let mut best_m = arena.selected_count;
    let mut best_st = *st;
    let init_net = exact_selected_net(graph, gas_price, arena);
    let mut best_net = init_net;
    let mut prev_pass_net = init_net;
    let mut evals = 0u32;
    let mut last_won = true;
    let mut any_improved = false;

    let wide_outer = if step_capped { 3usize } else { 1usize };
    let mut base_done = false;
    for outer in 0..=wide_outer {
        let is_wide = outer == wide_outer;
        if !is_wide {
            if base_done {
                continue;
            }
            if outer >= 1 {
                if !any_improved || best_net.saturating_sub(prev_pass_net) < 1_000_000_000_000_000 {
                    base_done = true;
                    continue;
                }
                prev_pass_net = best_net;
            }
        }
        let moves: &[(usize, RuinKind, usize, u8)] = if is_wide {
            if step_capped { &LNS_MOVES_CAPPED_WIDE } else { &LNS_MOVES_OPEN_WIDE }
        } else if outer >= 1 {
            &LNS_MOVES_CAPPED_PASS2
        } else if step_capped {
            &LNS_MOVES_CAPPED
        } else {
            &LNS_MOVES_OPEN
        };
    for (mi, &(target_free, kind, dens_from, lns_bcap)) in moves.iter().enumerate() {
        if !is_wide && outer == 0 && step_capped && mi == moves.len() - 1 && !any_improved {
            break;
        }
        if best_m < 4 {
            break;
        }
        // Rank cycles by exact net profit per step (or absolute net for GrossWorst) ascending.
        let mut key_val = [0i128; MAX_CYCLES_PER_PLAN];
        let mut net_val = [0i128; MAX_CYCLES_PER_PLAN];
        let mut ord = [0usize; MAX_CYCLES_PER_PLAN];
        let mut contested = [false; MAX_CYCLES_PER_PLAN];
        let mut hot_touch = [false; MAX_CYCLES_PER_PLAN];
        for i in 0..best_m {
            ord[i] = i;
            let sc = &best_sel[i];
            let mut g: u64 = 0;
            for q in 0..(sc.len as usize) {
                let pid = graph.edges[sc.edges[q] as usize].pool_id;
                g = g.saturating_add(step_gas(graph.pool(pid).kind) as u64);
            }
            let gc = (g as u128).saturating_mul(gas_price);
            let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
            let ni = profit_wei_i128(sc.amount_in, sc.amount_out).saturating_sub(gw);
            net_val[i] = ni;
            key_val[i] = if kind == RuinKind::GrossWorst { ni } else { ni / (sc.len as i128).max(1) };
        }
        if kind == RuinKind::Contested {
            for i in 0..best_m {
                'outer: for q in 0..(best_sel[i].len as usize) {
                    let pid = graph.edges[best_sel[i].edges[q] as usize].pool_id;
                    for j in 0..best_m {
                        if i == j { continue; }
                        for r in 0..(best_sel[j].len as usize) {
                            if graph.edges[best_sel[j].edges[r] as usize].pool_id == pid {
                                contested[i] = true;
                                break 'outer;
                            }
                        }
                    }
                }
            }
        } else if kind == RuinKind::HotPool || kind == RuinKind::HotPool2 {
            let mut best_pid1: Option<PoolId> = None;
            let mut best_cnt1 = 1usize;
            let mut best_net1 = i128::MIN;
            let mut best_pid2: Option<PoolId> = None;
            let mut best_cnt2 = 1usize;
            let mut best_net2 = i128::MIN;
            for i in 0..best_m {
                for q in 0..(best_sel[i].len as usize) {
                    let pid = graph.edges[best_sel[i].edges[q] as usize].pool_id;
                    if best_pid1 == Some(pid) || best_pid2 == Some(pid) {
                        continue;
                    }
                    let mut cnt = 0usize;
                    let mut nsum = 0i128;
                    for j in 0..best_m {
                        let mut touches = false;
                        for r in 0..(best_sel[j].len as usize) {
                            if graph.edges[best_sel[j].edges[r] as usize].pool_id == pid {
                                touches = true;
                                break;
                            }
                        }
                        if touches {
                            cnt += 1;
                            nsum = nsum.saturating_add(net_val[j]);
                        }
                    }
                    if cnt > best_cnt1 || (cnt == best_cnt1 && cnt >= 2 && nsum > best_net1) {
                        best_pid2 = best_pid1;
                        best_cnt2 = best_cnt1;
                        best_net2 = best_net1;
                        best_cnt1 = cnt;
                        best_net1 = nsum;
                        best_pid1 = Some(pid);
                    } else if cnt > best_cnt2 || (cnt == best_cnt2 && cnt >= 2 && nsum > best_net2) {
                        best_cnt2 = cnt;
                        best_net2 = nsum;
                        best_pid2 = Some(pid);
                    }
                }
            }
            let target_pid = if kind == RuinKind::HotPool2 { best_pid2 } else { best_pid1 };
            if let Some(hpid) = target_pid {
                for i in 0..best_m {
                    for q in 0..(best_sel[i].len as usize) {
                        if graph.edges[best_sel[i].edges[q] as usize].pool_id == hpid {
                            hot_touch[i] = true;
                            break;
                        }
                    }
                }
            }
        }
        for a in 0..best_m {
            let mut min_k = a;
            for b in (a + 1)..best_m {
                if key_val[ord[b]] < key_val[ord[min_k]] {
                    min_k = b;
                }
            }
            ord.swap(a, min_k);
        }

        let mut drop_mask = 0u64;
        let mut freed = 0usize;
        let mut dropped = 0usize;
        let max_drop = if target_free >= 32 { (best_m * 3) / 4 } else if target_free >= 24 { (best_m * 2) / 3 } else { best_m / 2 };
        if kind == RuinKind::HotPool || kind == RuinKind::HotPool2 {
            for a in 0..best_m {
                if dropped >= max_drop {
                    break;
                }
                let idx = ord[a];
                if !hot_touch[idx] {
                    continue;
                }
                drop_mask |= 1u64 << idx;
                freed += best_sel[idx].len as usize;
                dropped += 1;
            }
            if dropped == 0 {
                continue;
            }
        }
        for a in 0..best_m {
            if freed >= target_free || dropped >= max_drop {
                break;
            }
            let idx = ord[a];
            if ((drop_mask >> idx) & 1) != 0 {
                continue;
            }
            let l = best_sel[idx].len as usize;
            if kind == RuinKind::LongOnly && l < 4 {
                continue;
            }
            if kind == RuinKind::Contested && !contested[idx] {
                continue;
            }
            drop_mask |= 1u64 << idx;
            freed += l;
            dropped += 1;
        }
        if dropped == 0 {
            continue;
        }

        let mut kept_m = 0usize;
        for i in 0..best_m {
            if ((drop_mask >> i) & 1) == 0 {
                arena.selected[kept_m] = best_sel[i];
                kept_m += 1;
            }
        }
        arena.selected_count = kept_m;
        let mut work_st = best_st;
        work_st.resizes_left = (p.max_resizes as usize).min(512);
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut work_st);
        let mut eff_scale: (u128, u128) = (0, 0);

        for round in 0..3usize {
            if round == 2 && work_st.steps_used >= MAX_STEPS_PER_TX {
                break;
            }
            let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
            arena.cands.reset_with_bucket_cap(p.max_candidates as usize, lns_bcap);
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
            }
            let scales: &[(u128, u128)] = if round == 0 {
                if big_val { &LNS_SCALES_BIG } else { &LNS_SCALES_STD }
            } else if round == 1 {
                &LNS_SCALES_R1
            } else {
                &[]
            };
            for &(sn, sd) in scales {
                let only_overlay = eff_scale == (sn, sd);
                reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                eff_scale = (sn, sd);
                let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                }
            }
            if eff_scale != (0, 0) {
                for e in 0..graph.edge_count {
                    arena.eff[e] = graph.edges[e].neg_log_rate;
                }
                eff_scale = (0, 0);
            }
            if arena.dirty_count > 0 {
                reprice_dirty_edges(graph, hy, arena);
            }
            if !(p.spfa_gate && spfa_converged(graph, arena)) {
                search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
            }
            if arena.dirty_count > 0 {
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                }
                for i in 0..ctx.touched_count {
                    arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                }
            }
            if arena.cands.len == 0 {
                break;
            }
            let ep_before = work_st.epoch;
            let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, &mut work_st, MAX_PASSES + 2 + round, MAX_STEPS_PER_TX, 0, 0, dens_from, false);
            evals += se;
            if work_st.epoch == ep_before {
                break;
            }
            if arena.selected_count >= 2 {
                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut work_st, 0, 8, 4096);
                evals += oe;
            }
            if work_st.applied >= work_st.max_cycles || work_st.resizes_left == 0 {
                break;
            }
        }

        let cand_net = exact_selected_net(graph, gas_price, arena);
        if cand_net > best_net {
            best_sel = arena.selected;
            best_m = arena.selected_count;
            best_st = work_st;
            best_net = cand_net;
            last_won = true;
            any_improved = true;
        } else {
            last_won = false;
        }
    }
    }

    if !last_won {
        arena.selected = best_sel;
        arena.selected_count = best_m;
        if !any_improved || arena.selected_count < 2 {
            sync_overlay_exact(graph, math, arena);
        }
    }
    *st = best_st;
    if any_improved && arena.selected_count >= 2 {
        let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 10, 8192);
        evals += oe;
    }
    // Post-LNS bounded refill / knapsack-evict top-up (covers both unused steps and step-63/64 swaps).
    if (st.steps_used + 2 <= MAX_STEPS_PER_TX || any_improved || step_capped)
        && st.applied < st.max_cycles
        && st.resizes_left > 0
    {
        const TOPUP_SCALES: [(u128, u128); 4] = [(25, 1), (5, 1), (1, 1), (1, 4)];
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
        let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
        arena.cands.reset_with_bucket_cap(p.max_candidates as usize, 8);
        for i in 0..arena.dirty_count {
            arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
        }
        let mut eff_s: (u128, u128) = (0, 0);
        for &(sn, sd) in &TOPUP_SCALES {
            let only_overlay = eff_s == (sn, sd);
            reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
            eff_s = (sn, sd);
            let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
            if !(p.spfa_gate && spfa_converged(graph, arena)) {
                search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
            }
        }
        for e in 0..graph.edge_count {
            arena.eff[e] = graph.edges[e].neg_log_rate;
        }
        if arena.dirty_count > 0 {
            reprice_dirty_edges(graph, hy, arena);
        }
        if !(p.spfa_gate && spfa_converged(graph, arena)) {
            search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
        }
        if arena.dirty_count > 0 {
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
            }
            for i in 0..ctx.touched_count {
                arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
            }
        }
        let mut kept = false;
        if arena.cands.len > 0 {
            let ep_before = st.epoch;
            let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, st, MAX_PASSES + 6, MAX_STEPS_PER_TX, 0, 0, 0, false);
            evals += se;
            if st.epoch != ep_before {
                if arena.selected_count >= 2 {
                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                    evals += oe;
                }
                if exact_selected_net(graph, gas_price, arena) > snap_net {
                    kept = true;
                }
            }
        }
        if !kept {
            arena.selected = snap_sel;
            arena.selected_count = snap_m;
            *st = snap_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // Strictly monotonic appended post-baseline polish for high-value plans (both step-capped and open):
    // targets value-ranked shared pools (including joint top-2 pool ruin) and uncapped (bcap=0) search.
    if (high_val || big_val) && arena.selected_count >= 5 {
        const LNS_SCALES_EXTRA: [(u128, u128); 5] = [(300, 1), (100, 1), (25, 1), (5, 1), (1, 1)];
        const LNS_MOVES_EXTRA_CAPPED: [(usize, RuinKind, usize, u8); 8] = [
            (12, RuinKind::LowDensity, 0, 0),
            (24, RuinKind::TopValuePool, 0, 8),
            (24, RuinKind::TopValuePool2, 0, 8),
            (24, RuinKind::TopValuePool, MAX_STEPS_PER_TX, 0),
            (36, RuinKind::LowDensity, 0, 0),
            (24, RuinKind::Contested, MAX_STEPS_PER_TX, 0),
            (24, RuinKind::TopValuePool3, 0, 8),
            (36, RuinKind::TopTwoValuePools, 0, 0),
        ];
        const LNS_MOVES_EXTRA_OPEN: [(usize, RuinKind, usize, u8); 5] = [
            (24, RuinKind::TopValuePool, 0, 0),
            (24, RuinKind::TopValuePool2, MAX_STEPS_PER_TX, 8),
            (20, RuinKind::Contested, 0, 0),
            (24, RuinKind::TopValuePool3, 0, 8),
            (32, RuinKind::TopTwoValuePools, 0, 0),
        ];
        let extra_moves: &[(usize, RuinKind, usize, u8)] = if step_capped {
            &LNS_MOVES_EXTRA_CAPPED
        } else {
            &LNS_MOVES_EXTRA_OPEN
        };
        let mut ex_sel = arena.selected;
        let mut ex_m = arena.selected_count;
        let mut ex_st = *st;
        let mut ex_net = exact_selected_net(graph, gas_price, arena);
        let mut ex_last_won = true;
        let mut ex_improved = false;
        let ex_outer_max = if step_capped { 2usize } else { 1usize };

        for ex_pass in 0..ex_outer_max {
            let ex_pass_start = ex_net;
        for &(target_free, kind, dens_from, lns_bcap) in extra_moves {
            if ex_m < 4 {
                break;
            }
            let mut key_val = [0i128; MAX_CYCLES_PER_PLAN];
            let mut net_val = [0i128; MAX_CYCLES_PER_PLAN];
            let mut ord = [0usize; MAX_CYCLES_PER_PLAN];
            let mut contested = [false; MAX_CYCLES_PER_PLAN];
            let mut hot_touch = [false; MAX_CYCLES_PER_PLAN];
            for i in 0..ex_m {
                ord[i] = i;
                let sc = &ex_sel[i];
                let mut g: u64 = 0;
                for q in 0..(sc.len as usize) {
                    let pid = graph.edges[sc.edges[q] as usize].pool_id;
                    g = g.saturating_add(step_gas(graph.pool(pid).kind) as u64);
                }
                let gc = (g as u128).saturating_mul(gas_price);
                let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
                let ni = profit_wei_i128(sc.amount_in, sc.amount_out).saturating_sub(gw);
                net_val[i] = ni;
                key_val[i] = ni / (sc.len as i128).max(1);
            }
            if kind == RuinKind::Contested {
                for i in 0..ex_m {
                    'outer_ex: for q in 0..(ex_sel[i].len as usize) {
                        let pid = graph.edges[ex_sel[i].edges[q] as usize].pool_id;
                        for j in 0..ex_m {
                            if i == j { continue; }
                            for r in 0..(ex_sel[j].len as usize) {
                                if graph.edges[ex_sel[j].edges[r] as usize].pool_id == pid {
                                    contested[i] = true;
                                    break 'outer_ex;
                                }
                            }
                        }
                    }
                }
            } else if matches!(kind, RuinKind::TopValuePool | RuinKind::TopValuePool2 | RuinKind::TopValuePool3 | RuinKind::TopTwoValuePools) {
                let mut best_pid1: Option<PoolId> = None;
                let mut best_cnt1 = 1usize;
                let mut best_net1 = i128::MIN;
                let mut best_pid2: Option<PoolId> = None;
                let mut best_cnt2 = 1usize;
                let mut best_net2 = i128::MIN;
                let mut best_pid3: Option<PoolId> = None;
                let mut best_cnt3 = 1usize;
                let mut best_net3 = i128::MIN;
                for i in 0..ex_m {
                    for q in 0..(ex_sel[i].len as usize) {
                        let pid = graph.edges[ex_sel[i].edges[q] as usize].pool_id;
                        if best_pid1 == Some(pid) || best_pid2 == Some(pid) || best_pid3 == Some(pid) {
                            continue;
                        }
                        let mut cnt = 0usize;
                        let mut nsum = 0i128;
                        for j in 0..ex_m {
                            let mut touches = false;
                            for r in 0..(ex_sel[j].len as usize) {
                                if graph.edges[ex_sel[j].edges[r] as usize].pool_id == pid {
                                    touches = true;
                                    break;
                                }
                            }
                            if touches {
                                cnt += 1;
                                nsum = nsum.saturating_add(net_val[j]);
                            }
                        }
                        if cnt < 2 {
                            continue;
                        }
                        if nsum > best_net1 || (nsum == best_net1 && cnt > best_cnt1) {
                            best_pid3 = best_pid2;
                            best_cnt3 = best_cnt2;
                            best_net3 = best_net2;
                            best_pid2 = best_pid1;
                            best_cnt2 = best_cnt1;
                            best_net2 = best_net1;
                            best_cnt1 = cnt;
                            best_net1 = nsum;
                            best_pid1 = Some(pid);
                        } else if nsum > best_net2 || (nsum == best_net2 && cnt > best_cnt2) {
                            best_pid3 = best_pid2;
                            best_cnt3 = best_cnt2;
                            best_net3 = best_net2;
                            best_cnt2 = cnt;
                            best_net2 = nsum;
                            best_pid2 = Some(pid);
                        } else if nsum > best_net3 || (nsum == best_net3 && cnt > best_cnt3) {
                            best_cnt3 = cnt;
                            best_net3 = nsum;
                            best_pid3 = Some(pid);
                        }
                    }
                }
                let (tp1, tp2) = match kind {
                    RuinKind::TopValuePool => (best_pid1, None),
                    RuinKind::TopValuePool2 => (best_pid2, None),
                    RuinKind::TopValuePool3 => (best_pid3, None),
                    RuinKind::TopTwoValuePools => (best_pid1, best_pid2),
                    _ => (None, None),
                };
                if tp1.is_some() {
                    for i in 0..ex_m {
                        for q in 0..(ex_sel[i].len as usize) {
                            let pid = Some(graph.edges[ex_sel[i].edges[q] as usize].pool_id);
                            if pid == tp1 || (tp2.is_some() && pid == tp2) {
                                hot_touch[i] = true;
                                break;
                            }
                        }
                    }
                }
            }
            for a in 0..ex_m {
                let mut min_k = a;
                for b in (a + 1)..ex_m {
                    if key_val[ord[b]] < key_val[ord[min_k]] {
                        min_k = b;
                    }
                }
                ord.swap(a, min_k);
            }

            let mut drop_mask = 0u64;
            let mut freed = 0usize;
            let mut dropped = 0usize;
            let max_drop = if kind == RuinKind::TopTwoValuePools || target_free >= 32 {
                (ex_m * 3) / 4
            } else if target_free >= 24 {
                (ex_m * 2) / 3
            } else {
                ex_m / 2
            };
            if matches!(kind, RuinKind::TopValuePool | RuinKind::TopValuePool2 | RuinKind::TopValuePool3 | RuinKind::TopTwoValuePools) {
                for a in 0..ex_m {
                    if dropped >= max_drop {
                        break;
                    }
                    let idx = ord[a];
                    if !hot_touch[idx] {
                        continue;
                    }
                    drop_mask |= 1u64 << idx;
                    freed += ex_sel[idx].len as usize;
                    dropped += 1;
                }
                if dropped == 0 {
                    continue;
                }
            }
            for a in 0..ex_m {
                if freed >= target_free || dropped >= max_drop {
                    break;
                }
                let idx = ord[a];
                if ((drop_mask >> idx) & 1) != 0 {
                    continue;
                }
                let l = ex_sel[idx].len as usize;
                if kind == RuinKind::LongOnly && l < 4 {
                    continue;
                }
                if kind == RuinKind::Contested && !contested[idx] {
                    continue;
                }
                drop_mask |= 1u64 << idx;
                freed += l;
                dropped += 1;
            }
            if dropped == 0 {
                continue;
            }

            let mut kept_m = 0usize;
            for i in 0..ex_m {
                if ((drop_mask >> i) & 1) == 0 {
                    arena.selected[kept_m] = ex_sel[i];
                    kept_m += 1;
                }
            }
            arena.selected_count = kept_m;
            let mut work_st = ex_st;
            work_st.resizes_left = (p.max_resizes as usize).min(1024);
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut work_st);
            let mut eff_scale: (u128, u128) = (0, 0);

            for round in 0..3usize {
                if round == 2 && work_st.steps_used >= MAX_STEPS_PER_TX {
                    break;
                }
                let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
                arena.cands.reset_with_bucket_cap(p.max_candidates as usize, lns_bcap);
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
                }
                let scales: &[(u128, u128)] = if round == 0 {
                    &LNS_SCALES_EXTRA
                } else if round == 1 {
                    &LNS_SCALES_R1
                } else {
                    &[]
                };
                for &(sn, sd) in scales {
                    let only_overlay = eff_scale == (sn, sd);
                    reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                    eff_scale = (sn, sd);
                    let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                    if !(p.spfa_gate && spfa_converged(graph, arena)) {
                        search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                    }
                }
                if eff_scale != (0, 0) {
                    for e in 0..graph.edge_count {
                        arena.eff[e] = graph.edges[e].neg_log_rate;
                    }
                    eff_scale = (0, 0);
                }
                if arena.dirty_count > 0 {
                    reprice_dirty_edges(graph, hy, arena);
                }
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
                }
                if arena.dirty_count > 0 {
                    for i in 0..arena.dirty_count {
                        arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                    }
                    for i in 0..ctx.touched_count {
                        arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                    }
                }
                if arena.cands.len == 0 {
                    break;
                }
                let ep_before = work_st.epoch;
                let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, &mut work_st, MAX_PASSES + 8 + round, MAX_STEPS_PER_TX, 0, 0, dens_from, false);
                evals += se;
                if work_st.epoch == ep_before {
                    break;
                }
                if arena.selected_count >= 2 {
                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut work_st, 0, 8, 4096);
                    evals += oe;
                }
                if work_st.applied >= work_st.max_cycles || work_st.resizes_left == 0 {
                    break;
                }
            }

            let cand_net = exact_selected_net(graph, gas_price, arena);
            if cand_net > ex_net {
                ex_sel = arena.selected;
                ex_m = arena.selected_count;
                ex_st = work_st;
                ex_net = cand_net;
                ex_last_won = true;
                ex_improved = true;
            } else {
                ex_last_won = false;
            }
        }
            if ex_pass == 0 && ex_net.saturating_sub(ex_pass_start) < 500_000_000_000_000 {
                break;
            }
        }
        if !ex_last_won {
            arena.selected = ex_sel;
            arena.selected_count = ex_m;
            if !ex_improved || arena.selected_count < 2 {
                sync_overlay_exact(graph, math, arena);
            }
        }
        *st = ex_st;
        if ex_improved && arena.selected_count >= 2 {
            let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 10, 8192);
            evals += oe;
        }
        // Appended uncapped (bcap=0) top-up pass guarded strictly by exact_selected_net.
        if st.applied < st.max_cycles && st.resizes_left > 0 {
            const TOPUP_SCALES_UNCAPPED: [(u128, u128); 5] = [(100, 1), (25, 1), (5, 1), (1, 1), (1, 4)];
            let snap_sel = arena.selected;
            let snap_m = arena.selected_count;
            let snap_st = *st;
            let snap_net = exact_selected_net(graph, gas_price, arena);
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
            let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
            arena.cands.reset_with_bucket_cap(p.max_candidates as usize, 0);
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
            }
            let mut eff_s: (u128, u128) = (0, 0);
            for &(sn, sd) in &TOPUP_SCALES_UNCAPPED {
                let only_overlay = eff_s == (sn, sd);
                reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                eff_s = (sn, sd);
                let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                }
            }
            for e in 0..graph.edge_count {
                arena.eff[e] = graph.edges[e].neg_log_rate;
            }
            if arena.dirty_count > 0 {
                reprice_dirty_edges(graph, hy, arena);
            }
            if !(p.spfa_gate && spfa_converged(graph, arena)) {
                search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
            }
            if arena.dirty_count > 0 {
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                }
                for i in 0..ctx.touched_count {
                    arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                }
            }
            let mut kept = false;
            if arena.cands.len > 0 {
                let ep_before = st.epoch;
                let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, st, MAX_PASSES + 11, MAX_STEPS_PER_TX, 0, 0, 0, false);
                evals += se;
                if st.epoch != ep_before {
                    if arena.selected_count >= 2 {
                        let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                        evals += oe;
                    }
                    if exact_selected_net(graph, gas_price, arena) > snap_net {
                        kept = true;
                    }
                }
            }
            if !kept {
                arena.selected = snap_sel;
                arena.selected_count = snap_m;
                *st = snap_st;
                sync_overlay_exact(graph, math, arena);
            }
        }
    }
    evals
}

/// Exact-math 1D fine sizing polish for selected cycles that share no pools with any other cycle
/// (skipped by reoptimize_selected, which only optimizes shared-pool components).
/// Zero heap allocations; strictly monotonic on exact VenueMath::quote profit.
fn polish_unshared_exact<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    arena: &mut SearchArena,
) -> u32 {
    const COARSE_PM_WIDE: [u64; 10] = [920, 960, 980, 990, 995, 1005, 1010, 1020, 1040, 1080];
    const COARSE_PM_FAST: [u64; 6] = [970, 985, 995, 1005, 1015, 1030];
    const FINE_PM: [u64; 8] = [992, 996, 998, 999, 1001, 1002, 1004, 1008];
    const MICRO_PPM: [u64; 8] = [9992, 9995, 9998, 9999, 10001, 10002, 10005, 10008];
    const SUBBPS_PP100K: [u64; 6] = [99992, 99995, 99998, 100002, 100005, 100008];
    let m = arena.selected_count;
    if m == 0 {
        return 0;
    }
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return 0;
    }
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut pool_uses = [0u8; MAX_STEPS_PER_TX];
    let mut d = 0usize;
    for i in 0..m {
        let c = &arena.selected[i];
        for q in 0..(c.len as usize) {
            let pid = graph.edges[c.edges[q] as usize].pool_id;
            let raw = pid.0 as usize;
            let mut local = arena.opt_pool_idx[raw];
            if local == u8::MAX {
                assert!(d < MAX_STEPS_PER_TX);
                local = d as u8;
                arena.opt_pool_idx[raw] = local;
                arena.opt_pids[d] = pid;
                d += 1;
            }
            pool_uses[local as usize] = pool_uses[local as usize].saturating_add(1);
        }
    }

    let mut evals = 0u32;
    for i in 0..m {
        let c = arena.selected[i];
        let len = c.len as usize;
        let mut shared = false;
        for q in 0..len {
            let li = arena.opt_pool_idx[graph.edges[c.edges[q] as usize].pool_id.0 as usize] as usize;
            if pool_uses[li] >= 2 {
                shared = true;
                break;
            }
        }
        if shared || c.amount_in.is_zero() {
            continue;
        }
        let mut has_cl_hop = [false; MAX_HOPS];
        if gas_price > 0 {
            for q in 0..len {
                let base_pool = graph.pool(graph.edges[c.edges[q] as usize].pool_id);
                let has_ticks = match &base_pool.data {
                    PoolData::UniV3(s) => s.tick_count > 0,
                    PoolData::UniV4(s) => s.tick_count > 0,
                    _ => false,
                };
                if has_ticks {
                    arena.opt_work[q] = Some(*base_pool);
                    has_cl_hop[q] = true;
                }
            }
        }
        let eval_unshared = |try_in: U256, opt_work: &mut [Option<PoolEntry>; MAX_STEPS_PER_TX]| -> (U256, i128) {
            let mut amt = try_in;
            let mut ticks: u64 = 0;
            for q in 0..len {
                let e = &graph.edges[c.edges[q] as usize];
                let base_pool = graph.pool(e.pool_id);
                let outq = math.quote(base_pool, e, amt);
                if outq.is_zero() {
                    return (U256::ZERO, i128::MIN);
                }
                if has_cl_hop[q] {
                    if let Some(post) = opt_work[q].as_mut() {
                        copy_pool_mutable(post, base_pool);
                        math.apply(post, e, amt, outq);
                        ticks = ticks.saturating_add(count_crossed_ticks(base_pool, post));
                    }
                }
                amt = outq;
            }
            let tg = (ticks.saturating_mul(TICK_CROSS_GAS) as u128).saturating_mul(gas_price);
            let tgw = if tg > i128::MAX as u128 { i128::MAX } else { tg as i128 };
            (amt, profit_wei_i128(try_in, amt).saturating_sub(tgw))
        };
        let mut best_in = c.amount_in;
        let (init_out, mut best_prof) = eval_unshared(best_in, &mut arena.opt_work);
        let mut best_out = if init_out.is_zero() { c.amount_out } else { init_out };
        let anchor = best_in;
        let is_big = c.amount_out.saturating_sub(c.amount_in) >= U256::from(10_000_000_000_000_000u128);
        let mut improved = false;
        let coarse_pm: &[u64] = if is_big { &COARSE_PM_WIDE } else { &COARSE_PM_FAST };
        for &pm in coarse_pm {
            let try_in = (anchor.saturating_mul(U256::from(pm)) / U256::from(1000u64)).clamp(min_in, max_in);
            if try_in == best_in || try_in.is_zero() {
                continue;
            }
            let (amt, prof) = eval_unshared(try_in, &mut arena.opt_work);
            evals += 1;
            if amt > try_in && prof > best_prof {
                best_prof = prof;
                best_in = try_in;
                best_out = amt;
                improved = true;
            }
        }
        if improved || is_big {
            let anchor2 = best_in;
            for &pm in &FINE_PM {
                let try_in = (anchor2.saturating_mul(U256::from(pm)) / U256::from(1000u64)).clamp(min_in, max_in);
                if try_in == best_in || try_in.is_zero() {
                    continue;
                }
                let (amt, prof) = eval_unshared(try_in, &mut arena.opt_work);
                evals += 1;
                if amt > try_in && prof > best_prof {
                    best_prof = prof;
                    best_in = try_in;
                    best_out = amt;
                }
            }
            if is_big {
                let anchor3 = best_in;
                for &ppm in &MICRO_PPM {
                    let try_in = (anchor3.saturating_mul(U256::from(ppm)) / U256::from(10_000u64)).clamp(min_in, max_in);
                    if try_in == best_in || try_in.is_zero() {
                        continue;
                    }
                    let (amt, prof) = eval_unshared(try_in, &mut arena.opt_work);
                    evals += 1;
                    if amt > try_in && prof > best_prof {
                        best_prof = prof;
                        best_in = try_in;
                        best_out = amt;
                    }
                }
                if is_deep_plan((p.max_cycles_per_tx as usize).min(MAX_CYCLES_PER_PLAN)) {
                    let anchor4 = best_in;
                    for &pp100k in &SUBBPS_PP100K {
                        let try_in = (anchor4.saturating_mul(U256::from(pp100k)) / U256::from(100_000u64)).clamp(min_in, max_in);
                        if try_in == best_in || try_in.is_zero() {
                            continue;
                        }
                        let (amt, prof) = eval_unshared(try_in, &mut arena.opt_work);
                        evals += 1;
                        if amt > try_in && prof > best_prof {
                            best_prof = prof;
                            best_in = try_in;
                            best_out = amt;
                        }
                    }
                }
            }
            if best_in != c.amount_in {
                arena.selected[i].amount_in = best_in;
                arena.selected[i].amount_out = best_out;
            }
        }
    }
    for k in 0..d {
        arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
    }
    evals
}

/// Exact-math polish for selected cycles in shared-pool components: coupled order swaps,
/// fine/ultra-fine 1D coordinate steps, and 2D pairwise volume transfers using exact VenueMath.
/// Closes f64-vs-exact tick/fee gaps left by fast reoptimization. Zero heap allocations;
/// commits strictly on warm-aware exact_selected_net improvement.
/// Strictly-monotonic 5-hop appended discovery + stack/evict + reoptimize pass.
/// Uncovers 5-hop cycles (including multi-hop forward-potential entries into touched/dirty pools)
/// without perturbing the 4-hop baseline search. Zero heap allocations.
fn five_hop_topup<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> u32 {
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let snap_sel = arena.selected;
    let snap_m = arena.selected_count;
    let snap_st = *st;
    let snap_net = exact_selected_net(graph, gas_price, arena);

    let mut p5 = *p;
    p5.max_hops = 5;
    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
    arena.cands.reset_with_bucket_cap(p5.max_candidates as usize, 0);
    for i in 0..arena.dirty_count {
        arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
    }
    const FIVE_HOP_SCALES: [(u128, u128); 4] = [(25, 1), (5, 1), (1, 1), (1, 4)];
    let mut eff_s: (u128, u128) = (0, 0);
    for &(sn, sd) in &FIVE_HOP_SCALES {
        let only_overlay = eff_s == (sn, sd);
        reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
        eff_s = (sn, sd);
        let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
        if !(p5.spfa_gate && spfa_converged(graph, arena)) {
            search_candidates(graph, hy, &p5, arena, weth, had_touched, probe_mode);
        }
    }
    for e in 0..graph.edge_count {
        arena.eff[e] = graph.edges[e].neg_log_rate;
    }
    if arena.dirty_count > 0 {
        reprice_dirty_edges(graph, hy, arena);
    }
    if !(p5.spfa_gate && spfa_converged(graph, arena)) {
        search_candidates(graph, hy, &p5, arena, weth, had_touched, 2u8);
    }
    if arena.dirty_count > 0 {
        for i in 0..arena.dirty_count {
            arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
        }
        for i in 0..ctx.touched_count {
            arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
        }
    }
    let mut evals = 0u32;
    let mut kept = false;
    if arena.cands.len > 0 {
        let ep_before = st.epoch;
        let (se, _) = stack_cycles(graph, ctx, &p5, math, hy, arena, st, MAX_PASSES + 13, MAX_STEPS_PER_TX, 0, 0, 0, false);
        evals += se;
        if st.epoch != ep_before {
            if arena.selected_count >= 2 {
                let (oe, _) = reoptimize_selected(graph, ctx, &p5, math, hy, arena, st, 0, 10, 8192);
                evals += oe;
            }
            if exact_selected_net(graph, gas_price, arena) > snap_net {
                kept = true;
            }
        }
    }
    if !kept {
        arena.selected = snap_sel;
        arena.selected_count = snap_m;
        *st = snap_st;
        sync_overlay_exact(graph, math, arena);
    }
    evals
}

/// Merge identical edge-sequence cycles in arena.selected when doing so preserves or improves
/// exact total net profit (freeing steps and step gas). Strictly monotonic on exact_selected_net.
fn coalesce_duplicate_cycles<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    math: &M,
    arena: &mut SearchArena,
    st: &mut StackState,
) -> bool {
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut merged_any = false;
    for _pass in 0..MAX_CYCLES_PER_PLAN {
        let m = arena.selected_count;
        if m < 2 {
            break;
        }
        let mut pair: Option<(usize, usize)> = None;
        'find_dup: for i in 0..m {
            let li = arena.selected[i].len as usize;
            for j in (i + 1)..m {
                if arena.selected[j].len as usize != li {
                    continue;
                }
                let mut same = true;
                for q in 0..li {
                    if arena.selected[i].edges[q] != arena.selected[j].edges[q] {
                        same = false;
                        break;
                    }
                }
                if same {
                    pair = Some((i, j));
                    break 'find_dup;
                }
            }
        }
        let Some((i, j)) = pair else { break };
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);

        arena.selected[i].amount_in = arena.selected[i].amount_in.saturating_add(arena.selected[j].amount_in);
        for k in j..(m - 1) {
            arena.selected[k] = arena.selected[k + 1];
        }
        arena.selected_count = m - 1;
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
        let new_net = exact_selected_net(graph, gas_price, arena);
        if new_net >= snap_net {
            merged_any = true;
        } else {
            arena.selected = snap_sel;
            arena.selected_count = snap_m;
            *st = snap_st;
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
            break;
        }
    }
    merged_any
}

/// Splice pairs of selected cycles that round-trip through WETH via the same intermediate token T:
/// cycle i ends with T -> WETH and cycle j starts with WETH -> T. Tests both full replacement (saving
/// 2 steps, gas, and 2x WETH-leg fees) and partial replacement (replacing only the smaller cycle so
/// residual volume on the larger cycle is preserved). Strictly monotonic on exact_selected_net; 0-alloc.
fn splice_weth_bridge_cycles<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> (u32, bool) {
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return (0, false);
    }
    let mut evals = 0u32;
    let mut spliced_any = false;
    let mut attempts = 0usize;
    let step_capped = st.steps_used >= 52;
    let max_splice_attempts: usize = if step_capped { 96 } else { 16 };
    let max_rounds: usize = if step_capped { 8 } else { 4 };
    'outer: for _round in 0..max_rounds {
        let m = arena.selected_count;
        if m < 2 || attempts >= max_splice_attempts {
            break;
        }
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        let refill_tol = 50_000_000_000_000_000i128.max(snap_net / 50);

        // Pass 0: same-pool opposing bridge (e_last.pool_id == f_first.pool_id); pass 1: any shared mid_tok.
        // Also checks 2-leg opposing bridge cancellation (freeing 4 steps at once).
        for same_pool_only in [true, false] {
            for i in 0..m {
                let ci = snap_sel[i];
                let li = ci.len as usize;
                if li < 2 {
                    continue;
                }
                let e_last = &graph.edges[ci.edges[li - 1] as usize];
                if e_last.to_token != weth {
                    continue;
                }
                let mid_tok = e_last.from_token;
                if mid_tok == weth {
                    continue;
                }
                for j in 0..m {
                    if i == j || attempts >= max_splice_attempts {
                        continue;
                    }
                    let cj = snap_sel[j];
                    let lj = cj.len as usize;
                    if lj < 2 {
                        continue;
                    }
                    let f_first = &graph.edges[cj.edges[0] as usize];
                    if f_first.from_token != weth || f_first.to_token != mid_tok {
                        continue;
                    }
                    let same_pool = e_last.pool_id == f_first.pool_id;
                    if same_pool_only != same_pool {
                        continue;
                    }
                    // Determine maximum opposing bridge depth (1 or 2 legs canceled).
                    let mut cancel_k = 1usize;
                    if li >= 3 && lj >= 3 && li + lj >= 6 {
                        let e_prev = &graph.edges[ci.edges[li - 2] as usize];
                        let f_next = &graph.edges[cj.edges[1] as usize];
                        if e_prev.from_token == f_next.to_token
                            && e_prev.to_token == f_next.from_token
                            && e_prev.from_token != weth
                        {
                            cancel_k = 2;
                        }
                    }
                    let slen = li + lj - 2 * cancel_k;
                    if slen < 2 || slen > MAX_HOPS {
                        continue;
                    }
                    // Build spliced edges and enforce distinct pools within the cycle.
                    let mut sedges = [0u16; MAX_HOPS];
                    let mut distinct = true;
                    let mut k = 0usize;
                    for q in 0..(li - cancel_k) {
                        sedges[k] = ci.edges[q];
                        k += 1;
                    }
                    for q in cancel_k..lj {
                        let ej = cj.edges[q];
                        let pj = graph.edges[ej as usize].pool_id;
                        for prev in 0..k {
                            if graph.edges[sedges[prev] as usize].pool_id == pj {
                                distinct = false;
                                break;
                            }
                        }
                        if !distinct {
                            break;
                        }
                        sedges[k] = ej;
                        k += 1;
                    }
                    if !distinct || k != slen {
                        continue;
                    }
                    // Skip if an identical cycle is already selected.
                    let mut dup = false;
                    for idx in 0..snap_m {
                        if snap_sel[idx].len as usize == slen {
                            let mut eq = true;
                            for q in 0..slen {
                                if snap_sel[idx].edges[q] != sedges[q] {
                                    eq = false;
                                    break;
                                }
                            }
                            if eq {
                                dup = true;
                                break;
                            }
                        }
                    }
                    if dup {
                        continue;
                    }
                    attempts += 1;

                    // Mode A: Full splice (replace both i and j, freeing 2 or 4 steps).
                    let mut kept = 0usize;
                    for idx in 0..snap_m {
                        if idx != i && idx != j {
                            arena.selected[kept] = snap_sel[idx];
                            kept += 1;
                        }
                    }
                    arena.selected_count = kept;
                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                    if let Some(sz) = size_cycle(graph, &arena.overlay, math, &sedges[..slen], min_in, max_in, p) {
                        evals += sz.evals;
                        if sz.profit > 0 && arena.selected_count < MAX_CYCLES_PER_PLAN {
                            let si = arena.selected_count;
                            arena.selected[si] = SelectedCycle {
                                len: slen as u8,
                                edges: sedges,
                                amount_in: sz.amount_in,
                                amount_out: sz.amount_out,
                            };
                            arena.selected_count += 1;
                            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            if arena.selected_count >= 2 {
                                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                                evals += oe;
                            }
                            let mid_net = exact_selected_net(graph, gas_price, arena);
                            if (mid_net > snap_net || (snap_st.steps_used >= 56 && mid_net >= snap_net.saturating_sub(refill_tol)))
                                && st.steps_used + 2 <= MAX_STEPS_PER_TX
                                && st.applied < st.max_cycles
                                && st.resizes_left > 0
                            {
                                evals += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
                            }
                            if exact_selected_net(graph, gas_price, arena) > snap_net {
                                spliced_any = true;
                                continue 'outer;
                            }
                        }
                    }
                    arena.selected = snap_sel;
                    arena.selected_count = snap_m;
                    *st = snap_st;

                    // Mode B: Partial splice (replace only the smaller-profit cycle, keeping the larger one).
                    let pi = profit_wei_i128(ci.amount_in, ci.amount_out);
                    let pj = profit_wei_i128(cj.amount_in, cj.amount_out);
                    let drop_idx = if pi <= pj { i } else { j };
                    let drop_len = snap_sel[drop_idx].len as usize;
                    if snap_st.steps_used + slen <= MAX_STEPS_PER_TX + drop_len {
                        let mut kept2 = 0usize;
                        for idx in 0..snap_m {
                            if idx != drop_idx {
                                arena.selected[kept2] = snap_sel[idx];
                                kept2 += 1;
                            }
                        }
                        arena.selected_count = kept2;
                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                        if let Some(sz) = size_cycle(graph, &arena.overlay, math, &sedges[..slen], min_in, max_in, p) {
                            evals += sz.evals;
                            if sz.profit > 0 && arena.selected_count < MAX_CYCLES_PER_PLAN {
                                let si = arena.selected_count;
                                arena.selected[si] = SelectedCycle {
                                    len: slen as u8,
                                    edges: sedges,
                                    amount_in: sz.amount_in,
                                    amount_out: sz.amount_out,
                                };
                                arena.selected_count += 1;
                                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                if arena.selected_count >= 2 {
                                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                                    evals += oe;
                                }
                                if exact_selected_net(graph, gas_price, arena) > snap_net {
                                    spliced_any = true;
                                    continue 'outer;
                                }
                            }
                        }
                        arena.selected = snap_sel;
                        arena.selected_count = snap_m;
                        *st = snap_st;
                        sync_overlay_exact(graph, math, arena);
                    }
                }
            }
        }
        break;
    }
    if spliced_any {
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    }
    (evals, spliced_any)
}

/// Verify a candidate WETH-anchored simple cycle: valid length (2..=MAX_HOPS), connected edges,
/// starts/ends at WETH, no repeated interior tokens, distinct pools, and not duplicate of any
/// kept selected cycle (excluding skip_a and skip_b).
fn validate_simple_weth_cycle(
    graph: &PoolGraph,
    weth: TokenId,
    edges: &[u16; MAX_HOPS],
    len: usize,
    snap_sel: &[SelectedCycle; MAX_CYCLES_PER_PLAN],
    snap_m: usize,
    skip_a: usize,
    skip_b: usize,
) -> bool {
    if len < 2 || len > MAX_HOPS {
        return false;
    }
    let first = &graph.edges[edges[0] as usize];
    let last = &graph.edges[edges[len - 1] as usize];
    if first.from_token != weth || last.to_token != weth {
        return false;
    }
    let mut toks = [TokenId(0); MAX_HOPS];
    let mut pids = [PoolId(0); MAX_HOPS];
    for q in 0..len {
        let e = &graph.edges[edges[q] as usize];
        if !graph.pool(e.pool_id).active {
            return false;
        }
        if q > 0 && graph.edges[edges[q - 1] as usize].to_token != e.from_token {
            return false;
        }
        for prev in 0..q {
            if pids[prev] == e.pool_id {
                return false;
            }
        }
        pids[q] = e.pool_id;
        if q + 1 < len {
            if e.to_token == weth {
                return false;
            }
            for prev in 0..q {
                if toks[prev] == e.to_token {
                    return false;
                }
            }
            toks[q] = e.to_token;
        }
    }
    for idx in 0..snap_m {
        if idx == skip_a || idx == skip_b {
            continue;
        }
        if snap_sel[idx].len as usize == len {
            let mut eq = true;
            for q in 0..len {
                if snap_sel[idx].edges[q] != edges[q] {
                    eq = false;
                    break;
                }
            }
            if eq {
                return false;
            }
        }
    }
    true
}

/// Strictly-monotonic interior opposing-edge cancellation and 2-opt interior-token crossover.
/// Pass A cancels opposing interior legs u->v in cycle i and v->u in cycle j into two shorter cycles
/// (freeing 2+ steps and removing opposing swap fees/gas); Pass B tests 2-opt tail swaps at shared
/// interior tokens across coupled cycles. Zero heap allocations; commits only on exact_selected_net gain.
/// Strictly-monotonic post-polish structural & fine-ratio refinement (outlined cold so
/// small/noisy blocks keep a lean stack frame and hot instruction cache).
#[inline(never)]
#[cold]
fn post_polish_refine<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
    steps_before_pol: usize,
    steps_after_pol: usize,
) -> u32 {
    let mut evaluated = 0u32;
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut best_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
    let mut best_sel = arena.selected;
    let mut best_m = arena.selected_count;
    let mut best_st = *st;
    let mut best_net = exact_selected_net(graph, gas_price, arena);
    let mut did_struct = false;

    // A. Post-polish refill if polish_shared_exact dropped a cycle and freed >= 2 steps.
    if steps_after_pol < steps_before_pol
        && steps_after_pol + 2 <= MAX_STEPS_PER_TX
        && arena.selected_count < st.max_cycles
        && st.resizes_left > 0
    {
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
        evaluated += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
        if arena.selected_count >= 2 {
            let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 8192);
            evaluated += oe2;
        }
        evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
        if arena.selected_count >= 2 {
            evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
        }
        let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
        let cur_net = exact_selected_net(graph, gas_price, arena);
        if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
            best_sel = arena.selected;
            best_m = arena.selected_count;
            best_st = *st;
            best_net = cur_net;
            best_full = cur_full;
            did_struct = true;
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // B. Post-polish interior opposing-edge cancellation & 2-opt crossover.
    if arena.selected_count >= 2 {
        let (ie, did_splice) = splice_interior_cycles(graph, ctx, p, math, hy, arena, st, weth);
        evaluated += ie;
        if did_splice {
            if arena.selected_count >= 2 {
                let _ = coalesce_duplicate_cycles(graph, ctx, math, arena, st);
                if best_m >= best_st.max_cycles
                    && arena.selected_count < st.max_cycles
                    && st.steps_used + 2 <= MAX_STEPS_PER_TX
                    && st.resizes_left > 0
                {
                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                    evaluated += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
                }
                let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 8192);
                evaluated += oe2;
            }
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
            if arena.selected_count >= 2 {
                evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
            }
            let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
            let cur_net = exact_selected_net(graph, gas_price, arena);
            if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
                best_sel = arena.selected;
                best_m = arena.selected_count;
                best_st = *st;
                best_net = cur_net;
                best_full = cur_full;
                did_struct = true;
            } else {
                arena.selected = best_sel;
                arena.selected_count = best_m;
                *st = best_st;
                sync_overlay_exact(graph, math, arena);
            }
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // C. Post-polish 1-opt parallel-edge substitution & 2-to-1 shortcut compression.
    if arena.selected_count >= 2 {
        let (me, did_mut) = mutate_selected_legs(graph, ctx, p, math, hy, arena, st, weth);
        evaluated += me;
        if did_mut {
            if arena.selected_count >= 2 {
                let _ = coalesce_duplicate_cycles(graph, ctx, math, arena, st);
                let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 8192);
                evaluated += oe2;
            }
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
            if arena.selected_count >= 2 {
                evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
            }
            let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
            let cur_net = exact_selected_net(graph, gas_price, arena);
            if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
                best_sel = arena.selected;
                best_m = arena.selected_count;
                best_st = *st;
                best_net = cur_net;
                best_full = cur_full;
                did_struct = true;
            } else {
                arena.selected = best_sel;
                arena.selected_count = best_m;
                *st = best_st;
                sync_overlay_exact(graph, math, arena);
            }
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // D. Post-polish exact-marginal leave-1-out and leave-2-out weak-tail replacement when step-capped.
    let mut p5 = *p;
    if p5.max_hops < 5 {
        p5.max_hops = 5;
    }
    let mut weak_idx = [usize::MAX; 4];
    let mut weak_dirty = true;
    for drop_pass in 0..3usize {
        let mut cur_steps = 0usize;
        for i in 0..best_m {
            cur_steps += best_sel[i].len as usize;
        }
        let cycle_capped = best_m >= best_st.max_cycles && cur_steps + 4 < MAX_STEPS_PER_TX;
        if (drop_pass >= 1 && cur_steps < 56 && !cycle_capped)
            || (drop_pass >= 2 && !cycle_capped)
            || (cur_steps < 24 && !cycle_capped)
            || best_m < 4
            || best_st.resizes_left == 0
        {
            break;
        }
        weak_idx = [usize::MAX; 4];
        let mut weak_dens = [i128::MAX; 4];
        for i in 0..best_m {
            let mut kept = 0usize;
            for idx in 0..best_m {
                if idx != i {
                    arena.selected[kept] = best_sel[idx];
                    kept += 1;
                }
            }
            arena.selected_count = kept;
            sync_overlay_exact(graph, math, arena);
            let without_i = exact_selected_net(graph, gas_price, arena);
            let marg = best_net.saturating_sub(without_i);
            let dens = if cycle_capped { marg } else { marg / (best_sel[i].len as i128).max(1) };
            if dens < weak_dens[3] {
                weak_dens[3] = dens;
                weak_idx[3] = i;
                let mut s = 3usize;
                while s > 0 && weak_dens[s] < weak_dens[s - 1] {
                    weak_dens.swap(s, s - 1);
                    weak_idx.swap(s, s - 1);
                    s -= 1;
                }
            }
        }
        weak_dirty = false;
        arena.selected = best_sel;
        arena.selected_count = best_m;
        *st = best_st;
        sync_overlay_exact(graph, math, arena);

        let mut committed = false;
        for wi in 0..4usize {
            let drop_i = weak_idx[wi];
            if drop_i == usize::MAX || drop_i >= best_m {
                break;
            }
            let mut kept = 0usize;
            for idx in 0..best_m {
                if idx != drop_i {
                    arena.selected[kept] = best_sel[idx];
                    kept += 1;
                }
            }
            arena.selected_count = kept;
            let mut trial_st = best_st;
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut trial_st);
            let freed = MAX_STEPS_PER_TX.saturating_sub(trial_st.steps_used);
            let p_ref = if freed >= 5 { &p5 } else { p };
            if trial_st.steps_used + 2 <= MAX_STEPS_PER_TX && trial_st.applied < trial_st.max_cycles && trial_st.resizes_left > 0 {
                evaluated += post_freed_refill(graph, ctx, p_ref, math, hy, arena, &mut trial_st, weth);
            }
            if arena.selected_count >= 2 {
                let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut trial_st, 0, 6, 4096);
                evaluated += oe2;
            }
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
            if arena.selected_count >= 2 {
                evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
            }
            let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
            let cur_net = exact_selected_net(graph, gas_price, arena);
            if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
                best_sel = arena.selected;
                best_m = arena.selected_count;
                best_st = trial_st;
                *st = best_st;
                best_net = cur_net;
                best_full = cur_full;
                did_struct = true;
                weak_dirty = true;
                committed = true;
                break;
            } else {
                arena.selected = best_sel;
                arena.selected_count = best_m;
                *st = best_st;
                sync_overlay_exact(graph, math, arena);
            }
        }
        if !committed {
            break;
        }
    }

    // D2. Leave-two-out weak-tail replacement (frees 5-8 steps for deep 4/5-hop or multi-cycle refill).
    let mut cur_steps_2 = 0usize;
    for i in 0..best_m {
        cur_steps_2 += best_sel[i].len as usize;
    }
    if (cur_steps_2 >= 56 || best_m >= best_st.max_cycles) && best_m >= 5 && best_st.resizes_left > 0 {
        if weak_dirty {
            let cycle_capped = best_m >= best_st.max_cycles && cur_steps_2 + 4 < MAX_STEPS_PER_TX;
            weak_idx = [usize::MAX; 4];
            let mut weak_dens = [i128::MAX; 4];
            for i in 0..best_m {
                let mut kept = 0usize;
                for idx in 0..best_m {
                    if idx != i {
                        arena.selected[kept] = best_sel[idx];
                        kept += 1;
                    }
                }
                arena.selected_count = kept;
                sync_overlay_exact(graph, math, arena);
                let without_i = exact_selected_net(graph, gas_price, arena);
                let marg = best_net.saturating_sub(without_i);
                let dens = if cycle_capped { marg } else { marg / (best_sel[i].len as i128).max(1) };
                if dens < weak_dens[3] {
                    weak_dens[3] = dens;
                    weak_idx[3] = i;
                    let mut s = 3usize;
                    while s > 0 && weak_dens[s] < weak_dens[s - 1] {
                        weak_dens.swap(s, s - 1);
                        weak_idx.swap(s, s - 1);
                        s -= 1;
                    }
                }
            }
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
        let pairs = [(weak_idx[0], weak_idx[1]), (weak_idx[0], weak_idx[2]), (weak_idx[1], weak_idx[2])];
        for (d0, d1) in pairs {
            if d0 == usize::MAX || d1 == usize::MAX || d0 == d1 || d0 >= best_m || d1 >= best_m {
                continue;
            }
            let mut kept = 0usize;
            for idx in 0..best_m {
                if idx != d0 && idx != d1 {
                    arena.selected[kept] = best_sel[idx];
                    kept += 1;
                }
            }
            arena.selected_count = kept;
            let mut trial_st = best_st;
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut trial_st);
            let freed = MAX_STEPS_PER_TX.saturating_sub(trial_st.steps_used);
            let p_ref = if freed >= 5 { &p5 } else { p };
            if trial_st.steps_used + 2 <= MAX_STEPS_PER_TX && trial_st.applied < trial_st.max_cycles && trial_st.resizes_left > 0 {
                evaluated += post_freed_refill(graph, ctx, p_ref, math, hy, arena, &mut trial_st, weth);
            }
            if arena.selected_count >= 2 {
                let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut trial_st, 0, 6, 4096);
                evaluated += oe2;
            }
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
            if arena.selected_count >= 2 {
                evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
            }
            let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
            let cur_net = exact_selected_net(graph, gas_price, arena);
            if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
                best_sel = arena.selected;
                best_m = arena.selected_count;
                best_st = trial_st;
                *st = best_st;
                best_net = cur_net;
                best_full = cur_full;
                did_struct = true;
                break;
            } else {
                arena.selected = best_sel;
                arena.selected_count = best_m;
                *st = best_st;
                sync_overlay_exact(graph, math, arena);
            }
        }
    }

    // C2. One extra 1-opt / 2-to-1 leg mutation pass if any structural pass above improved the plan.
    if did_struct && arena.selected_count >= 2 {
        let (me2, did_mut2) = mutate_selected_legs(graph, ctx, p, math, hy, arena, st, weth);
        evaluated += me2;
        if did_mut2 {
            if arena.selected_count >= 2 {
                let _ = coalesce_duplicate_cycles(graph, ctx, math, arena, st);
                let (oe2, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 8192);
                evaluated += oe2;
            }
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
            if arena.selected_count >= 2 {
                evaluated += polish_shared_exact::<M, false>(graph, ctx, p, math, arena);
            }
            let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
            let cur_net = exact_selected_net(graph, gas_price, arena);
            if struct_accept(cur_net, best_net, cur_full, best_full, gas_price) {
                best_sel = arena.selected;
                best_m = arena.selected_count;
                best_st = *st;
                best_net = cur_net;
                best_full = cur_full;
            } else {
                arena.selected = best_sel;
                arena.selected_count = best_m;
                *st = best_st;
                sync_overlay_exact(graph, math, arena);
            }
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // E. Strictly-monotonic extra fine/wide pairwise exact ratio polish (and freed-step refill on cycle absorption).
    if arena.selected_count >= 2 {
        let prev_cnt = arena.selected_count;
        evaluated += polish_shared_exact::<M, true>(graph, ctx, p, math, arena);
        if arena.selected_count < prev_cnt {
            evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
        }
        let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
        let cur_net = exact_selected_net(graph, gas_price, arena);
        if cur_net > best_net && cur_full.net > best_full.net {
            best_sel = arena.selected;
            best_m = arena.selected_count;
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
            best_st = *st;
            best_net = cur_net;
            best_full = cur_full;
            if best_m < prev_cnt
                && best_st.steps_used + 2 <= MAX_STEPS_PER_TX
                && best_m < best_st.max_cycles
                && best_st.resizes_left > 0
            {
                let mut trial_st = best_st;
                evaluated += post_freed_refill(graph, ctx, p, math, hy, arena, &mut trial_st, weth);
                if arena.selected_count > best_m {
                    evaluated += polish_unshared_exact(graph, ctx, p, math, arena);
                    if arena.selected_count >= 2 {
                        evaluated += polish_shared_exact::<M, true>(graph, ctx, p, math, arena);
                    }
                    let rf_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
                    let rf_net = exact_selected_net(graph, gas_price, arena);
                    if struct_accept(rf_net, best_net, rf_full, best_full, gas_price) {
                        best_sel = arena.selected;
                        best_m = arena.selected_count;
                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut trial_st);
                        best_st = trial_st;
                        *st = best_st;
                        best_net = rf_net;
                        best_full = rf_full;
                    } else {
                        arena.selected = best_sel;
                        arena.selected_count = best_m;
                        *st = best_st;
                        sync_overlay_exact(graph, math, arena);
                    }
                } else {
                    arena.selected = best_sel;
                    arena.selected_count = best_m;
                    *st = best_st;
                    sync_overlay_exact(graph, math, arena);
                }
            }
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            *st = best_st;
            sync_overlay_exact(graph, math, arena);
        }
    }

    // F. Strictly-monotonic low-threshold post-polish residual refill for tight-spread pools
    // (0.1–2.0 bps residual spreads on deep venues that the primary 2 bps threshold filters out).
    if best_st.steps_used + 2 <= MAX_STEPS_PER_TX
        && best_m < best_st.max_cycles
        && best_st.resizes_left > 0
    {
        evaluated += post_polish_low_thr_refill(
            graph,
            ctx,
            p,
            math,
            hy,
            arena,
            st,
            weth,
            &mut best_sel,
            &mut best_m,
            &mut best_st,
            &mut best_net,
            &mut best_full,
        );
    }
    evaluated
}

#[inline(never)]
#[cold]
#[allow(clippy::too_many_arguments)]
fn post_polish_low_thr_refill<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
    best_sel: &mut [SelectedCycle; MAX_CYCLES_PER_PLAN],
    best_m: &mut usize,
    best_st: &mut StackState,
    best_net: &mut i128,
    best_full: &mut FullNetStats,
) -> u32 {
    const LOW_THR_SCALES: [(u128, u128); 7] = [(300, 1), (100, 1), (25, 1), (5, 1), (2, 1), (1, 1), (1, 4)];
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut p_low = *p;
    p_low.min_neg_log_threshold = p.min_neg_log_threshold.min(0.000002);
    p_low.min_profit_gas_mult = p.min_profit_gas_mult.min(1.0);
    let mut evaluated = 0u32;

    for round in 0..4usize {
        if best_st.steps_used + 2 > MAX_STEPS_PER_TX
            || *best_m >= best_st.max_cycles
            || best_st.resizes_left == 0
        {
            break;
        }
        arena.selected = *best_sel;
        arena.selected_count = *best_m;
        let mut trial_st = *best_st;
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut trial_st);

        let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
        arena.cands.reset_with_bucket_cap(p_low.max_candidates as usize, 0);
        for i in 0..arena.dirty_count {
            arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
        }
        let mut eff_s: (u128, u128) = (0, 0);
        for &(sn, sd) in &LOW_THR_SCALES {
            let only_overlay = eff_s == (sn, sd);
            reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
            eff_s = (sn, sd);
            let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
            if !(p_low.spfa_gate && spfa_converged(graph, arena)) {
                search_candidates(graph, hy, &p_low, arena, weth, had_touched, probe_mode);
            }
        }
        for e in 0..graph.edge_count {
            arena.eff[e] = graph.edges[e].neg_log_rate;
        }
        if arena.dirty_count > 0 {
            reprice_dirty_edges(graph, hy, arena);
        }
        if !(p_low.spfa_gate && spfa_converged(graph, arena)) {
            search_candidates(graph, hy, &p_low, arena, weth, had_touched, 2u8);
        }
        if arena.dirty_count > 0 {
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
            }
            for i in 0..ctx.touched_count {
                arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
            }
        }

        if arena.cands.len == 0 {
            arena.selected = *best_sel;
            arena.selected_count = *best_m;
            *st = *best_st;
            sync_overlay_exact(graph, math, arena);
            break;
        }

        let ep_before = trial_st.epoch;
        let (se, _) = stack_cycles(
            graph,
            ctx,
            &p_low,
            math,
            hy,
            arena,
            &mut trial_st,
            MAX_PASSES + 14 + round,
            MAX_STEPS_PER_TX,
            0,
            0,
            0,
            false,
        );
        evaluated += se;
        if trial_st.epoch == ep_before {
            arena.selected = *best_sel;
            arena.selected_count = *best_m;
            *st = *best_st;
            sync_overlay_exact(graph, math, arena);
            break;
        }

        if arena.selected_count >= 2 {
            let _ = coalesce_duplicate_cycles(graph, ctx, math, arena, &mut trial_st);
            let (oe, _) = reoptimize_selected(graph, ctx, &p_low, math, hy, arena, &mut trial_st, 0, 8, 8192);
            evaluated += oe;
        }
        evaluated += polish_unshared_exact(graph, ctx, &p_low, math, arena);
        if arena.selected_count >= 2 {
            evaluated += polish_shared_exact::<M, true>(graph, ctx, &p_low, math, arena);
        }

        let cur_full = exact_selected_net_full(graph, gas_price, math, arena, weth);
        let cur_net = exact_selected_net(graph, gas_price, arena);
        if struct_accept(cur_net, *best_net, cur_full, *best_full, gas_price) {
            *best_sel = arena.selected;
            *best_m = arena.selected_count;
            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut trial_st);
            *best_st = trial_st;
            *st = *best_st;
            *best_net = cur_net;
            *best_full = cur_full;
        } else {
            arena.selected = *best_sel;
            arena.selected_count = *best_m;
            *st = *best_st;
            sync_overlay_exact(graph, math, arena);
            break;
        }
    }
    evaluated
}

#[inline(never)]
#[cold]
fn splice_interior_cycles<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> (u32, bool) {
    const MAX_CANCEL_ROUNDS: usize = 3;
    const MAX_CANCEL_ATTEMPTS: usize = 16;
    const MAX_CROSS_ROUNDS: usize = 2;
    const MAX_CROSS_ATTEMPTS: usize = 16;

    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in || arena.selected_count < 2 {
        return (0, false);
    }
    let mut evals = 0u32;
    let mut changed = false;

    // Pass A: Opposing interior-edge cancellation (tier 0 = same pool, tier 1 = opposing token pair).
    let mut attempts = 0usize;
    'cancel: for _round in 0..MAX_CANCEL_ROUNDS {
        if attempts >= MAX_CANCEL_ATTEMPTS || arena.selected_count < 2 {
            break;
        }
        sync_overlay_exact(graph, math, arena);
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        let refill_tol = (snap_net / 80).max(0);

        for tier in 0..2usize {
            for i in 0..snap_m {
                let ci = snap_sel[i];
                let li = ci.len as usize;
                for j in (i + 1)..snap_m {
                    let cj = snap_sel[j];
                    let lj = cj.len as usize;
                    for pi in 0..li {
                        let ei = &graph.edges[ci.edges[pi] as usize];
                        for qj in 0..lj {
                            if attempts >= MAX_CANCEL_ATTEMPTS {
                                break 'cancel;
                            }
                            // WETH-boundary opposing bridges are already covered by splice_weth_bridge_cycles.
                            if (pi + 1 == li && qj == 0) || (pi == 0 && qj + 1 == lj) {
                                continue;
                            }
                            let ej = &graph.edges[cj.edges[qj] as usize];
                            if ei.from_token != ej.to_token || ei.to_token != ej.from_token {
                                continue;
                            }
                            let same_pool = ei.pool_id == ej.pool_id;
                            if (tier == 0 && !same_pool) || (tier == 1 && same_pool) {
                                continue;
                            }
                            // c1 = ci[0..pi] + cj[qj+1..lj], c2 = cj[0..qj] + ci[pi+1..li]
                            let len1 = pi + (lj - 1 - qj);
                            let len2 = qj + (li - 1 - pi);
                            let mut e1 = [0u16; MAX_HOPS];
                            let mut v1 = false;
                            if (2..=MAX_HOPS).contains(&len1) {
                                let mut k = 0usize;
                                for r in 0..pi {
                                    e1[k] = ci.edges[r];
                                    k += 1;
                                }
                                for r in (qj + 1)..lj {
                                    e1[k] = cj.edges[r];
                                    k += 1;
                                }
                                v1 = validate_simple_weth_cycle(graph, weth, &e1, len1, &snap_sel, snap_m, i, j);
                            }
                            let mut e2 = [0u16; MAX_HOPS];
                            let mut v2 = false;
                            if (2..=MAX_HOPS).contains(&len2) {
                                let mut k = 0usize;
                                for r in 0..qj {
                                    e2[k] = cj.edges[r];
                                    k += 1;
                                }
                                for r in (pi + 1)..li {
                                    e2[k] = ci.edges[r];
                                    k += 1;
                                }
                                v2 = validate_simple_weth_cycle(graph, weth, &e2, len2, &snap_sel, snap_m, i, j);
                            }
                            if !v1 && !v2 {
                                continue;
                            }
                            if v1 && v2 && len1 == len2 {
                                let mut same_c = true;
                                for r in 0..len1 {
                                    if e1[r] != e2[r] {
                                        same_c = false;
                                        break;
                                    }
                                }
                                if same_c {
                                    v2 = false;
                                }
                            }
                            attempts += 1;

                            let mut kept = 0usize;
                            for idx in 0..snap_m {
                                if idx != i && idx != j {
                                    arena.selected[kept] = snap_sel[idx];
                                    kept += 1;
                                }
                            }
                            arena.selected_count = kept;
                            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            let mut added = 0usize;
                            if v1 && arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + len1 <= MAX_STEPS_PER_TX {
                                if let Some(sz) = size_cycle(graph, &arena.overlay, math, &e1[..len1], min_in, max_in, p) {
                                    evals += sz.evals;
                                    if sz.profit > 0 {
                                        let si = arena.selected_count;
                                        arena.selected[si] = SelectedCycle {
                                            len: len1 as u8,
                                            edges: e1,
                                            amount_in: sz.amount_in,
                                            amount_out: sz.amount_out,
                                        };
                                        arena.selected_count += 1;
                                        added += 1;
                                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                    }
                                }
                            }
                            if v2 && arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + len2 <= MAX_STEPS_PER_TX {
                                if let Some(sz) = size_cycle(graph, &arena.overlay, math, &e2[..len2], min_in, max_in, p) {
                                    evals += sz.evals;
                                    if sz.profit > 0 {
                                        let si = arena.selected_count;
                                        arena.selected[si] = SelectedCycle {
                                            len: len2 as u8,
                                            edges: e2,
                                            amount_in: sz.amount_in,
                                            amount_out: sz.amount_out,
                                        };
                                        arena.selected_count += 1;
                                        added += 1;
                                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                    }
                                }
                            }
                            if added > 0 {
                                if arena.selected_count >= 2 {
                                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 8, 4096);
                                    evals += oe;
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                                let mid_net = exact_selected_net(graph, gas_price, arena);
                                if (mid_net > snap_net || (snap_st.steps_used >= 56 && mid_net >= snap_net.saturating_sub(refill_tol)))
                                    && st.steps_used + 2 <= MAX_STEPS_PER_TX
                                    && st.applied < st.max_cycles
                                    && st.resizes_left > 0
                                {
                                    evals += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                                if exact_selected_net(graph, gas_price, arena) > snap_net {
                                    changed = true;
                                    continue 'cancel;
                                }
                            }
                            arena.selected = snap_sel;
                            arena.selected_count = snap_m;
                            *st = snap_st;
                            sync_overlay_exact(graph, math, arena);
                        }
                    }
                }
            }
        }
        break;
    }

    // Pass B: 2-Opt interior-token crossover on pairs sharing a pool.
    let mut cross_attempts = 0usize;
    'cross: for _round in 0..MAX_CROSS_ROUNDS {
        if cross_attempts >= MAX_CROSS_ATTEMPTS || arena.selected_count < 2 {
            break;
        }
        sync_overlay_exact(graph, math, arena);
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        let refill_tol = (snap_net / 100).max(0);

        for i in 0..snap_m {
            let ci = snap_sel[i];
            let li = ci.len as usize;
            if li < 3 {
                continue;
            }
            for j in (i + 1)..snap_m {
                let cj = snap_sel[j];
                let lj = cj.len as usize;
                if lj < 3 {
                    continue;
                }
                let mut shares_pool = false;
                'sp: for a in 0..li {
                    let pa = graph.edges[ci.edges[a] as usize].pool_id;
                    for b in 0..lj {
                        if graph.edges[cj.edges[b] as usize].pool_id == pa {
                            shares_pool = true;
                            break 'sp;
                        }
                    }
                }
                if !shares_pool {
                    continue;
                }
                for pi in 0..(li - 1) {
                    let mid = graph.edges[ci.edges[pi] as usize].to_token;
                    if mid == weth {
                        continue;
                    }
                    for qj in 0..(lj - 1) {
                        if cross_attempts >= MAX_CROSS_ATTEMPTS {
                            break 'cross;
                        }
                        if graph.edges[cj.edges[qj] as usize].to_token != mid {
                            continue;
                        }
                        let len1 = (pi + 1) + (lj - 1 - qj);
                        let len2 = (qj + 1) + (li - 1 - pi);
                        let mut e1 = [0u16; MAX_HOPS];
                        let mut v1 = false;
                        if (2..=MAX_HOPS).contains(&len1) {
                            let mut k = 0usize;
                            for r in 0..=pi {
                                e1[k] = ci.edges[r];
                                k += 1;
                            }
                            for r in (qj + 1)..lj {
                                e1[k] = cj.edges[r];
                                k += 1;
                            }
                            let eq_orig = (len1 == li && e1[..len1] == ci.edges[..li]) || (len1 == lj && e1[..len1] == cj.edges[..lj]);
                            if !eq_orig {
                                v1 = validate_simple_weth_cycle(graph, weth, &e1, len1, &snap_sel, snap_m, i, j);
                            }
                        }
                        let mut e2 = [0u16; MAX_HOPS];
                        let mut v2 = false;
                        if (2..=MAX_HOPS).contains(&len2) {
                            let mut k = 0usize;
                            for r in 0..=qj {
                                e2[k] = cj.edges[r];
                                k += 1;
                            }
                            for r in (pi + 1)..li {
                                e2[k] = ci.edges[r];
                                k += 1;
                            }
                            let eq_orig = (len2 == li && e2[..len2] == ci.edges[..li]) || (len2 == lj && e2[..len2] == cj.edges[..lj]);
                            if !eq_orig {
                                v2 = validate_simple_weth_cycle(graph, weth, &e2, len2, &snap_sel, snap_m, i, j);
                            }
                        }
                        if !v1 && !v2 {
                            continue;
                        }
                        if v1 && v2 && len1 == len2 && e1[..len1] == e2[..len2] {
                            v2 = false;
                        }
                        cross_attempts += 1;

                        let mut kept = 0usize;
                        for idx in 0..snap_m {
                            if idx != i && idx != j {
                                arena.selected[kept] = snap_sel[idx];
                                kept += 1;
                            }
                        }
                        arena.selected_count = kept;
                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                        let mut added = 0usize;
                        if v1 && arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + len1 <= MAX_STEPS_PER_TX {
                            if let Some(sz) = size_cycle(graph, &arena.overlay, math, &e1[..len1], min_in, max_in, p) {
                                evals += sz.evals;
                                if sz.profit > 0 {
                                    let si = arena.selected_count;
                                    arena.selected[si] = SelectedCycle {
                                        len: len1 as u8,
                                        edges: e1,
                                        amount_in: sz.amount_in,
                                        amount_out: sz.amount_out,
                                    };
                                    arena.selected_count += 1;
                                    added += 1;
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                            }
                        }
                        if v2 && arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + len2 <= MAX_STEPS_PER_TX {
                            if let Some(sz) = size_cycle(graph, &arena.overlay, math, &e2[..len2], min_in, max_in, p) {
                                evals += sz.evals;
                                if sz.profit > 0 {
                                    let si = arena.selected_count;
                                    arena.selected[si] = SelectedCycle {
                                        len: len2 as u8,
                                        edges: e2,
                                        amount_in: sz.amount_in,
                                        amount_out: sz.amount_out,
                                    };
                                    arena.selected_count += 1;
                                    added += 1;
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                            }
                        }
                        if added > 0 {
                            if arena.selected_count >= 2 {
                                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 6, 2048);
                                evals += oe;
                                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            }
                            let mid_net = exact_selected_net(graph, gas_price, arena);
                            if st.steps_used < snap_st.steps_used
                                && (mid_net > snap_net || (snap_st.steps_used >= 56 && mid_net >= snap_net.saturating_sub(refill_tol)))
                                && st.steps_used + 2 <= MAX_STEPS_PER_TX
                                && st.applied < st.max_cycles
                                && st.resizes_left > 0
                            {
                                evals += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
                                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            }
                            if exact_selected_net(graph, gas_price, arena) > snap_net {
                                changed = true;
                                continue 'cross;
                            }
                        }
                        arena.selected = snap_sel;
                        arena.selected_count = snap_m;
                        *st = snap_st;
                        sync_overlay_exact(graph, math, arena);
                    }
                }
            }
        }
        break;
    }

    if changed {
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    }
    (evals, changed)
}

/// Strictly-monotonic 1-opt parallel-edge pool substitution (de-conflicting contested pools and
/// upgrading individual legs) plus 2-to-1 direct-edge shortcut compression.
/// Zero heap allocations; bounded attempts; commits strictly on exact_selected_net improvement.
#[inline(never)]
#[cold]
fn mutate_selected_legs<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> (u32, bool) {
    const MAX_SUB_ROUNDS: usize = 6;
    const MAX_SUB_ATTEMPTS: usize = 128;
    const MAX_SHORT_ROUNDS: usize = 4;
    const MAX_SHORT_ATTEMPTS: usize = 64;

    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in || arena.selected_count == 0 {
        return (0, false);
    }
    let mut evals = 0u32;
    let mut changed = false;

    // Pass A: 1-Opt parallel-edge pool substitution (tier 0 = contested pools, tier 1 = uncontested).
    let mut sub_attempts = 0usize;
    'sub: for _round in 0..MAX_SUB_ROUNDS {
        if sub_attempts >= MAX_SUB_ATTEMPTS || arena.selected_count == 0 {
            break;
        }
        sync_overlay_exact(graph, math, arena);
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);

        let mut pids = [PoolId(0); MAX_STEPS_PER_TX];
        let mut puses = [0u8; MAX_STEPS_PER_TX];
        let mut d = 0usize;
        for i in 0..snap_m {
            let c = snap_sel[i];
            for q in 0..(c.len as usize) {
                let pid = graph.edges[c.edges[q] as usize].pool_id;
                let mut found = None;
                for k in 0..d {
                    if pids[k] == pid {
                        found = Some(k);
                        break;
                    }
                }
                if let Some(k) = found {
                    puses[k] = puses[k].saturating_add(1);
                } else if d < MAX_STEPS_PER_TX {
                    pids[d] = pid;
                    puses[d] = 1;
                    d += 1;
                }
            }
        }
        let pool_use_count = |pid: PoolId| -> u8 {
            for k in 0..d {
                if pids[k] == pid {
                    return puses[k];
                }
            }
            0
        };

        let mut ord = [0usize; MAX_CYCLES_PER_PLAN];
        for i in 0..snap_m {
            ord[i] = i;
        }
        for i in 1..snap_m {
            let key = ord[i];
            let kp = snap_sel[key].amount_out.saturating_sub(snap_sel[key].amount_in);
            let mut j = i;
            while j > 0 && snap_sel[ord[j - 1]].amount_out.saturating_sub(snap_sel[ord[j - 1]].amount_in) < kp {
                ord[j] = ord[j - 1];
                j -= 1;
            }
            ord[j] = key;
        }

        for tier in 0..2usize {
            for oi in 0..snap_m {
                let i = ord[oi];
                let ci = snap_sel[i];
                let len = ci.len as usize;
                let mut cycle_shares = false;
                for q in 0..len {
                    if pool_use_count(graph.edges[ci.edges[q] as usize].pool_id) >= 2 {
                        cycle_shares = true;
                        break;
                    }
                }
                let mut leg_in = [U256::ZERO; MAX_HOPS];
                let mut cur_amt = ci.amount_in;
                for r in 0..len {
                    leg_in[r] = cur_amt;
                    let er = &graph.edges[ci.edges[r] as usize];
                    let nxt = hy.quote(graph.pool(er.pool_id), er, cur_amt);
                    cur_amt = if nxt.is_zero() {
                        hy.quote(pool_state(graph, &arena.overlay, er.pool_id), er, cur_amt)
                    } else {
                        nxt
                    };
                }
                for q in 0..len {
                    if sub_attempts >= MAX_SUB_ATTEMPTS {
                        break 'sub;
                    }
                    let orig_ei = ci.edges[q];
                    let e_old = graph.edges[orig_ei as usize];
                    let u = e_old.from_token;
                    let v = e_old.to_token;
                    let old_pid = e_old.pool_id;
                    let contested = pool_use_count(old_pid) >= 2;
                    if (tier == 0 && !contested) || (tier == 1 && contested) {
                        continue;
                    }
                    let k_alt = if contested { 4usize } else { 3usize };
                    let q_in = leg_in[q];
                    if q_in.is_zero() {
                        continue;
                    }
                    let q_fb = (q_in >> 2usize).max(U256::from(1u64));

                    let mut best_e = [NO_EDGE; 4];
                    let mut best_out = [U256::ZERO; 4];
                    for &ei in graph.outgoing_edges(u) {
                        let e = &graph.edges[ei as usize];
                        if e.to_token != v || e.pool_id == old_pid {
                            continue;
                        }
                        let mut in_cycle = false;
                        for r in 0..len {
                            if r != q && graph.edges[ci.edges[r] as usize].pool_id == e.pool_id {
                                in_cycle = true;
                                break;
                            }
                        }
                        if in_cycle {
                            continue;
                        }
                        let pool = pool_state(graph, &arena.overlay, e.pool_id);
                        if !pool.active {
                            continue;
                        }
                        let mut score = hy.quote(pool, e, q_in);
                        if score.is_zero() {
                            score = hy.quote(pool, e, q_fb);
                            if score.is_zero() {
                                continue;
                            }
                        }
                        let mut same_slot = None;
                        for s in 0..k_alt {
                            if best_e[s] != NO_EDGE && graph.edges[best_e[s] as usize].pool_id == e.pool_id {
                                same_slot = Some(s);
                                break;
                            }
                        }
                        if let Some(ss) = same_slot {
                            if score > best_out[ss] {
                                best_e[ss] = ei;
                                best_out[ss] = score;
                                let mut s = ss;
                                while s > 0 && best_out[s] > best_out[s - 1] {
                                    best_out.swap(s, s - 1);
                                    best_e.swap(s, s - 1);
                                    s -= 1;
                                }
                            }
                        } else if score > best_out[k_alt - 1] {
                            best_e[k_alt - 1] = ei;
                            best_out[k_alt - 1] = score;
                            let mut s = k_alt - 1;
                            while s > 0 && best_out[s] > best_out[s - 1] {
                                best_out.swap(s, s - 1);
                                best_e.swap(s, s - 1);
                                s -= 1;
                            }
                        }
                    }

                    for s in 0..k_alt {
                        let alt_ei = best_e[s];
                        if alt_ei == NO_EDGE || sub_attempts >= MAX_SUB_ATTEMPTS {
                            break;
                        }
                        let mut cand_edges = ci.edges;
                        cand_edges[q] = alt_ei;
                        if !validate_simple_weth_cycle(graph, weth, &cand_edges, len, &snap_sel, snap_m, i, usize::MAX) {
                            continue;
                        }
                        sub_attempts += 1;

                        let alt_pid = graph.edges[alt_ei as usize].pool_id;
                        let alt_shared = pool_use_count(alt_pid) > 0;

                        let mut kept = 0usize;
                        for idx in 0..snap_m {
                            if idx != i {
                                arena.selected[kept] = snap_sel[idx];
                                kept += 1;
                            }
                        }
                        arena.selected_count = kept;
                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                        if arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + len <= MAX_STEPS_PER_TX {
                            if let Some(sz) = size_cycle(graph, &arena.overlay, math, &cand_edges[..len], min_in, max_in, p) {
                                evals += sz.evals;
                                if sz.profit > 0 {
                                    let si = arena.selected_count;
                                    arena.selected[si] = SelectedCycle {
                                        len: len as u8,
                                        edges: cand_edges,
                                        amount_in: sz.amount_in,
                                        amount_out: sz.amount_out,
                                    };
                                    arena.selected_count += 1;
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                    if arena.selected_count >= 2 && (cycle_shares || alt_shared) {
                                        let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 5, 2048);
                                        evals += oe;
                                        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                    }
                                    if exact_selected_net(graph, gas_price, arena) > snap_net {
                                        changed = true;
                                        continue 'sub;
                                    }
                                }
                            }
                        }
                        arena.selected = snap_sel;
                        arena.selected_count = snap_m;
                        *st = snap_st;
                        sync_overlay_exact(graph, math, arena);
                    }
                }
            }
        }
        break;
    }

    // Pass B: 2-to-1 direct-edge shortcut compression (saves 1 step + intermediate fee/gas).
    let mut short_attempts = 0usize;
    'short: for _round in 0..MAX_SHORT_ROUNDS {
        if short_attempts >= MAX_SHORT_ATTEMPTS || arena.selected_count == 0 {
            break;
        }
        sync_overlay_exact(graph, math, arena);
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        let refill_tol = (snap_net / 120).max(0);

        let mut ord_s = [0usize; MAX_CYCLES_PER_PLAN];
        for i in 0..snap_m {
            ord_s[i] = i;
        }
        for i in 1..snap_m {
            let key = ord_s[i];
            let kp = snap_sel[key].amount_out.saturating_sub(snap_sel[key].amount_in);
            let mut j = i;
            while j > 0 && snap_sel[ord_s[j - 1]].amount_out.saturating_sub(snap_sel[ord_s[j - 1]].amount_in) < kp {
                ord_s[j] = ord_s[j - 1];
                j -= 1;
            }
            ord_s[j] = key;
        }

        for oi in 0..snap_m {
            let i = ord_s[oi];
            let ci = snap_sel[i];
            let len = ci.len as usize;
            if len < 3 {
                continue;
            }
            let mut leg_in = [U256::ZERO; MAX_HOPS];
            let mut cur_amt = ci.amount_in;
            for r in 0..len {
                leg_in[r] = cur_amt;
                let er = &graph.edges[ci.edges[r] as usize];
                let nxt = hy.quote(graph.pool(er.pool_id), er, cur_amt);
                cur_amt = if nxt.is_zero() {
                    hy.quote(pool_state(graph, &arena.overlay, er.pool_id), er, cur_amt)
                } else {
                    nxt
                };
            }
            for q in 0..(len - 1) {
                if short_attempts >= MAX_SHORT_ATTEMPTS {
                    break 'short;
                }
                let u = graph.edges[ci.edges[q] as usize].from_token;
                let v = graph.edges[ci.edges[q + 1] as usize].to_token;
                if u == v {
                    continue;
                }
                let q_in = leg_in[q];
                if q_in.is_zero() {
                    continue;
                }
                let q_fb = (q_in >> 2usize).max(U256::from(1u64));
                let mut best_e = [NO_EDGE; 3];
                let mut best_out = [U256::ZERO; 3];
                for &ei in graph.outgoing_edges(u) {
                    let e = &graph.edges[ei as usize];
                    if e.to_token != v {
                        continue;
                    }
                    let mut in_rem = false;
                    for r in 0..len {
                        if r != q && r != q + 1 && graph.edges[ci.edges[r] as usize].pool_id == e.pool_id {
                            in_rem = true;
                            break;
                        }
                    }
                    if in_rem {
                        continue;
                    }
                    let pool = pool_state(graph, &arena.overlay, e.pool_id);
                    if !pool.active {
                        continue;
                    }
                    let mut score = hy.quote(pool, e, q_in);
                    if score.is_zero() {
                        score = hy.quote(pool, e, q_fb);
                        if score.is_zero() {
                            continue;
                        }
                    }
                    let mut same_slot = None;
                    for s in 0..3usize {
                        if best_e[s] != NO_EDGE && graph.edges[best_e[s] as usize].pool_id == e.pool_id {
                            same_slot = Some(s);
                            break;
                        }
                    }
                    if let Some(ss) = same_slot {
                        if score > best_out[ss] {
                            best_e[ss] = ei;
                            best_out[ss] = score;
                            let mut s = ss;
                            while s > 0 && best_out[s] > best_out[s - 1] {
                                best_out.swap(s, s - 1);
                                best_e.swap(s, s - 1);
                                s -= 1;
                            }
                        }
                    } else if score > best_out[2] {
                        best_e[2] = ei;
                        best_out[2] = score;
                        let mut s = 2usize;
                        while s > 0 && best_out[s] > best_out[s - 1] {
                            best_out.swap(s, s - 1);
                            best_e.swap(s, s - 1);
                            s -= 1;
                        }
                    }
                }
                for s in 0..3usize {
                    let dir_ei = best_e[s];
                    if dir_ei == NO_EDGE || short_attempts >= MAX_SHORT_ATTEMPTS {
                        break;
                    }
                    let slen = len - 1;
                    let mut sedges = [0u16; MAX_HOPS];
                    let mut k = 0usize;
                    for r in 0..q {
                        sedges[k] = ci.edges[r];
                        k += 1;
                    }
                    sedges[k] = dir_ei;
                    k += 1;
                    for r in (q + 2)..len {
                        sedges[k] = ci.edges[r];
                        k += 1;
                    }
                    if !validate_simple_weth_cycle(graph, weth, &sedges, slen, &snap_sel, snap_m, i, usize::MAX) {
                        continue;
                    }
                    short_attempts += 1;

                    let mut kept = 0usize;
                    for idx in 0..snap_m {
                        if idx != i {
                            arena.selected[kept] = snap_sel[idx];
                            kept += 1;
                        }
                    }
                    arena.selected_count = kept;
                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                    if arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + slen <= MAX_STEPS_PER_TX {
                        if let Some(sz) = size_cycle(graph, &arena.overlay, math, &sedges[..slen], min_in, max_in, p) {
                            evals += sz.evals;
                            if sz.profit > 0 {
                                let si = arena.selected_count;
                                arena.selected[si] = SelectedCycle {
                                    len: slen as u8,
                                    edges: sedges,
                                    amount_in: sz.amount_in,
                                    amount_out: sz.amount_out,
                                };
                                arena.selected_count += 1;
                                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                if arena.selected_count >= 2 {
                                    let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 5, 2048);
                                    evals += oe;
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                                let mid_net = exact_selected_net(graph, gas_price, arena);
                                if (mid_net > snap_net || (snap_st.steps_used >= 56 && mid_net >= snap_net.saturating_sub(refill_tol)))
                                    && st.steps_used + 2 <= MAX_STEPS_PER_TX
                                    && st.applied < st.max_cycles
                                    && st.resizes_left > 0
                                {
                                    evals += post_freed_refill(graph, ctx, p, math, hy, arena, st, weth);
                                    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                                }
                                if exact_selected_net(graph, gas_price, arena) > snap_net {
                                    changed = true;
                                    continue 'short;
                                }
                            }
                        }
                    }
                    arena.selected = snap_sel;
                    arena.selected_count = snap_m;
                    *st = snap_st;
                    sync_overlay_exact(graph, math, arena);
                }
            }
        }
        break;
    }

    // Pass C: 1-to-2 leg expansion (u -> v replaced by u -> w -> v) when spare step budget exists.
    const MAX_EXPAND_ROUNDS: usize = 3;
    const MAX_EXPAND_ATTEMPTS: usize = 18;
    let mut exp_attempts = 0usize;
    'expand: for _round in 0..MAX_EXPAND_ROUNDS {
        if exp_attempts >= MAX_EXPAND_ATTEMPTS || st.steps_used + 1 > MAX_STEPS_PER_TX {
            break;
        }
        sync_overlay_exact(graph, math, arena);
        let snap_sel = arena.selected;
        let snap_m = arena.selected_count;
        let snap_st = *st;
        let snap_net = exact_selected_net(graph, gas_price, arena);
        for i in 0..snap_m {
            let ci = snap_sel[i];
            let len = ci.len as usize;
            if len >= MAX_HOPS || snap_st.steps_used + 1 > MAX_STEPS_PER_TX {
                continue;
            }
            let mut leg_in = [U256::ZERO; MAX_HOPS];
            let mut leg_out = [U256::ZERO; MAX_HOPS];
            let mut cur_amt = ci.amount_in;
            for q in 0..len {
                leg_in[q] = cur_amt;
                let e = &graph.edges[ci.edges[q] as usize];
                let pool = pool_state(graph, &arena.overlay, e.pool_id);
                let nxt = if pool.active { hy.quote(pool, e, cur_amt) } else { U256::ZERO };
                leg_out[q] = nxt;
                cur_amt = if nxt.is_zero() {
                    if q + 1 == len { ci.amount_out } else { U256::ZERO }
                } else {
                    nxt
                };
            }
            for q in 0..len {
                if exp_attempts >= MAX_EXPAND_ATTEMPTS {
                    break 'expand;
                }
                let q_in = leg_in[q];
                let q_cur_out = leg_out[q];
                if q_in.is_zero() || q_cur_out.is_zero() {
                    continue;
                }
                let eq = &graph.edges[ci.edges[q] as usize];
                let u = eq.from_token;
                let v = eq.to_token;
                let mut best_e1 = NO_EDGE;
                let mut best_e2 = NO_EDGE;
                let mut best_two_out = q_cur_out;
                for &ei1 in graph.outgoing_edges(u) {
                    let e1 = &graph.edges[ei1 as usize];
                    let w = e1.to_token;
                    if w == v || w == u || w == weth {
                        continue;
                    }
                    let mut bad_e1 = false;
                    for r in 0..len {
                        let er = &graph.edges[ci.edges[r] as usize];
                        if er.pool_id == e1.pool_id || (r != q && (er.from_token == w || er.to_token == w)) {
                            bad_e1 = true;
                            break;
                        }
                    }
                    if bad_e1 {
                        continue;
                    }
                    let p1 = pool_state(graph, &arena.overlay, e1.pool_id);
                    if !p1.active {
                        continue;
                    }
                    let mid = hy.quote(p1, e1, q_in);
                    if mid.is_zero() {
                        continue;
                    }
                    for &ei2 in graph.outgoing_edges(w) {
                        let e2 = &graph.edges[ei2 as usize];
                        if e2.to_token != v || e2.pool_id == e1.pool_id {
                            continue;
                        }
                        let mut in_rem2 = false;
                        for r in 0..len {
                            if graph.edges[ci.edges[r] as usize].pool_id == e2.pool_id {
                                in_rem2 = true;
                                break;
                            }
                        }
                        if in_rem2 {
                            continue;
                        }
                        let p2 = pool_state(graph, &arena.overlay, e2.pool_id);
                        if !p2.active {
                            continue;
                        }
                        let out2 = hy.quote(p2, e2, mid);
                        if out2 > best_two_out {
                            best_two_out = out2;
                            best_e1 = ei1;
                            best_e2 = ei2;
                        }
                    }
                }
                if best_e1 == NO_EDGE || best_e2 == NO_EDGE {
                    continue;
                }
                let elen = len + 1;
                let mut eedges = [0u16; MAX_HOPS];
                let mut k = 0usize;
                for r in 0..q {
                    eedges[k] = ci.edges[r];
                    k += 1;
                }
                eedges[k] = best_e1;
                k += 1;
                eedges[k] = best_e2;
                k += 1;
                for r in (q + 1)..len {
                    eedges[k] = ci.edges[r];
                    k += 1;
                }
                if !validate_simple_weth_cycle(graph, weth, &eedges, elen, &snap_sel, snap_m, i, usize::MAX) {
                    continue;
                }
                exp_attempts += 1;

                let mut kept = 0usize;
                for idx in 0..snap_m {
                    if idx != i {
                        arena.selected[kept] = snap_sel[idx];
                        kept += 1;
                    }
                }
                arena.selected_count = kept;
                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                if arena.selected_count < MAX_CYCLES_PER_PLAN && st.steps_used + elen <= MAX_STEPS_PER_TX {
                    if let Some(sz) = size_cycle(graph, &arena.overlay, math, &eedges[..elen], min_in, max_in, p) {
                        evals += sz.evals;
                        if sz.profit > 0 {
                            let si = arena.selected_count;
                            arena.selected[si] = SelectedCycle {
                                len: elen as u8,
                                edges: eedges,
                                amount_in: sz.amount_in,
                                amount_out: sz.amount_out,
                            };
                            arena.selected_count += 1;
                            let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            if arena.selected_count >= 2 {
                                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 5, 2048);
                                evals += oe;
                                let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
                            }
                            if exact_selected_net(graph, gas_price, arena) > snap_net {
                                changed = true;
                                continue 'expand;
                            }
                        }
                    }
                }
                arena.selected = snap_sel;
                arena.selected_count = snap_m;
                *st = snap_st;
                sync_overlay_exact(graph, math, arena);
            }
        }
        break;
    }

    if changed {
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    }
    (evals, changed)
}

/// Strictly-monotonic exact-marginal pruning & tail-replacement LNS pass.
/// Computes leave-one-out exact_selected_net (including warm/cold EIP-2929 & crossed-tick gas)
/// for every selected cycle: prunes net-negative drag cycles, then tests replacing the true
/// lowest-marginal-density tail with diverse-bucket + uncapped high-density residual cycles.
/// Zero heap allocations; commits strictly on exact_selected_net improvement.
fn ruin_exact_marginal_step_capped<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> u32 {
    const MARG_SCALES: [(u128, u128); 5] = [(100, 1), (25, 1), (5, 1), (1, 1), (1, 4)];
    // (target_free_steps, long_only, bucket_cap)
    const MARG_MOVES: [(usize, bool, u8); 5] = [
        (5, false, 6),
        (10, false, 6),
        (10, false, 0),
        (16, false, 6),
        (8, true, 6),
    ];
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let mut evals = 0u32;

    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    let mut best_sel = arena.selected;
    let mut best_m = arena.selected_count;
    let mut best_st = *st;
    let mut best_net = exact_selected_net(graph, gas_price, arena);
    if best_m < 4 {
        return 0;
    }

    // 1. Exact leave-one-out marginal contribution for every cycle (bounded by MAX_CYCLES_PER_PLAN).
    let mut marg_net = [0i128; MAX_CYCLES_PER_PLAN];
    let mut marg_dens = [0i128; MAX_CYCLES_PER_PLAN];
    let mut worst_neg: Option<usize> = None;
    let mut worst_neg_val = 0i128;
    for drop_i in 0..best_m {
        let mut kept = 0usize;
        for j in 0..best_m {
            if j != drop_i {
                arena.selected[kept] = best_sel[j];
                kept += 1;
            }
        }
        arena.selected_count = kept;
        let mut tmp_st = best_st;
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut tmp_st);
        let without = exact_selected_net(graph, gas_price, arena);
        let delta = best_net.saturating_sub(without);
        marg_net[drop_i] = delta;
        marg_dens[drop_i] = delta / (best_sel[drop_i].len as i128).max(1);
        if delta <= 0 && delta < worst_neg_val {
            worst_neg_val = delta;
            worst_neg = Some(drop_i);
        }
    }

    // Restore best_sel (or immediately commit pruning a strictly net-negative drag cycle + refill).
    if let Some(di) = worst_neg {
        let mut kept = 0usize;
        for j in 0..best_m {
            if j != di {
                arena.selected[kept] = best_sel[j];
                kept += 1;
            }
        }
        arena.selected_count = kept;
        let mut work_st = best_st;
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut work_st);
        if arena.selected_count >= 2 {
            let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut work_st, 0, 8, 4096);
            evals += oe;
        }
        if work_st.steps_used + 2 <= MAX_STEPS_PER_TX && work_st.applied < work_st.max_cycles && work_st.resizes_left > 0 {
            evals += post_freed_refill(graph, ctx, p, math, hy, arena, &mut work_st, weth);
        }
        let cand_net = exact_selected_net(graph, gas_price, arena);
        if cand_net > best_net {
            best_sel = arena.selected;
            best_m = arena.selected_count;
            best_st = work_st;
            best_net = cand_net;
        } else {
            arena.selected = best_sel;
            arena.selected_count = best_m;
            sync_overlay_exact(graph, math, arena);
        }
    } else {
        arena.selected = best_sel;
        arena.selected_count = best_m;
        sync_overlay_exact(graph, math, arena);
    }

    // 2. Step-capped exact-marginal tail ruin & density-first multi-cycle refill.
    if best_st.steps_used < 52 || best_m < 4 {
        *st = best_st;
        return evals;
    }

    let mut marg_valid = worst_neg.is_none();
    let mut last_won = true;
    for &(target_free, long_only, lns_bcap) in &MARG_MOVES {
        if best_m < 4 {
            break;
        }
        // Recompute quick exact-step-gas density on current best_sel (uses exact marginal from step 1 while unchanged).
        let mut ord = [0usize; MAX_CYCLES_PER_PLAN];
        let mut key_val = [0i128; MAX_CYCLES_PER_PLAN];
        let mut seen_p = [PoolId(0); MAX_STEPS_PER_TX];
        let mut seen_n = 0usize;
        for i in 0..best_m {
            ord[i] = i;
            let sc = &best_sel[i];
            let mut g: u64 = 0;
            for q in 0..(sc.len as usize) {
                let pid = graph.edges[sc.edges[q] as usize].pool_id;
                let mut warm = false;
                for k in 0..seen_n {
                    if seen_p[k] == pid {
                        warm = true;
                        break;
                    }
                }
                if !warm && seen_n < MAX_STEPS_PER_TX {
                    seen_p[seen_n] = pid;
                    seen_n += 1;
                }
                g = g.saturating_add(exact_step_gas(graph.pool(pid).kind, warm));
            }
            let gc = (g as u128).saturating_mul(gas_price);
            let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
            let ni = profit_wei_i128(sc.amount_in, sc.amount_out).saturating_sub(gw);
            let approx_dens = ni / (sc.len as i128).max(1);
            key_val[i] = if marg_valid && i < marg_dens.len() {
                marg_dens[i].min(approx_dens)
            } else {
                approx_dens
            };
        }
        for a in 0..best_m {
            let mut min_k = a;
            for b in (a + 1)..best_m {
                if key_val[ord[b]] < key_val[ord[min_k]] {
                    min_k = b;
                }
            }
            ord.swap(a, min_k);
        }

        let mut drop_mask = 0u64;
        let mut freed = 0usize;
        let mut dropped = 0usize;
        let max_drop = (best_m / 2).max(1);
        for a in 0..best_m {
            if freed >= target_free || dropped >= max_drop {
                break;
            }
            let idx = ord[a];
            let l = best_sel[idx].len as usize;
            if long_only && l < 4 {
                continue;
            }
            drop_mask |= 1u64 << idx;
            freed += l;
            dropped += 1;
        }
        if dropped == 0 {
            continue;
        }

        let mut kept_m = 0usize;
        for i in 0..best_m {
            if ((drop_mask >> i) & 1) == 0 {
                arena.selected[kept_m] = best_sel[i];
                kept_m += 1;
            }
        }
        arena.selected_count = kept_m;
        let mut work_st = best_st;
        work_st.resizes_left = (p.max_resizes as usize).min(512);
        let _ = rebuild_overlay_exact(graph, gas_price, math, arena, &mut work_st);

        let mut eff_s: (u128, u128) = (0, 0);
        for round in 0..2usize {
            if work_st.steps_used >= MAX_STEPS_PER_TX && round > 0 {
                break;
            }
            let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
            arena.cands.reset_with_bucket_cap(p.max_candidates as usize, lns_bcap);
            for i in 0..arena.dirty_count {
                arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
            }
            let scales: &[(u128, u128)] = if round == 0 { &MARG_SCALES } else { &[(5, 1), (1, 1)] };
            for &(sn, sd) in scales {
                let only_overlay = eff_s == (sn, sd);
                reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
                eff_s = (sn, sd);
                let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
                if !(p.spfa_gate && spfa_converged(graph, arena)) {
                    search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
                }
            }
            if eff_s != (0, 0) {
                for e in 0..graph.edge_count {
                    arena.eff[e] = graph.edges[e].neg_log_rate;
                }
                eff_s = (0, 0);
            }
            if arena.dirty_count > 0 {
                reprice_dirty_edges(graph, hy, arena);
            }
            if !(p.spfa_gate && spfa_converged(graph, arena)) {
                search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
            }
            if arena.dirty_count > 0 {
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
                }
                for i in 0..ctx.touched_count {
                    arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
                }
            }
            if arena.cands.len == 0 {
                break;
            }
            let ep_before = work_st.epoch;
            let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, &mut work_st, MAX_PASSES + 13 + round, MAX_STEPS_PER_TX, 0, 0, 0, false);
            evals += se;
            if work_st.epoch == ep_before {
                break;
            }
            if arena.selected_count >= 2 {
                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, &mut work_st, 0, 8, 4096);
                evals += oe;
            }
            if work_st.applied >= work_st.max_cycles || work_st.resizes_left == 0 {
                break;
            }
        }

        let cand_net = exact_selected_net(graph, gas_price, arena);
        if cand_net > best_net {
            best_sel = arena.selected;
            best_m = arena.selected_count;
            best_st = work_st;
            best_net = cand_net;
            marg_valid = false;
            last_won = true;
        } else {
            last_won = false;
        }
    }

    if !last_won {
        arena.selected = best_sel;
        arena.selected_count = best_m;
        sync_overlay_exact(graph, math, arena);
    }
    *st = best_st;
    evals
}

/// Strictly-monotonic refill pass triggered only when final coalescing/reoptimization freed steps.
fn post_freed_refill<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    hy: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    weth: TokenId,
) -> u32 {
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let snap_sel = arena.selected;
    let snap_m = arena.selected_count;
    let snap_st = *st;
    let snap_net = exact_selected_net(graph, gas_price, arena);
    let _ = rebuild_overlay_exact(graph, gas_price, math, arena, st);
    let had_touched = ctx.touched_count > 0 || arena.dirty_count > 0;
    arena.cands.reset_with_bucket_cap(p.max_candidates as usize, 0);
    for i in 0..arena.dirty_count {
        arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
    }
    const POST_SCALES_CAP: [(u128, u128); 4] = [(25, 1), (5, 1), (1, 1), (1, 4)];
    const POST_SCALES_FAST: [(u128, u128); 3] = [(5, 1), (1, 1), (1, 4)];
    let post_scales: &[(u128, u128)] = if snap_st.steps_used >= 52 {
        &POST_SCALES_CAP
    } else {
        &POST_SCALES_FAST
    };
    let mut eff_s: (u128, u128) = (0, 0);
    for &(sn, sd) in post_scales {
        let only_overlay = eff_s == (sn, sd);
        reprice_at_scale(graph, hy, arena, sn, sd, only_overlay);
        eff_s = (sn, sd);
        let probe_mode = if sn <= 2 * sd { 1u8 } else { 0u8 };
        if !(p.spfa_gate && spfa_converged(graph, arena)) {
            search_candidates(graph, hy, p, arena, weth, had_touched, probe_mode);
        }
    }
    for e in 0..graph.edge_count {
        arena.eff[e] = graph.edges[e].neg_log_rate;
    }
    if arena.dirty_count > 0 {
        reprice_dirty_edges(graph, hy, arena);
    }
    if !(p.spfa_gate && spfa_converged(graph, arena)) {
        search_candidates(graph, hy, p, arena, weth, had_touched, 2u8);
    }
    if arena.dirty_count > 0 {
        for i in 0..arena.dirty_count {
            arena.touched_mark[arena.dirty_pools[i].0 as usize] = false;
        }
        for i in 0..ctx.touched_count {
            arena.touched_mark[ctx.touched_pools[i].0 as usize] = true;
        }
    }
    let mut evals = 0u32;
    let mut kept = false;
    if arena.cands.len > 0 {
        let ep_before = st.epoch;
        let (se, _) = stack_cycles(graph, ctx, p, math, hy, arena, st, MAX_PASSES + 12, MAX_STEPS_PER_TX, 0, 0, 0, false);
        evals += se;
        if st.epoch != ep_before {
            if arena.selected_count >= 2 {
                let (oe, _) = reoptimize_selected(graph, ctx, p, math, hy, arena, st, 0, 10, 8192);
                evals += oe;
            }
            if exact_selected_net(graph, gas_price, arena) > snap_net {
                kept = true;
            }
        }
    }
    if !kept {
        arena.selected = snap_sel;
        arena.selected_count = snap_m;
        *st = snap_st;
        sync_overlay_exact(graph, math, arena);
    }
    evals
}

/// Fixed 256-bit dense local-pool bitmask (supports MAX_STEPS_PER_TX <= 255, matching u8 opt_pool_idx).
#[derive(Copy, Clone, Default, PartialEq, Eq)]
struct PoolMask([u128; 2]);

impl PoolMask {
    const ZERO: Self = Self([0, 0]);
    #[inline(always)]
    fn is_zero(self) -> bool {
        (self.0[0] | self.0[1]) == 0
    }
    #[inline(always)]
    fn set(&mut self, k: usize) {
        debug_assert!(k < 256);
        self.0[k >> 7] |= 1u128 << (k & 127);
    }
    #[inline(always)]
    fn contains(self, k: usize) -> bool {
        debug_assert!(k < 256);
        ((self.0[k >> 7] >> (k & 127)) & 1) != 0
    }
    #[inline(always)]
    fn intersects(self, other: Self) -> bool {
        ((self.0[0] & other.0[0]) | (self.0[1] & other.0[1])) != 0
    }
    #[inline(always)]
    fn pop_lsb(&mut self) -> Option<usize> {
        if self.0[0] != 0 {
            let k = self.0[0].trailing_zeros() as usize;
            self.0[0] &= self.0[0] - 1;
            Some(k)
        } else if self.0[1] != 0 {
            let k = self.0[1].trailing_zeros() as usize;
            self.0[1] &= self.0[1] - 1;
            Some(128 + k)
        } else {
            None
        }
    }
}

impl core::ops::BitOr for PoolMask {
    type Output = Self;
    #[inline(always)]
    fn bitor(self, rhs: Self) -> Self {
        Self([self.0[0] | rhs.0[0], self.0[1] | rhs.0[1]])
    }
}

impl core::ops::BitOrAssign for PoolMask {
    #[inline(always)]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0[0] |= rhs.0[0];
        self.0[1] |= rhs.0[1];
    }
}

impl core::ops::BitAnd for PoolMask {
    type Output = Self;
    #[inline(always)]
    fn bitand(self, rhs: Self) -> Self {
        Self([self.0[0] & rhs.0[0], self.0[1] & rhs.0[1]])
    }
}

impl core::ops::BitAndAssign for PoolMask {
    #[inline(always)]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0[0] &= rhs.0[0];
        self.0[1] &= rhs.0[1];
    }
}

fn polish_shared_exact<M: VenueMath, const FINE_EXTRA: bool>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    arena: &mut SearchArena,
) -> u32 {
    const EXACT_PM: [u64; 18] = [750, 850, 920, 950, 970, 985, 992, 996, 998, 1002, 1004, 1008, 1015, 1030, 1050, 1080, 1150, 1250];
    const EXACT_ULTRA_PM: [u64; 6] = [995, 997, 999, 1001, 1003, 1005];
    const EXACT_MICRO_PPM: [u64; 8] = [9992, 9995, 9998, 9999, 10001, 10002, 10005, 10008];
    const EXACT_SUBBPS_PP100K: [u64; 6] = [99992, 99995, 99998, 100002, 100005, 100008];
    const ADD_FRAC_PM: [u64; 8] = [2, 6, 15, 40, 100, 250, 500, 800];
    const ADD_FINE_PPM: [u64; 4] = [1, 3, 7, 13];
    const ADD_SUBBPS_PP100K: [u64; 2] = [2, 5];
    const EXACT_PAIR_BASE: [(u64, u64); 12] = [
        (1040, 960), (960, 1040),
        (1100, 900), (900, 1100),
        (1150, 850), (850, 1150),
        (1200, 800), (800, 1200),
        (1020, 980), (980, 1020),
        (1030, 1030), (970, 970),
    ];
    const EXACT_PAIR_EXTRA: [(u64, u64); 20] = [
        (1002, 998), (998, 1002),
        (1005, 995), (995, 1005),
        (1010, 990), (990, 1010),
        (1020, 980), (980, 1020),
        (1040, 960), (960, 1040),
        (1070, 930), (930, 1070),
        (1180, 820), (820, 1180),
        (1350, 650), (650, 1350),
        (1500, 500), (500, 1500),
        (1015, 1015), (985, 985),
    ];
    let m = arena.selected_count;
    if m < 2 {
        return 0;
    }
    assert!(m <= MAX_CYCLES_PER_PLAN && MAX_CYCLES_PER_PLAN <= 64 && MAX_STEPS_PER_TX <= 255);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return 0;
    }
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let old_warm_net = exact_selected_net(graph, gas_price, arena);

    let mut pool_uses = [0u8; MAX_STEPS_PER_TX];
    let mut cycle_mask = [PoolMask::ZERO; MAX_CYCLES_PER_PLAN];
    let mut cycle_gas = [0i128; MAX_CYCLES_PER_PLAN];
    let mut d = 0usize;
    for i in 0..m {
        let c = &arena.selected[i];
        let mut mask = PoolMask::ZERO;
        let mut g: u64 = 0;
        for q in 0..(c.len as usize) {
            let pid = graph.edges[c.edges[q] as usize].pool_id;
            let raw = pid.0 as usize;
            let mut local = arena.opt_pool_idx[raw];
            if local == u8::MAX {
                assert!(d < MAX_STEPS_PER_TX);
                local = d as u8;
                arena.opt_pool_idx[raw] = local;
                arena.opt_pids[d] = pid;
                d += 1;
            }
            let li = local as usize;
            pool_uses[li] = pool_uses[li].saturating_add(1);
            mask.set(li);
            g = g.saturating_add(step_gas(graph.pool(pid).kind) as u64);
        }
        cycle_mask[i] = mask;
        let gc = (g as u128).saturating_mul(gas_price);
        cycle_gas[i] = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
    }

    let mut shared_mask = PoolMask::ZERO;
    for k in 0..d {
        if pool_uses[k] >= 2 {
            shared_mask.set(k);
        }
    }
    if shared_mask.is_zero() {
        for k in 0..d {
            arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
        }
        return 0;
    }
    let mut cl_ticks_mask = PoolMask::ZERO;
    if gas_price > 0 {
        for k in 0..d {
            let has_ticks = match &graph.pool(arena.opt_pids[k]).data {
                PoolData::UniV3(s) => s.tick_count > 0,
                PoolData::UniV4(s) => s.tick_count > 0,
                _ => false,
            };
            if has_ticks {
                cl_ticks_mask.set(k);
            }
        }
    }

    let mut shared_comp = shared_mask;
    for _ in 0..m {
        let prev = shared_comp;
        for i in 0..m {
            if cycle_mask[i].intersects(shared_comp) {
                shared_comp |= cycle_mask[i];
            }
        }
        if shared_comp == prev {
            break;
        }
    }

    let mut x = [U256::ZERO; MAX_CYCLES_PER_PLAN];
    let mut perm = [0usize; MAX_CYCLES_PER_PLAN];
    for i in 0..m {
        x[i] = arena.selected[i].amount_in;
        perm[i] = i;
    }

    let mut evals = 0u32;
    let mut any_changed = false;
    let max_sweeps = if FINE_EXTRA { 5usize } else { 3usize };
    let pair_list: &[(u64, u64)] = if FINE_EXTRA { &EXACT_PAIR_EXTRA } else { &EXACT_PAIR_BASE };
    for sweep in 0..max_sweeps {
        let mut pm = shared_comp;
        while let Some(k) = pm.pop_lsb() {
            let base = *graph.pool(arena.opt_pids[k]);
            arena.opt_prefix[k] = Some(base);
            if sweep == 0 {
                arena.opt_work[k] = Some(base);
            }
        }
        let mut sweep_changed = false;
        for pos in 0..m {
            let i0 = perm[pos];
            if x[i0].is_zero() || !cycle_mask[i0].intersects(shared_comp) {
                continue;
            }
            // 1. Exact-math coupled execution-order swap with downstream shared-pool cycles.
            if cycle_mask[i0].intersects(shared_mask) {
                let max_coupled = if FINE_EXTRA { 8usize } else { 3usize };
                let mut coupled = [0usize; 8];
                let mut clen = 0usize;
                for pos2 in (pos + 1)..m {
                    let j = perm[pos2];
                    if !x[j].is_zero() && cycle_mask[j].intersects(cycle_mask[i0]) {
                        coupled[clen] = pos2;
                        clen += 1;
                        if clen == max_coupled {
                            break;
                        }
                    }
                }
                for ci_try in 0..clen {
                    let pos2 = coupled[ci_try];
                    let ci = perm[pos];
                    let cj = perm[pos2];
                    let mut dep_pools = cycle_mask[ci] | cycle_mask[cj];
                    for _ in pos..m {
                        let prev = dep_pools;
                        for pos3 in pos..m {
                            let k3 = perm[pos3];
                            if !x[k3].is_zero() && cycle_mask[k3].intersects(dep_pools) {
                                dep_pools |= cycle_mask[k3];
                            }
                        }
                        if dep_pools == prev {
                            break;
                        }
                    }
                    let mut dep_pos = [0usize; MAX_CYCLES_PER_PLAN];
                    let mut dep_len = 0usize;
                    for pos3 in pos..m {
                        let k3 = perm[pos3];
                        if !x[k3].is_zero() && cycle_mask[k3].intersects(dep_pools) {
                            dep_pos[dep_len] = pos3;
                            dep_len += 1;
                        }
                    }
                    if dep_len >= 2 {
                        let eval_swap = |do_swap: bool, xi_ov: U256, xj_ov: U256, arena: &mut SearchArena| -> i128 {
                            let mut dm = dep_pools;
                            while let Some(k) = dm.pop_lsb() {
                                let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                                let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                                copy_pool_mutable(dst, src);
                            }
                            let mut total = 0i128;
                            for idx in 0..dep_len {
                                let raw_p = dep_pos[idx];
                                let p_idx = if do_swap && raw_p == pos {
                                    pos2
                                } else if do_swap && raw_p == pos2 {
                                    pos
                                } else {
                                    raw_p
                                };
                                let c_idx = perm[p_idx];
                                let amt_in = if c_idx == ci { xi_ov } else if c_idx == cj { xj_ov } else { x[c_idx] };
                                if amt_in.is_zero() { continue; }
                                let cc = &arena.selected[c_idx];
                                let len = cc.len as usize;
                                let mut leg_outs = [U256::ZERO; MAX_HOPS];
                                let mut amt = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cc.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let pool = arena.opt_work[li].as_ref().expect("opt_work initialized");
                                    let outq = math.quote(pool, e, amt);
                                    leg_outs[q] = outq;
                                    amt = outq;
                                    if amt.is_zero() { break; }
                                }
                                let net_c = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[c_idx]);
                                if net_c <= 0 { continue; }
                                let mut cur_in = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cc.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let outq = leg_outs[q];
                                    let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                                    math.apply(pool, e, cur_in, outq);
                                    cur_in = outq;
                                }
                                total = total.saturating_add(net_c);
                            }
                            let mut tm = dep_pools & cl_ticks_mask;
                            if !tm.is_zero() {
                                let mut ticks: u64 = 0;
                                while let Some(k) = tm.pop_lsb() {
                                    if let Some(post) = &arena.opt_work[k] {
                                        ticks = ticks.saturating_add(count_crossed_ticks(graph.pool(arena.opt_pids[k]), post));
                                    }
                                }
                                let tg = (ticks.saturating_mul(TICK_CROSS_GAS) as u128).saturating_mul(gas_price);
                                let tgw = if tg > i128::MAX as u128 { i128::MAX } else { tg as i128 };
                                total = total.saturating_sub(tgw);
                            }
                            total
                        };
                        evals += 2;
                        let xi0 = x[ci];
                        let xj0 = x[cj];
                        let v_orig = eval_swap(false, xi0, xj0, arena);
                        let mut best_swap_v = eval_swap(true, xi0, xj0, arena);
                        let mut best_swap_xi = xi0;
                        let mut best_swap_xj = xj0;
                        if FINE_EXTRA && xi0 != xj0 {
                            evals += 1;
                            let v_swapped_sz = eval_swap(true, xj0, xi0, arena);
                            if v_swapped_sz > best_swap_v {
                                best_swap_v = v_swapped_sz;
                                best_swap_xi = xj0;
                                best_swap_xj = xi0;
                            }
                            let avg_x = (xi0 >> 1usize).saturating_add(xj0 >> 1usize).clamp(min_in, max_in);
                            if avg_x != xi0 || avg_x != xj0 {
                                evals += 1;
                                let v_avg_sz = eval_swap(true, avg_x, avg_x, arena);
                                if v_avg_sz > best_swap_v {
                                    best_swap_v = v_avg_sz;
                                    best_swap_xi = avg_x;
                                    best_swap_xj = avg_x;
                                }
                            }
                        }
                        if best_swap_v > v_orig {
                            perm.swap(pos, pos2);
                            x[ci] = best_swap_xi;
                            x[cj] = best_swap_xj;
                            sweep_changed = true;
                            any_changed = true;
                            break;
                        }
                    }
                }
            }

            let i = perm[pos];
            if cycle_mask[i].intersects(shared_mask) {
                let mut dep_pools = cycle_mask[i];
                let mut dep_pos = [0usize; MAX_CYCLES_PER_PLAN];
                let mut dep_len = 0usize;
                dep_pos[dep_len] = pos;
                dep_len += 1;
                for pos2 in (pos + 1)..m {
                    let j = perm[pos2];
                    if !x[j].is_zero() && cycle_mask[j].intersects(dep_pools) {
                        dep_pos[dep_len] = pos2;
                        dep_len += 1;
                        dep_pools |= cycle_mask[j];
                    }
                }

                let eval_exact = |cand_x: U256, x_cur: &[U256; MAX_CYCLES_PER_PLAN], arena: &mut SearchArena| -> Option<i128> {
                    let mut dm = dep_pools;
                    while let Some(k) = dm.pop_lsb() {
                        let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                        let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                        copy_pool_mutable(dst, src);
                    }
                    let mut total = 0i128;
                    for idx in 0..dep_len {
                        let c_idx = perm[dep_pos[idx]];
                        let amt_in = if c_idx == i { cand_x } else { x_cur[c_idx] };
                        if amt_in.is_zero() {
                            continue;
                        }
                        let cj = &arena.selected[c_idx];
                        let len = cj.len as usize;
                        let mut leg_outs = [U256::ZERO; MAX_HOPS];
                        let mut amt = amt_in;
                        for q in 0..len {
                            let e = &graph.edges[cj.edges[q] as usize];
                            let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                            let pool = arena.opt_work[li].as_ref().expect("opt_work initialized");
                            let outq = math.quote(pool, e, amt);
                            leg_outs[q] = outq;
                            amt = outq;
                            if amt.is_zero() {
                                break;
                            }
                        }
                        let net_c = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[c_idx]);
                        if net_c <= 0 {
                            if c_idx == i {
                                return None;
                            }
                            continue;
                        }
                        let mut cur_in = amt_in;
                        for q in 0..len {
                            let e = &graph.edges[cj.edges[q] as usize];
                            let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                            let outq = leg_outs[q];
                            let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                            math.apply(pool, e, cur_in, outq);
                            cur_in = outq;
                        }
                        total = total.saturating_add(net_c);
                    }
                    let mut tm = dep_pools & cl_ticks_mask;
                    if !tm.is_zero() {
                        let mut ticks: u64 = 0;
                        while let Some(k) = tm.pop_lsb() {
                            if let Some(post) = &arena.opt_work[k] {
                                ticks = ticks.saturating_add(count_crossed_ticks(graph.pool(arena.opt_pids[k]), post));
                            }
                        }
                        let tg = (ticks.saturating_mul(TICK_CROSS_GAS) as u128).saturating_mul(gas_price);
                        let tgw = if tg > i128::MAX as u128 { i128::MAX } else { tg as i128 };
                        total = total.saturating_sub(tgw);
                    }
                    Some(total)
                };

                // 2. Exact 1D fine + ultra-fine coordinate steps.
                let cur_x = x[i];
                evals += 1;
                if let Some(mut best_val) = eval_exact(cur_x, &x, arena) {
                    let mut best_x = cur_x;
                    let mut improved_1d = false;
                    // Test dropping a shared cycle completely if exact VenueMath shows it drags downstream cycles.
                    evals += 1;
                    if let Some(v_drop) = eval_exact(U256::ZERO, &x, arena) {
                        if v_drop > best_val {
                            best_val = v_drop;
                            best_x = U256::ZERO;
                        }
                    }
                    for &pm_val in &EXACT_PM {
                        let cand_x = (cur_x.saturating_mul(U256::from(pm_val)) / U256::from(1000u64)).clamp(min_in, max_in);
                        if cand_x == best_x || cand_x.is_zero() {
                            continue;
                        }
                        evals += 1;
                        if let Some(v) = eval_exact(cand_x, &x, arena) {
                            if v > best_val {
                                best_val = v;
                                best_x = cand_x;
                                improved_1d = true;
                            }
                        }
                    }
                    if (improved_1d || FINE_EXTRA) && !best_x.is_zero() {
                        let anchor = best_x;
                        for &pm_val in &EXACT_ULTRA_PM {
                            let cand_x = (anchor.saturating_mul(U256::from(pm_val)) / U256::from(1000u64)).clamp(min_in, max_in);
                            if cand_x == best_x || cand_x.is_zero() {
                                continue;
                            }
                            evals += 1;
                            if let Some(v) = eval_exact(cand_x, &x, arena) {
                                if v > best_val {
                                    best_val = v;
                                    best_x = cand_x;
                                }
                            }
                        }
                        if FINE_EXTRA {
                            let anchor_m = best_x;
                            for &ppm_val in &EXACT_MICRO_PPM {
                                let cand_x = (anchor_m.saturating_mul(U256::from(ppm_val)) / U256::from(10_000u64)).clamp(min_in, max_in);
                                if cand_x == best_x || cand_x.is_zero() {
                                    continue;
                                }
                                evals += 1;
                                if let Some(v) = eval_exact(cand_x, &x, arena) {
                                    if v > best_val {
                                        best_val = v;
                                        best_x = cand_x;
                                    }
                                }
                            }
                            let anchor_s = best_x;
                            for &pp100k_val in &EXACT_SUBBPS_PP100K {
                                let cand_x = (anchor_s.saturating_mul(U256::from(pp100k_val)) / U256::from(100_000u64)).clamp(min_in, max_in);
                                if cand_x == best_x || cand_x.is_zero() {
                                    continue;
                                }
                                evals += 1;
                                if let Some(v) = eval_exact(cand_x, &x, arena) {
                                    if v > best_val {
                                        best_val = v;
                                        best_x = cand_x;
                                    }
                                }
                            }
                        }
                    }
                    if best_x != x[i] {
                        x[i] = best_x;
                        sweep_changed = true;
                        any_changed = true;
                    }

                    // 3. Exact 2D pairwise volume transfer with direct shared-pool partners.
                    if !x[i].is_zero() {
                    let max_partners = if FINE_EXTRA { 10usize } else { 3usize };
                    let mut partners = 0usize;
                    for idx2 in 1..dep_len {
                        if partners >= max_partners {
                            break;
                        }
                        let j = perm[dep_pos[idx2]];
                        if x[j].is_zero() || !cycle_mask[j].intersects(cycle_mask[i]) {
                            continue;
                        }
                        partners += 1;
                        let base_xi = x[i];
                        let base_xj = x[j];
                        let mut p_best_xi = base_xi;
                        let mut p_best_xj = base_xj;
                        let mut p_best_val = best_val;
                        let eval_pair = |cxi: U256, cxj: U256, arena: &mut SearchArena| -> Option<i128> {
                            let mut dm = dep_pools;
                            while let Some(k) = dm.pop_lsb() {
                                let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                                let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                                copy_pool_mutable(dst, src);
                            }
                            let mut total = 0i128;
                            for idx in 0..dep_len {
                                let c_idx = perm[dep_pos[idx]];
                                let amt_in = if c_idx == i { cxi } else if c_idx == j { cxj } else { x[c_idx] };
                                if amt_in.is_zero() { continue; }
                                let cc = &arena.selected[c_idx];
                                let len = cc.len as usize;
                                let mut leg_outs = [U256::ZERO; MAX_HOPS];
                                let mut amt = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cc.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let pool = arena.opt_work[li].as_ref().expect("opt_work initialized");
                                    let outq = math.quote(pool, e, amt);
                                    leg_outs[q] = outq;
                                    amt = outq;
                                    if amt.is_zero() { break; }
                                }
                                let net_c = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[c_idx]);
                                if net_c <= 0 {
                                    if c_idx == i || c_idx == j {
                                        return None;
                                    }
                                    continue;
                                }
                                let mut cur_in = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cc.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let outq = leg_outs[q];
                                    let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                                    math.apply(pool, e, cur_in, outq);
                                    cur_in = outq;
                                }
                                total = total.saturating_add(net_c);
                            }
                            let mut tm = dep_pools & cl_ticks_mask;
                            if !tm.is_zero() {
                                let mut ticks: u64 = 0;
                                while let Some(k) = tm.pop_lsb() {
                                    if let Some(post) = &arena.opt_work[k] {
                                        ticks = ticks.saturating_add(count_crossed_ticks(graph.pool(arena.opt_pids[k]), post));
                                    }
                                }
                                let tg = (ticks.saturating_mul(TICK_CROSS_GAS) as u128).saturating_mul(gas_price);
                                let tgw = if tg > i128::MAX as u128 { i128::MAX } else { tg as i128 };
                                total = total.saturating_sub(tgw);
                            }
                            Some(total)
                        };
                        for &(ni, nj) in pair_list {
                            let cxi = (base_xi.saturating_mul(U256::from(ni)) / U256::from(1000u64)).clamp(min_in, max_in);
                            let cxj = (base_xj.saturating_mul(U256::from(nj)) / U256::from(1000u64)).clamp(min_in, max_in);
                            if cxi == p_best_xi && cxj == p_best_xj {
                                continue;
                            }
                            evals += 1;
                            if let Some(total) = eval_pair(cxi, cxj, arena) {
                                if total > p_best_val {
                                    p_best_val = total;
                                    p_best_xi = cxi;
                                    p_best_xj = cxj;
                                }
                            }
                        }
                        if FINE_EXTRA {
                            // Additive WETH-conserving transfers follow x_i +- x_j = const even when x_i and x_j differ in scale.
                            let add_xi = p_best_xi;
                            let add_xj = p_best_xj;
                            let base_min = add_xi.min(add_xj);
                            for &frac in &ADD_FRAC_PM {
                                let delta = base_min.saturating_mul(U256::from(frac)) / U256::from(1000u64);
                                if delta.is_zero() {
                                    continue;
                                }
                                let cands = [
                                    (add_xi.saturating_add(delta).clamp(min_in, max_in), add_xj.saturating_sub(delta).clamp(min_in, max_in)),
                                    (add_xi.saturating_sub(delta).clamp(min_in, max_in), add_xj.saturating_add(delta).clamp(min_in, max_in)),
                                    (add_xi.saturating_add(delta).clamp(min_in, max_in), add_xj.saturating_add(delta).clamp(min_in, max_in)),
                                    (add_xi.saturating_sub(delta).clamp(min_in, max_in), add_xj.saturating_sub(delta).clamp(min_in, max_in)),
                                ];
                                for (cxi, cxj) in cands {
                                    if (cxi == p_best_xi && cxj == p_best_xj) || cxi.is_zero() || cxj.is_zero() {
                                        continue;
                                    }
                                    evals += 1;
                                    if let Some(total) = eval_pair(cxi, cxj, arena) {
                                        if total > p_best_val {
                                            p_best_val = total;
                                            p_best_xi = cxi;
                                            p_best_xj = cxj;
                                        }
                                    }
                                }
                            }
                            let add_xi2 = p_best_xi;
                            let add_xj2 = p_best_xj;
                            let base_min2 = add_xi2.min(add_xj2);
                            for &frac_ppm in &ADD_FINE_PPM {
                                let delta = base_min2.saturating_mul(U256::from(frac_ppm)) / U256::from(10_000u64);
                                if delta.is_zero() {
                                    continue;
                                }
                                let cands = [
                                    (add_xi2.saturating_add(delta).clamp(min_in, max_in), add_xj2.saturating_sub(delta).clamp(min_in, max_in)),
                                    (add_xi2.saturating_sub(delta).clamp(min_in, max_in), add_xj2.saturating_add(delta).clamp(min_in, max_in)),
                                    (add_xi2.saturating_add(delta).clamp(min_in, max_in), add_xj2.saturating_add(delta).clamp(min_in, max_in)),
                                    (add_xi2.saturating_sub(delta).clamp(min_in, max_in), add_xj2.saturating_sub(delta).clamp(min_in, max_in)),
                                ];
                                for (cxi, cxj) in cands {
                                    if (cxi == p_best_xi && cxj == p_best_xj) || cxi.is_zero() || cxj.is_zero() {
                                        continue;
                                    }
                                    evals += 1;
                                    if let Some(total) = eval_pair(cxi, cxj, arena) {
                                        if total > p_best_val {
                                            p_best_val = total;
                                            p_best_xi = cxi;
                                            p_best_xj = cxj;
                                        }
                                    }
                                }
                            }
                            let add_xi3 = p_best_xi;
                            let add_xj3 = p_best_xj;
                            let base_min3 = add_xi3.min(add_xj3);
                            for &frac_s in &ADD_SUBBPS_PP100K {
                                let delta = base_min3.saturating_mul(U256::from(frac_s)) / U256::from(100_000u64);
                                if delta.is_zero() {
                                    continue;
                                }
                                let cands = [
                                    (add_xi3.saturating_add(delta).clamp(min_in, max_in), add_xj3.saturating_sub(delta).clamp(min_in, max_in)),
                                    (add_xi3.saturating_sub(delta).clamp(min_in, max_in), add_xj3.saturating_add(delta).clamp(min_in, max_in)),
                                ];
                                for (cxi, cxj) in cands {
                                    if (cxi == p_best_xi && cxj == p_best_xj) || cxi.is_zero() || cxj.is_zero() {
                                        continue;
                                    }
                                    evals += 1;
                                    if let Some(total) = eval_pair(cxi, cxj, arena) {
                                        if total > p_best_val {
                                            p_best_val = total;
                                            p_best_xi = cxi;
                                            p_best_xj = cxj;
                                        }
                                    }
                                }
                            }
                            // Exact cycle absorption: consolidate one cycle's WETH volume into its partner to eliminate duplicate gas/ticks.
                            let sum_x = p_best_xi.saturating_add(p_best_xj).clamp(min_in, max_in);
                            let absorb_cands = [(U256::ZERO, sum_x), (sum_x, U256::ZERO)];
                            for (cxi, cxj) in absorb_cands {
                                if cxi == p_best_xi && cxj == p_best_xj {
                                    continue;
                                }
                                evals += 1;
                                if let Some(total) = eval_pair(cxi, cxj, arena) {
                                    if total > p_best_val {
                                        p_best_val = total;
                                        p_best_xi = cxi;
                                        p_best_xj = cxj;
                                    }
                                }
                            }
                        }
                        if p_best_xi != base_xi || p_best_xj != base_xj {
                            x[i] = p_best_xi;
                            x[j] = p_best_xj;
                            best_val = p_best_val;
                            sweep_changed = true;
                            any_changed = true;
                            if x[i].is_zero() {
                                break;
                            }
                        }
                    }
                    }
                }
            }

            // Advance opt_prefix through cycle i with exact math.
            let amt_in = x[i];
            if amt_in.is_zero() {
                continue;
            }
            let ci = &arena.selected[i];
            let len = ci.len as usize;
            let mut leg_outs = [U256::ZERO; MAX_HOPS];
            let mut amt = amt_in;
            for q in 0..len {
                let e = &graph.edges[ci.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let pool = arena.opt_prefix[li].as_ref().expect("opt_prefix initialized");
                let outq = math.quote(pool, e, amt);
                leg_outs[q] = outq;
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            if profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[i]) > 0 {
                let mut cur_in = amt_in;
                for q in 0..len {
                    let e = &graph.edges[ci.edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = leg_outs[q];
                    let pool = arena.opt_prefix[li].as_mut().expect("opt_prefix initialized");
                    math.apply(pool, e, cur_in, outq);
                    cur_in = outq;
                }
            }
        }
        if !sweep_changed {
            break;
        }
    }

    if any_changed {
        let mut pm = shared_comp;
        while let Some(k) = pm.pop_lsb() {
            arena.opt_work[k] = Some(*graph.pool(arena.opt_pids[k]));
        }
        let orig_sel = arena.selected;
        let orig_m = arena.selected_count;
        let mut new_sel = [SelectedCycle::EMPTY; MAX_CYCLES_PER_PLAN];
        let mut new_m = 0usize;
        for pos in 0..m {
            let i = perm[pos];
            let ci = orig_sel[i];
            let len = ci.len as usize;
            if !cycle_mask[i].intersects(shared_comp) {
                new_sel[new_m] = ci;
                new_m += 1;
                continue;
            }
            let amt_in = x[i];
            if amt_in.is_zero() {
                continue;
            }
            let mut leg_outs = [U256::ZERO; MAX_HOPS];
            let mut amt = amt_in;
            for q in 0..len {
                let e = &graph.edges[ci.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let pool = arena.opt_work[li].as_ref().expect("opt_work initialized");
                let outq = math.quote(pool, e, amt);
                leg_outs[q] = outq;
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            let net_i = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[i]);
            if amt > amt_in && net_i > 0 {
                let mut cur_in = amt_in;
                for q in 0..len {
                    let e = &graph.edges[ci.edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = leg_outs[q];
                    let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                    math.apply(pool, e, cur_in, outq);
                    cur_in = outq;
                }
                new_sel[new_m] = SelectedCycle { len: ci.len, edges: ci.edges, amount_in: amt_in, amount_out: amt };
                new_m += 1;
            }
        }
        if new_m > 0 {
            for i in 0..new_m {
                arena.selected[i] = new_sel[i];
            }
            arena.selected_count = new_m;
            if exact_selected_net_opt(graph, gas_price, arena) <= old_warm_net {
                arena.selected = orig_sel;
                arena.selected_count = orig_m;
            }
        }
    }

    for k in 0..d {
        arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
    }
    evals
}

#[inline]
fn profit_wei_i128(amount_in: U256, amount_out: U256) -> i128 {
    if amount_out > amount_in {
        let d = amount_out - amount_in;
        if d > U256::from(i128::MAX as u128) { i128::MAX } else { d.to::<u128>() as i128 }
    } else {
        0
    }
}

/// Jointly re-optimize sizes across selected cycles that share at least one pool, pruning
/// cycles that become redundant or net-negative (e.g. reverse unwinding after overshoot).
/// Zero heap allocations; bounded sweeps/probes; commits only on strict exact-math improvement.
fn reoptimize_selected<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    fast: &HybridMath<'_, M>,
    arena: &mut SearchArena,
    st: &mut StackState,
    new_from: usize,
    opt_sweeps: usize,
    opt_probe_cap: u32,
) -> (u32, bool) {
    const COARSE_NUMS: [u64; 11] = [0, 20, 45, 70, 90, 120, 165, 250, 400, 800, 1400];
    const FINE_NUMS: [u64; 4] = [94, 97, 103, 106];
    const ULTRA_NUMS: [u64; 4] = [985, 993, 1007, 1015];

    let m = arena.selected_count;
    if m < 2 {
        return (0, false);
    }
    assert!(m <= MAX_CYCLES_PER_PLAN && MAX_CYCLES_PER_PLAN <= 64);

    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return (0, false);
    }

    assert!(MAX_STEPS_PER_TX <= 255);
    // Map unique pools touched across selected[0..m] into dense local indices 0..d (d <= MAX_STEPS_PER_TX <= 255).
    let mut d = 0usize;
    let mut pool_uses = [0u8; MAX_STEPS_PER_TX];
    let mut cycle_mask = [PoolMask::ZERO; MAX_CYCLES_PER_PLAN];
    let mut cycle_gas = [0i128; MAX_CYCLES_PER_PLAN];
    let mut old_total_net = 0i128;
    for i in 0..m {
        let c = &arena.selected[i];
        let mut g = 0u32;
        let mut mask = PoolMask::ZERO;
        for q in 0..c.len as usize {
            let pid = graph.edges[c.edges[q] as usize].pool_id;
            let raw = pid.0 as usize;
            let mut local = arena.opt_pool_idx[raw];
            if local == u8::MAX {
                assert!(d < MAX_STEPS_PER_TX);
                local = d as u8;
                arena.opt_pool_idx[raw] = local;
                arena.opt_pids[d] = pid;
                d += 1;
            }
            let li = local as usize;
            pool_uses[li] = pool_uses[li].saturating_add(1);
            mask.set(li);
            g += step_gas(graph.pool(pid).kind);
        }
        cycle_mask[i] = mask;
        let gc = (g as u128).saturating_mul(gas_price);
        cycle_gas[i] = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
        old_total_net = old_total_net.saturating_add(profit_wei_i128(c.amount_in, c.amount_out).saturating_sub(cycle_gas[i]));
    }

    let mut shared_mask = PoolMask::ZERO;
    for k in 0..d {
        if pool_uses[k] >= 2 {
            shared_mask.set(k);
        }
    }
    // Restrict re-optimization to shared components touched by cycles added since new_from.
    let mut active_pools = PoolMask::ZERO;
    if new_from == 0 {
        active_pools = shared_mask;
    } else {
        for i in new_from.min(m)..m {
            active_pools |= cycle_mask[i];
        }
        for _ in 0..m {
            let prev = active_pools;
            for i in 0..m {
                if cycle_mask[i].intersects(active_pools) {
                    active_pools |= cycle_mask[i];
                }
            }
            if active_pools == prev {
                break;
            }
        }
        active_pools &= shared_mask;
    }
    if active_pools.is_zero() {
        for k in 0..d {
            arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
        }
        return (0, false);
    }

    let mut x = [U256::ZERO; MAX_CYCLES_PER_PLAN];
    for i in 0..m {
        x[i] = arena.selected[i].amount_in;
    }

    // Compact L1-resident mutable state for UniV2/UniV3/UniV4 (zero tick-array copies); fallback to opt_prefix/opt_work only for other venues.
    #[derive(Clone, Copy)]
    enum OptFast {
        UniV2 { r0: u128, r1: u128 },
        Cl { sqrt: U256, liq: u128, tick: i32 },
        Other,
    }
    let mut base_fast = [OptFast::Other; MAX_STEPS_PER_TX];
    let mut prefix_fast = [OptFast::Other; MAX_STEPS_PER_TX];
    let mut work_fast = [OptFast::Other; MAX_STEPS_PER_TX];
    for k in 0..d {
        let base = graph.pool(arena.opt_pids[k]);
        let st_fast = match &base.data {
            PoolData::UniV2(s) => OptFast::UniV2 { r0: s.reserve0, r1: s.reserve1 },
            PoolData::UniV3(s) => OptFast::Cl { sqrt: s.sqrt_price_x96, liq: s.liquidity, tick: s.tick },
            PoolData::UniV4(s) => OptFast::Cl { sqrt: s.sqrt_price_x96, liq: s.liquidity, tick: s.tick },
            _ => {
                arena.opt_prefix[k] = Some(*base);
                arena.opt_work[k] = Some(*base);
                OptFast::Other
            }
        };
        base_fast[k] = st_fast;
        prefix_fast[k] = st_fast;
        work_fast[k] = st_fast;
    }

    #[inline]
    fn opt_quote<M: VenueMath>(
        graph: &PoolGraph,
        fast: &HybridMath<'_, M>,
        e: &Edge,
        li: usize,
        amt: U256,
        slot: OptFast,
        other: &Option<PoolEntry>,
    ) -> (U256, OptFast) {
        if amt.is_zero() {
            return (U256::ZERO, slot);
        }
        let base = graph.pool(e.pool_id);
        if !base.active {
            return (U256::ZERO, slot);
        }
        match (slot, &base.data) {
            (OptFast::UniV2 { r0, r1 }, PoolData::UniV2(s)) => {
                let outq = v2_out_reserves(r0, r1, s.fee_ppm, e.zero_for_one, amt);
                let (din, dout) = (amt.saturating_to::<u128>(), outq.saturating_to::<u128>());
                let next = if e.zero_for_one {
                    OptFast::UniV2 { r0: r0.saturating_add(din), r1: r1.saturating_sub(dout) }
                } else {
                    OptFast::UniV2 { r0: r0.saturating_sub(dout), r1: r1.saturating_add(din) }
                };
                (outq, next)
            }
            (OptFast::Cl { sqrt, liq, tick }, PoolData::UniV3(s)) => {
                let tc = (s.tick_count as usize).min(MAX_TICKS_PER_POOL);
                let (outf, sq, lq, tk) = cl_walk_state_f64(
                    sqrt, liq, tick, s.fee_ppm, &s.ticks[..tc], e.zero_for_one, u256_to_f64(amt),
                );
                (f64_to_u256(outf), OptFast::Cl { sqrt: sq, liq: lq, tick: tk })
            }
            (OptFast::Cl { sqrt, liq, tick }, PoolData::UniV4(s)) => {
                let tc = (s.tick_count as usize).min(MAX_TICKS_PER_POOL);
                let (outf, sq, lq, tk) = cl_walk_state_f64(
                    sqrt, liq, tick, s.effective_fee_ppm(), &s.ticks[..tc], e.zero_for_one, u256_to_f64(amt),
                );
                (f64_to_u256(outf), OptFast::Cl { sqrt: sq, liq: lq, tick: tk })
            }
            _ => {
                let _ = li;
                let pool = other.as_ref().expect("opt pool initialized");
                (fast.quote(pool, e, amt), OptFast::Other)
            }
        }
    }

    let mut probes = 0u32;
    let mut all_changed_pools = PoolMask::ZERO;
    let mut perm = [0usize; MAX_CYCLES_PER_PLAN];
    for pos in 0..m {
        perm[pos] = pos;
    }

    for sweep in 0..opt_sweeps {
        if sweep > 0 {
            for k in 0..d {
                prefix_fast[k] = base_fast[k];
                if matches!(base_fast[k], OptFast::Other) {
                    let dst = arena.opt_prefix[k].as_mut().expect("opt_prefix initialized");
                    copy_pool_mutable(dst, graph.pool(arena.opt_pids[k]));
                }
            }
        }
        let mut sweep_changed = false;
        let mut changed_pools = if sweep == 0 { PoolMask::ZERO } else { active_pools };

        for pos in 0..m {
            let i = perm[pos];
            if x[i].is_zero() {
                continue;
            }
            // Test swapping execution order with coupled downstream cycle(s) sharing a pool:
            // non-commutative AMM paths (e.g. opposite-direction refill or tick crossing) can earn more reversed.
            if sweep <= 3 && cycle_mask[i].intersects(active_pools) && probes + 4 < opt_probe_cap {
                let max_swap_try = if opt_probe_cap >= 16384 { 2usize } else { 1usize };
                let mut coupled_pos = [0usize; 2];
                let mut coupled_len = 0usize;
                for pos2 in (pos + 1)..m {
                    let j = perm[pos2];
                    if !x[j].is_zero() && cycle_mask[j].intersects(cycle_mask[i]) {
                        coupled_pos[coupled_len] = pos2;
                        coupled_len += 1;
                        if coupled_len >= max_swap_try {
                            break;
                        }
                    }
                }
                for c_try in 0..coupled_len {
                    if probes + 4 >= opt_probe_cap {
                        break;
                    }
                    let pos2 = coupled_pos[c_try];
                    let i = perm[pos];
                    let j = perm[pos2];
                    // Exact transitive component over pos..m so swap evaluation handles any coupled intermediate cycle.
                    let mut dep_pools = cycle_mask[i] | cycle_mask[j];
                    for _ in pos..m {
                        let prev = dep_pools;
                        for pos3 in pos..m {
                            let k3 = perm[pos3];
                            if !x[k3].is_zero() && cycle_mask[k3].intersects(dep_pools) {
                                dep_pools |= cycle_mask[k3];
                            }
                        }
                        if dep_pools == prev {
                            break;
                        }
                    }
                    let mut dep_pos = [0usize; MAX_CYCLES_PER_PLAN];
                    let mut dep_len = 0usize;
                    for pos3 in pos..m {
                        let k3 = perm[pos3];
                        if !x[k3].is_zero() && cycle_mask[k3].intersects(dep_pools) {
                            dep_pos[dep_len] = pos3;
                            dep_len += 1;
                        }
                    }
                    if dep_len >= 2 {
                        let eval_seq = |swap_first: bool,
                                        prefix_fast: &[OptFast; MAX_STEPS_PER_TX],
                                        work_fast: &mut [OptFast; MAX_STEPS_PER_TX],
                                        arena: &mut SearchArena| -> i128 {
                            let mut pm = dep_pools;
                            while let Some(k) = pm.pop_lsb() {
                                work_fast[k] = prefix_fast[k];
                                if matches!(prefix_fast[k], OptFast::Other) {
                                    let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                                    let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                                    copy_pool_mutable(dst, src);
                                }
                            }
                            let mut total = 0i128;
                            for idx in 0..dep_len {
                                let raw_p = dep_pos[idx];
                                let p_idx = if swap_first && raw_p == pos {
                                    pos2
                                } else if swap_first && raw_p == pos2 {
                                    pos
                                } else {
                                    raw_p
                                };
                                let c_idx = perm[p_idx];
                                let amt_in = x[c_idx];
                                if amt_in.is_zero() { continue; }
                                let cj = &arena.selected[c_idx];
                                let len = cj.len as usize;
                                let mut leg_outs = [U256::ZERO; MAX_HOPS];
                                let mut leg_next = [OptFast::Other; MAX_HOPS];
                                let mut amt = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cj.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let (outq, next_st) = opt_quote(graph, fast, e, li, amt, work_fast[li], &arena.opt_work[li]);
                                    leg_outs[q] = outq;
                                    leg_next[q] = next_st;
                                    amt = outq;
                                    if amt.is_zero() { break; }
                                }
                                let net_j = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[c_idx]);
                                if net_j <= 0 { continue; }
                                let mut cur_in = amt_in;
                                for q in 0..len {
                                    let e = &graph.edges[cj.edges[q] as usize];
                                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                    let outq = leg_outs[q];
                                    if matches!(work_fast[li], OptFast::Other) {
                                        let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                                        fast.apply(pool, e, cur_in, outq);
                                    } else {
                                        work_fast[li] = leg_next[q];
                                    }
                                    cur_in = outq;
                                }
                                total = total.saturating_add(net_j);
                            }
                            total
                        };
                        probes += 2;
                        let v_orig = eval_seq(false, &prefix_fast, &mut work_fast, arena);
                        let v_swap = eval_seq(true, &prefix_fast, &mut work_fast, arena);
                        if v_swap > v_orig {
                            perm.swap(pos, pos2);
                            changed_pools |= cycle_mask[i] | cycle_mask[j];
                            all_changed_pools |= cycle_mask[i] | cycle_mask[j];
                            sweep_changed = true;
                            break;
                        }
                    }
                }
            }
            let i = perm[pos];
            if cycle_mask[i].intersects(active_pools) && probes < opt_probe_cap {
                // Only pools & downstream cycles transitively coupled to cycle i are affected by x[i].
                let mut dep_pools = cycle_mask[i];
                let mut dep_pos = [0usize; MAX_CYCLES_PER_PLAN];
                let mut dep_len = 0usize;
                dep_pos[dep_len] = pos;
                dep_len += 1;
                for pos2 in (pos + 1)..m {
                    let j = perm[pos2];
                    if !x[j].is_zero() && cycle_mask[j].intersects(dep_pools) {
                        dep_pos[dep_len] = pos2;
                        dep_len += 1;
                        dep_pools |= cycle_mask[j];
                    }
                }
                let has_downstream = dep_len > 1;
                if has_downstream || cycle_mask[i].intersects(changed_pools) {
                    let eval_comp = |cand_x: U256,
                                     x_cur: &[U256; MAX_CYCLES_PER_PLAN],
                                     prefix_fast: &[OptFast; MAX_STEPS_PER_TX],
                                     work_fast: &mut [OptFast; MAX_STEPS_PER_TX],
                                     arena: &mut SearchArena| -> Option<i128> {
                        let mut pm = dep_pools;
                        while let Some(k) = pm.pop_lsb() {
                            work_fast[k] = prefix_fast[k];
                            if matches!(prefix_fast[k], OptFast::Other) {
                                let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                                let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                                copy_pool_mutable(dst, src);
                            }
                        }
                        let mut total = 0i128;
                        for idx in 0..dep_len {
                            let j = perm[dep_pos[idx]];
                            let amt_in = if j == i { cand_x } else { x_cur[j] };
                            if amt_in.is_zero() {
                                continue;
                            }
                            let cj = &arena.selected[j];
                            let len = cj.len as usize;
                            let mut leg_outs = [U256::ZERO; MAX_HOPS];
                            let mut leg_next = [OptFast::Other; MAX_HOPS];
                            let mut amt = amt_in;
                            for q in 0..len {
                                let e = &graph.edges[cj.edges[q] as usize];
                                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                let (outq, next_st) = opt_quote(graph, fast, e, li, amt, work_fast[li], &arena.opt_work[li]);
                                leg_outs[q] = outq;
                                leg_next[q] = next_st;
                                amt = outq;
                                if amt.is_zero() {
                                    break;
                                }
                            }
                            let net_j = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[j]);
                            if net_j <= 0 {
                                if j == i {
                                    return None;
                                }
                                continue;
                            }
                            let mut cur_in = amt_in;
                            for q in 0..len {
                                let e = &graph.edges[cj.edges[q] as usize];
                                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                let outq = leg_outs[q];
                                if matches!(work_fast[li], OptFast::Other) {
                                    let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                                    fast.apply(pool, e, cur_in, outq);
                                } else {
                                    work_fast[li] = leg_next[q];
                                }
                                cur_in = outq;
                            }
                            total = total.saturating_add(net_j);
                        }
                        Some(total)
                    };

                    let cur_x = x[i];
                    probes += 1;
                    let (mut best_x, mut best_val) = match eval_comp(cur_x, &x, &prefix_fast, &mut work_fast, arena) {
                        Some(v) => (cur_x, v),
                        None => {
                            probes += 1;
                            (U256::ZERO, eval_comp(U256::ZERO, &x, &prefix_fast, &mut work_fast, arena).unwrap_or(i128::MIN))
                        }
                    };

                    for &num in &COARSE_NUMS {
                        if probes >= opt_probe_cap {
                            break;
                        }
                        let cand_x = if num == 0 {
                            U256::ZERO
                        } else {
                            let scaled = cur_x.saturating_mul(U256::from(num)) / U256::from(100u64);
                            scaled.clamp(min_in, max_in)
                        };
                        if cand_x == best_x || cand_x == cur_x {
                            continue;
                        }
                        probes += 1;
                        if let Some(v) = eval_comp(cand_x, &x, &prefix_fast, &mut work_fast, arena) {
                            if v > best_val {
                                best_val = v;
                                best_x = cand_x;
                            }
                        }
                    }

                    if !best_x.is_zero() && probes < opt_probe_cap {
                        let anchor = best_x;
                        for &num in &FINE_NUMS {
                            if probes >= opt_probe_cap {
                                break;
                            }
                            let cand_x = (anchor.saturating_mul(U256::from(num)) / U256::from(100u64)).clamp(min_in, max_in);
                            if cand_x == best_x {
                                continue;
                            }
                            probes += 1;
                            if let Some(v) = eval_comp(cand_x, &x, &prefix_fast, &mut work_fast, arena) {
                                if v > best_val {
                                    best_val = v;
                                    best_x = cand_x;
                                }
                            }
                        }
                        if opt_probe_cap >= 1024 && probes < opt_probe_cap {
                            let anchor2 = best_x;
                            for &num in &ULTRA_NUMS {
                                if probes >= opt_probe_cap {
                                    break;
                                }
                                let cand_x = (anchor2.saturating_mul(U256::from(num)) / U256::from(1000u64)).clamp(min_in, max_in);
                                if cand_x == best_x {
                                    continue;
                                }
                                probes += 1;
                                if let Some(v) = eval_comp(cand_x, &x, &prefix_fast, &mut work_fast, arena) {
                                    if v > best_val {
                                        best_val = v;
                                        best_x = cand_x;
                                    }
                                }
                            }
                        }
                    }

                    if best_x != x[i] {
                        x[i] = best_x;
                        changed_pools |= cycle_mask[i];
                        all_changed_pools |= cycle_mask[i];
                        sweep_changed = true;
                    }

                    // Bounded 2D pairwise volume transfer with directly coupled cycles sharing a pool
                    // to climb diagonal pool-sharing ridges that 1D coordinate steps stall on.
                    if opt_probe_cap >= 4096 && sweep <= 2 && !x[i].is_zero() && probes + 12 < opt_probe_cap {
                        const PAIR_MOVES_BASE: [(u64, u64); 10] = [
                            (108, 92), (92, 108),
                            (120, 80), (80, 120),
                            (140, 60), (60, 140),
                            (165, 35), (35, 165),
                            (115, 115), (85, 85),
                        ];
                        const PAIR_MOVES_DEEP: [(u64, u64); 12] = [
                            (108, 92), (92, 108),
                            (120, 80), (80, 120),
                            (140, 60), (60, 140),
                            (165, 35), (35, 165),
                            (115, 115), (85, 85),
                            (103, 97), (97, 103),
                        ];
                        const PAIR_MOVES_ULTRA: [(u64, u64); 16] = [
                            (108, 92), (92, 108),
                            (120, 80), (80, 120),
                            (140, 60), (60, 140),
                            (165, 35), (35, 165),
                            (115, 115), (85, 85),
                            (105, 105), (95, 95),
                            (130, 70), (70, 130),
                            (103, 97), (97, 103),
                        ];
                        let pair_moves: &[(u64, u64)] = if opt_probe_cap >= 16384 {
                            &PAIR_MOVES_ULTRA
                        } else if opt_probe_cap >= 8192 {
                            &PAIR_MOVES_DEEP
                        } else {
                            &PAIR_MOVES_BASE
                        };
                        let max_partners = if opt_probe_cap >= 16384 {
                            3usize
                        } else if opt_probe_cap >= 8192 {
                            2usize
                        } else {
                            1usize
                        };
                        let mut partners_tried = 0usize;
                        for idx2 in 1..dep_len {
                            if partners_tried >= max_partners || probes + (pair_moves.len() as u32) >= opt_probe_cap {
                                break;
                            }
                            let j = perm[dep_pos[idx2]];
                            if x[j].is_zero() || !cycle_mask[j].intersects(cycle_mask[i]) {
                                continue;
                            }
                            partners_tried += 1;
                            let base_xi = x[i];
                            let base_xj = x[j];
                            let mut p_best_xi = base_xi;
                            let mut p_best_xj = base_xj;
                            let mut p_best_val = best_val;
                            for &(ni, nj) in pair_moves {
                                if probes >= opt_probe_cap {
                                    break;
                                }
                                let cxi = (base_xi.saturating_mul(U256::from(ni)) / U256::from(100u64)).clamp(min_in, max_in);
                                let cxj = (base_xj.saturating_mul(U256::from(nj)) / U256::from(100u64)).clamp(min_in, max_in);
                                if cxi == p_best_xi && cxj == p_best_xj {
                                    continue;
                                }
                                probes += 1;
                                let mut pm = dep_pools;
                                while let Some(k) = pm.pop_lsb() {
                                    work_fast[k] = prefix_fast[k];
                                    if matches!(prefix_fast[k], OptFast::Other) {
                                        let src = arena.opt_prefix[k].as_ref().expect("opt_prefix initialized");
                                        let dst = arena.opt_work[k].as_mut().expect("opt_work initialized");
                                        copy_pool_mutable(dst, src);
                                    }
                                }
                                let mut total = 0i128;
                                let mut ok = true;
                                for idx in 0..dep_len {
                                    let c_idx = perm[dep_pos[idx]];
                                    let amt_in = if c_idx == i { cxi } else if c_idx == j { cxj } else { x[c_idx] };
                                    if amt_in.is_zero() {
                                        continue;
                                    }
                                    let cj = &arena.selected[c_idx];
                                    let len = cj.len as usize;
                                    let mut leg_outs = [U256::ZERO; MAX_HOPS];
                                    let mut leg_next = [OptFast::Other; MAX_HOPS];
                                    let mut amt = amt_in;
                                    for q in 0..len {
                                        let e = &graph.edges[cj.edges[q] as usize];
                                        let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                        let (outq, next_st) = opt_quote(graph, fast, e, li, amt, work_fast[li], &arena.opt_work[li]);
                                        leg_outs[q] = outq;
                                        leg_next[q] = next_st;
                                        amt = outq;
                                        if amt.is_zero() {
                                            break;
                                        }
                                    }
                                    let net_c = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[c_idx]);
                                    if net_c <= 0 {
                                        if c_idx == i || c_idx == j {
                                            ok = false;
                                            break;
                                        }
                                        continue;
                                    }
                                    let mut cur_in = amt_in;
                                    for q in 0..len {
                                        let e = &graph.edges[cj.edges[q] as usize];
                                        let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                                        let outq = leg_outs[q];
                                        if matches!(work_fast[li], OptFast::Other) {
                                            let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                                            fast.apply(pool, e, cur_in, outq);
                                        } else {
                                            work_fast[li] = leg_next[q];
                                        }
                                        cur_in = outq;
                                    }
                                    total = total.saturating_add(net_c);
                                }
                                if ok && total > p_best_val {
                                    p_best_val = total;
                                    p_best_xi = cxi;
                                    p_best_xj = cxj;
                                }
                            }
                            if p_best_xi != base_xi || p_best_xj != base_xj {
                                x[i] = p_best_xi;
                                x[j] = p_best_xj;
                                best_val = p_best_val;
                                changed_pools |= cycle_mask[i] | cycle_mask[j];
                                all_changed_pools |= cycle_mask[i] | cycle_mask[j];
                                sweep_changed = true;
                            }
                        }
                    }
                }
            }

            // Advance prefix state through cycle i with updated x[i].
            let amt_in = x[i];
            if amt_in.is_zero() {
                continue;
            }
            let ci = &arena.selected[i];
            let len = ci.len as usize;
            let mut leg_outs = [U256::ZERO; MAX_HOPS];
            let mut leg_next = [OptFast::Other; MAX_HOPS];
            let mut amt = amt_in;
            for q in 0..len {
                let e = &graph.edges[ci.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let (outq, next_st) = opt_quote(graph, fast, e, li, amt, prefix_fast[li], &arena.opt_prefix[li]);
                leg_outs[q] = outq;
                leg_next[q] = next_st;
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            if profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[i]) > 0 {
                let mut cur_in = amt_in;
                for q in 0..len {
                    let e = &graph.edges[ci.edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = leg_outs[q];
                    if matches!(prefix_fast[li], OptFast::Other) {
                        let pool = arena.opt_prefix[li].as_mut().expect("opt_prefix initialized");
                        fast.apply(pool, e, cur_in, outq);
                    } else {
                        prefix_fast[li] = leg_next[q];
                    }
                    cur_in = outq;
                }
            } else {
                x[i] = U256::ZERO;
                changed_pools |= cycle_mask[i];
                all_changed_pools |= cycle_mask[i];
                sweep_changed = true;
            }
        }

        if !sweep_changed || probes >= opt_probe_cap {
            break;
        }
    }

    let mut committed = false;
    if !all_changed_pools.is_zero() {
        // Exact-math replay ONLY for connected components that actually changed; untouched components stay exact as-is.
        let mut changed_comp = all_changed_pools;
        for _ in 0..m {
            let prev = changed_comp;
            for i in 0..m {
                if cycle_mask[i].intersects(changed_comp) {
                    changed_comp |= cycle_mask[i];
                }
            }
            if changed_comp == prev {
                break;
            }
        }
        let mut pm = changed_comp;
        while let Some(k) = pm.pop_lsb() {
            arena.opt_work[k] = Some(*graph.pool(arena.opt_pids[k]));
        }
        let mut new_sel = [SelectedCycle::EMPTY; MAX_CYCLES_PER_PLAN];
        let mut new_m = 0usize;
        let mut new_steps = 0usize;
        let mut new_total_net = 0i128;
        let mut touched_changed = PoolMask::ZERO;

        for pos in 0..m {
            let i = perm[pos];
            let ci = arena.selected[i];
            let len = ci.len as usize;
            if !cycle_mask[i].intersects(changed_comp) {
                new_sel[new_m] = ci;
                new_m += 1;
                new_steps += len;
                new_total_net = new_total_net.saturating_add(profit_wei_i128(ci.amount_in, ci.amount_out).saturating_sub(cycle_gas[i]));
                continue;
            }
            let amt_in = x[i];
            if amt_in.is_zero() {
                continue;
            }
            let mut leg_outs = [U256::ZERO; MAX_HOPS];
            let mut amt = amt_in;
            for q in 0..len {
                let e = &graph.edges[ci.edges[q] as usize];
                let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                let pool = arena.opt_work[li].as_ref().expect("opt_work initialized");
                let outq = math.quote(pool, e, amt);
                leg_outs[q] = outq;
                amt = outq;
                if amt.is_zero() {
                    break;
                }
            }
            let net_i = profit_wei_i128(amt_in, amt).saturating_sub(cycle_gas[i]);
            if amt > amt_in && net_i > 0 {
                let mut cur_in = amt_in;
                for q in 0..len {
                    let e = &graph.edges[ci.edges[q] as usize];
                    let li = arena.opt_pool_idx[e.pool_id.0 as usize] as usize;
                    let outq = leg_outs[q];
                    let pool = arena.opt_work[li].as_mut().expect("opt_work initialized");
                    math.apply(pool, e, cur_in, outq);
                    cur_in = outq;
                }
                new_sel[new_m] = SelectedCycle { len: ci.len, edges: ci.edges, amount_in: amt_in, amount_out: amt };
                new_m += 1;
                new_steps += len;
                new_total_net = new_total_net.saturating_add(net_i);
                touched_changed |= cycle_mask[i];
            }
        }

        if new_m > 0 && (new_total_net > old_total_net || (new_total_net == old_total_net && new_m < m)) {
            st.epoch = st.epoch.saturating_add(1);
            for i in 0..new_m {
                arena.selected[i] = new_sel[i];
            }
            arena.selected_count = new_m;
            // Update only pools in changed_comp; untouched pools stay intact in arena.overlay.
            let mut um = changed_comp;
            while let Some(k) = um.pop_lsb() {
                let pid = arena.opt_pids[k];
                let raw = pid.0 as usize;
                if touched_changed.contains(k) {
                    let was_dirty = arena.overlay[raw].is_some();
                    arena.overlay[raw] = arena.opt_work[k];
                    if !was_dirty {
                        assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                        arena.dirty_pools[arena.dirty_count] = pid;
                        arena.dirty_count += 1;
                    }
                    arena.pool_epoch[raw] = st.epoch;
                } else {
                    arena.overlay[raw] = None;
                    arena.pool_epoch[raw] = 0;
                }
            }
            // Compact dirty_pools if any pool was pruned out of the overlay.
            let mut w = 0usize;
            for r in 0..arena.dirty_count {
                let pid = arena.dirty_pools[r];
                if arena.overlay[pid.0 as usize].is_some() {
                    arena.dirty_pools[w] = pid;
                    w += 1;
                }
            }
            arena.dirty_count = w;
            st.applied = new_m;
            st.steps_used = new_steps;
            committed = true;
        }
    }

    for k in 0..d {
        arena.opt_pool_idx[arena.opt_pids[k].0 as usize] = u8::MAX;
    }
    (probes, committed)
}

fn build_step(graph: &PoolGraph, e: &Edge, amount_override: U256) -> SwapStep {
    let pool = graph.pool(e.pool_id);
    let mut s = SwapStep::default();
    s.kind = pool.kind;
    s.pool = pool.address;
    s.token_in = graph.tokens[e.from_token.0 as usize].address;
    s.token_out = graph.tokens[e.to_token.0 as usize].address;
    s.zero_for_one = e.zero_for_one;
    s.curve_i = e.coin_i;
    s.curve_j = e.coin_j;
    s.amount_override = amount_override;
    match &pool.data {
        PoolData::UniV2(v) => s.fee = v.fee_ppm,
        PoolData::RingV2(v) => s.fee = v.v2.fee_ppm,
        PoolData::UniV3(v) => {
            s.fee = v.fee_ppm;
            s.tick_spacing = v.tick_spacing;
        }
        PoolData::UniV4(v) => {
            s.fee = v.fee_ppm;
            s.tick_spacing = v.tick_spacing;
            s.pool_id = v.pool_id;
            s.hooks = v.hooks;
            s.flags = if v.currency0_is_eth { FLAG_V4_NATIVE } else { 0 };
        }
        PoolData::CurveStable(v) => s.flags = v.flags,
        PoolData::CurveCrypto(v) => s.flags = v.flags,
        PoolData::BalancerV2(v) => s.pool_id = v.pool_id,
        PoolData::Erc4626(_) | PoolData::LitePsm(_) => {}
        PoolData::FluidDex(v) => {
            if v.native_eth {
                s.flags = FLAG_NATIVE;
            }
        }
        PoolData::Ekubo(v) => {
            s.pool = crate::limits::addrs::EKUBO_CORE;
            s.pool_id = v.config;
            s.fee = v.fee_ppm();
            s.tick_spacing = v.tick_spacing as i32;
            s.hooks = v.extension;
            if v.token0_is_eth {
                s.flags = FLAG_NATIVE;
            }
        }
        PoolData::BalancerV3(_) => {}
        PoolData::MaverickV2(_) => {
            s.tick_spacing = 0;
        }
    }
    s
}


/// Replay arena.selected sequentially into arena.overlay, returning (live exact net wei, calibrated pre-refund gas).
/// When write_back is true, updates each selected cycle's amount_out from the live replay.
fn replay_selected_net_and_gas<M: VenueMath>(
    graph: &PoolGraph,
    gas_price: u128,
    math: &M,
    arena: &mut SearchArena,
    write_back: bool,
) -> (i128, u64) {
    arena.reset_overlay();
    let mut seen = [PoolId(0); MAX_STEPS_PER_TX];
    let mut seen_n = 0usize;
    let mut total_gross: i128 = 0;
    let mut total_gas: u64 = BASE_GAS;
    let m = arena.selected_count;
    for i in 0..m {
        let sc = arena.selected[i];
        let l = sc.len as usize;
        let mut amt = sc.amount_in;
        for q in 0..l {
            let e = &graph.edges[sc.edges[q] as usize];
            let pid = e.pool_id;
            let raw = pid.0 as usize;
            let mut warm = false;
            for k in 0..seen_n {
                if seen[k] == pid {
                    warm = true;
                    break;
                }
            }
            if !warm && seen_n < MAX_STEPS_PER_TX {
                seen[seen_n] = pid;
                seen_n += 1;
            }
            total_gas = total_gas.saturating_add(exact_step_gas(graph.pool(pid).kind, warm));
            if arena.overlay[raw].is_none() {
                assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                arena.overlay[raw] = Some(*graph.pool(pid));
                arena.dirty_pools[arena.dirty_count] = pid;
                arena.dirty_count += 1;
            }
            let pool = arena.overlay[raw].as_mut().expect("overlay slot initialized");
            let outq = math.quote(pool, e, amt);
            if outq.is_zero() {
                amt = U256::ZERO;
                break;
            }
            math.apply(pool, e, amt, outq);
            amt = outq;
        }
        if write_back {
            arena.selected[i].amount_out = amt;
        }
        total_gross = total_gross.saturating_add(profit_wei_i128(sc.amount_in, amt));
    }
    for k in 0..seen_n {
        let pid = seen[k];
        if let Some(post) = &arena.overlay[pid.0 as usize] {
            let ticks = count_crossed_ticks(graph.pool(pid), post);
            total_gas = total_gas.saturating_add(ticks.saturating_mul(TICK_CROSS_GAS));
        }
    }
    let gc = (total_gas as u128).saturating_mul(gas_price);
    let gw = if gc > i128::MAX as u128 { i128::MAX } else { gc as i128 };
    (total_gross.saturating_sub(gw), total_gas)
}

/// Enforce a pre-refund EVM gas budget below MAX_TX_GAS (15M) via live-replayed marginal net/gas
/// eviction followed by re-polishing surviving cycles into the freed liquidity (strictly zero-allocation).
#[inline(never)]
fn enforce_tx_gas_cap<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    arena: &mut SearchArena,
) -> u32 {
    const SAFE_TX_GAS_CAP: u64 = 18_900_000;
    const PRECHECK_GAS_FLOOR: u64 = 14_000_000;
    const TOP_DROP_CANDS: usize = 16;

    // Fast O(steps) upper-bound pre-check: skip full replay on ordinary routes far below the gas cap.
    let mut upper_gas: u64 = BASE_GAS;
    for i in 0..arena.selected_count {
        let sc = &arena.selected[i];
        for q in 0..(sc.len as usize) {
            let pid = graph.edges[sc.edges[q] as usize].pool_id;
            upper_gas = upper_gas.saturating_add(exact_step_gas(graph.pool(pid).kind, false));
        }
    }
    if upper_gas <= PRECHECK_GAS_FLOOR {
        return 0;
    }

    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let (mut cur_net, mut cur_gas) = replay_selected_net_and_gas(graph, gas_price, math, arena, false);
    if cur_gas <= SAFE_TX_GAS_CAP {
        return 0;
    }

    let mut evals: u32 = 0;
    let mut best_fit_sel = [SelectedCycle::EMPTY; MAX_CYCLES_PER_PLAN];
    let mut best_fit_m: usize = 0;
    let mut best_fit_net: i128 = i128::MIN;

    for _outer in 0..2 {
        while arena.selected_count > 1 && cur_gas > SAFE_TX_GAS_CAP {
            let snap_sel = arena.selected;
            let snap_m = arena.selected_count;

            // Pre-rank cycles by standalone net/gas density so exact leave-one-out focuses on weakest candidates.
            let mut order = [0usize; MAX_CYCLES_PER_PLAN];
            let mut est_dens = [0.0f64; MAX_CYCLES_PER_PLAN];
            for i in 0..snap_m {
                order[i] = i;
                let sc = &snap_sel[i];
                let mut cg: u64 = 0;
                for q in 0..(sc.len as usize) {
                    let pid = graph.edges[sc.edges[q] as usize].pool_id;
                    cg = cg.saturating_add(exact_step_gas(graph.pool(pid).kind, true));
                }
                let cg = cg.max(1);
                let gross = profit_wei_i128(sc.amount_in, sc.amount_out);
                let gcost = (cg as u128).saturating_mul(gas_price).min(i128::MAX as u128) as i128;
                est_dens[i] = (gross.saturating_sub(gcost) as f64) / (cg as f64);
            }
            for i in 1..snap_m {
                let idx = order[i];
                let key = est_dens[idx];
                let mut j = i;
                while j > 0 && est_dens[order[j - 1]] > key {
                    order[j] = order[j - 1];
                    j -= 1;
                }
                order[j] = idx;
            }

            let probe_n = snap_m.min(TOP_DROP_CANDS);
            let mut drop_idx: usize = order[0];
            let mut drop_score: f64 = f64::INFINITY;

            for k in 0..probe_n {
                let ci = order[k];
                let mut dst = 0usize;
                for j in 0..snap_m {
                    if j != ci {
                        arena.selected[dst] = snap_sel[j];
                        dst += 1;
                    }
                }
                arena.selected_count = snap_m - 1;
                let (wo_net, wo_gas) = replay_selected_net_and_gas(graph, gas_price, math, arena, false);
                evals = evals.saturating_add(1);
                let d_net = cur_net.saturating_sub(wo_net);
                let d_gas = cur_gas.saturating_sub(wo_gas).max(1);
                let score = (d_net as f64) / (d_gas as f64);
                if score < drop_score {
                    drop_score = score;
                    drop_idx = ci;
                }
            }

            let mut dst = 0usize;
            for j in 0..snap_m {
                if j != drop_idx {
                    arena.selected[dst] = snap_sel[j];
                    dst += 1;
                }
            }
            arena.selected_count = snap_m - 1;
            let (live_net, live_gas) = replay_selected_net_and_gas(graph, gas_price, math, arena, true);
            cur_net = live_net;
            cur_gas = live_gas;
        }

        if cur_gas <= SAFE_TX_GAS_CAP && cur_net > best_fit_net {
            best_fit_sel = arena.selected;
            best_fit_m = arena.selected_count;
            best_fit_net = cur_net;
        }

        // Re-polish surviving cycles on freed liquidity.
        evals = evals.saturating_add(polish_unshared_exact(graph, ctx, p, math, arena));
        if arena.selected_count >= 2 {
            evals = evals.saturating_add(polish_shared_exact::<M, false>(graph, ctx, p, math, arena));
        }
        let (pol_net, pol_gas) = replay_selected_net_and_gas(graph, gas_price, math, arena, true);
        cur_net = pol_net;
        cur_gas = pol_gas;
        if cur_gas <= SAFE_TX_GAS_CAP {
            if cur_net > best_fit_net {
                best_fit_sel = arena.selected;
                best_fit_m = arena.selected_count;
            }
            break;
        }
    }

    if best_fit_m > 0 {
        arena.selected = best_fit_sel;
        arena.selected_count = best_fit_m;
    }
    let _ = replay_selected_net_and_gas(graph, gas_price, math, arena, true);
    evals
}

/// Roots searched for atomic arbitrage cycles (WETH primary + major stable/BTC hubs).
pub const SEARCH_ROOTS: [alloy_primitives::Address; 4] = [
    crate::limits::addrs::WETH,
    crate::limits::addrs::USDC,
    crate::limits::addrs::USDT,
    crate::limits::addrs::WBTC,
];

/// Large WETH flash-loan threshold above which FlashSource::Auto is preferred to avoid
/// exhausting any single lender (Morpho / BalancerV2 / BalancerV3 / UniV4).
const AUTO_FLASH_WETH_THRESHOLD: u128 = 250_000_000_000_000_000_000;

/// Selects the optimal fee-free flash-loan provider for a route:
/// - UniV4 (2): cheapest when the route swaps on UniV4 (reuses active PoolManager.unlock).
/// - BalancerV3 (4): preferred when the route swaps on BalancerV3 or when Balancer flash is
///   requested on a route that already touches BalancerV2 (avoids V2 Vault reentrancy).
/// - Auto (3): preferred for large WETH loans (>= 250 WETH) or non-WETH flash tokens where
///   Morpho/BalancerV2 may lack liquidity, letting FlashArb.sol pick the deepest lender on-chain.
/// - BalancerV2 (1): when prefer_balancer_flash is set and no BalancerV2 pool is traded.
/// - MorphoBlue (0): default fast path for standard WETH routes.
pub fn select_flash_source(
    flash_token: alloy_primitives::Address,
    amount_in: U256,
    steps: &[SwapStep],
    prefer_balancer_flash: bool,
) -> FlashSource {
    let mut uses_bal_v2 = false;
    let mut uses_bal_v3 = false;
    let mut v4_hops = 0usize;
    for s in steps {
        match s.kind {
            VenueKind::BalancerV2 => uses_bal_v2 = true,
            VenueKind::BalancerV3 => uses_bal_v3 = true,
            VenueKind::UniV4 => v4_hops += 1,
            _ => {}
        }
    }
    let is_weth = flash_token == crate::limits::addrs::WETH;
    if !is_weth || amount_in >= U256::from(AUTO_FLASH_WETH_THRESHOLD) {
        return FlashSource::Auto;
    }
    if v4_hops >= 2 {
        return FlashSource::UniV4;
    }
    if uses_bal_v3 {
        return FlashSource::BalancerV3;
    }
    if v4_hops == 1 && !prefer_balancer_flash {
        return FlashSource::UniV4;
    }
    if prefer_balancer_flash {
        if uses_bal_v2 {
            return FlashSource::BalancerV3;
        }
        return FlashSource::BalancerV2;
    }
    FlashSource::MorphoBlue
}

/// Count consecutive chained UniV4 hops that batch inside a single PoolManager.unlock.
#[inline]
fn count_v4_batch_continuations(steps: &[SwapStep]) -> u64 {
    let mut c = 0u64;
    if steps.len() < 2 {
        return 0;
    }
    for i in 0..(steps.len() - 1) {
        if steps[i].kind == VenueKind::UniV4
            && steps[i + 1].kind == VenueKind::UniV4
            && steps[i].token_out == steps[i + 1].token_in
            && steps[i + 1].amount_override.is_zero()
            && (steps[i].flags & FLAG_SPLIT_LEG) == 0
            && (steps[i + 1].flags & FLAG_SPLIT_LEG) == 0
        {
            c += 1;
        }
    }
    c
}

/// Collect up to 16 parallel edges from from_tok to to_tok whose pools are not excluded.
fn collect_parallel_edges(
    graph: &PoolGraph,
    from_tok: TokenId,
    to_tok: TokenId,
    excluded_pools: &[PoolId],
    out: &mut [u16; 16],
) -> usize {
    let mut n = 0usize;
    for &ei in graph.outgoing_edges(from_tok) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token != to_tok {
            continue;
        }
        let mut ex = false;
        for &ep in excluded_pools {
            if ep == e.pool_id {
                ex = true;
                break;
            }
        }
        if ex {
            continue;
        }
        out[n] = ei;
        n += 1;
        if n == out.len() {
            break;
        }
    }
    n
}

/// Turn the stacked cycles into one flash-loan route with convex split-hop upgrades,
/// UniV4 multi-hop batching, EIP-1153 calibrated gas, smart flash-source selection,
/// and the EV-optimal bid share.
fn assemble_route<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    arena: &SearchArena,
    out: &mut PlanOutput,
) {
    let cycles = arena.selected_count;
    assert!((1..=MAX_CYCLES_PER_PLAN).contains(&cycles));
    let route = &mut out.routes[0];
    let mut steps = 0usize;
    let mut flash = U256::ZERO;
    let mut gross = U256::ZERO;
    let mut gas = BASE_GAS;
    let mut bid_gas = BASE_GAS;
    let mut seen_pools = [PoolId(u16::MAX); MAX_STEPS_PER_TX];
    let mut seen_count = 0usize;
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);

    // For a clean single-cycle route, check if convex split-order routing on any hop strictly
    // improves final WETH profit net of extra split-leg gas.
    let mut split_upgraded = false;
    if cycles == 1 {
        let c = &arena.selected[0];
        let clen = c.len as usize;
        if clen >= 2 && clen + MAX_SPLIT_LEGS <= MAX_STEPS_PER_TX {
            let mut cyc_pools = [PoolId(u16::MAX); MAX_HOPS];
            for q in 0..clen {
                cyc_pools[q] = graph.edges[c.edges[q] as usize].pool_id;
            }
            let mut carry = c.amount_in;
            let mut best_hop: Option<(usize, super::sizing::SplitHopResult, U256)> = None;
            let base_out = c.amount_out;
            // Note: overlay has post-trade state for c's pools; for single-cycle clean split checks,
            // quote against the base graph via a clean overlay slice (wait: arena.overlay has dirty pools
            // from applying c, so we must NOT use dirty arena.overlay here!).
            // Use a lightweight base-graph adapter so quotes see pre-trade pool state with zero alloc!
            for q in 0..clen {
                let e = &graph.edges[c.edges[q] as usize];
                let mut excl = [PoolId(u16::MAX); MAX_HOPS];
                let mut ex_n = 0usize;
                for r in 0..clen {
                    if r != q {
                        excl[ex_n] = cyc_pools[r];
                        ex_n += 1;
                    }
                }
                let mut par = [0u16; 16];
                let pn = collect_parallel_edges(graph, e.from_token, e.to_token, &excl[..ex_n], &mut par);
                if pn >= 2 {
                    let sres = optimize_split_hop(graph, &arena.overlay, math, &par[..pn], carry, U256::ZERO);
                    if sres.leg_count >= 2 && sres.total_out > sres.single_best_out {
                        let mut rem_amt = sres.total_out;
                        for r in (q + 1)..clen {
                            let er = &graph.edges[c.edges[r] as usize];
                            rem_amt = math.quote(graph.pool(er.pool_id), er, rem_amt);
                            if rem_amt.is_zero() {
                                break;
                            }
                        }
                        let mut extra_gas = 0u64;
                        for li in 1..sres.leg_count {
                            let le = &graph.edges[sres.legs[li].edge_idx as usize];
                            extra_gas = extra_gas.saturating_add(step_gas(graph.pool(le.pool_id).kind) as u64);
                        }
                        let extra_gas_wei = U256::from((extra_gas as u128).saturating_mul(gas_price));
                        if rem_amt > base_out.saturating_add(extra_gas_wei) {
                            let gain = rem_amt - base_out - extra_gas_wei;
                            if best_hop.as_ref().is_none_or(|(_, _, bg)| gain > *bg) {
                                best_hop = Some((q, sres, rem_amt));
                            }
                        }
                    }
                }
                let out_q = math.quote(graph.pool(e.pool_id), e, carry);
                if out_q.is_zero() {
                    break;
                }
                carry = out_q;
            }

            if let Some((split_q, sres, new_out)) = best_hop {
                flash = c.amount_in;
                gross = new_out.saturating_sub(c.amount_in);
                for q in 0..clen {
                    if q == split_q {
                        for li in 0..sres.leg_count {
                            let leg = sres.legs[li];
                            let le = &graph.edges[leg.edge_idx as usize];
                            let kind = graph.pool(le.pool_id).kind;
                            let sg = step_gas(kind) as u64;
                            gas += sg;
                            bid_gas += sg;
                            let is_final_leg = li + 1 == sres.leg_count;
                            let ovr = if is_final_leg {
                                U256::ZERO
                            } else if q > 0 {
                                // Leave a 5 bps cushion on intermediate split legs so tiny AMM rounding
                                // variance on earlier hops never exceeds live carry (final leg absorbs splitRem).
                                leg.amount_in * U256::from(9_995u64) / U256::from(10_000u64)
                            } else {
                                leg.amount_in
                            };
                            let mut st = build_step(graph, le, ovr);
                            if !is_final_leg {
                                st.flags |= FLAG_SPLIT_LEG;
                            }
                            route.steps[steps] = st;
                            steps += 1;
                        }
                    } else {
                        let e = &graph.edges[c.edges[q] as usize];
                        let kind = graph.pool(e.pool_id).kind;
                        let sg = step_gas(kind) as u64;
                        gas += sg;
                        bid_gas += sg;
                        route.steps[steps] = build_step(graph, e, U256::ZERO);
                        steps += 1;
                    }
                }
                split_upgraded = true;
            }
        }
    }

    if !split_upgraded {
        for ci in 0..cycles {
            let c = &arena.selected[ci];
            flash = flash.max(c.amount_in);
            gross += c.amount_out - c.amount_in;
            for q in 0..c.len as usize {
                assert!(steps < MAX_STEPS_PER_TX);
                let e = &graph.edges[c.edges[q] as usize];
                let ovr = if q == 0 && cycles > 1 { c.amount_in } else { U256::ZERO };
                let kind = graph.pool(e.pool_id).kind;
                let sg = step_gas(kind) as u64;
                gas += sg;
                let mut pool_warm = false;
                for k in 0..seen_count {
                    if seen_pools[k] == e.pool_id {
                        pool_warm = true;
                        break;
                    }
                }
                if !pool_warm {
                    seen_pools[seen_count] = e.pool_id;
                    seen_count += 1;
                }
                bid_gas += if pool_warm {
                    sg * 60 / 100
                } else if steps >= 16 {
                    sg * 80 / 100
                } else {
                    sg
                };
                route.steps[steps] = build_step(graph, e, ovr);
                steps += 1;
            }
        }
    }

    // Apply UniV4 multi-hop batching flag (0x04) and credit transient PoolManager.unlock savings.
    apply_v4_batch_flags(&mut route.steps[..steps]);
    let v4_saved = count_v4_batch_continuations(&route.steps[..steps]).saturating_mul(V4_BATCH_HOP_SAVINGS);
    gas = gas.saturating_sub(v4_saved).max(BASE_GAS);
    bid_gas = bid_gas.saturating_sub(v4_saved).max(BASE_GAS);

    flash = flash.min(ctx.max_flash_weth);
    let gas_cost = (gas as u128).saturating_mul(gas_price);
    // EIP-1153 calibrated gas model: no inflated 260k cold_gas_margin on short routes.
    let bid_gas_cost = (bid_gas.saturating_add(SHORT_ROUTE_COLD_GAS_MARGIN) as u128).saturating_mul(gas_price);
    let gross_f = super::fast_math::u256_to_f64(gross);
    let bid = optimal_bid_bps_net(gross_f, bid_gas_cost as f64, p);
    let ev = super::sizing::p_land(bid as f64, p) * (gross_f * (1.0 - bid as f64 / 10_000.0) - gas_cost as f64);
    if !(ev > 0.0) {
        return;
    }
    route.step_count = steps;
    route.flash_source = select_flash_source(
        crate::limits::addrs::WETH,
        flash,
        &route.steps[..steps],
        p.prefer_balancer_flash,
    );
    route.flash_token = crate::limits::addrs::WETH;
    route.amount_in = flash;
    route.expected_gross_profit = gross;
    route.expected_out = flash + gross;
    route.bid_bps = bid;
    let floor = gross * U256::from(p.slippage_floor_bps) / U256::from(10_000u64);
    route.min_profit = floor.max(U256::from(gas_cost));
    route.estimated_gas = gas;
    out.route_count = 1;
    if cycles > 1 {
        for ci in 0..cycles.min(MAX_CALLS_PER_PLAN - 1) {
            let c = &arena.selected[ci];
            let mut g_single = BASE_GAS;
            let r = &mut out.routes[out.route_count];
            *r = PlannedRoute::default();
            for q in 0..c.len as usize {
                let e = &graph.edges[c.edges[q] as usize];
                let kind = graph.pool(e.pool_id).kind;
                g_single += step_gas(kind) as u64;
                r.steps[q] = build_step(graph, e, U256::ZERO);
            }
            apply_v4_batch_flags(&mut r.steps[..c.len as usize]);
            let v4_s = count_v4_batch_continuations(&r.steps[..c.len as usize]).saturating_mul(V4_BATCH_HOP_SAVINGS);
            g_single = g_single.saturating_sub(v4_s).max(BASE_GAS);
            let g_cost = (g_single as u128).saturating_mul(gas_price);
            let b_cost = (g_single.saturating_add(SHORT_ROUTE_COLD_GAS_MARGIN) as u128).saturating_mul(gas_price);
            let gr = c.amount_out.saturating_sub(c.amount_in);
            let gr_f = super::fast_math::u256_to_f64(gr);
            let b = optimal_bid_bps_net(gr_f, b_cost as f64, p).max(bid);
            r.step_count = c.len as usize;
            r.flash_source = select_flash_source(
                crate::limits::addrs::WETH,
                c.amount_in.min(ctx.max_flash_weth),
                &r.steps[..c.len as usize],
                p.prefer_balancer_flash,
            );
            r.flash_token = crate::limits::addrs::WETH;
            r.amount_in = c.amount_in.min(ctx.max_flash_weth);
            r.expected_gross_profit = gr;
            r.expected_out = r.amount_in + gr;
            r.bid_bps = b;
            let fl = gr * U256::from(p.slippage_floor_bps) / U256::from(10_000u64);
            r.min_profit = fl.max(U256::from(g_cost));
            r.estimated_gas = g_single;
            out.route_count += 1;
        }
    }
}

/// A profitable cycle anchored at any hub root (WETH, USDC, USDT, WBTC).
#[derive(Clone, Copy, Debug)]
pub struct MultiRootCycle {
    pub root_token: alloy_primitives::Address,
    pub root_id: TokenId,
    pub len: u8,
    pub edges: [u16; MAX_HOPS],
    pub amount_in: U256,
    pub amount_out: U256,
    pub profit_root: U256,
    pub profit_weth: U256,
    /// Best 1-hop root -> WETH edge used to convert/value profit in WETH (NO_EDGE when root == WETH).
    pub profit_to_weth_edge: u16,
    pub estimated_gas: u64,
}

impl Default for MultiRootCycle {
    fn default() -> Self {
        Self {
            root_token: alloy_primitives::Address::ZERO,
            root_id: TokenId(0),
            len: 0,
            edges: [NO_EDGE; MAX_HOPS],
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
            profit_root: U256::ZERO,
            profit_weth: U256::ZERO,
            profit_to_weth_edge: NO_EDGE,
            estimated_gas: BASE_GAS,
        }
    }
}

/// Best single-hop quote from from_tok to to_tok for amount_in, excluding any pools in excluded.
fn best_1hop<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    from_tok: TokenId,
    to_tok: TokenId,
    amount_in: U256,
    excluded: &[PoolId],
) -> (u16, U256) {
    let mut best_ei = NO_EDGE;
    let mut best_out = U256::ZERO;
    if amount_in.is_zero() {
        return (best_ei, best_out);
    }
    for &ei in graph.outgoing_edges(from_tok) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token != to_tok {
            continue;
        }
        let mut skip = false;
        for &ep in excluded {
            if ep == e.pool_id {
                skip = true;
                break;
            }
        }
        if skip {
            continue;
        }
        let pool = pool_state(graph, overlay, e.pool_id);
        if !pool.active {
            continue;
        }
        let o = math.quote(pool, e, amount_in);
        if o > best_out {
            best_out = o;
            best_ei = ei;
        }
    }
    (best_ei, best_out)
}

#[inline]
fn root_sizing_bounds(root_addr: alloy_primitives::Address, decimals: u8, max_flash_weth: U256) -> (U256, U256) {
    if root_addr == crate::limits::addrs::WETH {
        let min_in = U256::from(10_000_000_000_000u128);
        let max_in = if max_flash_weth.is_zero() { U256::from(1_000_000_000_000_000_000_000u128) } else { max_flash_weth };
        return (min_in, max_in);
    }
    let d = decimals.min(18) as u32;
    let unit = U256::from(10u64).pow(U256::from(d));
    if root_addr == crate::limits::addrs::WBTC {
        ((unit / U256::from(1000u64)).max(U256::from(1u64)), unit.saturating_mul(U256::from(200u64)))
    } else {
        (unit.saturating_mul(U256::from(10u64)), unit.saturating_mul(U256::from(2_000_000u64)))
    }
}

/// Searches 2-hop and 3-hop negative cycles anchored at root (skipping WETH intermediates when
/// skip_weth is set), sizes the top candidates, converts profit to WETH via best 1-hop when
/// needed, and writes the best profitable cycles into results (zero heap allocation).
fn scan_root_cycles<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    ctx: &PlanContext,
    p: &StrategyParams,
    root: TokenId,
    weth: Option<TokenId>,
    skip_weth: bool,
    results: &mut [MultiRootCycle; 8],
    result_count: &mut usize,
) -> u32 {
    let root_entry = graph.tokens[root.0 as usize];
    let thr = p.min_neg_log_threshold;
    let mut evals = 0u32;

    let mut cand_edges = [[NO_EDGE; 3]; 8];
    let mut cand_lens = [0u8; 8];
    let mut cand_costs = [0.0f64; 8];
    let mut cand_n = 0usize;

    let mut push_cand = |edges: &[u16], cost: f64| {
        if !(cost < -thr) {
            return;
        }
        for k in 0..cand_n {
            if cand_lens[k] as usize == edges.len() && cand_edges[k][..edges.len()] == *edges {
                return;
            }
        }
        if cand_n < 8 {
            cand_edges[cand_n][..edges.len()].copy_from_slice(edges);
            cand_lens[cand_n] = edges.len() as u8;
            cand_costs[cand_n] = cost;
            cand_n += 1;
        } else {
            let mut worst = 0usize;
            for k in 1..8 {
                if cand_costs[k] > cand_costs[worst] {
                    worst = k;
                }
            }
            if cost < cand_costs[worst] {
                cand_edges[worst][..edges.len()].copy_from_slice(edges);
                cand_lens[worst] = edges.len() as u8;
                cand_costs[worst] = cost;
            }
        }
    };

    let adj_r = graph.outgoing_edges(root);
    for &e1i in adj_r {
        let e1 = &graph.edges[e1i as usize];
        if !usable(e1, e1.neg_log_rate) || e1.to_token == root {
            continue;
        }
        if skip_weth && weth == Some(e1.to_token) {
            continue;
        }
        let a = e1.to_token;
        let c1 = e1.neg_log_rate;
        for &e2i in graph.outgoing_edges(a) {
            let e2 = &graph.edges[e2i as usize];
            if !usable(e2, e2.neg_log_rate) || e2.pool_id == e1.pool_id {
                continue;
            }
            let c2 = c1 + e2.neg_log_rate;
            if e2.to_token == root {
                push_cand(&[e1i, e2i], c2);
                continue;
            }
            if p.max_hops < 3 || (skip_weth && weth == Some(e2.to_token)) {
                continue;
            }
            let b = e2.to_token;
            for &e3i in graph.outgoing_edges(b) {
                let e3 = &graph.edges[e3i as usize];
                if !usable(e3, e3.neg_log_rate) || e3.to_token != root {
                    continue;
                }
                if e3.pool_id == e1.pool_id || e3.pool_id == e2.pool_id {
                    continue;
                }
                push_cand(&[e1i, e2i, e3i], c2 + e3.neg_log_rate);
            }
        }
    }

    let (min_in, max_in) = root_sizing_bounds(root_entry.address, root_entry.decimals, ctx.max_flash_weth);
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);

    for k in 0..cand_n {
        let len = cand_lens[k] as usize;
        let es = &cand_edges[k][..len];
        let Some(sized) = size_cycle(graph, overlay, math, es, min_in, max_in, p) else {
            continue;
        };
        evals = evals.saturating_add(sized.evals);
        let profit_root = sized.amount_out.saturating_sub(sized.amount_in);
        if profit_root.is_zero() {
            continue;
        }
        let mut g = BASE_GAS;
        let mut cyc_pools = [PoolId(u16::MAX); 3];
        for q in 0..len {
            let pid = graph.edges[es[q] as usize].pool_id;
            cyc_pools[q] = pid;
            g = g.saturating_add(step_gas(graph.pool(pid).kind) as u64);
        }
        let (profit_to_weth_edge, profit_weth) = if Some(root) == weth {
            (NO_EDGE, profit_root)
        } else if let Some(wt) = weth {
            best_1hop(graph, overlay, math, root, wt, profit_root, &cyc_pools[..len])
        } else {
            (NO_EDGE, profit_root)
        };
        if profit_weth.is_zero() {
            continue;
        }
        let gas_cost = (g as u128).saturating_mul(gas_price);
        let req_weth = (gas_cost as f64) * p.min_profit_gas_mult;
        if super::fast_math::u256_to_f64(profit_weth) <= req_weth {
            continue;
        }
        let mut mrc = MultiRootCycle {
            root_token: root_entry.address,
            root_id: root,
            len: len as u8,
            edges: [NO_EDGE; MAX_HOPS],
            amount_in: sized.amount_in,
            amount_out: sized.amount_out,
            profit_root,
            profit_weth,
            profit_to_weth_edge,
            estimated_gas: g,
        };
        mrc.edges[..len].copy_from_slice(es);
        if *result_count < results.len() {
            results[*result_count] = mrc;
            *result_count += 1;
        } else {
            let mut worst = 0usize;
            for j in 1..results.len() {
                if results[j].profit_weth < results[worst].profit_weth {
                    worst = j;
                }
            }
            if mrc.profit_weth > results[worst].profit_weth {
                results[worst] = mrc;
            }
        }
    }
    evals
}

/// Public multi-root cycle finder over SEARCH_ROOTS (WETH, USDC, USDT, WBTC).
/// Returns profitable cycles sorted descending by profit_weth (converting non-WETH profits
/// via best 1-hop root -> WETH).
pub fn find_multi_root_cycles<M: VenueMath>(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    math: &M,
    ctx: &PlanContext,
    params: &StrategyParams,
) -> Vec<MultiRootCycle> {
    let p = params.clamped();
    let weth = graph.find_token(crate::limits::addrs::WETH);
    let mut buf = [MultiRootCycle::default(); 8];
    let mut count = 0usize;
    for &root_addr in &SEARCH_ROOTS {
        let Some(root) = graph.find_token(root_addr) else { continue };
        let skip_weth = weth != Some(root);
        let _ = scan_root_cycles(graph, overlay, math, ctx, &p, root, weth, skip_weth, &mut buf, &mut count);
    }
    let mut out = buf[..count].to_vec();
    out.sort_by(|a, b| b.profit_weth.cmp(&a.profit_weth));
    out
}

/// Zero-allocation non-WETH multi-root search invoked from plan() for USDC, USDT, WBTC.
/// Appends the best profitable non-WETH root routes into out.routes up to MAX_CALLS_PER_PLAN.
fn search_non_weth_roots<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    p: &StrategyParams,
    math: &M,
    arena: &SearchArena,
    out: &mut PlanOutput,
) -> u32 {
    let weth = graph.find_token(crate::limits::addrs::WETH);
    let mut buf = [MultiRootCycle::default(); 8];
    let mut count = 0usize;
    let mut evals = 0u32;
    for &root_addr in &SEARCH_ROOTS[1..] {
        let Some(root) = graph.find_token(root_addr) else { continue };
        evals = evals.saturating_add(scan_root_cycles(
            graph,
            &arena.overlay,
            math,
            ctx,
            p,
            root,
            weth,
            true,
            &mut buf,
            &mut count,
        ));
    }
    if count == 0 {
        return evals;
    }
    for i in 1..count {
        let key = buf[i];
        let mut j = i;
        while j > 0 && buf[j - 1].profit_weth < key.profit_weth {
            buf[j] = buf[j - 1];
            j -= 1;
        }
        buf[j] = key;
    }
    for i in 0..count {
        if out.route_count >= MAX_CALLS_PER_PLAN {
            break;
        }
        let mrc = &buf[i];
        let r = &mut out.routes[out.route_count];
        *r = PlannedRoute::default();
        let len = mrc.len as usize;
        for q in 0..len {
            let e = &graph.edges[mrc.edges[q] as usize];
            r.steps[q] = build_step(graph, e, U256::ZERO);
        }
        apply_v4_batch_flags(&mut r.steps[..len]);
        let v4_s = count_v4_batch_continuations(&r.steps[..len]).saturating_mul(V4_BATCH_HOP_SAVINGS);
        let est_gas = mrc.estimated_gas.saturating_sub(v4_s).max(BASE_GAS);
        r.step_count = len;
        r.flash_token = mrc.root_token;
        r.flash_source = select_flash_source(mrc.root_token, mrc.amount_in, &r.steps[..len], p.prefer_balancer_flash);
        r.amount_in = mrc.amount_in;
        r.expected_gross_profit = mrc.profit_root;
        r.expected_out = mrc.amount_out;
        r.bid_bps = 0;
        r.min_profit = (mrc.profit_root * U256::from(p.slippage_floor_bps) / U256::from(10_000u64)).max(U256::from(1u64));
        r.estimated_gas = est_gas;
        out.route_count += 1;
    }
    evals
}
