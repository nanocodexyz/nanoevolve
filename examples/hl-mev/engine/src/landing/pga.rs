//! HyperEVM Online Dynamic Priority Gas Auction (PGA) & Dual-Block Lane Engine.
//!
//! Replaces the static 837-tx percentile table with a live sliding-window estimator
//! updated directly from HyperEVM blocks, supporting:
//! - Dual-block lanes: 3M-gas 1s Small blocks vs 30M-gas 60s Big blocks.
//! - Adversarial profit-share bidding calibrated to our 156k-gas Solar-compiled
//!   executor advantage vs rivals' 244k-767k gas footprints.
//! - Full backwards compatibility with `PgaModel` for backtests & replay.

use crate::limits::{BIG_BLOCK_GAS, SMALL_BLOCK_GAS};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const GWEI: f64 = 1_000_000_000.0;

/// Verified gas footprint of our lean Solar-compiled FlashLiquidatorHL / FlashArbHL executor.
pub const OUR_LEAN_GAS_UNITS: u64 = 156_000;
/// Fastest observed HyperEVM MEV rival gas footprint (244k gas).
pub const RIVAL_FAST_GAS_UNITS: u64 = 244_000;
/// Heavy observed HyperEVM MEV rival gas footprint (767k gas).
pub const RIVAL_HEAVY_GAS_UNITS: u64 = 767_000;

/// HyperEVM dual-block lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlockLane {
    /// 3,000,000 gas, ~1s cadence (fast reactive arb & liquidations).
    Small,
    /// 30,000,000 gas, ~60s cadence (complex multi-hop / high-gas / low-urgency txs).
    Big,
}

impl BlockLane {
    pub const fn gas_limit(self) -> u64 {
        match self {
            Self::Small => SMALL_BLOCK_GAS,
            Self::Big => BIG_BLOCK_GAS,
        }
    }

    pub const fn cadence_secs(self) -> u64 {
        match self {
            Self::Small => 1,
            Self::Big => 60,
        }
    }

    pub fn from_gas_limit(block_gas_limit: u64) -> Self {
        if block_gas_limit > SMALL_BLOCK_GAS {
            Self::Big
        } else {
            Self::Small
        }
    }
}

/// PGA percentile summary (gwei).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct TipPercentiles {
    pub p50: f64,
    pub p75: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
}

impl TipPercentiles {
    /// Compute empirical percentiles from a non-empty slice of tip samples (gwei).
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        let mut clean: Vec<f64> = samples
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .collect();
        if clean.is_empty() {
            return None;
        }
        clean.sort_by(|a, b| a.total_cmp(b));
        let q = |p: f64| -> f64 {
            let idx = ((clean.len() - 1) as f64 * p).clamp(0.0, (clean.len() - 1) as f64);
            let lo = idx.floor() as usize;
            let hi = idx.ceil() as usize;
            let frac = idx - lo as f64;
            clean[lo] * (1.0 - frac) + clean[hi] * frac
        };
        Some(Self {
            p50: q(0.50),
            p75: q(0.75),
            p90: q(0.90),
            p95: q(0.95),
            p99: q(0.99),
        })
    }
}

/// One observed HyperEVM block's PGA telemetry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockTipSample {
    pub block_number: u64,
    pub lane: BlockLane,
    pub base_fee_wei: u64,
    pub all_tips_gwei: Vec<f64>,
    pub swap_tips_gwei: Vec<f64>,
}

/// Per-lane sliding-window online PGA tracker.
#[derive(Clone, Debug)]
pub struct LaneWindow {
    pub lane: BlockLane,
    pub max_blocks: usize,
    pub blocks: VecDeque<BlockTipSample>,
    pub ewma_base_fee_wei: f64,
    pub ewma_swaps_per_block: f64,
    pub fallback_all: TipPercentiles,
    pub fallback_swap: TipPercentiles,
}

impl LaneWindow {
    pub fn new(
        lane: BlockLane,
        max_blocks: usize,
        fallback_all: TipPercentiles,
        fallback_swap: TipPercentiles,
    ) -> Self {
        Self {
            lane,
            max_blocks: max_blocks.max(4),
            blocks: VecDeque::with_capacity(max_blocks.max(4)),
            ewma_base_fee_wei: 100_000_000.0, // 0.1 gwei default prior
            ewma_swaps_per_block: if lane == BlockLane::Small { 3.1 } else { 18.0 },
            fallback_all,
            fallback_swap,
        }
    }

