//! Adversarial & predictive competitor bidding engine for Ethereum MEV builder auctions.
//!
//! Models rival searchers' bidding behavior online from two live streams:
//! 1. Observed on-chain block winners (top-of-block / backrun coinbase payouts, active rival
//!    contracts, touched pools, and winning block builder).
//! 2. Censored outcomes from our own bundle wins and misses (Tobit-style directional updates:
//!    a win at bid `b` upper-bounds the rival below `b`; a miss on our own builder lower-bounds
//!    the rival above `b`).
//!
//! Combines hierarchical Empirical-Bayes rival prediction (opportunity kind x surplus bucket x
//! pool x active rival searcher x builder clearing offset) with:
//! - Tight **epsilon-outbidding**: bid just enough above the predicted rival distribution to win
//!   without donating surplus on low-competition pools.
//! - **Builder-differential bidding**: shade bids on lower-competition builders while bidding full
//!   competitive rates on contested mega-builders (Titan, Beaverbuild, BuilderNet).
//! - **Slot-timing escalation**: shade early in the 12s slot and escalate atomically via
//!   `replacementUuid` near the proposer `getHeader` deadline.
//! - **Mixed-strategy jitter & winner's-curse folding**: deterministic bounded bid randomization
//!   prevents rivals from reverse-engineering a fixed offset, while hard EV floors fold against
//!   predatory >98% griefing bids.
//!
//! Every hot-path data structure is fixed-capacity, bounded, and allocation-free.

use super::auction::{AuctionModel, BidPaymentSplit, NO_PROFITABLE_BID_BPS, optimize_bid_payment_split};
use super::titan::BuilderKind;
use crate::limits::MAX_BUILDERS;
use alloy_primitives::Address;

/// Fixed-capacity limits (TigerStyle).
pub const MAX_TRACKED_POOLS: usize = 128;
pub const MAX_TRACKED_RIVALS: usize = 64;
pub const RIVAL_WINDOW: usize = 16;
pub const NUM_SIZE_BUCKETS: usize = 5;
pub const NUM_OPP_KINDS: usize = 4;

/// Ethereum mainnet slot duration in milliseconds.
pub const SLOT_DURATION_MS: u64 = 12_000;
/// Number of blocks a rival observation on a pool remains "hot".
pub const RIVAL_RECENCY_BLOCKS: u64 = 64;
/// Exponential forgetting factor for pool/rival/builder statistics.
const EWMA_ALPHA: f64 = 0.22;
const CENSORED_WIN_SHADE_BPS: f64 = 35.0;
const CENSORED_MISS_BUMP_BPS: f64 = 65.0;
const MIN_SIGMA_BPS: f64 = 20.0;
const MAX_SIGMA_BPS: f64 = 1_200.0;
/// Maximum adaptive bid cap in bps (supports outbidding 99.5% rivals when our gas is lower).
pub const MAX_ADAPTIVE_BID_BPS: u16 = 9_975;
/// Lowest configurable profit margin floor in bps of net surplus.
pub const MIN_CONFIGURABLE_MARGIN_BPS: u16 = 5;

/// Opportunity class with distinct mainnet competition intensity.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpportunityKind {
    TopOfBlock = 0,
    MempoolBackrun = 1,
    MevShare = 2,
    Liquidation = 3,
}

impl OpportunityKind {
    #[inline]
    pub const fn idx(self) -> usize {
        self as usize
    }

    /// Prior rival share of net surplus (bps) before local observations accumulate.
    #[inline]
    pub const fn prior_rival_bps(self) -> u16 {
        match self {
            Self::TopOfBlock => 8_200,
            Self::MempoolBackrun => 9_700,
            Self::MevShare => 9_850,
            Self::Liquidation => 9_550,
        }
    }

    /// Prior uncertainty (std-dev in bps) of rival bids.
    #[inline]
    pub const fn prior_sigma_bps(self) -> u16 {
        match self {
            Self::TopOfBlock => 500,
            Self::MempoolBackrun => 80,
            Self::MevShare => 80,
            Self::Liquidation => 150,
        }
    }
}

/// Logarithmic net-surplus bucket: larger arbs attract aggressively higher rival bid shares.
#[inline]
pub fn size_bucket(surplus_wei: u128) -> usize {
    const E15: u128 = 1_000_000_000_000_000; // 0.001 ETH
    if surplus_wei < 5 * E15 {
        0 // < 0.005 ETH
    } else if surplus_wei < 50 * E15 {
        1 // 0.005 .. 0.05 ETH
    } else if surplus_wei < 500 * E15 {
        2 // 0.05 .. 0.5 ETH
    } else if surplus_wei < 5_000 * E15 {
        3 // 0.5 .. 5.0 ETH
    } else {
        4 // >= 5.0 ETH
    }
}

/// Size-bucket prior adjustment in bps (small arbs clear lower, whale arbs clear higher).
#[inline]
const fn size_bucket_delta_bps(bucket: usize) -> i32 {
    match bucket {
        0 => -450,
        1 => -150,
        2 => 100,
        3 => 350,
        _ => 550,
    }
}

/// Default per-builder clearing offset in bps relative to the market baseline.
/// Mega-builders (Titan, Beaverbuild, BuilderNet) see maximum searcher overlap; smaller
/// builders clear at a meaningful discount when they win the proposer auction.
#[inline]
pub const fn default_builder_offset_bps(kind: BuilderKind) -> i32 {
    match kind {
        BuilderKind::Titan => 80,
        BuilderKind::Beaverbuild => 60,
        BuilderKind::BuilderNet | BuilderKind::Flashbots => 40,
        BuilderKind::BuilderNetEu => 35,
        BuilderKind::MevBlocker => -40,
        BuilderKind::Quasar => -90,
        BuilderKind::Eureka => -160,
        BuilderKind::Btcs => -220,
        BuilderKind::Bombora => -240,
        BuilderKind::BobTheBuilder => -280,
        BuilderKind::BobaBuilder => -280,
        BuilderKind::Custom => 0,
    }
}

/// One live observation fed into [CompetitorTracker].
#[derive(Clone, Copy, Debug)]
pub struct CompetitorObservation {
    pub block_number: u64,
    /// Primary pool or lending market address (Address::ZERO if unknown/global).
    pub pool: Address,
    /// Winning rival searcher contract/EOA address if observed on-chain (Address::ZERO if unknown).
    pub rival_addr: Address,
    pub kind: OpportunityKind,
    pub builder: BuilderKind,
    /// Estimated net surplus (gross - gas) in wei.
    pub surplus_wei: u128,
    /// Our submitted bid in wei (0 if passive block-scan observation).
    pub our_bid_wei: u128,
    /// Observed winning rival payout in wei (0 if unobserved / censored).
    pub rival_bid_wei: u128,
    /// True if the canonical block was built by a builder we submitted to.
    pub built_by_our_builders: bool,
    /// True if our bundle landed on-chain.
    pub we_landed: bool,
}

/// True on-chain rival trace observation capturing both direct block.coinbase ETH transfers
/// and EIP-1559 priority fees so [CompetitorTracker] calibrates against exact builder revenue.
#[derive(Clone, Copy, Debug)]
pub struct RivalTraceObservation {
    pub block_number: u64,
    pub pool: Address,
    pub rival_addr: Address,
    pub kind: OpportunityKind,
    pub builder: BuilderKind,
    pub gross_profit_wei: u128,
    pub rival_gas_used: u64,
    pub base_fee_wei: u128,
    pub priority_fee_paid_wei: u128,
    pub coinbase_transfer_wei: u128,
    pub our_bid_wei: u128,
    pub built_by_our_builders: bool,
    pub we_landed: bool,
}

impl RivalTraceObservation {
    #[inline]
    pub fn total_builder_payment_wei(&self) -> u128 {
        self.priority_fee_paid_wei.saturating_add(self.coinbase_transfer_wei)
    }

    #[inline]
    pub fn coinbase_share_bps(&self) -> u16 {
        let total = self.total_builder_payment_wei();
        if total == 0 {
            return 10_000;
        }
        self.coinbase_transfer_wei
            .saturating_mul(10_000)
            .checked_div(total)
            .unwrap_or(10_000)
            .min(10_000) as u16
    }

