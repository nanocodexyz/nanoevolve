//! Historical backtesting engine replaying real HyperEVM mainnet blocks.
//! Hydrates HyperCore L2 books, replays real Swap/Sync logs, computes per-block Sharpe.

use crate::graph::PoolGraph;
use crate::landing::pga::PgaModel;
use crate::limits::*;
use crate::strategy::{SearchArena, StrategyParams, fast_math::HybridMath};
use crate::types::*;
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};

/// V3/Algebra Swap event topic0.
const V3_SWAP_TOPIC: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
/// V2 Sync event topic0.
const V2_SYNC_TOPIC: &str = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e06c903a9fb9bc176";

/// Serialized pool snapshot from pools.json.
#[derive(Clone, Debug, Deserialize)]
pub struct PoolSnapshot {
    pub address: String,
    pub kind: String,
    pub token0: String,
    pub token1: String,
    pub fee: Option<u32>,
    pub tick_spacing: Option<i32>,
    pub sqrt_price_x96: Option<String>,
    pub tick: Option<i32>,
    pub liquidity: Option<String>,
    pub reserve0: Option<String>,
    pub reserve1: Option<String>,
    pub symbol0: Option<String>,
    pub symbol1: Option<String>,
    pub decimals0: Option<u8>,
    pub decimals1: Option<u8>,
    pub swaps_300: Option<u32>,
    pub factory: Option<String>,
}

/// Serialized block from blocks_eval.json / blocks_holdout.json.
#[derive(Clone, Debug, Deserialize)]
pub struct BlockSnapshot {
    pub number: u64,
    pub timestamp: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub base_fee_wei: u64,
    pub is_big_block: bool,
    pub tx_count: u32,
    pub l1_block_number: u64,
    pub l1_spot_107_px_raw: u64,
    pub l1_bbo_10107_bid_raw: u64,
    pub l1_bbo_10107_ask_raw: u64,
    pub tx_tips_wei: Vec<u64>,
    pub swap_tips_wei: Vec<u64>,
    pub swap_logs: Vec<serde_json::Value>,
}

/// Serialized scenario file (packed from /tmp/hl_mainnet_data/).
#[derive(Clone, Debug, Deserialize)]
pub struct ScenarioFile {
    pub snapshot_block: u64,
    pub tokens: serde_json::Value,
    pub pools: Vec<PoolSnapshot>,
    pub blocks: Vec<BlockSnapshot>,
    pub pga: PgaModel,
    pub hypercore: serde_json::Value,
}

/// Backtest metrics.
#[derive(Clone, Debug, Default, Serialize)]
pub struct BacktestMetrics {
    pub blocks: usize,
    pub small_blocks: usize,
    pub big_blocks: usize,
    pub opportunities: usize,
    pub trades_attempted: usize,
    pub trades_won: usize,
    pub win_rate: f64,
    pub gross_pnl_usd: f64,
    pub gas_cost_usd: f64,
    pub pga_tip_usd: f64,
    pub revert_cost_usd: f64,
    pub hypercore_fee_usd: f64,
    pub net_pnl_usd: f64,
    pub net_pnl_hype: f64,
    pub sharpe_ratio: f64,
    pub max_drawdown_usd: f64,
    pub evm_only_pnl_usd: f64,
    pub cross_domain_pnl_usd: f64,
    pub p50_plan_us: u64,
    pub p99_plan_us: u64,
}

/// Parse a decimal string as U256 (safe for values > u128).
fn parse_u256_decimal(s: &str) -> U256 {
    U256::from_str_radix(s, 10).unwrap_or(U256::ZERO)
}

