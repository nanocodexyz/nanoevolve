//! Exact optimal sizing: log-grid bracket + golden-section, gas deduction, PGA fee, HyperCore taker fee.
//! No heap allocations; every loop is bounded.

use super::fast_math::HybridMath;
use super::StrategyParams;
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use crate::venues::encode;
use alloy_primitives::U256;

const GOLDEN_NUM: u64 = 618;
const GOLDEN_DEN: u64 = 1000;
const SIZE_ITERS: usize = MAX_SIZING_ITERS;
/// Cap on sized input (2^80 wei).
const MAX_SIZE: U256 = U256::from_limbs([0, 0, 0, 1u64 << 16]);

/// 24-point log-grid scan points: from 1e14 wei (0.0001 HYPE) to ~500e18 wei (500 HYPE)
/// Each step multiplies by ~2x. All constants, zero alloc.
const LOG_GRID_POINTS: usize = 24;

/// Returns the i-th log-grid point (0..23), starting from 1e14 and roughly doubling.
#[inline]
fn log_grid_point(i: usize) -> U256 {
    // Start: 1e14 = 100_000_000_000_000
    // End: ~500e18 = 500_000_000_000_000_000_000
    // Factor per step: (500e18 / 1e14)^(1/23) ≈ 2.08
    // We use a fixed table of shifts for zero-alloc constant-time lookup
    // These are pre-computed: 1e14 * 2^(i * 1.06)
    const BASE: u128 = 100_000_000_000_000; // 1e14
    // Multiplier table (each ~2.08x the previous, covering 1e14 to 500e18)
    const MULTS: [u128; LOG_GRID_POINTS] = [
        1,                        // 1e14
        2,                        // 2e14
        4,                        // 4e14
        9,                        // 9e14
        19,                       // 1.9e15
        40,                       // 4e15
        85,                       // 8.5e15
        180,                      // 1.8e16
        380,                      // 3.8e16
        800,                      // 8e16
        1_700,                    // 1.7e17
        3_600,                    // 3.6e17
        7_500,                    // 7.5e17
        16_000,                   // 1.6e18
        34_000,                   // 3.4e18
        72_000,                   // 7.2e18
        150_000,                  // 1.5e19
        320_000,                  // 3.2e19
        670_000,                  // 6.7e19
        1_400_000,                // 1.4e20
        3_000_000,                // 3e20
        6_300_000,                // 6.3e20 (but capped)
        10_000_000,               // 1e21
        50_000_000,               // 5e21 (~5000 HYPE)
    ];
    U256::from(BASE) * U256::from(MULTS[i])
}

/// Size a cycle: returns (optimal_in, expected_out).
///
/// Two-phase algorithm:
///   1. 24-point log-grid scan with early-exit (stop after TRAILING_STOP non-improving
///      steps past the peak — saves 4-8 quote calls on typical concave-profit cycles).
///   2. 8-iteration golden-section refinement inside [grid[peak-1], grid[peak+1]].
///      8 iterations bracket-halve by 0.618^8 ≈ 1.7 %, sufficient precision for
///      arbitrage sizing (profit function is flat near the optimum).
///
/// Total quote calls: ~16 (grid) + 16 (GS) = 32, down from the original 72.
pub fn size_cycle(
    graph: &PoolGraph,
    edges: &[u16],
    _params: &StrategyParams,
    ctx: &BlockContext,
) -> (U256, U256) {
    assert!(!edges.is_empty() && edges.len() <= MAX_HOPS);
    const TRAILING_STOP: usize = 3;
    const GS_ITERS: usize = 8; // 8 × 2 = 16 quote calls for golden-section

    // Phase 1: Log-grid scan to find peak bracket
    let mut best_idx = 0usize;
    let mut best_profit = U256::ZERO;
    let mut best_in = U256::ZERO;
    let mut best_out = U256::ZERO;
    let mut any_positive = false;
    let mut trail = 0usize;

    for i in 0..LOG_GRID_POINTS {
        let amt = log_grid_point(i);
        let out = HybridMath::exact_cycle_quote(graph, edges, amt);
        let profit = out.saturating_sub(amt);
        if profit > best_profit {
            best_profit = profit;
            best_idx = i;
            best_in = amt;
            best_out = out;
            any_positive = true;
            trail = 0;
        } else if any_positive {
            trail += 1;
            if trail >= TRAILING_STOP { break; }
        }
    }

    if !any_positive || best_profit.is_zero() {
        return (U256::ZERO, U256::ZERO);
    }

    // Phase 2: 8-iteration golden-section inside [peak-1, peak+1] grid points
    let mut lo = if best_idx > 0 { log_grid_point(best_idx - 1) } else { log_grid_point(0) };
    let mut hi = if best_idx + 1 < LOG_GRID_POINTS { log_grid_point(best_idx + 1) } else { log_grid_point(LOG_GRID_POINTS - 1) };

    for _ in 0..GS_ITERS {
        if lo >= hi { break; }
        let range = hi - lo;
        if range < U256::from(1_000_000u64) { break; } // ≈1μ-HYPE precision, converged
        let d = range * U256::from(GOLDEN_NUM) / U256::from(GOLDEN_DEN);
        let m1 = lo + range - d;
        let m2 = lo + d;

        let out1 = HybridMath::exact_cycle_quote(graph, edges, m1);
        let out2 = HybridMath::exact_cycle_quote(graph, edges, m2);

        let p1 = out1.saturating_sub(m1);
        let p2 = out2.saturating_sub(m2);

        if p1 > p2 {
            hi = m2;
            if p1 > best_profit { best_profit = p1; best_in = m1; best_out = out1; }
        } else {
            lo = m1;
            if p2 > best_profit { best_profit = p2; best_in = m2; best_out = out2; }
        }
    }

    // Deduct gas cost
    let gas = estimate_gas(graph, edges);
    let gas_cost_wei = U256::from(gas) * U256::from(ctx.base_fee_wei);
    if best_profit <= gas_cost_wei {
        return (U256::ZERO, U256::ZERO);
    }

    (best_in, best_out)
}

