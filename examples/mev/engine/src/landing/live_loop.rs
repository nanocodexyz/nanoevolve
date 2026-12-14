//! PendingBundleTracker and on-chain receipt reconciliation for the live loop.
//!
//! Fixed-capacity (MAX_PENDING_BUNDLES = 64) bounded table tracking submitted bundles. Properly
//! releases SafetyGuard permits, reconciles receipts on-chain (real balance deltas, NEVER model
//! estimates), and handles reorgs cleanly.

use crate::landing::competitor::OpportunityKind;
use crate::landing::ledger::{Ledger, LedgerRecord, MissReason, balance_delta_wei};
use crate::landing::safety::{SafetyGuard, SendPermit};
use crate::limits::MAX_PENDING_BUNDLES;
use alloy_primitives::{Address, B256};

/// One in-flight bundle waiting for on-chain confirmation or expiry.
#[derive(Clone, Debug)]
pub struct PendingBundle {
    pub bundle_id: u64,
    pub target_block: u64,
    pub tx_hashes: [B256; 4],
    pub tx_count: usize,
    pub expected_net_profit_wei: i128,
    pub bid_wei: u128,
    pub pre_eth_balance: u128,
    pub pre_weth_balance: u128,
    pub is_mev_share: bool,
    pub primary_pool: Address,
    pub opp_kind: OpportunityKind,
    pub bid_bps: u16,
    /// Alternate signed searcher tx hashes sent to shaded builders (differential bidding, same nonce).
    pub alt_our_hashes: [B256; 3],
    pub alt_our_count: u8,
}

/// Fixed-capacity table of pending bundles. ZERO hot-path allocations: the table is a stack array.
pub struct PendingBundleTracker {
    entries: [Option<PendingBundle>; MAX_PENDING_BUNDLES],
    permits: [Option<SendPermit>; MAX_PENDING_BUNDLES],
    count: usize,
}