    #[inline]
    pub fn rival_net_surplus_wei(&self) -> u128 {
        let base_burn = (self.rival_gas_used as u128).saturating_mul(self.base_fee_wei);
        self.gross_profit_wei.saturating_sub(base_burn)
    }
}

#[derive(Clone, Copy, Debug)]
struct PoolStats {
    pool: Address,
    last_block: u64,
    ewma_rival_bps: f64,
    ewma_var_bps2: f64,
    window: [u16; RIVAL_WINDOW],
    window_len: u8,
    window_pos: u8,
    obs_count: u32,
    our_wins: u32,
    our_misses: u32,
    last_rival: Address,
    last_rival_block: u64,
    ewma_coinbase_share_bps: f64,
    coinbase_obs: u32,
}

impl PoolStats {
    const EMPTY: Self = Self {
        pool: Address::ZERO,
        last_block: 0,
        ewma_rival_bps: 8_500.0,
        ewma_var_bps2: 200_000.0,
        window: [0; RIVAL_WINDOW],
        window_len: 0,
        window_pos: 0,
        obs_count: 0,
        our_wins: 0,
        our_misses: 0,
        last_rival: Address::ZERO,
        last_rival_block: 0,
        ewma_coinbase_share_bps: 9_500.0,
        coinbase_obs: 0,
    };

    fn push_coinbase_share(&mut self, cb_bps: u16) {
        let x = cb_bps.min(10_000) as f64;
        if self.coinbase_obs == 0 {
            self.ewma_coinbase_share_bps = x;
        } else {
            self.ewma_coinbase_share_bps = (1.0 - EWMA_ALPHA) * self.ewma_coinbase_share_bps + EWMA_ALPHA * x;
        }
        self.coinbase_obs = self.coinbase_obs.saturating_add(1);
    }

    fn push_sample(&mut self, bps: u16, block: u64) {
        let clamped = bps.clamp(500, MAX_ADAPTIVE_BID_BPS);
        let x = clamped as f64;
        if self.obs_count == 0 {
            self.ewma_rival_bps = x;
            self.ewma_var_bps2 = 160_000.0;
        } else {
            let diff = x - self.ewma_rival_bps;
            self.ewma_rival_bps += EWMA_ALPHA * diff;
            self.ewma_var_bps2 = ((1.0 - EWMA_ALPHA) * (self.ewma_var_bps2 + EWMA_ALPHA * diff * diff))
                .clamp(MIN_SIGMA_BPS * MIN_SIGMA_BPS, MAX_SIGMA_BPS * MAX_SIGMA_BPS);
        }
        self.window[self.window_pos as usize] = clamped;
        self.window_pos = ((self.window_pos as usize + 1) % RIVAL_WINDOW) as u8;
        if (self.window_len as usize) < RIVAL_WINDOW {
            self.window_len += 1;
        }
        self.obs_count = self.obs_count.saturating_add(1);
        self.last_block = self.last_block.max(block);
    }

    /// Empirical quantile (e.g. q=0.85) over the recent ring buffer using stack-only insertion sort.
    fn quantile_bps(&self, q: f64) -> Option<u16> {
        let n = self.window_len as usize;
        if n == 0 {
            return None;
        }
        let mut buf = [0u16; RIVAL_WINDOW];
        buf[..n].copy_from_slice(&self.window[..n]);
        for i in 1..n {
            let key = buf[i];
            let mut j = i;
            while j > 0 && buf[j - 1] > key {
                buf[j] = buf[j - 1];
                j -= 1;
            }
            buf[j] = key;
        }
        let idx = ((n - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
        Some(buf[idx.min(n - 1)])
    }
}

#[derive(Clone, Copy, Debug)]
struct RivalSearcherStats {
    addr: Address,
    last_block: u64,
    ewma_bid_bps: f64,
    ewma_var_bps2: f64,
    /// Online estimate of whether this rival escalates bids over time (bps/obs).
    escalation_trend_bps: f64,
    obs_count: u32,
}

impl RivalSearcherStats {
    const EMPTY: Self = Self {
        addr: Address::ZERO,
        last_block: 0,
        ewma_bid_bps: 8_800.0,
        ewma_var_bps2: 120_000.0,
        escalation_trend_bps: 0.0,
        obs_count: 0,
    };

    fn observe_bid(&mut self, bps: u16, block: u64) {
        let x = bps.clamp(500, MAX_ADAPTIVE_BID_BPS) as f64;
        if self.obs_count == 0 {
            self.ewma_bid_bps = x;
            self.ewma_var_bps2 = 120_000.0;
            self.escalation_trend_bps = 0.0;
        } else {
            let delta = x - self.ewma_bid_bps;
            self.escalation_trend_bps = (0.75 * self.escalation_trend_bps + 0.25 * delta).clamp(-250.0, 250.0);
            self.ewma_bid_bps += EWMA_ALPHA * delta;
            self.ewma_var_bps2 = ((1.0 - EWMA_ALPHA) * (self.ewma_var_bps2 + EWMA_ALPHA * delta * delta))
                .clamp(MIN_SIGMA_BPS * MIN_SIGMA_BPS, MAX_SIGMA_BPS * MAX_SIGMA_BPS);
        }
        self.obs_count = self.obs_count.saturating_add(1);
        self.last_block = self.last_block.max(block);
    }
}

#[derive(Clone, Copy, Debug)]
struct BuilderClearingStats {
    /// Adaptive offset in bps relative to the global/pool baseline.
    offset_bps: f64,
    wins: u32,
    misses: u32,
    blocks_seen: u32,
}

impl BuilderClearingStats {
    const fn for_kind(kind: BuilderKind) -> Self {
        Self {
            offset_bps: default_builder_offset_bps(kind) as f64,
            wins: 0,
            misses: 0,
            blocks_seen: 0,
        }
    }
}

/// Predicted competition distribution for a single opportunity on a specific builder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RivalPrediction {
    /// Point prediction of the highest competing bid (in bps of net surplus).
    pub expected_rival_bps: u16,
    /// Predictive standard deviation (in bps of net surplus).
    pub sigma_bps: u16,
    /// Estimated 90th-percentile rival bid (in bps of net surplus).
    pub p90_rival_bps: u16,
    /// Recommended epsilon margin above `expected_rival_bps` to outbid cleanly.
    pub epsilon_bps: u16,
    /// Confidence in `0.0..=1.0` (0 = pure prior, 1 = high local sample depth).
    pub confidence: f64,
    /// True if a known active rival searcher was seen recently on this pool.
    pub known_rival_active: bool,
}

/// Online, fixed-capacity tracker of competitor bidding behavior across pools, rivals,
/// opportunity kinds, size buckets, and builders.
#[derive(Clone, Copy, Debug)]
pub struct CompetitorTracker {
    /// Hierarchical bucket means: `[opp_kind][size_bucket]` in bps of net surplus.
    bucket_mean_bps: [[f64; NUM_SIZE_BUCKETS]; NUM_OPP_KINDS],
    bucket_counts: [[u32; NUM_SIZE_BUCKETS]; NUM_OPP_KINDS],
    pools: [PoolStats; MAX_TRACKED_POOLS],
    pool_count: usize,
    rivals: [RivalSearcherStats; MAX_TRACKED_RIVALS],
    rival_count: usize,
    builders: [BuilderClearingStats; BuilderKind::COUNT],
    total_observations: u64,
    latest_block: u64,
}

impl Default for CompetitorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CompetitorTracker {
    pub fn new() -> Self {
        let mut bucket_mean_bps = [[8_500.0; NUM_SIZE_BUCKETS]; NUM_OPP_KINDS];
        let kinds = [
            OpportunityKind::TopOfBlock,
            OpportunityKind::MempoolBackrun,
            OpportunityKind::MevShare,
            OpportunityKind::Liquidation,
        ];
        for k in kinds {
            for b in 0..NUM_SIZE_BUCKETS {
                let delta = if matches!(k, OpportunityKind::MevShare | OpportunityKind::MempoolBackrun) {
                    // Private backruns (MEV-Share & MempoolBackrun) are zero-revert-cost Bertrand auctions even on <0.005 ETH arbs.
                    [0, 15, 35, 55, 75][b.min(4)]
                } else {
                    size_bucket_delta_bps(b)
                };
                let cap = if matches!(k, OpportunityKind::MevShare | OpportunityKind::MempoolBackrun) { 9_925 } else { 9_850 };
                let prior = (k.prior_rival_bps() as i32 + delta).clamp(5_000, cap);
                bucket_mean_bps[k.idx()][b] = prior as f64;
            }
        }
        let builders = [
            BuilderClearingStats::for_kind(BuilderKind::Titan),         // 0
            BuilderClearingStats::for_kind(BuilderKind::BuilderNet),    // 1
            BuilderClearingStats::for_kind(BuilderKind::Quasar),        // 2
            BuilderClearingStats::for_kind(BuilderKind::Beaverbuild),   // 3
            BuilderClearingStats::for_kind(BuilderKind::Flashbots),     // 4
            BuilderClearingStats::for_kind(BuilderKind::Custom),        // 5
            BuilderClearingStats::for_kind(BuilderKind::Eureka),        // 6
            BuilderClearingStats::for_kind(BuilderKind::Btcs),          // 7
            BuilderClearingStats::for_kind(BuilderKind::Bombora),       // 8
            BuilderClearingStats::for_kind(BuilderKind::BobTheBuilder), // 9
            BuilderClearingStats::for_kind(BuilderKind::BobaBuilder),   // 10
            BuilderClearingStats::for_kind(BuilderKind::BuilderNetEu),  // 11
            BuilderClearingStats::for_kind(BuilderKind::MevBlocker),    // 12
        ];
        Self {
            bucket_mean_bps,
            bucket_counts: [[0; NUM_SIZE_BUCKETS]; NUM_OPP_KINDS],
            pools: [PoolStats::EMPTY; MAX_TRACKED_POOLS],
            pool_count: 0,
            rivals: [RivalSearcherStats::EMPTY; MAX_TRACKED_RIVALS],
            rival_count: 0,
            builders,
            total_observations: 0,
            latest_block: 0,
        }
    }