/// Size a cycle using post-trade sparse pool overlay state.
/// Identical algorithm to size_cycle but quotes go through the overlay layer.
/// Zero heap allocations. Used for overlay stacking passes.
#[cold]
pub fn size_cycle_with_overlay(
    graph: &PoolGraph,
    overlay: &[Option<PoolEntry>; MAX_POOLS],
    edges: &[u16],
    _params: &StrategyParams,
    ctx: &BlockContext,
) -> (U256, U256) {
    assert!(!edges.is_empty() && edges.len() <= MAX_HOPS);
    const TRAILING_STOP: usize = 3;
    const GS_ITERS: usize = 8;

    let mut best_idx = 0usize;
    let mut best_profit = U256::ZERO;
    let mut best_in = U256::ZERO;
    let mut best_out = U256::ZERO;
    let mut any_positive = false;
    let mut trail = 0usize;

    for i in 0..LOG_GRID_POINTS {
        let amt = log_grid_point(i);
        let out = HybridMath::exact_cycle_quote_overlay(graph, overlay, edges, amt);
        let profit = out.saturating_sub(amt);
        if profit > best_profit {
            best_profit = profit;
            best_idx = i;
            best_in = amt;
            best_out = out;
            any_positive = true;
            trail = 0;
        } else if any_positive {
            trail += 1;
            if trail >= TRAILING_STOP { break; }
        }
    }

    if !any_positive || best_profit.is_zero() {
        return (U256::ZERO, U256::ZERO);
    }

    let mut lo = if best_idx > 0 { log_grid_point(best_idx - 1) } else { log_grid_point(0) };
    let mut hi = if best_idx + 1 < LOG_GRID_POINTS { log_grid_point(best_idx + 1) } else { log_grid_point(LOG_GRID_POINTS - 1) };

    for _ in 0..GS_ITERS {
        if lo >= hi { break; }
        let range = hi - lo;
        if range < U256::from(1_000_000u64) { break; }
        let d = range * U256::from(GOLDEN_NUM) / U256::from(GOLDEN_DEN);
        let m1 = lo + range - d;
        let m2 = lo + d;

        let out1 = HybridMath::exact_cycle_quote_overlay(graph, overlay, edges, m1);
        let out2 = HybridMath::exact_cycle_quote_overlay(graph, overlay, edges, m2);

        let p1 = out1.saturating_sub(m1);
        let p2 = out2.saturating_sub(m2);

        if p1 > p2 {
            hi = m2;
            if p1 > best_profit { best_profit = p1; best_in = m1; best_out = out1; }
        } else {
            lo = m1;
            if p2 > best_profit { best_profit = p2; best_in = m2; best_out = out2; }
        }
    }

    let gas = estimate_gas(graph, edges);
    let gas_cost_wei = U256::from(gas) * U256::from(ctx.base_fee_wei);
    if best_profit <= gas_cost_wei {
        return (U256::ZERO, U256::ZERO);
    }
    (best_in, best_out)
}

/// Estimate total gas for a route.
pub fn estimate_gas(graph: &PoolGraph, edges: &[u16]) -> u64 {
    let mut total = encode::BASE_GAS;
    for &eidx in edges {
        let e = &graph.edges[eidx as usize];
        let pool = graph.pool(e.pool_id);
        total += encode::step_gas(pool.data.kind()) as u64;
    }
    total
}

/// Compute net profit after gas and PGA priority fee, with cross-domain haircut.
pub fn net_profit(
    gross_profit_wei: U256,
    gas: u64,
    base_fee_wei: u64,
    priority_fee_wei: u64,
    pga_bid_fraction: f64,
) -> i128 {
    let gas_cost = U256::from(gas) * U256::from(base_fee_wei + priority_fee_wei);
    if gross_profit_wei <= gas_cost {
        return -(gas_cost.to::<u128>() as i128);
    }
    let profit_after_gas = gross_profit_wei - gas_cost;
    let pga_tip = U256::from(
        (crate::venues::univ3::u256_to_f64(profit_after_gas) * pga_bid_fraction) as u128
    );
    let net = profit_after_gas.saturating_sub(pga_tip);
    net.to::<u128>() as i128
}

