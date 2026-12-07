//! Zero-allocation test for the hot path of nanoevolve's bandit and pool.
//!
//! Counts heap allocations on the measuring thread during bandit selection and pool invariant-checking.
//! Verifies that core components stay zero-alloc after initial setup.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::atomic::{AtomicUsize, Ordering},
};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

#[inline]
fn record_alloc() {
    let active = COUNTING.try_with(|c| c.get()).unwrap_or(false);
    if active {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GA: CountingAlloc = CountingAlloc;

fn count_allocs<F: FnOnce()>(f: F) -> usize {
    COUNTING.with(|c| c.set(true));
    let before = ALLOC_COUNT.load(Ordering::Relaxed);
    f();
    let after = ALLOC_COUNT.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(false));
    after - before
}

#[test]
fn bandit_select_is_zero_alloc_after_setup() {
    use nanoevolve::bandit::EvolutionBandits;

    let mut bandits = EvolutionBandits::new(4, 3);

    for tick in 0..40u64 {
        let island = bandits.select_island(tick);
        let model = bandits.select_model(tick).unwrap_or(0);
        let op = bandits.select_operator(tick);
        bandits.update_all(island, model, op, 0.5, op == 0);
    }

    let allocs = count_allocs(|| {
        for tick in 0..1000u64 {
            let island = bandits.select_island(tick);
            let model = bandits.select_model(tick).unwrap_or(0);
            let op = bandits.select_operator(tick);
            bandits.update_all(island, model, op, 0.5 + (tick % 3) as f64 * 0.1, tick % 5 == 0);
            std::hint::black_box((island, model, op));
        }
    });

    assert_eq!(allocs, 0, "bandit selection allocated {} times; expected 0", allocs);
}

#[test]
fn pool_record_is_zero_alloc_after_setup() {
    use nanoevolve::pool::{ArchiveEntry, ArchivePool, AttemptClass, AttemptStats, Operator};

    let mut pool = ArchivePool::new_boxed(2);
    let mut stats = AttemptStats::default();

    for id in 0..10u32 {
        let entry = ArchiveEntry {
            id,
            parent_id: id.saturating_sub(1),
            island: (id % 2) as u16,
            operator: Operator::from_index(id as usize),
            active: false,
            ok: true,
            quarantined: false,
            lines_changed: 1,
            children_count: 0,
            cell_hash: id as u64,
            score: (id + 1) as f64 * 0.1,
            scenario_count: 1,
            scenarios: {
                let mut s = [0.0f64; nanoevolve::pool::MAX_SCENARIOS];
                s[0] = (id + 1) as f64 * 0.1;
                s
            },
        };
        pool.insert(entry);
        stats.record(if id % 2 == 0 { AttemptClass::Passed } else { AttemptClass::EvalFailed });
    }

    let allocs = count_allocs(|| {
        for i in 0..1000 {
            let cls = match i % 7 {
                0 => AttemptClass::Passed,
                1 => AttemptClass::EvalFailed,
                2 => AttemptClass::TimedOut,
                3 => AttemptClass::AgentError,
                4 => AttemptClass::Disqualified,
                5 => AttemptClass::Noop,
                _ => AttemptClass::SetupError,
            };
            stats.record(cls);
            std::hint::black_box(&stats);
        }
    });
    assert_eq!(allocs, 0, "pool record allocated {} times; expected 0", allocs);

    let inv_allocs = count_allocs(|| {
        stats.assert_invariants();
    });
    assert_eq!(inv_allocs, 0, "assert_invariants allocated {} times; expected 0", inv_allocs);
}

#[test]
fn dst_run_produces_deterministic_digest() {
    use nanoevolve::dst;
    let d1 = dst::run(10, 100);
    let d2 = dst::run(10, 100);
    assert_eq!(d1, d2, "DST digest must be deterministic: {:016x} != {:016x}", d1, d2);
    assert_ne!(d1, 0, "digest should be non-zero");
    let d3 = dst::run(11, 100);
    assert_ne!(d1, d3, "different seed count should give different digest: {:016x}", d1);
}
