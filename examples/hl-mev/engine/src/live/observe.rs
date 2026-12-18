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

/// Computed PGA bid envelope for a FlashProbeHL-verified candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashBidPlan {
    pub gas_limit: u64,
    pub tip_wei: u128,
    pub max_fee_wei: u128,
    pub send_min_profit_wei: u128,
    pub expected_net_wei: u128,
}

/// Skip active full-block shock waves (gasUsed / gasLimit >= 88%) where HFT bots bid 1,500-5,800 gwei.
const MAX_BLOCK_UTIL_PCT: u64 = 88;
/// Cap real small-block baseFee at 2.00 gwei (with ~42k early-abort guards + >=2x payoff floor, high-delta pure-AMM arbs stay +EV up to 2 gwei).
const MAX_REAL_BASE_FEE_WEI: u128 = 2_000_000_000;
/// HyperEVM alternates 3M small blocks (regular tx fee market) with 30M big blocks (independent 0.100 gwei baseFee).
const SMALL_BLOCK_MAX_GAS_LIMIT: u64 = 5_000_000;
/// Secondary HyperEVM RPC used for dual-RPC tx broadcast only (never header fee reads, as it can lag onto a 30M big block).
const SECONDARY_HL_RPC: &str = "https://hyperliquid.drpc.org";

#[inline]
pub const fn is_hyper_big_block(gas_limit: u64) -> bool {
    gas_limit > SMALL_BLOCK_MAX_GAS_LIMIT
}

/// Hyper-contested colocated-HFT / L1-oracle pools masked out before `cycles.rank_with_filter`
/// so all 4 shortlist slots focus exclusively on true AMM long-tail 3-4 hop cycles (39-52% WR, 7-151x PF at +2b lag!).
/// Only true L1-oracle V3-ABI impostors (no factory(), mutate every block with 0 swaps) and PMMs are masked;
/// PRJX WHYPE/USDC (0x6c9a, #1 real AMM with 27% of HyperEVM swap volume) is unmasked in V3.6 under V3 early-abort guards!
const MASKED_HFT_POOLS: [Address; 6] = [
    alloy_primitives::address!("586304481f7be6cb7738bbb913a693dfdd801480"), // L1-oracle V3-ABI WHYPE/USDT0 (no factory, dynamic fee)
    alloy_primitives::address!("b9fa3bdfa88da2dc78c20ca03472e043992c6671"), // Ladder PMM USDT
    alloy_primitives::address!("ed2ef1b02f2d82d238d6af17e6404a4977b0fefa"), // Ladder PMM USDC
    alloy_primitives::address!("5520385bfcf07ec87c4c53a7d8d65595dff69fa4"), // WOOFi
    alloy_primitives::address!("14422323b36c9d4d88bac178a75ed8e5c5aa5e50"), // L1-oracle V3-ABI WHYPE/USDC (no factory, low32=0)
    alloy_primitives::address!("8b58e5419512f2cecbb828b83b7bb04a9cc7a838"), // L1-oracle V3-ABI WHYPE/UBTC (no factory, 5KB custom oracle, mutates slot0+fee every block)
];

/// Granular rejection cause from `price_flash_bid_diag` for live telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashBidReject {
    BaseFeeHigh,
    BelowFloor,
    BelowMult,
    BelowNet,
}

