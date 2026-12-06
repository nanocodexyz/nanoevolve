//! Crash-safe, append-only JSONL ledger (`<data_dir>/ledger.jsonl`).
//!
//! Strict separation of truth: `real_pnl_wei` comes ONLY from [LedgerRecord::ReceiptConfirmed]
//! (real on-chain receipt: gas actually paid, coinbase bid actually paid, and the searcher's real
//! ETH+WETH balance delta). Simulated / model estimates live in separate, clearly named fields
//! (`estimated_*`) and are never added to realized PnL.
//!
//! Crash safety: one `write_all` + `sync_data` per record, newline-terminated; a torn trailing line
//! is detected on open (counted as malformed, terminated with a newline so the next record starts
//! clean). On open, the whole file is replayed to restore the lifetime stats and the current UTC
//! day's realized PnL, so the daily loss cap survives restarts.

use super::safety::utc_day;
use crate::limits::MAX_CALLS_PER_PLAN;
use alloy_primitives::B256;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

pub const LEDGER_FILE_NAME: &str = "ledger.jsonl";
pub const MAX_LEDGER_LINE_BYTES: usize = 4096;
pub const MAX_LEDGER_RECORDS: usize = 50_000_000;
pub const MAX_LEDGER_FILE_BYTES: u64 = 1 << 30;
pub const MAX_DETAIL_BYTES: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("ledger io: {0}")]
    Io(#[from] std::io::Error),
    #[error("ledger serialize: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("ledger record exceeds {MAX_LEDGER_LINE_BYTES} bytes")]
    LineTooLong,
    #[error("ledger file exceeds {MAX_LEDGER_FILE_BYTES} bytes")]
    FileTooLarge,
    #[error("ledger has more than {MAX_LEDGER_RECORDS} records")]
    TooManyRecords,
}

