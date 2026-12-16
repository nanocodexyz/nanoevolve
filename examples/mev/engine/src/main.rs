//! mevbot: TigerStyle Ethereum mainnet atomic-arbitrage engine on evm2 + Solar.

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, Bytes, Log, U256};
use alloy_provider::Provider;
use evm2::evm::Cache;
use alloy_primitives::map::{AddressMap, AddressSet};
use mevbot::{
    dst,
    fork::{BlockchainDb, BlockchainDbMeta, ForkEnv, SharedBackend, account_from_parts},
    landing::{
        AdversarialBidder, AuctionModel, BidContext, BuilderBidSchedule, BuilderKind, BuilderSet,
        BundleIntent, CompetitorObservation, CompetitorTracker, LandingClient, Ledger, LedgerRecord,
        OpportunityKind, PendingBundle, PendingBundleTracker, SafetyConfig, SafetyGuard,
        SearcherSigner, SendMode, SimVerification, identify_block_builder,
        titan::{BundleRequest, FlashbotsAuth, TxParams, sign_eip1559, TITAN_URL},
        mempool::{SeenTxRing, PendingFilter, FilteredPending, default_dex_routers, simulate_victim_on_evm2, encode_victim_raw},
    },
    liquidation::{LiquidationCandidate, LiquidationEngine},
    limits::{addrs, MAX_CALLS_PER_PLAN, MAX_STEPS_PER_TX},
    state::{
        discovery::{self, ChainRpc, DiscoveryConfig},
        replay::{self, Next, Replayer, TxInfo},
        updater::{GraphUpdater, UpdateResult, topics},
        verify::{BundleVerifier, CandidateTx, Executor, MAX_TX_GAS, SEARCHER_BALANCE, VerifyResult},
    },
    strategy::{self, ParamsReloader, SearchArena, StrategyParams, fast_math::HybridMath},
    types::{PlanContext, PlannedRoute, PoolData},
    venues::{ExactVenueMath, encode::encode_execute_packed as encode_execute_and_bid},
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
        cap_v2: 240,
        cap_v3: 420,
        cap_v4: 220,
        cap_curve: 50,
        cap_balancer: 24,
        cap_vault: 24,
        tick_words: 4,
        ..DiscoveryConfig::default()
    }
}

/// Live-only discovery: expanded coverage over V2/V3/V4/Curve/Balancer/Vault/Ring pools.
/// Kept separate from `default_discovery_cfg` so `cmd_backtest` benchmarks stay comparable.
/// Totals stay strictly under `MAX_POOLS` (2048).
fn live_discovery_cfg(lookback: u64) -> DiscoveryConfig {
    let mut cfg = DiscoveryConfig::live_expanded();
    cfg.lookback_blocks = lookback;
    cfg
}

const LIVE_DISCOVERY_LOOKBACK: u64 = 256;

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
        || *t0 == topics::pancake_v3_swap()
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
    verify_plan_on_evm2_with_route(verifier, plan, gas_price).map(|(i, _, vr, pools)| (i, vr, pools))
}

#[inline]
fn verify_surplus_wei(vr: &VerifyResult) -> i128 {
    vr.profit_wei.saturating_add(i128::try_from(vr.coinbase_wei).unwrap_or(i128::MAX))
}

#[inline]
fn verify_rank(vr: &VerifyResult) -> (i128, i128) {
    let (_, auct) = auction_expected(vr.profit_wei, vr.coinbase_wei, None);
    (auct, vr.profit_wei)
}

