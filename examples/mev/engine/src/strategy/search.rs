//! Whole-graph planner: SPFA gate, direct 2/3-hop scans, touched-edge scan, hop-layered Bellman-Ford,
//! potential-guided beam, sized multi-cycle stacking on a sparse overlay, and route/bid assembly.
//!
//! `plan()` performs ZERO heap allocations: all scratch is in the caller's [`SearchArena`] and every loop
//! is bounded by a constant from [`crate::limits`].

use super::sizing::{BASE_GAS, optimal_bid_bps, pool_state, simulate_cycle, size_cycle, step_gas};
use super::{
    CAND_DEAD, CAND_FRESH, CAND_SIZED, CAND_USED, CandidateCycle, DEAD_EDGE_COST, MAX_BEAM_WIDTH, MAX_RESIZES_CAP,
    NO_EDGE, SearchArena, SelectedCycle, StrategyParams, VenueMath,
};
use crate::graph::{Edge, PoolGraph};
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;
use std::time::Instant;

const INF: f64 = f64::INFINITY;
/// A node relaxed more often than this during the gate is treated as "negative cycle suspected".
const SPFA_RELAX_CAP: u16 = (MAX_BELLMAN_ITERS * 4) as u16;
const SPFA_EPS: f64 = 1.0e-9;
/// Candidates that touch a pool changed this block are ranked ahead of equal-cost ones.
const TOUCHED_BONUS: f64 = 1.0e-3;
/// Hard bound on stacking-loop iterations (>= candidates + resizes + accepts).
/// Upper bound on search+stack passes inside one `plan()`.
const MAX_PASSES: usize = 4;
/// Stacking progress carried across passes.
struct StackState {
    applied: usize,
    steps_used: usize,
    resizes_left: usize,
    max_cycles: usize,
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
    let mut amt = amount_in;
    for &ei in edges {
        let e = &graph.edges[ei as usize];
        amt = math.quote(pool_state(graph, overlay, e.pool_id), e, amt);
        if amt.is_zero() { return U256::ZERO; }
    }
    amt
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
) -> bool {
    let n = edges.len();
    if n < 2 || n > MAX_HOPS {
        return false;
    }
    let mut cost = 0.0f64;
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
        cost += eff[ei as usize];
        sig = fnv(sig, ei);
        cur = e.to_token;
    }
    if !(cost < -thr) {
        return false;
    }
    // Probe-quote at 0.02, 0.5, and 5.0 WETH (zero alloc, ~200ns) to reject dust/broken cycles
    // and rank candidates by actual realizable ETH profit instead of infinitesimal spot spread!
    let p1 = U256::from(50_000_000_000_000_000u128);
    let p2 = U256::from(2_000_000_000_000_000_000u128);
    let g1 = probe_cycle_ro(graph, overlay, math, edges, p1).saturating_sub(p1);
    let g2 = if !g1.is_zero() { probe_cycle_ro(graph, overlay, math, edges, p2).saturating_sub(p2) } else { U256::ZERO };
    // Deep-liquidity probe: large mispricings only show their size at 50 WETH.
    let p3 = U256::from(50_000_000_000_000_000_000u128);
    let g3 = if !g2.is_zero() { probe_cycle_ro(graph, overlay, math, edges, p3).saturating_sub(p3) } else { U256::ZERO };
    let best_probe = g1.max(g2).max(g3);
    let rank_cost = if !best_probe.is_zero() {
        -(super::fast_math::u256_to_f64(best_probe) / 1e18)
    } else {
        // Tiny sub-0.02 ETH cycle: probe 0.001 WETH so small synthetic/low-cap tests still pass.
        let p0 = U256::from(1_000_000_000_000_000u128);
        let g0 = probe_cycle_ro(graph, overlay, math, edges, p0).saturating_sub(p0);
        if g0.is_zero() { return false; }
        -(super::fast_math::u256_to_f64(g0) / 1e18)
    };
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
    arena_cands.insert(cand)
}

