//! Full-pipeline deterministic simulation of the whole engine on a multi-venue market.
//!
//! One seed drives a World (independent ground truth: every venue's state, a hash-linked chain
//! with reorgs, a bundle auction, a wallet, traffic and faults) and the real Engine path:
//! GraphUpdater logs -> edge refresh -> plan() -> auction bid -> SafetyGuard -> pending bundles ->
//! receipt reconciliation, with the real file-based params reloader and the real kill-switch file.
//!
//! The Engine owns all of its state in fixed buffers allocated at construction; its block and
//! decision paths never allocate. Everything that allocates (market generation, log construction,
//! world bookkeeping, params-file polling, the ledger mirror) runs outside the counted sections.
//! A caller that installs a counting global allocator passes it as [PipelineConfig::alloc_probe];
//! the allocation delta of every engine section is summed into [PipelineDstReport::engine_allocs].
//!
//! The Checker evaluates the invariants after every tick against the World's independent oracle
//! (see [Inv]). Nothing here knows about a particular scenario: all behaviour comes from the seed
//! and the [PipelineConfig] probabilities.

use super::pipeline_market::build_market;
use super::prng::{Fnv64, Prng};
use crate::graph::{Edge, PoolGraph};
use crate::landing::auction::{AuctionModel, BidOutcome};
use crate::landing::ledger::{Ledger, LedgerRecord, balance_delta_wei};
use crate::landing::safety::{MAX_TARGET_BLOCKS_AHEAD, BundleIntent, SafetyConfig, SafetyGuard, SendMode, SendPermit, SimVerification, utc_day};
use crate::limits::*;
use crate::state::updater::{GraphUpdater, UpdateResult, topics};
use crate::strategy::hot_reload::{ParamsReloader, ReloadOutcome, write_bytes_atomic};
use crate::strategy::{SearchArena, StrategyParams, VenueMath, plan, refresh_edge_rates, refresh_pool_edges};
use crate::types::*;
use crate::venues::{ExactVenueMath, apply_swap, quote_pool};
use alloy_primitives::{Address, B256, Bytes, Log, U256};
use alloy_sol_types::SolEvent;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Ring size: the fork block plus MAX_REORG_DEPTH blocks above it.
const RING: usize = MAX_REORG_DEPTH + 1;
const GWEI: u128 = 1_000_000_000;
const PRIORITY_FEE_WEI: u128 = GWEI;
const MAX_FLASH_WEI: u128 = 1_000 * 1_000_000_000_000_000_000;
const MIN_GAS: u64 = 120_000;
const BLOCK_SECONDS: u64 = 12;
const SECONDS_PER_DAY: u64 = 86_400;
const MAX_SENDS_PER_TICK: usize = 2;
const MAX_LANDINGS_PER_BLOCK: usize = 4;
const WALLET_START_WEI: u128 = 1_000_000_000_000_000_000_000_000;
const FIRST_BLOCK: u64 = 1_000;
const ALL_NODES: usize = 3;
const MAX_NOTES: usize = 24;
const PARAMS_FILE_CAP: usize = 16 * 1024;

// ---------------------------------------------------------------------------------------------
// Configuration and report
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PipelineConfig {
    /// Market size: 1 = about 80 pools over 14 tokens.
    pub scale: usize,
    /// Upper bound of random traffic swaps per block.
    pub max_swaps_per_block: u64,
    /// Share of traffic swaps that are whales (up to a quarter of the pool depth), in bps.
    pub whale_bps: u32,
    /// Per-block chance of a JIT mint/burn storm on a concentrated pool.
    pub jit_bps: u32,
    /// Per-block chance of a vault yield / deposit-flag flip (poll patch).
    pub vault_poll_bps: u32,
    /// Per-swap chance that a V4 pool flips its dynamic fee.
    pub v4_fee_flip_bps: u32,
    /// Per-tick chance of a reorg (depth uniform in 1..=MAX_REORG_DEPTH).
    pub reorg_bps: u32,
    pub kill_flip_bps: u32,
    pub kill_file_bps: u32,
    pub reload_bps: u32,
    pub node_flip_bps: u32,
    pub spike_bps: u32,
    pub day_jump_bps: u32,
    /// Per-landing chance that the builder takes far more than the bid (loss-cap driver).
    pub overpay_bps: u32,
    /// Per-send chance of a broken pre-send simulation.
    pub bad_sim_bps: u32,
    /// Per-send chance of a bad target (stale, equal to head, or too far).
    pub bad_target_bps: u32,
    /// Chance that a block is built by one of our builders.
    pub built_by_ours_bps: u32,
    pub daily_loss_cap_wei: u128,
    pub max_pending_bundles: usize,
    /// Mirror receipts into a real on-disk ledger and check its lifetime PnL.
    pub ledger: bool,
    /// Returns the process allocation counter; None disables the allocation proof.
    pub alloc_probe: Option<fn() -> u64>,
}

impl PipelineConfig {
    /// Everything on: reorgs, kill switch, reloads, failover, fee spikes, day rollovers, loss shocks.
    pub fn chaos() -> Self {
        Self {
            scale: 1,
            max_swaps_per_block: 14,
            whale_bps: 400,
            jit_bps: 350,
            vault_poll_bps: 600,
            v4_fee_flip_bps: 600,
            reorg_bps: 700,
            kill_flip_bps: 250,
            kill_file_bps: 120,
            reload_bps: 700,
            node_flip_bps: 500,
            spike_bps: 250,
            day_jump_bps: 150,
            overpay_bps: 500,
            bad_sim_bps: 300,
            bad_target_bps: 400,
            built_by_ours_bps: 6_000,
            daily_loss_cap_wei: 50_000_000_000_000_000,
            max_pending_bundles: 8,
            ledger: true,
            alloc_probe: None,
        }
    }

    /// Traffic only: no reorgs and no operational faults.
    pub fn calm() -> Self {
        Self {
            reorg_bps: 0,
            kill_flip_bps: 0,
            kill_file_bps: 0,
            reload_bps: 0,
            node_flip_bps: 0,
            spike_bps: 0,
            day_jump_bps: 0,
            overpay_bps: 0,
            bad_sim_bps: 0,
            bad_target_bps: 0,
            ..Self::chaos()
        }
    }

    /// Cheap variant for the standalone dst command.
    pub fn small() -> Self {
        Self { max_swaps_per_block: 8, ledger: false, ..Self::chaos() }
    }
}

/// One invariant family. Each variant is one named check of the Checker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Inv {
    NoPanic = 1,
    ArenaClean,
    EdgeRates,
    ZeroInputQuote,
    RouteSanity,
    StateMatchesTruth,
    TickTables,
    ReorgRollback,
    SafetyGates,
    Nonce,
    Pnl,
    LedgerMirror,
    PendingBookkeeping,
    AuctionFinite,
    ChainMonotonic,
    Params,
    ReorgDetected,
    NoOutageActivity,
    Determinism,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct PipelineDstReport {
    pub seed: u64,
    pub ticks: u64,
    pub state_hash: u64,
    pub blocks: u64,
    pub reorgs: u64,
    pub max_reorg_depth: u64,
    pub plans: u64,
    pub routes: u64,
    pub sends: u64,
    pub denials: u64,
    pub landed: u64,
    pub landed_reverted: u64,
    pub missed: u64,
    pub unwound_receipts: u64,
    pub jit_mints: u64,
    pub tick_evictions: u64,
    pub underflow_swaps: u64,
    pub traffic_swaps: u64,
    pub route_steps: u64,
    pub venue_kinds_in_routes: u64,
    pub hot_reload_applied: u64,
    pub hot_reload_rejected: u64,
    pub kill_ticks: u64,
    pub loss_cap_ticks: u64,
    pub day_rollovers: u64,
    pub rpc_failovers: u64,
    pub outages: u64,
    pub invariant_checks: u64,
    pub violations: u64,
    /// Inv code of the first violation (0 = none).
    pub first_violation: u8,
    pub engine_allocs: u64,
    pub realized_pnl: i128,
}

// ---------------------------------------------------------------------------------------------
// Hashing and event encoding helpers
// ---------------------------------------------------------------------------------------------

fn h_u256(h: &mut Fnv64, v: U256) {
    for l in v.as_limbs() {
        h.write_u64(*l);
    }
}

fn h_ticks(h: &mut Fnv64, count: u16, ticks: &[TickEntry]) {
    h.write_u64(count as u64);
    for t in &ticks[..(count as usize).min(ticks.len())] {
        h.write_u64(t.tick as u32 as u64);
        h.write_i128(t.liquidity_net);
    }
}

/// Hash of every field of a pool.
pub fn hash_pool(h: &mut Fnv64, p: &PoolEntry) {
    h.write_u64(p.id.0 as u64);
    h.write_bool(p.active);
    match &p.data {
        PoolData::UniV2(s) => {
            h.write_u128(s.reserve0);
            h.write_u128(s.reserve1);
            h.write_u64(s.fee_ppm as u64);
        }
        PoolData::UniV3(s) => {
            h_u256(h, s.sqrt_price_x96);
            h.write_u128(s.liquidity);
            h.write_u64(s.tick as u32 as u64);
            h.write_u64(s.fee_ppm as u64);
            h_ticks(h, s.tick_count, &s.ticks);
        }
        PoolData::UniV4(s) => {
            h_u256(h, s.sqrt_price_x96);
            h.write_u128(s.liquidity);
            h.write_u64(s.tick as u32 as u64);
            h.write_u64(s.fee_ppm as u64);
            h.write_u64(s.swap_fee_ppm as u64);
            h_ticks(h, s.tick_count, &s.ticks);
        }
        PoolData::CurveStable(s) => {
            for k in 0..MAX_CURVE_COINS {
                h_u256(h, s.balances[k]);
            }
        }
        PoolData::CurveCrypto(s) => {
            for k in 0..MAX_CURVE_COINS {
                h_u256(h, s.balances[k]);
                h_u256(h, s.price_scales[k]);
            }
            h_u256(h, s.d);
        }
        PoolData::BalancerV2(s) => {
            for k in 0..MAX_CURVE_COINS {
                h_u256(h, s.balances[k]);
            }
        }
        PoolData::Erc4626(s) => {
            h_u256(h, s.total_assets);
            h_u256(h, s.total_supply);
            h.write_u8(s.virtual_offset);
        }
        PoolData::LitePsm(s) => {
            h.write_u128(s.tin);
            h.write_u128(s.tout);
            h.write_u128(s.gem_balance);
            h.write_u128(s.dai_balance);
        }
        PoolData::RingV2(s) => {
            h.write_u128(s.v2.reserve0);
            h.write_u128(s.v2.reserve1);
            h.write_u64(s.v2.fee_ppm as u64);
            h.write_u128(s.backing0);
            h.write_u128(s.backing1);
        }
        PoolData::FluidDex(s) => {
            h.write_u128(s.col_r0);
            h.write_u128(s.col_r1);
            h.write_u128(s.col_i0);
            h.write_u128(s.col_i1);
            h.write_u128(s.debt_r0);
            h.write_u128(s.debt_r1);
            h.write_u128(s.debt_i0);
            h.write_u128(s.debt_i1);
            h.write_u64(s.fee_ppm as u64);
        }
        PoolData::Ekubo(s) => {
            h_u256(h, s.sqrt_ratio_x128);
            h.write_u128(s.liquidity);
            h.write_u64(s.tick as u32 as u64);
            h.write_u64(s.fee_x64);
            h_ticks(h, s.tick_count, &s.ticks);
        }
        PoolData::BalancerV3(s) => {
            for k in 0..MAX_CURVE_COINS {
                h_u256(h, s.balances[k]);
                h_u256(h, s.balances_scaled18[k]);
            }
        }
        PoolData::MaverickV2(s) => {
            h.write_u64(s.active_tick as u32 as u64);
            h.write_u64(s.fee_a_in);
            h.write_u64(s.fee_b_in);
            h.write_u64(s.bin_count as u64);
            for k in 0..(s.bin_count as usize).min(s.bins.len()) {
                h.write_u64(s.bins[k].tick as u32 as u64);
                h.write_u128(s.bins[k].reserve_a);
                h.write_u128(s.bins[k].reserve_b);
            }
        }
    }
}

fn digest_graph_pools(g: &PoolGraph) -> u64 {
    let mut h = Fnv64::new();
    for i in 0..g.pool_count {
        if let Some(p) = g.pools[i].as_ref() {
            hash_pool(&mut h, p);
        }
    }
    h.finish()
}

fn digest_edges(g: &PoolGraph) -> u64 {
    let mut h = Fnv64::new();
    for e in &g.edges[..g.edge_count] {
        h.write_u64(e.neg_log_rate.to_bits());
        h.write_bool(e.active);
    }
    h.finish()
}

fn w_u(v: U256) -> [u8; 32] {
    v.to_be_bytes::<32>()
}

/// A sign-extended 256-bit word of a signed value.
fn w_i(v: i128) -> [u8; 32] {
    let mut w = if v < 0 { [0xff; 32] } else { [0u8; 32] };
    w[16..].copy_from_slice(&v.to_be_bytes());
    w
}

fn w_n(v: u128) -> [u8; 32] {
    w_u(U256::from(v))
}

fn t_addr(a: Address) -> B256 {
    a.into_word()
}

fn t_tick(t: i32) -> B256 {
    B256::from(w_i(t as i128))
}

fn mk_log(address: Address, topics: Vec<B256>, words: &[[u8; 32]]) -> Log {
    let mut data = Vec::with_capacity(words.len() * 32);
    for w in words {
        data.extend_from_slice(w);
    }
    Log::new_unchecked(address, topics, Bytes::from(data))
}

fn u256_sat(x: U256) -> u128 {
    x.saturating_to::<u128>()
}

// ---------------------------------------------------------------------------------------------
// Chain and bundle types shared by World and Engine
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHdr {
    pub number: u64,
    pub hash: B256,
    pub parent: B256,
    pub ts: u64,
    pub base_fee: u128,
}

#[derive(Clone, Copy, Debug)]
struct Landing {
    tx_hash: B256,
    success: bool,
    gas_used: u64,
    eff_gas_price: u128,
    coinbase_bid: u128,
    pre_eth: u128,
    pre_weth: u128,
    post_eth: u128,
    post_weth: u128,
}

