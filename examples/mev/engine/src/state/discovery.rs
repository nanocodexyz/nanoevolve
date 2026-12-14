//! Startup pool-graph hydration and the on-disk snapshot cache.
//!
//! Discovery is generic: it scans the logs of the most recent blocks for swap and vault events of
//! every supported venue (Uniswap V2 / Sushi, V3, V4 PoolManager, Curve StableSwap / CryptoSwap /
//! Tricrypto, Balancer V2 Vault, ERC-4626), ranks the emitting pools by activity, validates each
//! against its venue's ABI (factory checks keep fee-incompatible forks out), and hydrates exact
//! state with batched JSON-RPC reads pinned to one block. Nothing names a scenario or a pool.
//! The resulting [PoolGraph] is serialized to ~/.cache/mevbot/graph-<block>.json so restarts and
//! backtests load it in milliseconds with zero RPC.

use crate::graph::PoolGraph;
use crate::limits::*;
use crate::state::updater::refresh_pool_edges;
use crate::types::*;
use alloy_primitives::{Address, B256, Bytes, I256, U256, address, keccak256};
use alloy_provider::{Provider, RootProvider, network::Ethereum};
use alloy_rpc_client::{BatchRequest, RpcClient};
use alloy_sol_types::{SolEvent, sol};
use alloy_transport::layers::{OrRetryPolicyFn, RateLimitRetryPolicy, RetryBackoffLayer};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

mod ev {
    use super::sol;
    pub mod v2 {
        use super::sol;
        sol! { event Swap(address indexed sender, uint256 amount0In, uint256 amount1In, uint256 amount0Out, uint256 amount1Out, address indexed to); }
    }
    pub mod v3 {
        use super::sol;
        sol! { event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick); }
    }
    pub mod pancake_v3 {
        use super::sol;
        sol! { event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint128 protocolFeesToken0, uint128 protocolFeesToken1); }
    }
    pub mod v4 {
        use super::sol;
        sol! {
            event Swap(bytes32 indexed id, address indexed sender, int128 amount0, int128 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee);
            event Initialize(bytes32 indexed id, address indexed currency0, address indexed currency1, uint24 fee, int24 tickSpacing, address hooks, uint160 sqrtPriceX96, int24 tick);
        }
    }
    pub mod bal {
        use super::sol;
        sol! { event Swap(bytes32 indexed poolId, address indexed tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut); }
    }
    pub mod curve {
        use super::sol;
        sol! { event TokenExchange(address indexed buyer, int128 sold_id, uint256 tokens_sold, int128 bought_id, uint256 tokens_bought); }
    }
    pub mod crypto {
        use super::sol;
        sol! { event TokenExchange(address indexed buyer, uint256 sold_id, uint256 tokens_sold, uint256 bought_id, uint256 tokens_bought); }
    }
    pub mod tri {
        use super::sol;
        sol! { event TokenExchange(address indexed buyer, uint256 sold_id, uint256 tokens_sold, uint256 bought_id, uint256 tokens_bought, uint256 fee, uint256 packed_price_scale); }
    }
    pub mod vault {
        use super::sol;
        sol! {
            event Deposit(address indexed sender, address indexed owner, uint256 assets, uint256 shares);
            event Withdraw(address indexed sender, address indexed receiver, address indexed owner, uint256 assets, uint256 shares);
        }
    }
    pub mod ekubo {
        use super::sol;
        sol! {
            event PoolInitialized(bytes32 indexed poolId, address token0, address token1, bytes32 config, int32 tick, uint192 sqrtRatio);
        }
    }
    pub mod bal_v3 {
        use super::sol;
        sol! {
            event Swap(address indexed pool, address indexed tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut, uint256 swapFeePercentage, uint256 swapFeeAmount);
        }
    }
    pub mod mav_v2 {
        use super::sol;
        sol! {
            event PoolSwap(address sender, address recipient, uint256 amount, bool tokenAIn, bool exactOutput, int32 tickLimit, uint256 amountIn, uint256 amountOut);
        }
    }
}

/// Block Uniswap V4's PoolManager was deployed at (earliest Initialize log).
pub const V4_DEPLOY_BLOCK: u64 = 21_688_329;
/// Sushi V3 factory (Uniswap-V3-compatible ABI and event layout).
pub const SUSHI_V3_FACTORY: Address = address!("0xbACEB8eC6b9355Dfc0269C18bac9d6E2Bdc29C4F");
/// Aerodrome Slipstream CLFactory (UniV3 Swap ABI + uniswapV3SwapCallback; 6-word slot0).
pub const AERODROME_SLIPSTREAM_FACTORY: Address = address!("0xf4fd2e6c5b60c5b365cd1b96dd6245e6d60414c2");
/// CommunityV3 UniswapV3Factory (exact UniV3 ABI).
pub const COMMUNITY_V3_FACTORY: Address = address!("0x00a38533c68327abe0cc265436e036066e2d6b38");
/// PancakeSwap V2 factory on Ethereum mainnet (UniV2 pair ABI, 25 bps fee).
pub const PANCAKE_V2_FACTORY: Address = address!("0x1097053Fd2ea711dad45caCcc45EfF7548fCB362");
/// PancakeSwap V3 factory on Ethereum mainnet (UniV3 view/tick ABI).
pub const PANCAKE_V3_FACTORY: Address = address!("0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
/// Lista V3 factory on Ethereum mainnet (UniV3 Swap ABI + uniswapV3SwapCallback).
pub const LISTA_V3_FACTORY: Address = address!("0x956920f97690bdd76a6a10c7ba931dec14f61169");
/// Uniswap V4 PositionManager (poolKeys(bytes25) maps 25-byte poolId prefix -> PoolKey).
pub const UNI_V4_POSITION_MANAGER: Address = address!("0xbD216513d74C8cf14cf4747E6AaA6420FF64ee9e");
/// Curve's pseudo address for native ETH.
pub const CURVE_ETH: Address = address!("0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
const SNAPSHOT_VERSION: u32 = 8;
const BATCH_SIZE: usize = 100;
const BATCH_CONCURRENCY: usize = 8;
const LOG_CHUNK_BLOCKS: u64 = 4;
const V4_INIT_WINDOW: u64 = 80_000;
const V4_INIT_IDS_PER_QUERY: usize = 256;

/// What to discover and how much.
#[derive(Clone, Debug)]
pub struct DiscoveryConfig {
    /// Recent blocks whose logs rank candidate pools.
    pub lookback_blocks: u64,
    /// Candidate pools hydrated per venue family, by activity.
    pub cap_v2: usize,
    pub cap_v3: usize,
    pub cap_v4: usize,
    pub cap_curve: usize,
    pub cap_balancer: usize,
    pub cap_vault: usize,
    /// Ring V2 pairs hydrated, by activity.
    pub cap_ring: usize,
    /// Ekubo Core pools hydrated, by activity.
    pub cap_ekubo: usize,
    /// Balancer V3 Vault pools hydrated, by activity.
    pub cap_balancer_v3: usize,
    /// Maverick V2 pools hydrated, by activity.
    pub cap_maverick_v2: usize,
    /// Hydrate the Maker LitePSM (USDC <-> DAI) when it is deployed at the block.
    pub lite_psm: bool,
    /// Hydrate Fluid DexT1 pools via FluidDexReservesResolver when deployed at the block.
    pub fluid_dex: bool,
    /// Initialized-tick bitmap words read on each side of the current tick (V3/V4).
    pub tick_words: i32,
    /// Accepted V2 factories and their swap fee in ppm.
    pub v2_factories: Vec<(Address, u32)>,
    /// Accepted V3 factories.
    pub v3_factories: Vec<Address>,
    /// Allow V4 pools with hooks (their swap rules are not the plain curve).
    pub allow_v4_hooks: bool,
    /// Minimum swap/exchange events in the window to be a candidate.
    pub min_events: u32,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            lookback_blocks: 64,
            cap_v2: 400,
            cap_v3: 300,
            cap_v4: 120,
            cap_curve: 60,
            cap_balancer: 40,
            cap_vault: 40,
            cap_ring: 60,
            cap_ekubo: 80,
            cap_balancer_v3: 60,
            cap_maverick_v2: 60,
            lite_psm: true,
            fluid_dex: true,
            tick_words: 4,
            v2_factories: vec![(addrs::UNI_V2_FACTORY, 3000), (addrs::SUSHI_V2_FACTORY, 3000), (PANCAKE_V2_FACTORY, 2500)],
            v3_factories: vec![addrs::UNI_V3_FACTORY, SUSHI_V3_FACTORY, AERODROME_SLIPSTREAM_FACTORY, COMMUNITY_V3_FACTORY, PANCAKE_V3_FACTORY, LISTA_V3_FACTORY],
            allow_v4_hooks: false,
            min_events: 1,
        }
    }
}

