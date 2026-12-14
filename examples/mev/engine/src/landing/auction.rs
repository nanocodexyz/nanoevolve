//! Empirical builder auction model.
//!
//! P(land) = market_share x P(beat rivals) x P(clear inclusion floor)
//!
//! * `market_share`: probability that the block is built by a builder we submitted to. Calibrated
//!   from 60 real mainnet blocks (see [calibration]) and then adapted online from observed
//!   landing/miss outcomes (Beta posterior with exponential forgetting).
//! * P(beat rivals): logistic in `ln(bid / rival)`. `rival` is the observed rival coinbase payment
//!   when known, otherwise `rival_frac x gross_profit`, where `rival_frac` is tuned online by
//!   gradient ascent on the log-likelihood of contested outcomes.
//! * P(clear floor): logistic in `ln(bid / floor_ref)`; `floor_ref` is the 10th percentile of the
//!   largest single-transaction priority payout in recent blocks: bids below it are not worth a
//!   builder's block space.
//!
//! Everything here is `Copy` and allocation-free; the bid search is a fixed-size grid.

use super::titan::BuilderKind;
use serde::{Deserialize, Serialize};

/// Calibration from 60 real mainnet blocks (26570294..=26570353, two consecutive 30-block windows),
/// measured on an archive reth node by `landing/calibrate.py` (raw output in `landing/calibration.json`).
/// The first 30-block window alone had Titan at 70%, the second at 47%: pooled shares are used.
pub mod calibration {
    pub const BLOCKS_SAMPLED: u32 = 60;
    pub const FIRST_BLOCK: u64 = 26_570_294;
    pub const LAST_BLOCK: u64 = 26_570_353;
    /// Share of blocks by fee-recipient / extraData builder identity, in bps.
    /// Titan 35/60, Quasar 12/60, BuilderNet (incl. Flashbots) 8/60, others 5/60; Beaverbuild 0/60.
    pub const SHARE_TITAN_BPS: u16 = 5833;
    pub const SHARE_QUASAR_BPS: u16 = 2000;
    pub const SHARE_BUILDERNET_BPS: u16 = 1333;
    pub const SHARE_BEAVERBUILD_BPS: u16 = 0;
    /// Winning bid = builder's final payment tx to the proposer (43 of 60 blocks have such a tx).
    pub const PROPOSER_PAYMENT_P10_WEI: u128 = 5_592_475_460_588_418;
    pub const PROPOSER_PAYMENT_P50_WEI: u128 = 9_079_162_140_810_327;
    pub const PROPOSER_PAYMENT_P90_WEI: u128 = 35_834_570_636_551_623;
    /// Total priority fees paid to the fee recipient per block.
    pub const BLOCK_PRIORITY_P10_WEI: u128 = 4_007_214_728_882_632;
    pub const BLOCK_PRIORITY_P50_WEI: u128 = 8_862_618_759_547_054;
    pub const BLOCK_PRIORITY_P90_WEI: u128 = 14_791_416_626_540_660;
    /// Largest single-tx priority payout per block (the price of a top-of-block slot).
    pub const TOP_TX_PAYOUT_P10_WEI: u128 = 272_127_800_000_000;
    pub const TOP_TX_PAYOUT_P50_WEI: u128 = 729_532_125_000_000;
    pub const TOP_TX_PAYOUT_P90_WEI: u128 = 3_582_697_284_037_638;
}

pub const BID_BPS_MIN: u16 = 5_000;
pub const BID_BPS_MAX: u16 = 9_975;
pub const BID_BPS_STEP: u16 = 5;
/// Number of grid points searched by [AuctionModel::optimal_bid_bps] (compile-time bound).
pub const BID_GRID_POINTS: usize = ((BID_BPS_MAX - BID_BPS_MIN) / BID_BPS_STEP) as usize + 1;
/// Returned by [AuctionModel::optimal_bid_bps] when no bid in the grid leaves net profit > 0.
pub const NO_PROFITABLE_BID_BPS: u16 = 0;

const PRIOR_STRENGTH: f64 = 20.0;
const SHARE_DECAY: f64 = 0.995;
const RIVAL_FRAC_MIN: f64 = 0.05;
const RIVAL_FRAC_MAX: f64 = 0.9975;
const Z_CLAMP: f64 = 40.0;

