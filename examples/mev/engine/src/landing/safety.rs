//! Hard real-money safety stack (TigerStyle).
//!
//! Every gate is a pure check that returns a typed [GuardDenial]. A bundle can only reach the
//! network through a [SendPermit], and the only constructor for a permit lives in this module
//! ([SafetyGuard::authorize_send]), so "sign & send without passing the guard" does not compile.
//!
//! Gates, in evaluation order:
//!  1. kill switch: an `AtomicBool` AND a kill file (`<data_dir>/KILL`), re-read before EVERY
//!     sign and EVERY send (fail-closed: an unreadable kill path counts as killed);
//!  2. daily loss cap: UTC-day realized net PnL (on-chain receipts only, `i128` wei);
//!  3. strict pre-send simulation gate ([SimVerification]): `sim_ok`, `net_profit_wei > 0`,
//!     `gas_used > 0`, executor profit guard, and a non-stale `target_block`;
//!  4. gas caps: `max_base_fee_wei`, `max_fee_per_gas_wei`, per-bundle `max_gas_per_bundle`;
//!  5. bid cap and the pending-bundle cap (`MAX_PENDING_BUNDLES`);
//!  6. dry-run vs live mode (a dry-run permit passes all gates but can never reach the network).

use crate::limits::MAX_PENDING_BUNDLES;
use serde::{Deserialize, Serialize};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const SECONDS_PER_DAY: u64 = 86_400;
/// A bundle may target at most this many blocks past the current head (head+1 is the normal case).
pub const MAX_TARGET_BLOCKS_AHEAD: u64 = 2;
pub const KILL_FILE_NAME: &str = "KILL";

/// UTC day number of a unix timestamp.
#[inline]
pub fn utc_day(ts_secs: u64) -> u64 {
    ts_secs / SECONDS_PER_DAY
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendMode {
    /// All gates run, nothing leaves the process.
    DryRun,
    /// Bundles are posted to builders.
    Live,
}

/// What the strict pre-send simulation (evm2 fork sim and/or `eth_callBundle`) proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimVerification {
    pub target_block: u64,
    pub sim_ok: bool,
    /// Net profit after gas and after the coinbase bid, in wei.
    pub net_profit_wei: i128,
    pub gas_used: u64,
    pub bid_wei: u128,
    /// The executor contract reverts unless it ends with profit (`min_profit` guard).
    pub executor_has_profit_guard: bool,
}

/// What the caller is about to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundleIntent {
    pub current_head: u64,
    pub target_block: u64,
    pub base_fee_wei: u128,
    pub max_fee_per_gas_wei: u128,
    pub gas_limit: u64,
}

#[derive(Clone, Debug)]
pub struct SafetyConfig {
    pub mode: SendMode,
    pub kill_file: PathBuf,
    pub max_daily_loss_wei: u128,
    pub max_base_fee_wei: u128,
    pub max_fee_per_gas_wei: u128,
    pub max_gas_per_bundle: u64,
    pub max_bid_wei: u128,
    pub max_pending_bundles: usize,
}

impl SafetyConfig {
    /// Conservative defaults; `mode` is explicit so live sending is never an accident.
    pub fn new(data_dir: &Path, mode: SendMode) -> Self {
        Self {
            mode,
            kill_file: data_dir.join(KILL_FILE_NAME),
            max_daily_loss_wei: 50_000_000_000_000_000, // 0.05 ETH
            max_base_fee_wei: 30_000_000_000,           // 30 gwei
            max_fee_per_gas_wei: 60_000_000_000,        // 60 gwei
            max_gas_per_bundle: 1_500_000,
            max_bid_wei: 1_000_000_000_000_000_000, // 1 ETH
            max_pending_bundles: 8,
        }
    }