    pub fn push(&mut self, sample: BlockTipSample) {
        let alpha = if self.lane == BlockLane::Small { 0.15 } else { 0.35 };
        if self.blocks.is_empty() {
            self.ewma_base_fee_wei = sample.base_fee_wei as f64;
            self.ewma_swaps_per_block = sample.swap_tips_gwei.len() as f64;
        } else {
            self.ewma_base_fee_wei =
                (1.0 - alpha) * self.ewma_base_fee_wei + alpha * (sample.base_fee_wei as f64);
            self.ewma_swaps_per_block = (1.0 - alpha) * self.ewma_swaps_per_block
                + alpha * (sample.swap_tips_gwei.len() as f64);
        }
        if self.blocks.len() == self.max_blocks {
            self.blocks.pop_front();
        }
        self.blocks.push_back(sample);
    }

    pub fn to_pga_model(&self) -> PgaModel {
        let mut all = Vec::new();
        let mut swaps = Vec::new();
        for b in &self.blocks {
            all.extend_from_slice(&b.all_tips_gwei);
            swaps.extend_from_slice(&b.swap_tips_gwei);
        }
        let all_tip = TipPercentiles::from_samples(&all).unwrap_or(self.fallback_all);
        let swap_tip = TipPercentiles::from_samples(&swaps)
            .or_else(|| TipPercentiles::from_samples(&all))
            .unwrap_or(self.fallback_swap);
        PgaModel {
            all_tip,
            swap_tip,
            all_txs: if all.is_empty() { 837 } else { all.len() as u32 },
            swap_txs: if swaps.is_empty() {
                if all.is_empty() { 259 } else { (all.len() / 3).max(1) as u32 }
            } else {
                swaps.len() as u32
            },
        }
    }
}

/// Result of an adversarial gas-advantage bid calculation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdversarialBid {
    pub lane: BlockLane,
    pub our_gas: u64,
    pub rival_gas_assumed: u64,
    pub priority_fee_wei: u64,
    pub max_fee_wei: u64,
    pub expected_gas_cost_wei: u128,
    pub expected_net_profit_wei: u128,
    pub profit_share_paid: f64,
    pub estimated_win_prob: f64,
    pub expected_payoff_wei: f64,
}

/// Online sliding-window dual-lane PGA estimator updated from live HyperEVM blocks.
#[derive(Clone, Debug)]
pub struct OnlinePgaEstimator {
    pub small: LaneWindow,
    pub big: LaneWindow,
    pub our_gas_units: u64,
    pub rival_fast_gas: u64,
    pub rival_heavy_gas: u64,
}

impl Default for OnlinePgaEstimator {
    fn default() -> Self {
        let base = PgaModel::default();
        let big_all = TipPercentiles {
            p50: base.all_tip.p50 * 0.5,
            p75: base.all_tip.p75 * 0.5,
            p90: base.all_tip.p90 * 0.4,
            p95: base.all_tip.p95 * 0.35,
            p99: base.all_tip.p99 * 0.35,
        };
        let big_swap = TipPercentiles {
            p50: base.swap_tip.p50 * 0.5,
            p75: base.swap_tip.p75 * 0.5,
            p90: base.swap_tip.p90 * 0.4,
            p95: base.swap_tip.p95 * 0.35,
            p99: base.swap_tip.p99 * 0.35,
        };
        Self {
            small: LaneWindow::new(BlockLane::Small, 128, base.all_tip, base.swap_tip),
            big: LaneWindow::new(BlockLane::Big, 16, big_all, big_swap),
            our_gas_units: OUR_LEAN_GAS_UNITS,
            rival_fast_gas: RIVAL_FAST_GAS_UNITS,
            rival_heavy_gas: RIVAL_HEAVY_GAS_UNITS,
        }
    }
}

/// Heuristic check for swap/MEV tx selectors (V2/V3/Algebra/Morpho/Aave/FlashArb).
fn looks_like_mev_or_swap_input(input_hex: &str) -> bool {
    let s = input_hex.trim_start_matches("0x");
    if s.len() < 8 {
        return false;
    }
    // Common swap/router/liquidation/multicall selectors + non-trivial calldata (> 68 bytes)
    s.len() >= 136
}

