//! Global CountingAlloc test proving 0 heap allocations during hot-path planning,
//! graph updates, and ALL HIP-1 / HIP-2 / HIP-3 / HIP-4 quoting, encoding, and scanning.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

fn bump() {
    let _ = ALLOCS.try_with(|c| c.set(c.get().wrapping_add(1)));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn probe() -> u64 {
    ALLOCS.try_with(Cell::get).unwrap_or(0)
}

fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(256 << 20).spawn(f).expect("spawn").join().expect("join")
}

#[test]
fn probe_sees_allocations() {
    let before = probe();
    let v: Vec<u64> = std::hint::black_box(Vec::with_capacity(64));
    assert!(probe() > before, "counting allocator is not installed");
    drop(v);
}

#[test]
fn engine_hot_path_allocates_nothing() {
    on_big_stack(|| {
        use hl_mev::graph::PoolGraph;
        use hl_mev::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
        use hl_mev::types::*;
        use hl_mev::limits::*;

        let mut graph = PoolGraph::new_boxed();
        let mut arena = SearchArena::new_boxed();
        let params = StrategyParams::default();

        let whype_id = graph.add_token(addrs::WHYPE, 18, b"WHYPE");
        let usdc_id = graph.add_token(addrs::USDC, 6, b"USDC");
        let usdt_id = graph.add_token(addrs::USDT0, 6, b"USDT0");

        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(1),
            token0: whype_id,
            token1: usdc_id,
            data: PoolData::UniV2(UniV2State {
                reserve0: 1_000_000_000_000_000_000_000,
                reserve1: 62_000_000_000,
                fee_ppm: 3000,
            }),
        });
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(2),
            token0: usdc_id,
            token1: usdt_id,
            data: PoolData::UniV2(UniV2State {
                reserve0: 10_000_000_000,
                reserve1: 10_000_000_000,
                fee_ppm: 500,
            }),
        });
        graph.add_pool(PoolEntry {
            address: alloy_primitives::Address::with_last_byte(3),
            token0: whype_id,
            token1: usdt_id,
            data: PoolData::UniV2(UniV2State {
                reserve0: 500_000_000_000_000_000_000,
                reserve1: 31_000_000_000,
                fee_ppm: 3000,
            }),
        });

        HybridMath::refresh_all_edges(&mut graph);

        let ctx = BlockContext {
            number: 53228206,
            timestamp: 1796613000,
            base_fee_wei: 100_000_000,
            gas_limit: 3_000_000,
            is_big_block: false,
            l1: L1State::default(),
        };

        // === HOT PATH: zero allocations from here ===
        let before = probe();

        HybridMath::refresh_all_edges(&mut graph);
        let _ = hl_mev::strategy::search::plan(&graph, &mut arena, &params, &ctx, whype_id);
        graph.update_state(
            PoolId(0),
            PoolData::UniV2(UniV2State {
                reserve0: 1_001_000_000_000_000_000_000,
                reserve1: 61_900_000_000,
                fee_ppm: 3000,
            }),
        );
        HybridMath::refresh_all_edges(&mut graph);
        let _ = hl_mev::strategy::search::plan(&graph, &mut arena, &params, &ctx, whype_id);

        let after = probe();
        let allocs = after - before;
        // === END HOT PATH ===

        assert_eq!(allocs, 0, "hot path allocated {allocs} times");
    });
}