/// Run a backtest on a scenario file.
pub fn run_backtest(
    scenario: &ScenarioFile,
    params: &StrategyParams,
) -> BacktestMetrics {
    let mut metrics = BacktestMetrics::default();

    let mut graph = PoolGraph::new_boxed();
    let mut arena = SearchArena::new_boxed();
    let pga = &scenario.pga;

    // Parse tokens: build addr->symbol map for HyperCore hydration
    hydrate_graph(&mut graph, &scenario.pools);

    // Hydrate HyperCore books from scenario.hypercore["books"]
    hydrate_hypercore_books(&mut graph, &scenario.hypercore, &scenario.tokens);

    HybridMath::refresh_all_edges(&mut graph);

    let whype_id = graph.find_token(addrs::WHYPE).unwrap_or(TokenId(0));
    let hype_usd = scenario.blocks.first()
        .map(|b| b.l1_spot_107_px_raw as f64 / 1_000_000.0)
        .unwrap_or(62.0);

    let mut plan_times = Vec::new();
    // Per-block net PnL deltas for Sharpe
    let mut block_pnl_deltas: Vec<f64> = Vec::new();
    let mut cumulative_pnl = 0.0f64;
    let mut peak_pnl = 0.0f64;
    let mut max_dd = 0.0f64;

    for block in &scenario.blocks {
        metrics.blocks += 1;
        if block.is_big_block { metrics.big_blocks += 1; } else { metrics.small_blocks += 1; }

        // Replay swap logs BEFORE planning (update pool state)
        replay_swap_logs(&mut graph, &block.swap_logs);

        // Update HyperCore @107 top-of-book from L1Read precompile values
        update_hypercore_bbo(&mut graph, block);

        HybridMath::refresh_all_edges(&mut graph);

        let ctx = BlockContext {
            number: block.number,
            timestamp: block.timestamp,
            base_fee_wei: block.base_fee_wei,
            gas_limit: block.gas_limit,
            is_big_block: block.is_big_block,
            l1: L1State {
                block_number: block.l1_block_number,
                spot_107_px_raw: block.l1_spot_107_px_raw,
                bbo_10107_bid_raw: block.l1_bbo_10107_bid_raw,
                bbo_10107_ask_raw: block.l1_bbo_10107_ask_raw,
            },
        };

        let output = crate::strategy::search::plan(&graph, &mut arena, params, &ctx, whype_id);
        plan_times.push(output.plan_time_us);

        let mut block_pnl = 0.0f64;

        if output.route_count > 0 {
            metrics.opportunities += output.route_count;

            for ri in 0..output.route_count {
                let route = &output.routes[ri];
                metrics.trades_attempted += 1;

                let gross_profit_wei = route.expected_out.saturating_sub(route.amount_in);
                let gross_profit_hype = crate::venues::univ3::u256_to_f64(gross_profit_wei) / 1e18;
                let gross_profit_usd = gross_profit_hype * hype_usd;

                let gas_cost_wei = route.gas_estimate as f64 * block.base_fee_wei as f64;
                let gas_cost_usd = gas_cost_wei / 1e18 * hype_usd;

                let priority_fee_wei = pga.optimal_priority_fee_wei(
                    gross_profit_wei.to::<u128>(),
                    route.gas_estimate,
                    block.base_fee_wei,
                    params.pga_bid_fraction,
                    params.max_priority_fee_gwei,
                );
                let pga_tip_usd = (priority_fee_wei as f64 * route.gas_estimate as f64) / 1e18 * hype_usd;

                let max_competitor_tip = block.swap_tips_wei.first().copied().unwrap_or(0);
                let won = priority_fee_wei >= max_competitor_tip || block.swap_tips_wei.is_empty();

                if won {
                    metrics.trades_won += 1;
                    let net = gross_profit_usd - gas_cost_usd - pga_tip_usd;
                    metrics.gross_pnl_usd += gross_profit_usd;
                    metrics.gas_cost_usd += gas_cost_usd;
                    metrics.pga_tip_usd += pga_tip_usd;

                    if route.is_cross_domain {
                        let hc_fee = gross_profit_usd * 0.001;
                        let adverse = gross_profit_usd * (params.cross_domain_haircut_bps / 10000.0);
                        metrics.hypercore_fee_usd += hc_fee + adverse;
                        metrics.cross_domain_pnl_usd += net - hc_fee - adverse;
                        block_pnl += net - hc_fee - adverse;
                    } else {
                        metrics.evm_only_pnl_usd += net;
                        block_pnl += net;
                    }

                    // Consume traded pool/orderbook liquidity so captured spreads cannot be
                    // double-harvested across subsequent blocks without fresh flow.
                    let mut cur_amt = route.amount_in;
                    for hop in 0..route.hop_count {
                        let eid = route.edges[hop] as usize;
                        if eid >= graph.edge_count {
                            break;
                        }
                        let edge = graph.edges[eid];
                        let out = crate::venues::quote_pool(
                            &graph.pool(edge.pool_id).data,
                            edge.zero_for_one,
                            cur_amt,
                        );
                        if out.is_zero() {
                            break;
                        }
                        crate::venues::apply_swap_pool(
                            &mut graph.pool_mut(edge.pool_id).data,
                            edge.zero_for_one,
                            cur_amt,
                            out,
                        );
                        cur_amt = out;
                    }
                    graph.state_version += 1;
                    HybridMath::refresh_all_edges(&mut graph);
                } else {
                    let revert_cost = gas_cost_usd * 0.3;
                    metrics.revert_cost_usd += revert_cost;
                    block_pnl -= revert_cost;
                }
            }
        }

        block_pnl_deltas.push(block_pnl);
        cumulative_pnl += block_pnl;
        if cumulative_pnl > peak_pnl { peak_pnl = cumulative_pnl; }
        let dd = peak_pnl - cumulative_pnl;
        if dd > max_dd { max_dd = dd; }
    }

    metrics.net_pnl_usd = metrics.gross_pnl_usd - metrics.gas_cost_usd - metrics.pga_tip_usd
        - metrics.revert_cost_usd - metrics.hypercore_fee_usd;
    metrics.net_pnl_hype = metrics.net_pnl_usd / hype_usd;
    metrics.max_drawdown_usd = max_dd;
    metrics.win_rate = if metrics.trades_attempted > 0 {
        metrics.trades_won as f64 / metrics.trades_attempted as f64
    } else { 0.0 };

    // Sharpe ratio from per-block PnL DELTAS (not cumulative)
    if block_pnl_deltas.len() > 1 {
        let n = block_pnl_deltas.len() as f64;
        let mean = block_pnl_deltas.iter().sum::<f64>() / n;
        let var = block_pnl_deltas.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let std = var.sqrt();
        if std > 0.0 {
            // Annualize: ~525960 blocks/year (1 block/min on HyperEVM)
            metrics.sharpe_ratio = (mean / std) * 525960.0f64.sqrt();
        }
    }

    plan_times.sort();
    if !plan_times.is_empty() {
        metrics.p50_plan_us = plan_times[plan_times.len() / 2];
        metrics.p99_plan_us = plan_times[((plan_times.len() as f64 * 0.99) as usize).min(plan_times.len() - 1)];
    }

    metrics
}