impl DiscoveryConfig {
    /// Expanded live-daemon discovery preset covering deeper V2/V3/V4/Curve/Balancer/Vault/Ring
    /// liquidity over a 256-block window while staying bounded under `MAX_POOLS` (2048).
    /// Separate from `Default` so offline backtest benchmarks remain apples-to-apples.
    pub fn live_expanded() -> Self {
        Self {
            lookback_blocks: 256,
            cap_v2: 600,
            cap_v3: 900,
            cap_v4: 700,
            cap_curve: 180,
            cap_balancer: 100,
            cap_vault: 80,
            cap_ring: 80,
            cap_ekubo: 160,
            cap_balancer_v3: 120,
            cap_maverick_v2: 100,
            allow_v4_hooks: false,
            tick_words: 4,
            ..Self::default()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// JSON-RPC access
// ---------------------------------------------------------------------------------------------

/// Batched, pinned-block JSON-RPC reads.
pub struct ChainRpc {
    pub provider: RootProvider<Ethereum>,
    pub fallbacks: Vec<RootProvider<Ethereum>>,
    pub rt: tokio::runtime::Runtime,
}

impl ChainRpc {
    /// Connects to all healthy URLs in a comma-separated list (first becomes primary, rest become head failover).
    pub fn connect(urls: &str) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().map_err(|e| e.to_string())?;
        let mut errors = Vec::new();
        let mut healthy: Vec<RootProvider<Ethereum>> = Vec::new();
        for url in urls.split(',').map(str::trim).filter(|u| !u.is_empty()) {
            let parsed = match url.parse() {
                Ok(u) => u,
                Err(e) => {
                    errors.push(format!("bad url: {e}"));
                    continue;
                }
            };
            let http_client = match alloy_transport_http::reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .build()
            {
                Ok(c) => c,
                Err(e) => {
                    errors.push(format!("http client: {e}"));
                    continue;
                }
            };
            let transport = alloy_transport_http::Http::with_client(http_client, parsed);
            let policy = OrRetryPolicyFn::new(RateLimitRetryPolicy::default(), |e: &alloy_transport::TransportError| matches!(e, alloy_transport::RpcError::Transport(_)));
            let client = RpcClient::builder().layer(RetryBackoffLayer::new_with_policy(5, 300, 10_000, policy)).transport(transport, false);
            let provider = RootProvider::<Ethereum>::new(client);
            match rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), provider.get_block_number()).await }) {
                Ok(Ok(_)) => healthy.push(provider),
                Ok(Err(e)) => errors.push(e.to_string()),
                Err(_) => errors.push("timeout".to_string()),
            }
        }
        if healthy.is_empty() {
            return Err(format!("no RPC answered: {}", errors.join("; ")));
        }
        let provider = healthy.remove(0);
        Ok(Self { provider, fallbacks: healthy, rt })
    }

    pub fn head(&self) -> Result<u64, String> {
        let mut last_err = "head rpc timeout".to_string();
        for _attempt in 0..2 {
            for p in std::iter::once(&self.provider).chain(self.fallbacks.iter()) {
                match self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(6), p.get_block_number()).await }) {
                    Ok(Ok(n)) => return Ok(n),
                    Ok(Err(e)) => last_err = e.to_string(),
                    Err(_) => last_err = "head rpc timeout".to_string(),
                }
            }
        }
        Err(last_err)
    }

    /// Sends raw requests in concurrent JSON-RPC batches; a failed request yields None.
    pub fn batch(&self, reqs: Vec<(&'static str, Value)>) -> Vec<Option<Value>> {
        let total = reqs.len();
        let mut chunks = Vec::with_capacity(total / BATCH_SIZE + 1);
        let mut it = reqs.into_iter();
        let mut start = 0usize;
        loop {
            let chunk: Vec<_> = it.by_ref().take(BATCH_SIZE).collect();
            if chunk.is_empty() {
                break;
            }
            let len = chunk.len();
            chunks.push((start, chunk));
            start += len;
        }
        self.rt.block_on(async {
            let done = stream::iter(chunks)
                .map(|(start, chunk)| {
                    let provider = self.provider.clone();
                    async move { (start, send_chunk(provider, chunk).await) }
                })
                .buffer_unordered(BATCH_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            let mut out = vec![None; total];
            for (start, vals) in done {
                for (k, v) in vals.into_iter().enumerate() {
                    out[start + k] = v;
                }
            }
            out
        })
    }

    /// eth_call at block; None on revert, error or empty output.
    pub fn calls(&self, block: u64, reqs: &[(Address, Bytes)]) -> Vec<Option<Vec<u8>>> {
        let tag = format!("0x{block:x}");
        let raw = self.batch(reqs.iter().map(|(to, data)| ("eth_call", json!([{"to": to, "data": data}, tag]))).collect());
        raw.into_iter().map(|v| v.and_then(|v| hex_value(&v)).filter(|b| !b.is_empty())).collect()
    }

    /// eth_getStorageAt at block.
    pub fn slots(&self, block: u64, reqs: &[(Address, U256)]) -> Vec<Option<U256>> {
        let tag = format!("0x{block:x}");
        let raw = self.batch(reqs.iter().map(|(a, k)| ("eth_getStorageAt", json!([a, format!("{k:#066x}"), tag]))).collect());
        raw.into_iter().map(|v| v.and_then(|v| hex_value(&v)).filter(|b| b.len() <= 32).map(|b| U256::from_be_slice(&b))).collect()
    }

    /// Token decimals (18 for native-ETH pseudo addresses and failed reads).
    pub fn decimals(&self, block: u64, tokens: &[Address], known: &mut HashMap<Address, u8>) {
        let todo: Vec<Address> = tokens.iter().copied().filter(|t| !known.contains_key(t)).collect::<HashSet<_>>().into_iter().collect();
        let reqs: Vec<_> = todo.iter().map(|t| (*t, sel("decimals()"))).collect();
        let res = self.calls(block, &reqs);
        for (t, r) in todo.iter().zip(res) {
            let d = if *t == Address::ZERO || *t == CURVE_ETH { Some(18) } else { r.and_then(|o| word(&o, 0)).and_then(|w| u8::try_from(w).ok()) };
            known.insert(*t, d.unwrap_or(18));
        }
    }
}

async fn send_chunk(provider: RootProvider<Ethereum>, chunk: Vec<(&'static str, Value)>) -> Vec<Option<Value>> {
    let mut batch = BatchRequest::new(provider.client());
    let mut waiters = Vec::with_capacity(chunk.len());
    for (method, params) in &chunk {
        waiters.push(batch.add_call::<_, Value>(*method, params).ok());
    }
    let send_ok = tokio::time::timeout(Duration::from_secs(20), batch.send()).await;
    if !matches!(send_ok, Ok(Ok(()))) {
        // The endpoint refused or timed out the batch: send the requests one by one with bounded timeout.
        let mut out = Vec::with_capacity(chunk.len());
        for (method, params) in chunk {
            let res = tokio::time::timeout(
                Duration::from_secs(10),
                provider.raw_request::<_, Value>(Cow::Borrowed(method), params),
            )
            .await
            .ok()
            .and_then(Result::ok);
            out.push(res);
        }
        return out;
    }
    let mut out = Vec::with_capacity(waiters.len());
    for w in waiters {
        out.push(match w {
            Some(w) => w.await.ok(),
            None => None,
        });
    }
    out
}

pub fn hex_value(v: &Value) -> Option<Vec<u8>> {
    alloy_primitives::hex::decode(v.as_str()?).ok()
}

fn sel(sig: &str) -> Bytes {
    Bytes::copy_from_slice(&keccak256(sig.as_bytes())[..4])
}

fn sel1(sig: &str, arg: U256) -> Bytes {
    let mut v = keccak256(sig.as_bytes())[..4].to_vec();
    v.extend_from_slice(&arg.to_be_bytes::<32>());
    v.into()
}

fn signed(v: i64) -> U256 {
    I256::try_from(v).expect("fits").into_raw()
}

fn word(out: &[u8], i: usize) -> Option<U256> {
    out.get(i * 32..i * 32 + 32).map(U256::from_be_slice)
}

fn addr_word(out: &[u8], i: usize) -> Option<Address> {
    out.get(i * 32 + 12..i * 32 + 32).map(Address::from_slice)
}

fn i128_word(out: &[u8], i: usize) -> Option<i128> {
    out.get(i * 32 + 16..i * 32 + 32).map(|b| i128::from_be_bytes(b.try_into().expect("16 bytes")))
}

fn i32_word(out: &[u8], i: usize) -> Option<i32> {
    out.get(i * 32 + 28..i * 32 + 32).map(|b| i32::from_be_bytes(b.try_into().expect("4 bytes")))
}

fn u128_word(out: &[u8], i: usize) -> Option<u128> {
    word(out, i).and_then(|w| u128::try_from(w).ok())
}

// ---------------------------------------------------------------------------------------------
// Candidate scan
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Family {
    V2,
    V3,
    V4,
    Balancer,
    CurveStable,
    CurveCrypto,
    CurveTri,
    Vault,
    Ekubo,
    BalancerV3,
    MaverickV2,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    family: Family,
    addr: Address,
    id: B256,
    events: u32,
    sample_owner: Address,
}

/// Counts swap / exchange / vault events per emitter over the recent blocks and returns the
/// emitters ranked by activity within each family.
fn scan(rpc: &ChainRpc, head: u64, cfg: &DiscoveryConfig) -> Vec<Candidate> {
    let topics: [(B256, Family); 13] = [
        (ev::v2::Swap::SIGNATURE_HASH, Family::V2),
        (ev::v3::Swap::SIGNATURE_HASH, Family::V3),
        (ev::v4::Swap::SIGNATURE_HASH, Family::V4),
        (ev::bal::Swap::SIGNATURE_HASH, Family::Balancer),
        (ev::curve::TokenExchange::SIGNATURE_HASH, Family::CurveStable),
        (ev::crypto::TokenExchange::SIGNATURE_HASH, Family::CurveCrypto),
        (ev::tri::TokenExchange::SIGNATURE_HASH, Family::CurveTri),
        (ev::vault::Deposit::SIGNATURE_HASH, Family::Vault),
        (ev::vault::Withdraw::SIGNATURE_HASH, Family::Vault),
        (ev::pancake_v3::Swap::SIGNATURE_HASH, Family::V3),
        (ev::ekubo::PoolInitialized::SIGNATURE_HASH, Family::Ekubo),
        (ev::bal_v3::Swap::SIGNATURE_HASH, Family::BalancerV3),
        (ev::mav_v2::PoolSwap::SIGNATURE_HASH, Family::MaverickV2),
    ];
    let t0s: Vec<B256> = topics.iter().map(|t| t.0).collect();
    let first = head.saturating_sub(cfg.lookback_blocks.saturating_sub(1));
    let mut reqs = Vec::new();
    let mut from = first;
    while from <= head {
        let to = (from + LOG_CHUNK_BLOCKS - 1).min(head);
        reqs.push(("eth_getLogs", json!([{"fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}"), "topics": [t0s]}])));
        from = to + 1;
    }
    let mut counts: HashMap<(Family, Address, B256), (u32, Address)> = HashMap::new();
    for resp in rpc.batch(reqs).into_iter().flatten() {
        let Some(logs) = resp.as_array() else { continue };
        for log in logs {
            let Some(addr) = log["address"].as_str().and_then(|s| s.parse::<Address>().ok()) else { continue };
            let tps: Vec<B256> = log["topics"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
            let Some(t0) = tps.first() else { continue };
            let Some(&(_, family)) = topics.iter().find(|(t, _)| t == t0) else { continue };
            let key = match family {
                Family::V4 if addr == addrs::UNI_V4_POOL_MANAGER && tps.len() == 3 => (family, addr, tps[1]),
                Family::V4 => continue,
                Family::Balancer if addr == addrs::BALANCER_V2_VAULT && tps.len() == 4 => (family, addr, tps[1]),
                Family::Balancer => continue,
                Family::BalancerV3 if addr == addrs::BALANCER_V3_VAULT && tps.len() == 4 => (family, Address::from_word(tps[1]), B256::ZERO),
                Family::BalancerV3 => continue,
                Family::Ekubo if addr == addrs::EKUBO_CORE && tps.len() >= 2 => (family, addr, tps[1]),
                Family::Ekubo => continue,
                Family::V2 if tps.len() == 3 => (family, addr, B256::ZERO),
                Family::V3 if tps.len() == 3 => (family, addr, B256::ZERO),
                Family::V2 | Family::V3 => continue,
                _ => (family, addr, B256::ZERO),
            };
            let ent = counts.entry(key).or_insert((0, Address::ZERO));
            ent.0 += 1;
            if family == Family::Vault && ent.1 == Address::ZERO {
                // Deposit(sender, owner, ...) -> topics[2]; Withdraw(sender, receiver, owner, ...) -> topics[3].
                let owner_word = if *t0 == ev::vault::Deposit::SIGNATURE_HASH && tps.len() >= 3 {
                    Some(tps[2])
                } else if *t0 == ev::vault::Withdraw::SIGNATURE_HASH && tps.len() >= 4 {
                    Some(tps[3])
                } else {
                    None
                };
                if let Some(w) = owner_word {
                    let owner = Address::from_word(w);
                    if owner != Address::ZERO {
                        ent.1 = owner;
                    }
                }
            }
        }
    }
    let mut out: Vec<Candidate> = counts
        .into_iter()
        .filter(|(_, (n, _))| *n >= cfg.min_events)
        .map(|((family, addr, id), (events, sample_owner))| Candidate { family, addr, id, events, sample_owner })
        .collect();
    out.sort_by(|a, b| b.events.cmp(&a.events).then(a.addr.cmp(&b.addr)).then(a.id.cmp(&b.id)));
    out
}

fn top<'a>(cands: &'a [Candidate], fams: &[Family], cap: usize) -> Vec<&'a Candidate> {
    cands.iter().filter(|c| fams.contains(&c.family)).take(cap).collect()
}

// ---------------------------------------------------------------------------------------------
// Hydration
// ---------------------------------------------------------------------------------------------

/// A hydrated pool whose token ids are not resolved yet.
#[derive(Clone, Debug)]
struct Raw {
    entry: PoolEntry,
    addrs: [Address; MAX_CURVE_COINS],
    n: usize,
    score: u32,
}

fn blank_entry(kind: VenueKind, address: Address, data: PoolData, t0: Address, t1: Address) -> PoolEntry {
    PoolEntry { id: PoolId(0), kind, address, token0: TokenId(0), token1: TokenId(0), token0_addr: t0, token1_addr: t1, active: true, data }
}

fn raw2(entry: PoolEntry, score: u32) -> Raw {
    let mut addrs = [Address::ZERO; MAX_CURVE_COINS];
    addrs[0] = entry.token0_addr;
    addrs[1] = entry.token1_addr;
    Raw { entry, addrs, n: 2, score }
}

fn eth_to_weth(a: Address) -> Address {
    if a == Address::ZERO || a == CURVE_ETH { addrs::WETH } else { a }
}

/// Extra V2-style candidates (beyond `cap_v2`) whose factory is read to find Ring V2 pairs.
const RING_SCAN_EXTRA: usize = 400;

