//! Live Cross-Chain Shadow Scanner: HyperCore L2 Orderbooks (20 perps, concurrent) vs
//! 34 Live-Verified Ethereum Mainnet UniV3 Pools (single Multicall3 batch + live gasPrice).

use crate::cross_chain::planner;
use crate::cross_chain::types::*;
use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::{SolCall, sol};
use std::collections::HashMap;

const ETH_MULTICALL3: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");

sol! {
    struct EthCall3 { address target; bool allowFailure; bytes callData; }
    struct EthResult3 { bool success; bytes returnData; }
    function aggregate3(EthCall3[] calldata calls) external payable returns (EthResult3[] memory returnData);
}

#[derive(Clone, Copy)]
pub struct PoolConfig {
    pub address: &'static str,
    pub asset_symbol: &'static str,
    pub is_base_token0: bool,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    pub fee_ppm: u32,
    pub quote_is_weth: bool,
}


/// Automatic per-pool / per-symbol failure backoff & quarantine tracker.
/// Prevents dead or dust Ethereum pools (e.g. off-tick ONDO-USDC / SYRUP-WETH)
/// from burning >95% of RPC calls and starving healthy symbols into stale_book.
#[derive(Clone, Debug, Default)]
pub struct PoolQuarantine {
    entries: HashMap<(String, String), QuarantineEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct QuarantineEntry {
    pub consecutive_failures: u32,
    pub quarantined_until_ms: u64,
    pub total_failures: u64,
    pub last_reason: String,
}

impl PoolQuarantine {
    pub const FAILURE_THRESHOLD: u32 = 2;
    pub const BASE_BACKOFF_MS: u64 = 30_000;
    pub const MAX_BACKOFF_MS: u64 = 600_000;

    pub fn is_quarantined(&self, symbol: &str, pool: &str, now_ms: u64) -> bool {
        self.entries
            .get(&(symbol.to_string(), pool.to_string()))
            .is_some_and(|e| now_ms < e.quarantined_until_ms)
    }

    pub fn remaining_ms(&self, symbol: &str, pool: &str, now_ms: u64) -> u64 {
        self.entries
            .get(&(symbol.to_string(), pool.to_string()))
            .map_or(0, |e| e.quarantined_until_ms.saturating_sub(now_ms))
    }

    /// Record a quote failure. Once consecutive failures reach FAILURE_THRESHOLD,
    /// quarantines the pool with exponential backoff (30s -> 60s -> 120s -> ... -> 600s).
    /// Returns the backoff duration in ms applied (0 if below threshold).
    pub fn record_failure(&mut self, symbol: &str, pool: &str, reason: &str, now_ms: u64) -> u64 {
        let e = self.entries.entry((symbol.to_string(), pool.to_string())).or_default();
        e.consecutive_failures = e.consecutive_failures.saturating_add(1);
        e.total_failures = e.total_failures.saturating_add(1);
        e.last_reason = reason.chars().take(120).collect();
        if e.consecutive_failures >= Self::FAILURE_THRESHOLD {
            let exp = (e.consecutive_failures - Self::FAILURE_THRESHOLD).min(6);
            let backoff = Self::BASE_BACKOFF_MS.saturating_mul(1u64 << exp).min(Self::MAX_BACKOFF_MS);
            e.quarantined_until_ms = now_ms.saturating_add(backoff);
            backoff
        } else {
            0
        }
    }

    pub fn record_success(&mut self, symbol: &str, pool: &str) {
        if let Some(e) = self.entries.get_mut(&(symbol.to_string(), pool.to_string())) {
            e.consecutive_failures = 0;
            e.quarantined_until_ms = 0;
        }
    }