/// Hydrate HyperCore L2 books into the pool graph.
fn hydrate_hypercore_books(graph: &mut PoolGraph, hypercore: &serde_json::Value, tokens_json: &serde_json::Value) {
    let books = match hypercore.get("books") {
        Some(b) if b.is_object() => b,
        _ => return,
    };

    // Look up token addresses from scenario.tokens
    let find_addr = |sym: &str| -> Option<Address> {
        if let Some(obj) = tokens_json.as_object() {
            for (addr, info) in obj {
                if info.get("symbol").and_then(|s| s.as_str()) == Some(sym) {
                    return addr.parse().ok();
                }
            }
        }
        None
    };

    // Known HyperCore spot pairs and their tokens
    struct SpotConfig<'a> {
        book_key: &'a str,
        base_sym: &'a str,
        quote_sym: &'a str,
        pair_index: u32,
        base_dec: u8,
        quote_dec: u8,
        taker_fee_bps: u16,
    }

    let spot_configs = [
        SpotConfig { book_key: "@107", base_sym: "WHYPE", quote_sym: "USDC", pair_index: 107, base_dec: 18, quote_dec: 6, taker_fee_bps: 4 },
        SpotConfig { book_key: "@142", base_sym: "UBTC", quote_sym: "USDC", pair_index: 142, base_dec: 8, quote_dec: 6, taker_fee_bps: 4 },
        SpotConfig { book_key: "@151", base_sym: "UETH", quote_sym: "USDC", pair_index: 151, base_dec: 18, quote_dec: 6, taker_fee_bps: 4 },
        SpotConfig { book_key: "@166", base_sym: "USD₮0", quote_sym: "USDC", pair_index: 166, base_dec: 6, quote_dec: 6, taker_fee_bps: 4 },
        SpotConfig { book_key: "PURR/USDC", base_sym: "PURR", quote_sym: "USDC", pair_index: 0, base_dec: 18, quote_dec: 6, taker_fee_bps: 4 },
    ];

    for cfg in &spot_configs {
        let book = match books.get(cfg.book_key) {
            Some(b) => b,
            None => continue,
        };

        let base_addr = match find_addr(cfg.base_sym) {
            Some(a) => a,
            None => {
                // Fallback: for WHYPE use the known address
                if cfg.base_sym == "WHYPE" {
                    addrs::WHYPE
                } else if cfg.base_sym == "USD₮0" {
                    alloy_primitives::address!("0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb")
                } else {
                    continue;
                }
            }
        };
        let quote_addr = match find_addr(cfg.quote_sym) {
            Some(a) => a,
            None => {
                if cfg.quote_sym == "USDC" { addrs::USDC } else { continue; }
            }
        };

        let tid_base = graph.add_token(base_addr, cfg.base_dec, cfg.base_sym.as_bytes());
        let tid_quote = graph.add_token(quote_addr, cfg.quote_dec, cfg.quote_sym.as_bytes());

        let mut state = HyperCoreSpotState::default();
        state.pair_index = cfg.pair_index;
        state.taker_fee_bps = cfg.taker_fee_bps;
        state.base_decimals = cfg.base_dec;
        state.quote_decimals = cfg.quote_dec;

        // Parse L2 book levels: levels[0] = bids, levels[1] = asks
        if let Some(levels) = book.get("levels").and_then(|l| l.as_array()) {
            if levels.len() >= 2 {
                // Bids
                if let Some(bids) = levels[0].as_array() {
                    for (i, bid) in bids.iter().enumerate().take(MAX_BOOK_LEVELS) {
                        let px: f64 = bid.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let sz: f64 = bid.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        state.bids[i] = BookLevel {
                            px_raw: (px * 1_000_000.0) as u64,
                            sz_raw: (sz * 1_000_000.0) as u64,
                        };
                        state.bid_count = (i + 1) as u16;
                    }
                }
                // Asks
                if let Some(asks) = levels[1].as_array() {
                    for (i, ask) in asks.iter().enumerate().take(MAX_BOOK_LEVELS) {
                        let px: f64 = ask.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let sz: f64 = ask.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        state.asks[i] = BookLevel {
                            px_raw: (px * 1_000_000.0) as u64,
                            sz_raw: (sz * 1_000_000.0) as u64,
                        };
                        state.ask_count = (i + 1) as u16;
                    }
                }
            }
        }

        // Compute mid price
        if state.bid_count > 0 && state.ask_count > 0 {
            state.mid_px_raw = (state.bids[0].px_raw + state.asks[0].px_raw) / 2;
        } else if state.bid_count > 0 {
            state.mid_px_raw = state.bids[0].px_raw;
        } else if state.ask_count > 0 {
            state.mid_px_raw = state.asks[0].px_raw;
        }

        // Add as a HyperCoreSpot pool using a synthetic address
        let pool_addr = Address::with_last_byte(0xC0u8.wrapping_add(cfg.pair_index as u8));
        if graph.pool_count < MAX_POOLS {
            graph.add_pool(PoolEntry {
                address: pool_addr,
                token0: tid_base,
                token1: tid_quote,
                data: PoolData::HyperCoreSpot(state),
            });
        }
    }

    // Perp books
    struct PerpConfig<'a> {
        book_key: &'a str,
        base_sym: &'a str,
        base_dec: u8,
        taker_fee_bps: u16,
    }

    let perp_configs = [
        PerpConfig { book_key: "HYPE", base_sym: "WHYPE", base_dec: 18, taker_fee_bps: 4 },
        PerpConfig { book_key: "BTC", base_sym: "UBTC", base_dec: 8, taker_fee_bps: 4 },
        PerpConfig { book_key: "ETH", base_sym: "UETH", base_dec: 18, taker_fee_bps: 4 },
    ];

    for cfg in &perp_configs {
        let book = match books.get(cfg.book_key) {
            Some(b) => b,
            None => continue,
        };

        let base_addr = match find_addr(cfg.base_sym) {
            Some(a) => a,
            None => {
                if cfg.base_sym == "WHYPE" { addrs::WHYPE } else { continue; }
            }
        };
        let quote_addr = find_addr("USDC").unwrap_or(addrs::USDC);

        let tid_base = graph.add_token(base_addr, cfg.base_dec, cfg.base_sym.as_bytes());
        let tid_quote = graph.add_token(quote_addr, 6, b"USDC");

        let mut state = HyperCorePerpState::default();
        state.taker_fee_bps = cfg.taker_fee_bps;
        state.base_decimals = cfg.base_dec;
        state.quote_decimals = 6;

        if let Some(levels) = book.get("levels").and_then(|l| l.as_array()) {
            if levels.len() >= 2 {
                if let Some(bids) = levels[0].as_array() {
                    for (i, bid) in bids.iter().enumerate().take(MAX_BOOK_LEVELS) {
                        let px: f64 = bid.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let sz: f64 = bid.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        state.bids[i] = BookLevel {
                            px_raw: (px * 1_000_000.0) as u64,
                            sz_raw: (sz * 1_000_000.0) as u64,
                        };
                        state.bid_count = (i + 1) as u16;
                    }
                }
                if let Some(asks) = levels[1].as_array() {
                    for (i, ask) in asks.iter().enumerate().take(MAX_BOOK_LEVELS) {
                        let px: f64 = ask.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        let sz: f64 = ask.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                        state.asks[i] = BookLevel {
                            px_raw: (px * 1_000_000.0) as u64,
                            sz_raw: (sz * 1_000_000.0) as u64,
                        };
                        state.ask_count = (i + 1) as u16;
                    }
                }
            }
        }

        if state.bid_count > 0 { state.mark_px_raw = state.bids[0].px_raw; }
        if state.ask_count > 0 && state.mark_px_raw == 0 { state.mark_px_raw = state.asks[0].px_raw; }
        state.oracle_px_raw = state.mark_px_raw;

        let pool_addr = Address::with_last_byte(0xD0 + perp_configs.iter().position(|c| c.book_key == cfg.book_key).unwrap_or(0) as u8);
        if graph.pool_count < MAX_POOLS {
            graph.add_pool(PoolEntry {
                address: pool_addr,
                token0: tid_base,
                token1: tid_quote,
                data: PoolData::HyperCorePerp(state),
            });
        }
    }
}

