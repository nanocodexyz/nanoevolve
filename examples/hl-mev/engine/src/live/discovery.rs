//! Live HyperEVM (chain 999) pool discovery & Morpho Blue / HyperLend flash-loan liquidity hydration
//! using batched Multicall3 (0xcA11bde05977b3631167028862bE2a173976CA11) calls.

use crate::graph::PoolGraph;
use crate::limits::{MAX_POOLS, MAX_TICKS_PER_POOL, addrs};
use crate::types::*;
use crate::venues::encode::{FlashLiquidity, HYPERLEND_POOL_ADDR, MORPHO_BLUE_ADDR};
use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::{SolCall, sol};
use std::collections::HashMap;

pub const VOLATILE_FACTORY: Address = address!("889fd0ada8453c7619cd7f11e9029a1f0848fdf5");

pub const MULTICALL3_ADDR: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");

pub const CORE_FLASH_TOKENS: &[(&str, Address, u8)] = &[
    ("WHYPE", addrs::WHYPE, 18),
    ("USDC", addrs::USDC, 6),
    ("USDT0", addrs::USDT0, 6),
    ("UBTC", addrs::UBTC, 8),
    ("UETH", addrs::UETH, 18),
];

const V3_SWAP_TOPIC_HEX: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
const V2_SYNC_TOPIC_HEX: &str = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e06c903a9fb9bc176";
const V2_SWAP_TOPIC_HEX: &str = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";
const ALGEBRA_SWAP_TOPIC_HEX: &str = "0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83";

/// Seed a connected mainnet graph even during a quiet discovery window.
pub const SEED_HYPEREVM_POOLS: &[Address] = &[
    address!("0x12df9913e9e08453440e3c4b1ae73819160b513e"),
    address!("0x6c9a33e3b592c0d65b3ba59355d5be0d38259285"),
    address!("0xbd19e19e4b70eb7f248695a42208bc1edbbfb57d"),
    address!("0x3c1403335d0ca7d0a73c9e775b25514537c2b809"),
    address!("0x337b56d87a6185cd46af3ac2cdf03cbc37070c30"),
    address!("0xb1fb35a21f2e1dcc6f287bb24bc67199a054adab"),
    address!("0x586304481f7be6cb7738bbb913a693dfdd801480"),
    address!("0xce17208bda21f2d84e1a410f8704ac56038a179d"),
    address!("0x78cc152a531dbde2f3fe7001ad659fa120fa893b"),
    address!("0xda9f36762362e6e87f75aaf9fd68065c88756cd2"),
    address!("0x16c969c457c82b5ad2526426584a8d483633120b"),
    address!("0x9aa281b23341ce69d4b1500367a43cfc42005538"),
    address!("0x6df19a40aaf19d01c2616a1765d4d2a4842bffaf"),
    address!("0xd0f5d7e6edc83ffd6b6ad3f164476dc13464b01f"),
    address!("0x709ca66bf2e0f76fc957d88dc0f34d3662ab2754"),
    address!("0xc477f349f2912e034eac45bc41ec1f643580db2e"),
    address!("0x5a177cf0effb7e0e7115d792e587c1a5a9cbc9d4"),
    address!("0xee02e3a3034e9ef3bd569b140bc9911fcf1ba067"),
    address!("0x20e6e73c91a29d21bde672562a4b16649d66623e"),
    address!("0x46abbdfc675ffa9ddf032c64fee363745204e63e"),
    address!("0xc22fad66665343d385608cc45d2e1484f9ba8d6b"),
    address!("0xc8c4be1dc9b90fabf408fbe8ecc5554b980a07f8"),
    address!("0x5f1cdd16ece38d4527b9a792ca90a11c62b23cab"),
    address!("0x55443b2a8ee28dc35172d9e7d8982b4282415356"),
    address!("0x7319ac5bb90164191bd236c16000fa3f1c29e456"),
    address!("0x613bc619741354a6171692b04228c9640373e54b"),
    address!("0x14422323b36c9d4d88bac178a75ed8e5c5aa5e50"),
    // UBTC/UETH, kHYPE/NEST, DRV and additional WHYPE/stable pairs.
    address!("0xd41b6a5ae88dccb54a58fce3d4a11cd3d6d707b0"),
    address!("0x10e8c38bf10f80316603011444d9a1ddc45781f5"),
    address!("0x0d3e8f6949dcaca02cbd1aaf7ca840f4f36216b7"),
    address!("0x21092837c89a1858aa7e6631fcf77a5f12c10218"),
    address!("0x705d5dda03d170384eb43eb1aa692a6fc548306f"),
    address!("0xbe352daf66af94ccf2012a154a67daef95facb91"),
    address!("0xc5e39db20eccd0d0d7aea13d2abca8fe64ad5991"),
    address!("0x23d95b24ad0c1ff48816a87e1e65dac4fa883afb"),
    address!("0x535f30f50ebda33575242c38b976e681d13db6fa"),
    address!("0xdb544d63d32d9f3e52ff3a8bfe2a374df0463f8d"),
    address!("0x34a4539f9527d20985e3d14e81d8b473015acf9c"),
    address!("0x9eeb4c91e439f89a43920f828854c16f5d415196"),
    address!("0xbe512f5881b85c48d9c17bc5bb2be047d156d696"),
    address!("0x65818645f86f5019680ad79ba7606943d672a5e9"),
    address!("0xaad2e0b0ff0a4124f2d8e5bb9f0809a79b389bc0"),
];

