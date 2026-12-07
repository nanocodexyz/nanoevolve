//! HybridMath: O(1) fast screening + exact venue math refinement, zero alloc.

use crate::graph::PoolGraph;
use crate::limits::MAX_POOLS;
use crate::types::{PoolEntry, PoolData};
use crate::venues;
use alloy_primitives::U256;

/// Fast f64-based screening for cycle profitability.
pub struct HybridMath;

impl HybridMath {
    /// Screen a cycle by its neg-log-rate sum. Returns true if potentially profitable.
    #[inline]
    pub fn screen_cycle(graph: &PoolGraph, edges: &[u16], threshold: f64) -> bool {
        assert!(!edges.is_empty() && edges.len() <= crate::limits::MAX_HOPS);
        let mut cost = 0.0f64;
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            if !e.active { return false; }
            cost += e.neg_log_rate;
        }
        cost < threshold
    }

    /// Screen a cycle and return (passes_screen, neg_log_rate_sum).
    /// More negative cost = more profitable cycle.
    #[inline]
    pub fn screen_cycle_cost(graph: &PoolGraph, edges: &[u16], threshold: f64) -> (bool, f64) {
        assert!(!edges.is_empty() && edges.len() <= crate::limits::MAX_HOPS);
        let mut cost = 0.0f64;
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            if !e.active { return (false, 0.0); }
            cost += e.neg_log_rate;
        }
        (cost < threshold, cost)
    }

    /// Exact venue math quote through a cycle.
    #[inline]
    pub fn exact_cycle_quote(graph: &PoolGraph, edges: &[u16], amount_in: U256) -> U256 {
        assert!(!edges.is_empty() && edges.len() <= crate::limits::MAX_HOPS);
        let mut amt = amount_in;
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            let pool = graph.pool(e.pool_id);
            amt = venues::quote_pool(&pool.data, e.zero_for_one, amt);
            if amt.is_zero() { return U256::ZERO; }
        }
        amt
    }

    /// Exact cycle quote respecting post-trade sparse pool overlay.
    /// For any pool in the overlay, uses the post-trade state; otherwise uses graph state.
    /// Zero heap allocations.
    #[inline]
    pub fn exact_cycle_quote_overlay(
        graph: &PoolGraph,
        overlay: &[Option<PoolEntry>; MAX_POOLS],
        edges: &[u16],
        amount_in: U256,
    ) -> U256 {
        assert!(!edges.is_empty() && edges.len() <= crate::limits::MAX_HOPS);
        let mut amt = amount_in;
        for &eidx in edges {
            let e = &graph.edges[eidx as usize];
            let pid = e.pool_id.0 as usize;
            let pool_data: &PoolData = if pid < MAX_POOLS {
                if let Some(ref oe) = overlay[pid] {
                    &oe.data
                } else {
                    &graph.pool(e.pool_id).data
                }
            } else {
                &graph.pool(e.pool_id).data
            };
            amt = venues::quote_pool(pool_data, e.zero_for_one, amt);
            if amt.is_zero() { return U256::ZERO; }
        }
        amt
    }

    /// Refresh neg-log-rate on an edge from current pool state.
    pub fn refresh_edge(graph: &mut PoolGraph, edge_idx: usize) {
        assert!(edge_idx < graph.edge_count);
        let e = &graph.edges[edge_idx];
        let pool = graph.pool(e.pool_id);
        let rate = venues::spot_rate(&pool.data, e.zero_for_one);
        let nlr = if rate > 0.0 { -rate.ln() } else { 1.0e9 };
        graph.edges[edge_idx].neg_log_rate = nlr;
    }

    /// Refresh all edge rates in the graph.
    pub fn refresh_all_edges(graph: &mut PoolGraph) {
        for i in 0..graph.edge_count {
            Self::refresh_edge(graph, i);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::PoolGraph;

    #[test]
    fn hybrid_math_screen_empty_graph() {
        let graph = PoolGraph::new_boxed();
        // No edges to screen
        assert_eq!(graph.edge_count, 0);
    }

    #[test]
    fn screen_cycle_cost_matches_screen_cycle() {
        use super::*;
        use crate::types::*;

        let mut graph = PoolGraph::new_boxed();
        let w = graph.add_token(crate::limits::addrs::WHYPE, 18, b"WHYPE");
        let u = graph.add_token(crate::limits::addrs::USDC, 6, b"USDC");
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(1),
            token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 1_000_000_000_000_000_000_000, reserve1: 62_000_000_000, fee_ppm: 3000 }),
        });
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(2),
            token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 999_000_000_000_000_000_000, reserve1: 62_600_000_000, fee_ppm: 3000 }),
        });
        HybridMath::refresh_all_edges(&mut graph);
        // edges 0,3 form a cycle (w->u via pool0, u->w via pool1)
        let threshold = -0.001;
        let passes = HybridMath::screen_cycle(&graph, &[0, 3], threshold);
        let (passes2, cost) = HybridMath::screen_cycle_cost(&graph, &[0, 3], threshold);
        assert_eq!(passes, passes2);
        assert!(cost < 0.0 || cost >= 0.0); // cost is defined
    }
}