/// What happened to one of our bundles at block `block`.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // fields kept for failure reports and debugging
struct BundleResult {
    bundle_id: u64,
    block: u64,
    built_by_ours: bool,
    rival_wei: u128,
    landed: Option<Landing>,
}

/// A pool replaced wholesale by a poll (vault yield, deposit-flag flip), not by logs.
#[derive(Clone, Copy)]
struct PollPatch {
    pool_idx: u16,
    entry: PoolEntry,
}

#[derive(Clone, Copy, Default)]
#[allow(dead_code)] // fields kept for failure reports and debugging
struct Receipt {
    bundle_id: u64,
    pnl: i128,
    ts: u64,
}

#[derive(Clone, Copy)]
struct RingEntry {
    hdr: BlockHdr,
    pool_digest: u64,
    edge_digest: u64,
    receipt_count: usize,
    receipts: [Receipt; MAX_LANDINGS_PER_BLOCK],
}

const ZERO_HDR: BlockHdr = BlockHdr { number: 0, hash: B256::ZERO, parent: B256::ZERO, ts: 0, base_fee: 0 };

#[derive(Clone, Copy)]
#[allow(dead_code)] // fields kept for failure reports and debugging
struct Attempt {
    authorized: bool,
    denial: &'static str,
    net_profit: i128,
    base_fee: u128,
    max_fee: u128,
    gas_limit: u64,
    bid_wei: u128,
    target: u64,
    sim_target: u64,
    head: u64,
    sim_ok: bool,
    profit_guard: bool,
    route_idx: usize,
    bundle_id: u64,
    nonce: u64,
    gross: u128,
    min_profit: u128,
    route_pools: usize,
    pending_before: usize,
    sim_gas: u64,
}

const NO_ATTEMPT: Attempt = Attempt {
    authorized: false,
    denial: "",
    net_profit: 0,
    base_fee: 0,
    max_fee: 0,
    gas_limit: 0,
    bid_wei: 0,
    target: 0,
    sim_target: 0,
    head: 0,
    sim_ok: true,
    profit_guard: true,
    route_idx: 0,
    bundle_id: 0,
    nonce: 0,
    gross: 0,
    min_profit: 0,
    route_pools: 0,
    pending_before: 0,
    sim_gas: 0,
};

/// Faults injected into one decision.
#[derive(Clone, Copy, Default)]
struct DecideFaults {
    /// 0 none, 1 stale (sim target differs), 2 target equals head, 3 too far, 4 two ahead (allowed).
    bad_target: u8,
    bad_sim: u8, // 0 none, 1 sim failed, 2 no profit guard, 3 zero gas
}

struct Pending {
    permit: SendPermit,
    bundle_id: u64,
    target: u64,
    bid_wei: u128,
    gross: u128,
}

// ---------------------------------------------------------------------------------------------
// Engine: fixed buffers, no allocation on the block / decision path
// ---------------------------------------------------------------------------------------------

#[allow(dead_code)] // fields kept for failure reports and debugging
struct Engine {
    graph: Box<PoolGraph>,
    arena: Box<SearchArena>,
    updater: Box<GraphUpdater>,
    guard: SafetyGuard,
    auction: AuctionModel,
    reloader: ParamsReloader,
    ring: [RingEntry; RING],
    ring_len: usize,
    ring_start: usize,
    snaps: Box<[PoolEntry]>,
    pool_count: usize,
    pending: [Option<Pending>; MAX_PENDING_BUNDLES],
    ctx: Box<PlanContext>,
    plan_out: Box<PlanOutput>,
    res: UpdateResult,
    attempts: [Attempt; MAX_SENDS_PER_TICK],
    attempt_count: usize,
    nonce: u64,
    lifetime_pnl: i128,
    fin_day: u64,
    fin_day_pnl: i128,
    /// Landings of the last on_block call, drained by the ledger mirror.
    new_landings: [(u64, u64, Landing, i128); MAX_LANDINGS_PER_BLOCK],
    new_landing_count: usize,
    missed_last: u32,
    max_pending: usize,
}

#[derive(Clone, Copy, Default)]
struct BlockOutcome {
    reorg_depth: usize,
    unwound: usize,
    rollback_digest_ok: bool,
    parent_unknown: bool,
    touched: usize,
    landed: u32,
    reverted: u32,
    missed: u32,
}

impl Engine {
    fn new(graph: Box<PoolGraph>, cfg: &PipelineConfig, dir: &Path, genesis: BlockHdr) -> Self {
        let pool_count = graph.pool_count;
        assert!(pool_count > 0 && pool_count <= MAX_POOLS);
        assert!(cfg.max_pending_bundles >= 1 && cfg.max_pending_bundles <= MAX_PENDING_BUNDLES);
        let mut updater = GraphUpdater::new_boxed();
        updater.rebuild(&graph);
        let mut sc = SafetyConfig::new(dir, SendMode::Live);
        sc.max_daily_loss_wei = cfg.daily_loss_cap_wei;
        sc.max_pending_bundles = cfg.max_pending_bundles;
        let guard = SafetyGuard::new(sc);
        let reloader = ParamsReloader::new(dir.join("params.json"), StrategyParams::default());
        let mut snaps = Vec::with_capacity(RING * pool_count);
        for _ in 0..RING {
            for i in 0..pool_count {
                snaps.push(*graph.pools[i].as_ref().expect("pool"));
            }
        }
        let mut e = Self {
            graph,
            arena: SearchArena::new_boxed(),
            updater,
            guard,
            auction: AuctionModel::default(),
            reloader,
            ring: [RingEntry { hdr: ZERO_HDR, pool_digest: 0, edge_digest: 0, receipt_count: 0, receipts: [Receipt::default(); MAX_LANDINGS_PER_BLOCK] }; RING],
            ring_len: 0,
            ring_start: 0,
            snaps: snaps.into_boxed_slice(),
            pool_count,
            pending: [const { None }; MAX_PENDING_BUNDLES],
            ctx: Box::new(PlanContext::default()),
            plan_out: Box::new(PlanOutput::default()),
            res: UpdateResult::default(),
            attempts: [NO_ATTEMPT; MAX_SENDS_PER_TICK],
            attempt_count: 0,
            nonce: 0,
            lifetime_pnl: 0,
            fin_day: utc_day(genesis.ts),
            fin_day_pnl: 0,
            new_landings: [(0, 0, Landing { tx_hash: B256::ZERO, success: false, gas_used: 0, eff_gas_price: 0, coinbase_bid: 0, pre_eth: 0, pre_weth: 0, post_eth: 0, post_weth: 0 }, 0); MAX_LANDINGS_PER_BLOCK],
            new_landing_count: 0,
            missed_last: 0,
            max_pending: cfg.max_pending_bundles,
        };
        e.push_entry(genesis, 0, [Receipt::default(); MAX_LANDINGS_PER_BLOCK]);
        e
    }

    #[inline]
    fn slot(&self, k: usize) -> usize {
        (self.ring_start + k) % RING
    }

    fn head(&self) -> &RingEntry {
        assert!(self.ring_len > 0);
        &self.ring[self.slot(self.ring_len - 1)]
    }

    fn snap_range(&self, slot: usize) -> core::ops::Range<usize> {
        slot * self.pool_count..(slot + 1) * self.pool_count
    }

    /// Evict the oldest entry when full (finalizing its receipts), then append with a state snapshot.
    fn push_entry(&mut self, hdr: BlockHdr, receipt_count: usize, receipts: [Receipt; MAX_LANDINGS_PER_BLOCK]) {
        if self.ring_len == RING {
            let old = self.ring[self.ring_start];
            for r in &old.receipts[..old.receipt_count] {
                let day = utc_day(r.ts);
                if day != self.fin_day {
                    self.fin_day = day;
                    self.fin_day_pnl = 0;
                }
                self.fin_day_pnl = self.fin_day_pnl.saturating_add(r.pnl);
            }
            self.ring_start = (self.ring_start + 1) % RING;
            self.ring_len -= 1;
        }
        let slot = self.slot(self.ring_len);
        self.ring_len += 1;
        let range = self.snap_range(slot);
        for i in 0..self.pool_count {
            self.snaps[range.start + i] = *self.graph.pools[i].as_ref().expect("pool");
        }
        self.ring[slot] = RingEntry { hdr, pool_digest: digest_graph_pools(&self.graph), edge_digest: digest_edges(&self.graph), receipt_count, receipts };
    }

    /// Realized PnL of the UTC day containing `day`: finalized part plus the ring.
    fn canonical_daily(&self, day: u64) -> i128 {
        let mut s: i128 = if self.fin_day == day { self.fin_day_pnl } else { 0 };
        for k in 0..self.ring_len {
            let e = &self.ring[self.slot(k)];
            for r in &e.receipts[..e.receipt_count] {
                if utc_day(r.ts) == day {
                    s = s.saturating_add(r.pnl);
                }
            }
        }
        s
    }

    fn mark_touched(&mut self, pool: usize) {
        assert!(pool < self.pool_count);
        let id = PoolId(pool as u16);
        if self.res.touched[..self.res.count].contains(&id) {
            return;
        }
        if self.res.count < MAX_TOUCHED_POOLS {
            self.res.touched[self.res.count] = id;
            self.res.count += 1;
        } else {
            self.res.overflowed = true;
        }
    }

    /// Process one block: reorg handling, logs, polls, edge refresh, bundle results, ring push.
    fn on_block(&mut self, b: &BlockHdr, logs: &[Log], patches: &[PollPatch], results: &[BundleResult]) -> BlockOutcome {
        let mut out = BlockOutcome { rollback_digest_ok: true, ..Default::default() };
        self.new_landing_count = 0;
        let head = *self.head();
        let extends = b.number == head.hdr.number + 1 && b.parent == head.hdr.hash;
        if !extends {
            // Find the fork block: the entry the new block builds on.
            let mut fork = None;
            for k in (0..self.ring_len).rev() {
                let e = &self.ring[self.slot(k)];
                if e.hdr.hash == b.parent && e.hdr.number + 1 == b.number {
                    fork = Some(k);
                    break;
                }
            }
            let Some(k) = fork else {
                out.parent_unknown = true;
                return out;
            };
            out.reorg_depth = self.ring_len - 1 - k;
            for j in (k + 1..self.ring_len).rev() {
                let e = self.ring[self.slot(j)];
                for r in &e.receipts[..e.receipt_count] {
                    self.nonce = self.nonce.checked_sub(1).expect("unwound receipt had consumed a nonce");
                    self.lifetime_pnl = self.lifetime_pnl.saturating_sub(r.pnl);
                    out.unwound += 1;
                }
            }
            self.ring_len = k + 1;
            let slot = self.slot(k);
            let range = self.snap_range(slot);
            for i in 0..self.pool_count {
                let snap = self.snaps[range.start + i];
                let (mut ha, mut hb) = (Fnv64::new(), Fnv64::new());
                hash_pool(&mut ha, self.graph.pools[i].as_ref().expect("pool"));
                hash_pool(&mut hb, &snap);
                if ha.finish() != hb.finish() {
                    self.mark_touched(i);
                }
                self.graph.pools[i] = Some(snap);
            }
            refresh_edge_rates(&mut self.graph, &ExactVenueMath);
            let e = &self.ring[slot];
            out.rollback_digest_ok = digest_graph_pools(&self.graph) == e.pool_digest && digest_edges(&self.graph) == e.edge_digest;
        }
        self.updater.apply_logs_into(&mut self.graph, logs, &mut self.res);
        for p in patches {
            let i = p.pool_idx as usize;
            assert!(i < self.pool_count);
            self.graph.pools[i] = Some(p.entry);
            self.mark_touched(i);
        }
        if self.res.overflowed {
            refresh_edge_rates(&mut self.graph, &ExactVenueMath);
        } else {
            let n = self.res.count;
            let touched = self.res.touched;
            refresh_pool_edges(&mut self.graph, &ExactVenueMath, &touched[..n]);
        }
        out.touched = self.res.count;

        // Reconcile bundle results into receipts / auction / guard.
        let mut receipts = [Receipt::default(); MAX_LANDINGS_PER_BLOCK];
        let mut rc = 0usize;
        for r in results {
            let Some(pos) = self.pending.iter().position(|p| p.as_ref().is_some_and(|p| p.bundle_id == r.bundle_id)) else { continue };
            let p = self.pending[pos].take().expect("pending");
            let (bid, gross) = (p.bid_wei, p.gross);
            self.guard.finish_bundle(p.permit);
            self.auction.observe(&BidOutcome { bid_wei: bid, gross_profit_wei: gross, observed_rival_wei: 0, built_by_our_builders: r.built_by_ours, landed: r.landed.is_some() });
            match r.landed {
                Some(l) if rc < MAX_LANDINGS_PER_BLOCK => {
                    let pnl = balance_delta_wei(l.pre_eth, l.pre_weth, l.post_eth, l.post_weth);
                    receipts[rc] = Receipt { bundle_id: r.bundle_id, pnl, ts: b.ts };
                    self.new_landings[self.new_landing_count] = (r.bundle_id, b.number, l, pnl);
                    self.new_landing_count += 1;
                    rc += 1;
                    self.nonce += 1;
                    self.lifetime_pnl = self.lifetime_pnl.saturating_add(pnl);
                    if l.success {
                        out.landed += 1;
                    } else {
                        out.reverted += 1;
                    }
                }
                _ => out.missed += 1,
            }
        }
        self.push_entry(*b, rc, receipts);
        // The guard's daily PnL follows the canonical receipts (reorgs and day rollovers included).
        let day = utc_day(b.ts);
        let daily = self.canonical_daily(day);
        self.guard.restore_daily(day, daily);
        out
    }

