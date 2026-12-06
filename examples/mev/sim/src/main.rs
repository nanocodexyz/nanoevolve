//! mevsim: replays Ethereum mainnet blocks on evm2 over a forked database and runs backrun
//! strategies (EVM bytecode) after chosen transactions. It backtests a fixed scenario set for
//! nanoevolve's evaluator and shadows the live chain block by block, hot-swapping strategies.

#![allow(dead_code, unreachable_pub, missing_docs, clippy::too_many_arguments)]

mod chain;
mod follow;
mod fork;
mod live;
mod sim;
mod strategy;

use chain::Rpc;
use sim::{Limits, Next, Outcome, run_strategy};
use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};
use strategy::Artifact;

const USAGE: &str = "mevsim: evm2 block replay, backtests and live shadowing for backrun strategies

usage:
  mevsim pack <searcher-dir> <out-dir> [--name NAME]
      read a built searcher (forge out/) into <out-dir>/strategy.json (atomic, for hot reload)
  mevsim run --strategy <dir|json> --scenarios <file> [--out FILE] [--jobs N] [--only NAME,..]
      backtest: replay each scenario's block up to its trigger transaction, run the strategy
  mevsim follow --strategies <dir> --data <dir> [--from N] [--to N] [--jobs N]
      shadow every new block (or the range): replay it, run every strategy after every swap,
      record everything to <dir>/blocks.jsonl; strategies are reloaded between blocks
  mevsim live --strategy <dir> [--data DIR] [--executor ADDR] [--builders URLS] [send]
      on every new head, plan on its state for the top of the next block and sign the plan as a
      bundle from MEV_KEY; with send, eth_sendBundle it to the builders (default Titan), else
      only record it (dry run). The strategy is re-read every block
  mevsim replay <block>
      replay a block and check its gas against the header
  mevsim stats --data <dir> [--last N]
      per-strategy totals of a follow run

options:
  --rpc URLS       comma-separated JSON-RPC URLs, first that answers (default MEV_RPC)
  --cache DIR      per-block state caches for run (default MEV_CACHE or ~/.cache/mevsim; none)
  --plan-gas N     gas budget of a strategy's plan call (default 50000000)
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = real_main(args) {
        eprintln!("mevsim: {e}");
        std::process::exit(1);
    }
}

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, String)>,
}

impl Args {
    fn parse(args: Vec<String>) -> Self {
        let mut pos = Vec::new();
        let mut flags = Vec::new();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            if let Some(name) = a.strip_prefix("--") {
                let v = it.next().unwrap_or_default();
                flags.push((name.to_string(), v));
            } else {
                pos.push(a);
            }
        }
        Self { pos, flags }
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn num(&self, name: &str) -> Result<Option<u64>, String> {
        self.get(name).map(|v| v.replace('_', "").parse::<u64>().map_err(|e| format!("--{name}: {e}"))).transpose()
    }
    fn rpc(&self) -> Result<Rpc, String> {
        let urls = self.get("rpc").map(str::to_string).or_else(|| std::env::var("MEV_RPC").ok()).ok_or("set --rpc or MEV_RPC")?;
        let mut rpc = Rpc::connect(&urls)?;
        rpc.cache_dir = match self.get("cache") {
            Some("none") => None,
            Some(dir) => Some(PathBuf::from(dir)),
            None => std::env::var_os("MEV_CACHE").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/mevsim"))),
        };
        Ok(rpc)
    }
    fn limits(&self) -> Result<Limits, String> {
        let mut l = Limits::default();
        if let Some(g) = self.num("plan-gas")? {
            l.plan_gas = g;
        }
        Ok(l)
    }
}

