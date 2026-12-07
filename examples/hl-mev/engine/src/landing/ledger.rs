//! Append-only JSONL receipt-only PnL ledger.

use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub timestamp: u64,
    pub block_number: u64,
    pub tx_hash: String,
    pub gross_profit_wei: i128,
    pub gas_cost_wei: u128,
    pub priority_fee_wei: u64,
    pub net_pnl_wei: i128,
    pub is_cross_domain: bool,
    pub hops: usize,
    pub won_pga: bool,
}

pub struct Ledger {
    pub path: String,
    pub entries: Vec<LedgerEntry>,
    pub total_pnl_wei: i128,
    pub total_gas_wei: u128,
    pub trades_won: u32,
    pub trades_lost: u32,
}

impl Ledger {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.to_string(),
            entries: Vec::new(),
            total_pnl_wei: 0,
            total_gas_wei: 0,
            trades_won: 0,
            trades_lost: 0,
        }
    }

    pub fn append(&mut self, entry: LedgerEntry) {
        self.total_pnl_wei += entry.net_pnl_wei;
        self.total_gas_wei += entry.gas_cost_wei;
        if entry.won_pga { self.trades_won += 1; } else { self.trades_lost += 1; }

        // Write to JSONL file
        if !self.path.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
                let _ = serde_json::to_writer(&mut f, &entry);
                let _ = f.write_all(b"\n");
            }
        }

        self.entries.push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_tracking() {
        let mut ledger = Ledger::new("");
        ledger.append(LedgerEntry {
            timestamp: 0, block_number: 1, tx_hash: String::new(),
            gross_profit_wei: 1000, gas_cost_wei: 100, priority_fee_wei: 50,
            net_pnl_wei: 850, is_cross_domain: false, hops: 2, won_pga: true,
        });
        assert_eq!(ledger.total_pnl_wei, 850);
        assert_eq!(ledger.trades_won, 1);
    }
}