    /// Plan on the current graph and try to send the best routes through the guard.
    fn decide(&mut self, f: &DecideFaults, rolls: &[u64; MAX_SENDS_PER_TICK]) {
        let head = *self.head();
        let params = *self.reloader.params();
        let clamped = params.clamped();
        *self.ctx = PlanContext::default();
        self.ctx.block_number = head.hdr.number;
        self.ctx.base_fee_wei = head.hdr.base_fee;
        self.ctx.priority_fee_wei = PRIORITY_FEE_WEI;
        self.ctx.max_flash_weth = U256::from(MAX_FLASH_WEI);
        self.res.fill_context(&mut self.ctx);
        *self.plan_out = plan(&self.graph, &self.ctx, &params, &ExactVenueMath, &mut self.arena);
        self.attempt_count = 0;
        let n = self.plan_out.route_count.min(MAX_SENDS_PER_TICK);
        for r in 0..n {
            let route = self.plan_out.routes[r];
            let gross = u256_sat(route.expected_gross_profit);
            let gas = route.estimated_gas.max(MIN_GAS);
            let gas_price = head.hdr.base_fee + PRIORITY_FEE_WEI;
            let gas_cost = gas as u128 * gas_price;
            let bps = self.auction.optimal_bid_bps(gross, gas_cost, 0).min(clamped.max_bid_bps);
            if bps == 0 {
                continue;
            }
            let bid = AuctionModel::bid_wei_for_bps(gross, bps);
            let net = gross as i128 - bid as i128 - gas_cost as i128;
            let mut target = head.hdr.number + 1;
            let mut sim_target = target;
            match f.bad_target {
                1 => sim_target = target + 1,
                2 => {
                    target = head.hdr.number;
                    sim_target = target;
                }
                3 => {
                    target += 3 + rolls[r] % 4;
                    sim_target = target;
                }
                4 => {
                    target += 1;
                    sim_target = target;
                }
                _ => {}
            }
            let max_fee = head.hdr.base_fee * 2 + PRIORITY_FEE_WEI;
            let intent = BundleIntent { current_head: head.hdr.number, target_block: target, base_fee_wei: head.hdr.base_fee, max_fee_per_gas_wei: max_fee, gas_limit: gas };
            let sim = SimVerification {
                target_block: sim_target,
                sim_ok: f.bad_sim != 1,
                net_profit_wei: net,
                gas_used: if f.bad_sim == 3 { 0 } else { gas },
                bid_wei: bid,
                executor_has_profit_guard: f.bad_sim != 2,
            };
            let pending_before = self.guard.pending();
            let mut a = Attempt {
                authorized: false,
                denial: "",
                net_profit: net,
                base_fee: head.hdr.base_fee,
                max_fee,
                gas_limit: gas.max(sim.gas_used),
                bid_wei: bid,
                target,
                sim_target,
                head: head.hdr.number,
                sim_ok: sim.sim_ok,
                profit_guard: sim.executor_has_profit_guard,
                route_idx: r,
                bundle_id: 0,
                nonce: self.nonce,
                gross,
                min_profit: u256_sat(route.min_profit),
                route_pools: route.step_count,
                pending_before,
                sim_gas: sim.gas_used,
            };
            match self.guard.authorize_send(head.hdr.ts, &intent, &sim) {
                Ok(permit) => {
                    a.authorized = true;
                    a.bundle_id = permit.bundle_id();
                    let slot = self.pending.iter().position(|p| p.is_none()).expect("guard cap <= pending slots");
                    self.pending[slot] = Some(Pending { permit, bundle_id: a.bundle_id, target, bid_wei: bid, gross });
                }
                Err(d) => a.denial = d.code(),
            }
            self.attempts[self.attempt_count] = a;
            self.attempt_count += 1;
        }
    }

    /// Start a tick: forget the pools touched during the previous one.
    fn begin_tick(&mut self) {
        self.res = UpdateResult::default();
        self.attempt_count = 0;
    }

    fn pending_count(&self) -> usize {
        self.pending.iter().filter(|p| p.is_some()).count()
    }
}

// ---------------------------------------------------------------------------------------------
// World: independent ground truth
// ---------------------------------------------------------------------------------------------

struct SentBundle {
    bundle_id: u64,
    route: Box<PlannedRoute>,
    target: u64,
    nonce: u64,
    bid_wei: u128,
    min_profit: u128,
    gas_limit: u64,
    gross: u128,
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // fields kept for failure reports and debugging
struct WReceipt {
    block: u64,
    ts: u64,
    bundle_id: u64,
    gross: u128,
    cost: u128,
    pnl: i128,
}

struct WSnap {
    number: u64,
    state: Box<[PoolEntry]>,
}

enum RouteExec {
    Ok(u128),
    Revert,
    Malformed(&'static str),
}

/// One block as the Engine receives it.
struct ChainStep {
    hdr: BlockHdr,
    logs: Vec<Log>,
    patches: Vec<PollPatch>,
    results: Vec<BundleResult>,
}

#[derive(Default)]
struct WorldStats {
    jit_mints: u64,
    tick_evictions: u64,
    underflow_swaps: u64,
    traffic_swaps: u64,
    malformed: Vec<String>,
    day_rollovers: u64,
}

struct World {
    seed: u64,
    cfg: PipelineConfig,
    truth: Vec<PoolEntry>,
    snaps: Vec<WSnap>,
    edges: Vec<Edge>,
    edges_of: Vec<Vec<usize>>,
    token_addr: Vec<Address>,
    conc_pools: Vec<usize>,
    vault_pools: Vec<usize>,
    chain: Vec<BlockHdr>,
    branch: u64,
    receipts: Vec<WReceipt>,
    confirmed_ever_pnl: i128,
    confirmed_ever_count: u64,
    sent: Vec<SentBundle>,
    traffic: Prng,
    chain_rng: Prng,
    fault_rng: Prng,
    auction_rng: Prng,
    base_fee: u128,
    spike_left: u32,
    kill_atomic: bool,
    kill_file: PathBuf,
    kill_file_present: bool,
    nodes_up: [bool; ALL_NODES],
    primary: Option<usize>,
    params_path: PathBuf,
    expected_params: StrategyParams,
    expected_rejected: u64,
    write_counter: u64,
    stats: WorldStats,
    last_removed_receipts: usize,
}

fn in_bounds(t: i32) -> bool {
    (-887_272..=887_272).contains(&t)
}

/// Reference tick-table patch (straightforward Vec semantics, independent of the updater).
fn ref_patch(v: &mut Vec<TickEntry>, cur: i32, tick: i32, delta: i128, evictions: &mut u64) {
    let n = v.len();
    if n == 0 {
        return;
    }
    if let Some(k) = v.iter().position(|t| t.tick == tick) {
        v[k].liquidity_net = v[k].liquidity_net.saturating_add(delta);
        return;
    }
    let k = v.iter().position(|t| t.tick > tick).unwrap_or(n);
    if k == 0 || k == n {
        return;
    }
    let new = TickEntry { tick, liquidity_net: delta };
    if n < MAX_TICKS_PER_POOL {
        v.insert(k, new);
    } else {
        let d_lo = (v[0].tick as i64 - cur as i64).unsigned_abs();
        let d_hi = (v[n - 1].tick as i64 - cur as i64).unsigned_abs();
        if d_lo >= d_hi {
            v.remove(0);
            v.insert(k - 1, new);
        } else {
            v.pop();
            v.insert(k, new);
        }
        *evictions += 1;
    }
}

fn ref_liquidity_delta(liq: &mut u128, cur: i32, count: &mut u16, ticks: &mut [TickEntry; MAX_TICKS_PER_POOL], lower: i32, upper: i32, delta: i128, ev: &mut u64) {
    if lower >= upper || !in_bounds(lower) || !in_bounds(upper) {
        return;
    }
    if lower <= cur && cur < upper {
        *liq = if delta >= 0 { liq.saturating_add(delta as u128) } else { liq.saturating_sub(delta.unsigned_abs()) };
    }
    let mut v: Vec<TickEntry> = ticks[..*count as usize].to_vec();
    ref_patch(&mut v, cur, lower, delta, ev);
    ref_patch(&mut v, cur, upper, -delta, ev);
    ticks[..v.len()].copy_from_slice(&v);
    *count = v.len() as u16;
}

fn is_conc(p: &PoolEntry) -> bool {
    matches!(p.data, PoolData::UniV3(_) | PoolData::UniV4(_))
}

fn has_extreme_net(p: &PoolEntry) -> bool {
    let (n, t) = match &p.data {
        PoolData::UniV3(s) => (s.tick_count, &s.ticks),
        PoolData::UniV4(s) => (s.tick_count, &s.ticks),
        _ => return false,
    };
    t[..n as usize].iter().any(|e| e.liquidity_net == i128::MIN || e.liquidity_net == i128::MAX)
}

fn rate_hash(seed: u64, a: u64, b: u64) -> B256 {
    let mut r = Prng::stream(seed ^ 0x9e37_79b9_7f4a_7c15, a ^ b.rotate_left(32));
    let mut o = [0u8; 32];
    for k in 0..4 {
        o[k * 8..k * 8 + 8].copy_from_slice(&r.next_u64().to_be_bytes());
    }
    B256::from(o)
}

impl World {
    fn new(seed: u64, cfg: &PipelineConfig, graph: &PoolGraph, dir: &Path, genesis: BlockHdr, kill_file: PathBuf) -> Self {
        let truth: Vec<PoolEntry> = (0..graph.pool_count).map(|i| *graph.pools[i].as_ref().expect("pool")).collect();
        let edges: Vec<Edge> = graph.edges[..graph.edge_count].to_vec();
        let mut edges_of = vec![Vec::new(); truth.len()];
        for (i, e) in edges.iter().enumerate() {
            edges_of[e.pool_id.0 as usize].push(i);
        }
        assert!(edges_of.iter().all(|v| !v.is_empty()), "every pool has an edge");
        let token_addr: Vec<Address> = (0..graph.token_count).map(|i| graph.tokens[i].address).collect();
        let conc_pools = (0..truth.len()).filter(|&i| is_conc(&truth[i])).collect();
        let vault_pools = (0..truth.len()).filter(|&i| matches!(truth[i].data, PoolData::Erc4626(_))).collect();
        let mut w = Self {
            seed,
            cfg: cfg.clone(),
            truth,
            snaps: Vec::new(),
            edges,
            edges_of,
            token_addr,
            conc_pools,
            vault_pools,
            chain: vec![genesis],
            branch: 0,
            receipts: Vec::new(),
            confirmed_ever_pnl: 0,
            confirmed_ever_count: 0,
            sent: Vec::new(),
            traffic: Prng::stream(seed, 1),
            chain_rng: Prng::stream(seed, 2),
            fault_rng: Prng::stream(seed, 3),
            auction_rng: Prng::stream(seed, 4),
            base_fee: 12 * GWEI,
            spike_left: 0,
            kill_atomic: false,
            kill_file,
            kill_file_present: false,
            nodes_up: [true; ALL_NODES],
            primary: Some(0),
            params_path: dir.join("params.json"),
            expected_params: StrategyParams::default(),
            expected_rejected: 0,
            write_counter: 0,
            stats: WorldStats::default(),
            last_removed_receipts: 0,
        };
        w.snapshot(genesis.number);
        w
    }

    fn head(&self) -> BlockHdr {
        *self.chain.last().expect("genesis")
    }

    fn snapshot(&mut self, number: u64) {
        self.snaps.push(WSnap { number, state: self.truth.clone().into_boxed_slice() });
        if self.snaps.len() > RING + 2 {
            self.snaps.remove(0);
        }
    }

    fn wallet(&self) -> (u128, u128) {
        let (mut cost, mut gross) = (0u128, 0u128);
        for r in &self.receipts {
            cost = cost.saturating_add(r.cost);
            gross = gross.saturating_add(r.gross);
        }
        (WALLET_START_WEI.saturating_sub(cost), gross)
    }

    fn kill_active(&self) -> bool {
        self.kill_atomic || self.kill_file_present
    }

    fn daily_pnl(&self, day: u64) -> i128 {
        self.receipts.iter().filter(|r| utc_day(r.ts) == day).map(|r| r.pnl).sum()
    }

    // ---- venue traffic -------------------------------------------------------------------

    fn in_depth(&self, pi: usize, e: &Edge) -> f64 {
        let (i, _j) = (e.coin_i as usize, e.coin_j as usize);
        let d = match &self.truth[pi].data {
            PoolData::UniV2(s) => (if e.zero_for_one { s.reserve0 } else { s.reserve1 }) as f64,
            PoolData::UniV3(s) => conc_depth(s.sqrt_price_x96, s.liquidity, e.zero_for_one),
            PoolData::UniV4(s) => conc_depth(s.sqrt_price_x96, s.liquidity, e.zero_for_one),
            PoolData::CurveStable(s) => f64::from(s.balances[i]),
            PoolData::CurveCrypto(s) => f64::from(s.balances[i]),
            PoolData::BalancerV2(s) => f64::from(s.balances[i]),
            PoolData::Erc4626(s) => f64::from(if e.zero_for_one { s.total_assets } else { s.total_supply }),
            PoolData::LitePsm(s) => {
                if e.zero_for_one {
                    (s.dai_balance / (s.to18.max(1) as u128)) as f64
                } else {
                    (s.gem_balance.saturating_mul(s.to18.max(1) as u128)) as f64
                }
            }
            PoolData::RingV2(s) => (if e.zero_for_one { s.v2.reserve0 } else { s.v2.reserve1 }) as f64,
            PoolData::FluidDex(s) => {
                let r = if e.zero_for_one { s.col_r0.saturating_add(s.debt_r0) } else { s.col_r1.saturating_add(s.debt_r1) };
                r as f64
            }
            PoolData::Ekubo(s) => (s.liquidity as f64).max(1_000.0),
            PoolData::BalancerV3(s) => f64::from(s.balances[i]),
            PoolData::MaverickV2(s) => {
                let mut tot = 0u128;
                for k in 0..(s.bin_count as usize).min(s.bins.len()) {
                    tot = tot.saturating_add(if e.zero_for_one { s.bins[k].reserve_a } else { s.bins[k].reserve_b });
                }
                tot as f64
            }
        };
        d.max(1_000.0)
    }

    /// Swap on the truth and emit the log the chain would. None if the pool cannot trade it.
    fn exec_swap(&mut self, pi: usize, ei: usize, amount_in: U256, logs: &mut Vec<Log>) -> Option<U256> {
        let edge = self.edges[ei];
        let out = quote_pool(&self.truth[pi], &edge, amount_in);
        if out.is_zero() {
            return None;
        }
        let before = self.truth[pi];
        if has_extreme_net(&before) {
            self.stats.underflow_swaps += 1;
        }
        apply_swap(&mut self.truth[pi], &edge, amount_in, out);
        self.emit_swap(pi, &before, &edge, amount_in, out, logs);
        Some(out)
    }