sol! {
    struct Call3 {
        address target;
        bool allowFailure;
        bytes callData;
    }
    struct Result3 {
        bool success;
        bytes returnData;
    }
    function aggregate3(Call3[] calldata calls) external payable returns (Result3[] memory returnData);
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
    function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint8 feeProtocol, bool unlocked);
    function globalState() external view returns (uint160 price, int24 tick, uint16 fee, uint16 timepointIndex, uint8 communityFeeToken0, uint8 communityFeeToken1, bool unlocked);
    function liquidity() external view returns (uint128);
    function tickSpacing() external view returns (int24);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function factory() external view returns (address);
    function stable() external view returns (bool);
    function getFee(address pool, bool stable_) external view returns (uint256);
    function currentFee() external view returns (uint24);
    function pairFee() external view returns (uint256);
    function swapFee() external view returns (uint256);
    function decimals() external view returns (uint8);
    function symbol() external view returns (string);
    function balanceOf(address who) external view returns (uint256);
    function getReserveData(address asset) external view returns (
        uint256 configuration, uint128 liquidityIndex, uint128 currentLiquidityRate,
        uint128 variableBorrowIndex, uint128 currentVariableBorrowRate, uint128 currentStableBorrowRate,
        uint40 lastUpdateTimestamp, uint16 id, address aTokenAddress,
        address stableDebtTokenAddress, address variableDebtTokenAddress,
        address interestRateStrategyAddress, uint128 accruedToTreasury,
        uint128 unbacked, uint128 isolationModeTotalDebt
    );
}

#[derive(Clone, Debug, Default)]
pub struct LiveFlashLiquidity {
    pub block_number: u64,
    pub entries: Vec<(String, Address, u8, FlashLiquidity)>,
}

impl LiveFlashLiquidity {
    pub fn for_token(&self, token: Address) -> FlashLiquidity {
        for (_, addr, _, liq) in &self.entries {
            if *addr == token { return *liq; }
        }
        FlashLiquidity::default()
    }

    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        for (sym, _, dec, liq) in &self.entries {
            let scale = 10f64.powi(*dec as i32);
            let m = crate::venues::univ3::u256_to_f64(liq.morpho_available) / scale;
            let h = crate::venues::univ3::u256_to_f64(liq.hyperlend_available) / scale;
            if m > 0.0 || h > 0.0 {
                parts.push(format!("{sym}(M:{m:.1},HL:{h:.1})"));
            }
        }
        parts.join(" ")
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoveryStats {
    pub head_block: u64,
    pub candidate_pools: usize,
    pub univ3_pools: usize,
    pub algebra_pools: usize,
    pub univ2_pools: usize,
    pub tokens: usize,
}

pub fn build_rpc_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent("hl-mev/0.1")
        .build()
        .map_err(|e| format!("http client: {e}"))
}