/// Ring V2 pairs: Uniswap V2 pairs over Few Wrapped tokens. The pair trades `fwToken`s that wrap 1:1
/// into an underlying token, so the pool is registered on the underlying tokens and the executor
/// wraps and unwraps around the swap. Candidates come from the V2 Swap/Sync events they share.
fn hydrate_ring(rpc: &ChainRpc, block: u64, cfg: &DiscoveryConfig, cands: &[&Candidate]) -> Vec<Raw> {
    if cfg.cap_ring == 0 {
        return Vec::new();
    }
    let factories = rpc.calls(block, &cands.iter().map(|c| (c.addr, sel("factory()"))).collect::<Vec<_>>());
    let ring: Vec<&&Candidate> = cands.iter().zip(&factories).filter(|(_, f)| f.as_deref().and_then(|o| addr_word(o, 0)) == Some(addrs::RING_V2_FACTORY)).map(|(c, _)| c).take(cfg.cap_ring).collect();
    let mut reqs = Vec::new();
    for c in &ring {
        for s in ["token0()", "token1()", "getReserves()"] {
            reqs.push((c.addr, sel(s)));
        }
    }
    let res = rpc.calls(block, &reqs);
    // fwToken -> underlying (`token()`), and both decimals so a scaling wrapper is never mistaken for 1:1.
    let mut pend = Vec::new();
    for (k, c) in ring.iter().enumerate() {
        let r = &res[k * 3..k * 3 + 3];
        let (Some(f0), Some(f1), Some(rs)) = (r[0].as_deref().and_then(|o| addr_word(o, 0)), r[1].as_deref().and_then(|o| addr_word(o, 0)), r[2].as_deref()) else { continue };
        let (Some(r0), Some(r1)) = (u128_word(rs, 0), u128_word(rs, 1)) else { continue };
        if r0 == 0 || r1 == 0 {
            continue;
        }
        pend.push((c, f0, f1, r0, r1));
    }
    let mut reqs = Vec::new();
    for (_, f0, f1, _, _) in &pend {
        for f in [f0, f1] {
            reqs.push((*f, sel("token()")));
            reqs.push((*f, sel("decimals()")));
        }
    }
    let info = rpc.calls(block, &reqs);
    let mut underlying = Vec::new();
    for k in 0..pend.len() {
        let i = &info[k * 4..k * 4 + 4];
        let (Some(u0), Some(d0), Some(u1), Some(d1)) = (i[0].as_deref().and_then(|o| addr_word(o, 0)), i[1].as_deref().and_then(|o| word(o, 0)), i[2].as_deref().and_then(|o| addr_word(o, 0)), i[3].as_deref().and_then(|o| word(o, 0))) else {
            underlying.push(None);
            continue;
        };
        underlying.push(Some((u0, d0, u1, d1)));
    }
    let toks: Vec<Address> = underlying.iter().flatten().flat_map(|(u0, _, u1, _)| [*u0, *u1]).collect();
    let mut dec: HashMap<Address, u8> = HashMap::new();
    rpc.decimals(block, &toks, &mut dec);
    let mut keep = Vec::new();
    for (p, u) in pend.iter().zip(&underlying) {
        let Some((u0, d0, u1, d1)) = u else { continue };
        let same_scale = dec.get(u0).is_some_and(|d| U256::from(*d) == *d0) && dec.get(u1).is_some_and(|d| U256::from(*d) == *d1);
        if !same_scale || u0 == u1 || *u0 == Address::ZERO || *u1 == Address::ZERO {
            continue;
        }
        keep.push((p, *u0, *u1));
    }
    // A fwToken redeems only against the underlying it holds (most of its supply is unbacked): read it.
    let reqs: Vec<(Address, Bytes)> = keep.iter().flat_map(|((_, f0, f1, _, _), u0, u1)| [balance_of_call(*u0, *f0), balance_of_call(*u1, *f1)]).collect();
    let backing = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (k, ((c, f0, f1, r0, r1), u0, u1)) in keep.iter().enumerate() {
        let (Some(b0), Some(b1)) = (backing[k * 2].as_deref().and_then(|o| u128_word(o, 0)), backing[k * 2 + 1].as_deref().and_then(|o| u128_word(o, 0))) else { continue };
        let data = PoolData::RingV2(RingV2State { v2: UniV2State { reserve0: *r0, reserve1: *r1, fee_ppm: RING_V2_FEE_PPM }, backing0: b0, backing1: b1, fw0: *f0, fw1: *f1 });
        out.push(raw2(blank_entry(VenueKind::RingV2, c.addr, data, *u0, *u1), c.events));
    }
    out
}

/// `token.balanceOf(who)` as an eth_call request.
fn balance_of_call(token: Address, who: Address) -> (Address, Bytes) {
    let mut v = keccak256(b"balanceOf(address)")[..4].to_vec();
    v.extend_from_slice(who.into_word().as_slice());
    (token, Bytes::from(v))
}

/// Ring V2's swap fee (the pair's K check is the Uniswap V2 one: 0.3%).
pub const RING_V2_FEE_PPM: u32 = 3000;

/// The Maker LitePSM USDC-A: USDC <-> DAI at 1:1 plus the `tin` / `tout` fees. Read directly (a single
/// known contract, not a discovered family); skipped when it is not deployed at `block`.
fn hydrate_lite_psm(rpc: &ChainRpc, block: u64) -> Vec<Raw> {
    let psm = addrs::LITE_PSM_USDC_A;
    let bal = balance_of_call;
    let res = rpc.calls(block, &[(psm, sel("gem()")), (psm, sel("dai()")), (psm, sel("pocket()")), (psm, sel("tin()")), (psm, sel("tout()")), (psm, sel("to18ConversionFactor()")), (psm, sel("live()"))]);
    let (Some(gem), Some(dai), Some(pocket), Some(tin), Some(tout), Some(to18)) = (
        res[0].as_deref().and_then(|o| addr_word(o, 0)),
        res[1].as_deref().and_then(|o| addr_word(o, 0)),
        res[2].as_deref().and_then(|o| addr_word(o, 0)),
        res[3].as_deref().and_then(|o| word(o, 0)),
        res[4].as_deref().and_then(|o| word(o, 0)),
        res[5].as_deref().and_then(|o| u128_word(o, 0)),
    ) else { return Vec::new() };
    if gem != addrs::USDC || dai != addrs::DAI || to18 == 0 || to18 > u64::MAX as u128 {
        return Vec::new();
    }
    let live = res[6].as_deref().and_then(|o| word(o, 0)).is_some_and(|v| !v.is_zero());
    let bals = rpc.calls(block, &[bal(gem, pocket), bal(dai, psm)]);
    let (Some(gem_balance), Some(dai_balance)) = (bals[0].as_deref().and_then(|o| u128_word(o, 0)), bals[1].as_deref().and_then(|o| u128_word(o, 0))) else { return Vec::new() };
    // The PSM stores type(uint256).max to halt a direction; any value above u128 saturates to that sentinel.
    let sat = |w: U256| u128::try_from(w).unwrap_or(LitePsmState::HALTED);
    let st = LitePsmState { tin: sat(tin), tout: sat(tout), gem_balance, dai_balance, to18: to18 as u64, pocket };
    let mut entry = blank_entry(VenueKind::LitePsm, psm, PoolData::LitePsm(st), gem, dai);
    entry.active = live;
    vec![raw2(entry, LITE_PSM_SCORE)]
}

/// Ranking score of the LitePSM: always ahead of event-ranked pools when the graph is full.
const LITE_PSM_SCORE: u32 = 1_000_000;

fn hydrate_v2(rpc: &ChainRpc, block: u64, cfg: &DiscoveryConfig, cands: &[&Candidate]) -> Vec<Raw> {
    let mut reqs = Vec::new();
    for c in cands {
        for s in ["token0()", "token1()", "factory()", "getReserves()"] {
            reqs.push((c.addr, sel(s)));
        }
    }
    let res = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * 4..k * 4 + 4];
        let (Some(t0), Some(t1), Some(f), Some(rs)) = (r[0].as_deref().and_then(|o| addr_word(o, 0)), r[1].as_deref().and_then(|o| addr_word(o, 0)), r[2].as_deref().and_then(|o| addr_word(o, 0)), r[3].as_deref()) else { continue };
        let Some(&(_, fee)) = cfg.v2_factories.iter().find(|(a, _)| *a == f) else { continue };
        let (Some(r0), Some(r1)) = (u128_word(rs, 0), u128_word(rs, 1)) else { continue };
        if r0 == 0 || r1 == 0 {
            continue;
        }
        let data = PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: fee });
        out.push(raw2(blank_entry(VenueKind::UniV2, c.addr, data, t0, t1), c.events));
    }
    out
}

/// Initialized ticks nearest the current one, sorted ascending, from bitmap words and tick infos.
fn pick_ticks(current: i32, spacing: i32, words: &[(i32, U256)]) -> Vec<i32> {
    let mut ticks = Vec::new();
    for (wp, bitmap) in words {
        if bitmap.is_zero() {
            continue;
        }
        for b in 0..256i32 {
            if bitmap.bit(b as usize) {
                let t = ((wp << 8) + b) * spacing;
                if (-887_272..=887_272).contains(&t) {
                    ticks.push(t);
                }
            }
        }
    }
    ticks.sort_by_key(|t| ((*t - current).unsigned_abs(), *t));
    ticks.truncate(MAX_TICKS_PER_POOL);
    ticks.sort_unstable();
    ticks
}

fn fill_ticks(out: &mut [TickEntry; MAX_TICKS_PER_POOL], count: &mut u16, ticks: &[(i32, i128)]) {
    assert!(ticks.len() <= MAX_TICKS_PER_POOL);
    for (i, (t, net)) in ticks.iter().enumerate() {
        out[i] = TickEntry { tick: *t, liquidity_net: *net };
    }
    *count = ticks.len() as u16;
}

struct V3Pending<'a> {
    c: &'a Candidate,
    t0: Address,
    t1: Address,
    fee: u32,
    spacing: i32,
    tick: i32,
    sqrt: U256,
    liq: u128,
    wp: i32,
}

fn hydrate_v3(rpc: &ChainRpc, block: u64, cfg: &DiscoveryConfig, cands: &[&Candidate]) -> Vec<Raw> {
    let sigs = ["token0()", "token1()", "factory()", "fee()", "tickSpacing()", "slot0()", "liquidity()"];
    let mut reqs = Vec::new();
    for c in cands {
        for s in sigs {
            reqs.push((c.addr, sel(s)));
        }
    }
    let res = rpc.calls(block, &reqs);
    let mut pend: Vec<V3Pending> = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * 7..k * 7 + 7];
        let (Some(t0), Some(t1), Some(f), Some(fee), Some(sp), Some(s0), Some(lq)) = (
            r[0].as_deref().and_then(|o| addr_word(o, 0)),
            r[1].as_deref().and_then(|o| addr_word(o, 0)),
            r[2].as_deref().and_then(|o| addr_word(o, 0)),
            r[3].as_deref().and_then(|o| u128_word(o, 0)),
            r[4].as_deref().and_then(|o| i32_word(o, 0)),
            r[5].as_deref(),
            r[6].as_deref().and_then(|o| u128_word(o, 0)),
        ) else { continue };
        if !cfg.v3_factories.contains(&f) || sp <= 0 || lq == 0 {
            continue;
        }
        let (Some(sqrt), Some(tick)) = (word(s0, 0), i32_word(s0, 1)) else { continue };
        let wp = (tick.div_euclid(sp)) >> 8;
        pend.push(V3Pending { c, t0, t1, fee: fee as u32, spacing: sp, tick, sqrt, liq: lq, wp });
    }
    // Bitmap words around the current tick (wider for narrow tick spacings such as 1-bps pools).
    let mut reqs = Vec::new();
    let mut spans: Vec<(usize, i32)> = Vec::with_capacity(pend.len());
    for p in &pend {
        let k = cl_tick_words(cfg.tick_words, p.spacing);
        let start = reqs.len();
        for d in -k..=k {
            reqs.push((p.c.addr, sel1("tickBitmap(int16)", signed(i64::from(p.wp + d)))));
        }
        spans.push((start, k));
    }
    let words = rpc.calls(block, &reqs);
    let mut tick_lists: Vec<Vec<i32>> = Vec::new();
    for (p, &(start, k)) in pend.iter().zip(&spans) {
        let stride = (2 * k + 1) as usize;
        let ws: Vec<(i32, U256)> = (0..stride).filter_map(|j| words[start + j].as_deref().and_then(|o| word(o, 0)).map(|w| (p.wp - k + j as i32, w))).collect();
        tick_lists.push(pick_ticks(p.tick, p.spacing, &ws));
    }
    // Tick infos.
    let mut reqs = Vec::new();
    for (p, ts) in pend.iter().zip(&tick_lists) {
        for t in ts {
            reqs.push((p.c.addr, sel1("ticks(int24)", signed(i64::from(*t)))));
        }
    }
    let infos = rpc.calls(block, &reqs);
    let mut at = 0usize;
    let mut out = Vec::new();
    for (p, ts) in pend.iter().zip(&tick_lists) {
        let mut entries = Vec::with_capacity(ts.len());
        let mut ok = true;
        for t in ts {
            match infos[at].as_deref().and_then(|o| i128_word(o, 1)) {
                Some(net) => entries.push((*t, net)),
                None => ok = false,
            }
            at += 1;
        }
        if !ok {
            continue;
        }
        let mut st = UniV3State { sqrt_price_x96: p.sqrt, liquidity: p.liq, tick: p.tick, fee_ppm: p.fee, tick_spacing: p.spacing, ..Default::default() };
        fill_ticks(&mut st.ticks, &mut st.tick_count, &entries);
        out.push(raw2(blank_entry(VenueKind::UniV3, p.c.addr, PoolData::UniV3(st), p.t0, p.t1), p.c.events));
    }
    out
}

