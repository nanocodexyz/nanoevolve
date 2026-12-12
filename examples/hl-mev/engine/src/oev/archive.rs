//! Reconstruct the parent plus one published RedStone price. Never replay
//! signatures or reuse the winning solver's operation, route or borrow size.
use super::{EXECUTOR, MARKET, MORPHO, ORACLE, PROBE};
use crate::limits::addrs::{USDC, USDT0, WHYPE};
use crate::live::discovery::{Call3, MULTICALL3_ADDR, SEED_HYPEREVM_POOLS, aggregate3Call};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256, hex, keccak256};
use alloy_sol_types::SolCall;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};

const BLUE_EXECUTOR: Address = address!("f2314753fa7f6cdcc4d27cc6755077a68a6e2fe9");
const BLUE_ORACLE: Address = address!("24c8964338deb5204b096039147b8e8c3aea42cc");
const BLUE_LIQ: B256 = b256!("a4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41");
const PRICE: B256 = b256!("f36866d965ee70c8632ff558f5cf8d41ee9ca1d0d0bc7700786e57be60747390");
const LIQUIDATION: B256 = b256!("e413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286");
const UNDERPAID: B256 = b256!("5fa61a7ed4ee64c881a765a1b5760912e5336e367ccbbfdbeb9c1acf686ec147");
const SETTLED: B256 = b256!("c62c10a96971ea1b9e460923a96f44a6c91d109aeb8efb9cf3c6eca752941a95");
// RedStone MultiFeedAdapterWithoutRounds.DataFeedsStorage. Check the
// packed timestamp and price against the receipt, not just the slot address.
const STORAGE: B256 = b256!("5e9fb4cb0eb3c2583734d3394f30bb14b241acb9b3a034f7e7ba1a62db4370f1");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    log_index: U256,
    address: Address,
    topics: Vec<B256>,
    data: Bytes,
    transaction_hash: B256,
    block_hash: B256,
    #[serde(default)]
    removed: bool,
}

impl Entry {
    fn word(&self, i: usize) -> Result<U256, String> {
        let s = self.data.get(i * 32..(i + 1) * 32).ok_or("missing event word")?;
        Ok(U256::from_be_slice(s))
    }
    fn token(&self, i: usize) -> Result<Address, String> {
        let a = self.topics.get(i).ok_or("missing indexed address")?;
        if a[..12].iter().any(|b| *b != 0) {
            return Err("invalid indexed address".into());
        }
        Ok(Address::from_word(*a))
    }
}

pub(super) struct Rpc<'a> {
    url: &'a str,
    client: reqwest::Client,
}

impl<'a> Rpc<'a> {
    pub fn open(url: &'a str) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "failed to create client")?;
        Ok(Self { url, client })
    }
    pub async fn read(&self, method: &str, params: Value) -> Result<Value, String> {
        if !matches!(
            method,
            "eth_chainId" | "eth_getBlockByNumber" | "eth_getTransactionReceipt" | "eth_getStorageAt" | "eth_getLogs" | "eth_call" | "debug_traceCall"
        ) {
            return Err("not a replay method".into());
        }
        let mut r = self
            .client
            .post(self.url)
            .json(&json!({"jsonrpc":"2.0","method":method,"params":params,"id":1}))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| format!("{method}: network error"))?;
        let mut data = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|_| format!("{method}: response interrupted"))? {
            if data.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err("archive response too large".into());
            }
            data.extend_from_slice(&chunk);
        }
        let mut v: Value = serde_json::from_slice(&data).map_err(|_| format!("{method}: invalid json"))?;
        if v["id"] != 1 {
            return Err("unexpected RPC response id".into());
        }
        if let Some(e) = v.get("error") {
            // Only a genuine EVM revert may be treated as an unworkable route.
            // An archive outage is not an economic result.
            if method == "eth_call" && e["message"].as_str().is_some_and(|s| s.starts_with("execution reverted")) {
                return Err("revert".into());
            }
            return Err(format!("{method}: RPC code {}", e["code"].as_i64().unwrap_or(-1)));
        }
        if v["result"].is_null() {
            return Err(format!("{method}: no result"));
        }
        Ok(v["result"].take())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    transaction_hash: B256,
    block_hash: B256,
    block_number: U256,
    effective_gas_price: U256,
    status: U256,
    to: Address,
    logs: Vec<Entry>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    hash: B256,
    parent_hash: B256,
    number: U256,
    timestamp: U256,
    transactions: Vec<B256>,
}

