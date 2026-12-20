//! HyperEVM (chain 999) wallet inspection, FlashArbHL deployment, eth_call verification,
//! and flash-loan-backed live PGA execution loop.

use super::cycles::Cycles;
use super::snapshot::Sampler;
use crate::graph::PoolGraph;
use crate::landing::safety::{SafetyGuard, SendMode};
use crate::landing::settle::{Journal, Pending, quantity};
use crate::limits::{CHAIN_ID, addrs};
use crate::live::discovery::{CORE_FLASH_TOKENS, Call3, LiveFlashLiquidity, balanceOfCall, build_rpc_client, discover_live_graph, multicall3, rpc_call};
use crate::strategy::StrategyParams;
use crate::types::*;
use crate::venues::encode::{BASE_GAS, FlashSource, FullL1Guard, encode_execute_flash, flash_fee_wei, flash_gas_overhead, select_flash_source, step_gas};
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use serde_json::json;

const FLASH_ARB_JSON: &str = include_str!("../../../contracts/out/FlashArbHL.json");

#[derive(Clone)]
pub struct LiveConfig {
    pub rpc: String,
    pub executor: Option<Address>,
    pub key_hex: Option<String>,
    pub data_dir: String,
    pub lookback_blocks: u64,
    pub max_blocks: usize,
    pub max_pools: usize,
    pub send: bool,
    pub max_daily_loss_hype: f64,
    pub max_priority_gwei: f64,
}

#[derive(Clone, Debug, Default)]
pub struct LiveSummary {
    pub blocks_seen: usize,
    pub pools_discovered: usize,
    pub opportunities: usize,
    pub verified_ok: usize,
    pub verified_revert: usize,
    pub txs_sent: usize,
    pub txs_landed: usize,
    pub total_net_wei: i128,
}

#[derive(Clone, Debug)]
pub struct EncodedFlashRoute {
    pub source: FlashSource,
    pub lender: Address,
    pub start_token: Address,
    pub amount_in: U256,
    pub gross_profit_wei: U256,
    pub flash_fee_wei: U256,
    pub estimated_gas: u64,
    pub calldata: Bytes,
}

pub fn route_to_flash_calldata(graph: &PoolGraph, route: &PlannedRoute, flash_liq: &LiveFlashLiquidity, min_profit_wei: U256) -> Option<EncodedFlashRoute> {
    route_to_flash_calldata_guarded(graph, route, flash_liq, min_profit_wei, false)
}