/// Decimal-string serde for wei amounts (JSON numbers lose precision above 2^53 in most readers).
mod wei_u128 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &u128, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(v)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
        let t = String::deserialize(d)?;
        t.parse().map_err(serde::de::Error::custom)
    }
}
mod wei_i128 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(v)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
        let t = String::deserialize(d)?;
        t.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissReason {
    /// Target block was built by a builder we did not reach (or our bundle was not selected).
    NotIncluded,
    /// A rival bundle/searcher won the same opportunity in our builder's block.
    RivalWon,
    /// Target block passed without any observation of our txs (expired).
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LedgerRecord {
    BundleSubmitted {
        ts_secs: u64,
        bundle_id: u64,
        target_block: u64,
        /// Builder bundle hash from the first accepting builder, if any.
        bundle_hash: Option<String>,
        tx_hashes: Vec<B256>,
        #[serde(with = "wei_u128")]
        bid_wei: u128,
        /// Simulation / model estimate. NEVER counted as PnL.
        #[serde(with = "wei_i128")]
        estimated_net_profit_wei: i128,
        builders_accepted: u8,
        live: bool,
    },
    ReceiptConfirmed {
        ts_secs: u64,
        bundle_id: u64,
        block_number: u64,
        tx_hash: B256,
        tx_success: bool,
        gas_used: u64,
        #[serde(with = "wei_u128")]
        effective_gas_price_wei: u128,
        /// gas_used * effective_gas_price_wei, real.
        #[serde(with = "wei_u128")]
        gas_paid_wei: u128,
        /// Real coinbase payment observed on chain (priority + direct transfer).
        #[serde(with = "wei_u128")]
        coinbase_bid_wei: u128,
        #[serde(with = "wei_u128")]
        pre_eth_wei: u128,
        #[serde(with = "wei_u128")]
        pre_weth_wei: u128,
        #[serde(with = "wei_u128")]
        post_eth_wei: u128,
        #[serde(with = "wei_u128")]
        post_weth_wei: u128,
        /// (post_eth + post_weth) - (pre_eth + pre_weth): already net of gas and bid. REAL PnL.
        #[serde(with = "wei_i128")]
        real_pnl_wei: i128,
    },
    BundleMissed {
        ts_secs: u64,
        bundle_id: u64,
        target_block: u64,
        reason: MissReason,
        winner: Option<String>,
    },
    SafetyTrip {
        ts_secs: u64,
        reason: String,
        detail: String,
    },
}

/// Real PnL from searcher balances (ETH + WETH) before and after the block. i128-saturating.
pub fn balance_delta_wei(pre_eth: u128, pre_weth: u128, post_eth: u128, post_weth: u128) -> i128 {
    let pre = (pre_eth as i128).saturating_add(pre_weth as i128);
    let post = (post_eth as i128).saturating_add(post_weth as i128);
    post.saturating_sub(pre)
}

impl LedgerRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn receipt_confirmed(
        ts_secs: u64,
        bundle_id: u64,
        block_number: u64,
        tx_hash: B256,
        tx_success: bool,
        gas_used: u64,
        effective_gas_price_wei: u128,
        coinbase_bid_wei: u128,
        pre_eth_wei: u128,
        pre_weth_wei: u128,
        post_eth_wei: u128,
        post_weth_wei: u128,
    ) -> Self {
        assert!(gas_used > 0, "a mined tx used gas");
        Self::ReceiptConfirmed {
            ts_secs,
            bundle_id,
            block_number,
            tx_hash,
            tx_success,
            gas_used,
            effective_gas_price_wei,
            gas_paid_wei: (gas_used as u128).saturating_mul(effective_gas_price_wei),
            coinbase_bid_wei,
            pre_eth_wei,
            pre_weth_wei,
            post_eth_wei,
            post_weth_wei,
            real_pnl_wei: balance_delta_wei(pre_eth_wei, pre_weth_wei, post_eth_wei, post_weth_wei),
        }
    }

    pub fn bundle_submitted(
        ts_secs: u64,
        bundle_id: u64,
        target_block: u64,
        bundle_hash: Option<String>,
        tx_hashes: &[B256],
        bid_wei: u128,
        estimated_net_profit_wei: i128,
        builders_accepted: u8,
        live: bool,
    ) -> Self {
        assert!(tx_hashes.len() <= MAX_CALLS_PER_PLAN, "bundle has more than MAX_CALLS_PER_PLAN txs");
        Self::BundleSubmitted {
            ts_secs,
            bundle_id,
            target_block,
            bundle_hash,
            tx_hashes: tx_hashes.to_vec(),
            bid_wei,
            estimated_net_profit_wei,
            builders_accepted,
            live,
        }
    }

    pub fn safety_trip(ts_secs: u64, reason: &str, detail: &str) -> Self {
        let mut d = String::with_capacity(detail.len().min(MAX_DETAIL_BYTES));
        for ch in detail.chars() {
            if d.len() + ch.len_utf8() > MAX_DETAIL_BYTES {
                break;
            }
            d.push(ch);
        }
        Self::SafetyTrip { ts_secs, reason: reason.to_string(), detail: d }
    }
}

/// Lifetime and daily statistics rebuilt by replaying the ledger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LedgerStats {
    pub records: u64,
    pub submitted: u64,
    pub confirmed: u64,
    pub missed: u64,
    pub safety_trips: u64,
    pub malformed_lines: u64,
    /// Confirmed records whose stored `real_pnl_wei` disagreed with their own balances.
    pub inconsistent_records: u64,
    /// Sum of simulation estimates at submission. Informational; NEVER PnL.
    pub estimated_submitted_profit_wei: i128,
    /// REAL: sum of balance deltas from on-chain receipts.
    pub lifetime_real_pnl_wei: i128,
    pub lifetime_gas_paid_wei: u128,
    pub lifetime_coinbase_bid_wei: u128,
    pub wins: u64,
    pub losses: u64,
    /// UTC day of `daily_real_pnl_wei`.
    pub daily_day: u64,
    pub daily_real_pnl_wei: i128,
}

impl LedgerStats {
    /// Bundles submitted but with no confirmation or miss on record.
    pub fn unresolved(&self) -> u64 {
        self.submitted.saturating_sub(self.confirmed.saturating_add(self.missed))
    }