    fn emit_swap(&mut self, pi: usize, before: &PoolEntry, edge: &Edge, amt_in: U256, amt_out: U256, logs: &mut Vec<Log>) {
        let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
        let addr = before.address;
        let sender = Address::from([0x5e; 20]);
        let sat = |x: U256| -> i128 { u256_sat(x).min(i128::MAX as u128) as i128 };
        let (a0, a1) = if edge.zero_for_one { (sat(amt_in), -sat(amt_out)) } else { (-sat(amt_out), sat(amt_in)) };
        let log = match (&before.data, &mut self.truth[pi].data) {
            (PoolData::UniV2(_), PoolData::UniV2(a)) => mk_log(addr, vec![topics::v2_sync()], &[w_n(a.reserve0), w_n(a.reserve1)]),
            (PoolData::UniV3(_), PoolData::UniV3(a)) => mk_log(
                addr,
                vec![topics::v3_swap(), t_addr(sender), t_addr(sender)],
                &[w_i(a0), w_i(a1), w_u(a.sqrt_price_x96), w_n(a.liquidity), w_i(a.tick as i128)],
            ),
            (PoolData::UniV4(_), PoolData::UniV4(a)) => {
                // The event carries the effective fee; the engine stores it as swap_fee_ppm.
                a.swap_fee_ppm = a.effective_fee_ppm();
                mk_log(
                    addr,
                    vec![topics::v4_swap(), a.pool_id, t_addr(sender)],
                    &[w_i(a0), w_i(a1), w_u(a.sqrt_price_x96), w_n(a.liquidity), w_i(a.tick as i128), w_n(a.swap_fee_ppm as u128)],
                )
            }
            (PoolData::CurveStable(b), PoolData::CurveStable(a)) => {
                let din = a.balances[i].saturating_sub(b.balances[i]);
                let dout = b.balances[j].saturating_sub(a.balances[j]);
                mk_log(addr, vec![topics::StableEv::SIGNATURE_HASH, t_addr(sender)], &[w_n(i as u128), w_u(din), w_n(j as u128), w_u(dout)])
            }
            (PoolData::CurveCrypto(b), PoolData::CurveCrypto(a)) => {
                let din = a.balances[i].saturating_sub(b.balances[i]);
                let dout = b.balances[j].saturating_sub(a.balances[j]);
                if a.n_coins == 3 {
                    let packed = a.price_scales[1] | (a.price_scales[2] << 128);
                    mk_log(
                        addr,
                        vec![topics::TriEv::SIGNATURE_HASH, t_addr(sender)],
                        &[w_n(i as u128), w_u(din), w_n(j as u128), w_u(dout), w_n(0), w_u(packed)],
                    )
                } else {
                    mk_log(addr, vec![topics::CryptoEv::SIGNATURE_HASH, t_addr(sender)], &[w_n(i as u128), w_u(din), w_n(j as u128), w_u(dout)])
                }
            }
            (PoolData::BalancerV2(b), PoolData::BalancerV2(a)) => {
                let din = a.balances[i].saturating_sub(b.balances[i]);
                let dout = b.balances[j].saturating_sub(a.balances[j]);
                mk_log(
                    addr,
                    vec![topics::BalEv::SIGNATURE_HASH, a.pool_id, t_addr(b.token_addrs[i]), t_addr(b.token_addrs[j])],
                    &[w_u(din), w_u(dout)],
                )
            }
            (PoolData::Erc4626(b), PoolData::Erc4626(a)) => {
                let assets = a.total_assets.abs_diff(b.total_assets);
                let shares = a.total_supply.abs_diff(b.total_supply);
                if edge.zero_for_one {
                    mk_log(addr, vec![topics::DepositEv::SIGNATURE_HASH, t_addr(sender), t_addr(sender)], &[w_u(assets), w_u(shares)])
                } else {
                    mk_log(addr, vec![topics::WithdrawEv::SIGNATURE_HASH, t_addr(sender), t_addr(sender), t_addr(sender)], &[w_u(assets), w_u(shares)])
                }
            }
            (PoolData::LitePsm(b), PoolData::LitePsm(a)) => {
                let d_gem = a.gem_balance.abs_diff(b.gem_balance);
                let d_dai = a.dai_balance.abs_diff(b.dai_balance);
                if d_gem > 0 {
                    let (from, to) = if a.gem_balance > b.gem_balance { (sender, a.pocket) } else { (a.pocket, sender) };
                    logs.push(mk_log(before.token0_addr, vec![topics::erc20_transfer(), t_addr(from), t_addr(to)], &[w_n(d_gem)]));
                }
                if d_dai > 0 {
                    let (from, to) = if a.dai_balance > b.dai_balance { (sender, addr) } else { (addr, sender) };
                    logs.push(mk_log(before.token1_addr, vec![topics::erc20_transfer(), t_addr(from), t_addr(to)], &[w_n(d_dai)]));
                }
                return;
            }
            (PoolData::RingV2(b), PoolData::RingV2(a)) => {
                logs.push(mk_log(addr, vec![topics::v2_sync()], &[w_n(a.v2.reserve0), w_n(a.v2.reserve1)]));
                let d0 = a.backing0.abs_diff(b.backing0);
                let d1 = a.backing1.abs_diff(b.backing1);
                if d0 > 0 {
                    let (from, to) = if a.backing0 > b.backing0 { (sender, a.fw0) } else { (a.fw0, sender) };
                    logs.push(mk_log(before.token0_addr, vec![topics::erc20_transfer(), t_addr(from), t_addr(to)], &[w_n(d0)]));
                }
                if d1 > 0 {
                    let (from, to) = if a.backing1 > b.backing1 { (sender, a.fw1) } else { (a.fw1, sender) };
                    logs.push(mk_log(before.token1_addr, vec![topics::erc20_transfer(), t_addr(from), t_addr(to)], &[w_n(d1)]));
                }
                return;
            }
            (PoolData::FluidDex(_), PoolData::FluidDex(_)) => {
                logs.push(mk_log(addr, vec![topics::fluid_swap()], &[w_n(u128::from(edge.zero_for_one)), w_u(amt_in), w_u(amt_out), *t_addr(sender)]));
                return;
            }
            _ => unreachable!("kind never changes"),
        };
        logs.push(log);
    }

    fn traffic_swaps(&mut self, logs: &mut Vec<Log>) {
        let n = self.traffic.next_below(self.cfg.max_swaps_per_block + 1);
        for _ in 0..n {
            let pi = self.traffic.pick_index(self.truth.len());
            let ei = self.edges_of[pi][self.traffic.pick_index(self.edges_of[pi].len())];
            let edge = self.edges[ei];
            let whale = self.traffic.chance(self.cfg.whale_bps);
            let frac = if whale {
                0.02 + self.traffic.next_below(230) as f64 / 1000.0
            } else {
                1e-5 * (3000.0f64).powf(self.traffic.next_below(1_000_001) as f64 / 1e6)
            };
            let saved = self.truth[pi];
            // Operational state flips that precede the swap in the same transaction.
            if self.cfg.v4_fee_flip_bps > 0 && self.traffic.chance(self.cfg.v4_fee_flip_bps) {
                let fee = 100 + self.traffic.next_below(9_000) as u32;
                if let PoolData::UniV4(s) = &mut self.truth[pi].data {
                    s.swap_fee_ppm = fee;
                }
            }
            if let PoolData::CurveCrypto(s) = &mut self.truth[pi].data {
                if s.n_coins == 3 && self.traffic.chance(2_500) {
                    for k in 1..3 {
                        let bump = 9_990 + self.traffic.next_below(21);
                        s.price_scales[k] = s.price_scales[k] * U256::from(bump) / U256::from(10_000u64);
                    }
                }
            }
            let amt = (self.in_depth(pi, &edge) * frac).max(1.0);
            let amt = U256::from(if amt >= 1e30 { 1_000_000_000_000_000_000_000_000_000_000u128 } else { amt as u128 });
            if self.exec_swap(pi, ei, amt, logs).is_some() {
                self.stats.traffic_swaps += 1;
            } else {
                // A reverted transaction leaves no trace: the flips above never happened.
                self.truth[pi] = saved;
            }
        }
    }

    /// A JIT mint/burn storm on one concentrated pool: enough fresh ticks to fill the table and
    /// force boundary evictions, then burns (some larger than the pool's liquidity).
    fn jit_storm(&mut self, logs: &mut Vec<Log>) {
        if self.conc_pools.is_empty() {
            return;
        }
        let pi = self.conc_pools[self.traffic.pick_index(self.conc_pools.len())];
        let (cur, spacing, lo, hi) = match &self.truth[pi].data {
            PoolData::UniV3(s) if s.tick_count >= 2 => (s.tick, s.tick_spacing, s.ticks[0].tick, s.ticks[s.tick_count as usize - 1].tick),
            PoolData::UniV4(s) if s.tick_count >= 2 => (s.tick, s.tick_spacing, s.ticks[0].tick, s.ticks[s.tick_count as usize - 1].tick),
            _ => return,
        };
        let slots = ((hi - lo) / spacing).max(2) as u64;
        let count = 130 + self.traffic.next_below(24);
        let mut ops: Vec<(i32, i32, u128)> = Vec::new();
        for _ in 0..count {
            let (a, b) = if self.traffic.chance(2_000) {
                let k = 1 + self.traffic.next_below(6) as i32;
                ((cur.div_euclid(spacing) - k) * spacing, (cur.div_euclid(spacing) + k) * spacing)
            } else {
                let a = lo + self.traffic.next_below(slots) as i32 * spacing;
                let b = lo + self.traffic.next_below(slots) as i32 * spacing;
                (a.min(b), a.max(b))
            };
            let amount = 1 + self.traffic.next_below(1 << 50) as u128;
            ops.push((a, b, amount));
        }
        let mut burns: Vec<(i32, i32, u128)> = ops.iter().copied().filter(|_| self.traffic.chance(6_000)).collect();
        for _ in 0..3 {
            let (a, b, _) = ops[self.traffic.pick_index(ops.len())];
            burns.push((a, b, u64::MAX as u128 * 4));
        }
        let is_v4 = matches!(self.truth[pi].data, PoolData::UniV4(_));
        for (k, &(a, b, amt)) in ops.iter().chain(burns.iter()).enumerate() {
            let mint = k < ops.len();
            let delta: i128 = if mint { amt as i128 } else { -(amt as i128) };
            let mut ev = 0u64;
            let addr = self.truth[pi].address;
            let log = match &mut self.truth[pi].data {
                PoolData::UniV3(s) => {
                    ref_liquidity_delta(&mut s.liquidity, s.tick, &mut s.tick_count, &mut s.ticks, a, b, delta, &mut ev);
                    let owner = t_addr(Address::from([0x77; 20]));
                    if mint {
                        mk_log(addr, vec![topics::v3_mint(), owner, t_tick(a), t_tick(b)], &[w_u(U256::ZERO), w_n(amt), w_n(0), w_n(0)])
                    } else {
                        mk_log(addr, vec![topics::v3_burn(), owner, t_tick(a), t_tick(b)], &[w_n(amt), w_n(0), w_n(0)])
                    }
                }
                PoolData::UniV4(s) => {
                    ref_liquidity_delta(&mut s.liquidity, s.tick, &mut s.tick_count, &mut s.ticks, a, b, delta, &mut ev);
                    mk_log(
                        addr,
                        vec![topics::v4_modify(), s.pool_id, t_addr(Address::from([0x77; 20]))],
                        &[w_i(a as i128), w_i(b as i128), w_i(delta), [0u8; 32]],
                    )
                }
                _ => unreachable!(),
            };
            let _ = is_v4;
            self.stats.tick_evictions += ev;
            if mint {
                self.stats.jit_mints += 1;
            }
            logs.push(log);
        }
    }

    /// Vault polls the engine cannot see in logs: yield accrual and deposit/redeem flag flips.
    fn vault_poll(&mut self) -> Vec<PollPatch> {
        let mut out = Vec::new();
        if self.vault_pools.is_empty() || !self.traffic.chance(self.cfg.vault_poll_bps) {
            return out;
        }
        let pi = self.vault_pools[self.traffic.pick_index(self.vault_pools.len())];
        if let PoolData::Erc4626(v) = &mut self.truth[pi].data {
            if self.traffic.chance(6_000) {
                let bps = 1 + self.traffic.next_below(40);
                v.total_assets = v.total_assets + v.total_assets * U256::from(bps) / U256::from(10_000u64);
            } else {
                v.virtual_offset ^= if self.traffic.chance(5_000) { Erc4626State::FLAG_NO_REDEEM } else { Erc4626State::FLAG_NO_DEPOSIT };
            }
        }
        out.push(PollPatch { pool_idx: pi as u16, entry: self.truth[pi] });
        out
    }

    // ---- route execution -----------------------------------------------------------------

    fn resolve_step(&self, s: &SwapStep) -> Option<(usize, usize)> {
        let pi = (0..self.truth.len()).find(|&i| {
            let p = &self.truth[i];
            p.kind == s.kind
                && match &p.data {
                    PoolData::UniV4(v) => v.pool_id == s.pool_id,
                    PoolData::BalancerV2(v) => v.pool_id == s.pool_id,
                    _ => p.address == s.pool,
                }
        })?;
        let ei = self.edges_of[pi].iter().copied().find(|&k| {
            let e = &self.edges[k];
            self.token_addr[e.from_token.0 as usize] == s.token_in
                && self.token_addr[e.to_token.0 as usize] == s.token_out
                && match self.truth[pi].kind {
                    VenueKind::CurveStable | VenueKind::CurveCrypto | VenueKind::BalancerV2 => e.coin_i == s.curve_i && e.coin_j == s.curve_j,
                    _ => e.zero_for_one == s.zero_for_one,
                }
        })?;
        Some((pi, ei))
    }

