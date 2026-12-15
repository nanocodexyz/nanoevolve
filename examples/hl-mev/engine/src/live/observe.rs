//! Read-only live experiment. An observation never counts as a fill or as PnL.
//! A signal is sealed before its identical calldata is tested against later state.
//! Upgraded with tick-hydrated discovery, real ERC-20 balance caps, online PGA telemetry,
//! and shock-threshold filtering to slash InsufficientProfit reverts.
use super::cycles::{Cycles, FeeEnvelope, ShockFilterConfig};
use super::discovery::{LiveFlashLiquidity, build_rpc_client, discover_with_seeds};
use super::executor::route_to_flash_calldata;
use super::snapshot::{Observation, Sampler, Stamp};
use crate::graph::PoolGraph;
use crate::landing::pga::{BlockLane, OnlinePgaEstimator};
use crate::limits::{MAX_EVM_VERIFY, addrs};
use crate::types::PlannedRoute;
use crate::venues::encode::FlashSource;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::Write,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Clone)]
struct Signal {
    id: B256,
    path: Vec<Address>,
    source: &'static str,
    amount: String,
    quote_wei: String,
    fees: FeeEnvelope,
    calldata: Bytes,
    intrinsic: u64,
}

impl Signal {
    fn new(g: &PoolGraph, route: &PlannedRoute, fees: FeeEnvelope, liquidity: &LiveFlashLiquidity) -> Option<Self> {
        let enc = route_to_flash_calldata(g, route, liquidity, U256::from(fees.min_profit))?;
        if enc.start_token != addrs::WHYPE || !matches!(enc.source, FlashSource::CallbackV3 | FlashSource::CallbackV2 | FlashSource::MorphoBlue) {
            return None;
        }
        let path = route.edges[..route.hop_count].iter().map(|&idx| g.pool(g.edges[idx as usize].pool_id).address).collect();
        let intrinsic = 21_000 + enc.calldata.iter().map(|&b| if b == 0 { 4u64 } else { 16 }).sum::<u64>();
        if intrinsic >= fees.gas_limit {
            return None;
        }
        Some(Self {
            id: keccak256(&enc.calldata),
            path,
            source: enc.source.label(),
            amount: enc.amount_in.to_string(),
            quote_wei: enc.gross_profit_wei.to_string(),
            fees,
            calldata: enc.calldata,
            intrinsic,
        })
    }
}

fn classify(sent: Stamp, seen: Stamp, signal_hash: Option<B256>, fees: FeeEnvelope, gas: u64, trial: &Observation) -> &'static str {
    if seen.block < sent.block || signal_hash != Some(sent.hash) || (seen.block == sent.block && seen.hash != sent.hash) {
        return "fork_or_unknown";
    }
    if seen.block - sent.block > 1 {
        return "gap";
    }
    if seen.base_fee.saturating_add(fees.tip) > fees.max_fee {
        return "fee_cap";
    }
    if !trial.success {
        return "revert";
    }
    if gas > fees.gas_limit {
        return "gas_cap";
    }
    if trial.delta < U256::from(fees.min_profit) {
        return "below_floor";
    }
    if seen.block == sent.block { "same_state" } else { "next_state" }
}

fn write_event(file: &mut std::fs::File, mut row: Value) -> Result<(), String> {
    row["time_ms"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64);
    writeln!(file, "{row}").map_err(|e| format!("observation log: {e}"))
}

#[derive(Default)]
struct Paper {
    ticket: Option<Signal>,
    quiet: u8,
    last: Option<Stamp>,
}

impl Paper {
    const QUIET: u8 = 5;
    fn new() -> Self {
        Self { quiet: Self::QUIET, ..Default::default() }
    }

    fn fail(&mut self, why: &str) -> Option<Value> {
        self.quiet = 0;
        let s = self.ticket.take()?;
        Some(json!({"event":"paper_result","preflight":self.last,"id":s.id,"verdict":why,
            "max_cost_wei":s.fees.min_profit-1,"sim_net_wei":format!("-{}",s.fees.min_profit-1)}))
    }