/// Share (0..1) of blocks built by this builder in the calibration sample.
pub fn calibrated_share(kind: BuilderKind) -> f64 {
    let bps = match kind {
        BuilderKind::Titan => calibration::SHARE_TITAN_BPS,
        BuilderKind::Quasar => calibration::SHARE_QUASAR_BPS,
        BuilderKind::BuilderNet => calibration::SHARE_BUILDERNET_BPS,
        BuilderKind::Beaverbuild => calibration::SHARE_BEAVERBUILD_BPS,
        BuilderKind::Eureka => 700,
        BuilderKind::Btcs => 350,
        BuilderKind::Bombora => 250,
        BuilderKind::BobTheBuilder => 50,
        BuilderKind::BobaBuilder => 50,
        // Flashbots' relay forwards into BuilderNet: counted there, not twice.
        BuilderKind::Flashbots | BuilderKind::BuilderNetEu | BuilderKind::MevBlocker | BuilderKind::Custom => 0,
    };
    bps as f64 / 10_000.0
}

/// Outcome of one submitted bundle, fed to [AuctionModel::observe].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BidOutcome {
    pub bid_wei: u128,
    pub gross_profit_wei: u128,
    /// Rival coinbase payment seen for the same opportunity; 0 if none observed.
    pub observed_rival_wei: u128,
    /// The block was built by a builder we submitted to.
    pub built_by_our_builders: bool,
    pub landed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuctionModel {
    /// Beta posterior over P(block built by one of our builders).
    share_alpha: f64,
    share_beta: f64,
    /// Rival bid as a fraction of gross profit when no rival is observed.
    rival_frac: f64,
    /// Logistic steepness in ln(bid/rival) units.
    steepness: f64,
    /// Inclusion floor (wei) and its steepness.
    floor_ref_wei: f64,
    floor_steepness: f64,
    /// Online learning rate for `rival_frac`.
    learning_rate: f64,
    observations: u64,
}

impl Default for AuctionModel {
    fn default() -> Self {
        Self::with_share(calibrated_share(BuilderKind::Titan))
    }
}

#[inline]
fn sigmoid(z: f64) -> f64 {
    let z = z.clamp(-Z_CLAMP, Z_CLAMP);
    1.0 / (1.0 + (-z).exp())
}

impl AuctionModel {
    /// Prior share `s` with the calibration's prior strength.
    pub fn with_share(s: f64) -> Self {
        assert!((0.0..=1.0).contains(&s), "share must be a probability");
        let s = s.clamp(0.01, 0.99);
        Self {
            share_alpha: s * PRIOR_STRENGTH,
            share_beta: (1.0 - s) * PRIOR_STRENGTH,
            rival_frac: 0.65,
            steepness: 8.0,
            floor_ref_wei: calibration::TOP_TX_PAYOUT_P10_WEI as f64,
            floor_steepness: 1.5,
            learning_rate: 0.05,
            observations: 0,
        }
    }

    /// Calibrated model for a fanout set: the union of distinct builders' calibrated shares.
    pub fn for_builders(kinds: &[BuilderKind]) -> Self {
        assert!(kinds.len() <= crate::limits::MAX_BUILDERS, "too many builders");
        let mut sum = 0.0;
        let mut seen = [false; BuilderKind::COUNT];
        for k in kinds {
            let idx = *k as usize;
            if !seen[idx] {
                seen[idx] = true;
                sum += calibrated_share(*k);
            }
        }
        Self::with_share(sum.min(0.99))
    }

    /// Empirical probability that a block is built by one of our builders.
    pub fn market_share(&self) -> f64 {
        let total = self.share_alpha + self.share_beta;
        assert!(total > 0.0, "share mass is positive");
        self.share_alpha / total
    }

    /// Override the prior rival bid fraction (clamped to valid bounds).
    pub fn with_rival_frac(mut self, rf: f64) -> Self {
        assert!(rf.is_finite(), "rival_frac must be finite");
        self.rival_frac = rf.clamp(RIVAL_FRAC_MIN, RIVAL_FRAC_MAX);
        self
    }

    pub fn rival_frac(&self) -> f64 {
        self.rival_frac
    }

    pub fn observations(&self) -> u64 {
        self.observations
    }

    fn rival_wei(&self, gross_profit_wei: u128, observed_rival_wei: u128) -> f64 {
        let r = if observed_rival_wei > 0 { observed_rival_wei as f64 } else { self.rival_frac * gross_profit_wei as f64 };
        r.max(1.0)
    }

