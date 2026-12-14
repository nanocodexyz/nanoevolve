//! Deterministic simulated universe for the MEV engine DST harness.
//!
//! Everything here is driven by a seeded PRNG and a simulated clock. There is no wall clock, no
//! threads, no I/O and no heap allocation after construction: every collection is a fixed-capacity
//! array bounded by crate::limits or by a constant defined below.
//!
//! Fault classes (every one has an explicit probability in basis points in FaultConfig):
//!   RPC cluster   timeouts, TCP disconnects, stale heads, corrupt JSON, rate limits (429), outages and recovery
//!   Chain         late blocks, skipped slots, 1/2/deep reorgs, base fee spikes, swap triggers (dislocations)
//!   Titan/builder net errors, malformed, late, lost acks, rival outbids, non-Titan slot winners, nonce gaps
//!   Strategy      valid hot-reload vs corrupt strategy file
//!   Safety        kill-switch trip, adversarial losing trades

use super::prng::{Fnv64, Prng};
use crate::limits::{MAX_BUILDERS, MAX_PENDING_BUNDLES, MAX_REORG_DEPTH};

// ---------------------------------------------------------------------------------------------
// Explicit simulation limits (TigerStyle: everything bounded, nothing implicit)
// ---------------------------------------------------------------------------------------------

pub const NUM_NODES: usize = 3;
pub const NUM_POOLS: usize = 6;
/// Canonical blocks retained above the finalized anchor.
pub const CHAIN_RING: usize = 128;
pub const SLOT_MS: u64 = 12_000;
/// One engine tick == one slot of simulated time.
pub const TICK_MS: u64 = SLOT_MS;
pub const DAY_MS: u64 = 86_400_000;
pub const GENESIS_NUMBER: u64 = 20_000_000;
/// 2023-11-14T22:13:20Z: a day boundary falls ~1.8h into every run, so daily rollover is exercised.
pub const GENESIS_TS_MS: u64 = 1_700_000_000_000;
pub const GWEI: u128 = 1_000_000_000;
pub const ETH: u128 = 1_000_000_000_000_000_000;
pub const GENESIS_BASE_FEE: u128 = 20 * GWEI;
pub const MIN_BASE_FEE: u128 = GWEI;
pub const MAX_BASE_FEE: u128 = 2_000 * GWEI;
pub const PRICE_ONE: u64 = 1_000_000_000;
pub const GAS_PER_BUNDLE: u128 = 350_000;
/// Round-trip DEX fee (two legs) charged against any spread.
pub const DEX_FEE_BPS: u128 = 60;
pub const BPS: u128 = 10_000;
pub const MAX_STALE_LAG: u64 = 4;
pub const MAX_BLOCKS_PER_ADVANCE: usize = 4;
pub const MAX_TRIGGERS_PER_BLOCK: usize = 2;
pub const MAX_OURS_PER_BLOCK: usize = 2;
pub const BUNDLE_TTL_MS: u64 = 24_000;
pub const MAX_NONCE_AHEAD: u64 = 8;
pub const NODE_RECOVERY_GRACE_TICKS: u64 = 8;
pub const MAX_RPC_CALLS_PER_TICK: u32 = 96;
pub const RPC_TIMEOUT_MS: u64 = 500;
/// Pool depth (max notional) per pool in wei.
pub const POOL_DEPTH_WEI: [u128; NUM_POOLS] =
    [10 * ETH, 15 * ETH, 20 * ETH, 25 * ETH, 30 * ETH, 40 * ETH];

const _: () = assert!(CHAIN_RING >= 3 * MAX_REORG_DEPTH, "ring must hold several max-depth reorgs");
const _: () = assert!(NUM_NODES <= MAX_BUILDERS, "node count bounded by builder limit");
const _: () = assert!(MAX_PENDING_BUNDLES >= 8);
const _: () = assert!(MAX_REORG_DEPTH >= 6, "deep reorg scenario needs depth 6");
const _: () = assert!(NUM_POOLS >= 4);

// ---------------------------------------------------------------------------------------------
// Fault configuration
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultConfig {
    // --- RPC cluster (per call unless noted) ---
    pub rpc_timeout_bps: u32,
    pub rpc_disconnect_bps: u32,
    pub rpc_corrupt_json_bps: u32,
    pub rpc_rate_limit_bps: u32,
    /// Per node per tick: probability a healthy node starts an outage.
    pub rpc_node_down_bps: u32,
    /// Per node per tick: probability a node begins lagging behind the canonical head.
    pub rpc_stale_head_bps: u32,
    /// Hard bound on a single node outage in ticks (explicit limit, not a probability).
    pub rpc_down_max_ticks: u32,
    // --- Chain (per produced block unless noted) ---
    pub late_block_bps: u32,
    pub skipped_slot_bps: u32,
    pub reorg_1_bps: u32,
    pub reorg_2_bps: u32,
    pub reorg_deep_bps: u32,
    pub base_fee_spike_bps: u32,
    /// Per trigger slot (MAX_TRIGGERS_PER_BLOCK slots per block).
    pub swap_trigger_bps: u32,
    pub trigger_min_bps: u32,
    pub trigger_max_bps: u32,
    pub rival_close_bps: u32,
    /// Another tx from our EOA lands in the block (external nonce bump).
    pub foreign_tx_bps: u32,
    // --- Titan builder / auction (per submit or per block) ---
    pub bundle_net_error_bps: u32,
    pub bundle_malformed_bps: u32,
    pub bundle_late_reject_bps: u32,
    /// Builder accepted but the ack never reached us (we see a timeout).
    pub bundle_ack_lost_bps: u32,
    /// Probability Titan builds the slot's winning block.
    pub titan_win_bps: u32,
    /// Per eligible bundle: a rival searcher outbids us.
    pub rival_outbid_bps: u32,
    // --- Strategy hot reload (per tick) ---
    pub strategy_valid_bps: u32,
    pub strategy_corrupt_bps: u32,
    // --- Safety ---
    /// Per tick: operator trips the kill switch (sticky).
    pub kill_switch_bps: u32,
    /// Per landing: the trade executes at a loss despite a profitable simulation.
    pub adversarial_loss_bps: u32,
    pub adversarial_loss_max_wei: u128,
    /// Safety limit under test: engine halts at daily_pnl <= -daily_loss_cap_wei.
    pub daily_loss_cap_wei: u128,
    // --- Adversarial competitor & builder market faults (0 preserves legacy profiles) ---
    pub builder_drop_bps: u32,
    pub state_shift_spoiler_bps: u32,
    pub sandwich_jit_bps: u32,
    pub rival_min_bid_bps: u16,
    pub rival_max_bid_bps: u16,
}

