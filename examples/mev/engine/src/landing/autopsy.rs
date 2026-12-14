//! Automated post-block Competitor Autopsy Engine.
//!
//! Given a missed bundle specification and the canonical landed block's receipts/traces,
//! identifies the winning rival transaction, computes exact rival economics (gross profit,
//! direct coinbase ETH transfer, priority fee, gas used, venues touched), classifies the
//! root cause of the miss, and feeds calibrated coinbase-ETH trace observations back into
//! [CompetitorTracker] so future bids adapt immediately.
//!
//! TigerStyle: bounded loops, saturating arithmetic, zero panics on adversarial inputs.

use super::competitor::{CompetitorTracker, OpportunityKind, RivalTraceObservation};
use super::live_loop::identify_block_builder;
use super::titan::BuilderKind;
use crate::limits::MAX_BLOCK_TXS;
use crate::types::VenueKind;
use alloy_primitives::{Address, B256};

/// Maximum pools inspected per trace/bundle during autopsy matching.
pub const MAX_AUTOPSY_POOLS: usize = 16;

/// Root cause classification for a missed bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MissRootCause {
    /// Rival extracted materially higher gross profit or used superior venues/routing.
    RouteGap,
    /// Rival achieved similar gross profit with meaningfully lower gas footprint.
    GasGap,
    /// Earlier state mutation shifted pools (or victim did not land) before our execution.
    StateShift,
    /// Same/comparable route & gas, but rival paid more total ETH to the builder.
    BidGap,
    /// Rival sandwiched the victim tx or injected JIT liquidity around the swap.
    SandwichJit,
}

/// Trace/receipt summary for one transaction that landed in the canonical block.
#[derive(Clone, Debug)]
pub struct LandedTxTrace {
    pub tx_hash: B256,
    pub tx_index: u32,
    pub from: Address,
    pub to: Address,
    pub gas_used: u64,
    pub effective_gas_price_wei: u128,
    /// Direct ETH transferred to block.coinbase during internal execution.
    pub coinbase_transfer_wei: u128,
    /// Estimated gross MEV profit extracted by this transaction (in wei), if known.
    pub gross_profit_wei: u128,
    pub touched_pools: Vec<Address>,
    pub venues: Vec<VenueKind>,
    pub is_sandwich_frontrun: bool,
    pub is_sandwich_backrun: bool,
    pub is_jit_mint_or_burn: bool,
}

impl LandedTxTrace {
    /// Priority fee paid to the block builder (gas_used * (effective_gas_price - base_fee)).
    #[inline]
    pub fn priority_fee_wei(&self, base_fee_wei: u128) -> u128 {
        let tip_per_gas = self.effective_gas_price_wei.saturating_sub(base_fee_wei);
        (self.gas_used as u128).saturating_mul(tip_per_gas)
    }

    /// Total ETH paid to the block builder: priority fee + direct coinbase transfer.
    #[inline]
    pub fn total_builder_payment_wei(&self, base_fee_wei: u128) -> u128 {
        self.priority_fee_wei(base_fee_wei).saturating_add(self.coinbase_transfer_wei)
    }

    /// Base-fee gas burn (not paid to builder).
    #[inline]
    pub fn base_gas_cost_wei(&self, base_fee_wei: u128) -> u128 {
        (self.gas_used as u128).saturating_mul(base_fee_wei)
    }
}

/// Canonical landed block snapshot supplied to [CompetitorAutopsyEngine].
#[derive(Clone, Debug)]
pub struct LandedBlockSnapshot {
    pub block_number: u64,
    pub miner: Address,
    pub extra_data: Vec<u8>,
    pub base_fee_wei: u128,
    pub txs: Vec<LandedTxTrace>,
}

/// Our missed bundle's economics and target pools for post-block autopsy.
#[derive(Clone, Debug)]
pub struct MissedBundleSpec {
    pub bundle_id: u64,
    pub target_block: u64,
    pub opp_kind: OpportunityKind,
    pub primary_pool: Address,
    pub touched_pools: Vec<Address>,
    pub our_gross_wei: u128,
    pub our_gas_used: u64,
    pub our_bid_wei: u128,
    pub our_venues: Vec<VenueKind>,
    pub base_fee_wei: u128,
    /// Victim tx hash for backrun/MEV-Share/oracle-liq bundles, if any.
    pub victim_tx_hash: Option<B256>,
    /// Builders to which we submitted this bundle.
    pub submitted_builders: Vec<BuilderKind>,
}