/// Replay swap logs from a block onto the pool graph.
fn replay_swap_logs(graph: &mut PoolGraph, logs: &[serde_json::Value]) {
    for log in logs {
        let topic0 = log.get("topic0").and_then(|v| v.as_str()).unwrap_or("");
        let addr_str = log.get("address").and_then(|v| v.as_str()).unwrap_or("");
        let addr: Address = addr_str.parse().unwrap_or_default();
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

        if topic0 == V3_SWAP_TOPIC && data.len() >= 160 {
            // V3/Algebra Swap: data = amount0 (32) + amount1 (32) + sqrtPriceX96 (32) + liquidity (32) + tick (32)
            let sqrt_px = U256::from_be_slice(&data[64..96]);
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
            // V2 Sync: data = reserve0 (32) + reserve1 (32)
            let r0 = U256::from_be_slice(&data[0..32]);
            let r1 = U256::from_be_slice(&data[32..64]);

            let pool = graph.pool_mut(pid);
            if let PoolData::UniV2(s) = &mut pool.data {
                s.reserve0 = r0.to::<u128>();
                s.reserve1 = r1.to::<u128>();
            }
            graph.state_version += 1;
        }
    }
}

/// Update HyperCore @107 (WHYPE/USDC) spot book top-of-book from L1Read precompile values.
fn update_hypercore_bbo(graph: &mut PoolGraph, block: &BlockSnapshot) {
    // Find the HyperCore @107 pool
    for i in 0..graph.pool_count {
        let pool = match graph.pools[i].as_mut() {
            Some(p) => p,
            None => continue,
        };
        if let PoolData::HyperCoreSpot(ref mut s) = pool.data {
            if s.pair_index == 107 {
                // Shift all L2 levels with the L1Read BBO move to preserve spread & monotonicity
                // (never allowing asks[i] < bids[0] crossed books).
                if block.l1_bbo_10107_bid_raw > 0 && s.bid_count > 0 {
                    let old_bid = s.bids[0].px_raw as i128;
                    let new_bid = block.l1_bbo_10107_bid_raw as i128;
                    let delta = new_bid - old_bid;
                    let n = (s.bid_count as usize).min(MAX_BOOK_LEVELS);
                    for idx in 0..n {
                        let shifted = (s.bids[idx].px_raw as i128 + delta).max(1) as u64;
                        s.bids[idx].px_raw = if idx > 0 {
                            shifted.min(s.bids[idx - 1].px_raw.saturating_sub(1).max(1))
                        } else {
                            shifted
                        };
                    }
                }
                if block.l1_bbo_10107_ask_raw > 0 && s.ask_count > 0 {
                    let old_ask = s.asks[0].px_raw as i128;
                    let min_ask = if s.bid_count > 0 { s.bids[0].px_raw.saturating_add(1) } else { 1 };
                    let new_ask = block.l1_bbo_10107_ask_raw.max(min_ask) as i128;
                    let delta = new_ask - old_ask;
                    let n = (s.ask_count as usize).min(MAX_BOOK_LEVELS);
                    for idx in 0..n {
                        let shifted = (s.asks[idx].px_raw as i128 + delta).max(min_ask as i128) as u64;
                        s.asks[idx].px_raw = if idx > 0 {
                            shifted.max(s.asks[idx - 1].px_raw.saturating_add(1))
                        } else {
                            shifted
                        };
                    }
                }
                if block.l1_spot_107_px_raw > 0 {
                    s.mid_px_raw = block.l1_spot_107_px_raw;
                }
                s.l1_block_number = block.l1_block_number;
                graph.state_version += 1;
                break;
            }
        }
    }
}

