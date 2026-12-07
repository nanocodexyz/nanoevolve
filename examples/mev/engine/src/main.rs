//! mevbot: TigerStyle Ethereum mainnet atomic-arbitrage engine on evm2 + Solar.

use alloy_primitives::{Address, B256, Bytes, Log, U256};
use alloy_provider::Provider;
use mevbot::{
    dst,
    landing::{
        AuctionModel, BuilderSet, BundleIntent, LandingClient, Ledger, LedgerRecord, MissReason,
        SafetyConfig, SafetyGuard, SearcherSigner, SendMode, SimVerification,
        titan::{BundleRequest, FlashbotsAuth, TxParams, sign_eip1559},
    },
    limits::{addrs, MAX_CALLS_PER_PLAN, MAX_STEPS_PER_TX},
    state::{
        discovery::{self, ChainRpc, DiscoveryConfig},
        replay::{self, Next, Replayer, TxInfo},
        updater::{GraphUpdater, UpdateResult, topics},
        verify::{BundleVerifier, CandidateTx, Executor, VerifyResult},
    },
    strategy::{self, ParamsReloader, SearchArena, StrategyParams},
    types::{PlanContext, PlannedRoute},
    venues::{ExactVenueMath, encode::encode_execute_and_bid},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "mevbot: TigerStyle Ethereum mainnet MEV engine (evm2 + Solar + DST)

usage:
  mevbot dst [--seeds N] [--ticks N]
  mevbot replay <block> [--count N] [--rpc URLS]
  mevbot backtest --scenarios <file> [--rpc URLS] [--params FILE] [--out FILE] [--lookback N] [--only NAME,..] [--executor-json FILE]
  mevbot shadow --data <dir> [--rpc URLS] [--params FILE] [--from N] [--blocks N] [--lookback N] [--executor-json FILE]
  mevbot live --data <dir> [--rpc URLS] [--params FILE] [--executor ADDR] [--builders URLS] [--max-daily-loss-eth F] [send]
  mevbot stats --data <dir>
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = real_main(args) {
        eprintln!("mevbot: {e}");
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
    fn rpc_urls(&self) -> Result<String, String> {
        self.get("rpc")
            .map(str::to_string)
            .or_else(|| std::env::var("MEV_RPC").ok())
            .ok_or_else(|| "set --rpc or MEV_RPC".to_string())
    }
}

fn load_executor_initcode(path: Option<&str>) -> Result<Bytes, String> {
    let candidates: Vec<PathBuf> = match path {
        Some(p) => vec![PathBuf::from(p)],
        None => vec![
            PathBuf::from("examples/mev/contracts/out/FlashArb.json"),
            PathBuf::from("../contracts/out/FlashArb.json"),
            PathBuf::from("contracts/out/FlashArb.json"),
        ],
    };
    for p in candidates {
        if p.is_file() {
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
            let hex = v["bytecode"].as_str()
                .or_else(|| v["bytecode"]["object"].as_str())
                .ok_or_else(|| format!("{}: missing bytecode", p.display()))?;
            return hex.parse::<Bytes>().map_err(|e| format!("{}: {e}", p.display()));
        }
    }
    Err("FlashArb.json not found; run examples/mev/contracts/build_solar.sh or pass --executor-json".into())
}

fn load_params(path: Option<&str>) -> Result<StrategyParams, String> {
    match path {
        Some(p) => strategy::hot_reload::read_params(Path::new(p)).map_err(|e| format!("{p}: {e:?}")),
        None => Ok(StrategyParams::default()),
    }
}

fn default_discovery_cfg(lookback: u64) -> DiscoveryConfig {
    DiscoveryConfig {
        lookback_blocks: lookback,
        cap_v2: 220,
        cap_v3: 220,
        cap_v4: 96,
        cap_curve: 50,
        cap_balancer: 24,
        cap_vault: 24,
        tick_words: 3,
        ..DiscoveryConfig::default()
    }
}

fn auction_expected(profit_wei: i128, coinbase_wei: U256, competitor_wei: Option<U256>) -> (bool, i128) {
    if competitor_wei.is_some_and(|c| coinbase_wei <= c) {
        return (false, 0);
    }
    if profit_wei <= 0 {
        return (true, profit_wei);
    }
    let paid = f64::from(coinbase_wei);
    let kept = profit_wei as f64;
    let share = paid / (paid + kept);
    let p = 1.0 / (1.0 + (-(share - 0.80) / 0.05).exp());
    (p >= 0.5, (kept * p) as i128)
}

fn route_pools(route: &PlannedRoute) -> Vec<Address> {
    let mut out = Vec::with_capacity(route.step_count);
    for i in 0..route.step_count.min(MAX_STEPS_PER_TX) {
        let a = route.steps[i].pool;
        if !out.contains(&a) { out.push(a); }
    }
    out
}

fn is_swap_log(log: &Log) -> bool {
    let Some(t0) = log.topics().first() else { return false };
    *t0 == topics::v2_sync()
        || *t0 == topics::v3_swap()
        || *t0 == topics::v4_swap()
        || *t0 == alloy_primitives::b256!("0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822")
        || *t0 == alloy_primitives::b256!("0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140")
        || *t0 == alloy_primitives::b256!("0xb2e76ae99761dc136e598d4a629bb347eccb9532a5f8bbd72c18467c3c34cc98")
        || *t0 == alloy_primitives::b256!("0x143f1f8e861fbdeddd5b46e844b7d3ac7b86a122f36e8c463859ee6811b1f29c")
        || *t0 == alloy_primitives::b256!("0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b")
}

fn real_main(args: Vec<String>) -> Result<(), String> {
    let Some(cmd) = args.first().cloned() else {
        print!("{USAGE}");
        return Ok(());
    };
    let a = Args::parse(args[1..].to_vec());
    match cmd.as_str() {
        "dst" => cmd_dst(&a),
        "replay" => cmd_replay(&a),
        "backtest" => cmd_backtest(&a),
        "shadow" => cmd_shadow(&a),
        "live" => cmd_live(&a),
        "stats" => cmd_stats(&a),
        "-h" | "--help" | "help" => { print!("{USAGE}"); Ok(()) }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

/// Consensus-level DST (--seeds/--ticks) followed by the full-pipeline multi-venue DST
/// (--pipeline-seeds/--pipeline-ticks): real graph, updater, planner, safety guard and reloader
/// against a simulated market, reorgs and chain-truth oracle. Both must report zero failed seeds.
fn cmd_dst(a: &Args) -> Result<(), String> {
    let seeds = a.num("seeds")?.unwrap_or(25);
    let ticks = a.num("ticks")?.unwrap_or(2000);
    let pipeline_seeds = a.num("pipeline-seeds")?.unwrap_or(4);
    let pipeline_ticks = a.num("pipeline-ticks")?.unwrap_or(60);
    let t0 = Instant::now();
    let report = dst::run_dst_suite(seeds, ticks);
    let ms = t0.elapsed().as_millis();
    println!("{}", serde_json::to_string_pretty(&json!({
        "seeds": report.seed_count,
        "ticks_per_seed": report.ticks_per_seed,
        "total_ticks": report.total_ticks,
        "total_reorgs": report.total_reorgs_handled,
        "total_bundles_sent": report.total_bundles_sent,
        "total_bundles_landed": report.total_bundles_landed,
        "failed_seeds": report.failed_seeds,
        "invariant_checks": report.total_invariant_checks,
        "aggregate_hash": format!("0x{:016x}", report.aggregate_hash),
        "elapsed_ms": ms,
    })).unwrap());
    assert_eq!(report.failed_seeds, 0, "DST invariant violation!");

    // The pipeline keeps multi-MiB planner arrays on the stack: give it a big one.
    let t1 = Instant::now();
    let pipeline = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || dst::run_pipeline_dst_suite(pipeline_seeds, pipeline_ticks, &dst::PipelineConfig::small()))
        .map_err(|e| format!("pipeline dst thread: {e}"))?
        .join()
        .map_err(|_| "pipeline dst panicked".to_string())?;
    println!("{}", serde_json::to_string_pretty(&json!({
        "pipeline_seeds": pipeline.seed_count,
        "pipeline_ticks_per_seed": pipeline.ticks_per_seed,
        "pipeline_total_ticks": pipeline.total_ticks,
        "plans": pipeline.plans,
        "routes": pipeline.routes,
        "sends": pipeline.sends,
        "landed": pipeline.landed,
        "reorgs": pipeline.reorgs,
        "tick_evictions": pipeline.tick_evictions,
        "engine_allocs": pipeline.engine_allocs,
        "failed_seeds": pipeline.failed_seeds,
        "invariant_checks": pipeline.invariant_checks,
        "aggregate_hash": format!("0x{:016x}", pipeline.aggregate_hash),
        "elapsed_ms": t1.elapsed().as_millis(),
    })).unwrap());
    if let Some((seed, why)) = &pipeline.first_failure {
        eprintln!("pipeline DST first failure: seed 0x{seed:016x}: {why}");
    }
    assert_eq!(pipeline.failed_seeds, 0, "pipeline DST invariant violation!");
    Ok(())
}

fn cmd_replay(a: &Args) -> Result<(), String> {
    let n: u64 = a.pos.first().ok_or("block number")?.parse().map_err(|e| format!("{e}"))?;
    let count = a.num("count")?.unwrap_or(1);
    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let mut replayer = Replayer::new(&rpc, n);
    for _ in 0..count {
        let rep = replayer.step(|_, _, _| Next::Continue)?;
        println!(
            "block {}: {} txs, gas {} (header {}), match {}, prefetch {} ms, replay {} ms",
            rep.number, rep.txs, rep.gas_used, rep.header_gas_used, rep.matches_header, rep.prefetch_ms, rep.replay_ms
        );
        if !rep.matches_header {
            return Err(format!("block {} gas mismatch", rep.number));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct ScenarioFile {
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize, Clone)]
struct Scenario {
    name: String,
    block: u64,
    victim: Victim,
}

#[derive(Deserialize, Clone)]
struct Victim {
    hash: B256,
}

#[derive(Serialize)]
struct BacktestRow {
    name: String,
    block: u64,
    pools: usize,
    edges: usize,
    plan_us: u64,
    verify_us: u64,
    cycles_evaluated: u32,
    route_steps: usize,
    sim_gross_eth: f64,
    profit_eth: f64,
    auction_eth: f64,
    bid_eth: f64,
    rival_bid_eth: Option<f64>,
    gas_used: u64,
    landed: bool,
    verified: bool,
    error: Option<String>,
}

/// Tries executing planned routes on local evm2 verifier, adjusting min_profit if needed for rounding
/// while strictly requiring verified net profit > 0 after gas and bid.
fn verify_plan_on_evm2(
    verifier: &BundleVerifier,
    plan: &mevbot::types::PlanOutput,
    gas_price: u128,
) -> Option<(usize, VerifyResult, Vec<Address>)> {
    let mut best: Option<(usize, VerifyResult, Vec<Address>)> = None;
    for i in 0..plan.route_count.min(MAX_CALLS_PER_PLAN) {
        let mut route = plan.routes[i];
        if route.step_count == 0 || route.amount_in.is_zero() {
            continue;
        }
        // Enforce on-chain min_profit >= gas_cost (never allow unprofitable landing).
        let gas_floor = U256::from(gas_price).saturating_mul(U256::from(route.estimated_gas.max(120_000)));
        route.min_profit = gas_floor;
        let calldata = encode_execute_and_bid(&route);
        let res = verifier.verify(&[CandidateTx { calldata, gas_limit: 0 }]);
        if res.status && res.profit_wei > 0 {
            let pools = route_pools(&route);
            let take = match &best {
                None => true,
                Some((_, b, _)) => res.profit_wei > b.profit_wei,
            };
            if take {
                best = Some((i, res, pools));
            }
        } else {
            let mut bounds = Vec::new();
            for s_idx in 0..route.step_count {
                if s_idx == 0 || !route.steps[s_idx].amount_override.is_zero() {
                    bounds.push(s_idx);
                }
            }
            if bounds.len() > 1 {
                bounds.push(route.step_count);
                // Greedy sequential prefix stacking: preserve post-trade state dependencies between
                // stacked sub-cycles, keeping each sub-cycle iff appending it increases verified profit.
                let mut good_subs: Vec<(usize, usize, U256)> = Vec::new();
                let mut prefix_profit: i128 = 0;
                for c_idx in 0..bounds.len() - 1 {
                    let lo = bounds[c_idx];
                    let hi = bounds[c_idx + 1];
                    let sub_amt = if !route.steps[lo].amount_override.is_zero() { route.steps[lo].amount_override } else { route.amount_in };
                    let mut cand = PlannedRoute::default();
                    let mut pos = 0usize;
                    let mut max_in = U256::ZERO;
                    for (lo, hi, sub_amt) in &good_subs {
                        max_in = max_in.max(*sub_amt);
                        for k in *lo..*hi {
                            cand.steps[pos] = route.steps[k];
                            cand.steps[pos].amount_override = if k == *lo { *sub_amt } else { U256::ZERO };
                            pos += 1;
                        }
                    }
                    if pos + (hi - lo) > mevbot::limits::MAX_STEPS_PER_TX { continue; }
                    max_in = max_in.max(sub_amt);
                    for k in lo..hi {
                        cand.steps[pos] = route.steps[k];
                        cand.steps[pos].amount_override = if k == lo { sub_amt } else { U256::ZERO };
                        pos += 1;
                    }
                    cand.step_count = pos;
                    if good_subs.is_empty() {
                        cand.steps[0].amount_override = U256::ZERO;
                    }
                    cand.flash_source = route.flash_source;
                    cand.flash_token = route.flash_token;
                    cand.amount_in = max_in;
                    cand.bid_bps = route.bid_bps;
                    cand.min_profit = gas_floor / U256::from(2u64);
                    cand.estimated_gas = route.estimated_gas;
                    let sr = verifier.verify(&[CandidateTx { calldata: encode_execute_and_bid(&cand), gas_limit: 0 }]);
                    if sr.status && sr.profit_wei > prefix_profit {
                        good_subs.push((lo, hi, sub_amt));
                        prefix_profit = sr.profit_wei;
                        let pools = route_pools(&cand);
                        let take = best.as_ref().map_or(true, |(_, b, _)| sr.profit_wei > b.profit_wei);
                        if take { best = Some((i, sr, pools)); }
                    }
                }
            }
            // If full size reverted (e.g. tick boundary / fee difference), try 50% and 25% scale!
            for scale_num in [50u128, 25u128] {
                let mut scaled = route;
                scaled.amount_in = scaled.amount_in * U256::from(scale_num) / U256::from(100u128);
                for s in 0..scaled.step_count {
                    if !scaled.steps[s].amount_override.is_zero() {
                        scaled.steps[s].amount_override =
                            scaled.steps[s].amount_override * U256::from(scale_num) / U256::from(100u128);
                    }
                }
                if scaled.amount_in.is_zero() { continue; }
                scaled.min_profit = gas_floor;
                let cd = encode_execute_and_bid(&scaled);
                let r2 = verifier.verify(&[CandidateTx { calldata: cd, gas_limit: 0 }]);
                if r2.status && r2.profit_wei > 0 {
                    let pools = route_pools(&scaled);
                    let take = match &best {
                        None => true,
                        Some((_, b, _)) => r2.profit_wei > b.profit_wei,
                    };
                    if take {
                        best = Some((i, r2, pools));
                    }
                    break;
                }
            }
        }
    }
    best
}

fn cmd_backtest(a: &Args) -> Result<(), String> {
    let file = a.get("scenarios").ok_or("--scenarios")?;
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let mut set: ScenarioFile = serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))?;
    if let Some(only) = a.get("only") {
        let names: Vec<&str> = only.split(',').collect();
        set.scenarios.retain(|s| names.contains(&s.name.as_str()));
    }
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let params = load_params(a.get("params"))?;
    let lookback = a.num("lookback")?.unwrap_or(64);
    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let cache_dir = discovery::cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    let math = ExactVenueMath;
    let mut arena = SearchArena::new_boxed();
    let mut updater = GraphUpdater::new_boxed();
    let mut rows = Vec::new();
    let t_all = Instant::now();

    for sc in &set.scenarios {
        let t_sc = Instant::now();
        let snap_path = discovery::snapshot_path(&cache_dir, sc.block - 1);
        let mut graph = if let Ok((g, _)) = discovery::load_snapshot(&snap_path) {
            g
        } else {
            let cfg = default_discovery_cfg(lookback);
            let (g, _) = discovery::discover(&rpc, Some(sc.block - 1), &cfg)?;
            let _ = discovery::save_snapshot(&g, sc.block - 1, &snap_path);
            g
        };
        strategy::refresh_edge_rates(&mut graph, &math);
        updater.rebuild(&graph);

        let mut replayer = Replayer::new(&rpc, sc.block);
        let data = replayer.fetch_block(sc.block)?;
        let backend = replayer.backend_for(&data);
        let _ = replay::prefetch(&rpc, &backend, &data);
        let Some(trigger_idx) = data.txs.iter().position(|t| *t.inner().tx_hash() == sc.victim.hash) else {
            rows.push(BacktestRow {
                name: sc.name.clone(), block: sc.block, pools: graph.pool_count, edges: graph.edge_count,
                plan_us: 0, verify_us: 0, cycles_evaluated: 0, route_steps: 0, sim_gross_eth: 0.0,
                profit_eth: 0.0, auction_eth: 0.0, bid_eth: 0.0, rival_bid_eth: None, gas_used: 0,
                landed: false, verified: false, error: Some("trigger not found".into()),
            });
            continue;
        };

        let mut plan_out = None;
        let mut verified_res: Option<(usize, VerifyResult, Vec<Address>)> = None;
        let mut later_txs: Vec<(TxInfo, Vec<Address>)> = Vec::new();
        let mut upd = UpdateResult::default();
        let basefee: u128 = data.env.block.basefee.to();
        let gas_price = basefee + 1_000_000_000u128;
        let mut ver_err: Option<String> = None;

        let _ = replay::replay_block(&backend, &data, |info, logs, cache| {
            updater.apply_logs_into(&mut graph, logs, &mut upd);
            if upd.count > 0 {
                strategy::refresh_pool_edges(&mut graph, &math, upd.touched_pools());
            }
            if info.index < trigger_idx {
                return Next::Continue;
            }
            if plan_out.is_some() {
                let swap_addrs: Vec<Address> = logs.iter().filter(|l| is_swap_log(l)).map(|l| l.address).collect();
                later_txs.push((info.clone(), swap_addrs));
                return Next::Continue;
            }
            let mut ctx = PlanContext {
                block_number: sc.block,
                base_fee_wei: basefee,
                priority_fee_wei: 1_000_000_000,
                max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
                ..PlanContext::default()
            };
            upd.fill_context(&mut ctx);
            let po = strategy::plan(&graph, &ctx, &params, &math, &mut arena);
            if po.route_count > 0 {
                match BundleVerifier::new(
                    &backend,
                    data.env.spec_id,
                    data.env.block,
                    cache,
                    Executor::Initcode(initcode.clone()),
                    U256::ZERO,
                    addrs::WETH,
                    gas_price,
                ) {
                    Ok(v) => verified_res = verify_plan_on_evm2(&v, &po, gas_price),
                    Err(e) => ver_err = Some(e),
                }
            }
            plan_out = Some(po);
            Next::Continue
        });

        let po = plan_out.unwrap_or_default();
        let (profit_eth, auction_eth, bid_eth, rival_eth, gas_used, landed, verified, verify_us, route_steps, sim_gross_eth) =
            if let Some((idx, vr, pools)) = verified_res {
                let rival = later_txs.iter()
                    .find(|(_, addrs)| addrs.iter().any(|p| pools.contains(p)))
                    .map(|(t, _)| t.coinbase_wei);
                let (landed, auct_wei) = auction_expected(vr.profit_wei, vr.coinbase_wei, rival);
                (
                    vr.profit_wei as f64 / 1e18,
                    auct_wei as f64 / 1e18,
                    f64::from(vr.coinbase_wei) / 1e18,
                    rival.map(|r| f64::from(r) / 1e18),
                    vr.gas_used,
                    landed,
                    true,
                    vr.elapsed_us,
                    po.routes[idx].step_count,
                    f64::from(po.routes[idx].expected_gross_profit) / 1e18,
                )
            } else {
                let sg = if po.route_count > 0 { f64::from(po.routes[0].expected_gross_profit) / 1e18 } else { 0.0 };
                let st = if po.route_count > 0 { po.routes[0].step_count } else { 0 };
                (0.0, 0.0, 0.0, None, 0, false, false, 0, st, sg)
            };
        eprintln!(
            "mevbot: {:<28} pools={:<4} plan={:>5}us verify={:>5}us steps={:<2} sim={:>9.5} profit={:>9.5} landed={:>9.5} bid={:>7.4} ({:.1}s)",
            sc.name, graph.pool_count, po.plan_us, verify_us, route_steps, sim_gross_eth, profit_eth, auction_eth, bid_eth, t_sc.elapsed().as_secs_f64()
        );
        rows.push(BacktestRow {
            name: sc.name.clone(), block: sc.block, pools: graph.pool_count, edges: graph.edge_count,
            plan_us: po.plan_us, verify_us, cycles_evaluated: po.cycles_evaluated, route_steps, sim_gross_eth,
            profit_eth, auction_eth, bid_eth, rival_bid_eth: rival_eth, gas_used, landed, verified, error: ver_err,
        });
    }

    let total_eth: f64 = rows.iter().map(|r| r.profit_eth).sum();
    let auction_eth: f64 = rows.iter().map(|r| r.auction_eth).sum();
    let mut plan_us_list: Vec<u64> = rows.iter().map(|r| r.plan_us).collect();
    plan_us_list.sort_unstable();
    let p50_plan_us = plan_us_list.get(plan_us_list.len() / 2).copied().unwrap_or(0);
    let out = json!({
        "total_eth": total_eth,
        "auction_eth": auction_eth,
        "landed": rows.iter().filter(|r| r.landed).count(),
        "verified": rows.iter().filter(|r| r.verified).count(),
        "p50_plan_us": p50_plan_us,
        "seconds": t_all.elapsed().as_secs_f64(),
        "scenarios": rows,
    });
    let s = serde_json::to_string_pretty(&out).unwrap();
    if let Some(p) = a.get("out") {
        std::fs::write(p, &s).map_err(|e| format!("{p}: {e}"))?;
    } else {
        println!("{s}");
    }
    eprintln!(
        "mevbot backtest: total {total_eth:.6} ETH, expected landed {auction_eth:.6} ETH, p50 plan {p50_plan_us} us in {:.1}s",
        t_all.elapsed().as_secs_f64()
    );
    Ok(())
}

fn cmd_shadow(a: &Args) -> Result<(), String> {
    let data_dir = PathBuf::from(a.get("data").ok_or("--data")?);
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let blocks_path = data_dir.join("blocks.jsonl");
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let head = rpc.head()?;
    let start_block = a.num("from")?.unwrap_or(head);
    let max_blocks = a.num("blocks")?.unwrap_or(u64::MAX);
    let lookback = a.num("lookback")?.unwrap_or(64);

    let cache_dir = discovery::cache_dir();
    let cfg = default_discovery_cfg(lookback);
    let hydrated = discovery::load_or_discover(&rpc, &cache_dir, &cfg, 128)?;
    let mut graph = hydrated.graph;
    let math = ExactVenueMath;
    strategy::refresh_edge_rates(&mut graph, &math);
    let mut updater = GraphUpdater::new_boxed();
    updater.rebuild(&graph);
    let mut arena = SearchArena::new_boxed();

    let mut reloader = a.get("params").map(|p| ParamsReloader::new(PathBuf::from(p), StrategyParams::default()));
    let mut params = reloader.as_mut().map(|r| { let _ = r.poll(); *r.params() }).unwrap_or_default();
    let mut replayer = Replayer::new(&rpc, start_block);

    eprintln!("mevbot shadow: starting at block {start_block} (pools={}, edges={})", graph.pool_count, graph.edge_count);
    let mut processed = 0u64;
    let mut n = start_block;
    while processed < max_blocks {
        let cur_head = rpc.head()?;
        if n > cur_head {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        if let Some(r) = reloader.as_mut() {
            let _ = r.poll();
            params = *r.params();
        }
        let t0 = Instant::now();
        let data = replayer.fetch_block(n)?;
        let backend = replayer.backend_for(&data);
        let mut upd = UpdateResult::default();
        let mut plans_run = 0u64;
        let mut candidates_found = 0u64;
        let mut verified_profitable = 0u64;
        let mut total_plan_us = 0u64;
        let mut block_profit_eth = 0.0f64;
        let mut block_auction_eth = 0.0f64;
        let basefee: u128 = data.env.block.basefee.to();
        let gas_price = basefee + 1_000_000_000u128;

        let (rep, final_cache) = replayer.step_data(&data, |info, logs, cache| {
            updater.apply_logs_into(&mut graph, logs, &mut upd);
            if upd.count == 0 {
                return Next::Continue;
            }
            strategy::refresh_pool_edges(&mut graph, &math, upd.touched_pools());
            let mut ctx = PlanContext {
                block_number: n,
                base_fee_wei: basefee,
                priority_fee_wei: 1_000_000_000,
                max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
                ..PlanContext::default()
            };
            upd.fill_context(&mut ctx);
            let po = strategy::plan(&graph, &ctx, &params, &math, &mut arena);
            plans_run += 1;
            total_plan_us += po.plan_us;
            if po.route_count > 0 {
                candidates_found += 1;
                if let Ok(v) = BundleVerifier::new(
                    &backend, data.env.spec_id, data.env.block, cache,
                    Executor::Initcode(initcode.clone()), U256::ZERO, addrs::WETH, gas_price,
                ) && let Some((_, vr, _)) = verify_plan_on_evm2(&v, &po, gas_price)
                {
                    verified_profitable += 1;
                    block_profit_eth += vr.profit_wei as f64 / 1e18;
                    let (_, auct) = auction_expected(vr.profit_wei, vr.coinbase_wei, None);
                    block_auction_eth += auct as f64 / 1e18;
                }
            }
            let _ = info;
            Next::Continue
        })?;

        // Top-of-next-block plan on final_cache
        let mut top_profit_eth = 0.0f64;
        if let Some(fc) = &final_cache {
            let next_env = data.next_env(addrs::TITAN_BUILDER);
            let next_bf: u128 = next_env.basefee.to();
            let next_gp = next_bf + 1_000_000_000u128;
            let ctx = PlanContext {
                block_number: n + 1,
                base_fee_wei: next_bf,
                priority_fee_wei: 1_000_000_000,
                max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
                ..PlanContext::default()
            };
            let po = strategy::plan(&graph, &ctx, &params, &math, &mut arena);
            if po.route_count > 0 {
                if let Ok(v) = BundleVerifier::new(
                    &backend, data.env.spec_id, next_env, fc,
                    Executor::Initcode(initcode.clone()), U256::ZERO, addrs::WETH, next_gp,
                ) && let Some((_, vr, _)) = verify_plan_on_evm2(&v, &po, next_gp)
                {
                    top_profit_eth = vr.profit_wei as f64 / 1e18;
                }
            }
        }

        let total_ms = t0.elapsed().as_millis() as u64;
        let avg_plan_us = if plans_run > 0 { total_plan_us / plans_run } else { 0 };
        let rec = json!({
            "block": n,
            "txs": rep.txs,
            "matches_header": rep.matches_header,
            "prefetch_ms": rep.prefetch_ms,
            "replay_ms": rep.replay_ms,
            "total_ms": total_ms,
            "plans_run": plans_run,
            "avg_plan_us": avg_plan_us,
            "candidates": candidates_found,
            "verified_profitable": verified_profitable,
            "profit_eth": block_profit_eth,
            "auction_eth": block_auction_eth,
            "top_profit_eth": top_profit_eth,
        });
        append_jsonl(&blocks_path, &rec)?;
        eprintln!(
            "shadow blk {n}: {} txs, gas {}, {total_ms}ms (replay {}ms), {plans_run} plans (avg {avg_plan_us}us), {verified_profitable} prof ({block_profit_eth:.6} ETH, top {top_profit_eth:.6} ETH)",
            rep.txs, if rep.matches_header { "ok" } else { "MISMATCH" }, rep.replay_ms
        );
        if !rep.matches_header {
            // Re-anchor replayer on the next canonical block after a replay gas mismatch.
            replayer = Replayer::new(&rpc, n + 1);
        }
        n += 1;
        processed += 1;
    }
    Ok(())
}

fn cmd_live(a: &Args) -> Result<(), String> {
    let data_dir = PathBuf::from(a.get("data").unwrap_or("mev-live"));
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let send_mode = if a.pos.iter().any(|p| p == "send") { SendMode::Live } else { SendMode::DryRun };
    let executor_addr: Option<Address> = a.get("executor").map(|s| s.parse()).transpose().map_err(|e| format!("--executor: {e}"))?;
    if send_mode == SendMode::Live && executor_addr.is_none() {
        return Err("live send requires --executor <deployed FlashArb address>".into());
    }
    let signer = match send_mode {
        SendMode::Live => SearcherSigner::from_env().map_err(|e| format!("MEV_KEY: {e}"))?,
        SendMode::DryRun => SearcherSigner::from_env().unwrap_or_else(|_| SearcherSigner::random()),
    };
    let max_loss_eth: f64 = a.get("max-daily-loss-eth").and_then(|s| s.parse().ok()).unwrap_or(0.05);
    let mut safety_cfg = SafetyConfig::new(&data_dir, send_mode);
    safety_cfg.max_daily_loss_wei = (max_loss_eth * 1e18) as u128;
    let mut ledger = Ledger::open(&data_dir).map_err(|e| format!("ledger: {e}"))?;
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut guard = SafetyGuard::new(safety_cfg);
    guard.record_realized_pnl(now_secs, ledger.daily_realized_pnl_wei(now_secs));
    let builders = BuilderSet::titan_only();
    let auth = FlashbotsAuth::from_env_or_ephemeral().map_err(|e| format!("auth: {e}"))?;
    let client = LandingClient::new(builders, auth).map_err(|e| format!("client: {e}"))?;
    let auction = AuctionModel::default();

    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let params = load_params(a.get("params"))?;
    let cache_dir = discovery::cache_dir();
    let hydrated = discovery::load_or_discover(&rpc, &cache_dir, &default_discovery_cfg(64), 128)?;
    let mut graph = hydrated.graph;
    let math = ExactVenueMath;
    strategy::refresh_edge_rates(&mut graph, &math);
    let mut updater = GraphUpdater::new_boxed();
    updater.rebuild(&graph);
    let mut arena = SearchArena::new_boxed();
    let mut last = rpc.head()?;
    let max_blocks = a.num("blocks")?.unwrap_or(u64::MAX);
    let mut count = 0u64;
    eprintln!("mevbot live: searcher {}, mode {:?}, start head {last}, pools={}", signer.address(), send_mode, graph.pool_count);

    while count < max_blocks {
        let head = rpc.head()?;
        if head <= last {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        last = head;
        count += 1;
        let mut replayer = Replayer::new(&rpc, head);
        let data = replayer.fetch_block(head)?;
        let backend = replayer.backend_for(&data);
        let mut upd = UpdateResult::default();
        let (_, final_cache) = replayer.step_data(&data, |_, logs, _| {
            updater.apply_logs_into(&mut graph, logs, &mut upd);
            if upd.count > 0 {
                strategy::refresh_pool_edges(&mut graph, &math, upd.touched_pools());
            }
            Next::Continue
        })?;
        let Some(fc) = final_cache else { continue };
        let next_env = data.next_env(addrs::TITAN_BUILDER);
        let next_bf: u128 = next_env.basefee.to();
        let next_gp = next_bf + 1_000_000_000u128;
        let ctx = PlanContext {
            block_number: head + 1,
            base_fee_wei: next_bf,
            priority_fee_wei: 1_000_000_000,
            max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
            ..PlanContext::default()
        };
        let po = strategy::plan(&graph, &ctx, &params, &math, &mut arena);
        if po.route_count == 0 { continue; }
        let exec_spec = match executor_addr {
            Some(addr) => Executor::Deployed(addr),
            None => Executor::Initcode(initcode.clone()),
        };
        let verifier = BundleVerifier::new(&backend, data.env.spec_id, next_env, &fc, exec_spec, U256::ZERO, addrs::WETH, next_gp)?;
        let Some((idx, vr, _)) = verify_plan_on_evm2(&verifier, &po, next_gp) else { continue };
        let route = po.routes[idx];
        let _bid_bps = auction.optimal_bid_bps(u128::try_from(route.expected_gross_profit).unwrap_or(0), next_gp * vr.gas_used as u128, 0);
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let sim = SimVerification {
            target_block: head + 1,
            sim_ok: vr.status,
            net_profit_wei: vr.profit_wei,
            gas_used: vr.gas_used,
            bid_wei: u128::try_from(vr.coinbase_wei).unwrap_or(u128::MAX),
            executor_has_profit_guard: true,
        };
        let intent = BundleIntent {
            target_block: head + 1,
            current_head: head,
            base_fee_wei: next_bf,
            max_fee_per_gas_wei: next_bf.saturating_mul(2) + 1_000_000_000,
            gas_limit: vr.gas_used * 13 / 10,
        };
        match guard.authorize_send(ts, &intent, &sim) {
            Ok(permit) => {
                let calldata = encode_execute_and_bid(&route);
                let nonce = rpc.rt.block_on(async { rpc.provider.get_transaction_count(signer.address()).await }).unwrap_or(0);
                let tx = sign_eip1559(&guard, &signer, &TxParams {
                    chain_id: 1, nonce, gas_limit: intent.gas_limit,
                    max_fee_per_gas: intent.max_fee_per_gas_wei, max_priority_fee_per_gas: 1_000_000_000,
                    to: executor_addr.unwrap_or(verifier.executor()), value: U256::ZERO, input: calldata,
                }).map_err(|e| format!("sign: {e}"))?;
                let mut req = BundleRequest::new(head + 1);
                req.push(&tx).map_err(|e| format!("bundle: {e}"))?;
                let report = rpc.rt.block_on(client.send_bundle(&guard, &permit, &req)).map_err(|e| format!("send: {e}"))?;
                let _ = ledger.append(&LedgerRecord::BundleSubmitted {
                    ts_secs: ts, bundle_id: count, target_block: head + 1, bundle_hash: None, tx_hashes: vec![tx.hash],
                    bid_wei: sim.bid_wei, estimated_net_profit_wei: vr.profit_wei, builders_accepted: report.accepted() as u8, live: send_mode == SendMode::Live,
                });
                let _ = MissReason::NotIncluded;
                eprintln!("live blk {head}->{} profit {:.6} ETH, sent={}", head + 1, vr.profit_wei as f64 / 1e18, report.accepted());
            }
            Err(denial) => {
                eprintln!("live blk {head} denied by safety guard: {}", denial.code());
            }
        }
    }
    Ok(())
}

fn cmd_stats(a: &Args) -> Result<(), String> {
    let dir = PathBuf::from(a.get("data").ok_or("--data")?);
    let text = std::fs::read_to_string(dir.join("blocks.jsonl")).unwrap_or_default();
    let mut blocks = 0u64; let mut mismatches = 0u64; let mut plans = 0u64; let mut prof = 0u64;
    let mut sum_ms = 0u64; let mut sum_plan_us = 0u64; let mut profit_eth = 0.0; let mut auction_eth = 0.0;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        blocks += 1;
        if v["matches_header"] != json!(true) { mismatches += 1; }
        sum_ms += v["total_ms"].as_u64().unwrap_or(0);
        let p = v["plans_run"].as_u64().unwrap_or(0);
        plans += p;
        sum_plan_us += v["avg_plan_us"].as_u64().unwrap_or(0) * p;
        prof += v["verified_profitable"].as_u64().unwrap_or(0);
        profit_eth += v["profit_eth"].as_f64().unwrap_or(0.0);
        auction_eth += v["auction_eth"].as_f64().unwrap_or(0.0);
    }
    let avg_ms = if blocks > 0 { sum_ms as f64 / blocks as f64 } else { 0.0 };
    let avg_us = if plans > 0 { sum_plan_us as f64 / plans as f64 } else { 0.0 };
    println!("shadow: {blocks} blocks ({mismatches} mismatches), {avg_ms:.0} ms/block, {plans} plans (avg {avg_us:.1} us/plan), {prof} verified profitable, {profit_eth:.6} ETH gross, {auction_eth:.6} ETH expected landed");
    if let Ok(ledger) = Ledger::open(&dir) {
        let st = ledger.stats();
        println!("ledger: submitted={} confirmed={} missed={} real_pnl={:.6} ETH", st.submitted, st.confirmed, st.missed, st.lifetime_real_pnl_wei as f64 / 1e18);
    }
    Ok(())
}

fn append_jsonl(path: &Path, v: &serde_json::Value) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
    writeln!(f, "{v}").map_err(|e| e.to_string())
}
