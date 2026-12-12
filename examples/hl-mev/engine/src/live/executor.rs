//! HyperEVM (chain 999) wallet inspection, FlashArbHL deployment, eth_call verification,
//! and flash-loan-backed live PGA execution loop.

use crate::graph::PoolGraph;
use crate::landing::ledger::{Ledger, LedgerEntry};
use crate::landing::pga::PgaModel;
use crate::landing::safety::{SafetyGuard, SendMode};
use crate::limits::{CHAIN_ID, addrs};
use crate::live::discovery::{CORE_FLASH_TOKENS, Call3, LiveFlashLiquidity, balanceOfCall, build_rpc_client, discover_live_graph, multicall3, rpc_call};
use crate::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
use crate::types::*;
use crate::venues::encode::{BASE_GAS, FlashSource, FullL1Guard, encode_execute_flash, flash_fee_wei, flash_gas_overhead, select_flash_source, step_gas};
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;

const FLASH_ARB_JSON: &str = include_str!("../../../contracts/out/FlashArbHL.json");

#[derive(Clone, Debug)]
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

pub fn route_to_flash_calldata(
    graph: &PoolGraph,
    route: &PlannedRoute,
    flash_liq: &LiveFlashLiquidity,
    min_profit_wei: U256,
) -> Option<EncodedFlashRoute> {
    if route.hop_count == 0 || route.expected_out <= route.amount_in { return None; }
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
            PoolData::UniV2(s) => (0u8, s.fee_ppm, Vec::new()),
            PoolData::UniV3(s) => (1u8, s.fee_ppm, Vec::new()),
            PoolData::AlgebraV3(s) => (2u8, s.dynamic_fee_ppm, Vec::new()),
            PoolData::Solidly(s) => (3u8, s.fee_ppm, vec![u8::from(s.stable)]),
            PoolData::Erc4626(_) => { is_pure_evm = false; (4u8, 0u32, Vec::new()) }
            _ => { return None; }
        };
        est_gas += step_gas(p.data.kind()) as u64;
        steps.push((kind_u8, p.address, tin, tout, e.zero_for_one, fee_ppm, U256::ZERO, extra));
    }

    let liq = flash_liq.for_token(start_token);
    let source = select_flash_source(first_kind, steps.len(), is_pure_evm, route.amount_in, liq);
    let fee = flash_fee_wei(source, route.amount_in);
    let gross = route.expected_out - route.amount_in;
    if gross <= fee { return None; }
    est_gas += flash_gas_overhead(source) as u64;
    let lender = source.default_lender();
    let calldata = encode_execute_flash(source, lender, start_token, route.amount_in, min_profit_wei, FullL1Guard::default(), &steps);
    Some(EncodedFlashRoute { source, lender, start_token, amount_in: route.amount_in, gross_profit_wei: gross, flash_fee_wei: fee, estimated_gas: est_gas, calldata })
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
    let tx = TxEip1559 { chain_id: CHAIN_ID, nonce, gas_limit, max_fee_per_gas, max_priority_fee_per_gas, to, value: U256::ZERO, access_list: Default::default(), input };
    let hash = tx.signature_hash();
    let sig = signer.sign_hash_sync(&hash).map_err(|e| format!("sign: {e}"))?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
    signed.eip2718_encode(&mut raw);
    Ok(raw)
}