// Uniswap V4 storage layout (StateLibrary): _pools at slot 6; per pool: slot0 +0, liquidity +3,
// ticks +4, tickBitmap +5.
const V4_POOLS_SLOT: u64 = 6;

fn v4_state_slot(id: B256) -> U256 {
    let mut b = [0u8; 64];
    b[..32].copy_from_slice(id.as_slice());
    b[32..].copy_from_slice(&U256::from(V4_POOLS_SLOT).to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(b).0)
}

fn mapping_slot(key: U256, base: U256) -> U256 {
    let mut b = [0u8; 64];
    b[..32].copy_from_slice(&key.to_be_bytes::<32>());
    b[32..].copy_from_slice(&base.to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(b).0)
}

#[derive(Clone, Serialize, Deserialize)]
struct V4Init {
    c0: Address,
    c1: Address,
    fee: u32,
    spacing: i32,
    hooks: Address,
}

/// Resolves Uniswap V4 PoolKeys via on-disk cache, PositionManager.poolKeys(bytes25) eth_call
/// (O(1) batch, cryptographically verified with keccak256(abi.encode(key)) == id), and a single
/// bounded recent Initialize-log fallback window for direct PoolManager pools.
fn v4_inits(rpc: &ChainRpc, head: u64, ids: &[B256]) -> HashMap<B256, V4Init> {
    let cache_path = cache_dir().join("v4_inits.json");
    let mut cache: HashMap<B256, V4Init> = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut found: HashMap<B256, V4Init> = HashMap::new();
    for id in ids {
        if let Some(v) = cache.get(id) {
            found.insert(*id, v.clone());
        }
    }
    let initial_cached = found.len();

    // Fast path: PositionManager.poolKeys(bytes25) selector 0x86b6be7d.
    let missing: Vec<B256> = ids.iter().copied().filter(|id| !found.contains_key(id)).collect();
    if !missing.is_empty() {
        let mut reqs: Vec<(Address, Bytes)> = Vec::with_capacity(missing.len());
        for id in &missing {
            let mut cd = [0u8; 36];
            cd[0..4].copy_from_slice(&[0x86, 0xb6, 0xbe, 0x7d]);
            cd[4..29].copy_from_slice(&id.as_slice()[0..25]);
            reqs.push((UNI_V4_POSITION_MANAGER, Bytes::copy_from_slice(&cd)));
        }
        for (id, resp) in missing.iter().zip(rpc.calls(head, &reqs)) {
            let Some(raw) = resp else { continue };
            if raw.len() < 160 {
                continue;
            }
            if keccak256(&raw[..160]) != *id {
                continue;
            }
            let (Some(c0), Some(c1), Some(fee), Some(spacing), Some(hooks)) = (
                addr_word(&raw, 0),
                addr_word(&raw, 1),
                u128_word(&raw, 2),
                i32_word(&raw, 3),
                addr_word(&raw, 4),
            ) else {
                continue;
            };
            if spacing > 0 {
                found.insert(*id, V4Init { c0, c1, fee: fee as u32, spacing, hooks });
            }
        }
    }

    // Bounded fallback: single recent Initialize-log window (never stalls on multi-million-block scans).
    let still_missing: Vec<&B256> = ids.iter().filter(|i| !found.contains_key(*i)).collect();
    if !still_missing.is_empty() && head >= V4_DEPLOY_BLOCK {
        let init_topic = ev::v4::Initialize::SIGNATURE_HASH;
        let lo = head.saturating_sub(V4_INIT_WINDOW - 1).max(V4_DEPLOY_BLOCK);
        let mut reqs = Vec::new();
        for chunk in still_missing.chunks(V4_INIT_IDS_PER_QUERY) {
            reqs.push(("eth_getLogs", json!([{"address": addrs::UNI_V4_POOL_MANAGER, "fromBlock": format!("0x{lo:x}"), "toBlock": format!("0x{head:x}"), "topics": [init_topic, chunk]}])));
        }
        for resp in rpc.batch(reqs).into_iter().flatten() {
            let Some(logs) = resp.as_array() else { continue };
            for log in logs {
                let tps: Vec<B256> = log["topics"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
                let Some(data) = hex_value(&log["data"]) else { continue };
                if tps.len() != 4 || data.len() < 160 {
                    continue;
                }
                let init = V4Init { c0: Address::from_word(tps[2]), c1: Address::from_word(tps[3]), fee: u128_word(&data, 0).unwrap_or(0) as u32, spacing: i32_word(&data, 1).unwrap_or(0), hooks: addr_word(&data, 2).unwrap_or_default() };
                found.insert(tps[1], init);
            }
        }
    }

    if found.len() > initial_cached {
        for (k, v) in &found { cache.insert(*k, v.clone()); }
        let _ = std::fs::create_dir_all(cache_dir());
        if let Ok(t) = serde_json::to_string(&cache) {
            let tmp = cache_path.with_extension(format!("tmp.{}", std::process::id()));
            if std::fs::write(&tmp, t).is_ok() { let _ = std::fs::rename(&tmp, &cache_path); }
        }
    }
    found
}

fn hydrate_v4(rpc: &ChainRpc, block: u64, cfg: &DiscoveryConfig, cands: &[&Candidate]) -> Vec<Raw> {
    let ids: Vec<B256> = cands.iter().map(|c| c.id).collect();
    let inits = v4_inits(rpc, block, &ids);
    struct P<'a> {
        c: &'a Candidate,
        init: &'a V4Init,
        base: U256,
        sqrt: U256,
        tick: i32,
        lp_fee: u32,
        liq: u128,
        wp: i32,
    }
    let usable: Vec<(&Candidate, &V4Init)> = cands.iter().filter_map(|c| inits.get(&c.id).map(|i| (*c, i))).filter(|(_, i)| i.spacing > 0 && (cfg.allow_v4_hooks || i.hooks == Address::ZERO)).collect();
    let mut reqs = Vec::new();
    for (c, _) in &usable {
        let base = v4_state_slot(c.id);
        reqs.push((addrs::UNI_V4_POOL_MANAGER, base));
        reqs.push((addrs::UNI_V4_POOL_MANAGER, base + U256::from(3)));
    }
    let res = rpc.slots(block, &reqs);
    let mut pend: Vec<P> = Vec::new();
    for (i, (c, init)) in usable.iter().enumerate() {
        let (Some(s0), Some(liq)) = (res[2 * i], res[2 * i + 1]) else { continue };
        let liq = u128::try_from(liq).unwrap_or(0);
        let sqrt: U256 = s0 & ((U256::from(1u8) << 160) - U256::from(1u8));
        if sqrt.is_zero() || liq == 0 {
            continue;
        }
        let raw_tick = u32::try_from((s0 >> 160) & U256::from(0xff_ffffu32)).unwrap_or(0);
        let tick = ((raw_tick << 8) as i32) >> 8;
        let proto_raw = u32::try_from((s0 >> 184) & U256::from(0xff_ffffu32)).unwrap_or(0);
        let proto_max = (proto_raw & 0xfff).max((proto_raw >> 12) & 0xfff);
        let lp_fee = u32::try_from((s0 >> 208) & U256::from(0xff_ffffu32)).unwrap_or(0);
        let eff_fee = lp_fee.saturating_add(proto_max).min(999_999);
        pend.push(P { c, init, base: v4_state_slot(c.id), sqrt, tick, lp_fee: eff_fee, liq, wp: init_wp(tick, init.spacing) });
    }
    let mut reqs = Vec::new();
    let mut spans: Vec<(usize, i32)> = Vec::with_capacity(pend.len());
    for p in &pend {
        let k = cl_tick_words(cfg.tick_words, p.init.spacing);
        let start = reqs.len();
        for d in -k..=k {
            reqs.push((addrs::UNI_V4_POOL_MANAGER, mapping_slot(signed(i64::from(p.wp + d)), p.base + U256::from(5))));
        }
        spans.push((start, k));
    }
    let words = rpc.slots(block, &reqs);
    let mut tick_lists = Vec::new();
    for (p, &(start, k)) in pend.iter().zip(&spans) {
        let stride = (2 * k + 1) as usize;
        let ws: Vec<(i32, U256)> = (0..stride).filter_map(|j| words[start + j].map(|w| (p.wp - k + j as i32, w))).collect();
        tick_lists.push(pick_ticks(p.tick, p.init.spacing, &ws));
    }
    let mut reqs = Vec::new();
    for (p, ts) in pend.iter().zip(&tick_lists) {
        for t in ts {
            reqs.push((addrs::UNI_V4_POOL_MANAGER, mapping_slot(signed(i64::from(*t)), p.base + U256::from(4))));
        }
    }
    let infos = rpc.slots(block, &reqs);
    let mut at = 0usize;
    let mut out = Vec::new();
    for (p, ts) in pend.iter().zip(&tick_lists) {
        let mut entries = Vec::with_capacity(ts.len());
        let mut ok = true;
        for t in ts {
            match infos[at] {
                // liquidityNet is the high int128 of the packed (gross, net) slot.
                Some(v) => entries.push((*t, i128::from_be_bytes(v.to_be_bytes::<32>()[..16].try_into().expect("16 bytes")))),
                None => ok = false,
            }
            at += 1;
        }
        if !ok {
            continue;
        }
        let eth0 = p.init.c0 == Address::ZERO;
        let (a0, a1) = (eth_to_weth(p.init.c0), eth_to_weth(p.init.c1));
        let mut st = UniV4State { pool_id: p.c.id, hooks: p.init.hooks, sqrt_price_x96: p.sqrt, liquidity: p.liq, tick: p.tick, fee_ppm: p.init.fee, swap_fee_ppm: p.lp_fee, tick_spacing: p.init.spacing, currency0_is_eth: eth0, ..Default::default() };
        fill_ticks(&mut st.ticks, &mut st.tick_count, &entries);
        out.push(raw2(blank_entry(VenueKind::UniV4, addrs::UNI_V4_POOL_MANAGER, PoolData::UniV4(st), a0, a1), p.c.events));
    }
    out
}

fn init_wp(tick: i32, spacing: i32) -> i32 {
    tick.div_euclid(spacing) >> 8
}

/// Bitmap half-width in words scaled by tick spacing so narrow-spacing pools (e.g. 1-bps)
/// cover large price moves without falling off the edge of the cached tick window.
fn cl_tick_words(base_k: i32, spacing: i32) -> i32 {
    let min_k = if spacing <= 1 {
        12
    } else if spacing <= 10 {
        6
    } else {
        base_k
    };
    base_k.max(min_k).clamp(0, 16)
}

fn cl_needs_tick_refresh(tick: i32, spacing: i32, liquidity: u128, ticks: &[TickEntry], tick_count: u16) -> bool {
    if spacing <= 0 {
        return false;
    }
    let tc = tick_count as usize;
    assert!(tc <= ticks.len());
    if tc == 0 {
        return liquidity > 0;
    }
    let lo = ticks[0].tick;
    let hi = ticks[tc - 1].tick;
    let margin = spacing.saturating_mul(4).max(if spacing <= 1 { 128 } else { 0 });
    tick <= lo.saturating_add(margin) || tick >= hi.saturating_sub(margin)
}

