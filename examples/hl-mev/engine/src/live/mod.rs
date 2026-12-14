//! Live HyperEVM + HyperCore mainnet shadow runner.
//! Fetches real live blocks, real HyperCore L2 orderbooks, applies real Swap/Sync logs,
//! runs HybridMath planning, and writes real ShadowBlockMetric JSONL.

pub mod cycles;
pub mod quoted;
pub mod range;
pub mod observe;
pub mod snapshot;
pub mod discovery;
pub mod executor;
pub mod morpho_liq;

use crate::graph::PoolGraph;
use crate::limits::*;
use crate::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
use crate::types::*;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;

/// V3/Algebra Swap event topic0.
const V3_SWAP_TOPIC: &str = "c42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
/// V2 Sync event topic0.
const V2_SYNC_TOPIC: &str = "1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e06c903a9fb9bc176";

#[derive(Clone, Debug, Serialize)]
pub struct ShadowBlockMetric {
    pub block_number: u64,
    pub timestamp: u64,
    pub base_fee_wei: u64,
    pub gas_limit: u64,
    pub is_big_block: bool,
    pub opportunities: usize,
    pub best_profit_wei: u128,
    pub plan_time_us: u64,
    pub pool_count: usize,
    pub edge_count: usize,
}

fn parse_hex_u64(s: &str) -> u64 {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

/// Fetch a block from HyperEVM RPC.
pub async fn fetch_block(rpc: &str, number: Option<u64>) -> Result<serde_json::Value, String> {
    let block_param = match number {
        Some(n) => format!("0x{n:x}"),
        None => "latest".to_string(),
    };
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_getBlockByNumber",
        "params": [block_param, true],
        "id": 1
    });
    let client = reqwest::Client::new();
    let resp = client.post(rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("rpc error: {e}"))?;
    let json: serde_json::Value = resp.json().await.map_err(|e| format!("parse error: {e}"))?;
    json.get("result").cloned().ok_or_else(|| "no result".to_string())
}

/// Fetch block receipts from HyperEVM RPC.
pub async fn fetch_receipts(rpc: &str, block_number: u64) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_getBlockReceipts",
        "params": [format!("0x{block_number:x}")],
        "id": 2
    });
    let client = reqwest::Client::new();
    let resp = client.post(rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("rpc error: {e}"))?;
    let json: serde_json::Value = resp.json().await.map_err(|e| format!("parse error: {e}"))?;
    json.get("result").cloned().ok_or_else(|| "no result".to_string())
}

/// Fetch L2 book from HyperLiquid info API.
async fn fetch_l2_book(coin: &str) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "type": "l2Book",
        "coin": coin
    });
    let client = reqwest::Client::new();
    let resp = client.post("https://api.hyperliquid.xyz/info")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("hl api error: {e}"))?;
    resp.json().await.map_err(|e| format!("parse error: {e}"))
}

/// Apply receipt logs (Swap/Sync) to the pool graph.
pub(crate) fn apply_receipt_logs(graph: &mut PoolGraph, receipts: &serde_json::Value) {
    let receipts_arr = match receipts.as_array() {
        Some(a) => a,
        None => return,
    };

    for receipt in receipts_arr {
        let logs = match receipt.get("logs").and_then(|l| l.as_array()) {
            Some(l) => l,
            None => continue,
        };

        for log in logs {
            let topics = match log.get("topics").and_then(|t| t.as_array()) {
                Some(t) => t,
                None => continue,
            };
            if topics.is_empty() { continue; }

            let topic0 = topics[0].as_str().unwrap_or("").trim_start_matches("0x");
            let addr_str = log.get("address").and_then(|v| v.as_str()).unwrap_or("");
            let addr: alloy_primitives::Address = addr_str.parse().unwrap_or_default();
            let data_hex = log.get("data").and_then(|v| v.as_str()).unwrap_or("");
            let data = alloy_primitives::hex::decode(data_hex.trim_start_matches("0x")).unwrap_or_default();

            // Find pool by address
            let pid = (0..graph.pool_count).find(|&i| {
                graph.pools[i].as_ref().map(|p| p.address == addr).unwrap_or(false)
            });
            let pid = match pid {
                Some(i) => PoolId(i as u16),
                None => continue,
            };

            if (topic0 == V3_SWAP_TOPIC || topic0 == "19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83") && data.len() >= 160 {
                let sqrt_px = alloy_primitives::U256::from_be_slice(&data[64..96]);
                let liquidity = u128::from_be_bytes(data[112..128].try_into().unwrap_or([0; 16]));
                let tick = i32::from_be_bytes(data[156..160].try_into().unwrap_or([0; 4]));

                let pool = graph.pool_mut(pid);
                match &mut pool.data {
                    PoolData::UniV3(s) => {
                        s.sqrt_price_x96 = sqrt_px;
                        s.liquidity = liquidity;
                        s.tick = tick;
                    }
                    PoolData::AlgebraV3(s) => {
                        s.v3.sqrt_price_x96 = sqrt_px;
                        s.v3.liquidity = liquidity;
                        s.v3.tick = tick;
                    }
                    _ => {}
                }
                graph.state_version += 1;
            } else if topic0 == V2_SYNC_TOPIC && data.len() >= 64 {
                let r0 = alloy_primitives::U256::from_be_slice(&data[0..32]);
                let r1 = alloy_primitives::U256::from_be_slice(&data[32..64]);

                let pool = graph.pool_mut(pid);
                if let PoolData::UniV2(s) = &mut pool.data {
                    s.reserve0 = r0.to::<u128>();
                    s.reserve1 = r1.to::<u128>();
                }
                graph.state_version += 1;
            }
        }
    }
}