    /// Execute a planned route on the truth. Reverts (state and logs restored) if any quote is
    /// empty or realized gross profit is below min_profit.
    fn run_route(&mut self, route: &PlannedRoute, min_profit: u128, logs: &mut Vec<Log>) -> RouteExec {
        let backup = self.truth.clone();
        let mark = logs.len();
        let _weth = addrs::WETH;
        let flash_tok = route.flash_token;
        let (mut weth_in, mut weth_out) = (U256::ZERO, U256::ZERO);
        let mut prev: Option<(Address, U256)> = None;
        let mut in_split = false;
        let mut split_base = U256::ZERO;
        let mut split_spent = U256::ZERO;
        let mut split_out = U256::ZERO;
        let mut split_in_tok = Address::ZERO;
        let mut split_out_tok = Address::ZERO;
        let n = route.step_count;
        let mut fail: Option<RouteExec> = None;
        for idx in 0..n {
            let s = &route.steps[idx];
            let is_split_flag = (s.flags & crate::venues::encode::FLAG_SPLIT_LEG) != 0;
            let amt = if is_split_flag {
                if !in_split {
                    in_split = true;
                    split_base = if idx == 0 {
                        if s.token_in != flash_tok {
                            fail = Some(RouteExec::Malformed("cycle does not start in the flash token"));
                            break;
                        }
                        weth_in += route.amount_in;
                        route.amount_in
                    } else {
                        if prev.map(|p| p.0) != Some(s.token_in) {
                            fail = Some(RouteExec::Malformed("step input does not chain from previous output"));
                            break;
                        }
                        prev.map(|p| p.1).unwrap_or(U256::ZERO)
                    };
                    split_spent = U256::ZERO;
                    split_out = U256::ZERO;
                    split_in_tok = s.token_in;
                    split_out_tok = s.token_out;
                } else if s.token_in != split_in_tok || s.token_out != split_out_tok {
                    fail = Some(RouteExec::Malformed("split leg token mismatch"));
                    break;
                }
                let leg_amt = if s.amount_override.is_zero() {
                    split_base.saturating_sub(split_spent)
                } else {
                    s.amount_override
                };
                split_spent += leg_amt;
                leg_amt
            } else if in_split {
                if s.token_in != split_in_tok || s.token_out != split_out_tok {
                    fail = Some(RouteExec::Malformed("split final leg token mismatch"));
                    break;
                }
                if s.amount_override.is_zero() {
                    split_base.saturating_sub(split_spent)
                } else {
                    s.amount_override
                }
            } else {
                let start = !s.amount_override.is_zero() || idx == 0;
                let a = if !s.amount_override.is_zero() {
                    s.amount_override
                } else if idx == 0 {
                    route.amount_in
                } else {
                    prev.map(|p| p.1).unwrap_or(U256::ZERO)
                };
                if start {
                    if s.token_in != flash_tok {
                        fail = Some(RouteExec::Malformed("cycle does not start in the flash token"));
                        break;
                    }
                    weth_in += a;
                } else if prev.map(|p| p.0) != Some(s.token_in) {
                    fail = Some(RouteExec::Malformed("step input does not chain from previous output"));
                    break;
                }
                a
            };
            let Some((pi, ei)) = self.resolve_step(s) else {
                fail = Some(RouteExec::Malformed("step names no known pool/edge"));
                break;
            };
            let Some(out) = self.exec_swap(pi, ei, amt, logs) else {
                fail = Some(RouteExec::Revert);
                break;
            };
            if is_split_flag {
                split_out += out;
                continue;
            }
            let effective_out = if in_split {
                in_split = false;
                split_out + out
            } else {
                out
            };
            prev = Some((s.token_out, effective_out));
            let next_is_new_cycle = idx + 1 < n
                && !route.steps[idx + 1].amount_override.is_zero()
                && (route.steps[idx + 1].flags & crate::venues::encode::FLAG_SPLIT_LEG) == 0;
            if idx + 1 == n || next_is_new_cycle {
                if s.token_out != flash_tok {
                    fail = Some(RouteExec::Malformed("cycle does not end in the flash token"));
                    break;
                }
                weth_out += effective_out;
            }
        }
        if fail.is_none() {
            if weth_out <= weth_in || u256_sat(weth_out - weth_in) < min_profit.max(1) {
                fail = Some(RouteExec::Revert);
            }
        }
        match fail {
            None => RouteExec::Ok(u256_sat(weth_out - weth_in)),
            Some(f) => {
                self.truth = backup;
                logs.truncate(mark);
                f
            }
        }
    }

    // ---- blocks ---------------------------------------------------------------------------

    fn next_base_fee(&mut self) -> u128 {
        if self.spike_left > 0 {
            self.spike_left -= 1;
            return (31 + self.fault_rng.next_below(50) as u128) * GWEI;
        }
        if self.cfg.spike_bps > 0 && self.fault_rng.chance(self.cfg.spike_bps) {
            self.spike_left = self.fault_rng.next_below(3) as u32;
            return (31 + self.fault_rng.next_below(50) as u128) * GWEI;
        }
        let step = self.fault_rng.next_below(251) as i128 - 125; // -12.5% .. +12.5%
        let moved = self.base_fee as i128 + self.base_fee as i128 * step / 1000;
        self.base_fee = (moved.max(5 * GWEI as i128) as u128).min(25 * GWEI);
        self.base_fee
    }

    fn make_block(&mut self, day_jump: bool) -> ChainStep {
        let prev = self.head();
        let number = prev.number + 1;
        let mut ts = prev.ts + BLOCK_SECONDS - 1 + self.chain_rng.next_below(3);
        if day_jump {
            ts += SECONDS_PER_DAY - (ts % SECONDS_PER_DAY) + self.chain_rng.next_below(600);
        }
        if utc_day(ts) != utc_day(prev.ts) {
            self.stats.day_rollovers += 1;
        }
        let base_fee = self.next_base_fee();
        let hash = rate_hash(self.seed, number, self.branch);
        let hdr = BlockHdr { number, hash, parent: prev.hash, ts, base_fee };
        let mut logs = Vec::new();
        self.traffic_swaps(&mut logs);
        if self.cfg.jit_bps > 0 && self.traffic.chance(self.cfg.jit_bps) {
            self.jit_storm(&mut logs);
        }
        let mut patches = self.vault_poll();
        let results = self.resolve_bundles(&hdr, &mut logs);
        // A poll reads the pool at the end of the block, after every bundle's swaps.
        for p in &mut patches {
            p.entry = self.truth[p.pool_idx as usize];
        }
        self.chain.push(hdr);
        self.snapshot(number);
        ChainStep { hdr, logs, patches, results }
    }

    fn resolve_bundles(&mut self, hdr: &BlockHdr, logs: &mut Vec<Log>) -> Vec<BundleResult> {
        let built = self.auction_rng.chance(self.cfg.built_by_ours_bps);
        let mut due: Vec<SentBundle> = Vec::new();
        let mut keep: Vec<SentBundle> = Vec::new();
        for b in self.sent.drain(..) {
            if b.target <= hdr.number { due.push(b) } else { keep.push(b) }
        }
        self.sent = keep;
        due.sort_by_key(|b| b.bundle_id);
        let mut results = Vec::new();
        let mut landed_here = 0usize;
        for b in due {
            if b.target < hdr.number {
                results.push(BundleResult { bundle_id: b.bundle_id, block: hdr.number, built_by_ours: false, rival_wei: 0, landed: None });
                continue;
            }
            let rival = b.gross * (30 + self.auction_rng.next_below(76) as u128) / 100;
            let nonce_ok = b.nonce == self.receipts.len() as u64;
            let wins = built && b.bid_wei >= rival && nonce_ok && landed_here < MAX_LANDINGS_PER_BLOCK;
            if !wins {
                // A rival searcher may take the same opportunity first.
                if self.auction_rng.chance(7_000) {
                    let route = *b.route;
                    let _ = self.run_route(&route, 1, logs);
                }
                results.push(BundleResult { bundle_id: b.bundle_id, block: hdr.number, built_by_ours: built, rival_wei: rival, landed: None });
                continue;
            }
            let (pre_eth, pre_weth) = self.wallet();
            let eff = hdr.base_fee + PRIORITY_FEE_WEI;
            let gas_paid = b.gas_limit as u128 * eff;
            let route = *b.route;
            let (success, gross_real, bid_paid) = match self.run_route(&route, b.min_profit, logs) {
                RouteExec::Ok(g) => {
                    let shock = if self.cfg.overpay_bps > 0 && self.auction_rng.chance(self.cfg.overpay_bps) { 20_000_000_000_000_000 + self.auction_rng.next_below(60_000_000_000_000_000) as u128 } else { 0 };
                    (true, g, b.bid_wei + shock)
                }
                RouteExec::Revert => (false, 0, 0),
                RouteExec::Malformed(m) => {
                    self.stats.malformed.push(format!("{m} (block {})", hdr.number));
                    (false, 0, 0)
                }
            };
            let cost = gas_paid + bid_paid;
            let pnl = gross_real as i128 - cost as i128;
            self.receipts.push(WReceipt { block: hdr.number, ts: hdr.ts, bundle_id: b.bundle_id, gross: gross_real, cost, pnl });
            self.confirmed_ever_pnl += pnl;
            self.confirmed_ever_count += 1;
            let (post_eth, post_weth) = self.wallet();
            landed_here += 1;
            results.push(BundleResult {
                bundle_id: b.bundle_id,
                block: hdr.number,
                built_by_ours: true,
                rival_wei: rival,
                landed: Some(Landing {
                    tx_hash: rate_hash(self.seed ^ 0x7478, b.bundle_id, hdr.number),
                    success,
                    gas_used: b.gas_limit,
                    eff_gas_price: eff,
                    coinbase_bid: bid_paid,
                    pre_eth,
                    pre_weth,
                    post_eth,
                    post_weth,
                }),
            });
        }
        results
    }

    /// Replace the last depth blocks: rewind the truth and the receipts, then build replacement
    /// blocks on a fresh branch (at least as many as were removed).
    fn reorg(&mut self, depth: usize, extra: usize, day_jump: bool) -> Vec<ChainStep> {
        assert!(depth >= 1 && depth < self.chain.len() && depth <= MAX_REORG_DEPTH);
        let fork = self.chain[self.chain.len() - 1 - depth];
        self.chain.truncate(self.chain.len() - depth);
        let before = self.receipts.len();
        self.receipts.retain(|r| r.block <= fork.number);
        self.last_removed_receipts = before - self.receipts.len();
        while self.snaps.last().is_some_and(|s| s.number > fork.number) {
            self.snaps.pop();
        }
        let snap = self.snaps.last().expect("fork snapshot");
        assert_eq!(snap.number, fork.number, "fork snapshot kept");
        self.truth = snap.state.to_vec();
        self.branch += 1;
        let mut steps = Vec::new();
        for k in 0..depth + extra {
            steps.push(self.make_block(day_jump && k == 0));
        }
        steps
    }

    // ---- faults ---------------------------------------------------------------------------

