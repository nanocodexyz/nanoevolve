//! Read-only Same-Chain HyperEVM AMM <-> HyperCore L1 BBO Spread Scanner (chain 999).
//!
//! Compares live HyperCore L1 spot order books (via public /info l2Book)
//! against live HyperEVM chain 999 DEX pools (V3 / Algebra / Solidly / V2 sampled
//! via batched Multicall3 with exact on-chain fees) on the SAME chain (0 bridge latency!).
//!
//! Accounts for:
//! - Exact on-chain HyperEVM DEX pool fee (fee() / globalState / factory.getFee) + AMM impact
//! - Real HyperCore spot fees: 4.5 bps taker AND 1.5 bps ALO maker
//! - Real HyperEVM gas cost (live eth_gasPrice * ~220,000 gas * live HYPE/USD)
//! - Multi-size notionals ($100, $500, $2,000) walking actual HyperCore L2 book depth
//! - Real L1Read (0x809/0x80e) & CoreWriter (0x3333...3333) non-atomic settlement constraints

use super::discovery::{
    Call3, discover_with_seeds, multicall3, rpc_call,
};
use crate::{
    cross_chain::{
        planner::{l2_vwap_buy, l2_vwap_sell},
        quote::{LIVE_MAKER_ALO_BPS, LIVE_TAKER_BPS, QUOTE_NOTIONALS_USD},
        shadow::parse_l2_levels,
    },
    graph::PoolGraph,
    limits::addrs,
    types::{PoolData, PoolId},
    venues::univ3::u256_to_f64,
};
use alloy_primitives::{Address, U256, address};
use alloy_sol_types::SolCall;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HL_INFO_URL: &str = "https://api.hyperliquid.xyz/info";
const DEFAULT_EVM_GAS_UNITS: u64 = 220_000;
const BPS_DENOM: f64 = 10_000.0;

const USOL_ADDR: Address = address!("0x068f321fa8fb9f0d135f290ef6a3e2813e1c8a29");
const PURR_ADDR: Address = address!("0x9b498c3c8a0b8cd8ba1d9851d40d186f1872b44e");
const KHYPE_ADDR: Address = address!("0xfd739d4e423301ce9385c1fb8850539d657c296d");
const USDH_ADDR: Address = address!("0x111111a1a0667d36bd57c0a9f569b98057111111");

#[derive(Clone, Copy, Debug)]
pub struct CoreEvmAsset {
    pub symbol: &'static str,
    /// HyperCore spot coin identifier for l2Book (e.g. "@107" for HYPE/USDC).
    pub core_coin: &'static str,
    pub evm_token: Address,
    pub decimals: u8,
}

pub const CORE_EVM_ASSETS: &[CoreEvmAsset] = &[
    CoreEvmAsset { symbol: "WHYPE", core_coin: "@107", evm_token: addrs::WHYPE, decimals: 18 },
    CoreEvmAsset { symbol: "UBTC", core_coin: "@142", evm_token: addrs::UBTC, decimals: 8 },
    CoreEvmAsset { symbol: "UETH", core_coin: "@151", evm_token: addrs::UETH, decimals: 18 },
    CoreEvmAsset { symbol: "USOL", core_coin: "@156", evm_token: USOL_ADDR, decimals: 9 },
    CoreEvmAsset { symbol: "PURR", core_coin: "PURR/USDC", evm_token: PURR_ADDR, decimals: 18 },
    CoreEvmAsset { symbol: "kHYPE", core_coin: "@336", evm_token: KHYPE_ADDR, decimals: 18 },
];

