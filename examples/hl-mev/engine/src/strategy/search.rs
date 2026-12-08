//! Pre-allocated SearchArena: multi-hop EVM cycles + cross-domain HyperEVM<->HyperCore cycles.
//! plan() performs ZERO heap allocations.

use super::{CandidateCycle, NO_EDGE, SearchArena, StrategyParams};
use super::fast_math::HybridMath;
use super::sizing;
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::U256;
use std::time::Instant;

const INF: f64 = f64::INFINITY;

/// Dynamically detect if a cycle is cross-domain by checking if ANY edge touches
/// a HyperCoreSpot or HyperCorePerp pool.
#[inline]
fn detect_cross_domain(graph: &PoolGraph, edges: &[u16], hop_count: usize) -> bool {
    for i in 0..hop_count {
        let eidx = edges[i] as usize;
        if eidx >= graph.edge_count { continue; }
        let e = &graph.edges[eidx];
        let pool = graph.pool(e.pool_id);
        match pool.data.kind() {
            VenueKind::HyperCoreSpot | VenueKind::HyperCorePerp | VenueKind::Hip2Hyperliquidity | VenueKind::Hip3Perp | VenueKind::Hip4Outcome => return true,
            _ => {}
        }
    }
    false
}

/// Compute a dedup key for a candidate cycle (hash of sorted edge indices).
#[inline]
fn cycle_dedup_key(edges: &[u16; MAX_HOPS], hop_count: usize) -> u64 {
    let mut h = crate::dst::prng::Fnv64::new();
    // Sort edges for canonical form (don't mutate the original — use a local copy)
    let mut sorted = [0u16; MAX_HOPS];
    for i in 0..hop_count { sorted[i] = edges[i]; }
    // Insertion sort (small N, no alloc)
    for i in 1..hop_count {
        let key = sorted[i];
        let mut j = i;
        while j > 0 && sorted[j - 1] > key {
            sorted[j] = sorted[j - 1];
            j -= 1;
        }
        sorted[j] = key;
    }
    for i in 0..hop_count {
        h.write_u64(sorted[i] as u64);
    }
    h.finish()
}

/// Apply a route's trades to the sparse pool overlay so subsequent cycles see
/// post-trade residual liquidity. Zero heap allocations. Available for stacking passes.
#[allow(dead_code)]
#[inline]
fn apply_route_to_overlay(
    graph: &PoolGraph,
    overlay: &mut [Option<PoolEntry>; MAX_POOLS],
    edges: &[u16; MAX_HOPS],
    hop_count: usize,
    amount_in: U256,
) {
    let mut cur_amt = amount_in;
    for hop in 0..hop_count {
        let eid = edges[hop] as usize;
        if eid >= graph.edge_count { break; }
        let edge = graph.edges[eid];
        let pid = edge.pool_id.0 as usize;
        if pid >= MAX_POOLS { break; }

        let mut pool_entry: PoolEntry = if let Some(ref oe) = overlay[pid] {
            *oe
        } else {
            *graph.pool(edge.pool_id)
        };

        let out = crate::venues::quote_pool(&pool_entry.data, edge.zero_for_one, cur_amt);
        if out.is_zero() { break; }

        crate::venues::apply_swap_pool(&mut pool_entry.data, edge.zero_for_one, cur_amt, out);
        overlay[pid] = Some(pool_entry);
        cur_amt = out;
    }
}