fn real_main(args: Vec<String>) -> Result<(), String> {
    let Some(cmd) = args.first().cloned() else {
        print!("{USAGE}");
        return Ok(());
    };
    let a = Args::parse(args[1..].to_vec());
    match cmd.as_str() {
        "pack" => {
            let [src, out] = [a.pos.first(), a.pos.get(1)].map(|p| p.cloned());
            let (Some(src), Some(out)) = (src, out) else { return Err("usage: mevsim pack <searcher-dir> <out-dir>".into()) };
            let out = PathBuf::from(out);
            let name = a.get("name").map(str::to_string).unwrap_or_else(|| out.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
            let art = Artifact::from_searcher(&PathBuf::from(src), name)?;
            let path = art.save(&out)?;
            println!("{} id {} commit {}", path.display(), art.id, art.commit.as_deref().unwrap_or("-"));
            Ok(())
        }
        "run" => run(&a),
        "follow" => follow::follow(
            &{
                let mut r = a.rpc()?;
                r.cache_dir = None;
                r
            },
            &a.limits()?,
            PathBuf::from(a.get("strategies").ok_or("--strategies")?),
            PathBuf::from(a.get("data").ok_or("--data")?),
            a.num("from")?,
            a.num("to")?,
            a.num("jobs")?.unwrap_or(4) as usize,
        ),
        "live" => live::live(
            &{
                let mut r = a.rpc()?;
                r.cache_dir = None;
                r
            },
            &a.limits()?,
            live::LiveArgs {
                strategy: PathBuf::from(a.get("strategy").ok_or("--strategy")?),
                data: PathBuf::from(a.get("data").unwrap_or("mev-live")),
                executor: a.get("executor").map(|e| e.parse()).transpose().map_err(|e| format!("--executor: {e}"))?,
                send: a.pos.iter().any(|p| p == "send"),
                builders: a.get("builders").unwrap_or("https://rpc.titanbuilder.xyz").split(',').map(str::to_string).collect(),
            },
        ),
        "stats" => follow::stats(&PathBuf::from(a.get("data").ok_or("--data")?), a.num("last")?),
        "replay" => {
            let n: u64 = a.pos.first().ok_or("block number")?.parse().map_err(|e| format!("{e}"))?;
            let count = a.num("count")?.unwrap_or(1);
            let rpc = a.rpc()?;
            let mut backend: Option<fork::SharedBackend> = None;
            for b in n..n + count {
                let data = rpc.block(b)?;
                let be = match backend.take() {
                    Some(be) => be,
                    None => rpc.backend_with(&data, None),
                };
                let t = Instant::now();
                let pre = chain::prefetch(&be, &data, true);
                let pre_ms = t.elapsed().as_millis();
                let mut gas = Vec::new();
                let (s, cache) = sim::replay(&be, &data, |info, _| {
                    gas.push(info.gas_used);
                    Next::Continue
                })?;
                println!(
                    "block {b}: {} txs, gas {} (header {}), match {:?}, prefetch {pre_ms} ms ({}), replay {} ms",
                    data.txs.len(),
                    s.gas_used,
                    data.block.header.gas_used,
                    s.matches_header,
                    pre.unwrap_or_else(|e| e),
                    s.replay_ms
                );
                if s.matches_header != Some(true) {
                    let receipts: Vec<serde_json::Value> = rpc
                        .rt
                        .block_on(async {
                            use alloy_provider::Provider;
                            rpc.provider.raw_request::<_, Vec<serde_json::Value>>("eth_getBlockReceipts".into(), (format!("0x{b:x}"),)).await
                        })
                        .map_err(|e| e.to_string())?;
                    for (i, r) in receipts.iter().enumerate() {
                        let g = u64::from_str_radix(r["gasUsed"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
                        if gas.get(i) != Some(&g) {
                            println!("  first divergence at tx {i} {}: ours {:?} chain {g}", r["transactionHash"], gas.get(i));
                            break;
                        }
                    }
                    break;
                }
                if let Some(c) = cache {
                    chain::roll(&be, &data, &c)?;
                    backend = Some(be);
                }
            }
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

#[derive(serde::Deserialize)]
struct ScenarioFile {
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize, Clone)]
struct Scenario {
    name: String,
    block: u64,
    victim: Victim,
}

#[derive(serde::Deserialize, Clone)]
struct Victim {
    hash: alloy_primitives::B256,
}

#[derive(serde::Serialize)]
struct ScenarioResult {
    name: String,
    block: u64,
    trigger_index: Option<usize>,
    touched: usize,
    profit_eth: f64,
    /// Profit under the builder auction: zero when a competitor paid the builder more.
    auction_eth: f64,
    landed: bool,
    competitor: Option<sim::Competitor>,
    #[serde(flatten)]
    outcome: Outcome,
    replay_ms: u64,
    seconds: f64,
}

fn run(a: &Args) -> Result<(), String> {
    let art = Artifact::load(&PathBuf::from(a.get("strategy").ok_or("--strategy")?))?;
    let file = a.get("scenarios").ok_or("--scenarios")?;
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut set: ScenarioFile = serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))?;
    if let Some(only) = a.get("only") {
        let names: Vec<&str> = only.split(',').collect();
        set.scenarios.retain(|s| names.contains(&s.name.as_str()));
    }
    let rpc = a.rpc()?;
    let limits = a.limits()?;
    let jobs = a.num("jobs")?.unwrap_or(4).max(1) as usize;
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<ScenarioResult>>> = Mutex::new((0..set.scenarios.len()).map(|_| None).collect());
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..jobs.min(set.scenarios.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(sc) = set.scenarios.get(i) else { break };
                    let r = run_scenario(&rpc, sc, &art, &limits);
                    eprintln!(
                        "mevsim: {} {:.6} ETH{} ({:.1}s)",
                        r.name,
                        r.profit_eth,
                        r.outcome.error.as_ref().map(|e| format!(" error: {e}")).unwrap_or_default(),
                        r.seconds
                    );
                    results.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    let results: Vec<ScenarioResult> = results.into_inner().unwrap().into_iter().flatten().collect();
    let total: f64 = results.iter().map(|r| r.profit_eth).sum();
    let auction: f64 = results.iter().map(|r| r.auction_eth).sum();
    let out = serde_json::json!({
        "strategy": {"name": art.name, "id": art.id, "commit": art.commit},
        "total_eth": total,
        "auction_eth": auction,
        "landed": results.iter().filter(|r| r.landed).count(),
        "profitable": results.iter().filter(|r| r.profit_eth > 0.0).count(),
        "errors": results.iter().filter(|r| r.outcome.error.is_some()).count(),
        "seconds": t0.elapsed().as_secs_f64(),
        "scenarios": results,
    });
    let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    match a.get("out") {
        Some(path) => std::fs::write(path, text).map_err(|e| format!("{path}: {e}"))?,
        None => println!("{text}"),
    }
    eprintln!(
        "mevsim: total {total:.6} ETH ({auction:.6} ETH under the builder auction) over {} scenarios in {:.1}s",
        set.scenarios.len(),
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn run_scenario(rpc: &Rpc, sc: &Scenario, art: &Artifact, limits: &Limits) -> ScenarioResult {
    let t = Instant::now();
    let mut res = ScenarioResult {
        name: sc.name.clone(),
        block: sc.block,
        trigger_index: None,
        touched: 0,
        profit_eth: 0.0,
        auction_eth: 0.0,
        landed: false,
        competitor: None,
        outcome: Outcome::default(),
        replay_ms: 0,
        seconds: 0.0,
    };
    let data = match rpc.block(sc.block) {
        Ok(d) => d,
        Err(e) => {
            res.outcome.error = Some(e);
            return res;
        }
    };
    let Some(index) = data.index_of(sc.victim.hash) else {
        res.outcome.error = Some(format!("trigger {} not in block {}", sc.victim.hash, sc.block));
        return res;
    };
    res.trigger_index = Some(index);
    let path = rpc.cache_dir.as_ref().map(|d| d.join(format!("{}.json", sc.block - 1)));
    // A block whose prestate was fetched once has it in its cache file (marked by .prefetched).
    let marker = path.as_ref().map(|p| p.with_extension("prefetched"));
    let warm = path.as_ref().is_some_and(|p| p.is_file()) && marker.as_ref().is_some_and(|m| m.is_file());
    let backend = rpc.backend_with(&data, path);
    if !warm
        && chain::prefetch(&backend, &data, false).is_ok()
        && let Some(m) = &marker
    {
        let _ = std::fs::write(m, "");
    }
    let mut outcome = None;
    let mut later: Vec<sim::TxInfo> = Vec::new();
    let mut touched_n = 0;
    let replayed = sim::replay(&backend, &data, |info, cache| {
        if info.index < index {
            return Next::Continue;
        }
        if outcome.is_some() {
            later.push(info.clone());
            return Next::Continue;
        }
        touched_n = info.touched.len();
        if std::env::var_os("MEVSIM_DEBUG").is_some() {
            use evm2::evm::DatabaseRef;
            for a in &info.touched {
                let cached = cache.storage.get(a).and_then(|s| s.slots.get(&alloy_primitives::U256::ZERO).copied());
                let remote = backend.get_storage(a, &alloy_primitives::U256::ZERO.into()).ok();
                eprintln!("debug: {a} slot0 overlay {cached:?} remote {remote:?} account cached {}", cache.accounts.contains_key(a));
            }
        }
        outcome = Some(run_strategy(&backend, &data, &data.env.block, cache, info, art, limits));
        // Keep replaying to see who competed for the same pools after the trigger.
        Next::Continue
    });
    match replayed {
        Ok((summary, _)) => res.replay_ms = summary.replay_ms,
        Err(e) => res.outcome.error = Some(format!("replay: {e}")),
    }
    res.touched = touched_n;
    if let Some(o) = outcome {
        res.profit_eth = if o.error.is_some() { 0.0 } else { o.profit_eth() };
        res.competitor = sim::competitor(&o, &later);
        let (landed, wei) = sim::auction_profit(&o, res.competitor.as_ref());
        res.landed = landed;
        res.auction_eth = wei as f64 / 1e18;
        res.outcome = o;
    }
    res.seconds = t.elapsed().as_secs_f64();
    res
}