/// Refreshes the initialized-tick cache on any touched UniV3 / UniV4 pool whose active tick
/// escaped (or approached the boundary of) its hydrated tick window. Performs zero RPC calls
/// when all touched pools remain inside their cached windows.
pub fn refresh_out_of_window_cl_ticks(
    rpc: &ChainRpc,
    block: u64,
    graph: &mut PoolGraph,
    touched: &[PoolId],
) -> usize {
    let mut v3_targets: Vec<(PoolId, Address, i32, i32, i32, i32)> = Vec::new();
    let mut v4_targets: Vec<(PoolId, U256, i32, i32, i32, i32)> = Vec::new();

    for &pid in touched {
        let Some(Some(entry)) = graph.pools.get(pid.0 as usize) else { continue };
        match &entry.data {
            PoolData::UniV3(s) if cl_needs_tick_refresh(s.tick, s.tick_spacing, s.liquidity, &s.ticks, s.tick_count) => {
                let k = if s.tick_spacing <= 1 { 16 } else if s.tick_spacing <= 10 { 8 } else { 4 };
                v3_targets.push((pid, entry.address, s.tick, s.tick_spacing, init_wp(s.tick, s.tick_spacing), k));
            }
            PoolData::UniV4(s) if cl_needs_tick_refresh(s.tick, s.tick_spacing, s.liquidity, &s.ticks, s.tick_count) => {
                let k = if s.tick_spacing <= 1 { 16 } else if s.tick_spacing <= 10 { 8 } else { 4 };
                v4_targets.push((pid, v4_state_slot(s.pool_id), s.tick, s.tick_spacing, init_wp(s.tick, s.tick_spacing), k));
            }
            _ => {}
        }
    }

    if v3_targets.is_empty() && v4_targets.is_empty() {
        return 0;
    }

    let mut refreshed = 0usize;

    if !v3_targets.is_empty() {
        let mut bm_reqs = Vec::new();
        let mut spans = Vec::with_capacity(v3_targets.len());
        for &(_, addr, _, _, wp, k) in &v3_targets {
            let start = bm_reqs.len();
            for d in -k..=k {
                bm_reqs.push((addr, sel1("tickBitmap(int16)", signed(i64::from(wp + d)))));
            }
            spans.push((start, k));
        }
        let words = rpc.calls(block, &bm_reqs);
        let mut tick_lists: Vec<Vec<i32>> = Vec::with_capacity(v3_targets.len());
        let mut info_reqs = Vec::new();
        for (&(_, addr, tick, spacing, wp, _), &(start, k)) in v3_targets.iter().zip(&spans) {
            let stride = (2 * k + 1) as usize;
            let ws: Vec<(i32, U256)> = (0..stride)
                .filter_map(|j| words[start + j].as_deref().and_then(|o| word(o, 0)).map(|w| (wp - k + j as i32, w)))
                .collect();
            let ts = pick_ticks(tick, spacing, &ws);
            for &t in &ts {
                info_reqs.push((addr, sel1("ticks(int24)", signed(i64::from(t)))));
            }
            tick_lists.push(ts);
        }
        let infos = rpc.calls(block, &info_reqs);
        let mut at = 0usize;
        for (&(pid, _, _, _, _, _), ts) in v3_targets.iter().zip(&tick_lists) {
            let mut entries = Vec::with_capacity(ts.len());
            let mut ok = true;
            for &t in ts {
                match infos[at].as_deref().and_then(|o| i128_word(o, 1)) {
                    Some(net) => entries.push((t, net)),
                    None => ok = false,
                }
                at += 1;
            }
            if ok && !entries.is_empty() {
                if let PoolData::UniV3(s) = &mut graph.pool_mut(pid).data {
                    fill_ticks(&mut s.ticks, &mut s.tick_count, &entries);
                    refreshed += 1;
                }
            }
        }
    }

    if !v4_targets.is_empty() {
        let mut bm_reqs = Vec::new();
        let mut spans = Vec::with_capacity(v4_targets.len());
        for &(_, base, _, _, wp, k) in &v4_targets {
            let start = bm_reqs.len();
            for d in -k..=k {
                bm_reqs.push((addrs::UNI_V4_POOL_MANAGER, mapping_slot(signed(i64::from(wp + d)), base + U256::from(5))));
            }
            spans.push((start, k));
        }
        let words = rpc.slots(block, &bm_reqs);
        let mut tick_lists: Vec<Vec<i32>> = Vec::with_capacity(v4_targets.len());
        let mut info_reqs = Vec::new();
        for (&(_, base, tick, spacing, wp, _), &(start, k)) in v4_targets.iter().zip(&spans) {
            let stride = (2 * k + 1) as usize;
            let ws: Vec<(i32, U256)> = (0..stride)
                .filter_map(|j| words[start + j].map(|w| (wp - k + j as i32, w)))
                .collect();
            let ts = pick_ticks(tick, spacing, &ws);
            for &t in &ts {
                info_reqs.push((addrs::UNI_V4_POOL_MANAGER, mapping_slot(signed(i64::from(t)), base + U256::from(4))));
            }
            tick_lists.push(ts);
        }
        let infos = rpc.slots(block, &info_reqs);
        let mut at = 0usize;
        for (&(pid, _, _, _, _, _), ts) in v4_targets.iter().zip(&tick_lists) {
            let mut entries = Vec::with_capacity(ts.len());
            let mut ok = true;
            for &t in ts {
                match infos[at] {
                    Some(v) => entries.push((t, i128::from_be_bytes(v.to_be_bytes::<32>()[..16].try_into().expect("16 bytes")))),
                    None => ok = false,
                }
                at += 1;
            }
            if ok && !entries.is_empty() {
                if let PoolData::UniV4(s) = &mut graph.pool_mut(pid).data {
                    fill_ticks(&mut s.ticks, &mut s.tick_count, &entries);
                    refreshed += 1;
                }
            }
        }
    }

    refreshed
}

fn hydrate_vault(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    let mut reqs = Vec::new();
    let max_dep_call = sel1("maxDeposit(address)", U256::from(0xdEaDu64));
    for c in cands {
        for s in ["asset()", "totalAssets()", "totalSupply()", "decimals()", "cooldownDuration()"] {
            reqs.push((c.addr, sel(s)));
        }
        reqs.push((c.addr, max_dep_call.clone()));
        let owner_u = U256::from_be_slice(c.sample_owner.as_slice());
        reqs.push((c.addr, sel1("balanceOf(address)", owner_u)));
        reqs.push((c.addr, sel1("maxRedeem(address)", owner_u)));
    }
    let res = rpc.calls(block, &reqs);
    let mut dec: HashMap<Address, u8> = HashMap::new();
    let mut parsed = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * 8..k * 8 + 8];
        let (Some(asset), Some(ta), Some(ts), Some(sd)) = (
            r[0].as_deref().and_then(|o| addr_word(o, 0)),
            r[1].as_deref().and_then(|o| word(o, 0)),
            r[2].as_deref().and_then(|o| word(o, 0)),
            r[3].as_deref().and_then(|o| word(o, 0)),
        ) else {
            continue;
        };
        if ta.is_zero() || ts.is_zero() || asset == Address::ZERO {
            continue;
        }
        let has_cooldown = r[4].as_deref().and_then(|o| word(o, 0)).is_some_and(|v| !v.is_zero());
        let max_deposit = r[5].as_deref().and_then(|o| word(o, 0)).unwrap_or(U256::MAX);
        let no_deposit = max_deposit.is_zero();
        let owner_bal = r[6].as_deref().and_then(|o| word(o, 0)).unwrap_or(U256::ZERO);
        let owner_max_redeem = r[7].as_deref().and_then(|o| word(o, 0));
        let mut no_redeem = has_cooldown;
        let mut max_redeem = U256::MAX;
        if c.sample_owner != Address::ZERO && !owner_bal.is_zero() {
            if let Some(mr) = owner_max_redeem {
                if mr.is_zero() {
                    no_redeem = true;
                    max_redeem = U256::ZERO;
                } else if mr.saturating_add(U256::from(10u64)) < owner_bal {
                    max_redeem = mr;
                }
            }
        }
        parsed.push((c, asset, ta, ts, u8::try_from(sd).unwrap_or(18), no_redeem, no_deposit, max_deposit, max_redeem));
    }
    let assets: Vec<Address> = parsed.iter().map(|p| p.1).collect();
    rpc.decimals(block, &assets, &mut dec);
    // Probe previewRedeem(1 share) to catch vaults whose redeem path reverts (e.g. SparkVault insufficient-balance).
    let preview_reqs: Vec<(Address, Bytes)> = parsed
        .iter()
        .map(|p| (p.0.addr, sel1("previewRedeem(uint256)", pow10(u32::from(p.4.min(18))))))
        .collect();
    let preview_res = if preview_reqs.is_empty() { Vec::new() } else { rpc.calls(block, &preview_reqs) };
    parsed
        .into_iter()
        .enumerate()
        .map(|(idx, (c, asset, ta, ts, sd, mut no_redeem, no_deposit, max_deposit, mut max_redeem))| {
            let ad = dec.get(&asset).copied().unwrap_or(18);
            let unit_asset = pow10(u32::from(ad.min(18)));
            if ta >= unit_asset && preview_res.get(idx).and_then(|o| o.as_deref()).and_then(|o| word(o, 0)).is_none() {
                no_redeem = true;
                max_redeem = U256::ZERO;
            }
            // Bit 7 (0x80): redeem disabled (cooldown / maxRedeem==0 / previewRedeem revert).
            // Bit 6 (0x40): deposit disabled (maxDeposit == 0).
            let vo = sd.saturating_sub(ad).min(18)
                | if no_redeem { Erc4626State::FLAG_NO_REDEEM } else { 0 }
                | if no_deposit { Erc4626State::FLAG_NO_DEPOSIT } else { 0 };
            let st = Erc4626State {
                asset: TokenId(0),
                share: TokenId(0),
                asset_addr: asset,
                share_addr: c.addr,
                total_assets: ta,
                total_supply: ts,
                virtual_offset: vo,
                max_deposit,
                max_redeem,
            };
            raw2(blank_entry(VenueKind::Erc4626, c.addr, PoolData::Erc4626(st), asset, c.addr), c.events)
        })
        .collect()
}