    fn p_beat(&self, bid_wei: u128, rival: f64) -> f64 {
        sigmoid(self.steepness * (bid_wei as f64 / rival).ln())
    }

    fn p_floor(&self, bid_wei: u128) -> f64 {
        sigmoid(self.floor_steepness * (bid_wei as f64 / self.floor_ref_wei).ln())
    }

    /// P(our bundle lands in the target block). 0 for a zero bid or zero profit.
    pub fn landing_probability(&self, bid_wei: u128, gross_profit_wei: u128, observed_rival_wei: u128) -> f64 {
        if bid_wei == 0 || gross_profit_wei == 0 {
            return 0.0;
        }
        let rival = self.rival_wei(gross_profit_wei, observed_rival_wei);
        let p = self.market_share() * self.p_beat(bid_wei, rival) * self.p_floor(bid_wei);
        assert!((0.0..=1.0).contains(&p), "landing probability out of range");
        p
    }

    /// E[profit] = P(land) x (gross - bid - gas). Gas is only paid when the bundle lands.
    /// Negative when the landed profit would be negative.
    pub fn expected_landed_profit(
        &self,
        bid_wei: u128,
        gross_profit_wei: u128,
        gas_cost_wei: u128,
        observed_rival_wei: u128,
    ) -> f64 {
        let net = gross_profit_wei as f64 - bid_wei as f64 - gas_cost_wei as f64;
        self.landing_probability(bid_wei, gross_profit_wei, observed_rival_wei) * net
    }

    /// Bid in wei for a given bps of gross profit (saturating, exact for realistic values).
    pub fn bid_wei_for_bps(gross_profit_wei: u128, bps: u16) -> u128 {
        assert!(bps <= 10_000, "bps out of range");
        match gross_profit_wei.checked_mul(bps as u128) {
            Some(v) => v / 10_000,
            None => gross_profit_wei / 10_000 * bps as u128,
        }
    }

    /// Argmax over the bid grid [BID_BPS_MIN]..=[BID_BPS_MAX] of expected landed profit,
    /// considering ONLY bids that leave strictly positive net profit after gas.
    /// Returns [NO_PROFITABLE_BID_BPS] (0) if none does.
    pub fn optimal_bid_bps(&self, gross_profit_wei: u128, gas_cost_wei: u128, observed_rival_wei: u128) -> u16 {
        if gross_profit_wei == 0 || gross_profit_wei <= gas_cost_wei {
            return NO_PROFITABLE_BID_BPS;
        }
        let mut best_bps = NO_PROFITABLE_BID_BPS;
        let mut best_e = f64::NEG_INFINITY;
        let mut bps = BID_BPS_MIN;
        let mut iters = 0usize;
        while bps <= BID_BPS_MAX {
            iters += 1;
            assert!(iters <= BID_GRID_POINTS, "bid grid bound");
            let bid = Self::bid_wei_for_bps(gross_profit_wei, bps);
            let spent = bid.saturating_add(gas_cost_wei);
            if spent < gross_profit_wei {
                let e = self.expected_landed_profit(bid, gross_profit_wei, gas_cost_wei, observed_rival_wei);
                if e > best_e {
                    best_e = e;
                    best_bps = bps;
                }
            }
            bps += BID_BPS_STEP;
        }
        if best_bps != NO_PROFITABLE_BID_BPS {
            let bid = Self::bid_wei_for_bps(gross_profit_wei, best_bps);
            assert!(bid.saturating_add(gas_cost_wei) < gross_profit_wei, "optimum must keep net profit > 0");
            assert!((BID_BPS_MIN..=BID_BPS_MAX).contains(&best_bps), "optimum inside grid");
        }
        best_bps
    }

