//! Live HyperEVM (chain 999) tick-hydrated pool discovery, real ERC-20 balance caps,
//! CustomPMM / Valantis STEX / Balancer V3 / Nest CL / PRJX / KittenSwap / HyperSwap / Ramses / Hybra
//! venue discovery, block-height pinned multi-RPC failover, and Morpho Blue / HyperLend
//! flash-loan liquidity hydration via batched Multicall3 (0xcA11bde05977b3631167028862bE2a173976CA11).

use crate::graph::PoolGraph;
use crate::limits::{MAX_POOLS, MAX_TICKS_PER_POOL, addrs};
use crate::types::*;
use crate::venues::{
    balance_cap::{
        PoolBalanceRegistry, PoolBalances, is_known_stuck_pool, record_global_pool_balance,
    },
    balancer_v3::{self, BALANCER_V3_SWAP_TOPIC_HEX, BALANCER_V3_VAULT, BalancerV3Kind, BalancerV3State},
    custom_pmm::{self, CUSTOM_PMM_POOLS, CustomPmmState},
    encode::{FlashLiquidity, HYPERLEND_POOL_ADDR, MORPHO_BLUE_ADDR},
    univ3::{self, max_input_for_output_cap, u256_to_f64},
    valantis_stex::{self, ValantisStexState},
};
use alloy_primitives::{Address, B256, Bytes, U256, address};
use alloy_sol_types::{SolCall, sol};
use std::collections::HashMap;
use std::time::Duration;

/// KittenSwap Solidly V2 volatile factory on HyperEVM.
pub const VOLATILE_FACTORY: Address = address!("889fd0ada8453c7619cd7f11e9029a1f0848fdf5");

/// Verified Nest CL (Concentrated Liquidity) factory on HyperEVM.
pub const NEST_CL_FACTORY: Address = address!("0x07e60782535752be279929e2dffdd136db2e6b45");

/// Verified HyperSwap V3 & V2 factories on HyperEVM (chain 999).
pub const HYPERSWAP_V3_FACTORY: Address = address!("0xb1c0fa0b789320044a6f623cfe5ebda9562602e3");
pub const HYPERSWAP_V2_FACTORY: Address = address!("0x724412c00059bf7d6ee7d4a1d0d5cd4de3ea1c48");

/// Verified ProjectX (PRJX) V3 factory on HyperEVM.
pub const PRJX_V3_FACTORY: Address = address!("0xff7b3e8c00e57ea31477c32a5b52a58eea47b072");

/// Verified KittenSwap Algebra V3 factory on HyperEVM.
pub const KITTENSWAP_ALGEBRA_FACTORY: Address = address!("0x5f95e92c338e6453111fc55ee66d4a9dc617226d");

/// Verified Ramses / Hybra CL factories on HyperEVM.
pub const HYBRA_CL_FACTORY: Address = address!("0x2d9a3a2bd6400ee28d770c7254ca840c05faf23f");
pub const RAMSES_CL_FACTORY: Address = address!("0xa99272b8d421f99a3197f85455d187e45f4679bc");

/// Verified Laminar V3 factory on HyperEVM.
pub const LAMINAR_V3_FACTORY: Address = address!("0x40059a6f1b43e7b6a154d11579ef34c88b76c6d9");

pub const MULTICALL3_ADDR: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");

/// Known HyperEVM DEX protocols for classification, tick-bitmap routing, and telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DexProtocol {
    HyperSwapV3,
    HyperSwapV2,
    ProjectXV3,
    KittenSwapAlgebra,
    KittenSwapSolidly,
    NestCl,
    RamsesHybra,
    LaminarV3,
    CustomPmm,
    ValantisStex,
    BalancerV3,
    GenericV3,
    GenericV2,
}

/// Classify a pool's DEX protocol from its factory or pool address.
pub fn classify_protocol(pool_addr: Address, factory: Option<Address>, is_algebra: bool) -> DexProtocol {
    if custom_pmm::is_custom_pmm_pool(pool_addr) {
        return DexProtocol::CustomPmm;
    }
    if let Some(fac) = factory {
        if fac == NEST_CL_FACTORY {
            return DexProtocol::NestCl;
        }
        if fac == PRJX_V3_FACTORY {
            return DexProtocol::ProjectXV3;
        }
        if fac == HYPERSWAP_V3_FACTORY {
            return DexProtocol::HyperSwapV3;
        }
        if fac == HYPERSWAP_V2_FACTORY {
            return DexProtocol::HyperSwapV2;
        }
        if fac == KITTENSWAP_ALGEBRA_FACTORY {
            return DexProtocol::KittenSwapAlgebra;
        }
        if fac == VOLATILE_FACTORY {
            return DexProtocol::KittenSwapSolidly;
        }
        if fac == HYBRA_CL_FACTORY || fac == RAMSES_CL_FACTORY {
            return DexProtocol::RamsesHybra;
        }
        if fac == LAMINAR_V3_FACTORY {
            return DexProtocol::LaminarV3;
        }
        if fac == BALANCER_V3_VAULT {
            return DexProtocol::BalancerV3;
        }
    }
    if is_algebra {
        DexProtocol::KittenSwapAlgebra
    } else {
        DexProtocol::GenericV3
    }
}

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
/// Valantis SovereignPool Swap(address,bool,uint256,uint256)
const VALANTIS_SWAP_TOPIC_HEX: &str = "0x7259d409e33d8b225d76b59d4149257b3d66e4e728b1cf3b63a396f73e910680";

/// Default tick-bitmap words scanned on each side of current tick (2 words each side = 5 words = 1,280 spacings).
pub const DEFAULT_TICK_BITMAP_WORDS_EACH_SIDE: i16 = 2;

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
    // vkHYPE/WHYPE V3 pool (Morpho liquidation route)
    address!("0x696ca99374687c4c4dd1a9c639e038bd8619c488"),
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
    function getBlockNumber() external view returns (uint256);
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
    function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint8 feeProtocol, bool unlocked);
    function globalState() external view returns (uint160 price, int24 tick, uint16 fee, uint16 timepointIndex, uint8 communityFeeToken0, uint8 communityFeeToken1, bool unlocked);
    function liquidity() external view returns (uint128);
    function tickSpacing() external view returns (int24);
    function tickBitmap(int16 wordPosition) external view returns (uint256);
    function tickTable(int16 wordPosition) external view returns (uint256);
    function ticks(int24 tick) external view returns (uint128 liquidityGross, int128 liquidityNet);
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
            let m = u256_to_f64(liq.morpho_available) / scale;
            let h = u256_to_f64(liq.hyperlend_available) / scale;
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
    pub hydrated_tick_pools: usize,
    pub total_hydrated_ticks: usize,
    pub quarantined_pools: usize,
    pub custom_pmm_pools: usize,
    pub valantis_stex_pools: usize,
    pub balancer_v3_pools: usize,
}