/// Hydrates all active, unpaused Fluid DexT1 pools via FluidDexReservesResolver + dexVariables2 (slot 1).
fn hydrate_fluid_dex(rpc: &ChainRpc, block: u64) -> Vec<Raw> {
    let res = rpc.calls(block, &[(addrs::FLUID_DEX_RESERVES_RESOLVER, sel("getAllPoolsReservesAdjusted()"))]);
    let Some(bytes) = res.into_iter().next().flatten() else {
        return Vec::new();
    };
    let Some(len) = word(&bytes, 1).and_then(|w| usize::try_from(w).ok()) else {
        return Vec::new();
    };
    let mut cands: Vec<(Address, Address, Address, FluidDexState)> = Vec::with_capacity(len.min(128));
    for k in 0..len.min(256) {
        let base = 2 + k * 14;
        let (Some(pool), Some(raw_t0), Some(raw_t1), Some(fee_w)) = (
            addr_word(&bytes, base),
            addr_word(&bytes, base + 1),
            addr_word(&bytes, base + 2),
            word(&bytes, base + 3),
        ) else {
            break;
        };
        let fee_ppm = u32::try_from(fee_w).unwrap_or(u32::MAX);
        if pool == Address::ZERO || raw_t0 == Address::ZERO || raw_t1 == Address::ZERO || fee_ppm >= 1_000_000 {
            continue;
        }
        let native_eth = raw_t0 == addrs::FLUID_NATIVE || raw_t1 == addrs::FLUID_NATIVE;
        let t0 = if raw_t0 == addrs::FLUID_NATIVE { addrs::WETH } else { raw_t0 };
        let t1 = if raw_t1 == addrs::FLUID_NATIVE { addrs::WETH } else { raw_t1 };
        if t0 == t1 {
            continue;
        }
        let w_u128 = |off: usize| word(&bytes, base + off).map(|w| w.saturating_to::<u128>()).unwrap_or(0);
        let (col_r0, col_r1, col_i0, col_i1) = (w_u128(4), w_u128(5), w_u128(6), w_u128(7));
        let (debt_r0, debt_r1, debt_i0, debt_i1) = (w_u128(10), w_u128(11), w_u128(12), w_u128(13));
        if (col_r0 == 0 && debt_r0 == 0) || (col_r1 == 0 && debt_r1 == 0) {
            continue;
        }
        let st = FluidDexState {
            col_r0,
            col_r1,
            col_i0,
            col_i1,
            debt_r0,
            debt_r1,
            debt_i0,
            debt_i1,
            fee_ppm,
            dec0: 18,
            dec1: 18,
            native_eth,
        };
        cands.push((pool, t0, t1, st));
    }
    if cands.is_empty() {
        return Vec::new();
    }
    // Check dexVariables2 (storage slot 1) on every candidate:
    // bit 0 = isSmartColEnabled, bit 1 = isSmartDebtEnabled, bit 255 = pauseSwapAndArbitrage.
    let slot1_call = sel1("readFromStorage(bytes32)", U256::from(1u8));
    let slot1_reqs: Vec<(Address, Bytes)> = cands.iter().map(|(pool, _, _, _)| (*pool, slot1_call.clone())).collect();
    let slot1_res = rpc.calls(block, &slot1_reqs);
    let mut out = Vec::with_capacity(cands.len());
    for ((pool, t0, t1, mut st), raw_v2) in cands.into_iter().zip(slot1_res) {
        let Some(v2) = raw_v2.as_deref().and_then(|o| word(o, 0)) else {
            continue;
        };
        if v2.bit(255) {
            continue;
        }
        if !v2.bit(0) {
            st.col_r0 = 0;
            st.col_r1 = 0;
            st.col_i0 = 0;
            st.col_i1 = 0;
        }
        if !v2.bit(1) {
            st.debt_r0 = 0;
            st.debt_r1 = 0;
            st.debt_i0 = 0;
            st.debt_i1 = 0;
        }
        if (st.col_r0 == 0 && st.debt_r0 == 0) || (st.col_r1 == 0 && st.debt_r1 == 0) {
            continue;
        }
        out.push(raw2(blank_entry(VenueKind::FluidDex, pool, PoolData::FluidDex(st), t0, t1), 500));
    }
    out
}

fn pow10(n: u32) -> U256 {
    U256::from(10u8).pow(U256::from(n))
}

fn hydrate_curve(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    // Per pool: coins(0..4), balances(0..4), then the parameter reads.
    let params = ["A_precise()", "A()", "fee()", "D()", "gamma()", "price_scale()", "stored_rates()", "mid_fee()", "out_fee()", "fee_gamma()"];
    let per = 4 + 4 + params.len() + 2;
    let mut reqs = Vec::new();
    for c in cands {
        for i in 0..4u64 {
            reqs.push((c.addr, sel1("coins(uint256)", U256::from(i))));
        }
        for i in 0..4u64 {
            reqs.push((c.addr, sel1("balances(uint256)", U256::from(i))));
        }
        for s in params {
            reqs.push((c.addr, sel(s)));
        }
        for i in 0..2u64 {
            reqs.push((c.addr, sel1("price_scale(uint256)", U256::from(i))));
        }
    }
    let res = rpc.calls(block, &reqs);
    struct P {
        c: Candidate,
        coins: Vec<Address>,
        bal: Vec<U256>,
        r: Vec<Option<Vec<u8>>>,
    }
    let mut pend = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * per..(k + 1) * per];
        let mut coins = Vec::new();
        for i in 0..4 {
            match r[i].as_deref().and_then(|o| addr_word(o, 0)) {
                Some(a) if a != Address::ZERO => coins.push(a),
                _ => break,
            }
        }
        if coins.len() < 2 {
            continue;
        }
        let bal: Vec<U256> = (0..coins.len()).filter_map(|i| r[4 + i].as_deref().and_then(|o| word(o, 0))).collect();
        if bal.len() != coins.len() || bal.iter().any(U256::is_zero) {
            continue;
        }
        pend.push(P { c: **c, coins, bal, r: r[8..].to_vec() });
    }
    let all_coins: Vec<Address> = pend.iter().flat_map(|p| p.coins.iter().copied()).collect();
    let mut dec = HashMap::new();
    rpc.decimals(block, &all_coins, &mut dec);
    let mut out = Vec::new();
    for p in pend {
        let n = p.coins.len();
        let rd = |i: usize| p.r[i].as_deref();
        let (a_precise, a_plain, fee, d, gamma, ps, stored) = (rd(0).and_then(|o| word(o, 0)), rd(1).and_then(|o| word(o, 0)), rd(2).and_then(|o| word(o, 0)), rd(3).and_then(|o| word(o, 0)), rd(4).and_then(|o| word(o, 0)), rd(5).and_then(|o| word(o, 0)), rd(6));
        let Some(fee) = fee.and_then(|f| u64::try_from(f).ok()) else { continue };
        let mut coin_addrs = [Address::ZERO; MAX_CURVE_COINS];
        let mut bals = [U256::ZERO; MAX_CURVE_COINS];
        for i in 0..n {
            coin_addrs[i] = eth_to_weth(p.coins[i]);
            bals[i] = p.bal[i];
        }
        let eth_flag = p.coins.iter().any(|c| *c == CURVE_ETH) as u8;
        match p.c.family {
            Family::CurveStable => {
                let (amp, amp_precision) = match (a_precise, a_plain) {
                    (Some(a), _) => (a, 100u64),
                    (None, Some(a)) => (a, 1u64),
                    _ => continue,
                };
                let mut rates = [U256::ZERO; MAX_CURVE_COINS];
                let from_stored = stored.and_then(|o| {
                    // uint256[] return: offset, length, values.
                    let len = word(o, 1).and_then(|l| usize::try_from(l).ok())?;
                    (len == n).then(|| (0..n).map(|i| word(o, 2 + i)).collect::<Option<Vec<U256>>>()).flatten()
                });
                for i in 0..n {
                    rates[i] = from_stored.as_ref().map(|v| v[i]).unwrap_or_else(|| pow10(36 - u32::from(dec.get(&p.coins[i]).copied().unwrap_or(18)).min(36)));
                }
                let st = CurveStableState { n_coins: n as u8, coins: [TokenId(0); MAX_CURVE_COINS], coin_addrs, balances: bals, rates, amp, amp_precision, fee_1e10: fee, flags: eth_flag << 2 };
                let mut r = raw2(blank_entry(VenueKind::CurveStable, p.c.addr, PoolData::CurveStable(st), coin_addrs[0], coin_addrs[1]), p.c.events);
                r.addrs = coin_addrs;
                r.n = n;
                out.push(r);
            }
            Family::CurveCrypto | Family::CurveTri => {
                let (Some(amp), Some(gamma), Some(d)) = (a_plain, gamma, d) else { continue };
                if !(2..=3).contains(&n) {
                    continue;
                }
                let mid_fee_1e10 = rd(7).and_then(|o| word(o, 0)).and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
                let out_fee_1e10 = rd(8).and_then(|o| word(o, 0)).and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
                let fee_gamma = rd(9).and_then(|o| word(o, 0)).unwrap_or(U256::ZERO);
                let mut price_scales = [U256::ZERO; MAX_CURVE_COINS];
                price_scales[0] = pow10(18);
                if n == 2 {
                    let Some(ps1) = ps.or_else(|| rd(10).and_then(|o| word(o, 0))) else { continue };
                    price_scales[1] = ps1;
                } else {
                    let (Some(p0), Some(p1)) = (rd(10).and_then(|o| word(o, 0)), rd(11).and_then(|o| word(o, 0))) else { continue };
                    price_scales[1] = p0;
                    price_scales[2] = p1;
                }
                let mut precisions = [U256::ZERO; MAX_CURVE_COINS];
                for i in 0..n {
                    precisions[i] = pow10(18 - u32::from(dec.get(&p.coins[i]).copied().unwrap_or(18)).min(18));
                }
                let st = CurveCryptoState { n_coins: n as u8, coins: [TokenId(0); MAX_CURVE_COINS], coin_addrs, balances: bals, price_scales, precisions, amp, gamma, fee_1e10: fee, mid_fee_1e10, out_fee_1e10, fee_gamma, d, flags: (1 << 1) | (eth_flag << 2) };
                let mut r = raw2(blank_entry(VenueKind::CurveCrypto, p.c.addr, PoolData::CurveCrypto(st), coin_addrs[0], coin_addrs[1]), p.c.events);
                r.addrs = coin_addrs;
                r.n = n;
                out.push(r);
            }
            _ => {}
        }
    }
    out
}

fn hydrate_balancer(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    let vault = addrs::BALANCER_V2_VAULT;
    let mut reqs = Vec::new();
    for c in cands {
        reqs.push((vault, sel1("getPool(bytes32)", U256::from_be_bytes(c.id.0))));
        reqs.push((vault, sel1("getPoolTokens(bytes32)", U256::from_be_bytes(c.id.0))));
    }
    let res = rpc.calls(block, &reqs);
    struct P<'a> {
        c: &'a Candidate,
        pool: Address,
        tokens: Vec<Address>,
        bals: Vec<U256>,
    }
    let mut pend = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let (Some(pool), Some(pt)) = (res[2 * k].as_deref().and_then(|o| addr_word(o, 0)), res[2 * k + 1].as_deref()) else { continue };
        // (address[] tokens, uint256[] balances, uint256 lastChangeBlock): head offsets then arrays.
        let (Some(to), Some(bo)) = (word(pt, 0).and_then(|w| usize::try_from(w).ok()), word(pt, 1).and_then(|w| usize::try_from(w).ok())) else { continue };
        let (Some(n), Some(nb)) = (word(pt, to / 32).and_then(|w| usize::try_from(w).ok()), word(pt, bo / 32).and_then(|w| usize::try_from(w).ok())) else { continue };
        if n != nb || !(2..=MAX_CURVE_COINS).contains(&n) {
            continue;
        }
        let tokens: Option<Vec<Address>> = (0..n).map(|i| addr_word(pt, to / 32 + 1 + i)).collect();
        let bals: Option<Vec<U256>> = (0..n).map(|i| word(pt, bo / 32 + 1 + i)).collect();
        let (Some(tokens), Some(bals)) = (tokens, bals) else { continue };
        // A pool that holds its own BPT (composable stable) has a different invariant: skip.
        if tokens.contains(&pool) || bals.iter().any(U256::is_zero) {
            continue;
        }
        pend.push(P { c, pool, tokens, bals });
    }
    let mut reqs = Vec::new();
    for p in &pend {
        for s in ["getSwapFeePercentage()", "getNormalizedWeights()", "getAmplificationParameter()", "getScalingFactors()"] {
            reqs.push((p.pool, sel(s)));
        }
    }
    let res = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (k, p) in pend.iter().enumerate() {
        let r = &res[k * 4..k * 4 + 4];
        let Some(fee) = r[0].as_deref().and_then(|o| word(o, 0)) else { continue };
        let n = p.tokens.len();
        let mut st = BalancerV2State { pool_id: p.c.id, n_tokens: n as u8, swap_fee: fee, ..Default::default() };
        let array = |o: &[u8]| -> Option<Vec<U256>> {
            let len = word(o, 1).and_then(|l| usize::try_from(l).ok())?;
            (len == n).then(|| (0..n).map(|i| word(o, 2 + i)).collect::<Option<Vec<U256>>>()).flatten()
        };
        if let Some(w) = r[1].as_deref().and_then(array) {
            for i in 0..n {
                st.weights[i] = w[i];
            }
        } else if let Some(o) = r[2].as_deref() {
            // (uint256 value, bool isUpdating, uint256 precision)
            let (Some(v), Some(prec)) = (word(o, 0), word(o, 2)) else { continue };
            st.is_stable = true;
            st.amp = if prec.is_zero() { v } else { v / prec };
            let Some(sf) = r[3].as_deref().and_then(array) else { continue };
            for i in 0..n {
                st.scaling_factors[i] = sf[i];
            }
        } else {
            continue;
        }
        let mut addrs_arr = [Address::ZERO; MAX_CURVE_COINS];
        for i in 0..n {
            st.token_addrs[i] = p.tokens[i];
            st.balances[i] = p.bals[i];
            addrs_arr[i] = p.tokens[i];
        }
        let mut raw = raw2(blank_entry(VenueKind::BalancerV2, p.pool, PoolData::BalancerV2(st), p.tokens[0], p.tokens[1]), p.c.events);
        raw.addrs = addrs_arr;
        raw.n = n;
        out.push(raw);
    }
    out
}