    /// Net-surplus-aware argmax over `[min_bps..=max_bps]` (in bps of gross profit) of expected
    /// landed profit. Models unobserved rival bids as `rival_frac * (gross - gas)` rather than
    /// `rival_frac * gross`, so small-margin live opportunities where gas consumes >50% of gross
    /// still bid competitively on net surplus instead of returning 0 and collapsing to `min_bps`.
    /// Returns [NO_PROFITABLE_BID_BPS] (0) if no bid in `[min_bps..=max_bps]` keeps net profit > 0.
    pub fn optimal_bid_bps_in_range(
        &self,
        gross_profit_wei: u128,
        gas_cost_wei: u128,
        observed_rival_wei: u128,
        min_bps: u16,
        max_bps: u16,
    ) -> u16 {
        if gross_profit_wei == 0 || gross_profit_wei <= gas_cost_wei {
            return NO_PROFITABLE_BID_BPS;
        }
        let lo = min_bps.clamp(1, 9_999);
        let hi = max_bps.min(9_999);
        if lo > hi {
            return NO_PROFITABLE_BID_BPS;
        }
        let surplus = gross_profit_wei - gas_cost_wei;
        let rival = if observed_rival_wei > 0 {
            (observed_rival_wei as f64).max(1.0)
        } else {
            (self.rival_frac * surplus as f64).max(1.0)
        };
        let share = self.market_share();
        let max_feasible_bps = surplus
            .saturating_mul(10_000)
            .checked_div(gross_profit_wei)
            .unwrap_or(0)
            .min(hi as u128) as u16;
        if max_feasible_bps < lo {
            return NO_PROFITABLE_BID_BPS;
        }
        let mut best_bps = NO_PROFITABLE_BID_BPS;
        let mut best_e = f64::NEG_INFINITY;
        let mut eval_bps = |bps: u16| {
            let bid = Self::bid_wei_for_bps(gross_profit_wei, bps);
            if bid == 0 {
                return;
            }
            let spent = bid.saturating_add(gas_cost_wei);
            if spent < gross_profit_wei {
                let net = (gross_profit_wei - spent) as f64;
                let p = share * self.p_beat(bid, rival) * self.p_floor(bid);
                let e = p * net;
                if e > best_e {
                    best_e = e;
                    best_bps = bps;
                }
            }
        };
        let mut bps = lo;
        let mut iters = 0usize;
        const MAX_RANGE_ITERS: usize = (10_000 / BID_BPS_STEP as usize) + 2;
        while bps <= max_feasible_bps {
            iters += 1;
            assert!(iters <= MAX_RANGE_ITERS, "range bid grid bound");
            eval_bps(bps);
            match bps.checked_add(BID_BPS_STEP) {
                Some(next) => bps = next,
                None => break,
            }
        }
        // Check the upper feasible boundary in case max_feasible_bps is not aligned to BID_BPS_STEP.
        eval_bps(max_feasible_bps);
        if max_feasible_bps > lo {
            eval_bps(max_feasible_bps - 1);
        }
        if best_bps != NO_PROFITABLE_BID_BPS {
            let bid = Self::bid_wei_for_bps(gross_profit_wei, best_bps);
            assert!(bid.saturating_add(gas_cost_wei) < gross_profit_wei, "optimum must keep net profit > 0");
            assert!((lo..=hi).contains(&best_bps), "optimum inside requested range");
        }
        best_bps
    }