    fn validate(&self) {
        assert!(self.max_daily_loss_wei > 0, "max_daily_loss_wei must be positive");
        assert!(self.max_daily_loss_wei <= i128::MAX as u128, "max_daily_loss_wei must fit i128");
        assert!(self.max_base_fee_wei > 0, "max_base_fee_wei must be positive");
        assert!(self.max_fee_per_gas_wei >= self.max_base_fee_wei, "max_fee_per_gas_wei < max_base_fee_wei");
        assert!(self.max_gas_per_bundle > 0, "max_gas_per_bundle must be positive");
        assert!(self.max_bid_wei > 0, "max_bid_wei must be positive");
        assert!(
            self.max_pending_bundles > 0 && self.max_pending_bundles <= MAX_PENDING_BUNDLES,
            "max_pending_bundles must be in 1..=MAX_PENDING_BUNDLES"
        );
    }
}

/// Typed refusal. Each variant is one gate; `code()` is the stable string logged to the ledger.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GuardDenial {
    #[error("kill switch (atomic) is set")]
    KillSwitchAtomic,
    #[error("kill switch file is present")]
    KillSwitchFile,
    #[error("kill switch file state is unreadable (fail-closed)")]
    KillSwitchFileUnreadable,
    #[error("daily realized loss cap breached: realized {realized_pnl_wei} wei, cap -{cap_wei} wei")]
    DailyLossCapBreached { realized_pnl_wei: i128, cap_wei: u128 },
    #[error("simulation did not succeed")]
    SimNotOk,
    #[error("simulated net profit {net_profit_wei} wei is not positive")]
    SimNonPositiveProfit { net_profit_wei: i128 },
    #[error("simulation reports zero gas used")]
    SimZeroGas,
    #[error("executor has no on-chain profit guard")]
    NoExecutorProfitGuard,
    #[error("stale or mismatched target block: sim {sim_target}, bundle {bundle_target}, head {head}")]
    StaleTargetBlock { sim_target: u64, bundle_target: u64, head: u64 },
    #[error("target block {bundle_target} is more than {MAX_TARGET_BLOCKS_AHEAD} blocks past head {head}")]
    TargetTooFar { bundle_target: u64, head: u64 },
    #[error("base fee {base_fee_wei} wei exceeds cap {cap_wei} wei")]
    BaseFeeTooHigh { base_fee_wei: u128, cap_wei: u128 },
    #[error("max fee per gas {max_fee_wei} wei exceeds cap {cap_wei} wei")]
    MaxFeeTooHigh { max_fee_wei: u128, cap_wei: u128 },
    #[error("gas {gas} exceeds per-bundle cap {cap}")]
    GasCapExceeded { gas: u64, cap: u64 },
    #[error("bid {bid_wei} wei exceeds cap {cap_wei} wei")]
    BidTooHigh { bid_wei: u128, cap_wei: u128 },
    #[error("pending bundle cap reached ({pending}/{cap})")]
    PendingCapReached { pending: usize, cap: usize },
    #[error("dry-run mode: live send refused")]
    DryRunMode,
    #[error("permit does not match the bundle it is used for")]
    PermitMismatch,
}

impl GuardDenial {
    pub fn code(&self) -> &'static str {
        match self {
            Self::KillSwitchAtomic => "kill_switch_atomic",
            Self::KillSwitchFile => "kill_switch_file",
            Self::KillSwitchFileUnreadable => "kill_switch_file_unreadable",
            Self::DailyLossCapBreached { .. } => "daily_loss_cap",
            Self::SimNotOk => "sim_not_ok",
            Self::SimNonPositiveProfit { .. } => "sim_non_positive_profit",
            Self::SimZeroGas => "sim_zero_gas",
            Self::NoExecutorProfitGuard => "no_profit_guard",
            Self::StaleTargetBlock { .. } => "stale_target_block",
            Self::TargetTooFar { .. } => "target_too_far",
            Self::BaseFeeTooHigh { .. } => "base_fee_too_high",
            Self::MaxFeeTooHigh { .. } => "max_fee_too_high",
            Self::GasCapExceeded { .. } => "gas_cap_exceeded",
            Self::BidTooHigh { .. } => "bid_too_high",
            Self::PendingCapReached { .. } => "pending_cap",
            Self::DryRunMode => "dry_run_mode",
            Self::PermitMismatch => "permit_mismatch",
        }
    }
}