pub(super) struct Case {
    pub blue_id: Option<B256>,
    pub height: u64,
    pub time: u64,
    pub parent: B256,
    pub hash: B256,
    pub user: Address,
    pub debt: Address,
    pub collateral: Address,
    pub paid: u128,
    pub seized: u128,
    pub winning_bid: u128,
    pub gas_price: u128,
    pub earlier: BTreeSet<Address>,
    state: Value,
}

pub(super) fn narrow(w: U256) -> Result<u128, String> {
    w.try_into().map_err(|_| "amount exceeds supported range".into())
}

fn check_slot(word: B256, price: U256, time: u64) -> Result<(), String> {
    let v = U256::from_be_bytes(word.0);
    let stamp = (v >> 48usize) & U256::from((1u64 << 48) - 1);
    if price.is_zero() || stamp != U256::from(time) || v >> 96usize != price {
        return Err("oracle storage does not match the update event".into());
    }
    Ok(())
}
fn event(logs: &[Entry], addr: Address, topic: B256) -> Result<&Entry, String> {
    let mut matches = logs.iter().filter(|l| l.address == addr && l.topics.first() == Some(&topic));
    let log = matches.next().ok_or("missing required event")?;
    if matches.next().is_some() {
        return Err("multiple matching events; not a single liquidation".into());
    }
    Ok(log)
}
pub(super) fn raw(v: Value) -> Result<Bytes, String> {
    serde_json::from_value(v).map_err(|_| "invalid bytes from RPC".into())
}
// HyperEVM nodes may omit system transactions from the block's transaction
// list, while including their logs. Compare global positions from ONE complete
// log stream. Match the entire target receipt by hash and ordered event payload,
// never by comparing indices across RPC methods.
fn earlier_events(mut logs: Vec<Entry>, receipt: &[Entry], hash: B256, tx: B256) -> Result<BTreeSet<Address>, String> {
    if receipt.is_empty() {
        return Err("empty target receipt".into());
    }
    logs.sort_unstable_by_key(|l| l.log_index);
    if logs.iter().enumerate().any(|(i, l)| l.removed || l.block_hash != hash || l.log_index != U256::from(i)) {
        return Err("inconsistent or incomplete block logs".into());
    }
    let first = logs.iter().position(|l| l.transaction_hash == tx).ok_or("receipt absent from block logs")?;
    let rest = &logs[first..];
    if rest.len() < receipt.len()
        || rest[..receipt.len()]
            .iter()
            .zip(receipt)
            .any(|(a, b)| a.transaction_hash != tx || a.address != b.address || a.topics != b.topics || a.data != b.data)
        || rest[receipt.len()..].iter().any(|l| l.transaction_hash == tx)
    {
        return Err("receipt disagrees with block logs".into());
    }
    Ok(logs[..first].iter().map(|l| l.address).collect())
}

