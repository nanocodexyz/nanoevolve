//! Live operation: on every new head, plan on its final state for the top of the next block and
//! hand the plan to Titan as a bundle (eth_sendBundle). Without --send it only signs and records
//! the bundles, so a strategy can run against the live chain with no funds at risk.
//!
//! The strategy is re-read from its directory before every block, so a new version (such as a
//! nanoevolve best that promote.sh packed) takes over from the next block on, without a restart.

use crate::chain::Rpc;
use crate::sim::{self, BlockData, Limits, TxInfo, run_strategy};
use crate::strategy::Artifact;
use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::{BlockId, eip2718::Encodable2718};
use alloy_network::TxSignerSync;
use alloy_primitives::{Address, B256, TxKind, U256};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub struct LiveArgs {
    pub strategy: PathBuf,
    pub data: PathBuf,
    /// The executor deployed on mainnet, owned by the key: what the signed calls go to.
    pub executor: Option<Address>,
    pub send: bool,
    pub builders: Vec<String>,
}

pub fn live(rpc: &Rpc, limits: &Limits, args: LiveArgs) -> Result<(), String> {
    std::fs::create_dir_all(&args.data).map_err(|e| e.to_string())?;
    let log = args.data.join("bundles.jsonl");
    // The signing key comes from the environment only (never a flag, never logged). Without one a
    // throwaway key signs, which is enough for a dry run.
    let signer: PrivateKeySigner = match std::env::var("MEV_KEY") {
        Ok(k) => k.trim().parse().map_err(|_| "MEV_KEY is not a private key".to_string())?,
        Err(_) if args.send => return Err("--send needs MEV_KEY".into()),
        Err(_) => PrivateKeySigner::random(),
    };
    if args.send && args.executor.is_none() {
        return Err("--send needs --executor (the FlashArb the key deployed)".into());
    }
    let me = signer.address();
    let mut last = rpc.head()?;
    let mut sent: Vec<(u64, Vec<B256>)> = Vec::new();
    eprintln!("mevsim live: searcher {me}, {} mode, from block {last}", if args.send { "SEND" } else { "dry-run" });
    loop {
        let head = rpc.head()?;
        if head <= last {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        last = head;
        let t0 = Instant::now();
        let art = match Artifact::load(&args.strategy) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("mevsim live: strategy: {e}");
                continue;
            }
        };
        // Bundles for the previous head: did they land?
        let block = rpc.block(head)?;
        let hashes: Vec<B256> = block.txs.iter().map(|t| *t.inner().tx_hash()).collect();
        for (target, ours) in sent.iter().filter(|(t, _)| *t == head) {
            let landed = ours.iter().filter(|h| hashes.contains(h)).count();
            append(
                &log,
                &json!({"event": "result", "block": target, "landed": landed, "of": ours.len(),
                "fee_recipient": block.block.header.beneficiary,
                "extra_data": String::from_utf8_lossy(&block.block.header.extra_data).to_string()}),
            )?;
        }
        sent.retain(|(t, _)| *t > head);

        // Plan on the state after the head.
        let mut data = BlockData::new(block.block.clone());
        data.state_hash = data.block.header.hash;
        let backend = rpc.backend_at(&data);
        let receipts: Vec<Value> =
            rpc.rt.block_on(rpc.provider.raw_request::<_, Vec<Value>>("eth_getBlockReceipts".into(), (format!("0x{head:x}"),))).map_err(|e| e.to_string())?;
        let mut touched: Vec<Address> = Vec::new();
        for r in &receipts {
            for l in r["logs"].as_array().into_iter().flatten() {
                let topic = l["topics"][0].as_str().unwrap_or("");
                let addr: Address = l["address"].as_str().and_then(|a| a.parse().ok()).unwrap_or_default();
                if sim::is_swap_topic(topic) && !touched.contains(&addr) {
                    touched.push(addr);
                }
            }
        }
        let trigger = TxInfo {
            index: data.txs.len(),
            hash: data.block.header.hash,
            from: Address::ZERO,
            to: None,
            status: true,
            gas_used: 0,
            coinbase_wei: U256::ZERO,
            touched: touched.clone(),
            swaps: touched,
        };
        let env = data.next_env();
        let out = run_strategy(&backend, &data, &env, &evm2::evm::Cache::default(), &trigger, &art, limits);
        let plan_ms = t0.elapsed().as_millis() as u64;
        let mut record = json!({
            "event": "plan", "state_after": head, "target": head + 1, "strategy": art.name, "id": art.id,
            "profit_eth": out.profit_eth(), "bid_wei": out.coinbase_wei.to_string(), "error": out.error,
            "notes": out.notes, "ms": plan_ms,
        });
        if out.error.is_some() || out.profit_wei <= 0 || out.calls.is_empty() {
            append(&log, &record)?;
            continue;
        }
        // Sign the plan's calls from the key, to the deployed executor (the sim's executor in a dry run).
        let nonce = rpc.rt.block_on(async { rpc.provider.get_transaction_count(me).await }).map_err(|e| e.to_string())?;
        let max_fee = env.basefee.saturating_mul(U256::from(2)).to::<u128>();
        let mut raw = Vec::new();
        let mut ours = Vec::new();
        for (i, (to, input, gas)) in out.calls.iter().enumerate() {
            let mut tx = TxEip1559 {
                chain_id: 1,
                nonce: nonce + i as u64,
                gas_limit: gas * 13 / 10,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: limits.tip,
                to: TxKind::Call(args.executor.unwrap_or(*to)),
                value: U256::ZERO,
                access_list: Default::default(),
                input: input.clone(),
            };
            let sig = signer.sign_transaction_sync(&mut tx).map_err(|e| e.to_string())?;
            let env = TxEnvelope::Eip1559(tx.into_signed(sig));
            ours.push(*env.tx_hash());
            raw.push(format!("0x{}", alloy_primitives::hex::encode(env.encoded_2718())));
        }
        let bundle = json!({"txs": raw, "blockNumber": format!("0x{:x}", head + 1)});
        record["bundle_txs"] = json!(ours);
        if args.send {
            let mut answers = Vec::new();
            for url in &args.builders {
                answers.push(send_bundle(rpc, url, &bundle).unwrap_or_else(|e| json!({"error": e})));
            }
            record["sent"] = json!(answers);
            sent.push((head + 1, ours));
        } else {
            record["bundle"] = bundle;
        }
        append(&log, &record)?;
        eprintln!(
            "mevsim live: block {head}: plan {:.6} ETH, bid {} wei, {} txs, {} ms{}",
            out.profit_eth(),
            out.coinbase_wei,
            out.calls.len(),
            plan_ms,
            if args.send { ", sent" } else { ", dry run" }
        );
    }
}

fn send_bundle(rpc: &Rpc, url: &str, bundle: &Value) -> Result<Value, String> {
    let client = alloy_rpc_client::RpcClient::new_http(url.parse().map_err(|e| format!("{e}"))?);
    rpc.rt.block_on(client.request::<_, Value>("eth_sendBundle", (bundle.clone(),))).map_err(|e| e.to_string())
}

fn append(path: &std::path::Path, v: &Value) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
    writeln!(f, "{v}").map_err(|e| e.to_string())
}

#[allow(unused)]
fn _assert(_: BlockId) {}