/// Encode a planned flash-loan route, optionally attaching 32-byte per-pool state guards in `Step.extra`
/// (`sqrtPriceX96` for V3/Algebra, `(reserve0 << 112) | reserve1` for V2/Solidly) so FlashArbHL V3
/// reverts in ~30-35k gas instead of ~400k gas whenever any pool in the path has already been traded.
pub fn route_to_flash_calldata_guarded(
    graph: &PoolGraph,
    route: &PlannedRoute,
    flash_liq: &LiveFlashLiquidity,
    min_profit_wei: U256,
    with_pool_guards: bool,
) -> Option<EncodedFlashRoute> {
    if route.hop_count == 0 || route.expected_out <= route.amount_in {
        return None;
    }
    let first_edge = graph.edges[route.edges[0] as usize];
    let start_token = graph.tokens[first_edge.from_token.0 as usize].address;
    let first_kind = graph.pool(first_edge.pool_id).data.kind();

    let mut steps = Vec::with_capacity(route.hop_count);
    let mut is_pure_evm = true;
    let mut est_gas = BASE_GAS;

    for i in 0..route.hop_count {
        let e = graph.edges[route.edges[i] as usize];
        let p = graph.pool(e.pool_id);
        let tin = graph.tokens[e.from_token.0 as usize].address;
        let tout = graph.tokens[e.to_token.0 as usize].address;
        let (kind_u8, fee_ppm, extra) = match &p.data {
            PoolData::Quoted(_) => match p.address {
                crate::venues::oracle::HYPE_USDC | crate::venues::oracle::HYPE_USDT => (7u8, 0u32, Vec::new()),
                crate::venues::oracle::WOO => (8u8, 0u32, Vec::new()),
                _ => return None,
            },
            PoolData::UniV2(s) => {
                let ex = if with_pool_guards && s.reserve0 > 0 && s.reserve1 > 0 {
                    ((U256::from(s.reserve0) << 112usize) | U256::from(s.reserve1)).to_be_bytes::<32>().to_vec()
                } else {
                    Vec::new()
                };
                (0u8, s.fee_ppm, ex)
            }
            PoolData::UniV3(s) => {
                // Skip exact sqrtPriceX96 guard on L1-oracle V3-ABI pools (low32==0) and the 2 high-traffic
                // retail WHYPE/USDC hub pools (0x12df, 0x6c9a) so harmless retail ticks don't falsely abort
                // profitable long-tail routes while long-tail legs still early-abort rival-taken arbs in ~42k gas.
                const BUSY_HUB_POOLS: [Address; 2] = [
                    alloy_primitives::address!("12df9913e9e08453440e3c4b1ae73819160b513e"),
                    alloy_primitives::address!("6c9a33e3b592c0d65b3ba59355d5be0d38259285"),
                ];
                let is_oracle_v3 = (s.sqrt_price_x96.as_limbs()[0] & 0xffff_ffff) == 0;
                let is_busy_hub = BUSY_HUB_POOLS.contains(&p.address);
                let ex = if with_pool_guards && !s.sqrt_price_x96.is_zero() && !is_oracle_v3 && !is_busy_hub {
                    s.sqrt_price_x96.to_be_bytes::<32>().to_vec()
                } else {
                    Vec::new()
                };
                (1u8, s.fee_ppm, ex)
            }
            PoolData::AlgebraV3(s) => {
                let is_oracle_v3 = (s.v3.sqrt_price_x96.as_limbs()[0] & 0xffff_ffff) == 0;
                let ex = if with_pool_guards && !s.v3.sqrt_price_x96.is_zero() && !is_oracle_v3 {
                    s.v3.sqrt_price_x96.to_be_bytes::<32>().to_vec()
                } else {
                    Vec::new()
                };
                (2u8, s.dynamic_fee_ppm, ex)
            }
            PoolData::Solidly(s) => {
                let mut ex = vec![u8::from(s.stable)];
                if with_pool_guards && s.reserve0 > 0 && s.reserve1 > 0 {
                    ex.extend_from_slice(&((U256::from(s.reserve0) << 112usize) | U256::from(s.reserve1)).to_be_bytes::<32>());
                }
                (3u8, s.fee_ppm, ex)
            }
            PoolData::Erc4626(_) => {
                is_pure_evm = false;
                (4u8, 0u32, Vec::new())
            }
            _ => {
                return None;
            }
        };
        est_gas += step_gas(p.data.kind()) as u64;
        steps.push((kind_u8, p.address, tin, tout, e.zero_for_one, fee_ppm, U256::ZERO, extra));
    }

    let liq = flash_liq.for_token(start_token);
    let source = select_flash_source(first_kind, steps.len(), is_pure_evm, route.amount_in, liq);
    let fee = flash_fee_wei(source, route.amount_in);
    let gross = route.expected_out - route.amount_in;
    if gross <= fee {
        return None;
    }
    est_gas += flash_gas_overhead(source) as u64;
    let lender = source.default_lender();
    let calldata = encode_execute_flash(source, lender, start_token, route.amount_in, min_profit_wei, FullL1Guard::default(), &steps);
    Some(EncodedFlashRoute {
        source,
        lender,
        start_token,
        amount_in: route.amount_in,
        gross_profit_wei: gross,
        flash_fee_wei: fee,
        estimated_gas: est_gas,
        calldata,
    })
}

