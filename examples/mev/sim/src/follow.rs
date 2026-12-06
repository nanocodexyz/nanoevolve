//! Shadowing the live chain: every new block is replayed on evm2, every loaded strategy runs
//! after every swap and at the end of the block (a plan for the top of the next block), and
//! everything is recorded. Strategies are reloaded between blocks.
//!
//! Each plan is scored twice: its profit, and its profit under the builder auction (Titan and
//! other builders include the bundle that pays them most): a plan lands only if it paid the fee
//! recipient more than the first real transaction that went for the same pools.

use crate::chain::{Rpc, roll};
use crate::fork::SharedBackend;
use crate::sim::{self, BlockData, Competitor, Limits, Next, Outcome, TxInfo, auction_profit, competitor, run_strategy};
use crate::strategy::{Artifact, Library};
use alloy_primitives::U256;
use evm2::{env::BlockEnv, evm::Cache};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Serialize)]
struct StrategyResult {
    id: String,
    profit_eth: f64,
    auction_eth: f64,
    landed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    competitor: Option<Competitor>,
    coinbase_wei: String,
    txs_sent: usize,
    txs_dropped: usize,
    txs_reverted: usize,
    gas_used: u64,
    plan_gas: u64,
    plan_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    plan: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    swaps: Vec<alloy_primitives::Address>,
}

fn result(id: &str, o: Outcome, later: &[TxInfo]) -> StrategyResult {
    let comp = competitor(&o, later);
    let (landed, wei) = auction_profit(&o, comp.as_ref());
    StrategyResult {
        id: id.to_string(),
        profit_eth: if o.error.is_some() { 0.0 } else { o.profit_eth() },
        auction_eth: wei as f64 / 1e18,
        landed,
        competitor: comp,
        coinbase_wei: o.coinbase_wei.to_string(),
        txs_sent: o.txs_sent,
        txs_dropped: o.txs_dropped,
        txs_reverted: o.txs_reverted,
        gas_used: o.gas_used,
        plan_gas: o.plan_gas,
        plan_ms: o.plan_ms,
        error: o.error,
        notes: o.notes.into_iter().take(8).collect(),
        plan: if o.profit_wei > 0 { o.plan } else { Vec::new() },
        swaps: o.swaps,
    }
}