fn call_addr(sig: &str, a: Address) -> Bytes {
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&sel(sig));
    out.extend_from_slice(&[0u8; 12]);
    out.extend_from_slice(a.as_slice());
    Bytes::from(out)
}

/// Hydrates Balancer V3 Vault pools via getPoolTokenInfo, getStaticSwapFeePercentage, and weighted/stable views.
fn hydrate_balancer_v3(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    if cands.is_empty() {
        return Vec::new();
    }
    let mut reqs = Vec::with_capacity(cands.len() * 5);
    for c in cands {
        reqs.push((addrs::BALANCER_V3_VAULT, call_addr("getPoolTokenInfo(address)", c.addr)));
        reqs.push((addrs::BALANCER_V3_VAULT, call_addr("getStaticSwapFeePercentage(address)", c.addr)));
        reqs.push((addrs::BALANCER_V3_VAULT, call_addr("getPoolTokenRates(address)", c.addr)));
        reqs.push((c.addr, sel("getNormalizedWeights()")));
        reqs.push((c.addr, sel("getAmplificationParameter()")));
    }
    let res = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * 5..k * 5 + 5];
        let Some(info_bytes) = r[0].as_deref() else { continue };
        let Some(fee) = r[1].as_deref().and_then(|o| word(o, 0)) else { continue };
        let Some(rates_bytes) = r[2].as_deref() else { continue };
        let Some(tok_off) = word(info_bytes, 0).and_then(|w| usize::try_from(w).ok()) else { continue };
        let Some(bal_off) = word(info_bytes, 2).and_then(|w| usize::try_from(w).ok()) else { continue };
        let Some(s18_off) = word(info_bytes, 3).and_then(|w| usize::try_from(w).ok()) else { continue };
        let Some(toks_slice) = info_bytes.get(tok_off..) else { continue };
        let Some(bals_slice) = info_bytes.get(bal_off..) else { continue };
        let Some(s18_slice) = info_bytes.get(s18_off..) else { continue };
        let Some(n) = word(toks_slice, 0).and_then(|w| usize::try_from(w).ok()) else { continue };
        if n < 2 || n > MAX_CURVE_COINS {
            continue;
        }
        let mut st = BalancerV3State { n_tokens: n as u8, swap_fee: fee, ..Default::default() };
        let mut addrs_arr = [Address::ZERO; MAX_CURVE_COINS];
        let mut ok = true;
        for i in 0..n {
            let (Some(ta), Some(br), Some(bs)) = (addr_word(toks_slice, 1 + i), word(bals_slice, 1 + i), word(s18_slice, 1 + i)) else {
                ok = false;
                break;
            };
            if br.is_zero() || bs.is_zero() {
                ok = false;
                break;
            }
            st.token_addrs[i] = ta;
            st.balances[i] = br;
            st.balances_scaled18[i] = bs;
            addrs_arr[i] = ta;
        }
        if !ok {
            continue;
        }
        if let (Some(doff), Some(roff)) = (
            word(rates_bytes, 0).and_then(|w| usize::try_from(w).ok()),
            word(rates_bytes, 1).and_then(|w| usize::try_from(w).ok()),
        ) {
            if let (Some(ds), Some(rs)) = (rates_bytes.get(doff..), rates_bytes.get(roff..)) {
                for i in 0..n {
                    st.decimal_scaling_factors[i] = word(ds, 1 + i).unwrap_or(U256::from(1u64));
                    st.token_rates[i] = word(rs, 1 + i).unwrap_or(U256::from(1_000_000_000_000_000_000u64));
                }
            }
        }
        if let Some(w_bytes) = r[3].as_deref() {
            if let Some(off) = word(w_bytes, 0).and_then(|w| usize::try_from(w).ok()).and_then(|o| w_bytes.get(o..)) {
                if word(off, 0).and_then(|w| usize::try_from(w).ok()) == Some(n) {
                    for i in 0..n {
                        st.weights[i] = word(off, 1 + i).unwrap_or(U256::ZERO);
                    }
                }
            }
        } else if let Some(a_bytes) = r[4].as_deref() {
            if let (Some(v), Some(prec)) = (word(a_bytes, 0), word(a_bytes, 2)) {
                st.is_stable = true;
                st.amp = if prec.is_zero() { v } else { v / prec * U256::from(1000u64) };
            }
        } else {
            continue;
        }
        let mut raw = raw2(blank_entry(VenueKind::BalancerV3, c.addr, PoolData::BalancerV3(st), addrs_arr[0], addrs_arr[1]), c.events);
        raw.addrs = addrs_arr;
        raw.n = n;
        out.push(raw);
    }
    out
}

/// Hydrates Maverick V2 pools validated against MAVERICK_V2_FACTORY.
fn hydrate_maverick_v2(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    if cands.is_empty() {
        return Vec::new();
    }
    let mut reqs = Vec::with_capacity(cands.len() * 6);
    for c in cands {
        reqs.push((c.addr, sel("factory()")));
        reqs.push((c.addr, sel("tokenA()")));
        reqs.push((c.addr, sel("tokenB()")));
        reqs.push((c.addr, sel("tickSpacing()")));
        reqs.push((c.addr, sel("getState()")));
        let mut fee_call = Vec::with_capacity(36);
        fee_call.extend_from_slice(&sel("fee(bool)"));
        fee_call.extend_from_slice(&[0u8; 31]);
        fee_call.push(1u8);
        reqs.push((c.addr, Bytes::from(fee_call)));
    }
    let res = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (k, c) in cands.iter().enumerate() {
        let r = &res[k * 6..k * 6 + 6];
        if r[0].as_deref().and_then(|o| addr_word(o, 0)) != Some(addrs::MAVERICK_V2_FACTORY) {
            continue;
        }
        let (Some(ta), Some(tb), Some(ts), Some(state_b)) = (
            r[1].as_deref().and_then(|o| addr_word(o, 0)),
            r[2].as_deref().and_then(|o| addr_word(o, 0)),
            r[3].as_deref().and_then(|o| i32_word(o, 0)),
            r[4].as_deref(),
        ) else {
            continue;
        };
        if ts <= 0 || ta == tb {
            continue;
        }
        let Some(res_a) = u128_word(state_b, 0) else { continue };
        let Some(res_b) = u128_word(state_b, 1) else { continue };
        let active_tick = i32_word(state_b, 3).unwrap_or(0);
        if res_a == 0 && res_b == 0 {
            continue;
        }
        let fee_wad = r[5].as_deref().and_then(|o| word(o, 0)).map(|w| w.saturating_to::<u64>()).unwrap_or(500_000_000_000_000);
        let mut st = MaverickV2State {
            active_tick,
            tick_spacing: ts,
            fee_a_in: fee_wad,
            fee_b_in: fee_wad,
            dec0: 18,
            dec1: 18,
            bin_count: 1,
            bins: [MaverickBinEntry::default(); MAX_MAVERICK_BINS],
        };
        st.bins[0] = MaverickBinEntry { tick: active_tick, reserve_a: res_a, reserve_b: res_b };
        out.push(raw2(blank_entry(VenueKind::MaverickV2, c.addr, PoolData::MaverickV2(st), ta, tb), c.events));
    }
    out
}