fn sign_eip1559_raw(
    signer: &PrivateKeySigner,
    nonce: u64,
    to: TxKind,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    input: Bytes,
) -> Result<Vec<u8>, String> {
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to,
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

pub async fn verify_flash_eth_call(client: &reqwest::Client, rpc: &str, from: Address, executor: Address, calldata: &[u8]) -> Result<u64, String> {
    let call_obj =
        serde_json::json!({"from": format!("{from:#x}"), "to": format!("{executor:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(calldata))});
    let result = rpc_call(client, rpc, "eth_call", json!([call_obj.clone(), "latest"])).await?;
    if result.as_str() != Some("0x") {
        return Err("unexpected executor return".into());
    }
    let gas_val = rpc_call(client, rpc, "eth_estimateGas", serde_json::json!([call_obj])).await?;
    let gas_hex = gas_val.as_str().ok_or("estimateGas: non-string")?;
    u64::from_str_radix(gas_hex.trim_start_matches("0x"), 16).map_err(|e| format!("gas hex: {e}"))
}

/// Real on-chain eth_call verification using HyperEVM state overrides to inject Solar-compiled FlashArbHL
/// runtime bytecode (owner immutable = 0x0) so shadow/dry-run proves real flash-loan execution before deploy!
pub async fn verify_flash_state_override(client: &reqwest::Client, rpc: &str, calldata: &[u8]) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_str(FLASH_ARB_JSON).map_err(|e| format!("json: {e}"))?;
    let rt_hex = v["deployedBytecode"].as_str().ok_or("missing deployedBytecode")?;
    let sim_addr = "0x000000000000000000000000000000000000f1a5";
    let call_obj = serde_json::json!({"from": "0x0000000000000000000000000000000000000000", "to": sim_addr, "data": format!("0x{}", alloy_primitives::hex::encode(calldata))});
    let overrides = serde_json::json!({ sim_addr: { "code": rt_hex } });
    let result = rpc_call(client, rpc, "eth_call", json!([call_obj, "latest", overrides])).await?;
    if result.as_str() != Some("0x") {
        return Err("unexpected override return".into());
    }
    Ok(())
}

pub async fn inspect_wallet(rpc: &str, addr: Address) -> Result<(), String> {
    let client = build_rpc_client()?;
    let bal_val = rpc_call(&client, rpc, "eth_getBalance", serde_json::json!([format!("{addr:#x}"), "latest"])).await?;
    let nonce_val = rpc_call(&client, rpc, "eth_getTransactionCount", serde_json::json!([format!("{addr:#x}"), "latest"])).await?;
    let blk_val = rpc_call(&client, rpc, "eth_blockNumber", serde_json::json!([])).await?;

    let hype_wei = U256::from_str_radix(bal_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or_default();
    let nonce = u64::from_str_radix(nonce_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    let blk = u64::from_str_radix(blk_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);

    let calls: Vec<Call3> = CORE_FLASH_TOKENS
        .iter()
        .map(|&(_, tok, _)| Call3 { target: tok, allowFailure: true, callData: Bytes::from(balanceOfCall { who: addr }.abi_encode()) })
        .collect();
    let erc_res = multicall3(&client, rpc, calls).await.unwrap_or_default();

    println!("[hl-mev wallet] {addr:#x} @ HyperEVM block {blk} (chain {CHAIN_ID})");
    println!("  HYPE (native): {:.6}  nonce={nonce}", crate::venues::univ3::u256_to_f64(hype_wei) / 1e18);
    for (i, &(sym, _, dec)) in CORE_FLASH_TOKENS.iter().enumerate() {
        let bal = erc_res.get(i).filter(|r| r.success && r.returnData.len() >= 32).map(|r| U256::from_be_slice(&r.returnData[..32])).unwrap_or_default();
        let human = crate::venues::univ3::u256_to_f64(bal) / 10f64.powi(dec as i32);
        println!("  {sym:6}: {human:.6}");
    }

    if let Ok(resp) =
        client.post("https://api.hyperliquid.xyz/info").json(&serde_json::json!({"type": "clearinghouseState", "user": format!("{addr:#x}")})).send().await
    {
        if let Ok(v) = resp.json::<serde_json::Value>().await {
            let acct = v.get("marginSummary").and_then(|m| m.get("accountValue")).and_then(|x| x.as_str()).unwrap_or("0");
            let wd = v.get("withdrawable").and_then(|x| x.as_str()).unwrap_or("0");
            println!("  HyperCore Perp: accountValue=${acct} withdrawable=${wd}");
        }
    }
    if let Ok(resp) =
        client.post("https://api.hyperliquid.xyz/info").json(&serde_json::json!({"type": "spotClearinghouseState", "user": format!("{addr:#x}")})).send().await
    {
        if let Ok(v) = resp.json::<serde_json::Value>().await {
            let bals = v.get("balances").and_then(|b| b.as_array()).map(|a| a.len()).unwrap_or(0);
            println!("  HyperCore Spot: {bals} non-zero balances");
        }
    }
    Ok(())
}

pub async fn deploy_executor(rpc: &str, key_hex: Option<&str>, send: bool) -> Result<Option<Address>, String> {
    let client = build_rpc_client()?;
    let v: serde_json::Value = serde_json::from_str(FLASH_ARB_JSON).map_err(|e| format!("FlashArbHL.json: {e}"))?;
    let init_hex = v["bytecode"].as_str().ok_or("missing bytecode in FlashArbHL.json")?;
    let init_bytes = alloy_primitives::hex::decode(init_hex.trim_start_matches("0x")).map_err(|e| format!("bytecode hex: {e}"))?;

    let signer = match key_hex {
        Some(k) if !k.is_empty() => Some(k.trim().parse::<PrivateKeySigner>().map_err(|_| "invalid signing key")?),
        _ => None,
    };
    let from = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);

    let gp_val = rpc_call(&client, rpc, "eth_gasPrice", serde_json::json!([])).await?;
    let gas_price = u128::from_str_radix(gp_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(100_000_000);
    let est_val = rpc_call(
        &client,
        rpc,
        "eth_estimateGas",
        serde_json::json!([{"from": format!("{from:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(&init_bytes))}]),
    )
    .await?;
    let gas_est = u64::from_str_radix(est_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(2_500_000);
    let cost_hype = (gas_est as f64 * gas_price as f64) / 1e18;

    println!(
        "[hl-mev deploy] FlashArbHL initcode={} bytes, est_gas={}, gas_price={:.3} gwei, est_cost={:.6} HYPE, from={from:#x}",
        init_bytes.len(),
        gas_est,
        gas_price as f64 / 1e9,
        cost_hype
    );
    if !send {
        println!("[hl-mev deploy] ESTIMATE ONLY (no transaction signed or submitted)");
        return Ok(None);
    }
    let signer = signer.ok_or("deployment requires a signer")?;
    let nonce_val = rpc_call(&client, rpc, "eth_getTransactionCount", serde_json::json!([format!("{from:#x}"), "pending"])).await?;
    let nonce = u64::from_str_radix(nonce_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
    let gas_limit = gas_est.saturating_mul(125) / 100;
    let max_fee = gas_price.saturating_mul(2).max(200_000_000);
    let raw = sign_eip1559_raw(&signer, nonce, TxKind::Create, gas_limit, max_fee, 100_000_000, Bytes::from(init_bytes))?;
    let hash_val = rpc_call(&client, rpc, "eth_sendRawTransaction", serde_json::json!([format!("0x{}", alloy_primitives::hex::encode(&raw))])).await?;
    let tx_hash = hash_val.as_str().unwrap_or("").to_string();
    println!("[hl-mev deploy] sent tx={tx_hash}, waiting for receipt...");

    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Ok(rc) = rpc_call(&client, rpc, "eth_getTransactionReceipt", serde_json::json!([tx_hash])).await {
            if let Some(ca) = rc.get("contractAddress").and_then(|v| v.as_str()) {
                let deployed: Address = ca.parse().map_err(|e| format!("addr: {e}"))?;
                println!("[hl-mev deploy] DEPLOYED FlashArbHL at {deployed:#x} (status={})", rc["status"]);
                return Ok(Some(deployed));
            }
        }
    }
    Err(format!("timed out waiting for deploy receipt {tx_hash}"))
}

async fn check_executor(client: &reqwest::Client, rpc: &str, owner: Address, executor: Address) -> Result<(), String> {
    let artifact: serde_json::Value = serde_json::from_str(FLASH_ARB_JSON).map_err(|e| e.to_string())?;
    let init = artifact["bytecode"].as_str().ok_or("missing executor initcode")?;
    // Compare the actual runtime including the constructor's owner immutable.
    let (code, expected) = tokio::try_join!(
        rpc_call(client, rpc, "eth_getCode", json!([executor, "latest"])),
        rpc_call(client, rpc, "eth_call", json!([{"from":owner,"data":init},"latest"]))
    )?;
    if code.as_str().is_none_or(|s| s.len() < 100) || code != expected {
        return Err("deployed executor or owner mismatch".into());
    }
    Ok(())
}

fn now() -> Result<u64, String> {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).map_err(|e| e.to_string())
}

fn check_settings(cfg: &LiveConfig) -> Result<(), String> {
    if !(2..=48).contains(&cfg.max_pools) || !cfg.max_priority_gwei.is_finite() || cfg.max_priority_gwei < 0.0 {
        return Err("invalid pool or fee limit".into());
    }
    if cfg.send {
        if cfg.executor.is_none_or(|e| e.is_zero()) || cfg.key_hex.as_ref().is_none_or(|k| k.trim().is_empty()) {
            return Err("send requires a signer and deployed executor".into());
        }
        if !cfg.max_daily_loss_hype.is_finite() || cfg.max_daily_loss_hype <= 0.0 || cfg.max_daily_loss_hype > 1.0 {
            return Err("set an explicit positive daily loss cap of at most 1 HYPE".into());
        }
        let url = reqwest::Url::parse(&cfg.rpc).map_err(|_| "invalid RPC URL")?;
        if url.host_str().is_none_or(|h| h.trim_end_matches('.').ends_with("hyperliquid.xyz")) {
            return Err("the public HyperEVM RPC does not provide protected bundles".into());
        }
    }
    Ok(())
}

/// Reconcile first, including after a restart. At most one outstanding nonce;
/// a timeout, unknown submission outcome or missing receipt stops the sender.
async fn reconcile(j: &mut Journal, client: &reqwest::Client, rpc: &str, summary: &mut LiveSummary) -> Result<(), String> {
    let Some(pending) = j.pending else {
        return Ok(());
    };
    for _ in 0..15 {
        if let Some(r) = j.reconcile(client, rpc).await? {
            summary.txs_landed += 1;
            summary.total_net_wei = summary.total_net_wei.checked_add(r.net_wei).ok_or("PnL overflow")?;
            println!(
                "RECEIPT tx={} block={} success={} whype_delta_wei={} gas_wei={} net_wei={}",
                r.hash, r.block, r.success, r.whype_delta_wei, r.gas_wei, r.net_wei
            );
            if !r.success || r.net_wei <= 0 {
                return Err("stopping after nonprofitable receipt".into());
            }
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Err(format!("pending {}; no replacement or further submissions", pending.hash))
}

pub async fn run_live(cfg: &LiveConfig, params: &StrategyParams) -> Result<LiveSummary, String> {
    check_settings(cfg)?;
    let client = build_rpc_client()?;
    if quantity(&rpc_call(&client, &cfg.rpc, "eth_chainId", json!([])).await?)? != CHAIN_ID {
        return Err("wrong chain".into());
    }
    let signer =
        cfg.key_hex.as_deref().filter(|k| !k.trim().is_empty()).map(|k| k.trim().parse::<PrivateKeySigner>()).transpose().map_err(|_| "invalid key")?;
    let from = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);
    let mut summary = LiveSummary::default();
    let dir = std::path::Path::new(&cfg.data_dir);
    let mut journal = if cfg.send { Some(Journal::open(dir, from)?) } else { None };
    if let Some(j) = journal.as_mut() {
        reconcile(j, &client, &cfg.rpc, &mut summary).await?;
    }
    if let Some(executor) = cfg.executor {
        check_executor(&client, &cfg.rpc, from, executor).await?;
    }
    let mut safety = SafetyGuard::new(params);
    safety.mode = if cfg.send { SendMode::Live } else { SendMode::DryRun };
    safety.daily_loss_cap_wei = (cfg.max_daily_loss_hype * 1e18) as u128;
    safety.kill_switch_path = format!("{}/KILL_SWITCH", cfg.data_dir);

    let (mut graph, flash_liq, _) = discover_live_graph(&client, &cfg.rpc, cfg.lookback_blocks, cfg.max_pools).await?;
    super::quoted::add_markets(&mut graph)?;
    let cycles = Cycles::new(&graph)?;
    let sampler = Sampler::new(&graph)?;
    summary.pools_discovered = graph.pool_count;
    let mut last = 0;
    while cfg.max_blocks == 0 || summary.blocks_seen < cfg.max_blocks {
        if safety.is_killed() || dir.join("KILL").exists() {
            break;
        }
        let started = tokio::time::Instant::now();
        let snapshot = sampler.read(&client, &cfg.rpc, &mut graph, &[], 0).await?;
        let head = snapshot.stamp.block;
        if head > last {
            last = head;
            summary.blocks_seen += 1;
            let plan = cycles.rank(&graph, snapshot.stamp.base_fee);
            summary.opportunities += plan.count;
            for i in 0..plan.count {
                let route = &plan.routes[i];
                let fees = plan.fees[i];
                let Some(enc) = route_to_flash_calldata(&graph, route, &flash_liq, U256::from(fees.min_profit)) else {
                    continue;
                };
                if enc.start_token != addrs::WHYPE || matches!(enc.source, FlashSource::SelfFunded | FlashSource::HyperLend) {
                    continue;
                }
                let Some(exec_addr) = cfg.executor else {
                    match verify_flash_state_override(&client, &cfg.rpc, &enc.calldata).await {
                        Ok(()) => {
                            summary.verified_ok += 1;
                            println!("SHADOW_OK block={head} min_profit_wei={} tip_per_gas={}", fees.min_profit, fees.tip);
                        }
                        Err(_) => summary.verified_revert += 1,
                    }
                    continue;
                };
                let sim_gas = match verify_flash_eth_call(&client, &cfg.rpc, from, exec_addr, &enc.calldata).await {
                    Ok(g) if (21_000..=fees.gas_limit).contains(&g) => g,
                    _ => {
                        summary.verified_revert += 1;
                        continue;
                    }
                };
                summary.verified_ok += 1;
                let (Some(j), Some(s)) = (journal.as_mut(), signer.as_ref()) else {
                    continue;
                };
                if safety.check(true, fees.tip, cfg.max_priority_gwei).is_some() {
                    continue;
                }
                // A successful call is not a fill, and a transaction hash is
                // not a win. Book a reservation before the existing submission.
                let (nonce, pending_nonce, latest, balance) = tokio::try_join!(
                    rpc_call(&client, &cfg.rpc, "eth_getTransactionCount", json!([from, "latest"])),
                    rpc_call(&client, &cfg.rpc, "eth_getTransactionCount", json!([from, "pending"])),
                    rpc_call(&client, &cfg.rpc, "eth_getBlockByNumber", json!(["latest", false])),
                    rpc_call(&client, &cfg.rpc, "eth_getBalance", json!([from, "latest"]))
                )?;
                let nonce = quantity(&nonce)?;
                if nonce != quantity(&pending_nonce)? {
                    return Err("unresolved account nonce".into());
                }
                if latest["hash"] != json!(snapshot.stamp.hash) || started.elapsed().as_millis() >= 1000 {
                    break;
                }
                let balance: U256 = serde_json::from_value(balance).map_err(|_| "invalid gas balance")?;
                if balance < U256::from(fees.min_profit - 1) {
                    return Err("insufficient gas balance".into());
                }
                let raw = sign_eip1559_raw(s, nonce, TxKind::Call(exec_addr), fees.gas_limit, fees.max_fee.into(), fees.tip.into(), enc.calldata)?;
                let hash = alloy_primitives::keccak256(&raw);
                if safety.is_killed() || dir.join("KILL").exists() {
                    return Err("kill switch active".into());
                }
                j.reserve(
                    Pending { hash, from, executor: exec_addr, nonce, submitted_at: now()?, gas_limit: fees.gas_limit, max_fee: fees.max_fee, tip: fees.tip },
                    safety.daily_loss_cap_wei,
                )?;
                let h = rpc_call(&client, &cfg.rpc, "eth_sendRawTransaction", serde_json::json!([format!("0x{}", alloy_primitives::hex::encode(&raw))]))
                    .await
                    .map_err(|_| format!("submission outcome unknown; reconciling {hash} before any further send"))?;
                if h != json!(hash) {
                    return Err(format!("transaction hash mismatch; outstanding {hash}"));
                }
                summary.txs_sent += 1;
                println!("SUBMITTED tx={hash} sim_gas={sim_gas} reserved_wei={}", fees.min_profit - 1);
                reconcile(j, &client, &cfg.rpc, &mut summary).await?;
                // A pilot invocation may emit just one transaction.
                return Ok(summary);
            }
        }
        tokio::time::sleep_until(started + std::time::Duration::from_millis(900)).await;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_TICKS_PER_POOL;
    #[test]
    fn route_to_flash_calldata_selects_callback_v3() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let _ = g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x11),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: U256::from(1u128 << 96),
                liquidity: 1_000_000_000_000,
                tick: 0,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 0,
                ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
            }),
        });
        let _ = g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x22),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: U256::from(1u128 << 96),
                liquidity: 1_000_000_000_000,
                tick: 0,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 0,
                ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
            }),
        });
        let mut route = PlannedRoute::default();
        route.edges[0] = 0;
        route.edges[1] = 3;
        route.hop_count = 2;
        route.amount_in = U256::from(1_000_000_000_000_000_000u128);
        route.expected_out = U256::from(1_050_000_000_000_000_000u128);
        let enc = route_to_flash_calldata(&g, &route, &LiveFlashLiquidity::default(), U256::from(1u64)).expect("encoded");
        assert_eq!(enc.source, FlashSource::CallbackV3);
        assert_eq!(enc.flash_fee_wei, U256::ZERO);
        assert!(enc.calldata.len() > 128);
    }
}