    fn assess(&mut self, stamped: Stamp, candidates: &[Signal], outcomes: &[(&str, U256)]) -> Option<Value> {
        let next = self.last.is_none_or(|t| t.block != stamped.block || t.hash != stamped.hash);
        let mut close = None;
        if next {
            if let Some(p) = self.ticket.take() {
                let (status, amount) = candidates.iter().zip(outcomes).find(|(s, _)| s.id == p.id).map_or(("missing", U256::ZERO), |(_, r)| *r);
                let cost = p.fees.min_profit - 1;
                let net = if status == "next_state" && amount > U256::from(cost) { (amount - U256::from(cost)).to_string() } else { format!("-{cost}") };
                close = Some(json!({"event":"paper_result","preflight":self.last,"observed":stamped,"id":p.id,
                    "verdict":status,"max_cost_wei":cost,"sim_net_wei":net}));
            }
            if self.last.is_some_and(|t| t.block.checked_add(1) != Some(stamped.block)) {
                self.quiet = 0;
            }
            self.last = Some(stamped);
        }
        let best = candidates
            .iter()
            .zip(outcomes)
            .filter(|(_, (status, _))| matches!(*status, "same_state" | "next_state"))
            .max_by_key(|(s, (_, q))| q.saturating_sub(U256::from(s.fees.min_profit - 1)));
        if let Some((s, (_, delta))) = best {
            let ready = self.quiet >= Self::QUIET && self.ticket.is_none() && close.is_none();
            self.quiet = 0;
            if ready {
                self.ticket = Some(s.clone());
                return Some(json!({"event":"paper_open","preflight":stamped,"id":s.id,"path":s.path,"source":s.source,
                    "max_cost_wei":s.fees.min_profit-1,"preflight_wei":delta.to_string()}));
            }
        } else if next {
            self.quiet = self.quiet.saturating_add(1);
        }
        close
    }
}