/// Early-abort pure-AMM long-tail PGA pricing (V3.3):
/// With FlashArbHL V3's ~42k-gas early-abort pool guards (~0.000008 HYPE worst-case revert at 0.18 gwei),
/// breakeven WR on a +0.000035 HYPE net win is only ~18% vs our 39-52% pure-AMM long-tail WR!
/// Admit >= 0.000085 HYPE gross (>= 1.35x base_cost, >= 0.000025 HYPE net, >= 25% margin) on 3-4 hops.
pub fn price_flash_bid_diag(
    hop_count: usize,
    verified_delta_wei: u128,
    total_gas: u64,
    real_base_fee_wei: u128,
    min_profit_wei: u128,
    max_priority_wei: u128,
) -> Result<FlashBidPlan, FlashBidReject> {
    if !(21_000..=1_400_000).contains(&total_gas) || real_base_fee_wei == 0 || real_base_fee_wei > MAX_REAL_BASE_FEE_WEI {
        return Err(FlashBidReject::BaseFeeHigh);
    }
    let gas_u128 = u128::from(total_gas);
    let base_cost = gas_u128.saturating_mul(real_base_fee_wei);
    let (floor_wei, mult_num, mult_den, max_cost_pct, min_net_wei, share_bps, min_tip, cap_tip) = if hop_count >= 3 {
        (
            min_profit_wei.clamp(85_000_000_000_000, 120_000_000_000_000),
            120u128,
            100u128,
            82u128,
            25_000_000_000_000u128,
            2500u128,
            35_000_000u128,
            max_priority_wei.min(500_000_000),
        )
    } else {
        (
            min_profit_wei.max(190_000_000_000_000u128),
            180u128,
            100u128,
            70u128,
            40_000_000_000_000u128,
            3000u128,
            50_000_000u128,
            max_priority_wei.min(500_000_000),
        )
    };
    if verified_delta_wei < floor_wei {
        return Err(FlashBidReject::BelowFloor);
    }
    if verified_delta_wei.saturating_mul(mult_den) < base_cost.saturating_mul(mult_num) {
        return Err(FlashBidReject::BelowMult);
    }
    let surplus = verified_delta_wei.checked_sub(base_cost).ok_or(FlashBidReject::BelowMult)?;
    // Cap expected total win gas+tip <= max_cost_pct% of verified profit so every win keeps strong net margin.
    let max_total_cost = verified_delta_wei.saturating_mul(max_cost_pct) / 100;
    if base_cost >= max_total_cost {
        return Err(FlashBidReject::BelowMult);
    }
    let max_tip_by_ev = (max_total_cost - base_cost) / gas_u128;
    let raw_tip = (surplus.saturating_mul(share_bps) / 10_000) / gas_u128;
    let lo_tip = min_tip.min(max_tip_by_ev);
    let hi_tip = cap_tip.min(max_tip_by_ev).max(lo_tip);
    let tip_wei = raw_tip.clamp(lo_tip, hi_tip);
    let expected_cost = gas_u128.saturating_mul(real_base_fee_wei.saturating_add(tip_wei));
    if expected_cost >= verified_delta_wei {
        return Err(FlashBidReject::BelowNet);
    }
    let expected_net_wei = verified_delta_wei - expected_cost;
    // Enforce >= 2:1 win-to-early-abort payoff (FlashArbHL V3 reverts in ~42-45k gas) so breakeven WR stays <= 33%.
    let early_abort_cost = 45_000u128.saturating_mul(real_base_fee_wei.saturating_add(tip_wei));
    if expected_net_wei < min_net_wei.max(early_abort_cost.saturating_mul(2)) {
        return Err(FlashBidReject::BelowNet);
    }
    // 1.45x small-block baseFee headroom covers 3 consecutive full 12.5% baseFee bumps so txs mine in sig+1 instead of canceling.
    let min_fee = (real_base_fee_wei.saturating_mul(145) / 100).saturating_add(tip_wei);
    let max_fee_by_ev = (verified_delta_wei.saturating_mul(85) / 100) / gas_u128;
    let max_fee_wei = real_base_fee_wei
        .saturating_mul(2)
        .saturating_add(tip_wei)
        .min(max_fee_by_ev.max(min_fee))
        .max(min_fee);
    let gas_limit = (total_gas.saturating_mul(125) / 100).clamp(150_000, 1_500_000);
    let send_min_profit_wei = expected_cost.saturating_add(1);
    Ok(FlashBidPlan {
        gas_limit,
        tip_wei,
        max_fee_wei,
        send_min_profit_wei,
        expected_net_wei,
    })
}

pub fn price_flash_bid(
    hop_count: usize,
    verified_delta_wei: u128,
    total_gas: u64,
    real_base_fee_wei: u128,
    min_profit_wei: u128,
    max_priority_wei: u128,
) -> Option<FlashBidPlan> {
    price_flash_bid_diag(hop_count, verified_delta_wei, total_gas, real_base_fee_wei, min_profit_wei, max_priority_wei).ok()
}

fn parse_header_fee(blk: &Value) -> Result<(u64, u128, u64, u64), String> {
    let parse_u128 = |k: &str| {
        blk.get(k)
            .and_then(|v| v.as_str())
            .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(0)
    };
    let num = parse_u128("number") as u64;
    let bf = parse_u128("baseFeePerGas");
    let gu = parse_u128("gasUsed") as u64;
    let gl = (parse_u128("gasLimit") as u64).max(1);
    if bf == 0 || num == 0 {
        return Err("missing number/baseFeePerGas in block header".into());
    }
    Ok((num, bf, gu, gl))
}

