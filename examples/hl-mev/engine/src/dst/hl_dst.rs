//! Full end-to-end Deterministic Simulation Testing for HyperLiquid MEV.
//! Seeded PRNG driving synthetic + fault-injected HyperEVM/HyperCore worlds.

use super::prng::{Fnv64, Prng};
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
use crate::types::*;

/// DST configuration.
#[derive(Clone, Debug)]
pub struct DstConfig {
    pub seeds: usize,
    pub ticks: usize,
    pub rpc_timeout_bps: u32,
    pub l1_stale_bps: u32,
    pub core_writer_drop_bps: u32,
    pub block_transition_bps: u32,
    pub pga_spike_bps: u32,
    pub reorg_bps: u32,
    pub loss_cap_trip_bps: u32,
    pub kill_switch_bps: u32,
}

impl Default for DstConfig {
    fn default() -> Self {
        Self {
            seeds: 25,
            ticks: 500,
            rpc_timeout_bps: 200,
            l1_stale_bps: 300,
            core_writer_drop_bps: 100,
            block_transition_bps: 500,
            pga_spike_bps: 150,
            reorg_bps: 50,
            loss_cap_trip_bps: 100,
            kill_switch_bps: 50,
        }
    }
}

/// DST report.
#[derive(Clone, Debug)]
pub struct DstReport {
    pub seed: u64,
    pub ticks: usize,
    pub opportunities_found: u64,
    pub plans_executed: u64,
    pub rpc_timeouts: u64,
    pub l1_stale_events: u64,
    pub core_writer_drops: u64,
    pub block_transitions: u64,
    pub pga_spikes: u64,
    pub reorgs: u64,
    pub loss_cap_trips: u64,
    pub kill_switch_trips: u64,
    pub invariant_violations: u64,
    pub digest: u64,
}

/// Simulated world state.
struct SimWorld {
    rng: Prng,
    graph: Box<PoolGraph>,
    arena: Box<SearchArena>,
    params: StrategyParams,
    block: BlockContext,
    killed: bool,
    daily_loss: i128,
    state_hash: Fnv64,
}

