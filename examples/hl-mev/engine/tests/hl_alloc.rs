//! Global CountingAlloc test proving 0 heap allocations during hot-path planning + graph updates.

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
        use alloy_primitives::U256;

        // Setup: allocations allowed here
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

        // 1. Graph edge refresh
        HybridMath::refresh_all_edges(&mut graph);

        // 2. Plan
        let _ = hl_mev::strategy::search::plan(&graph, &mut arena, &params, &ctx, whype_id);

        // 3. Update a pool state
        graph.update_state(
            PoolId(0),
            PoolData::UniV2(UniV2State {
                reserve0: 1_001_000_000_000_000_000_000,
                reserve1: 61_900_000_000,
                fee_ppm: 3000,
            }),
        );

        // 4. Refresh edges again
        HybridMath::refresh_all_edges(&mut graph);

        // 5. Plan again
        let _ = hl_mev::strategy::search::plan(&graph, &mut arena, &params, &ctx, whype_id);

        let after = probe();
        let allocs = after - before;
        // === END HOT PATH ===

        assert_eq!(allocs, 0, "hot path allocated {allocs} times");
    });
}