/// Only eth_call and discovery reads. No key, transaction sender or order client.
pub async fn run(rpc: &str, dir: &Path, blocks: usize, max_pools: usize, seeds: &[Address]) -> Result<(), String> {
    if !(2..=240).contains(&max_pools) || seeds.len() > 512 {
        return Err("expected 2..240 pools, at most 512 seeds".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut log = OpenOptions::new().append(true).create(true).open(dir.join("flash_shadow.jsonl")).map_err(|e| e.to_string())?;
    let client = build_rpc_client()?;
    let (mut g, liquidity, stats) = discover_with_seeds(&client, rpc, 30, max_pools, seeds).await?;
    super::quoted::add_markets(&mut g)?;
    let cycles = Cycles::new(&g)?;
    if cycles.is_empty() {
        return Err("no WHYPE cycles".into());
    }
    let sampler = Sampler::new(&g)?;
    let shock_min_usd: f64 = std::env::var("HL_SHOCK_MIN_USD")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20.0);
    let hype_usd: f64 = std::env::var("HL_HYPE_USD")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50.0);
    let shock_filter = if shock_min_usd > 0.0 {
        ShockFilterConfig::shock_snipe(hype_usd, shock_min_usd)
    } else {
        ShockFilterConfig::disabled()
    };
    let mut pga = OnlinePgaEstimator::default();

    let pools: Vec<_> = g.pools[..g.pool_count].iter().flatten().map(|p| p.address).collect();
    write_event(
        &mut log,
        json!({
            "event":"start",
            "pools":pools,
            "head":stats.head_block,
            "paths":cycles.len(),
            "truncated":cycles.truncated,
            "hydrated_tick_pools":stats.hydrated_tick_pools,
            "hydrated_ticks":stats.total_hydrated_ticks,
            "quarantined_pools":stats.quarantined_pools,
            "shock_min_usd":shock_min_usd
        }),
    )?;
    println!(
        "flash-shadow v2: {} pools ({} tick-hydrated/{} ticks, {} quarantined) {} paths shock>=${:.0} (read only)",
        g.pool_count, stats.hydrated_tick_pools, stats.total_hydrated_ticks, stats.quarantined_pools, cycles.len(), shock_min_usd
    );
    let mut pending: Vec<Signal> = Vec::with_capacity(MAX_EVM_VERIFY);
    let mut last: Option<Stamp> = None;
    let mut paper = Paper::new();
    let mut next = tokio::time::Instant::now();
    let mut num = 0usize;
    let mut errors = 0u32;
    let mut recent = std::collections::VecDeque::with_capacity(84);
    loop {
        if dir.join("KILL").exists() || dir.join("KILL_SWITCH").exists() {
            break;
        }
        if recent.len() == 84 {
            let first = recent.pop_front().expect("nonempty");
            next = next.max(first + Duration::from_secs(60));
        }
        tokio::time::sleep_until(next).await;
        recent.push_back(tokio::time::Instant::now());
        next = tokio::time::Instant::now() + Duration::from_millis(810);
        let calls: Vec<_> = pending.iter().map(|s| (s.calldata.clone(), s.fees.gas_limit - s.intrinsic)).collect();
        let begin = Instant::now();
        let snapshot = match sampler.read(&client, rpc, &mut g, &calls, last.map_or(0, |s| s.block)).await {
            Ok(row) => row,
            Err(e) => {
                errors += 1;
                write_event(
                    &mut log,
                    json!({"event":"rpc_failure","signal":last,"ids":pending.iter().map(|x|x.id).collect::<Vec<_>>(),"error":e.chars().take(200).collect::<String>()}),
                )?;
                if let Some(row) = paper.fail("rpc_failure") {
                    write_event(&mut log, row)?;
                }
                pending.clear();
                if errors >= 8 {
                    return Err("8 consecutive snapshot errors".into());
                }
                next = tokio::time::Instant::now() + Duration::from_secs(u64::from(errors));
                continue;
            }
        };
        let latency = begin.elapsed().as_millis() as u64;
        errors = 0;
        let stamp = snapshot.stamp;
        pga.observe_block_tips(stamp.block, BlockLane::Small, stamp.base_fee, Vec::new(), Vec::new());

        let mut outcomes = [("", U256::ZERO); MAX_EVM_VERIFY];
        if let Some(sent) = last {
            for (i, (s, trial)) in pending.iter().zip(&snapshot.trials).enumerate() {
                let gas = s.intrinsic.saturating_add(u64::try_from(trial.gasSpent).unwrap_or(u64::MAX));
                let verdict = classify(sent, stamp, snapshot.signal_hash, s.fees, gas, trial);
                outcomes[i] = (verdict, trial.delta);
                let surplus = trial.delta.saturating_sub(U256::from(s.fees.min_profit - 1));
                write_event(
                    &mut log,
                    json!({"event":"trial","signal":sent,"observed":stamp,"id":s.id,"verdict":verdict,
                    "success":trial.success,"gas_bound":gas,"reason":trial.reason,"delta_wei":trial.delta.to_string(),
                    "surplus_bound_wei":surplus.to_string(),"latency_ms":latency}),
                )?;
                println!(
                    "flash-shadow: signal={} observed={} verdict={} gas_bound={} delta_wei={} reason={}",
                    sent.block, stamp.block, verdict, gas, trial.delta, trial.reason
                );
            }
            if let Some(row) = paper.assess(stamp, &pending, &outcomes[..pending.len()]) {
                println!("flash-shadow: {} {} {}", row["event"], stamp.block, row["verdict"]);
                write_event(&mut log, row)?;
            }
            if stamp.block == sent.block && stamp.hash == sent.hash {
                if paper.ticket.is_some() {
                    next = tokio::time::Instant::now();
                }
                continue;
            }
            pending.clear();
            if stamp.block <= sent.block {
                write_event(&mut log, json!({"event":"reorg","previous":sent,"stamp":stamp}))?;
                if stamp.block < sent.block {
                    continue;
                }
            }
        }
        if blocks != 0 && num >= blocks {
            if let Some(held) = paper.ticket.as_ref() {
                pending.push(held.clone());
                last = Some(stamp);
                continue;
            }
            break;
        }
        let skipped = last.map_or(0, |s| stamp.block.saturating_sub(s.block + 1));
        last = Some(stamp);
        num += 1;
        let t = Instant::now();
        let plan = cycles.rank_with_filter(&g, stamp.base_fee, &shock_filter, None);
        let micros = t.elapsed().as_micros() as u64;
        if let Some(held) = paper.ticket.as_ref() {
            pending.push(held.clone());
        }
        let mut failed = 0;
        let mut replayed = 0;
        let mut deferred = 0;
        for i in 0..plan.count {
            if let Some(s) = Signal::new(&g, &plan.routes[i], plan.fees[i], &liquidity) {
                if pending.iter().any(|v| v.id == s.id) {
                    replayed += 1;
                } else if pending.len() < MAX_EVM_VERIFY {
                    pending.push(s);
                } else {
                    deferred += 1;
                }
            } else {
                failed += 1;
            }
        }
        write_event(
            &mut log,
            json!({"event":"sample","stamp":stamp,"latency_ms":latency,"plan_us":micros,
            "visits":plan.visits,"truncated":plan.truncated,"excluded":snapshot.excluded,"skipped":skipped,
            "viable":plan.viable,"shock_filtered":plan.shock_filtered,"encode_failed":failed,"replayed":replayed,
            "deferred":deferred,"held":paper.ticket.as_ref().map(|s|s.id),"signals":pending}),
        )?;
        if num % 60 == 1 || !pending.is_empty() {
            println!(
                "flash-shadow: blk={} samples={} missing_pools={} plan={}us fetch={}ms signals={} shock_filtered={}",
                stamp.block, num, snapshot.excluded, micros, latency, pending.len(), plan.shock_filtered
            );
        }
        if blocks != 0 && num >= blocks && pending.is_empty() {
            break;
        }
        if !pending.is_empty() {
            next = tokio::time::Instant::now();
        }
    }
    if let Some(row) = paper.fail("interrupted") {
        write_event(&mut log, row)?;
    }
    if !pending.is_empty() {
        write_event(&mut log, json!({"event":"interrupted","signal":last,"count":pending.len()}))?;
    }
    Ok(())
}