/// Plan arbitrage opportunities. Zero heap allocations.
pub fn plan(
    graph: &PoolGraph,
    arena: &mut SearchArena,
    params: &StrategyParams,
    ctx: &BlockContext,
    whype_id: TokenId,
) -> PlanOutput {
    let start = Instant::now();
    arena.reset();

    let mut output = PlanOutput::default();
    if graph.pool_count == 0 || graph.edge_count == 0 {
        output.plan_time_us = start.elapsed().as_micros() as u64;
        return output;
    }

    // 1. Direct 2-hop and 3-hop scans from WHYPE
    scan_direct_cycles(graph, arena, params, whype_id);

    // 2. SPFA negative-cycle detection
    spfa_scan(graph, arena, params, whype_id);

    // 2.5. Compute screen costs and sort candidates (most profitable first)
    for ci in 0..arena.candidates.count.min(MAX_CANDIDATES) {
        let hop_count = arena.candidates.entries[ci].hop_count;
        if hop_count == 0 { continue; }
        let edges = arena.candidates.entries[ci].edges;
        let (active, cost) = HybridMath::screen_cycle_cost(graph, &edges[..hop_count], 1.0e9);
        arena.candidates.entries[ci].cost = if active { cost } else { f64::INFINITY };
    }
    {
        let n = arena.candidates.count.min(MAX_CANDIDATES);
        for i in 1..n {
            let key = arena.candidates.entries[i];
            let mut j = i;
            while j > 0 && arena.candidates.entries[j - 1].cost > key.cost {
                arena.candidates.entries[j] = arena.candidates.entries[j - 1];
                j -= 1;
            }
            arena.candidates.entries[j] = key;
        }
    }

    // 3. Deduplicate candidates using fixed-size dedup table
    let mut dedup_keys = [0u64; MAX_CANDIDATES];
    let mut dedup_count = 0usize;

    // 4. Size, validate, and select best non-overlapping routes
    let mut route_count = 0usize;
    // Track which pools are used by selected routes (for overlap detection)
    let mut used_pools = [false; MAX_POOLS];

    for ci in 0..arena.candidates.count.min(MAX_CANDIDATES) {
        if route_count >= MAX_CYCLES_PER_PLAN { break; }
        let cand = &arena.candidates.entries[ci];
        if cand.hop_count == 0 { continue; }

        // Dedup check
        let key = cycle_dedup_key(&cand.edges, cand.hop_count);
        let mut dup = false;
        for d in 0..dedup_count {
            if dedup_keys[d] == key { dup = true; break; }
        }
        if dup { continue; }
        if dedup_count < MAX_CANDIDATES { dedup_keys[dedup_count] = key; dedup_count += 1; }

        let edges = &cand.edges[..cand.hop_count];

        // Check for pool overlap with already-selected routes
        let mut overlaps = false;
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            let pid = e.pool_id.0 as usize;
            if pid < MAX_POOLS && used_pools[pid] { overlaps = true; break; }
        }
        if overlaps { continue; }

        let (optimal_in, expected_out) = sizing::size_cycle(graph, edges, params, ctx);
        if optimal_in.is_zero() { continue; }

        let profit_wei = expected_out.saturating_sub(optimal_in);
        if profit_wei < U256::from(params.min_profit_wei) { continue; }

        // Dynamically detect cross-domain
        let is_cross_domain = detect_cross_domain(graph, edges, cand.hop_count);
        let gas = sizing::estimate_gas(graph, edges);

        if is_cross_domain {
            // Cross-domain: deduct haircut and PGA, check still profitable
            if params.cross_domain_haircut_bps > 0.0 {
                let net = sizing::net_profit_cross_domain(
                    profit_wei, gas, ctx.base_fee_wei, 0,
                    params.pga_bid_fraction, params.cross_domain_haircut_bps,
                );
                if net <= 0 { continue; }
            }
        } else {
            // EVM-only: check net profit after gas + PGA tip (was missing before)
            let net = sizing::net_profit(
                profit_wei, gas, ctx.base_fee_wei, 0,
                params.pga_bid_fraction,
            );
            if net <= 0 { continue; }
        }

        // Mark pools as used
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            let pid = e.pool_id.0 as usize;
            if pid < MAX_POOLS { used_pools[pid] = true; }
        }

        output.routes[route_count] = PlannedRoute {
            edges: cand.edges,
            hop_count: cand.hop_count,
            amount_in: optimal_in,
            expected_out,
            gas_estimate: sizing::estimate_gas(graph, edges),
            is_cross_domain,
        };
        output.total_profit_wei += profit_wei.to::<u128>() as i128;
        route_count += 1;
    }

    output.route_count = route_count;
    output.plan_time_us = start.elapsed().as_micros() as u64;
    output
}

fn scan_direct_cycles(
    graph: &PoolGraph,
    arena: &mut SearchArena,
    params: &StrategyParams,
    whype: TokenId,
) {
    let wi = whype.0 as usize;
    if wi >= graph.token_count { return; }
    let adj_len0 = graph.adj_len[wi] as usize;

    // 2-hop: WHYPE -> A -> WHYPE
    for a in 0..adj_len0.min(MAX_ADJ_PER_TOKEN) {
        let e0 = graph.adj[wi][a] as usize;
        if e0 >= graph.edge_count { continue; }
        let mid = graph.edges[e0].to_token;
        let mi = mid.0 as usize;
        if mi >= graph.token_count { continue; }

        let adj_len1 = graph.adj_len[mi] as usize;
        for b in 0..adj_len1.min(MAX_ADJ_PER_TOKEN) {
            let e1 = graph.adj[mi][b] as usize;
            if e1 >= graph.edge_count { continue; }
            if graph.edges[e1].to_token != whype { continue; }
            // Same pool check
            if graph.edges[e0].pool_id == graph.edges[e1].pool_id { continue; }

            let edges = [e0 as u16, e1 as u16];
            if HybridMath::screen_cycle(graph, &edges, params.screen_threshold) {
                arena.candidates.push_2hop(edges);
            }
        }
    }

    // 3-hop: WHYPE -> A -> B -> WHYPE
    for a in 0..adj_len0.min(MAX_ADJ_PER_TOKEN) {
        let e0 = graph.adj[wi][a] as usize;
        if e0 >= graph.edge_count { continue; }
        let mid1 = graph.edges[e0].to_token;
        let mi1 = mid1.0 as usize;
        if mi1 >= graph.token_count { continue; }

        let adj_len1 = graph.adj_len[mi1] as usize;
        for b in 0..adj_len1.min(MAX_ADJ_PER_TOKEN) {
            let e1 = graph.adj[mi1][b] as usize;
            if e1 >= graph.edge_count { continue; }
            let mid2 = graph.edges[e1].to_token;
            if mid2 == whype { continue; } // that's a 2-hop
            let mi2 = mid2.0 as usize;
            if mi2 >= graph.token_count { continue; }

            let adj_len2 = graph.adj_len[mi2] as usize;
            for c in 0..adj_len2.min(MAX_ADJ_PER_TOKEN) {
                let e2 = graph.adj[mi2][c] as usize;
                if e2 >= graph.edge_count { continue; }
                if graph.edges[e2].to_token != whype { continue; }
                // No same pool in adjacent hops
                if graph.edges[e0].pool_id == graph.edges[e1].pool_id { continue; }
                if graph.edges[e1].pool_id == graph.edges[e2].pool_id { continue; }

                let edges = [e0 as u16, e1 as u16, e2 as u16];
                if HybridMath::screen_cycle(graph, &edges, params.screen_threshold) {
                    arena.candidates.push_3hop(edges);
                }
            }
        }
    }
}

