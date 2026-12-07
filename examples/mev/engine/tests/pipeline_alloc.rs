//! The engine's block and decision path must not touch the heap, even under chaos.
//!
//! A counting global allocator tallies allocations per thread. The pipeline DST reads the tally around
//! every engine call (on_block, reorg handling, planning, safety gates) and reports the total as
//! "engine_allocs". The DST's own bookkeeping (the simulated chain, the checker) allocates freely
//! but sits outside those windows.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use mevbot::dst::pipeline_dst::{PipelineConfig, run_pipeline_dst};

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

fn bump() {
    // try_with: the slot is gone during thread teardown, when nobody is counting any more.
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
    std::thread::Builder::new().stack_size(256 << 20).spawn(f).expect("spawn").join().expect("sim thread")
}

#[test]
fn probe_sees_allocations() {
    let before = probe();
    let v: Vec<u64> = std::hint::black_box(Vec::with_capacity(64));
    assert!(probe() > before, "counting allocator is not installed");
    drop(v);
}

#[test]
fn engine_hot_path_allocates_nothing_under_chaos() {
    let (report, notes) = on_big_stack(|| {
        let cfg = PipelineConfig { alloc_probe: Some(probe), ..PipelineConfig::chaos() };
        mevbot::dst::pipeline_dst::run_pipeline_dst_detailed(7, 300, &cfg)
    });
    assert_eq!(report.violations, 0, "{notes:?}");
    assert!(report.routes > 0 && report.plans > 0, "the engine never planned: {report:?}");
    assert!(report.reorgs > 0, "no reorg exercised: {report:?}");
    assert_eq!(report.engine_allocs, 0, "engine allocated on its hot path: {report:?}");
}

#[test]
fn engine_hot_path_allocates_nothing_across_seeds() {
    let total = on_big_stack(|| {
        let cfg = PipelineConfig { alloc_probe: Some(probe), ledger: false, ..PipelineConfig::chaos() };
        let mut allocs = 0;
        let mut routes = 0;
        for seed in 1..=4u64 {
            let r = run_pipeline_dst(seed, 150, &cfg);
            assert_eq!(r.violations, 0, "seed {seed}");
            allocs += r.engine_allocs;
            routes += r.routes;
        }
        (allocs, routes)
    });
    assert_eq!(total.0, 0);
    assert!(total.1 > 0);
}