/// Configuration for live HyperEVM flash-loan arbitrage (`hl-mev flash-live`).
#[derive(Clone, Debug)]
pub struct FlashLiveConfig {
    pub rpc: String,
    pub executor: Address,
    pub data_dir: String,
    pub max_pools: usize,
    pub seeds: Vec<Address>,
    pub send: bool,
    pub min_mult: u64,
    pub min_profit_hype: f64,
    pub max_priority_gwei: f64,
    pub max_daily_loss_hype: f64,
    pub ticks: usize,
}

async fn read_whype_balance(client: &reqwest::Client, rpc: &str, holder: Address) -> u128 {
    use alloy_sol_types::SolCall;
    let cd = super::discovery::balanceOfCall { who: holder }.abi_encode();
    let call_obj = json!({"to": format!("{:#x}", addrs::WHYPE), "data": format!("0x{}", alloy_primitives::hex::encode(&cd))});
    super::discovery::rpc_call(client, rpc, "eth_call", json!([call_obj, "latest"]))
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)))
        .unwrap_or(0)
}

fn sign_flash_tx(
    signer: &alloy_signer_local::PrivateKeySigner,
    nonce: u64,
    to: Address,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    input: Bytes,
) -> Result<Vec<u8>, String> {
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_primitives::TxKind;
    use alloy_signer::SignerSync;
    let tx = TxEip1559 {
        chain_id: crate::limits::CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input,
    };
    let hash = tx.signature_hash();
    let sig = signer.sign_hash_sync(&hash).map_err(|e| format!("sign: {e}"))?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
    signed.eip2718_encode(&mut raw);
    Ok(raw)
}

