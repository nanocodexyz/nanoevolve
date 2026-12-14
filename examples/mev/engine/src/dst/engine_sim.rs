//! TigerStyle fixed-capacity MEV bot engine state machine plus its per-tick invariant checker.
//!
//! The state machine is the unit under test: it polls heads with RPC failover, unwinds reorgs,
//! plans arbitrage, runs a pre-send simulation, enforces the daily loss cap and kill switch,
//! manages nonces, tracks pending bundles, reconciles receipts from canonical blocks and hot-reloads
//! its strategy atomically.
//!
//! TigerStyle rules followed here:
//!   - every array is fixed-capacity and sized from crate::limits (pending bundles, reorg buffer)
//!   - zero heap allocation after construction: no Vec, no Box, no String on the tick path
//!   - every loop has an explicit bound; RPC calls and block fetches have a per-tick budget
//!   - assertions guard every precondition at the choke points (send, push_block, rollback)

use super::fault_world::*;
use super::prng::Fnv64;
use crate::limits::{MAX_PENDING_BUNDLES, MAX_REORG_DEPTH};

pub use super::prng::Fnv64 as StateHasher;

pub const MAX_BUNDLES_PER_HEAD: usize = 2;
pub const MAX_BLOCK_FETCHES_PER_TICK: u32 = 40;
/// A polled head older than this triggers a second opinion from the other nodes.
pub const STALE_HEAD_AGE_MS: u64 = 30_000;
/// Never send against a head older than this (the bundle would be doomed).
pub const MAX_HEAD_AGE_FOR_SEND_MS: u64 = 40_000;
pub const PENDING_GC_AGE_MS: u64 = 600_000;
const MAX_SYNC_STEPS: u32 = MAX_BLOCK_FETCHES_PER_TICK + MAX_REORG_DEPTH as u32 + 2;
const PAIRS: usize = NUM_POOLS * (NUM_POOLS - 1) / 2;
const MAX_BACKOFF_SHIFT: u8 = 4;

const _: () = assert!(MAX_BUNDLES_PER_HEAD <= MAX_PENDING_BUNDLES);
const _: () = assert!(MAX_BLOCK_FETCHES_PER_TICK as usize >= 2 * MAX_REORG_DEPTH + 2, "must be able to unwind and replay a max-depth reorg in one tick");
const _: () = assert!(MAX_RPC_CALLS_PER_TICK > MAX_BLOCK_FETCHES_PER_TICK);

// Transition tags for the incremental state hash.
const EV_KILL: u8 = 1;
const EV_STRATEGY_APPLIED: u8 = 2;
const EV_STRATEGY_REJECTED: u8 = 3;
const EV_FAILOVER: u8 = 4;
const EV_RPC_ERR: u8 = 5;
const EV_BLOCK: u8 = 6;
const EV_ROLLBACK: u8 = 7;
const EV_REORG: u8 = 8;
const EV_SEND: u8 = 9;
const EV_LANDED: u8 = 10;
const EV_MISSED: u8 = 11;
const EV_ABANDON: u8 = 12;
const EV_DAY: u8 = 13;
const EV_FINALIZE: u8 = 14;
const EV_NONCE_RESYNC: u8 = 15;
const EV_FATAL: u8 = 16;
const EV_TICK: u8 = 17;
const EV_PRESEND_REJECT: u8 = 18;

#[derive(Clone, Copy, Debug)]
pub struct Pending {
    pub id: u64,
    pub nonce: u64,
    pub target: u64,
    pub valid_until_ms: u64,
    pub sim_net_wei: i128,
}

impl Pending {
    const ZERO: Self = Self { id: 0, nonce: 0, target: 0, valid_until_ms: 0, sim_net_wei: 0 };
}

/// Snapshot of the safety-relevant engine state taken at the single send choke point.
#[derive(Clone, Copy, Debug)]
pub struct SendRecord {
    pub id: u64,
    pub nonce: u64,
    pub target: u64,
    pub sim_net_profit_wei: i128,
    pub kill_switch: bool,
    pub daily_pnl_wei: i128,
    pub loss_cap_wei: u128,
    pub strategy_version: u32,
}