    fn write_params_file(&mut self, kind: u64) -> Option<(bool, StrategyParams)> {
        self.write_counter += 1;
        // Every file gets a unique length: the reloader fingerprints (mtime, len, inode), and a coarse
        // clock plus a recycled inode must not make two different files look identical.
        let total = 1_024 + (self.write_counter % 12_000) as usize;
        let mut cand = self.expected_params;
        let mut valid = true;
        let bytes: Vec<u8> = match kind {
            0 | 1 | 2 => {
                cand.beam_width = 4 + self.fault_rng.next_below(28) as u16;
                cand.max_hops = 3 + self.fault_rng.next_below(6) as u8;
                cand.max_bid_bps = 7_000 + self.fault_rng.next_below(2_900) as u16;
                cand.base_bid_bps = 3_000 + self.fault_rng.next_below(3_000) as u16;
                cand.min_neg_log_threshold = (1 + self.fault_rng.next_below(40)) as f64 * 1e-4;
                cand.size_top_k = 1 + self.fault_rng.next_below(32) as u16;
                if cand.validate().is_err() {
                    return None;
                }
                let mut b = serde_json::to_vec(&cand).expect("json");
                // The reader parses the text back; the oracle must hold what it will read.
                cand = serde_json::from_slice(&b).expect("own params parse");
                assert!(b.len() < 1_024);
                b.resize(total, b' ');
                b
            }
            3 => {
                valid = false;
                let b = serde_json::to_vec(&cand).expect("json");
                let mut t = b[..b.len() / 2].to_vec();
                t.resize(total, b' ');
                t
            }
            4 => {
                valid = false;
                let mut bad = cand;
                match self.fault_rng.next_below(4) {
                    0 => bad.beam_width = 0,
                    1 => bad.max_hops = 99,
                    2 => bad.max_bid_bps = 10_001,
                    _ => bad.min_neg_log_threshold = 5.0,
                }
                assert!(bad.validate().is_err());
                let mut b = serde_json::to_vec(&bad).expect("json");
                b.resize(total, b' ');
                b
            }
            _ => {
                valid = false;
                vec![b'{'; PARAMS_FILE_CAP + 1 + (self.write_counter % 12_000) as usize]
            }
        };
        write_bytes_atomic(&self.params_path, &bytes).expect("params file write");
        if valid {
            self.expected_params = cand;
        } else {
            self.expected_rejected += 1;
        }
        Some((valid, cand))
    }
}

fn conc_depth(sqrt_x96: U256, liquidity: u128, zero_for_one: bool) -> f64 {
    let s = f64::from(sqrt_x96) / 79_228_162_514_264_337_593_543_950_336.0;
    if !(s > 0.0) {
        return 1_000.0;
    }
    if zero_for_one { liquidity as f64 / s } else { liquidity as f64 * s }
}

impl World {
    /// Replay a route on a copy of some pool state (no logs). Err = structurally broken route.
    fn replay(&self, pools: &mut [PoolEntry], route: &PlannedRoute) -> Result<u128, &'static str> {
        let flash_tok = route.flash_token;
        if route.step_count == 0 || route.step_count > MAX_STEPS_PER_TX {
            return Err("step count out of range");
        }
        let (mut win, mut wout) = (U256::ZERO, U256::ZERO);
        let mut prev: Option<(Address, U256)> = None;
        let mut in_split = false;
        let mut split_base = U256::ZERO;
        let mut split_spent = U256::ZERO;
        let mut split_out = U256::ZERO;
        let mut split_in_tok = Address::ZERO;
        let mut split_out_tok = Address::ZERO;
        let n = route.step_count;
        for idx in 0..n {
            let s = &route.steps[idx];
            let is_split_flag = (s.flags & crate::venues::encode::FLAG_SPLIT_LEG) != 0;
            let amt = if is_split_flag {
                if !in_split {
                    in_split = true;
                    split_base = if idx == 0 {
                        if s.token_in != flash_tok {
                            return Err("cycle does not start in the flash token");
                        }
                        win += route.amount_in;
                        route.amount_in
                    } else {
                        if prev.map(|p| p.0) != Some(s.token_in) {
                            return Err("step input does not chain from previous output");
                        }
                        prev.map(|p| p.1).unwrap_or(U256::ZERO)
                    };
                    split_spent = U256::ZERO;
                    split_out = U256::ZERO;
                    split_in_tok = s.token_in;
                    split_out_tok = s.token_out;
                } else if s.token_in != split_in_tok || s.token_out != split_out_tok {
                    return Err("split leg token mismatch");
                }
                let leg_amt = if s.amount_override.is_zero() {
                    split_base.saturating_sub(split_spent)
                } else {
                    s.amount_override
                };
                split_spent += leg_amt;
                leg_amt
            } else if in_split {
                if s.token_in != split_in_tok || s.token_out != split_out_tok {
                    return Err("split final leg token mismatch");
                }
                if s.amount_override.is_zero() {
                    split_base.saturating_sub(split_spent)
                } else {
                    s.amount_override
                }
            } else {
                let start = !s.amount_override.is_zero() || idx == 0;
                let a = if !s.amount_override.is_zero() {
                    s.amount_override
                } else if idx == 0 {
                    route.amount_in
                } else {
                    prev.map(|p| p.1).unwrap_or(U256::ZERO)
                };
                if start {
                    if s.token_in != flash_tok {
                        return Err("cycle does not start in the flash token");
                    }
                    win += a;
                } else if prev.map(|p| p.0) != Some(s.token_in) {
                    return Err("step input does not chain from previous output");
                }
                a
            };
            let Some((pi, ei)) = self.resolve_step(s) else { return Err("step names no known pool/edge") };
            let edge = self.edges[ei];
            let out = quote_pool(&pools[pi], &edge, amt);
            if out.is_zero() {
                return Err("zero quote inside a planned route");
            }
            apply_swap(&mut pools[pi], &edge, amt, out);
            if is_split_flag {
                split_out += out;
                continue;
            }
            let effective_out = if in_split {
                in_split = false;
                split_out + out
            } else {
                out
            };
            prev = Some((s.token_out, effective_out));
            let next_is_new_cycle = idx + 1 < n
                && !route.steps[idx + 1].amount_override.is_zero()
                && (route.steps[idx + 1].flags & crate::venues::encode::FLAG_SPLIT_LEG) == 0;
            if idx + 1 == n || next_is_new_cycle {
                if s.token_out != flash_tok {
                    return Err("cycle does not end in the flash token");
                }
                wout += effective_out;
            }
        }
        if wout <= win {
            return Err("planned route is not profitable on the planning state");
        }
        Ok(u256_sat(wout - win))
    }
}

fn visible_eq(a: &PoolEntry, b: &PoolEntry) -> bool {
    a.active == b.active
        && match (&a.data, &b.data) {
            (PoolData::UniV2(x), PoolData::UniV2(y)) => x.reserve0 == y.reserve0 && x.reserve1 == y.reserve1 && x.fee_ppm == y.fee_ppm,
            (PoolData::UniV3(x), PoolData::UniV3(y)) => {
                x.sqrt_price_x96 == y.sqrt_price_x96
                    && x.liquidity == y.liquidity
                    && x.tick == y.tick
                    && x.fee_ppm == y.fee_ppm
                    && x.tick_count == y.tick_count
                    && x.ticks[..x.tick_count as usize] == y.ticks[..y.tick_count as usize]
            }
            (PoolData::UniV4(x), PoolData::UniV4(y)) => {
                x.sqrt_price_x96 == y.sqrt_price_x96
                    && x.liquidity == y.liquidity
                    && x.tick == y.tick
                    && x.fee_ppm == y.fee_ppm
                    && x.swap_fee_ppm == y.swap_fee_ppm
                    && x.tick_count == y.tick_count
                    && x.ticks[..x.tick_count as usize] == y.ticks[..y.tick_count as usize]
            }
            (PoolData::CurveStable(x), PoolData::CurveStable(y)) => x.balances == y.balances,
            (PoolData::CurveCrypto(x), PoolData::CurveCrypto(y)) => {
                x.balances == y.balances && (x.n_coins != 3 || x.price_scales == y.price_scales)
            }
            (PoolData::BalancerV2(x), PoolData::BalancerV2(y)) => x.balances == y.balances,
            (PoolData::Erc4626(x), PoolData::Erc4626(y)) => {
                x.total_assets == y.total_assets && x.total_supply == y.total_supply && x.virtual_offset == y.virtual_offset
            }
            (PoolData::LitePsm(x), PoolData::LitePsm(y)) => {
                x.tin == y.tin && x.tout == y.tout && x.gem_balance == y.gem_balance && x.dai_balance == y.dai_balance
            }
            (PoolData::RingV2(x), PoolData::RingV2(y)) => {
                x.v2.reserve0 == y.v2.reserve0
                    && x.v2.reserve1 == y.v2.reserve1
                    && x.v2.fee_ppm == y.v2.fee_ppm
                    && x.backing0 == y.backing0
                    && x.backing1 == y.backing1
            }
            (PoolData::FluidDex(x), PoolData::FluidDex(y)) => {
                x.col_r0 == y.col_r0
                    && x.col_r1 == y.col_r1
                    && x.col_i0 == y.col_i0
                    && x.col_i1 == y.col_i1
                    && x.debt_r0 == y.debt_r0
                    && x.debt_r1 == y.debt_r1
                    && x.debt_i0 == y.debt_i0
                    && x.debt_i1 == y.debt_i1
                    && x.fee_ppm == y.fee_ppm
            }
            (PoolData::Ekubo(x), PoolData::Ekubo(y)) => {
                x.sqrt_ratio_x128 == y.sqrt_ratio_x128
                    && x.liquidity == y.liquidity
                    && x.tick == y.tick
                    && x.fee_x64 == y.fee_x64
                    && x.tick_count == y.tick_count
                    && x.ticks[..x.tick_count as usize] == y.ticks[..y.tick_count as usize]
            }
            (PoolData::BalancerV3(x), PoolData::BalancerV3(y)) => {
                x.balances == y.balances && x.balances_scaled18 == y.balances_scaled18
            }
            (PoolData::MaverickV2(x), PoolData::MaverickV2(y)) => {
                x.active_tick == y.active_tick
                    && x.bin_count == y.bin_count
                    && x.bins[..x.bin_count as usize] == y.bins[..y.bin_count as usize]
            }
            _ => false,
        }
}

fn tables_ok(p: &PoolEntry) -> bool {
    let (n, t) = match &p.data {
        PoolData::UniV3(s) => (s.tick_count as usize, &s.ticks),
        PoolData::UniV4(s) => (s.tick_count as usize, &s.ticks),
        _ => return true,
    };
    n <= MAX_TICKS_PER_POOL && t[..n].windows(2).all(|w| w[0].tick < w[1].tick) && t[..n].iter().all(|e| in_bounds(e.tick))
}

// ---------------------------------------------------------------------------------------------
// Simulation driver and checker
// ---------------------------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(seed: u64) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("mevbot-pipeline-dst-{}-{}-{:x}", std::process::id(), n, seed));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("temp dir");
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct TickCtx {
    pending_at_decide: usize,
    decided: bool,
    outage: bool,
    kill_at_decide: bool,
    loss_at_decide: bool,
}

#[allow(dead_code)] // fields kept for failure reports and debugging
struct PipelineSim {
    cfg: PipelineConfig,
    seed: u64,
    tick: u64,
    engine: Engine,
    world: World,
    kill: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ledger: Option<Ledger>,
    faults: Prng,
    report: PipelineDstReport,
    hasher: Fnv64,
    notes: Vec<String>,
    stopped: bool,
    outage_left: u32,
    kind_mask: u32,
    ctx: TickCtx,
    _dir: TempDir,
}

impl PipelineSim {
    fn new(seed: u64, cfg: &PipelineConfig) -> Self {
        assert!(cfg.max_pending_bundles >= 1 && cfg.max_pending_bundles <= MAX_PENDING_BUNDLES);
        let dir = TempDir::new(seed);
        let mut rng = Prng::stream(seed, 0);
        let mut mk = build_market(&mut rng, cfg.scale);
        refresh_edge_rates(&mut mk.graph, &ExactVenueMath);
        let ts0 = 1_700_000_000 + rng.next_below(30 * SECONDS_PER_DAY);
        let genesis = BlockHdr { number: FIRST_BLOCK, hash: rate_hash(seed, FIRST_BLOCK, 0), parent: B256::ZERO, ts: ts0, base_fee: 12 * GWEI };
        let engine = Engine::new(mk.graph, cfg, &dir.0, genesis);
        let kill_file = dir.0.join("KILL");
        let world = World::new(seed, cfg, &engine.graph, &dir.0, genesis, kill_file);
        let kill = engine.guard.kill_handle();
        let ledger = if cfg.ledger { Some(Ledger::open(&dir.0).expect("ledger")) } else { None };
        let mut hasher = Fnv64::new();
        hasher.write_u64(seed);
        Self {
            cfg: cfg.clone(),
            seed,
            tick: 0,
            engine,
            world,
            kill,
            ledger,
            faults: Prng::stream(seed, 5),
            report: PipelineDstReport { seed, ..Default::default() },
            hasher,
            notes: Vec::new(),
            stopped: false,
            outage_left: 0,
            kind_mask: 0,
            ctx: TickCtx::default(),
            _dir: dir,
        }
    }

    fn violate(&mut self, inv: Inv, msg: String) {
        self.report.violations += 1;
        if self.report.first_violation == 0 {
            self.report.first_violation = inv as u8;
        }
        if self.notes.len() < MAX_NOTES {
            self.notes.push(format!("tick {} {:?}: {}", self.tick, inv, msg));
        }
    }

    fn expect(&mut self, cond: bool, inv: Inv, msg: impl FnOnce() -> String) {
        self.report.invariant_checks += 1;
        if !cond {
            self.violate(inv, msg());
        }
    }

    // ---- fault injection --------------------------------------------------------------------

    fn inject_faults(&mut self) {
        let c = self.cfg.clone();
        if self.faults.chance(if self.world.kill_atomic { c.kill_flip_bps * 4 } else { c.kill_flip_bps }) {
            self.world.kill_atomic = !self.world.kill_atomic;
            self.kill.store(self.world.kill_atomic, Ordering::SeqCst);
        }
        if self.faults.chance(if self.world.kill_file_present { c.kill_file_bps * 4 } else { c.kill_file_bps }) {
            if self.world.kill_file_present {
                std::fs::remove_file(&self.world.kill_file).expect("remove kill file");
            } else {
                std::fs::write(&self.world.kill_file, b"stop").expect("write kill file");
            }
            self.world.kill_file_present = !self.world.kill_file_present;
        }
        // RPC nodes: individual flips (failover) and whole-cluster outages.
        let was = self.world.primary;
        for k in 0..ALL_NODES {
            let p = if self.world.nodes_up[k] { c.node_flip_bps } else { 3_000 };
            if self.faults.chance(p) {
                self.world.nodes_up[k] = !self.world.nodes_up[k];
            }
        }
        self.world.primary = self.world.nodes_up.iter().position(|u| *u);
        if let (Some(a), Some(b)) = (was, self.world.primary) {
            if a != b {
                self.report.rpc_failovers += 1;
            }
        }
        if self.outage_left == 0 && c.node_flip_bps > 0 && self.faults.chance(c.node_flip_bps / 4 + 1) {
            self.outage_left = 1 + self.faults.next_below(3) as u32;
            self.report.outages += 1;
        }
        self.ctx.outage = self.outage_left > 0;
        if self.ctx.outage {
            self.outage_left -= 1;
        } else if self.faults.chance(c.reload_bps) {
            let kind = self.faults.next_below(6);
            let _ = self.world.write_params_file(kind);
        }
    }

    // ---- block delivery -------------------------------------------------------------------------

    fn deliver(&mut self, st: &ChainStep, expect_reorg_depth: usize, expect_removed: usize) -> bool {
        let probe = self.cfg.alloc_probe;
        let a0 = probe.map_or(0, |f| f());
        let r = catch_unwind(AssertUnwindSafe(|| self.engine.on_block(&st.hdr, &st.logs, &st.patches, &st.results)));
        let a1 = probe.map_or(0, |f| f());
        self.report.engine_allocs += a1.saturating_sub(a0);
        let out = match r {
            Ok(o) => o,
            Err(_) => {
                self.violate(Inv::NoPanic, format!("engine panicked in on_block at block {}", st.hdr.number));
                self.stopped = true;
                return false;
            }
        };
        self.report.blocks += 1;
        self.report.landed += out.landed as u64;
        self.report.landed_reverted += out.reverted as u64;
        self.report.missed += out.missed as u64;
        self.expect(!out.parent_unknown, Inv::ReorgDetected, || format!("engine lost the parent of block {}", st.hdr.number));
        self.expect(out.reorg_depth == expect_reorg_depth, Inv::ReorgDetected, || {
            format!("reorg depth engine {} vs world {}", out.reorg_depth, expect_reorg_depth)
        });
        self.expect(out.unwound == expect_removed, Inv::ReorgRollback, || format!("unwound {} receipts, world removed {}", out.unwound, expect_removed));
        self.expect(out.rollback_digest_ok, Inv::ReorgRollback, || format!("rollback to the fork did not restore the exact state at block {}", st.hdr.number));
        if out.reorg_depth > 0 {
            self.report.reorgs += 1;
            self.report.max_reorg_depth = self.report.max_reorg_depth.max(out.reorg_depth as u64);
            self.report.unwound_receipts += out.unwound as u64;
        }
        // Ledger mirror of confirmed receipts (allocates; outside the counted section).
        let n = self.engine.new_landing_count;
        let landings = self.engine.new_landings;
        if let Some(l) = self.ledger.as_mut() {
            for (id, block, la, _pnl) in &landings[..n] {
                let ts = st.hdr.ts;
                let rec = LedgerRecord::receipt_confirmed(ts, *id, *block, la.tx_hash, la.success, la.gas_used, la.eff_gas_price, la.coinbase_bid, la.pre_eth, la.pre_weth, la.post_eth, la.post_weth);
                l.append(&rec).expect("ledger append");
            }
        }
        true
    }