/// Proof that every gate passed for one bundle. Not `Clone`/`Copy`; constructed only by
/// [SafetyGuard::authorize_send]; consumed by [SafetyGuard::finish_bundle].
#[derive(Debug)]
pub struct SendPermit {
    bundle_id: u64,
    target_block: u64,
    gas_limit: u64,
    mode: SendMode,
}

impl SendPermit {
    pub fn bundle_id(&self) -> u64 {
        self.bundle_id
    }
    pub fn target_block(&self) -> u64 {
        self.target_block
    }
    pub fn gas_limit(&self) -> u64 {
        self.gas_limit
    }
    pub fn mode(&self) -> SendMode {
        self.mode
    }
    pub fn is_live(&self) -> bool {
        self.mode == SendMode::Live
    }
    /// Live-only gate for callers that must not run in dry-run mode.
    pub fn require_live(&self) -> Result<(), GuardDenial> {
        if self.is_live() { Ok(()) } else { Err(GuardDenial::DryRunMode) }
    }
}

pub struct SafetyGuard {
    cfg: SafetyConfig,
    kill: Arc<AtomicBool>,
    daily_day: u64,
    daily_pnl_wei: i128,
    pending: usize,
    next_bundle_id: u64,
    authorized_total: u64,
    denied_total: u64,
}

impl SafetyGuard {
    pub fn new(cfg: SafetyConfig) -> Self {
        cfg.validate();
        Self {
            cfg,
            kill: Arc::new(AtomicBool::new(false)),
            daily_day: 0,
            daily_pnl_wei: 0,
            pending: 0,
            next_bundle_id: 1,
            authorized_total: 0,
            denied_total: 0,
        }
    }

    pub fn config(&self) -> &SafetyConfig {
        &self.cfg
    }
    pub fn mode(&self) -> SendMode {
        self.cfg.mode
    }
    pub fn pending(&self) -> usize {
        self.pending
    }
    pub fn authorized_total(&self) -> u64 {
        self.authorized_total
    }
    pub fn denied_total(&self) -> u64 {
        self.denied_total
    }
    pub fn daily_day(&self) -> u64 {
        self.daily_day
    }
    pub fn daily_realized_pnl_wei(&self) -> i128 {
        self.daily_pnl_wei
    }