/// Hydrate a PoolGraph from pool snapshots.
fn hydrate_graph(graph: &mut PoolGraph, pools: &[PoolSnapshot]) {
    for ps in pools {
        let addr: Address = ps.address.parse().unwrap_or_default();
        let t0: Address = ps.token0.parse().unwrap_or_default();
        let t1: Address = ps.token1.parse().unwrap_or_default();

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
                let fee = ps.fee.unwrap_or(3000);
                PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: fee })
            }
            "univ3" => {
                // Use U256::from_str_radix for sqrt_price_x96 (may overflow u128!)
                let sqrt_px = ps.sqrt_price_x96.as_deref()
                    .map(|s| parse_u256_decimal(s))
                    .unwrap_or(U256::ZERO);
                let liq = ps.liquidity.as_deref()
                    .and_then(|s| s.parse::<u128>().ok())
                    .unwrap_or(0);
                let fee = ps.fee.unwrap_or(3000);
                let ts = ps.tick_spacing.unwrap_or(60);
                let tick = ps.tick.unwrap_or(0);
                PoolData::UniV3(UniV3State {
                    sqrt_price_x96: sqrt_px,
                    liquidity: liq,
                    tick,
                    fee_ppm: fee,
                    tick_spacing: ts,
                    tick_count: 0,
                    ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                })
            }
            "algebra" => {
                let sqrt_px = ps.sqrt_price_x96.as_deref()
                    .map(|s| parse_u256_decimal(s))
                    .unwrap_or(U256::ZERO);
                let liq = ps.liquidity.as_deref()
                    .and_then(|s| s.parse::<u128>().ok())
                    .unwrap_or(0);
                let fee = ps.fee.unwrap_or(3000);
                let ts = ps.tick_spacing.unwrap_or(60);
                let tick = ps.tick.unwrap_or(0);
                PoolData::AlgebraV3(AlgebraV3State {
                    v3: UniV3State {
                        sqrt_price_x96: sqrt_px,
                        liquidity: liq,
                        tick,
                        fee_ppm: fee,
                        tick_spacing: ts,
                        tick_count: 0,
                        ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                    },
                    dynamic_fee_ppm: fee,
                })
            }
            _ => {
                let r0 = ps.reserve0.as_deref().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                let r1 = ps.reserve1.as_deref().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
                PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: ps.fee.unwrap_or(3000) })
            }
        };

        if graph.pool_count < MAX_POOLS {
            graph.add_pool(PoolEntry { address: addr, token0: tid0, token1: tid1, data });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backtest_empty_scenario() {
        let scenario = ScenarioFile {
            snapshot_block: 0,
            tokens: serde_json::json!({}),
            pools: vec![],
            blocks: vec![],
            pga: PgaModel::default(),
            hypercore: serde_json::json!({}),
        };
        let params = StrategyParams::default();
        let m = run_backtest(&scenario, &params);
        assert_eq!(m.blocks, 0);
    }

    #[test]
    fn parse_large_sqrt_price() {
        // Some pools have sqrt_price_x96 > u128::MAX
        let large = "340282366920938463463374607431768211456"; // 2^128
        let v = parse_u256_decimal(large);
        assert!(v > U256::from(u128::MAX));
    }
}