#[derive(Clone, Debug, Serialize)]
pub struct CoreEvmSpreadObs {
    pub tick: usize,
    pub time_ms: u64,
    pub evm_block: u64,
    pub symbol: String,
    pub core_coin: String,
    pub pool: String,
    pub pool_kind: &'static str,
    pub quote_token: &'static str,
    pub pool_fee_bps: f64,
    pub direction: &'static str,
    pub target_notional_usd: f64,
    pub core_bid: f64,
    pub core_ask: f64,
    pub core_exec_vwap: f64,
    pub evm_spot_usd: f64,
    pub evm_exec_usd: f64,
    pub gross_spread_bps: f64,
    pub evm_gas_usd: f64,
    pub net_taker_bps: f64,
    pub net_taker_usd: f64,
    pub net_maker_alo_bps: f64,
    pub net_maker_alo_usd: f64,
    pub settlement_note: &'static str,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CoreEvmSummary {
    pub ticks: usize,
    pub observations: usize,
    pub positive_taker_obs: usize,
    pub positive_maker_obs: usize,
    pub best_taker_bps: f64,
    pub best_maker_bps: f64,
    pub best_taker_usd: f64,
    pub best_maker_usd: f64,
    pub best_asset: String,
    pub per_asset_best_maker_bps: HashMap<String, f64>,
    pub per_asset_best_taker_bps: HashMap<String, f64>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn is_usd_stable(addr: Address) -> Option<&'static str> {
    if addr == addrs::USDC {
        Some("USDC")
    } else if addr == addrs::USDT0 {
        Some("USDT0")
    } else if addr == USDH_ADDR {
        Some("USDH")
    } else {
        None
    }
}