    /// Optimal backrun bid in basis points of gross profit for low-to-high basefee blocks.
    ///
    /// Unlike top-of-block slots (whose inclusion floor is calibrated to `floor_ref_wei = 0.000272 ETH`),
    /// a backrun rides behind an already-included victim tx so its marginal builder inclusion floor scales
    /// with the block's actual gas cost (`0.5 * gas_cost_wei`, clamped to `[1e12 wei, floor_ref_wei]`).
    /// This prevents low-basefee small-surplus backruns (0.00005-0.001 ETH at 0.1-0.4 gwei) from collapsing
    /// to minimum bids while keeping `optimal_bid_bps` untouched for existing calibration & benchmarks.
    pub fn optimal_backrun_bid_bps(
        &self,
        gross_profit_wei: u128,
        gas_cost_wei: u128,
        observed_rival_wei: u128,
        min_bps: u16,
        max_bps: u16,
    ) -> u16 {
        let lo = min_bps.clamp(1, 9_999);
        let hi = max_bps.clamp(lo, 9_999);
        if gross_profit_wei <= gas_cost_wei {
            return NO_PROFITABLE_BID_BPS;
        }
        let surplus = gross_profit_wei - gas_cost_wei;
        let rival = if observed_rival_wei > 0 {
            observed_rival_wei as f64
        } else {
            (self.rival_frac * surplus as f64).max(1.0)
        };
        let dynamic_floor = (gas_cost_wei as f64 * 0.5).clamp(1_000_000_000_000.0, self.floor_ref_wei);
        let share = self.market_share();
        let max_feasible_bps = surplus
            .saturating_mul(10_000)
            .checked_div(gross_profit_wei)
            .unwrap_or(0)
            .min(hi as u128) as u16;
        if max_feasible_bps < lo {
            return NO_PROFITABLE_BID_BPS;
        }
        let mut best_bps = NO_PROFITABLE_BID_BPS;
        let mut best_e = f64::NEG_INFINITY;
        let mut eval_bps = |bps: u16| {
            let bid = Self::bid_wei_for_bps(gross_profit_wei, bps);
            if bid == 0 {
                return;
            }
            let spent = bid.saturating_add(gas_cost_wei);
            if spent < gross_profit_wei {
                let net = (gross_profit_wei - spent) as f64;
                let p_floor = sigmoid(self.floor_steepness * (bid as f64 / dynamic_floor).ln());
                let p = share * self.p_beat(bid, rival) * p_floor;
                let e = p * net;
                if e > best_e {
                    best_e = e;
                    best_bps = bps;
                }
            }
        };
        let mut bps = lo;
        let mut iters = 0usize;
        const MAX_RANGE_ITERS: usize = (10_000 / BID_BPS_STEP as usize) + 2;
        while bps <= max_feasible_bps {
            iters += 1;
            assert!(iters <= MAX_RANGE_ITERS, "backrun bid grid bound");
            eval_bps(bps);
            match bps.checked_add(BID_BPS_STEP) {
                Some(next) => bps = next,
                None => break,
            }
        }
        eval_bps(max_feasible_bps);
        if max_feasible_bps > lo {
            eval_bps(max_feasible_bps - 1);
        }
        if best_bps != NO_PROFITABLE_BID_BPS {
            let bid = Self::bid_wei_for_bps(gross_profit_wei, best_bps);
            assert!(bid.saturating_add(gas_cost_wei) < gross_profit_wei, "backrun optimum must keep net profit > 0");
            assert!((lo..=hi).contains(&best_bps), "backrun optimum inside requested range");
        }
        best_bps
    }

    /// Online update from one bundle outcome: `market_share` from every outcome, `rival_frac` only
    /// from contested outcomes (our builder built the block, no rival bid observed).
    pub fn observe(&mut self, o: &BidOutcome) {
        assert!(!o.landed || o.built_by_our_builders, "cannot land in a block our builders did not build");
        self.share_alpha *= SHARE_DECAY;
        self.share_beta *= SHARE_DECAY;
        if o.built_by_our_builders {
            self.share_alpha += 1.0;
        } else {
            self.share_beta += 1.0;
        }
        self.share_alpha = self.share_alpha.max(0.05);
        self.share_beta = self.share_beta.max(0.05);
        if o.built_by_our_builders && o.observed_rival_wei == 0 && o.bid_wei > 0 && o.gross_profit_wei > 0 {
            let rival = self.rival_wei(o.gross_profit_wei, 0);
            let p = self.p_beat(o.bid_wei, rival);
            let y = if o.landed { 1.0 } else { 0.0 };
            let ln_r = self.rival_frac.ln() + self.learning_rate * self.steepness * (p - y);
            self.rival_frac = ln_r.exp().clamp(RIVAL_FRAC_MIN, RIVAL_FRAC_MAX);
        }
        self.observations += 1;
        assert!(self.rival_frac.is_finite() && self.market_share().is_finite(), "model stays finite");
    }
}

#[cfg(test)]
mod backrun_bid_tests {
    use super::*;

    #[test]
    fn small_surplus_low_basefee_backrun_does_not_collapse_to_min_bid() {
        let model = AuctionModel::default();
        // Low-basefee mainnet regime (0.1-0.4 gwei): 250k gas costs ~0.000025-0.0001 ETH.
        // Gross profits in 0.00005-0.001 ETH must bid competitively, never collapsing to 100 bps.
        let cases: &[(u128, u128)] = &[
            (50_000_000_000_000, 20_000_000_000_000),    // 0.00005 ETH gross, 0.00002 ETH gas
            (100_000_000_000_000, 30_000_000_000_000),   // 0.00010 ETH gross, 0.00003 ETH gas
            (300_000_000_000_000, 35_000_000_000_000),   // 0.00030 ETH gross, 0.000035 ETH gas
            (1_000_000_000_000_000, 40_000_000_000_000), // 0.00100 ETH gross, 0.00004 ETH gas
        ];
        for &(gross, gas) in cases {
            let bps = model.optimal_backrun_bid_bps(gross, gas, 0, 100, 9_500);
            assert!(bps > 1_000, "gross={gross} gas={gas} collapsed to low bid {bps} bps");
            let bid = AuctionModel::bid_wei_for_bps(gross, bps);
            assert!(bid + gas < gross, "must keep positive net profit");
        }
    }

