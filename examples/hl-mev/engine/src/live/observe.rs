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