/// Exact economics extracted for the winning rival transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinningRivalProfile {
    pub tx_hash: B256,
    pub tx_index: u32,
    pub rival_addr: Address,
    pub gas_used: u64,
    pub gross_profit_wei: u128,
    pub priority_fee_wei: u128,
    pub coinbase_transfer_wei: u128,
    pub total_builder_payment_wei: u128,
    pub rival_net_surplus_wei: u128,
    pub rival_bid_bps: u16,
    pub venues: Vec<VenueKind>,
}

/// Complete post-block autopsy report for one missed bundle.
#[derive(Clone, Debug)]
pub struct AutopsyReport {
    pub bundle_id: u64,
    pub block_number: u64,
    pub winning_builder: BuilderKind,
    pub built_by_our_builders: bool,
    pub root_cause: MissRootCause,
    pub winner: Option<WinningRivalProfile>,
    /// Positive if rival paid more than us; negative if we bid more than rival.
    pub bid_gap_wei: i128,
    /// Positive if our gas was higher than rival's (gas disadvantage).
    pub gas_gap: i64,
    /// True if a calibrated coinbase observation was fed back into [CompetitorTracker].
    pub fed_to_tracker: bool,
}

/// Aggregate autopsy telemetry across analyzed misses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutopsyStats {
    pub total_analyzed: u64,
    pub route_gaps: u64,
    pub gas_gaps: u64,
    pub state_shifts: u64,
    pub bid_gaps: u64,
    pub sandwich_jits: u64,
    pub calibrated_observations_fed: u64,
    pub unreached_builder_misses: u64,
}

/// Automated post-block competitor autopsy engine.
#[derive(Clone, Debug, Default)]
pub struct CompetitorAutopsyEngine {
    stats: AutopsyStats,
}

impl CompetitorAutopsyEngine {
    pub fn new() -> Self {
        Self { stats: AutopsyStats::default() }
    }

    pub fn stats(&self) -> AutopsyStats {
        self.stats
    }

