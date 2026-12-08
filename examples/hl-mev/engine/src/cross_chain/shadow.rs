//! Live Cross-Chain Shadow Scanner.
//! Fetches REAL live HyperCore metaAndAssetCtxs + l2Book from https://api.hyperliquid.xyz/info
//! AND REAL live Ethereum mainnet UniV3 pool slot0/liquidity via eth_call.

use super::planner;
use super::types::*;
use alloy_primitives::U256;

#[derive(Clone, Copy, Debug)]
pub struct PoolConfig {
    pub address: &'static str,
    pub asset_symbol: &'static str,
    pub is_base_token0: bool,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    pub fee_ppm: u32,
    pub quote_is_weth: bool,
}

pub static SHADOW_POOLS: &[PoolConfig] = &[
    // ---- Existing 30bps / 5bps / 100bps pools ----
    PoolConfig { address: "88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640", asset_symbol: "ETH",
        is_base_token0: false, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    PoolConfig { address: "11b815efB8f581194ae79006d24E0d814B7697F6", asset_symbol: "ETH",
        is_base_token0: true, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    PoolConfig { address: "99ac8cA7087fA4A2A1FB6357269965A2014ABc35", asset_symbol: "BTC",
        is_base_token0: true, base_decimals: 8, quote_decimals: 6, fee_ppm: 3000, quote_is_weth: false },
    PoolConfig { address: "CBCdF9626bC03E24f779434178A73a0B4bad62eD", asset_symbol: "BTC",
        is_base_token0: true, base_decimals: 8, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "5aB53EE1d50eeF2C1DD3d5402789cd27bB52c1bB", asset_symbol: "AAVE",
        is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "1d42064Fc4Beb5F8aAF85F4617AE8b3b5B8Bd801", asset_symbol: "UNI",
        is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "a6Cc3C2531FdaA6Ae1A3CA84c2855806728693e8", asset_symbol: "LINK",
        is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "68F5C0A2DE713a54991E01858Fd27a3832198770", asset_symbol: "ENA",
        is_base_token0: true, base_decimals: 18, quote_decimals: 6, fee_ppm: 10000, quote_is_weth: false },
    PoolConfig { address: "02950460E2b9529D0E00284A5fA2d7bDF3fA4d72", asset_symbol: "USDe",
        is_base_token0: true, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    PoolConfig { address: "a3f558aEbaaEf0e3BB8e8a4FC0E5C1a6b8d6A7A5", asset_symbol: "LDO",
        is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "57af956d3E2cCa3B86f3D8C6772C03c6f9D15A05", asset_symbol: "PENDLE",
        is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "919Fa96e88d67499339577Fa202345436bcDaf79", asset_symbol: "CRV",
        is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 10000, quote_is_weth: true },
    // ---- Low-fee 1bps and 5bps Ethereum mainnet UniV3 pools ----
    // USDC/USDT 1bps
    PoolConfig { address: "3416cF6C708Da44DB2624D63ea0AAef7113527C6", asset_symbol: "USDe",
        is_base_token0: true, base_decimals: 6, quote_decimals: 6, fee_ppm: 100, quote_is_weth: false },
    // WBTC/WETH 5bps
    PoolConfig { address: "4585FE77225b41b697C938B018E2Ac67Ac5a20c0", asset_symbol: "BTC",
        is_base_token0: true, base_decimals: 8, quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    // WETH/USDC 5bps (token0=WETH on this pool)
    PoolConfig { address: "88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640", asset_symbol: "ETH",
        is_base_token0: false, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    // WETH/USDT 5bps
    PoolConfig { address: "11b815efB8f581194ae79006d24E0d814B7697F6", asset_symbol: "ETH",
        is_base_token0: true, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    // USDe/USDT 1bps
    PoolConfig { address: "435664008F38B0DB37d10ee9bb06a1561dC22185", asset_symbol: "USDe",
        is_base_token0: true, base_decimals: 18, quote_decimals: 6, fee_ppm: 100, quote_is_weth: false },
];

pub static HL_PERP_COINS: &[&str] = &["ETH", "BTC", "AAVE", "UNI", "LINK", "ENA", "LDO", "PENDLE", "CRV"];

const SLOT0_SELECTOR: &str = "3850c7bd";
const LIQUIDITY_SELECTOR: &str = "1a686502";

#[derive(Clone, Debug)]
pub struct ShadowTickReport {
    pub tick: usize,
    pub assets_scanned: u16,
    pub opportunities_found: usize,
    pub best_spread_bps: f64,
    pub best_net_profit_usd: f64,
    pub best_asset: [u8; 8],
    pub best_direction: &'static str,
    pub scan_time_us: u64,
    pub eth_pools_live: u16,
    pub hl_perps_live: u16,
}

async fn eth_call(rpc: &str, to: &str, data: &str) -> Result<Vec<u8>, String> {
    let body = serde_json::json!({"jsonrpc": "2.0", "method": "eth_call",
        "params": [{"to": format!("0x{to}"), "data": format!("0x{data}")}, "latest"], "id": 1});
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10))
        .build().map_err(|e| format!("client: {e}"))?;
    let resp = client.post(rpc).json(&body).send().await.map_err(|e| format!("rpc: {e}"))?;
    let json: serde_json::Value = resp.json().await.map_err(|e| format!("parse: {e}"))?;
    let result = json.get("result").and_then(|v| v.as_str()).ok_or_else(|| "no result".to_string())?;
    let hex = result.trim_start_matches("0x");
    alloy_primitives::hex::decode(hex).map_err(|e| format!("hex: {e}"))
}

async fn fetch_pool_state(rpc: &str, cfg: &PoolConfig, eth_price_usd: f64) -> EthPool {
    let mut pool = EthPool { fee_ppm: cfg.fee_ppm, base_decimals: cfg.base_decimals,
        quote_decimals: cfg.quote_decimals, is_base_token0: cfg.is_base_token0,
        quote_usd_price: if cfg.quote_is_weth { eth_price_usd } else { 1.0 },
        active: false, ..EthPool::default() };
    let slot0_data = match eth_call(rpc, cfg.address, SLOT0_SELECTOR).await {
        Ok(d) if d.len() >= 64 => d, _ => return pool, };
    let sqrt_price_x96 = U256::from_be_slice(&slot0_data[0..32]);
    pool.sqrt_price_x96_f64 = crate::venues::univ3::u256_to_f64(sqrt_price_x96);
    let liq_data = match eth_call(rpc, cfg.address, LIQUIDITY_SELECTOR).await {
        Ok(d) if d.len() >= 32 => d, _ => return pool, };
    let liq = U256::from_be_slice(&liq_data[0..32]);
    pool.liquidity = crate::venues::univ3::u256_to_f64(liq);
    if pool.sqrt_price_x96_f64 > 0.0 && pool.liquidity > 0.0 { pool.active = true; }
    pool
}

async fn fetch_hl_meta() -> Result<serde_json::Value, String> {
    let body = serde_json::json!({"type": "metaAndAssetCtxs"});
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10))
        .build().map_err(|e| format!("client: {e}"))?;
    let resp = client.post("https://api.hyperliquid.xyz/info")
        .json(&body).send().await.map_err(|e| format!("hl meta: {e}"))?;
    resp.json().await.map_err(|e| format!("parse: {e}"))
}

async fn fetch_hl_l2(coin: &str) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({"type": "l2Book", "coin": coin});
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10))
        .build().map_err(|e| format!("client: {e}"))?;
    let resp = client.post("https://api.hyperliquid.xyz/info")
        .json(&body).send().await.map_err(|e| format!("hl l2: {e}"))?;
    resp.json().await.map_err(|e| format!("parse: {e}"))
}