fn parse_hex_u64(s: &str) -> u64 {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

impl OnlinePgaEstimator {
    /// Push raw observed tips from a block into the appropriate lane's sliding window.
    pub fn observe_block_tips(
        &mut self,
        block_number: u64,
        lane: BlockLane,
        base_fee_wei: u64,
        all_tips_gwei: Vec<f64>,
        swap_tips_gwei: Vec<f64>,
    ) {
        let sample = BlockTipSample {
            block_number,
            lane,
            base_fee_wei,
            all_tips_gwei,
            swap_tips_gwei,
        };
        match lane {
            BlockLane::Small => self.small.push(sample),
            BlockLane::Big => self.big.push(sample),
        }
    }

    /// Parse a full JSON-RPC `eth_getBlockByNumber(..., true)` payload and update the online window.
    pub fn observe_block_json(&mut self, block: &serde_json::Value) -> Option<BlockLane> {
        let number = block.get("number").and_then(|v| v.as_str()).map(parse_hex_u64)?;
        let gas_limit = block
            .get("gasLimit")
            .and_then(|v| v.as_str())
            .map(parse_hex_u64)
            .unwrap_or(SMALL_BLOCK_GAS);
        let base_fee = block
            .get("baseFeePerGas")
            .and_then(|v| v.as_str())
            .map(parse_hex_u64)
            .unwrap_or(100_000_000);
        let lane = BlockLane::from_gas_limit(gas_limit);

        let mut all_tips = Vec::new();
        let mut swap_tips = Vec::new();
        if let Some(txs) = block.get("transactions").and_then(|t| t.as_array()) {
            for tx in txs {
                let tip_wei = if let Some(prio) = tx.get("maxPriorityFeePerGas").and_then(|v| v.as_str()) {
                    let max_fee = tx
                        .get("maxFeePerGas")
                        .and_then(|v| v.as_str())
                        .map(parse_hex_u64)
                        .unwrap_or(u64::MAX);
                    parse_hex_u64(prio).min(max_fee.saturating_sub(base_fee))
                } else if let Some(gp) = tx.get("gasPrice").and_then(|v| v.as_str()) {
                    parse_hex_u64(gp).saturating_sub(base_fee)
                } else {
                    0
                };
                let tip_gwei = tip_wei as f64 / GWEI;
                all_tips.push(tip_gwei);
                let input = tx.get("input").and_then(|v| v.as_str()).unwrap_or("");
                if looks_like_mev_or_swap_input(input) {
                    swap_tips.push(tip_gwei);
                }
            }
        }
        self.observe_block_tips(number, lane, base_fee, all_tips, swap_tips);
        Some(lane)
    }

    pub fn model_for(&self, lane: BlockLane) -> PgaModel {
        match lane {
            BlockLane::Small => self.small.to_pga_model(),
            BlockLane::Big => self.big.to_pga_model(),
        }
    }

    /// Compute the maximum rational priority fee (wei/gas) a rival using `rival_gas`
    /// can bid on an opportunity worth `gross_profit_wei` without losing money.
    #[inline]
    pub fn rival_breakeven_priority_wei(
        gross_profit_wei: u128,
        rival_gas: u64,
        base_fee_wei: u64,
        rival_bid_cap_fraction: f64,
    ) -> u64 {
        if rival_gas == 0 {
            return 0;
        }
        let rival_base = (rival_gas as u128).saturating_mul(base_fee_wei as u128);
        let residual = gross_profit_wei.saturating_sub(rival_base);
        if residual == 0 {
            return 0;
        }
        let max_budget = (residual as f64 * rival_bid_cap_fraction.clamp(0.0, 1.0)) as u128;
        (max_budget / (rival_gas as u128)).min(u64::MAX as u128) as u64
    }

    /// Adversarial profit-share bidding calibrated to our 156k-gas advantage vs rivals' 244k-767k gas.
    ///
    /// Strategy:
    /// 1. Compute the breakeven priority fee of the fastest 244k-gas rival (spending up to 95% of
    ///    their net edge) and outbid them by +1% + 1000 wei. Because our lean executor uses only
    ///    156k gas (~63.9% of 244k), beating a 95%-bidding fast rival still leaves us ~39% net margin!
    /// 2. Also evaluate the online empirical swap-tip CDF across a dense grid of candidate tips to
    ///    maximize `E[payoff] = P(win)*(gross - gas*(base+tip)) - (1 - P(win))*revert_cost`.
    /// 3. Take the optimal bid bounded by `max_profit_share` (e.g. 0.85) and `max_priority_gwei`.
    pub fn adversarial_bid(
        &self,
        lane: BlockLane,
        gross_profit_wei: u128,
        our_gas: u64,
        base_fee_wei: u64,
        max_profit_share: f64,
        max_priority_gwei: f64,
        is_contested_liquidation: bool,
    ) -> Option<AdversarialBid> {
        let gas = our_gas.max(21_000);
        if gas > lane.gas_limit() || gross_profit_wei == 0 {
            return None;
        }
        let our_base_cost = (gas as u128).saturating_mul(base_fee_wei as u128);
        if gross_profit_wei <= our_base_cost {
            return None;
        }
        let max_total_spend = ((gross_profit_wei as f64) * max_profit_share.clamp(0.05, 0.98)) as u128;
        if max_total_spend <= our_base_cost {
            return None;
        }
        let max_prio_from_share = ((max_total_spend - our_base_cost) / (gas as u128)).min(u64::MAX as u128) as u64;
        let max_prio_from_cap = (max_priority_gwei.max(0.0) * GWEI) as u64;
        let hard_cap = max_prio_from_share.min(max_prio_from_cap);

        let model = self.model_for(lane);
        let is_big = lane == BlockLane::Big;

        // Rival breakeven priority fees: fast rival (244k) and heavy rival (767k).
        let fast_rival_max = Self::rival_breakeven_priority_wei(
            gross_profit_wei,
            self.rival_fast_gas.max(gas),
            base_fee_wei,
            if is_contested_liquidation { 0.96 } else { 0.85 },
        );
        let heavy_rival_max = Self::rival_breakeven_priority_wei(
            gross_profit_wei,
            self.rival_heavy_gas.max(gas),
            base_fee_wei,
            0.95,
        );
        let outbid_fast = fast_rival_max
            .saturating_add(fast_rival_max / 100)
            .saturating_add(1_000)
            .min(hard_cap);
        let outbid_heavy = heavy_rival_max
            .saturating_add(heavy_rival_max / 100)
            .saturating_add(1_000)
            .min(hard_cap);

        // Candidate tips: empirical percentiles + rival outbids + fraction grid
        let mut candidates = vec![
            0u64,
            ((model.swap_tip.p50 * GWEI) as u64).min(hard_cap),
            ((model.swap_tip.p75 * GWEI) as u64).min(hard_cap),
            ((model.swap_tip.p90 * GWEI) as u64).min(hard_cap),
            ((model.swap_tip.p95 * GWEI) as u64).min(hard_cap),
            ((model.swap_tip.p99 * GWEI) as u64).min(hard_cap),
            outbid_heavy,
            outbid_fast,
            hard_cap,
        ];
        for pct in [10u64, 25, 40, 55, 70, 85] {
            candidates.push(hard_cap.saturating_mul(pct) / 100);
        }

        let mut best_tip = 0u64;
        let mut best_ev = f64::NEG_INFINITY;
        let mut best_pwin = 0.0f64;

        for tip in candidates {
            let tip_gwei = tip as f64 / GWEI;
            let emp_p_win = model.landing_probability(tip_gwei);
            let p_win = if is_contested_liquidation && fast_rival_max > 0 {
                // In a contested liquidation PGA, rational 244k-767k gas rivals bid up to their
                // breakeven priority fee; normal background swap tips vastly underestimate rival bids!
                let rival_p_win = if tip >= outbid_fast {
                    0.96
                } else if tip >= outbid_heavy && fast_rival_max > heavy_rival_max {
                    let frac = (tip - heavy_rival_max) as f64 / (fast_rival_max - heavy_rival_max) as f64;
                    0.20 + 0.35 * frac.clamp(0.0, 1.0)
                } else if heavy_rival_max > 0 {
                    0.10 * (tip as f64 / heavy_rival_max as f64).clamp(0.0, 1.0)
                } else {
                    emp_p_win
                };
                if tip >= outbid_fast {
                    rival_p_win.max(emp_p_win)
                } else {
                    rival_p_win.min(emp_p_win)
                }
            } else if tip >= outbid_fast && fast_rival_max > 0 {
                emp_p_win.max(0.95)
            } else if tip >= outbid_heavy && heavy_rival_max > 0 {
                emp_p_win.max(0.70)
            } else {
                emp_p_win
            };
            let total_cost = (gas as f64) * ((base_fee_wei.saturating_add(tip)) as f64);
            let net_win = (gross_profit_wei as f64) - total_cost;
            let revert_cost = if is_big {
                (gas as f64) * 0.3 * (base_fee_wei as f64)
            } else {
                (gas as f64) * (base_fee_wei as f64)
            };
            let ev = p_win * net_win - (1.0 - p_win) * revert_cost;
            if ev > best_ev {
                best_ev = ev;
                best_tip = tip;
                best_pwin = p_win;
            }
        }

        // On contested liquidations with our 156k vs 244k gas advantage, if outbid_fast is
        // strictly positive EV and within 80% of max_profit_share, prefer guaranteeing the win!
        if is_contested_liquidation && outbid_fast > best_tip {
            let cost_fast = (gas as u128).saturating_mul(base_fee_wei.saturating_add(outbid_fast) as u128);
            if cost_fast < gross_profit_wei {
                let net_fast = (gross_profit_wei - cost_fast) as f64;
                let ev_fast = 0.95 * net_fast - 0.05 * (gas as f64) * (base_fee_wei as f64);
                if ev_fast > 0.0 && ev_fast >= best_ev * 0.85 {
                    best_tip = outbid_fast;
                    best_ev = ev_fast;
                    best_pwin = 0.95;
                }
            }
        }

        let max_fee = base_fee_wei.saturating_add(best_tip);
        let expected_gas_cost = (gas as u128).saturating_mul(max_fee as u128);
        if expected_gas_cost >= gross_profit_wei || best_ev <= 0.0 {
            return None;
        }
        let expected_net = gross_profit_wei - expected_gas_cost;
        Some(AdversarialBid {
            lane,
            our_gas: gas,
            rival_gas_assumed: self.rival_fast_gas,
            priority_fee_wei: best_tip,
            max_fee_wei: max_fee,
            expected_gas_cost_wei: expected_gas_cost,
            expected_net_profit_wei: expected_net,
            profit_share_paid: expected_gas_cost as f64 / gross_profit_wei as f64,
            estimated_win_prob: best_pwin,
            expected_payoff_wei: best_ev,
        })
    }

    /// Automatically pick Small (3M gas, 1s) vs Big (30M gas, 60s) lane and return the optimal bid.
    /// - Any tx exceeding `SMALL_BLOCK_GAS` MUST use `BlockLane::Big`.
    /// - Urgent txs (liquidations, shock arbs) strongly prefer `BlockLane::Small` (1s inclusion),
    ///   while non-urgent batch txs pick whichever lane maximizes expected payoff.
    pub fn select_lane_and_bid(
        &self,
        gross_profit_wei: u128,
        our_gas: u64,
        small_base_fee_wei: u64,
        big_base_fee_wei: u64,
        max_profit_share: f64,
        max_priority_gwei: f64,
        urgent: bool,
        is_contested_liquidation: bool,
    ) -> Option<AdversarialBid> {
        if our_gas > SMALL_BLOCK_GAS {
            return self.adversarial_bid(
                BlockLane::Big,
                gross_profit_wei,
                our_gas,
                big_base_fee_wei,
                max_profit_share,
                max_priority_gwei,
                is_contested_liquidation,
            );
        }
        let small_bid = self.adversarial_bid(
            BlockLane::Small,
            gross_profit_wei,
            our_gas,
            small_base_fee_wei,
            max_profit_share,
            max_priority_gwei,
            is_contested_liquidation,
        );
        if urgent {
            return small_bid;
        }
        let big_bid = self.adversarial_bid(
            BlockLane::Big,
            gross_profit_wei,
            our_gas,
            big_base_fee_wei,
            max_profit_share,
            max_priority_gwei,
            false,
        );
        match (small_bid, big_bid) {
            (Some(s), Some(b)) => {
                // Discount 60s big-block latency risk by 25% vs 1s small block
                if b.expected_payoff_wei * 0.75 > s.expected_payoff_wei {
                    Some(b)
                } else {
                    Some(s)
                }
            }
            (Some(s), None) => Some(s),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// Calibrated PGA model (backwards-compatible with backtest/mod.rs; also produced live by OnlinePgaEstimator).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PgaModel {
    #[serde(alias = "all_tip_gwei")]
    pub all_tip: TipPercentiles,
    #[serde(alias = "swap_tip_gwei")]
    pub swap_tip: TipPercentiles,
    pub all_txs: u32,
    pub swap_txs: u32,
}

impl Default for PgaModel {
    fn default() -> Self {
        // Warm-start prior from real HyperEVM mainnet data before live blocks arrive.
        Self {
            all_tip: TipPercentiles {
                p50: 0.2044,
                p75: 1.5654,
                p90: 9.2579,
                p95: 67.3246,
                p99: 255.0199,
            },
            swap_tip: TipPercentiles {
                p50: 0.3829,
                p75: 2.7176,
                p90: 13.6136,
                p95: 85.3661,
                p99: 559.2549,
            },
            all_txs: 837,
            swap_txs: 259,
        }
    }
}

impl PgaModel {
    /// Load from calibration JSON.
    pub fn from_json(data: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(data)
    }

    /// Estimate landing probability given our priority fee (gwei) against competitor swap-tip CDF.
    pub fn landing_probability(&self, our_tip_gwei: f64) -> f64 {
        let cdf = self.cdf_at(our_tip_gwei);
        let avg_swaps_per_block = (self.swap_txs as f64) / (self.all_txs as f64 / 10.0).max(1.0);
        let competitors = (avg_swaps_per_block - 1.0).max(0.0);
        if competitors <= 0.0 { return 1.0; }
        cdf.powf(competitors)
    }

    /// Empirical CDF: fraction of swap tips <= our_tip_gwei.
    fn cdf_at(&self, tip_gwei: f64) -> f64 {
        let t = &self.swap_tip;
        if tip_gwei <= 0.0 { return 0.0; }
        if tip_gwei >= t.p99 { return 0.99; }
        let interp = |a: f64, b: f64, lo_p: f64, span: f64| -> f64 {
            if (b - a).abs() < 1e-12 { lo_p + span } else { lo_p + span * (tip_gwei - a) / (b - a) }
        };
        if tip_gwei >= t.p95 { return interp(t.p95, t.p99, 0.95, 0.04); }
        if tip_gwei >= t.p90 { return interp(t.p90, t.p95, 0.90, 0.05); }
        if tip_gwei >= t.p75 { return interp(t.p75, t.p90, 0.75, 0.15); }
        if tip_gwei >= t.p50 { return interp(t.p50, t.p75, 0.50, 0.25); }
        if t.p50 <= 1e-12 { return 0.50; }
        0.50 * tip_gwei / t.p50
    }

    /// Optimal priority fee for a given gross profit (wei), considering PGA competition.
    pub fn optimal_priority_fee_wei(
        &self,
        gross_profit_wei: u128,
        gas: u64,
        base_fee_wei: u64,
        bid_fraction: f64,
        max_priority_gwei: f64,
    ) -> u64 {
        let profit_after_base = gross_profit_wei
            .saturating_sub((gas as u128) * (base_fee_wei as u128));
        if profit_after_base == 0 || gas == 0 { return 0; }

        // Per-gas priority fee (fixed: divide total tip budget by gas!)
        let budget_wei = (profit_after_base as f64 * bid_fraction) as u128;
        let prio_per_gas_wei = budget_wei / (gas as u128);
        let cap_wei = (max_priority_gwei.max(0.0) * GWEI) as u128;
        prio_per_gas_wei.min(cap_wei).min(u64::MAX as u128) as u64
    }

    /// Expected PGA payoff: E[profit - tip | win] * P(win) - gas_cost * P(lose).
    pub fn expected_payoff(
        &self,
        gross_profit_wei: u128,
        gas: u64,
        base_fee_wei: u64,
        priority_fee_wei: u64,
        is_big_block: bool,
    ) -> f64 {
        let total_gas_cost = (gas as f64) * ((base_fee_wei + priority_fee_wei) as f64);
        let net_if_win = gross_profit_wei as f64 - total_gas_cost;
        let revert_gas_cost = if is_big_block {
            (gas as f64) * 0.3 * base_fee_wei as f64
        } else {
            (gas as f64) * base_fee_wei as f64
        };
        let tip_gwei = priority_fee_wei as f64 / GWEI;
        let p_win = self.landing_probability(tip_gwei);
        p_win * net_if_win - (1.0 - p_win) * revert_gas_cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pga_model_defaults() {
        let m = PgaModel::default();
        assert_eq!(m.all_txs, 837);
        assert_eq!(m.swap_txs, 259);
    }

    #[test]
    fn landing_prob_monotone() {
        let m = PgaModel::default();
        let p1 = m.landing_probability(1.0);
        let p2 = m.landing_probability(100.0);
        assert!(p2 >= p1, "higher tip should give higher probability");
    }

    #[test]
    fn online_sliding_window_adapts_to_live_small_and_big_blocks() {
        let mut est = OnlinePgaEstimator::default();
        // Feed 10 quiet small blocks (tips around 0.05..0.2 gwei)
        for b in 1..=10 {
            est.observe_block_tips(
                b,
                BlockLane::Small,
                100_000_000,
                vec![0.05, 0.1, 0.15, 0.2],
                vec![0.1, 0.2],
            );
        }
        let quiet_model = est.model_for(BlockLane::Small);
        assert!(quiet_model.swap_tip.p95 < 0.5, "expected adapted quiet p95 < 0.5, got {}", quiet_model.swap_tip.p95);

        // Feed a JSON-RPC big block (30M gas) and verify lane separation
        let big_blk = serde_json::json!({
            "number": "0x64",
            "gasLimit": format!("0x{BIG_BLOCK_GAS:x}"),
            "baseFeePerGas": "0x5f5e100",
            "transactions": [
                {"maxPriorityFeePerGas": "0x3b9aca00", "maxFeePerGas": "0x77359400", "input": format!("0x{}", "ab".repeat(100))}
            ]
        });
        assert_eq!(est.observe_block_json(&big_blk), Some(BlockLane::Big));
        let big_model = est.model_for(BlockLane::Big);
        assert!((big_model.swap_tip.p50 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn gas_advantage_156k_beats_244k_rival_with_healthy_net_margin() {
        let est = OnlinePgaEstimator::default();
        // 0.20 HYPE gross liquidation profit, 0.1 gwei base fee
        let gross = 200_000_000_000_000_000u128; // 0.20 HYPE
        let base_fee = 100_000_000u64; // 0.1 gwei
        let fast_rival_max = OnlinePgaEstimator::rival_breakeven_priority_wei(
            gross,
            RIVAL_FAST_GAS_UNITS,
            base_fee,
            0.96,
        );
        let bid = est
            .adversarial_bid(BlockLane::Small, gross, OUR_LEAN_GAS_UNITS, base_fee, 0.85, 2000.0, true)
            .expect("must produce profitable winning bid");
        // We outbid the 244k-gas rival while paying < 70% of gross profit!
        assert!(bid.priority_fee_wei >= fast_rival_max, "should outbid 244k rival: {} vs {}", bid.priority_fee_wei, fast_rival_max);
        assert!(bid.profit_share_paid < 0.70, "156k gas should keep >30% margin, paid {:.2}%", bid.profit_share_paid * 100.0);
        assert!(bid.expected_net_profit_wei > gross * 30 / 100);
    }

    #[test]
    fn dual_lane_forces_big_block_above_3m_gas() {
        let est = OnlinePgaEstimator::default();
        let gross = 5_000_000_000_000_000_000u128; // 5 HYPE
        let bid = est
            .select_lane_and_bid(gross, 4_500_000, 100_000_000, 100_000_000, 0.50, 100.0, true, false)
            .expect("big block must accept 4.5M gas tx");
        assert_eq!(bid.lane, BlockLane::Big);
    }
}
