//! Strategy layer: fast_math + search + sizing + hot_reload for HyperLiquid MEV.
pub mod fast_math;
pub mod search;
pub mod sizing;
pub mod hot_reload;

use crate::limits::*;
use crate::types::*;
use serde::{Deserialize, Serialize};

pub const DEAD_EDGE_COST: f64 = 1.0e9;
pub const NO_EDGE: u16 = u16::MAX;

/// Evolvable strategy parameters.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct StrategyParams {
    pub version: u32,
    /// Minimum net profit in wei to execute.
    pub min_profit_wei: u64,
    /// Maximum priority fee in gwei.
    pub max_priority_fee_gwei: f64,
    /// Screening threshold for neg-log-rate cycles.
    pub screen_threshold: f64,
    /// Maximum gas per transaction.
    pub max_gas: u64,
    /// L1 staleness tolerance in blocks.
    pub l1_staleness_blocks: u64,
    /// Cross-domain adverse selection haircut in bps.
    pub cross_domain_haircut_bps: f64,
    /// Daily loss cap in HYPE wei.
    pub daily_loss_cap_wei: u128,
    /// PGA aggressiveness: fraction of estimated profit to bid.
    pub pga_bid_fraction: f64,
    /// Min spot price (raw) for L1 guard.
    pub l1_min_spot_raw: u64,
    /// Max spot price (raw) for L1 guard.
    pub l1_max_spot_raw: u64,
}

impl Default for StrategyParams {
    fn default() -> Self {
        Self {
            version: 1,
            min_profit_wei: 100_000_000_000_000, // 0.0001 HYPE
            max_priority_fee_gwei: 100.0,
            screen_threshold: -0.001,
            max_gas: 500_000,
            l1_staleness_blocks: 10,
            cross_domain_haircut_bps: 50.0,
            daily_loss_cap_wei: 1_000_000_000_000_000_000, // 1 HYPE
            pga_bid_fraction: 0.5,
            l1_min_spot_raw: 0,
            l1_max_spot_raw: 0,
        }
    }
}

impl StrategyParams {
    pub fn is_valid(&self) -> bool {
        self.min_profit_wei > 0
            && self.max_priority_fee_gwei > 0.0
            && self.screen_threshold < 0.0
            && self.max_gas > 0
            && self.pga_bid_fraction > 0.0
            && self.pga_bid_fraction <= 1.0
    }
}

/// Pre-allocated search arena: all scratch for plan() lives here.
pub struct SearchArena {
    pub dist: [f64; MAX_TOKENS],
    pub pred: [u16; MAX_TOKENS],
    pub in_queue: [bool; MAX_TOKENS],
    pub queue: [u16; MAX_TOKENS],
    pub relax_count: [u16; MAX_TOKENS],
    pub candidates: CandidateSet,
    pub overlay: [Option<PoolEntry>; MAX_POOLS],
}

impl SearchArena {
    pub fn new_boxed() -> Box<Self> {
        let mut uninit = Box::<Self>::new_uninit();
        let ptr = uninit.as_mut_ptr();
        unsafe {
            std::ptr::addr_of_mut!((*ptr).dist).write([f64::INFINITY; MAX_TOKENS]);
            std::ptr::addr_of_mut!((*ptr).pred).write([NO_EDGE; MAX_TOKENS]);
            std::ptr::addr_of_mut!((*ptr).in_queue).write([false; MAX_TOKENS]);
            std::ptr::addr_of_mut!((*ptr).queue).write([0u16; MAX_TOKENS]);
            std::ptr::addr_of_mut!((*ptr).relax_count).write([0u16; MAX_TOKENS]);
            let cands_ptr = std::ptr::addr_of_mut!((*ptr).candidates);
            std::ptr::addr_of_mut!((*cands_ptr).count).write(0);
            let arr_ptr = std::ptr::addr_of_mut!((*cands_ptr).entries) as *mut CandidateCycle;
            for i in 0..MAX_CANDIDATES { arr_ptr.add(i).write(CandidateCycle::default()); }
            let overlay_ptr = std::ptr::addr_of_mut!((*ptr).overlay) as *mut Option<PoolEntry>;
            for i in 0..MAX_POOLS { overlay_ptr.add(i).write(None); }
            uninit.assume_init()
        }
    }

    pub fn reset(&mut self) {
        for i in 0..MAX_TOKENS {
            self.dist[i] = f64::INFINITY;
            self.pred[i] = NO_EDGE;
            self.in_queue[i] = false;
            self.relax_count[i] = 0;
        }
        self.candidates.count = 0;
        for i in 0..MAX_POOLS {
            self.overlay[i] = None;
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CandidateCycle {
    pub edges: [u16; MAX_HOPS],
    pub hop_count: usize,
    pub cost: f64,
    pub is_cross_domain: bool,
}

pub struct CandidateSet {
    pub count: usize,
    pub entries: [CandidateCycle; MAX_CANDIDATES],
}

impl CandidateSet {
    pub fn push_2hop(&mut self, edges: [u16; 2]) {
        if self.count >= MAX_CANDIDATES { return; }
        let mut e = [0u16; MAX_HOPS];
        e[0] = edges[0];
        e[1] = edges[1];
        self.entries[self.count] = CandidateCycle {
            edges: e,
            hop_count: 2,
            cost: 0.0,
            is_cross_domain: false,
        };
        self.count += 1;
    }

    pub fn push_3hop(&mut self, edges: [u16; 3]) {
        if self.count >= MAX_CANDIDATES { return; }
        let mut e = [0u16; MAX_HOPS];
        e[0] = edges[0];
        e[1] = edges[1];
        e[2] = edges[2];
        self.entries[self.count] = CandidateCycle {
            edges: e,
            hop_count: 3,
            cost: 0.0,
            is_cross_domain: false,
        };
        self.count += 1;
    }

    pub fn push(&mut self, entry: CandidateCycle) {
        if self.count >= MAX_CANDIDATES { return; }
        self.entries[self.count] = entry;
        self.count += 1;
    }
}