fn parse_l2_levels(book: &serde_json::Value, side_idx: usize) -> ([XLevel; MAX_L2_LEVELS], u8) {
    let mut levels = [XLevel::default(); MAX_L2_LEVELS];
    let mut count = 0u8;
    if let Some(sides) = book.get("levels").and_then(|v| v.as_array()) {
        if let Some(side) = sides.get(side_idx).and_then(|v| v.as_array()) {
            for (i, entry) in side.iter().enumerate() {
                if i >= MAX_L2_LEVELS { break; }
                let px = entry.get("px").and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let sz = entry.get("sz").and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                if px > 0.0 && sz > 0.0 { levels[i] = XLevel { px, sz }; count = (i + 1) as u8; }
            }
        }
    }
    (levels, count)
}

fn find_hl_asset_index(meta: &serde_json::Value, coin: &str) -> Option<usize> {
    meta.as_array().and_then(|arr| arr.first()).and_then(|m| m.get("universe"))
        .and_then(|u| u.as_array()).and_then(|universe| {
            universe.iter().position(|entry| entry.get("name").and_then(|n| n.as_str()) == Some(coin))
        })
}

fn extract_asset_ctx(meta: &serde_json::Value, idx: usize) -> (f64, f64, f64) {
    let ctxs = meta.as_array().and_then(|arr| arr.get(1)).and_then(|v| v.as_array());
    if let Some(ctxs) = ctxs {
        if let Some(ctx) = ctxs.get(idx) {
            let mark = ctx.get("markPx").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let oracle = ctx.get("oraclePx").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let funding = ctx.get("funding").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            return (mark, oracle, funding * 8.0 * BPS_DENOM);
        }
    }
    (0.0, 0.0, 0.0)
}