impl PendingBundleTracker {
    pub fn new() -> Self {
        Self {
            entries: std::array::from_fn(|_| None),
            permits: std::array::from_fn(|_| None),
            count: 0,
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_full(&self) -> bool {
        self.count >= MAX_PENDING_BUNDLES
    }

    /// Track a submitted bundle. Returns false if full.
    pub fn track(
        &mut self,
        permit: SendPermit,
        bundle: PendingBundle,
    ) -> bool {
        assert!(self.count <= MAX_PENDING_BUNDLES);
        if self.count >= MAX_PENDING_BUNDLES {
            return false;
        }
        for i in 0..MAX_PENDING_BUNDLES {
            if self.entries[i].is_none() {
                self.entries[i] = Some(bundle);
                self.permits[i] = Some(permit);
                self.count += 1;
                return true;
            }
        }
        false
    }

    /// Reconcile on a new canonical head: expire bundles whose target_block <= head_block,
    /// confirm landed bundles, and release permits.
    ///
    /// `check_receipt` returns (tx_found, tx_success, gas_used, effective_gas_price, coinbase_bid_wei,
    /// post_eth, post_weth) for a given tx hash. Returns (confirmed, missed) counts.
    pub fn reconcile<F>(
        &mut self,
        head_block: u64,
        ts_secs: u64,
        guard: &mut SafetyGuard,
        ledger: &mut Ledger,
        check_receipt: F,
    ) -> (usize, usize)
    where
        F: FnMut(&B256) -> Option<ReceiptInfo>,
    {
        let mut unused = Vec::new();
        self.reconcile_with_outcomes(head_block, ts_secs, guard, ledger, check_receipt, &mut unused)
    }

    /// Reconciles pending bundles and appends each resolved bundle's outcome into `outcomes_out`
    /// so the caller can feed canonical block headers into [AuctionModel::observe].
    pub fn reconcile_with_outcomes<F>(
        &mut self,
        head_block: u64,
        ts_secs: u64,
        guard: &mut SafetyGuard,
        ledger: &mut Ledger,
        mut check_receipt: F,
        outcomes_out: &mut Vec<ReconciledBundle>,
    ) -> (usize, usize)
    where
        F: FnMut(&B256) -> Option<ReceiptInfo>,
    {
        let mut confirmed = 0usize;
        let mut missed = 0usize;

        for i in 0..MAX_PENDING_BUNDLES {
            let Some(entry) = &self.entries[i] else {
                continue;
            };
            // Bundle only relevant if target_block <= head_block (it either landed or missed)
            if entry.target_block > head_block {
                continue;
            }

            let entry_bundle_id = entry.bundle_id;
            let entry_target_block = entry.target_block;
            let entry_bid_wei = entry.bid_wei;
            let entry_is_mev_share = entry.is_mev_share;
            let entry_primary_pool = entry.primary_pool;
            let entry_opp_kind = entry.opp_kind;
            let entry_bid_bps = entry.bid_bps;
            let entry_gross_est = (entry.expected_net_profit_wei.max(0) as u128).saturating_add(entry.bid_wei);

            let mut found = false;
            let mut confirmed_hash = B256::ZERO;
            let mut confirmed_block = entry_target_block;
            let mut observed_bid_wei = entry_bid_wei;
            // Reconcile strictly on our own searcher tx (the final tx in a 1-tx TOB or 2-tx [victim, arb] bundle,
            // plus any alternate differential-bid tier hashes sharing the same nonce) so a victim landing
            // without our arb never records a false receipt_confirmed.
            if entry.tx_count > 0 {
                let victim_guard = if entry.tx_count >= 2 { Some(entry.tx_hashes[0]) } else { None };
                let our_idx = (entry.tx_count - 1).min(3);
                let primary_hash = entry.tx_hashes[our_idx];
                let mut matched_our: Option<(B256, ReceiptInfo)> = if Some(primary_hash) != victim_guard && primary_hash != B256::ZERO {
                    check_receipt(&primary_hash).map(|info| (primary_hash, info))
                } else {
                    None
                };
                if matched_our.is_none() {
                    let alt_n = (entry.alt_our_count as usize).min(3);
                    for ai in 0..alt_n {
                        let ah = entry.alt_our_hashes[ai];
                        if ah != B256::ZERO && Some(ah) != victim_guard {
                            if let Some(info) = check_receipt(&ah) {
                                matched_our = Some((ah, info));
                                break;
                            }
                        }
                    }
                }
                if let Some((our_hash, info)) = matched_our {
                    let real_pnl = balance_delta_wei(
                        entry.pre_eth_balance,
                        entry.pre_weth_balance,
                        info.post_eth_wei,
                        info.post_weth_wei,
                    );
                    let rec = LedgerRecord::receipt_confirmed(
                        ts_secs,
                        entry.bundle_id,
                        info.block_number,
                        our_hash,
                        info.tx_success,
                        info.gas_used,
                        info.effective_gas_price_wei,
                        info.coinbase_bid_wei,
                        entry.pre_eth_balance,
                        entry.pre_weth_balance,
                        info.post_eth_wei,
                        info.post_weth_wei,
                    );
                    let _ = ledger.append(&rec);
                    guard.record_realized_pnl(ts_secs, real_pnl);
                    confirmed += 1;
                    found = true;
                    confirmed_hash = our_hash;
                    confirmed_block = info.block_number;
                    if info.coinbase_bid_wei > 0 {
                        observed_bid_wei = info.coinbase_bid_wei;
                    }
                }
            }

            if !found {
                // Missed: target block has passed
                let rec = LedgerRecord::BundleMissed {
                    ts_secs,
                    bundle_id: entry.bundle_id,
                    target_block: entry.target_block,
                    reason: MissReason::Expired,
                    winner: None,
                };
                let _ = ledger.append(&rec);
                missed += 1;
            }

            outcomes_out.push(ReconciledBundle {
                bundle_id: entry_bundle_id,
                target_block: if found { confirmed_block } else { entry_target_block },
                bid_wei: observed_bid_wei,
                gross_profit_wei: entry_gross_est,
                landed: found,
                is_mev_share: entry_is_mev_share,
                primary_pool: entry_primary_pool,
                opp_kind: entry_opp_kind,
                bid_bps: entry_bid_bps,
            });

            // Release the permit
            if let Some(permit) = self.permits[i].take() {
                guard.finish_bundle(permit);
            }
            self.entries[i] = None;
            assert!(self.count > 0);
            self.count -= 1;

            // If a multi-block submission landed on an earlier target block, release sibling
            // entries sharing the same signed searcher tx so PnL is never double-counted.
            if found && confirmed_hash != B256::ZERO {
                for j in 0..MAX_PENDING_BUNDLES {
                    let matches_sibling = self.entries[j].as_ref().is_some_and(|e| {
                        e.tx_count > 0 && e.tx_hashes[(e.tx_count - 1).min(3)] == confirmed_hash
                    });
                    if matches_sibling {
                        if let Some(sib_permit) = self.permits[j].take() {
                            guard.finish_bundle(sib_permit);
                        }
                        self.entries[j] = None;
                        assert!(self.count > 0);
                        self.count -= 1;
                    }
                }
            }
        }

        (confirmed, missed)
    }

    /// Invalidate all bundles targeting blocks that were reorged out (> fork_point).
    /// Releases their permits.
    pub fn invalidate_reorg(
        &mut self,
        fork_point: u64,
        ts_secs: u64,
        guard: &mut SafetyGuard,
        ledger: &mut Ledger,
    ) -> usize {
        let mut invalidated = 0usize;
        for i in 0..MAX_PENDING_BUNDLES {
            let Some(entry) = &self.entries[i] else {
                continue;
            };
            if entry.target_block > fork_point {
                let rec = LedgerRecord::BundleMissed {
                    ts_secs,
                    bundle_id: entry.bundle_id,
                    target_block: entry.target_block,
                    reason: MissReason::NotIncluded,
                    winner: Some("reorg".to_string()),
                };
                let _ = ledger.append(&rec);
                if let Some(permit) = self.permits[i].take() {
                    guard.finish_bundle(permit);
                }
                self.entries[i] = None;
                assert!(self.count > 0);
                self.count -= 1;
                invalidated += 1;
            }
        }
        invalidated
    }

    /// Return bundle IDs of all pending bundles (for diagnostics).
    pub fn pending_ids(&self) -> Vec<u64> {
        let mut ids = Vec::with_capacity(self.count);
        for i in 0..MAX_PENDING_BUNDLES {
            if let Some(entry) = &self.entries[i] {
                ids.push(entry.bundle_id);
            }
        }
        ids
    }

    /// Collect all tx hashes (primary + alt-tier) for bundles expiring at or before head_block.
    /// Used to pre-fetch receipts in a single batch RPC call before reconcile_with_outcomes.
    pub fn expiring_tx_hashes(&self, head_block: u64) -> Vec<B256> {
        let mut out = Vec::new();
        for i in 0..MAX_PENDING_BUNDLES {
            let Some(entry) = &self.entries[i] else { continue };
            if entry.target_block > head_block { continue; }
            if entry.tx_count == 0 { continue; }
            let our_idx = (entry.tx_count - 1).min(3);
            let ph = entry.tx_hashes[our_idx];
            if ph != B256::ZERO && !out.contains(&ph) {
                out.push(ph);
            }
            let alt_n = (entry.alt_our_count as usize).min(3);
            for ai in 0..alt_n {
                let ah = entry.alt_our_hashes[ai];
                if ah != B256::ZERO && !out.contains(&ah) {
                    out.push(ah);
                }
            }
        }
        out
    }
}

/// Info returned by the receipt checker closure.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptInfo {
    pub block_number: u64,
    pub tx_success: bool,
    pub gas_used: u64,
    pub effective_gas_price_wei: u128,
    pub coinbase_bid_wei: u128,
    pub post_eth_wei: u128,
    pub post_weth_wei: u128,
}

/// Resolved bundle outcome produced by [PendingBundleTracker::reconcile_with_outcomes] for online
/// [AuctionModel::observe] and [CompetitorTracker::observe] updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconciledBundle {
    pub bundle_id: u64,
    pub target_block: u64,
    pub bid_wei: u128,
    pub gross_profit_wei: u128,
    pub landed: bool,
    pub is_mev_share: bool,
    pub primary_pool: Address,
    pub opp_kind: OpportunityKind,
    pub bid_bps: u16,
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Identifies the winning [BuilderKind] from a canonical Ethereum block header (`miner` + `extra_data`).
pub fn identify_block_builder(
    miner: alloy_primitives::Address,
    extra_data: &[u8],
) -> Option<super::titan::BuilderKind> {
    use super::titan::BuilderKind;
    use alloy_primitives::address;

    const TITAN_MINER: alloy_primitives::Address = address!("4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97");
    const QUASAR_MINER: alloy_primitives::Address = address!("396343362be2A4dA1cE0C1C210945346fb82Aa49");
    const BEAVER_MINER: alloy_primitives::Address = address!("95222290DD7278Aa3Ddd389Cc1E1d165CC4BAfe5");
    const RSYNC_MINER: alloy_primitives::Address = address!("1f9090aaE28b8a3dCeaDf281B0F12828e676c326");
    const FLASHBOTS_MINER: alloy_primitives::Address = address!("4675C7e5BaAFBFFbca748158bEcBA61ef3b0a263");
    const BTCS_MINER: alloy_primitives::Address = address!("7122182f93C5a15f8a578874fc326ffaf26a7dde");

    if miner == TITAN_MINER || contains_ascii_case_insensitive(extra_data, b"titan") {
        return Some(BuilderKind::Titan);
    }
    if miner == BEAVER_MINER || contains_ascii_case_insensitive(extra_data, b"beaver") {
        return Some(BuilderKind::Beaverbuild);
    }
    if miner == QUASAR_MINER || contains_ascii_case_insensitive(extra_data, b"quasar") {
        return Some(BuilderKind::Quasar);
    }
    if miner == FLASHBOTS_MINER
        || contains_ascii_case_insensitive(extra_data, b"flashbots")
        || contains_ascii_case_insensitive(extra_data, b"illuminate")
    {
        return Some(BuilderKind::Flashbots);
    }
    if miner == RSYNC_MINER
        || contains_ascii_case_insensitive(extra_data, b"buildernet")
        || contains_ascii_case_insensitive(extra_data, b"rsync")
    {
        return Some(BuilderKind::BuilderNet);
    }
    if miner == BTCS_MINER
        || contains_ascii_case_insensitive(extra_data, b"btcs")
        || contains_ascii_case_insensitive(extra_data, b"builder+")
    {
        return Some(BuilderKind::Btcs);
    }
    if contains_ascii_case_insensitive(extra_data, b"eureka") {
        return Some(BuilderKind::Eureka);
    }
    if contains_ascii_case_insensitive(extra_data, b"bombora") {
        return Some(BuilderKind::Bombora);
    }
    if contains_ascii_case_insensitive(extra_data, b"bobthebuilder")
        || contains_ascii_case_insensitive(extra_data, b"bob the builder")
    {
        return Some(BuilderKind::BobTheBuilder);
    }
    if contains_ascii_case_insensitive(extra_data, b"boba") {
        return Some(BuilderKind::BobaBuilder);
    }
    None
}

/// Identifies whether a canonical Ethereum block header (`miner` fee recipient + `extra_data`)
/// was built by one of our configured [BuilderKind] endpoints.
pub fn is_our_builder_block(
    miner: alloy_primitives::Address,
    extra_data: &[u8],
    builder_kinds: &[super::titan::BuilderKind],
) -> bool {
    use super::titan::BuilderKind;
    use alloy_primitives::address;

    const TITAN_MINER: alloy_primitives::Address = address!("4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97");
    const QUASAR_MINER: alloy_primitives::Address = address!("396343362be2A4dA1cE0C1C210945346fb82Aa49");
    const BEAVER_MINER: alloy_primitives::Address = address!("95222290DD7278Aa3Ddd389Cc1E1d165CC4BAfe5");
    const RSYNC_MINER: alloy_primitives::Address = address!("1f9090aaE28b8a3dCeaDf281B0F12828e676c326");
    const FLASHBOTS_MINER: alloy_primitives::Address = address!("4675C7e5BaAFBFFbca748158bEcBA61ef3b0a263");
    const BTCS_MINER: alloy_primitives::Address = address!("7122182f93C5a15f8a578874fc326ffaf26a7dde");

    for &kind in builder_kinds {
        let matched = match kind {
            BuilderKind::Titan => {
                miner == TITAN_MINER || contains_ascii_case_insensitive(extra_data, b"titan")
            }
            BuilderKind::Quasar => {
                miner == QUASAR_MINER || contains_ascii_case_insensitive(extra_data, b"quasar")
            }
            BuilderKind::BuilderNet | BuilderKind::BuilderNetEu => {
                miner == FLASHBOTS_MINER
                    || miner == BEAVER_MINER
                    || miner == RSYNC_MINER
                    || contains_ascii_case_insensitive(extra_data, b"buildernet")
                    || contains_ascii_case_insensitive(extra_data, b"flashbots")
                    || contains_ascii_case_insensitive(extra_data, b"illuminate")
                    || contains_ascii_case_insensitive(extra_data, b"beaverbuild")
                    || contains_ascii_case_insensitive(extra_data, b"rsync")
            }
            BuilderKind::Beaverbuild => {
                miner == BEAVER_MINER || contains_ascii_case_insensitive(extra_data, b"beaver")
            }
            BuilderKind::Flashbots => {
                miner == FLASHBOTS_MINER
                    || contains_ascii_case_insensitive(extra_data, b"flashbots")
                    || contains_ascii_case_insensitive(extra_data, b"illuminate")
                    || contains_ascii_case_insensitive(extra_data, b"buildernet")
            }
            BuilderKind::Eureka => contains_ascii_case_insensitive(extra_data, b"eureka"),
            BuilderKind::Btcs => {
                miner == BTCS_MINER
                    || contains_ascii_case_insensitive(extra_data, b"btcs")
                    || contains_ascii_case_insensitive(extra_data, b"builder+")
            }
            BuilderKind::Bombora => contains_ascii_case_insensitive(extra_data, b"bombora"),
            BuilderKind::BobTheBuilder => {
                contains_ascii_case_insensitive(extra_data, b"bobthebuilder")
                    || contains_ascii_case_insensitive(extra_data, b"bob the builder")
            }
            BuilderKind::BobaBuilder => contains_ascii_case_insensitive(extra_data, b"boba"),
            BuilderKind::MevBlocker => {
                miner == TITAN_MINER
                    || miner == BEAVER_MINER
                    || miner == RSYNC_MINER
                    || miner == FLASHBOTS_MINER
                    || contains_ascii_case_insensitive(extra_data, b"mevblocker")
            }
            BuilderKind::Custom => false,
        };
        if matched {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// PhantomTobCache: zero-alloc skip cache for failing TOB routes until touched
// ---------------------------------------------------------------------------

pub const PHANTOM_TOB_CAP: usize = 64;
pub const PHANTOM_TOB_POOLS: usize = 16;

#[derive(Clone, Copy, Debug)]
struct PhantomTobEntry {
    active: bool,
    sig: u64,
    cooldown_until_block: u64,
    pools: [alloy_primitives::Address; PHANTOM_TOB_POOLS],
    pool_count: u8,
}

impl Default for PhantomTobEntry {
    fn default() -> Self {
        Self {
            active: false,
            sig: 0,
            cooldown_until_block: 0,
            pools: [alloy_primitives::Address::ZERO; PHANTOM_TOB_POOLS],
            pool_count: 0,
        }
    }
}

/// Fixed-capacity ring cache of TOB routes that reverted on evm2.
/// Entries stay suppressed (0ms verify cost) until at least one constituent pool
/// receives a fresh on-chain swap log, preventing stale phantom routes from
/// burning 30s+ of cold RPC calls and starving live mempool backrunning.
#[derive(Clone, Copy, Debug)]
pub struct PhantomTobCache {
    entries: [PhantomTobEntry; PHANTOM_TOB_CAP],
    next_slot: usize,
}

impl Default for PhantomTobCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PhantomTobCache {
    pub fn new() -> Self {
        Self { entries: [PhantomTobEntry::default(); PHANTOM_TOB_CAP], next_slot: 0 }
    }

    /// Step count of the first sub-cycle in a (possibly stacked) route.
    pub fn first_cycle_len(route: &crate::types::PlannedRoute) -> usize {
        let n = route.step_count.min(crate::limits::MAX_STEPS_PER_TX);
        for i in 1..n {
            if !route.steps[i].amount_override.is_zero() {
                return i;
            }
        }
        n
    }

    /// Deterministic FNV-1a signature over a route's step pools, venues, and directions.
    pub fn route_sig(route: &crate::types::PlannedRoute) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let n = route.step_count.min(crate::limits::MAX_STEPS_PER_TX);
        for i in 0..n {
            let s = &route.steps[i];
            for &b in s.pool.as_slice() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^= (s.kind as u64) | (u64::from(s.zero_for_one) << 8);
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^ (n as u64)
    }

    /// Deterministic FNV-1a signature over only the first sub-cycle's pools, venues, and directions.
    /// Prevents a broken phantom leading cycle from bypassing the cache whenever trailing stacked cycles rotate.
    pub fn first_cycle_sig(route: &crate::types::PlannedRoute) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let n = Self::first_cycle_len(route);
        for i in 0..n {
            let s = &route.steps[i];
            for &b in s.pool.as_slice() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^= (s.kind as u64) | (u64::from(s.zero_for_one) << 8);
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^ (n as u64) ^ 0x51a7_c1c1_e000_0001u64
    }

    pub fn is_suppressed(&self, sig: u64, block: u64) -> bool {
        for i in 0..PHANTOM_TOB_CAP {
            if self.entries[i].active && self.entries[i].sig == sig && block < self.entries[i].cooldown_until_block {
                return true;
            }
        }
        false
    }

    pub fn contains(&self, sig: u64) -> bool {
        for i in 0..PHANTOM_TOB_CAP {
            if self.entries[i].active && self.entries[i].sig == sig {
                return true;
            }
        }
        false
    }

    pub fn insert_with_ttl(&mut self, sig: u64, route: &crate::types::PlannedRoute, block: u64, ttl_blocks: u64) {
        for i in 0..PHANTOM_TOB_CAP {
            if self.entries[i].active && self.entries[i].sig == sig {
                self.entries[i].cooldown_until_block = block.saturating_add(ttl_blocks);
                return;
            }
        }
        let mut entry = PhantomTobEntry {
            active: true,
            sig,
            cooldown_until_block: block.saturating_add(ttl_blocks),
            ..PhantomTobEntry::default()
        };
        let n = route.step_count.min(PHANTOM_TOB_POOLS);
        for i in 0..n {
            entry.pools[i] = route.steps[i].pool;
        }
        entry.pool_count = n as u8;
        self.entries[self.next_slot] = entry;
        self.next_slot = (self.next_slot + 1) % PHANTOM_TOB_CAP;
    }

    /// Insert a first-cycle phantom entry whose pool invalidation list covers only the first sub-cycle.
    pub fn insert_first_cycle_with_ttl(&mut self, sig: u64, route: &crate::types::PlannedRoute, block: u64, ttl_blocks: u64) {
        for i in 0..PHANTOM_TOB_CAP {
            if self.entries[i].active && self.entries[i].sig == sig {
                self.entries[i].cooldown_until_block = block.saturating_add(ttl_blocks);
                return;
            }
        }
        let mut entry = PhantomTobEntry {
            active: true,
            sig,
            cooldown_until_block: block.saturating_add(ttl_blocks),
            ..PhantomTobEntry::default()
        };
        let n = Self::first_cycle_len(route).min(PHANTOM_TOB_POOLS);
        for i in 0..n {
            entry.pools[i] = route.steps[i].pool;
        }
        entry.pool_count = n as u8;
        self.entries[self.next_slot] = entry;
        self.next_slot = (self.next_slot + 1) % PHANTOM_TOB_CAP;
    }

    pub fn insert(&mut self, sig: u64, route: &crate::types::PlannedRoute) {
        self.insert_with_ttl(sig, route, 0, u64::MAX);
    }

    /// Invalidates cached phantom routes whose cooldown has expired AND that touch a traded pool.
    pub fn invalidate_pools_after_ttl(&mut self, touched: &[alloy_primitives::Address], block: u64) -> usize {
        let mut cleared = 0usize;
        for i in 0..PHANTOM_TOB_CAP {
            if !self.entries[i].active {
                continue;
            }
            if block < self.entries[i].cooldown_until_block {
                continue;
            }
            let pc = self.entries[i].pool_count as usize;
            let mut hit = touched.is_empty();
            for j in 0..pc {
                if touched.contains(&self.entries[i].pools[j]) {
                    hit = true;
                    break;
                }
            }
            if hit {
                self.entries[i].active = false;
                cleared += 1;
            }
        }
        cleared
    }

    /// Immediately invalidates cached phantom routes touching any pool in `healed`,
    /// ignoring cooldown TTL. Use only after an async single-pool refresh confirms
    /// on-chain pool state actually changed so stale pools heal on the next block
    /// without causing retry loops on permanently incompatible pools.
    pub fn invalidate_pools_now(&mut self, healed: &[alloy_primitives::Address]) -> usize {
        if healed.is_empty() {
            return 0;
        }
        let mut cleared = 0usize;
        for i in 0..PHANTOM_TOB_CAP {
            if !self.entries[i].active {
                continue;
            }
            let pc = self.entries[i].pool_count as usize;
            if self.entries[i].pools[..pc].iter().any(|p| healed.contains(p)) {
                self.entries[i].active = false;
                cleared += 1;
            }
        }
        cleared
    }
}

/// Decodes raw EVM revert bytes into a concise diagnostic string (known FlashArb custom error,
/// standard Error(string) / Panic(uint256), or 4-byte hex selector) for TOB revert telemetry.
pub fn decode_revert_reason(output: &[u8]) -> String {
    use alloy_primitives::{U256, hex, keccak256};

    if output.is_empty() {
        return "empty_revert".to_string();
    }
    if output.len() < 4 {
        return format!("raw=0x{}", hex::encode(output));
    }
    let sel: [u8; 4] = [output[0], output[1], output[2], output[3]];

    // Error(string): 0x08c379a0
    if sel == [0x08, 0xc3, 0x79, 0xa0] && output.len() >= 68 {
        let len = U256::from_be_slice(&output[36..68]).saturating_to::<usize>();
        let end = 68usize.saturating_add(len).min(output.len());
        if end > 68 {
            let msg = String::from_utf8_lossy(&output[68..end]);
            let clean: String = msg.chars().take(80).collect();
            return format!("Error({clean})");
        }
        return "Error()".to_string();
    }

    // Panic(uint256): 0x4e487b71
    if sel == [0x4e, 0x48, 0x7b, 0x71] && output.len() >= 36 {
        let code = U256::from_be_slice(&output[4..36]).saturating_to::<u64>();
        return format!("Panic(0x{code:02x})");
    }

    // Known FlashArb custom errors
    const KNOWN_ZERO_ARG: &[(&str, &str)] = &[
        ("NotOwner()", "NotOwner"),
        ("BadBid()", "BadBid"),
        ("BadCaller()", "BadCaller"),
        ("BadRoute()", "BadRoute"),
        ("Reentrant()", "Reentrant"),
        ("V4PoolMismatch()", "V4PoolMismatch"),
        ("V4Partial()", "V4Partial"),
        ("TransferFailed()", "TransferFailed"),
        ("ApproveFailed()", "ApproveFailed"),
        ("BidFailed()", "BidFailed"),
    ];
    for &(sig, name) in KNOWN_ZERO_ARG {
        if keccak256(sig.as_bytes()).as_slice()[..4] == sel {
            return format!("{name}()");
        }
    }
    if keccak256(b"BadStep(uint256)").as_slice()[..4] == sel {
        if output.len() >= 36 {
            let idx = U256::from_be_slice(&output[4..36]).saturating_to::<u64>();
            return format!("BadStep({idx})");
        }
        return "BadStep(?)".to_string();
    }
    if keccak256(b"UnknownKind(uint8)").as_slice()[..4] == sel {
        if output.len() >= 36 {
            let k = U256::from_be_slice(&output[4..36]).saturating_to::<u64>();
            return format!("UnknownKind({k})");
        }
        return "UnknownKind(?)".to_string();
    }
    if keccak256(b"InsufficientProfit(uint256,uint256,uint256)").as_slice()[..4] == sel {
        if output.len() >= 100 {
            let fin = U256::from_be_slice(&output[4..36]);
            let owed = U256::from_be_slice(&output[36..68]);
            let min_p = U256::from_be_slice(&output[68..100]);
            return format!("InsufficientProfit(final={fin},owed={owed},min={min_p})");
        }
        return "InsufficientProfit(...)".to_string();
    }

    format!("selector=0x{}", hex::encode(sel))
}

// ---------------------------------------------------------------------------
// LiveSlotDriver: the per-slot state machine shared by cmd_live and DST
// ---------------------------------------------------------------------------

use std::time::Duration;

/// Per-slot metrics collected by the LiveSlotDriver.
#[derive(Clone, Copy, Debug, Default)]
pub struct SlotMetrics {
    pub head: u64,
    pub sync_ms: u64,
    pub pending_scanned: usize,
    pub victim_hits: usize,
    pub tob_routes: usize,
    pub tob_active: usize,
    pub bundles_sent: usize,
    pub slot_elapsed_ms: u64,
    pub backend_resets: usize,
    pub skipped_blocks: u64,
}

/// Trait abstracting I/O for the live slot driver (implemented differently by cmd_live and DST).
pub trait LiveSlotIo {
    /// Returns the current chain head block number.
    fn head(&self) -> Result<u64, String>;

    /// Returns elapsed time since the slot started.
    fn slot_elapsed(&self) -> Duration;

    /// Returns the slot deadline (how much time the slot processing has).
    fn slot_deadline(&self) -> Duration;

    /// Fetch swap event logs over a block range for tracked pool topics.
    fn fetch_swap_logs(&self, from: u64, to: u64) -> Result<Vec<alloy_primitives::Log>, String>;

    /// Sleep for the given duration (a no-op in DST with simulated clock).
    fn sleep(&self, d: Duration);

    /// Returns the current time as seconds since UNIX epoch.
    fn now_secs(&self) -> u64;
}

/// Drives one slot's processing logic: sync graph via logs, then scan mempool.
/// Used by both cmd_live and DST to ensure identical slot-processing logic.
pub struct LiveSlotDriver {
    /// The last fully-synced head block.
    pub last_synced: u64,
    /// How many consecutive blocks had pending_scanned == 0 despite pending arriving.
    pub starved_blocks: u64,
    /// Total blocks processed across all slots.
    pub total_blocks: u64,
    /// Total backend resets (should be 0 for sequential blocks after Bug 3 fix).
    pub total_backend_resets: u64,
    /// Grace period above slot deadline (ms) before we consider the slot overrun.
    pub grace_ms: u64,
}

impl LiveSlotDriver {
    pub fn new(initial_head: u64) -> Self {
        Self {
            last_synced: initial_head,
            starved_blocks: 0,
            total_blocks: 0,
            total_backend_resets: 0,
            grace_ms: 500,
        }
    }

    /// Advances the driver to a new head, syncing the graph via logs.
    /// Returns the slot metrics and whether a backend reset was needed.
    pub fn advance_to<Io: LiveSlotIo>(
        &mut self,
        head: u64,
        io: &Io,
    ) -> Result<SlotMetrics, String> {
        let mut metrics = SlotMetrics::default();
        metrics.head = head;

        if head <= self.last_synced {
            return Ok(metrics);
        }

        // Track skipped blocks (gap between last_synced and head)
        let gap = head - self.last_synced;
        if gap > 1 {
            metrics.skipped_blocks = gap - 1;
        }

        // Sync graph via fast eth_getLogs instead of full-block replay
        let _logs = io.fetch_swap_logs(self.last_synced + 1, head)?;
        metrics.sync_ms = io.slot_elapsed().as_millis() as u64;

        // Backend reset only needed if gap > 1 (non-sequential blocks)
        if gap > 1 {
            metrics.backend_resets = 1;
            self.total_backend_resets += 1;
        }

        self.last_synced = head;
        self.total_blocks += 1;

        Ok(metrics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::landing::safety::{SafetyConfig, SendMode, SimVerification, BundleIntent};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const T0: u64 = 20_000 * 86_400 + 3_600;
    const ETH: u128 = 1_000_000_000_000_000_000;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let p = std::env::temp_dir().join(format!("mevlive-{tag}-{}-{}-{nanos}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_guard(dir: &TempDir) -> SafetyGuard {
        SafetyGuard::new(SafetyConfig::new(dir.path(), SendMode::DryRun))
    }

    fn make_intent(head: u64) -> BundleIntent {
        BundleIntent {
            current_head: head,
            target_block: head + 1,
            base_fee_wei: 2_000_000_000,
            max_fee_per_gas_wei: 4_000_000_000,
            gas_limit: 400_000,
        }
    }

    fn make_sim(target: u64) -> SimVerification {
        SimVerification {
            target_block: target,
            sim_ok: true,
            net_profit_wei: 10_000_000_000_000_000,
            gas_used: 300_000,
            bid_wei: 5_000_000_000_000_000,
            executor_has_profit_guard: true,
        }
    }

    fn make_pending(bundle_id: u64, target_block: u64) -> PendingBundle {
        PendingBundle {
            bundle_id,
            target_block,
            tx_hashes: [B256::repeat_byte(bundle_id as u8), B256::ZERO, B256::ZERO, B256::ZERO],
            tx_count: 1,
            expected_net_profit_wei: 10_000_000_000_000_000,
            bid_wei: 5_000_000_000_000_000,
            pre_eth_balance: ETH,
            pre_weth_balance: ETH,
            is_mev_share: false,
            primary_pool: Address::ZERO,
            opp_kind: OpportunityKind::TopOfBlock,
            bid_bps: 5_000,
            alt_our_hashes: [B256::ZERO; 3],
            alt_our_count: 0,
        }
    }

    // --- Permit release & reuse across >max_pending bundles ---
    #[test]
    fn permit_release_and_reuse_across_max_pending() {
        let dir = TempDir::new("permit_reuse");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        // Fill up to max_pending_bundles (use SafetyConfig default of 8)
        let cap = guard.config().max_pending_bundles;
        for i in 0..cap {
            let permit = guard.authorize_send(T0, &make_intent(100 + i as u64), &make_sim(101 + i as u64)).unwrap();
            let bundle = make_pending(i as u64 + 1, 101 + i as u64);
            assert!(tracker.track(permit, bundle));
        }
        assert_eq!(tracker.count(), cap);
        assert_eq!(guard.pending(), cap);

        // Next authorize should fail (pending cap reached)
        assert!(guard.authorize_send(T0, &make_intent(200), &make_sim(201)).is_err());

        // Reconcile all as missed (head = 200 expires all)
        let (confirmed, missed) = tracker.reconcile(200, T0, &mut guard, &mut ledger, |_| None);
        assert_eq!(confirmed, 0);
        assert_eq!(missed, cap);
        assert_eq!(tracker.count(), 0);
        assert_eq!(guard.pending(), 0);

        // Now we can authorize again!
        let permit = guard.authorize_send(T0, &make_intent(300), &make_sim(301)).unwrap();
        let bundle = make_pending(100, 301);
        assert!(tracker.track(permit, bundle));
        assert_eq!(tracker.count(), 1);
    }

    // --- Receipt confirmation with positive & negative realized PnL ---
    #[test]
    fn receipt_confirmation_positive_and_negative_pnl() {
        let dir = TempDir::new("pnl");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        // Track a bundle
        let permit = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let bundle = make_pending(1, 101);
        let tx_hash = bundle.tx_hashes[0];
        tracker.track(permit, bundle);

        // Confirm with positive PnL (post balances higher than pre)
        let (confirmed, missed) = tracker.reconcile(101, T0, &mut guard, &mut ledger, |h| {
            if *h == tx_hash {
                Some(ReceiptInfo {
                    block_number: 101,
                    tx_success: true,
                    gas_used: 300_000,
                    effective_gas_price_wei: 2_000_000_000,
                    coinbase_bid_wei: 5_000_000_000_000_000,
                    post_eth_wei: ETH + ETH / 100, // gained 0.01 ETH
                    post_weth_wei: ETH,
                })
            } else {
                None
            }
        });
        assert_eq!(confirmed, 1);
        assert_eq!(missed, 0);
        assert!(guard.daily_realized_pnl_wei() > 0);

        // Track another bundle for negative PnL
        let permit2 = guard.authorize_send(T0, &make_intent(200), &make_sim(201)).unwrap();
        let bundle2 = make_pending(2, 201);
        let tx_hash2 = bundle2.tx_hashes[0];
        tracker.track(permit2, bundle2);

        let (confirmed, _) = tracker.reconcile(201, T0, &mut guard, &mut ledger, |h| {
            if *h == tx_hash2 {
                Some(ReceiptInfo {
                    block_number: 201,
                    tx_success: false,
                    gas_used: 300_000,
                    effective_gas_price_wei: 2_000_000_000,
                    coinbase_bid_wei: 0,
                    post_eth_wei: ETH / 2, // lost 0.5 ETH
                    post_weth_wei: ETH,
                })
            } else {
                None
            }
        });
        assert_eq!(confirmed, 1);
        // PnL should now be negative (lost more than gained)
        assert!(guard.daily_realized_pnl_wei() < 0);
    }

    // --- Missed bundle expiry ---
    #[test]
    fn missed_bundle_expiry() {
        let dir = TempDir::new("expiry");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        let permit = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        tracker.track(permit, make_pending(1, 101));

        // Head advances past target but no receipt found
        let (confirmed, missed) = tracker.reconcile(105, T0, &mut guard, &mut ledger, |_| None);
        assert_eq!(confirmed, 0);
        assert_eq!(missed, 1);
        assert_eq!(tracker.count(), 0);
        assert_eq!(guard.pending(), 0);
    }

    // --- Daily loss cap tripping + blocking subsequent sends ---
    #[test]
    fn daily_loss_cap_blocks_sends() {
        let dir = TempDir::new("losscap");
        let mut guard = SafetyGuard::new(SafetyConfig {
            max_daily_loss_wei: ETH / 10, // 0.1 ETH loss cap
            ..SafetyConfig::new(dir.path(), SendMode::DryRun)
        });
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        // Submit and confirm with big loss
        let permit = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let bundle = make_pending(1, 101);
        let tx_hash = bundle.tx_hashes[0];
        tracker.track(permit, bundle);

        tracker.reconcile(101, T0, &mut guard, &mut ledger, |h| {
            if *h == tx_hash {
                Some(ReceiptInfo {
                    block_number: 101,
                    tx_success: false,
                    gas_used: 300_000,
                    effective_gas_price_wei: 2_000_000_000,
                    coinbase_bid_wei: 0,
                    post_eth_wei: ETH / 2, // lost 0.5 ETH from pre of 1 ETH
                    post_weth_wei: ETH / 2, // lost 0.5 ETH WETH from pre of 1 ETH
                })
            } else {
                None
            }
        });

        // Should now be blocked by daily loss cap
        assert!(guard.daily_loss_breached());
        let result = guard.authorize_send(T0, &make_intent(200), &make_sim(201));
        assert!(result.is_err());
    }

    // --- Kill switch enforcement ---
    #[test]
    fn kill_switch_blocks_tracking() {
        let dir = TempDir::new("kill");
        let mut guard = make_guard(&dir);
        guard.trip_kill();
        let result = guard.authorize_send(T0, &make_intent(100), &make_sim(101));
        assert!(result.is_err());
    }

    // --- 2-tx backrun bundle: victim lands without our arb must record missed ---
    #[test]
    fn backrun_bundle_victim_lands_without_our_arb_marks_missed() {
        let dir = TempDir::new("backrun_miss");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        let victim_hash = B256::repeat_byte(0xAA);
        let our_arb_hash = B256::repeat_byte(0xBB);
        let permit = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut b = make_pending(99, 101);
        b.tx_hashes = [victim_hash, our_arb_hash, B256::ZERO, B256::ZERO];
        b.tx_count = 2;
        tracker.track(permit, b);

        // Victim landed on-chain, our arb did NOT land -> must record missed, never confirmed!
        let (confirmed, missed) = tracker.reconcile(101, T0, &mut guard, &mut ledger, |h| {
            if *h == victim_hash {
                Some(ReceiptInfo {
                    block_number: 101,
                    tx_success: true,
                    gas_used: 391_869,
                    effective_gas_price_wei: 1_694_000_000,
                    coinbase_bid_wei: 0,
                    post_eth_wei: ETH,
                    post_weth_wei: ETH,
                })
            } else {
                None
            }
        });
        assert_eq!(confirmed, 0, "victim landing without our arb must not confirm bundle");
        assert_eq!(missed, 1, "bundle must be reconciled as missed");
        assert_eq!(tracker.count(), 0);
    }

    // --- Chain reorg invalidation ---
    #[test]
    fn chain_reorg_invalidation() {
        let dir = TempDir::new("reorg");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        // Track bundles at blocks 101, 102, 103
        for i in 0..3u64 {
            let permit = guard.authorize_send(T0, &make_intent(100 + i), &make_sim(101 + i)).unwrap();
            tracker.track(permit, make_pending(i + 1, 101 + i));
        }
        assert_eq!(tracker.count(), 3);
        assert_eq!(guard.pending(), 3);

        // Reorg at fork_point=101: invalidates bundles targeting 102, 103
        let invalidated = tracker.invalidate_reorg(101, T0, &mut guard, &mut ledger);
        assert_eq!(invalidated, 2);
        assert_eq!(tracker.count(), 1); // only bundle at 101 remains
        assert_eq!(guard.pending(), 1);
    }

    // --- DST: tracker under chaos ---
    #[test]
    fn dst_tracker_stress() {
        let dir = TempDir::new("dst_stress");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();
        let cap = guard.config().max_pending_bundles;

        let mut total_confirmed = 0usize;
        let mut total_missed = 0usize;
        let mut head = 100u64;

        // Run 200 cycles of submit + reconcile
        for cycle in 0..200u64 {
            // Try to submit
            if tracker.count() < cap {
                if let Ok(permit) = guard.authorize_send(T0 + cycle, &make_intent(head), &make_sim(head + 1)) {
                    tracker.track(permit, make_pending(cycle + 1, head + 1));
                }
            }

            // Advance head every 2 cycles
            if cycle % 2 == 1 {
                head += 1;
                let (c, m) = tracker.reconcile(head, T0 + cycle, &mut guard, &mut ledger, |h| {
                    // 50% chance of landing
                    if h.0[0] % 2 == 0 {
                        Some(ReceiptInfo {
                            block_number: head,
                            tx_success: true,
                            gas_used: 200_000,
                            effective_gas_price_wei: 2_000_000_000,
                            coinbase_bid_wei: 1_000_000_000_000_000,
                            post_eth_wei: ETH + ETH / 1000,
                            post_weth_wei: ETH,
                        })
                    } else {
                        None
                    }
                });
                total_confirmed += c;
                total_missed += m;
            }

            // Occasional reorg
            if cycle % 50 == 25 && head > 5 {
                tracker.invalidate_reorg(head - 2, T0 + cycle, &mut guard, &mut ledger);
            }

            // Invariants
            assert!(tracker.count() <= MAX_PENDING_BUNDLES);
            assert_eq!(tracker.count(), guard.pending());
        }

        // Clean up remaining
        let (c, m) = tracker.reconcile(head + 100, T0 + 300, &mut guard, &mut ledger, |_| None);
        total_confirmed += c;
        total_missed += m;
        assert_eq!(tracker.count(), 0);
        assert_eq!(guard.pending(), 0);
        assert!(total_confirmed + total_missed > 0, "DST exercised bundles");
    }

    #[test]
    fn reconcile_multi_block_sibling_dedup() {
        let dir = TempDir::new("mb_dedup");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();
        let victim = B256::repeat_byte(0xAA);
        let our_tx = B256::repeat_byte(0xBB);

        // Submit the same signed backrun tx for head+1 (101) and head+2 (102).
        let p1 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut i2 = make_intent(100);
        i2.target_block = 102;
        let p2 = guard.authorize_send(T0, &i2, &make_sim(102)).unwrap();
        assert!(tracker.track(p1, PendingBundle {
            bundle_id: 1, target_block: 101,
            tx_hashes: [victim, our_tx, B256::ZERO, B256::ZERO], tx_count: 2,
            expected_net_profit_wei: 1_000, bid_wei: 500, pre_eth_balance: 10_000, pre_weth_balance: 0,
            is_mev_share: false,
            primary_pool: Address::ZERO, opp_kind: OpportunityKind::MempoolBackrun, bid_bps: 0,
            alt_our_hashes: [B256::ZERO; 3], alt_our_count: 0,
        }));
        assert!(tracker.track(p2, PendingBundle {
            bundle_id: 2, target_block: 102,
            tx_hashes: [victim, our_tx, B256::ZERO, B256::ZERO], tx_count: 2,
            expected_net_profit_wei: 1_000, bid_wei: 500, pre_eth_balance: 10_000, pre_weth_balance: 0,
            is_mev_share: false,
            primary_pool: Address::ZERO, opp_kind: OpportunityKind::MempoolBackrun, bid_bps: 0,
            alt_our_hashes: [B256::ZERO; 3], alt_our_count: 0,
        }));
        assert_eq!(tracker.count(), 2);
        assert_eq!(guard.pending(), 2);

        // Lands on block 101 -> confirms ONCE and releases sibling 102 without double-counting PnL.
        let (c, m) = tracker.reconcile(101, T0 + 12, &mut guard, &mut ledger, |h| {
            assert_eq!(*h, our_tx);
            Some(ReceiptInfo {
                block_number: 101, tx_success: true, gas_used: 200_000,
                effective_gas_price_wei: 1_000_000_000, coinbase_bid_wei: 500,
                post_eth_wei: 11_000, post_weth_wei: 0,
            })
        });
        assert_eq!((c, m), (1, 0));
        assert_eq!(tracker.count(), 0);
        assert_eq!(guard.pending(), 0);
        assert_eq!(ledger.daily_realized_pnl_wei(T0 + 12), 1_000);
    }

    #[test]
    fn reconcile_propagates_is_mev_share_flag() {
        let dir = TempDir::new("ms_flag");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        let p1 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut b1 = make_pending(1, 101);
        b1.is_mev_share = false;
        assert!(tracker.track(p1, b1));

        let p2 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut b2 = make_pending(2, 101);
        b2.is_mev_share = true;
        assert!(tracker.track(p2, b2));

        let mut outcomes = Vec::new();
        let (c, m) = tracker.reconcile_with_outcomes(101, T0 + 12, &mut guard, &mut ledger, |_| None, &mut outcomes);
        assert_eq!((c, m), (0, 2));
        assert_eq!(outcomes.len(), 2);
        let o1 = outcomes.iter().find(|o| o.bundle_id == 1).unwrap();
        let o2 = outcomes.iter().find(|o| o.bundle_id == 2).unwrap();
        assert!(!o1.is_mev_share && !o1.landed);
        assert!(o2.is_mev_share && !o2.landed);
    }

    #[test]
    fn builder_block_identification_matches_miner_and_extra_data() {
        use super::super::titan::BuilderKind;
        use alloy_primitives::address;

        let titan_miner = address!("4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97");
        let unknown_miner = address!("0000000000000000000000000000000000001234");
        let kinds = [BuilderKind::Titan, BuilderKind::Quasar, BuilderKind::BuilderNet, BuilderKind::Btcs];

        assert!(is_our_builder_block(titan_miner, b"", &kinds));
        assert!(is_our_builder_block(unknown_miner, b"Titan (titanbuilder.xyz)", &kinds));
        assert!(is_our_builder_block(unknown_miner, b"Quasar (quasar.win)", &kinds));
        assert!(is_our_builder_block(unknown_miner, b"Builder+ www.btcs.com/builder", &kinds));
        assert!(is_our_builder_block(unknown_miner, b"Illuminate Dmocratize Dstribute", &[BuilderKind::Flashbots]));
        assert!(is_our_builder_block(unknown_miner, b"flashbots.net", &[BuilderKind::Flashbots]));
        assert!(!is_our_builder_block(unknown_miner, b"vanilla-geth", &kinds));
        assert!(!is_our_builder_block(titan_miner, b"Titan", &[BuilderKind::Quasar]));
    }

    #[test]
    fn reconcile_with_outcomes_emits_landed_and_missed() {
        let dir = TempDir::new("rec_outcomes");
        let mut guard = make_guard(&dir);
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let mut tracker = PendingBundleTracker::new();

        let p1 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let b1 = make_pending(1, 101);
        let h1 = b1.tx_hashes[0];
        tracker.track(p1, b1);

        let p2 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut b2 = make_pending(2, 101);
        b2.tx_hashes[0] = B256::repeat_byte(0x99);
        tracker.track(p2, b2);

        let mut outcomes = Vec::new();
        let (c, m) = tracker.reconcile_with_outcomes(101, T0 + 12, &mut guard, &mut ledger, |h| {
            if *h == h1 {
                Some(ReceiptInfo {
                    block_number: 101,
                    tx_success: true,
                    gas_used: 200_000,
                    effective_gas_price_wei: 1_000_000_000,
                    coinbase_bid_wei: 500,
                    post_eth_wei: ETH + 1_000,
                    post_weth_wei: ETH,
                })
            } else {
                None
            }
        }, &mut outcomes);
        assert_eq!((c, m), (1, 1));
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().any(|o| o.bundle_id == 1 && o.landed && o.target_block == 101));
        assert!(outcomes.iter().any(|o| o.bundle_id == 2 && !o.landed && o.target_block == 101));
    }

    #[test]
    fn expiring_tx_hashes_collects_unique_primary_and_alt_hashes_for_due_blocks() {
        let dir = TempDir::new("expiring_hashes");
        let mut guard = make_guard(&dir);
        let mut tracker = PendingBundleTracker::new();

        let p1 = guard.authorize_send(T0, &make_intent(100), &make_sim(101)).unwrap();
        let mut b1 = make_pending(1, 101);
        b1.tx_hashes[0] = B256::repeat_byte(0x11);
        b1.alt_our_hashes[0] = B256::repeat_byte(0x12);
        b1.alt_our_hashes[1] = B256::repeat_byte(0x11); // duplicate of primary
        b1.alt_our_count = 2;
        tracker.track(p1, b1);

        let p2 = guard.authorize_send(T0, &make_intent(101), &make_sim(102)).unwrap();
        let mut b2 = make_pending(2, 102);
        b2.tx_hashes[0] = B256::repeat_byte(0x22);
        tracker.track(p2, b2);

        let due = tracker.expiring_tx_hashes(101);
        assert_eq!(due.len(), 2);
        assert!(due.contains(&B256::repeat_byte(0x11)));
        assert!(due.contains(&B256::repeat_byte(0x12)));
        assert!(!due.contains(&B256::repeat_byte(0x22)));
    }

    #[test]
    fn phantom_cache_invalidate_pools_now_clears_healed_entries_inside_ttl() {
        use alloy_primitives::address;
        let pool_a = address!("0x1111111111111111111111111111111111111111");
        let pool_b = address!("0x2222222222222222222222222222222222222222");
        let mut r = crate::types::PlannedRoute::default();
        r.step_count = 1;
        r.steps[0].pool = pool_a;
        let sig = PhantomTobCache::route_sig(&r);

        let mut cache = PhantomTobCache::new();
        cache.insert_with_ttl(sig, &r, 100, 50);
        assert!(cache.is_suppressed(sig, 101));
        assert_eq!(cache.invalidate_pools_now(&[pool_b]), 0);
        assert!(cache.is_suppressed(sig, 101));
        assert_eq!(cache.invalidate_pools_now(&[pool_a]), 1);
        assert!(!cache.is_suppressed(sig, 101));
    }

    #[test]
    fn decode_revert_reason_handles_flasharb_and_standard_errors() {
        use alloy_primitives::{U256, keccak256};

        assert_eq!(decode_revert_reason(&[]), "empty_revert");

        let not_owner = keccak256(b"NotOwner()");
        assert_eq!(decode_revert_reason(&not_owner[..4]), "NotOwner()");

        let mut bad_step = keccak256(b"BadStep(uint256)")[..4].to_vec();
        bad_step.extend_from_slice(&U256::from(3u64).to_be_bytes::<32>());
        assert_eq!(decode_revert_reason(&bad_step), "BadStep(3)");

        let mut panic_data = vec![0x4e, 0x48, 0x7b, 0x71];
        panic_data.extend_from_slice(&U256::from(0x11u64).to_be_bytes::<32>());
        assert_eq!(decode_revert_reason(&panic_data), "Panic(0x11)");

        let mut err_str = vec![0x08, 0xc3, 0x79, 0xa0];
        err_str.extend_from_slice(&U256::from(32u64).to_be_bytes::<32>());
        err_str.extend_from_slice(&U256::from(5u64).to_be_bytes::<32>());
        err_str.extend_from_slice(b"SPL  ");
        assert!(decode_revert_reason(&err_str).starts_with("Error(SPL"));

        assert_eq!(decode_revert_reason(&[0xde, 0xad, 0xbe, 0xef]), "selector=0xdeadbeef");
    }
}