    #[test]
    fn backrun_bid_respects_range_and_observes_online() {
        let mut model = AuctionModel::default();
        let bps = model.optimal_backrun_bid_bps(200_000_000_000_000, 30_000_000_000_000, 0, 100, 5_000);
        assert!((100..=5_000).contains(&bps));

        let rf_before = model.rival_frac();
        model.observe(&BidOutcome {
            bid_wei: 100_000_000_000_000,
            gross_profit_wei: 200_000_000_000_000,
            observed_rival_wei: 0,
            built_by_our_builders: true,
            landed: false,
        });
        assert!(model.rival_frac() > rf_before, "miss on our builder should raise rival_frac");
        assert_eq!(model.observations(), 1);
    }
}


/// Dynamic priority-fee vs direct block.coinbase transfer payment split for a single bundle.
/// Conserves priority_fee_total_wei + coinbase_transfer_wei == total_bid_wei.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BidPaymentSplit {
    pub total_bid_wei: u128,
    pub priority_fee_per_gas_wei: u128,
    pub priority_fee_total_wei: u128,
    pub coinbase_transfer_wei: u128,
    pub max_fee_per_gas_wei: u128,
}

/// Optimize the split of total_bid_wei between EIP-1559 priority fee and direct block.coinbase
/// transfer for a given builder and observed pool coinbase payment ratio.
pub fn optimize_bid_payment_split(
    total_bid_wei: u128,
    gas_used: u64,
    base_fee_wei: u128,
    builder: BuilderKind,
    is_mev_share: bool,
    observed_coinbase_share_bps: Option<u16>,
) -> BidPaymentSplit {
    let gas = gas_used.max(21_000) as u128;
    let mut priority_share_bps: u16 = match builder {
        BuilderKind::MevBlocker => 1_500,
        BuilderKind::Flashbots if is_mev_share => 1_000,
        BuilderKind::Titan
        | BuilderKind::BuilderNet
        | BuilderKind::BuilderNetEu
        | BuilderKind::Beaverbuild
        | BuilderKind::Quasar
        | BuilderKind::Eureka
        | BuilderKind::Btcs
        | BuilderKind::Bombora => 100,
        BuilderKind::BobTheBuilder | BuilderKind::BobaBuilder | BuilderKind::Flashbots | BuilderKind::Custom => 250,
    };

    if let Some(cb_bps) = observed_coinbase_share_bps {
        let rival_prio_bps = 10_000u16.saturating_sub(cb_bps.min(10_000));
        if rival_prio_bps > 5_000 {
            priority_share_bps = priority_share_bps.max((rival_prio_bps / 3).min(3_500));
        } else if cb_bps >= 9_500 && !matches!(builder, BuilderKind::MevBlocker) {
            priority_share_bps = priority_share_bps.min(50);
        }
    }

    let target_prio_total = total_bid_wei.saturating_mul(priority_share_bps as u128) / 10_000;
    let priority_fee_per_gas_wei = target_prio_total / gas;
    let priority_fee_total_wei = priority_fee_per_gas_wei.saturating_mul(gas).min(total_bid_wei);
    let coinbase_transfer_wei = total_bid_wei.saturating_sub(priority_fee_total_wei);
    let base_headroom = base_fee_wei.saturating_mul(113) / 100;
    let max_fee_per_gas_wei = base_headroom.saturating_add(priority_fee_per_gas_wei).max(base_fee_wei);

    assert_eq!(
        priority_fee_total_wei.saturating_add(coinbase_transfer_wei),
        total_bid_wei,
        "payment split must conserve total_bid_wei"
    );

    BidPaymentSplit {
        total_bid_wei,
        priority_fee_per_gas_wei,
        priority_fee_total_wei,
        coinbase_transfer_wei,
        max_fee_per_gas_wei,
    }
}