    /// Analyze a missed bundle against the canonical block's traces/receipts and feed calibrated
    /// coinbase-ETH observations back into [CompetitorTracker].
    pub fn analyze_miss(
        &mut self,
        missed: &MissedBundleSpec,
        block: &LandedBlockSnapshot,
        tracker: &mut CompetitorTracker,
    ) -> AutopsyReport {
        let winning_builder =
            identify_block_builder(block.miner, &block.extra_data).unwrap_or(BuilderKind::Custom);
        let built_by_our_builders = missed.submitted_builders.contains(&winning_builder)
            || (winning_builder == BuilderKind::BuilderNet
                && missed.submitted_builders.contains(&BuilderKind::BuilderNetEu))
            || (winning_builder == BuilderKind::BuilderNetEu
                && missed.submitted_builders.contains(&BuilderKind::BuilderNet));

        let base_fee = if block.base_fee_wei > 0 { block.base_fee_wei } else { missed.base_fee_wei };
        let tx_slice = &block.txs[..block.txs.len().min(MAX_BLOCK_TXS)];

        // Locate victim transaction index if this was a backrun / oracle-liq bundle.
        let victim_idx: Option<u32> = missed
            .victim_tx_hash
            .and_then(|vh| tx_slice.iter().find(|t| t.tx_hash == vh).map(|t| t.tx_index));

        // 1. Check for sandwich / JIT around our victim or pools.
        let mut sandwich_or_jit_tx: Option<&LandedTxTrace> = None;
        let mut best_rival: Option<&LandedTxTrace> = None;
        let mut best_rival_pay: u128 = 0;
        let mut earlier_state_shifter: Option<&LandedTxTrace> = None;

        for tx in tx_slice {
            if missed.victim_tx_hash == Some(tx.tx_hash) {
                continue;
            }
            if !pools_overlap(missed, &tx.touched_pools) {
                continue;
            }
            let pay = tx.total_builder_payment_wei(base_fee);

            // Detect sandwich frontrun/backrun or JIT mint/burn targeting the victim/pool.
            if tx.is_sandwich_frontrun || tx.is_sandwich_backrun || tx.is_jit_mint_or_burn {
                let near_victim = match victim_idx {
                    Some(vi) => tx.tx_index.abs_diff(vi) <= 3,
                    None => true,
                };
                if near_victim {
                    match sandwich_or_jit_tx {
                        None => sandwich_or_jit_tx = Some(tx),
                        Some(prev) if pay > prev.total_builder_payment_wei(base_fee) => {
                            sandwich_or_jit_tx = Some(tx);
                        }
                        _ => {}
                    }
                    continue;
                }
            }

            // If we have a victim tx, transactions strictly BEFORE the victim are state shifters,
            // while transactions right after the victim (or any pool-overlapping MEV tx for TOB)
            // are direct competitors.
            if let Some(vi) = victim_idx {
                if tx.tx_index < vi {
                    if earlier_state_shifter.is_none() {
                        earlier_state_shifter = Some(tx);
                    }
                    continue;
                }
            }

            // Track the highest builder-paying rival tx touching our pools.
            if pay > best_rival_pay || (best_rival.is_none() && tx.gross_profit_wei > 0) {
                best_rival_pay = pay;
                best_rival = Some(tx);
            }
        }

        // Build winning rival profile (if any rival or sandwich/JIT tx was found).
        let winning_tx = if sandwich_or_jit_tx.is_some() && best_rival.is_none() {
            sandwich_or_jit_tx
        } else if let Some(sj) = sandwich_or_jit_tx {
            // If sandwich/JIT occurred directly around our victim, classify as SandwichJit.
            if victim_idx.is_some() || sj.total_builder_payment_wei(base_fee) >= best_rival_pay {
                Some(sj)
            } else {
                best_rival
            }
        } else {
            best_rival
        };

        let winner_profile = winning_tx.map(|tx| build_rival_profile(tx, base_fee));

        // 2. Classify root cause.
        let root_cause = if let Some(sj) = sandwich_or_jit_tx
            && winning_tx.is_some_and(|w| w.tx_hash == sj.tx_hash)
        {
            MissRootCause::SandwichJit
        } else if missed.victim_tx_hash.is_some() && victim_idx.is_none() {
            // Victim transaction never landed in this block -> state shift / unlanded victim.
            MissRootCause::StateShift
        } else if let Some(ref wp) = winner_profile {
            let rival_has_extra_venue = wp.venues.iter().any(|v| !missed.our_venues.contains(v));
            let rival_gross_higher =
                wp.gross_profit_wei > missed.our_gross_wei.saturating_mul(102) / 100;
            let rival_gas_lower =
                wp.gas_used > 0 && wp.gas_used < missed.our_gas_used.saturating_mul(92) / 100;

            if rival_gross_higher || (rival_has_extra_venue && wp.gross_profit_wei > missed.our_gross_wei) {
                MissRootCause::RouteGap
            } else if rival_gas_lower
                && wp.total_builder_payment_wei > missed.our_bid_wei
                && wp.gross_profit_wei <= missed.our_gross_wei.saturating_mul(102) / 100
            {
                // Rival had comparable gross but meaningfully lower gas, enabling a higher net bid.
                let our_base_gas = (missed.our_gas_used as u128).saturating_mul(base_fee);
                let rival_base_gas = (wp.gas_used as u128).saturating_mul(base_fee);
                let gas_saving = our_base_gas.saturating_sub(rival_base_gas);
                let bid_diff = wp.total_builder_payment_wei.saturating_sub(missed.our_bid_wei);
                if gas_saving.saturating_mul(2) >= bid_diff {
                    MissRootCause::GasGap
                } else {
                    MissRootCause::BidGap
                }
            } else if wp.total_builder_payment_wei > missed.our_bid_wei {
                MissRootCause::BidGap
            } else if earlier_state_shifter.is_some() {
                MissRootCause::StateShift
            } else {
                // Our bid was >= rival's or rival had 0 payment: non-competitive state shift or ordering.
                MissRootCause::StateShift
            }
        } else {
            // No direct MEV rival found on overlapping pools -> state shift / pool mutated earlier.
            MissRootCause::StateShift
        };

        // 3. Update telemetry counts.
        self.stats.total_analyzed = self.stats.total_analyzed.saturating_add(1);
        if !built_by_our_builders {
            self.stats.unreached_builder_misses = self.stats.unreached_builder_misses.saturating_add(1);
        }
        match root_cause {
            MissRootCause::RouteGap => self.stats.route_gaps = self.stats.route_gaps.saturating_add(1),
            MissRootCause::GasGap => self.stats.gas_gaps = self.stats.gas_gaps.saturating_add(1),
            MissRootCause::StateShift => self.stats.state_shifts = self.stats.state_shifts.saturating_add(1),
            MissRootCause::BidGap => self.stats.bid_gaps = self.stats.bid_gaps.saturating_add(1),
            MissRootCause::SandwichJit => self.stats.sandwich_jits = self.stats.sandwich_jits.saturating_add(1),
        }

        // 4. Feed calibrated coinbase-ETH trace observation back into CompetitorTracker.
        // Do NOT pollute tracker with sandwich/JIT or pure state-shift non-rivals!
        let mut fed_to_tracker = false;
        if let Some(ref wp) = winner_profile
            && !matches!(root_cause, MissRootCause::SandwichJit | MissRootCause::StateShift)
            && wp.total_builder_payment_wei > 0
        {
            let rival_gross = if wp.gross_profit_wei > 0 {
                wp.gross_profit_wei
            } else {
                missed.our_gross_wei.max(wp.total_builder_payment_wei.saturating_add(
                    (wp.gas_used as u128).saturating_mul(base_fee),
                ))
            };
            let obs = RivalTraceObservation {
                block_number: block.block_number,
                pool: missed.primary_pool,
                rival_addr: wp.rival_addr,
                kind: missed.opp_kind,
                builder: winning_builder,
                gross_profit_wei: rival_gross,
                rival_gas_used: wp.gas_used,
                base_fee_wei: base_fee,
                priority_fee_paid_wei: wp.priority_fee_wei,
                coinbase_transfer_wei: wp.coinbase_transfer_wei,
                our_bid_wei: missed.our_bid_wei,
                built_by_our_builders,
                we_landed: false,
            };
            tracker.observe_rival_trace(&obs);
            fed_to_tracker = true;
            self.stats.calibrated_observations_fed =
                self.stats.calibrated_observations_fed.saturating_add(1);
        }

        let bid_gap_wei = match &winner_profile {
            Some(wp) => (wp.total_builder_payment_wei as i128).saturating_sub(missed.our_bid_wei as i128),
            None => 0,
        };
        let gas_gap = match &winner_profile {
            Some(wp) => (missed.our_gas_used as i64).saturating_sub(wp.gas_used as i64),
            None => 0,
        };

        AutopsyReport {
            bundle_id: missed.bundle_id,
            block_number: block.block_number,
            winning_builder,
            built_by_our_builders,
            root_cause,
            winner: winner_profile,
            bid_gap_wei,
            gas_gap,
            fed_to_tracker,
        }
    }
}

