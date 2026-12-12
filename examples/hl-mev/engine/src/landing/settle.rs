//! Single-flight, write-ahead bookkeeping for WHYPE flash cycles. A submission
//! is not an execution. The receipt, not the route model, provides every amount.

use crate::limits::{CHAIN_ID, addrs};
use crate::live::discovery::rpc_call;
use alloy_primitives::{Address, B256, U256, keccak256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::Path,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pending {
    pub hash: B256,
    pub from: Address,
    pub executor: Address,
    pub nonce: u64,
    pub submitted_at: u64,
    pub gas_limit: u64,
    pub max_fee: u64,
    pub tip: u64,
}
impl Pending {
    pub fn reserve(self) -> u128 {
        u128::from(self.gas_limit) * u128::from(self.max_fee)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Receipt {
    pub hash: B256,
    pub block_hash: B256,
    pub block: u64,
    pub timestamp: u64,
    pub success: bool,
    pub whype_delta_wei: i128,
    pub gas_wei: u128,
    pub net_wei: i128,
}

pub(crate) fn quantity(v: &Value) -> Result<u64, String> {
    let s = v.as_str().and_then(|s| s.strip_prefix("0x")).ok_or("missing hex quantity")?;
    u64::from_str_radix(s, 16).map_err(|_| "invalid hex quantity".into())
}

fn transfer_delta(executor: Address, logs: &Value) -> Result<i128, String> {
    let transfer = keccak256("Transfer(address,address,uint256)");
    let owner = executor.into_word();
    let mut net = 0i128;
    for log in logs.as_array().ok_or("missing receipt logs")? {
        let contract: Address = serde_json::from_value(log["address"].clone()).map_err(|_| "bad log address")?;
        if contract != addrs::WHYPE {
            continue;
        }
        let topics: Vec<B256> = serde_json::from_value(log["topics"].clone()).map_err(|_| "bad log topics")?;
        if topics.first() != Some(&transfer) {
            continue;
        }
        if topics.len() != 3 || log["removed"] == true {
            return Err("invalid transfer".into());
        }
        let raw: B256 = serde_json::from_value(log["data"].clone()).map_err(|_| "bad transfer amount")?;
        let q = i128::try_from(U256::from_be_slice(raw.as_slice())).map_err(|_| "transfer overflow")?;
        if topics[1] == owner {
            net = net.checked_sub(q).ok_or("transfer underflow")?;
        }
        if topics[2] == owner {
            net = net.checked_add(q).ok_or("transfer overflow")?;
        }
    }
    Ok(net)
}

impl Receipt {
    pub fn from_rpc(p: Pending, tx: &Value, block: &Value) -> Result<Self, String> {
        let hash: B256 = serde_json::from_value(tx["transactionHash"].clone()).map_err(|_| "bad receipt hash")?;
        let block_hash: B256 = serde_json::from_value(tx["blockHash"].clone()).map_err(|_| "bad receipt block hash")?;
        let canonical: B256 = serde_json::from_value(block["hash"].clone()).map_err(|_| "bad canonical hash")?;
        let from: Address = serde_json::from_value(tx["from"].clone()).map_err(|_| "bad sender")?;
        let to: Address = serde_json::from_value(tx["to"].clone()).map_err(|_| "bad executor")?;
        let number = quantity(&tx["blockNumber"])?;
        if hash != p.hash || from != p.from || to != p.executor || block_hash != canonical || quantity(&block["number"])? != number {
            return Err("receipt identity or canonicality mismatch".into());
        }
        let success = match quantity(&tx["status"])? {
            0 => false,
            1 => true,
            _ => return Err("bad receipt status".into()),
        };
        let gas = quantity(&tx["gasUsed"])?;
        let price = quantity(&tx["effectiveGasPrice"])?;
        if !(21_000..=p.gas_limit).contains(&gas) || price == 0 || price > p.max_fee {
            return Err("invalid receipt gas".into());
        }
        let gas_wei = u128::from(gas) * u128::from(price);
        let whype_delta_wei = if success { transfer_delta(p.executor, &tx["logs"])? } else { 0 };
        let net_wei = whype_delta_wei.checked_sub(i128::try_from(gas_wei).map_err(|_| "gas overflow")?).ok_or("net overflow")?;
        Ok(Self { hash, block_hash, block: number, timestamp: quantity(&block["timestamp"])?, success, whype_delta_wei, gas_wei, net_wei })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Row {
    Reserved(Pending),
    Confirmed(Receipt),
}

/// One outstanding hash survives RPC failures, process crashes, midnight,
/// timeouts and restarts. No automatic replacement on an ambiguous response.
pub struct Journal {
    file: File,
    pub pending: Option<Pending>,
    latest_nonce: Option<u64>,
    day: u64,
    lost: u128,
    wallet: Address,
}

impl Journal {
    pub fn open(dir: &Path, wallet: Address) -> Result<Self, String> {
        let file = OpenOptions::new().read(true).append(true).create(true).open(dir.join("hl_receipts_v1.jsonl")).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| format!("receipt lock: {e}"))?;
        if file.metadata().map_err(|e| e.to_string())?.len() > 64 * 1024 * 1024 {
            return Err("rotate receipt journal manually".into());
        }
        let mut j = Self { file, pending: None, latest_nonce: None, day: 0, lost: 0, wallet };
        let mut reader = BufReader::new(j.file.try_clone().map_err(|e| e.to_string())?);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                break;
            }
            if !line.ends_with('\n') {
                return Err("incomplete journal row".into());
            }
            let row = serde_json::from_str(&line).map_err(|e| format!("unreadable receipt journal: {e}"))?;
            j.apply(&row)?;
        }
        Ok(j)
    }

    fn apply(&mut self, row: &Row) -> Result<(), String> {
        match row {
            Row::Reserved(p) => {
                if p.from != self.wallet || self.pending.is_some() || self.latest_nonce.is_some_and(|n| p.nonce <= n) {
                    return Err("wallet, outstanding transaction or nonce mismatch".into());
                }
                self.pending = Some(*p);
            }
            Row::Confirmed(r) => {
                let p = self.pending.ok_or("receipt without reservation")?;
                if p.hash != r.hash || r.gas_wei > p.reserve() || r.timestamp / 86400 < self.day {
                    return Err("receipt mismatch".into());
                }
                if r.timestamp / 86400 != self.day {
                    self.day = r.timestamp / 86400;
                    self.lost = 0;
                }
                if r.net_wei < 0 {
                    self.lost = self.lost.checked_add(r.net_wei.unsigned_abs()).ok_or("loss overflow")?;
                }
                self.latest_nonce = Some(p.nonce);
                self.pending = None;
            }
        }
        Ok(())
    }

    fn append(&mut self, row: Row) -> Result<(), String> {
        self.apply(&row)?;
        let mut buf = serde_json::to_vec(&row).map_err(|e| e.to_string())?;
        buf.push(b'\n');
        self.file.write_all(&buf).and_then(|()| self.file.sync_all()).map_err(|e| format!("receipt journal: {e}"))
    }

    pub fn reserve(&mut self, p: Pending, daily_cap: u128) -> Result<(), String> {
        let day = p.submitted_at / 86400;
        let lost = if day == self.day { self.lost } else { 0 };
        if day < self.day || p.reserve() == 0 || p.reserve() > daily_cap.saturating_sub(lost) {
            return Err("full fee envelope exceeds remaining daily loss cap".into());
        }
        self.append(Row::Reserved(p))
    }

    pub async fn reconcile(&mut self, client: &reqwest::Client, rpc: &str) -> Result<Option<Receipt>, String> {
        let Some(p) = self.pending else {
            return Ok(None);
        };
        if quantity(&rpc_call(client, rpc, "eth_chainId", json!([])).await?)? != CHAIN_ID {
            return Err("wrong chain".into());
        }
        let tx = rpc_call(client, rpc, "eth_getTransactionReceipt", json!([p.hash])).await?;
        if tx.is_null() {
            return Ok(None);
        }
        let number = quantity(&tx["blockNumber"])?;
        let head = quantity(&rpc_call(client, rpc, "eth_blockNumber", json!([])).await?)?;
        if head.saturating_sub(number) < 2 {
            return Ok(None);
        }
        let header = rpc_call(client, rpc, "eth_getBlockByNumber", json!([tx["blockNumber"], false])).await?;
        let r = Receipt::from_rpc(p, &tx, &header)?;
        self.append(Row::Confirmed(r))?;
        Ok(Some(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending() -> Pending {
        Pending {
            hash: B256::with_last_byte(4),
            from: Address::with_last_byte(2),
            executor: Address::with_last_byte(3),
            nonce: 4,
            submitted_at: 123,
            gas_limit: 500_000,
            max_fee: 150,
            tip: 10,
        }
    }
    fn fixture(p: Pending) -> (Value, Value) {
        let log = |from: Address, to: Address, amount: u64| {
            json!({"address":addrs::WHYPE,
            "topics":[keccak256("Transfer(address,address,uint256)"),from.into_word(),to.into_word()],
            "data":B256::from(U256::from(amount).to_be_bytes::<32>())})
        };
        let block = json!({"number":"0x64","hash":B256::with_last_byte(5),"timestamp":"0x81"});
        let tx = json!({"transactionHash":p.hash,"from":p.from,"to":p.executor,"blockNumber":"0x64","blockHash":block["hash"],
            "status":"0x1","gasUsed":"0x186a0","effectiveGasPrice":"0x64",
            "logs":[log(p.from,p.executor,200_000_000),log(p.executor,p.from,150_000_000),log(p.executor,p.executor,70_000_000)]});
        (tx, block)
    }
    #[test]
    fn transfer_delta_minus_actual_gas_and_tip_only_once() {
        let p = pending();
        let (mut tx, mut b) = fixture(p);
        let r = Receipt::from_rpc(p, &tx, &b).unwrap();
        assert_eq!((r.whype_delta_wei, r.gas_wei, r.net_wei), (50_000_000, 10_000_000, 40_000_000));
        tx["status"] = json!("0x0");
        assert_eq!(Receipt::from_rpc(p, &tx, &b).unwrap().net_wei, -10_000_000);
        b["hash"] = json!(B256::ZERO);
        assert!(Receipt::from_rpc(p, &tx, &b).is_err());
    }
    #[test]
    fn no_default_values_for_bad_receipts() {
        let p = pending();
        let (tx, b) = fixture(p);
        for key in ["from", "to", "transactionHash", "blockHash", "blockNumber", "effectiveGasPrice", "gasUsed", "status", "logs"] {
            let mut corrupted = tx.clone();
            corrupted[key] = Value::Null;
            assert!(Receipt::from_rpc(p, &corrupted, &b).is_err(), "{key}");
        }
    }
    #[test]
    fn pending_and_daily_loss_survive_restart() {
        let p = pending();
        let d = std::env::temp_dir().join(format!(
            "hl-ledger-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir(&d).unwrap();
        {
            let mut j = Journal::open(&d, p.from).unwrap();
            assert!(Journal::open(&d, p.from).is_err());
            assert!(j.reserve(p, p.reserve() - 1).is_err());
            j.reserve(p, p.reserve()).unwrap();
            assert!(j.reserve(p, p.reserve()).is_err());
        }
        {
            let mut j = Journal::open(&d, p.from).unwrap();
            assert_eq!(j.pending, Some(p));
            let (mut tx, b) = fixture(p);
            tx["status"] = json!("0x0");
            j.append(Row::Confirmed(Receipt::from_rpc(p, &tx, &b).unwrap())).unwrap();
        }
        {
            let mut j = Journal::open(&d, p.from).unwrap();
            assert!(j.pending.is_none());
            assert!(j.reserve(p, p.reserve() * 2).is_err());
            let mut next = Pending { nonce: p.nonce + 1, hash: B256::with_last_byte(8), ..p };
            assert!(j.reserve(next, p.reserve()).is_err());
            next.submitted_at += 86400;
            j.reserve(next, p.reserve()).unwrap();
        }
        std::fs::remove_dir_all(d).unwrap();
    }
}