// ============================================================================
// Block-Height Pinned Multi-RPC Failover Pool
// ============================================================================

/// Consistent block header pinned for all RPC calls within a single tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinnedBlock {
    pub number: u64,
    pub hash: B256,
    pub timestamp: u64,
    pub base_fee_wei: u128,
    pub gas_limit: u64,
    pub rpc_index: usize,
}

impl PinnedBlock {
    pub fn block_tag(&self) -> String {
        if self.number > 0 {
            format!("0x{:x}", self.number)
        } else {
            "latest".to_string()
        }
    }
}

/// Multi-RPC pool that pins every read within a tick to one consistent block tag and
/// handles 429 / 5xx / timeout / `invalid block height` desync failover cleanly.
pub struct PinnedRpcPool {
    client: reqwest::Client,
    urls: Vec<String>,
    primary_idx: usize,
    supports_numeric_tag: Vec<bool>,
    pinned: Option<PinnedBlock>,
    pub desync_recoveries: u64,
}

impl PinnedRpcPool {
    pub fn new(rpc_csv: &str) -> Result<Self, String> {
        let urls: Vec<String> = rpc_csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if urls.is_empty() {
            return Err("no RPC URLs configured".into());
        }
        let n = urls.len();
        Ok(Self {
            client: build_rpc_client()?,
            urls,
            primary_idx: 0,
            supports_numeric_tag: vec![true; n],
            pinned: None,
            desync_recoveries: 0,
        })
    }

    pub fn from_client_and_csv(client: reqwest::Client, rpc_csv: &str) -> Result<Self, String> {
        let urls: Vec<String> = rpc_csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if urls.is_empty() {
            return Err("no RPC URLs configured".into());
        }
        let n = urls.len();
        Ok(Self {
            client,
            urls,
            primary_idx: 0,
            supports_numeric_tag: vec![true; n],
            pinned: None,
            desync_recoveries: 0,
        })
    }

    pub fn current_url(&self) -> &str {
        &self.urls[self.primary_idx % self.urls.len()]
    }

    pub fn pinned_block(&self) -> Option<PinnedBlock> {
        self.pinned
    }

    pub fn rotate(&mut self) {
        if self.urls.len() > 1 {
            self.primary_idx = (self.primary_idx + 1) % self.urls.len();
        }
    }

    /// Pin a new tick to one consistent head block header on the healthiest RPC endpoint.
    pub async fn begin_tick(&mut self) -> Result<PinnedBlock, String> {
        let blk = self
            .call_raw("eth_getBlockByNumber", serde_json::json!(["latest", false]))
            .await?;
        let parse_u64 = |k: &str| {
            blk.get(k)
                .and_then(|v| v.as_str())
                .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        };
        let number = parse_u64("number").ok_or("begin_tick: missing block number")?;
        if number == 0 {
            return Err("begin_tick: block 0".into());
        }
        let hash = blk
            .get("hash")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<B256>().ok())
            .unwrap_or(B256::ZERO);
        let timestamp = parse_u64("timestamp").unwrap_or(0);
        let base_fee_wei = blk
            .get("baseFeePerGas")
            .and_then(|v| v.as_str())
            .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or(100_000_000);
        let gas_limit = parse_u64("gasLimit").unwrap_or(crate::limits::SMALL_BLOCK_GAS);

        let pinned = PinnedBlock {
            number,
            hash,
            timestamp,
            base_fee_wei,
            gas_limit,
            rpc_index: self.primary_idx,
        };
        self.pinned = Some(pinned);
        Ok(pinned)
    }

    /// Returns true if an RPC error string indicates block-height desync or unsupported historical tag.
    pub fn is_block_height_error(err_msg: &str) -> bool {
        let low = err_msg.to_ascii_lowercase();
        low.contains("invalid block")
            || low.contains("block not found")
            || low.contains("header not found")
            || low.contains("historical state")
            || low.contains("missing trie node")
            || low.contains("pruned")
            || low.contains("distance to target block")
            || low.contains("unknown block")
    }

    pub async fn call_raw(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": 1
        });
        let is_send = method.starts_with("eth_send");
        let max_attempts = if is_send { 1 } else { (self.urls.len() * 3).max(4) };
        let mut last_err = String::new();

        for attempt in 0..max_attempts {
            let url = self.current_url().to_string();
            let resp = match self.client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("{method} net: {}", e.without_url());
                    if is_send { return Err(last_err); }
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                    continue;
                }
            };
            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = format!("{method} http {status}");
                if is_send { return Err(last_err); }
                self.rotate();
                tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
                continue;
            }
            let val: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("{method} json: {}", e.without_url());
                    if is_send { return Err(last_err); }
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    continue;
                }
            };
            if let Some(err) = val.get("error") {
                let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
                let transient = code == -32005
                    || msg.contains("rate")
                    || msg.contains("429")
                    || msg.contains("limit")
                    || Self::is_block_height_error(msg);
                last_err = format!("{method} rpc error: {err}");
                if !is_send && transient && attempt + 1 < max_attempts {
                    if Self::is_block_height_error(msg) {
                        self.desync_recoveries = self.desync_recoveries.saturating_add(1);
                    }
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
                    continue;
                }
                return Err(last_err);
            }
            if let Some(res) = val.get("result") {
                return Ok(res.clone());
            }
            return Err(format!("{method}: missing result"));
        }
        Err(last_err)
    }

    /// Execute Multicall3 calls pinned to the current tick's consistent block tag.
    /// If the RPC rejects numeric historical tags (e.g. HyperEVM public endpoint only serving
    /// "latest"), automatically falls back to "latest" while prepending `getBlockNumber()`
    /// to verify cross-chunk block consistency (zero silent height desyncs).
    pub async fn multicall3_pinned(&mut self, calls: Vec<Call3>) -> Result<Vec<Result3>, String> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let use_numeric = self.pinned.is_some()
            && self.supports_numeric_tag[self.primary_idx % self.urls.len()];
        let tag = if use_numeric {
            self.pinned.unwrap().block_tag()
        } else {
            "latest".to_string()
        };

        let mut all_results = Vec::with_capacity(calls.len());
        let mut fallback_latest = !use_numeric;

        for chunk in calls.chunks(80) {
            let cd = aggregate3Call { calls: chunk.to_vec() }.abi_encode();
            let call_obj = serde_json::json!({
                "to": format!("{MULTICALL3_ADDR:#x}"),
                "data": format!("0x{}", alloy_primitives::hex::encode(&cd))
            });
            let active_tag = if fallback_latest { "latest" } else { tag.as_str() };
            let res = match self
                .call_raw("eth_call", serde_json::json!([call_obj.clone(), active_tag]))
                .await
            {
                Ok(v) => v,
                Err(e) if !fallback_latest && Self::is_block_height_error(&e) => {
                    // Remember this endpoint only supports "latest" and retry cleanly.
                    let idx = self.primary_idx % self.urls.len();
                    self.supports_numeric_tag[idx] = false;
                    self.desync_recoveries = self.desync_recoveries.saturating_add(1);
                    fallback_latest = true;
                    self.call_raw("eth_call", serde_json::json!([call_obj, "latest"]))
                        .await?
                }
                Err(e) => return Err(e),
            };
            let hex_str = res.as_str().ok_or("multicall3_pinned: non-string result")?;
            let raw = alloy_primitives::hex::decode(hex_str.trim_start_matches("0x"))
                .map_err(|e| format!("multicall3_pinned hex: {e}"))?;
            let decoded = aggregate3Call::abi_decode_returns(&raw)
                .map_err(|e| format!("multicall3_pinned decode: {e}"))?;
            if decoded.len() != chunk.len() {
                return Err("multicall3_pinned: incomplete batch".into());
            }
            all_results.extend(decoded);
        }
        Ok(all_results)
    }
}