    pub fn quarantined_count(&self, now_ms: u64) -> usize {
        self.entries.values().filter(|e| now_ms < e.quarantined_until_ms).count()
    }
}

pub static SHADOW_POOLS: &[PoolConfig] = &[
    PoolConfig { address: "e0554a476a092703abdb3ef35c80e0d76d32939f", asset_symbol: "ETH", is_base_token0: false, base_decimals: 18, quote_decimals: 6, fee_ppm: 100, quote_is_weth: false },
    PoolConfig { address: "88e6a0c2ddd26feeb64f039a2c41296fcb3f5640", asset_symbol: "ETH", is_base_token0: false, base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    PoolConfig { address: "c7bbec68d12a0d1830360f8ec58fa599ba1b0e9b", asset_symbol: "ETH", is_base_token0: true,  base_decimals: 18, quote_decimals: 6, fee_ppm: 100, quote_is_weth: false },
    PoolConfig { address: "11b815efb8f581194ae79006d24e0d814b7697f6", asset_symbol: "ETH", is_base_token0: true,  base_decimals: 18, quote_decimals: 6, fee_ppm: 500, quote_is_weth: false },
    PoolConfig { address: "4585fe77225b41b697c938b018e2ac67ac5a20c0", asset_symbol: "BTC", is_base_token0: true,  base_decimals: 8,  quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    PoolConfig { address: "cbcdf9626bc03e24f779434178a73a0b4bad62ed", asset_symbol: "BTC", is_base_token0: true,  base_decimals: 8,  quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "99ac8ca7087fa4a2a1fb6357269965a2014abc35", asset_symbol: "BTC", is_base_token0: true,  base_decimals: 8,  quote_decimals: 6,  fee_ppm: 3000, quote_is_weth: false },
    PoolConfig { address: "4674abc5796e1334b5075326b39b748bee9eaa34", asset_symbol: "AAVE", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    PoolConfig { address: "5ab53ee1d50eef2c1dd3d5402789cd27bb52c1bb", asset_symbol: "AAVE", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "dceaf5d0e5e0db9596a47c0c4120654e80b1d706", asset_symbol: "AAVE", is_base_token0: true, base_decimals: 18, quote_decimals: 6,  fee_ppm: 3000, quote_is_weth: false },
    PoolConfig { address: "faa318479b7755b2dbfdd34dc306cb28b420ad12", asset_symbol: "UNI", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    PoolConfig { address: "1d42064fc4beb5f8aaf85f4617ae8b3b5b8bd801", asset_symbol: "UNI", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "5d4f3c6fa16908609bac31ff148bd002aa6b8c83", asset_symbol: "LINK", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    PoolConfig { address: "a6cc3c2531fdaa6ae1a3ca84c2855806728693e8", asset_symbol: "LINK", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "fad57d2039c21811c8f2b5d5b65308aa99d31559", asset_symbol: "LINK", is_base_token0: true, base_decimals: 18, quote_decimals: 6,  fee_ppm: 3000, quote_is_weth: false },
    PoolConfig { address: "ae4045ffeddf61d570e6d1fe2d71ded1a2e85a88", asset_symbol: "ENA", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 500, quote_is_weth: true },
    PoolConfig { address: "c3db44adc1fcdfd5671f555236eae49f4a8eea18", asset_symbol: "ENA", is_base_token0: true, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "a3f558aebaecaf0e11ca4b2199cc5ed341edfd74", asset_symbol: "LDO",    is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "57af956d3e2cca3b86f3d8c6772c03ddca3eaacb", asset_symbol: "PENDLE", is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "919fa96e88d67499339577fa202345436bcdaf79", asset_symbol: "CRV",    is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "4c83a7f819a5c37d64b4c5a2f8238ea082fa1f4e", asset_symbol: "CRV",    is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 10000, quote_is_weth: true },
    PoolConfig { address: "7b1e5d984a43ee732de195628d20d05cfabc3cc7", asset_symbol: "ONDO",   is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "a8e8c91faa15149f5f6e4a37846dcd58b88b3ec7", asset_symbol: "ONDO",   is_base_token0: false, base_decimals: 18, quote_decimals: 6,  fee_ppm: 3000, quote_is_weth: false },
    PoolConfig { address: "92560c178ce069cc014138ed3c2f5221ba71f58a", asset_symbol: "ENS",    is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "ea4ba4ce14fdd287f380b55419b1c5b6c3f22ab6", asset_symbol: "COMP",   is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "ede8dd046586d22625ae7ff2708f879ef7bdb8cf", asset_symbol: "SNX",    is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "e8c6c9227491c0a8156a0106a0204d881bb7e531", asset_symbol: "MKR",    is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "c8219b876753a85025156b22176c2edea17aac53", asset_symbol: "MORPHO", is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "c2c390c6cd3c4e6c2b70727d35a45e8a072f18ca", asset_symbol: "EIGEN",  is_base_token0: false, base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "7c706586679af2ba6d1a9fc2da9c6af59883fdd3", asset_symbol: "SPX",    is_base_token0: false, base_decimals: 8,  quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "3150b450f8325ac4afbfa52f33ecf00232f1294e", asset_symbol: "SYRUP",  is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "5ae13baaef0620fdae1d355495dc51a17adb4082", asset_symbol: "PAXG",   is_base_token0: true,  base_decimals: 18, quote_decimals: 6,  fee_ppm: 500,  quote_is_weth: false },
    PoolConfig { address: "8a7e585048bda875e64024118c506b14f78166dd", asset_symbol: "PAXG",   is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
    PoolConfig { address: "59354356ec5d56306791873f567d61ebf11dfbd5", asset_symbol: "ARB",    is_base_token0: true,  base_decimals: 18, quote_decimals: 18, fee_ppm: 3000, quote_is_weth: true },
];

pub static HL_PERP_COINS: &[&str] = &[
    "ETH", "BTC", "AAVE", "UNI", "LINK", "ENA", "LDO", "PENDLE", "CRV",
    "ONDO", "ENS", "COMP", "SNX", "MKR", "MORPHO", "EIGEN", "SPX", "SYRUP", "PAXG", "ARB",
];

const SLOT0_BYTES: [u8; 4] = [0x38, 0x50, 0xc7, 0xbd];
const LIQUIDITY_BYTES: [u8; 4] = [0x1a, 0x68, 0x65, 0x02];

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

pub struct LiveCrossSnapshot {
    pub state: Box<CrossChainState>,
    pub hl_asset_indices: HashMap<String, u32>,
    pub lot_decimals: HashMap<String,u8>,
    pub eth_pools_live: u16,
    pub hl_perps_live: u16,
    pub fetch_ms: u64,
}

pub fn parse_l2_levels(book: &serde_json::Value, side_idx: usize) -> ([XLevel; MAX_L2_LEVELS], u8) {
    let mut levels = [XLevel::default(); MAX_L2_LEVELS];
    let mut count = 0u8;
    if let Some(side) = book.get("levels").and_then(|v| v.as_array()).and_then(|s| s.get(side_idx)).and_then(|v| v.as_array()) {
        for (i, entry) in side.iter().enumerate() {
            if i >= MAX_L2_LEVELS { break; }
            let px = entry.get("px").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let sz = entry.get("sz").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            if !px.is_finite() || !sz.is_finite() || px <= 0.0 || sz <= 0.0 { break; }
            levels[i] = XLevel { px, sz };
            count = (i + 1) as u8;
        }
    }
    (levels, count)
}

fn find_hl_asset_index(meta: &serde_json::Value, coin: &str) -> Option<usize> {
    meta.as_array()?.first()?.get("universe")?.as_array()?.iter()
        .position(|e| e.get("name").and_then(|n| n.as_str()) == Some(coin))
}

fn extract_asset_ctx(meta: &serde_json::Value, idx: usize) -> (f64, f64, f64) {
    if let Some(ctx) = meta.as_array().and_then(|a| a.get(1)).and_then(|v| v.as_array()).and_then(|c| c.get(idx)) {
        let mark = ctx.get("markPx").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        let oracle = ctx.get("oraclePx").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        let funding = ctx.get("funding").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        return (mark, oracle, funding * 8.0 * BPS_DENOM);
    }
    (0.0, 0.0, 0.0)
}

async fn fetch_eth_pools_multicall3(client: &reqwest::Client, eth_rpc: &str, eth_price_usd: f64) -> Result<(Vec<EthPool>, f64), String> {
    let mut calls = Vec::with_capacity(SHADOW_POOLS.len() * 2);
    for cfg in SHADOW_POOLS {
        let addr: Address = format!("0x{}", cfg.address).parse().map_err(|e| format!("pool addr: {e}"))?;
        calls.push(EthCall3 { target: addr, allowFailure: true, callData: Bytes::copy_from_slice(&SLOT0_BYTES) });
        calls.push(EthCall3 { target: addr, allowFailure: true, callData: Bytes::copy_from_slice(&LIQUIDITY_BYTES) });
    }
    let mc_cd = aggregate3Call { calls }.abi_encode();
    let mc_body = serde_json::json!({"jsonrpc": "2.0", "method": "eth_call", "params": [{"to": format!("{ETH_MULTICALL3:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(&mc_cd))}, "latest"], "id": 1});
    let gp_body = serde_json::json!({"jsonrpc": "2.0", "method": "eth_gasPrice", "params": [], "id": 2});

    let (mc_resp, gp_resp) = tokio::join!(client.post(eth_rpc).json(&mc_body).send(), client.post(eth_rpc).json(&gp_body).send());
    let gas_gwei = match gp_resp {
        Ok(r) => r.json::<serde_json::Value>().await.ok().and_then(|v| v.get("result")?.as_str().map(String::from))
            .and_then(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok())
            .map(|w| (w as f64 / 1e9).max(0.05)).unwrap_or(1.0),
        Err(_) => 1.0,
    };

    let mc_val: serde_json::Value = mc_resp.map_err(|e| format!("mc net: {e}"))?.json().await.map_err(|e| format!("mc json: {e}"))?;
    let hex_str = mc_val.get("result").and_then(|v| v.as_str()).ok_or("mc missing result")?;
    let raw = alloy_primitives::hex::decode(hex_str.trim_start_matches("0x")).map_err(|e| format!("mc hex: {e}"))?;
    let results = aggregate3Call::abi_decode_returns(&raw).map_err(|e| format!("mc decode: {e}"))?;

    let mut pools = Vec::with_capacity(SHADOW_POOLS.len());
    for (i, cfg) in SHADOW_POOLS.iter().enumerate() {
        let mut pool = EthPool {
            fee_ppm: cfg.fee_ppm, base_decimals: cfg.base_decimals, quote_decimals: cfg.quote_decimals,
            is_base_token0: cfg.is_base_token0, quote_usd_price: if cfg.quote_is_weth { eth_price_usd } else { 1.0 },
            active: false, ..EthPool::default()
        };
        if let (Some(r0), Some(r1)) = (results.get(i * 2), results.get(i * 2 + 1)) {
            if r0.success && r0.returnData.len() >= 64 && r1.success && r1.returnData.len() >= 32 {
                pool.sqrt_price_x96_f64 = crate::venues::univ3::u256_to_f64(U256::from_be_slice(&r0.returnData[0..32]));
                pool.liquidity = crate::venues::univ3::u256_to_f64(U256::from_be_slice(&r1.returnData[0..32]));
                if pool.sqrt_price_x96_f64 > 0.0 && pool.liquidity > 0.0 { pool.active = true; }
            }
        }
        pools.push(pool);
    }
    Ok((pools, gas_gwei))
}

pub async fn fetch_live_cross_state(client: &reqwest::Client, eth_rpc: &str) -> Result<LiveCrossSnapshot, String> {
    let t0 = std::time::Instant::now();
    let meta: serde_json::Value = client.post("https://api.hyperliquid.xyz/info")
        .json(&serde_json::json!({"type": "metaAndAssetCtxs"}))
        .send().await.map_err(|e| format!("hl meta: {e}"))?
        .json().await.map_err(|e| format!("hl meta json: {e}"))?;

    let eth_price_usd = find_hl_asset_index(&meta, "ETH")
        .map(|i| { let (m,_,_) = extract_asset_ctx(&meta, i); if m > 0.0 { m } else { 2000.0 } })
        .unwrap_or(2000.0);

    let mut js = tokio::task::JoinSet::new();
    for &coin in HL_PERP_COINS {
        let c = client.clone();
        js.spawn(async move {
            let r = c.post("https://api.hyperliquid.xyz/info").json(&serde_json::json!({"type": "l2Book", "coin": coin})).send().await;
            let book = match r { Ok(resp) => resp.json::<serde_json::Value>().await.ok(), Err(_) => None };
            (coin, book)
        });
    }

    let eth_fut = fetch_eth_pools_multicall3(client, eth_rpc, eth_price_usd);
    let (eth_res, books) = tokio::join!(eth_fut, async {
        let mut map = HashMap::new();
        while let Some(result) = js.join_next().await {
            if let Ok((coin, Some(b))) = result && b["coin"] == coin {
                map.insert(coin, b);
            }
        }
        map
    });
    let (eth_pools_all, gas_gwei) = eth_res?;

    let mut state = CrossChainState::new_boxed();
    state.params.eth_price_usd = eth_price_usd;
    state.params.eth_gas_price_gwei = gas_gwei;
    state.params.now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;

    let mut hl_asset_indices = HashMap::new();
    let mut lot_decimals = HashMap::new();
    let (mut hl_perps_live, mut eth_pools_live) = (0u16, 0u16);

    for &coin in HL_PERP_COINS {
        let Some(hl_idx) = find_hl_asset_index(&meta, coin) else { continue };
        let (mark, oracle, funding) = extract_asset_ctx(&meta, hl_idx);
        if mark <= 0.0 { continue; }
        let Some(book) = books.get(coin) else { continue };
        let (bids, bid_count) = parse_l2_levels(book, 0);
        let (asks, ask_count) = parse_l2_levels(book, 1);
        if bid_count == 0 || ask_count == 0 { continue; }

        let m = &meta[0]["universe"][hl_idx];
        if m["isDelisted"] == true { continue; }
        let Some(precision) = m["szDecimals"].as_u64().filter(|&d|d<=6) else { continue };
        let Some(updated) = book["time"].as_u64() else { continue };
        lot_decimals.insert(coin.to_string(), precision as u8);
        hl_asset_indices.insert(coin.to_string(), hl_idx as u32);
        let mut asset = CrossAsset::default();
        asset.set_symbol(coin.as_bytes());
        asset.active = true; asset.has_perp = true;
        asset.perp_taker_fee_bps = super::quote::LIVE_TAKER_BPS;
        asset.perp_mark_px = mark; asset.perp_oracle_px = oracle; asset.perp_funding_rate_8h_bps = funding;
        asset.perp_bids = bids; asset.perp_bid_count = bid_count;
        asset.perp_asks = asks; asset.perp_ask_count = ask_count;
        asset.perp_update_ms = updated;
        hl_perps_live += 1;

        let mut pool_idx = 0u8;
        for (i, cfg) in SHADOW_POOLS.iter().enumerate() {
            if cfg.asset_symbol != coin || pool_idx as usize >= MAX_ETH_POOLS_PER_ASSET { continue; }
            let mut pool = eth_pools_all[i];
            if pool.active {
                let mid = planner::eth_pool_mid_price(&pool);
                if !mid.is_finite() || mid <= 0.0 || mid < mark * 0.6 || mid > mark * 1.4 {
                    pool.active = false;
                } else {
                    eth_pools_live += 1;
                }
            }
            asset.eth_pools[pool_idx as usize] = pool;
            pool_idx += 1;
        }
        asset.eth_pool_count = pool_idx;
        state.add_asset(asset);
    }

    Ok(LiveCrossSnapshot { state, hl_asset_indices, lot_decimals, eth_pools_live, hl_perps_live, fetch_ms: t0.elapsed().as_millis() as u64 })
}

pub async fn run_hl_eth_shadow(eth_rpc: &str, ticks: usize) -> Vec<ShadowTickReport> {
    let client = match reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).user_agent("hl-mev/0.1").build() {
        Ok(c) => c, Err(e) => { eprintln!("client err: {e}"); return Vec::new(); }
    };
    let mut reports = Vec::new();
    for tick_idx in 0..ticks {
        let snap = match fetch_live_cross_state(&client, eth_rpc).await {
            Ok(s) => s, Err(e) => { eprintln!("tick {} err: {e}", tick_idx + 1); continue; }
        };
        let mut output = CrossChainOutput::default();
        planner::scan_all(&snap.state, &mut output);
        let mut best = CrossPlan::default();
        for pi in 0..output.plan_count {
            if output.plans[pi].net_profit_usd > best.net_profit_usd { best = output.plans[pi]; }
        }
        let best_sym = if (best.asset_idx as usize) < snap.state.asset_count as usize {
            snap.state.assets[best.asset_idx as usize].symbol } else { [0u8; 8] };
        let best_dir_str = match best.direction { CrossDirection::BuyEthSellHl => "buy_eth_sell_hl", CrossDirection::SellEthBuyHl => "sell_eth_buy_hl" };
        println!("tick={} assets={} eth_pools={} hl_perps={} opps={} gas={:.2}gwei fetch={}ms scan={}us",
            tick_idx + 1, output.assets_scanned, snap.eth_pools_live, snap.hl_perps_live, output.plan_count,
            snap.state.params.eth_gas_price_gwei, snap.fetch_ms, output.scan_time_us);

        let mut all_spreads: Vec<(f64, f64, String, &str)> = Vec::new();
        for ai in 0..snap.state.asset_count as usize {
            let a = &snap.state.assets[ai];
            if !a.active || !a.has_perp || a.perp_bid_count == 0 || a.perp_ask_count == 0 { continue; }
            let hl_mid = (a.perp_bids[0].px + a.perp_asks[0].px) * 0.5;
            if hl_mid <= 0.0 { continue; }
            for pi in 0..a.eth_pool_count as usize {
                let p = &a.eth_pools[pi];
                if !p.active { continue; }
                let eth_mid = planner::eth_pool_mid_price(p);
                if eth_mid <= 0.0 { continue; }
                let gross_bps = ((hl_mid - eth_mid) / eth_mid).abs() * 10_000.0;
                let fee_bps = p.fee_ppm as f64 / 100.0 + a.perp_taker_fee_bps;
                let net_edge_bps = gross_bps - fee_bps;
                let fl = match p.fee_ppm { 100 => "1bps", 500 => "5bps", 3000 => "30bps", 10000 => "100bps", _ => "?bps" };
                all_spreads.push((net_edge_bps, gross_bps, a.symbol_str().to_string(), fl));
            }
        }
        all_spreads.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        println!("  top-5 net spreads (gross - pool_fee - hl_taker):");
        for (net_bps, gross_bps, sym, fl) in all_spreads.iter().take(5) {
            println!("    {sym:7}: net={net_bps:+.2}bps (gross={gross_bps:.2}bps, pool={fl})");
        }
        for pi in 0..output.plan_count {
            let p = &output.plans[pi];
            let sym = if (p.asset_idx as usize) < snap.state.asset_count as usize { snap.state.assets[p.asset_idx as usize].symbol_str() } else { "?" };
            let dir = match p.direction { CrossDirection::BuyEthSellHl => "buy_eth->sell_hl", CrossDirection::SellEthBuyHl => "sell_eth->buy_hl" };
            let mode = match p.mode { CrossMode::DeltaNeutral => "delta_neutral", CrossMode::BridgeSpot => "bridge_spot" };
            println!("  OPP {sym} {mode} {dir} spread={:.1}bps size={:.4} net=${:.2} gas=${:.2} hl_fee=${:.2}",
                p.gross_spread_bps, p.optimal_size_base, p.net_profit_usd, p.eth_gas_usd, p.hl_fee_usd);
        }
        reports.push(ShadowTickReport {
            tick: tick_idx, assets_scanned: output.assets_scanned, opportunities_found: output.plan_count,
            best_spread_bps: best.gross_spread_bps, best_net_profit_usd: best.net_profit_usd,
            best_asset: best_sym, best_direction: best_dir_str, scan_time_us: output.scan_time_us,
            eth_pools_live: snap.eth_pools_live, hl_perps_live: snap.hl_perps_live,
        });
        if tick_idx + 1 < ticks { tokio::time::sleep(std::time::Duration::from_millis(800)).await; }
    }
    reports
}


#[cfg(test)]
mod quarantine_tests {
    use super::*;

    #[test]
    fn quarantine_backs_off_exponentially_and_recovers_on_success() {
        let mut q = PoolQuarantine::default();
        let pool = "a8e8c91faa15149f5f6e4a37846dcd58b88b3ec7";
        assert!(!q.is_quarantined("ONDO", pool, 1_000));
        assert_eq!(q.record_failure("ONDO", pool, "incomplete stable quote", 1_000), 0);
        assert!(!q.is_quarantined("ONDO", pool, 1_000));
        assert_eq!(q.record_failure("ONDO", pool, "incomplete stable quote", 2_000), 30_000);
        assert!(q.is_quarantined("ONDO", pool, 10_000));
        assert_eq!(q.quarantined_count(10_000), 1);
        assert!(!q.is_quarantined("ONDO", pool, 32_001));
        assert_eq!(q.record_failure("ONDO", pool, "incomplete stable quote", 33_000), 60_000);
        assert!(q.is_quarantined("ONDO", pool, 90_000));
        q.record_success("ONDO", pool);
        assert!(!q.is_quarantined("ONDO", pool, 90_000));
        assert_eq!(q.quarantined_count(90_000), 0);
    }
}