pub async fn rpc_call(
    client: &reqwest::Client,
    rpc: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    for attempt in 0..4u64 {
        let resp = client.post(rpc).json(&body).send().await.map_err(|e| format!("{method} net: {}",e.without_url()))?;
        let val: serde_json::Value = resp.json().await.map_err(|e| format!("{method} json: {}",e.without_url()))?;
        if let Some(err) = val.get("error") {
            let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
            if code == -32005 && attempt < 3 && !method.starts_with("eth_send") {
                tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1))).await;
                continue;
            }
            return Err(format!("{method} rpc error: {err}"));
        }
        return val.get("result").cloned().ok_or_else(|| format!("{method}: missing result"));
    }
    Err(format!("{method}: exhausted rate-limit retries"))
}

pub async fn multicall3(
    client: &reqwest::Client,
    rpc: &str,
    calls: Vec<Call3>,
) -> Result<Vec<Result3>, String> {
    if calls.is_empty() { return Ok(Vec::new()); }
    let mut all_results = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(360) {
        let cd = aggregate3Call { calls: chunk.to_vec() }.abi_encode();
        let res = rpc_call(client, rpc, "eth_call", serde_json::json!([{
            "to": format!("{MULTICALL3_ADDR:#x}"),
            "data": format!("0x{}", alloy_primitives::hex::encode(&cd))
        }, "latest"])).await?;
        let hex_str = res.as_str().ok_or("multicall3: non-string result")?;
        let raw = alloy_primitives::hex::decode(hex_str.trim_start_matches("0x"))
            .map_err(|e| format!("multicall3 hex: {e}"))?;
        let decoded = aggregate3Call::abi_decode_returns(&raw)
            .map_err(|e| format!("multicall3 decode: {e}"))?;
        if decoded.len() != chunk.len() { return Err("multicall3: incomplete batch".into()); }
        all_results.extend(decoded);
    }
    Ok(all_results)
}

pub async fn fetch_flash_liquidity(
    client: &reqwest::Client,
    rpc: &str,
    block_number: u64,
) -> Result<LiveFlashLiquidity, String> {
    let mut batch1 = Vec::with_capacity(CORE_FLASH_TOKENS.len() * 2);
    for &(_, tok, _) in CORE_FLASH_TOKENS {
        batch1.push(Call3 { target: tok, allowFailure: true, callData: Bytes::from(balanceOfCall { who: MORPHO_BLUE_ADDR }.abi_encode()) });
        batch1.push(Call3 { target: HYPERLEND_POOL_ADDR, allowFailure: true, callData: Bytes::from(getReserveDataCall { asset: tok }.abi_encode()) });
    }
    let res1 = multicall3(client, rpc, batch1).await?;

    let mut morpho_bals = vec![U256::ZERO; CORE_FLASH_TOKENS.len()];
    let mut batch2 = Vec::new();
    let mut batch2_idx = Vec::new();

    for i in 0..CORE_FLASH_TOKENS.len() {
        let r_m = &res1[i * 2];
        if r_m.success && r_m.returnData.len() >= 32 {
            morpho_bals[i] = U256::from_be_slice(&r_m.returnData[..32]);
        }
        let r_h = &res1[i * 2 + 1];
        if r_h.success && r_h.returnData.len() >= 9 * 32 {
            let atok = Address::from_slice(&r_h.returnData[8 * 32 + 12..9 * 32]);
            if atok != Address::ZERO {
                batch2.push(Call3 { target: CORE_FLASH_TOKENS[i].1, allowFailure: true, callData: Bytes::from(balanceOfCall { who: atok }.abi_encode()) });
                batch2_idx.push(i);
            }
        }
    }

    let mut hl_bals = vec![U256::ZERO; CORE_FLASH_TOKENS.len()];
    if !batch2.is_empty() {
        let res2 = multicall3(client, rpc, batch2).await?;
        for (j, r) in res2.iter().enumerate() {
            if r.success && r.returnData.len() >= 32 {
                hl_bals[batch2_idx[j]] = U256::from_be_slice(&r.returnData[..32]);
            }
        }
    }

    let mut entries = Vec::with_capacity(CORE_FLASH_TOKENS.len());
    for (i, &(sym, tok, dec)) in CORE_FLASH_TOKENS.iter().enumerate() {
        entries.push((sym.to_string(), tok, dec, FlashLiquidity { morpho_available: morpho_bals[i], hyperlend_available: hl_bals[i] }));
    }
    Ok(LiveFlashLiquidity { block_number, entries })
}