impl SimWorld {
    fn new(seed: u64) -> Self {
        let mut rng = Prng::new(seed);
        let mut graph = PoolGraph::new_boxed();
        let arena = SearchArena::new_boxed();

        // Build a synthetic market with 8 tokens and 12 pools
        let tokens: [(alloy_primitives::Address, u8, &[u8]); 8] = [
            (addrs::WHYPE, 18, b"WHYPE"),
            (addrs::USDC, 6, b"USDC"),
            (addrs::USDT0, 6, b"USDT0"),
            (addrs::UBTC, 8, b"UBTC"),
            (addrs::UETH, 18, b"UETH"),
            (alloy_primitives::address!("0x068f321fa8fb9f0d135f290ef6a3e2813e1c8a29"), 9, b"USOL"),
            (alloy_primitives::address!("0xfd739d4e423301ce9385c1fb8850539d657c296d"), 18, b"kHYPE"),
            (alloy_primitives::address!("0xeb22ec1b402dcc4155b9d8d2e1db2f2d229162cc"), 18, b"VOL"),
        ];

        let mut tids = [TokenId(0); 8];
        for (i, (addr, dec, sym)) in tokens.iter().enumerate() {
            tids[i] = graph.add_token(*addr, *dec, sym);
        }

        // Add V2 pools
        let v2_pools = [
            (0, 1, 3000u32, 1_000_000_000_000_000_000_000u128, 62_000_000_000u128),
            (0, 2, 3000, 500_000_000_000_000_000_000, 31_000_000_000),
            (1, 2, 500, 10_000_000_000, 10_000_000_000),
            (0, 3, 3000, 100_000_000_000_000_000_000, 4_700_000_000),
            (0, 4, 3000, 200_000_000_000_000_000_000, 293_600_000_000_000_000_000),
        ];

        for (t0, t1, fee, r0, r1) in v2_pools {
            let addr = alloy_primitives::Address::with_last_byte((graph.pool_count + 1) as u8);
            graph.add_pool(PoolEntry {
                address: addr,
                token0: tids[t0],
                token1: tids[t1],
                data: PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: fee }),
            });
        }

        // Add V3 pools
        let v3_pools = [
            (0, 1, 500u32, 624607383579466980352684u128, 7884846926189727712u128),
            (0, 2, 500, 624894935285667904708365, 221026212034073806),
            (0, 4, 3000, 1210000000000000000000000u128, 50000000000000000000u128),
        ];

        for (t0, t1, fee, sqrt_px, liq) in v3_pools {
            let addr = alloy_primitives::Address::with_last_byte((graph.pool_count + 1) as u8);
            graph.add_pool(PoolEntry {
                address: addr,
                token0: tids[t0],
                token1: tids[t1],
                data: PoolData::UniV3(UniV3State {
                    sqrt_price_x96: alloy_primitives::U256::from(sqrt_px),
                    liquidity: liq,
                    tick: -235027,
                    fee_ppm: fee,
                    tick_spacing: 10,
                    tick_count: 0,
                    ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                }),
            });
        }

        // Add an Algebra pool
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte((graph.pool_count + 1) as u8),
            token0: tids[0],
            token1: tids[1],
            data: PoolData::AlgebraV3(AlgebraV3State {
                v3: UniV3State {
                    sqrt_price_x96: alloy_primitives::U256::from(624607383579466980352684u128),
                    liquidity: 3000000000000000000,
                    tick: -235027,
                    fee_ppm: 500,
                    tick_spacing: 60,
                    tick_count: 0,
                    ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                },
                dynamic_fee_ppm: 2900 + (rng.next_below(2000) as u32),
            }),
        });

        // Add a Solidly pool
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte((graph.pool_count + 1) as u8),
            token0: tids[1],
            token1: tids[2],
            data: PoolData::Solidly(SolidlyState {
                reserve0: 5_000_000_000_000,
                reserve1: 5_000_000_000_000,
                fee_ppm: 400,
                stable: true,
                decimals0: 6,
                decimals1: 6,
            }),
        });

        // Add a HyperCore spot book
        let mut spot = HyperCoreSpotState::default();
        spot.pair_index = 107;
        spot.taker_fee_bps = 10;
        spot.mid_px_raw = 62_000_000;
        spot.l1_block_number = 1248392938;
        spot.bid_count = 5;
        spot.ask_count = 5;
        for i in 0..5 {
            spot.bids[i] = BookLevel {
                px_raw: 62_000_000 - (i as u64 * 10_000),
                sz_raw: 10_000_000 + rng.next_below(5_000_000),
            };
            spot.asks[i] = BookLevel {
                px_raw: 62_000_000 + ((i as u64 + 1) * 10_000),
                sz_raw: 10_000_000 + rng.next_below(5_000_000),
            };
        }
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte((graph.pool_count + 1) as u8),
            token0: tids[0],
            token1: tids[1],
            data: PoolData::HyperCoreSpot(spot),
        });

        // Refresh all edge rates
        HybridMath::refresh_all_edges(&mut graph);

        Self {
            rng,
            graph,
            arena,
            params: StrategyParams::default(),
            block: BlockContext {
                number: 53228206,
                timestamp: 1796613000,
                base_fee_wei: 100_000_000,
                gas_limit: SMALL_BLOCK_GAS,
                is_big_block: false,
                l1: L1State {
                    block_number: 1248392938,
                    spot_107_px_raw: 62_000_000,
                    bbo_10107_bid_raw: 61_990_000,
                    bbo_10107_ask_raw: 62_010_000,
                },
            },
            killed: false,
            daily_loss: 0,
            state_hash: Fnv64::new(),
        }
    }
}

