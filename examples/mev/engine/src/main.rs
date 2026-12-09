//! mevbot: TigerStyle Ethereum mainnet atomic-arbitrage engine on evm2 + Solar.

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, Bytes, Log, U256};
use alloy_provider::Provider;
use evm2::evm::Cache;
use mevbot::{
    dst,
    fork::{BlockchainDb, BlockchainDbMeta, ForkEnv, SharedBackend},
    landing::{
        AuctionModel, BuilderSet, BundleIntent, LandingClient, Ledger, LedgerRecord,
        PendingBundle, PendingBundleTracker,
        SafetyConfig, SafetyGuard, SearcherSigner, SendMode, SimVerification,
        titan::{BundleRequest, FlashbotsAuth, TxParams, sign_eip1559, TITAN_URL},
        mempool::{SeenTxRing, PendingFilter, FilteredPending, simulate_victim_on_evm2, encode_victim_raw},
    },
    limits::{addrs, MAX_CALLS_PER_PLAN, MAX_STEPS_PER_TX},
    state::{
        discovery::{self, ChainRpc, DiscoveryConfig},
        replay::{self, Next, Replayer, TxInfo},
        updater::{GraphUpdater, UpdateResult, topics},
        verify::{BundleVerifier, CandidateTx, Executor, VerifyResult},
    },
    strategy::{self, ParamsReloader, SearchArena, StrategyParams, fast_math::HybridMath},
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
  mevbot live --data <dir> [--rpc URLS] [--params FILE] [--executor ADDR] [--builders URLS] [--max-daily-loss-eth F] [--blocks N] [--mempool] [send]
  mevbot stats --data <dir>
  mevbot wallet [--rpc URLS]
  mevbot deploy-executor --rpc URLS [--executor-json FILE] [--send --confirm-real-money]
  mevbot titan-ping [--builder-url URL]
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
    fn has_flag(&self, name: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == name) || self.pos.iter().any(|p| p.strip_prefix("--").is_some_and(|n| n == name))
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

/// Live-only discovery: wider than the backtest config so the daemon covers more pools.
/// Kept separate from `default_discovery_cfg` so `cmd_backtest` benchmarks stay comparable.
/// Totals stay far under `MAX_POOLS` (2048).
fn live_discovery_cfg(lookback: u64) -> DiscoveryConfig {
    DiscoveryConfig {
        lookback_blocks: lookback,
        cap_v2: 350,
        cap_v3: 350,
        cap_v4: 180,
        cap_curve: 80,
        cap_balancer: 40,
        cap_vault: 40,
        cap_ring: 60,
        tick_words: 4,
        ..DiscoveryConfig::default()
    }
}

const LIVE_DISCOVERY_LOOKBACK: u64 = 128;

/// Cleanly re-hydrates the live pool graph at `head` (no snapshot cache: it is shared with the backtest).
fn rehydrate_graph(rpc: &ChainRpc, head: u64) -> Result<Box<mevbot::graph::PoolGraph>, String> {
    let (mut graph, _) = discovery::discover(rpc, Some(head), &live_discovery_cfg(LIVE_DISCOVERY_LOOKBACK))?;
    if graph.pool_count == 0 {
        return Err("rehydrate produced an empty graph".into());
    }
    strategy::refresh_edge_rates(&mut graph, &ExactVenueMath);
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    for p in graph.pools[..graph.pool_count].iter().flatten() {
        *kinds.entry(format!("{:?}", p.kind)).or_default() += 1;
    }
    eprintln!("live graph venues: {kinds:?} edges={} tokens={}", graph.edge_count, graph.token_count);
    Ok(graph)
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
        "wallet" => cmd_wallet(&a),
        "deploy-executor" => cmd_deploy_executor(&a),
        "titan-ping" => cmd_titan_ping(&a),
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
            // If full size reverted (e.g. tick boundary / fee difference), try progressive scale-downs.
            for scale_num in [95u128, 85u128, 70u128, 50u128, 25u128] {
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
                if info.index <= trigger_idx {
                    discovery::refresh_out_of_window_cl_ticks(&rpc, sc.block - 1, &mut graph, upd.touched_pools());
                }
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
            discovery::refresh_out_of_window_cl_ticks(&rpc, n - 1, &mut graph, upd.touched_pools());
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

/// All event topics that the graph updater can apply, used for the fast eth_getLogs sync.
fn updater_topics() -> Vec<B256> {
    vec![
        topics::v2_sync(),
        topics::v3_swap(),
        topics::v3_mint(),
        topics::v3_burn(),
        topics::v4_swap(),
        topics::v4_modify(),
        topics::erc20_transfer(),
        topics::psm_file(),
        // Additional swap topics recognized by is_swap_log / updater:
        alloy_primitives::b256!("0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"),
        alloy_primitives::b256!("0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140"),
        alloy_primitives::b256!("0xb2e76ae99761dc136e598d4a629bb347eccb9532a5f8bbd72c18467c3c34cc98"),
        alloy_primitives::b256!("0x143f1f8e861fbdeddd5b46e844b7d3ac7b86a122f36e8c463859ee6811b1f29c"),
        alloy_primitives::b256!("0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b"),
    ]
}

/// Fetches swap/pool event logs over a block range using eth_getLogs (batch RPC).
/// Returns parsed alloy_primitives::Log vector. Much faster than full-block replay
/// since it fetches only the tracked swap event logs (~350ms vs >12s).
fn fetch_swap_logs(rpc: &ChainRpc, from: u64, to: u64) -> Result<Vec<Log>, String> {
    if from > to {
        return Ok(Vec::new());
    }
    let topic0s = updater_topics();
    let t0_strs: Vec<String> = topic0s.iter().map(|t| format!("{t:#x}")).collect();
    let reqs = vec![
        ("eth_getLogs", json!([{
            "fromBlock": format!("0x{from:x}"),
            "toBlock": format!("0x{to:x}"),
            "topics": [t0_strs]
        }]))
    ];
    let mut logs = Vec::new();
    for resp in rpc.batch(reqs).into_iter().flatten() {
        let Some(arr) = resp.as_array() else { continue };
        for entry in arr {
            let Some(addr) = entry["address"].as_str().and_then(|s| s.parse::<Address>().ok()) else { continue };
            let tps: Vec<B256> = entry["topics"].as_array()
                .map(|a| a.iter().filter_map(|t| t.as_str().and_then(|s| s.parse().ok())).collect())
                .unwrap_or_default();
            let data_bytes: Vec<u8> = discovery::hex_value(&entry["data"]).unwrap_or_default();
            let log = Log::new(addr, tps, alloy_primitives::Bytes::from(data_bytes)).expect("log");
            logs.push(log);
        }
    }
    Ok(logs)
}

/// Creates a fresh SharedBackend pinned at the given block number with an empty cache.
/// This avoids the full block replay; the backend fetches state on-demand from the RPC.
fn backend_at_block(rpc: &ChainRpc, block: u64) -> SharedBackend {
    let meta = BlockchainDbMeta::new(1, block);
    SharedBackend::spawn_backend_thread(
        rpc.provider.clone(),
        BlockchainDb::new(meta, None),
        Some(BlockId::number(block)),
    )
}

/// Builds the next-block environment from a block header fetched without full transactions.
fn next_block_env(rpc: &ChainRpc, head: u64, beneficiary: Address) -> Result<(ForkEnv, evm2::env::BlockEnv), String> {
    let block = rpc.rt.block_on(async {
        rpc.provider.get_block(BlockId::number(head)).await
    }).map_err(|e| format!("block {head}: {e}"))?.ok_or_else(|| format!("block {head} not found"))?;
    let env = ForkEnv::from_header(1, &block.header);
    let h = &block.header;
    let mut b = env.block;
    b.number = U256::from(h.number + 1);
    b.timestamp = U256::from(h.timestamp + 12);
    let next_bf = alloy_eips::eip1559::BaseFeeParams::ethereum()
        .next_block_base_fee(h.gas_used, h.gas_limit, h.base_fee_per_gas.unwrap_or_default());
    b.basefee = U256::from(next_bf);
    b.beneficiary = beneficiary;
    Ok((env, b))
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
    let max_loss_eth: f64 = a.get("max-daily-loss-eth").and_then(|s| s.parse().ok()).unwrap_or(0.01);
    let max_bid_bps: u16 = a.get("max-bid-bps").and_then(|s| s.parse().ok()).unwrap_or(1500).min(9900);
    let min_bid_bps: u16 = a.get("min-bid-bps").and_then(|s| s.parse().ok()).unwrap_or(100).min(max_bid_bps);
    let priority_fee_wei: u128 = a.get("priority-fee-wei").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mempool_enabled = a.get("mempool").map(|v| v == "1" || v == "true").unwrap_or_else(|| a.has_flag("mempool"));
    let poll_ms: u64 = a.get("poll-ms").and_then(|s| s.parse().ok()).unwrap_or(600).clamp(100, 5_000);
    let mut safety_cfg = SafetyConfig::new(&data_dir, send_mode);
    safety_cfg.max_daily_loss_wei = (max_loss_eth * 1e18) as u128;
    let mut ledger = Ledger::open(&data_dir).map_err(|e| format!("ledger: {e}"))?;
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut guard = SafetyGuard::new(safety_cfg);
    guard.record_realized_pnl(now_secs, ledger.daily_realized_pnl_wei(now_secs));
    let builders_spec = a.get("builders").unwrap_or("all");
    let builders = BuilderSet::from_cli(builders_spec).map_err(|e| format!("--builders: {e}"))?;
    let (builder_kinds, builder_count) = builders.kinds();
    let builder_names: Vec<&str> = builders.iter().map(|b| b.kind.name()).collect();
    let auth = FlashbotsAuth::from_env_or_ephemeral().map_err(|e| format!("auth: {e}"))?;
    let client = LandingClient::new(builders, auth).map_err(|e| format!("client: {e}"))?;
    let auction = AuctionModel::for_builders(&builder_kinds[..builder_count]);

    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let cache_dir = discovery::cache_dir();
    let _ = &cache_dir; // live hydrates fresh with live_discovery_cfg; the snapshot cache belongs to backtest
    let rehydrate_blocks: u64 = a.num("rehydrate-blocks")?.unwrap_or(200);
    let t_hydrate = Instant::now();
    let start_head = rpc.head()?;
    let mut graph = rehydrate_graph(&rpc, start_head.saturating_sub(1))?;
    eprintln!("live hydrate blk {}: pools={} ({}ms)", start_head.saturating_sub(1), graph.pool_count, t_hydrate.elapsed().as_millis());
    let math = ExactVenueMath;
    let hybrid = HybridMath(&math);
    let mut updater = GraphUpdater::new_boxed();
    updater.rebuild(&graph);
    let mut arena = SearchArena::new_boxed();
    let mut last = rpc.head()?;
    let max_blocks = a.num("blocks")?.unwrap_or(u64::MAX);
    let mut count = 0u64;
    let mut tracker = PendingBundleTracker::new();

    // Hot-reload params on every block
    // Default to <data>/params.json (atomic-rename hot-reloaded); a missing file keeps defaults.
    let params_path = a.get("params").map(PathBuf::from).unwrap_or_else(|| data_dir.join("params.json"));
    let initial_params = match a.get("params") {
        Some(p) => load_params(Some(p))?,
        None if params_path.is_file() => match strategy::hot_reload::read_params(&params_path) {
            Ok(p) => p,
            Err(e) => { eprintln!("live params: ignoring {}: {e:?}", params_path.display()); StrategyParams::default() }
        },
        None => StrategyParams::default(),
    };
    let mut reloader = ParamsReloader::new(&params_path, initial_params);

    // Mempool backrunning state (pre-allocated scratch graph; 0 heap allocs on hot path)
    let mut seen_ring = SeenTxRing::new();
    let pending_filter = PendingFilter::new(signer.address());
    let mut victim_graph = graph.clone();
    let mut phantom_tob = mevbot::landing::live_loop::PhantomTobCache::new();
    let max_sim_per_slot: usize = a.get("max-pending-sim").and_then(|s| s.parse().ok()).unwrap_or(16).min(64);

    eprintln!("mevbot live: searcher {}, mode {:?}, start head {last}, pools={}, builders={builder_count} [{}], mempool={mempool_enabled}, poll_ms={poll_ms}, max_pending_sim={max_sim_per_slot}", signer.address(), send_mode, graph.pool_count, builder_names.join(","));

    while count < max_blocks {
        let head = rpc.head()?;
        if head <= last {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let prev_last = last;
        last = head;
        count += 1;

        // Hot-reload params
        match reloader.poll() {
            strategy::hot_reload::ReloadOutcome::Updated(g) => eprintln!("live params reloaded (generation {g})"),
            strategy::hot_reload::ReloadOutcome::Rejected(e) => eprintln!("live params rejected, keeping previous: {e:?}"),
            strategy::hot_reload::ReloadOutcome::Unchanged => {}
        }
        let params = *reloader.params();

        // Reconcile pending bundles on the new head using real on-chain receipts and ETH/WETH balances.
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let signer_addr = signer.address();
        let (confirmed, missed) = tracker.reconcile(head, ts, &mut guard, &mut ledger, |tx_hash| {
            let receipt = rpc.rt.block_on(async { rpc.provider.get_transaction_receipt(*tx_hash).await }).ok()??;
            let post_eth = rpc.rt.block_on(async { rpc.provider.get_balance(signer_addr).await }).unwrap_or(U256::ZERO);
            let mut bal_call = vec![0x70, 0xa0, 0x82, 0x31];
            bal_call.extend_from_slice(&[0u8; 12]);
            bal_call.extend_from_slice(signer_addr.as_ref());
            let weth_req = alloy_rpc_types_eth::TransactionRequest::default()
                .to(addrs::WETH)
                .input(alloy_primitives::Bytes::from(bal_call).into());
            let post_weth = rpc.rt.block_on(async { rpc.provider.call(weth_req).await })
                .ok()
                .and_then(|b| (b.len() >= 32).then(|| U256::from_be_slice(&b[b.len() - 32..])))
                .unwrap_or(U256::ZERO);
            Some(mevbot::landing::live_loop::ReceiptInfo {
                block_number: receipt.block_number.unwrap_or(head),
                tx_success: receipt.status(),
                gas_used: receipt.gas_used,
                effective_gas_price_wei: receipt.effective_gas_price,
                coinbase_bid_wei: 0,
                post_eth_wei: post_eth.saturating_to::<u128>(),
                post_weth_wei: post_weth.saturating_to::<u128>(),
            })
        });
        if confirmed > 0 || missed > 0 {
            eprintln!("live reconcile blk {head}: confirmed={confirmed} missed={missed} pending={}", tracker.count());
        }

        // ---- Bug 4 fix: fast eth_getLogs sync instead of full-block replay ----
        // Fetch only swap event logs over (prev_last+1)..=head (~350ms vs >12s full replay).
        let t_sync = Instant::now();
        let swap_logs = fetch_swap_logs(&rpc, prev_last + 1, head)?;
        let mut upd = UpdateResult::default();
        updater.apply_logs_into(&mut graph, &swap_logs, &mut upd);
        if upd.count > 0 {
            discovery::refresh_out_of_window_cl_ticks(&rpc, head, &mut graph, upd.touched_pools());
            strategy::refresh_pool_edges(&mut graph, &math, upd.touched_pools());
        }

        // Fresh backend pinned at head (empty cache; state fetched on demand from RPC).
        let backend = backend_at_block(&rpc, head);
        let fc = Cache::default();

        // Build next-block environment and fetch searcher nonce + ETH balance once per block
        // so bundle signing/fanout pays zero extra RPC roundtrips on the critical path.
        let (head_env, next_env) = next_block_env(&rpc, head, addrs::TITAN_BUILDER)?;
        let (live_nonce, live_eth_bal) = rpc.rt.block_on(async {
            let (n, b) = tokio::join!(
                rpc.provider.get_transaction_count(signer_addr),
                rpc.provider.get_balance(signer_addr),
            );
            (n.unwrap_or(0), b.unwrap_or(U256::ZERO))
        });
        let sync_ms = t_sync.elapsed().as_millis();
        let next_bf: u128 = next_env.basefee.to();
        // Cheap gas pricing: private Titan bundles pay builders via coinbase transfer, so priority fee defaults to 0.
        let next_gp = next_bf.saturating_add(priority_fee_wei);
        let mut ctx = PlanContext {
            block_number: head + 1,
            base_fee_wei: next_bf,
            priority_fee_wei,
            max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
            ..PlanContext::default()
        };
        upd.fill_context(&mut ctx);
        // Invalidate cached failing phantom TOB routes only when a constituent pool actually traded.
        if upd.count > 0 {
            let mut touched_addrs = [Address::ZERO; mevbot::limits::MAX_TOUCHED_POOLS];
            let mut ta_len = 0usize;
            for &pid in upd.touched_pools() {
                if let Some(p) = graph.pools.get(pid.0 as usize).and_then(|o| o.as_ref()) {
                    if ta_len < mevbot::limits::MAX_TOUCHED_POOLS {
                        touched_addrs[ta_len] = p.address;
                        ta_len += 1;
                    }
                }
            }
            phantom_tob.invalidate_pools_after_ttl(&touched_addrs[..ta_len], head);
        }

        // Use HybridMath for hot-path planning (f64 tick walk for V3/V4)
        let po = strategy::plan(&graph, &ctx, &params, &hybrid, &mut arena);
        let tob_routes = po.route_count;
        let mut tob_sent = 0usize;
        let t_tob = Instant::now();
        // Verify at most route 0 on TOB (capped at <=8 steps so cold RPC verify never burns 39s)
        // and suppress failing phantom routes for 50 blocks regardless of hot-pool swaps.
        if po.route_count > 0 && po.routes[0].step_count <= 8 {
            let top_sig = mevbot::landing::live_loop::PhantomTobCache::route_sig(&po.routes[0]);
            if !phantom_tob.is_suppressed(top_sig, head) {
                let mut single_po = mevbot::types::PlanOutput::default();
                single_po.routes[0] = po.routes[0];
                single_po.route_count = 1;
                let exec_spec = match executor_addr {
                    Some(addr) => Executor::Deployed(addr),
                    None => Executor::Initcode(initcode.clone()),
                };
                let verifier = BundleVerifier::new_with_caller(&backend, head_env.spec_id, next_env, &fc, exec_spec, U256::ZERO, addrs::WETH, next_gp, signer.address())?;
                if let Some((idx, vr, _)) = verify_plan_on_evm2(&verifier, &single_po, next_gp) {
                let mut route = po.routes[idx];
                let gross_profit_u128 = u128::try_from(route.expected_gross_profit).unwrap_or(0);
                let gas_cost = next_gp.saturating_mul(vr.gas_used as u128);
                let bid_bps = auction.optimal_bid_bps(gross_profit_u128, gas_cost, 0).clamp(min_bid_bps, max_bid_bps);
                route.bid_bps = bid_bps;
                let calldata = encode_execute_and_bid(&route);
                let re_verify = verifier.verify(&[CandidateTx { calldata: calldata.clone(), gas_limit: 0 }]);
                if re_verify.status && re_verify.profit_wei > 0 {
                    let sim = SimVerification {
                        target_block: head + 1, sim_ok: re_verify.status, net_profit_wei: re_verify.profit_wei,
                        gas_used: re_verify.gas_used, bid_wei: u128::try_from(re_verify.coinbase_wei).unwrap_or(u128::MAX),
                        executor_has_profit_guard: true,
                    };
                    let intent = BundleIntent {
                        target_block: head + 1, current_head: head, base_fee_wei: next_bf,
                        max_fee_per_gas_wei: next_bf.saturating_mul(115) / 100 + priority_fee_wei,
                        gas_limit: re_verify.gas_used * 12 / 10,
                    };
                    match guard.authorize_send(ts, &intent, &sim) {
                        Ok(permit) => {
                            let tx = sign_eip1559(&guard, &signer, &TxParams {
                                chain_id: 1, nonce: live_nonce, gas_limit: intent.gas_limit,
                                max_fee_per_gas: intent.max_fee_per_gas_wei, max_priority_fee_per_gas: priority_fee_wei,
                                to: executor_addr.unwrap_or(verifier.executor()), value: U256::ZERO, input: calldata,
                            }).map_err(|e| format!("sign: {e}"))?;
                            let mut req = BundleRequest::new(head + 1);
                            req.push(&tx).map_err(|e| format!("bundle: {e}"))?;
                            let report = rpc.rt.block_on(client.send_bundle(&guard, &permit, &req)).map_err(|e| format!("send: {e}"))?;
                            let bundle_id = count;
                            let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                ts, bundle_id, head + 1,
                                report.first_bundle_hash().map(str::to_string),
                                &[tx.hash], sim.bid_wei, re_verify.profit_wei,
                                report.accepted() as u8, send_mode == SendMode::Live,
                            ));
                            let pending_bundle = PendingBundle {
                                bundle_id, target_block: head + 1,
                                tx_hashes: [tx.hash, B256::ZERO, B256::ZERO, B256::ZERO], tx_count: 1,
                                expected_net_profit_wei: re_verify.profit_wei, bid_wei: sim.bid_wei,
                                pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                            };
                            tracker.track(permit, pending_bundle);
                            tob_sent += 1;
                            eprintln!("live blk {head}->{} profit {:.6} ETH, bid {}bps, sent={}/{} [{}]", head + 1, re_verify.profit_wei as f64 / 1e18, bid_bps, report.accepted(), report.count, report.summary());
                        }
                        Err(denial) => {
                            eprintln!("live blk {head} denied by safety guard: {}", denial.code());
                        }
                    }
                } else {
                    phantom_tob.insert_with_ttl(top_sig, &po.routes[0], head, 50);
                }
                } else {
                    phantom_tob.insert_with_ttl(top_sig, &po.routes[0], head, 50);
                }
            }
        }
        let tob_ms = t_tob.elapsed().as_millis();

        // --- Mempool backrunning: scan pending txs within the 12-second slot ---
        let mut pending_scanned = 0usize;
        let mut victim_hits = 0usize;
        let mut bundles_sent = 0usize;
        if mempool_enabled {
            let slot_start = Instant::now();
            let slot_deadline = Duration::from_secs(11); // leave 1s margin before next block
            let poll_interval = Duration::from_millis(poll_ms);

            while slot_start.elapsed() < slot_deadline {
                // Check for new head: if a new block arrived, break out to process it
                if let Ok(new_head) = rpc.head() {
                    if new_head > head {
                        break;
                    }
                }

                // Poll pending block
                let pending_block: Option<alloy_rpc_types_eth::Block> = rpc.rt.block_on(async {
                    rpc.provider.raw_request::<_, Option<alloy_rpc_types_eth::Block>>(
                        "eth_getBlockByNumber".into(),
                        ("pending", true),
                    ).await.ok().flatten()
                });

                let Some(pb) = pending_block else {
                    std::thread::sleep(poll_interval);
                    continue;
                };

                let pending_txs: Vec<alloy_rpc_types_eth::Transaction> = pb.transactions.into_transactions().collect();
                let mut filtered = FilteredPending::default();
                pending_filter.filter(&pending_txs, next_bf, &mut seen_ring, &mut filtered);
                pending_scanned += filtered.count;

                // Process filtered pending txs within the slot budget (never overrun 12s slot)
                let sim_cap = filtered.count.min(max_sim_per_slot);
                for fi in 0..sim_cap {
                    if slot_start.elapsed() >= slot_deadline {
                        break;
                    }
                    let victim_idx = filtered.indices[fi];
                    let victim_hash = filtered.hashes[fi];
                    let victim_tx_rpc = &pending_txs[victim_idx];

                    // Convert RPC tx to replay-compatible Recovered tx for evm2 simulation
                    let (envelope, signer_addr) = victim_tx_rpc.inner.clone().into_parts();
                    let victim_recovered = alloy_consensus::transaction::Recovered::new_unchecked(
                        envelope.map_eip4844(alloy_consensus::TxEip4844::from),
                        signer_addr,
                    );

                    // Simulate victim on evm2 atop empty cache (backend pinned at head; never mutates original)
                    let sim_result = simulate_victim_on_evm2(
                        &backend, head_env.spec_id, next_env, &fc, &victim_recovered,
                    );
                    let Some((victim_logs, post_victim_cache)) = sim_result else {
                        continue; // victim reverted or emitted 0 logs
                    };

                    // Apply victim's logs onto isolated scratch graph so base graph is never dirtied
                    victim_graph.clone_from(&graph);
                    let mut victim_upd = UpdateResult::default();
                    updater.apply_logs_into(&mut victim_graph, &victim_logs, &mut victim_upd);
                    if victim_upd.count == 0 {
                        continue;
                    }

                    // Refresh out-of-window CL ticks and edges for touched pools, then plan on isolated graph
                    discovery::refresh_out_of_window_cl_ticks(&rpc, head, &mut victim_graph, victim_upd.touched_pools());
                    strategy::refresh_pool_edges(&mut victim_graph, &math, victim_upd.touched_pools());
                    let mut victim_ctx = PlanContext {
                        block_number: head + 1,
                        base_fee_wei: next_bf,
                        priority_fee_wei: 0, // mempool bundles use 0 priority fee
                        max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
                        ..PlanContext::default()
                    };
                    victim_upd.fill_context(&mut victim_ctx);
                    let victim_po = strategy::plan(&victim_graph, &victim_ctx, &params, &hybrid, &mut arena);

                    if victim_po.route_count == 0 {
                        continue;
                    }

                    // Filter victim_po to a single non-suppressed route <= 8 steps so stale phantom routes
                    // cannot burn 30s of cold RPC verification on every victim hit.
                    let mut chosen_route: Option<(mevbot::types::PlannedRoute, u64)> = None;
                    for ri in 0..victim_po.route_count.min(MAX_CALLS_PER_PLAN) {
                        let r = victim_po.routes[ri];
                        if r.step_count == 0 || r.step_count > 8 {
                            continue;
                        }
                        let r_sig = mevbot::landing::live_loop::PhantomTobCache::route_sig(&r);
                        if phantom_tob.is_suppressed(r_sig, head) {
                            continue;
                        }
                        chosen_route = Some((r, r_sig));
                        break;
                    }
                    let Some((best_v_route, best_v_sig)) = chosen_route else {
                        continue;
                    };

                    victim_hits += 1;

                    let mut single_vpo = mevbot::types::PlanOutput::default();
                    single_vpo.routes[0] = best_v_route;
                    single_vpo.route_count = 1;

                    // Verify on evm2 atop post-victim cache with live searcher as caller (matches FlashArb.owner)
                    let exec_spec = match executor_addr {
                        Some(addr) => Executor::Deployed(addr),
                        None => Executor::Initcode(initcode.clone()),
                    };
                    let victim_verifier = match BundleVerifier::new_with_caller(
                        &backend, head_env.spec_id, next_env, &post_victim_cache,
                        exec_spec, U256::ZERO, addrs::WETH, next_bf.saturating_add(1), signer.address(),
                    ) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let Some((v_idx, v_vr, _)) = verify_plan_on_evm2(&victim_verifier, &single_vpo, next_bf.saturating_add(1)) else {
                        phantom_tob.insert_with_ttl(best_v_sig, &best_v_route, head, 50);
                        continue;
                    };
                    let mut v_route = single_vpo.routes[v_idx];

                    // Cheap skill-first bidding for mempool bundles
                    let v_gross = u128::try_from(v_route.expected_gross_profit).unwrap_or(0);
                    let v_gas_cost = next_bf.saturating_mul(v_vr.gas_used as u128);
                    let v_bid_bps = auction.optimal_bid_bps(v_gross, v_gas_cost, 0).clamp(min_bid_bps, max_bid_bps);
                    v_route.bid_bps = v_bid_bps;
                    v_route.min_profit = U256::from(next_bf.saturating_mul(v_vr.gas_used as u128));
                    let v_calldata = encode_execute_and_bid(&v_route);
                    let v_re = victim_verifier.verify(&[CandidateTx { calldata: v_calldata.clone(), gas_limit: 0 }]);
                    if !v_re.status || v_re.profit_wei <= 0 {
                        continue;
                    }

                    // Safety guard check
                    let v_sim = SimVerification {
                        target_block: head + 1, sim_ok: v_re.status, net_profit_wei: v_re.profit_wei,
                        gas_used: v_re.gas_used, bid_wei: u128::try_from(v_re.coinbase_wei).unwrap_or(u128::MAX),
                        executor_has_profit_guard: true,
                    };
                    let v_intent = BundleIntent {
                        target_block: head + 1, current_head: head, base_fee_wei: next_bf,
                        max_fee_per_gas_wei: next_bf.saturating_mul(115) / 100,
                        gas_limit: v_re.gas_used * 12 / 10,
                    };
                    let v_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                    match guard.authorize_send(v_ts, &v_intent, &v_sim) {
                        Ok(permit) => {
                            let our_tx = sign_eip1559(&guard, &signer, &TxParams {
                                chain_id: 1, nonce: live_nonce, gas_limit: v_intent.gas_limit,
                                max_fee_per_gas: next_bf.saturating_mul(115) / 100,
                                max_priority_fee_per_gas: 0,
                                to: executor_addr.unwrap_or(victim_verifier.executor()),
                                value: U256::ZERO, input: v_calldata,
                            }).map_err(|e| format!("sign: {e}"))?;

                            // Build 2-tx backrun bundle: target swap first, our arb second
                            let target_raw = encode_victim_raw(&victim_recovered);
                            let mut req = BundleRequest::new(head + 1);
                            req.push_raw(victim_hash, &target_raw).map_err(|e| format!("push_raw: {e}"))?;
                            req.push(&our_tx).map_err(|e| format!("push arb: {e}"))?;
                            assert_eq!(req.len(), 2, "backrun bundle must be exactly 2 txs");
                            assert_eq!(*req.txs().first().unwrap() != *req.txs().last().unwrap(), true, "txs must differ");

                            let report = rpc.rt.block_on(client.send_bundle(&guard, &permit, &req)).map_err(|e| format!("send: {e}"))?;
                            let bundle_id = count * 1000 + bundles_sent as u64;
                            let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                v_ts, bundle_id, head + 1,
                                report.first_bundle_hash().map(str::to_string),
                                &[victim_hash, our_tx.hash], v_sim.bid_wei, v_re.profit_wei,
                                report.accepted() as u8, send_mode == SendMode::Live,
                            ));
                            let pending_bundle = PendingBundle {
                                bundle_id, target_block: head + 1,
                                tx_hashes: [victim_hash, our_tx.hash, B256::ZERO, B256::ZERO], tx_count: 2,
                                expected_net_profit_wei: v_re.profit_wei, bid_wei: v_sim.bid_wei,
                                pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                            };
                            tracker.track(permit, pending_bundle);
                            bundles_sent += 1;
                            eprintln!("backrun blk {head}->{} target={:#x} profit {:.6} ETH, bid {}bps, sent={}/{} [{}]", head + 1, victim_hash, v_re.profit_wei as f64 / 1e18, v_bid_bps, report.accepted(), report.count, report.summary());
                        }
                        Err(denial) => {
                            eprintln!("mempool blk {head} denied: {}", denial.code());
                        }
                    }
                }

                std::thread::sleep(poll_interval);
            }
        }

        // Per-block telemetry
        eprintln!("live blk {head}: sync={sync_ms}ms, tob_ms={tob_ms}ms, tob_routes={tob_routes}, pending_scanned={pending_scanned}, target_hits={victim_hits}, bundles_sent={}", tob_sent + bundles_sent);

        // Periodic clean re-hydration: picks up new pools and drops dead ones, then resumes log sync
        // from `last` (== head). Safety guard, tracker, seen ring, params reloader and nonce are untouched.
        if rehydrate_blocks > 0 && count % rehydrate_blocks == 0 {
            let t_re = Instant::now();
            match rehydrate_graph(&rpc, head) {
                Ok(new_graph) => {
                    graph = new_graph;
                    updater.rebuild(&graph);
                    victim_graph.clone_from(&graph);
                    phantom_tob = mevbot::landing::live_loop::PhantomTobCache::new();
                    eprintln!("live rehydrate blk {head}: pools={} ({}ms)", graph.pool_count, t_re.elapsed().as_millis());
                }
                Err(e) => eprintln!("live rehydrate blk {head} failed ({}ms), keeping existing graph: {e}", t_re.elapsed().as_millis()),
            }
        }
    }
    // Final reconciliation
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (c, m) = tracker.reconcile(last + 100, ts, &mut guard, &mut ledger, |_| None);
    if c > 0 || m > 0 {
        eprintln!("live final reconcile: confirmed={c} missed={m}");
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

fn cmd_wallet(a: &Args) -> Result<(), String> {
    let signer = SearcherSigner::from_env().map_err(|e| format!("MEV_KEY: {e}"))?;
    println!("address: {}", signer.address());
    if let Some(rpc_urls) = a.get("rpc") {
        let rpc = ChainRpc::connect(rpc_urls)?;
        let bal = rpc.rt.block_on(async { rpc.provider.get_balance(signer.address()).await }).map_err(|e| format!("eth balance: {e}"))?;
        let nonce = rpc.rt.block_on(async { rpc.provider.get_transaction_count(signer.address()).await }).map_err(|e| format!("nonce: {e}"))?;
        println!("eth_balance: {} wei ({:.6} ETH)", bal, f64::from(bal) / 1e18);
        // WETH balance via eth_call balanceOf(address)
        let weth_bal = rpc.rt.block_on(async {
            let call_data = {
                let mut d = vec![0x70, 0xa0, 0x82, 0x31]; // balanceOf(address) selector
                d.extend_from_slice(&[0u8; 12]);
                d.extend_from_slice(signer.address().as_ref());
                d
            };
            let tx = alloy_rpc_types_eth::TransactionRequest::default()
                .to(addrs::WETH)
                .input(alloy_primitives::Bytes::from(call_data).into());
            rpc.provider.call(tx).await
        }).unwrap_or_default();
        let weth = if weth_bal.len() >= 32 { U256::from_be_slice(&weth_bal[weth_bal.len()-32..]) } else { U256::ZERO };
        println!("weth_balance: {} wei ({:.6} WETH)", weth, f64::from(weth) / 1e18);
        println!("nonce: {nonce}");
    }
    Ok(())
}

fn cmd_deploy_executor(a: &Args) -> Result<(), String> {
    use mevbot::landing::titan::sign_eip1559_create;
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let rpc = ChainRpc::connect(&a.rpc_urls()?)?;
    let head = rpc.head()?;
    let do_send = a.has_flag("send") && a.has_flag("confirm-real-money");
    let (signer, ephemeral) = match SearcherSigner::from_env() {
        Ok(s) => (s, false),
        Err(e) if do_send => return Err(format!("MEV_KEY required with --send --confirm-real-money: {e}")),
        Err(_) => (SearcherSigner::random(), true),
    };
    let deployer = signer.address();
    let nonce = rpc
        .rt
        .block_on(async { rpc.provider.get_transaction_count(deployer).await })
        .map_err(|e| format!("nonce: {e}"))?;
    let predicted_addr = deployer.create(nonce);

    // Simulate deployment via evm2 on the live head block
    let mut replayer = Replayer::new(&rpc, head);
    let data = replayer.fetch_block(head)?;
    let backend = replayer.backend_for(&data);
    let next_env = data.next_env(addrs::TITAN_BUILDER);
    let basefee: u128 = next_env.basefee.to();
    let (_, final_cache) = replayer.step_data(&data, |_, _, _| Next::Continue)?;
    let fc = final_cache.unwrap_or_default();
    BundleVerifier::new(
        &backend,
        data.env.spec_id,
        next_env,
        &fc,
        Executor::Initcode(initcode.clone()),
        U256::ZERO,
        addrs::WETH,
        basefee + 1_000_000_000,
    )
    .map_err(|e| format!("evm2 simulation: {e}"))?;

    // Estimate exact deployment gas via eth_estimateGas (bounded headroom)
    let est_gas: u64 = rpc
        .rt
        .block_on(async {
            let req = alloy_rpc_types_eth::TransactionRequest::default()
                .from(deployer)
                .input(initcode.clone().into());
            rpc.provider.estimate_gas(req).await
        })
        .unwrap_or(1_800_000);
    let gas_limit = (est_gas + est_gas / 10).min(3_000_000);
    let priority_fee: u128 = a.get("priority-fee-wei").and_then(|s| s.parse().ok()).unwrap_or(10_000_000); // 0.01 gwei cheap tip
    let max_fee: u128 = basefee.saturating_mul(125) / 100 + priority_fee;

    if ephemeral {
        println!("note: MEV_KEY unset; simulated with ephemeral deployer address");
    }
    println!("deployer: {deployer}");
    println!("deployer_nonce: {nonce}");
    println!("executor_bytecode_len: {} bytes", initcode.len());
    println!("predicted_create_address: {predicted_addr}");
    println!("current_basefee: {basefee} wei ({:.4} gwei)", basefee as f64 / 1e9);
    println!("estimated_gas: {est_gas} (limit {gas_limit})");
    println!(
        "estimated_cost_at_basefee: {:.6} ETH (max_fee budget {:.6} ETH)",
        (est_gas as u128 * (basefee + priority_fee)) as f64 / 1e18,
        (gas_limit as u128 * max_fee) as f64 / 1e18,
    );

    if do_send {
        let balance = rpc
            .rt
            .block_on(async { rpc.provider.get_balance(deployer).await })
            .map_err(|e| format!("balance: {e}"))?;
        let required = U256::from(gas_limit as u128 * max_fee);
        if balance < required {
            return Err(format!(
                "insufficient deployer ETH: balance {} wei < max_fee budget {} wei",
                balance, required
            ));
        }
        println!("\n** BROADCASTING DEPLOYMENT TRANSACTION **");
        let signed = sign_eip1559_create(&signer, 1, nonce, gas_limit, max_fee, priority_fee, initcode)
            .map_err(|e| format!("sign create tx: {e}"))?;
        println!("tx_hash: {:#x}", signed.hash);
        let pending = rpc
            .rt
            .block_on(async { rpc.provider.send_raw_transaction(&signed.raw).await })
            .map_err(|e| format!("broadcast create tx: {e}"))?;
        println!("broadcasted: {:#x}; waiting for receipt...", pending.tx_hash());
        let receipt = rpc
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(90), pending.get_receipt())
                    .await
                    .map_err(|_| "receipt timeout (90s)".to_string())?
                    .map_err(|e| format!("receipt: {e}"))
            })?;
        let ok = receipt.status();
        let deployed = receipt.contract_address.unwrap_or(predicted_addr);
        println!(
            "mined: block={} status={} gas_used={} contract={deployed}",
            receipt.block_number.unwrap_or(0),
            ok,
            receipt.gas_used
        );
        if !ok {
            return Err(format!("deployment transaction reverted: {:#x}", signed.hash));
        }
    } else if a.has_flag("send") {
        println!("\nnote: --send requires --confirm-real-money to actually broadcast");
    }
    Ok(())
}