fn spfa_scan(
    graph: &PoolGraph,
    arena: &mut SearchArena,
    _params: &StrategyParams,
    whype: TokenId,
) {
    let n = graph.token_count;
    if n == 0 { return; }

    // Initialize SPFA from WHYPE
    for i in 0..n {
        arena.dist[i] = INF;
        arena.pred[i] = NO_EDGE;
        arena.in_queue[i] = false;
        arena.relax_count[i] = 0;
    }

    let start = whype.0 as usize;
    if start >= n { return; }

    arena.dist[start] = 0.0;
    arena.in_queue[start] = true;
    arena.queue[0] = start as u16;
    let mut qhead = 0usize;
    let mut qtail = 1usize;

    let max_relax = (n as u16).saturating_add(1);

    while qhead != qtail {
        let u = arena.queue[qhead % MAX_TOKENS] as usize;
        qhead += 1;
        arena.in_queue[u] = false;

        if u >= n { continue; }
        let adj_len = graph.adj_len[u] as usize;
        for a in 0..adj_len.min(MAX_ADJ_PER_TOKEN) {
            let eidx = graph.adj[u][a] as usize;
            if eidx >= graph.edge_count { continue; }
            let e = &graph.edges[eidx];
            if !e.active { continue; }

            let v = e.to_token.0 as usize;
            if v >= n { continue; }

            let new_dist = arena.dist[u] + e.neg_log_rate;
            if new_dist < arena.dist[v] {
                arena.dist[v] = new_dist;
                arena.pred[v] = eidx as u16;

                arena.relax_count[v] += 1;
                if arena.relax_count[v] > max_relax {
                    // Negative cycle detected involving v
                    // Trace back to build cycle
                    let mut path_edges = [0u16; MAX_HOPS];
                    let mut hop = 0usize;
                    let mut cur = v;
                    for _ in 0..MAX_HOPS {
                        let pe = arena.pred[cur];
                        if pe == NO_EDGE || pe as usize >= graph.edge_count { break; }
                        path_edges[hop] = pe;
                        hop += 1;
                        cur = graph.edges[pe as usize].from_token.0 as usize;
                        if cur == v { break; }
                    }
                    if hop >= 2 && cur == v {
                        // Reverse the path
                        for i in 0..hop / 2 {
                            path_edges.swap(i, hop - 1 - i);
                        }
                        let mut entry = CandidateCycle::default();
                        entry.hop_count = hop;
                        for i in 0..hop { entry.edges[i] = path_edges[i]; }
                        entry.is_cross_domain = false; // Will be detected later
                        arena.candidates.push(entry);
                    }
                    continue;
                }

                if !arena.in_queue[v] {
                    arena.in_queue[v] = true;
                    arena.queue[qtail % MAX_TOKENS] = v as u16;
                    qtail += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_cross_domain_works() {
        let mut graph = PoolGraph::new_boxed();
        let w = graph.add_token(alloy_primitives::Address::with_last_byte(1), 18, b"WHYPE");
        let u = graph.add_token(alloy_primitives::Address::with_last_byte(2), 6, b"USDC");

        // Add a UniV2 pool
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(10),
            token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 1000, reserve1: 62000, fee_ppm: 3000 }),
        });

        // Add a HyperCoreSpot pool
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(11),
            token0: w, token1: u,
            data: PoolData::HyperCoreSpot(HyperCoreSpotState::default()),
        });

        // Edge indices: pool0 has edges 0,1; pool1 has edges 2,3
        // Cycle [0, 3] uses UniV2(w->u) + HyperCore(u->w) = cross domain
        assert!(detect_cross_domain(&graph, &[0, 3], 2));
        // Cycle [0, 1] uses only UniV2 = not cross domain
        assert!(!detect_cross_domain(&graph, &[0, 1], 2));
    }
}
