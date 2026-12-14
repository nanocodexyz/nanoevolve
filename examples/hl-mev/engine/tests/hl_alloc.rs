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

#[test]
fn cross_chain_hot_path_allocates_nothing() {
    on_big_stack(|| {
        use hl_mev::cross_chain::types::*;
        use hl_mev::cross_chain::planner;

        // Setup: allocations allowed here
        let mut state = CrossChainState::new_boxed();
        state.params = CrossChainParams {
            eth_gas_price_gwei: 20.0,
            eth_swap_gas: DEFAULT_ETH_SWAP_GAS,
            eth_price_usd: 3500.0,
            max_bid_bps: DEFAULT_MAX_BID_BPS,
            adverse_bps: DEFAULT_ADVERSE_BPS,
            max_inventory_usd: 100_000.0,
            daily_loss_cap_usd: 5_000.0,
            current_daily_pnl_usd: 0.0,
            current_inventory_usd: 0.0,
            now_ms: 1_700_000_000_000,
        };

        // ETH asset with HL Perp book + ETH AMM pool
        let mut eth_asset = CrossAsset::default();
        eth_asset.set_symbol(b"ETH");
        eth_asset.active = true;
        eth_asset.has_perp = true;
        eth_asset.perp_taker_fee_bps = HYPERCORE_TAKER_FEE_BPS;
        eth_asset.perp_mark_px = 3500.0;
        eth_asset.perp_oracle_px = 3500.0;
        eth_asset.perp_funding_rate_8h_bps = 0.5;
        eth_asset.perp_bid_count = 10;
        eth_asset.perp_ask_count = 10;
        for j in 0..10 {
            eth_asset.perp_bids[j] = XLevel {
                px: 3499.0 - j as f64 * 0.5,
                sz: 10.0 + j as f64 * 2.0,
            };
            eth_asset.perp_asks[j] = XLevel {
                px: 3501.0 + j as f64 * 0.5,
                sz: 10.0 + j as f64 * 2.0,
            };
        }
        eth_asset.eth_pool_count = 1;
        // Synthetic UniV3 pool: USDC/WETH, base(WETH)=token1, is_base_token0=false
        // sqrtPriceX96 for ~3400 USDC/ETH
        let raw_price: f64 = (1.0 / 3400.0) * 1e12; // 10^(18-6) = 10^12
        let sqrt_p = raw_price.sqrt() * P96_F64;
        eth_asset.eth_pools[0] = EthPool {
            sqrt_price_x96_f64: sqrt_p,
            liquidity: 2.0e19,
            fee_ppm: 500,
            base_decimals: 18,
            quote_decimals: 6,
            is_base_token0: false,
            quote_usd_price: 1.0,
            active: true,
        };

        // BTC asset
        let mut btc_asset = CrossAsset::default();
        btc_asset.set_symbol(b"BTC");
        btc_asset.active = true;
        btc_asset.has_perp = true;
        btc_asset.has_spot = true;
        btc_asset.perp_taker_fee_bps = HYPERCORE_TAKER_FEE_BPS;
        btc_asset.perp_mark_px = 95000.0;
        btc_asset.perp_oracle_px = 95000.0;
        btc_asset.perp_funding_rate_8h_bps = -0.3;
        btc_asset.perp_bid_count = 5;
        btc_asset.perp_ask_count = 5;
        btc_asset.spot_bid_count = 3;
        btc_asset.spot_ask_count = 3;
        btc_asset.spot_mid_px = 94800.0;
        btc_asset.spot_taker_fee_bps = HYPERCORE_TAKER_FEE_BPS;
        for j in 0..5 {
            btc_asset.perp_bids[j] = XLevel { px: 94990.0 - j as f64 * 10.0, sz: 0.5 + j as f64 * 0.2 };
            btc_asset.perp_asks[j] = XLevel { px: 95010.0 + j as f64 * 10.0, sz: 0.5 + j as f64 * 0.2 };
        }
        for j in 0..3 {
            btc_asset.spot_bids[j] = XLevel { px: 94790.0 - j as f64 * 20.0, sz: 1.0 };
            btc_asset.spot_asks[j] = XLevel { px: 94810.0 + j as f64 * 20.0, sz: 1.0 };
        }
        btc_asset.eth_pool_count = 1;
        let btc_raw_price: f64 = 95000.0 * 1e2; // 10^(8-6)=10^2, is_base_token0=true
        let btc_sqrt_p = btc_raw_price.sqrt() * P96_F64;
        btc_asset.eth_pools[0] = EthPool {
            sqrt_price_x96_f64: btc_sqrt_p,
            liquidity: 1.0e15,
            fee_ppm: 3000,
            base_decimals: 8,
            quote_decimals: 6,
            is_base_token0: true,
            quote_usd_price: 1.0,
            active: true,
        };

        state.add_asset(eth_asset);
        state.add_asset(btc_asset);

        let mut output = CrossChainOutput::default();

        // === HOT PATH: ZERO ALLOCATIONS ===
        let before = probe();

        // Run L2 book walking
        let (vwap_sell, filled_sell) = planner::l2_vwap_sell(
            &state.assets[0].perp_bids, state.assets[0].perp_bid_count, 5.0);
        let (vwap_buy, filled_buy) = planner::l2_vwap_buy(
            &state.assets[0].perp_asks, state.assets[0].perp_ask_count, 5.0);

        // Run ETH AMM math
        let base_out = planner::eth_amm_buy_base(&state.assets[0].eth_pools[0], 10000.0);
        let quote_out = planner::eth_amm_sell_base(&state.assets[0].eth_pools[0], 1.0);
        let mid = planner::eth_pool_mid_price(&state.assets[0].eth_pools[0]);

        // Run delta-neutral profit calculation
        let _dn_profit = planner::delta_neutral_profit(
            &state.assets[0], &state.assets[0].eth_pools[0], &state.params,
            1.0, CrossDirection::BuyEthSellHl);

        // Run bridge spot profit calculation
        let _bs_profit = planner::bridge_spot_profit(
            &state.assets[1], &state.assets[1].eth_pools[0], &state.params,
            0.1, CrossDirection::BuyEthSellHl);

        // Run optimal size search
        let (_opt_q, _opt_p) = planner::find_optimal_size(
            &state.assets[0], &state.assets[0].eth_pools[0], &state.params,
            CrossMode::DeltaNeutral, CrossDirection::BuyEthSellHl);

        // Run full scanner
        planner::scan_all(&state, &mut output);

        // Run scanner again (state updated)
        state.assets[0].perp_mark_px = 3510.0;
        state.assets[0].perp_bids[0].px = 3509.0;
        planner::scan_all(&state, &mut output);

        let after = probe();
        let allocs = after - before;
        // === END HOT PATH ===

        assert_eq!(allocs, 0, "cross-chain hot path allocated {allocs} times");
        assert!(filled_sell > 0.0, "L2 sell must fill");
        assert!(filled_buy > 0.0, "L2 buy must fill");
        assert!(vwap_sell > 0.0 && vwap_buy > 0.0, "VWAPs must be positive");
        assert!(base_out > 0.0, "ETH AMM buy must produce output");
        assert!(quote_out > 0.0, "ETH AMM sell must produce output");
        assert!(mid > 0.0, "mid price must be positive");
        assert!(output.plan_count <= MAX_CROSS_PLANS, "plan count bounded");
    });
}