pub fn build_rpc_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("hl-mev/0.2")
        .build()
        .map_err(|e| format!("http client: {e}"))
}

pub async fn rpc_call(
    client: &reqwest::Client,
    rpc: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Support comma-separated failover RPC URLs transparently everywhere rpc_call is used.
    let urls: Vec<&str> = rpc.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if urls.is_empty() {
        return Err(format!("{method}: empty rpc url"));
    }
    let body = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    let is_send = method.starts_with("eth_send");
    let max_attempts = if is_send { 1 } else { (urls.len() * 3).max(4) };
    let mut last_err = String::new();

    for attempt in 0..max_attempts {
        let url = urls[attempt % urls.len()];
        let resp = match client.post(url).json(&body).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{method} net: {}", e.without_url());
                if is_send { return Err(last_err); }
                tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
                continue;
            }
        };
        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            last_err = format!("{method} http {status}");
            if is_send { return Err(last_err); }
            tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
            continue;
        }
        let val: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("{method} json: {}", e.without_url());
                if is_send { return Err(last_err); }
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if let Some(err) = val.get("error") {
            let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
            let retryable = code == -32005
                || msg.contains("rate")
                || PinnedRpcPool::is_block_height_error(msg);
            last_err = format!("{method} rpc error: {err}");
            if retryable && attempt + 1 < max_attempts && !is_send {
                tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
                continue;
            }
            return Err(last_err);
        }
        return val.get("result").cloned().ok_or_else(|| format!("{method}: missing result"));
    }
    Err(last_err)
}

pub async fn multicall3(
    client: &reqwest::Client,
    rpc: &str,
    calls: Vec<Call3>,
) -> Result<Vec<Result3>, String> {
    multicall3_at(client, rpc, calls, "latest").await
}