pub fn plan<M: VenueMath>(
    graph: &PoolGraph,
    ctx: &PlanContext,
    params: &StrategyParams,
    math: &M,
    arena: &mut SearchArena,
) -> PlanOutput {
    let t0 = Instant::now();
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

    if let Some(weth) = graph.find_token(crate::limits::addrs::WETH) {
        let mut st = StackState {
            applied: 0,
            steps_used: 0,
            resizes_left: p.max_resizes as usize,
            max_cycles: p.max_cycles_per_tx as usize,
        };
        let mut evaluated = 0u32;
        for e in 0..graph.edge_count {
            arena.eff[e] = graph.edges[e].neg_log_rate;
        }
        // Multi-pass: after each stacking pass the touched pools are re-priced on the overlay and the
        // whole search runs again, so cycles that only exist (or only remain) post-trade are packed too.
        for pass in 0..MAX_PASSES {
            let had_touched = ctx.touched_count > 0;
            arena.cands.reset(p.max_candidates as usize);
            if pass > 0 {
                reprice_dirty_edges(graph, math, arena);
                for i in 0..arena.dirty_count {
                    arena.touched_mark[arena.dirty_pools[i].0 as usize] = true;
                }
            }
            search_candidates(graph, math, &p, arena, weth, had_touched || pass > 0);
            if pass > 0 {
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
            let before = arena.selected_count;
            evaluated += stack_cycles(graph, ctx, &p, math, arena, &mut st);
            if arena.selected_count == before
                || st.applied >= st.max_cycles
                || st.steps_used + 2 > MAX_STEPS_PER_TX
                || st.resizes_left == 0
            {
                break;
            }
        }
        out.cycles_evaluated = evaluated;
        if arena.selected_count > 0 {
            assemble_route(graph, ctx, &p, arena, &mut out);
        }
    }

    // Reset scratch touched by this call: O(touched) + O(dirty).
    for i in 0..ctx.touched_count {
        arena.touched_mark[ctx.touched_pools[i].0 as usize] = false;
    }
    arena.reset_overlay();
    out.plan_us = t0.elapsed().as_micros() as u64;
    out
}

/// Re-price every edge of an overlay-dirty pool from its post-trade state into `arena.eff`.
fn reprice_dirty_edges<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena) {
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        if let Some(pool) = &arena.overlay[e.pool_id.0 as usize] {
            arena.eff[i] = if pool.active && e.active { math.spot_neg_log_rate(pool, e) } else { 1.0e9 };
        }
    }
}

/// Fill `arena.cands` using all enabled strategies. Returns nothing: candidates live in the arena.
fn search_candidates<M: VenueMath>(graph: &PoolGraph, math: &M, p: &StrategyParams, arena: &mut SearchArena, weth: TokenId, has_touched: bool) {
    let tc = graph.token_count;
    let thr = p.min_neg_log_threshold;
    let maxh = p.max_hops as usize;
    assert!((weth.0 as usize) < tc);
    prepare_weth_maps(graph, arena, weth);

    if p.spfa_gate && spfa_converged(graph, arena) {
        // No negative cycle anywhere in the graph: nothing is profitable even at the margin.
        return;
    }
    if p.enable_direct {
        direct_scan(graph, math, arena, weth, thr, maxh);
    }
    let need_bk = (p.enable_beam || has_touched) && maxh >= 3;
    if need_bk {
        backward_potentials(graph, arena, weth, maxh);
    }
    if has_touched {
        touched_scan(graph, math, arena, weth, thr, maxh);
    }
    if p.enable_bellman {
        layered_bellman_ford(graph, math, arena, weth, thr, maxh);
    }
    if p.enable_beam && maxh >= 3 {
        beam_search(graph, math, arena, weth, thr, maxh, p.beam_width as usize);
    }
}