pub async fn run_hl_eth_shadow(eth_rpc: &str, ticks: usize) -> Vec<ShadowTickReport> {
    let mut reports = Vec::new();
    for tick_idx in 0..ticks {
        eprintln!("--- Cross-chain shadow tick {}/{} ---", tick_idx + 1, ticks);
        let meta = match fetch_hl_meta().await { Ok(m) => m, Err(e) => { eprintln!("  HL meta: {e}"); continue; } };
        let eth_price_usd = find_hl_asset_index(&meta, "ETH")
            .map(|i| { let (m,_,_) = extract_asset_ctx(&meta, i); if m > 0.0 { m } else { 3500.0 } })
            .unwrap_or(3500.0);
        let mut state = CrossChainState::new_boxed();
        state.params.eth_price_usd = eth_price_usd;
        state.params.eth_gas_price_gwei = 20.0;
        state.params.now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let (mut hl_perps_live, mut eth_pools_live) = (0u16, 0u16);
        for &coin in HL_PERP_COINS {
            let hl_idx = match find_hl_asset_index(&meta, coin) { Some(i) => i, None => { eprintln!("  {coin}: not found"); continue; } };
            let (mark, oracle, funding) = extract_asset_ctx(&meta, hl_idx);
            if mark <= 0.0 { continue; }
            let book = match fetch_hl_l2(coin).await { Ok(b) => b, Err(e) => { eprintln!("  {coin} l2: {e}"); continue; } };
            let (bids, bid_count) = parse_l2_levels(&book, 0);
            let (asks, ask_count) = parse_l2_levels(&book, 1);
            let mut asset = CrossAsset::default();
            asset.set_symbol(coin.as_bytes()); asset.active = true; asset.has_perp = true;
            asset.perp_taker_fee_bps = HYPERCORE_TAKER_FEE_BPS;
            asset.perp_mark_px = mark; asset.perp_oracle_px = oracle; asset.perp_funding_rate_8h_bps = funding;
            asset.perp_bids = bids; asset.perp_bid_count = bid_count;
            asset.perp_asks = asks; asset.perp_ask_count = ask_count;
            asset.perp_update_ms = state.params.now_ms; hl_perps_live += 1;
            let mut pool_idx = 0u8;
            for cfg in SHADOW_POOLS {
                if cfg.asset_symbol != coin || pool_idx as usize >= MAX_ETH_POOLS_PER_ASSET { continue; }
                let pool = fetch_pool_state(eth_rpc, cfg, eth_price_usd).await;
                if pool.active { eth_pools_live += 1; }
                asset.eth_pools[pool_idx as usize] = pool; pool_idx += 1;
            }
            asset.eth_pool_count = pool_idx; state.add_asset(asset);
        }
        let mut output = CrossChainOutput::default();
        planner::scan_all(&state, &mut output);
        let mut best = CrossPlan::default();
        for pi in 0..output.plan_count {
            if output.plans[pi].net_profit_usd > best.net_profit_usd { best = output.plans[pi]; }
        }
        let best_sym = if (best.asset_idx as usize) < state.asset_count as usize {
            state.assets[best.asset_idx as usize].symbol } else { [0u8; 8] };
        let best_dir_str = match best.direction {
            CrossDirection::BuyEthSellHl => "buy_eth_sell_hl",
            CrossDirection::SellEthBuyHl => "sell_eth_buy_hl",
        };
        println!("tick={} assets={} eth_pools={} hl_perps={} opps={} scan_us={}",
            tick_idx+1, output.assets_scanned, eth_pools_live, hl_perps_live, output.plan_count, output.scan_time_us);

        // Collect ALL spreads (even when net profit <= 0) for top-3 closest display
        let mut all_spreads: Vec<(f64, String, &str)> = Vec::new();
        for ai in 0..state.asset_count as usize {
            let asset = &state.assets[ai];
            if !asset.active || !asset.has_perp || asset.perp_bid_count == 0 || asset.perp_ask_count == 0 {
                continue;
            }
            let hl_mid = (asset.perp_bids[0].px + asset.perp_asks[0].px) / 2.0;
            if hl_mid <= 0.0 { continue; }
            for pi in 0..asset.eth_pool_count as usize {
                let pool = &asset.eth_pools[pi];
                if !pool.active { continue; }
                let eth_mid = planner::eth_pool_mid_price(pool);
                if eth_mid <= 0.0 { continue; }
                let spread_bps = ((hl_mid - eth_mid) / eth_mid).abs() * 10_000.0;
                let fee_label = match pool.fee_ppm {
                    100 => "1bps", 500 => "5bps", 3000 => "30bps", 10000 => "100bps", _ => "?bps",
                };
                all_spreads.push((spread_bps, asset.symbol_str().to_string(), fee_label));
            }
        }
        // Sort by absolute spread ascending (tightest first)
        all_spreads.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let top_n = all_spreads.len().min(3);
        if top_n > 0 {
            println!("  top-{} closest spreads:", top_n);
            for i in 0..top_n {
                let (bps, sym, fee_tier) = &all_spreads[i];
                println!("    {}: {:.2}bps (pool fee={})", sym, bps, fee_tier);
            }
        }

        for pi in 0..output.plan_count {
            let p = &output.plans[pi];
            let ai = p.asset_idx as usize;
            let sym = if ai < state.asset_count as usize { state.assets[ai].symbol_str() } else { "?" };
            let dir = match p.direction { CrossDirection::BuyEthSellHl => "buy_eth->sell_hl", CrossDirection::SellEthBuyHl => "sell_eth->buy_hl" };
            let mode = match p.mode { CrossMode::DeltaNeutral => "delta_neutral", CrossMode::BridgeSpot => "bridge_spot" };
            println!("  {} {} {} spread={:.1}bps size={:.4} net=${:.2} gas=${:.2} hl_fee=${:.2} titan=${:.2}",
                sym, mode, dir, p.gross_spread_bps, p.optimal_size_base, p.net_profit_usd, p.eth_gas_usd, p.hl_fee_usd, p.titan_bid_usd);
        }
        reports.push(ShadowTickReport { tick: tick_idx, assets_scanned: output.assets_scanned,
            opportunities_found: output.plan_count, best_spread_bps: best.gross_spread_bps,
            best_net_profit_usd: best.net_profit_usd, best_asset: best_sym, best_direction: best_dir_str,
            scan_time_us: output.scan_time_us, eth_pools_live, hl_perps_live });
        if tick_idx + 1 < ticks { tokio::time::sleep(std::time::Duration::from_millis(1000)).await; }
    }
    let total_opps: usize = reports.iter().map(|r| r.opportunities_found).sum();
    let hit_rate = if reports.is_empty() { 0.0 } else { reports.iter().filter(|r| r.opportunities_found > 0).count() as f64 / reports.len() as f64 * 100.0 };
    let best_overall = reports.iter().map(|r| r.best_net_profit_usd).fold(0.0f64, f64::max);
    let avg_scan = if reports.is_empty() { 0 } else { reports.iter().map(|r| r.scan_time_us).sum::<u64>() / reports.len() as u64 };
    println!("\n=== Cross-Chain Shadow Summary ===");
    println!("ticks: {}", reports.len());
    println!("total_opportunities: {total_opps}");
    println!("hit_rate: {hit_rate:.1}%");
    println!("best_net_profit_usd: ${best_overall:.2}");
    println!("avg_scan_us: {avg_scan}");
    reports
}