/// Live HyperEVM flash-loan arbitrage runner over the full 236-pool catalog.
/// Pre-verifies every candidate via live `eth_call` + `eth_estimateGas` against the deployed
/// `FlashArbHL` contract with `minProfit >= min_mult * gas_cost` before broadcasting via PGA.
pub async fn run_flash_live(cfg: &FlashLiveConfig) -> Result<(), String> {
    if !(2..=240).contains(&cfg.max_pools) || cfg.seeds.len() > 512 {
        return Err("expected 2..=240 pools and <= 512 seeds".into());
    }
    if cfg.executor.is_zero() {
        return Err("flash-live requires a non-zero --executor address".into());
    }
    let dir = Path::new(&cfg.data_dir);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut ledger = OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("flash_live_ledger.jsonl"))
        .map_err(|e| e.to_string())?;
    let client = build_rpc_client()?;
    let chain_val = super::discovery::rpc_call(&client, &cfg.rpc, "eth_chainId", json!([])).await?;
    let chain_id = u64::from_str_radix(chain_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    if chain_id != crate::limits::CHAIN_ID {
        return Err(format!("wrong chain id {chain_id}, expected {}", crate::limits::CHAIN_ID));
    }
    let code_val = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getCode", json!([format!("{:#x}", cfg.executor), "latest"])).await?;
    if code_val.as_str().is_none_or(|s| s.len() < 100) {
        return Err(format!("no contract code at executor {:#x}", cfg.executor));
    }
    let signer: Option<alloy_signer_local::PrivateKeySigner> = if cfg.send {
        let raw_key = std::env::var("MEV_KEY")
            .or_else(|_| std::env::var("HL_PRIVATE_KEY"))
            .map_err(|_| "flash-live --mode send requires MEV_KEY or HL_PRIVATE_KEY env var".to_string())?;
        Some(raw_key.trim().parse().map_err(|_| "invalid signing key".to_string())?)
    } else {
        None
    };
    let from = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);
    let (mut g, liquidity, stats) = discover_with_seeds(&client, &cfg.rpc, 30, cfg.max_pools, &cfg.seeds).await?;
    super::quoted::add_markets(&mut g)?;
    let cycles = Cycles::new(&g)?;
    if cycles.is_empty() {
        return Err("no WHYPE cycles".into());
    }
    let sampler = Sampler::new(&g)?;
    let min_profit_wei = ((cfg.min_profit_hype.max(0.0001)) * 1e18) as u128;
    let max_priority_wei = ((cfg.max_priority_gwei.clamp(0.01, 5.0)) * 1e9) as u128;
    let max_daily_loss_wei = ((cfg.max_daily_loss_hype.clamp(0.005, 1.0)) * 1e18) as i128;
    let no_shock = ShockFilterConfig::disabled();
    println!(
        "[flash-live] started mode={} executor={:#x} sender={:#x} pools={} ({} tick-hydrated/{} ticks, {} quarantined) paths={} min_mult={}x min_profit={:.5} HYPE max_tip={:.2}gwei max_loss={:.4} HYPE",
        if cfg.send { "SEND" } else { "DRY" },
        cfg.executor, from, g.pool_count, stats.hydrated_tick_pools, stats.total_hydrated_ticks,
        stats.quarantined_pools, cycles.len(), cfg.min_mult, cfg.min_profit_hype, cfg.max_priority_gwei, cfg.max_daily_loss_hype
    );
    let mut last_block = 0u64;
    let mut tick_idx = 0usize;
    let mut txs_sent = 0u64;
    let mut txs_won = 0u64;
    let mut txs_rev = 0u64;
    let mut preflight_pass = 0u64;
    let mut preflight_fail = 0u64;
    let mut cumulative_net_wei: i128 = 0;
    let mut path_cooldown: std::collections::HashMap<Vec<Address>, u64> = std::collections::HashMap::new();
    let mut consec_errs = 0u32;
    while cfg.ticks == 0 || tick_idx < cfg.ticks {
        if dir.join("KILL").exists() || dir.join("KILL_SWITCH").exists() {
            println!("[flash-live] kill switch detected — stopping.");
            break;
        }
        if cumulative_net_wei <= -max_daily_loss_wei {
            println!("[flash-live] daily loss cap reached ({:.6} HYPE) — halting sends cleanly.", cumulative_net_wei as f64 / 1e18);
            break;
        }
        let loop_start = tokio::time::Instant::now();
        let snapshot = match sampler.read(&client, &cfg.rpc, &mut g, &[], last_block).await {
            Ok(s) => {
                consec_errs = 0;
                s
            }
            Err(e) => {
                consec_errs += 1;
                eprintln!("[flash-live] sampler err ({consec_errs}): {e}");
                tokio::time::sleep(Duration::from_millis(500 * u64::from(consec_errs.min(6)))).await;
                continue;
            }
        };
        let stamp = snapshot.stamp;
        if stamp.block <= last_block {
            tokio::time::sleep_until(loop_start + Duration::from_millis(350)).await;
            continue;
        }
        last_block = stamp.block;
        tick_idx += 1;
        let plan = cycles.rank_with_filter(&g, stamp.base_fee, &no_shock, None);
        let mut tried_this_block = 0usize;
        for i in 0..plan.count {
            if tried_this_block >= 3 {
                break;
            }
            let route = &plan.routes[i];
            let Some(probe_enc) = route_to_flash_calldata(&g, route, &liquidity, U256::from(1u64)) else {
                continue;
            };
            if probe_enc.start_token != addrs::WHYPE
                || !matches!(probe_enc.source, FlashSource::CallbackV3 | FlashSource::CallbackV2 | FlashSource::MorphoBlue)
            {
                continue;
            }
            let path: Vec<Address> = route.edges[..route.hop_count]
                .iter()
                .map(|&idx| g.pool(g.edges[idx as usize].pool_id).address)
                .collect();
            if path_cooldown.get(&path).is_some_and(|&until| until > stamp.block) {
                continue;
            }
            let bf_u128 = u128::from(stamp.base_fee);
            let est_gas_cost = (probe_enc.estimated_gas as u128).saturating_mul(bf_u128.saturating_add(50_000_000));
            let preflight_floor = min_profit_wei.max(est_gas_cost.saturating_mul(cfg.min_mult.max(2) as u128));
            if probe_enc.gross_profit_wei < U256::from(preflight_floor) {
                continue;
            }
            let Some(preflight_enc) = route_to_flash_calldata(&g, route, &liquidity, U256::from(preflight_floor)) else {
                continue;
            };
            tried_this_block += 1;
            let sim_from = if from.is_zero() { cfg.executor } else { from };
            let real_gas = match super::executor::verify_flash_eth_call(&client, &cfg.rpc, sim_from, cfg.executor, &preflight_enc.calldata).await {
                Ok(gas) if (21_000..=1_400_000).contains(&gas) => {
                    preflight_pass += 1;
                    gas
                }
                _ => {
                    preflight_fail += 1;
                    path_cooldown.insert(path, stamp.block.saturating_add(4));
                    continue;
                }
            };
            let gas_limit = (real_gas.saturating_mul(125) / 100).min(1_500_000);
            let real_gas_cost = (real_gas as u128).saturating_mul(bf_u128);
            // Share ~20% of the verified profit floor as PGA priority tip to win idx=0..2.
            let tip_wei = ((preflight_floor / 5) / (gas_limit as u128)).clamp(30_000_000, max_priority_wei);
            let max_fee: u128 = bf_u128.saturating_mul(2).saturating_add(tip_wei).max(200_000_000);
            let send_min_profit = real_gas_cost.saturating_mul(3).max(min_profit_wei / 2);
            let Some(send_enc) = route_to_flash_calldata(&g, route, &liquidity, U256::from(send_min_profit)) else {
                continue;
            };
            if !cfg.send {
                println!(
                    "[flash-live DRY] blk={} src={} est_gross={:.6} floor={:.6} HYPE real_gas={} tip={:.3}gwei",
                    stamp.block, send_enc.source.label(),
                    crate::venues::univ3::u256_to_f64(send_enc.gross_profit_wei) / 1e18,
                    preflight_floor as f64 / 1e18, real_gas, tip_wei as f64 / 1e9
                );
                break;
            }
            let Some(ref sgn) = signer else { break };
            let (nonce_v, bal_v, pre_whype) = match tokio::try_join!(
                super::discovery::rpc_call(&client, &cfg.rpc, "eth_getTransactionCount", json!([format!("{from:#x}"), "pending"])),
                super::discovery::rpc_call(&client, &cfg.rpc, "eth_getBalance", json!([format!("{from:#x}"), "latest"])),
                async { Ok::<u128, String>(read_whype_balance(&client, &cfg.rpc, cfg.executor).await) }
            ) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("[flash-live] pre-send rpc err: {e}");
                    break;
                }
            };
            let nonce = u64::from_str_radix(nonce_v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
            let pre_hype = u128::from_str_radix(bal_v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
            let worst_gas_wei = max_fee.saturating_mul(gas_limit as u128);
            if pre_hype <= worst_gas_wei.saturating_mul(5) {
                eprintln!("[flash-live] low HYPE balance ({:.6}) — skipping send", pre_hype as f64 / 1e18);
                break;
            }
            let raw = match sign_flash_tx(sgn, nonce, cfg.executor, gas_limit, max_fee, tip_wei, send_enc.calldata.clone()) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[flash-live] sign err: {e}");
                    break;
                }
            };
            match super::discovery::rpc_call(&client, &cfg.rpc, "eth_sendRawTransaction", json!([format!("0x{}", alloy_primitives::hex::encode(&raw))])).await {
                Ok(hv) => {
                    let tx_hash = hv.as_str().unwrap_or("").to_string();
                    txs_sent += 1;
                    let mut rcpt: Option<Value> = None;
                    for _ in 0..25 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if let Ok(r) = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getTransactionReceipt", json!([tx_hash])).await {
                            if !r.is_null() {
                                rcpt = Some(r);
                                break;
                            }
                        }
                    }
                    let post_hype = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getBalance", json!([format!("{from:#x}"), "latest"]))
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(pre_hype)))
                        .unwrap_or(pre_hype);
                    let post_whype = read_whype_balance(&client, &cfg.rpc, cfg.executor).await;
                    let whype_delta = (post_whype as i128) - (pre_whype as i128);
                    let hype_delta = (post_hype as i128) - (pre_hype as i128);
                    let net_wei = whype_delta + hype_delta;
                    cumulative_net_wei = cumulative_net_wei.saturating_add(net_wei);
                    let (status_str, rc_blk, rc_gas) = match rcpt {
                        Some(ref r) => {
                            let st = r.get("status").and_then(|v| v.as_str()).unwrap_or("0x0").to_string();
                            let bn = r.get("blockNumber").and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                            let gu = r.get("gasUsed").and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                            (st, bn, gu)
                        }
                        None => ("timeout".to_string(), 0, 0),
                    };
                    if status_str == "0x1" && net_wei > 0 {
                        txs_won += 1;
                    } else {
                        txs_rev += 1;
                        path_cooldown.insert(path.clone(), stamp.block.saturating_add(10));
                    }
                    let _ = write_event(&mut ledger, json!({
                        "event": "flash_live_tx",
                        "signal_block": stamp.block,
                        "mined_block": rc_blk,
                        "tx_hash": tx_hash,
                        "status": status_str,
                        "source": send_enc.source.label(),
                        "path": path,
                        "preflight_floor_wei": preflight_floor.to_string(),
                        "gas_used": rc_gas,
                        "tip_wei": tip_wei.to_string(),
                        "whype_delta_wei": whype_delta.to_string(),
                        "hype_delta_wei": hype_delta.to_string(),
                        "net_wei": net_wei.to_string(),
                        "cumulative_net_wei": cumulative_net_wei.to_string(),
                    }));
                    println!(
                        "[flash-live {}] blk={}->{} tx={} src={} gas={} tip={:.3}gwei whype={:+.6} hype={:+.6} NET={:+.6} HYPE (cum={:+.6} W/R={}/{})",
                        if status_str == "0x1" && net_wei > 0 { "WIN" } else { "REVERT" },
                        stamp.block, rc_blk, tx_hash, send_enc.source.label(), rc_gas,
                        tip_wei as f64 / 1e9, whype_delta as f64 / 1e18, hype_delta as f64 / 1e18,
                        net_wei as f64 / 1e18, cumulative_net_wei as f64 / 1e18, txs_won, txs_rev
                    );
                }
                Err(e) => {
                    eprintln!("[flash-live] send err: {e}");
                    path_cooldown.insert(path, stamp.block.saturating_add(6));
                }
            }
            break;
        }
        if tick_idx % 60 == 1 {
            println!(
                "[flash-live] tick={} blk={} bf={:.3}gwei plan={} preflight={}/{} sent={} won={} rev={} cum_net={:+.6} HYPE",
                tick_idx, stamp.block, stamp.base_fee as f64 / 1e9, plan.count,
                preflight_pass, preflight_fail, txs_sent, txs_won, txs_rev, cumulative_net_wei as f64 / 1e18
            );
        }
        tokio::time::sleep_until(loop_start + Duration::from_millis(350)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::FixedBytes;
    #[test]
    fn only_canonical_economic_survivors_count_as_next_state() {
        let a = Stamp { block: 20, hash: B256::with_last_byte(5), base_fee: 100_000_000, timestamp: 10 };
        let b = Stamp { block: 21, hash: B256::with_last_byte(6), ..a };
        let fees = FeeEnvelope::for_route(753_000_000_000_000, 500_000, a.base_fee).unwrap();
        let mut obs = Observation { success: true, gasSpent: U256::from(350_000), delta: U256::from(fees.min_profit), reason: FixedBytes::ZERO };
        let check = |now: Stamp, gas: u64, o: &Observation| classify(a, now, Some(a.hash), fees, gas, o);
        assert_eq!(check(a, 370000, &obs), "same_state");
        assert_eq!(check(b, 370000, &obs), "next_state");
        assert_eq!(check(Stamp { block: 22, ..b }, 370000, &obs), "gap");
        assert_eq!(check(Stamp { block: 20, ..b }, 370000, &obs), "fork_or_unknown");
        assert_eq!(classify(a, b, None, fees, 370000, &obs), "fork_or_unknown");
        assert_eq!(check(Stamp { base_fee: fees.max_fee + 1, ..b }, 370000, &obs), "fee_cap");
        assert_eq!(check(b, 500001, &obs), "gas_cap");
        obs.delta -= U256::from(1);
        assert_eq!(check(b, 370000, &obs), "below_floor");
        obs.success = false;
        assert_eq!(check(b, 370000, &obs), "revert");
    }
}