/// One pass over all edges: best direct WETH->token edge (fwd1) and the two best token->WETH edges
/// over distinct pools (back1/back2).
fn prepare_weth_maps(graph: &PoolGraph, arena: &mut SearchArena, weth: TokenId) {
    let tc = graph.token_count;
    for t in 0..tc {
        arena.fwd1[t] = NO_EDGE;
        arena.back1[t] = NO_EDGE;
        arena.back2[t] = NO_EDGE;
    }
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        let ec = arena.eff[i];
        if !usable(e, ec) {
            continue;
        }
        if e.from_token == weth && e.to_token != weth {
            let cur = arena.fwd1[e.to_token.0 as usize];
            if cur == NO_EDGE || ec < arena.eff[cur as usize] {
                arena.fwd1[e.to_token.0 as usize] = i as u16;
            }
        } else if e.to_token == weth && e.from_token != weth {
            let t = e.from_token.0 as usize;
            let b1 = arena.back1[t];
            if b1 == NO_EDGE || ec < arena.eff[b1 as usize] {
                if b1 != NO_EDGE && graph.edges[b1 as usize].pool_id != e.pool_id {
                    arena.back2[t] = b1;
                }
                arena.back1[t] = i as u16;
            } else if graph.edges[b1 as usize].pool_id != e.pool_id {
                let b2 = arena.back2[t];
                if b2 == NO_EDGE || ec < arena.eff[b2 as usize] {
                    arena.back2[t] = i as u16;
                }
            }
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
        arena.parent_edge[t] = NO_EDGE;
        arena.parent_tok[t] = u16::MAX;
        arena.in_queue[t] = true;
        arena.relax_count[t] = 0;
        arena.queue[t] = t as u16;
    }
    let (mut head, mut tail, mut qlen) = (0usize, tc % qcap, tc);
    let budget = MAX_BELLMAN_ITERS * graph.edge_count.max(1) * 2;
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
                arena.parent_edge[v] = ei;
                arena.parent_tok[v] = u as u16;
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
fn direct_scan<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize) {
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
                    consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &[e1i, e2i], thr);
                }
                continue;
            }
            if maxh < 3 {
                continue;
            }
            let b = e2.to_token.0 as usize;
            for be in [arena.back1[b], arena.back2[b]] {
                if be == NO_EDGE {
                    continue;
                }
                let e3 = &graph.edges[be as usize];
                if e3.pool_id == e1.pool_id || e3.pool_id == e2.pool_id {
                    continue;
                }
                if c2 + arena.eff[be as usize] < -thr {
                    consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &[e1i, e2i, be], thr);
                }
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

/// Cycles through edges of pools touched this block: WETH -> u -(touched)-> v -> ... -> WETH, using the
/// best single WETH->u edge and the backward-potential path from v.
fn touched_scan<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize) {
    let mut tmp = [0u16; MAX_HOPS];
    for i in 0..graph.edge_count {
        let e = &graph.edges[i];
        if !usable(e, arena.eff[i]) || !arena.touched_mark[e.pool_id.0 as usize] {
            continue;
        }
        let mut n = 0usize;
        if e.from_token != weth {
            let f = arena.fwd1[e.from_token.0 as usize];
            if f == NO_EDGE {
                continue;
            }
            tmp[n] = f;
            n += 1;
        }
        tmp[n] = i as u16;
        n += 1;
        let mut t = e.to_token;
        let mut ok = true;
        for _ in 0..MAX_HOPS {
            if t == weth {
                break;
            }
            let be = arena.bk_edge[t.0 as usize];
            if be == NO_EDGE || n >= maxh {
                ok = false;
                break;
            }
            tmp[n] = be;
            n += 1;
            t = graph.edges[be as usize].to_token;
        }
        if ok && t == weth {
            consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..n], thr);
        }
    }
}