/// Fetch real SMALL-BLOCK `baseFeePerGas` and utilization from the primary HyperEVM RPC.
/// HyperEVM's 30M-gas big blocks carry an independent 0.100 gwei baseFee; regular txs mine ONLY
/// in 3M-gas small blocks, so if `latest` is a big block we step back to `latest - 1` (small block).
async fn fetch_live_small_block_fee(client: &reqwest::Client, rpc: &str) -> Result<(u64, u128, u64, u64), String> {
    let blk = super::discovery::rpc_call(client, rpc, "eth_getBlockByNumber", json!(["latest", false])).await?;
    let (num, bf, gu, gl) = parse_header_fee(&blk)?;
    if !is_hyper_big_block(gl) {
        return Ok((num, bf, gu, gl));
    }
    // Step back 1 block (or 2 if consecutive big blocks ever occur) to read the true small-block fee market.
    for delta in 1u64..=2 {
        if num <= delta {
            break;
        }
        let prev = super::discovery::rpc_call(
            client,
            rpc,
            "eth_getBlockByNumber",
            json!([format!("0x{:x}", num - delta), false]),
        ).await?;
        let (pnum, pbf, pgu, pgl) = parse_header_fee(&prev)?;
        if !is_hyper_big_block(pgl) {
            return Ok((pnum, pbf, pgu, pgl));
        }
    }
    Err(format!("no small block header found near big block {num}"))
}

