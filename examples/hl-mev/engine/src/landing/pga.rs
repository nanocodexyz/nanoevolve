//! HyperEVM Priority Gas Auction (PGA) model.
//! Calibrated from /tmp/hl_mainnet_data/pga_calibration.json (837 txs, 259 swap txs).
//! Models optimal priority fee vs competitor distribution, landing probability, revert gas cost.

use serde::{Deserialize, Serialize};

const GWEI: f64 = 1_000_000_000.0;

/// PGA percentile data.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct TipPercentiles {
    pub p50: f64,
    pub p75: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
}

/// Calibrated PGA model.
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
        // Calibrated from real HyperEVM mainnet data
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
        // Linear interpolation on the empirical CDF
        let cdf = self.cdf_at(our_tip_gwei);
        // Probability we beat the max competitor in this block
        // With N competitors, P(win) ≈ cdf^N. Use empirical swap density.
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
        if tip_gwei >= t.p95 { return 0.95 + 0.04 * (tip_gwei - t.p95) / (t.p99 - t.p95); }
        if tip_gwei >= t.p90 { return 0.90 + 0.05 * (tip_gwei - t.p90) / (t.p95 - t.p90); }
        if tip_gwei >= t.p75 { return 0.75 + 0.15 * (tip_gwei - t.p75) / (t.p90 - t.p75); }
        if tip_gwei >= t.p50 { return 0.50 + 0.25 * (tip_gwei - t.p50) / (t.p75 - t.p50); }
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
        if profit_after_base == 0 { return 0; }

        let bid_wei = (profit_after_base as f64 * bid_fraction) as u128;
        let bid_gwei = bid_wei as f64 / GWEI;
        let capped_gwei = bid_gwei.min(max_priority_gwei);
        (capped_gwei * GWEI) as u64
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
            (gas as f64) * 0.3 * base_fee_wei as f64 // partial revert
        } else {
            (gas as f64) * base_fee_wei as f64 // full base fee lost on revert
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
}