fn parse_symbol(data: &[u8]) -> String {
    if let Ok(s) = symbolCall::abi_decode_returns(data) {
        let clean: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').take(8).collect();
        if !clean.is_empty() { return clean; }
    }
    if data.len() >= 32 {
        let raw: String = data[..32].iter().copied().take_while(|&b| b != 0).map(|b| b as char).filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
        if !raw.is_empty() { return raw; }
    }
    "UNK".to_string()
}

fn parse_i24_word(word: &[u8]) -> i32 {
    if word.len() < 32 { return 0; }
    let mut b = [0u8; 4];
    b.copy_from_slice(&word[28..32]);
    i32::from_be_bytes(b)
}


/// Normalize a bps fee (e.g. Solidly factory.getFee returning 200 for 2.00% = 20,000 ppm)
/// into parts-per-million. Rejects values >= 10_000 bps (100%).
#[inline]
pub fn bps_to_fee_ppm(bps: u32) -> Option<u32> {
    (bps < 10_000).then_some(bps * 100)
}

/// Normalize a raw on-chain fee word returned by pairFee()/swapFee()/fee().
/// Standard V3/Algebra fee() is already in ppm (1..999_999); when assume_bps is
/// true (e.g. Solidly factory.getFee), scales bps by 100 into ppm.
#[inline]
pub fn decode_onchain_fee_ppm(raw: &Result3, assume_bps: bool) -> Option<u32> {
    if !raw.success || raw.returnData.len() < 32 {
        return None;
    }
    let val: u32 = U256::from_be_slice(&raw.returnData[..32]).try_into().ok()?;
    if assume_bps {
        bps_to_fee_ppm(val)
    } else if val < 1_000_000 {
        Some(val)
    } else {
        None
    }
}

/// Resolve Algebra dynamic fee: prefer live fee() (verified live: 19 Algebra pools
/// return stale globalState().lastFee=500 while real fee() is 20..2985 ppm),
/// falling back to globalState() word 2 only if fee() is unavailable.
#[inline]
pub fn resolve_algebra_fee_ppm(r_fee: &Result3, r_gs: &Result3) -> Option<u32> {
    if let Some(f) = decode_onchain_fee_ppm(r_fee, false) {
        return Some(f);
    }
    if r_gs.success && r_gs.returnData.len() >= 96 {
        let f: u32 = U256::from_be_slice(&r_gs.returnData[64..96]).try_into().ok()?;
        if f < 1_000_000 {
            return Some(f);
        }
    }
    None
}

pub async fn discover_live_graph(
    client: &reqwest::Client,
    rpc: &str,
    lookback_blocks: u64,
    max_pools: usize,
) -> Result<(Box<PoolGraph>, LiveFlashLiquidity, DiscoveryStats), String> {
    discover_with_seeds(client,rpc,lookback_blocks,max_pools,&[]).await
}