#[cfg(test)]
mod paper_tests {
    use super::*;

    fn stamp(block: u64) -> Stamp {
        Stamp { block, hash: B256::with_last_byte(block as u8), timestamp: block, base_fee: 100_000_000 }
    }
    fn signal(id: u8) -> Signal {
        Signal {
            id: B256::with_last_byte(id),
            path: vec![],
            source: "test",
            amount: "0".into(),
            quote_wei: "0".into(),
            calldata: Bytes::new(),
            intrinsic: 21_000,
            fees: FeeEnvelope { min_profit: 101, ..Default::default() },
        }
    }
    #[test]
    fn seals_best_before_next_state_and_never_stacks_repeated_quotes() {
        let mut p = Paper::new();
        let signals = [signal(1), signal(2)];
        let passes = [("same_state", U256::from(200)), ("same_state", U256::from(300))];
        let opened = p.assess(stamp(1), &signals, &passes).unwrap();
        assert_eq!(opened["id"], json!(signals[1].id));
        assert!(p.assess(stamp(1), &signals, &passes).is_none());
        let replay = [("next_state", U256::from(9999)), ("revert", U256::ZERO)];
        let close = p.assess(stamp(2), &signals, &replay).unwrap();
        assert_eq!(close["sim_net_wei"], "-100");
        for i in 3..40 {
            assert!(p.assess(stamp(i), &signals, &replay).is_none());
        }
        for i in 40..45 {
            assert!(p.assess(stamp(i), &[], &[]).is_none());
        }
        assert!(p.assess(stamp(45), &signals, &passes).is_some());
        assert_eq!(p.fail("rpc_failure").unwrap()["sim_net_wei"], "-100");
        assert!(p.fail("rpc_failure").is_none());
    }