    fn advance_chain(&mut self) -> bool {
        let day_jump = self.faults.chance(self.cfg.day_jump_bps);
        let reorg = self.world.chain.len() > 1 && self.faults.chance(self.cfg.reorg_bps);
        if reorg {
            let max = (self.world.chain.len() - 1).min(MAX_REORG_DEPTH) as u64;
            let depth = 1 + self.faults.next_below(max) as usize;
            let extra = self.faults.next_below(2) as usize;
            let steps = self.world.reorg(depth, extra, day_jump);
            let removed = self.world.last_removed_receipts;
            for (k, st) in steps.iter().enumerate() {
                if !self.deliver(st, if k == 0 { depth } else { 0 }, if k == 0 { removed } else { 0 }) {
                    return false;
                }
            }
        } else {
            let st = self.world.make_block(day_jump);
            if !self.deliver(&st, 0, 0) {
                return false;
            }
        }
        true
    }

    fn decide(&mut self) -> bool {
        let f = DecideFaults {
            bad_target: if self.faults.chance(self.cfg.bad_target_bps) { 1 + self.faults.next_below(4) as u8 } else { 0 },
            bad_sim: if self.faults.chance(self.cfg.bad_sim_bps) { 1 + self.faults.next_below(3) as u8 } else { 0 },
        };
        let rolls = [self.faults.next_u64(), self.faults.next_u64()];
        self.ctx.pending_at_decide = self.world.sent.len();
        self.ctx.kill_at_decide = self.world.kill_active();
        self.ctx.loss_at_decide = self.engine.guard.daily_loss_breached();
        self.ctx.decided = true;
        let probe = self.cfg.alloc_probe;
        let a0 = probe.map_or(0, |f| f());
        let r = catch_unwind(AssertUnwindSafe(|| self.engine.decide(&f, &rolls)));
        let a1 = probe.map_or(0, |f| f());
        self.report.engine_allocs += a1.saturating_sub(a0);
        if r.is_err() {
            self.violate(Inv::NoPanic, "engine panicked in decide".to_string());
            self.stopped = true;
            return false;
        }
        self.report.plans += 1;
        if self.ctx.kill_at_decide {
            self.report.kill_ticks += 1;
        }
        if self.ctx.loss_at_decide {
            self.report.loss_cap_ticks += 1;
        }
        let rc = self.engine.plan_out.route_count;
        self.report.routes += rc as u64;
        for r in 0..rc {
            let route = &self.engine.plan_out.routes[r];
            self.report.route_steps += route.step_count as u64;
            for s in &route.steps[..route.step_count] {
                self.kind_mask |= 1 << (s.kind as u8);
            }
        }
        // Hand authorized bundles to the world's builder.
        for k in 0..self.engine.attempt_count {
            let a = self.engine.attempts[k];
            if a.authorized {
                self.report.sends += 1;
                let route = Box::new(self.engine.plan_out.routes[a.route_idx]);
                self.world.sent.push(SentBundle {
                    bundle_id: a.bundle_id,
                    route,
                    target: a.target,
                    nonce: a.nonce,
                    bid_wei: a.bid_wei,
                    min_profit: a.min_profit,
                    gas_limit: a.gas_limit,
                    gross: a.gross,
                });
            } else {
                self.report.denials += 1;
            }
        }
        true
    }

    fn step(&mut self) {
        if self.stopped {
            return;
        }
        self.tick += 1;
        self.engine.begin_tick();
        self.ctx = TickCtx::default();
        let head_before = self.engine.head().hdr;
        let nonce_before = self.engine.nonce;
        let totals_before = (self.engine.guard.authorized_total(), self.engine.guard.denied_total());
        self.inject_faults();
        if self.ctx.outage {
            // Every node is down: the clock does not advance and the engine does nothing.
            let same = self.engine.head().hdr == head_before
                && self.engine.nonce == nonce_before
                && (self.engine.guard.authorized_total(), self.engine.guard.denied_total()) == totals_before
                && self.engine.attempt_count == 0;
            self.expect(same, Inv::NoOutageActivity, || "engine acted while every node was down".to_string());
        } else {
            if !self.advance_chain() {
                return;
            }
            match self.engine.reloader.poll() {
                ReloadOutcome::Updated(_) => self.report.hot_reload_applied += 1,
                ReloadOutcome::Rejected(_) => self.report.hot_reload_rejected += 1,
                ReloadOutcome::Unchanged => {}
            }
            if !self.decide() {
                return;
            }
        }
        self.check();
        self.fold();
    }

    fn fold(&mut self) {
        let h = &mut self.hasher;
        let hd = self.engine.head().hdr;
        h.write_u64(self.tick);
        h.write_u64(hd.number);
        h_b256(h, &hd.hash);
        h.write_u64(digest_graph_pools(&self.engine.graph));
        h.write_u64(digest_edges(&self.engine.graph));
        h.write_u64(self.engine.nonce);
        h.write_i128(self.engine.lifetime_pnl);
        h.write_u64(self.engine.pending_count() as u64);
        h.write_u64(self.engine.plan_out.route_count as u64);
        for k in 0..self.engine.attempt_count {
            let a = &self.engine.attempts[k];
            h.write_bool(a.authorized);
            h.write_u64(a.bundle_id);
            h.write_u128(a.bid_wei);
            h.write_u128(a.gross);
            h.write_u64(a.target);
            h.write_u64(a.denial.len() as u64);
            for b in a.denial.bytes() {
                h.write_u8(b);
            }
        }
        h.write_u64(self.report.sends);
    }

    // ---- the checker ---------------------------------------------------------------------------------

    fn graph_findings(&self) -> (Option<usize>, Option<usize>, Option<(usize, VenueKind)>, Option<usize>) {
        let g = &self.engine.graph;
        let npools = self.engine.pool_count;
        // Cached edge rates equal a fresh evaluation, bit for bit.
        let mut bad_edge: Option<usize> = None;
        for i in 0..g.edge_count {
            let e = &g.edges[i];
            let fresh = match g.pools[e.pool_id.0 as usize].as_ref() {
                Some(p) if p.active && e.active => ExactVenueMath.spot_neg_log_rate(p, e),
                _ => 1.0e9,
            };
            if !e.neg_log_rate.is_finite() || e.neg_log_rate.to_bits() != fresh.to_bits() {
                bad_edge = Some(i);
                break;
            }
        }
        // A zero-size swap returns nothing.
        let mut zero_bad = None;
        for k in 0..8usize {
            let i = (self.tick as usize * 8 + k * 37) % g.edge_count;
            let e = g.edges[i];
            let p = g.pools[e.pool_id.0 as usize].as_ref().expect("pool");
            if !quote_pool(p, &e, U256::ZERO).is_zero() {
                zero_bad = Some(i);
            }
        }
        // Engine state equals the independent truth on everything events can carry.
        let mut diff = None;
        let mut bad_table = None;
        for i in 0..npools {
            let ep = g.pools[i].as_ref().expect("pool");
            if !visible_eq(ep, &self.world.truth[i]) && diff.is_none() {
                diff = Some((i, ep.kind));
            }
            if !tables_ok(ep) && bad_table.is_none() {
                bad_table = Some(i);
            }
        }
        (bad_edge, zero_bad, diff, bad_table)
    }

    fn check(&mut self) {
        // Arena scratch must be clean between plans.
        let clean = self.engine.arena.dirty_count == 0 && !self.engine.arena.touched_mark.iter().any(|m| *m);
        self.expect(clean, Inv::ArenaClean, || "planner arena left dirty".to_string());
        let (bad_edge, zero_bad, diff, bad_table) = self.graph_findings();
        self.expect(bad_edge.is_none(), Inv::EdgeRates, || format!("stale or non-finite edge rate at edge {:?}", bad_edge));
        self.expect(zero_bad.is_none(), Inv::ZeroInputQuote, || format!("zero input quoted non-zero on edge {:?}", zero_bad));
        let at = diff.map(|(i, _)| (self.engine.graph.pools[i].as_ref().map(|p| p.data), self.world.truth[i].data));
        self.expect(diff.is_none(), Inv::StateMatchesTruth, || format!("engine pool state diverged from truth: {diff:?} engine/truth {at:?}"));
        self.expect(bad_table.is_none(), Inv::TickTables, || format!("malformed tick table in pool {:?}", bad_table));

        // Head, chain linkage.
        let eh = self.engine.head().hdr;
        let wh = self.world.head();
        self.expect(eh == wh, Inv::ChainMonotonic, || format!("engine head {} differs from chain head {}", eh.number, wh.number));
        let n = self.world.chain.len();
        if n >= 2 {
            let (a, b) = (self.world.chain[n - 2], self.world.chain[n - 1]);
            self.expect(b.number == a.number + 1 && b.parent == a.hash && b.ts > a.ts, Inv::ChainMonotonic, || "chain not hash-linked and increasing".to_string());
        }

        // Nonce and PnL against the oracle.
        let wnonce = self.world.receipts.len() as u64;
        let enonce = self.engine.nonce;
        self.expect(enonce == wnonce, Inv::Nonce, || format!("nonce {} vs chain {}", enonce, wnonce));
        let wpnl: i128 = self.world.receipts.iter().map(|r| r.pnl).sum();
        let elife = self.engine.lifetime_pnl;
        self.expect(elife == wpnl, Inv::Pnl, || format!("lifetime pnl engine {} vs chain {}", elife, wpnl));
        self.report.realized_pnl = wpnl;
        let day = utc_day(eh.ts);
        let wday = self.world.daily_pnl(day);
        let eday = self.engine.canonical_daily(day);
        self.expect(eday == wday, Inv::Pnl, || format!("daily pnl engine {} vs chain {}", eday, wday));
        let guard_day = self.engine.guard.daily_realized_pnl_wei();
        let gd = self.engine.guard.daily_day();
        let after_decide = self.ctx.decided;
        // The guard rolls its day on authorize; after a decide it must be on the head's day.
        self.expect(!after_decide || (gd == day && guard_day == wday), Inv::Pnl, || format!("guard day {} pnl {} vs day {} chain {}", gd, guard_day, day, wday));
        let breach = self.engine.guard.daily_loss_breached();
        let cap = self.cfg.daily_loss_cap_wei as i128;
        self.expect(!after_decide || breach == (wday <= -cap), Inv::SafetyGates, || format!("loss breach flag {} with daily pnl {}", breach, wday));

        // Ledger mirror.
        if let Some(l) = self.ledger.as_ref() {
            let (lp, lc) = (l.lifetime_real_pnl_wei(), l.stats().confirmed);
            let (wp, wc) = (self.world.confirmed_ever_pnl, self.world.confirmed_ever_count);
            self.expect(lp == wp && lc == wc, Inv::LedgerMirror, || format!("ledger {} / {} vs chain {} / {}", lp, lc, wp, wc));
        }

        // Pending bookkeeping.
        let mut eng_ids: Vec<u64> = self.engine.pending.iter().flatten().map(|p| p.bundle_id).collect();
        eng_ids.sort_unstable();
        let mut w_ids: Vec<u64> = self.world.sent.iter().map(|b| b.bundle_id).collect();
        w_ids.sort_unstable();
        let (gp, cap_p) = (self.engine.guard.pending(), self.cfg.max_pending_bundles);
        self.expect(eng_ids == w_ids, Inv::PendingBookkeeping, || format!("pending ids {:?} vs sent {:?}", eng_ids, w_ids));
        self.expect(gp == eng_ids.len() && gp <= cap_p, Inv::PendingBookkeeping, || format!("guard pending {} vs engine {} cap {}", gp, eng_ids.len(), cap_p));
        let targets_ok = self.engine.pending.iter().flatten().all(|p| p.target > eh.number);
        self.expect(targets_ok, Inv::PendingBookkeeping, || "pending bundle at or below head".to_string());

        // Auction model stays finite.
        let (ms, rf) = (self.engine.auction.market_share(), self.engine.auction.rival_frac());
        self.expect(ms.is_finite() && (0.0..=1.0).contains(&ms) && rf.is_finite() && rf >= 0.0, Inv::AuctionFinite, || format!("auction share {} rival {}", ms, rf));

        // Params follow the file (after a poll only).
        if !self.ctx.outage {
            let ep = *self.engine.reloader.params();
            let wp = self.world.expected_params;
            let (er, wr) = (self.engine.reloader.rejected_count(), self.world.expected_rejected);
            self.expect(ep == wp, Inv::Params, || format!("engine params differ from the last valid file: engine {ep:?} file {wp:?}"));
            self.expect(er == wr, Inv::Params, || format!("rejected reloads {} vs written-invalid {}", er, wr));
        }

        // Decisions: routes and the safety gates.
        if self.ctx.decided {
            self.check_routes();
            self.check_gates();
        }
        let malformed = std::mem::take(&mut self.world.stats.malformed);
        for m in malformed {
            self.violate(Inv::RouteSanity, format!("landed route malformed: {m}"));
        }
        self.report.invariant_checks += 1;
    }