    /// Shared handle so a signal handler / watchdog thread can trip the switch.
    pub fn kill_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.kill)
    }

    pub fn trip_kill(&self) {
        self.kill.store(true, Ordering::SeqCst);
    }

    /// Clear the atomic switch (the kill file, if any, still blocks until removed).
    pub fn reset_kill(&self) {
        self.kill.store(false, Ordering::SeqCst);
    }

    /// Kill-switch check: atomic first, then the file. Called before EVERY sign and EVERY send.
    pub fn check_kill(&self) -> Result<(), GuardDenial> {
        if self.kill.load(Ordering::SeqCst) {
            return Err(GuardDenial::KillSwitchAtomic);
        }
        match self.cfg.kill_file.try_exists() {
            Ok(false) => Ok(()),
            Ok(true) => Err(GuardDenial::KillSwitchFile),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(GuardDenial::KillSwitchFileUnreadable),
        }
    }

    /// Restore the current UTC-day realized PnL (from the ledger) after a restart.
    pub fn restore_daily(&mut self, day: u64, realized_pnl_wei: i128) {
        self.daily_day = day;
        self.daily_pnl_wei = realized_pnl_wei;
    }

    fn roll_day(&mut self, now_secs: u64) {
        let day = utc_day(now_secs);
        if day != self.daily_day {
            self.daily_day = day;
            self.daily_pnl_wei = 0;
        }
    }

    /// Record realized net PnL from an on-chain receipt reconciliation (NEVER a model estimate).
    pub fn record_realized_pnl(&mut self, ts_secs: u64, real_pnl_wei: i128) {
        self.roll_day(ts_secs);
        self.daily_pnl_wei = self.daily_pnl_wei.saturating_add(real_pnl_wei);
    }

    pub fn daily_loss_breached(&self) -> bool {
        self.daily_pnl_wei <= -(self.cfg.max_daily_loss_wei as i128)
    }

    fn evaluate(&self, intent: &BundleIntent, sim: &SimVerification) -> Result<(), GuardDenial> {
        // 1. kill switch
        self.check_kill()?;
        // 2. daily loss cap (pnl <= -cap is a hard refusal)
        if self.daily_loss_breached() {
            return Err(GuardDenial::DailyLossCapBreached {
                realized_pnl_wei: self.daily_pnl_wei,
                cap_wei: self.cfg.max_daily_loss_wei,
            });
        }
        // 3. strict simulation gate
        if !sim.sim_ok {
            return Err(GuardDenial::SimNotOk);
        }
        if sim.net_profit_wei <= 0 {
            return Err(GuardDenial::SimNonPositiveProfit { net_profit_wei: sim.net_profit_wei });
        }
        if sim.gas_used == 0 {
            return Err(GuardDenial::SimZeroGas);
        }
        if !sim.executor_has_profit_guard {
            return Err(GuardDenial::NoExecutorProfitGuard);
        }
        if sim.target_block != intent.target_block || intent.target_block <= intent.current_head {
            return Err(GuardDenial::StaleTargetBlock {
                sim_target: sim.target_block,
                bundle_target: intent.target_block,
                head: intent.current_head,
            });
        }
        if intent.target_block > intent.current_head.saturating_add(MAX_TARGET_BLOCKS_AHEAD) {
            return Err(GuardDenial::TargetTooFar { bundle_target: intent.target_block, head: intent.current_head });
        }
        // 4. gas caps
        if intent.base_fee_wei > self.cfg.max_base_fee_wei {
            return Err(GuardDenial::BaseFeeTooHigh { base_fee_wei: intent.base_fee_wei, cap_wei: self.cfg.max_base_fee_wei });
        }
        if intent.max_fee_per_gas_wei > self.cfg.max_fee_per_gas_wei {
            return Err(GuardDenial::MaxFeeTooHigh {
                max_fee_wei: intent.max_fee_per_gas_wei,
                cap_wei: self.cfg.max_fee_per_gas_wei,
            });
        }
        let gas = sim.gas_used.max(intent.gas_limit);
        if gas > self.cfg.max_gas_per_bundle {
            return Err(GuardDenial::GasCapExceeded { gas, cap: self.cfg.max_gas_per_bundle });
        }
        // 5. bid cap, pending cap
        if sim.bid_wei > self.cfg.max_bid_wei {
            return Err(GuardDenial::BidTooHigh { bid_wei: sim.bid_wei, cap_wei: self.cfg.max_bid_wei });
        }
        if self.pending >= self.cfg.max_pending_bundles {
            return Err(GuardDenial::PendingCapReached { pending: self.pending, cap: self.cfg.max_pending_bundles });
        }
        Ok(())
    }

    /// Run every gate. On success reserves one pending slot and returns the permit that the
    /// landing client requires; release the slot with [SafetyGuard::finish_bundle].
    pub fn authorize_send(
        &mut self,
        now_secs: u64,
        intent: &BundleIntent,
        sim: &SimVerification,
    ) -> Result<SendPermit, GuardDenial> {
        self.roll_day(now_secs);
        if let Err(d) = self.evaluate(intent, sim) {
            self.denied_total += 1;
            return Err(d);
        }
        assert!(self.pending < self.cfg.max_pending_bundles, "pending cap invariant");
        assert!(sim.net_profit_wei > 0 && sim.gas_used > 0 && sim.sim_ok, "sim gate invariant");
        self.pending += 1;
        let bundle_id = self.next_bundle_id;
        self.next_bundle_id += 1;
        self.authorized_total += 1;
        Ok(SendPermit {
            bundle_id,
            target_block: intent.target_block,
            gas_limit: sim.gas_used.max(intent.gas_limit),
            mode: self.cfg.mode,
        })
    }

    /// Release a pending slot once a bundle landed, missed, or expired.
    pub fn finish_bundle(&mut self, permit: SendPermit) {
        assert!(self.pending > 0, "finish_bundle without a pending bundle");
        assert!(permit.bundle_id < self.next_bundle_id, "foreign permit");
        self.pending -= 1;
    }
}