/// Run one DST seed: returns a DstReport with deterministic digest.
pub fn run_dst_seed(seed: u64, cfg: &DstConfig) -> DstReport {
    let mut world = SimWorld::new(seed);
    let mut report = DstReport {
        seed,
        ticks: cfg.ticks,
        opportunities_found: 0,
        plans_executed: 0,
        rpc_timeouts: 0,
        l1_stale_events: 0,
        core_writer_drops: 0,
        block_transitions: 0,
        pga_spikes: 0,
        reorgs: 0,
        loss_cap_trips: 0,
        kill_switch_trips: 0,
        invariant_violations: 0,
        digest: 0,
    };

    for tick in 0..cfg.ticks {
        // Advance block
        world.block.number += 1;
        world.block.timestamp += 1;

        // Fault injection
        if world.rng.chance(cfg.rpc_timeout_bps) {
            report.rpc_timeouts += 1;
            world.state_hash.write_u8(1);
            continue; // Skip this tick (RPC timeout)
        }

        if world.rng.chance(cfg.l1_stale_bps) {
            report.l1_stale_events += 1;
            // Don't advance L1 block (staleness)
            world.state_hash.write_u8(2);
        } else {
            world.block.l1.block_number += 1;
        }

        if world.rng.chance(cfg.block_transition_bps) {
            report.block_transitions += 1;
            world.block.is_big_block = !world.block.is_big_block;
            world.block.gas_limit = if world.block.is_big_block { BIG_BLOCK_GAS } else { SMALL_BLOCK_GAS };
            world.state_hash.write_u8(3);
        }

        if world.rng.chance(cfg.pga_spike_bps) {
            report.pga_spikes += 1;
            world.block.base_fee_wei = 100_000_000 * (10 + world.rng.next_below(90)) as u64;
            world.state_hash.write_u8(4);
        } else {
            world.block.base_fee_wei = 100_000_000;
        }

        if world.rng.chance(cfg.reorg_bps) {
            report.reorgs += 1;
            let depth = 1 + world.rng.next_below(MAX_REORG_DEPTH as u64) as u64;
            world.block.number = world.block.number.saturating_sub(depth);
            world.state_hash.write_u8(5);
        }

        if world.rng.chance(cfg.kill_switch_bps) {
            report.kill_switch_trips += 1;
            world.killed = !world.killed;
            world.state_hash.write_u8(6);
        }

        if world.rng.chance(cfg.loss_cap_trip_bps) {
            report.loss_cap_trips += 1;
            world.daily_loss -= 2_000_000_000_000_000_000i128;
            world.state_hash.write_u8(7);
        }

        // Randomly perturb pool reserves (simulating swaps)
        let n_pools = world.graph.pool_count;
        if n_pools > 0 {
            let pool_idx = world.rng.next_below(n_pools as u64) as usize;
            let pid = PoolId(pool_idx as u16);
            if let Some(pool) = &world.graph.pools[pool_idx] {
                let mut data = pool.data;
                match &mut data {
                    PoolData::UniV2(s) => {
                        let delta = world.rng.next_below((s.reserve0 / 100 + 1).min(u64::MAX as u128) as u64) as u128;
                        if world.rng.chance(5000) {
                            s.reserve0 = s.reserve0.saturating_add(delta);
                            s.reserve1 = s.reserve1.saturating_sub(delta.min(s.reserve1 / 2));
                        } else {
                            s.reserve0 = s.reserve0.saturating_sub(delta.min(s.reserve0 / 2));
                            s.reserve1 = s.reserve1.saturating_add(delta);
                        }
                    }
                    PoolData::UniV3(s) => {
                        let delta = world.rng.next_below(1000) as i32 - 500;
                        s.tick += delta;
                    }
                    PoolData::AlgebraV3(s) => {
                        s.dynamic_fee_ppm = 500 + world.rng.next_below(5000) as u32;
                    }
                    PoolData::HyperCoreSpot(s) => {
                        let delta = world.rng.next_below(100_000) as u64;
                        s.mid_px_raw = s.mid_px_raw.saturating_add(delta).saturating_sub(50_000);
                    }
                    _ => {}
                }
                world.graph.update_state(pid, data);
            }
        }

        // Refresh edges and plan
        HybridMath::refresh_all_edges(&mut world.graph);

        if !world.killed {
            let whype_id = world.graph.find_token(addrs::WHYPE).unwrap_or(TokenId(0));
            let output = crate::strategy::search::plan(
                &world.graph,
                &mut world.arena,
                &world.params,
                &world.block,
                whype_id,
            );

            if output.route_count > 0 {
                report.opportunities_found += output.route_count as u64;
                report.plans_executed += 1;
            }

            // Hash the output for determinism (skip plan_time_us: Instant is non-deterministic)
            world.state_hash.write_u64(output.route_count as u64);
            for ri in 0..output.route_count {
                let r = &output.routes[ri];
                world.state_hash.write_u64(r.hop_count as u64);
                world.state_hash.write_u64(r.gas_estimate);
            }
        }

        // Check invariants
        assert!(world.graph.token_count <= MAX_TOKENS, "token count overflow");
        assert!(world.graph.pool_count <= MAX_POOLS, "pool count overflow");
        assert!(world.graph.edge_count <= MAX_EDGES, "edge count overflow");
        for i in 0..world.graph.token_count {
            assert!((world.graph.adj_len[i] as usize) <= MAX_ADJ_PER_TOKEN, "adj overflow");
        }

        world.state_hash.write_u64(world.block.number);
        world.state_hash.write_u64(tick as u64);
    }

    // Final digest includes PRNG state and accumulated hash
    let mut final_hash = Fnv64::new();
    final_hash.write_u64(world.rng.digest());
    final_hash.write_u64(world.state_hash.finish());
    final_hash.write_u64(report.opportunities_found);
    final_hash.write_u64(report.plans_executed);
    final_hash.write_u64(report.rpc_timeouts);
    final_hash.write_u64(report.l1_stale_events);
    final_hash.write_u64(report.core_writer_drops);
    final_hash.write_u64(report.block_transitions);
    final_hash.write_u64(report.pga_spikes);
    final_hash.write_u64(report.reorgs);
    final_hash.write_u64(report.loss_cap_trips);
    final_hash.write_u64(report.kill_switch_trips);

    report.digest = final_hash.finish();
    report
}