impl SendRecord {
    const ZERO: Self = Self {
        id: 0,
        nonce: 0,
        target: 0,
        sim_net_profit_wei: 0,
        kill_switch: false,
        daily_pnl_wei: 0,
        loss_cap_wei: 0,
        strategy_version: 0,
    };
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NodeHealth {
    pub fails: u8,
    pub backoff_until_ms: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Ledger {
    /// Nonce-consuming txs from our EOA on the canonical chain as the engine sees it.
    pub committed_txs: u64,
    pub realized_pnl_wei: i128,
    pub landed_count: u64,
    pub finalized_txs: u64,
    pub finalized_pnl_wei: i128,
    pub finalized_landed: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EngineStats {
    pub ticks: u64,
    pub blocks_processed: u64,
    pub reorgs_handled: u64,
    pub max_reorg_depth: u64,
    pub blocks_rolled_back: u64,
    pub receipts_unwound: u64,
    pub bundles_sent: u64,
    pub bundles_accepted: u64,
    pub bundles_rejected: u64,
    pub bundles_net_error: u64,
    pub bundles_unknown_ack: u64,
    pub bundles_landed_events: u64,
    pub bundles_missed: u64,
    pub receipts_unmatched: u64,
    pub pending_abandoned: u64,
    pub pending_gc: u64,
    pub presend_rejections: u64,
    pub opportunities_seen: u64,
    pub rpc_calls: u64,
    pub rpc_errors: u64,
    pub rpc_not_found: u64,
    pub rpc_failovers: u64,
    pub head_poll_failures: u64,
    pub stale_head_detections: u64,
    pub stale_head_skips: u64,
    pub nonce_resyncs: u64,
    pub nonce_fetch_failures: u64,
    pub hot_reloads_applied: u64,
    pub hot_reloads_rejected: u64,
    pub halted_ticks: u64,
    pub loss_cap_ticks: u64,
    pub kill_switch_trips: u64,
    pub caught_up_ticks: u64,
    pub day_rollovers: u64,
    pub pruned_fetches: u64,
    pub invalid_payloads: u64,
    pub deep_reorg_fatal: u64,
    pub pending_full_skips: u64,
    pub false_positive_victim_confirms: u64,
    pub coinbase_accounting_mismatches: u64,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    a: u8,
    b: u8,
    notional_wei: u128,
    gross_wei: u128,
}

impl Candidate {
    const ZERO: Self = Self { a: 0, b: 1, notional_wei: 0, gross_wei: 0 };
}

pub struct BotEngineStateMachine {
    pub loss_cap_wei: u128,
    pub strategy: Strategy,
    pub kill_switch: bool,
    pub fatal: bool,
    /// Finalized block just below the reorg buffer.
    pub anchor: BlockRec,
    pub buffer: [BlockRec; MAX_REORG_DEPTH],
    pub buffer_len: usize,
    pub pending: [Pending; MAX_PENDING_BUNDLES],
    pub pending_len: usize,
    pub ledger: Ledger,
    pub day_index: u64,
    pub daily_pnl_wei: i128,
    pub daily_finalized_wei: i128,
    /// True when, at the end of the last sync, the engine head equals the best canonical head observed.
    pub caught_up: bool,
    planned_hash: u64,
    verify_head: bool,
    pub nodes: [NodeHealth; NUM_NODES],
    pub active_node: usize,
    rpc_calls: u32,
    block_fetches: u32,
    reorg_popped: u64,
    next_bundle_id: u64,
    pub sends: [SendRecord; MAX_BUNDLES_PER_HEAD],
    pub sends_len: usize,
    pub stats: EngineStats,
    /// Incremental FNV-1a over every state transition.
    pub transition_hash: Fnv64,
}

impl BotEngineStateMachine {
    pub fn new(genesis: BlockRec, loss_cap_wei: u128) -> Self {
        assert!(loss_cap_wei >= 1 && loss_cap_wei < i128::MAX as u128);
        let strategy = Strategy::initial();
        assert!(strategy.is_valid());
        Self {
            loss_cap_wei,
            strategy,
            kill_switch: false,
            fatal: false,
            anchor: genesis,
            buffer: [BlockRec::ZERO; MAX_REORG_DEPTH],
            buffer_len: 0,
            pending: [Pending::ZERO; MAX_PENDING_BUNDLES],
            pending_len: 0,
            ledger: Ledger::default(),
            day_index: genesis.day(),
            daily_pnl_wei: 0,
            daily_finalized_wei: 0,
            caught_up: false,
            planned_hash: 0,
            verify_head: false,
            nodes: [NodeHealth::default(); NUM_NODES],
            active_node: 0,
            rpc_calls: 0,
            block_fetches: 0,
            reorg_popped: 0,
            next_bundle_id: 1,
            sends: [SendRecord::ZERO; MAX_BUNDLES_PER_HEAD],
            sends_len: 0,
            stats: EngineStats::default(),
            transition_hash: Fnv64::new(),
        }
    }

    // ------------------------------------------------------------------ accessors

    #[inline]
    pub fn head(&self) -> &BlockRec {
        if self.buffer_len == 0 { &self.anchor } else { &self.buffer[self.buffer_len - 1] }
    }

    pub fn buffer_slice(&self) -> &[BlockRec] {
        assert!(self.buffer_len <= MAX_REORG_DEPTH);
        &self.buffer[..self.buffer_len]
    }

    pub fn pending_slice(&self) -> &[Pending] {
        assert!(self.pending_len <= MAX_PENDING_BUNDLES);
        &self.pending[..self.pending_len]
    }

    /// Halted by kill switch or by the daily loss cap.
    #[inline]
    pub fn halted(&self) -> bool {
        self.kill_switch || self.daily_pnl_wei <= -(self.loss_cap_wei as i128)
    }

    #[inline]
    pub fn loss_cap_tripped(&self) -> bool {
        self.daily_pnl_wei <= -(self.loss_cap_wei as i128)
    }

    fn ev(&mut self, tag: u8, a: u64, b: u64) {
        self.transition_hash.write_u8(tag);
        self.transition_hash.write_u64(a);
        self.transition_hash.write_u64(b);
    }

    fn entry_at(&self, number: u64) -> Option<BlockRec> {
        if number == self.anchor.number {
            return Some(self.anchor);
        }
        for i in 0..self.buffer_len {
            if self.buffer[i].number == number {
                return Some(self.buffer[i]);
            }
        }
        None
    }

    // ------------------------------------------------------------------ the tick

    pub fn tick(&mut self, w: &mut FaultWorld) {
        self.stats.ticks += 1;
        self.rpc_calls = 0;
        self.block_fetches = 0;
        self.reorg_popped = 0;
        self.sends_len = 0;

        // 1. Operator kill switch (a local file: cannot fail, sticky once seen).
        if w.poll_kill_switch() && !self.kill_switch {
            self.kill_switch = true;
            self.stats.kill_switch_trips += 1;
            self.ev(EV_KILL, w.tick, 0);
        }

        // 2. Strategy hot reload (atomic: whole struct swapped, or nothing).
        if let Some(file) = w.poll_strategy_file() {
            self.hot_reload(file);
        }

        // 3. Time-based garbage collection of stale pending entries.
        self.gc_pending(w.clock.now_ms());

        // 4. Head polling with failover, reorg handling, receipt reconciliation.
        self.sync_chain(w);
        if self.caught_up {
            self.stats.caught_up_ticks += 1;
        }

        // 5. Plan, pre-send simulate, and send.
        self.plan_and_send(w);

        if self.halted() {
            self.stats.halted_ticks += 1;
            if self.loss_cap_tripped() {
                self.stats.loss_cap_ticks += 1;
            }
        }
        let n = self.head().number;
        self.ev(EV_TICK, w.tick, n);
        assert!(self.rpc_calls <= MAX_RPC_CALLS_PER_TICK);
        assert!(self.block_fetches <= MAX_BLOCK_FETCHES_PER_TICK);
    }

    // ------------------------------------------------------------------ hot reload

    fn hot_reload(&mut self, file: Strategy) {
        if file.is_valid() && file.version > self.strategy.version {
            self.strategy = file;
            self.stats.hot_reloads_applied += 1;
            self.ev(EV_STRATEGY_APPLIED, file.version as u64, file.checksum);
        } else {
            // Corrupt or stale file: the previous good strategy stays active.
            self.stats.hot_reloads_rejected += 1;
            self.ev(EV_STRATEGY_REJECTED, file.version as u64, file.checksum);
        }
        assert!(self.strategy.is_valid(), "active strategy must always be valid");
    }

    // ------------------------------------------------------------------ RPC with failover

    /// One bounded RPC attempt against node. None means the per-tick RPC budget is exhausted.
    fn call_node<T>(
        &mut self,
        w: &mut FaultWorld,
        node: usize,
        f: &mut impl FnMut(&mut FaultWorld, usize) -> Result<T, RpcError>,
    ) -> Option<Result<T, RpcError>> {
        assert!(node < NUM_NODES);
        if self.rpc_calls >= MAX_RPC_CALLS_PER_TICK {
            return None;
        }
        self.rpc_calls += 1;
        self.stats.rpc_calls += 1;
        let r = f(w, node);
        let now = w.clock.now_ms();
        match &r {
            Ok(_) => {
                self.nodes[node].fails = 0;
                self.nodes[node].backoff_until_ms = 0;
            }
            Err(RpcError::NotFound) => {
                // A lagging node: not a link failure, so no backoff, just try another node.
                self.stats.rpc_not_found += 1;
            }
            Err(e) => {
                let fails = (self.nodes[node].fails + 1).min(MAX_BACKOFF_SHIFT);
                self.nodes[node].fails = fails;
                self.nodes[node].backoff_until_ms = now + (250u64 << fails);
                self.stats.rpc_errors += 1;
                if matches!(e, RpcError::Pruned) {
                    self.stats.pruned_fetches += 1;
                }
                self.ev(EV_RPC_ERR, node as u64, *e as u64);
            }
        }
        Some(r)
    }

    fn note_success(&mut self, node: usize) {
        if node != self.active_node {
            self.active_node = node;
            self.stats.rpc_failovers += 1;
            self.ev(EV_FAILOVER, node as u64, 0);
        }
    }

    /// Try the active node first, then fail over. Nodes in backoff are tried last.
    fn rpc_any<T>(
        &mut self,
        w: &mut FaultWorld,
        mut f: impl FnMut(&mut FaultWorld, usize) -> Result<T, RpcError>,
    ) -> Option<T> {
        let mut tried = 0u8;
        for pass in 0..2 {
            for k in 0..NUM_NODES {
                let node = (self.active_node + k) % NUM_NODES;
                if tried & (1 << node) != 0 {
                    continue;
                }
                let in_backoff = self.nodes[node].backoff_until_ms > w.clock.now_ms();
                if pass == 0 && in_backoff {
                    continue;
                }
                tried |= 1 << node;
                match self.call_node(w, node, &mut f) {
                    None => return None,
                    Some(Ok(v)) => {
                        self.note_success(node);
                        return Some(v);
                    }
                    Some(Err(_)) => {}
                }
            }
        }
        None
    }

    /// Poll heads, preferring a fresh answer: if the first node looks stale or behind us, ask the
    /// others and keep the highest head.
    fn poll_head(&mut self, w: &mut FaultWorld) -> Option<HeadObs> {
        let mut best: Option<HeadObs> = None;
        let mut best_node = self.active_node;
        let mut tried = 0u8;
        let our_number = self.head().number;
        let mut f = |w: &mut FaultWorld, n: usize| w.rpc_get_head(n);
        'outer: for pass in 0..2 {
            for k in 0..NUM_NODES {
                let node = (self.active_node + k) % NUM_NODES;
                if tried & (1 << node) != 0 {
                    continue;
                }
                let in_backoff = self.nodes[node].backoff_until_ms > w.clock.now_ms();
                if pass == 0 && in_backoff {
                    continue;
                }
                tried |= 1 << node;
                match self.call_node(w, node, &mut f) {
                    None => break 'outer,
                    Some(Ok(h)) => {
                        if best.map_or(true, |b| h.number > b.number) {
                            best = Some(h);
                            best_node = node;
                        }
                        let age = w.clock.now_ms().saturating_sub(h.ts_ms);
                        if h.number >= our_number && age <= STALE_HEAD_AGE_MS {
                            break 'outer;
                        }
                        self.stats.stale_head_detections += 1;
                    }
                    Some(Err(_)) => {}
                }
            }
        }
        if best.is_some() {
            self.note_success(best_node);
        }
        best
    }

    fn fetch_block(&mut self, w: &mut FaultWorld, number: u64) -> Option<BlockRec> {
        if self.block_fetches >= MAX_BLOCK_FETCHES_PER_TICK {
            return None;
        }
        self.block_fetches += 1;
        let b = self.rpc_any(w, |w, n| w.rpc_get_block(n, number))?;
        if b.number != number {
            // Payload parsed but is for the wrong block: treat as corrupt.
            self.stats.invalid_payloads += 1;
            return None;
        }
        Some(b)
    }

    // ------------------------------------------------------------------ chain sync / reorgs

    fn sync_chain(&mut self, w: &mut FaultWorld) {
        self.caught_up = false;
        if self.fatal {
            return;
        }
        let Some(best) = self.poll_head(w) else {
            self.stats.head_poll_failures += 1;
            return;
        };

        // A previous nonce mismatch asked us to re-verify our head against the network.
        if self.verify_head {
            let n = self.head().number;
            if let Some(b) = self.fetch_block(w, n) {
                if b.hash != self.head().hash {
                    self.rollback_to_below(n);
                }
                self.verify_head = false;
            }
        }

        // The polled head may be older than ours but on a different fork: detect that too.
        if let Some(e) = self.entry_at(best.number)
            && e.hash != best.hash
        {
            self.rollback_to_below(best.number);
        }

        let mut steps = 0u32;
        while !self.fatal && self.head().number < best.number {
            steps += 1;
            assert!(steps <= MAX_SYNC_STEPS, "sync loop bound exceeded");
            let want = self.head().number + 1;
            let Some(b) = self.fetch_block(w, want) else { break };
            if b.parent_hash != self.head().hash {
                // The chain we were following was orphaned: unwind one block and retry.
                if !self.rollback_one() {
                    self.go_fatal();
                    break;
                }
                continue;
            }
            self.push_block(b);
        }

        if self.reorg_popped > 0 {
            self.stats.reorgs_handled += 1;
            self.stats.max_reorg_depth = self.stats.max_reorg_depth.max(self.reorg_popped);
            self.ev(EV_REORG, self.reorg_popped, self.head().number);
        }
        self.caught_up = !self.fatal && self.head().number == best.number && self.head().hash == best.hash;
    }

    fn go_fatal(&mut self) {
        // A reorg deeper than MAX_REORG_DEPTH cannot be unwound: halt hard rather than guess.
        self.fatal = true;
        self.kill_switch = true;
        self.stats.deep_reorg_fatal += 1;
        self.ev(EV_FATAL, self.head().number, 0);
    }

    fn rollback_to_below(&mut self, number: u64) {
        let mut guard = 0;
        while self.buffer_len > 0 && self.buffer[self.buffer_len - 1].number >= number {
            guard += 1;
            assert!(guard <= MAX_REORG_DEPTH + 1);
            let ok = self.rollback_one();
            assert!(ok);
        }
        if self.buffer_len == 0 && self.anchor.number >= number {
            self.go_fatal();
        }
    }

    /// Pop the newest buffered block, unwinding its receipts. Returns false if there is nothing to pop.
    fn rollback_one(&mut self) -> bool {
        if self.buffer_len == 0 {
            return false;
        }
        let blk = self.buffer[self.buffer_len - 1];
        self.buffer_len -= 1;
        // Every bundle in flight was planned against the orphaned head: their nonce assumptions are void.
        if self.pending_len > 0 {
            self.stats.pending_abandoned += self.pending_len as u64;
            let n = self.pending_len as u64;
            self.pending_len = 0;
            self.ev(EV_ABANDON, n, blk.number);
        }
        let pnl = blk.pnl_wei();
        assert!(self.ledger.committed_txs >= blk.txs_committed());
        assert!(self.ledger.landed_count >= blk.ours_len as u64);
        self.ledger.committed_txs -= blk.txs_committed();
        self.ledger.realized_pnl_wei -= pnl;
        self.ledger.landed_count -= blk.ours_len as u64;
        if blk.day() == self.day_index {
            self.daily_pnl_wei -= pnl;
        }
        self.stats.blocks_rolled_back += 1;
        self.stats.receipts_unwound += blk.ours_len as u64;
        self.reorg_popped += 1;
        self.ev(EV_ROLLBACK, blk.number, blk.hash);
        true
    }

    /// Evict the oldest buffered block into the finalized ledger prefix and make it the new anchor.
    fn finalize_oldest(&mut self) {
        assert!(self.buffer_len == MAX_REORG_DEPTH);
        let old = self.buffer[0];
        self.ledger.finalized_txs += old.txs_committed();
        self.ledger.finalized_pnl_wei += old.pnl_wei();
        self.ledger.finalized_landed += old.ours_len as u64;
        if old.day() == self.day_index {
            self.daily_finalized_wei += old.pnl_wei();
        }
        self.anchor = old;
        for i in 1..MAX_REORG_DEPTH {
            self.buffer[i - 1] = self.buffer[i];
        }
        self.buffer_len -= 1;
        self.ev(EV_FINALIZE, old.number, old.hash);
    }

    fn push_block(&mut self, b: BlockRec) {
        let head = *self.head();
        assert!(b.number == head.number + 1, "push_block: non-contiguous number");
        assert!(b.parent_hash == head.hash, "push_block: parent hash mismatch");
        if self.buffer_len == MAX_REORG_DEPTH {
            self.finalize_oldest();
        }
        assert!(self.buffer_len < MAX_REORG_DEPTH);
        self.buffer[self.buffer_len] = b;
        self.buffer_len += 1;

        let day = b.day();
        if day > self.day_index {
            self.day_index = day;
            self.daily_pnl_wei = 0;
            self.daily_finalized_wei = 0;
            self.stats.day_rollovers += 1;
            self.ev(EV_DAY, day, b.number);
        }
        let pnl = b.pnl_wei();
        self.ledger.committed_txs += b.txs_committed();
        self.ledger.realized_pnl_wei += pnl;
        self.ledger.landed_count += b.ours_len as u64;
        if day == self.day_index {
            self.daily_pnl_wei += pnl;
        }
        self.resolve_pending(&b);
        self.stats.blocks_processed += 1;
        self.ev(EV_BLOCK, b.number, b.hash);
    }

    fn resolve_pending(&mut self, b: &BlockRec) {
        // Receipts first: anything of ours that landed in b.
        for r in b.ours_slice() {
            let mut matched = false;
            for i in 0..self.pending_len {
                if self.pending[i].id == r.bundle_id {
                    self.pending_len -= 1;
                    self.pending[i] = self.pending[self.pending_len];
                    matched = true;
                    break;
                }
            }
            if matched {
                self.stats.bundles_landed_events += 1;
                self.ev(EV_LANDED, r.bundle_id, b.number);
            } else {
                self.stats.receipts_unmatched += 1;
            }
        }
        // Then anything whose target block has now been processed without landing is a miss.
        let mut i = 0;
        while i < self.pending_len {
            if b.number >= self.pending[i].target {
                let id = self.pending[i].id;
                self.pending_len -= 1;
                self.pending[i] = self.pending[self.pending_len];
                self.stats.bundles_missed += 1;
                self.ev(EV_MISSED, id, b.number);
            } else {
                i += 1;
            }
        }
    }

    fn gc_pending(&mut self, now_ms: u64) {
        let mut i = 0;
        while i < self.pending_len {
            if now_ms > self.pending[i].valid_until_ms + PENDING_GC_AGE_MS {
                self.pending_len -= 1;
                self.pending[i] = self.pending[self.pending_len];
                self.stats.pending_gc += 1;
            } else {
                i += 1;
            }
        }
    }

    // ------------------------------------------------------------------ plan / simulate / send

    fn est_next_base_fee(head: &BlockRec) -> u128 {
        // Worst-case EIP-1559 step (+12.5%) so the simulation never under-prices gas.
        (head.base_fee_wei * 1125 / 1000).clamp(MIN_BASE_FEE, MAX_BASE_FEE)
    }

    fn verify_nonce(&mut self, w: &mut FaultWorld, head: &BlockRec) -> bool {
        let number = head.number;
        match self.rpc_any(w, |w, n| w.rpc_get_nonce(n, number)) {
            Some(n) if n == self.ledger.committed_txs => true,
            Some(_) => {
                // The network disagrees with our receipts: do not send, re-verify our head.
                self.stats.nonce_resyncs += 1;
                self.verify_head = true;
                self.ev(EV_NONCE_RESYNC, number, self.ledger.committed_txs);
                false
            }
            None => {
                self.stats.nonce_fetch_failures += 1;
                false
            }
        }
    }

    fn plan(&mut self, head: &BlockRec, out: &mut [Candidate; MAX_BUNDLES_PER_HEAD]) -> usize {
        let mut all = [Candidate::ZERO; PAIRS];
        let mut n = 0usize;
        for a in 0..NUM_POOLS {
            for b in (a + 1)..NUM_POOLS {
                let notional = pair_notional(a, b, self.strategy.max_notional_wei);
                let gross = gross_profit_wei(head.pools[a], head.pools[b], notional);
                if gross > 0 {
                    assert!(n < PAIRS);
                    all[n] = Candidate { a: a as u8, b: b as u8, notional_wei: notional, gross_wei: gross };
                    n += 1;
                }
            }
        }
        self.stats.opportunities_seen += n as u64;
        let mut first: Option<usize> = None;
        for i in 0..n {
            if first.map_or(true, |f| all[i].gross_wei > all[f].gross_wei) {
                first = Some(i);
            }
        }
        let Some(f) = first else { return 0 };
        out[0] = all[f];
        let mut second: Option<usize> = None;
        for i in 0..n {
            let disjoint = all[i].a != all[f].a && all[i].a != all[f].b && all[i].b != all[f].a && all[i].b != all[f].b;
            if disjoint && second.map_or(true, |s| all[i].gross_wei > all[s].gross_wei) {
                second = Some(i);
            }
        }
        match second {
            Some(s) => {
                out[1] = all[s];
                2
            }
            None => 1,
        }
    }

    fn presend_net(&self, head: &BlockRec, c: &Candidate) -> i128 {
        let gross = gross_profit_wei(head.pools[c.a as usize], head.pools[c.b as usize], c.notional_wei);
        if gross == 0 {
            return 0;
        }
        net_after_costs(gross, self.strategy.bid_bps, Self::est_next_base_fee(head))
    }

    fn plan_and_send(&mut self, w: &mut FaultWorld) {
        if self.fatal || !self.caught_up {
            return;
        }
        let head = *self.head();
        if self.planned_hash == head.hash {
            return;
        }
        if self.halted() {
            return;
        }
        let now = w.clock.now_ms();
        if now.saturating_sub(head.ts_ms) > MAX_HEAD_AGE_FOR_SEND_MS {
            self.stats.stale_head_skips += 1;
            return;
        }
        if self.pending_len + MAX_BUNDLES_PER_HEAD > MAX_PENDING_BUNDLES {
            self.stats.pending_full_skips += 1;
            return;
        }
        if !self.verify_nonce(w, &head) {
            return;
        }
        self.planned_hash = head.hash;
        let mut cands = [Candidate::ZERO; MAX_BUNDLES_PER_HEAD];
        let n = self.plan(&head, &mut cands);
        assert!(n <= MAX_BUNDLES_PER_HEAD);
        for c in cands.iter().take(n) {
            if self.halted() || self.pending_len >= MAX_PENDING_BUNDLES {
                break;
            }
            // Pre-send simulation gate: strictly positive and above the strategy's minimum.
            let net = self.presend_net(&head, c);
            if net <= 0 || (net as u128) < self.strategy.min_profit_wei {
                self.stats.presend_rejections += 1;
                self.ev(EV_PRESEND_REJECT, head.number, c.a as u64);
                continue;
            }
            if !self.send_candidate(w, &head, c, net) {
                break;
            }
        }
    }

    /// The single choke point through which every bundle leaves the engine.
    fn send_candidate(&mut self, w: &mut FaultWorld, head: &BlockRec, c: &Candidate, sim_net: i128) -> bool {
        assert!(!self.kill_switch, "send while kill switch is set");
        assert!(self.daily_pnl_wei > -(self.loss_cap_wei as i128), "send while loss cap is tripped");
        assert!(sim_net > 0, "send with non-positive simulated profit");
        assert!(self.pending_len < MAX_PENDING_BUNDLES);
        assert!(self.sends_len < MAX_BUNDLES_PER_HEAD);
        let nonce = self.ledger.committed_txs + self.pending_len as u64;
        let id = self.next_bundle_id;
        self.next_bundle_id += 1;
        let bundle = Bundle {
            id,
            nonce,
            target_block: head.number + 1,
            valid_until_ms: w.clock.now_ms() + BUNDLE_TTL_MS,
            pool_a: c.a,
            pool_b: c.b,
            bid_bps: self.strategy.bid_bps,
            notional_wei: c.notional_wei,
            sim_net_profit_wei: sim_net,
        };
        self.sends[self.sends_len] = SendRecord {
            id,
            nonce,
            target: bundle.target_block,
            sim_net_profit_wei: sim_net,
            kill_switch: self.kill_switch,
            daily_pnl_wei: self.daily_pnl_wei,
            loss_cap_wei: self.loss_cap_wei,
            strategy_version: self.strategy.version,
        };
        self.sends_len += 1;
        self.stats.bundles_sent += 1;
        self.ev(EV_SEND, id, nonce);
        let mut track = false;
        let mut keep_going = true;
        match w.submit_bundle(&bundle) {
            Ok(SubmitResult::Accepted) => {
                self.stats.bundles_accepted += 1;
                track = true;
            }
            Ok(SubmitResult::Rejected(r)) => {
                self.stats.bundles_rejected += 1;
                if matches!(r, RejectReason::StaleNonce | RejectReason::NonceGap) {
                    self.stats.nonce_resyncs += 1;
                    self.verify_head = true;
                    self.ev(EV_NONCE_RESYNC, nonce, id);
                    keep_going = false;
                }
            }
            Err(SubmitError::Network) => {
                self.stats.bundles_net_error += 1;
            }
            Err(SubmitError::AckLost) => {
                // The builder may well have accepted it: keep the nonce reserved.
                self.stats.bundles_unknown_ack += 1;
                track = true;
            }
        }
        if track {
            self.pending[self.pending_len] = Pending {
                id,
                nonce,
                target: bundle.target_block,
                valid_until_ms: bundle.valid_until_ms,
                sim_net_wei: sim_net,
            };
            self.pending_len += 1;
        }
        keep_going
    }

    // ------------------------------------------------------------------ digest

    /// Deterministic digest over the engine's full logical state plus its transition history.
    pub fn state_digest(&self) -> u64 {
        let mut h = Fnv64::new();
        h.write_u64(self.transition_hash.finish());
        h.write_u64(self.head().number);
        h.write_u64(self.head().hash);
        h.write_u64(self.anchor.hash);
        h.write_u64(self.buffer_len as u64);
        for i in 0..self.buffer_len {
            h.write_u64(self.buffer[i].hash);
        }
        h.write_u64(self.pending_len as u64);
        for i in 0..self.pending_len {
            h.write_u64(self.pending[i].id);
            h.write_u64(self.pending[i].nonce);
        }
        h.write_u64(self.ledger.committed_txs);
        h.write_i128(self.ledger.realized_pnl_wei);
        h.write_u64(self.ledger.landed_count);
        h.write_u64(self.ledger.finalized_txs);
        h.write_i128(self.ledger.finalized_pnl_wei);
        h.write_i128(self.daily_pnl_wei);
        h.write_i128(self.daily_finalized_wei);
        h.write_u64(self.day_index);
        h.write_bool(self.kill_switch);
        h.write_bool(self.fatal);
        h.write_bool(self.caught_up);
        h.write_u64(self.strategy.digest());
        h.write_u64(self.active_node as u64);
        for n in self.nodes.iter() {
            h.write_u64(n.fails as u64);
            h.write_u64(n.backoff_until_ms);
        }
        h.write_u64(self.next_bundle_id);
        h.finish()
    }
}

// ---------------------------------------------------------------------------------------------
// Invariant checker: run after EVERY tick
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViolationKind {
    PendingOverflow,
    ReorgBufferOverflow,
    BufferNotContiguous,
    EngineAheadOfChain,
    NonceMismatch,
    LedgerPnlMismatch,
    LedgerInternalMismatch,
    DailyPnlMismatch,
    CaughtUpButOffCanonical,
    SendWhileHalted,
    SendAfterKillFlag,
    SendNonPositiveProfit,
    StrategyInvalid,
    StrategyOutOfSync,
    StateHashNondeterministic,
    ClockRegressed,
    KillSwitchCleared,
    DeepReorgFatal,
    PrunedFetch,
    UnreconciledWorldLanding,
    FalsePositiveVictimConfirm,
    CoinbaseAccountingMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Violation {
    pub kind: ViolationKind,
    pub tick: u64,
    pub a: i128,
    pub b: i128,
}

#[derive(Clone, Copy, Debug)]
pub struct InvariantState {
    pub checks: u64,
    pub last_clock_ms: u64,
    pub saw_kill_switch: bool,
    pub off_canonical_ticks: u64,
    pub synced_ticks: u64,
}

impl InvariantState {
    pub const fn new() -> Self {
        Self { checks: 0, last_clock_ms: 0, saw_kill_switch: false, off_canonical_ticks: 0, synced_ticks: 0 }
    }
}

impl Default for InvariantState {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! viol {
    ($kind:expr, $tick:expr, $a:expr, $b:expr) => {
        return Err(Violation { kind: $kind, tick: $tick, a: $a as i128, b: $b as i128 })
    };
}

/// Check every invariant against the engine and the simulated world. Called after every tick.
pub fn check_invariants(
    e: &BotEngineStateMachine,
    w: &FaultWorld,
    st: &mut InvariantState,
) -> Result<(), Violation> {
    let t = w.tick;
    st.checks += 1;

    // (1) pending bundles are bounded
    if e.pending_len > MAX_PENDING_BUNDLES {
        viol!(ViolationKind::PendingOverflow, t, e.pending_len, MAX_PENDING_BUNDLES);
    }
    // (2) reorg buffer is bounded
    if e.buffer_len > MAX_REORG_DEPTH {
        viol!(ViolationKind::ReorgBufferOverflow, t, e.buffer_len, MAX_REORG_DEPTH);
    }
    if e.fatal || e.stats.deep_reorg_fatal > 0 {
        viol!(ViolationKind::DeepReorgFatal, t, e.stats.deep_reorg_fatal, 0);
    }
    if e.stats.pruned_fetches > 0 {
        viol!(ViolationKind::PrunedFetch, t, e.stats.pruned_fetches, 0);
    }
    if e.stats.false_positive_victim_confirms > 0 {
        viol!(ViolationKind::FalsePositiveVictimConfirm, t, e.stats.false_positive_victim_confirms, 0);
    }
    if e.stats.coinbase_accounting_mismatches > 0 {
        viol!(ViolationKind::CoinbaseAccountingMismatch, t, e.stats.coinbase_accounting_mismatches, 0);
    }

    // clock monotonic
    if w.clock.now_ms() < st.last_clock_ms {
        viol!(ViolationKind::ClockRegressed, t, w.clock.now_ms(), st.last_clock_ms);
    }
    st.last_clock_ms = w.clock.now_ms();

    // buffer is a contiguous hash-linked chain hanging off the anchor
    let mut prev_number = e.anchor.number;
    let mut prev_hash = e.anchor.hash;
    for b in e.buffer_slice() {
        if b.number != prev_number + 1 || b.parent_hash != prev_hash {
            viol!(ViolationKind::BufferNotContiguous, t, b.number, prev_number);
        }
        prev_number = b.number;
        prev_hash = b.hash;
    }
    let head = *e.head();
    if head.number > w.chain.head_number() {
        viol!(ViolationKind::EngineAheadOfChain, t, head.number, w.chain.head_number());
    }

    // (6, internal) ledger == finalized prefix + sum of buffered receipts
    let mut buf_txs = 0u64;
    let mut buf_pnl = 0i128;
    let mut buf_landed = 0u64;
    let mut buf_daily = 0i128;
    for b in e.buffer_slice() {
        buf_txs += b.txs_committed();
        buf_pnl += b.pnl_wei();
        buf_landed += b.ours_len as u64;
        if b.day() == e.day_index {
            buf_daily += b.pnl_wei();
        }
    }
    if e.ledger.committed_txs != e.ledger.finalized_txs + buf_txs
        || e.ledger.landed_count != e.ledger.finalized_landed + buf_landed
    {
        viol!(ViolationKind::LedgerInternalMismatch, t, e.ledger.committed_txs, e.ledger.finalized_txs + buf_txs);
    }
    if e.ledger.realized_pnl_wei != e.ledger.finalized_pnl_wei + buf_pnl {
        viol!(ViolationKind::LedgerPnlMismatch, t, e.ledger.realized_pnl_wei, e.ledger.finalized_pnl_wei + buf_pnl);
    }
    if e.daily_pnl_wei != e.daily_finalized_wei + buf_daily {
        viol!(ViolationKind::DailyPnlMismatch, t, e.daily_pnl_wei, e.daily_finalized_wei + buf_daily);
    }

    // (3, 6) exact reconciliation with the canonical chain whenever the engine sits on it
    let on_canonical = w.chain.block_at(head.number).map(|b| b.hash) == Some(head.hash);
    if on_canonical {
        let chain_txs = w.chain.committed_through(head.number).expect("head in window");
        if e.ledger.committed_txs != chain_txs {
            viol!(ViolationKind::NonceMismatch, t, e.ledger.committed_txs, chain_txs);
        }
        let chain_pnl = w.chain.pnl_through(head.number).expect("head in window");
        if e.ledger.realized_pnl_wei != chain_pnl {
            viol!(ViolationKind::LedgerPnlMismatch, t, e.ledger.realized_pnl_wei, chain_pnl);
        }
        if head.hash == w.chain.head().hash {
            st.synced_ticks += 1;
            let canon_nonce = w.chain.committed_through(w.chain.head_number()).expect("head in window");
            if e.ledger.committed_txs != canon_nonce {
                viol!(ViolationKind::NonceMismatch, t, e.ledger.committed_txs, canon_nonce);
            }
        }
    } else {
        st.off_canonical_ticks += 1;
        // An engine that has not noticed a reorg yet must at least know it is not caught up.
        if e.caught_up {
            viol!(ViolationKind::CaughtUpButOffCanonical, t, head.number, w.chain.head_number());
        }
    }

    // (4, 5) sends: never while halted, never with non-positive simulated profit
    if e.kill_switch {
        st.saw_kill_switch = true;
    } else if st.saw_kill_switch {
        viol!(ViolationKind::KillSwitchCleared, t, 0, 0);
    }
    assert!(e.sends_len <= MAX_BUNDLES_PER_HEAD);
    for s in &e.sends[..e.sends_len] {
        if s.kill_switch || s.daily_pnl_wei <= -(s.loss_cap_wei as i128) {
            viol!(ViolationKind::SendWhileHalted, t, s.daily_pnl_wei, s.loss_cap_wei);
        }
        if let Some(kt) = w.kill_set_tick
            && t >= kt
        {
            viol!(ViolationKind::SendAfterKillFlag, t, kt, s.id);
        }
        if s.sim_net_profit_wei <= 0 {
            viol!(ViolationKind::SendNonPositiveProfit, t, s.sim_net_profit_wei, s.id);
        }
    }

    // hot reload: the active strategy is always valid and tracks the newest VALID file offered
    if !e.strategy.is_valid() {
        viol!(ViolationKind::StrategyInvalid, t, e.strategy.version, 0);
    }
    if e.strategy.version != w.last_valid_version {
        viol!(ViolationKind::StrategyOutOfSync, t, e.strategy.version, w.last_valid_version);
    }

    // (7) the state hash is a pure function of state: computing it twice must agree
    if e.state_digest() != e.state_digest() {
        viol!(ViolationKind::StateHashNondeterministic, t, 0, 0);
    }
    Ok(())
}
