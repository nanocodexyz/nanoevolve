//! SafetyGuard: DryRun default, kill switch, daily loss cap, max priority fee, mandatory evm2 sim check.

use crate::strategy::StrategyParams;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMode {
    DryRun,
    Live,
}

impl Default for SendMode {
    fn default() -> Self { Self::DryRun }
}

pub struct SafetyGuard {
    pub mode: SendMode,
    pub kill_switch_path: String,
    pub daily_loss_wei: i128,
    pub daily_loss_cap_wei: u128,
    pub pending_tx_count: usize,
    pub max_pending_txs: usize,
}

impl SafetyGuard {
    pub fn new(params: &StrategyParams) -> Self {
        Self {
            mode: SendMode::DryRun,
            kill_switch_path: String::new(),
            daily_loss_wei: 0,
            daily_loss_cap_wei: params.daily_loss_cap_wei,
            pending_tx_count: 0,
            max_pending_txs: crate::limits::MAX_PENDING_TXS,
        }
    }

    /// Check if kill switch file exists.
    pub fn is_killed(&self) -> bool {
        if self.kill_switch_path.is_empty() { return false; }
        Path::new(&self.kill_switch_path).exists()
    }

    /// Check all safety conditions. Returns None if safe, Some(reason) if blocked.
    pub fn check(
        &self,
        sim_profit_positive: bool,
        priority_fee_wei: u64,
        max_priority_fee_gwei: f64,
    ) -> Option<&'static str> {
        if self.mode == SendMode::DryRun {
            return Some("dry run mode");
        }
        if self.is_killed() {
            return Some("kill switch active");
        }
        if self.daily_loss_wei < -(self.daily_loss_cap_wei as i128) {
            return Some("daily loss cap exceeded");
        }
        if !sim_profit_positive {
            return Some("evm2 sim profit not positive");
        }
        let max_pf_wei = (max_priority_fee_gwei * 1_000_000_000.0) as u64;
        if priority_fee_wei > max_pf_wei {
            return Some("priority fee exceeds cap");
        }
        if self.pending_tx_count >= self.max_pending_txs {
            return Some("too many pending txs");
        }
        None
    }

    pub fn record_pnl(&mut self, pnl_wei: i128) {
        self.daily_loss_wei += pnl_wei;
    }

    pub fn reset_daily(&mut self) {
        self.daily_loss_wei = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::StrategyParams;

    #[test]
    fn safety_dry_run_blocks() {
        let params = StrategyParams::default();
        let guard = SafetyGuard::new(&params);
        assert_eq!(guard.check(true, 0, 100.0), Some("dry run mode"));
    }

    #[test]
    fn safety_loss_cap() {
        let params = StrategyParams::default();
        let mut guard = SafetyGuard::new(&params);
        guard.mode = SendMode::Live;
        guard.daily_loss_wei = -(params.daily_loss_cap_wei as i128) - 1;
        assert_eq!(guard.check(true, 0, 100.0), Some("daily loss cap exceeded"));
    }
}