    pub fn total_observations(&self) -> u64 {
        self.total_observations
    }

    pub fn tracked_pools(&self) -> usize {
        self.pool_count
    }

    pub fn tracked_rivals(&self) -> usize {
        self.rival_count
    }

    fn find_pool(&self, pool: Address) -> Option<usize> {
        if pool == Address::ZERO {
            return None;
        }
        for i in 0..self.pool_count {
            if self.pools[i].pool == pool {
                return Some(i);
            }
        }
        None
    }

    fn get_or_insert_pool(&mut self, pool: Address, block: u64) -> Option<usize> {
        if pool == Address::ZERO {
            return None;
        }
        if let Some(idx) = self.find_pool(pool) {
            return Some(idx);
        }
        if self.pool_count < MAX_TRACKED_POOLS {
            let idx = self.pool_count;
            self.pools[idx] = PoolStats::EMPTY;
            self.pools[idx].pool = pool;
            self.pools[idx].last_block = block;
            self.pool_count += 1;
            return Some(idx);
        }
        // Evict the stalest pool slot (LRU by last_block).
        let mut oldest = 0usize;
        for i in 1..MAX_TRACKED_POOLS {
            if self.pools[i].last_block < self.pools[oldest].last_block {
                oldest = i;
            }
        }
        self.pools[oldest] = PoolStats::EMPTY;
        self.pools[oldest].pool = pool;
        self.pools[oldest].last_block = block;
        Some(oldest)
    }

    fn find_rival(&self, addr: Address) -> Option<usize> {
        if addr == Address::ZERO {
            return None;
        }
        for i in 0..self.rival_count {
            if self.rivals[i].addr == addr {
                return Some(i);
            }
        }
        None
    }

    fn get_or_insert_rival(&mut self, addr: Address, block: u64) -> Option<usize> {
        if addr == Address::ZERO {
            return None;
        }
        if let Some(idx) = self.find_rival(addr) {
            return Some(idx);
        }
        if self.rival_count < MAX_TRACKED_RIVALS {
            let idx = self.rival_count;
            self.rivals[idx] = RivalSearcherStats::EMPTY;
            self.rivals[idx].addr = addr;
            self.rivals[idx].last_block = block;
            self.rival_count += 1;
            return Some(idx);
        }
        let mut oldest = 0usize;
        for i in 1..MAX_TRACKED_RIVALS {
            if self.rivals[i].last_block < self.rivals[oldest].last_block {
                oldest = i;
            }
        }
        self.rivals[oldest] = RivalSearcherStats::EMPTY;
        self.rivals[oldest].addr = addr;
        self.rivals[oldest].last_block = block;
        Some(oldest)
    }

    /// Record a canonical block builder sighting (even when we sent no bundle).
    pub fn observe_block_builder(&mut self, block_number: u64, builder: BuilderKind) {
        self.latest_block = self.latest_block.max(block_number);
        let b = &mut self.builders[builder as usize];
        b.blocks_seen = b.blocks_seen.saturating_add(1);
    }

    /// Ingest one live observation (either a reconciled win/miss or a passive on-chain rival win).
    pub fn observe(&mut self, obs: &CompetitorObservation) {
        self.latest_block = self.latest_block.max(obs.block_number);
        self.total_observations = self.total_observations.saturating_add(1);
        let ki = obs.kind.idx();
        let bi = size_bucket(obs.surplus_wei);
        let builder_idx = obs.builder as usize;
        self.builders[builder_idx].blocks_seen = self.builders[builder_idx].blocks_seen.saturating_add(1);

        // Compute implied rival bid share in bps of net surplus when directly observed.
        let direct_rival_bps: Option<u16> = if obs.rival_bid_wei > 0 && obs.surplus_wei > 0 {
            let bps = obs
                .rival_bid_wei
                .saturating_mul(10_000)
                .checked_div(obs.surplus_wei)
                .unwrap_or(0)
                .clamp(500, MAX_ADAPTIVE_BID_BPS as u128) as u16;
            Some(bps)
        } else {
            None
        };

        let our_bid_bps: Option<u16> = if obs.our_bid_wei > 0 && obs.surplus_wei > 0 {
            let bps = obs
                .our_bid_wei
                .saturating_mul(10_000)
                .checked_div(obs.surplus_wei)
                .unwrap_or(0)
                .clamp(100, 9_999) as u16;
            Some(bps)
        } else {
            None
        };

        // 1. Update hierarchical (kind, size_bucket) prior.
        if let Some(rbps) = direct_rival_bps {
            let cur = &mut self.bucket_mean_bps[ki][bi];
            *cur = ((1.0 - EWMA_ALPHA) * *cur + EWMA_ALPHA * rbps as f64).clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
            self.bucket_counts[ki][bi] = self.bucket_counts[ki][bi].saturating_add(1);
        } else if obs.built_by_our_builders {
            if let Some(obps) = our_bid_bps {
                let cur = &mut self.bucket_mean_bps[ki][bi];
                if obs.we_landed {
                    // Right-censored: rival < our_bid. Pull down gently if estimate exceeds our winning bid.
                    let target = (obps as f64 - CENSORED_WIN_SHADE_BPS).max(4_000.0);
                    if target < *cur {
                        *cur = ((1.0 - 0.15) * *cur + 0.15 * target).clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
                    }
                } else {
                    // Left-censored: rival >= our_bid. Push up above our losing bid.
                    let target = (obps as f64 + CENSORED_MISS_BUMP_BPS).min(MAX_ADAPTIVE_BID_BPS as f64);
                    if target > *cur {
                        *cur = ((1.0 - 0.25) * *cur + 0.25 * target).clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
                    }
                }
                self.bucket_counts[ki][bi] = self.bucket_counts[ki][bi].saturating_add(1);
            }
        }

        // 2. Update per-pool statistics & empirical window.
        if let Some(pidx) = self.get_or_insert_pool(obs.pool, obs.block_number) {
            if let Some(rbps) = direct_rival_bps {
                self.pools[pidx].push_sample(rbps, obs.block_number);
            } else if obs.built_by_our_builders {
                if let Some(obps) = our_bid_bps {
                    if obs.we_landed {
                        self.pools[pidx].our_wins = self.pools[pidx].our_wins.saturating_add(1);
                        let implied = obps.saturating_sub(CENSORED_WIN_SHADE_BPS as u16).max(4_000);
                        if (implied as f64) < self.pools[pidx].ewma_rival_bps || self.pools[pidx].obs_count == 0 {
                            self.pools[pidx].push_sample(implied, obs.block_number);
                        }
                    } else {
                        self.pools[pidx].our_misses = self.pools[pidx].our_misses.saturating_add(1);
                        let implied = obps.saturating_add(CENSORED_MISS_BUMP_BPS as u16).min(MAX_ADAPTIVE_BID_BPS);
                        self.pools[pidx].push_sample(implied, obs.block_number);
                    }
                }
            }
            if obs.rival_addr != Address::ZERO {
                self.pools[pidx].last_rival = obs.rival_addr;
                self.pools[pidx].last_rival_block = obs.block_number;
            }
        }

        // 3. Update rival-searcher profile when an on-chain rival is identified.
        if let (Some(ridx), Some(rbps)) = (self.get_or_insert_rival(obs.rival_addr, obs.block_number), direct_rival_bps) {
            self.rivals[ridx].observe_bid(rbps, obs.block_number);
        }

        // 4. Update per-builder clearing offset from wins/misses on that builder.
        if obs.built_by_our_builders && obs.our_bid_wei > 0 {
            let bstat = &mut self.builders[builder_idx];
            if obs.we_landed {
                bstat.wins = bstat.wins.saturating_add(1);
                // Landing lets us test slightly deeper shading on this builder.
                bstat.offset_bps = (bstat.offset_bps - 12.0).clamp(-550.0, 450.0);
            } else {
                bstat.misses = bstat.misses.saturating_add(1);
                // Missing on a builder we reached tightens its clearing offset upward.
                bstat.offset_bps = (bstat.offset_bps + 28.0).clamp(-550.0, 450.0);
            }
        }
    }