impl Case {
    pub async fn fetch(rpc: &Rpc<'_>, tx: B256) -> Result<Self, String> {
        if rpc.read("eth_chainId", json!([])).await? != "0x3e7" {
            return Err("expected chain 999".into());
        }
        let r: Receipt = serde_json::from_value(rpc.read("eth_getTransactionReceipt", json!([tx])).await?).map_err(|_| "invalid receipt")?;
        if r.status != U256::ONE
            || ![EXECUTOR, BLUE_EXECUTOR].contains(&r.to)
            || r.transaction_hash != tx
            || r.logs.iter().any(|l| l.removed || l.transaction_hash != tx || l.block_hash != r.block_hash)
        {
            return Err("expected a confirmed lending auction receipt".into());
        }
        let height: u64 = r.block_number.try_into().map_err(|_| "invalid height")?;
        let tag = format!("0x{height:x}");
        let head: Header = serde_json::from_value(rpc.read("eth_getBlockByNumber", json!([tag, false])).await?).map_err(|_| "invalid header")?;
        if height == 0 || head.hash != r.block_hash || head.number != r.block_number {
            return Err("noncanonical receipt".into());
        }
        let time: u64 = head.timestamp.try_into().map_err(|_| "invalid timestamp")?;
        if !head.transactions.contains(&tx) {
            return Err("transaction missing from block".into());
        }
        let logs: Vec<Entry> =
            serde_json::from_value(rpc.read("eth_getLogs", json!([{"fromBlock":tag,"toBlock":tag}])).await?).map_err(|_| "invalid block logs")?;
        let earlier = earlier_events(logs, &r.logs, head.hash, tx)?;
        let win = event(&r.logs, r.to, SETTLED)?;
        if win.word(0)?.is_zero() || r.logs.iter().any(|l| l.address == r.to && l.topics.first() == Some(&UNDERPAID)) {
            return Err("incomplete bid settlement".into());
        }
        // A single oracle can serve both lending protocols. The executor
        // identifies the price adapter, not which loan was closed.
        let adapter = if r.to == BLUE_EXECUTOR { BLUE_ORACLE } else { ORACLE };
        let mut lending = r
            .logs
            .iter()
            .filter(|l| (l.address == MORPHO && l.topics.first() == Some(&BLUE_LIQ)) || (l.address == MARKET && l.topics.first() == Some(&LIQUIDATION)));
        let liq = lending.next().ok_or("missing liquidation event")?;
        if lending.next().is_some() {
            return Err("multiple matching events; not a single liquidation".into());
        }
        let (blue_id, debt, collateral) = if liq.address == MORPHO {
            let l = liq;
            let id = *l.topics.get(1).ok_or("missing market id")?;
            let call = super::idToMarketParamsCall { id };
            let args = json!([{"to":MORPHO,"data":hex::encode_prefixed(call.abi_encode())},format!("0x{:x}",height-1)]);
            let params = raw(rpc.read("eth_call", args).await?)?;
            if params.len() != 160 || keccak256(&params) != id {
                return Err("unknown Morpho market".into());
            }
            let m = super::idToMarketParamsCall::abi_decode_returns(&params).map_err(|_| "invalid market parameters")?;
            (Some(id), m.debt, m.collateral)
        } else {
            let l = liq;
            if l.word(3)? != U256::ZERO {
                return Err("expected transferable collateral, not aTokens".into());
            }
            (None, l.token(2)?, l.token(1)?)
        };
        let oracle = event(&r.logs, adapter, PRICE)?;
        if collateral.is_zero() || collateral == debt || ![USDC, USDT0, WHYPE].contains(&debt) {
            return Err("expected transferable collateral and USDC/USDT0/WHYPE debt".into());
        }
        let mut key = [0u8; 64];
        key[..32].copy_from_slice(&oracle.word(1)?.to_be_bytes::<32>());
        key[32..].copy_from_slice(&STORAGE.0);
        let slot = keccak256(key);
        let word: B256 = serde_json::from_value(rpc.read("eth_getStorageAt", json!([adapter, slot, tag])).await?).map_err(|_| "invalid oracle slot")?;
        if oracle.word(2)? != head.timestamp {
            return Err("oracle event from another timestamp".into());
        }
        check_slot(word, oracle.word(0)?, time)?;
        let state = json!({(adapter.to_string()):{"stateDiff":{(slot.to_string()):word}}});
        Ok(Self {
            blue_id,
            height,
            time,
            parent: head.parent_hash,
            hash: head.hash,
            user: liq.token(3)?,
            debt,
            collateral,
            paid: narrow(liq.word(0)?)?,
            seized: narrow(liq.word(if blue_id.is_some() { 2 } else { 1 })?)?,
            winning_bid: narrow(win.word(0)?)?,
            gas_price: narrow(r.effective_gas_price)?,
            earlier,
            state,
        })
    }