#[derive(Serialize)]
struct TriggerRecord {
    #[serde(flatten)]
    tx: TxInfo,
    results: BTreeMap<String, StrategyResult>,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dbg_step(what: std::fmt::Arguments<'_>) {
    if std::env::var_os("MEVSIM_DEBUG").is_some() {
        eprintln!("debug: {what}");
    }
}

fn append(path: &Path, value: &Value) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    line.push('\n');
    f.write_all(line.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Plans made on the state at the end of a block, for the top of the next one: scored once the
/// next block is known.
struct Pending {
    block: u64,
    trigger: TxInfo,
    outcomes: Vec<(String, String, Outcome)>,
}

pub fn follow(rpc: &Rpc, limits: &Limits, strategies: PathBuf, data_dir: PathBuf, from: Option<u64>, to: Option<u64>, jobs: usize) -> Result<(), String> {
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    let blocks_path = data_dir.join("blocks.jsonl");
    let top_path = data_dir.join("topblock.jsonl");
    let events_path = data_dir.join("events.jsonl");
    let mut lib = Library::new(strategies);
    let live = to.is_none();
    let mut n = match from {
        Some(n) => n,
        None => rpc.head()?,
    };
    let mut rolling: Option<(SharedBackend, u64)> = None;
    let mut pending: Option<Pending> = None;
    append(&events_path, &json!({"event": "start", "block": n, "live": live, "rpc": crate::chain::redact(&rpc.url), "time": now_secs()}))?;
    loop {
        if to.is_some_and(|t| n > t) {
            break;
        }
        let mut head = rpc.head()?;
        while head < n {
            std::thread::sleep(Duration::from_millis(250));
            head = rpc.head()?;
        }
        // Too far behind in live mode: skip to the head (the rolling cache no longer applies).
        if live && head > n + 32 {
            append(&events_path, &json!({"event": "skip", "from": n, "to": head, "time": now_secs()}))?;
            n = head;
            rolling = None;
            pending = None;
        }
        for c in lib.refresh() {
            eprintln!("mevsim: block {n}: strategy {} {} ({}){}", c.name, c.event, c.id, c.error.as_ref().map(|e| format!(": {e}")).unwrap_or_default());
            let mut v = serde_json::to_value(&c).map_err(|e| e.to_string())?;
            v["block"] = json!(n);
            v["time"] = json!(now_secs());
            append(&events_path, &v)?;
        }
        let artifacts: Arc<Vec<Artifact>> = Arc::new(lib.loaded.values().cloned().collect());
        let t0 = Instant::now();
        let data = match rpc.block(n) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("mevsim: block {n}: {e}; retrying");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let fetch_ms = t0.elapsed().as_millis() as u64;
        let (backend, rolled) = match rolling.take() {
            Some((b, last)) if last + 1 == n => (b, true),
            _ => (rpc.backend_with(&data, None), false),
        };
        let t1 = Instant::now();
        dbg_step(format_args!("block {n}: fetched, rolled {rolled}, prefetching"));
        let prefetch = crate::chain::prefetch(&backend, &data, true);
        let prefetch_ms = t1.elapsed().as_millis() as u64;
        let (summary, infos, outcomes, final_cache, error) = shadow_block(&backend, &data, &artifacts, limits, jobs);

        // Score the previous block's end-of-block plans against what happened in this block.
        if let Some(p) = pending.take()
            && p.block + 1 == n
        {
            let mut results = BTreeMap::new();
            for (name, id, o) in p.outcomes {
                results.insert(name, result(&id, o, &infos));
            }
            append(
                &top_path,
                &json!({
                    "block": n,
                    "state_after": p.block,
                    "fee_recipient": data.block.header.beneficiary,
                    "extra_data": String::from_utf8_lossy(&data.block.header.extra_data).to_string(),
                    "touched": p.trigger.touched,
                    "results": results,
                }),
            )?;
        }

        let mut triggers: Vec<TriggerRecord> = Vec::new();
        let mut by_index: BTreeMap<usize, Vec<(String, String, Outcome)>> = BTreeMap::new();
        for (i, name, id, o) in outcomes {
            by_index.entry(i).or_default().push((name, id, o));
        }
        for info in infos.iter().filter(|i| !i.swaps.is_empty()) {
            let later = &infos[info.index + 1..];
            let mut results = BTreeMap::new();
            for (name, id, o) in by_index.remove(&info.index).unwrap_or_default() {
                results.insert(name, result(&id, o, later));
            }
            triggers.push(TriggerRecord { tx: info.clone(), results });
        }

        // Plans on the state at the end of this block, for the top of the next one.
        let t2 = Instant::now();
        if let Some(cache) = &final_cache
            && !artifacts.is_empty()
        {
            let mut touched: Vec<alloy_primitives::Address> = Vec::new();
            for i in &infos {
                for p in &i.swaps {
                    if !touched.contains(p) {
                        touched.push(*p);
                    }
                }
            }
            let trigger = TxInfo {
                index: infos.len(),
                hash: data.block.header.hash,
                from: alloy_primitives::Address::ZERO,
                to: None,
                status: true,
                gas_used: 0,
                coinbase_wei: U256::ZERO,
                touched: touched.clone(),
                swaps: touched,
            };
            let next = data.next_env();
            let outcomes = run_all(&backend, &data, &next, cache, &trigger, &artifacts, limits);
            pending = Some(Pending { block: n, trigger, outcomes });
        }
        let top_ms = t2.elapsed().as_millis() as u64;

        let total_ms = t0.elapsed().as_millis() as u64;
        let mut totals: BTreeMap<String, f64> = BTreeMap::new();
        let mut auction: BTreeMap<String, f64> = BTreeMap::new();
        for t in &triggers {
            for (name, r) in &t.results {
                *totals.entry(name.clone()).or_default() += r.profit_eth.max(0.0);
                *auction.entry(name.clone()).or_default() += r.auction_eth;
            }
        }
        let line = json!({
            "block": n,
            "hash": data.block.header.hash,
            "timestamp": data.block.header.timestamp,
            "base_fee": data.block.header.base_fee_per_gas,
            "fee_recipient": data.block.header.beneficiary,
            "extra_data": String::from_utf8_lossy(&data.block.header.extra_data).to_string(),
            "txs": data.txs.len(),
            "gas_used": summary.gas_used,
            "gas_header": data.block.header.gas_used,
            "matches_header": summary.matches_header,
            "rolled": rolled,
            "lag": head.saturating_sub(n),
            "fetch_ms": fetch_ms,
            "prefetch_ms": prefetch_ms,
            "prefetch": prefetch.as_ref().err(),
            "replay_ms": summary.replay_ms,
            "top_ms": top_ms,
            "total_ms": total_ms,
            "error": error,
            "strategies": artifacts.iter().map(|a| json!({"name": a.name, "id": a.id, "commit": a.commit})).collect::<Vec<_>>(),
            "totals_eth": totals,
            "auction_eth": auction,
            "triggers": triggers,
        });
        append(&blocks_path, &line)?;
        let tot: Vec<String> = totals.iter().map(|(k, v)| format!("{k} {v:.4} ({:.4} landed)", auction.get(k).copied().unwrap_or(0.0))).collect();
        eprintln!(
            "mevsim: block {n} {} txs, {} swaps, gas {}, {} ms (replay {} ms, top {} ms){} :: {}",
            data.txs.len(),
            line["triggers"].as_array().map_or(0, Vec::len),
            if summary.matches_header == Some(true) { "ok" } else { "MISMATCH" },
            total_ms,
            summary.replay_ms,
            top_ms,
            if rolled { ", warm" } else { "" },
            tot.join(", ")
        );
        if summary.matches_header == Some(true)
            && let Some(cache) = final_cache
            && roll(&backend, &data, &cache).is_ok()
        {
            rolling = Some((backend, n));
        } else {
            pending = None;
        }
        n += 1;
    }
    Ok(())
}

/// Runs every artifact on one state, in parallel.
fn run_all(
    backend: &SharedBackend,
    data: &BlockData,
    env: &BlockEnv,
    cache: &Cache,
    trigger: &TxInfo,
    artifacts: &[Artifact],
    limits: &Limits,
) -> Vec<(String, String, Outcome)> {
    std::thread::scope(|s| {
        let handles: Vec<_> = artifacts
            .iter()
            .map(|art| s.spawn(move || (art.name.clone(), art.id.clone(), run_strategy(backend, data, env, cache, trigger, art, limits))))
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

type Shadow = (sim::ReplaySummary, Vec<TxInfo>, Vec<(usize, String, String, Outcome)>, Option<Cache>, Option<String>);

/// Replays a block, running every artifact after every swap on worker threads while the replay
/// goes on.
fn shadow_block(backend: &SharedBackend, data: &BlockData, artifacts: &Arc<Vec<Artifact>>, limits: &Limits, jobs: usize) -> Shadow {
    let results: Mutex<Vec<(usize, String, String, Outcome)>> = Mutex::new(Vec::new());
    let mut infos: Vec<TxInfo> = Vec::new();
    let (summary, cache, error) = std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<(TxInfo, Arc<Cache>)>(jobs.max(1));
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..jobs.max(1) {
            let rx = rx.clone();
            let results = &results;
            s.spawn(move || {
                loop {
                    let msg = rx.lock().unwrap().recv();
                    let Ok((info, cache)) = msg else { break };
                    for art in artifacts.iter() {
                        let o = run_strategy(backend, data, &data.env.block, &cache, &info, art, limits);
                        results.lock().unwrap().push((info.index, art.name.clone(), art.id.clone(), o));
                    }
                }
            });
        }
        let replayed = sim::replay(backend, data, |info, cache| {
            infos.push(info.clone());
            if !info.swaps.is_empty() && !artifacts.is_empty() {
                let _ = tx.send((info.clone(), Arc::new(cache.clone())));
            }
            Next::Continue
        });
        drop(tx);
        match replayed {
            Ok((s, c)) => (s, c, None),
            Err(e) => (sim::ReplaySummary::default(), None, Some(e)),
        }
    });
    (summary, infos, results.into_inner().unwrap(), cache, error)
}

/// Per-strategy totals over the last blocks of a follow run.
pub fn stats(data_dir: &Path, last: Option<u64>) -> Result<(), String> {
    #[derive(Default)]
    struct Agg {
        triggers: u64,
        profitable: u64,
        landed: u64,
        errors: u64,
        total: f64,
        auction: f64,
        best: f64,
        plan_gas: u64,
    }
    fn add(agg: &mut BTreeMap<String, Agg>, results: &Value) {
        for (name, r) in results.as_object().into_iter().flatten() {
            let a = agg.entry(name.clone()).or_default();
            a.triggers += 1;
            let p = r["profit_eth"].as_f64().unwrap_or(0.0);
            if p > 0.0 {
                a.profitable += 1;
                a.total += p;
            }
            if r["landed"] == json!(true) && p > 0.0 {
                a.landed += 1;
            }
            a.auction += r["auction_eth"].as_f64().unwrap_or(0.0);
            a.best = a.best.max(p);
            if r.get("error").is_some_and(|e| !e.is_null()) {
                a.errors += 1;
            }
            a.plan_gas = a.plan_gas.max(r["plan_gas"].as_u64().unwrap_or(0));
        }
    }
    fn table(title: &str, agg: &BTreeMap<String, Agg>) {
        println!("\n{title}\n");
        println!("| strategy | plans | profitable | land (auction) | errors | profit ETH | after auction ETH | best ETH | max plan gas |");
        println!("|---|---|---|---|---|---|---|---|---|");
        for (name, a) in agg {
            println!(
                "| {name} | {} | {} | {} | {} | {:.6} | {:.6} | {:.6} | {} |",
                a.triggers, a.profitable, a.landed, a.errors, a.total, a.auction, a.best, a.plan_gas
            );
        }
    }
    let read = |name: &str| -> Vec<Value> {
        let text = std::fs::read_to_string(data_dir.join(name)).unwrap_or_default();
        let lines: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let skip = last.map_or(0, |l| lines.len().saturating_sub(l as usize));
        lines.into_iter().skip(skip).collect()
    };
    let blocks = read("blocks.jsonl");
    let tops = read("topblock.jsonl");
    let (mut mismatches, mut swaps, mut ms) = (0u64, 0u64, 0u64);
    let first = blocks.iter().filter_map(|v| v["block"].as_u64()).min().unwrap_or(0);
    let last_block = blocks.iter().filter_map(|v| v["block"].as_u64()).max().unwrap_or(0);
    let mut after_swap: BTreeMap<String, Agg> = BTreeMap::new();
    for v in &blocks {
        ms += v["total_ms"].as_u64().unwrap_or(0);
        if v["matches_header"] != json!(true) {
            mismatches += 1;
        }
        for t in v["triggers"].as_array().into_iter().flatten() {
            swaps += 1;
            add(&mut after_swap, &t["results"]);
        }
    }
    let mut top: BTreeMap<String, Agg> = BTreeMap::new();
    for v in &tops {
        add(&mut top, &v["results"]);
    }
    println!(
        "blocks {first}..{last_block}: {} blocks ({mismatches} replay mismatches), {swaps} swap transactions, {:.0} ms per block",
        blocks.len(),
        if blocks.is_empty() { 0.0 } else { ms as f64 / blocks.len() as f64 }
    );
    table("Backruns (a plan right after each swap):", &after_swap);
    table("Top of the next block (a plan on each block's final state):", &top);
    Ok(())
}