/// Compute executable HyperEVM USD price (including exact pool fee + AMM impact)
/// for buying or selling notional_usd of base_token in pool_idx.
/// Returns (spot_usd, exec_usd, pool_fee_bps, pool_kind, quote_label).
pub fn quote_evm_pool_usd(
    g: &PoolGraph,
    pool_idx: usize,
    base_token: Address,
    notional_usd: f64,
    buy_on_evm: bool,
    hype_usd: f64,
) -> Option<(f64, f64, f64, &'static str, &'static str)> {
    let p = g.pool(PoolId(pool_idx as u16));
    let t0 = g.tokens[p.token0.0 as usize];
    let t1 = g.tokens[p.token1.0 as usize];

    let (base_is_t0, quote_addr, base_dec, quote_dec) = if t0.address == base_token {
        (true, t1.address, t0.decimals, t1.decimals)
    } else if t1.address == base_token {
        (false, t0.address, t1.decimals, t0.decimals)
    } else {
        return None;
    };

    let (quote_usd, quote_label, extra_hop_bps) = if let Some(lbl) = is_usd_stable(quote_addr) {
        (1.0, lbl, 0.0)
    } else if quote_addr == addrs::WHYPE && base_token != addrs::WHYPE && hype_usd > 0.0 {
        (hype_usd, "WHYPE", 5.0)
    } else {
        return None;
    };

    let scale = 10f64.powi(base_dec as i32 - quote_dec as i32);
    let (spot_quote_per_base, fee_ppm, kind, impact_frac) = match p.data {
        PoolData::UniV3(s) => {
            if s.sqrt_price_x96.is_zero() || s.liquidity == 0 {
                return None;
            }
            let sqrt_p = u256_to_f64(s.sqrt_price_x96) / (1u128 << 96) as f64;
            let raw_t1_per_t0 = sqrt_p * sqrt_p;
            let spot_q = if base_is_t0 { raw_t1_per_t0 * scale } else { (1.0 / raw_t1_per_t0) * scale };
            let liq_f = s.liquidity as f64;
            let v_quote_raw = if base_is_t0 { liq_f * sqrt_p } else { liq_f / sqrt_p };
            let v_quote_usd = (v_quote_raw / 10f64.powi(quote_dec as i32)) * quote_usd;
            if !v_quote_usd.is_finite() || v_quote_usd < notional_usd * 2.0 {
                return None;
            }
            (spot_q, s.fee_ppm, "V3", notional_usd / v_quote_usd)
        }
        PoolData::AlgebraV3(s) => {
            if s.v3.sqrt_price_x96.is_zero() || s.v3.liquidity == 0 {
                return None;
            }
            let sqrt_p = u256_to_f64(s.v3.sqrt_price_x96) / (1u128 << 96) as f64;
            let raw_t1_per_t0 = sqrt_p * sqrt_p;
            let spot_q = if base_is_t0 { raw_t1_per_t0 * scale } else { (1.0 / raw_t1_per_t0) * scale };
            let liq_f = s.v3.liquidity as f64;
            let v_quote_raw = if base_is_t0 { liq_f * sqrt_p } else { liq_f / sqrt_p };
            let v_quote_usd = (v_quote_raw / 10f64.powi(quote_dec as i32)) * quote_usd;
            if !v_quote_usd.is_finite() || v_quote_usd < notional_usd * 2.0 {
                return None;
            }
            (spot_q, s.dynamic_fee_ppm, "Algebra", notional_usd / v_quote_usd)
        }
        PoolData::UniV2(s) => {
            if s.reserve0 == 0 || s.reserve1 == 0 {
                return None;
            }
            let (r_base, r_quote) = if base_is_t0 {
                (s.reserve0 as f64 / 10f64.powi(base_dec as i32), s.reserve1 as f64 / 10f64.powi(quote_dec as i32))
            } else {
                (s.reserve1 as f64 / 10f64.powi(base_dec as i32), s.reserve0 as f64 / 10f64.powi(quote_dec as i32))
            };
            let quote_res_usd = r_quote * quote_usd;
            if quote_res_usd < notional_usd * 2.0 || r_base <= 0.0 {
                return None;
            }
            (r_quote / r_base, s.fee_ppm, "V2", notional_usd / quote_res_usd)
        }
        PoolData::Solidly(s) if !s.stable => {
            if s.reserve0 == 0 || s.reserve1 == 0 {
                return None;
            }
            let (r_base, r_quote) = if base_is_t0 {
                (s.reserve0 as f64 / 10f64.powi(base_dec as i32), s.reserve1 as f64 / 10f64.powi(quote_dec as i32))
            } else {
                (s.reserve1 as f64 / 10f64.powi(base_dec as i32), s.reserve0 as f64 / 10f64.powi(quote_dec as i32))
            };
            let quote_res_usd = r_quote * quote_usd;
            if quote_res_usd < notional_usd * 2.0 || r_base <= 0.0 {
                return None;
            }
            (r_quote / r_base, s.fee_ppm, "Solidly", notional_usd / quote_res_usd)
        }
        _ => return None,
    };

    if !spot_quote_per_base.is_finite() || spot_quote_per_base <= 0.0 || fee_ppm >= 1_000_000 {
        return None;
    }
    let spot_usd = spot_quote_per_base * quote_usd;
    let total_fee_frac = fee_ppm as f64 / 1_000_000.0 + extra_hop_bps / BPS_DENOM;
    let exec_usd = if buy_on_evm {
        spot_usd * (1.0 + total_fee_frac + impact_frac)
    } else {
        spot_usd * (1.0 - total_fee_frac - impact_frac).max(1e-9)
    };
    Some((spot_usd, exec_usd, fee_ppm as f64 / 100.0 + extra_hop_bps, kind, quote_label))
}

async fn fetch_core_books(client: &reqwest::Client) -> Result<(HashMap<&'static str, Value>, f64), String> {
    let mut js = tokio::task::JoinSet::new();
    for &a in CORE_EVM_ASSETS {
        let c = client.clone();
        js.spawn(async move {
            let r = c.post(HL_INFO_URL).json(&json!({"type": "l2Book", "coin": a.core_coin})).send().await;
            let b = match r {
                Ok(resp) => resp.json::<Value>().await.ok(),
                Err(_) => None,
            };
            (a.symbol, b)
        });
    }
    let mut map = HashMap::new();
    while let Some(res) = js.join_next().await {
        if let Ok((sym, Some(b))) = res {
            map.insert(sym, b);
        }
    }
    let hype_usd = map
        .get("WHYPE")
        .and_then(|b| {
            let bid = b["levels"][0][0]["px"].as_str()?.parse::<f64>().ok()?;
            let ask = b["levels"][1][0]["px"].as_str()?.parse::<f64>().ok()?;
            Some((bid + ask) * 0.5)
        })
        .unwrap_or(50.0);
    Ok((map, hype_usd))
}