/// Hydrates Ekubo Core pools from recent PoolInitialized logs + Core.getPoolState(bytes32).
fn hydrate_ekubo(rpc: &ChainRpc, block: u64, cands: &[&Candidate]) -> Vec<Raw> {
    if cands.is_empty() {
        return Vec::new();
    }
    let init_topic = ev::ekubo::PoolInitialized::SIGNATURE_HASH;
    let ids: Vec<B256> = cands.iter().map(|c| c.id).collect();
    let lo = block.saturating_sub(V4_INIT_WINDOW - 1);
    let mut log_reqs = Vec::new();
    for chunk in ids.chunks(V4_INIT_IDS_PER_QUERY) {
        log_reqs.push((
            "eth_getLogs",
            json!([{"address": addrs::EKUBO_CORE, "fromBlock": format!("0x{lo:x}"), "toBlock": format!("0x{block:x}"), "topics": [init_topic, chunk]}]),
        ));
    }
    let mut keys: HashMap<B256, (Address, Address, B256)> = HashMap::new();
    for resp in rpc.batch(log_reqs).into_iter().flatten() {
        let Some(logs) = resp.as_array() else { continue };
        for log in logs {
            let tps: Vec<B256> = log["topics"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
            let Some(data) = hex_value(&log["data"]) else { continue };
            if tps.len() < 2 || data.len() < 96 {
                continue;
            }
            let (Some(t0), Some(t1), Some(cfg_w)) = (addr_word(&data, 0), addr_word(&data, 1), word(&data, 2)) else {
                continue;
            };
            keys.insert(tps[1], (t0, t1, B256::from(cfg_w.to_be_bytes::<32>())));
        }
    }
    let matched: Vec<(&Candidate, (Address, Address, B256))> = cands.iter().filter_map(|c| keys.get(&c.id).map(|k| (*c, *k))).collect();
    if matched.is_empty() {
        return Vec::new();
    }
    let mut reqs = Vec::with_capacity(matched.len());
    for (c, _) in &matched {
        let mut call = Vec::with_capacity(36);
        call.extend_from_slice(&sel("getPoolState(bytes32)"));
        call.extend_from_slice(c.id.as_slice());
        reqs.push((addrs::EKUBO_CORE, Bytes::from(call)));
    }
    let res = rpc.calls(block, &reqs);
    let mut out = Vec::new();
    for (i, (c, (t0, t1, cfg))) in matched.iter().enumerate() {
        let Some(state_b) = res[i].as_deref() else { continue };
        let (Some(sqrt_r), Some(tick), Some(liq)) = (word(state_b, 0), i32_word(state_b, 1), u128_word(state_b, 2)) else {
            continue;
        };
        if sqrt_r.is_zero() || liq == 0 {
            continue;
        }
        let cfg_b = cfg.as_slice();
        let ext = Address::from_slice(&cfg_b[0..20]);
        let fee_x64 = u64::from_be_bytes(cfg_b[20..28].try_into().expect("8B"));
        let tick_spacing = u32::from_be_bytes(cfg_b[28..32].try_into().expect("4B"));
        let eth0 = *t0 == Address::ZERO;
        let (a0, a1) = (eth_to_weth(*t0), eth_to_weth(*t1));
        let st = EkuboState {
            pool_id: c.id,
            config: *cfg,
            extension: ext,
            sqrt_ratio_x128: sqrt_r,
            liquidity: liq,
            tick,
            fee_x64,
            tick_spacing,
            token0_is_eth: eth0,
            tick_count: 0,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        };
        out.push(raw2(blank_entry(VenueKind::Ekubo, addrs::EKUBO_CORE, PoolData::Ekubo(st), a0, a1), c.events));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Assembling the graph
// ---------------------------------------------------------------------------------------------

fn edges_of(entry: &PoolEntry) -> usize {
    match &entry.data {
        PoolData::UniV2(_)
        | PoolData::UniV3(_)
        | PoolData::UniV4(_)
        | PoolData::Erc4626(_)
        | PoolData::LitePsm(_)
        | PoolData::RingV2(_)
        | PoolData::FluidDex(_)
        | PoolData::Ekubo(_)
        | PoolData::MaverickV2(_) => 2,
        PoolData::CurveStable(c) => (c.n_coins as usize) * (c.n_coins as usize - 1),
        PoolData::CurveCrypto(c) => (c.n_coins as usize) * (c.n_coins as usize - 1),
        PoolData::BalancerV2(b) => (b.n_tokens as usize) * (b.n_tokens as usize - 1),
        PoolData::BalancerV3(b) => (b.n_tokens as usize) * (b.n_tokens as usize - 1),
    }
}

/// Adds the pool if the graph's fixed capacities allow it. Returns whether it was added.
fn add_raw(graph: &mut PoolGraph, raw: &Raw, decimals: &HashMap<Address, u8>) -> bool {
    if graph.pool_count >= MAX_POOLS || graph.edge_count + edges_of(&raw.entry) > MAX_EDGES {
        return false;
    }
    let new_tokens = raw.addrs[..raw.n].iter().enumerate().filter(|(i, a)| graph.find_token(**a).is_none() && !raw.addrs[..*i].contains(*a)).count();
    if graph.token_count + new_tokens > MAX_TOKENS {
        return false;
    }
    let mut ids = [TokenId(0); MAX_CURVE_COINS];
    for i in 0..raw.n {
        ids[i] = graph.register_token(raw.addrs[i], decimals.get(&raw.addrs[i]).copied().unwrap_or(18));
    }
    let mut e = raw.entry;
    e.token0 = ids[0];
    e.token1 = ids[1];
    match &mut e.data {
        PoolData::CurveStable(c) => c.coins = ids,
        PoolData::CurveCrypto(c) => c.coins = ids,
        PoolData::BalancerV2(b) => b.tokens = ids,
        PoolData::BalancerV3(b) => b.tokens = ids,
        PoolData::Erc4626(v) => {
            v.asset = ids[0];
            v.share = ids[1];
        }
        PoolData::FluidDex(f) => {
            f.dec0 = decimals.get(&raw.addrs[0]).copied().unwrap_or(18);
            f.dec1 = decimals.get(&raw.addrs[1]).copied().unwrap_or(18);
        }
        PoolData::MaverickV2(m) => {
            m.dec0 = decimals.get(&raw.addrs[0]).copied().unwrap_or(18);
            m.dec1 = decimals.get(&raw.addrs[1]).copied().unwrap_or(18);
        }
        _ => {}
    }
    let id = graph.add_pool(e);
    refresh_pool_edges(graph, id);
    true
}

/// A graph and the block it was hydrated at.
pub struct Hydrated {
    pub graph: Box<PoolGraph>,
    pub block: u64,
    pub from_snapshot: bool,
    pub elapsed_ms: u64,
}

/// Discovers and hydrates the graph at block (None = head - 1) from live RPC, in memory.
pub fn discover(rpc: &ChainRpc, block: Option<u64>, cfg: &DiscoveryConfig) -> Result<(Box<PoolGraph>, u64), String> {
    let head = match block {
        Some(b) => b,
        None => rpc.head()?.saturating_sub(1),
    };
    let cands = scan(rpc, head, cfg);
    let mut raws: Vec<Raw> = Vec::new();
    raws.extend(hydrate_v2(rpc, head, cfg, &top(&cands, &[Family::V2], cfg.cap_v2)));
    raws.extend(hydrate_ring(rpc, head, cfg, &top(&cands, &[Family::V2], cfg.cap_v2 + RING_SCAN_EXTRA)));
    if cfg.lite_psm {
        raws.extend(hydrate_lite_psm(rpc, head));
    }
    if cfg.fluid_dex {
        raws.extend(hydrate_fluid_dex(rpc, head));
    }
    raws.extend(hydrate_v3(rpc, head, cfg, &top(&cands, &[Family::V3], cfg.cap_v3)));
    raws.extend(hydrate_v4(rpc, head, cfg, &top(&cands, &[Family::V4], cfg.cap_v4)));
    raws.extend(hydrate_curve(rpc, head, &top(&cands, &[Family::CurveStable, Family::CurveCrypto, Family::CurveTri], cfg.cap_curve)));
    raws.extend(hydrate_balancer(rpc, head, &top(&cands, &[Family::Balancer], cfg.cap_balancer)));
    raws.extend(hydrate_balancer_v3(rpc, head, &top(&cands, &[Family::BalancerV3], cfg.cap_balancer_v3)));
    raws.extend(hydrate_ekubo(rpc, head, &top(&cands, &[Family::Ekubo], cfg.cap_ekubo)));
    raws.extend(hydrate_maverick_v2(rpc, head, &top(&cands, &[Family::MaverickV2], cfg.cap_maverick_v2)));
    raws.extend(hydrate_vault(rpc, head, &top(&cands, &[Family::Vault], cfg.cap_vault)));
    // Count how many hydrated pools touch each token: degree-1 tokens can never form an arb cycle.
    // Prioritizing multi-pool (degree >= 2) pools prevents dead-end V2 memecoins from exhausting MAX_TOKENS (512)
    // and evicting active UniV4 / UniV3 / Curve / Fluid / liquidation pools.
    let mut tok_deg: HashMap<Address, usize> = HashMap::new();
    for r in &raws {
        for &a in &r.addrs[..r.n] {
            *tok_deg.entry(a).or_insert(0) += 1;
        }
    }
    let is_cycle_capable = |r: &Raw| -> bool {
        matches!(r.entry.kind, VenueKind::CurveStable | VenueKind::CurveCrypto | VenueKind::BalancerV2 | VenueKind::BalancerV3 | VenueKind::Ekubo | VenueKind::MaverickV2 | VenueKind::Erc4626 | VenueKind::LitePsm | VenueKind::FluidDex)
            || r.addrs[..r.n].iter().all(|a| tok_deg.get(a).copied().unwrap_or(0) >= 2)
    };
    // Cycle-capable multi-venue pools first (most active first), then single-pool fallbacks if slots remain.
    raws.sort_by(|a, b| {
        is_cycle_capable(b).cmp(&is_cycle_capable(a))
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.entry.address.cmp(&b.entry.address))
    });
    let mut tokens: Vec<Address> = raws.iter().flat_map(|r| r.addrs[..r.n].iter().copied()).collect();
    tokens.sort();
    tokens.dedup();
    let mut decimals = HashMap::new();
    rpc.decimals(head, &tokens, &mut decimals);
    let mut graph = PoolGraph::new_boxed();
    for raw in &raws {
        add_raw(&mut graph, raw, &decimals);
    }
    Ok((graph, head))
}

// ---------------------------------------------------------------------------------------------
// Snapshot cache
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    block: u64,
    tokens: Vec<TokenEntry>,
    pools: Vec<PoolEntry>,
}

/// Default snapshot directory: ~/.cache/mevbot (or MEVBOT_CACHE).
pub fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("MEVBOT_CACHE") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".cache").join("mevbot")
}

pub fn snapshot_path(dir: &Path, block: u64) -> PathBuf {
    dir.join(format!("graph-{block}.json"))
}

/// The newest graph-<block>.json in dir.
pub fn latest_snapshot(dir: &Path) -> Option<(u64, PathBuf)> {
    let mut best: Option<(u64, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(n) = name.strip_prefix("graph-").and_then(|s| s.strip_suffix(".json")).and_then(|s| s.parse::<u64>().ok())
            && best.as_ref().is_none_or(|(b, _)| n > *b)
        {
            best = Some((n, e.path()));
        }
    }
    best
}

/// Writes the graph atomically (temp file + rename).
pub fn save_snapshot(graph: &PoolGraph, block: u64, path: &Path) -> Result<(), String> {
    let snap = Snapshot {
        version: SNAPSHOT_VERSION,
        block,
        tokens: graph.tokens[..graph.token_count].to_vec(),
        pools: graph.pools[..graph.pool_count].iter().flatten().copied().collect(),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(&snap).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Loads a snapshot into a fresh graph (zero RPC). Tokens and pools keep their ids.
pub fn load_snapshot(path: &Path) -> Result<(Box<PoolGraph>, u64), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let snap: Snapshot = serde_json::from_slice(&bytes).map_err(|e| format!("snapshot: {e}"))?;
    if snap.version != SNAPSHOT_VERSION || snap.tokens.len() > MAX_TOKENS || snap.pools.len() > MAX_POOLS {
        return Err("snapshot version or size mismatch".into());
    }
    let mut graph = PoolGraph::new_boxed();
    for t in &snap.tokens {
        let id = graph.register_token(t.address, t.decimals);
        if id != t.id {
            return Err("snapshot token ids are not dense".into());
        }
    }
    for p in snap.pools {
        let want = p.id;
        let id = graph.add_pool(p);
        if id != want {
            return Err("snapshot pool ids are not dense".into());
        }
        refresh_pool_edges(&mut graph, id);
    }
    Ok((graph, snap.block))
}

/// Startup entry point: loads the newest snapshot within max_age_blocks of the head when one
/// exists (no state RPC beyond one eth_blockNumber), else discovers and writes a new snapshot.
pub fn load_or_discover(rpc: &ChainRpc, dir: &Path, cfg: &DiscoveryConfig, max_age_blocks: u64) -> Result<Hydrated, String> {
    let t = std::time::Instant::now();
    let head = rpc.head()?;
    if let Some((b, path)) = latest_snapshot(dir)
        && head.saturating_sub(b) <= max_age_blocks
        && let Ok((graph, block)) = load_snapshot(&path)
    {
        return Ok(Hydrated { graph, block, from_snapshot: true, elapsed_ms: t.elapsed().as_millis() as u64 });
    }
    let (graph, block) = discover(rpc, Some(head.saturating_sub(1)), cfg)?;
    save_snapshot(&graph, block, &snapshot_path(dir, block))?;
    Ok(Hydrated { graph, block, from_snapshot: false, elapsed_ms: t.elapsed().as_millis() as u64 })
}

#[cfg(test)]
mod tests {
    use super::{DiscoveryConfig, cl_needs_tick_refresh, cl_tick_words};
    use crate::limits::MAX_POOLS;
    use crate::types::TickEntry;

    #[test]
    fn live_expanded_respects_max_pools_and_preserves_default() {
        let def = DiscoveryConfig::default();
        assert_eq!(def.lookback_blocks, 64);
        assert_eq!(def.cap_v2, 400);
        assert_eq!(def.cap_v3, 300);

        let exp = DiscoveryConfig::live_expanded();
        assert_eq!(exp.lookback_blocks, 256);
        let cap_sum = exp.cap_v2
            + exp.cap_v3
            + exp.cap_v4
            + exp.cap_curve
            + exp.cap_balancer
            + exp.cap_vault
            + exp.cap_ring
            + exp.cap_ekubo
            + exp.cap_balancer_v3
            + exp.cap_maverick_v2
            + usize::from(exp.lite_psm);
        assert!(!exp.allow_v4_hooks, "live_expanded disables arbitrary UniV4 hooked pools");
        assert!(cap_sum <= MAX_POOLS, "expanded caps {cap_sum} exceed MAX_POOLS {MAX_POOLS}");
        assert!(exp.cap_v3 > def.cap_v3 && exp.cap_v4 > def.cap_v4 && exp.cap_curve > def.cap_curve);
        assert!(def.v2_factories.contains(&(super::PANCAKE_V2_FACTORY, 2500)));
        assert!(def.v3_factories.contains(&super::PANCAKE_V3_FACTORY));
        assert!(def.v3_factories.contains(&super::LISTA_V3_FACTORY));
        assert!(exp.v3_factories.contains(&super::PANCAKE_V3_FACTORY));
        assert!(exp.v3_factories.contains(&super::LISTA_V3_FACTORY));
    }

    #[test]
    fn pancake_v3_swap_topic_matches_mainnet() {
        use alloy_sol_types::SolEvent;
        assert_eq!(
            super::ev::pancake_v3::Swap::SIGNATURE_HASH,
            alloy_primitives::b256!("0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83"),
        );
    }

    #[test]
    fn cl_tick_words_scales_for_narrow_spacing() {
        assert_eq!(cl_tick_words(3, 1), 12);
        assert_eq!(cl_tick_words(3, 10), 6);
        assert_eq!(cl_tick_words(3, 60), 3);
        assert_eq!(cl_tick_words(20, 1), 16);
    }

    #[test]
    fn cl_needs_tick_refresh_detects_boundary_and_escape() {
        let mut ticks = [TickEntry { tick: 0, liquidity_net: 0 }; 8];
        ticks[0].tick = -500;
        ticks[1].tick = 500;
        assert!(!cl_needs_tick_refresh(0, 1, 1000, &ticks, 2));
        assert!(cl_needs_tick_refresh(-400, 1, 1000, &ticks, 2));
        assert!(cl_needs_tick_refresh(600, 1, 0, &ticks, 2));
        assert!(!cl_needs_tick_refresh(0, 1, 0, &ticks, 0));
        assert!(cl_needs_tick_refresh(0, 1, 1000, &ticks, 0));
        assert!(!cl_needs_tick_refresh(0, 0, 1000, &ticks, 2));
    }
}