fn verify_plan_on_evm2_with_route(
    verifier: &BundleVerifier,
    plan: &mevbot::types::PlanOutput,
    gas_price: u128,
) -> Option<(usize, PlannedRoute, VerifyResult, Vec<Address>)> {
    let mut best: Option<(usize, PlannedRoute, VerifyResult, Vec<Address>)> = None;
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
            let take = best.as_ref().map_or(true, |(_, _, b, _)| verify_rank(&res) > verify_rank(b));
            if take {
                best = Some((i, route, res, pools));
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
                // stacked sub-cycles, keeping each sub-cycle iff appending it increases real
                // economic surplus (gross - gas) and auction-expected value while staying net > 0.
                let mut good_subs: Vec<(usize, usize, U256)> = Vec::new();
                let mut prefix_surplus: i128 = 0;
                let mut prefix_rank: (i128, i128) = (i128::MIN, i128::MIN);
                let total_steps = route.step_count.max(1) as u64;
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
                    let sub_gas = (route.estimated_gas.max(120_000).saturating_mul(pos as u64) / total_steps).max(120_000);
                    cand.estimated_gas = sub_gas;
                    cand.min_profit = U256::from(1u64);
                    let sr = verifier.verify(&[CandidateTx { calldata: encode_execute_and_bid(&cand), gas_limit: 0 }]);
                    let sr_surplus = verify_surplus_wei(&sr);
                    let sr_rank = verify_rank(&sr);
                    if sr.status && sr.profit_wei > 0 && sr_surplus > prefix_surplus && sr_rank > prefix_rank {
                        good_subs.push((lo, hi, sub_amt));
                        prefix_surplus = sr_surplus;
                        prefix_rank = sr_rank;
                        let mut stored = cand;
                        stored.min_profit = U256::from(gas_price).saturating_mul(U256::from(sr.gas_used.max(120_000)));
                        let pools = route_pools(&stored);
                        let take = best.as_ref().map_or(true, |(_, _, b, _)| sr_rank > verify_rank(b));
                        if take { best = Some((i, stored, sr, pools)); }
                    } else {
                        // Scale down only the failing sub-cycle while preserving good_subs at 100%.
                        let sub_start = pos - (hi - lo);
                        let prev_max_in = good_subs.iter().map(|(_, _, a)| *a).fold(U256::ZERO, U256::max);
                        for scale_num in [98u128, 95, 90, 80, 65, 50] {
                            let scaled_amt = sub_amt * U256::from(scale_num) / U256::from(100u128);
                            if scaled_amt.is_zero() {
                                break;
                            }
                            let mut sc_cand = cand;
                            if good_subs.is_empty() {
                                sc_cand.steps[0].amount_override = U256::ZERO;
                            } else {
                                sc_cand.steps[sub_start].amount_override = scaled_amt;
                            }
                            sc_cand.amount_in = prev_max_in.max(scaled_amt);
                            let sc_sr = verifier.verify(&[CandidateTx {
                                calldata: encode_execute_and_bid(&sc_cand),
                                gas_limit: 0,
                            }]);
                            let sc_surplus = verify_surplus_wei(&sc_sr);
                            let sc_rank = verify_rank(&sc_sr);
                            if sc_sr.status && sc_sr.profit_wei > 0 && sc_surplus > prefix_surplus && sc_rank > prefix_rank {
                                good_subs.push((lo, hi, scaled_amt));
                                prefix_surplus = sc_surplus;
                                prefix_rank = sc_rank;
                                let mut stored = sc_cand;
                                stored.min_profit = U256::from(gas_price).saturating_mul(U256::from(sc_sr.gas_used.max(120_000)));
                                let pools = route_pools(&stored);
                                let take = best.as_ref().map_or(true, |(_, _, b, _)| sc_rank > verify_rank(b));
                                if take {
                                    best = Some((i, stored, sc_sr, pools));
                                }
                                break;
                            }
                        }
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
                    let take = best.as_ref().map_or(true, |(_, _, b, _)| verify_rank(&r2) > verify_rank(b));
                    if take {
                        best = Some((i, scaled, r2, pools));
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

/// Swap/pool event topics (excluding ERC20 Transfer, which is address-filtered separately).
fn updater_swap_topics() -> Vec<B256> {
    vec![
        topics::v2_sync(),
        topics::v3_swap(),
        topics::pancake_v3_swap(),
        topics::v3_mint(),
        topics::v3_burn(),
        topics::v4_swap(),
        topics::v4_modify(),
        topics::psm_file(),
        topics::fluid_swap(),
        // Additional swap topics recognized by is_swap_log / updater:
        alloy_primitives::b256!("0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"),
        alloy_primitives::b256!("0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140"),
        alloy_primitives::b256!("0xb2e76ae99761dc136e598d4a629bb347eccb9532a5f8bbd72c18467c3c34cc98"),
        alloy_primitives::b256!("0x143f1f8e861fbdeddd5b46e844b7d3ac7b86a122f36e8c463859ee6811b1f29c"),
        alloy_primitives::b256!("0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b"),
    ]
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn parse_u64_json(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?;
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u64::from_str_radix(hex, 16).ok()
}

fn parse_u256_json(v: &serde_json::Value) -> Option<U256> {
    let s = v.as_str()?;
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if hex.is_empty() {
        return Some(U256::ZERO);
    }
    U256::from_str_radix(hex, 16).ok()
}

/// Token/pool addresses for which GraphUpdater consumes ERC20 Transfer logs (LitePsm + RingV2 only).
fn collect_transfer_addrs(graph: &mevbot::graph::PoolGraph) -> Vec<Address> {
    let mut seen = AddressSet::default();
    for p in graph.pools.iter().flatten() {
        if matches!(p.data, PoolData::LitePsm(_) | PoolData::RingV2(_)) {
            if !p.address.is_zero() {
                seen.insert(p.address);
            }
            if !p.token0_addr.is_zero() {
                seen.insert(p.token0_addr);
            }
            if !p.token1_addr.is_zero() {
                seen.insert(p.token1_addr);
            }
        }
    }
    seen.into_iter().collect()
}

/// Known DEX routers, aggregators, and tracked pool addresses prioritized in mempool filtering.
fn collect_known_mempool_targets(graph: &mevbot::graph::PoolGraph) -> AddressSet {
    let mut set = AddressSet::default();
    for &r in default_dex_routers() {
        set.insert(r);
    }
    for p in graph.pools.iter().flatten() {
        if p.active && !p.address.is_zero() {
            set.insert(p.address);
        }
    }
    set
}

fn parse_logs_with_order(resp: &serde_json::Value, out: &mut Vec<(u64, u64, Log)>) {
    let Some(arr) = resp.as_array() else { return };
    for entry in arr {
        let Some(addr) = entry["address"].as_str().and_then(|s| s.parse::<Address>().ok()) else { continue };
        let tps: Vec<B256> = entry["topics"].as_array()
            .map(|a| a.iter().filter_map(|t| t.as_str().and_then(|s| s.parse().ok())).collect())
            .unwrap_or_default();
        let data_bytes: Vec<u8> = discovery::hex_value(&entry["data"]).unwrap_or_default();
        let blk = parse_u64_json(&entry["blockNumber"]).unwrap_or(0);
        let lidx = parse_u64_json(&entry["logIndex"]).unwrap_or(0);
        let log = Log::new(addr, tps, Bytes::from(data_bytes)).expect("log");
        out.push((blk, lidx, log));
    }
}

/// Single-RTT batched sync for a new block: fetches block header, searcher nonce & balance,
/// swap-topic logs, and address-filtered ERC20 Transfer logs (LitePsm/RingV2 only) in one batch.
fn sync_block_batch(
    rpc: &ChainRpc,
    prev_last: u64,
    head: u64,
    signer: Address,
    beneficiary: Address,
    transfer_addrs: &[Address],
) -> Result<(ForkEnv, evm2::env::BlockEnv, u64, U256, U256, Vec<Log>, serde_json::Value), String> {
    let head_hex = format!("0x{head:x}");
    let from = prev_last.saturating_add(1);
    let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::with_capacity(6);
    reqs.push(("eth_getBlockByNumber", json!([head_hex, true])));
    reqs.push(("eth_getTransactionCount", json!([signer, head_hex])));
    reqs.push(("eth_getBalance", json!([signer, head_hex])));
    reqs.push(("eth_getBalance", json!([beneficiary, head_hex])));
    let has_logs = from <= head;
    if has_logs {
        let swap_t0: Vec<String> = updater_swap_topics().iter().map(|t| format!("{t:#x}")).collect();
        reqs.push(("eth_getLogs", json!([{
            "fromBlock": format!("0x{from:x}"),
            "toBlock": head_hex,
            "topics": [swap_t0]
        }])));
        if !transfer_addrs.is_empty() {
            let tr_topic = format!("{:#x}", topics::erc20_transfer());
            reqs.push(("eth_getLogs", json!([{
                "fromBlock": format!("0x{from:x}"),
                "toBlock": head_hex,
                "address": transfer_addrs,
                "topics": [[tr_topic]]
            }])));
        }
    }
    let mut resps = Vec::new();
    let mut block_val: Option<serde_json::Value> = None;
    for attempt in 0..6u32 {
        resps = rpc.batch(reqs.clone());
        if let Some(Some(v)) = resps.first()
            && !v.is_null()
        {
            block_val = Some(v.clone());
            break;
        }
        if attempt < 5 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    let block_val = block_val.ok_or_else(|| format!("block {head} batch missing or null"))?;
    let block_json = block_val.clone();
    let block: alloy_rpc_types_eth::Block = serde_json::from_value(block_val)
        .map_err(|e| format!("block {head} decode: {e}"))?;
    let env = ForkEnv::from_header(1, &block.header);
    let h = &block.header;
    let mut next_env = env.block;
    next_env.number = U256::from(h.number + 1);
    next_env.timestamp = U256::from(h.timestamp + 12);
    let next_bf = alloy_eips::eip1559::BaseFeeParams::ethereum()
        .next_block_base_fee(h.gas_used, h.gas_limit, h.base_fee_per_gas.unwrap_or_default());
    next_env.basefee = U256::from(next_bf);
    next_env.beneficiary = beneficiary;

    let nonce = resps.get(1).and_then(|o| o.as_ref()).and_then(parse_u64_json).unwrap_or(0);
    let balance = resps.get(2).and_then(|o| o.as_ref()).and_then(parse_u256_json).unwrap_or(U256::ZERO);
    let beneficiary_bal = resps.get(3).and_then(|o| o.as_ref()).and_then(parse_u256_json).unwrap_or(U256::ZERO);

    let mut ordered_logs: Vec<(u64, u64, Log)> = Vec::new();
    if has_logs {
        if let Some(Some(v)) = resps.get(4) {
            parse_logs_with_order(v, &mut ordered_logs);
        }
        if let Some(Some(v)) = resps.get(5) {
            parse_logs_with_order(v, &mut ordered_logs);
        }
        ordered_logs.sort_unstable_by_key(|(b, i, _)| (*b, *i));
    }
    let logs = ordered_logs.into_iter().map(|(_, _, l)| l).collect();
    Ok((env, next_env, nonce, balance, beneficiary_bal, logs, block_json))
}

/// Harvests any newly fetched contract bytecodes from BlockchainDb into our persistent code_cache.
fn harvest_code_cache(db: &BlockchainDb, code_cache: &mut AddressMap<Bytes>) {
    for (addr, info_opt) in db.accounts() {
        if code_cache.contains_key(&addr) {
            continue;
        }
        if let Some(info) = info_opt
            && let Some(bc) = info.code
        {
            let raw = bc.bytes();
            if !raw.is_empty() {
                code_cache.insert(addr, raw.clone());
            }
        }
    }
}

/// Seeds db with exact block accounts and storage slots touched by one or more calls via
/// a single batched debug_traceCall(prestateTracer, disableCode: true) RPC roundtrip.
fn prefetch_prestate_calls(
    rpc: &ChainRpc,
    block: u64,
    calls: &[(serde_json::Value, Option<serde_json::Value>)],
    skip_override_addr: Option<Address>,
    code_cache: &mut AddressMap<Bytes>,
    db: &BlockchainDb,
) {
    let _ = mevbot::fork::prestate::prefetch_prestate_calls(
        rpc, block, calls, skip_override_addr, code_cache, db,
    );
}

/// Returns true iff `route` actually touches at least one pool modified by the victim tx.
/// Prevents stale top-of-block routes from being re-submitted as fake backruns on unrelated victims.
fn route_touches_victim_pool(
    route: &PlannedRoute,
    graph: &mevbot::graph::PoolGraph,
    touched: &[mevbot::types::PoolId],
) -> bool {
    for &pid in touched {
        let Some(entry) = graph.pools.get(pid.0 as usize).and_then(|o| o.as_ref()) else {
            continue;
        };
        let singleton_pid: Option<B256> = match &entry.data {
            mevbot::types::PoolData::UniV4(s) => Some(s.pool_id),
            mevbot::types::PoolData::BalancerV2(s) => Some(s.pool_id),
            _ => None,
        };
        for s in 0..route.step_count.min(mevbot::limits::MAX_STEPS_PER_TX) {
            let step = &route.steps[s];
            if step.pool != entry.address {
                continue;
            }
            if let Some(expected_pid) = singleton_pid {
                if step.pool_id == expected_pid {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

#[inline]
fn primary_pool_of_route(route: &PlannedRoute) -> Address {
    if route.step_count > 0 { route.steps[0].pool } else { Address::ZERO }
}

/// Deterministic RFC-4122-shaped UUID for Flashbots/Titan/Beaverbuild `replacementUuid` atomic bid escalation.
fn make_replacement_uuid(
    target_block: u64,
    kind: OpportunityKind,
    primary_pool: Address,
    anchor: B256,
) -> String {
    let mut a = target_block.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ ((kind as u64) << 56);
    let mut b = 0xBF58_476D_1CE4_E5B9u64;
    let p = primary_pool.as_slice();
    let h = anchor.as_slice();
    a ^= u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]);
    b ^= u64::from_le_bytes([p[12], p[13], p[14], p[15], p[16], p[17], p[18], p[19]]);
    a ^= u64::from_le_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]);
    b ^= u64::from_le_bytes([h[24], h[25], h[26], h[27], h[28], h[29], h[30], h[31]]);
    a = (a ^ (a >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    b = (b ^ (b >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_be_bytes());
    bytes[8..].copy_from_slice(&b.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Passive on-chain rival intelligence scanner: identifies the winning block builder and top-of-block
/// rival searcher transactions touching our tracked pools, feeding live observations into [CompetitorTracker].
fn scan_block_rivals(
    _rpc: &ChainRpc,
    head: u64,
    tracked_pools: &std::collections::HashSet<Address>,
    swap_logs: &[Log],
    tracker: &mut CompetitorTracker,
    self_addr: Address,
    prefetched_block: &serde_json::Value,
) {
    let blk = prefetched_block;
    let miner: Address = blk
        .get("miner")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(Address::ZERO);
    let extra = blk
        .get("extraData")
        .and_then(discovery::hex_value)
        .unwrap_or_default();
    let builder = identify_block_builder(miner, &extra).unwrap_or(BuilderKind::Custom);
    tracker.observe_block_builder(head, builder);

    let base_fee = blk
        .get("baseFeePerGas")
        .and_then(|v| v.as_str())
        .and_then(|s| u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok())
        .unwrap_or(0);

    let first_swapped_pool = swap_logs
        .iter()
        .find(|l| tracked_pools.contains(&l.address))
        .map(|l| l.address)
        .unwrap_or(Address::ZERO);
    if first_swapped_pool == Address::ZERO {
        return;
    }

    let Some(txs) = blk.get("transactions").and_then(|v| v.as_array()) else { return };
    for (idx, tx) in txs.iter().take(5).enumerate() {
        let from: Address = tx
            .get("from")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(Address::ZERO);
        if from == self_addr {
            continue;
        }
        let to: Address = tx
            .get("to")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(Address::ZERO);
        if to == Address::ZERO {
            continue;
        }
        let gas_price = tx
            .get("gasPrice")
            .and_then(|v| v.as_str())
            .and_then(|s| u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok())
            .unwrap_or(0);
        let tip_per_gas = gas_price.saturating_sub(base_fee);
        let gas_limit = tx
            .get("gas")
            .and_then(|v| v.as_str())
            .and_then(|s| u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok())
            .unwrap_or(0);
        let est_tip_wei = tip_per_gas.saturating_mul((gas_limit.min(600_000) / 2) as u128);
        if tip_per_gas >= 1_000_000_000 && est_tip_wei >= 200_000_000_000_000 {
            let implied_surplus = est_tip_wei.saturating_mul(10_000) / 9_000;
            let kind = if idx == 0 { OpportunityKind::TopOfBlock } else { OpportunityKind::MempoolBackrun };
            tracker.observe(&CompetitorObservation {
                block_number: head,
                pool: first_swapped_pool,
                rival_addr: to,
                kind,
                builder,
                surplus_wei: implied_surplus,
                our_bid_wei: 0,
                rival_bid_wei: est_tip_wei,
                built_by_our_builders: true,
                we_landed: false,
            });
            break;
        }
    }
}

/// Differential multi-builder bundle set: signs at most 4 distinct bid tiers so every shaded
/// builder gets its own optimal bid while PendingBundle tracks 100% of signed tx hashes.
struct DifferentialBundles {
    per_builder: Vec<(BuilderKind, BundleRequest)>,
    fallback: BundleRequest,
    primary_hash: B256,
    alt_hashes: [B256; 3],
    alt_count: u8,
    headline_bid_bps: u16,
}

#[allow(clippy::too_many_arguments)]
fn build_differential_bundles<F>(
    guard: &SafetyGuard,
    signer: &SearcherSigner,
    sched: &BuilderBidSchedule,
    target_block: u64,
    nonce: u64,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    executor_addr: Address,
    victim: Option<(B256, &[u8])>,
    replacement_uuid: Option<&str>,
    mut encode_for_bid_bps: F,
) -> Result<DifferentialBundles, String>
where
    F: FnMut(u16) -> Bytes,
{
    let top_bps = sched.max_bid_bps;
    if top_bps == 0 {
        return Err("no profitable builder bid in schedule".into());
    }
    let mut tier_bps: [u16; 4] = [top_bps, 0, 0, 0];
    let mut tier_count = 1usize;

    for entry in sched.entries() {
        if entry.bid_bps == 0 {
            continue;
        }
        let q = if entry.bid_bps == top_bps {
            top_bps
        } else {
            ((entry.bid_bps + 12) / 25).saturating_mul(25).clamp(1, top_bps)
        };
        if !tier_bps[..tier_count].contains(&q) && tier_count < 4 {
            tier_bps[tier_count] = q;
            tier_count += 1;
        }
    }

    let mut tier_signed: [Option<mevbot::landing::titan::SignedTx>; 4] = [None, None, None, None];
    for i in 0..tier_count {
        let cd = encode_for_bid_bps(tier_bps[i]);
        let stx = sign_eip1559(
            guard,
            signer,
            &TxParams {
                chain_id: 1,
                nonce,
                gas_limit,
                max_fee_per_gas,
                max_priority_fee_per_gas,
                to: executor_addr,
                value: U256::ZERO,
                input: cd,
            },
        )
        .map_err(|e| format!("sign tier {i}: {e}"))?;
        tier_signed[i] = Some(stx);
    }

    let make_req = |stx: &mevbot::landing::titan::SignedTx| -> Result<BundleRequest, String> {
        let mut req = BundleRequest::new(target_block);
        if let Some(uuid) = replacement_uuid {
            req.set_replacement_uuid(Some(uuid.to_string()));
        }
        if let Some((vh, vraw)) = victim {
            req.push_raw(vh, vraw).map_err(|e| format!("push_raw: {e}"))?;
        }
        req.push(stx).map_err(|e| format!("push: {e}"))?;
        Ok(req)
    };

    let primary_tx = tier_signed[0].as_ref().expect("tier 0 signed");
    let fallback = make_req(primary_tx)?;
    let primary_hash = primary_tx.hash;
    let mut alt_hashes = [B256::ZERO; 3];
    let mut alt_count = 0u8;
    for i in 1..tier_count {
        if let Some(ref stx) = tier_signed[i] {
            alt_hashes[alt_count as usize] = stx.hash;
            alt_count += 1;
        }
    }

    let mut per_builder: Vec<(BuilderKind, BundleRequest)> = Vec::with_capacity(sched.count);
    for entry in sched.entries() {
        if entry.bid_bps == 0 {
            continue;
        }
        let mut chosen_idx = 0usize;
        let mut best_dist = u16::MAX;
        for i in 0..tier_count {
            let t = tier_bps[i];
            if t <= entry.bid_bps {
                let d = entry.bid_bps - t;
                if d < best_dist {
                    best_dist = d;
                    chosen_idx = i;
                }
            }
        }
        if best_dist == u16::MAX {
            for i in 0..tier_count {
                if tier_bps[i] < tier_bps[chosen_idx] {
                    chosen_idx = i;
                }
            }
        }
        let stx = tier_signed[chosen_idx].as_ref().expect("chosen tier signed");
        per_builder.push((entry.kind, make_req(stx)?));
    }

    Ok(DifferentialBundles {
        per_builder,
        fallback,
        primary_hash,
        alt_hashes,
        alt_count,
        headline_bid_bps: top_bps,
    })
}

/// Fetches canonical headers for reconciled target blocks in one JSON-RPC batch and feeds each
/// resolved bundle outcome into `AuctionModel::observe` and `CompetitorTracker::observe`.
fn observe_reconciled_outcomes(
    rpc: &ChainRpc,
    auction: &mut AuctionModel,
    competitor_tracker: &mut CompetitorTracker,
    builder_kinds: &[mevbot::landing::BuilderKind],
    outcomes: &[mevbot::landing::live_loop::ReconciledBundle],
) {
    if outcomes.is_empty() {
        return;
    }
    let mut unique_blocks: Vec<u64> = Vec::with_capacity(outcomes.len());
    for o in outcomes {
        if o.is_mev_share && !o.landed {
            continue;
        }
        if !unique_blocks.contains(&o.target_block) {
            unique_blocks.push(o.target_block);
        }
    }
    if unique_blocks.is_empty() {
        return;
    }
    let reqs: Vec<(&'static str, serde_json::Value)> = unique_blocks
        .iter()
        .map(|&blk| ("eth_getBlockByNumber", json!([format!("0x{blk:x}"), false])))
        .collect();
    let resps = rpc.batch(reqs);
    let mut headers: std::collections::HashMap<u64, (Address, Vec<u8>)> =
        std::collections::HashMap::with_capacity(unique_blocks.len());
    for (blk, resp_opt) in unique_blocks.into_iter().zip(resps) {
        if let Some(hdr) = resp_opt {
            let miner = hdr
                .get("miner")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Address>().ok())
                .unwrap_or(Address::ZERO);
            let extra = hdr
                .get("extraData")
                .and_then(discovery::hex_value)
                .unwrap_or_default();
            headers.insert(blk, (miner, extra));
        }
    }
    for o in outcomes {
        if o.is_mev_share && !o.landed {
            continue;
        }
        let winning_builder = headers
            .get(&o.target_block)
            .and_then(|(miner, extra)| identify_block_builder(*miner, extra))
            .unwrap_or(BuilderKind::Custom);
        let built_by_our_builders = if o.landed {
            true
        } else if let Some((miner, extra)) = headers.get(&o.target_block) {
            mevbot::landing::live_loop::is_our_builder_block(*miner, extra, builder_kinds)
        } else {
            continue;
        };
        competitor_tracker.observe(&CompetitorObservation {
            block_number: o.target_block,
            pool: o.primary_pool,
            rival_addr: Address::ZERO,
            kind: o.opp_kind,
            builder: winning_builder,
            surplus_wei: o.gross_profit_wei,
            our_bid_wei: o.bid_wei,
            rival_bid_wei: 0,
            built_by_our_builders,
            we_landed: o.landed,
        });
        auction.observe(&mevbot::landing::BidOutcome {
            bid_wei: o.bid_wei,
            gross_profit_wei: o.gross_profit_wei,
            observed_rival_wei: 0,
            built_by_our_builders,
            landed: o.landed,
        });
    }
}

/// Spawns at most one background graph rehydration thread so the live slot loop never stalls.
fn spawn_bg_rehydrate(
    rpc_urls: String,
    target_head: u64,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ready: std::sync::Arc<std::sync::Mutex<Option<(u64, Box<mevbot::graph::PoolGraph>, u128)>>>,
) {
    use std::sync::atomic::Ordering;
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    struct InFlightGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("mev-rehydrate".to_string())
        .spawn(move || {
            let _guard = InFlightGuard(in_flight);
            let t0 = Instant::now();
            let bg_rpc = match ChainRpc::connect(&rpc_urls) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("live rehydrate bg blk {target_head} connect failed: {e}");
                    return;
                }
            };
            match rehydrate_graph(&bg_rpc, target_head) {
                Ok(new_graph) => {
                    let elapsed_ms = t0.elapsed().as_millis();
                    if let Ok(mut slot) = ready.lock() {
                        *slot = Some((target_head, new_graph, elapsed_ms));
                    }
                }
                Err(e) => {
                    eprintln!(
                        "live rehydrate bg blk {target_head} failed ({}ms): {e}",
                        t0.elapsed().as_millis()
                    );
                }
            }
        });
    if spawned.is_err() {
        // Fallback if OS thread creation fails; guard wasn't moved into thread.
        eprintln!("live rehydrate bg blk {target_head}: failed to spawn background thread");
    }
}

// ---------------------------------------------------------------------------
// Persistent non-blocking background worker for CL tick & single-pool state refreshes
// ---------------------------------------------------------------------------

enum BgPoolTarget {
    UniV2 { pid: mevbot::types::PoolId, addr: Address },
    RingV2 { pid: mevbot::types::PoolId, addr: Address, t0: Address, t1: Address, fw0: Address, fw1: Address },
    UniV3 { pid: mevbot::types::PoolId, addr: Address, tick_spacing: i32 },
    UniV4 { pid: mevbot::types::PoolId, addr: Address, pool_id: B256, tick_spacing: i32 },
    Curve { pid: mevbot::types::PoolId, addr: Address, n_coins: u8 },
    BalancerV2 { pid: mevbot::types::PoolId, addr: Address, pool_id: B256, n_tokens: u8 },
    Erc4626 { pid: mevbot::types::PoolId, addr: Address },
    FluidDex { pid: mevbot::types::PoolId, addr: Address },
}

enum BgRefreshJob {
    ClTicks {
        block: u64,
        v3: Vec<(mevbot::types::PoolId, Address, i32, i32)>,
        v4: Vec<(mevbot::types::PoolId, Address, B256, i32, i32)>,
    },
    RefreshPools {
        block: u64,
        targets: Vec<BgPoolTarget>,
    },
}

enum BgPatchKind {
    ClTicks { v4_pool_id: Option<B256>, ticks: Vec<(i32, i128)> },
    UniV2 { reserve0: u128, reserve1: u128 },
    RingV2 { reserve0: u128, reserve1: u128, backing0: u128, backing1: u128 },
    UniV3 { sqrt_price_x96: U256, liquidity: u128, tick: i32, ticks: Option<Vec<(i32, i128)>> },
    UniV4 { pool_id: B256, sqrt_price_x96: U256, liquidity: u128, tick: i32, ticks: Option<Vec<(i32, i128)>> },
    CurveBalances { balances: Vec<U256> },
    BalancerBalances { pool_id: B256, balances: Vec<U256> },
    Erc4626 { total_assets: U256, total_supply: U256, max_deposit: Option<U256> },
    FluidDex {
        col_r0: u128,
        col_r1: u128,
        col_i0: u128,
        col_i1: u128,
        debt_r0: u128,
        debt_r1: u128,
        debt_i0: u128,
        debt_i1: u128,
        fee_ppm: u32,
    },
}

struct BgStatePatch {
    block: u64,
    pid: mevbot::types::PoolId,
    addr: Address,
    kind: BgPatchKind,
}

#[inline]
fn cl_needs_tick_refresh_live(
    tick: i32,
    spacing: i32,
    liquidity: u128,
    ticks: &[mevbot::types::TickEntry],
    tick_count: u16,
) -> bool {
    if spacing <= 0 {
        return false;
    }
    let tc = (tick_count as usize).min(ticks.len());
    if tc == 0 {
        return liquidity > 0;
    }
    let lo = ticks[0].tick;
    let hi = ticks[tc - 1].tick;
    let margin = spacing.saturating_mul(4).max(if spacing <= 1 { 128 } else { 0 });
    tick <= lo.saturating_add(margin) || tick >= hi.saturating_sub(margin)
}

fn abi_sel(sig: &str) -> Bytes {
    Bytes::copy_from_slice(&alloy_primitives::keccak256(sig.as_bytes()).as_slice()[..4])
}

fn abi_sel1(sig: &str, arg: U256) -> Bytes {
    let mut b = [0u8; 36];
    b[..4].copy_from_slice(&alloy_primitives::keccak256(sig.as_bytes()).as_slice()[..4]);
    b[4..].copy_from_slice(&arg.to_be_bytes::<32>());
    Bytes::copy_from_slice(&b)
}

fn abi_signed_u256(v: i64) -> U256 {
    if v >= 0 {
        U256::from(v as u64)
    } else {
        U256::ZERO.wrapping_sub(U256::from(v.unsigned_abs()))
    }
}

fn abi_word(out: &[u8], idx: usize) -> Option<U256> {
    let off = idx.checked_mul(32)?;
    (out.len() >= off + 32).then(|| U256::from_be_slice(&out[off..off + 32]))
}

fn abi_u128_word(out: &[u8], idx: usize) -> Option<u128> {
    u128::try_from(abi_word(out, idx)?).ok()
}

fn abi_i32_word(out: &[u8], idx: usize) -> Option<i32> {
    let b = abi_word(out, idx)?.to_be_bytes::<32>();
    Some(i32::from_be_bytes([b[28], b[29], b[30], b[31]]))
}

fn abi_i128_word(out: &[u8], idx: usize) -> Option<i128> {
    let b = abi_word(out, idx)?.to_be_bytes::<32>();
    Some(i128::from_be_bytes(b[16..32].try_into().ok()?))
}

fn bg_v4_state_slot(id: B256) -> U256 {
    let mut b = [0u8; 64];
    b[..32].copy_from_slice(id.as_slice());
    b[32..].copy_from_slice(&U256::from(6u64).to_be_bytes::<32>());
    U256::from_be_bytes(alloy_primitives::keccak256(b).0)
}

fn bg_mapping_slot(key: U256, base: U256) -> U256 {
    let mut b = [0u8; 64];
    b[..32].copy_from_slice(&key.to_be_bytes::<32>());
    b[32..].copy_from_slice(&base.to_be_bytes::<32>());
    U256::from_be_bytes(alloy_primitives::keccak256(b).0)
}

fn bg_pick_ticks(current: i32, spacing: i32, words: &[(i32, U256)]) -> Vec<i32> {
    let mut ticks = Vec::new();
    for &(wp, w) in words {
        if w.is_zero() {
            continue;
        }
        for bit in 0..256usize {
            if w.bit(bit) {
                ticks.push(((wp << 8) + bit as i32) * spacing);
            }
        }
    }
    ticks.sort_by_key(|t| ((*t - current).unsigned_abs(), *t));
    ticks.truncate(mevbot::limits::MAX_TICKS_PER_POOL);
    ticks.sort_unstable();
    ticks
}

fn bg_fetch_v3_ticks(rpc: &ChainRpc, block: u64, targets: &[(Address, i32, i32)]) -> Vec<Option<Vec<(i32, i128)>>> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut bm_reqs = Vec::new();
    let mut spans = Vec::with_capacity(targets.len());
    for &(addr, tick, spacing) in targets {
        let wp = tick.div_euclid(spacing) >> 8;
        let k = if spacing <= 1 { 16 } else if spacing <= 10 { 8 } else { 4 };
        let start = bm_reqs.len();
        for d in -k..=k {
            bm_reqs.push((addr, abi_sel1("tickBitmap(int16)", abi_signed_u256(i64::from(wp + d)))));
        }
        spans.push((start, wp, k));
    }
    let words = rpc.calls(block, &bm_reqs);
    let mut tick_lists: Vec<Vec<i32>> = Vec::with_capacity(targets.len());
    let mut info_reqs = Vec::new();
    for (&(addr, tick, spacing), &(start, wp, k)) in targets.iter().zip(&spans) {
        let stride = (2 * k + 1) as usize;
        let ws: Vec<(i32, U256)> = (0..stride)
            .filter_map(|j| words[start + j].as_deref().and_then(|o| abi_word(o, 0)).map(|w| (wp - k + j as i32, w)))
            .collect();
        let ts = bg_pick_ticks(tick, spacing, &ws);
        for &t in &ts {
            info_reqs.push((addr, abi_sel1("ticks(int24)", abi_signed_u256(i64::from(t)))));
        }
        tick_lists.push(ts);
    }
    let infos = rpc.calls(block, &info_reqs);
    let mut at = 0usize;
    let mut out = Vec::with_capacity(targets.len());
    for ts in &tick_lists {
        let mut entries = Vec::with_capacity(ts.len());
        let mut ok = true;
        for &t in ts {
            match infos[at].as_deref().and_then(|o| abi_i128_word(o, 1)) {
                Some(net) => entries.push((t, net)),
                None => ok = false,
            }
            at += 1;
        }
        out.push((ok && !entries.is_empty()).then_some(entries));
    }
    out
}

fn bg_fetch_v4_ticks(rpc: &ChainRpc, block: u64, targets: &[(B256, i32, i32)]) -> Vec<Option<Vec<(i32, i128)>>> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut bm_reqs = Vec::new();
    let mut spans = Vec::with_capacity(targets.len());
    for &(pool_id, tick, spacing) in targets {
        let base = bg_v4_state_slot(pool_id);
        let wp = tick.div_euclid(spacing) >> 8;
        let k = if spacing <= 1 { 16 } else if spacing <= 10 { 8 } else { 4 };
        let start = bm_reqs.len();
        for d in -k..=k {
            bm_reqs.push((addrs::UNI_V4_POOL_MANAGER, bg_mapping_slot(abi_signed_u256(i64::from(wp + d)), base + U256::from(5u64))));
        }
        spans.push((start, base, wp, k));
    }
    let words = rpc.slots(block, &bm_reqs);
    let mut tick_lists: Vec<Vec<i32>> = Vec::with_capacity(targets.len());
    let mut info_reqs = Vec::new();
    for (&(_, tick, spacing), &(start, base, wp, k)) in targets.iter().zip(&spans) {
        let stride = (2 * k + 1) as usize;
        let ws: Vec<(i32, U256)> = (0..stride)
            .filter_map(|j| words[start + j].map(|w| (wp - k + j as i32, w)))
            .collect();
        let ts = bg_pick_ticks(tick, spacing, &ws);
        for &t in &ts {
            info_reqs.push((addrs::UNI_V4_POOL_MANAGER, bg_mapping_slot(abi_signed_u256(i64::from(t)), base + U256::from(4u64))));
        }
        tick_lists.push(ts);
    }
    let infos = rpc.slots(block, &info_reqs);
    let mut at = 0usize;
    let mut out = Vec::with_capacity(targets.len());
    for ts in &tick_lists {
        let mut entries = Vec::with_capacity(ts.len());
        let mut ok = true;
        for &t in ts {
            match infos[at] {
                Some(v) => {
                    let b = v.to_be_bytes::<32>();
                    entries.push((t, i128::from_be_bytes(b[..16].try_into().expect("16 bytes"))));
                }
                None => ok = false,
            }
            at += 1;
        }
        out.push((ok && !entries.is_empty()).then_some(entries));
    }
    out
}

fn spawn_bg_state_worker(
    provider: alloy_provider::RootProvider<alloy_network::Ethereum>,
) -> (std::sync::mpsc::SyncSender<BgRefreshJob>, std::sync::mpsc::Receiver<BgStatePatch>) {
    let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<BgRefreshJob>(64);
    let (patch_tx, patch_rx) = std::sync::mpsc::sync_channel::<BgStatePatch>(256);
    let _ = std::thread::Builder::new()
        .name("mev-state-bg".to_string())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            let bg_rpc = ChainRpc { provider, fallbacks: Vec::new(), rt };
            while let Ok(job) = job_rx.recv() {
                match job {
                    BgRefreshJob::ClTicks { block, v3, v4 } => {
                        if !v3.is_empty() {
                            let reqs: Vec<(Address, i32, i32)> = v3.iter().map(|&(_, a, t, s)| (a, t, s)).collect();
                            let fetched = bg_fetch_v3_ticks(&bg_rpc, block, &reqs);
                            for (&(pid, addr, _, _), ticks_opt) in v3.iter().zip(fetched) {
                                if let Some(ticks) = ticks_opt {
                                    let _ = patch_tx.try_send(BgStatePatch {
                                        block,
                                        pid,
                                        addr,
                                        kind: BgPatchKind::ClTicks { v4_pool_id: None, ticks },
                                    });
                                }
                            }
                        }
                        if !v4.is_empty() {
                            let reqs: Vec<(B256, i32, i32)> = v4.iter().map(|&(_, _, id, t, s)| (id, t, s)).collect();
                            let fetched = bg_fetch_v4_ticks(&bg_rpc, block, &reqs);
                            for (&(pid, addr, pool_id, _, _), ticks_opt) in v4.iter().zip(fetched) {
                                if let Some(ticks) = ticks_opt {
                                    let _ = patch_tx.try_send(BgStatePatch {
                                        block,
                                        pid,
                                        addr,
                                        kind: BgPatchKind::ClTicks { v4_pool_id: Some(pool_id), ticks },
                                    });
                                }
                            }
                        }
                    }
                    BgRefreshJob::RefreshPools { block, targets } => {
                        let mut call_reqs: Vec<(Address, Bytes)> = Vec::new();
                        let mut slot_reqs: Vec<(Address, U256)> = Vec::new();
                        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(targets.len());
                        for t in &targets {
                            match t {
                                BgPoolTarget::UniV2 { addr, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((*addr, abi_sel("getReserves()")));
                                    spans.push((s, 1));
                                }
                                BgPoolTarget::RingV2 { addr, t0, t1, fw0, fw1, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((*addr, abi_sel("getReserves()")));
                                    call_reqs.push((*t0, abi_sel1("balanceOf(address)", U256::from_be_slice(fw0.as_slice()))));
                                    call_reqs.push((*t1, abi_sel1("balanceOf(address)", U256::from_be_slice(fw1.as_slice()))));
                                    spans.push((s, 3));
                                }
                                BgPoolTarget::UniV3 { addr, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((*addr, abi_sel("slot0()")));
                                    call_reqs.push((*addr, abi_sel("liquidity()")));
                                    spans.push((s, 2));
                                }
                                BgPoolTarget::UniV4 { pool_id, .. } => {
                                    let s = slot_reqs.len();
                                    let base = bg_v4_state_slot(*pool_id);
                                    slot_reqs.push((addrs::UNI_V4_POOL_MANAGER, base));
                                    slot_reqs.push((addrs::UNI_V4_POOL_MANAGER, base + U256::from(3u64)));
                                    spans.push((s, 2));
                                }
                                BgPoolTarget::Curve { addr, n_coins, .. } => {
                                    let s = call_reqs.len();
                                    let n = (*n_coins as usize).min(mevbot::limits::MAX_CURVE_COINS);
                                    for i in 0..n {
                                        call_reqs.push((*addr, abi_sel1("balances(uint256)", U256::from(i as u64))));
                                    }
                                    spans.push((s, n));
                                }
                                BgPoolTarget::BalancerV2 { pool_id, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((addrs::BALANCER_V2_VAULT, abi_sel1("getPoolTokens(bytes32)", U256::from_be_bytes(pool_id.0))));
                                    spans.push((s, 1));
                                }
                                BgPoolTarget::Erc4626 { addr, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((*addr, abi_sel("totalAssets()")));
                                    call_reqs.push((*addr, abi_sel("totalSupply()")));
                                    call_reqs.push((*addr, abi_sel1("maxDeposit(address)", U256::from(0xdead_u64))));
                                    spans.push((s, 3));
                                }
                                BgPoolTarget::FluidDex { addr, .. } => {
                                    let s = call_reqs.len();
                                    call_reqs.push((
                                        addrs::FLUID_DEX_RESERVES_RESOLVER,
                                        abi_sel1("getPoolReservesAdjusted(address)", U256::from_be_slice(addr.as_slice())),
                                    ));
                                    call_reqs.push((*addr, abi_sel1("readFromStorage(bytes32)", U256::from(1u8))));
                                    spans.push((s, 2));
                                }
                            }
                        }
                        let call_res = if call_reqs.is_empty() { Vec::new() } else { bg_rpc.calls(block, &call_reqs) };
                        let slot_res = if slot_reqs.is_empty() { Vec::new() } else { bg_rpc.slots(block, &slot_reqs) };

                        let mut v3_tick_jobs: Vec<(mevbot::types::PoolId, Address, U256, u128, i32, i32)> = Vec::new();
                        let mut v4_tick_jobs: Vec<(mevbot::types::PoolId, Address, B256, U256, u128, i32, i32)> = Vec::new();

                        for (target, &(s, n)) in targets.iter().zip(&spans) {
                            match *target {
                                BgPoolTarget::UniV2 { pid, addr } => {
                                    if let Some(rs) = call_res.get(s).and_then(|o| o.as_deref())
                                        && let (Some(r0), Some(r1)) = (abi_u128_word(rs, 0), abi_u128_word(rs, 1))
                                    {
                                        let _ = patch_tx.try_send(BgStatePatch {
                                            block, pid, addr, kind: BgPatchKind::UniV2 { reserve0: r0, reserve1: r1 },
                                        });
                                    }
                                }
                                BgPoolTarget::RingV2 { pid, addr, .. } => {
                                    if let (Some(rs), Some(b0), Some(b1)) = (
                                        call_res.get(s).and_then(|o| o.as_deref()),
                                        call_res.get(s + 1).and_then(|o| o.as_deref()).and_then(|o| abi_u128_word(o, 0)),
                                        call_res.get(s + 2).and_then(|o| o.as_deref()).and_then(|o| abi_u128_word(o, 0)),
                                    ) && let (Some(r0), Some(r1)) = (abi_u128_word(rs, 0), abi_u128_word(rs, 1)) {
                                        let _ = patch_tx.try_send(BgStatePatch {
                                            block, pid, addr, kind: BgPatchKind::RingV2 { reserve0: r0, reserve1: r1, backing0: b0, backing1: b1 },
                                        });
                                    }
                                }
                                BgPoolTarget::UniV3 { pid, addr, tick_spacing } => {
                                    if let (Some(s0), Some(liq)) = (
                                        call_res.get(s).and_then(|o| o.as_deref()),
                                        call_res.get(s + 1).and_then(|o| o.as_deref()).and_then(|o| abi_u128_word(o, 0)),
                                    ) && let (Some(sqrt), Some(tick)) = (abi_word(s0, 0), abi_i32_word(s0, 1)) {
                                        v3_tick_jobs.push((pid, addr, sqrt, liq, tick, tick_spacing));
                                    }
                                }
                                BgPoolTarget::UniV4 { pid, addr, pool_id, tick_spacing } => {
                                    if let (Some(s0), Some(liq_w)) = (slot_res.get(s).copied().flatten(), slot_res.get(s + 1).copied().flatten()) {
                                        let sqrt = s0 & ((U256::from(1u8) << 160usize) - U256::from(1u8));
                                        let raw_tick = ((s0 >> 160usize) & U256::from(0x00ff_ffffu64)).to::<u32>();
                                        let tick = if (raw_tick & 0x0080_0000) != 0 { (raw_tick | 0xff00_0000) as i32 } else { raw_tick as i32 };
                                        let liq = (liq_w & ((U256::from(1u8) << 128usize) - U256::from(1u8))).to::<u128>();
                                        v4_tick_jobs.push((pid, addr, pool_id, sqrt, liq, tick, tick_spacing));
                                    }
                                }
                                BgPoolTarget::Curve { pid, addr, .. } => {
                                    let mut bals = Vec::with_capacity(n);
                                    let mut ok = n >= 2;
                                    for i in 0..n {
                                        match call_res.get(s + i).and_then(|o| o.as_deref()).and_then(|o| abi_word(o, 0)) {
                                            Some(b) => bals.push(b),
                                            None => ok = false,
                                        }
                                    }
                                    if ok {
                                        let _ = patch_tx.try_send(BgStatePatch {
                                            block, pid, addr, kind: BgPatchKind::CurveBalances { balances: bals },
                                        });
                                    }
                                }
                                BgPoolTarget::BalancerV2 { pid, addr, pool_id, n_tokens } => {
                                    if let Some(pt) = call_res.get(s).and_then(|o| o.as_deref())
                                        && let Some(bo) = abi_word(pt, 1).and_then(|w| usize::try_from(w).ok())
                                        && let Some(nb) = abi_word(pt, bo / 32).and_then(|w| usize::try_from(w).ok())
                                        && nb == n_tokens as usize
                                    {
                                        let bals: Option<Vec<U256>> = (0..nb).map(|i| abi_word(pt, bo / 32 + 1 + i)).collect();
                                        if let Some(balances) = bals {
                                            let _ = patch_tx.try_send(BgStatePatch {
                                                block, pid, addr, kind: BgPatchKind::BalancerBalances { pool_id, balances },
                                            });
                                        }
                                    }
                                }
                                BgPoolTarget::Erc4626 { pid, addr } => {
                                    if let (Some(ta), Some(ts)) = (
                                        call_res.get(s).and_then(|o| o.as_deref()).and_then(|o| abi_word(o, 0)),
                                        call_res.get(s + 1).and_then(|o| o.as_deref()).and_then(|o| abi_word(o, 0)),
                                    ) {
                                        let md = call_res.get(s + 2).and_then(|o| o.as_deref()).and_then(|o| abi_word(o, 0));
                                        let _ = patch_tx.try_send(BgStatePatch {
                                            block,
                                            pid,
                                            addr,
                                            kind: BgPatchKind::Erc4626 {
                                                total_assets: ta,
                                                total_supply: ts,
                                                max_deposit: md,
                                            },
                                        });
                                    }
                                }
                                BgPoolTarget::FluidDex { pid, addr } => {
                                    if let Some(raw) = call_res.get(s).and_then(|o| o.as_deref())
                                        && let Some(v2) = call_res.get(s + 1).and_then(|o| o.as_deref()).and_then(|o| abi_word(o, 0))
                                        && raw.len() >= 14 * 32
                                        && let (
                                            Some(fee_w),
                                            Some(mut col_r0),
                                            Some(mut col_r1),
                                            Some(mut col_i0),
                                            Some(mut col_i1),
                                            Some(mut debt_r0),
                                            Some(mut debt_r1),
                                            Some(mut debt_i0),
                                            Some(mut debt_i1),
                                        ) = (
                                            abi_word(raw, 3),
                                            abi_u128_word(raw, 4),
                                            abi_u128_word(raw, 5),
                                            abi_u128_word(raw, 6),
                                            abi_u128_word(raw, 7),
                                            abi_u128_word(raw, 10),
                                            abi_u128_word(raw, 11),
                                            abi_u128_word(raw, 12),
                                            abi_u128_word(raw, 13),
                                        )
                                    {
                                        if v2.bit(255) || !v2.bit(0) {
                                            col_r0 = 0;
                                            col_r1 = 0;
                                            col_i0 = 0;
                                            col_i1 = 0;
                                        }
                                        if v2.bit(255) || !v2.bit(1) {
                                            debt_r0 = 0;
                                            debt_r1 = 0;
                                            debt_i0 = 0;
                                            debt_i1 = 0;
                                        }
                                        let fee_ppm = u32::try_from(fee_w).unwrap_or(0);
                                        let _ = patch_tx.try_send(BgStatePatch {
                                            block,
                                            pid,
                                            addr,
                                            kind: BgPatchKind::FluidDex {
                                                col_r0,
                                                col_r1,
                                                col_i0,
                                                col_i1,
                                                debt_r0,
                                                debt_r1,
                                                debt_i0,
                                                debt_i1,
                                                fee_ppm,
                                            },
                                        });
                                    }
                                }
                            }
                        }

                        if !v3_tick_jobs.is_empty() {
                            let reqs: Vec<(Address, i32, i32)> = v3_tick_jobs.iter().map(|&(_, a, _, _, t, sp)| (a, t, sp)).collect();
                            let fetched = bg_fetch_v3_ticks(&bg_rpc, block, &reqs);
                            for (&(pid, addr, sqrt, liq, tick, _), ticks) in v3_tick_jobs.iter().zip(fetched) {
                                let _ = patch_tx.try_send(BgStatePatch {
                                    block, pid, addr, kind: BgPatchKind::UniV3 { sqrt_price_x96: sqrt, liquidity: liq, tick, ticks },
                                });
                            }
                        }
                        if !v4_tick_jobs.is_empty() {
                            let reqs: Vec<(B256, i32, i32)> = v4_tick_jobs.iter().map(|&(_, _, id, _, _, t, sp)| (id, t, sp)).collect();
                            let fetched = bg_fetch_v4_ticks(&bg_rpc, block, &reqs);
                            for (&(pid, addr, pool_id, sqrt, liq, tick, _), ticks) in v4_tick_jobs.iter().zip(fetched) {
                                let _ = patch_tx.try_send(BgStatePatch {
                                    block, pid, addr, kind: BgPatchKind::UniV4 { pool_id, sqrt_price_x96: sqrt, liquidity: liq, tick, ticks },
                                });
                            }
                        }
                    }
                }
            }
        });
    (job_tx, patch_rx)
}

fn queue_out_of_window_cl_ticks(
    bg_tx: &std::sync::mpsc::SyncSender<BgRefreshJob>,
    graph: &mevbot::graph::PoolGraph,
    block: u64,
    touched: &[mevbot::types::PoolId],
) {
    let mut v3 = Vec::new();
    let mut v4 = Vec::new();
    for &pid in touched {
        let Some(Some(entry)) = graph.pools.get(pid.0 as usize) else { continue };
        match &entry.data {
            PoolData::UniV3(s) if cl_needs_tick_refresh_live(s.tick, s.tick_spacing, s.liquidity, &s.ticks, s.tick_count) => {
                v3.push((pid, entry.address, s.tick, s.tick_spacing));
            }
            PoolData::UniV4(s) if cl_needs_tick_refresh_live(s.tick, s.tick_spacing, s.liquidity, &s.ticks, s.tick_count) => {
                v4.push((pid, entry.address, s.pool_id, s.tick, s.tick_spacing));
            }
            _ => {}
        }
    }
    if !v3.is_empty() || !v4.is_empty() {
        let _ = bg_tx.try_send(BgRefreshJob::ClTicks { block, v3, v4 });
    }
}

fn queue_pools_for_refresh(
    bg_tx: &std::sync::mpsc::SyncSender<BgRefreshJob>,
    graph: &mevbot::graph::PoolGraph,
    block: u64,
    route: &PlannedRoute,
) -> usize {
    let mut targets = Vec::new();
    let mut seen_pids = Vec::new();
    let n_steps = route.step_count.min(MAX_STEPS_PER_TX);
    for s in 0..n_steps {
        let step = &route.steps[s];
        for i in 0..graph.pool_count {
            let Some(entry) = graph.pools[i].as_ref() else { continue };
            if entry.address != step.pool {
                continue;
            }
            let pid_matches = match &entry.data {
                PoolData::UniV4(st) => st.pool_id == step.pool_id,
                PoolData::BalancerV2(st) => st.pool_id == step.pool_id,
                _ => true,
            };
            if !pid_matches || seen_pids.contains(&entry.id) {
                continue;
            }
            seen_pids.push(entry.id);
            let target = match &entry.data {
                PoolData::UniV2(_) => Some(BgPoolTarget::UniV2 { pid: entry.id, addr: entry.address }),
                PoolData::RingV2(st) => Some(BgPoolTarget::RingV2 {
                    pid: entry.id,
                    addr: entry.address,
                    t0: entry.token0_addr,
                    t1: entry.token1_addr,
                    fw0: st.fw0,
                    fw1: st.fw1,
                }),
                PoolData::UniV3(st) => Some(BgPoolTarget::UniV3 {
                    pid: entry.id,
                    addr: entry.address,
                    tick_spacing: st.tick_spacing,
                }),
                PoolData::UniV4(st) => Some(BgPoolTarget::UniV4 {
                    pid: entry.id,
                    addr: entry.address,
                    pool_id: st.pool_id,
                    tick_spacing: st.tick_spacing,
                }),
                PoolData::CurveStable(st) => Some(BgPoolTarget::Curve {
                    pid: entry.id,
                    addr: entry.address,
                    n_coins: st.n_coins,
                }),
                PoolData::CurveCrypto(st) => Some(BgPoolTarget::Curve {
                    pid: entry.id,
                    addr: entry.address,
                    n_coins: st.n_coins,
                }),
                PoolData::BalancerV2(st) => Some(BgPoolTarget::BalancerV2 {
                    pid: entry.id,
                    addr: entry.address,
                    pool_id: st.pool_id,
                    n_tokens: st.n_tokens,
                }),
                PoolData::Erc4626(_) => Some(BgPoolTarget::Erc4626 { pid: entry.id, addr: entry.address }),
                PoolData::FluidDex(_) => Some(BgPoolTarget::FluidDex { pid: entry.id, addr: entry.address }),
                PoolData::LitePsm(_) | PoolData::Ekubo(_) | PoolData::BalancerV3(_) | PoolData::MaverickV2(_) => None,
            };
            if let Some(t) = target {
                targets.push(t);
            }
            break;
        }
    }
    let count = targets.len();
    if count > 0 {
        let _ = bg_tx.try_send(BgRefreshJob::RefreshPools { block, targets });
    }
    count
}

fn fill_ticks_checked(
    out: &mut [mevbot::types::TickEntry; mevbot::limits::MAX_TICKS_PER_POOL],
    count: &mut u16,
    ticks: &[(i32, i128)],
) -> bool {
    let n = ticks.len().min(mevbot::limits::MAX_TICKS_PER_POOL);
    let mut changed = (*count as usize) != n;
    for i in 0..n {
        let next = mevbot::types::TickEntry { tick: ticks[i].0, liquidity_net: ticks[i].1 };
        if out[i] != next {
            out[i] = next;
            changed = true;
        }
    }
    *count = n as u16;
    changed
}

/// Drains all completed background CL-tick and single-pool state patches without blocking (0ms sync stall).
/// Returns (applied_pids, changed_pool_addrs).
fn apply_bg_state_patches(
    bg_rx: &std::sync::mpsc::Receiver<BgStatePatch>,
    graph: &mut mevbot::graph::PoolGraph,
    min_block: u64,
) -> (Vec<mevbot::types::PoolId>, Vec<Address>) {
    let mut applied_pids = Vec::new();
    let mut changed_addrs = Vec::new();
    while let Ok(patch) = bg_rx.try_recv() {
        if patch.block < min_block {
            continue;
        }
        let Some(Some(entry)) = graph.pools.get_mut(patch.pid.0 as usize) else {
            continue;
        };
        if entry.address != patch.addr {
            continue;
        }
        let changed = match (patch.kind, &mut entry.data) {
            (BgPatchKind::ClTicks { v4_pool_id: None, ticks }, PoolData::UniV3(s)) => {
                fill_ticks_checked(&mut s.ticks, &mut s.tick_count, &ticks)
            }
            (BgPatchKind::ClTicks { v4_pool_id: Some(id), ticks }, PoolData::UniV4(s)) if s.pool_id == id => {
                fill_ticks_checked(&mut s.ticks, &mut s.tick_count, &ticks)
            }
            (BgPatchKind::UniV2 { reserve0, reserve1 }, PoolData::UniV2(s)) => {
                let c = s.reserve0 != reserve0 || s.reserve1 != reserve1;
                s.reserve0 = reserve0;
                s.reserve1 = reserve1;
                c
            }
            (BgPatchKind::RingV2 { reserve0, reserve1, backing0, backing1 }, PoolData::RingV2(s)) => {
                let c = s.v2.reserve0 != reserve0
                    || s.v2.reserve1 != reserve1
                    || s.backing0 != backing0
                    || s.backing1 != backing1;
                s.v2.reserve0 = reserve0;
                s.v2.reserve1 = reserve1;
                s.backing0 = backing0;
                s.backing1 = backing1;
                c
            }
            (BgPatchKind::UniV3 { sqrt_price_x96, liquidity, tick, ticks }, PoolData::UniV3(s)) => {
                let mut c = s.sqrt_price_x96 != sqrt_price_x96 || s.liquidity != liquidity || s.tick != tick;
                s.sqrt_price_x96 = sqrt_price_x96;
                s.liquidity = liquidity;
                s.tick = tick;
                if let Some(ts) = ticks {
                    c |= fill_ticks_checked(&mut s.ticks, &mut s.tick_count, &ts);
                }
                c
            }
            (BgPatchKind::UniV4 { pool_id, sqrt_price_x96, liquidity, tick, ticks }, PoolData::UniV4(s)) if s.pool_id == pool_id => {
                let mut c = s.sqrt_price_x96 != sqrt_price_x96 || s.liquidity != liquidity || s.tick != tick;
                s.sqrt_price_x96 = sqrt_price_x96;
                s.liquidity = liquidity;
                s.tick = tick;
                if let Some(ts) = ticks {
                    c |= fill_ticks_checked(&mut s.ticks, &mut s.tick_count, &ts);
                }
                c
            }
            (BgPatchKind::CurveBalances { balances }, PoolData::CurveStable(s)) => {
                let n = balances.len().min(s.n_coins as usize).min(mevbot::limits::MAX_CURVE_COINS);
                let mut c = false;
                for i in 0..n {
                    if s.balances[i] != balances[i] {
                        s.balances[i] = balances[i];
                        c = true;
                    }
                }
                c
            }
            (BgPatchKind::CurveBalances { balances }, PoolData::CurveCrypto(s)) => {
                let n = balances.len().min(s.n_coins as usize).min(mevbot::limits::MAX_CURVE_COINS);
                let mut c = false;
                for i in 0..n {
                    if s.balances[i] != balances[i] {
                        s.balances[i] = balances[i];
                        c = true;
                    }
                }
                c
            }
            (BgPatchKind::BalancerBalances { pool_id, balances }, PoolData::BalancerV2(s)) if s.pool_id == pool_id => {
                let n = balances.len().min(s.n_tokens as usize).min(mevbot::limits::MAX_CURVE_COINS);
                let mut c = false;
                for i in 0..n {
                    if s.balances[i] != balances[i] {
                        s.balances[i] = balances[i];
                        c = true;
                    }
                }
                c
            }
            (BgPatchKind::Erc4626 { total_assets, total_supply, max_deposit }, PoolData::Erc4626(s)) => {
                let mut c = s.total_assets != total_assets || s.total_supply != total_supply;
                s.total_assets = total_assets;
                s.total_supply = total_supply;
                if let Some(md) = max_deposit {
                    if s.max_deposit != md {
                        s.max_deposit = md;
                        c = true;
                    }
                    let old_v = s.virtual_offset;
                    if md.is_zero() {
                        s.virtual_offset |= mevbot::types::Erc4626State::FLAG_NO_DEPOSIT;
                    } else {
                        s.virtual_offset &= !mevbot::types::Erc4626State::FLAG_NO_DEPOSIT;
                    }
                    if s.virtual_offset != old_v {
                        c = true;
                    }
                }
                c
            }
            (
                BgPatchKind::FluidDex {
                    col_r0,
                    col_r1,
                    col_i0,
                    col_i1,
                    debt_r0,
                    debt_r1,
                    debt_i0,
                    debt_i1,
                    fee_ppm,
                },
                PoolData::FluidDex(s),
            ) => {
                let c = s.col_r0 != col_r0
                    || s.col_r1 != col_r1
                    || s.col_i0 != col_i0
                    || s.col_i1 != col_i1
                    || s.debt_r0 != debt_r0
                    || s.debt_r1 != debt_r1
                    || s.debt_i0 != debt_i0
                    || s.debt_i1 != debt_i1
                    || s.fee_ppm != fee_ppm;
                s.col_r0 = col_r0;
                s.col_r1 = col_r1;
                s.col_i0 = col_i0;
                s.col_i1 = col_i1;
                s.debt_r0 = debt_r0;
                s.debt_r1 = debt_r1;
                s.debt_i0 = debt_i0;
                s.debt_i1 = debt_i1;
                s.fee_ppm = fee_ppm;
                c
            }
            _ => continue,
        };
        if !applied_pids.contains(&patch.pid) {
            applied_pids.push(patch.pid);
        }
        if changed && !changed_addrs.contains(&patch.addr) {
            changed_addrs.push(patch.addr);
        }
    }
    (applied_pids, changed_addrs)
}

/// Runs a single local warm evm2 call_tx (0 RPC calls, <1ms) on a failed TOB candidate to decode
/// the exact revert reason / 4-byte error selector for diagnostic telemetry.
#[allow(clippy::too_many_arguments)]
fn probe_revert_reason(
    backend: &SharedBackend,
    spec: evm2::SpecId,
    block: evm2::env::BlockEnv,
    state: &Cache,
    executor: Address,
    caller: Address,
    gas_price: u128,
    calldata: &Bytes,
) -> String {
    let mut base = state.clone();
    let mut searcher = base.accounts.get(&caller).cloned().flatten().unwrap_or_default();
    searcher.balance = U256::from(SEARCHER_BALANCE);
    base.accounts.insert(caller, Some(searcher));
    let mut db = evm2::evm::CacheDB::new(evm2::evm::DbRef::new(backend.clone()));
    db.cache = base;
    let mut evm = evm2::Evm::<'static, evm2::config::BaseEvmTypes>::new(
        spec,
        block,
        evm2::ethereum::ethereum_tx_registry(spec),
        db,
        evm2::Precompiles::base(spec),
    );
    let nonce = evm.read_account_info(&caller).ok().flatten().map(|a| a.nonce).unwrap_or(0);
    let tx = alloy_consensus::transaction::Recovered::new_unchecked(
        evm2::ethereum::TxEnvelope::Legacy(alloy_consensus::TxLegacy {
            chain_id: Some(1),
            nonce,
            gas_price,
            gas_limit: MAX_TX_GAS,
            to: alloy_primitives::TxKind::Call(executor),
            value: U256::ZERO,
            input: calldata.clone(),
        }),
        caller,
    );
    match evm.call_tx(&tx) {
        Ok(r) if !r.status => mevbot::landing::live_loop::decode_revert_reason(&r.output),
        Ok(r) => format!("ok_no_profit(gas={})", r.total_gas_spent),
        Err(e) => format!("evm_err({e})"),
    }
}

/// Drains pending transactions from the dual-node WS ingestor (zero sleep when queued),
/// automatically falling back to HTTP `eth_getBlockByNumber("pending", true)` when WS is unavailable.
fn fetch_pending_batch(
    ws: &mevbot::landing::ws::WsIngestor,
    rpc: &ChainRpc,
    poll_interval: Duration,
    last_http_poll_ms: &mut u64,
    out: &mut Vec<alloy_rpc_types_eth::Transaction>,
) -> bool {
    out.clear();
    let t_now = now_ms();
    if ws.is_enabled() {
        let got = ws.recv_pending_timeout(out, 256, Duration::from_millis(50));
        if got > 0 {
            return true;
        }
        if ws.is_healthy(t_now, 15_000) {
            return false;
        }
    }
    // HTTP polling fallback when WS is disabled or has not delivered events recently.
    let poll_ms = poll_interval.as_millis() as u64;
    if t_now.saturating_sub(*last_http_poll_ms) < poll_ms {
        std::thread::sleep(Duration::from_millis(25));
        return false;
    }
    *last_http_poll_ms = t_now;
    let pending_block: Option<alloy_rpc_types_eth::Block> = rpc.rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(3),
            rpc.provider.raw_request::<_, Option<alloy_rpc_types_eth::Block>>(
                "eth_getBlockByNumber".into(),
                ("pending", true),
            ),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
    });
    if let Some(pb) = pending_block {
        out.extend(pb.transactions.into_transactions());
        return !out.is_empty();
    }
    false
}

/// Fast live-slot route verifier: runs at most 3 pre-prefetched candidates (full route, first
/// sub-cycle if multi-cycle, and 50% scale-down) with explicit gas_limit (no redundant dry-run
/// call_tx and no 20-step unprefetched fallback loops that blow a 12-second Ethereum slot).
fn build_live_candidates(route: PlannedRoute, gas_floor: U256) -> Vec<PlannedRoute> {
    let mut cands = Vec::with_capacity(4);
    let mut full = route;
    full.min_profit = gas_floor;
    cands.push(full);

    // If stacked multi-cycle, extract the first sub-cycle as a fast fallback.
    // Never cut mid-split: FLAG_SPLIT_LEG steps carry per-leg amount_override inside a single cycle.
    let mut first_end = route.step_count;
    for s_idx in 1..route.step_count {
        let is_split = (route.steps[s_idx].flags & mevbot::venues::encode::FLAG_SPLIT_LEG) != 0;
        if !is_split && !route.steps[s_idx].amount_override.is_zero() {
            first_end = s_idx;
            break;
        }
    }
    if first_end < route.step_count && first_end > 0 {
        let mut sub = PlannedRoute::default();
        for k in 0..first_end {
            sub.steps[k] = route.steps[k];
            if k == 0 {
                sub.steps[k].amount_override = U256::ZERO;
            }
        }
        sub.step_count = first_end;
        sub.flash_source = route.flash_source;
        sub.flash_token = route.flash_token;
        sub.amount_in = if !route.steps[0].amount_override.is_zero() {
            route.steps[0].amount_override
        } else {
            route.amount_in
        };
        sub.bid_bps = route.bid_bps;
        sub.min_profit = gas_floor / U256::from(2u64);
        sub.estimated_gas = route.estimated_gas;
        if !sub.amount_in.is_zero() {
            cands.push(sub);
        }
    }

    // 90% size scale-down fallback (catches narrow tick/cap edge cases without giving up half the arb).
    let mut ninety = route;
    ninety.amount_in = ninety.amount_in * U256::from(9u64) / U256::from(10u64);
    for s in 0..ninety.step_count {
        if !ninety.steps[s].amount_override.is_zero() {
            let is_mid_split = s > 0 && (ninety.steps[s].flags & mevbot::venues::encode::FLAG_SPLIT_LEG) != 0;
            let (num, den) = if is_mid_split { (88u64, 100u64) } else { (9u64, 10u64) };
            ninety.steps[s].amount_override = ninety.steps[s].amount_override * U256::from(num) / U256::from(den);
        }
    }
    ninety.min_profit = gas_floor;
    if !ninety.amount_in.is_zero() {
        cands.push(ninety);
    }

    // 50% size scale-down fallback (catches tick-boundary or Curve fee edge cases).
    let mut half = route;
    half.amount_in = half.amount_in / U256::from(2u64);
    for s in 0..half.step_count {
        if !half.steps[s].amount_override.is_zero() {
            let is_mid_split = s > 0 && (half.steps[s].flags & mevbot::venues::encode::FLAG_SPLIT_LEG) != 0;
            let (num, den) = if is_mid_split { (48u64, 100u64) } else { (1u64, 2u64) };
            half.steps[s].amount_override = half.steps[s].amount_override * U256::from(num) / U256::from(den);
        }
    }
    half.min_profit = gas_floor;
    if !half.amount_in.is_zero() {
        cands.push(half);
    }
    cands
}

fn verify_live_candidates(
    verifier: &BundleVerifier,
    cands: &[PlannedRoute],
    send_cutoff_ms: u64,
) -> Option<(PlannedRoute, VerifyResult)> {
    for &cand in cands {
        if now_ms() >= send_cutoff_ms {
            break;
        }
        let cd = encode_execute_and_bid(&cand);
        let gl = (cand.estimated_gas.saturating_mul(2)).clamp(800_000, MAX_TX_GAS);
        let vr = verifier.verify(&[CandidateTx { calldata: cd, gas_limit: gl }]);
        if vr.status && vr.profit_wei > 0 {
            return Some((cand, vr));
        }
    }
    None
}

/// Immediately disables an ERC-4626 vault direction in the live graph when on-chain EVM verification
/// returns an explicit maxRedeem / maxDeposit / SparkVault revert, preventing repeated phantom TOB loops.
/// Auto-quarantines a live TOB pool whose on-chain EVM verification reverts repeatedly
/// (e.g. V1 CurveCrypto drifting price_scale or broken V4 pool) until the next full rehydration.
fn quarantine_reverting_tob_pool(
    graph: &mut mevbot::graph::PoolGraph,
    math: &ExactVenueMath,
    route: &PlannedRoute,
    reason: &str,
    head: u64,
    revert_counts: &mut std::collections::HashMap<(Address, B256), (u32, u64)>,
) -> bool {
    let trackable = reason.starts_with("InsufficientProfit")
        || reason.starts_with("BadStep")
        || reason.starts_with("V4PoolMismatch");
    if !trackable || route.step_count == 0 {
        return false;
    }
    let step0 = route.steps[0];
    let key = if step0.pool == addrs::UNI_V4_POOL_MANAGER {
        (step0.pool, step0.pool_id)
    } else {
        (step0.pool, B256::ZERO)
    };
    let entry = revert_counts.entry(key).or_insert((0, head));
    if head.saturating_sub(entry.1) > 100 {
        *entry = (1, head);
        return false;
    }
    entry.0 = entry.0.saturating_add(1);
    if entry.0 < 4 {
        return false;
    }
    let mut disabled = Vec::new();
    for pid in 0..graph.pool_count {
        let Some(p) = &mut graph.pools[pid] else { continue };
        if !p.active || p.address != step0.pool { continue; }
        if step0.pool == addrs::UNI_V4_POOL_MANAGER {
            let matches_id = matches!(&p.data, PoolData::UniV4(v) if v.pool_id == step0.pool_id);
            if !matches_id { continue; }
        }
        p.active = false;
        disabled.push(p.id);
    }
    if !disabled.is_empty() {
        mevbot::strategy::refresh_pool_edges(graph, math, &disabled);
        eprintln!(
            "tob_quarantine blk {head}: pool={:#x} id={:#x} reverts={} reason={reason} (disabled until rehydrate)",
            step0.pool, key.1, entry.0
        );
        revert_counts.remove(&key);
        return true;
    }
    false
}

fn auto_disable_reverted_erc4626(
    graph: &mut mevbot::graph::PoolGraph,
    math: &ExactVenueMath,
    route: &PlannedRoute,
    reason: &str,
    head: u64,
) -> usize {
    let is_erc4626_cap = reason.contains("ERC4626")
        || reason.contains("Exceeded max redeem")
        || reason.contains("Exceeded max deposit")
        || reason.contains("SparkVault");
    if !is_erc4626_cap {
        return 0;
    }
    let mut disabled = Vec::new();
    for s_idx in 0..route.step_count {
        let step = route.steps[s_idx];
        for pid in 0..graph.pool_count {
            let Some(entry) = &mut graph.pools[pid] else {
                continue;
            };
            if entry.address != step.pool {
                continue;
            }
            if let PoolData::Erc4626(ref mut st) = entry.data {
                if step.zero_for_one {
                    st.virtual_offset |= mevbot::types::Erc4626State::FLAG_NO_DEPOSIT;
                    st.max_deposit = U256::ZERO;
                } else {
                    st.virtual_offset |= mevbot::types::Erc4626State::FLAG_NO_REDEEM;
                    st.max_redeem = U256::ZERO;
                }
                disabled.push(entry.id);
                eprintln!(
                    "erc4626_auto_disable blk {head} pool={:#x} dir={} reason={reason}",
                    entry.address,
                    if step.zero_for_one { "deposit" } else { "redeem" }
                );
            }
            break;
        }
    }
    if !disabled.is_empty() {
        strategy::refresh_pool_edges(graph, math, &disabled);
    }
    disabled.len()
}

/// Creates a SharedBackend pinned at the given block number with an empty cache.
fn backend_at_block(rpc: &ChainRpc, block: u64) -> SharedBackend {
    let meta = BlockchainDbMeta::new(1, block);
    SharedBackend::spawn_backend_thread(
        rpc.provider.clone(),
        BlockchainDb::new(meta, None),
        Some(BlockId::number(block)),
    )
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
    let max_bid_bps: u16 = a.get("max-bid-bps").and_then(|s| s.parse().ok()).unwrap_or(1500).min(9975);
    let min_bid_bps: u16 = a.get("min-bid-bps").and_then(|s| s.parse().ok()).unwrap_or(100).min(max_bid_bps);
    let rival_frac: f64 = a.get("rival-frac").and_then(|s| s.parse().ok()).unwrap_or(0.65);
    let max_gas_per_bundle: u64 = a.get("max-gas-per-bundle").and_then(|s| s.parse().ok()).unwrap_or(12_000_000).clamp(300_000, MAX_TX_GAS);
    let priority_fee_wei: u128 = a.get("priority-fee-wei").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mempool_enabled = a.get("mempool").map(|v| v == "1" || v == "true").unwrap_or_else(|| a.has_flag("mempool"));
    // Default FALSE (never auto-enabled by --mempool); only enable on explicit --mev-share 1|true.
    let mev_share_enabled = a.get("mev-share").is_some_and(|v| v == "1" || v == "true");
    let mev_share_refund_pct: u8 = a
        .get("mev-share-refund-pct")
        .and_then(|s| s.parse().ok())
        .unwrap_or(mevbot::landing::mev_share::MEV_SHARE_DEFAULT_REFUND_PCT)
        .clamp(1, 99);
    let mev_share_url = a
        .get("mev-share-url")
        .unwrap_or(mevbot::landing::mev_share::MEV_SHARE_SSE_URL)
        .to_string();
    let adversarial_enabled = match a.get("adversarial") {
        Some(v) => v != "0" && v != "false",
        None => true,
    };
    let min_profit_margin_bps: u16 = a
        .get("min-profit-margin-bps")
        .and_then(|s| s.parse().ok())
        .unwrap_or(120)
        .clamp(5, 5_000);
    let liquidations_enabled = match a.get("liquidations") {
        Some(v) => v != "0" && v != "false",
        None => true,
    };
    let liquidator_addr: Option<Address> = a
        .get("liquidator")
        .map(|s| s.parse())
        .transpose()
        .map_err(|e| format!("--liquidator: {e}"))?;
    let poll_ms: u64 = a.get("poll-ms").and_then(|s| s.parse().ok()).unwrap_or(50).clamp(10, 5_000);
    let mut safety_cfg = SafetyConfig::new(&data_dir, send_mode);
    safety_cfg.max_daily_loss_wei = (max_loss_eth * 1e18) as u128;
    if let Some(max_bid_eth) = a
        .get("max-bid-eth")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        safety_cfg.max_bid_wei = (max_bid_eth * 1e18) as u128;
    }
    safety_cfg.max_gas_per_bundle = max_gas_per_bundle;
    safety_cfg.max_pending_bundles = 32;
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
    let mev_share_client = if mev_share_enabled {
        let ms_auth = FlashbotsAuth::from_env_or_ephemeral().map_err(|e| format!("mev-share auth: {e}"))?;
        Some(mevbot::landing::mev_share::MevShareClient::flashbots_mainnet(ms_auth)
            .map_err(|e| format!("mev-share client: {e}"))?)
    } else {
        None
    };
    let mut auction = AuctionModel::for_builders(&builder_kinds[..builder_count]).with_rival_frac(rival_frac);
    let mut competitor_tracker = CompetitorTracker::new();
    let adversarial_bidder = AdversarialBidder {
        min_profit_margin_bps,
        ..AdversarialBidder::default()
    };
    let mut liq_engine = LiquidationEngine::mainnet_default();
    let mut liq_cands: Vec<LiquidationCandidate> = Vec::with_capacity(16);
    let mut total_oracle_txs = 0u64;
    let mut total_liq_tob = 0u64;
    let mut total_liq_oracle = 0u64;

    let rpc_urls_str = a.rpc_urls()?;
    let rpc = ChainRpc::connect(&rpc_urls_str)?;
    let mev_share_stream = if mev_share_enabled {
        Some(mevbot::landing::mev_share::MevShareStream::start(mev_share_url.clone(), rpc.rt.handle().clone()))
    } else {
        None
    };
    let ws_urls = mevbot::landing::ws::derive_ws_urls(&rpc_urls_str, a.get("ws-rpc"));
    let ws_ingestor = if ws_urls.is_empty() {
        mevbot::landing::ws::WsIngestor::empty()
    } else {
        mevbot::landing::ws::WsIngestor::start(ws_urls.clone())
    };
    let rehydrate_in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rehydrate_ready: std::sync::Arc<std::sync::Mutex<Option<(u64, Box<mevbot::graph::PoolGraph>, u128)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let initcode = load_executor_initcode(a.get("executor-json"))?;
    let cache_dir = discovery::cache_dir();
    let _ = &cache_dir; // live hydrates fresh with live_discovery_cfg; the snapshot cache belongs to backtest
    let rehydrate_blocks: u64 = a.num("rehydrate-blocks")?.unwrap_or(200);
    let t_hydrate = Instant::now();
    let start_head = rpc.head()?;
    let mut graph = rehydrate_graph(&rpc, start_head.saturating_sub(1))?;
    if liquidations_enabled {
        let primary_rpc = rpc_urls_str.split(',').next().unwrap_or(&rpc_urls_str).trim();
        let t_disc = Instant::now();
        let disc = liq_engine.discover_borrowers_from_rpc(primary_rpc, start_head, 25_000);
        let disc_ms = t_disc.elapsed().as_millis();
        liq_engine.refresh_from_rpc(&rpc, start_head);
        let (feeds, mm, mp, ap, cs) = liq_engine.stats_summary();
        eprintln!(
            "live hydrate blk {}: pools={} ({}ms) adversarial={} (margin={}bps) liq=(feeds={},morpho={}/{},aave={},comet={},comet_active={},disc_ms={},exec={:?})",
            start_head.saturating_sub(1), graph.pool_count, t_hydrate.elapsed().as_millis(),
            adversarial_enabled, min_profit_margin_bps, feeds, mm, mp, ap, cs, disc.comet_active_borrowers, disc_ms, liquidator_addr
        );
    } else {
        eprintln!("live hydrate blk {}: pools={} ({}ms) adversarial={}", start_head.saturating_sub(1), graph.pool_count, t_hydrate.elapsed().as_millis(), adversarial_enabled);
    }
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

    // Mempool backrunning & persistent warm-cache state
    let mut seen_ring = SeenTxRing::new();
    let pending_filter = PendingFilter::new(signer.address());
    let mut victim_graph = graph.clone();
    let mut phantom_tob = mevbot::landing::live_loop::PhantomTobCache::new();
    let mut failed_liq_cache: std::collections::HashMap<(u8, Address), u64> = std::collections::HashMap::new();
    let mut tob_pool_reverts: std::collections::HashMap<(Address, B256), (u32, u64)> = std::collections::HashMap::new();
    let mut transfer_addrs = collect_transfer_addrs(&graph);
    let mut known_targets = collect_known_mempool_targets(&graph);
    let mut tracked_pool_addrs = mevbot::landing::mev_share::collect_tracked_pool_addrs(&graph);
    let mut mev_share_seen: std::collections::HashSet<B256> = std::collections::HashSet::with_capacity(2048);
    let mut mev_share_hints_buf: Vec<mevbot::landing::mev_share::MevShareHint> =
        Vec::with_capacity(mevbot::landing::mev_share::MEV_SHARE_MAX_DRAIN_PER_TICK);
    let mut code_cache: AddressMap<Bytes> = AddressMap::default();
    let max_sim_per_slot: usize = a.get("max-pending-sim").and_then(|s| s.parse().ok()).unwrap_or(64).clamp(1, 128);

    // Pre-warm WETH and executor bytecodes once at startup.
    {
        let mut seed_addrs = vec![addrs::WETH];
        if let Some(ex) = executor_addr {
            seed_addrs.push(ex);
        }
        let tag = format!("0x{last:x}");
        let reqs: Vec<(&'static str, serde_json::Value)> = seed_addrs
            .iter()
            .map(|a| ("eth_getCode", json!([a, tag])))
            .collect();
        for (addr, resp) in seed_addrs.into_iter().zip(rpc.batch(reqs)) {
            if let Some(v) = resp
                && let Some(raw) = discovery::hex_value(&v)
            {
                code_cache.insert(addr, Bytes::from(raw));
            }
        }
    }

    // Single persistent SharedBackend thread repinned per block (no thread-per-block churn).
    let backend = backend_at_block(&rpc, last);
    const SEND_CUTOFF_BEFORE_SLOT_MS: u64 = 1_500;
    const LIVE_MAX_ROUTE_STEPS: usize = 16;

    eprintln!(
        "mevbot live: searcher {}, mode {:?}, start head {last}, pools={}, transfer_addrs={}, builders={builder_count} [{}], ws_nodes={} [{}], mev_share={mev_share_enabled}(refund={mev_share_refund_pct}%), max_bid_bps={max_bid_bps}, rival_frac={rival_frac:.2}, max_gas={max_gas_per_bundle}, mempool={mempool_enabled}, poll_ms={poll_ms}, max_pending_sim={max_sim_per_slot}",
        signer.address(), send_mode, graph.pool_count, transfer_addrs.len(), builder_names.join(","), ws_urls.len(), ws_urls.join(",")
    );

    let mut pending_batch: Vec<alloy_rpc_types_eth::Transaction> = Vec::with_capacity(256);
    let mut reconciled_outcomes: Vec<mevbot::landing::live_loop::ReconciledBundle> = Vec::with_capacity(32);
    let mut last_http_head_poll_ms: u64 = 0;

    // Persistent non-blocking background worker for out-of-window CL tick refreshes and
    // TOB-revert single-pool state healing. Drained at the top of each block with 0ms sync stall.
    let (bg_state_tx, bg_state_rx) = spawn_bg_state_worker(rpc.provider.clone());
    let mut min_bg_patch_block: u64 = 0;

    while count < max_blocks {
        // Wait for next block via WS newHeads push when healthy, with automatic HTTP rpc.head() fallback.
        let head = if ws_ingestor.is_enabled() {
            if let Some(ev) = ws_ingestor.wait_next_head(last, Duration::from_millis(50)) {
                ev.number
            } else {
                let t = now_ms();
                let should_poll_http = !ws_ingestor.is_healthy(t, 20_000) || t.saturating_sub(last_http_head_poll_ms) >= 1_000;
                if should_poll_http {
                    last_http_head_poll_ms = t;
                    let h = rpc.head()?;
                    if h <= last { continue; }
                    h
                } else {
                    continue;
                }
            }
        } else {
            let h = rpc.head()?;
            if h <= last {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            h
        };
        let prev_last = last;
        last = head;
        count += 1;

        // Swap in a freshly completed background rehydration atomically (<5ms) before syncing logs.
        let mut sync_from_prev = prev_last;
        if let Ok(mut slot) = rehydrate_ready.try_lock()
            && let Some((hydrated_blk, new_graph, bg_ms)) = slot.take()
        {
            if head.saturating_sub(hydrated_blk) <= 32 {
                let t_swap = Instant::now();
                graph = new_graph;
                updater.rebuild(&graph);
                victim_graph.clone_from(&graph);
                transfer_addrs = collect_transfer_addrs(&graph);
                known_targets = collect_known_mempool_targets(&graph);
                tracked_pool_addrs = mevbot::landing::mev_share::collect_tracked_pool_addrs(&graph);
                code_cache.retain(|_, c| !c.is_empty());
                phantom_tob = mevbot::landing::live_loop::PhantomTobCache::new();
                tob_pool_reverts.clear();
                min_bg_patch_block = hydrated_blk;
                sync_from_prev = hydrated_blk.min(prev_last);
                eprintln!(
                    "live rehydrate swap blk {head} (from {hydrated_blk}): pools={}, bg={bg_ms}ms, swap={}ms",
                    graph.pool_count, t_swap.elapsed().as_millis()
                );
            } else {
                eprintln!("live rehydrate bg blk {hydrated_blk} too stale at head {head}, discarding");
            }
        }

        // Apply completed background CL-tick and single-pool healing patches before head logs
        // so fresher head swap logs always win over older snapshot patches (0ms sync stall).
        let (bg_patched_pids, bg_healed_addrs) = apply_bg_state_patches(&bg_state_rx, &mut graph, min_bg_patch_block);
        if !bg_patched_pids.is_empty() {
            strategy::refresh_pool_edges(&mut graph, &math, &bg_patched_pids);
            let cleared = phantom_tob.invalidate_pools_now(&bg_healed_addrs);
            if !bg_healed_addrs.is_empty() {
                eprintln!(
                    "bg_heal blk {head}: patches={} changed={} phantom_cleared={cleared}",
                    bg_patched_pids.len(), bg_healed_addrs.len()
                );
            }
        }

        // Hot-reload params
        match reloader.poll() {
            strategy::hot_reload::ReloadOutcome::Updated(g) => eprintln!("live params reloaded (generation {g})"),
            strategy::hot_reload::ReloadOutcome::Rejected(e) => eprintln!("live params rejected, keeping previous: {e:?}"),
            strategy::hot_reload::ReloadOutcome::Unchanged => {}
        }
        let params = *reloader.params();

        // Reconcile pending bundles on the new head and feed canonical builder headers into AuctionModel::observe.
        let reconcile_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let signer_addr = signer.address();
        reconciled_outcomes.clear();

        // --- Batch-prefetch all expiring receipts + ETH + WETH balance in one RPC round-trip ---
        // Instead of 3 sequential async calls per bundle, we do a single batch that covers all
        // expiring bundles at once.  Most blocks have 0 expiring bundles so this path is free.
        let expiring_hashes = tracker.expiring_tx_hashes(head);
        // Map: tx_hash -> Option<ReceiptInfo>  (None means receipt not found on-chain yet)
        let mut receipt_cache: std::collections::HashMap<B256, Option<mevbot::landing::live_loop::ReceiptInfo>> =
            std::collections::HashMap::new();
        let (batch_post_eth, batch_post_weth) = if !expiring_hashes.is_empty() {
            let bal_tag = format!("0x{head:x}");
            let mut batch: Vec<(&'static str, serde_json::Value)> = Vec::with_capacity(expiring_hashes.len() + 2);
            for h in &expiring_hashes {
                batch.push(("eth_getTransactionReceipt", json!([format!("{:#x}", h)])));
            }
            // ETH balance of searcher at this block
            batch.push(("eth_getBalance", json!([signer_addr, bal_tag])));
            // WETH.balanceOf(searcher) at this block via eth_call
            let mut weth_cd = vec![0x70u8, 0xa0, 0x82, 0x31];
            weth_cd.extend_from_slice(&[0u8; 12]);
            weth_cd.extend_from_slice(signer_addr.as_ref());
            batch.push(("eth_call", json!([{
                "to": format!("{:#x}", addrs::WETH),
                "data": format!("0x{}", alloy_primitives::hex::encode(&weth_cd))
            }, bal_tag])));
            let resps = rpc.batch(batch);
            let n = expiring_hashes.len();
            // Parse ETH and WETH balances (last two entries)
            let p_eth = resps.get(n).and_then(|o| o.as_ref()).and_then(parse_u256_json).unwrap_or(U256::ZERO);
            let p_weth = resps.get(n + 1).and_then(|o| o.as_ref())
                .and_then(|v| discovery::hex_value(v)).filter(|b| b.len() >= 32)
                .map(|b| U256::from_be_slice(&b[b.len() - 32..])).unwrap_or(U256::ZERO);
            // Populate receipt cache
            for (hash, resp) in expiring_hashes.iter().zip(resps[..n].iter()) {
                let info = resp.as_ref().and_then(|v| {
                    if v.is_null() { return None; }
                    let bn = v.get("blockNumber").and_then(|n| n.as_str())
                        .and_then(|s| u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok())?;
                    let ok = v.get("status").and_then(|s| s.as_str())
                        .map(|s| s == "0x1").unwrap_or(false);
                    let gu = v.get("gasUsed").and_then(|n| n.as_str())
                        .and_then(|s| u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()).unwrap_or(0);
                    let gp = v.get("effectiveGasPrice").and_then(|n| n.as_str())
                        .and_then(|s| u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()).unwrap_or(0);
                    Some(mevbot::landing::live_loop::ReceiptInfo {
                        block_number: bn,
                        tx_success: ok,
                        gas_used: gu,
                        effective_gas_price_wei: gp,
                        coinbase_bid_wei: 0,
                        post_eth_wei: p_eth.saturating_to::<u128>(),
                        post_weth_wei: p_weth.saturating_to::<u128>(),
                    })
                });
                receipt_cache.insert(*hash, info);
            }
            (p_eth, p_weth)
        } else {
            (U256::ZERO, U256::ZERO)
        };
        let _ = (batch_post_eth, batch_post_weth); // used inside receipt_cache entries

        let (confirmed, missed) = tracker.reconcile_with_outcomes(head, reconcile_ts, &mut guard, &mut ledger, |tx_hash| {
            // Fast path: use pre-fetched batch receipt
            if let Some(cached) = receipt_cache.get(tx_hash) {
                return *cached;
            }
            // Slow fallback (shouldn't happen in practice since expiring_tx_hashes covers all)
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
        }, &mut reconciled_outcomes);
        if confirmed > 0 || missed > 0 {
            observe_reconciled_outcomes(
                &rpc, &mut auction, &mut competitor_tracker, &builder_kinds[..builder_count], &reconciled_outcomes,
            );
            eprintln!(
                "live reconcile blk {head}: confirmed={confirmed} missed={missed} pending={} share={:.3} rival_frac={:.3} rivals=(obs={},pools={},known={})",
                tracker.count(), auction.market_share(), auction.rival_frac(),
                competitor_tracker.total_observations(), competitor_tracker.tracked_pools(), competitor_tracker.tracked_rivals()
            );
        }

        // Single-RTT batched sync: block header + nonce + balance + beneficiary + swap logs + address-filtered Transfers.
        let t_sync = Instant::now();
        let (head_env, next_env, live_nonce, live_eth_bal, beneficiary_bal, swap_logs, head_block_json) = sync_block_batch(
            &rpc, sync_from_prev, head, signer_addr, addrs::TITAN_BUILDER, &transfer_addrs,
        )?;
        if adversarial_enabled {
            scan_block_rivals(&rpc, head, &tracked_pool_addrs, &swap_logs, &mut competitor_tracker, signer_addr, &head_block_json);
        }
        if liquidations_enabled {
            let block_logs_raw: Vec<(Address, [u8; 32], Vec<[u8; 32]>, Vec<u8>)> = swap_logs
                .iter()
                .filter_map(|l| {
                    let t0 = *l.topics().first()?;
                    let topics: Vec<[u8; 32]> = l.topics().iter().map(|t| t.0).collect();
                    Some((l.address, t0.0, topics, l.data.data.to_vec()))
                })
                .collect();
            let liq_touched = liq_engine.apply_block_logs(&block_logs_raw);
            if liq_touched > 0 || count % 5 == 0 {
                liq_engine.refresh_comet_live(&rpc, head);
            }
            if count % 60 == 0 {
                liq_engine.refresh_from_rpc(&rpc, head);
            }
        }
        let mut upd = UpdateResult::default();
        updater.apply_logs_into(&mut graph, &swap_logs, &mut upd);
        if upd.count > 0 {
            // Queue only genuinely out-of-window CL pools to the persistent background worker (0ms stall).
            queue_out_of_window_cl_ticks(&bg_state_tx, &graph, head, upd.touched_pools());
            strategy::refresh_pool_edges(&mut graph, &math, upd.touched_pools());
        }

        // Harvest any newly fetched bytecodes before repinning the shared backend to head.
        harvest_code_cache(backend.data(), &mut code_cache);
        let _ = backend.repin(BlockId::number(head));
        // Seed beneficiary (EOA) into BlockchainDb so BundleVerifier::verify pays 0 RTTs for coinbase balance.
        backend.data().insert_account(addrs::TITAN_BUILDER, account_from_parts(beneficiary_bal, 0, Bytes::new()));
        let fc = Cache::default();
        let head_bf: u128 = head_env.block.basefee.to();

        let sync_ms = t_sync.elapsed().as_millis();
        let head_ts_ms = head_env.block.timestamp.to::<u64>().saturating_mul(1_000);
        let next_block_ts_ms = head_ts_ms.saturating_add(12_000);
        let send_cutoff_ms = next_block_ts_ms.saturating_sub(SEND_CUTOFF_BEFORE_SLOT_MS);
        let next_bf: u128 = next_env.basefee.to();
        // Private builder bundles pay via coinbase transfer; priority fee defaults to 0.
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

        let mut tob_sent = 0usize;
        let t_tob = Instant::now();
        let tob_cutoff_ms = head_ts_ms.saturating_add(3_000).min(send_cutoff_ms);

        // --- TOB Multi-Protocol Liquidation Scan FIRST (Morpho Blue / Aave V3 / Compound V3) ---
        // Runs before slow atomic-arb verification so discounted Comet inventory buys leave at slot < +500ms.
        // Evaluates up to 6 descending-profit candidates (multi-fraction fallback when 100% exceeds tick depth or wallet gas).
        if liquidations_enabled && now_ms() < tob_cutoff_ms {
            let n_liq = liq_engine.scan_tob(&graph, &hybrid, next_bf, &mut liq_cands);
            if n_liq > 0 {
                total_liq_tob += n_liq as u64;
                let max_fee_liq = next_bf.saturating_mul(120) / 100 + priority_fee_wei;
                let tag_hex = format!("0x{head:x}");
                for cand_idx in 0..n_liq.min(6) {
                    if tob_sent > 0 || now_ms() >= tob_cutoff_ms {
                        break;
                    }
                    let top_liq = liq_cands[cand_idx];
                    let liq_fail_key = (top_liq.protocol as u8, top_liq.primary_pool);
                    if failed_liq_cache.get(&liq_fail_key).is_some_and(|&exp| exp > head) {
                        continue;
                    }
                    let liq_gas_cost = next_gp.saturating_mul(top_liq.estimated_gas as u128);
                    let liq_sched = adversarial_bidder.builder_bid_schedule(
                        &competitor_tracker,
                        &auction,
                        &BidContext {
                            block_number: head + 1,
                            slot_elapsed_ms: now_ms().saturating_sub(head_ts_ms),
                            pool: top_liq.primary_pool,
                            kind: OpportunityKind::Liquidation,
                            gross_profit_wei: top_liq.estimated_gross_weth,
                            gas_cost_wei: liq_gas_cost,
                            observed_rival_wei: 0,
                            min_bid_bps,
                            max_bid_bps,
                        },
                        &builder_kinds[..builder_count],
                    );
                    if liq_sched.max_bid_bps == 0 {
                        continue;
                    }
                    if let Some(liq_exec) = liquidator_addr {
                        let liq_bid_wei = AuctionModel::bid_wei_for_bps(top_liq.estimated_gross_weth, liq_sched.max_bid_bps);
                        let verify_cd = top_liq.encode_calldata(U256::from(liq_gas_cost), liq_sched.max_bid_bps);
                        let call_obj = serde_json::json!({
                            "from": format!("{signer_addr:#x}"),
                            "to": format!("{liq_exec:#x}"),
                            "data": format!("0x{}", alloy_primitives::hex::encode(&verify_cd)),
                        });
                        let vres = rpc.batch(vec![
                            ("eth_call", serde_json::json!([call_obj.clone(), tag_hex])),
                            ("eth_estimateGas", serde_json::json!([call_obj, tag_hex])),
                        ]);
                        let call_ok = vres.first().and_then(|o| o.as_ref()).is_some();
                        let est_gas_real = vres.get(1).and_then(|o| o.as_ref()).and_then(|v| v.as_str())
                            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let real_gas_limit = est_gas_real.saturating_mul(125) / 100;
                        let real_gas_cost = next_gp.saturating_mul(est_gas_real as u128);
                        let wallet_upfront = max_fee_liq.saturating_mul(real_gas_limit as u128);
                        let liq_net_wei = top_liq.estimated_gross_weth.saturating_sub(real_gas_cost).saturating_sub(liq_bid_wei);
                        if !call_ok || est_gas_real == 0 {
                            failed_liq_cache.insert(liq_fail_key, head.saturating_add(200));
                            eprintln!("liq_revert blk {head} [{cand_idx}/{n_liq}]: proto={:?} est_gross={:.6} ETH skipped (eth_call failed, suppressed 200 blks)", top_liq.protocol, top_liq.estimated_gross_weth as f64 / 1e18);
                            continue;
                        }
                        if U256::from(wallet_upfront) > live_eth_bal {
                            eprintln!("liq_budget_skip blk {head} [{cand_idx}/{n_liq}]: proto={:?} gas_limit={real_gas_limit} upfront={:.5} ETH > wallet", top_liq.protocol, wallet_upfront as f64 / 1e18);
                            continue;
                        }
                        if liq_net_wei == 0 {
                            continue;
                        }
                        let liq_sim = SimVerification {
                            target_block: head + 1,
                            sim_ok: true,
                            net_profit_wei: liq_net_wei.min(i128::MAX as u128) as i128,
                            gas_used: est_gas_real,
                            bid_wei: liq_bid_wei,
                            executor_has_profit_guard: true,
                        };
                        let liq_intent = BundleIntent {
                            target_block: head + 1,
                            current_head: head,
                            base_fee_wei: next_bf,
                            max_fee_per_gas_wei: max_fee_liq,
                            gas_limit: real_gas_limit.min(MAX_TX_GAS),
                        };
                        if let Ok(permit) = guard.authorize_send(now_ms() / 1_000, &liq_intent, &liq_sim) {
                            let repl = make_replacement_uuid(head + 1, OpportunityKind::Liquidation, top_liq.primary_pool, B256::ZERO);
                            if let Ok(diff) = build_differential_bundles(
                                &guard, &signer, &liq_sched, head + 1, live_nonce, liq_intent.gas_limit,
                                liq_intent.max_fee_per_gas_wei, priority_fee_wei, liq_exec, None, Some(&repl),
                                |bps| top_liq.encode_calldata(U256::from(real_gas_cost), bps),
                            ) {
                                match rpc.rt.block_on(client.send_differential_bundles(&guard, &permit, &diff.per_builder, &diff.fallback)) {
                                    Ok(rep) => {
                                        let bid = count * 1000 + 800;
                                        let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                            now_ms() / 1_000, bid, head + 1,
                                            rep.first_bundle_hash().map(str::to_string),
                                            &[diff.primary_hash], liq_bid_wei, liq_sim.net_profit_wei,
                                            rep.accepted() as u8, send_mode == SendMode::Live,
                                        ));
                                        tracker.track(permit, PendingBundle {
                                            bundle_id: bid, target_block: head + 1,
                                            tx_hashes: [diff.primary_hash, B256::ZERO, B256::ZERO, B256::ZERO], tx_count: 1,
                                            expected_net_profit_wei: liq_sim.net_profit_wei, bid_wei: liq_bid_wei,
                                            pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                                            is_mev_share: false,
                                            primary_pool: top_liq.primary_pool,
                                            opp_kind: OpportunityKind::Liquidation,
                                            bid_bps: diff.headline_bid_bps,
                                            alt_our_hashes: diff.alt_hashes,
                                            alt_our_count: diff.alt_count,
                                        });
                                        tob_sent += 1;
                                        eprintln!(
                                            "liq_tob blk {head}->{} [{cand_idx}/{n_liq}] proto={:?} est_gross={:.6} ETH gas={est_gas_real} bid=[{}..{}]bps sent={}/{} [{}]",
                                            head + 1, top_liq.protocol, top_liq.estimated_gross_weth as f64 / 1e18,
                                            liq_sched.min_bid_bps, liq_sched.max_bid_bps, rep.accepted(), rep.count, rep.summary()
                                        );
                                    }
                                    Err(e) => {
                                        guard.finish_bundle(permit);
                                        eprintln!("liq_tob blk {head} send failed: {e}");
                                    }
                                }
                            } else {
                                guard.finish_bundle(permit);
                            }
                        }
                    } else {
                        eprintln!(
                            "liq_tob_shadow blk {head}->{} proto={:?} cands={n_liq} est_gross={:.6} ETH adv_bid=[{}..{}]bps (set --liquidator to submit)",
                            head + 1, top_liq.protocol, top_liq.estimated_gross_weth as f64 / 1e18,
                            liq_sched.min_bid_bps, liq_sched.max_bid_bps
                        );
                        break;
                    }
                }
            }
        }

        // Use HybridMath for hot-path atomic-arb planning (skipped if TOB liquidation already claimed the nonce)
        let po = if tob_sent == 0 {
            strategy::plan(&graph, &ctx, &params, &hybrid, &mut arena)
        } else {
            mevbot::types::PlanOutput::default()
        };
        let tob_routes = po.route_count;
        let mut tob_active = 0usize; // routes not suppressed by phantom cache
        let mut tob_choices: Vec<(mevbot::types::PlannedRoute, u64, u64)> = Vec::with_capacity(3);
        let mut tob_seen_pools: [Address; 3] = [Address::ZERO; 3];
        if po.route_count > 0 {
            for ri in 0..po.route_count.min(MAX_CALLS_PER_PLAN) {
                let r = po.routes[ri];
                if r.step_count == 0 || r.step_count > LIVE_MAX_ROUTE_STEPS {
                    continue;
                }
                let r_sig = mevbot::landing::live_loop::PhantomTobCache::route_sig(&r);
                let f_sig = mevbot::landing::live_loop::PhantomTobCache::first_cycle_sig(&r);
                if phantom_tob.is_suppressed(r_sig, head) || phantom_tob.is_suppressed(f_sig, head) {
                    continue;
                }
                tob_active += 1;
                let p0 = primary_pool_of_route(&r);
                let dup_pool = tob_seen_pools[..tob_choices.len()].contains(&p0);
                if !dup_pool && tob_choices.len() < 3 && now_ms() < tob_cutoff_ms {
                    tob_seen_pools[tob_choices.len()] = p0;
                    tob_choices.push((r, r_sig, f_sig));
                }
            }
        }
        let tob_arb_deadline_ms = now_ms().saturating_add(900).min(tob_cutoff_ms);
        for (mut cand_route, top_sig, first_sig) in tob_choices {
            if tob_sent > 0 || now_ms() >= tob_arb_deadline_ms {
                break;
            }
            let est_gross = u128::try_from(cand_route.expected_gross_profit).unwrap_or(0);
            let est_gas_cost = next_gp.saturating_mul(cand_route.estimated_gas.max(120_000) as u128);
            let pre_bid = auction.optimal_bid_bps_in_range(est_gross, est_gas_cost, 0, min_bid_bps, max_bid_bps);
            if pre_bid != mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                cand_route.bid_bps = pre_bid;
                cand_route.min_profit = U256::from(est_gas_cost);

                let cands = build_live_candidates(cand_route, U256::from(est_gas_cost));
                // Prefetch ALL live candidates + WETH.balanceOf in ONE batched debug_traceCall RTT.
                // Use trace_gp >= head_bf so debug_traceCall at head never rejects when next_bf < head_bf.
                if let Some(exec_addr) = executor_addr {
                    let trace_gp = next_gp.max(head_bf).saturating_add(1);
                    let mut bal_cd = vec![0x70, 0xa0, 0x82, 0x31];
                    bal_cd.extend_from_slice(&[0u8; 12]);
                    bal_cd.extend_from_slice(signer_addr.as_ref());
                    let searcher_ov = json!({
                        format!("{signer_addr:#x}"): { "balance": format!("0x{SEARCHER_BALANCE:x}") }
                    });
                    let mut pref_calls = Vec::with_capacity(cands.len() + 1);
                    for c in &cands {
                        let probe_cd = encode_execute_and_bid(c);
                        pref_calls.push((json!({
                            "from": signer_addr,
                            "to": exec_addr,
                            "gas": format!("0x{MAX_TX_GAS:x}"),
                            "gasPrice": format!("0x{trace_gp:x}"),
                            "data": format!("0x{}", alloy_primitives::hex::encode(&probe_cd)),
                        }), Some(searcher_ov.clone())));
                    }
                    pref_calls.push((json!({
                        "from": signer_addr,
                        "to": addrs::WETH,
                        "data": format!("0x{}", alloy_primitives::hex::encode(&bal_cd)),
                    }), None));
                    prefetch_prestate_calls(&rpc, head, &pref_calls, Some(signer_addr), &mut code_cache, backend.data());
                }

                let exec_spec = match executor_addr {
                    Some(addr) => Executor::Deployed(addr),
                    None => Executor::Initcode(initcode.clone()),
                };
                let verifier = BundleVerifier::new_with_caller(&backend, head_env.spec_id, next_env, &fc, exec_spec, U256::ZERO, addrs::WETH, next_gp, signer_addr)?;
                if let Some((mut route, vr)) = verify_live_candidates(&verifier, &cands, tob_arb_deadline_ms) {
                    let gas_cost = next_gp.saturating_mul(vr.gas_used as u128);
                    // Size builder bid from EVM-verified actual gross profit (net + coinbase + gas).
                    let actual_gross = (vr.profit_wei.max(0) as u128)
                        .saturating_add(u128::try_from(vr.coinbase_wei).unwrap_or(0))
                        .saturating_add(gas_cost);
                    let tob_primary_pool = primary_pool_of_route(&route);
                    let tob_slot_elapsed = now_ms().saturating_sub(head_ts_ms);
                    let adv_sched = if adversarial_enabled {
                        Some(adversarial_bidder.builder_bid_schedule(
                            &competitor_tracker,
                            &auction,
                            &BidContext {
                                block_number: head + 1,
                                slot_elapsed_ms: tob_slot_elapsed,
                                pool: tob_primary_pool,
                                kind: OpportunityKind::TopOfBlock,
                                gross_profit_wei: actual_gross,
                                gas_cost_wei: gas_cost,
                                observed_rival_wei: 0,
                                min_bid_bps,
                                max_bid_bps,
                            },
                            &builder_kinds[..builder_count],
                        ))
                    } else {
                        None
                    };
                    let bid_bps = match adv_sched {
                        Some(ref s) if s.max_bid_bps > 0 => s.max_bid_bps,
                        Some(_) => mevbot::landing::auction::NO_PROFITABLE_BID_BPS,
                        None => auction.optimal_bid_bps_in_range(actual_gross, gas_cost, 0, min_bid_bps, max_bid_bps),
                    };
                    let final_pair = if bid_bps == mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                        None
                    } else if bid_bps == route.bid_bps {
                        Some((encode_execute_and_bid(&route), vr))
                    } else {
                        route.bid_bps = bid_bps;
                        route.min_profit = U256::from(gas_cost);
                        let calldata = encode_execute_and_bid(&route);
                        let gl = (vr.gas_used * 13 / 10).min(MAX_TX_GAS);
                        let rv = verifier.verify(&[CandidateTx { calldata: calldata.clone(), gas_limit: gl }]);
                        Some((calldata, rv))
                    };
                    if let Some((final_cd, final_vr)) = final_pair
                        && final_vr.status
                        && final_vr.profit_wei > 0
                    {
                        let t_now_ms = now_ms();
                        let still_head = t_now_ms < send_cutoff_ms && rpc.head().unwrap_or(head) == head;
                        if !still_head {
                            eprintln!("live blk {head}->{} tob_stale_skip slot=+{}ms", head + 1, t_now_ms.saturating_sub(head_ts_ms));
                        } else {
                            let send_ts = t_now_ms / 1_000;
                            let sim = SimVerification {
                                target_block: head + 1, sim_ok: final_vr.status, net_profit_wei: final_vr.profit_wei,
                                gas_used: final_vr.gas_used, bid_wei: u128::try_from(final_vr.coinbase_wei).unwrap_or(u128::MAX),
                                executor_has_profit_guard: true,
                            };
                            let intent = BundleIntent {
                                target_block: head + 1, current_head: head, base_fee_wei: next_bf,
                                max_fee_per_gas_wei: next_bf.saturating_mul(115) / 100 + priority_fee_wei,
                                gas_limit: final_vr.gas_used * 12 / 10,
                            };
                            match guard.authorize_send(send_ts, &intent, &sim) {
                                Ok(permit) => {
                                    let exec_to = executor_addr.unwrap_or(verifier.executor());
                                    let repl_uuid = make_replacement_uuid(head + 1, OpportunityKind::TopOfBlock, tob_primary_pool, B256::ZERO);
                                    let (report, primary_hash, alt_hashes, alt_count, spread_tag) = if let Some(ref sched) = adv_sched {
                                        let diff = build_differential_bundles(
                                            &guard, &signer, sched, head + 1, live_nonce, intent.gas_limit,
                                            intent.max_fee_per_gas_wei, priority_fee_wei, exec_to,
                                            None, Some(&repl_uuid),
                                            |tier_bps| {
                                                let mut r = route;
                                                r.bid_bps = tier_bps;
                                                r.min_profit = U256::from(gas_cost);
                                                encode_execute_and_bid(&r)
                                            },
                                        )?;
                                        let rep = rpc.rt.block_on(client.send_differential_bundles(
                                            &guard, &permit, &diff.per_builder, &diff.fallback,
                                        )).map_err(|e| format!("send_diff: {e}"))?;
                                        let pred0 = sched.entries().first().map(|e| (e.predicted_rival_bps, e.epsilon_bps)).unwrap_or((0, 0));
                                        let tag = format!("diff=[{}..{}]bps pred={}bps+{}eps", sched.min_bid_bps, sched.max_bid_bps, pred0.0, pred0.1);
                                        (rep, diff.primary_hash, diff.alt_hashes, diff.alt_count, tag)
                                    } else {
                                        let tx = sign_eip1559(&guard, &signer, &TxParams {
                                            chain_id: 1, nonce: live_nonce, gas_limit: intent.gas_limit,
                                            max_fee_per_gas: intent.max_fee_per_gas_wei, max_priority_fee_per_gas: priority_fee_wei,
                                            to: exec_to, value: U256::ZERO, input: final_cd,
                                        }).map_err(|e| format!("sign: {e}"))?;
                                        let mut req = BundleRequest::new(head + 1);
                                        req.push(&tx).map_err(|e| format!("bundle: {e}"))?;
                                        let rep = rpc.rt.block_on(client.send_bundle(&guard, &permit, &req)).map_err(|e| format!("send: {e}"))?;
                                        (rep, tx.hash, [B256::ZERO; 3], 0u8, format!("{bid_bps}bps"))
                                    };
                                    let sent_ms = now_ms();
                                    let bundle_id = count;
                                    let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                        sent_ms / 1_000, bundle_id, head + 1,
                                        report.first_bundle_hash().map(str::to_string),
                                        &[primary_hash], sim.bid_wei, final_vr.profit_wei,
                                        report.accepted() as u8, send_mode == SendMode::Live,
                                    ));
                                    let pending_bundle = PendingBundle {
                                        bundle_id, target_block: head + 1,
                                        tx_hashes: [primary_hash, B256::ZERO, B256::ZERO, B256::ZERO], tx_count: 1,
                                        expected_net_profit_wei: final_vr.profit_wei, bid_wei: sim.bid_wei,
                                        pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                                        is_mev_share: false,
                                        primary_pool: tob_primary_pool,
                                        opp_kind: OpportunityKind::TopOfBlock,
                                        bid_bps,
                                        alt_our_hashes: alt_hashes,
                                        alt_our_count: alt_count,
                                    };
                                    tracker.track(permit, pending_bundle);
                                    tob_sent += 1;
                                    eprintln!(
                                        "live blk {head}->{} profit {:.6} ETH, bid {spread_tag} ({:.6} ETH), slot=+{}ms, sent={}/{} [{}]",
                                        head + 1, final_vr.profit_wei as f64 / 1e18, sim.bid_wei as f64 / 1e18,
                                        sent_ms.saturating_sub(head_ts_ms), report.accepted(), report.count, report.summary()
                                    );
                                }
                                Err(denial) => {
                                    eprintln!("live blk {head} denied by safety guard: {}", denial.code());
                                }
                            }
                        }
                    } else {
                        let first_pool = primary_pool_of_route(&route);
                        let reason = match executor_addr {
                            Some(exec_addr) => {
                                let diag_cd = encode_execute_and_bid(&route);
                                probe_revert_reason(&backend, head_env.spec_id, next_env, &fc, exec_addr, signer_addr, next_gp, &diag_cd)
                            }
                            None => "rebid_verify_failed".to_string(),
                        };
                        let _ = auto_disable_reverted_erc4626(&mut graph, &math, &route, &reason, head);
                        let _ = quarantine_reverting_tob_pool(&mut graph, &math, &route, &reason, head, &mut tob_pool_reverts);
                        let queued = queue_pools_for_refresh(&bg_state_tx, &graph, head, &route);
                        eprintln!(
                            "tob_revert blk {head}: stage=rebid reason={reason} first_pool={first_pool:#x} steps={} est_gross={:.6} ETH queued_refresh={queued}",
                            route.step_count, actual_gross as f64 / 1e18
                        );
                        phantom_tob.insert_with_ttl(top_sig, &cand_route, head, 50);
                        phantom_tob.insert_first_cycle_with_ttl(first_sig, &cand_route, head, 50);
                    }
                } else {
                    let first_pool = primary_pool_of_route(&cand_route);
                    let reason = match executor_addr {
                        Some(exec_addr) => {
                            let diag_cd = encode_execute_and_bid(&cand_route);
                            probe_revert_reason(&backend, head_env.spec_id, next_env, &fc, exec_addr, signer_addr, next_gp, &diag_cd)
                        }
                        None => "evm2_verify_failed".to_string(),
                    };
                    let _ = auto_disable_reverted_erc4626(&mut graph, &math, &cand_route, &reason, head);
                    let _ = quarantine_reverting_tob_pool(&mut graph, &math, &cand_route, &reason, head, &mut tob_pool_reverts);
                    let queued = queue_pools_for_refresh(&bg_state_tx, &graph, head, &cand_route);
                    eprintln!(
                        "tob_revert blk {head}: stage=verify reason={reason} first_pool={first_pool:#x} steps={} est_gross={:.6} ETH queued_refresh={queued}",
                        cand_route.step_count, est_gross as f64 / 1e18
                    );
                    phantom_tob.insert_with_ttl(top_sig, &cand_route, head, 50);
                    phantom_tob.insert_first_cycle_with_ttl(first_sig, &cand_route, head, 50);
                }
            }
        }
        let tob_ms = t_tob.elapsed().as_millis();

        // --- Mempool + MEV-Share SSE backrunning: slot-clocked scan with DEX prioritization & batched prestate prefetch ---
        let mut pending_scanned = 0usize;
        let mut victim_hits = 0usize;
        let mut bundles_sent = 0usize;
        let mut mev_share_slot_sent = 0usize;
        if mempool_enabled || mev_share_enabled {
            let poll_interval = Duration::from_millis(poll_ms);
            let mut last_http_poll_ms: u64 = 0;
            let mut last_head_check_ms: u64 = now_ms();

            while now_ms() < send_cutoff_ms {
                if ws_ingestor.latest_head() > head {
                    break;
                }
                let loop_now = now_ms();
                if (!ws_ingestor.is_healthy(loop_now, 15_000) || loop_now.saturating_sub(last_head_check_ms) >= 1_000)
                    && let Ok(new_head) = rpc.head()
                {
                    last_head_check_ms = loop_now;
                    if new_head > head {
                        break;
                    }
                }

                // Drain Flashbots MEV-Share SSE hints non-blockingly and submit mev_sendBundle on profitable unredacted logs.
                if let (Some(ms_stream), Some(ms_client)) = (mev_share_stream.as_ref(), mev_share_client.as_ref()) {
                    mev_share_hints_buf.clear();
                    let got_hints = ms_stream.drain_hints(
                        &mut mev_share_hints_buf,
                        mevbot::landing::mev_share::MEV_SHARE_MAX_DRAIN_PER_TICK,
                    );
                    if got_hints > 0 {
                        if mev_share_seen.len() > 2048 {
                            mev_share_seen.clear();
                        }
                        let mut ms_sent_this_block = 0usize;
                        for hi in 0..mev_share_hints_buf.len() {
                            if ms_sent_this_block >= 4 || now_ms() >= send_cutoff_ms || ws_ingestor.latest_head() > head {
                                break;
                            }
                            let hint = &mev_share_hints_buf[hi];
                            if !mev_share_seen.insert(hint.hash) {
                                continue;
                            }
                            let decoded_sig = mevbot::landing::mev_share::decode_redacted_hint(hint, &tracked_pool_addrs);
                            // Chainlink SVR OEV auction execution via MEV-Share: decode oracle price from logs or calldata
                            // (or scan actionable positions on redacted SVR transmits) and submit atomic FlashLiquidatorV2 backruns.
                            if liquidations_enabled {
                                let mut svr_oracle_upd = None;
                                for hlog in &hint.logs {
                                    if let Some(upd) = liq_engine.oracle.inspect_mev_share_event(
                                        hint.hash, hlog.address, &hlog.topics, hlog.data.as_ref(),
                                    ) {
                                        svr_oracle_upd = Some(upd);
                                        break;
                                    }
                                }
                                if svr_oracle_upd.is_none() {
                                    for htx in &hint.txs {
                                        if let (Some(to), Some(cd)) = (htx.to, htx.call_data.as_ref()) {
                                            if let Some(upd) = liq_engine.oracle.inspect_pending_tx(hint.hash, to, cd.as_ref()) {
                                                svr_oracle_upd = Some(upd);
                                                break;
                                            }
                                        }
                                    }
                                }
                                let is_svr_hint = matches!(
                                    decoded_sig.kind,
                                    mevbot::landing::mev_share::RedactedHintKind::ChainlinkSvrTransmit { .. }
                                );
                                if let Some(ref upd) = svr_oracle_upd {
                                    let n_svr_liq = liq_engine.scan_oracle_backrun(upd, &graph, &hybrid, next_bf, &mut liq_cands);
                                    let top_valid = (0..n_svr_liq)
                                        .map(|i| liq_cands[i])
                                        .find(|c| !failed_liq_cache.get(&(c.protocol as u8, c.primary_pool)).is_some_and(|&exp| exp > head));
                                    if let Some(top_liq) = top_valid {
                                        if let Some(liq_exec) = liquidator_addr {
                                            let svr_target = (head + 1)
                                                .max(hint.state_block.map(|s| s.saturating_add(1)).unwrap_or(0));
                                            if svr_target <= head.saturating_add(2) {
                                                let svr_max_blk = svr_target.saturating_add(2);
                                                let liq_gas_cost = next_bf.saturating_mul(top_liq.estimated_gas as u128);
                                                let liq_bid_bps = if adversarial_enabled {
                                                    adversarial_bidder.bid_for_builder(
                                                        &competitor_tracker,
                                                        &auction,
                                                        &BidContext {
                                                            block_number: svr_target,
                                                            slot_elapsed_ms: now_ms().saturating_sub(head_ts_ms),
                                                            pool: top_liq.primary_pool,
                                                            kind: OpportunityKind::Liquidation,
                                                            gross_profit_wei: top_liq.estimated_gross_weth,
                                                            gas_cost_wei: liq_gas_cost,
                                                            observed_rival_wei: 0,
                                                            min_bid_bps,
                                                            max_bid_bps,
                                                        },
                                                        BuilderKind::Flashbots,
                                                    ).bid_bps
                                                } else {
                                                    auction.optimal_backrun_bid_bps(
                                                        top_liq.estimated_gross_weth, liq_gas_cost, 0, min_bid_bps, max_bid_bps,
                                                    )
                                                };
                                                if liq_bid_bps != mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                                                    let liq_bid_wei = AuctionModel::bid_wei_for_bps(top_liq.estimated_gross_weth, liq_bid_bps);
                                                    let liq_net_wei = top_liq.estimated_gross_weth.saturating_sub(liq_gas_cost).saturating_sub(liq_bid_wei);
                                                    let svr_max_fee = next_bf.saturating_mul(145) / 100;
                                                    let svr_gas_limit = (top_liq.estimated_gas * 13 / 10).min(MAX_TX_GAS);
                                                    let svr_upfront = svr_max_fee.saturating_mul(svr_gas_limit as u128);
                                                    if liq_net_wei > 0 && U256::from(svr_upfront) <= live_eth_bal {
                                                        let liq_cd = top_liq.encode_calldata(U256::from(liq_gas_cost), liq_bid_bps);
                                                        let svr_sim = SimVerification {
                                                            target_block: svr_target,
                                                            sim_ok: true,
                                                            net_profit_wei: liq_net_wei.min(i128::MAX as u128) as i128,
                                                            gas_used: top_liq.estimated_gas,
                                                            bid_wei: liq_bid_wei,
                                                            executor_has_profit_guard: true,
                                                        };
                                                        let svr_intent = BundleIntent {
                                                            target_block: svr_target,
                                                            current_head: head,
                                                            base_fee_wei: next_bf,
                                                            max_fee_per_gas_wei: svr_max_fee,
                                                            gas_limit: svr_gas_limit,
                                                        };
                                                        if let Ok(permit) = guard.authorize_send(now_ms() / 1_000, &svr_intent, &svr_sim) {
                                                            if let Ok(signed_liq) = sign_eip1559(&guard, &signer, &TxParams {
                                                                chain_id: 1,
                                                                nonce: live_nonce,
                                                                gas_limit: svr_gas_limit,
                                                                max_fee_per_gas: svr_max_fee,
                                                                max_priority_fee_per_gas: 0,
                                                                to: liq_exec,
                                                                value: U256::ZERO,
                                                                input: liq_cd,
                                                            }) {
                                                                let svr_req = mevbot::landing::mev_share::MevShareBundleRequest::from_signed(
                                                                    hint.hash,
                                                                    &signed_liq,
                                                                    svr_target,
                                                                    svr_max_blk,
                                                                    mev_share_refund_pct,
                                                                    signer_addr,
                                                                );
                                                                match rpc.rt.block_on(ms_client.send_bundle(&guard, &permit, &svr_req)) {
                                                                    Ok(res) => {
                                                                        total_liq_oracle += 1;
                                                                        ms_stream.record_bundle(res.accepted);
                                                                        let bundle_id = count * 1000 + 700 + mev_share_slot_sent as u64;
                                                                        let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                                                            now_ms() / 1_000,
                                                                            bundle_id,
                                                                            svr_target,
                                                                            res.bundle_hash.clone(),
                                                                            &[hint.hash, signed_liq.hash],
                                                                            liq_bid_wei,
                                                                            svr_sim.net_profit_wei,
                                                                            u8::from(res.accepted),
                                                                            send_mode == SendMode::Live,
                                                                        ));
                                                                        if res.accepted || res.dry_run {
                                                                            tracker.track(permit, PendingBundle {
                                                                                bundle_id,
                                                                                target_block: svr_max_blk,
                                                                                tx_hashes: [hint.hash, signed_liq.hash, B256::ZERO, B256::ZERO],
                                                                                tx_count: 2,
                                                                                expected_net_profit_wei: svr_sim.net_profit_wei,
                                                                                bid_wei: liq_bid_wei,
                                                                                pre_eth_balance: live_eth_bal.saturating_to::<u128>(),
                                                                                pre_weth_balance: 0,
                                                                                is_mev_share: true,
                                                                                primary_pool: top_liq.primary_pool,
                                                                                opp_kind: OpportunityKind::Liquidation,
                                                                                bid_bps: liq_bid_bps,
                                                                                alt_our_hashes: [B256::ZERO; 3],
                                                                                alt_our_count: 0,
                                                                            });
                                                                            mev_share_slot_sent += 1;
                                                                            ms_sent_this_block += 1;
                                                                        } else {
                                                                            guard.finish_bundle(permit);
                                                                        }
                                                                        eprintln!(
                                                                            "mev-share svr_liq blk {head}->{svr_target}..{svr_max_blk} hint={:#x} proto={:?} est_gross={:.6} ETH bid={}bps accepted={} ({}ms) detail={:?}",
                                                                            hint.hash, top_liq.protocol,
                                                                            top_liq.estimated_gross_weth as f64 / 1e18,
                                                                            liq_bid_bps, res.accepted, res.latency_ms, res.detail
                                                                        );
                                                                    }
                                                                    Err(e) => {
                                                                        guard.finish_bundle(permit);
                                                                        eprintln!("mev-share svr_liq blk {head} send failed: {e}");
                                                                    }
                                                                }
                                                            } else {
                                                                guard.finish_bundle(permit);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else if is_svr_hint {
                                    if let mevbot::landing::mev_share::RedactedHintKind::ChainlinkSvrTransmit { aggregator, selector, .. } = decoded_sig.kind {
                                        eprintln!(
                                            "mev-share svr_hint blk {head} hash={:#x} aggregator={:?} sel={:?} decoded=false",
                                            hint.hash, aggregator, selector
                                        );
                                    }
                                }
                            }
                            if !hint.touches_tracked_pool(&tracked_pool_addrs) {
                                continue;
                            }
                            let (full_logs, _redacted_logs) = hint.log_breakdown();
                            ms_stream.record_tracked_hit(full_logs > 0);
                            if full_logs == 0 {
                                continue;
                            }
                            let ms_live_head = ws_ingestor.latest_head().max(head);
                            let mut ms_target_block = (ms_live_head + 1)
                                .max(hint.state_block.map(|s| s.saturating_add(1)).unwrap_or(0));
                            if ms_target_block > ms_live_head.saturating_add(2) {
                                continue;
                            }
                            let mut ms_max_block = ms_target_block.saturating_add(2);
                            let Some(cand) = mevbot::landing::mev_share::plan_mev_share_hint(
                                hint,
                                &graph,
                                &mut victim_graph,
                                &mut updater,
                                &mut arena,
                                &params,
                                &hybrid,
                                next_bf,
                                ms_target_block,
                                LIVE_MAX_ROUTE_STEPS,
                            ) else {
                                continue;
                            };
                            let ms_r_sig = mevbot::landing::live_loop::PhantomTobCache::route_sig(&cand.route);
                            let ms_f_sig = mevbot::landing::live_loop::PhantomTobCache::first_cycle_sig(&cand.route);
                            if phantom_tob.is_suppressed(ms_r_sig, head) || phantom_tob.is_suppressed(ms_f_sig, head) {
                                continue;
                            }
                            let mut ms_route = cand.route;
                            if ms_route.flash_token != addrs::WETH {
                                continue;
                            }
                            let ms_gross = u128::try_from(ms_route.expected_gross_profit).unwrap_or(0);
                            let ms_inc = u128::try_from(cand.incremental_gross_wei).unwrap_or(0);
                            let ms_gas_est = ms_route.estimated_gas.clamp(150_000, MAX_TX_GAS);
                            let ms_gas_cost = next_bf.saturating_mul(ms_gas_est as u128);
                            if ms_gross <= ms_gas_cost || ms_inc <= ms_gas_cost.saturating_mul(2) {
                                continue;
                            }
                            ms_sent_this_block += 1;
                            let ms_primary_pool = primary_pool_of_route(&ms_route);
                            let ms_bid_bps = if adversarial_enabled {
                                adversarial_bidder.bid_for_builder(
                                    &competitor_tracker,
                                    &auction,
                                    &BidContext {
                                        block_number: ms_target_block,
                                        slot_elapsed_ms: now_ms().saturating_sub(head_ts_ms),
                                        pool: ms_primary_pool,
                                        kind: OpportunityKind::MevShare,
                                        gross_profit_wei: ms_gross,
                                        gas_cost_wei: ms_gas_cost,
                                        observed_rival_wei: 0,
                                        min_bid_bps,
                                        max_bid_bps,
                                    },
                                    BuilderKind::Flashbots,
                                ).bid_bps
                            } else {
                                auction.optimal_backrun_bid_bps(ms_gross, ms_gas_cost, 0, min_bid_bps, max_bid_bps)
                            };
                            if ms_bid_bps == mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                                continue;
                            }
                            // FlashArb.sol computes bid = gross * bidBps / 10_000 and checks gross - bid >= minProfit.
                            let ms_bid_wei = ms_gross.saturating_mul(ms_bid_bps as u128) / 10_000;
                            let ms_net_wei = ms_gross.saturating_sub(ms_bid_wei).saturating_sub(ms_gas_cost);
                            if ms_net_wei == 0 {
                                continue;
                            }
                            ms_route.bid_bps = ms_bid_bps;
                            ms_route.min_profit = U256::from(ms_gas_cost);
                            let ms_calldata = encode_execute_and_bid(&ms_route);
                            let ms_max_fee = next_bf.saturating_mul(145) / 100;
                            let ms_gas_limit = (ms_gas_est * 13 / 10).min(MAX_TX_GAS);
                            if ws_ingestor.latest_head() > head {
                                break;
                            }
                            let ms_ts = now_ms() / 1_000;
                            let ms_sim = SimVerification {
                                target_block: ms_target_block,
                                sim_ok: true,
                                net_profit_wei: ms_net_wei.min(i128::MAX as u128) as i128,
                                gas_used: ms_gas_est,
                                bid_wei: ms_bid_wei,
                                executor_has_profit_guard: true,
                            };
                            let ms_intent = BundleIntent {
                                target_block: ms_target_block,
                                current_head: ms_live_head,
                                base_fee_wei: next_bf,
                                max_fee_per_gas_wei: ms_max_fee,
                                gas_limit: ms_gas_limit,
                            };
                            let Some(exec_to) = executor_addr else { continue };
                            match guard.authorize_send(ms_ts, &ms_intent, &ms_sim) {
                                Ok(permit) => {
                                    let signed = match sign_eip1559(&guard, &signer, &TxParams {
                                        chain_id: 1,
                                        nonce: live_nonce,
                                        gas_limit: ms_gas_limit,
                                        max_fee_per_gas: ms_max_fee,
                                        max_priority_fee_per_gas: 0,
                                        to: exec_to,
                                        value: U256::ZERO,
                                        input: ms_calldata,
                                    }) {
                                        Ok(s) => s,
                                        Err(e) => {
                                            guard.finish_bundle(permit);
                                            eprintln!("mev-share blk {head} sign failed: {e}");
                                            continue;
                                        }
                                    };
                                    let ms_req = mevbot::landing::mev_share::MevShareBundleRequest::from_signed(
                                        cand.victim_hash,
                                        &signed,
                                        ms_target_block,
                                        ms_max_block,
                                        mev_share_refund_pct,
                                        signer_addr,
                                    );
                                    let mut active_permit = permit;
                                    let ms_send_res = match rpc.rt.block_on(ms_client.send_bundle(&guard, &active_permit, &ms_req)) {
                                        Ok(res)
                                            if !res.accepted
                                                && res
                                                    .detail
                                                    .as_deref()
                                                    .is_some_and(|d| d.contains("invalid inclusion")) =>
                                        {
                                            // Flashbots head ticked +1 ahead of local head: finish stale permit, re-authorize for target+1, and retry once with the same signed tx.
                                            guard.finish_bundle(active_permit);
                                            ms_target_block = ms_target_block.saturating_add(1);
                                            ms_max_block = ms_max_block.saturating_add(1);
                                            let retry_head = ws_ingestor.latest_head().max(ms_target_block.saturating_sub(1));
                                            let retry_intent = BundleIntent {
                                                target_block: ms_target_block,
                                                current_head: retry_head,
                                                base_fee_wei: next_bf,
                                                max_fee_per_gas_wei: ms_max_fee,
                                                gas_limit: ms_gas_limit,
                                            };
                                            let retry_sim = SimVerification {
                                                target_block: ms_target_block,
                                                ..ms_sim
                                            };
                                            match guard.authorize_send(ms_ts, &retry_intent, &retry_sim) {
                                                Ok(retry_permit) => {
                                                    active_permit = retry_permit;
                                                    let retry_req = mevbot::landing::mev_share::MevShareBundleRequest::from_signed(
                                                        cand.victim_hash,
                                                        &signed,
                                                        ms_target_block,
                                                        ms_max_block,
                                                        mev_share_refund_pct,
                                                        signer_addr,
                                                    );
                                                    rpc.rt.block_on(ms_client.send_bundle(&guard, &active_permit, &retry_req))
                                                }
                                                Err(denial) => {
                                                    eprintln!("mev-share blk {head} retry denied: {}", denial.code());
                                                    continue;
                                                }
                                            }
                                        }
                                        other => other,
                                    };
                                    match ms_send_res {
                                        Ok(res) => {
                                            ms_stream.record_bundle(res.accepted);
                                            let sent_ms = now_ms();
                                            let bundle_id = count * 1000 + 500 + mev_share_slot_sent as u64;
                                            let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                                sent_ms / 1_000,
                                                bundle_id,
                                                ms_target_block,
                                                res.bundle_hash.clone(),
                                                &[cand.victim_hash, signed.hash],
                                                ms_bid_wei,
                                                ms_sim.net_profit_wei,
                                                u8::from(res.accepted),
                                                send_mode == SendMode::Live,
                                            ));
                                            if res.accepted || res.dry_run {
                                                let pending_bundle = PendingBundle {
                                                    bundle_id,
                                                    target_block: ms_max_block,
                                                    tx_hashes: [cand.victim_hash, signed.hash, B256::ZERO, B256::ZERO],
                                                    tx_count: 2,
                                                    expected_net_profit_wei: ms_sim.net_profit_wei,
                                                    bid_wei: ms_bid_wei,
                                                    pre_eth_balance: live_eth_bal.saturating_to::<u128>(),
                                                    pre_weth_balance: 0,
                                                    is_mev_share: true,
                                                    primary_pool: ms_primary_pool,
                                                    opp_kind: OpportunityKind::MevShare,
                                                    bid_bps: ms_bid_bps,
                                                    alt_our_hashes: [B256::ZERO; 3],
                                                    alt_our_count: 0,
                                                };
                                                tracker.track(active_permit, pending_bundle);
                                                mev_share_slot_sent += 1;
                                            } else {
                                                guard.finish_bundle(active_permit);
                                            }
                                            eprintln!(
                                                "mev-share blk {head}->{ms_target_block}..{ms_max_block} hint={:#x} pools={} logs={} inc_gross={:.6} est_net={:.6} ETH bid={}bps accepted={} ({}ms) detail={:?}",
                                                cand.victim_hash, cand.touched_pools, cand.logs_applied,
                                                cand.incremental_gross_wei as f64 / 1e18,
                                                ms_net_wei as f64 / 1e18, ms_bid_bps, res.accepted, res.latency_ms, res.detail
                                            );
                                        }
                                        Err(e) => {
                                            guard.finish_bundle(active_permit);
                                            eprintln!("mev-share blk {head} send failed: {e}");
                                        }
                                    }
                                }
                                Err(denial) => {
                                    eprintln!("mev-share blk {head} denied: {}", denial.code());
                                }
                            }
                        }
                    }
                }

                if !mempool_enabled {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }

                if !fetch_pending_batch(&ws_ingestor, &rpc, poll_interval, &mut last_http_poll_ms, &mut pending_batch) {
                    continue;
                }

                // Scan pending mempool txs for Chainlink OCR2/OCR1, Pyth, and Chronicle oracle price updates
                // BEFORE DEX router filtering so we can atomically backrun [oracle_tx, flash_liquidate_tx].
                if liquidations_enabled {
                    use alloy_consensus::Transaction as _;
                    for ptx in &pending_batch {
                        if now_ms() >= send_cutoff_ms || ws_ingestor.latest_head() > head {
                            break;
                        }
                        let Some(to) = ptx.inner.inner().to() else { continue };
                        let tx_hash = *ptx.inner.tx_hash();
                        if let Some(oracle_upd) = liq_engine.oracle.inspect_pending_tx(tx_hash, to, ptx.inner.inner().input()) {
                            total_oracle_txs += 1;
                            eprintln!(
                                "oracle_pending blk {head} tx={:#x} proto={:?} asset={:#x} old={} new={}",
                                oracle_upd.tx_hash, oracle_upd.protocol, oracle_upd.asset, oracle_upd.old_answer, oracle_upd.new_answer
                            );
                            let n_orb = liq_engine.scan_oracle_backrun(&oracle_upd, &graph, &hybrid, next_bf, &mut liq_cands);
                            if n_orb > 0 {
                                total_liq_oracle += n_orb as u64;
                                let top_liq = liq_cands[0];
                                let liq_gas_cost = next_bf.saturating_mul(top_liq.estimated_gas as u128);
                                let liq_sched = adversarial_bidder.builder_bid_schedule(
                                    &competitor_tracker,
                                    &auction,
                                    &BidContext {
                                        block_number: head + 1,
                                        slot_elapsed_ms: now_ms().saturating_sub(head_ts_ms),
                                        pool: top_liq.primary_pool,
                                        kind: OpportunityKind::Liquidation,
                                        gross_profit_wei: top_liq.estimated_gross_weth,
                                        gas_cost_wei: liq_gas_cost,
                                        observed_rival_wei: 0,
                                        min_bid_bps,
                                        max_bid_bps,
                                    },
                                    &builder_kinds[..builder_count],
                                );
                                if liq_sched.max_bid_bps > 0 {
                                    if let Some(liq_exec) = liquidator_addr {
                                        let (env, signer_o) = ptx.inner.clone().into_parts();
                                        let oracle_rec = alloy_consensus::transaction::Recovered::new_unchecked(
                                            env.map_eip4844(alloy_consensus::TxEip4844::from),
                                            signer_o,
                                        );
                                        let oracle_raw = encode_victim_raw(&oracle_rec);
                                        let liq_bid_wei = AuctionModel::bid_wei_for_bps(top_liq.estimated_gross_weth, liq_sched.max_bid_bps);
                                        let liq_net_wei = top_liq.estimated_gross_weth.saturating_sub(liq_gas_cost).saturating_sub(liq_bid_wei);
                                        let orb_max_fee = next_bf.saturating_mul(120) / 100 + priority_fee_wei;
                                        let orb_gas_limit = (top_liq.estimated_gas * 13 / 10).min(MAX_TX_GAS);
                                        let orb_upfront = orb_max_fee.saturating_mul(orb_gas_limit as u128);
                                        if liq_net_wei > 0 && U256::from(orb_upfront) <= live_eth_bal {
                                            let liq_sim = SimVerification {
                                                target_block: head + 1,
                                                sim_ok: true,
                                                net_profit_wei: liq_net_wei.min(i128::MAX as u128) as i128,
                                                gas_used: top_liq.estimated_gas,
                                                bid_wei: liq_bid_wei,
                                                executor_has_profit_guard: true,
                                            };
                                            let liq_intent = BundleIntent {
                                                target_block: head + 1,
                                                current_head: head,
                                                base_fee_wei: next_bf,
                                                max_fee_per_gas_wei: orb_max_fee,
                                                gas_limit: orb_gas_limit,
                                            };
                                            if let Ok(permit) = guard.authorize_send(now_ms() / 1_000, &liq_intent, &liq_sim) {
                                                let repl = make_replacement_uuid(head + 1, OpportunityKind::Liquidation, top_liq.primary_pool, oracle_upd.tx_hash);
                                                if let Ok(diff) = build_differential_bundles(
                                                    &guard, &signer, &liq_sched, head + 1, live_nonce, liq_intent.gas_limit,
                                                    liq_intent.max_fee_per_gas_wei, 0, liq_exec,
                                                    Some((oracle_upd.tx_hash, &oracle_raw)), Some(&repl),
                                                    |bps| top_liq.encode_calldata(U256::from(liq_gas_cost), bps),
                                                ) {
                                                    match rpc.rt.block_on(client.send_differential_bundles(&guard, &permit, &diff.per_builder, &diff.fallback)) {
                                                        Ok(rep) => {
                                                            let bid = count * 1000 + 900 + bundles_sent as u64;
                                                            let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                                                now_ms() / 1_000, bid, head + 1,
                                                                rep.first_bundle_hash().map(str::to_string),
                                                                &[oracle_upd.tx_hash, diff.primary_hash], liq_bid_wei, liq_sim.net_profit_wei,
                                                                rep.accepted() as u8, send_mode == SendMode::Live,
                                                            ));
                                                            tracker.track(permit, PendingBundle {
                                                                bundle_id: bid, target_block: head + 1,
                                                                tx_hashes: [oracle_upd.tx_hash, diff.primary_hash, B256::ZERO, B256::ZERO], tx_count: 2,
                                                                expected_net_profit_wei: liq_sim.net_profit_wei, bid_wei: liq_bid_wei,
                                                                pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                                                                is_mev_share: false,
                                                                primary_pool: top_liq.primary_pool,
                                                                opp_kind: OpportunityKind::Liquidation,
                                                                bid_bps: diff.headline_bid_bps,
                                                                alt_our_hashes: diff.alt_hashes,
                                                                alt_our_count: diff.alt_count,
                                                            });
                                                            bundles_sent += 1;
                                                            eprintln!(
                                                                "liq_oracle blk {head}->{} oracle={:#x} proto={:?} est_gross={:.6} ETH bid=[{}..{}]bps sent={}/{} [{}]",
                                                                head + 1, oracle_upd.tx_hash, top_liq.protocol, top_liq.estimated_gross_weth as f64 / 1e18,
                                                                liq_sched.min_bid_bps, liq_sched.max_bid_bps, rep.accepted(), rep.count, rep.summary()
                                                            );
                                                        }
                                                        Err(e) => {
                                                            guard.finish_bundle(permit);
                                                            eprintln!("liq_oracle blk {head} send failed: {e}");
                                                        }
                                                    }
                                                } else {
                                                    guard.finish_bundle(permit);
                                                }
                                            }
                                        }
                                    } else {
                                        eprintln!(
                                            "liq_oracle_shadow blk {head}->{} oracle={:#x} proto={:?} cands={n_orb} est_gross={:.6} ETH adv_bid=[{}..{}]bps (set --liquidator to submit)",
                                            head + 1, oracle_upd.tx_hash, top_liq.protocol, top_liq.estimated_gross_weth as f64 / 1e18,
                                            liq_sched.min_bid_bps, liq_sched.max_bid_bps
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                let mut filtered = FilteredPending::default();
                pending_filter.filter_prioritized(&pending_batch, next_bf, &mut seen_ring, &known_targets, &mut filtered);
                pending_scanned += filtered.count;

                let sim_cap = filtered.count.min(max_sim_per_slot);
                if sim_cap == 0 {
                    continue;
                }

                if now_ms() >= send_cutoff_ms {
                    break;
                }
                // Batch-prefetch exact block head accounts & storage slots for ALL sim_cap victims in ONE RTT.
                let mut victim_call_objs: Vec<Option<serde_json::Value>> = vec![None; sim_cap];
                {
                    use alloy_consensus::Transaction as _;
                    let mut v_calls = Vec::with_capacity(sim_cap);
                    for fi in 0..sim_cap {
                        let vtx = &pending_batch[filtered.indices[fi]];
                        let from = vtx.inner.signer();
                        let Some(to) = vtx.inner.inner().to() else { continue };
                        let gas = vtx.inner.inner().gas_limit();
                        let val = vtx.inner.inner().value();
                        let input = vtx.inner.inner().input();
                        let call_obj = json!({
                            "from": from,
                            "to": to,
                            "gas": format!("0x{gas:x}"),
                            "value": format!("{val:#x}"),
                            "data": format!("0x{}", alloy_primitives::hex::encode(input)),
                        });
                        victim_call_objs[fi] = Some(call_obj.clone());
                        v_calls.push((call_obj, None));
                    }
                    prefetch_prestate_calls(&rpc, head, &v_calls, None, &mut code_cache, backend.data());
                }

                for fi in 0..sim_cap {
                    if now_ms() >= send_cutoff_ms || ws_ingestor.latest_head() > head {
                        break;
                    }
                    let victim_idx = filtered.indices[fi];
                    let victim_hash = filtered.hashes[fi];
                    let victim_tx_rpc = &pending_batch[victim_idx];

                    let (envelope, v_signer_addr) = victim_tx_rpc.inner.clone().into_parts();
                    let victim_recovered = alloy_consensus::transaction::Recovered::new_unchecked(
                        envelope.map_eip4844(alloy_consensus::TxEip4844::from),
                        v_signer_addr,
                    );

                    // Runs locally in ~1-2ms against the prefetched BlockchainDb.
                    let sim_result = simulate_victim_on_evm2(
                        &backend, head_env.spec_id, next_env, &fc, &victim_recovered,
                    );
                    let Some((victim_logs, post_victim_cache)) = sim_result else {
                        continue;
                    };

                    victim_graph.clone_from(&graph);
                    let mut victim_upd = UpdateResult::default();
                    updater.apply_logs_into(&mut victim_graph, &victim_logs, &mut victim_upd);
                    if victim_upd.count == 0 {
                        continue;
                    }

                    discovery::refresh_out_of_window_cl_ticks(&rpc, head, &mut victim_graph, victim_upd.touched_pools());
                    strategy::refresh_pool_edges(&mut victim_graph, &math, victim_upd.touched_pools());
                    let mut victim_ctx = PlanContext {
                        block_number: head + 1,
                        base_fee_wei: next_bf,
                        priority_fee_wei: 0,
                        max_flash_weth: U256::from(5_000u128) * U256::from(10u128.pow(18)),
                        ..PlanContext::default()
                    };
                    victim_upd.fill_context(&mut victim_ctx);
                    let victim_po = strategy::plan(&victim_graph, &victim_ctx, &params, &hybrid, &mut arena);

                    if victim_po.route_count == 0 {
                        continue;
                    }

                    // Require the backrun route to actually touch at least one pool modified by this victim
                    // so stale TOB routes are never re-submitted as fake backruns on unrelated victims.
                    let mut v_route_choices: Vec<mevbot::types::PlannedRoute> = Vec::with_capacity(3);
                    for ri in 0..victim_po.route_count.min(MAX_CALLS_PER_PLAN) {
                        let r = victim_po.routes[ri];
                        if r.step_count == 0 || r.step_count > LIVE_MAX_ROUTE_STEPS {
                            continue;
                        }
                        if !route_touches_victim_pool(&r, &victim_graph, victim_upd.touched_pools()) {
                            continue;
                        }
                        v_route_choices.push(r);
                        if v_route_choices.len() >= 3 {
                            break;
                        }
                    }
                    if v_route_choices.is_empty() {
                        continue;
                    }

                    victim_hits += 1;

                    let exec_spec = match executor_addr {
                        Some(addr) => Executor::Deployed(addr),
                        None => Executor::Initcode(initcode.clone()),
                    };
                    let mut verified_backrun = None;
                    let mut last_skip_stage: &'static str = "pre_bid";

                    for mut best_v_route in v_route_choices {
                        if now_ms() >= send_cutoff_ms {
                            break;
                        }
                        let est_v_gross = u128::try_from(best_v_route.expected_gross_profit).unwrap_or(0);
                        let est_v_gas = next_bf.saturating_mul(best_v_route.estimated_gas.max(120_000) as u128);
                        let mut est_v_bid = auction.optimal_backrun_bid_bps(est_v_gross, est_v_gas, 0, min_bid_bps, max_bid_bps);
                        if est_v_bid == mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                            // If planner gross exceeds estimated gas by >5%, probe with min_bid_bps so EVM2
                            // measures true gas and gross before discarding a marginal backrun.
                            if est_v_gross > est_v_gas.saturating_mul(105) / 100 {
                                est_v_bid = min_bid_bps;
                            } else {
                                last_skip_stage = "pre_bid";
                                continue;
                            }
                        }
                        best_v_route.bid_bps = est_v_bid;
                        best_v_route.min_profit = U256::from(est_v_gas);

                        let v_cands = build_live_candidates(best_v_route, U256::from(est_v_gas));
                        // Prefetch [victim, arb_cand_i] bundle prestates via debug_traceCallMany (+ WETH.balanceOf) in one RTT.
                        if let Some(exec_addr) = executor_addr {
                            let trace_gp = next_bf.max(head_bf).saturating_add(1);
                            let mut bal_cd = vec![0x70, 0xa0, 0x82, 0x31];
                            bal_cd.extend_from_slice(&[0u8; 12]);
                            bal_cd.extend_from_slice(signer_addr.as_ref());
                            let searcher_ov = json!({
                                format!("{signer_addr:#x}"): { "balance": format!("0x{SEARCHER_BALANCE:x}") }
                            });
                            let arb_calls: Vec<serde_json::Value> = v_cands
                                .iter()
                                .map(|c| {
                                    let probe_cd = encode_execute_and_bid(c);
                                    json!({
                                        "from": signer_addr,
                                        "to": exec_addr,
                                        "gas": format!("0x{MAX_TX_GAS:x}"),
                                        "gasPrice": format!("0x{trace_gp:x}"),
                                        "data": format!("0x{}", alloy_primitives::hex::encode(&probe_cd)),
                                    })
                                })
                                .collect();
                            let extra_calls = vec![(
                                json!({
                                    "from": signer_addr,
                                    "to": addrs::WETH,
                                    "data": format!("0x{}", alloy_primitives::hex::encode(&bal_cd)),
                                }),
                                None,
                            )];
                            if let Some(ref v_call_obj) = victim_call_objs[fi] {
                                let _ = mevbot::fork::prestate::prefetch_prestate_bundle(
                                    &rpc,
                                    head,
                                    v_call_obj,
                                    &arb_calls,
                                    Some(&searcher_ov),
                                    &extra_calls,
                                    Some(signer_addr),
                                    &mut code_cache,
                                    backend.data(),
                                );
                            } else {
                                let mut pref_calls: Vec<(serde_json::Value, Option<serde_json::Value>)> =
                                    arb_calls.into_iter().map(|c| (c, Some(searcher_ov.clone()))).collect();
                                pref_calls.extend(extra_calls);
                                prefetch_prestate_calls(&rpc, head, &pref_calls, Some(signer_addr), &mut code_cache, backend.data());
                            }
                        }

                        let victim_verifier = match BundleVerifier::new_with_caller(
                            &backend, head_env.spec_id, next_env, &post_victim_cache,
                            exec_spec.clone(), U256::ZERO, addrs::WETH, next_bf.saturating_add(1), signer_addr,
                        ) {
                            Ok(v) => v,
                            Err(_) => {
                                last_skip_stage = "verifier_init";
                                continue;
                            }
                        };
                        // NEVER poison phantom_tob on a failed backrun route (victim-specific state differs from TOB).
                        let Some((mut v_route, v_vr)) = verify_live_candidates(&victim_verifier, &v_cands, send_cutoff_ms) else {
                            last_skip_stage = "verify_fail";
                            continue;
                        };

                        // Size bid from EVM-verified actual gross profit using adversarial competitor prediction.
                        let v_gas_cost = next_bf.saturating_mul(v_vr.gas_used as u128);
                        let v_actual_gross = (v_vr.profit_wei.max(0) as u128)
                            .saturating_add(u128::try_from(v_vr.coinbase_wei).unwrap_or(0))
                            .saturating_add(v_gas_cost);
                        let v_primary_pool = primary_pool_of_route(&v_route);
                        let v_adv_sched = if adversarial_enabled {
                            Some(adversarial_bidder.builder_bid_schedule(
                                &competitor_tracker,
                                &auction,
                                &BidContext {
                                    block_number: head + 1,
                                    slot_elapsed_ms: now_ms().saturating_sub(head_ts_ms),
                                    pool: v_primary_pool,
                                    kind: OpportunityKind::MempoolBackrun,
                                    gross_profit_wei: v_actual_gross,
                                    gas_cost_wei: v_gas_cost,
                                    observed_rival_wei: 0,
                                    min_bid_bps,
                                    max_bid_bps,
                                },
                                &builder_kinds[..builder_count],
                            ))
                        } else {
                            None
                        };
                        let v_bid_bps = match v_adv_sched {
                            Some(ref s) if s.max_bid_bps > 0 => s.max_bid_bps,
                            Some(_) => mevbot::landing::auction::NO_PROFITABLE_BID_BPS,
                            None => auction.optimal_backrun_bid_bps(v_actual_gross, v_gas_cost, 0, min_bid_bps, max_bid_bps),
                        };
                        if v_bid_bps == mevbot::landing::auction::NO_PROFITABLE_BID_BPS {
                            last_skip_stage = "bid_unprofitable";
                            continue;
                        }
                        let (v_calldata, v_re) = if v_bid_bps == v_route.bid_bps {
                            (encode_execute_and_bid(&v_route), v_vr)
                        } else {
                            v_route.bid_bps = v_bid_bps;
                            v_route.min_profit = U256::from(v_gas_cost);
                            let cd = encode_execute_and_bid(&v_route);
                            let gl = (v_vr.gas_used * 13 / 10).min(MAX_TX_GAS);
                            let rv = victim_verifier.verify(&[CandidateTx { calldata: cd.clone(), gas_limit: gl }]);
                            (cd, rv)
                        };
                        if !v_re.status || v_re.profit_wei <= 0 {
                            last_skip_stage = "rebid_fail";
                            continue;
                        }
                        let v_verifier_exec = victim_verifier.executor();
                        verified_backrun = Some((v_route, v_calldata, v_re, v_gas_cost, v_bid_bps, v_primary_pool, v_adv_sched, v_verifier_exec));
                        break;
                    }
                    let Some((v_route, v_calldata, v_re, v_gas_cost, v_bid_bps, v_primary_pool, v_adv_sched, v_verifier_exec)) = verified_backrun else {
                        eprintln!("backrun_skip blk {head} victim={victim_hash:#x} stage={last_skip_stage}");
                        continue;
                    };

                    // Verify head hasn't advanced before committing a live submission.
                    let t_now_ms = now_ms();
                    if ws_ingestor.latest_head() > head
                        || (!ws_ingestor.is_healthy(t_now_ms, 15_000) && rpc.head().unwrap_or(head) != head)
                    {
                        break;
                    }
                    let max_ahead = mevbot::landing::safety::MAX_TARGET_BLOCKS_AHEAD;
                    let candidate_targets: &[u64] = if t_now_ms < send_cutoff_ms {
                        &[head + 1, head + 2, head + 3]
                    } else if t_now_ms < next_block_ts_ms.saturating_add(500) {
                        &[head + 2, head + 3]
                    } else {
                        continue;
                    };
                    let targets: Vec<u64> = candidate_targets
                        .iter()
                        .copied()
                        .filter(|&blk| blk <= head.saturating_add(max_ahead))
                        .collect();
                    if targets.is_empty() {
                        continue;
                    }

                    // 1.45x next_bf covers up to three consecutive +12.5% base fee increases for multi-block inclusion.
                    let v_max_fee = next_bf.saturating_mul(145) / 100;
                    let v_gas_limit = v_re.gas_used * 12 / 10;
                    let v_bid_wei = u128::try_from(v_re.coinbase_wei).unwrap_or(u128::MAX);
                    let target_raw = encode_victim_raw(&victim_recovered);
                    let v_exec_to = executor_addr.unwrap_or(v_verifier_exec);
                    let mut prepared = Vec::with_capacity(targets.len());

                    for &tgt_blk in &targets {
                        let v_ts = now_ms() / 1_000;
                        let v_sim = SimVerification {
                            target_block: tgt_blk, sim_ok: v_re.status, net_profit_wei: v_re.profit_wei,
                            gas_used: v_re.gas_used, bid_wei: v_bid_wei,
                            executor_has_profit_guard: true,
                        };
                        let v_intent = BundleIntent {
                            target_block: tgt_blk, current_head: head, base_fee_wei: next_bf,
                            max_fee_per_gas_wei: v_max_fee, gas_limit: v_gas_limit,
                        };
                        match guard.authorize_send(v_ts, &v_intent, &v_sim) {
                            Ok(permit) => {
                                let repl_uuid = make_replacement_uuid(tgt_blk, OpportunityKind::MempoolBackrun, v_primary_pool, victim_hash);
                                if let Some(ref sched) = v_adv_sched {
                                    let diff = build_differential_bundles(
                                        &guard, &signer, sched, tgt_blk, live_nonce, v_gas_limit,
                                        v_max_fee, 0, v_exec_to,
                                        Some((victim_hash, &target_raw)), Some(&repl_uuid),
                                        |tier_bps| {
                                            let mut r = v_route;
                                            // Leave >=15% gas cushion above v_gas_cost so mid-block pool drift or +12.5% basefee
                                            // bump does not trip FlashArb InsufficientProfit when landing at tx[15..60].
                                            let v_gross_total = (v_re.profit_wei.max(0) as u128)
                                                .saturating_add(v_bid_wei)
                                                .saturating_add(v_gas_cost);
                                            let cushioned_gas = v_gas_cost.saturating_mul(115) / 100;
                                            let safe_cap_bps = if v_gross_total > cushioned_gas {
                                                ((v_gross_total - cushioned_gas).saturating_mul(10_000) / v_gross_total).min(max_bid_bps as u128) as u16
                                            } else {
                                                tier_bps
                                            };
                                            r.bid_bps = tier_bps.min(safe_cap_bps).max(1);
                                            r.min_profit = U256::from(v_gas_cost);
                                            encode_execute_and_bid(&r)
                                        },
                                    )?;
                                    prepared.push((tgt_blk, permit, diff.per_builder, diff.fallback, v_sim, diff.primary_hash, diff.alt_hashes, diff.alt_count));
                                } else {
                                    let our_tx = sign_eip1559(&guard, &signer, &TxParams {
                                        chain_id: 1, nonce: live_nonce, gas_limit: v_gas_limit,
                                        max_fee_per_gas: v_max_fee,
                                        max_priority_fee_per_gas: 0,
                                        to: v_exec_to,
                                        value: U256::ZERO, input: v_calldata.clone(),
                                    }).map_err(|e| format!("sign: {e}"))?;
                                    let mut req = BundleRequest::new(tgt_blk);
                                    req.push_raw(victim_hash, &target_raw).map_err(|e| format!("push_raw: {e}"))?;
                                    req.push(&our_tx).map_err(|e| format!("push arb: {e}"))?;
                                    assert_eq!(req.len(), 2, "backrun bundle must be exactly 2 txs");
                                    assert_ne!(req.txs().first(), req.txs().last(), "txs must differ");
                                    prepared.push((tgt_blk, permit, Vec::new(), req, v_sim, our_tx.hash, [B256::ZERO; 3], 0u8));
                                }
                            }
                            Err(denial) => {
                                eprintln!("mempool blk {head}->{tgt_blk} denied: {}", denial.code());
                            }
                        }
                    }

                    if !prepared.is_empty() {
                        let v_spread_tag = if let Some(ref s) = v_adv_sched {
                            let pred0 = s.entries().first().map(|e| (e.predicted_rival_bps, e.epsilon_bps)).unwrap_or((0, 0));
                            format!("diff=[{}..{}]bps pred={}bps+{}eps", s.min_bid_bps, s.max_bid_bps, pred0.0, pred0.1)
                        } else {
                            format!("{v_bid_bps}bps")
                        };
                        // Send all target blocks concurrently in one parallel async fanout.
                        let send_results = rpc.rt.block_on(futures_util::future::join_all(
                            prepared.iter().map(|(_, permit, per_b, fallback, _, _, _, _)| {
                                client.send_differential_bundles(&guard, permit, per_b, fallback)
                            }),
                        ));
                        let sent_ms = now_ms();
                        for ((tgt_blk, permit, _pb, _fb, v_sim, our_hash, alt_hashes, alt_count), res) in
                            prepared.into_iter().zip(send_results)
                        {
                            match res {
                                Ok(report) => {
                                    let bundle_id = count * 1000 + bundles_sent as u64;
                                    let _ = ledger.append(&LedgerRecord::bundle_submitted(
                                        sent_ms / 1_000, bundle_id, tgt_blk,
                                        report.first_bundle_hash().map(str::to_string),
                                        &[victim_hash, our_hash], v_sim.bid_wei, v_re.profit_wei,
                                        report.accepted() as u8, send_mode == SendMode::Live,
                                    ));
                                    let pending_bundle = PendingBundle {
                                        bundle_id, target_block: tgt_blk,
                                        tx_hashes: [victim_hash, our_hash, B256::ZERO, B256::ZERO], tx_count: 2,
                                        expected_net_profit_wei: v_re.profit_wei, bid_wei: v_sim.bid_wei,
                                        pre_eth_balance: live_eth_bal.saturating_to::<u128>(), pre_weth_balance: 0,
                                        is_mev_share: false,
                                        primary_pool: v_primary_pool,
                                        opp_kind: OpportunityKind::MempoolBackrun,
                                        bid_bps: v_bid_bps,
                                        alt_our_hashes: alt_hashes,
                                        alt_our_count: alt_count,
                                    };
                                    tracker.track(permit, pending_bundle);
                                    bundles_sent += 1;
                                    eprintln!(
                                        "backrun blk {head}->{tgt_blk} target={:#x} profit {:.6} ETH, bid {v_spread_tag} ({:.6} ETH), slot=+{}ms, sent={}/{} [{}]",
                                        victim_hash, v_re.profit_wei as f64 / 1e18, v_sim.bid_wei as f64 / 1e18,
                                        sent_ms.saturating_sub(head_ts_ms), report.accepted(), report.count, report.summary()
                                    );
                                }
                                Err(e) => {
                                    guard.finish_bundle(permit);
                                    eprintln!("mempool blk {head}->{tgt_blk} send failed: {e}");
                                }
                            }
                        }
                    }
                }
            }
        }

        // Per-block telemetry
        let ws_st = ws_ingestor.stats();
        let ms_telemetry = if let Some(ms) = mev_share_stream.as_ref() {
            let st = ms.stats();
            format!(
                " mev_share=(conn={},hints={},hits={}/{},sent={}/{})",
                st.connected, st.hints_received, st.full_log_hits, st.redacted_swap_hits, st.bundles_accepted, st.bundles_sent
            )
        } else {
            String::new()
        };
        eprintln!(
            "live blk {head}: sync={sync_ms}ms, tob_ms={tob_ms}ms, tob_routes={tob_routes} tob_active={tob_active}, pending_scanned={pending_scanned}, target_hits={victim_hits}, bundles_sent={}, rivals=(obs={},pools={},r={}), liq=(or={},tob={},orb={}), ws={}/{}(heads={},tx={},dedup={}){ms_telemetry}, slot=+{}ms",
            tob_sent + bundles_sent + mev_share_slot_sent,
            competitor_tracker.total_observations(), competitor_tracker.tracked_pools(), competitor_tracker.tracked_rivals(),
            total_oracle_txs, total_liq_tob, total_liq_oracle,
            ws_st.connected_nodes, ws_st.endpoints, ws_st.heads_received, ws_st.pending_received, ws_st.pending_deduped, now_ms().saturating_sub(head_ts_ms)
        );

        // Non-blocking background re-hydration: spawns at most one thread and swaps atomically
        // at the top of the next block (<5ms stall instead of 23-44s inline stall).
        if rehydrate_blocks > 0 && count % rehydrate_blocks == 0 {
            spawn_bg_rehydrate(
                rpc_urls_str.clone(),
                head,
                std::sync::Arc::clone(&rehydrate_in_flight),
                std::sync::Arc::clone(&rehydrate_ready),
            );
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