impl FaultConfig {
    /// No random faults at all; Titan always wins. Scenario tests start here and enable what they need.
    pub const fn quiet() -> Self {
        Self {
            rpc_timeout_bps: 0,
            rpc_disconnect_bps: 0,
            rpc_corrupt_json_bps: 0,
            rpc_rate_limit_bps: 0,
            rpc_node_down_bps: 0,
            rpc_stale_head_bps: 0,
            rpc_down_max_ticks: 10,
            late_block_bps: 0,
            skipped_slot_bps: 0,
            reorg_1_bps: 0,
            reorg_2_bps: 0,
            reorg_deep_bps: 0,
            base_fee_spike_bps: 0,
            swap_trigger_bps: 0,
            trigger_min_bps: 120,
            trigger_max_bps: 400,
            rival_close_bps: 0,
            foreign_tx_bps: 0,
            bundle_net_error_bps: 0,
            bundle_malformed_bps: 0,
            bundle_late_reject_bps: 0,
            bundle_ack_lost_bps: 0,
            titan_win_bps: 10_000,
            rival_outbid_bps: 0,
            strategy_valid_bps: 0,
            strategy_corrupt_bps: 0,
            kill_switch_bps: 0,
            adversarial_loss_bps: 0,
            adversarial_loss_max_wei: 400_000_000_000_000_000,
            daily_loss_cap_wei: ETH,
            builder_drop_bps: 0,
            state_shift_spoiler_bps: 0,
            sandwich_jit_bps: 0,
            rival_min_bid_bps: 9_500,
            rival_max_bid_bps: 9_950,
        }
    }

    /// Full adversarial competitor market preset: 95-99.5% rivals, state-shift spoilers,
    /// sandwich+JIT competition, builder drops, and RPC stalls.
    pub const fn adversarial_market() -> Self {
        let mut c = Self::heavy();
        c.builder_drop_bps = 650;
        c.state_shift_spoiler_bps = 800;
        c.sandwich_jit_bps = 750;
        c.rival_min_bid_bps = 9_500;
        c.rival_max_bid_bps = 9_950;
        c
    }

    /// Mild noise: occasional everything.
    pub const fn calm() -> Self {
        let mut c = Self::quiet();
        c.rpc_timeout_bps = 100;
        c.rpc_disconnect_bps = 50;
        c.late_block_bps = 300;
        c.reorg_1_bps = 100;
        c.swap_trigger_bps = 5_000;
        c.titan_win_bps = 6_000;
        c.rival_outbid_bps = 1_500;
        c.strategy_valid_bps = 100;
        c.strategy_corrupt_bps = 100;
        c
    }

    /// Heavy faults across every class at once.
    pub const fn heavy() -> Self {
        let mut c = Self::quiet();
        c.rpc_timeout_bps = 400;
        c.rpc_disconnect_bps = 300;
        c.rpc_corrupt_json_bps = 200;
        c.rpc_rate_limit_bps = 200;
        c.rpc_node_down_bps = 60;
        c.rpc_stale_head_bps = 300;
        c.rpc_down_max_ticks = 12;
        c.late_block_bps = 1_000;
        c.skipped_slot_bps = 300;
        c.reorg_1_bps = 400;
        c.reorg_2_bps = 200;
        c.reorg_deep_bps = 80;
        c.base_fee_spike_bps = 150;
        c.swap_trigger_bps = 6_000;
        c.trigger_min_bps = 80;
        c.trigger_max_bps = 350;
        c.rival_close_bps = 2_000;
        c.foreign_tx_bps = 100;
        c.bundle_net_error_bps = 300;
        c.bundle_malformed_bps = 200;
        c.bundle_late_reject_bps = 200;
        c.bundle_ack_lost_bps = 300;
        c.titan_win_bps = 4_500;
        c.rival_outbid_bps = 2_500;
        c.strategy_valid_bps = 200;
        c.strategy_corrupt_bps = 300;
        c.kill_switch_bps = 2;
        c.adversarial_loss_bps = 150;
        c
    }

    /// RPC cluster in constant turmoil.
    pub const fn rpc_hell() -> Self {
        let mut c = Self::heavy();
        c.rpc_timeout_bps = 1_500;
        c.rpc_disconnect_bps = 1_000;
        c.rpc_corrupt_json_bps = 800;
        c.rpc_rate_limit_bps = 800;
        c.rpc_node_down_bps = 200;
        c.rpc_stale_head_bps = 900;
        c.rpc_down_max_ticks = 25;
        c.kill_switch_bps = 0;
        c
    }

    /// Reorgs of every depth, frequently.
    pub const fn reorg_storm() -> Self {
        let mut c = Self::heavy();
        c.reorg_1_bps = 1_200;
        c.reorg_2_bps = 800;
        c.reorg_deep_bps = 500;
        c.foreign_tx_bps = 400;
        c.kill_switch_bps = 0;
        c
    }

    /// Adversarial losing trades frequent enough to trip the daily loss cap.
    pub const fn loss_storm() -> Self {
        let mut c = Self::heavy();
        c.titan_win_bps = 9_000;
        c.rival_outbid_bps = 500;
        c.adversarial_loss_bps = 3_500;
        c.adversarial_loss_max_wei = 600_000_000_000_000_000;
        c.kill_switch_bps = 0;
        c
    }

    /// Profile used by the suite: rotates through the fault personalities by seed.
    pub const fn for_profile(index: u64) -> Self {
        match index % 5 {
            0 => Self::heavy(),
            1 => Self::rpc_hell(),
            2 => Self::reorg_storm(),
            3 => Self::loss_storm(),
            _ => Self::calm(),
        }
    }

    pub fn validate(&self) {
        let bps = [
            self.rpc_timeout_bps,
            self.rpc_disconnect_bps,
            self.rpc_corrupt_json_bps,
            self.rpc_rate_limit_bps,
            self.rpc_node_down_bps,
            self.rpc_stale_head_bps,
            self.late_block_bps,
            self.skipped_slot_bps,
            self.reorg_1_bps,
            self.reorg_2_bps,
            self.reorg_deep_bps,
            self.base_fee_spike_bps,
            self.swap_trigger_bps,
            self.trigger_min_bps,
            self.trigger_max_bps,
            self.rival_close_bps,
            self.foreign_tx_bps,
            self.bundle_net_error_bps,
            self.bundle_malformed_bps,
            self.bundle_late_reject_bps,
            self.bundle_ack_lost_bps,
            self.titan_win_bps,
            self.rival_outbid_bps,
            self.strategy_valid_bps,
            self.strategy_corrupt_bps,
            self.kill_switch_bps,
            self.adversarial_loss_bps,
        ];
        for b in bps {
            assert!(b <= 10_000, "FaultConfig: bps value {b} exceeds 10_000");
        }
        assert!(self.trigger_min_bps >= 1 && self.trigger_min_bps <= self.trigger_max_bps);
        assert!(self.trigger_max_bps < 5_000);
        assert!(self.rpc_down_max_ticks >= 2 && self.rpc_down_max_ticks <= 40);
        assert!(self.adversarial_loss_max_wei >= 1);
        assert!(self.daily_loss_cap_wei >= 1);
    }
}

// ---------------------------------------------------------------------------------------------
// Simulated clock
// ---------------------------------------------------------------------------------------------

/// Monotonic millisecond clock. It can only move forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimClock {
    now_ms: u64,
}

impl SimClock {
    pub const fn new(start_ms: u64) -> Self {
        Self { now_ms: start_ms }
    }

    #[inline]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    #[inline]
    pub fn advance(&mut self, delta_ms: u64) {
        let next = self.now_ms.checked_add(delta_ms).expect("SimClock overflow");
        assert!(next >= self.now_ms);
        self.now_ms = next;
    }