/// Hydrate pool graph from scenario file (optional) or seed with defaults.
fn hydrate_from_scenarios(graph: &mut PoolGraph, scenarios_path: &str) {
    if let Ok(data) = std::fs::read_to_string(scenarios_path) {
        if let Ok(scenario) = serde_json::from_str::<crate::backtest::ScenarioFile>(&data) {
            for ps in &scenario.pools {
                let addr: alloy_primitives::Address = ps.address.parse().unwrap_or_default();
                let t0: alloy_primitives::Address = ps.token0.parse().unwrap_or_default();
                let t1: alloy_primitives::Address = ps.token1.parse().unwrap_or_default();
                let dec0 = ps.decimals0.unwrap_or(18);
                let dec1 = ps.decimals1.unwrap_or(18);
                let sym0 = ps.symbol0.as_deref().unwrap_or("?");
                let sym1 = ps.symbol1.as_deref().unwrap_or("?");
                let tid0 = graph.add_token(t0, dec0, sym0.as_bytes());
                let tid1 = graph.add_token(t1, dec1, sym1.as_bytes());

                let data = match ps.kind.as_str() {
                    "univ2" => {
                        let r0 = ps.reserve0.as_deref().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                        let r1 = ps.reserve1.as_deref().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                        PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: ps.fee.unwrap_or(3000) })
                    }
                    "univ3" | "algebra" => {
                        let sqrt_px = ps.sqrt_price_x96.as_deref()
                            .map(|s| alloy_primitives::U256::from_str_radix(s, 10).unwrap_or_default())
                            .unwrap_or_default();
                        let liq = ps.liquidity.as_deref().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                        PoolData::UniV3(UniV3State {
                            sqrt_price_x96: sqrt_px, liquidity: liq,
                            tick: ps.tick.unwrap_or(0), fee_ppm: ps.fee.unwrap_or(3000),
                            tick_spacing: ps.tick_spacing.unwrap_or(60), tick_count: 0,
                            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                        })
                    }
                    _ => continue,
                };
                if graph.pool_count < MAX_POOLS {
                    graph.add_pool(PoolEntry { address: addr, token0: tid0, token1: tid1, data });
                }
            }
        }
    }
}