/// Hop-layered Bellman-Ford from WETH: exact cheapest k-hop walk to every token for k <= maxh, and
/// every edge back into WETH is closed against the layer before it (diverse candidates per layer).
fn layered_bellman_ford<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize) {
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
        for t in 0..tc {
            arena.layer_dist[k][t] = INF;
            arena.layer_edge[k][t] = NO_EDGE;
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
                let ec = arena.eff[ei as usize];
                if !usable(e, ec) {
                    continue;
                }
                let nd = d + ec;
                let v = e.to_token.0 as usize;
                if v == w {
                    if k >= 2 && nd < -thr && arena.cands.accepts(nd) {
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
                            consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..k], thr);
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

/// Beam search from WETH ranked by (cost so far + backward potential of the frontier token); nodes that
/// cannot possibly close below the threshold are pruned, so the beam only follows promising chains.
fn beam_search<M: VenueMath>(graph: &PoolGraph, math: &M, arena: &mut SearchArena, weth: TokenId, thr: f64, maxh: usize, width: usize) {
    assert!((1..=MAX_BEAM_WIDTH).contains(&width));
    let mut cur_len = 1usize;
    arena.beam_cur[0] = super::BeamNode::EMPTY;
    arena.beam_cur[0].tok = weth.0;
    let mut tmp = [0u16; MAX_HOPS];
    for depth in 0..maxh {
        let mut next_len = 0usize;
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
                    if nlen >= 1 && nc < -thr && arena.cands.accepts(nc) {
                        tmp[..nlen].copy_from_slice(&node.edges[..nlen]);
                        tmp[nlen] = ei;
                        consider(graph, math, &mut arena.cands, &arena.touched_mark, &arena.overlay, &arena.eff, weth, &tmp[..nlen + 1], thr);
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
                // simple-path check against the node's chain
                let mut dup = false;
                for q in 0..nlen {
                    let pe = &graph.edges[node.edges[q] as usize];
                    if pe.to_token == v || pe.pool_id == e.pool_id {
                        dup = true;
                    }
                }
                if dup {
                    continue;
                }
                if next_len == width && score >= arena.beam_next[next_len - 1].score {
                    continue;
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
    arena: &mut SearchArena,
    st: &mut StackState,
) -> u32 {
    let n = arena.cands.len;
    assert!(n >= 1 && n <= MAX_CANDIDATES);
    let gas_price = ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei);
    let min_in = U256::from(p.min_trade_wei);
    let max_in = ctx.max_flash_weth;
    if max_in < min_in {
        return 0;
    }

    // Rank: lowest cost first, touched cycles ahead of equal-cost ones; partial selection of top-K.
    let k = (p.size_top_k as usize).min(n);
    for i in 0..n {
        arena.order[i] = i as u16;
        arena.cands.items[i].state = CAND_DEAD;
    }
    for r in 0..k {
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

    let mut evaluated = 0u32;
    let mult = p.min_profit_gas_mult;
    // Fresh sizing of the top-K on clean state.
    for r in 0..k {
        let ci = arena.order[r] as usize;
        let len = arena.cands.items[ci].len as usize;
        let mut gas = 0u32;
        for q in 0..len {
            let e = &graph.edges[arena.cands.items[ci].edges[q] as usize];
            gas += step_gas(graph.pool(e.pool_id).kind);
        }
        let edges = arena.cands.items[ci].edges;
        let sized = size_cycle(graph, &arena.overlay, math, &edges[..len], min_in, max_in, p);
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
    for _iter in 0..STACK_ITER_CAP {
        if applied >= max_cycles {
            break;
        }
        // best live candidate by cached net profit
        let mut best: Option<usize> = None;
        let mut best_net = 0i128;
        for i in 0..n {
            let c = &arena.cands.items[i];
            if c.state == CAND_SIZED && c.net > best_net {
                best_net = c.net;
                best = Some(i);
            }
        }
        let Some(bi) = best else { break };
        let len = arena.cands.items[bi].len as usize;
        let edges = arena.cands.items[bi].edges;
        if steps_used + len > MAX_STEPS_PER_TX {
            arena.cands.items[bi].state = CAND_DEAD;
            continue;
        }
        // stale if it shares a pool already moved by an earlier cycle and was not re-sized since
        let mut shares = false;
        for q in 0..len {
            if arena.overlay[graph.edges[edges[q] as usize].pool_id.0 as usize].is_some() {
                shares = true;
            }
        }
        if shares && arena.cands.items[bi].sized_epoch as usize != applied {
            if resizes_left == 0 {
                arena.cands.items[bi].state = CAND_DEAD;
                continue;
            }
            resizes_left -= 1;
            evaluated += 1;
            let sized = size_cycle(graph, &arena.overlay, math, &edges[..len], min_in, max_in, p);
            let gas_cost = (arena.cands.items[bi].gas as u128).saturating_mul(gas_price) as f64 * mult;
            let c = &mut arena.cands.items[bi];
            c.sized_epoch = applied as u16;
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
        // The first cycle must also pay for the flash-loan wrapper gas.
        if applied == 0 {
            let wrapper = (BASE_GAS as u128).saturating_mul(gas_price) as f64 * mult;
            if (best_net as f64) <= wrapper {
                break;
            }
        }
        // accept: apply to overlay (O(hops), zero alloc) and record
        let amount_in = arena.cands.items[bi].amount_in;
        let mut amt = amount_in;
        for q in 0..len {
            let e = graph.edges[edges[q] as usize];
            let pid = e.pool_id.0 as usize;
            let outq = math.quote(pool_state(graph, &arena.overlay, e.pool_id), &e, amt);
            if arena.overlay[pid].is_none() {
                assert!(arena.dirty_count < MAX_STEPS_PER_TX);
                arena.overlay[pid] = Some(*graph.pool(e.pool_id));
                arena.dirty_pools[arena.dirty_count] = e.pool_id;
                arena.dirty_count += 1;
            }
            if let Some(slot) = arena.overlay[pid].as_mut() {
                math.apply(slot, &e, amt, outq);
            }
            amt = outq;
        }
        if amt <= amount_in {
            arena.cands.items[bi].state = CAND_DEAD;
            continue;
        }
        let si = arena.selected_count;
        assert!(si < MAX_CYCLES_PER_PLAN);
        arena.selected[si] = SelectedCycle { len: len as u8, edges, amount_in, amount_out: amt };
        arena.selected_count += 1;
        arena.cands.items[bi].state = CAND_USED;
        applied += 1;
        steps_used += len;
    }
    st.applied = applied;
    st.steps_used = steps_used;
    st.resizes_left = resizes_left;
    let _ = (simulate_cycle::<M>, BASE_GAS);
    evaluated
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
        PoolData::UniV3(v) => {
            s.fee = v.fee_ppm;
            s.tick_spacing = v.tick_spacing;
        }
        PoolData::UniV4(v) => {
            s.fee = v.fee_ppm;
            s.tick_spacing = v.tick_spacing;
            s.pool_id = v.pool_id;
            s.hooks = v.hooks;
            s.flags = if v.currency0_is_eth { 4 } else { 0 };
        }
        PoolData::CurveStable(v) => s.flags = v.flags,
        PoolData::CurveCrypto(v) => s.flags = v.flags,
        PoolData::BalancerV2(v) => s.pool_id = v.pool_id,
        PoolData::Erc4626(_) => {}
    }
    s
}

/// Turn the stacked cycles into one flash-loan route with the EV-optimal bid share.
fn assemble_route(graph: &PoolGraph, ctx: &PlanContext, p: &StrategyParams, arena: &SearchArena, out: &mut PlanOutput) {
    let cycles = arena.selected_count;
    assert!((1..=MAX_CYCLES_PER_PLAN).contains(&cycles));
    let route = &mut out.routes[0];
    let mut steps = 0usize;
    let mut flash = U256::ZERO;
    let mut gross = U256::ZERO;
    let mut gas = BASE_GAS;
    let mut uses_balancer = false;
    for ci in 0..cycles {
        let c = &arena.selected[ci];
        flash = flash.max(c.amount_in);
        gross += c.amount_out - c.amount_in;
        for q in 0..c.len as usize {
            assert!(steps < MAX_STEPS_PER_TX);
            let e = &graph.edges[c.edges[q] as usize];
            // Several cycles start from the executor's held balance: tag each sub-cycle's first leg.
            let ovr = if q == 0 && cycles > 1 { c.amount_in } else { U256::ZERO };
            let kind = graph.pool(e.pool_id).kind;
            uses_balancer |= kind == VenueKind::BalancerV2;
            gas += step_gas(kind) as u64;
            route.steps[steps] = build_step(graph, e, ovr);
            steps += 1;
        }
    }
    flash = flash.min(ctx.max_flash_weth);
    let gas_cost = (gas as u128).saturating_mul(ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei));
    let gross_f = super::fast_math::u256_to_f64(gross);
    let bid = optimal_bid_bps(gross_f, gas_cost as f64, p);
    let ev = super::sizing::p_land(bid as f64, p) * (gross_f * (1.0 - bid as f64 / 10_000.0) - gas_cost as f64);
    if !(ev > 0.0) {
        return; // not worth landing at any admissible bid
    }
    route.step_count = steps;
    route.flash_source = if p.prefer_balancer_flash && !uses_balancer { FlashSource::BalancerV2 } else { FlashSource::MorphoBlue };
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
            let mut uses_bal = false;
            let r = &mut out.routes[out.route_count];
            *r = PlannedRoute::default();
            for q in 0..c.len as usize {
                let e = &graph.edges[c.edges[q] as usize];
                let kind = graph.pool(e.pool_id).kind;
                uses_bal |= kind == VenueKind::BalancerV2;
                g_single += step_gas(kind) as u64;
                r.steps[q] = build_step(graph, e, U256::ZERO);
            }
            let g_cost = (g_single as u128).saturating_mul(ctx.base_fee_wei.saturating_add(ctx.priority_fee_wei));
            let gr = c.amount_out.saturating_sub(c.amount_in);
            let gr_f = super::fast_math::u256_to_f64(gr);
            let b = optimal_bid_bps(gr_f, g_cost as f64, p);
            r.step_count = c.len as usize;
            r.flash_source = if p.prefer_balancer_flash && !uses_bal { FlashSource::BalancerV2 } else { FlashSource::MorphoBlue };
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