async fn refresh_graph_prices(
    client: &reqwest::Client,
    rpc_url: &str,
    g: &mut PoolGraph,
    relevant_indices: &[usize],
) -> Result<(u64, f64), String> {
    use super::discovery::{feeCall, getReservesCall, globalStateCall, liquidityCall, slot0Call};

    let (blk_res, gp_res) = tokio::join!(
        rpc_call(client, rpc_url, "eth_blockNumber", json!([])),
        rpc_call(client, rpc_url, "eth_gasPrice", json!([]))
    );
    let block = blk_res
        .ok()
        .and_then(|v| v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()))
        .unwrap_or(0);
    let gas_price_wei = gp_res
        .ok()
        .and_then(|v| v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()))
        .unwrap_or(100_000_000);

    let mut calls = Vec::new();
    let mut plan: Vec<(usize, u8)> = Vec::new();
    for &i in relevant_indices {
        let p = g.pool(PoolId(i as u16));
        match p.data {
            PoolData::UniV3(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: slot0Call {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: liquidityCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: feeCall {}.abi_encode().into() });
                plan.push((i, 1));
            }
            PoolData::AlgebraV3(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: globalStateCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: liquidityCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: feeCall {}.abi_encode().into() });
                plan.push((i, 2));
            }
            PoolData::UniV2(_) | PoolData::Solidly(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: getReservesCall {}.abi_encode().into() });
                plan.push((i, 3));
            }
            _ => {}
        }
    }

    let mut all_res = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(180) {
        let r = multicall3(client, rpc_url, chunk.to_vec()).await?;
        all_res.extend(r);
    }

    let mut cursor = 0usize;
    for (idx, kind) in plan {
        match kind {
            1 | 2 => {
                if cursor + 3 > all_res.len() { break; }
                let (r0, r1, r2) = (&all_res[cursor], &all_res[cursor + 1], &all_res[cursor + 2]);
                cursor += 3;
                if r0.success && r0.returnData.len() >= 64 && r1.success && r1.returnData.len() >= 32 {
                    let sqrt = U256::from_be_slice(&r0.returnData[0..32]);
                    let tick = U256::from_be_slice(&r0.returnData[32..64]).as_limbs()[0] as i32;
                    let liq: u128 = U256::from_be_slice(&r1.returnData[0..32]).try_into().unwrap_or(0);
                    if !sqrt.is_zero() && liq > 0 {
                        match &mut g.pool_mut(PoolId(idx as u16)).data {
                            PoolData::UniV3(s) => {
                                s.sqrt_price_x96 = sqrt;
                                s.tick = tick;
                                s.liquidity = liq;
                                if let Some(f) = super::discovery::decode_onchain_fee_ppm(r2, false) {
                                    s.fee_ppm = f;
                                }
                            }
                            PoolData::AlgebraV3(s) => {
                                s.v3.sqrt_price_x96 = sqrt;
                                s.v3.tick = tick;
                                s.v3.liquidity = liq;
                                if let Some(f) = super::discovery::resolve_algebra_fee_ppm(r2, r0) {
                                    s.v3.fee_ppm = f;
                                    s.dynamic_fee_ppm = f;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            3 => {
                if cursor + 1 > all_res.len() { break; }
                let r0 = &all_res[cursor];
                cursor += 1;
                if r0.success && r0.returnData.len() >= 64 {
                    let a: u128 = U256::from_be_slice(&r0.returnData[0..32]).try_into().unwrap_or(0);
                    let b: u128 = U256::from_be_slice(&r0.returnData[32..64]).try_into().unwrap_or(0);
                    if a > 0 && b > 0 {
                        match &mut g.pool_mut(PoolId(idx as u16)).data {
                            PoolData::UniV2(s) => { s.reserve0 = a; s.reserve1 = b; }
                            PoolData::Solidly(s) => { s.reserve0 = a; s.reserve1 = b; }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok((block, gas_price_wei as f64 / 1e18))
}

/// Run the live read-only Same-Chain HyperEVM AMM <-> HyperCore L1 BBO spread scanner.
pub async fn run_core_evm_shadow(
    rpc_url: &str,
    catalog_path: Option<&str>,
    ticks: usize,
    interval_ms: u64,
    log_path: Option<&str>,
) -> Result<CoreEvmSummary, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("hl-mev/0.1")
        .build()
        .map_err(|e| e.to_string())?;

    let extra: Vec<Address> = if let Some(path) = catalog_path {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read catalog: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("parse catalog: {e}"))?
    } else {
        Vec::new()
    };

    let (mut g, _, stats) = discover_with_seeds(&client, rpc_url, 20, 256, &extra).await?;
    let target_tokens: Vec<Address> = CORE_EVM_ASSETS.iter().map(|a| a.evm_token).collect();
    let mut relevant = Vec::new();
    for i in 0..g.pool_count {
        let p = g.pool(PoolId(i as u16));
        let t0 = g.tokens[p.token0.0 as usize].address;
        let t1 = g.tokens[p.token1.0 as usize].address;
        let touches_target = target_tokens.contains(&t0) || target_tokens.contains(&t1);
        let touches_quote = is_usd_stable(t0).is_some()
            || is_usd_stable(t1).is_some()
            || t0 == addrs::WHYPE
            || t1 == addrs::WHYPE;
        if touches_target && touches_quote {
            relevant.push(i);
        }
    }

    let mut log_file = match log_path {
        Some(p) => Some(OpenOptions::new().create(true).append(true).open(p).map_err(|e| e.to_string())?),
        None => None,
    };

    println!("=== HyperEVM AMM <-> HyperCore L1 BBO Scanner (chain 999, 0 bridge latency) ===");
    println!(
        "rpc={} head={} total_pools={} relevant_pools={} assets={} sizes={:?} core_fees=taker:{}bps/maker_alo:{}bps",
        rpc_url,
        stats.head_block,
        g.pool_count,
        relevant.len(),
        CORE_EVM_ASSETS.len(),
        QUOTE_NOTIONALS_USD,
        LIVE_TAKER_BPS,
        LIVE_MAKER_ALO_BPS
    );
    println!("constraints: CoreWriter (0x3333..3333) settles async on next L1 block (~0.2-1s non-atomic); guard with L1Read BBO precompile (0x809/0x80e).");

    let mut summary = CoreEvmSummary {
        best_taker_bps: f64::NEG_INFINITY,
        best_maker_bps: f64::NEG_INFINITY,
        best_taker_usd: f64::NEG_INFINITY,
        best_maker_usd: f64::NEG_INFINITY,
        ..Default::default()
    };

    for tick in 1..=ticks {
        let (books_res, evm_res) = tokio::join!(
            fetch_core_books(&client),
            refresh_graph_prices(&client, rpc_url, &mut g, &relevant)
        );
        let (books, hype_usd) = books_res?;
        let (evm_block, gas_price_hype) = evm_res?;
        let evm_gas_usd = gas_price_hype * DEFAULT_EVM_GAS_UNITS as f64 * hype_usd;
        let t_ms = now_ms();
        summary.ticks += 1;

        let mut tick_best: Vec<CoreEvmSpreadObs> = Vec::new();
        for asset in CORE_EVM_ASSETS {
            let Some(book) = books.get(asset.symbol) else { continue };
            let (bids, bid_n) = parse_l2_levels(book, 0);
            let (asks, ask_n) = parse_l2_levels(book, 1);
            if bid_n == 0 || ask_n == 0 { continue; }
            let core_bid = bids[0].px;
            let core_ask = asks[0].px;
            let core_mid = (core_bid + core_ask) * 0.5;
            if !core_mid.is_finite() || core_mid <= 0.0 { continue; }

            for &target_usd in &QUOTE_NOTIONALS_USD {
                let qty = target_usd / core_mid;
                let (vwap_sell_core, filled_sell) = l2_vwap_sell(&bids, bid_n, qty);
                let (vwap_buy_core, filled_buy) = l2_vwap_buy(&asks, ask_n, qty);

                let mut best_obs: Option<CoreEvmSpreadObs> = None;
                for &pi in &relevant {
                    for buy_on_evm in [true, false] {
                        let (core_vwap, filled) = if buy_on_evm {
                            (vwap_sell_core, filled_sell)
                        } else {
                            (vwap_buy_core, filled_buy)
                        };
                        if filled < qty * 0.99 || core_vwap <= 0.0 { continue; }
                        let Some((spot_usd, exec_usd, fee_bps, kind, q_lbl)) =
                            quote_evm_pool_usd(&g, pi, asset.evm_token, target_usd, buy_on_evm, hype_usd)
                        else {
                            continue;
                        };
                        if spot_usd < core_mid * 0.65 || spot_usd > core_mid * 1.35 {
                            continue;
                        }
                        let gross_bps = if buy_on_evm {
                            (core_vwap / exec_usd - 1.0) * BPS_DENOM
                        } else {
                            (exec_usd / core_vwap - 1.0) * BPS_DENOM
                        };
                        let gas_bps = evm_gas_usd / target_usd * BPS_DENOM;
                        let net_taker_bps = gross_bps - LIVE_TAKER_BPS - gas_bps;
                        let net_maker_bps = gross_bps - LIVE_MAKER_ALO_BPS - gas_bps;
                        let net_taker_usd = target_usd * net_taker_bps / BPS_DENOM;
                        let net_maker_usd = target_usd * net_maker_bps / BPS_DENOM;

                        let obs = CoreEvmSpreadObs {
                            tick,
                            time_ms: t_ms,
                            evm_block,
                            symbol: asset.symbol.to_string(),
                            core_coin: asset.core_coin.to_string(),
                            pool: format!("{:#x}", g.pool(PoolId(pi as u16)).address),
                            pool_kind: kind,
                            quote_token: q_lbl,
                            pool_fee_bps: fee_bps,
                            direction: if buy_on_evm { "buy_evm_sell_core" } else { "buy_core_sell_evm" },
                            target_notional_usd: target_usd,
                            core_bid,
                            core_ask,
                            core_exec_vwap: core_vwap,
                            evm_spot_usd: spot_usd,
                            evm_exec_usd: exec_usd,
                            gross_spread_bps: gross_bps,
                            evm_gas_usd,
                            net_taker_bps,
                            net_taker_usd,
                            net_maker_alo_bps: net_maker_bps,
                            net_maker_alo_usd: net_maker_usd,
                            settlement_note: "non_atomic_corewriter_async_1_l1_block",
                        };
                        if best_obs.as_ref().is_none_or(|b| obs.net_maker_alo_bps > b.net_maker_alo_bps) {
                            best_obs = Some(obs);
                        }
                    }
                }
                if let Some(obs) = best_obs {
                    summary.observations += 1;
                    if obs.net_taker_bps > 0.0 { summary.positive_taker_obs += 1; }
                    if obs.net_maker_alo_bps > 0.0 { summary.positive_maker_obs += 1; }
                    if obs.net_taker_bps > summary.best_taker_bps {
                        summary.best_taker_bps = obs.net_taker_bps;
                        summary.best_taker_usd = obs.net_taker_usd;
                        summary.best_asset = obs.symbol.clone();
                    }
                    if obs.net_maker_alo_bps > summary.best_maker_bps {
                        summary.best_maker_bps = obs.net_maker_alo_bps;
                        summary.best_maker_usd = obs.net_maker_alo_usd;
                    }
                    summary
                        .per_asset_best_taker_bps
                        .entry(obs.symbol.clone())
                        .and_modify(|v| *v = v.max(obs.net_taker_bps))
                        .or_insert(obs.net_taker_bps);
                    summary
                        .per_asset_best_maker_bps
                        .entry(obs.symbol.clone())
                        .and_modify(|v| *v = v.max(obs.net_maker_alo_bps))
                        .or_insert(obs.net_maker_alo_bps);
                    if let Some(f) = &mut log_file {
                        let _ = writeln!(f, "{}", serde_json::to_string(&obs).unwrap_or_default());
                    }
                    tick_best.push(obs);
                }
            }
        }

        tick_best.sort_by(|a, b| b.net_maker_alo_bps.partial_cmp(&a.net_maker_alo_bps).unwrap_or(std::cmp::Ordering::Equal));
        println!(
            "tick={tick:2}/{ticks} blk={evm_block} hype_usd={hype_usd:.2} evm_gas_usd={evm_gas_usd:.4} obs={}",
            tick_best.len()
        );
        for o in tick_best.iter().take(4) {
            println!(
                "  {:5} {:17} sz={:<4.0}usd {:7}/{:<5} fee={:4.1}bps gross={:+6.2}bps taker={:+6.2}bps ({:+.3}usd) maker_alo={:+6.2}bps ({:+.3}usd)",
                o.symbol, o.direction, o.target_notional_usd, o.pool_kind, o.quote_token,
                o.pool_fee_bps, o.gross_spread_bps, o.net_taker_bps, o.net_taker_usd,
                o.net_maker_alo_bps, o.net_maker_alo_usd
            );
        }
        if tick < ticks && interval_ms > 0 {
            tokio::time::sleep(Duration::from_millis(interval_ms)).await;
        }
    }

    println!(
        "SUMMARY ticks={} obs={} pos_taker={} pos_maker={} best_taker={:+.2}bps ({:+.3}usd {}) best_maker_alo={:+.2}bps ({:+.3}usd)",
        summary.ticks, summary.observations, summary.positive_taker_obs, summary.positive_maker_obs,
        summary.best_taker_bps, summary.best_taker_usd, summary.best_asset,
        summary.best_maker_bps, summary.best_maker_usd
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PoolEntry, UniV3State};

    #[test]
    fn quote_evm_pool_usd_computes_exact_fee_and_impact() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let sqrt_p = (60.0_f64 / 1e12).sqrt() * (1u128 << 96) as f64;
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(7),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: U256::from(sqrt_p as u128),
                liquidity: 10_000_000_000_000_000_000u128,
                tick: 0,
                fee_ppm: 500,
                tick_spacing: 10,
                ..Default::default()
            }),
        });
        let (spot, buy_exec, fee_bps, kind, lbl) = quote_evm_pool_usd(&g, 0, addrs::WHYPE, 500.0, true, 60.0).unwrap();
        assert!((spot - 60.0).abs() < 0.05, "spot={spot}");
        assert!((fee_bps - 5.0).abs() < 1e-6);
        assert_eq!(kind, "V3");
        assert_eq!(lbl, "USDC");
        assert!(buy_exec > spot * 1.00049);
        let (_, sell_exec, _, _, _) = quote_evm_pool_usd(&g, 0, addrs::WHYPE, 500.0, false, 60.0).unwrap();
        assert!(sell_exec < spot * 0.99951);
    }
}