/// Run the shadow runner for N blocks.
pub async fn run_shadow(
    rpc: &str,
    num_blocks: usize,
    data_dir: &str,
    params: &StrategyParams,
) -> Vec<ShadowBlockMetric> {
    let mut graph = PoolGraph::new_boxed();
    let mut arena = SearchArena::new_boxed();
    let mut metrics = Vec::new();

    // Add core tokens
    let whype_id = graph.add_token(addrs::WHYPE, 18, b"WHYPE");
    let usdc_id = graph.add_token(addrs::USDC, 6, b"USDC");

    // Hydrate from scenarios if available
    let scenarios_path = format!("{}/scenarios.json",
        std::path::Path::new(data_dir).parent().and_then(|p| p.to_str()).unwrap_or(data_dir));
    hydrate_from_scenarios(&mut graph, &scenarios_path);

    // Fall back to the default scenario path only if nothing hydrated yet
    if graph.pool_count == 0 {
        hydrate_from_scenarios(&mut graph, "examples/hl-mev/target/scenarios.json");
    }

    // Seed with a basic V2 pool if none exist
    if graph.pool_count == 0 {
        graph.add_pool(PoolEntry {
            address: alloy_primitives::address!("0x6c9a33e3b592c0d65b3ba59355d5be0d38259285"),
            token0: whype_id, token1: usdc_id,
            data: PoolData::UniV2(UniV2State { reserve0: 1_000_000_000_000_000_000_000, reserve1: 62_000_000_000, fee_ppm: 3000 }),
        });
    }

    // Fetch live HyperCore L2 books with exact token addresses and decimals
    let coins: &[(&str, u32, alloy_primitives::Address, &[u8], u8)] = &[
        ("@107", 107, addrs::WHYPE, b"WHYPE", 18),
        ("@142", 142, alloy_primitives::address!("0x9fdbda0a5e284c32744d2f17ee5c74b284993463"), b"UBTC", 8),
        ("@151", 151, alloy_primitives::address!("0xbe6727b535545c67d5caa73dea54865b92cf7907"), b"UETH", 18),
        ("@166", 166, alloy_primitives::address!("0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb"), b"USDT0", 6),
    ];
    for &(coin, pair_index, base_addr, base_sym, base_dec) in coins {
        match fetch_l2_book(coin).await {
            Ok(book) => {
                let base_tid = graph.add_token(base_addr, base_dec, base_sym);
                let mut state = HyperCoreSpotState::default();
                state.pair_index = pair_index;
                state.taker_fee_bps = 4;
                state.base_decimals = base_dec;
                state.quote_decimals = 6;

                if let Some(levels) = book.get("levels").and_then(|l| l.as_array()) {
                    if levels.len() >= 2 {
                        if let Some(bids) = levels[0].as_array() {
                            for (i, bid) in bids.iter().enumerate().take(MAX_BOOK_LEVELS) {
                                let px: f64 = bid.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                                let sz: f64 = bid.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                                state.bids[i] = BookLevel { px_raw: (px * 1e6) as u64, sz_raw: (sz * 1e6) as u64 };
                                state.bid_count = (i + 1) as u16;
                            }
                        }
                        if let Some(asks) = levels[1].as_array() {
                            for (i, ask) in asks.iter().enumerate().take(MAX_BOOK_LEVELS) {
                                let px: f64 = ask.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                                let sz: f64 = ask.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                                state.asks[i] = BookLevel { px_raw: (px * 1e6) as u64, sz_raw: (sz * 1e6) as u64 };
                                state.ask_count = (i + 1) as u16;
                            }
                        }
                    }
                }
                if state.bid_count > 0 && state.ask_count > 0 {
                    state.mid_px_raw = (state.bids[0].px_raw + state.asks[0].px_raw) / 2;
                }

                let pool_addr = alloy_primitives::Address::with_last_byte(0xC0u8.wrapping_add(pair_index as u8));
                if graph.pool_count < MAX_POOLS {
                    graph.add_pool(PoolEntry {
                        address: pool_addr, token0: base_tid, token1: usdc_id,
                        data: PoolData::HyperCoreSpot(state),
                    });
                }
            }
            Err(e) => eprintln!("l2Book {coin}: {e}"),
        }
    }

    HybridMath::refresh_all_edges(&mut graph);

    // Fetch and process live blocks
    let mut last_block = None;
    for i in 0..num_blocks {
        let block_json = match fetch_block(rpc, last_block.map(|n: u64| n + 1)).await {
            Ok(b) => b,
            Err(e) => { eprintln!("block {i}: {e}"); continue; }
        };

        let number = block_json.get("number").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(0);
        let timestamp = block_json.get("timestamp").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(0);
        let gas_limit = block_json.get("gasLimit").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(SMALL_BLOCK_GAS);
        let base_fee = block_json.get("baseFeePerGas").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(100_000_000);
        let is_big = gas_limit > SMALL_BLOCK_GAS;

        last_block = Some(number);

        // Fetch and apply block receipts (real Swap/Sync logs)
        if let Ok(receipts) = fetch_receipts(rpc, number).await {
            apply_receipt_logs(&mut graph, &receipts);
        }

        HybridMath::refresh_all_edges(&mut graph);

        let ctx = BlockContext {
            number, timestamp, base_fee_wei: base_fee, gas_limit, is_big_block: is_big,
            l1: L1State::default(),
        };

        let output = crate::strategy::search::plan(&graph, &mut arena, params, &ctx, whype_id);

        let best_profit = if output.route_count > 0 {
            output.routes[0].expected_out.saturating_sub(output.routes[0].amount_in).to::<u128>()
        } else { 0 };

        let m = ShadowBlockMetric {
            block_number: number, timestamp, base_fee_wei: base_fee, gas_limit, is_big_block: is_big,
            opportunities: output.route_count, best_profit_wei: best_profit,
            plan_time_us: output.plan_time_us, pool_count: graph.pool_count, edge_count: graph.edge_count,
        };

        let jsonl_path = format!("{data_dir}/shadow.jsonl");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&jsonl_path) {
            let _ = serde_json::to_writer(&mut f, &m);
            let _ = f.write_all(b"\n");
        }

        println!("block {} t={} opp={} profit={} plan={}us pools={} edges={}",
            number, timestamp, output.route_count, best_profit, output.plan_time_us, graph.pool_count, graph.edge_count);

        metrics.push(m);
    }

    metrics
}

mod hip;
pub use hip::run_hip_shadow;
pub mod core_evm;

// Multi-protocol HyperEVM liquidation engine re-exports (Morpho Multi, HyperLend, HypurrFi, Euler V2, Felix CDP)
pub use morpho_liq::{
    AaveV3Protocol, AaveV3UserAccountData, EULER_V2_EVC_ADDR, EulerV2LiquidationOpportunity,
    FELIX_COLLATERAL_REGISTRY_ADDR, FELIX_FEUSD_ADDR, FelixRedemptionArb, FelixSpEmptyLiquidation,
    HYPERLEND_POOL_ADDR, HYPURRFI_POOL_ADDR, TokenUsdPrices, discover_swap_plan_from_graph,
    encode_liquidate_aave_v3, encode_liquidate_euler_v2, encode_liquidate_morpho_multi,
    encode_redeem_felix_feusd, evaluate_euler_v2_position, evaluate_felix_redemption_arb,
    evaluate_felix_sp_empty_liquidation, scan_aave_v3_borrowers, scan_euler_v2_violators,
};