    pub fn code(&self) -> &'static str {
        if self.blue_id.is_some() { super::BLUE_HEX } else { super::PROBE_HEX }
    }
    pub fn overrides(&self, code: &str) -> Value {
        let mut v = self.state.clone();
        v[PROBE.to_string()] = json!({"code":code.trim()});
        v
    }
    pub fn parent_tag(&self) -> String {
        format!("0x{:x}", self.height - 1)
    }
    pub fn block(&self) -> Value {
        json!({"number":format!("0x{:x}",self.height),"time":format!("0x{:x}",self.time)})
    }
    pub fn conflict(&self, legs: &[super::Leg]) -> bool {
        [MARKET, MORPHO, ORACLE, BLUE_ORACLE].iter().any(|p| self.earlier.contains(p)) || legs.iter().any(|l| self.earlier.contains(&l.pool))
    }

    pub async fn pools(&self, rpc: &Rpc<'_>, catalog: &[Address]) -> Result<(Vec<Address>, Vec<Address>), String> {
        // Check metadata in the same parent snapshot as the liquidation. No
        // historical size or winning path participates in pool selection.
        let mut pools = SEED_HYPEREVM_POOLS.to_vec();
        pools.extend_from_slice(&[address!("422e586c906eb241f784b4f5a633c2c7e59a2f54"), address!("e712d505572b3f84c1b4deb99e1beab9dd0e23c9")]);
        if catalog.len() > 256 {
            return Err("at most 256 catalog pools".into());
        }
        pools.extend_from_slice(catalog);
        pools.sort_unstable();
        pools.dedup();
        let mut calls = Vec::new();
        let mut add = |target, code: [u8; 4]| calls.push(Call3 { target, allowFailure: true, callData: code.to_vec().into() });
        use crate::live::discovery::{liquidityCall, tickSpacingCall, token0Call, token1Call};
        use crate::live::snapshot::{getBlockNumberCall, getCurrentBlockTimestampCall, getLastBlockHashCall};
        for id in [getBlockNumberCall::SELECTOR, getLastBlockHashCall::SELECTOR, getCurrentBlockTimestampCall::SELECTOR] {
            add(MULTICALL3_ADDR, id);
        }
        for &p in &pools {
            for id in [token0Call::SELECTOR, token1Call::SELECTOR, tickSpacingCall::SELECTOR, liquidityCall::SELECTOR] {
                add(p, id);
            }
        }
        let data = hex::encode_prefixed(aggregate3Call { calls }.abi_encode());
        let reply = raw(rpc.read("eth_call", json!([{"to":MULTICALL3_ADDR,"data":data},self.parent_tag(),{},self.block()])).await?)?;
        let a = aggregate3Call::abi_decode_returns(&reply).map_err(|_| "pool metadata decode")?;
        let word = |i: usize| -> Option<U256> {
            let z = a.get(i)?;
            if z.success && z.returnData.len() == 32 { Some(U256::from_be_slice(&z.returnData)) } else { None }
        };
        if a.len() != pools.len() * 4 + 3
            || word(0) != Some(U256::from(self.height))
            || word(1) != Some(U256::from_be_bytes(self.parent.0))
            || word(2) != Some(U256::from(self.time))
        {
            return Err("provider did not reproduce the requested block context".into());
        }
        let mut repay = Vec::new();
        let mut sell = Vec::new();
        let id = |t: Address| U256::from_be_slice(t.as_slice());
        for (i, p) in pools.into_iter().enumerate() {
            let n = 3 + 4 * i;
            let (Some(a), Some(b), Some(spacing), Some(liq)) = (word(n), word(n + 1), word(n + 2), word(n + 3)) else { continue };
            if spacing.is_zero() || spacing >= U256::from(1 << 23) || liq.is_zero() || a >= b {
                continue;
            }
            let row = (std::cmp::Reverse(liq), p);
            if (a, b) == (id(WHYPE), id(self.debt)) {
                repay.push(row);
            }
            if (a, b) == (id(WHYPE.min(self.collateral)), id(WHYPE.max(self.collateral))) {
                sell.push(row);
            }
        }
        let top = |mut v: Vec<(std::cmp::Reverse<U256>, Address)>| {
            v.sort_unstable();
            v.into_iter().take(super::route::POOLS).map(|(_, p)| p).collect()
        };
        Ok((top(repay), top(sell)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_logs_do_not_shift_the_target() {
        let block = B256::repeat_byte(1);
        let tx = B256::repeat_byte(2);
        let item = |hash: B256, index: u64, who: Address| Entry {
            transaction_hash: hash,
            block_hash: block,
            log_index: U256::from(index),
            address: who,
            topics: vec![PRICE],
            data: Bytes::new(),
            removed: false,
        };
        let r = [item(tx, 0, ORACLE)];
        let sys = B256::repeat_byte(3);
        let logs = vec![item(tx, 1, ORACLE), item(sys, 0, MORPHO)];
        let prior = earlier_events(logs, &r, block, tx).unwrap();
        assert_eq!(prior, BTreeSet::from([MORPHO]));
        assert!(earlier_events(vec![item(tx, 1, ORACLE)], &r, block, tx).is_err());
        assert!(earlier_events(vec![item(tx, 0, MORPHO)], &r, block, tx).is_err());
    }
    #[test]
    fn exact_oracle_value_and_time_required() {
        let price = U256::from(710200013u64);
        let t = 12345;
        let v = (price << 96usize) | (U256::from(t) << 48usize) | U256::from(t * 1000);
        let slot = B256::from(v.to_be_bytes::<32>());
        assert!(check_slot(slot, price, t).is_ok());
        assert!(check_slot(slot, price + U256::ONE, t).is_err());
        assert!(check_slot(slot, price, t + 1).is_err());
    }
}