#[test]
fn hip_1_2_3_4_hot_path_allocates_nothing() {
    on_big_stack(|| {
        use alloy_primitives::{Address, U256};
        use hl_mev::graph::PoolGraph;
        use hl_mev::limits::*;
        use hl_mev::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
        use hl_mev::types::*;
        use hl_mev::venues::{self, hip1, hip2, hip3, hip4};

        // Setup (allocations allowed here)
        let mut graph = PoolGraph::new_boxed();
        let mut arena = SearchArena::new_boxed();
        let mut hip3_signals = hip3::Hip3SignalSet::new();
        let mut hip4_signals = hip4::Hip4SignalSet::new();
        let hip1_reg = hip1::Hip1Registry::with_mainnet_defaults();
        let auction = hip1::DeployAuctionState {
            start_time_unix: 1_796_610_000,
            duration_secs: 111_600,
            start_gas_e6: 1_000_000_000,
            current_gas_e6: 632_000_000,
            end_gas_e6: 100_000_000,
            has_end_gas: true,
        };
        let params = StrategyParams::default();

        let whype = graph.add_token(addrs::WHYPE, 18, b"WHYPE");
        let usdc = graph.add_token(addrs::USDC, 6, b"USDC");
        let aapl = graph.add_token(hip3::canonical_underlying_address("AAPL"), 8, b"AAPL");
        let out_tok = graph.add_token(hip4::hip4_outcome_address(53892), 6, b"OUT53892");

        // UniV2 WHYPE/USDC
        graph.add_pool(PoolEntry {
            address: Address::with_last_byte(1),
            token0: whype,
            token1: usdc,
            data: PoolData::UniV2(UniV2State {
                reserve0: 1_000_000_000_000_000_000_000,
                reserve1: 63_000_000_000,
                fee_ppm: 3000,
            }),
        });

        // HIP-2 Hyperliquidity WHYPE/USDC (stale at $62.00 vs AMM $63.00!)
        let hip2_pid = graph.add_pool(PoolEntry {
            address: Address::with_last_byte(2),
            token0: whype,
            token1: usdc,
            data: PoolData::Hip2Hyperliquidity(Hip2HyperliquidityState {
                spot_pair_index: 107,
                token_index: hip1::HYPE_TOKEN_INDEX,
                ref_px_raw: 62_000_000,
                grid_spacing_bps: 30,
                tick_interval_secs: 3,
                last_tick_unix: 1_796_613_000,
                n_orders: 16,
                order_sz_raw: 20_000_000,
                base_inventory_raw: 500_000_000,
                quote_inventory_raw: 30_000_000_000,
                taker_fee_bps: 4,
                base_decimals: 18,
                quote_decimals: 6,
                active: true,
            }),
        });

        // HIP-3 xyz:AAPL & io:AAPL (dislocated)
        let mut xyz = Hip3PerpState::default();
        xyz.dex_id = Hip3DexId::Xyz;
        xyz.asset_idx = hip3::hip3_asset_id(Hip3DexId::Xyz, 1);
        hip3::set_hip3_symbol(&mut xyz, "xyz:AAPL");
        xyz.mark_px_raw = 345_000_000;
        xyz.oracle_px_raw = 344_000_000;
        xyz.bid_count = 1;
        xyz.ask_count = 1;
        xyz.bids[0] = BookLevel { px_raw: 344_900_000, sz_raw: 10_000_000 };
        xyz.asks[0] = BookLevel { px_raw: 345_000_000, sz_raw: 10_000_000 };
        let hip3_pid = graph.add_pool(PoolEntry {
            address: Address::with_last_byte(3),
            token0: aapl,
            token1: usdc,
            data: PoolData::Hip3Perp(xyz),
        });

        let mut io = Hip3PerpState::default();
        io.dex_id = Hip3DexId::Io;
        io.asset_idx = hip3::hip3_asset_id(Hip3DexId::Io, 1);
        hip3::set_hip3_symbol(&mut io, "io:AAPL");
        io.mark_px_raw = 347_000_000;
        io.oracle_px_raw = 347_000_000;
        io.bid_count = 1;
        io.ask_count = 1;
        io.bids[0] = BookLevel { px_raw: 347_000_000, sz_raw: 10_000_000 };
        io.asks[0] = BookLevel { px_raw: 347_200_000, sz_raw: 10_000_000 };
        graph.add_pool(PoolEntry {
            address: Address::with_last_byte(4),
            token0: aapl,
            token1: usdc,
            data: PoolData::Hip3Perp(io),
        });

        // HIP-4 Outcome with parity break
        let mut out = Hip4OutcomeState::default();
        out.outcome_id = 53892;
        out.expiry_unix = 1_800_000_000;
        out.taker_fee_bps = 10;
        out.yes_ask_count = 1;
        out.no_ask_count = 1;
        out.yes_asks[0] = BookLevel { px_raw: 460_000, sz_raw: 50_000_000 };
        out.no_asks[0] = BookLevel { px_raw: 500_000, sz_raw: 50_000_000 };
        let hip4_pid = graph.add_pool(PoolEntry {
            address: Address::with_last_byte(5),
            token0: out_tok,
            token1: usdc,
            data: PoolData::Hip4Outcome(out),
        });

        let ctx = BlockContext {
            number: 53228206,
            timestamp: 1_796_613_002,
            base_fee_wei: 100_000_000,
            gas_limit: SMALL_BLOCK_GAS,
            is_big_block: false,
            l1: L1State::default(),
        };

        // === HOT PATH: ZERO ALLOCATIONS ACROSS HIP-1, HIP-2, HIP-3, HIP-4 ===
        let before = probe();

        // HIP-1: registry lookup + bridge calldata + CoreWriter SpotSend + Dutch auction projection
        let h_tok = hip1_reg.find_by_evm_contract(addrs::WHYPE).unwrap();
        let (_sys, _erc20_cd) = hip1::encode_erc20_bridge_to_core(h_tok.token_index, U256::from(1_000_000_000_000_000_000u128));
        let _cw_spot = hip1::encode_corewriter_spot_send(addrs::WHYPE, h_tok.token_index as u64, 100_000_000);
        let _gas = auction.projected_gas_e6(ctx.timestamp);

        // HIP-2: quote, pre-rebalance edge, apply_swap, 3s tick advance
        let q2 = venues::quote_pool(&graph.pool(hip2_pid).data, false, U256::from(620_000_000u64));
        if let PoolData::Hip2Hyperliquidity(ref mut s2) = graph.pool_mut(hip2_pid).data {
            let _edge = hip2::pre_rebalance_edge_bps(s2, 63_000_000, ctx.timestamp);
            hip2::apply_swap(s2, false, U256::from(620_000_000u64), q2);
            let _ticked = hip2::advance_tick(s2, ctx.timestamp + 2, 63_000_000);
        }

        // HIP-3: quote, apply_swap, CoreWriter LimitOrder + UsdClassTransfer encoding, full scanner
        let q3 = venues::quote_pool(&graph.pool(hip3_pid).data, false, U256::from(345_000_000u64));
        venues::apply_swap_pool(&mut graph.pool_mut(hip3_pid).data, false, U256::from(345_000_000u64), q3);
        let _ord = hip3::encode_corewriter_limit_order(110_001, true, 345_100_000, 1_000_000, false, 1, 7);
        let _xfer = hip3::encode_corewriter_usd_class_transfer(1_000_000_000, true);
        hip3::scan_hip3_opportunities(&graph, 5.0, 20.0, 2500.0, &mut hip3_signals);

        // HIP-4: quote, apply_swap, parity & barrier scanner
        let q4 = venues::quote_pool(&graph.pool(hip4_pid).data, false, U256::from(10_000_000u64));
        venues::apply_swap_pool(&mut graph.pool_mut(hip4_pid).data, false, U256::from(10_000_000u64), q4);
        hip4::scan_hip4_opportunities(&graph, ctx.timestamp, 500.0, &mut hip4_signals);

        // Full graph refresh + main searcher plan()
        HybridMath::refresh_all_edges(&mut graph);
        let plan_out = hl_mev::strategy::search::plan(&graph, &mut arena, &params, &ctx, whype);

        let after = probe();
        let allocs = after - before;
        // === END HOT PATH ===

        assert_eq!(allocs, 0, "HIP-1/2/3/4 hot path allocated {allocs} times");
        assert!(hip3_signals.count > 0, "must detect HIP-3 cross-DEX / oracle signals");
        assert!(hip4_signals.parity_count > 0, "must detect HIP-4 parity arb");
        assert!(plan_out.route_count <= MAX_CYCLES_PER_PLAN);
    });
}