#[test]
fn flash_shortlist_with_oracle_depth_is_allocation_free() {
    on_big_stack(|| {
        use alloy_primitives::Address;
        use hl_mev::graph::PoolGraph;
        use hl_mev::limits::addrs;
        use hl_mev::live::cycles::Cycles;
        use hl_mev::types::*;
        use hl_mev::venues::oracle::{HYPE_USDC, QuotedPool};
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let mut quotes = QuotedPool::default();
        quotes.forward.inputs[..2].copy_from_slice(&[10u128.pow(18), 100 * 10u128.pow(18)]);
        quotes.forward.outputs[..2].copy_from_slice(&[61_000_000, 6_100_000_000]);
        g.add_pool(PoolEntry { address: HYPE_USDC, token0: w, token1: u, data: PoolData::Quoted(quotes) });
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(42), token0: w, token1: u,
            data: PoolData::UniV2(UniV2State { reserve0: 1_000 * 10u128.pow(18), reserve1: 60_000_000_000, fee_ppm: 500 }),
        });
        let paths = Cycles::new(&g).unwrap();
        let before = probe();
        let plan = std::hint::black_box(paths.rank(&g, 100_000_000));
        let after = probe();
        assert_eq!(after - before, 0);
        assert_eq!(plan.count, 1);
        assert!(plan.fees[0].min_profit > 1);
    });
}

#[test]
fn liquidation_split_allocates_nothing_after_setup() {
    use hl_mev::oev::route::{Curve, Point, Solver, POOLS, SLICES};
    let curves: [Curve; POOLS] = std::array::from_fn(|i| Curve {
        pool: alloy_primitives::Address::with_last_byte(i as u8 + 1),
        points: std::array::from_fn(|j| Point {
            cost: (j as u128 + 1).pow(2) * (i as u128 + 2),
            gas: 70_000 + j as u32 * 12_000,
        }),
    });
    let mut solver = Solver::default();
    let sales: [Curve; POOLS] = std::array::from_fn(|i| Curve {
        pool: alloy_primitives::Address::with_last_byte(i as u8 + 20),
        points: std::array::from_fn(|j| Point {cost: (j as u128+1)*100,gas: 100_000}),
    });
    let before = probe();
    for _ in 0..64 {
        let s = solver.solve(std::hint::black_box(&curves))[0].unwrap();
        assert_eq!(s.slices.iter().map(|v| *v as usize).sum::<usize>(), SLICES);
        assert!(s.offer(1000, 50).is_some());
        let trade=solver.allocate(&sales,&curves,100)[0].unwrap();
        assert_eq!(trade.wrapped,2000);
        assert!(solver.partial(&sales,&curves,2000,None)[0].is_some());
    }
    assert_eq!(probe() - before, 0);
}