fn cmd_titan_ping(a: &Args) -> Result<(), String> {
    let url = a.get("builder-url").unwrap_or(TITAN_URL);
    let auth = FlashbotsAuth::from_env_or_ephemeral().map_err(|e| format!("auth: {e}"))?;
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"eth_sendBundle","params":[{"txs":[],"blockNumber":"0x0"}]}"#;
    let sig = auth.header_value(body).map_err(|e| format!("sign: {e}"))?;

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("rt: {e}"))?;
    let t0 = Instant::now();
    let result = rt.block_on(async {
        let client = reqwest::Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("client: {e}"))?;
        let resp = client
            .post(url)
            .header("content-type", "application/json")
            .header("X-Flashbots-Signature", &sig)
            .body(body.to_vec())
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| format!("request: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Ok::<_, String>((status.as_u16(), text))
    });
    let rtt_ms = t0.elapsed().as_millis();

    match result {
        Ok((status, body)) => {
            println!("url: {url}");
            println!("identity: {}", auth.address());
            println!("http_status: {status}");
            println!("rtt_ms: {rtt_ms}");
            let summary: String = body.chars().take(200).collect();
            println!("response: {summary}");
            Ok(())
        }
        Err(e) => {
            println!("url: {url}");
            println!("error: {e}");
            println!("rtt_ms: {rtt_ms}");
            Err(e)
        }
    }
}

fn append_jsonl(path: &Path, v: &serde_json::Value) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
    writeln!(f, "{v}").map_err(|e| e.to_string())
}