    fn apply(&mut self, rec: &LedgerRecord) {
        self.records += 1;
        match rec {
            LedgerRecord::BundleSubmitted { estimated_net_profit_wei, .. } => {
                self.submitted += 1;
                self.estimated_submitted_profit_wei =
                    self.estimated_submitted_profit_wei.saturating_add(*estimated_net_profit_wei);
            }
            LedgerRecord::ReceiptConfirmed {
                ts_secs,
                gas_paid_wei,
                coinbase_bid_wei,
                pre_eth_wei,
                pre_weth_wei,
                post_eth_wei,
                post_weth_wei,
                real_pnl_wei,
                ..
            } => {
                self.confirmed += 1;
                // Never trust the stored pnl: recompute it from the recorded on-chain balances.
                let pnl = balance_delta_wei(*pre_eth_wei, *pre_weth_wei, *post_eth_wei, *post_weth_wei);
                if pnl != *real_pnl_wei {
                    self.inconsistent_records += 1;
                }
                self.lifetime_real_pnl_wei = self.lifetime_real_pnl_wei.saturating_add(pnl);
                self.lifetime_gas_paid_wei = self.lifetime_gas_paid_wei.saturating_add(*gas_paid_wei);
                self.lifetime_coinbase_bid_wei = self.lifetime_coinbase_bid_wei.saturating_add(*coinbase_bid_wei);
                if pnl > 0 {
                    self.wins += 1;
                } else {
                    self.losses += 1;
                }
                let day = utc_day(*ts_secs);
                if day != self.daily_day {
                    self.daily_day = day;
                    self.daily_real_pnl_wei = 0;
                }
                self.daily_real_pnl_wei = self.daily_real_pnl_wei.saturating_add(pnl);
            }
            LedgerRecord::BundleMissed { .. } => self.missed += 1,
            LedgerRecord::SafetyTrip { .. } => self.safety_trips += 1,
        }
    }
}

pub struct Ledger {
    path: PathBuf,
    file: File,
    line: Vec<u8>,
    stats: LedgerStats,
}

impl Ledger {
    /// Open (creating `data_dir` and the file) and replay every record.
    pub fn open(data_dir: &Path) -> Result<Self, LedgerError> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join(LEDGER_FILE_NAME);
        let mut stats = LedgerStats::default();
        let mut needs_newline = false;
        if path.exists() {
            let len = std::fs::metadata(&path)?.len();
            if len > MAX_LEDGER_FILE_BYTES {
                return Err(LedgerError::FileTooLarge);
            }
            let bytes = std::fs::read(&path)?;
            assert_eq!(bytes.len() as u64, len, "ledger read length");
            needs_newline = bytes.last().is_some_and(|b| *b != b'\n');
            let mut n = 0usize;
            for raw in bytes.split(|b| *b == b'\n') {
                if raw.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                n += 1;
                if n > MAX_LEDGER_RECORDS {
                    return Err(LedgerError::TooManyRecords);
                }
                match serde_json::from_slice::<LedgerRecord>(raw) {
                    Ok(rec) => stats.apply(&rec),
                    Err(_) => stats.malformed_lines += 1,
                }
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if needs_newline {
            // Torn trailing write from a crash: terminate it so the next record starts on a fresh line.
            file.write_all(b"\n")?;
            file.sync_data()?;
        }
        Ok(Self { path, file, line: Vec::with_capacity(MAX_LEDGER_LINE_BYTES), stats })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn stats(&self) -> &LedgerStats {
        &self.stats
    }

    /// Lifetime real PnL (receipts only).
    pub fn lifetime_real_pnl_wei(&self) -> i128 {
        self.stats.lifetime_real_pnl_wei
    }

    /// Realized PnL for the UTC day containing `now_secs` (0 if the last receipt is from another day).
    pub fn daily_realized_pnl_wei(&self, now_secs: u64) -> i128 {
        if self.stats.daily_day == utc_day(now_secs) { self.stats.daily_real_pnl_wei } else { 0 }
    }

    /// Append one record durably (single write + fdatasync) and fold it into the stats.
    pub fn append(&mut self, rec: &LedgerRecord) -> Result<(), LedgerError> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, rec)?;
        self.line.push(b'\n');
        if self.line.len() > MAX_LEDGER_LINE_BYTES {
            return Err(LedgerError::LineTooLong);
        }
        self.file.write_all(&self.line)?;
        self.file.sync_data()?;
        self.stats.apply(rec);
        Ok(())
    }
}