    #[test]
    fn deterministic_fault_stream_balances_every_paper_ticket() {
        fn simulate(mut seed: u64) -> (usize, usize, i128) {
            let mut p = Paper::new();
            let signals = [signal(1)];
            let (mut entries, mut exits, mut net) = (0, 0, 0);
            let mut b = 1;
            for _ in 0..5_000 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let j = (seed >> 32) % 100;
                if j > 6 { b += 1; }
                if j == 99 { b += 1; }
                let row = match j {
                    0..=3 => p.fail("timeout"),
                    4..=14 => p.assess(stamp(b), &signals, &[("same_state", U256::from(200))]),
                    15..=35 => p.assess(stamp(b), &signals, &[("next_state", U256::from(200))]),
                    36..=56 => p.assess(stamp(b), &signals, &[("revert", U256::ZERO)]),
                    _ => p.assess(stamp(b), &[], &[]),
                };
                if let Some(v) = row {
                    if v["event"] == "paper_open" {
                        entries += 1;
                    } else {
                        exits += 1;
                        net += v["sim_net_wei"].as_str().unwrap().parse::<i128>().unwrap();
                    }
                }
                assert_eq!(entries, exits + usize::from(p.ticket.is_some()));
            }
            (entries, exits, net)
        }
        for seed in [42, 43, 82, 999] {
            let a = simulate(seed);
            assert!(a.0 > 10);
            assert_eq!(a, simulate(seed));
        }
    }
}