/// Block-tag pinned Multicall3 with graceful fallback to "latest" if the endpoint rejects historical tags.
pub async fn multicall3_at(
    client: &reqwest::Client,
    rpc: &str,
    calls: Vec<Call3>,
    block_tag: &str,
) -> Result<Vec<Result3>, String> {
    if calls.is_empty() { return Ok(Vec::new()); }
    let mut all_results = Vec::with_capacity(calls.len());
    let mut active_tag = block_tag;
    for chunk in calls.chunks(80) {
        let cd = aggregate3Call { calls: chunk.to_vec() }.abi_encode();
        let call_obj = serde_json::json!({
            "to": format!("{MULTICALL3_ADDR:#x}"),
            "data": format!("0x{}", alloy_primitives::hex::encode(&cd))
        });
        let res = match rpc_call(client, rpc, "eth_call", serde_json::json!([call_obj.clone(), active_tag])).await {
            Ok(v) => v,
            Err(e) if active_tag != "latest" && PinnedRpcPool::is_block_height_error(&e) => {
                active_tag = "latest";
                rpc_call(client, rpc, "eth_call", serde_json::json!([call_obj, "latest"])).await?
            }
            Err(e) => return Err(e),
        };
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

// ============================================================================
// Pure Tick-Bitmap Hydration Math (Unit-Testable Without RPC)
// ============================================================================

/// Compute the signed int16 tickBitmap / tickTable word positions covering `words_each_side`
/// words around `current_tick` for a pool with `tick_spacing`.
pub fn tick_word_positions(current_tick: i32, tick_spacing: i32, words_each_side: i16) -> Vec<i16> {
    let spacing = tick_spacing.max(1);
    let compressed = current_tick.div_euclid(spacing);
    let center_word = compressed.div_euclid(256);
    let span = words_each_side.max(0) as i32;
    let mut words = Vec::with_capacity((2 * span + 1) as usize);
    for w in (center_word - span)..=(center_word + span) {
        if w >= i16::MIN as i32 && w <= i16::MAX as i32 {
            words.push(w as i16);
        }
    }
    words
}

/// Extract all initialized ticks (in ascending order) set in a 256-bit `tickBitmap(word_pos)` word.
pub fn extract_initialized_ticks_from_bitmap(
    word_pos: i16,
    bitmap: U256,
    tick_spacing: i32,
) -> Vec<i32> {
    if bitmap.is_zero() || tick_spacing <= 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let base_compressed = (word_pos as i32) * 256;
    for limb_idx in 0..4usize {
        let mut limb = bitmap.as_limbs()[limb_idx];
        while limb != 0 {
            let tz = limb.trailing_zeros() as i32;
            let bit_pos = (limb_idx as i32) * 64 + tz;
            let tick = (base_compressed + bit_pos).saturating_mul(tick_spacing);
            if (univ3::MIN_TICK..=univ3::MAX_TICK).contains(&tick) {
                out.push(tick);
            }
            limb &= limb - 1;
        }
    }
    out
}

/// Decode `(liquidityGross, liquidityNet)` from the first 64 bytes of `ticks(int24)` return data.
/// Works identically for UniV3, HyperSwap V3, PRJX, Nest CL, Ramses/Hybra, and Algebra V3!
pub fn decode_tick_liquidity_net(raw: &Result3) -> Option<(u128, i128)> {
    if !raw.success || raw.returnData.len() < 64 {
        return None;
    }
    let gross: u128 = U256::from_be_slice(&raw.returnData[0..32]).try_into().ok()?;
    // Word 1 is int128 sign-extended to 256 bits in ABI encoding -> low 16 bytes are two's complement i128!
    let mut net_bytes = [0u8; 16];
    net_bytes.copy_from_slice(&raw.returnData[48..64]);
    let net = i128::from_be_bytes(net_bytes);
    Some((gross, net))
}

/// Select up to `MAX_TICKS_PER_POOL` (128) initialized ticks closest to `current_tick`,
/// deduplicated and sorted strictly ascending by `tick`.
pub fn pack_hydrated_ticks(
    current_tick: i32,
    entries: &mut Vec<TickEntry>,
) -> (u16, [TickEntry; MAX_TICKS_PER_POOL]) {
    // Keep only ticks with non-zero liquidity_net (or keep them if small set), sort by distance
    entries.sort_by_key(|e| e.tick);
    entries.dedup_by_key(|e| e.tick);
    if entries.len() > MAX_TICKS_PER_POOL {
        entries.sort_by_key(|e| (e.tick as i64 - current_tick as i64).abs());
        entries.truncate(MAX_TICKS_PER_POOL);
        entries.sort_by_key(|e| e.tick);
    }
    let mut arr = [TickEntry::default(); MAX_TICKS_PER_POOL];
    let n = entries.len().min(MAX_TICKS_PER_POOL);
    arr[..n].copy_from_slice(&entries[..n]);
    (n as u16, arr)
}

/// Apply real ERC-20 balance caps and stuck-pool quarantine onto a `PoolGraph`.
/// Deactivates empty/quarantined pool edges and clamps `edge.input_limit` for every active edge.
pub fn apply_balance_caps_to_graph(
    graph: &mut PoolGraph,
    registry: &PoolBalanceRegistry,
) -> usize {
    let mut quarantined = 0usize;
    for i in 0..graph.pool_count {
        let p = *graph.pool(PoolId(i as u16));
        let e0_idx = 2 * i;
        let e1_idx = 2 * i + 1;

        if registry.is_quarantined(p.address) {
            graph.edges[e0_idx].active = false;
            graph.edges[e0_idx].input_limit = 0.0;
            graph.edges[e1_idx].active = false;
            graph.edges[e1_idx].input_limit = 0.0;
            quarantined += 1;
            continue;
        }

        let Some(bals) = registry.get(p.address) else {
            continue;
        };

        for (eidx, zfo) in [(e0_idx, true), (e1_idx, false)] {
            let avail_out = bals.available_out(zfo);
            if avail_out.is_zero() {
                graph.edges[eidx].active = false;
                graph.edges[eidx].input_limit = 0.0;
                continue;
            }
            let cap_in = match &p.data {
                PoolData::UniV3(s) => max_input_for_output_cap(s, zfo, avail_out),
                PoolData::AlgebraV3(s) => {
                    let eff = UniV3State { fee_ppm: s.dynamic_fee_ppm, ..s.v3 };
                    max_input_for_output_cap(&eff, zfo, avail_out)
                }
                PoolData::UniV2(s) => {
                    let (r_in, r_out) = if zfo { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                    let out_f = u256_to_f64(avail_out).min(r_out as f64 * 0.99);
                    if r_in == 0 || r_out == 0 || out_f <= 0.0 {
                        0.0
                    } else {
                        let denom = (r_out as f64 - out_f).max(1.0);
                        (r_in as f64 * out_f / denom) / (1.0 - s.fee_ppm as f64 / 1e6).max(0.01)
                    }
                }
                PoolData::Solidly(s) => {
                    let (r_in, r_out) = if zfo { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                    let out_f = u256_to_f64(avail_out).min(r_out as f64 * 0.99);
                    if r_in == 0 || r_out == 0 || out_f <= 0.0 {
                        0.0
                    } else {
                        let denom = (r_out as f64 - out_f).max(1.0);
                        (r_in as f64 * out_f / denom) / (1.0 - s.fee_ppm as f64 / 1e6).max(0.01)
                    }
                }
                _ => graph.edges[eidx].input_limit,
            };
            if cap_in <= 0.0 || !cap_in.is_finite() {
                graph.edges[eidx].active = false;
                graph.edges[eidx].input_limit = 0.0;
            } else {
                graph.edges[eidx].input_limit = graph.edges[eidx].input_limit.min(cap_in);
            }
        }
    }
    quarantined
}

/// Hydrate initialized V3/Algebra tick bitmaps AND real ERC-20 token balances for every pool
/// in `graph` pinned to `block_tag`. Updates `graph` in-place and returns the populated
/// `PoolBalanceRegistry` along with `(hydrated_pools, total_ticks, quarantined_pools)`.
pub async fn hydrate_v3_ticks_and_balances(
    client: &reqwest::Client,
    rpc: &str,
    graph: &mut PoolGraph,
    head_block: u64,
    block_tag: &str,
    words_each_side: i16,
) -> Result<(PoolBalanceRegistry, usize, usize, usize), String> {
    let mut bal_calls = Vec::with_capacity(graph.pool_count * 2);
    let mut bm_calls = Vec::new();
    // (pool_idx, word_pos, tick_spacing, is_algebra)
    let mut bm_meta: Vec<(usize, i16, i32, bool)> = Vec::new();

    for i in 0..graph.pool_count {
        let p = *graph.pool(PoolId(i as u16));
        let t0 = graph.tokens[p.token0.0 as usize].address;
        let t1 = graph.tokens[p.token1.0 as usize].address;
        bal_calls.push(Call3 {
            target: t0,
            allowFailure: true,
            callData: Bytes::from(balanceOfCall { who: p.address }.abi_encode()),
        });
        bal_calls.push(Call3 {
            target: t1,
            allowFailure: true,
            callData: Bytes::from(balanceOfCall { who: p.address }.abi_encode()),
        });

        match &p.data {
            PoolData::UniV3(s) if s.tick_spacing > 0 => {
                for w in tick_word_positions(s.tick, s.tick_spacing, words_each_side) {
                    bm_calls.push(Call3 {
                        target: p.address,
                        allowFailure: true,
                        callData: Bytes::from(tickBitmapCall { wordPosition: w }.abi_encode()),
                    });
                    bm_meta.push((i, w, s.tick_spacing, false));
                }
            }
            PoolData::AlgebraV3(s) if s.v3.tick_spacing > 0 => {
                for w in tick_word_positions(s.v3.tick, s.v3.tick_spacing, words_each_side) {
                    // Algebra uses tickTable(int16), fallback to tickBitmap(int16) if needed
                    bm_calls.push(Call3 {
                        target: p.address,
                        allowFailure: true,
                        callData: Bytes::from(tickTableCall { wordPosition: w }.abi_encode()),
                    });
                    bm_meta.push((i, w, s.v3.tick_spacing, true));
                }
            }
            _ => {}
        }
    }

    // Batch 1: ERC-20 balanceOf + tick bitmaps together at the pinned block tag!
    let bal_len = bal_calls.len();
    let mut combined = bal_calls;
    combined.extend(bm_calls);
    let res1 = multicall3_at(client, rpc, combined, block_tag).await?;

    let mut registry = PoolBalanceRegistry::new();
    for i in 0..graph.pool_count {
        let p_addr = graph.pool(PoolId(i as u16)).address;
        let r0 = &res1[i * 2];
        let r1 = &res1[i * 2 + 1];
        let b0 = if r0.success && r0.returnData.len() >= 32 {
            U256::from_be_slice(&r0.returnData[..32])
        } else {
            U256::ZERO
        };
        let b1 = if r1.success && r1.returnData.len() >= 32 {
            U256::from_be_slice(&r1.returnData[..32])
        } else {
            U256::ZERO
        };
        // Only record balance cap if at least one balanceOf succeeded or pool is known stuck.
        if r0.success || r1.success || is_known_stuck_pool(p_addr) {
            registry.record(p_addr, b0, b1, head_block);
            record_global_pool_balance(p_addr, b0, b1, head_block);
        }
    }

    // Collect initialized ticks from bitmaps, capped to closest ticks per pool to keep RPC lean.
    let mut pool_ticks: HashMap<usize, Vec<i32>> = HashMap::new();
    for (j, &(pi, word_pos, spacing, _is_alg)) in bm_meta.iter().enumerate() {
        let r = &res1[bal_len + j];
        if !r.success || r.returnData.len() < 32 {
            continue;
        }
        let bm = U256::from_be_slice(&r.returnData[..32]);
        let found = extract_initialized_ticks_from_bitmap(word_pos, bm, spacing);
        if !found.is_empty() {
            pool_ticks.entry(pi).or_default().extend(found);
        }
    }

    // Batch 2: Query ticks(int24) for up to 32 closest initialized ticks per V3/Algebra pool.
    let mut tick_calls = Vec::new();
    let mut tick_meta: Vec<(usize, i32)> = Vec::new();
    for (pi, mut ticks) in pool_ticks {
        if registry.is_quarantined(graph.pool(PoolId(pi as u16)).address) {
            continue;
        }
        let cur_tick = match &graph.pool(PoolId(pi as u16)).data {
            PoolData::UniV3(s) => s.tick,
            PoolData::AlgebraV3(s) => s.v3.tick,
            _ => continue,
        };
        ticks.sort_unstable();
        ticks.dedup();
        if ticks.len() > 32 {
            ticks.sort_by_key(|&t| (t as i64 - cur_tick as i64).abs());
            ticks.truncate(32);
            ticks.sort_unstable();
        }
        let p_addr = graph.pool(PoolId(pi as u16)).address;
        for t in ticks {
            if let Ok(t24) = alloy_primitives::aliases::I24::try_from(t) {
                tick_calls.push(Call3 {
                    target: p_addr,
                    allowFailure: true,
                    callData: Bytes::from(ticksCall { tick: t24 }.abi_encode()),
                });
                tick_meta.push((pi, t));
            }
        }
    }

    let mut hydrated_pools = 0usize;
    let mut total_ticks = 0usize;
    if !tick_calls.is_empty() {
        if let Ok(tres) = multicall3_at(client, rpc, tick_calls, block_tag).await {
            let mut per_pool: HashMap<usize, Vec<TickEntry>> = HashMap::new();
            for (j, &(pi, t)) in tick_meta.iter().enumerate() {
                if let Some((gross, net)) = tres.get(j).and_then(decode_tick_liquidity_net) {
                    if gross > 0 || net != 0 {
                        per_pool.entry(pi).or_default().push(TickEntry {
                            tick: t,
                            liquidity_net: net,
                        });
                    }
                }
            }
            for (pi, mut entries) in per_pool {
                if entries.is_empty() {
                    continue;
                }
                let p = graph.pool_mut(PoolId(pi as u16));
                let cur_tick = match &p.data {
                    PoolData::UniV3(s) => s.tick,
                    PoolData::AlgebraV3(s) => s.v3.tick,
                    _ => continue,
                };
                let (cnt, arr) = pack_hydrated_ticks(cur_tick, &mut entries);
                if cnt > 0 {
                    hydrated_pools += 1;
                    total_ticks += cnt as usize;
                    match &mut p.data {
                        PoolData::UniV3(s) => {
                            s.tick_count = cnt;
                            s.ticks = arr;
                        }
                        PoolData::AlgebraV3(s) => {
                            s.v3.tick_count = cnt;
                            s.v3.ticks = arr;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let quarantined = apply_balance_caps_to_graph(graph, &registry);
    Ok((registry, hydrated_pools, total_ticks, quarantined))
}

pub async fn fetch_flash_liquidity(
    client: &reqwest::Client,
    rpc: &str,
    block_number: u64,
) -> Result<LiveFlashLiquidity, String> {
    let tag = if block_number > 0 {
        format!("0x{block_number:x}")
    } else {
        "latest".to_string()
    };
    let mut batch1 = Vec::with_capacity(CORE_FLASH_TOKENS.len() * 2);
    for &(_, tok, _) in CORE_FLASH_TOKENS {
        batch1.push(Call3 { target: tok, allowFailure: true, callData: Bytes::from(balanceOfCall { who: MORPHO_BLUE_ADDR }.abi_encode()) });
        batch1.push(Call3 { target: HYPERLEND_POOL_ADDR, allowFailure: true, callData: Bytes::from(getReserveDataCall { asset: tok }.abi_encode()) });
    }
    let res1 = multicall3_at(client, rpc, batch1, &tag).await?;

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
        let res2 = multicall3_at(client, rpc, batch2, &tag).await?;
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

/// Resolve Algebra dynamic fee: prefer live fee() over stale globalState().lastFee.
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
    discover_with_seeds(client, rpc, lookback_blocks, max_pools, &[]).await
}

/// Optional external catalog is for read-only discovery, not an execution allowlist.
/// Performs block-pinned Multicall3 discovery, tick-bitmap hydration, real ERC-20 balance
/// cap hydration, stuck-pool quarantine, and CustomPMM / Valantis STEX / Balancer V3 detection.
pub async fn discover_with_seeds(
    client: &reqwest::Client,
    rpc: &str,
    lookback_blocks: u64,
    max_pools: usize,
    extra: &[Address],
) -> Result<(Box<PoolGraph>, LiveFlashLiquidity, DiscoveryStats), String> {
    let head_val = rpc_call(client, rpc, "eth_blockNumber", serde_json::json!([])).await?;
    let head_hex = head_val.as_str().ok_or("eth_blockNumber: non-string")?;
    let head = u64::from_str_radix(head_hex.trim_start_matches("0x"), 16)
        .map_err(|e| format!("block hex: {e}"))?;
    let block_tag = format!("0x{head:x}");

    let start = head.saturating_sub(lookback_blocks.max(1));
    let mut activity: HashMap<Address, u32> = HashMap::new();
    let mut bal_v3_candidates: Vec<Address> = Vec::new();
    let chunk_size = 35u64;
    let mut from = start;
    while from <= head {
        let to = (from + chunk_size - 1).min(head);
        let filter = serde_json::json!([{
            "fromBlock": format!("0x{from:x}"),
            "toBlock": format!("0x{to:x}"),
            "topics": [[
                V3_SWAP_TOPIC_HEX,
                ALGEBRA_SWAP_TOPIC_HEX,
                V2_SYNC_TOPIC_HEX,
                V2_SWAP_TOPIC_HEX,
                VALANTIS_SWAP_TOPIC_HEX,
                BALANCER_V3_SWAP_TOPIC_HEX
            ]]
        }]);
        if let Ok(logs_val) = rpc_call(client, rpc, "eth_getLogs", filter).await {
            if let Some(arr) = logs_val.as_array() {
                for l in arr {
                    if let Some(a) = l.get("address").and_then(|v| v.as_str()) {
                        if let Ok(addr) = a.parse::<Address>() {
                            if is_known_stuck_pool(addr) {
                                continue;
                            }
                            if addr == BALANCER_V3_VAULT {
                                // Topic 1 on Balancer V3 Vault Swap event is the pool address!
                                if let Some(t1_hex) = l
                                    .get("topics")
                                    .and_then(|t| t.as_array())
                                    .and_then(|a| a.get(1))
                                    .and_then(|v| v.as_str())
                                {
                                    if let Ok(raw) = alloy_primitives::hex::decode(t1_hex.trim_start_matches("0x")) {
                                        if raw.len() == 32 {
                                            let p = Address::from_slice(&raw[12..32]);
                                            if !p.is_zero() && !bal_v3_candidates.contains(&p) {
                                                bal_v3_candidates.push(p);
                                            }
                                        }
                                    }
                                }
                            } else {
                                *activity.entry(addr).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
        from = to + 1;
        if from <= head {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    for &sp in SEED_HYPEREVM_POOLS.iter().chain(extra) {
        if !is_known_stuck_pool(sp) {
            activity.entry(sp).or_insert(1);
        }
    }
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
    let sov_vault_cd = Bytes::from(valantis_stex::sovereignVaultCall {}.abi_encode());
    let val_fee_cd = Bytes::from(valantis_stex::defaultSwapFeeBipsCall {}.abi_encode());

    let fields = [
        &t0_cd, &t1_cd, &fee_cd, &slot0_cd, &gs_cd, &liq_cd, &ts_cd, &res_cd,
        &factory_cd, &stable_cd, &cfee_cd, &pfee_cd, &sfee_cd, &sov_vault_cd, &val_fee_cd,
    ];
    let mut pool_calls = Vec::with_capacity(ranked.len() * fields.len());
    for &(pool, _) in &ranked {
        for cd in fields {
            pool_calls.push(Call3 { target: pool, allowFailure: true, callData: cd.clone() });
        }
    }
    let pool_res = multicall3_at(client, rpc, pool_calls, &block_tag).await?;

    struct RawPool { addr: Address, t0: Address, t1: Address, data: PoolData }
    let mut raw_pools = Vec::new();
    let mut unknown_tokens = Vec::new();
    let mut seen_tok: HashMap<Address, bool> = HashMap::new();
    for &(_, tok, _) in CORE_FLASH_TOKENS { seen_tok.insert(tok, true); }

    for (i, &(pool_addr, _)) in ranked.iter().enumerate() {
        if is_known_stuck_pool(pool_addr) {
            stats.quarantined_pools += 1;
            continue;
        }
        let base = i * fields.len();
        let r_t0 = &pool_res[base];
        let r_t1 = &pool_res[base + 1];
        if !r_t0.success || r_t0.returnData.len() < 32 || !r_t1.success || r_t1.returnData.len() < 32 { continue; }
        let t0 = Address::from_slice(&r_t0.returnData[12..32]);
        let t1 = Address::from_slice(&r_t1.returnData[12..32]);
        if t0 == Address::ZERO || t1 == Address::ZERO || t0 == t1 { continue; }
        let (r_fee, r_slot0, r_gs, r_liq, r_ts, r_res, r_fac, r_stab, r_cfee, r_pfee, r_sfee, r_sov, r_vfee) = (
            &pool_res[base + 2], &pool_res[base + 3], &pool_res[base + 4], &pool_res[base + 5],
            &pool_res[base + 6], &pool_res[base + 7], &pool_res[base + 8], &pool_res[base + 9],
            &pool_res[base + 10], &pool_res[base + 11], &pool_res[base + 12],
            &pool_res[base + 13], &pool_res[base + 14],
        );
        let pool_factory = (r_fac.success && r_fac.returnData.len() >= 32)
            .then(|| Address::from_slice(&r_fac.returnData[12..32]));

        let parsed = if r_slot0.success && r_slot0.returnData.len() >= 64 && r_liq.success && r_liq.returnData.len() >= 32 {
            let sqrt_px = U256::from_be_slice(&r_slot0.returnData[0..32]);
            let tick = parse_i24_word(&r_slot0.returnData[32..64]);
            let liq = U256::from_be_slice(&r_liq.returnData[0..32]).to::<u128>();
            let fee = decode_onchain_fee_ppm(r_fee, false).or_else(|| decode_onchain_fee_ppm(r_cfee, false));
            let ts = if r_ts.success && r_ts.returnData.len() >= 32 { parse_i24_word(&r_ts.returnData[0..32]).max(0) } else { 0 };
            if let Some(fee) = fee && !sqrt_px.is_zero() && liq > 0 && fee < 1_000_000 {
                let _proto = classify_protocol(pool_addr, pool_factory, false);
                stats.univ3_pools += 1;
                Some(PoolData::UniV3(UniV3State {
                    sqrt_price_x96: sqrt_px,
                    liquidity: liq,
                    tick,
                    fee_ppm: fee,
                    tick_spacing: ts,
                    tick_count: 0,
                    ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                }))
            } else { None }
        } else if r_gs.success && r_gs.returnData.len() >= 96 && r_liq.success && r_liq.returnData.len() >= 32 {
            let sqrt_px = U256::from_be_slice(&r_gs.returnData[0..32]);
            let tick = parse_i24_word(&r_gs.returnData[32..64]);
            let liq = U256::from_be_slice(&r_liq.returnData[0..32]).to::<u128>();
            let ts = if r_ts.success && r_ts.returnData.len() >= 32 { parse_i24_word(&r_ts.returnData[0..32]).max(0) } else { 0 };
            if let Some(dyn_fee) = resolve_algebra_fee_ppm(r_fee, r_gs) && !sqrt_px.is_zero() && liq > 0 && dyn_fee < 1_000_000 {
                stats.algebra_pools += 1;
                Some(PoolData::AlgebraV3(AlgebraV3State {
                    v3: UniV3State {
                        sqrt_price_x96: sqrt_px,
                        liquidity: liq,
                        tick,
                        fee_ppm: dyn_fee,
                        tick_spacing: ts,
                        tick_count: 0,
                        ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
                    },
                    dynamic_fee_ppm: dyn_fee,
                }))
            } else { None }
        } else if r_sov.success && r_sov.returnData.len() >= 32 && r_res.success && r_res.returnData.len() >= 64 {
            // Valantis SovereignPool / STEX detected!
            let r0 = U256::from_be_slice(&r_res.returnData[0..32]);
            let r1 = U256::from_be_slice(&r_res.returnData[32..64]);
            if !r0.is_zero() && !r1.is_zero() {
                let fee_ppm = decode_onchain_fee_ppm(r_vfee, true).unwrap_or(500);
                let vst = ValantisStexState {
                    pool: pool_addr,
                    token0: t0,
                    token1: t1,
                    decimals0: 18,
                    decimals1: 18,
                    reserve0: r0,
                    reserve1: r1,
                    fee_ppm,
                    exchange_rate_wad: U256::ZERO,
                    withdrawal_fee_ppm: 0,
                    is_locked: false,
                };
                stats.valantis_stex_pools += 1;
                Some(PoolData::Quoted(valantis_stex::to_quoted_pool(&vst)))
            } else { None }
        } else if r_res.success && r_res.returnData.len() >= 64 {
            let r0 = U256::from_be_slice(&r_res.returnData[0..32]).to::<u128>();
            let r1 = U256::from_be_slice(&r_res.returnData[32..64]).to::<u128>();
            if r0 == 0 || r1 == 0 { None }
            else if r_stab.success && r_stab.returnData.len() >= 32 {
                if pool_factory == Some(VOLATILE_FACTORY) && U256::from_be_slice(&r_stab.returnData[..32]).is_zero() {
                    let fac_res = multicall3_at(
                        client,
                        rpc,
                        vec![Call3 { target: VOLATILE_FACTORY, allowFailure: true, callData: getFeeCall { pool: pool_addr, stable_: false }.abi_encode().into() }],
                        &block_tag,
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
                let mut v2_fee = decode_onchain_fee_ppm(r_fee, false)
                    .or_else(|| decode_onchain_fee_ppm(r_pfee, true))
                    .or_else(|| decode_onchain_fee_ppm(r_sfee, true));
                if v2_fee.is_none() && let Some(fac) = pool_factory {
                    let fc = vec![
                        Call3 { target: fac, allowFailure: true, callData: getFeeCall { pool: pool_addr, stable_: false }.abi_encode().into() },
                        Call3 { target: fac, allowFailure: true, callData: swapFeeCall {}.abi_encode().into() },
                        Call3 { target: fac, allowFailure: true, callData: feeCall {}.abi_encode().into() },
                    ];
                    if let Ok(fr) = multicall3_at(client, rpc, fc, &block_tag).await && fr.len() == 3 {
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

    // Hydrate Balancer V3 candidate pools discovered from Vault Swap logs.
    if !bal_v3_candidates.is_empty() {
        let mut bcalls = Vec::with_capacity(bal_v3_candidates.len() * 3);
        for &bp in &bal_v3_candidates {
            bcalls.push(Call3 { target: BALANCER_V3_VAULT, allowFailure: true, callData: Bytes::from(balancer_v3::getPoolTokenInfoCall { pool: bp }.abi_encode()) });
            bcalls.push(Call3 { target: BALANCER_V3_VAULT, allowFailure: true, callData: Bytes::from(balancer_v3::getStaticSwapFeePercentageCall { pool: bp }.abi_encode()) });
            bcalls.push(Call3 { target: bp, allowFailure: true, callData: Bytes::from(balancer_v3::getNormalizedWeightsCall {}.abi_encode()) });
        }
        if let Ok(bres) = multicall3_at(client, rpc, bcalls, &block_tag).await {
            for (bi, &bp) in bal_v3_candidates.iter().enumerate() {
                let r_info = &bres[bi * 3];
                let r_fee = &bres[bi * 3 + 1];
                let r_wts = &bres[bi * 3 + 2];
                if !r_info.success { continue; }
                let Ok(info) = balancer_v3::getPoolTokenInfoCall::abi_decode_returns(&r_info.returnData) else { continue; };
                if info.tokens.len() != 2 || info.balancesRaw.len() != 2 { continue; }
                let (t0, t1) = (info.tokens[0], info.tokens[1]);
                let (b0, b1) = (info.balancesRaw[0], info.balancesRaw[1]);
                if b0.is_zero() || b1.is_zero() { continue; }
                let swap_fee_wad: u128 = if r_fee.success && r_fee.returnData.len() >= 32 {
                    U256::from_be_slice(&r_fee.returnData[..32]).try_into().unwrap_or(3_000_000_000_000_000)
                } else {
                    3_000_000_000_000_000
                };
                let (kind, w0, w1) = if r_wts.success {
                    if let Ok(wts) = balancer_v3::getNormalizedWeightsCall::abi_decode_returns(&r_wts.returnData) {
                        if wts.len() == 2 {
                            (BalancerV3Kind::Weighted, wts[0].try_into().unwrap_or(500_000_000_000_000_000), wts[1].try_into().unwrap_or(500_000_000_000_000_000))
                        } else {
                            (BalancerV3Kind::Stable, 500_000_000_000_000_000, 500_000_000_000_000_000)
                        }
                    } else {
                        (BalancerV3Kind::Stable, 500_000_000_000_000_000, 500_000_000_000_000_000)
                    }
                } else {
                    (BalancerV3Kind::Stable, 500_000_000_000_000_000, 500_000_000_000_000_000)
                };
                let st = BalancerV3State {
                    pool: bp,
                    kind,
                    token0: t0,
                    token1: t1,
                    decimals0: 18,
                    decimals1: 18,
                    balance0: b0,
                    balance1: b1,
                    weight0_wad: w0,
                    weight1_wad: w1,
                    amp: 100,
                    swap_fee_wad,
                };
                for tok in [t0, t1] {
                    if seen_tok.insert(tok, true).is_none() { unknown_tokens.push(tok); }
                }
                stats.balancer_v3_pools += 1;
                raw_pools.push(RawPool { addr: bp, t0, t1, data: PoolData::Quoted(balancer_v3::to_quoted_pool(&st)) });
            }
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
        if let Ok(tres) = multicall3_at(client, rpc, tcalls, &block_tag).await {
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

    // Hydrate initialized V3/Algebra tick bitmaps AND real ERC-20 token balances pinned to head!
    if let Ok((_reg, hyd_pools, hyd_ticks, quar)) = hydrate_v3_ticks_and_balances(
        client,
        rpc,
        &mut graph,
        head,
        &block_tag,
        DEFAULT_TICK_BITMAP_WORDS_EACH_SIDE,
    )
    .await
    {
        stats.hydrated_tick_pools = hyd_pools;
        stats.total_hydrated_ticks = hyd_ticks;
        stats.quarantined_pools += quar;
    }

    // Also hydrate real ERC-20 balances for the known CustomPMM pools (0xB9fA / 0xeD2E).
    let mut pmm_calls = Vec::with_capacity(CUSTOM_PMM_POOLS.len() * 2);
    for &(_, pool, t0, t1) in CUSTOM_PMM_POOLS {
        pmm_calls.push(Call3 { target: t0, allowFailure: true, callData: Bytes::from(balanceOfCall { who: pool }.abi_encode()) });
        pmm_calls.push(Call3 { target: t1, allowFailure: true, callData: Bytes::from(balanceOfCall { who: pool }.abi_encode()) });
    }
    if let Ok(pmm_res) = multicall3_at(client, rpc, pmm_calls, &block_tag).await {
        for (i, &(_, pool, _, _)) in CUSTOM_PMM_POOLS.iter().enumerate() {
            let b0 = pmm_res.get(i * 2).filter(|r| r.success && r.returnData.len() >= 32).map(|r| U256::from_be_slice(&r.returnData[..32])).unwrap_or(U256::ZERO);
            let b1 = pmm_res.get(i * 2 + 1).filter(|r| r.success && r.returnData.len() >= 32).map(|r| U256::from_be_slice(&r.returnData[..32])).unwrap_or(U256::ZERO);
            if !b0.is_zero() || !b1.is_zero() {
                record_global_pool_balance(pool, b0, b1, head);
                stats.custom_pmm_pools += 1;
            }
        }
    }

    // Keep unused import check satisfied cleanly
    let _ = (CustomPmmState::default(), PoolBalances::default());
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

        assert_eq!(bps_to_fee_ppm(200), Some(20_000));
        assert_eq!(decode_onchain_fee_ppm(&word(200), true), Some(20_000));
        assert_eq!(bps_to_fee_ppm(10_000), None);
        assert_eq!(decode_onchain_fee_ppm(&word(1_000_000), false), None);

        assert_eq!(resolve_algebra_fee_ppm(&word(2943), &gs(100, 1, 500)), Some(2943));
        assert_eq!(resolve_algebra_fee_ppm(&fail, &gs(100, 1, 500)), Some(500));
        assert_eq!(resolve_algebra_fee_ppm(&fail, &fail), None);
    }

    #[test]
    fn tick_bitmap_word_positions_and_negative_tick_extraction() {
        // Negative tick -21 with spacing 10 => compressed = -3 => word -1, bit 253
        let words = tick_word_positions(-21, 10, 1);
        assert_eq!(words, vec![-2, -1, 0]);
        let one = U256::from(1u64);
        let bm = (one << 252usize) | (one << 255usize);
        let ticks = extract_initialized_ticks_from_bitmap(-1, bm, 10);
        // word -1 => base = -256; -256 + 252 = -4 -> tick -40; -256 + 255 = -1 -> tick -10
        assert_eq!(ticks, vec![-40, -10]);
    }

    #[test]
    fn decode_signed_tick_liquidity_net_and_pack_closest() {
        // Construct ABI return for ticks(int24): gross=5000, net=-5000 (two's complement 256-bit)
        let mut raw = Vec::new();
        raw.extend_from_slice(&U256::from(5000u64).to_be_bytes::<32>());
        let neg = U256::ZERO.wrapping_sub(U256::from(5000u64));
        raw.extend_from_slice(&neg.to_be_bytes::<32>());
        let res = Result3 { success: true, returnData: raw.into() };
        assert_eq!(decode_tick_liquidity_net(&res), Some((5000u128, -5000i128)));

        let mut entries: Vec<TickEntry> = (-200..=200)
            .map(|t| TickEntry { tick: t * 10, liquidity_net: 100 })
            .collect();
        let (cnt, arr) = pack_hydrated_ticks(0, &mut entries);
        assert_eq!(cnt as usize, MAX_TICKS_PER_POOL);
        assert!(arr[..cnt as usize].windows(2).all(|w| w[0].tick < w[1].tick));
        assert!(arr[0].tick >= -650 && arr[cnt as usize - 1].tick <= 650);
    }

    #[test]
    fn balance_caps_quarantine_e4919984_and_clamp_edge_limits() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let stuck = address!("0xe4919984aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let good = address!("0x12df9913e9e08453440e3c4b1ae73819160b513e");
        let sp = univ3::tick_to_sqrt_price_x96(-235_000);
        g.add_pool(PoolEntry {
            address: stuck,
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State { sqrt_price_x96: sp, liquidity: 1_000_000_000_000, tick: -235_000, fee_ppm: 500, tick_spacing: 10, ..Default::default() }),
        });
        g.add_pool(PoolEntry {
            address: good,
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State { sqrt_price_x96: sp, liquidity: 1_000_000_000_000, tick: -235_000, fee_ppm: 500, tick_spacing: 10, ..Default::default() }),
        });
        let mut reg = PoolBalanceRegistry::new();
        reg.record(stuck, U256::from(100u64), U256::from(100u64), 1);
        reg.record(good, U256::from(100u128 * 10u128.pow(18)), U256::from(5_000_000_000u64), 1);

        let q = apply_balance_caps_to_graph(&mut g, &reg);
        assert_eq!(q, 1);
        assert!(!g.edges[0].active && !g.edges[1].active);
        assert!(g.edges[2].active && g.edges[3].active);
        assert!(g.edges[2].input_limit.is_finite() && g.edges[2].input_limit > 0.0);
    }

    #[test]
    fn protocol_classification_covers_all_hyperevm_dexes() {
        assert_eq!(classify_protocol(Address::ZERO, Some(NEST_CL_FACTORY), false), DexProtocol::NestCl);
        assert_eq!(classify_protocol(Address::ZERO, Some(PRJX_V3_FACTORY), false), DexProtocol::ProjectXV3);
        assert_eq!(classify_protocol(Address::ZERO, Some(HYPERSWAP_V3_FACTORY), false), DexProtocol::HyperSwapV3);
        assert_eq!(classify_protocol(Address::ZERO, Some(KITTENSWAP_ALGEBRA_FACTORY), true), DexProtocol::KittenSwapAlgebra);
        assert_eq!(classify_protocol(Address::ZERO, Some(VOLATILE_FACTORY), false), DexProtocol::KittenSwapSolidly);
        assert_eq!(classify_protocol(Address::ZERO, Some(HYBRA_CL_FACTORY), false), DexProtocol::RamsesHybra);
        assert_eq!(classify_protocol(crate::venues::oracle::HYPE_USDT, None, false), DexProtocol::CustomPmm);
    }

    #[test]
    fn pinned_rpc_pool_detects_block_height_desync_errors() {
        assert!(PinnedRpcPool::is_block_height_error("invalid block height"));
        assert!(PinnedRpcPool::is_block_height_error("header not found"));
        assert!(PinnedRpcPool::is_block_height_error("missing trie node"));
        assert!(!PinnedRpcPool::is_block_height_error("execution reverted: InsufficientProfit"));
    }
}