    /// Predict the winning rival's bid share (bps of net surplus) and recommended epsilon margin.
    pub fn predict_rival(
        &self,
        pool: Address,
        kind: OpportunityKind,
        surplus_wei: u128,
        builder: BuilderKind,
        current_block: u64,
    ) -> RivalPrediction {
        let ki = kind.idx();
        let bi = size_bucket(surplus_wei);
        let bucket_prior = self.bucket_mean_bps[ki][bi];
        let bucket_n = self.bucket_counts[ki][bi] as f64;
        let prior_sigma = kind.prior_sigma_bps() as f64;

        let mut mean = bucket_prior;
        let mut sigma = prior_sigma;
        let mut eff_n = bucket_n * 0.25;
        let mut p90 = (mean + 1.28 * sigma).clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
        let mut known_rival_active = false;

        // Empirical-Bayes shrinkage toward pool-specific distribution.
        if let Some(pidx) = self.find_pool(pool) {
            let ps = &self.pools[pidx];
            if ps.obs_count > 0 {
                let age = current_block.saturating_sub(ps.last_block);
                let recency = if age <= 128 { 1.0 } else { (128.0 / age as f64).max(0.15) };
                let n_eff = (ps.obs_count as f64) * recency;
                let w_pool = n_eff / (n_eff + 3.0);
                mean = (1.0 - w_pool) * bucket_prior + w_pool * ps.ewma_rival_bps;
                let pool_sigma = ps.ewma_var_bps2.sqrt().clamp(MIN_SIGMA_BPS, MAX_SIGMA_BPS);
                sigma = (1.0 - w_pool) * prior_sigma + w_pool * pool_sigma;
                eff_n += n_eff;

                if let Some(q90) = ps.quantile_bps(0.90) {
                    p90 = (1.0 - w_pool) * p90 + w_pool * (q90 as f64);
                }

                // If a known rival searcher recently won this pool, factor in their bidding curve
                // plus their escalation trend.
                if ps.last_rival != Address::ZERO
                    && current_block.saturating_sub(ps.last_rival_block) <= RIVAL_RECENCY_BLOCKS
                {
                    if let Some(ridx) = self.find_rival(ps.last_rival) {
                        let rs = &self.rivals[ridx];
                        if rs.obs_count > 0 {
                            known_rival_active = true;
                            let rival_proj = (rs.ewma_bid_bps + 0.5 * rs.escalation_trend_bps.max(0.0))
                                .clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
                            // Take the stronger of pool estimate and active rival's projected bid.
                            if rival_proj > mean {
                                let wr = ((rs.obs_count as f64) / (rs.obs_count as f64 + 2.0)).min(0.8);
                                mean = (1.0 - wr) * mean + wr * rival_proj;
                            }
                            let r_sigma = rs.ewma_var_bps2.sqrt().clamp(MIN_SIGMA_BPS, MAX_SIGMA_BPS);
                            sigma = sigma.min(r_sigma * 1.15).max(MIN_SIGMA_BPS);
                            eff_n += rs.obs_count as f64 * 0.5;
                        }
                    }
                }
            }
        }

        // Apply builder-specific clearing offset.
        let raw_b_off = self.builders[builder as usize].offset_bps;
        let b_off = match kind {
            OpportunityKind::TopOfBlock => raw_b_off,
            OpportunityKind::MempoolBackrun | OpportunityKind::MevShare | OpportunityKind::Liquidation => raw_b_off.max(-30.0),
        };
        mean = (mean + b_off).clamp(3_500.0, MAX_ADAPTIVE_BID_BPS as f64);
        p90 = (p90 + b_off).max(mean + 0.5 * sigma).clamp(3_500.0, 9_985.0);

        let confidence = (eff_n / (eff_n + 6.0)).clamp(0.0, 1.0);
        // Tight epsilon when we have high confidence and tight rival variance; wider safety buffer when uncertain.
        let base_eps = (0.35 * sigma * (1.15 - 0.65 * confidence)).clamp(15.0, 260.0);
        let epsilon_bps = base_eps.round() as u16;

        RivalPrediction {
            expected_rival_bps: mean.round() as u16,
            sigma_bps: sigma.round() as u16,
            p90_rival_bps: p90.round() as u16,
            epsilon_bps,
            confidence,
            known_rival_active,
        }
    }

    /// Learned clearing offset (bps) for a builder.
    pub fn builder_offset_bps(&self, builder: BuilderKind) -> i32 {
        self.builders[builder as usize].offset_bps.round() as i32
    }

    /// Ingest a true coinbase-ETH + priority-fee rival trace observation.
    pub fn observe_rival_trace(&mut self, obs: &RivalTraceObservation) {
        let total_pay = obs.total_builder_payment_wei();
        let surplus = obs.rival_net_surplus_wei().max(total_pay);
        if let Some(pidx) = self.get_or_insert_pool(obs.pool, obs.block_number) {
            if total_pay > 0 {
                self.pools[pidx].push_coinbase_share(obs.coinbase_share_bps());
            }
        }
        self.observe(&CompetitorObservation {
            block_number: obs.block_number,
            pool: obs.pool,
            rival_addr: obs.rival_addr,
            kind: obs.kind,
            builder: obs.builder,
            surplus_wei: surplus,
            our_bid_wei: obs.our_bid_wei,
            rival_bid_wei: total_pay,
            built_by_our_builders: obs.built_by_our_builders,
            we_landed: obs.we_landed,
        });
    }

    /// Observed EWMA share (in bps, 0..=10000) of rival builder payments sent via direct coinbase transfer.
    pub fn pool_coinbase_share_bps(&self, pool: Address) -> Option<u16> {
        let pidx = self.find_pool(pool)?;
        if self.pools[pidx].coinbase_obs == 0 {
            return None;
        }
        Some(self.pools[pidx].ewma_coinbase_share_bps.round().clamp(0.0, 10_000.0) as u16)
    }
}

/// One builder's tailored bid produced by [AdversarialBidder::builder_bid_schedule].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuilderBid {
    pub kind: BuilderKind,
    /// Bid in bps of **gross** profit (matching FlashArb/FlashLiquidator `bidBps`), or 0 to fold.
    pub bid_bps: u16,
    /// Predicted rival bid in bps of net surplus for telemetry.
    pub predicted_rival_bps: u16,
    /// Epsilon outbid margin applied in bps.
    pub epsilon_bps: u16,
}