pub async fn verify_flash_eth_call(
    client: &reqwest::Client,
    rpc: &str,
    from: Address,
    executor: Address,
    calldata: &[u8],
) -> Result<u64, String> {
    let call_obj = serde_json::json!({"from": format!("{from:#x}"), "to": format!("{executor:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(calldata))});
    let _ = rpc_call(client, rpc, "eth_call", serde_json::json!([call_obj.clone(), "latest"])).await?;
    let gas_val = rpc_call(client, rpc, "eth_estimateGas", serde_json::json!([call_obj])).await?;
    let gas_hex = gas_val.as_str().ok_or("estimateGas: non-string")?;
    u64::from_str_radix(gas_hex.trim_start_matches("0x"), 16).map_err(|e| format!("gas hex: {e}"))
}

/// Real on-chain eth_call verification using HyperEVM state overrides to inject Solar-compiled FlashArbHL
/// runtime bytecode (owner immutable = 0x0) so shadow/dry-run proves real flash-loan execution before deploy!
pub async fn verify_flash_state_override(
    client: &reqwest::Client,
    rpc: &str,
    calldata: &[u8],
) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_str(FLASH_ARB_JSON).map_err(|e| format!("json: {e}"))?;
    let rt_hex = v["deployedBytecode"].as_str().ok_or("missing deployedBytecode")?;
    let sim_addr = "0x000000000000000000000000000000000000f1a5";
    let call_obj = serde_json::json!({"from": "0x0000000000000000000000000000000000000000", "to": sim_addr, "data": format!("0x{}", alloy_primitives::hex::encode(calldata))});
    let overrides = serde_json::json!({ sim_addr: { "code": rt_hex } });
    let _ = rpc_call(client, rpc, "eth_call", serde_json::json!([call_obj, "latest", overrides])).await?;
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

    let calls: Vec<Call3> = CORE_FLASH_TOKENS.iter().map(|&(_, tok, _)| Call3 {
        target: tok, allowFailure: true, callData: Bytes::from(balanceOfCall { who: addr }.abi_encode()),
    }).collect();
    let erc_res = multicall3(&client, rpc, calls).await.unwrap_or_default();

    println!("[hl-mev wallet] {addr:#x} @ HyperEVM block {blk} (chain {CHAIN_ID})");
    println!("  HYPE (native): {:.6}  nonce={nonce}", crate::venues::univ3::u256_to_f64(hype_wei) / 1e18);
    for (i, &(sym, _, dec)) in CORE_FLASH_TOKENS.iter().enumerate() {
        let bal = erc_res.get(i).filter(|r| r.success && r.returnData.len() >= 32)
            .map(|r| U256::from_be_slice(&r.returnData[..32])).unwrap_or_default();
        let human = crate::venues::univ3::u256_to_f64(bal) / 10f64.powi(dec as i32);
        println!("  {sym:6}: {human:.6}");
    }

    if let Ok(resp) = client.post("https://api.hyperliquid.xyz/info").json(&serde_json::json!({"type": "clearinghouseState", "user": format!("{addr:#x}")})).send().await {
        if let Ok(v) = resp.json::<serde_json::Value>().await {
            let acct = v.get("marginSummary").and_then(|m| m.get("accountValue")).and_then(|x| x.as_str()).unwrap_or("0");
            let wd = v.get("withdrawable").and_then(|x| x.as_str()).unwrap_or("0");
            println!("  HyperCore Perp: accountValue=${acct} withdrawable=${wd}");
        }
    }
    if let Ok(resp) = client.post("https://api.hyperliquid.xyz/info").json(&serde_json::json!({"type": "spotClearinghouseState", "user": format!("{addr:#x}")})).send().await {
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
        Some(k) if !k.is_empty() => Some(k.trim().parse::<PrivateKeySigner>().map_err(|e| format!("key: {e}"))?),
        _ => None,
    };
    let from = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);

    let gp_val = rpc_call(&client, rpc, "eth_gasPrice", serde_json::json!([])).await?;
    let gas_price = u128::from_str_radix(gp_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(100_000_000);
    let est_val = rpc_call(&client, rpc, "eth_estimateGas", serde_json::json!([{"from": format!("{from:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(&init_bytes))}])).await?;
    let gas_est = u64::from_str_radix(est_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(2_500_000);
    let cost_hype = (gas_est as f64 * gas_price as f64) / 1e18;

    println!("[hl-mev deploy] FlashArbHL initcode={} bytes, est_gas={}, gas_price={:.3} gwei, est_cost={:.6} HYPE, from={from:#x}", init_bytes.len(), gas_est, gas_price as f64 / 1e9, cost_hype);
    if !send {
        println!("[hl-mev deploy] DRY-RUN (pass --send with MEV_PRIVATE_KEY to broadcast on chain 999)");
        return Ok(None);
    }
    let signer = signer.ok_or("deploy --send requires MEV_PRIVATE_KEY or --key-hex")?;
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

pub async fn run_live(cfg: &LiveConfig, params: &StrategyParams) -> Result<LiveSummary, String> {
    let client = build_rpc_client()?;
    let signer = match cfg.key_hex.as_deref() {
        Some(k) if !k.is_empty() => Some(k.trim().parse::<PrivateKeySigner>().map_err(|e| format!("key: {e}"))?),
        _ => None,
    };
    let from = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);

    let (mut graph, flash_liq, stats) = discover_live_graph(&client, &cfg.rpc, cfg.lookback_blocks, cfg.max_pools).await?;
    println!("[hl-mev live] discovered @ blk {} : {} pools (V3={} Alg={} V2={}), {} tokens | flash_liq: {}", stats.head_block, graph.pool_count, stats.univ3_pools, stats.algebra_pools, stats.univ2_pools, stats.tokens, flash_liq.summary_line());

    let mut arena = SearchArena::new_boxed();
    let pga = PgaModel::default();
    let mut safety = SafetyGuard::new(params);
    safety.mode = if cfg.send { SendMode::Live } else { SendMode::DryRun };
    safety.daily_loss_cap_wei = (cfg.max_daily_loss_hype * 1e18) as u128;
    safety.kill_switch_path = format!("{}/KILL_SWITCH", cfg.data_dir);
    let mut ledger = Ledger::new(&format!("{}/hl_live_ledger.jsonl", cfg.data_dir));

    let mut summary = LiveSummary { pools_discovered: graph.pool_count, ..LiveSummary::default() };
    let mut last_blk = stats.head_block.saturating_sub(1);
    let whype_id = graph.find_token(addrs::WHYPE).unwrap_or(TokenId(0));

    while cfg.max_blocks == 0 || summary.blocks_seen < cfg.max_blocks {
        let head_val = match rpc_call(&client, &cfg.rpc, "eth_blockNumber", serde_json::json!([])).await {
            Ok(v) => v,
            Err(_) => { tokio::time::sleep(std::time::Duration::from_millis(400)).await; continue; }
        };
        let head = u64::from_str_radix(head_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
        if head <= last_blk { tokio::time::sleep(std::time::Duration::from_millis(350)).await; continue; }
        last_blk = head;
        summary.blocks_seen += 1;

        let blk = rpc_call(&client, &cfg.rpc, "eth_getBlockByNumber", serde_json::json!([format!("0x{head:x}"), false])).await.ok();
        let base_fee = blk.as_ref().and_then(|b| b.get("baseFeePerGas")).and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(100_000_000);
        if let Ok(receipts) = rpc_call(&client, &cfg.rpc, "eth_getBlockReceipts", serde_json::json!([format!("0x{head:x}")])).await {
            crate::live::apply_receipt_logs(&mut graph, &receipts);
        }

        HybridMath::refresh_all_edges(&mut graph);
        let ctx = BlockContext { number: head, timestamp: 0, base_fee_wei: base_fee, gas_limit: 2_000_000, is_big_block: false, l1: L1State::default() };
        let t0 = std::time::Instant::now();
        let plan = crate::strategy::search::plan(&graph, &mut arena, params, &ctx, whype_id);
        let plan_us = t0.elapsed().as_micros() as u64;

        if plan.route_count == 0 || plan.total_profit_wei <= 0 {
            println!("[hl-mev live] blk={head} pools={} plan={plan_us}us opps=0", graph.pool_count);
            continue;
        }

        summary.opportunities += plan.route_count;
        for r_idx in 0..plan.route_count {
            let route = &plan.routes[r_idx];
            let Some(enc) = route_to_flash_calldata(&graph, route, &flash_liq, U256::from(1u64)) else { continue };
            let net_before_gas = enc.gross_profit_wei.saturating_sub(enc.flash_fee_wei);
            let gas_cost_base = U256::from(enc.estimated_gas) * U256::from(base_fee);
            if net_before_gas <= gas_cost_base { continue; }
            let tip_wei = pga.optimal_priority_fee_wei(net_before_gas.to::<u128>(), enc.estimated_gas, base_fee, 0.35, cfg.max_priority_gwei);
            let opt_tip_gwei = tip_wei as f64 / 1e9;
            let p_land = pga.landing_probability(opt_tip_gwei);

            let sim_ok = if let Some(exec_addr) = cfg.executor {
                match verify_flash_eth_call(&client, &cfg.rpc, from, exec_addr, &enc.calldata).await {
                    Ok(real_gas) => {
                        summary.verified_ok += 1;
                        println!("[hl-mev live] blk={head} VERIFIED src={} hops={} gross={:.6} fee={:.6} real_gas={real_gas} tip={opt_tip_gwei:.2}gwei p_land={p_land:.2} plan={plan_us}us", enc.source.label(), route.hop_count, crate::venues::univ3::u256_to_f64(enc.gross_profit_wei) / 1e18, crate::venues::univ3::u256_to_f64(enc.flash_fee_wei) / 1e18);
                        true
                    }
                    Err(e) => {
                        summary.verified_revert += 1;
                        println!("[hl-mev live] blk={head} REVERT_SKIP src={} hops={} err={}", enc.source.label(), route.hop_count, &e[..e.len().min(120)]);
                        false
                    }
                }
            } else {
                match verify_flash_state_override(&client, &cfg.rpc, &enc.calldata).await {
                    Ok(()) => {
                        summary.verified_ok += 1;
                        println!("[hl-mev live] blk={head} OVERRIDE_VERIFIED_OK src={} hops={} amt_in={:.4} gross={:.6} fee={:.6} tip={opt_tip_gwei:.2}gwei plan={plan_us}us", enc.source.label(), route.hop_count, crate::venues::univ3::u256_to_f64(enc.amount_in) / 1e18, crate::venues::univ3::u256_to_f64(enc.gross_profit_wei) / 1e18, crate::venues::univ3::u256_to_f64(enc.flash_fee_wei) / 1e18);
                    }
                    Err(e) => {
                        summary.verified_revert += 1;
                        println!("[hl-mev live] blk={head} OVERRIDE_REVERT src={} hops={} gross={:.6} err={}", enc.source.label(), route.hop_count, crate::venues::univ3::u256_to_f64(enc.gross_profit_wei) / 1e18, &e[..e.len().min(110)]);
                    }
                }
                false
            };

            if let Some(reason) = safety.check(sim_ok, tip_wei, cfg.max_priority_gwei) {
                if cfg.send { println!("[hl-mev live] blk={head} BLOCKED: {reason}"); }
                continue;
            }

            if let (Some(exec_addr), Some(s)) = (cfg.executor, signer.as_ref()) {
                let nonce_val = rpc_call(&client, &cfg.rpc, "eth_getTransactionCount", serde_json::json!([format!("{from:#x}"), "pending"])).await.unwrap_or_default();
                let nonce = u64::from_str_radix(nonce_val.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
                let max_fee = (base_fee as u128).saturating_mul(2) + tip_wei as u128;
                let gas_limit = enc.estimated_gas.saturating_mul(130) / 100;
                if let Ok(raw) = sign_eip1559_raw(s, nonce, TxKind::Call(exec_addr), gas_limit, max_fee, tip_wei as u128, enc.calldata.clone()) {
                    if let Ok(h) = rpc_call(&client, &cfg.rpc, "eth_sendRawTransaction", serde_json::json!([format!("0x{}", alloy_primitives::hex::encode(&raw))])).await {
                        let tx_hash = h.as_str().unwrap_or("").to_string();
                        summary.txs_sent += 1;
                        println!("[hl-mev live] blk={head} SENT flash tx={tx_hash} src={}", enc.source.label());
                        ledger.append(LedgerEntry {
                            timestamp: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                            block_number: head, tx_hash,
                            gross_profit_wei: enc.gross_profit_wei.to::<u128>() as i128,
                            gas_cost_wei: enc.estimated_gas as u128 * (base_fee as u128 + tip_wei as u128),
                            priority_fee_wei: tip_wei,
                            net_pnl_wei: (net_before_gas.saturating_sub(gas_cost_base)).to::<u128>() as i128,
                            is_cross_domain: route.is_cross_domain, hops: route.hop_count, won_pga: true,
                        });
                    }
                }
            }
        }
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
        let _ = g.add_pool(PoolEntry { address: Address::with_last_byte(0x11), token0: w, token1: u, data: PoolData::UniV3(UniV3State { sqrt_price_x96: U256::from(1u128 << 96), liquidity: 1_000_000_000_000, tick: 0, fee_ppm: 500, tick_spacing: 10, tick_count: 0, ticks: [TickEntry::default(); MAX_TICKS_PER_POOL] }) });
        let _ = g.add_pool(PoolEntry { address: Address::with_last_byte(0x22), token0: w, token1: u, data: PoolData::UniV3(UniV3State { sqrt_price_x96: U256::from(1u128 << 96), liquidity: 1_000_000_000_000, tick: 0, fee_ppm: 500, tick_spacing: 10, tick_count: 0, ticks: [TickEntry::default(); MAX_TICKS_PER_POOL] }) });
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