    fn check_routes(&mut self) {
        let rc = self.engine.plan_out.route_count;
        self.expect(rc <= MAX_CALLS_PER_PLAN, Inv::RouteSanity, || format!("route_count {rc}"));
        if rc == 0 {
            return;
        }
        let clamped = self.engine.reloader.params().clamped();
        let pools: Vec<PoolEntry> = (0..self.engine.pool_count).map(|i| *self.engine.graph.pools[i].as_ref().expect("pool")).collect();
        let mut cumulative = pools.clone();
        for r in 0..rc.min(MAX_CALLS_PER_PLAN) {
            let route = self.engine.plan_out.routes[r];
            let gross = u256_sat(route.expected_gross_profit);
            let mut msg: Option<String> = None;
            let is_known_root = crate::strategy::search::SEARCH_ROOTS.contains(&route.flash_token);
            if !is_known_root {
                msg = Some("flash token is not a supported search root".into());
            } else if route.flash_token != addrs::WETH && route.bid_bps != 0 {
                msg = Some("non-WETH multi-root route must not set WETH coinbase bid_bps".into());
            } else if route.amount_in.is_zero() || (route.flash_token == addrs::WETH && route.amount_in > U256::from(MAX_FLASH_WEI)) {
                msg = Some(format!("flash amount {} out of range", route.amount_in));
            } else if gross == 0 {
                msg = Some("route without gross profit".into());
            } else if route.bid_bps > clamped.max_bid_bps {
                msg = Some(format!("bid bps {} above the configured max {}", route.bid_bps, clamped.max_bid_bps));
            }
            if msg.is_none() {
                // Route 0 stacks every cycle on the current state. Routes 1.. WETH single-cycles replay
                // cumulatively; non-WETH multi-root routes are planned against clean pre-trade state.
                let res = if r == 0 || route.flash_token != addrs::WETH {
                    let mut scratch = pools.clone();
                    self.world.replay(&mut scratch, &route)
                } else {
                    self.world.replay(&mut cumulative, &route)
                };
                match res {
                    Err(e) => msg = Some(e.to_string()),
                    Ok(real) => {
                        let tol = gross / 1_000 + 16;
                        if real.abs_diff(gross) > tol {
                            msg = Some(format!("replayed gross {real} vs planned {gross}"));
                        }
                    }
                }
            }
            let ok = msg.is_none();
            self.expect(ok, Inv::RouteSanity, || format!("route {r}: {}", msg.unwrap_or_default()));
        }
    }

    fn check_gates(&mut self) {
        let cfgs = self.engine.guard.config().clone();
        let cap_loss = self.cfg.daily_loss_cap_wei as i128;
        let mut pending = self.ctx.pending_at_decide;
        let wday = self.world.daily_pnl(utc_day(self.engine.head().hdr.ts));
        for k in 0..self.engine.attempt_count {
            let a = self.engine.attempts[k];
            let expected: Option<&'static str> = if self.ctx.kill_at_decide {
                Some(if self.world.kill_atomic { "kill_switch_atomic" } else { "kill_switch_file" })
            } else if wday <= -cap_loss {
                Some("daily_loss_cap")
            } else if !a.sim_ok {
                Some("sim_not_ok")
            } else if a.net_profit <= 0 {
                Some("sim_non_positive_profit")
            } else if a.sim_gas == 0 {
                Some("sim_zero_gas")
            } else if !a.profit_guard {
                Some("no_profit_guard")
            } else if a.sim_target != a.target || a.target <= a.head {
                Some("stale_target_block")
            } else if a.target > a.head + MAX_TARGET_BLOCKS_AHEAD {
                Some("target_too_far")
            } else if a.base_fee > cfgs.max_base_fee_wei {
                Some("base_fee_too_high")
            } else if a.max_fee > cfgs.max_fee_per_gas_wei {
                Some("max_fee_too_high")
            } else if a.gas_limit > cfgs.max_gas_per_bundle {
                Some("gas_cap_exceeded")
            } else if a.bid_wei > cfgs.max_bid_wei {
                Some("bid_too_high")
            } else if pending >= self.cfg.max_pending_bundles {
                Some("pending_cap")
            } else {
                None
            };
            let got = if a.authorized { None } else { Some(a.denial) };
            self.expect(got == expected, Inv::SafetyGates, || format!("attempt {k}: guard said {:?}, oracle says {:?}", got, expected));
            self.expect(a.pending_before == pending, Inv::PendingBookkeeping, || format!("attempt {k}: guard pending {} vs oracle {}", a.pending_before, pending));
            if a.authorized {
                pending += 1;
                self.expect(a.target > a.head && a.target <= a.head + MAX_TARGET_BLOCKS_AHEAD && a.net_profit > 0, Inv::SafetyGates, || "authorized an unsafe bundle".to_string());
            }
        }
        let (at, dt) = (self.engine.guard.authorized_total(), self.engine.guard.denied_total());
        let (rs, rd) = (self.report.sends, self.report.denials);
        self.expect(at == rs && dt == rd, Inv::SafetyGates, || format!("guard totals {at}/{dt} vs counted {rs}/{rd}"));
    }

    fn finish(mut self) -> (PipelineDstReport, Vec<String>) {
        self.report.ticks = self.tick;
        self.report.state_hash = self.hasher.finish();
        self.report.jit_mints = self.world.stats.jit_mints;
        self.report.tick_evictions = self.world.stats.tick_evictions;
        self.report.underflow_swaps = self.world.stats.underflow_swaps;
        self.report.traffic_swaps = self.world.stats.traffic_swaps;
        self.report.day_rollovers = self.world.stats.day_rollovers;
        self.report.venue_kinds_in_routes = self.kind_mask.count_ones() as u64;
        self.report.realized_pnl = self.world.receipts.iter().map(|r| r.pnl).sum();
        let notes = std::mem::take(&mut self.notes);
        (self.report, notes)
    }
}

fn h_b256(h: &mut Fnv64, v: &B256) {
    for b in v.0 {
        h.write_u8(b);
    }
}

// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

/// Run one seed for the given number of ticks, stopping at the first violation.
pub fn run_pipeline_dst(seed: u64, ticks: u64, cfg: &PipelineConfig) -> PipelineDstReport {
    run_pipeline_dst_detailed(seed, ticks, cfg).0
}

/// As [run_pipeline_dst], also returning the first violation messages (empty when clean).
pub fn run_pipeline_dst_detailed(seed: u64, ticks: u64, cfg: &PipelineConfig) -> (PipelineDstReport, Vec<String>) {
    let mut sim = PipelineSim::new(seed, cfg);
    for _ in 0..ticks {
        sim.step();
        if sim.stopped || sim.report.violations > 0 {
            break;
        }
    }
    sim.finish()
}

/// Run the same seed twice and compare the full report (including the state hash).
pub fn verify_pipeline_determinism(seed: u64, ticks: u64, cfg: &PipelineConfig) -> bool {
    let a = run_pipeline_dst(seed, ticks, cfg);
    let b = run_pipeline_dst(seed, ticks, cfg);
    a == b && a.violations == 0
}

/// Seed of the i-th run of a suite.
pub fn pipeline_suite_seed(i: u64) -> u64 {
    Prng::stream(0x7069_7065_6c69_6e65, i).next_u64()
}

#[derive(Clone, Debug, Default)]
pub struct PipelineDstSuiteReport {
    pub seed_count: u64,
    pub ticks_per_seed: u64,
    pub total_ticks: u64,
    pub failed_seeds: u64,
    pub aggregate_hash: u64,
    pub plans: u64,
    pub routes: u64,
    pub sends: u64,
    pub landed: u64,
    pub reorgs: u64,
    pub tick_evictions: u64,
    pub engine_allocs: u64,
    pub invariant_checks: u64,
    pub first_failure: Option<(u64, String)>,
}

pub fn run_pipeline_dst_suite(seeds: u64, ticks: u64, cfg: &PipelineConfig) -> PipelineDstSuiteReport {
    let mut s = PipelineDstSuiteReport { seed_count: seeds, ticks_per_seed: ticks, ..Default::default() };
    let mut h = Fnv64::new();
    for i in 0..seeds {
        let seed = pipeline_suite_seed(i);
        let (r, notes) = run_pipeline_dst_detailed(seed, ticks, cfg);
        h.write_u64(r.state_hash);
        s.total_ticks += r.ticks;
        s.plans += r.plans;
        s.routes += r.routes;
        s.sends += r.sends;
        s.landed += r.landed;
        s.reorgs += r.reorgs;
        s.tick_evictions += r.tick_evictions;
        s.engine_allocs += r.engine_allocs;
        s.invariant_checks += r.invariant_checks;
        if r.violations > 0 {
            s.failed_seeds += 1;
            if s.first_failure.is_none() {
                s.first_failure = Some((seed, notes.first().cloned().unwrap_or_default()));
            }
        }
    }
    s.aggregate_hash = h.finish();
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine and checker keep multi-MiB arrays on the stack: run on a big one.
    fn big<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new().stack_size(256 << 20).spawn(f).expect("spawn").join().expect("test thread")
    }

    #[test]
    fn smoke_calm() {
        big(|| {
            let (r, notes) = run_pipeline_dst_detailed(1, 60, &PipelineConfig::calm());
            eprintln!("{r:#?}\n{notes:#?}");
            assert_eq!(r.violations, 0, "{notes:?}");
        });
    }

    fn clean(r: &PipelineDstReport, notes: &[String]) {
        assert_eq!(r.violations, 0, "seed {} first violation {}: {:?}", r.seed, r.first_violation, notes);
    }

    #[test]
    fn determinism_same_seed_identical() {
        big(|| {
            for seed in [3u64, 77] {
                assert!(verify_pipeline_determinism(seed, 120, &PipelineConfig::chaos()), "seed {seed}");
            }
        });
    }

    #[test]
    fn different_seeds_diverge() {
        big(|| {
            let a = run_pipeline_dst(11, 80, &PipelineConfig::chaos());
            let b = run_pipeline_dst(12, 80, &PipelineConfig::chaos());
            assert_eq!(a.violations + b.violations, 0);
            assert_ne!(a.state_hash, b.state_hash);
        });
    }

    #[test]
    fn multi_block_reorg_rollback_is_exact() {
        big(|| {
            let cfg = PipelineConfig { reorg_bps: 2_500, ..PipelineConfig::chaos() };
            let mut deepest = 0;
            for seed in 1..=4u64 {
                let (r, notes) = run_pipeline_dst_detailed(seed, 200, &cfg);
                clean(&r, &notes);
                assert!(r.reorgs > 0, "seed {seed}");
                deepest = deepest.max(r.max_reorg_depth);
            }
            assert!(deepest >= 2, "deepest reorg {deepest}");
        });
    }

    #[test]
    fn jit_storm_evicts_ticks_without_diverging() {
        big(|| {
            let cfg = PipelineConfig { jit_bps: 3_000, whale_bps: 1_500, ..PipelineConfig::calm() };
            let (r, notes) = run_pipeline_dst_detailed(5, 200, &cfg);
            clean(&r, &notes);
            assert!(r.jit_mints > 0 && r.tick_evictions > 0, "mints {} evictions {}", r.jit_mints, r.tick_evictions);
        });
    }

    #[test]
    fn kill_switch_blocks_sends() {
        big(|| {
            let cfg = PipelineConfig { kill_flip_bps: 1_500, kill_file_bps: 800, ..PipelineConfig::chaos() };
            let (r, notes) = run_pipeline_dst_detailed(9, 200, &cfg);
            clean(&r, &notes);
            assert!(r.kill_ticks > 0, "kill never observed");
        });
    }

    #[test]
    fn daily_loss_cap_halts_sends() {
        big(|| {
            let cfg = PipelineConfig { overpay_bps: 6_000, daily_loss_cap_wei: 1_000_000_000_000_000, day_jump_bps: 0, ..PipelineConfig::chaos() };
            let mut capped = 0;
            for seed in 1..=4u64 {
                let (r, notes) = run_pipeline_dst_detailed(seed, 250, &cfg);
                clean(&r, &notes);
                capped += r.loss_cap_ticks;
            }
            assert!(capped > 0, "loss cap never hit");
        });
    }

    #[test]
    fn ledger_mirrors_chain_outcomes() {
        big(|| {
            let cfg = PipelineConfig { ledger: true, ..PipelineConfig::chaos() };
            let s = run_pipeline_dst_suite(8, 200, &cfg);
            eprintln!("{s:?}");
            assert_eq!(s.failed_seeds, 0, "{:?}", s.first_failure);
            assert!(s.landed > 0, "no bundle ever landed: {s:?}");
        });
    }

    #[test]
    fn chaos_sweep_many_seeds() {
        big(|| {
            let s = run_pipeline_dst_suite(16, 250, &PipelineConfig::chaos());
            assert_eq!(s.failed_seeds, 0, "{:?}", s.first_failure);
            assert!(s.routes > 0 && s.sends > 0 && s.reorgs > 0 && s.plans > 0);
            assert_eq!(s.total_ticks, 16 * 250);
        });
    }

    #[test]
    fn suite_is_deterministic() {
        big(|| {
            let a = run_pipeline_dst_suite(3, 100, &PipelineConfig::small());
            let b = run_pipeline_dst_suite(3, 100, &PipelineConfig::small());
            assert_eq!(a.aggregate_hash, b.aggregate_hash);
            assert_eq!(a.failed_seeds, 0);
        });
    }

    /// Step a healthy run, then break one piece of state: the checker must notice.
    fn corrupted(seed: u64, damage: impl FnOnce(&mut PipelineSim) + Send + 'static) -> u64 {
        big(move || {
            let mut sim = PipelineSim::new(seed, &PipelineConfig::calm());
            for _ in 0..20 {
                sim.step();
            }
            assert_eq!(sim.report.violations, 0, "{:?}", sim.notes);
            damage(&mut sim);
            sim.ctx.decided = false;
            sim.check();
            sim.report.violations
        })
    }

    #[test]
    fn checker_catches_pool_state_corruption() {
        let v = corrupted(2, |s| {
            let n = s.engine.pool_count;
            for i in 0..n {
                if let Some(p) = s.engine.graph.pools[i].as_mut() {
                    if let PoolData::UniV2(v2) = &mut p.data {
                        v2.reserve0 += 1_000_000;
                        return;
                    }
                }
            }
            panic!("no v2 pool");
        });
        assert!(v > 0);
    }

    #[test]
    fn checker_catches_nonce_drift() {
        assert!(corrupted(3, |s| s.engine.nonce += 1) > 0);
    }

    #[test]
    fn checker_catches_pnl_drift() {
        assert!(corrupted(4, |s| s.engine.lifetime_pnl += 7) > 0);
    }

    #[test]
    fn checker_catches_dirty_arena() {
        assert!(corrupted(5, |s| s.engine.arena.dirty_count = 1) > 0);
    }

    #[test]
    fn checker_catches_param_divergence() {
        assert!(corrupted(6, |s| s.world.expected_rejected += 1) > 0);
    }
}