impl BuilderBid {
    pub const EMPTY: Self = Self {
        kind: BuilderKind::Custom,
        bid_bps: NO_PROFITABLE_BID_BPS,
        predicted_rival_bps: 0,
        epsilon_bps: 0,
    };
}

/// Complete adversarial bid schedule across up to [MAX_BUILDERS] builders (zero heap alloc).
#[derive(Clone, Copy, Debug)]
pub struct BuilderBidSchedule {
    pub count: usize,
    pub bids: [BuilderBid; MAX_BUILDERS],
    /// Headline reference bid (max across active builders, used for pre-sim/fallback).
    pub max_bid_bps: u16,
    /// Minimum bid across active builders (for differential spread telemetry).
    pub min_bid_bps: u16,
}

impl BuilderBidSchedule {
    pub fn entries(&self) -> &[BuilderBid] {
        &self.bids[..self.count]
    }
}

/// Context for one adversarial bid decision.
#[derive(Clone, Copy, Debug)]
pub struct BidContext {
    pub block_number: u64,
    /// Milliseconds elapsed since current head timestamp (0..=12000).
    pub slot_elapsed_ms: u64,
    pub pool: Address,
    pub kind: OpportunityKind,
    pub gross_profit_wei: u128,
    pub gas_cost_wei: u128,
    /// Explicit observed rival payout if known (e.g. from mempool/re-sim), else 0.
    pub observed_rival_wei: u128,
    pub min_bid_bps: u16,
    pub max_bid_bps: u16,
}

/// Game-theoretic adversarial bidder combining [CompetitorTracker] predictions with
/// Bayesian-Nash EV optimization, epsilon-sniping, builder-differential shading,
/// slot-timing escalation, mixed-strategy jitter, and winner's-curse protection.
#[derive(Clone, Copy, Debug)]
pub struct AdversarialBidder {
    /// Minimum net profit margin (in bps of net surplus) required to avoid winner's curse.
    pub min_profit_margin_bps: u16,
    /// Maximum downward shading (bps) early in the 12s slot before escalation.
    pub early_slot_shade_bps: u16,
    /// Maximum late-slot snipe boost (bps) in the final 2.5s of the slot.
    pub late_slot_snipe_bps: u16,
    /// Enable deterministic mixed-strategy jitter so rivals cannot fit a fixed offset.
    pub enable_jitter: bool,
}

impl Default for AdversarialBidder {
    fn default() -> Self {
        Self {
            min_profit_margin_bps: 120, // Always retain >= 1.2% of net surplus (never grief-land at 0)
            early_slot_shade_bps: 110,
            late_slot_snipe_bps: 75,
            enable_jitter: true,
        }
    }
}

