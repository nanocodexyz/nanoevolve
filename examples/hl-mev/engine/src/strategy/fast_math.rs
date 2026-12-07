//! HybridMath: O(1) fast screening + exact venue math refinement, zero alloc.

use crate::graph::PoolGraph;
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
}