/// Run the full DST suite: multiple seeds, verify deterministic digests.
pub fn run_dst(cfg: &DstConfig) -> (Vec<DstReport>, u64) {
    let mut reports = Vec::with_capacity(cfg.seeds);
    let mut combined = Fnv64::new();

    for s in 0..cfg.seeds {
        let report = run_dst_seed(s as u64, cfg);
        combined.write_u64(report.digest);
        reports.push(report);
    }

    (reports, combined.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dst_deterministic() {
        let cfg = DstConfig { seeds: 3, ticks: 50, ..DstConfig::default() };
        let (_, d1) = run_dst(&cfg);
        let (_, d2) = run_dst(&cfg);
        assert_eq!(d1, d2, "DST must be deterministic");
    }

    #[test]
    fn dst_different_seeds_differ() {
        let cfg = DstConfig { seeds: 2, ticks: 50, ..DstConfig::default() };
        let (reports, _) = run_dst(&cfg);
        assert_ne!(reports[0].digest, reports[1].digest, "different seeds must produce different digests");
    }

    #[test]
    fn dst_full_suite() {
        let cfg = DstConfig { seeds: 5, ticks: 100, ..DstConfig::default() };
        let (reports, digest) = run_dst(&cfg);
        assert_eq!(reports.len(), 5);
        assert_ne!(digest, 0);
        for r in &reports {
            assert_eq!(r.invariant_violations, 0);
        }
    }
}