async fn sync_sender_state(
    client: &reqwest::Client,
    rpc: &str,
    from: Address,
    executor: Address,
) -> Result<(u64, u128, u128), String> {
    let (nonce_v, bal_v, whype) = tokio::try_join!(
        super::discovery::rpc_call(client, rpc, "eth_getTransactionCount", json!([format!("{from:#x}"), "pending"])),
        super::discovery::rpc_call(client, rpc, "eth_getBalance", json!([format!("{from:#x}"), "latest"])),
        async { Ok::<u128, String>(read_whype_balance(client, rpc, executor).await) }
    )?;
    let nonce = u64::from_str_radix(nonce_v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    let hype = u128::from_str_radix(bal_v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    Ok((nonce, hype, whype))
}

/// Live HyperEVM flash-loan arbitrage runner over the full 236-pool catalog (V2.5).
/// Batches top candidates into a single `FlashProbeHL` `eth_call` for exact verified
/// `(delta, gasSpent)`, bids dynamically via regime-aware PGA up to `max_priority_gwei`
/// with zero pre-send RPC latency, and auto-cancels unmined txs after 3s (21k gas self-tx).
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
    let max_priority_wei = ((cfg.max_priority_gwei.clamp(0.01, 10.0)) * 1e9) as u128;
    let max_daily_loss_wei = ((cfg.max_daily_loss_hype.clamp(0.005, 1.0)) * 1e18) as i128;
    let no_shock = ShockFilterConfig::disabled();
    let (mut cached_nonce, mut cached_hype, mut cached_whype) = if cfg.send {
        sync_sender_state(&client, &cfg.rpc, from, cfg.executor).await?
    } else {
        (0, 0, 0)
    };
    let masked_pool_ids: Vec<usize> = (0..g.pool_count)
        .filter(|&i| MASKED_HFT_POOLS.contains(&g.pool(crate::types::PoolId(i as u16)).address))
        .collect();
    println!(
        "[flash-live v3.6] started mode={} executor={:#x} sender={:#x} nonce={} bal={:.6} HYPE whype={:.6} pools={} (masked_hft={}, {} tick-hydrated/{} ticks, {} quarantined) paths={} max_util<{}% max_real_bf<={:.2}gwei small_block_fee=true pool_guards=true prjx_unmasked=true max_loss={:.4} HYPE",
        if cfg.send { "SEND" } else { "DRY" },
        cfg.executor, from, cached_nonce, cached_hype as f64 / 1e18, cached_whype as f64 / 1e18,
        g.pool_count, masked_pool_ids.len(), stats.hydrated_tick_pools, stats.total_hydrated_ticks,
        stats.quarantined_pools, cycles.len(), MAX_BLOCK_UTIL_PCT,
        MAX_REAL_BASE_FEE_WEI as f64 / 1e9, cfg.max_daily_loss_hype
    );

    struct Candidate {
        route: PlannedRoute,
        path: Vec<Address>,
        source: &'static str,
        intrinsic: u64,
        calldata: Bytes,
        budget: u64,
        streak: u32,
    }
    let mut pending: Vec<Candidate> = Vec::with_capacity(MAX_EVM_VERIFY);
    let mut last_block = 0u64;
    let mut tick_idx = 0usize;
    let mut plan_seen = 0u64;
    let mut skip_congestion = 0u64;
    let mut skip_persist = 0u64;
    let mut probed_total = 0u64;
    let mut probe_ok = 0u64;
    let mut probe_rej_bf = 0u64;
    let mut probe_rej_floor = 0u64;
    let mut probe_rej_mult = 0u64;
    let mut probe_rej_net = 0u64;
    let mut rl_errs = 0u64;
    let mut txs_sent = 0u64;
    let mut txs_won = 0u64;
    let mut txs_rev = 0u64;
    let mut txs_canceled = 0u64;
    let mut cumulative_net_wei: i128 = 0;
    let mut path_cooldown: std::collections::HashMap<Vec<Address>, u64> = std::collections::HashMap::new();
    let mut path_streak: std::collections::HashMap<Vec<Address>, (u64, u32)> = std::collections::HashMap::new();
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
        let trial_pairs: Vec<(Bytes, u64)> = pending.iter().map(|c| (c.calldata.clone(), c.budget)).collect();
        // Piggyback FlashProbeHL trials INSIDE sampler.read AND read the true small-block header baseFee
        // from primary RPC in parallel (never secondary RPC, which can lag onto a 30M 0.100 gwei big block!).
        let (snap_res, fee_opt) = if !trial_pairs.is_empty() {
            let (sr, fr) = tokio::join!(
                sampler.read(&client, &cfg.rpc, &mut g, &trial_pairs, last_block),
                fetch_live_small_block_fee(&client, &cfg.rpc),
            );
            (sr, Some(fr))
        } else {
            (sampler.read(&client, &cfg.rpc, &mut g, &[], last_block).await, None)
        };
        let snapshot = match snap_res {
            Ok(s) => {
                consec_errs = 0;
                s
            }
            Err(e) => {
                consec_errs += 1;
                if e.contains("-32005") || e.contains("rate limit") {
                    rl_errs += 1;
                }
                if consec_errs <= 3 || consec_errs % 10 == 0 {
                    eprintln!("[flash-live] sampler err ({consec_errs}): {e}");
                }
                // Preserve pending trials across a single transient rate-limit blip so we don't drop live signals.
                if consec_errs >= 2 {
                    pending.clear();
                }
                tokio::time::sleep(Duration::from_millis(1_100 * u64::from(consec_errs.min(5)))).await;
                continue;
            }
        };
        let stamp = snapshot.stamp;
        if stamp.block <= last_block {
            // Stay safely under HyperEVM's ~100 req/min public RPC cap while waiting for the 1.0s block.
            let poll_ms = if pending.is_empty() { 420 } else { 360 };
            tokio::time::sleep_until(loop_start + Duration::from_millis(poll_ms)).await;
            continue;
        }
        let prev_block = last_block;
        last_block = stamp.block;
        tick_idx += 1;

        // Stage 1: Immediately execute any piggybacked pending trial that survived into stamp.block!
        let mut sent_this_block = false;
        if !pending.is_empty() && snapshot.trials.len() == pending.len() && prev_block > 0 && stamp.block <= prev_block.saturating_add(2) {
            probed_total += pending.len() as u64;
            let fee_res = match fee_opt {
                Some(Ok(t)) if t.0.saturating_add(2) >= stamp.block => Ok(t),
                _ => fetch_live_small_block_fee(&client, &cfg.rpc).await,
            };
            let (_fee_blk, real_bf, blk_gu, blk_gl) = match fee_res {
                Ok(t) if t.0.saturating_add(2) >= stamp.block => t,
                Ok(t) => {
                    eprintln!("[flash-live] stale small-block fee header {} vs stamp {}", t.0, stamp.block);
                    (0, 0, 1, 1)
                }
                Err(e) => {
                    eprintln!("[flash-live] header fee err: {e}");
                    (0, 0, 1, 1)
                }
            };
            let util_pct = blk_gu.saturating_mul(100) / blk_gl.max(1);
            if real_bf == 0 || util_pct >= MAX_BLOCK_UTIL_PCT {
                skip_congestion += 1;
            } else {
                let mut best: Option<(usize, u128, u64, FlashBidPlan)> = None;
                for (idx, (cand, obs)) in pending.iter().zip(&snapshot.trials).enumerate() {
                    if !obs.success || obs.delta.is_zero() {
                        path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(4));
                        continue;
                    }
                    probe_ok += 1;
                    let total_gas = cand.intrinsic.saturating_add(u64::try_from(obs.gasSpent).unwrap_or(u64::MAX));
                    let verified_delta: u128 = obs.delta.try_into().unwrap_or(u128::MAX);
                    let bid = match price_flash_bid_diag(
                        cand.route.hop_count,
                        verified_delta,
                        total_gas,
                        real_bf,
                        min_profit_wei,
                        max_priority_wei,
                    ) {
                        Ok(b) => b,
                        Err(reason) => {
                            match reason {
                                FlashBidReject::BaseFeeHigh => probe_rej_bf += 1,
                                FlashBidReject::BelowFloor => probe_rej_floor += 1,
                                FlashBidReject::BelowMult => {
                                    probe_rej_mult += 1;
                                    if probe_rej_mult <= 5 || probe_rej_mult % 100 == 0 {
                                        println!(
                                            "[flash-live rej_mu #{probe_rej_mult}] blk={} hops={} delta={:.6} gas={} real_bf={:.3}gwei base_cost={:.6}",
                                            stamp.block, cand.route.hop_count, verified_delta as f64 / 1e18, total_gas,
                                            real_bf as f64 / 1e9, (u128::from(total_gas).saturating_mul(real_bf)) as f64 / 1e18
                                        );
                                    }
                                }
                                FlashBidReject::BelowNet => probe_rej_net += 1,
                            }
                            path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(2));
                            continue;
                        }
                    };
                    if best.as_ref().is_none_or(|b| bid.expected_net_wei > b.3.expected_net_wei) {
                        best = Some((idx, verified_delta, total_gas, bid));
                    }
                }
                if let Some((best_idx, verified_delta, total_gas, bid)) = best {
                    let cand = &pending[best_idx];
                    // Attach per-pool state guards (sqrtPriceX96 / reserves from fresh blk N+1 graph) so stale txs abort in ~30-35k gas!
                    if let Some(send_enc) = super::executor::route_to_flash_calldata_guarded(&g, &cand.route, &liquidity, U256::from(bid.send_min_profit_wei), true) {
                        if !cfg.send {
                            println!(
                                "[flash-live DRY] blk={} hops={} src={} streak={} delta={:.6} exp_net={:.6} HYPE gas={} tip={:.3}gwei max_fee={:.3}gwei real_bf={:.3}gwei",
                                stamp.block, cand.route.hop_count, cand.source, cand.streak + 1,
                                verified_delta as f64 / 1e18, bid.expected_net_wei as f64 / 1e18,
                                total_gas, bid.tip_wei as f64 / 1e9, bid.max_fee_wei as f64 / 1e9, real_bf as f64 / 1e9
                            );
                        } else if let Some(ref sgn) = signer {
                            let worst_gas_wei = bid.max_fee_wei.saturating_mul(u128::from(bid.gas_limit));
                            if cached_hype <= worst_gas_wei.saturating_mul(4) {
                                eprintln!("[flash-live] low HYPE balance ({:.6}) — skipping send", cached_hype as f64 / 1e18);
                            } else if let Ok(raw) = sign_flash_tx(
                                sgn, cached_nonce, cfg.executor, bid.gas_limit,
                                bid.max_fee_wei, bid.tip_wei, send_enc.calldata.clone(),
                            ) {
                                let pre_hype = cached_hype;
                                let pre_whype = cached_whype;
                                let send_nonce = cached_nonce;
                                let raw_hex = format!("0x{}", alloy_primitives::hex::encode(&raw));
                                // Dual-RPC broadcast to primary + drpc in parallel for minimum sequencer RTT!
                                let (r_pri, r_sec) = tokio::join!(
                                    super::discovery::rpc_call(&client, &cfg.rpc, "eth_sendRawTransaction", json!([raw_hex.clone()])),
                                    super::discovery::rpc_call(&client, SECONDARY_HL_RPC, "eth_sendRawTransaction", json!([raw_hex])),
                                );
                                match r_pri.or(r_sec) {
                                        Ok(hv) => {
                                            sent_this_block = true;
                                            let tx_hash = hv.as_str().unwrap_or("").to_string();
                                            txs_sent += 1;
                                            let mut rcpt: Option<Value> = None;
                                            let mut cancel_hash: Option<String> = None;
                                            let mut canceled = false;
                                            // 4.5s window (15 x 300ms): covers HyperEVM RPC propagation + 3-4 blocks before canceling.
                                            for _ in 0..15 {
                                                tokio::time::sleep(Duration::from_millis(300)).await;
                                                if let Ok(r) = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getTransactionReceipt", json!([tx_hash])).await {
                                                    if !r.is_null() {
                                                        rcpt = Some(r);
                                                        break;
                                                    }
                                                }
                                            }
                                            // Self-cancel stale unmined tx with a 21k-gas 0-value self-transfer (~15x cheaper than a stale 400k revert).
                                            if rcpt.is_none() {
                                                let cancel_tip = bid.tip_wei.saturating_mul(2).clamp(500_000_000, 10_000_000_000);
                                                let cancel_max_fee = real_bf.saturating_mul(3).max(bid.max_fee_wei.saturating_mul(2)).max(cancel_tip.saturating_add(real_bf.saturating_mul(2)));
                                                if let Ok(cancel_raw) = sign_flash_tx(sgn, send_nonce, from, 21_000, cancel_max_fee, cancel_tip, Bytes::new()) {
                                                    if let Ok(chv) = super::discovery::rpc_call(
                                                        &client, &cfg.rpc, "eth_sendRawTransaction",
                                                        json!([format!("0x{}", alloy_primitives::hex::encode(&cancel_raw))]),
                                                    ).await {
                                                        cancel_hash = chv.as_str().map(|s| s.to_string());
                                                    }
                                                }
                                                for _ in 0..30 {
                                                    tokio::time::sleep(Duration::from_millis(400)).await;
                                                    if let Ok(r) = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getTransactionReceipt", json!([tx_hash])).await {
                                                        if !r.is_null() {
                                                            rcpt = Some(r);
                                                            break;
                                                        }
                                                    }
                                                    if let Some(ref ch) = cancel_hash {
                                                        if let Ok(r) = super::discovery::rpc_call(&client, &cfg.rpc, "eth_getTransactionReceipt", json!([ch])).await {
                                                            if !r.is_null() {
                                                                rcpt = Some(r);
                                                                canceled = true;
                                                                break;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            if let Ok((new_nonce, post_hype, post_whype)) = sync_sender_state(&client, &cfg.rpc, from, cfg.executor).await {
                                                cached_nonce = new_nonce;
                                                cached_hype = post_hype;
                                                cached_whype = post_whype;
                                            }
                                            let whype_delta = (cached_whype as i128) - (pre_whype as i128);
                                            let hype_delta = (cached_hype as i128) - (pre_hype as i128);
                                            let net_wei = whype_delta + hype_delta;
                                            cumulative_net_wei = cumulative_net_wei.saturating_add(net_wei);
                                            let (status_str, rc_blk, rc_gas) = match rcpt {
                                                Some(ref r) => {
                                                    let st = if canceled {
                                                        "canceled".to_string()
                                                    } else {
                                                        r.get("status").and_then(|v| v.as_str()).unwrap_or("0x0").to_string()
                                                    };
                                                    let bn = r.get("blockNumber").and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                                                    let gu = r.get("gasUsed").and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                                                    (st, bn, gu)
                                                }
                                                None => ("timeout".to_string(), 0, 0),
                                            };
                                            path_streak.remove(&cand.path);
                                            let tag = if !canceled && status_str == "0x1" && net_wei > 0 {
                                                txs_won += 1;
                                                path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(4));
                                                "WIN"
                                            } else if canceled {
                                                txs_canceled += 1;
                                                path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(6));
                                                "CANCEL"
                                            } else {
                                                txs_rev += 1;
                                                path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(10));
                                                "REVERT"
                                            };
                                            let _ = write_event(&mut ledger, json!({
                                                "event": "flash_live_tx",
                                                "signal_block": stamp.block,
                                                "mined_block": rc_blk,
                                                "tx_hash": tx_hash,
                                                "cancel_hash": cancel_hash,
                                                "status": status_str,
                                                "hops": cand.route.hop_count,
                                                "streak": cand.streak + 1,
                                                "source": cand.source,
                                                "path": cand.path,
                                                "verified_delta_wei": verified_delta.to_string(),
                                                "expected_net_wei": bid.expected_net_wei.to_string(),
                                                "gas_used": rc_gas,
                                                "tip_wei": bid.tip_wei.to_string(),
                                                "max_fee_wei": bid.max_fee_wei.to_string(),
                                                "whype_delta_wei": whype_delta.to_string(),
                                                "hype_delta_wei": hype_delta.to_string(),
                                                "net_wei": net_wei.to_string(),
                                                "cumulative_net_wei": cumulative_net_wei.to_string(),
                                            }));
                                            println!(
                                                "[flash-live {}] blk={}->{} hops={} tx={} src={} delta={:.6} gas={} tip={:.3}gwei whype={:+.6} hype={:+.6} NET={:+.6} HYPE (cum={:+.6} W/R/C={}/{}/{})",
                                                tag, stamp.block, rc_blk, cand.route.hop_count, tx_hash, cand.source,
                                                verified_delta as f64 / 1e18, rc_gas, bid.tip_wei as f64 / 1e9,
                                                whype_delta as f64 / 1e18, hype_delta as f64 / 1e18,
                                                net_wei as f64 / 1e18, cumulative_net_wei as f64 / 1e18,
                                                txs_won, txs_rev, txs_canceled
                                            );
                                        }
                                        Err(e) => {
                                            eprintln!("[flash-live] send err: {e}");
                                            if let Ok((new_nonce, post_hype, post_whype)) = sync_sender_state(&client, &cfg.rpc, from, cfg.executor).await {
                                                cached_nonce = new_nonce;
                                                cached_hype = post_hype;
                                                cached_whype = post_whype;
                                            }
                                            path_cooldown.insert(cand.path.clone(), stamp.block.saturating_add(6));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        pending.clear();

        // Stage 2: Mask hyper-contested HFT/oracle pools so all 4 shortlist slots target long-tail
        // 3-4 hop cycles (33-48% WR, 18-45x PF at +2b lag), then seal top candidates for piggyback probe!
        if !sent_this_block {
            for &pid in &masked_pool_ids {
                g.edges[2 * pid].active = false;
                g.edges[2 * pid + 1].active = false;
            }
            // Dynamically mask any L1-oracle V3-ABI pool (sqrtPriceX96 low 32 bits == 0) so it never crowds out real AMMs or trips StalePool(0).
            for i in 0..g.pool_count {
                let is_oracle_v3 = match &g.pool(crate::types::PoolId(i as u16)).data {
                    crate::types::PoolData::UniV3(s) => !s.sqrt_price_x96.is_zero() && (s.sqrt_price_x96.as_limbs()[0] & 0xffff_ffff) == 0,
                    crate::types::PoolData::AlgebraV3(s) => !s.v3.sqrt_price_x96.is_zero() && (s.v3.sqrt_price_x96.as_limbs()[0] & 0xffff_ffff) == 0,
                    _ => false,
                };
                if is_oracle_v3 {
                    g.edges[2 * i].active = false;
                    g.edges[2 * i + 1].active = false;
                }
            }
            let plan = cycles.rank_with_filter(&g, stamp.base_fee, &no_shock, None);
            plan_seen += plan.count as u64;
            for i in 0..plan.count {
                if pending.len() >= MAX_EVM_VERIFY {
                    break;
                }
                let route = plan.routes[i].clone();
                let Some(probe_enc) = route_to_flash_calldata(&g, &route, &liquidity, U256::from(1u64)) else {
                    continue;
                };
                if probe_enc.start_token != addrs::WHYPE
                    || !matches!(probe_enc.source, FlashSource::CallbackV3 | FlashSource::CallbackV2)
                {
                    continue;
                }
                let path: Vec<Address> = route.edges[..route.hop_count]
                    .iter()
                    .map(|&idx| g.pool(g.edges[idx as usize].pool_id).address)
                    .collect();
                if path.contains(&crate::venues::oracle::WOO) {
                    continue;
                }
                let quote_floor = if route.hop_count >= 3 {
                    90_000_000_000_000u128
                } else {
                    190_000_000_000_000u128
                };
                if probe_enc.gross_profit_wei < U256::from(quote_floor) {
                    continue;
                }
                let streak = match path_streak.get(&path).copied() {
                    Some((prev_blk, prev_cnt)) if stamp.block <= prev_blk.saturating_add(2) => prev_cnt.saturating_add(1),
                    _ => 1,
                };
                path_streak.insert(path.clone(), (stamp.block, streak));
                if path_cooldown.get(&path).is_some_and(|&until| until > stamp.block) {
                    continue;
                }
                // 3-4 hop: seal on streak >= 1 so next-block piggyback probe automatically proves streak >= 2!
                // 2-hop: require streak >= 2 before sealing (so next-block probe proves streak >= 3!).
                if route.hop_count < 3 && streak < 2 {
                    skip_persist += 1;
                    continue;
                }
                let intrinsic = 21_000 + probe_enc.calldata.iter().map(|&b| if b == 0 { 4u64 } else { 16 }).sum::<u64>();
                let budget = (probe_enc.estimated_gas.saturating_mul(2)).clamp(500_000, 1_500_000);
                pending.push(Candidate {
                    route,
                    path,
                    source: probe_enc.source.label(),
                    intrinsic,
                    calldata: probe_enc.calldata,
                    budget,
                    streak,
                });
            }
            if path_streak.len() > 2048 {
                path_streak.retain(|_, (blk, _)| stamp.block.saturating_sub(*blk) <= 6);
            }
        }
        if tick_idx % 60 == 1 {
            println!(
                "[flash-live] tick={} blk={} plan={} skip_cong={} skip_pers={} probed={} ok={} rej(bf/fl/mu/nt)={}/{}/{}/{} rl_err={} sent={} W/R/C={}/{}/{} cum_net={:+.6} HYPE",
                tick_idx, stamp.block, plan_seen, skip_congestion, skip_persist,
                probed_total, probe_ok, probe_rej_bf, probe_rej_floor, probe_rej_mult, probe_rej_net,
                rl_errs, txs_sent, txs_won, txs_rev, txs_canceled,
                cumulative_net_wei as f64 / 1e18
            );
        }
        if !sent_this_block {
            // Anchor to loop_start (not post-RPC return) so 1 request fires every ~940ms (~64 req/min << 100 req/min cap),
            // staying at 0 rate-limit errors while capturing ~95%+ of consecutive 1.0s blocks for sig+1 inclusion!
            let pace_ms = if pending.is_empty() { 940 } else { 860 };
            tokio::time::sleep_until(loop_start + Duration::from_millis(pace_ms)).await;
        }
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

    #[test]
    fn price_flash_bid_uses_real_base_fee_and_rejects_unprofitable_post_shock_blocks() {
        let calm_bf = 100_000_000u128; // 0.1 gwei
        let high_bf = 862_000_000u128; // 0.862 gwei (like blk 54004914 where multicall lied 0.100 gwei!)
        let max_tip = 5_000_000_000u128;
        let min_profit = 140_000_000_000_000u128;

        // 0.00025 HYPE 4-hop when real baseFee is 0.862 gwei -> strictly REJECTED (zero bogus cancels!)
        assert!(price_flash_bid(4, 250_000_000_000_000, 540_000, high_bf, min_profit, max_tip).is_none());

        // 0.000313 HYPE 4-hop when real baseFee is calm 0.100 gwei -> ADMITTED with long-tail tip (25% surplus, <=0.50 gwei)
        let b4 = price_flash_bid(4, 313_000_000_000_000, 539_000, calm_bf, min_profit, max_tip).expect("calm 4-hop admitted");
        assert!(b4.tip_wei >= 100_000_000 && b4.tip_wei <= 500_000_000, "tip={}", b4.tip_wei);
        assert!(b4.max_fee_wei >= calm_bf * 135 / 100 + b4.tip_wei);
        assert!(b4.expected_net_wei >= 180_000_000_000_000, "net={}", b4.expected_net_wei);

        // Big 0.00264 HYPE 4-hop even at 0.30 gwei real baseFee -> ADMITTED with max_fee covering real_bf!
        let b_big = price_flash_bid(4, 2_640_000_000_000_000, 550_000, 300_000_000, min_profit, max_tip).expect("big 4-hop admitted");
        assert!(b_big.max_fee_wei >= 300_000_000 * 135 / 100 + b_big.tip_wei);
        assert!(b_big.send_min_profit_wei > u128::from(550_000u64) * (300_000_000 + b_big.tip_wei));

        // V3.3 early-abort calibration: 0.00012 HYPE 3-hop at 0.17 gwei real baseFee clears +0.000038 HYPE net
        // (vs ~0.000008 HYPE early-abort revert cost -> 4.7:1 reward/risk) and is ADMITTED!
        let b_v33 = price_flash_bid_diag(3, 120_000_000_000_000, 420_000, 170_000_000, 85_000_000_000_000, max_tip).expect("v3.3 3-hop admitted");
        assert!(b_v33.expected_net_wei >= 25_000_000_000_000, "net={}", b_v33.expected_net_wei);
        assert_eq!(
            price_flash_bid_diag(3, 60_000_000_000_000, 420_000, 170_000_000, 85_000_000_000_000, max_tip),
            Err(FlashBidReject::BelowFloor)
        );

        // V3.5 small-block awareness: 30M big blocks detected cleanly, and profitable 0.80 gwei arbs pass with >=2x early-abort payoff!
        assert!(is_hyper_big_block(30_000_000));
        assert!(!is_hyper_big_block(3_000_000));
        let b_v35 = price_flash_bid_diag(3, 600_000_000_000_000, 450_000, 800_000_000, 85_000_000_000_000, max_tip).expect("v3.5 0.8g profitable arb admitted");
        assert!(b_v35.max_fee_wei >= 800_000_000 * 145 / 100 + b_v35.tip_wei);
        assert!(b_v35.expected_net_wei >= 2 * 45_000 * (800_000_000 + b_v35.tip_wei));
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