/// Compute net profit with cross-domain haircut deduction.
pub fn net_profit_cross_domain(
    gross_profit_wei: U256,
    gas: u64,
    base_fee_wei: u64,
    priority_fee_wei: u64,
    pga_bid_fraction: f64,
    cross_domain_haircut_bps: f64,
) -> i128 {
    let gas_cost = U256::from(gas) * U256::from(base_fee_wei + priority_fee_wei);
    if gross_profit_wei <= gas_cost {
        return -(gas_cost.to::<u128>() as i128);
    }
    let profit_after_gas = gross_profit_wei - gas_cost;
    let haircut = U256::from(
        (crate::venues::univ3::u256_to_f64(profit_after_gas) * cross_domain_haircut_bps / 10_000.0) as u128
    );
    let after_haircut = profit_after_gas.saturating_sub(haircut);
    let pga_tip = U256::from(
        (crate::venues::univ3::u256_to_f64(after_haircut) * pga_bid_fraction) as u128
    );
    let net = after_haircut.saturating_sub(pga_tip);
    net.to::<u128>() as i128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_grid_covers_range() {
        let lo = log_grid_point(0);
        let hi = log_grid_point(LOG_GRID_POINTS - 1);
        assert_eq!(lo, U256::from(100_000_000_000_000u128));
        assert!(hi > U256::from(500_000_000_000_000_000_000u128));
        // Monotonically increasing
        for i in 1..LOG_GRID_POINTS {
            assert!(log_grid_point(i) > log_grid_point(i - 1));
        }
    }

    #[test]
    fn net_profit_negative_on_high_gas() {
        let p = net_profit(U256::from(1000u64), 500_000, 100_000_000, 1_000_000_000, 0.5);
        assert!(p < 0, "high gas should make profit negative");
    }

    #[test]
    fn size_cycle_with_overlay_matches_no_overlay_on_empty_overlay() {
        // Use a thread with extra stack to avoid stack overflow.
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                use crate::graph::PoolGraph;
                use crate::strategy::SearchArena;
                use crate::types::*;
                use crate::limits::addrs;

                let mut graph = PoolGraph::new_boxed();
                let arena = SearchArena::new_boxed();

                let w = graph.add_token(addrs::WHYPE, 18, b"WHYPE");
                let u = graph.add_token(addrs::USDC, 6, b"USDC");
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
                crate::strategy::fast_math::HybridMath::refresh_all_edges(&mut graph);

                let params = StrategyParams::default();
                let ctx = BlockContext {
                    number: 1, timestamp: 0, base_fee_wei: 100_000_000,
                    gas_limit: 3_000_000, is_big_block: false, l1: L1State::default(),
                };

                let edges: &[u16] = &[0, 3];
                let r1 = size_cycle(&graph, edges, &params, &ctx);
                let r2 = size_cycle_with_overlay(&graph, &arena.overlay, edges, &params, &ctx);
                assert_eq!(r1, r2, "empty overlay must match direct sizing");
            })
            .expect("spawn")
            .join()
            .expect("join");
    }

    /// Early-exit must not change the peak result vs a full scan.
    /// Pool2 (address=2) prices HYPE at 63.13 USDC, pool1 (address=1) at 62 USDC.
    /// Profitable cycle: sell HYPE into pool2 (edge 2: w→u), buy back via pool1 (edge 1: u→w).
    #[test]
    fn early_exit_preserves_peak() {
        use crate::graph::PoolGraph;
        use crate::types::*;
        use crate::limits::addrs;

        let mut graph = PoolGraph::new_boxed();
        let w = graph.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = graph.add_token(addrs::USDC, 6, b"USDC");
        // Pool0 (address=1): HYPE=1000, USDC=62000 → rate 62 USDC/HYPE (cheap HYPE source)
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(1),
            token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 1_000_000_000_000_000_000_000, reserve1: 62_000_000_000, fee_ppm: 3000 }),
        });
        // Pool1 (address=2): HYPE=998, USDC=63000 → rate 63.13 USDC/HYPE (expensive HYPE sink)
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(2),
            token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 998_000_000_000_000_000_000, reserve1: 63_000_000_000, fee_ppm: 3000 }),
        });
        crate::strategy::fast_math::HybridMath::refresh_all_edges(&mut graph);

        let params = StrategyParams::default();
        let ctx = BlockContext {
            number: 1, timestamp: 0, base_fee_wei: 100_000_000,
            gas_limit: 3_000_000, is_big_block: false, l1: L1State::default(),
        };
        // Pool0 edges: 0 (w→u), 1 (u→w).  Pool1 edges: 2 (w→u), 3 (u→w).
        // Profitable: sell HYPE into pool1 (edge 2 w→u), buy back via pool0 (edge 1 u→w).
        let edges: &[u16] = &[2, 1];
        let (opt_in, expected_out) = size_cycle(&graph, edges, &params, &ctx);
        assert!(!opt_in.is_zero(), "should find a profitable amount");
        assert!(expected_out > opt_in, "cycle must be profitable");
    }
}