/// Deterministic, fast xorshift64* mix for mixed-strategy jitter (no RNG state or allocation).
#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Bounded adversarial jitter in `[-12, +24]` bps (asymmetric upward bias protects win rate
/// while scrambling exact bid increments against competitor regression).
#[inline]
fn deterministic_jitter_bps(block_number: u64, pool: Address, builder: BuilderKind) -> i32 {
    let mut seed = block_number.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (builder as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let b = pool.as_slice();
    let p_lo = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let p_hi = u64::from_le_bytes([b[12], b[13], b[14], b[15], b[16], b[17], b[18], b[19]]);
    seed = mix64(seed ^ p_lo ^ p_hi.rotate_left(17));
    ((seed % 37) as i32) - 12
}

/// Slot-timing escalation delta in bps across the 12-second Ethereum slot.
///
/// - `0..4500 ms`: shade down to avoid revealing peak valuation early while catching uncontested blocks.
/// - `4500..9200 ms`: neutral equilibrium bid.
/// - `9200..12000 ms`: escalate smoothly up to `+late_slot_snipe_bps` to beat late-arriving rivals.
#[inline]
pub fn slot_timing_delta_bps(slot_elapsed_ms: u64, early_shade: u16, late_snipe: u16) -> i32 {
    if slot_elapsed_ms < 4_500 {
        let frac = 1.0 - (slot_elapsed_ms as f64 / 4_500.0);
        -((early_shade as f64) * frac).round() as i32
    } else if slot_elapsed_ms <= 9_200 {
        0
    } else {
        let late = (slot_elapsed_ms.saturating_sub(9_200)).min(2_800) as f64 / 2_800.0;
        ((late_snipe as f64) * late).round() as i32
    }
}

/// Logistic approximation to Normal CDF `Phi(z)` (max error < 0.009, fast & allocation-free).
#[inline]
fn approx_normal_cdf(z: f64) -> f64 {
    let x = (1.702 * z).clamp(-40.0, 40.0);
    1.0 / (1.0 + (-x).exp())
}

impl AdversarialBidder {
    /// Configure the minimum profit margin in bps of net surplus (down to 5 bps).
    pub fn with_min_margin_bps(mut self, margin_bps: u16) -> Self {
        self.min_profit_margin_bps = margin_bps.clamp(MIN_CONFIGURABLE_MARGIN_BPS, 2_500);
        self
    }

    /// High-competition mainnet preset allowing bids up to 9,975 bps with tight 10-bps margin.
    pub fn high_competition() -> Self {
        Self {
            min_profit_margin_bps: 10,
            early_slot_shade_bps: 45,
            late_slot_snipe_bps: 90,
            enable_jitter: true,
        }
    }

    /// Dynamically split total_bid_wei between priority fee and direct block.coinbase transfer.
    pub fn optimize_payment_split(
        &self,
        tracker: &CompetitorTracker,
        pool: Address,
        total_bid_wei: u128,
        gas_used: u64,
        base_fee_wei: u128,
        builder: BuilderKind,
        is_mev_share: bool,
    ) -> BidPaymentSplit {
        let cb_share = tracker.pool_coinbase_share_bps(pool);
        optimize_bid_payment_split(total_bid_wei, gas_used, base_fee_wei, builder, is_mev_share, cb_share)
    }

    /// Compute the optimal adversarial bid (in bps of **gross** profit, matching `FlashArb.bidBps`)
    /// for one specific builder.
    ///
    /// Returns `NO_PROFITABLE_BID_BPS` (0) if net profit would be negative or falls below
    /// winner's-curse margin protection against a predatory rival.
    pub fn bid_for_builder(
        &self,
        tracker: &CompetitorTracker,
        auction: &AuctionModel,
        ctx: &BidContext,
        builder: BuilderKind,
    ) -> BuilderBid {
        if ctx.gross_profit_wei == 0 || ctx.gross_profit_wei <= ctx.gas_cost_wei {
            return BuilderBid { kind: builder, ..BuilderBid::EMPTY };
        }
        let lo = ctx.min_bid_bps.clamp(1, 9_999);
        let hi = ctx.max_bid_bps.clamp(lo, 9_999);
        let surplus = ctx.gross_profit_wei - ctx.gas_cost_wei;

        // Winner's-curse cap: reserve at least min_profit_margin_bps of net surplus (down to 5 bps).
        let eff_margin = self.min_profit_margin_bps.max(MIN_CONFIGURABLE_MARGIN_BPS);
        let max_surplus_share_bps = 10_000u16.saturating_sub(eff_margin).max(100);
        let max_bid_wei_wc = surplus.saturating_mul(max_surplus_share_bps as u128) / 10_000;
        let max_feasible_gross_bps = max_bid_wei_wc
            .saturating_mul(10_000)
            .checked_div(ctx.gross_profit_wei)
            .unwrap_or(0)
            .min(hi as u128) as u16;
        if max_feasible_gross_bps < lo {
            return BuilderBid { kind: builder, ..BuilderBid::EMPTY };
        }

        let pred = tracker.predict_rival(
            ctx.pool,
            ctx.kind,
            surplus,
            builder,
            ctx.block_number,
        );

        // If an explicit rival wei was observed, convert to surplus bps and take max with prediction.
        let mut rival_mu_bps = pred.expected_rival_bps as f64;
        let mut rival_sigma_bps = (pred.sigma_bps as f64).max(MIN_SIGMA_BPS);
        if ctx.observed_rival_wei > 0 {
            let obs_bps = ctx
                .observed_rival_wei
                .saturating_mul(10_000)
                .checked_div(surplus)
                .unwrap_or(10_000) as f64;
            // Anti-griefing fold: if a rival already bids >= 100% of our feasible surplus, fold!
            if obs_bps >= max_surplus_share_bps as f64 {
                return BuilderBid {
                    kind: builder,
                    bid_bps: NO_PROFITABLE_BID_BPS,
                    predicted_rival_bps: obs_bps.min(10_000.0) as u16,
                    epsilon_bps: pred.epsilon_bps,
                };
            }
            rival_mu_bps = obs_bps;
            rival_sigma_bps = MIN_SIGMA_BPS;
        }

        // Blend global AuctionModel online rival_frac when local tracker confidence is low.
        // Never let a cold global prior drag down a freshly observed active rival on this pool.
        if ctx.observed_rival_wei == 0 && !pred.known_rival_active {
            let global_rf_bps = (auction.rival_frac() * 10_000.0).clamp(4_000.0, MAX_ADAPTIVE_BID_BPS as f64);
            let b_off = tracker.builder_offset_bps(builder) as f64;
            let mut global_adj = (global_rf_bps + b_off).clamp(3_500.0, MAX_ADAPTIVE_BID_BPS as f64);
            if ctx.kind == OpportunityKind::MevShare {
                global_adj = global_adj.max(9_850.0);
            } else if ctx.kind == OpportunityKind::MempoolBackrun {
                global_adj = global_adj.max(9_750.0);
            }
            let w_local = (0.35 + 0.65 * pred.confidence).clamp(0.35, 0.98);
            rival_mu_bps = w_local * rival_mu_bps + (1.0 - w_local) * global_adj;
        }

        // MEV-Share is a sealed-bid zero-revert-cost Bertrand auction: never let passive TopOfBlock
        // pool observations (shared in PoolStats) drag MEV-Share rival_mu below 98.8% of surplus.
        if ctx.kind == OpportunityKind::MevShare && ctx.observed_rival_wei == 0 {
            rival_mu_bps = rival_mu_bps.max(9_880.0);
            rival_sigma_bps = rival_sigma_bps.min(60.0);
        }

        // Dynamic inclusion floor (backruns & liquidations ride behind victims/oracles).
        let floor_wei: f64 = match ctx.kind {
            OpportunityKind::TopOfBlock => {
                (ctx.gas_cost_wei as f64 * 0.75).clamp(5_000_000_000_000.0, 272_127_800_000_000.0)
            }
            OpportunityKind::MempoolBackrun | OpportunityKind::MevShare | OpportunityKind::Liquidation => {
                (ctx.gas_cost_wei as f64 * 0.45).clamp(1_000_000_000_000.0, 200_000_000_000_000.0)
            }
        };

        // 1. Bayesian-Nash EV maximization over feasible surplus shares s in [lo_s .. max_s].
        let surplus_f = surplus as f64;
        let gross_f = ctx.gross_profit_wei as f64;
        let mut best_surplus_bps: i32 = 0;
        let mut best_ev: f64 = -1.0;

        let eval_ev = |s_bps: i32| -> f64 {
            let bid_wei_f = surplus_f * (s_bps as f64 / 10_000.0);
            if bid_wei_f <= 0.0 {
                return -1.0;
            }
            let z = (s_bps as f64 - rival_mu_bps) / rival_sigma_bps;
            let p_beat = approx_normal_cdf(z);
            let p_floor = 1.0 / (1.0 + (-1.5 * (bid_wei_f / floor_wei).ln()).clamp(-40.0, 40.0).exp());
            let net_f = surplus_f - bid_wei_f;
            p_beat * p_floor * net_f
        };

        // Coarse + fine bounded grid over surplus share bps (<= 100 steps).
        let max_s = max_surplus_share_bps as i32;
        let mut s = 3_000i32;
        while s <= max_s {
            let ev = eval_ev(s);
            if ev > best_ev { best_ev = ev; best_surplus_bps = s; }
            s += 100;
        }
        let ev_max = eval_ev(max_s);
        if ev_max > best_ev { best_ev = ev_max; best_surplus_bps = max_s; }
        // Fine 10-bps polish around both the coarse optimum and the epsilon-outbid target!
        let coarse_best = best_surplus_bps;
        let eps_target = (rival_mu_bps.round() as i32 + pred.epsilon_bps as i32).clamp(3_000, max_s);
        for center in [coarse_best, eps_target] {
            let mut k = (center - 120).max(3_000);
            let end = (center + 120).min(max_s);
            while k <= end {
                let ev = eval_ev(k);
                if ev > best_ev { best_ev = ev; best_surplus_bps = k; }
                k += 5;
            }
        }
        let ev_eps = eval_ev(eps_target);
        if ev_eps > best_ev { best_ev = ev_eps; best_surplus_bps = eps_target; }

        if best_ev <= 0.0 || best_surplus_bps <= 0 {
            return BuilderBid {
                kind: builder,
                bid_bps: NO_PROFITABLE_BID_BPS,
                predicted_rival_bps: rival_mu_bps.round().clamp(0.0, 10_000.0) as u16,
                epsilon_bps: pred.epsilon_bps,
            };
        }

        // 2. Epsilon-snipe synthesis: when our local prediction is confident (or a known rival
        // is active, or an explicit rival bid was observed), pull toward `rival_mu + epsilon`
        // so we beat the rival cleanly by epsilon without overshooting or undershooting.
        let mut chosen_s = best_surplus_bps;
        if ctx.observed_rival_wei > 0 {
            chosen_s = eps_target;
        } else if matches!(ctx.kind, OpportunityKind::MempoolBackrun | OpportunityKind::MevShare | OpportunityKind::Liquidation) {
            // Competitive backrun / OEV auctions are near-Bertrand: always bid at least rival_mu + epsilon.
            chosen_s = eps_target.max(best_surplus_bps);
        } else if pred.known_rival_active && pred.confidence >= 0.50 {
            // High-confidence active rival: snipe at rival_mu + epsilon directly as long as EV stays strong.
            let bid_e = surplus_f * (eps_target as f64 / 10_000.0);
            let p_e = approx_normal_cdf((eps_target as f64 - rival_mu_bps) / rival_sigma_bps);
            let ev_e = p_e * (surplus_f - bid_e);
            if ev_e >= 0.55 * best_ev {
                chosen_s = eps_target.max(best_surplus_bps);
            }
        } else if pred.confidence >= 0.45 || pred.known_rival_active {
            // Moderate confidence: pull smoothly toward eps_target when it preserves >= 70% of peak EV.
            let bid_e = surplus_f * (eps_target as f64 / 10_000.0);
            let p_e = approx_normal_cdf((eps_target as f64 - rival_mu_bps) / rival_sigma_bps);
            let ev_e = p_e * (surplus_f - bid_e);
            if ev_e >= 0.70 * best_ev {
                let blend = (0.45 + 0.50 * pred.confidence).clamp(0.0, 0.95);
                chosen_s = ((1.0 - blend) * (best_surplus_bps as f64) + blend * (eps_target as f64)).round() as i32;
            }
        }

        // 3. Apply slot-timing escalation (early shade -> mid equilibrium -> late snipe).
        // MEV-Share hints are matched immediately upon arrival: never apply negative early-slot shade.
        let raw_timing = slot_timing_delta_bps(
            ctx.slot_elapsed_ms,
            self.early_slot_shade_bps,
            self.late_slot_snipe_bps,
        );
        let timing_delta = if matches!(ctx.kind, OpportunityKind::MevShare | OpportunityKind::MempoolBackrun) {
            raw_timing.max(0)
        } else {
            raw_timing
        };
        chosen_s = (chosen_s + timing_delta).clamp(1_000, max_s);

        // 4. Apply deterministic mixed-strategy jitter to thwart rival reverse-engineering.
        if self.enable_jitter {
            let jitter = deterministic_jitter_bps(ctx.block_number, ctx.pool, builder);
            chosen_s = (chosen_s + jitter).clamp(1_000, max_s);
        }

        // Convert surplus share bps -> FlashArb gross profit bid_bps.
        let bid_wei = (surplus_f * (chosen_s as f64 / 10_000.0)).floor() as u128;
        let gross_bps = ((bid_wei as f64 / gross_f) * 10_000.0).floor() as u16;
        let final_bps = gross_bps.clamp(lo, max_feasible_gross_bps);

        // Final strict postcondition: bid + gas < gross.
        let check_bid = AuctionModel::bid_wei_for_bps(ctx.gross_profit_wei, final_bps);
        if check_bid.saturating_add(ctx.gas_cost_wei) >= ctx.gross_profit_wei {
            return BuilderBid {
                kind: builder,
                bid_bps: NO_PROFITABLE_BID_BPS,
                predicted_rival_bps: rival_mu_bps.round().clamp(0.0, 10_000.0) as u16,
                epsilon_bps: pred.epsilon_bps,
            };
        }

        BuilderBid {
            kind: builder,
            bid_bps: final_bps,
            predicted_rival_bps: rival_mu_bps.round().clamp(0.0, 10_000.0) as u16,
            epsilon_bps: pred.epsilon_bps,
        }
    }

    /// Produce a per-builder differential bid schedule across all configured builders.
    /// Zero heap allocations; bounded by [MAX_BUILDERS].
    pub fn builder_bid_schedule(
        &self,
        tracker: &CompetitorTracker,
        auction: &AuctionModel,
        ctx: &BidContext,
        builders: &[BuilderKind],
    ) -> BuilderBidSchedule {
        assert!(builders.len() <= MAX_BUILDERS, "too many builders");
        let mut sched = BuilderBidSchedule {
            count: 0,
            bids: [BuilderBid::EMPTY; MAX_BUILDERS],
            max_bid_bps: 0,
            min_bid_bps: u16::MAX,
        };
        for &kind in builders {
            let b = self.bid_for_builder(tracker, auction, ctx, kind);
            sched.bids[sched.count] = b;
            sched.count += 1;
            if b.bid_bps > 0 {
                sched.max_bid_bps = sched.max_bid_bps.max(b.bid_bps);
                sched.min_bid_bps = sched.min_bid_bps.min(b.bid_bps);
            }
        }
        if sched.min_bid_bps == u16::MAX {
            sched.min_bid_bps = 0;
        }
        sched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn predicts_and_outbids_observed_rival_by_epsilon() {
        let mut tracker = CompetitorTracker::new();
        let auction = AuctionModel::default();
        let bidder = AdversarialBidder { enable_jitter: false, ..AdversarialBidder::default() };
        let pool = address!("0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
        let rival = address!("0x1111111111111111111111111111111111111111");

        // Feed 10 observations of a rival consistently bidding 93.0% of net surplus on this pool.
        let surplus = 100_000_000_000_000_000u128; // 0.1 ETH
        for i in 0..10u64 {
            tracker.observe(&CompetitorObservation {
                block_number: 26_600_000 + i,
                pool,
                rival_addr: rival,
                kind: OpportunityKind::MempoolBackrun,
                builder: BuilderKind::Titan,
                surplus_wei: surplus,
                our_bid_wei: 0,
                rival_bid_wei: surplus * 9300 / 10_000,
                built_by_our_builders: true,
                we_landed: false,
            });
        }

        let pred = tracker.predict_rival(pool, OpportunityKind::MempoolBackrun, surplus, BuilderKind::Titan, 26_600_011);
        assert!(pred.expected_rival_bps >= 9_200 && pred.expected_rival_bps <= 9_500, "pred={pred:?}");
        assert!(pred.known_rival_active);
        assert!(pred.confidence > 0.55);

        let ctx = BidContext {
            block_number: 26_600_011,
            slot_elapsed_ms: 7_000,
            pool,
            kind: OpportunityKind::MempoolBackrun,
            gross_profit_wei: surplus + 1_000_000_000_000_000, // 0.101 ETH gross, 0.001 gas
            gas_cost_wei: 1_000_000_000_000_000,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: 9_850,
        };
        let titan_bid = bidder.bid_for_builder(&tracker, &auction, &ctx, BuilderKind::Titan);
        // Should outbid the 93% rival cleanly while staying below 98.5% cap.
        let bid_wei = AuctionModel::bid_wei_for_bps(ctx.gross_profit_wei, titan_bid.bid_bps);
        let share_of_surplus_bps = bid_wei * 10_000 / surplus;
        assert!(
            share_of_surplus_bps > 9_300 && share_of_surplus_bps <= 9_880,
            "expected epsilon outbid >9300 bps, got {share_of_surplus_bps} bps ({titan_bid:?})"
        );
    }

    #[test]
    fn builder_differential_shading_saves_margin_on_niche_builders() {
        let tracker = CompetitorTracker::new();
        let auction = AuctionModel::default();
        let bidder = AdversarialBidder { enable_jitter: false, ..AdversarialBidder::default() };
        let ctx = BidContext {
            block_number: 26_600_100,
            slot_elapsed_ms: 6_500,
            pool: address!("0x8ad599c3A0ff1De082011EFDDc58f1908eb6e6D8"),
            kind: OpportunityKind::TopOfBlock,
            gross_profit_wei: 50_000_000_000_000_000,
            gas_cost_wei: 1_000_000_000_000_000,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: 9_850,
        };
        let builders = [BuilderKind::Titan, BuilderKind::Quasar, BuilderKind::Bombora];
        let sched = bidder.builder_bid_schedule(&tracker, &auction, &ctx, &builders);
        assert_eq!(sched.count, 3);
        let titan = sched.bids[0].bid_bps;
        let quasar = sched.bids[1].bid_bps;
        let bombora = sched.bids[2].bid_bps;
        assert!(titan > quasar && quasar >= bombora, "expected Titan > Quasar >= Bombora, got {titan}/{quasar}/{bombora}");
        assert!(bombora >= 100);
    }

    #[test]
    fn slot_timing_escalates_and_folds_on_winners_curse() {
        let tracker = CompetitorTracker::new();
        let auction = AuctionModel::default();
        let bidder = AdversarialBidder { enable_jitter: false, ..AdversarialBidder::default() };
        let base_ctx = BidContext {
            block_number: 26_600_200,
            slot_elapsed_ms: 1_000,
            pool: address!("0x11b815efB8f581194ae79006d24E0d814B7697F6"),
            kind: OpportunityKind::TopOfBlock,
            gross_profit_wei: 200_000_000_000_000_000,
            gas_cost_wei: 2_000_000_000_000_000,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: 9_850,
        };
        let early = bidder.bid_for_builder(&tracker, &auction, &base_ctx, BuilderKind::Titan).bid_bps;
        let late = bidder
            .bid_for_builder(&tracker, &auction, &BidContext { slot_elapsed_ms: 11_500, ..base_ctx }, BuilderKind::Titan)
            .bid_bps;
        assert!(late > early, "late slot bid {late} must escalate above early slot bid {early}");

        // Anti-griefing fold: observed rival bids 99.5% of surplus -> fold (0 bps).
        let trap_ctx = BidContext {
            observed_rival_wei: (base_ctx.gross_profit_wei - base_ctx.gas_cost_wei) * 9_950 / 10_000,
            ..base_ctx
        };
        let folded = bidder.bid_for_builder(&tracker, &auction, &trap_ctx, BuilderKind::Titan);
        assert_eq!(folded.bid_bps, NO_PROFITABLE_BID_BPS);
    }

    #[test]
    fn censored_miss_raises_bid_and_censored_win_shades_down() {
        let mut tracker = CompetitorTracker::new();
        let pool = address!("0x4e68Ccd3E89f51C3074ca5072bbAC773960dFa36");
        let surplus = 20_000_000_000_000_000u128;
        let before = tracker.predict_rival(pool, OpportunityKind::TopOfBlock, surplus, BuilderKind::Titan, 100);
        // Miss at 90% on Titan pushes rival prediction up.
        for i in 0..4 {
            tracker.observe(&CompetitorObservation {
                block_number: 101 + i,
                pool,
                rival_addr: Address::ZERO,
                kind: OpportunityKind::TopOfBlock,
                builder: BuilderKind::Titan,
                surplus_wei: surplus,
                our_bid_wei: surplus * 9_000 / 10_000,
                rival_bid_wei: 0,
                built_by_our_builders: true,
                we_landed: false,
            });
        }
        let after_miss = tracker.predict_rival(pool, OpportunityKind::TopOfBlock, surplus, BuilderKind::Titan, 106);
        assert!(
            after_miss.expected_rival_bps > before.expected_rival_bps,
            "miss should push expected rival up: before={} after={}",
            before.expected_rival_bps,
            after_miss.expected_rival_bps
        );

        // Winning cheaply at 75% shades prediction back down.
        for i in 0..6 {
            tracker.observe(&CompetitorObservation {
                block_number: 110 + i,
                pool,
                rival_addr: Address::ZERO,
                kind: OpportunityKind::TopOfBlock,
                builder: BuilderKind::Titan,
                surplus_wei: surplus,
                our_bid_wei: surplus * 7_500 / 10_000,
                rival_bid_wei: 0,
                built_by_our_builders: true,
                we_landed: true,
            });
        }
        let after_win = tracker.predict_rival(pool, OpportunityKind::TopOfBlock, surplus, BuilderKind::Titan, 117);
        assert!(
            after_win.expected_rival_bps < after_miss.expected_rival_bps,
            "cheap wins should shade expected rival down: miss={} win={}",
            after_miss.expected_rival_bps,
            after_win.expected_rival_bps
        );
    }

    #[test]
    fn bids_up_to_9975_bps_with_5bps_margin_to_outbid_995_pct_rival() {
        let mut tracker = CompetitorTracker::new();
        let auction = AuctionModel::default();
        let bidder = AdversarialBidder::high_competition().with_min_margin_bps(5);
        let bidder = AdversarialBidder { enable_jitter: false, ..bidder };
        let pool = address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640");
        let rival = address!("0xDeaDbeefdEAdbeefdEadbEEFdeadbeEFdEaDbeeF");
        let gross = 1_000_000_000_000_000_000u128; // 1 ETH gross
        let rival_gas = 260_000u64;
        let our_gas = 180_000u64; // ~31% lower gas footprint
        let base_fee = 10_000_000_000u128;
        let rival_surplus = gross - (rival_gas as u128 * base_fee);
        let rival_coinbase = rival_surplus * 9_950 / 10_000; // 99.5% rival
        for i in 0..8u64 {
            tracker.observe_rival_trace(&RivalTraceObservation {
                block_number: 26_601_000 + i,
                pool,
                rival_addr: rival,
                kind: OpportunityKind::TopOfBlock,
                builder: BuilderKind::Titan,
                gross_profit_wei: gross,
                rival_gas_used: rival_gas,
                base_fee_wei: base_fee,
                priority_fee_paid_wei: 0,
                coinbase_transfer_wei: rival_coinbase,
                our_bid_wei: 0,
                built_by_our_builders: true,
                we_landed: false,
            });
        }
        let our_gas_cost = our_gas as u128 * base_fee;
        let ctx = BidContext {
            block_number: 26_601_010,
            slot_elapsed_ms: 10_500,
            pool,
            kind: OpportunityKind::TopOfBlock,
            gross_profit_wei: gross,
            gas_cost_wei: our_gas_cost,
            observed_rival_wei: rival_coinbase,
            min_bid_bps: 100,
            max_bid_bps: 9_975,
        };
        let bid = bidder.bid_for_builder(&tracker, &auction, &ctx, BuilderKind::Titan);
        let our_bid_wei = AuctionModel::bid_wei_for_bps(gross, bid.bid_bps);
        assert!(bid.bid_bps <= 9_975 && bid.bid_bps >= 9_930, "bid_bps={}", bid.bid_bps);
        assert!(our_bid_wei > rival_coinbase, "must outbid 99.5% rival: ours={our_bid_wei} rival={rival_coinbase}");
        assert!(our_bid_wei + our_gas_cost < gross, "must keep positive net profit");

        // Dynamic priority-fee vs coinbase split conserves total_bid_wei exactly.
        let split = bidder.optimize_payment_split(&tracker, pool, our_bid_wei, our_gas, base_fee, BuilderKind::Titan, false);
        assert_eq!(split.priority_fee_total_wei + split.coinbase_transfer_wei, our_bid_wei);
        assert!(split.coinbase_transfer_wei > split.priority_fee_total_wei * 10, "coinbase-dominant on Titan");
        let mb_split = bidder.optimize_payment_split(&tracker, pool, our_bid_wei, our_gas, base_fee, BuilderKind::MevBlocker, false);
        assert_eq!(mb_split.priority_fee_total_wei + mb_split.coinbase_transfer_wei, our_bid_wei);
        assert!(mb_split.priority_fee_total_wei > split.priority_fee_total_wei, "MEV-Blocker allocates higher priority share");
    }

    #[test]
    fn mev_share_small_backrun_bids_competitively_above_98pct_surplus() {
        let tracker = CompetitorTracker::new();
        let auction = AuctionModel::for_builders(&[BuilderKind::Flashbots]).with_rival_frac(0.92);
        let bidder = AdversarialBidder { min_profit_margin_bps: 8, ..AdversarialBidder::default() };
        let gross = 6_789_000_000_000_000u128; // 0.006789 ETH
        let gas_cost = 180_000_000_000_000u128; // 0.00018 ETH
        let surplus = gross - gas_cost;
        let ctx = BidContext {
            block_number: 26_644_284,
            slot_elapsed_ms: 1_200, // early in slot!
            pool: Address::repeat_byte(0x42),
            kind: OpportunityKind::MevShare,
            gross_profit_wei: gross,
            gas_cost_wei: gas_cost,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: 9_975,
        };
        let bid = bidder.bid_for_builder(&tracker, &auction, &ctx, BuilderKind::Flashbots);
        let bid_wei = AuctionModel::bid_wei_for_bps(gross, bid.bid_bps);
        let surplus_share_bps = (bid_wei * 10_000) / surplus;
        assert!(surplus_share_bps >= 9_800, "MEV-Share must bid >=98% of surplus, got {surplus_share_bps}bps (gross_bps={})", bid.bid_bps);
        assert!(bid_wei + gas_cost < gross, "must remain strictly net-positive");
    }

    #[test]
    fn mev_share_ignores_low_passive_tob_pool_ewma_and_bids_above_9850bps() {
        let mut tracker = CompetitorTracker::new();
        let auction = AuctionModel::for_builders(&[BuilderKind::Flashbots]).with_rival_frac(0.96);
        let bidder = AdversarialBidder { min_profit_margin_bps: 8, ..AdversarialBidder::default() };
        let pool = Address::repeat_byte(0x77);
        let rival = Address::repeat_byte(0x88);
        let surplus = 10_000_000_000_000_000u128; // 0.01 ETH
        // Feed 20 passive TopOfBlock observations at 92% on this pool (simulating 4,000 live ToB obs).
        for i in 0..20u64 {
            tracker.observe(&CompetitorObservation {
                block_number: 26_655_000 + i,
                pool,
                rival_addr: rival,
                kind: OpportunityKind::TopOfBlock,
                builder: BuilderKind::Titan,
                surplus_wei: surplus,
                our_bid_wei: 0,
                rival_bid_wei: surplus * 9_200 / 10_000,
                built_by_our_builders: true,
                we_landed: false,
            });
        }
        let gross = 3_530_000_000_000_000u128; // 0.00353 ETH
        let gas_cost = 180_000_000_000_000u128;
        let ctx = BidContext {
            block_number: 26_655_517,
            slot_elapsed_ms: 4_000,
            pool,
            kind: OpportunityKind::MevShare,
            gross_profit_wei: gross,
            gas_cost_wei: gas_cost,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: 9_975,
        };
        let bid = bidder.bid_for_builder(&tracker, &auction, &ctx, BuilderKind::Flashbots);
        let bid_wei = AuctionModel::bid_wei_for_bps(gross, bid.bid_bps);
        let surplus_share_bps = (bid_wei * 10_000) / (gross - gas_cost);
        assert!(surplus_share_bps >= 9_850, "MEV-Share must ignore low passive ToB EWMA and bid >=98.5% of surplus, got {surplus_share_bps}bps");
        assert!(bid_wei + gas_cost < gross, "must remain strictly net-positive");
    }
}