fn pools_overlap(missed: &MissedBundleSpec, tx_pools: &[Address]) -> bool {
    if tx_pools.is_empty() {
        return false;
    }
    for &tp in tx_pools.iter().take(MAX_AUTOPSY_POOLS) {
        if tp == Address::ZERO {
            continue;
        }
        if tp == missed.primary_pool {
            return true;
        }
        for &mp in missed.touched_pools.iter().take(MAX_AUTOPSY_POOLS) {
            if mp == tp {
                return true;
            }
        }
    }
    false
}

fn build_rival_profile(tx: &LandedTxTrace, base_fee_wei: u128) -> WinningRivalProfile {
    let priority_fee_wei = tx.priority_fee_wei(base_fee_wei);
    let total_builder_payment_wei = priority_fee_wei.saturating_add(tx.coinbase_transfer_wei);
    let base_gas = tx.base_gas_cost_wei(base_fee_wei);
    let rival_net_surplus_wei = tx.gross_profit_wei.saturating_sub(base_gas);
    let denom = rival_net_surplus_wei.max(total_builder_payment_wei).max(1);
    let rival_bid_bps = total_builder_payment_wei
        .saturating_mul(10_000)
        .checked_div(denom)
        .unwrap_or(0)
        .min(10_000) as u16;
    let rival_addr = if tx.to != Address::ZERO { tx.to } else { tx.from };
    WinningRivalProfile {
        tx_hash: tx.tx_hash,
        tx_index: tx.tx_index,
        rival_addr,
        gas_used: tx.gas_used,
        gross_profit_wei: tx.gross_profit_wei,
        priority_fee_wei,
        coinbase_transfer_wei: tx.coinbase_transfer_wei,
        total_builder_payment_wei,
        rival_net_surplus_wei,
        rival_bid_bps,
        venues: tx.venues.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    const ETH: u128 = 1_000_000_000_000_000_000;
    const GWEI: u128 = 1_000_000_000;

    fn base_missed(pool: Address) -> MissedBundleSpec {
        MissedBundleSpec {
            bundle_id: 42,
            target_block: 26_600_500,
            opp_kind: OpportunityKind::TopOfBlock,
            primary_pool: pool,
            touched_pools: vec![pool],
            our_gross_wei: ETH / 20, // 0.05 ETH
            our_gas_used: 200_000,
            our_bid_wei: 42_000_000_000_000_000, // 0.042 ETH
            our_venues: vec![VenueKind::UniV3, VenueKind::UniV2],
            base_fee_wei: 10 * GWEI,
            victim_tx_hash: None,
            submitted_builders: vec![BuilderKind::Titan, BuilderKind::BuilderNet, BuilderKind::Quasar],
        }
    }

    fn titan_block(txs: Vec<LandedTxTrace>) -> LandedBlockSnapshot {
        LandedBlockSnapshot {
            block_number: 26_600_500,
            miner: address!("0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97"),
            extra_data: b"Titan Builder".to_vec(),
            base_fee_wei: 10 * GWEI,
            txs,
        }
    }

    #[test]
    fn classifies_bid_gap_and_feeds_calibrated_coinbase_observation() {
        let mut engine = CompetitorAutopsyEngine::new();
        let mut tracker = CompetitorTracker::new();
        let pool = address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640");
        let rival = address!("0xDeaDbeefdEAdbeefdEadbEEFdeadbeEFdEaDbeeF");
        let missed = base_missed(pool);
        let before = tracker.predict_rival(pool, OpportunityKind::TopOfBlock, ETH / 20, BuilderKind::Titan, 26_600_500);

        let block = titan_block(vec![LandedTxTrace {
            tx_hash: B256::repeat_byte(0x11),
            tx_index: 0,
            from: address!("0x1111111111111111111111111111111111111111"),
            to: rival,
            gas_used: 198_000,
            effective_gas_price_wei: 15 * GWEI, // 5 gwei priority = 0.00099 ETH
            coinbase_transfer_wei: 46_000_000_000_000_000, // 0.046 ETH coinbase transfer
            gross_profit_wei: ETH / 20,
            touched_pools: vec![pool],
            venues: vec![VenueKind::UniV3, VenueKind::UniV2],
            is_sandwich_frontrun: false,
            is_sandwich_backrun: false,
            is_jit_mint_or_burn: false,
        }]);

        let report = engine.analyze_miss(&missed, &block, &mut tracker);
        assert_eq!(report.root_cause, MissRootCause::BidGap);
        assert!(report.fed_to_tracker);
        assert!(report.built_by_our_builders);
        assert!(report.bid_gap_wei > 0);
        let wp = report.winner.expect("rival identified");
        assert_eq!(wp.coinbase_transfer_wei, 46_000_000_000_000_000);
        assert_eq!(wp.priority_fee_wei, 198_000 * 5 * GWEI);
        assert_eq!(wp.total_builder_payment_wei, 46_000_000_000_000_000 + 198_000 * 5 * GWEI);
        assert_eq!(engine.stats().bid_gaps, 1);
        assert_eq!(engine.stats().calibrated_observations_fed, 1);

        let after = tracker.predict_rival(pool, OpportunityKind::TopOfBlock, ETH / 20, BuilderKind::Titan, 26_600_501);
        assert!(after.expected_rival_bps > before.expected_rival_bps, "autopsy feedback must raise rival prediction");
    }

    #[test]
    fn classifies_route_gap_gas_gap_state_shift_and_sandwich_jit() {
        let mut engine = CompetitorAutopsyEngine::new();
        let mut tracker = CompetitorTracker::new();
        let pool = address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640");
        let rival = address!("0x2222222222222222222222222222222222222222");

        // 1. RouteGap: rival extracted 0.08 ETH vs our 0.05 ETH using CurveStable we didn't have.
        let r_route = engine.analyze_miss(
            &base_missed(pool),
            &titan_block(vec![LandedTxTrace {
                tx_hash: B256::repeat_byte(0x21),
                tx_index: 0,
                from: rival,
                to: rival,
                gas_used: 210_000,
                effective_gas_price_wei: 10 * GWEI,
                coinbase_transfer_wei: 72_000_000_000_000_000,
                gross_profit_wei: 80_000_000_000_000_000,
                touched_pools: vec![pool],
                venues: vec![VenueKind::UniV3, VenueKind::CurveStable],
                is_sandwich_frontrun: false,
                is_sandwich_backrun: false,
                is_jit_mint_or_burn: false,
            }]),
            &mut tracker,
        );
        assert_eq!(r_route.root_cause, MissRootCause::RouteGap);

        // 2. GasGap: rival extracted same gross with 35% less gas (130k vs 200k), saving 0.0007 ETH
        //    in base gas and outbidding us by 0.0005 ETH.
        let mut missed_gas = base_missed(pool);
        missed_gas.our_bid_wei = 47_500_000_000_000_000;
        let r_gas = engine.analyze_miss(
            &missed_gas,
            &titan_block(vec![LandedTxTrace {
                tx_hash: B256::repeat_byte(0x22),
                tx_index: 0,
                from: rival,
                to: rival,
                gas_used: 130_000,
                effective_gas_price_wei: 10 * GWEI,
                coinbase_transfer_wei: 48_000_000_000_000_000,
                gross_profit_wei: ETH / 20,
                touched_pools: vec![pool],
                venues: vec![VenueKind::UniV3, VenueKind::UniV2],
                is_sandwich_frontrun: false,
                is_sandwich_backrun: false,
                is_jit_mint_or_burn: false,
            }]),
            &mut tracker,
        );
        assert_eq!(r_gas.root_cause, MissRootCause::GasGap);
        assert_eq!(r_gas.gas_gap, 70_000);

        // 3. SandwichJit: rival sandwiched our victim tx -> must NOT feed tracker!
        let mut missed_sw = base_missed(pool);
        missed_sw.opp_kind = OpportunityKind::MempoolBackrun;
        missed_sw.victim_tx_hash = Some(B256::repeat_byte(0xAA));
        let obs_before = tracker.total_observations();
        let r_sj = engine.analyze_miss(
            &missed_sw,
            &titan_block(vec![
                LandedTxTrace {
                    tx_hash: B256::repeat_byte(0x31),
                    tx_index: 1,
                    from: rival,
                    to: rival,
                    gas_used: 150_000,
                    effective_gas_price_wei: 10 * GWEI,
                    coinbase_transfer_wei: 49_000_000_000_000_000,
                    gross_profit_wei: 60_000_000_000_000_000,
                    touched_pools: vec![pool],
                    venues: vec![VenueKind::UniV3],
                    is_sandwich_frontrun: true,
                    is_sandwich_backrun: false,
                    is_jit_mint_or_burn: false,
                },
                LandedTxTrace {
                    tx_hash: B256::repeat_byte(0xAA),
                    tx_index: 2,
                    from: address!("0x3333333333333333333333333333333333333333"),
                    to: pool,
                    gas_used: 180_000,
                    effective_gas_price_wei: 12 * GWEI,
                    coinbase_transfer_wei: 0,
                    gross_profit_wei: 0,
                    touched_pools: vec![pool],
                    venues: vec![VenueKind::UniV3],
                    is_sandwich_frontrun: false,
                    is_sandwich_backrun: false,
                    is_jit_mint_or_burn: false,
                },
            ]),
            &mut tracker,
        );
        assert_eq!(r_sj.root_cause, MissRootCause::SandwichJit);
        assert!(!r_sj.fed_to_tracker);
        assert_eq!(tracker.total_observations(), obs_before);

        // 4. StateShift: victim tx never landed in the block.
        let r_ss = engine.analyze_miss(&missed_sw, &titan_block(vec![]), &mut tracker);
        assert_eq!(r_ss.root_cause, MissRootCause::StateShift);
        assert!(!r_ss.fed_to_tracker);

        assert_eq!(engine.stats().route_gaps, 1);
        assert_eq!(engine.stats().gas_gaps, 1);
        assert_eq!(engine.stats().sandwich_jits, 1);
        assert_eq!(engine.stats().state_shifts, 1);
    }
}