/// Optional external catalog is for read-only discovery, not an execution allowlist.
pub async fn discover_with_seeds(
    client: &reqwest::Client,
    rpc: &str,
    lookback_blocks: u64,
    max_pools: usize,
    extra: &[Address],
) -> Result<(Box<PoolGraph>, LiveFlashLiquidity, DiscoveryStats), String> {
    let head_val = rpc_call(client, rpc, "eth_blockNumber", serde_json::json!([])).await?;
    let head_hex = head_val.as_str().ok_or("eth_blockNumber: non-string")?;
    let head = u64::from_str_radix(head_hex.trim_start_matches("0x"), 16).map_err(|e| format!("block hex: {e}"))?;

    let start = head.saturating_sub(lookback_blocks.max(1));
    let mut activity: HashMap<Address, u32> = HashMap::new();
    let chunk_size = 35u64;
    let mut from = start;
    while from <= head {
        let to = (from + chunk_size - 1).min(head);
        let filter = serde_json::json!([{"fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}"), "topics": [[V3_SWAP_TOPIC_HEX, ALGEBRA_SWAP_TOPIC_HEX, V2_SYNC_TOPIC_HEX, V2_SWAP_TOPIC_HEX]]}]);
        if let Ok(logs_val) = rpc_call(client, rpc, "eth_getLogs", filter).await {
            if let Some(arr) = logs_val.as_array() {
                for l in arr {
                    if let Some(a) = l.get("address").and_then(|v| v.as_str()) {
                        if let Ok(addr) = a.parse::<Address>() {
                            *activity.entry(addr).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        from = to + 1; if from <= head { tokio::time::sleep(std::time::Duration::from_millis(250)).await; }
    }

    for &sp in SEED_HYPEREVM_POOLS.iter().chain(extra) { activity.entry(sp).or_insert(1); }
    let mut ranked: Vec<(Address, u32)> = activity.into_iter().collect();
    ranked.sort_by_key(|(addr, n)| (!SEED_HYPEREVM_POOLS.contains(addr), !extra.contains(addr), std::cmp::Reverse(*n), *addr));
    ranked.truncate(max_pools.min(MAX_POOLS));

    let flash_liq = fetch_flash_liquidity(client, rpc, head).await.unwrap_or_default();
    let mut graph = PoolGraph::new_boxed();
    for &(sym, tok, dec) in CORE_FLASH_TOKENS {
        graph.add_token(tok, dec, sym.as_bytes());
    }
    let mut stats = DiscoveryStats { head_block: head, candidate_pools: ranked.len(), ..DiscoveryStats::default() };
    if ranked.is_empty() { stats.tokens = graph.token_count; return Ok((graph, flash_liq, stats)); }

    let t0_cd = Bytes::from(token0Call {}.abi_encode());
    let t1_cd = Bytes::from(token1Call {}.abi_encode());
    let fee_cd = Bytes::from(feeCall {}.abi_encode());
    let slot0_cd = Bytes::from(slot0Call {}.abi_encode());
    let gs_cd = Bytes::from(globalStateCall {}.abi_encode());
    let liq_cd = Bytes::from(liquidityCall {}.abi_encode());
    let ts_cd = Bytes::from(tickSpacingCall {}.abi_encode());
    let res_cd = Bytes::from(getReservesCall {}.abi_encode());

    let factory_cd = Bytes::from(factoryCall {}.abi_encode());
    let stable_cd = Bytes::from(stableCall {}.abi_encode());
    let cfee_cd = Bytes::from(currentFeeCall {}.abi_encode());
    let pfee_cd = Bytes::from(pairFeeCall {}.abi_encode());
    let sfee_cd = Bytes::from(swapFeeCall {}.abi_encode());
    let fields = [
        &t0_cd, &t1_cd, &fee_cd, &slot0_cd, &gs_cd, &liq_cd, &ts_cd, &res_cd,
        &factory_cd, &stable_cd, &cfee_cd, &pfee_cd, &sfee_cd,
    ];
    let mut pool_calls = Vec::with_capacity(ranked.len() * fields.len());
    for &(pool, _) in &ranked {
        for cd in fields {
            pool_calls.push(Call3 { target: pool, allowFailure: true, callData: cd.clone() });
        }
    }
    let pool_res = multicall3(client, rpc, pool_calls).await?;

    struct RawPool { addr: Address, t0: Address, t1: Address, data: PoolData }
    let mut raw_pools = Vec::new();
    let mut unknown_tokens = Vec::new();
    let mut seen_tok: HashMap<Address, bool> = HashMap::new();
    for &(_, tok, _) in CORE_FLASH_TOKENS { seen_tok.insert(tok, true); }

    for (i, &(pool_addr, _)) in ranked.iter().enumerate() {
        let base = i * fields.len();
        let r_t0 = &pool_res[base];
        let r_t1 = &pool_res[base + 1];
        if !r_t0.success || r_t0.returnData.len() < 32 || !r_t1.success || r_t1.returnData.len() < 32 { continue; }
        let t0 = Address::from_slice(&r_t0.returnData[12..32]);
        let t1 = Address::from_slice(&r_t1.returnData[12..32]);
        if t0 == Address::ZERO || t1 == Address::ZERO || t0 == t1 { continue; }
        let (r_fee, r_slot0, r_gs, r_liq, r_ts, r_res, r_fac, r_stab, r_cfee, r_pfee, r_sfee) = (
            &pool_res[base + 2], &pool_res[base + 3], &pool_res[base + 4], &pool_res[base + 5],
            &pool_res[base + 6], &pool_res[base + 7], &pool_res[base + 8], &pool_res[base + 9],
            &pool_res[base + 10], &pool_res[base + 11], &pool_res[base + 12],
        );
        let pool_factory = (r_fac.success && r_fac.returnData.len() >= 32)
            .then(|| Address::from_slice(&r_fac.returnData[12..32]));

        let parsed = if r_slot0.success && r_slot0.returnData.len() >= 64 && r_liq.success && r_liq.returnData.len() >= 32 {
            let sqrt_px = U256::from_be_slice(&r_slot0.returnData[0..32]);
            let tick = parse_i24_word(&r_slot0.returnData[32..64]);
            let liq = U256::from_be_slice(&r_liq.returnData[0..32]).to::<u128>();
            // Read exact on-chain V3 fee (fee() or currentFee()); never silently assume 3000 ppm.
            let fee = decode_onchain_fee_ppm(r_fee, false).or_else(|| decode_onchain_fee_ppm(r_cfee, false));
            let ts = if r_ts.success && r_ts.returnData.len() >= 32 { parse_i24_word(&r_ts.returnData[0..32]).max(0) } else { 0 };
            if let Some(fee) = fee && !sqrt_px.is_zero() && liq > 0 && fee < 1_000_000 {
                stats.univ3_pools += 1;
                Some(PoolData::UniV3(UniV3State { sqrt_price_x96: sqrt_px, liquidity: liq, tick, fee_ppm: fee, tick_spacing: ts, tick_count: 0, ticks: [TickEntry::default(); MAX_TICKS_PER_POOL] }))
            } else { None }
        } else if r_gs.success && r_gs.returnData.len() >= 96 && r_liq.success && r_liq.returnData.len() >= 32 {
            let sqrt_px = U256::from_be_slice(&r_gs.returnData[0..32]);
            let tick = parse_i24_word(&r_gs.returnData[32..64]);
            let liq = U256::from_be_slice(&r_liq.returnData[0..32]).to::<u128>();
            let ts = if r_ts.success && r_ts.returnData.len() >= 32 { parse_i24_word(&r_ts.returnData[0..32]).max(0) } else { 0 };
            // Prefer live fee() over globalState().lastFee (19 live HyperEVM Algebra pools return stale 500 in globalState).
            if let Some(dyn_fee) = resolve_algebra_fee_ppm(r_fee, r_gs) && !sqrt_px.is_zero() && liq > 0 && dyn_fee < 1_000_000 {
                stats.algebra_pools += 1;
                Some(PoolData::AlgebraV3(AlgebraV3State { v3: UniV3State { sqrt_price_x96: sqrt_px, liquidity: liq, tick, fee_ppm: dyn_fee, tick_spacing: ts, tick_count: 0, ticks: [TickEntry::default(); MAX_TICKS_PER_POOL] }, dynamic_fee_ppm: dyn_fee }))
            } else { None }
        } else if r_res.success && r_res.returnData.len() >= 64 {
            let r0 = U256::from_be_slice(&r_res.returnData[0..32]).to::<u128>();
            let r1 = U256::from_be_slice(&r_res.returnData[32..64]).to::<u128>();
            if r0 == 0 || r1 == 0 { None }
            else if r_stab.success && r_stab.returnData.len() >= 32 {
                // Solidly volatile pair: query exact on-chain factory.getFee(pool, false)
                // (e.g. 200 bps = 20,000 ppm = 2.00%) or pairFee(); never assume 3000 ppm.
                if pool_factory == Some(VOLATILE_FACTORY) && U256::from_be_slice(&r_stab.returnData[..32]).is_zero() {
                    let fac_res = multicall3(
                        client,
                        rpc,
                        vec![Call3 { target: VOLATILE_FACTORY, allowFailure: true, callData: getFeeCall { pool: pool_addr, stable_: false }.abi_encode().into() }],
                    )
                    .await
                    .ok();
                    let fee_ppm = fac_res
                        .as_deref()
                        .and_then(|v| v.first())
                        .and_then(|r| decode_onchain_fee_ppm(r, true))
                        .or_else(|| decode_onchain_fee_ppm(r_pfee, true))
                        .or_else(|| decode_onchain_fee_ppm(r_fee, false));
                    fee_ppm.map(|fp| PoolData::Solidly(SolidlyState {
                        reserve0: r0, reserve1: r1, fee_ppm: fp, stable: false, decimals0: 18, decimals1: 18,
                    }))
                } else { None }
            } else {
                // Check exact on-chain V2 fee getters before falling back to standard UniswapV2 3000 ppm.
                let mut v2_fee = decode_onchain_fee_ppm(r_fee, false)
                    .or_else(|| decode_onchain_fee_ppm(r_pfee, true))
                    .or_else(|| decode_onchain_fee_ppm(r_sfee, true));
                if v2_fee.is_none() && let Some(fac) = pool_factory {
                    let fc = vec![
                        Call3 { target: fac, allowFailure: true, callData: getFeeCall { pool: pool_addr, stable_: false }.abi_encode().into() },
                        Call3 { target: fac, allowFailure: true, callData: swapFeeCall {}.abi_encode().into() },
                        Call3 { target: fac, allowFailure: true, callData: feeCall {}.abi_encode().into() },
                    ];
                    if let Ok(fr) = multicall3(client, rpc, fc).await && fr.len() == 3 {
                        v2_fee = decode_onchain_fee_ppm(&fr[0], true)
                            .or_else(|| decode_onchain_fee_ppm(&fr[1], true))
                            .or_else(|| decode_onchain_fee_ppm(&fr[2], false));
                    }
                }
                stats.univ2_pools += 1;
                Some(PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: v2_fee.unwrap_or(3000) }))
            }
        } else { None };

        if let Some(data) = parsed {
            for tok in [t0, t1] {
                if seen_tok.insert(tok, true).is_none() { unknown_tokens.push(tok); }
            }
            raw_pools.push(RawPool { addr: pool_addr, t0, t1, data });
        }
    }

    if !unknown_tokens.is_empty() {
        let dec_cd = Bytes::from(decimalsCall {}.abi_encode());
        let sym_cd = Bytes::from(symbolCall {}.abi_encode());
        let mut tcalls = Vec::with_capacity(unknown_tokens.len() * 2);
        for &tok in &unknown_tokens {
            tcalls.push(Call3 { target: tok, allowFailure: true, callData: dec_cd.clone() });
            tcalls.push(Call3 { target: tok, allowFailure: true, callData: sym_cd.clone() });
        }
        if let Ok(tres) = multicall3(client, rpc, tcalls).await {
            for (i, &tok) in unknown_tokens.iter().enumerate() {
                if graph.token_count >= crate::limits::MAX_TOKENS { break; }
                let dec = if tres[i * 2].success && tres[i * 2].returnData.len() >= 32 { U256::from_be_slice(&tres[i * 2].returnData[..32]).to::<u8>().min(36) } else { 18 };
                let sym = if tres[i * 2 + 1].success { parse_symbol(&tres[i * 2 + 1].returnData) } else { "UNK".to_string() };
                graph.add_token(tok, dec, sym.as_bytes());
            }
        }
    }

    for rp in raw_pools {
        if graph.pool_count >= MAX_POOLS { break; }
        let Some(tid0) = graph.find_token(rp.t0) else { continue };
        let Some(tid1) = graph.find_token(rp.t1) else { continue };
        if graph.adj_len[tid0.0 as usize] as usize >= crate::limits::MAX_ADJ_PER_TOKEN
            || graph.adj_len[tid1.0 as usize] as usize >= crate::limits::MAX_ADJ_PER_TOKEN { continue; }
        graph.add_pool(PoolEntry { address: rp.addr, token0: tid0, token1: tid1, data: rp.data });
    }
    stats.tokens = graph.token_count;
    Ok((graph, flash_liq, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flash_liquidity_lookup_and_summary() {
        let fl = LiveFlashLiquidity {
            block_number: 53_657_000,
            entries: vec![("WHYPE".into(), addrs::WHYPE, 18, FlashLiquidity { morpho_available: U256::from(100_000_000_000_000_000_000u128), hyperlend_available: U256::from(200_000_000_000_000_000_000u128) })],
        };
        assert_eq!(fl.for_token(addrs::WHYPE).morpho_available, U256::from(100_000_000_000_000_000_000u128));
        assert!(fl.summary_line().contains("WHYPE(M:100.0,HL:200.0)"));
        assert_eq!(fl.for_token(Address::ZERO).morpho_available, U256::ZERO);
    }
    #[test]
    fn multicall3_encodes_cleanly() {
        let cd = aggregate3Call { calls: vec![Call3 { target: addrs::WHYPE, allowFailure: true, callData: Bytes::from(balanceOfCall { who: MORPHO_BLUE_ADDR }.abi_encode()) }] }.abi_encode();
        assert!(cd.len() > 64);
    }

    #[test]
    fn fee_decoders_handle_2pct_solidly_v2_and_algebra_dynamic_fees() {
        let word = |v: u64| Result3 { success: true, returnData: U256::from(v).to_be_bytes::<32>().to_vec().into() };
        let gs = |px: u64, tick: u64, last_fee: u64| {
            let mut b = Vec::new();
            b.extend_from_slice(&U256::from(px).to_be_bytes::<32>());
            b.extend_from_slice(&U256::from(tick).to_be_bytes::<32>());
            b.extend_from_slice(&U256::from(last_fee).to_be_bytes::<32>());
            Result3 { success: true, returnData: b.into() }
        };
        let fail = Result3 { success: false, returnData: Default::default() };

        // Solidly / V2 2% fee (200 bps) -> 20,000 ppm (never mispriced as 3,000 ppm)
        assert_eq!(bps_to_fee_ppm(200), Some(20_000));
        assert_eq!(decode_onchain_fee_ppm(&word(200), true), Some(20_000));
        assert_eq!(bps_to_fee_ppm(10_000), None);
        assert_eq!(decode_onchain_fee_ppm(&word(1_000_000), false), None);

        // Algebra live fee() (e.g. 2943 ppm) overrides stale globalState.lastFee (500 ppm)
        assert_eq!(resolve_algebra_fee_ppm(&word(2943), &gs(100, 1, 500)), Some(2943));
        // Falls back to globalState.lastFee only when fee() fails
        assert_eq!(resolve_algebra_fee_ppm(&fail, &gs(100, 1, 500)), Some(500));
        assert_eq!(resolve_algebra_fee_ppm(&fail, &fail), None);
    }
}