    /// Move to at least t (never backwards).
    #[inline]
    pub fn advance_to_at_least(&mut self, t_ms: u64) {
        if t_ms > self.now_ms {
            self.now_ms = t_ms;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Strategy file (hot reload)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Strategy {
    pub version: u32,
    pub bid_bps: u32,
    pub min_profit_wei: u128,
    pub max_notional_wei: u128,
    pub checksum: u64,
}

impl Strategy {
    pub const BID_MIN_BPS: u32 = 5_000;
    pub const BID_MAX_BPS: u32 = 9_900;
    pub const MIN_PROFIT_FLOOR_WEI: u128 = 10_000_000_000_000;
    pub const NOTIONAL_MIN_WEI: u128 = ETH;
    pub const NOTIONAL_MAX_WEI: u128 = 100 * ETH;

    pub fn compute_checksum(&self) -> u64 {
        let mut h = Fnv64::new();
        h.write_u64(self.version as u64);
        h.write_u64(self.bid_bps as u64);
        h.write_u128(self.min_profit_wei);
        h.write_u128(self.max_notional_wei);
        h.finish()
    }

    pub fn sealed(mut self) -> Self {
        self.checksum = self.compute_checksum();
        self
    }

    /// The initial (v1) strategy the engine boots with.
    pub fn initial() -> Self {
        Self { version: 1, bid_bps: 8_500, min_profit_wei: ETH / 1_000, max_notional_wei: 40 * ETH, checksum: 0 }
            .sealed()
    }

    /// Full validation: integrity checksum plus semantic bounds. A strategy that fails this must
    /// never become active.
    pub fn is_valid(&self) -> bool {
        self.version >= 1
            && self.checksum == self.compute_checksum()
            && self.bid_bps >= Self::BID_MIN_BPS
            && self.bid_bps <= Self::BID_MAX_BPS
            && self.min_profit_wei >= Self::MIN_PROFIT_FLOOR_WEI
            && self.max_notional_wei >= Self::NOTIONAL_MIN_WEI
            && self.max_notional_wei <= Self::NOTIONAL_MAX_WEI
    }

    pub fn digest(&self) -> u64 {
        let mut h = Fnv64::new();
        h.write_u64(self.version as u64);
        h.write_u64(self.checksum);
        h.finish()
    }
}

// ---------------------------------------------------------------------------------------------
// Chain data model
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LandedRec {
    pub bundle_id: u64,
    pub nonce: u64,
    /// Realized PnL in wei after gas and bribe (negative for an adversarial loss).
    pub pnl_wei: i128,
}

impl LandedRec {
    pub const ZERO: Self = Self { bundle_id: 0, nonce: 0, pnl_wei: 0 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRec {
    pub number: u64,
    pub hash: u64,
    pub parent_hash: u64,
    pub ts_ms: u64,
    pub base_fee_wei: u128,
    /// Pool spot prices after this block (fixed-point, PRICE_ONE == 1.0).
    pub pools: [u64; NUM_POOLS],
    pub ours: [LandedRec; MAX_OURS_PER_BLOCK],
    pub ours_len: u8,
    /// Txs from our EOA that are not our bundles (external nonce use).
    pub foreign_txs: u8,
}

impl BlockRec {
    pub const ZERO: Self = Self {
        number: 0,
        hash: 0,
        parent_hash: 0,
        ts_ms: 0,
        base_fee_wei: 0,
        pools: [PRICE_ONE; NUM_POOLS],
        ours: [LandedRec::ZERO; MAX_OURS_PER_BLOCK],
        ours_len: 0,
        foreign_txs: 0,
    };

    pub fn genesis() -> Self {
        let mut b = Self::ZERO;
        b.number = GENESIS_NUMBER;
        b.hash = mix_hash(0x6e65_7369_73, GENESIS_NUMBER, GENESIS_TS_MS, 0);
        b.parent_hash = 0;
        b.ts_ms = GENESIS_TS_MS;
        b.base_fee_wei = GENESIS_BASE_FEE;
        b
    }

    /// Nonce-consuming txs from our EOA in this block.
    #[inline]
    pub fn txs_committed(&self) -> u64 {
        self.ours_len as u64 + self.foreign_txs as u64
    }

    #[inline]
    pub fn pnl_wei(&self) -> i128 {
        let mut s = 0i128;
        for i in 0..(self.ours_len as usize).min(MAX_OURS_PER_BLOCK) {
            s += self.ours[i].pnl_wei;
        }
        s
    }

    #[inline]
    pub fn day(&self) -> u64 {
        self.ts_ms / DAY_MS
    }

    pub fn ours_slice(&self) -> &[LandedRec] {
        assert!((self.ours_len as usize) <= MAX_OURS_PER_BLOCK);
        &self.ours[..self.ours_len as usize]
    }
}

pub fn mix_hash(parent_hash: u64, number: u64, ts_ms: u64, salt: u64) -> u64 {
    let mut h = Fnv64::new();
    h.write_u64(parent_hash);
    h.write_u64(number);
    h.write_u64(ts_ms);
    h.write_u64(salt);
    h.finish() | 1
}

// ---------------------------------------------------------------------------------------------
// Arbitrage economics (pure functions shared by the chain simulator and the engine's pre-send sim)
// ---------------------------------------------------------------------------------------------

#[inline]
pub fn spread_bps(pa: u64, pb: u64) -> u128 {
    assert!(pa > 0 && pb > 0);
    let (lo, hi) = if pa <= pb { (pa as u128, pb as u128) } else { (pb as u128, pa as u128) };
    (hi - lo) * BPS / lo
}

#[inline]
pub fn pair_notional(a: usize, b: usize, max_notional_wei: u128) -> u128 {
    assert!(a < NUM_POOLS && b < NUM_POOLS && a != b);
    POOL_DEPTH_WEI[a].min(POOL_DEPTH_WEI[b]).min(max_notional_wei)
}

#[inline]
pub fn gross_profit_wei(pa: u64, pb: u64, notional_wei: u128) -> u128 {
    let s = spread_bps(pa, pb);
    if s <= DEX_FEE_BPS { 0 } else { notional_wei * (s - DEX_FEE_BPS) / BPS }
}

/// Gross minus builder bribe (bid_bps of gross) minus gas at base_fee_wei.
#[inline]
pub fn net_after_costs(gross: u128, bid_bps: u32, base_fee_wei: u128) -> i128 {
    assert!(bid_bps as u128 <= BPS);
    let bribe = gross * bid_bps as u128 / BPS;
    let gas = GAS_PER_BUNDLE * base_fee_wei;
    gross as i128 - bribe as i128 - gas as i128
}

// ---------------------------------------------------------------------------------------------
// Bundles and the Titan builder queue
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub id: u64,
    pub nonce: u64,
    pub target_block: u64,
    pub valid_until_ms: u64,
    pub pool_a: u8,
    pub pool_b: u8,
    pub bid_bps: u32,
    pub notional_wei: u128,
    /// The engine's own simulated net profit at send time.
    pub sim_net_profit_wei: i128,
}

impl Bundle {
    pub const ZERO: Self = Self {
        id: 0,
        nonce: 0,
        target_block: 0,
        valid_until_ms: 0,
        pool_a: 0,
        pool_b: 1,
        bid_bps: 0,
        notional_wei: 0,
        sim_net_profit_wei: 0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Malformed,
    TooLate,
    StaleNonce,
    NonceGap,
    QueueFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitResult {
    Accepted,
    Rejected(RejectReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Connection failed before the builder saw the bundle: definitely NOT accepted.
    Network,
    /// Request sent, response lost: the builder MAY have accepted it.
    AckLost,
}

struct TitanQueue {
    entries: [Bundle; MAX_PENDING_BUNDLES],
    used: [bool; MAX_PENDING_BUNDLES],
    len: usize,
}

impl TitanQueue {
    const fn new() -> Self {
        Self { entries: [Bundle::ZERO; MAX_PENDING_BUNDLES], used: [false; MAX_PENDING_BUNDLES], len: 0 }
    }

    fn push(&mut self, b: Bundle) -> bool {
        assert!(self.len <= MAX_PENDING_BUNDLES);
        for i in 0..MAX_PENDING_BUNDLES {
            if !self.used[i] {
                self.used[i] = true;
                self.entries[i] = b;
                self.len += 1;
                return true;
            }
        }
        false
    }

    /// Remove and return the lowest-nonce bundle targeting exactly block_number.
    fn take_next_for(&mut self, block_number: u64) -> Option<Bundle> {
        let mut best: Option<usize> = None;
        for i in 0..MAX_PENDING_BUNDLES {
            if self.used[i] && self.entries[i].target_block == block_number {
                best = match best {
                    Some(j) if self.entries[j].nonce <= self.entries[i].nonce => Some(j),
                    _ => Some(i),
                };
            }
        }
        let i = best?;
        self.used[i] = false;
        self.len -= 1;
        Some(self.entries[i])
    }

    /// Drop everything targeting a block at or below block_number; returns how many were dropped.
    fn purge_through(&mut self, block_number: u64) -> u64 {
        let mut n = 0;
        for i in 0..MAX_PENDING_BUNDLES {
            if self.used[i] && self.entries[i].target_block <= block_number {
                self.used[i] = false;
                self.len -= 1;
                n += 1;
            }
        }
        n
    }
}

// ---------------------------------------------------------------------------------------------
// Canonical chain
// ---------------------------------------------------------------------------------------------

pub struct Chain {
    pub anchor: BlockRec,
    pub final_txs: u64,
    pub final_pnl: i128,
    blocks: [BlockRec; CHAIN_RING],
    len: usize,
    pub next_due_ms: u64,
    salt: u64,
}

impl Chain {
    fn new() -> Self {
        let g = BlockRec::genesis();
        Self {
            anchor: g,
            final_txs: 0,
            final_pnl: 0,
            blocks: [BlockRec::ZERO; CHAIN_RING],
            len: 0,
            next_due_ms: g.ts_ms + SLOT_MS,
            salt: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn head(&self) -> &BlockRec {
        if self.len == 0 { &self.anchor } else { &self.blocks[self.len - 1] }
    }

    pub fn head_number(&self) -> u64 {
        self.head().number
    }

    pub fn block_at(&self, number: u64) -> Option<BlockRec> {
        if number < self.anchor.number {
            return None;
        }
        if number == self.anchor.number {
            return Some(self.anchor);
        }
        let idx = (number - self.anchor.number - 1) as usize;
        if idx < self.len { Some(self.blocks[idx]) } else { None }
    }

    /// Nonce-consuming txs (ours + foreign) on the canonical chain through block number.
    pub fn committed_through(&self, number: u64) -> Option<u64> {
        if number < self.anchor.number {
            return None;
        }
        let mut total = self.final_txs;
        for i in 0..self.len {
            if self.blocks[i].number <= number {
                total += self.blocks[i].txs_committed();
            }
        }
        Some(total)
    }

    /// Realized PnL of our bundles on the canonical chain through block number.
    pub fn pnl_through(&self, number: u64) -> Option<i128> {
        if number < self.anchor.number {
            return None;
        }
        let mut total = self.final_pnl;
        for i in 0..self.len {
            if self.blocks[i].number <= number {
                total += self.blocks[i].pnl_wei();
            }
        }
        Some(total)
    }

    pub fn landed_through(&self, number: u64) -> Option<u64> {
        if number < self.anchor.number {
            return None;
        }
        let mut total = 0u64;
        for i in 0..self.len {
            if self.blocks[i].number <= number {
                total += self.blocks[i].ours_len as u64;
            }
        }
        Some(total)
    }

    fn push(&mut self, b: BlockRec) {
        let head = *self.head();
        assert_eq!(b.number, head.number + 1, "chain push: non-contiguous number");
        assert_eq!(b.parent_hash, head.hash, "chain push: parent hash mismatch");
        assert!(b.ts_ms > head.ts_ms, "chain push: timestamps must strictly increase");
        if self.len == CHAIN_RING {
            let old = self.blocks[0];
            self.final_txs += old.txs_committed();
            self.final_pnl += old.pnl_wei();
            self.anchor = old;
            for i in 1..CHAIN_RING {
                self.blocks[i - 1] = self.blocks[i];
            }
            self.len -= 1;
        }
        self.blocks[self.len] = b;
        self.len += 1;
    }

    fn pop(&mut self) -> BlockRec {
        assert!(self.len > 0, "chain pop: nothing above the anchor");
        self.len -= 1;
        self.blocks[self.len]
    }

    fn next_salt(&mut self) -> u64 {
        self.salt += 1;
        self.salt
    }
}

// ---------------------------------------------------------------------------------------------
// RPC cluster
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcError {
    Timeout,
    Disconnect,
    RateLimited,
    CorruptJson,
    /// Node does not (yet) have the requested block: a lagging node.
    NotFound,
    /// Requested block is older than the retained window. Must never happen in a healthy run.
    Pruned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadObs {
    pub number: u64,
    pub hash: u64,
    pub ts_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeState {
    pub down_until_tick: u64,
    pub was_down: bool,
    pub immune_until_tick: u64,
    pub stale_until_tick: u64,
    pub stale_lag: u64,
    pub rate_limited_until_ms: u64,
    pub disconnected_until_ms: u64,
}

impl NodeState {
    #[inline]
    pub fn is_down(&self, tick: u64) -> bool {
        tick < self.down_until_tick
    }

    #[inline]
    pub fn is_stale(&self, tick: u64) -> bool {
        tick < self.stale_until_tick
    }
}

// ---------------------------------------------------------------------------------------------
// Scripted (non-random) fault injection for focused scenario tests
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct Scripted {
    /// Every produced head block resets pools to a fresh 4% dislocation between pool 0 and 1.
    pub force_dislocation_every_block: bool,
    pub force_dislocation_next: bool,
    /// Reorg this many blocks when the next block is produced.
    pub reorg_depth_next: Option<usize>,
    /// The next landing executes at exactly this loss (wei).
    pub loss_next_wei: Option<u128>,
    /// Every landing executes at exactly this loss (wei).
    pub loss_every_wei: Option<u128>,
    pub kill_next: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorldStats {
    pub blocks_produced: u64,
    pub late_blocks: u64,
    pub skipped_slots: u64,
    pub reorgs: u64,
    pub reorgs_depth1: u64,
    pub reorgs_depth2: u64,
    pub reorgs_deep: u64,
    pub max_reorg_depth: u64,
    pub blocks_dropped: u64,
    pub landed_invalidated: u64,
    pub base_fee_spikes: u64,
    pub swap_triggers: u64,
    pub forced_dislocations: u64,
    pub rival_closes: u64,
    pub foreign_txs: u64,
    pub rpc_calls: u64,
    pub rpc_timeouts: u64,
    pub rpc_disconnects: u64,
    pub rpc_rate_limits: u64,
    pub rpc_corrupt: u64,
    pub rpc_down_refusals: u64,
    pub rpc_not_found: u64,
    pub node_outages: u64,
    pub node_recoveries: u64,
    pub stale_episodes: u64,
    pub submits: u64,
    pub submit_net_errors: u64,
    pub submit_malformed: u64,
    pub submit_late: u64,
    pub submit_stale_nonce: u64,
    pub submit_nonce_gap: u64,
    pub submit_queue_full: u64,
    pub submit_accepted: u64,
    pub submit_ack_lost: u64,
    pub landed: u64,
    pub miss_non_titan: u64,
    pub miss_outbid: u64,
    pub miss_late_target: u64,
    pub miss_block_full: u64,
    pub miss_reverted: u64,
    pub miss_expired_unplaced: u64,
    pub drop_stale_nonce: u64,
    pub drop_nonce_gap: u64,
    pub adversarial_losses: u64,
    pub strategy_valid_offered: u64,
    pub strategy_corrupt_offered: u64,
    pub kill_trips: u64,
    pub builder_drops: u64,
    pub state_shift_spoilers: u64,
    pub sandwich_jit_events: u64,
}

// ---------------------------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------------------------

pub struct FaultWorld {
    pub cfg: FaultConfig,
    pub clock: SimClock,
    pub chain: Chain,
    pub nodes: [NodeState; NUM_NODES],
    titan: TitanQueue,
    pub tick: u64,
    rng_rpc: Prng,
    rng_chain: Prng,
    rng_builder: Prng,
    rng_strategy: Prng,
    rng_safety: Prng,
    pub kill_flag: bool,
    pub kill_set_tick: Option<u64>,
    pending_file: Option<Strategy>,
    pub last_valid_version: u32,
    pub scripted: Scripted,
    pub stats: WorldStats,
    rpc_calls_this_tick: u32,
}

impl FaultWorld {
    pub fn new(seed: u64, cfg: FaultConfig) -> Self {
        cfg.validate();
        let genesis = BlockRec::genesis();
        Self {
            cfg,
            clock: SimClock::new(genesis.ts_ms),
            chain: Chain::new(),
            nodes: [NodeState::default(); NUM_NODES],
            titan: TitanQueue::new(),
            tick: 0,
            rng_rpc: Prng::stream(seed, 1),
            rng_chain: Prng::stream(seed, 2),
            rng_builder: Prng::stream(seed, 3),
            rng_strategy: Prng::stream(seed, 4),
            rng_safety: Prng::stream(seed, 5),
            kill_flag: false,
            kill_set_tick: None,
            pending_file: None,
            last_valid_version: 1,
            scripted: Scripted::default(),
            stats: WorldStats::default(),
            rpc_calls_this_tick: 0,
        }
    }

    pub fn genesis(&self) -> BlockRec {
        BlockRec::genesis()
    }

    // ------------------------------------------------------------------ scripted controls

    /// All nodes refuse service for the next n ticks (starting with the next begin_tick).
    pub fn script_all_rpcs_down(&mut self, ticks: u64) {
        assert!(ticks >= 1 && ticks <= 64);
        for n in self.nodes.iter_mut() {
            n.down_until_tick = self.tick + 1 + ticks;
            n.was_down = true;
        }
    }

    pub fn script_reorg(&mut self, depth: usize) {
        assert!(depth >= 1 && depth <= MAX_REORG_DEPTH);
        self.scripted.reorg_depth_next = Some(depth);
    }

    pub fn script_kill_switch(&mut self) {
        self.scripted.kill_next = true;
    }

    pub fn script_loss_next(&mut self, wei: u128) {
        self.scripted.loss_next_wei = Some(wei);
    }

    pub fn pending_bundles_at_builder(&self) -> usize {
        self.titan.len
    }

    // ------------------------------------------------------------------ tick driver

    /// Advance the world to tick: clock, node health, chain production, strategy file, kill switch.
    pub fn begin_tick(&mut self, tick: u64) {
        assert_eq!(tick, self.tick + 1, "ticks must be consecutive");
        self.tick = tick;
        self.rpc_calls_this_tick = 0;
        self.clock.advance_to_at_least(GENESIS_TS_MS + tick * TICK_MS + 1);
        self.update_nodes();
        self.advance_chain();
        self.offer_strategy_file();
        self.roll_kill_switch();
    }

    fn update_nodes(&mut self) {
        let cfg = self.cfg;
        let tick = self.tick;
        for i in 0..NUM_NODES {
            // Draw unconditionally so streams stay aligned whatever the node's current state.
            let start_outage = self.rng_rpc.chance(cfg.rpc_node_down_bps);
            let outage_len = self.rng_rpc.next_range_inclusive(2, cfg.rpc_down_max_ticks as u64);
            let start_stale = self.rng_rpc.chance(cfg.rpc_stale_head_bps);
            let stale_len = self.rng_rpc.next_range_inclusive(1, 6);
            let stale_lag = self.rng_rpc.next_range_inclusive(1, MAX_STALE_LAG);

            let n = &mut self.nodes[i];
            if n.was_down && !n.is_down(tick) {
                n.was_down = false;
                n.immune_until_tick = tick + NODE_RECOVERY_GRACE_TICKS;
                self.stats.node_recoveries += 1;
            }
            if !n.is_down(tick) && tick >= n.immune_until_tick && start_outage {
                n.down_until_tick = tick + outage_len;
                n.was_down = true;
                self.stats.node_outages += 1;
            }
            if !n.is_stale(tick) && start_stale {
                n.stale_until_tick = tick + stale_len;
                n.stale_lag = stale_lag;
                self.stats.stale_episodes += 1;
            }
            assert!(n.stale_lag <= MAX_STALE_LAG);
        }
    }

    fn offer_strategy_file(&mut self) {
        let cfg = self.cfg;
        assert!(self.pending_file.is_none(), "engine must poll the strategy file every tick");
        let valid_roll = self.rng_strategy.chance(cfg.strategy_valid_bps);
        let corrupt_roll = self.rng_strategy.chance(cfg.strategy_corrupt_bps);
        let kind = self.rng_strategy.next_range(0, 5);
        let bid = self.rng_strategy.next_range_inclusive(Strategy::BID_MIN_BPS as u64 + 1_000, Strategy::BID_MAX_BPS as u64 - 400) as u32;
        let min_profit = self.rng_strategy.next_range_u128(ETH / 10_000, ETH / 100);
        let notional = self.rng_strategy.next_range_u128(10 * ETH, 50 * ETH);
        if valid_roll {
            self.last_valid_version += 1;
            let s = Strategy { version: self.last_valid_version, bid_bps: bid, min_profit_wei: min_profit, max_notional_wei: notional, checksum: 0 }
                .sealed();
            assert!(s.is_valid());
            self.pending_file = Some(s);
            self.stats.strategy_valid_offered += 1;
        } else if corrupt_roll {
            let good = Strategy { version: self.last_valid_version + 1, bid_bps: bid, min_profit_wei: min_profit, max_notional_wei: notional, checksum: 0 }
                .sealed();
            let bad = match kind {
                // Flipped checksum bit (torn write).
                0 => Strategy { checksum: good.checksum ^ 0x40, ..good },
                // Sealed, but bid above 100%.
                1 => Strategy { bid_bps: 10_001, ..good }.sealed(),
                // Sealed, but zero minimum profit: would permit non-positive trades.
                2 => Strategy { min_profit_wei: 0, ..good }.sealed(),
                // Sealed, valid content, but a stale (non-increasing) version.
                3 => Strategy { version: self.last_valid_version, ..good }.sealed(),
                // Truncated file: all zeros.
                _ => Strategy { version: 0, bid_bps: 0, min_profit_wei: 0, max_notional_wei: 0, checksum: 0 },
            };
            assert!(!bad.is_valid() || bad.version <= self.last_valid_version);
            self.pending_file = Some(bad);
            self.stats.strategy_corrupt_offered += 1;
        }
    }

    fn roll_kill_switch(&mut self) {
        let cfg = self.cfg;
        let roll = self.rng_safety.chance(cfg.kill_switch_bps);
        if !self.kill_flag && (roll || self.scripted.kill_next) {
            self.kill_flag = true;
            self.kill_set_tick = Some(self.tick);
            self.scripted.kill_next = false;
            self.stats.kill_trips += 1;
        }
    }

    /// Operator-visible files polled by the engine (local reads: they cannot fail).
    pub fn poll_kill_switch(&self) -> bool {
        self.kill_flag
    }

    pub fn poll_strategy_file(&mut self) -> Option<Strategy> {
        self.pending_file.take()
    }

    // ------------------------------------------------------------------ chain production

    fn advance_chain(&mut self) {
        let mut produced = 0;
        while self.chain.next_due_ms <= self.clock.now_ms() && produced < MAX_BLOCKS_PER_ADVANCE {
            let ts = self.chain.next_due_ms;
            self.produce_next(ts);
            let cfg = self.cfg;
            let late = self.rng_chain.chance(cfg.late_block_bps);
            let skipped = self.rng_chain.chance(cfg.skipped_slot_bps);
            let late_gap = self.rng_chain.next_range_inclusive(14_000, 30_000);
            let gap = if skipped {
                self.stats.skipped_slots += 1;
                2 * SLOT_MS
            } else if late {
                self.stats.late_blocks += 1;
                late_gap
            } else {
                SLOT_MS
            };
            self.chain.next_due_ms = ts + gap;
            produced += 1;
        }
    }

    fn produce_next(&mut self, ts: u64) {
        let cfg = self.cfg;
        let deep = self.rng_chain.chance(cfg.reorg_deep_bps);
        let two = self.rng_chain.chance(cfg.reorg_2_bps);
        let one = self.rng_chain.chance(cfg.reorg_1_bps);
        let deep_depth = self.rng_chain.next_range_inclusive(3, MAX_REORG_DEPTH as u64) as usize;
        let mut depth = if deep {
            deep_depth
        } else if two {
            2
        } else if one {
            1
        } else {
            0
        };
        if let Some(d) = self.scripted.reorg_depth_next.take() {
            depth = d;
        }
        let depth = depth.min(self.chain.len());
        assert!(depth <= MAX_REORG_DEPTH);
        if depth > 0 {
            self.do_reorg(depth);
        }
        let parent = *self.chain.head();
        let blk = self.build_head_block(&parent, ts);
        self.chain.push(blk);
        self.stats.blocks_produced += 1;
    }

    fn do_reorg(&mut self, depth: usize) {
        for _ in 0..depth {
            let dropped = self.chain.pop();
            self.stats.blocks_dropped += 1;
            self.stats.landed_invalidated += dropped.ours_len as u64;
        }
        self.stats.reorgs += 1;
        match depth {
            1 => self.stats.reorgs_depth1 += 1,
            2 => self.stats.reorgs_depth2 += 1,
            _ => self.stats.reorgs_deep += 1,
        }
        self.stats.max_reorg_depth = self.stats.max_reorg_depth.max(depth as u64);
        // The winning fork replaces the dropped blocks (depth) before the new head is built.
        let ancestor = *self.chain.head();
        for i in 1..=depth as u64 {
            let parent = *self.chain.head();
            let ts = ancestor.ts_ms + i * SLOT_MS;
            let blk = self.build_block_core(&parent, ts);
            self.chain.push(blk);
        }
    }

    /// Evolve base fee and pool state from parent. No bundles land here.
    fn build_block_core(&mut self, parent: &BlockRec, ts: u64) -> BlockRec {
        let cfg = self.cfg;
        assert!(ts > parent.ts_ms);
        // --- EIP-1559 style base fee drift, with mean reversion after spikes ---
        let high = parent.base_fee_wei > 3 * GENESIS_BASE_FEE;
        let delta: i128 = if high {
            -(self.rng_chain.next_range_inclusive(300, 1250) as i128)
        } else {
            self.rng_chain.next_range_inclusive(0, 2500) as i128 - 1250
        };
        let mut base = (parent.base_fee_wei as i128 * (10_000 + delta) / 10_000) as u128;
        if self.rng_chain.chance(cfg.base_fee_spike_bps) {
            let mult = self.rng_chain.next_range_inclusive(2, 10) as u128;
            base = base.saturating_mul(mult);
            self.stats.base_fee_spikes += 1;
        }
        let base = base.clamp(MIN_BASE_FEE, MAX_BASE_FEE);

        // --- pool state: mean reversion, swap triggers, rival arbitrage ---
        let mut pools = parent.pools;
        for p in pools.iter_mut() {
            let one = PRICE_ONE as i64;
            let cur = *p as i64;
            *p = (cur + (one - cur) / 16) as u64;
        }
        for _ in 0..MAX_TRIGGERS_PER_BLOCK {
            let fire = self.rng_chain.chance(cfg.swap_trigger_bps);
            let idx = self.rng_chain.pick_index(NUM_POOLS);
            let up = self.rng_chain.chance(5_000);
            let mag = self.rng_chain.next_range_inclusive(cfg.trigger_min_bps as u64, cfg.trigger_max_bps as u64);
            if fire {
                let p = pools[idx] as u128;
                let moved = if up { p * (10_000 + mag as u128) / 10_000 } else { p * (10_000 - mag as u128) / 10_000 };
                pools[idx] = (moved as u64).clamp(PRICE_ONE / 2, PRICE_ONE * 2);
                self.stats.swap_triggers += 1;
            }
        }
        if self.rng_chain.chance(cfg.rival_close_bps) {
            close_widest_pair(&mut pools);
            self.stats.rival_closes += 1;
        }
        let salt = self.chain.next_salt();
        let number = parent.number + 1;
        BlockRec {
            number,
            hash: mix_hash(parent.hash, number, ts, salt),
            parent_hash: parent.hash,
            ts_ms: ts,
            base_fee_wei: base,
            pools,
            ours: [LandedRec::ZERO; MAX_OURS_PER_BLOCK],
            ours_len: 0,
            foreign_txs: 0,
        }
    }

    fn build_head_block(&mut self, parent: &BlockRec, ts: u64) -> BlockRec {
        let cfg = self.cfg;
        let mut blk = self.build_block_core(parent, ts);
        if self.rng_chain.chance(cfg.foreign_tx_bps) {
            blk.foreign_txs = 1;
            self.stats.foreign_txs += 1;
        }
        let committed_before = self
            .chain
            .committed_through(parent.number)
            .expect("parent is within the retained window");
        self.land_bundles(&mut blk, committed_before);
        // A scripted swap trigger lands AFTER our arbitrage in the same block (so the engine sees a
        // fresh dislocation at every head), while landings execute against the pre-trigger state.
        if self.scripted.force_dislocation_every_block || self.scripted.force_dislocation_next {
            blk.pools = [PRICE_ONE; NUM_POOLS];
            blk.pools[0] = PRICE_ONE / 100 * 104;
            self.scripted.force_dislocation_next = false;
            self.stats.forced_dislocations += 1;
        }
        blk
    }

    /// The Titan auction for this block: who lands, who is outbid, who is dropped.
    fn land_bundles(&mut self, blk: &mut BlockRec, committed_before: u64) {
        let cfg = self.cfg;
        let mut nonce = committed_before + blk.foreign_txs as u64;
        let titan_wins = self.rng_builder.chance(cfg.titan_win_bps);
        let mut iterations = 0;
        while let Some(b) = self.titan.take_next_for(blk.number) {
            iterations += 1;
            assert!(iterations <= MAX_PENDING_BUNDLES, "auction loop bound exceeded");
            if !titan_wins {
                self.stats.miss_non_titan += 1;
                continue;
            }
            if blk.ts_ms > b.valid_until_ms {
                self.stats.miss_late_target += 1;
                continue;
            }
            if (blk.ours_len as usize) >= MAX_OURS_PER_BLOCK {
                self.stats.miss_block_full += 1;
                continue;
            }
            if b.nonce < nonce {
                self.stats.drop_stale_nonce += 1;
                continue;
            }
            if b.nonce > nonce {
                self.stats.drop_nonce_gap += 1;
                continue;
            }
            if cfg.builder_drop_bps > 0 && self.rng_builder.chance(cfg.builder_drop_bps) {
                self.stats.builder_drops += 1;
                self.stats.miss_non_titan += 1;
                continue;
            }
            if cfg.state_shift_spoiler_bps > 0 && self.rng_builder.chance(cfg.state_shift_spoiler_bps) {
                self.stats.state_shift_spoilers += 1;
                self.stats.miss_reverted += 1;
                continue;
            }
            if cfg.sandwich_jit_bps > 0 && self.rng_builder.chance(cfg.sandwich_jit_bps) {
                self.stats.sandwich_jit_events += 1;
                self.stats.miss_outbid += 1;
                continue;
            }
            if self.rng_builder.chance(cfg.rival_outbid_bps) {
                self.stats.miss_outbid += 1;
                continue;
            }
            let adversarial_roll = self.rng_safety.chance(cfg.adversarial_loss_bps);
            let loss_draw = self.rng_safety.next_range_u128(1, cfg.adversarial_loss_max_wei + 1);
            let scripted_loss = self.scripted.loss_next_wei.take().or(self.scripted.loss_every_wei);
            let a = b.pool_a as usize;
            let c = b.pool_b as usize;
            assert!(a < NUM_POOLS && c < NUM_POOLS && a != c);
            let pnl: i128;
            if let Some(loss) = scripted_loss {
                pnl = -(loss as i128);
                self.stats.adversarial_losses += 1;
            } else if adversarial_roll {
                pnl = -(loss_draw as i128);
                self.stats.adversarial_losses += 1;
            } else {
                let gross = gross_profit_wei(blk.pools[a], blk.pools[c], b.notional_wei);
                let net = net_after_costs(gross, b.bid_bps, blk.base_fee_wei);
                if gross == 0 || net <= 0 {
                    // The executor's min-profit check reverts the bundle: it never lands.
                    self.stats.miss_reverted += 1;
                    continue;
                }
                let mid = ((blk.pools[a] as u128 + blk.pools[c] as u128) / 2) as u64;
                blk.pools[a] = mid;
                blk.pools[c] = mid;
                pnl = net;
            }
            let slot = blk.ours_len as usize;
            blk.ours[slot] = LandedRec { bundle_id: b.id, nonce: b.nonce, pnl_wei: pnl };
            blk.ours_len += 1;
            nonce += 1;
            self.stats.landed += 1;
        }
        self.stats.miss_expired_unplaced += self.titan.purge_through(blk.number);
    }

    // ------------------------------------------------------------------ RPC surface

    fn view_head_number(&self, node: usize) -> u64 {
        let head = self.chain.head_number();
        let n = &self.nodes[node];
        if n.is_stale(self.tick) { head.saturating_sub(n.stale_lag).max(self.chain.anchor.number) } else { head }
    }

    fn rpc_gate(&mut self, node: usize) -> Result<(), RpcError> {
        assert!(node < NUM_NODES);
        self.rpc_calls_this_tick += 1;
        assert!(self.rpc_calls_this_tick <= MAX_RPC_CALLS_PER_TICK, "engine exceeded the per-tick RPC budget");
        self.stats.rpc_calls += 1;
        let cfg = self.cfg;
        let latency = self.rng_rpc.next_range_inclusive(10, 60);
        let timeout_roll = self.rng_rpc.chance(cfg.rpc_timeout_bps);
        let disconnect_roll = self.rng_rpc.chance(cfg.rpc_disconnect_bps);
        let rate_roll = self.rng_rpc.chance(cfg.rpc_rate_limit_bps);
        let corrupt_roll = self.rng_rpc.chance(cfg.rpc_corrupt_json_bps);
        let cool = self.rng_rpc.next_range_inclusive(500, 3_000);
        self.clock.advance(latency);
        let now = self.clock.now_ms();
        let tick = self.tick;
        if self.nodes[node].is_down(tick) {
            self.stats.rpc_down_refusals += 1;
            return Err(RpcError::Disconnect);
        }
        if now < self.nodes[node].disconnected_until_ms {
            self.stats.rpc_disconnects += 1;
            return Err(RpcError::Disconnect);
        }
        if now < self.nodes[node].rate_limited_until_ms {
            self.stats.rpc_rate_limits += 1;
            return Err(RpcError::RateLimited);
        }
        if timeout_roll {
            self.clock.advance(RPC_TIMEOUT_MS);
            self.stats.rpc_timeouts += 1;
            return Err(RpcError::Timeout);
        }
        if disconnect_roll {
            self.nodes[node].disconnected_until_ms = now + cool;
            self.stats.rpc_disconnects += 1;
            return Err(RpcError::Disconnect);
        }
        if rate_roll {
            self.nodes[node].rate_limited_until_ms = now + cool;
            self.stats.rpc_rate_limits += 1;
            return Err(RpcError::RateLimited);
        }
        if corrupt_roll {
            self.stats.rpc_corrupt += 1;
            return Err(RpcError::CorruptJson);
        }
        Ok(())
    }

    pub fn rpc_get_head(&mut self, node: usize) -> Result<HeadObs, RpcError> {
        self.rpc_gate(node)?;
        let n = self.view_head_number(node);
        let b = self.chain.block_at(n).expect("view head within window");
        Ok(HeadObs { number: b.number, hash: b.hash, ts_ms: b.ts_ms })
    }

    pub fn rpc_get_block(&mut self, node: usize, number: u64) -> Result<BlockRec, RpcError> {
        self.rpc_gate(node)?;
        if number > self.view_head_number(node) {
            self.stats.rpc_not_found += 1;
            return Err(RpcError::NotFound);
        }
        match self.chain.block_at(number) {
            Some(b) => Ok(b),
            None => Err(RpcError::Pruned),
        }
    }

    /// Account nonce as of block at_number (state of that block on the node's canonical chain).
    pub fn rpc_get_nonce(&mut self, node: usize, at_number: u64) -> Result<u64, RpcError> {
        self.rpc_gate(node)?;
        if at_number > self.view_head_number(node) {
            self.stats.rpc_not_found += 1;
            return Err(RpcError::NotFound);
        }
        self.chain.committed_through(at_number).ok_or(RpcError::Pruned)
    }

    // ------------------------------------------------------------------ Titan submission

    pub fn submit_bundle(&mut self, b: &Bundle) -> Result<SubmitResult, SubmitError> {
        let cfg = self.cfg;
        self.stats.submits += 1;
        let latency = self.rng_builder.next_range_inclusive(20, 80);
        let net = self.rng_builder.chance(cfg.bundle_net_error_bps);
        let malformed = self.rng_builder.chance(cfg.bundle_malformed_bps);
        let late = self.rng_builder.chance(cfg.bundle_late_reject_bps);
        let ack_lost = self.rng_builder.chance(cfg.bundle_ack_lost_bps);
        self.clock.advance(latency);
        if net {
            self.stats.submit_net_errors += 1;
            return Err(SubmitError::Network);
        }
        if malformed {
            self.stats.submit_malformed += 1;
            return Ok(SubmitResult::Rejected(RejectReason::Malformed));
        }
        if b.target_block <= self.chain.head_number() || late {
            self.stats.submit_late += 1;
            return Ok(SubmitResult::Rejected(RejectReason::TooLate));
        }
        let canon = self
            .chain
            .committed_through(self.chain.head_number())
            .expect("head within window");
        if b.nonce < canon {
            self.stats.submit_stale_nonce += 1;
            return Ok(SubmitResult::Rejected(RejectReason::StaleNonce));
        }
        if b.nonce > canon + MAX_NONCE_AHEAD {
            self.stats.submit_nonce_gap += 1;
            return Ok(SubmitResult::Rejected(RejectReason::NonceGap));
        }
        if !self.titan.push(*b) {
            self.stats.submit_queue_full += 1;
            return Ok(SubmitResult::Rejected(RejectReason::QueueFull));
        }
        if ack_lost {
            self.stats.submit_ack_lost += 1;
            return Err(SubmitError::AckLost);
        }
        self.stats.submit_accepted += 1;
        Ok(SubmitResult::Accepted)
    }

    // ------------------------------------------------------------------ digest

    pub fn state_digest(&self) -> u64 {
        let mut h = Fnv64::new();
        h.write_u64(self.tick);
        h.write_u64(self.clock.now_ms());
        h.write_u64(self.chain.head().hash);
        h.write_u64(self.chain.head_number());
        h.write_u64(self.chain.anchor.hash);
        h.write_u64(self.chain.len() as u64);
        h.write_u64(self.chain.final_txs);
        h.write_i128(self.chain.final_pnl);
        h.write_u64(self.chain.next_due_ms);
        for n in self.nodes.iter() {
            h.write_u64(n.down_until_tick);
            h.write_u64(n.stale_until_tick);
            h.write_u64(n.stale_lag);
            h.write_u64(n.rate_limited_until_ms);
            h.write_u64(n.disconnected_until_ms);
        }
        h.write_u64(self.titan.len as u64);
        h.write_bool(self.kill_flag);
        h.write_u64(self.last_valid_version as u64);
        h.write_u64(self.rng_rpc.digest());
        h.write_u64(self.rng_chain.digest());
        h.write_u64(self.rng_builder.digest());
        h.write_u64(self.rng_strategy.digest());
        h.write_u64(self.rng_safety.digest());
        h.write_u64(self.stats.landed);
        h.write_u64(self.stats.reorgs);
        h.finish()
    }
}

fn close_widest_pair(pools: &mut [u64; NUM_POOLS]) {
    let mut lo = 0usize;
    let mut hi = 0usize;
    for i in 0..NUM_POOLS {
        if pools[i] < pools[lo] {
            lo = i;
        }
        if pools[i] > pools[hi] {
            hi = i;
        }
    }
    if lo != hi {
        let mid = ((pools[lo] as u128 + pools[hi] as u128) / 2) as u64;
        pools[lo] = mid;
        pools[hi] = mid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(cfg: FaultConfig) -> Box<FaultWorld> {
        Box::new(FaultWorld::new(7, cfg))
    }

    #[test]
    fn clock_is_monotonic() {
        let mut c = SimClock::new(100);
        c.advance(5);
        assert_eq!(c.now_ms(), 105);
        c.advance_to_at_least(50);
        assert_eq!(c.now_ms(), 105);
        c.advance_to_at_least(500);
        assert_eq!(c.now_ms(), 500);
    }

    #[test]
    fn quiet_world_produces_one_block_per_tick() {
        let mut w = world(FaultConfig::quiet());
        for t in 1..=50 {
            w.begin_tick(t);
            assert_eq!(w.chain.head_number(), GENESIS_NUMBER + t);
        }
        assert_eq!(w.stats.reorgs, 0);
        assert_eq!(w.stats.blocks_produced, 50);
    }

    #[test]
    fn chain_hash_links_hold_under_heavy_faults() {
        let mut w = world(FaultConfig::reorg_storm());
        for t in 1..=600 {
            w.begin_tick(t);
            let _ = w.poll_strategy_file();
            let mut parent = w.chain.anchor;
            for i in 0..w.chain.len() {
                let b = w.chain.block_at(parent.number + 1).unwrap();
                assert_eq!(b.parent_hash, parent.hash, "tick {t} idx {i}");
                parent = b;
            }
        }
        assert!(w.stats.reorgs > 20);
        assert!(w.stats.max_reorg_depth as usize <= MAX_REORG_DEPTH);
    }

    #[test]
    fn strategy_validation_rejects_every_corruption_kind() {
        let good = Strategy::initial();
        assert!(good.is_valid());
        assert!(!Strategy { checksum: good.checksum ^ 1, ..good }.is_valid());
        assert!(!Strategy { bid_bps: 10_001, ..good }.sealed().is_valid());
        assert!(!Strategy { min_profit_wei: 0, ..good }.sealed().is_valid());
        assert!(!Strategy { version: 0, ..good }.sealed().is_valid());
    }

    #[test]
    fn submit_rules_stale_nonce_gap_and_late() {
        let mut w = world(FaultConfig::quiet());
        w.begin_tick(1);
        let head = w.chain.head_number();
        let mut b = Bundle::ZERO;
        b.id = 1;
        b.nonce = 0;
        b.target_block = head + 1;
        b.valid_until_ms = w.clock.now_ms() + BUNDLE_TTL_MS;
        b.notional_wei = ETH;
        assert_eq!(w.submit_bundle(&b), Ok(SubmitResult::Accepted));
        let mut late = b;
        late.target_block = head;
        assert_eq!(w.submit_bundle(&late), Ok(SubmitResult::Rejected(RejectReason::TooLate)));
        let mut gap = b;
        gap.nonce = MAX_NONCE_AHEAD + 1;
        assert_eq!(w.submit_bundle(&gap), Ok(SubmitResult::Rejected(RejectReason::NonceGap)));
    }

    #[test]
    fn rpc_down_node_refuses_and_recovers() {
        let mut w = world(FaultConfig::quiet());
        w.begin_tick(1);
        assert!(w.rpc_get_head(0).is_ok());
        w.script_all_rpcs_down(2);
        w.begin_tick(2);
        assert_eq!(w.rpc_get_head(0), Err(RpcError::Disconnect));
        w.begin_tick(3);
        assert_eq!(w.rpc_get_head(1), Err(RpcError::Disconnect));
        w.begin_tick(4);
        assert!(w.rpc_get_head(2).is_ok());
        assert!(w.stats.node_recoveries >= 3);
    }
}
