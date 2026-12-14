//! ZERO-RPC hot-path incremental [PoolGraph] updater.
//!
//! Given the logs a transaction emitted, patches the affected pools in place (V2 reserves, V3/V4
//! price, liquidity and tick, Curve balances, Balancer vault balances, ERC-4626 totals) and
//! refreshes the cached log-rate of the pool's edges. No RPC, no heap allocation: lookups go
//! through two fixed-size open-addressing tables built once by [GraphUpdater::rebuild], touched
//! pools are collected in a fixed array, and every loop is bounded by a [crate::limits] constant.

use crate::graph::{Edge, PoolGraph};
use crate::limits::*;
use crate::types::*;
use alloy_primitives::{Address, B256, Log, U256};
use alloy_sol_types::{SolEvent, sol};

mod v2_ev {
    use super::sol;
    sol! { event Sync(uint112 reserve0, uint112 reserve1); }
}
mod v3_ev {
    use super::sol;
    sol! {
        event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick);
        event Mint(address sender, address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
        event Burn(address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
    }
}
mod pancake_v3_ev {
    use super::sol;
    sol! {
        event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint128 protocolFeesToken0, uint128 protocolFeesToken1);
    }
}
mod v4_ev {
    use super::sol;
    sol! {
        event Swap(bytes32 indexed id, address indexed sender, int128 amount0, int128 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee);
        event ModifyLiquidity(bytes32 indexed id, address indexed sender, int24 tickLower, int24 tickUpper, int256 liquidityDelta, bytes32 salt);
    }
}
mod stable_ev {
    use super::sol;
    sol! { event TokenExchange(address indexed buyer, int128 sold_id, uint256 tokens_sold, int128 bought_id, uint256 tokens_bought); }
}
mod crypto_ev {
    use super::sol;
    sol! { event TokenExchange(address indexed buyer, uint256 sold_id, uint256 tokens_sold, uint256 bought_id, uint256 tokens_bought); }
}
mod tricrypto_ev {
    use super::sol;
    sol! { event TokenExchange(address indexed buyer, uint256 sold_id, uint256 tokens_sold, uint256 bought_id, uint256 tokens_bought, uint256 fee, uint256 packed_price_scale); }
}
mod vault_ev {
    use super::sol;
    sol! {
        event Deposit(address indexed sender, address indexed owner, uint256 assets, uint256 shares);
        event Withdraw(address indexed sender, address indexed receiver, address indexed owner, uint256 assets, uint256 shares);
    }
}
mod erc20_ev {
    use super::sol;
    sol! { event Transfer(address indexed from, address indexed to, uint256 value); }
}
mod psm_ev {
    use super::sol;
    sol! { event File(bytes32 indexed what, uint256 data); }
}
mod balancer_ev {
    use super::sol;
    sol! { event Swap(bytes32 indexed poolId, address indexed tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut); }
}
mod fluid_ev {
    use super::sol;
    sol! { event Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to); }
}

/// Event topics and types the updater decodes (exported for tests and tooling).
pub mod topics {
    use alloy_primitives::B256;
    use alloy_sol_types::SolEvent;
    pub use super::balancer_ev::Swap as BalEv;
    pub use super::crypto_ev::TokenExchange as CryptoEv;
    pub use super::stable_ev::TokenExchange as StableEv;
    pub use super::tricrypto_ev::TokenExchange as TriEv;
    pub use super::vault_ev::{Deposit as DepositEv, Withdraw as WithdrawEv};

    pub fn v2_sync() -> B256 {
        super::v2_ev::Sync::SIGNATURE_HASH
    }
    pub fn v3_swap() -> B256 {
        super::v3_ev::Swap::SIGNATURE_HASH
    }
    pub fn pancake_v3_swap() -> B256 {
        super::pancake_v3_ev::Swap::SIGNATURE_HASH
    }
    pub fn v3_mint() -> B256 {
        super::v3_ev::Mint::SIGNATURE_HASH
    }
    pub fn v3_burn() -> B256 {
        super::v3_ev::Burn::SIGNATURE_HASH
    }
    pub fn v4_swap() -> B256 {
        super::v4_ev::Swap::SIGNATURE_HASH
    }
    pub fn v4_modify() -> B256 {
        super::v4_ev::ModifyLiquidity::SIGNATURE_HASH
    }
    pub fn erc20_transfer() -> B256 {
        super::erc20_ev::Transfer::SIGNATURE_HASH
    }
    pub fn psm_file() -> B256 {
        super::psm_ev::File::SIGNATURE_HASH
    }
    pub fn fluid_swap() -> B256 {
        super::fluid_ev::Swap::SIGNATURE_HASH
    }
}

/// Uniswap tick bounds.
pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;

/// Open-addressing table size: a power of two above twice MAX_POOLS.
const INDEX_CAP: usize = 8192;
const _: () = assert!(INDEX_CAP.is_power_of_two() && INDEX_CAP >= 2 * MAX_POOLS);
const EMPTY: u16 = u16::MAX;
const MARK_WORDS: usize = MAX_POOLS / 64;
const LN_2: f64 = core::f64::consts::LN_2;

/// What one call touched: a fixed-size list ready for [PlanContext].
#[derive(Clone, Copy, Debug)]
pub struct UpdateResult {
    pub touched: [PoolId; MAX_TOUCHED_POOLS],
    pub count: usize,
    pub logs_seen: u32,
    pub logs_applied: u32,
    /// More distinct pools were touched than MAX_TOUCHED_POOLS (the rest are still applied).
    pub overflowed: bool,
}

impl Default for UpdateResult {
    fn default() -> Self {
        Self { touched: [PoolId(0); MAX_TOUCHED_POOLS], count: 0, logs_seen: 0, logs_applied: 0, overflowed: false }
    }
}

impl UpdateResult {
    pub fn touched_pools(&self) -> &[PoolId] {
        &self.touched[..self.count]
    }

    /// Copies the touched pools into a plan context.
    pub fn fill_context(&self, ctx: &mut PlanContext) {
        assert!(self.count <= MAX_TOUCHED_POOLS);
        ctx.touched_count = self.count;
        ctx.touched_pools[..self.count].copy_from_slice(&self.touched[..self.count]);
    }
}

#[derive(Clone, Copy)]
struct Slot {
    key: u64,
    pool: u16,
}

struct Topics {
    v2_sync: B256,
    v3_swap: B256,
    pancake_v3_swap: B256,
    v3_mint: B256,
    v3_burn: B256,
    v4_swap: B256,
    v4_modify: B256,
    curve_stable: B256,
    curve_crypto: B256,
    curve_tri: B256,
    vault_deposit: B256,
    vault_withdraw: B256,
    balancer_swap: B256,
    erc20_transfer: B256,
    psm_file: B256,
    fluid_swap: B256,
}

impl Topics {
    fn new() -> Self {
        Self {
            v2_sync: v2_ev::Sync::SIGNATURE_HASH,
            v3_swap: v3_ev::Swap::SIGNATURE_HASH,
            pancake_v3_swap: pancake_v3_ev::Swap::SIGNATURE_HASH,
            v3_mint: v3_ev::Mint::SIGNATURE_HASH,
            v3_burn: v3_ev::Burn::SIGNATURE_HASH,
            v4_swap: v4_ev::Swap::SIGNATURE_HASH,
            v4_modify: v4_ev::ModifyLiquidity::SIGNATURE_HASH,
            curve_stable: stable_ev::TokenExchange::SIGNATURE_HASH,
            curve_crypto: crypto_ev::TokenExchange::SIGNATURE_HASH,
            curve_tri: tricrypto_ev::TokenExchange::SIGNATURE_HASH,
            vault_deposit: vault_ev::Deposit::SIGNATURE_HASH,
            vault_withdraw: vault_ev::Withdraw::SIGNATURE_HASH,
            balancer_swap: balancer_ev::Swap::SIGNATURE_HASH,
            erc20_transfer: erc20_ev::Transfer::SIGNATURE_HASH,
            psm_file: psm_ev::File::SIGNATURE_HASH,
            fluid_swap: fluid_ev::Swap::SIGNATURE_HASH,
        }
    }
}

/// The in-place updater. Allocate once at startup (heap), call [Self::rebuild] whenever the graph's
/// pool set changes, then [Self::apply_logs] per transaction.
pub struct GraphUpdater {
    addr_slots: [Slot; INDEX_CAP],
    id_slots: [Slot; INDEX_CAP],
    edge_start: [u32; MAX_POOLS],
    edge_len: [u16; MAX_POOLS],
    marks: [u64; MARK_WORDS],
    /// Pool indexes of the LitePSM pools: their balances move through token Transfers, not PSM events.
    psm_pools: [u16; MAX_LITE_PSMS],
    /// Pool indexes of the Ring V2 pairs: the backing of their fwTokens moves through underlying Transfers.
    ring_pools: [u16; MAX_RING_PAIRS],
    topics: Topics,
}

/// Ring V2 pairs tracked for fwToken backing (discovery caps the pairs it registers below this).
pub const MAX_RING_PAIRS: usize = 128;

/// LitePSM pools tracked through token Transfers (one per gem: USDC-A is the only deployment today).
const MAX_LITE_PSMS: usize = 4;

#[inline]
fn addr_key(a: &Address) -> u64 {
    u64::from_be_bytes(a.0.0[12..20].try_into().expect("8 bytes"))
}

#[inline]
fn id_key(id: &B256) -> u64 {
    u64::from_be_bytes(id.0[24..32].try_into().expect("8 bytes"))
}

#[inline]
fn probe_start(key: u64) -> usize {
    ((key ^ (key >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (INDEX_CAP - 1)
}

fn slots_insert(slots: &mut [Slot; INDEX_CAP], key: u64, pool: u16) {
    let mut i = probe_start(key);
    for _ in 0..INDEX_CAP {
        if slots[i].pool == EMPTY {
            slots[i] = Slot { key, pool };
            return;
        }
        i = (i + 1) & (INDEX_CAP - 1);
    }
    panic!("index full");
}

impl GraphUpdater {
    pub fn new_boxed() -> Box<Self> {
        let mut uninit = Box::<Self>::new_uninit();
        let ptr = uninit.as_mut_ptr();
        unsafe {
            let a_ptr = std::ptr::addr_of_mut!((*ptr).addr_slots) as *mut Slot;
            let i_ptr = std::ptr::addr_of_mut!((*ptr).id_slots) as *mut Slot;
            for k in 0..INDEX_CAP {
                a_ptr.add(k).write(Slot { key: 0, pool: EMPTY });
                i_ptr.add(k).write(Slot { key: 0, pool: EMPTY });
            }
            let es_ptr = std::ptr::addr_of_mut!((*ptr).edge_start) as *mut u32;
            let el_ptr = std::ptr::addr_of_mut!((*ptr).edge_len) as *mut u16;
            for k in 0..MAX_POOLS {
                es_ptr.add(k).write(0);
                el_ptr.add(k).write(0);
            }
            std::ptr::addr_of_mut!((*ptr).marks).write([0; MARK_WORDS]);
            std::ptr::addr_of_mut!((*ptr).psm_pools).write([EMPTY; MAX_LITE_PSMS]);
            std::ptr::addr_of_mut!((*ptr).ring_pools).write([EMPTY; MAX_RING_PAIRS]);
            std::ptr::addr_of_mut!((*ptr).topics).write(Topics::new());
            uninit.assume_init()
        }
    }

    /// Rebuilds the lookup tables and the pool -> edge ranges from the graph (startup / pool set change).
    pub fn rebuild(&mut self, graph: &PoolGraph) {
        assert!(graph.pool_count <= MAX_POOLS && graph.edge_count <= MAX_EDGES);
        self.addr_slots.fill(Slot { key: 0, pool: EMPTY });
        self.id_slots.fill(Slot { key: 0, pool: EMPTY });
        self.edge_len.fill(0);
        self.marks.fill(0);
        self.psm_pools.fill(EMPTY);
        self.ring_pools.fill(EMPTY);
        let mut psms = 0;
        let mut rings = 0;
        for i in 0..graph.pool_count {
            let Some(p) = graph.pools[i].as_ref() else { continue };
            if matches!(p.data, PoolData::LitePsm(_)) && psms < MAX_LITE_PSMS {
                self.psm_pools[psms] = i as u16;
                psms += 1;
            }
            if matches!(p.data, PoolData::RingV2(_)) {
                assert!(rings < MAX_RING_PAIRS, "more Ring V2 pairs than the updater tracks");
                self.ring_pools[rings] = i as u16;
                rings += 1;
            }
            match &p.data {
                PoolData::UniV4(v) => slots_insert(&mut self.id_slots, id_key(&v.pool_id), i as u16),
                PoolData::BalancerV2(b) => slots_insert(&mut self.id_slots, id_key(&b.pool_id), i as u16),
                PoolData::Ekubo(ek) => slots_insert(&mut self.id_slots, id_key(&ek.pool_id), i as u16),
                _ => slots_insert(&mut self.addr_slots, addr_key(&p.address), i as u16),
            }
        }
        for e in 0..graph.edge_count {
            let pid = graph.edges[e].pool_id.0 as usize;
            assert!(pid < graph.pool_count);
            if self.edge_len[pid] == 0 {
                self.edge_start[pid] = e as u32;
            }
            self.edge_len[pid] += 1;
        }
    }

    #[inline]
    fn find_addr(&self, graph: &PoolGraph, a: &Address) -> Option<usize> {
        let key = addr_key(a);
        let mut i = probe_start(key);
        for _ in 0..INDEX_CAP {
            let s = self.addr_slots[i];
            if s.pool == EMPTY {
                return None;
            }
            if s.key == key
                && let Some(p) = graph.pools[s.pool as usize].as_ref()
                && p.address == *a
            {
                return Some(s.pool as usize);
            }
            i = (i + 1) & (INDEX_CAP - 1);
        }
        None
    }

    #[inline]
    fn find_id(&self, graph: &PoolGraph, id: &B256) -> Option<usize> {
        let key = id_key(id);
        let mut i = probe_start(key);
        for _ in 0..INDEX_CAP {
            let s = self.id_slots[i];
            if s.pool == EMPTY {
                return None;
            }
            if s.key == key
                && let Some(p) = graph.pools[s.pool as usize].as_ref()
            {
                let matches = match &p.data {
                    PoolData::UniV4(v) => v.pool_id == *id,
                    PoolData::BalancerV2(b) => b.pool_id == *id,
                    PoolData::Ekubo(ek) => ek.pool_id == *id,
                    _ => false,
                };
                if matches {
                    return Some(s.pool as usize);
                }
            }
            i = (i + 1) & (INDEX_CAP - 1);
        }
        None
    }

    /// Applies the logs of one transaction. Returns what was touched.
    pub fn apply_logs(&mut self, graph: &mut PoolGraph, logs: &[Log]) -> UpdateResult {
        let mut out = UpdateResult::default();
        self.apply_logs_into(graph, logs, &mut out);
        out
    }

    /// As [Self::apply_logs], appending to the caller's result (accumulate a whole block).
    pub fn apply_logs_into(&mut self, graph: &mut PoolGraph, logs: &[Log], out: &mut UpdateResult) {
        assert!(out.count <= MAX_TOUCHED_POOLS);
        // Re-mark what the result already holds so it stays deduplicated across calls.
        self.marks.fill(0);
        for i in 0..out.count {
            let p = out.touched[i].0 as usize;
            self.marks[p / 64] |= 1 << (p % 64);
        }
        for log in logs {
            out.logs_seen += 1;
            if let Some(pidx) = self.apply_log(graph, log) {
                out.logs_applied += 1;
                let (w, b) = (pidx / 64, 1u64 << (pidx % 64));
                if self.marks[w] & b == 0 {
                    self.marks[w] |= b;
                    if out.count < MAX_TOUCHED_POOLS {
                        out.touched[out.count] = PoolId(pidx as u16);
                        out.count += 1;
                    } else {
                        out.overflowed = true;
                    }
                }
                // Propagate fwToken backing overlays to sibling Ring V2 pools sharing the same fwToken.
                // This ensures that when one Ring V2 pool's backing changes (via wrap/unwrap Transfer),
                // all sibling pools using the same fwToken get consistent backing without hot-path allocs.
                if let Some(p) = graph.pools[pidx].as_ref() {
                    if matches!(p.data, PoolData::RingV2(_)) {
                        propagate_ring_siblings(
                            &self.ring_pools, &self.edge_start, &self.edge_len,
                            graph, pidx, out, &mut self.marks,
                        );
                    }
                }
            }
        }
    }

    /// Applies one log; returns the pool index it changed.
    #[inline]
    fn apply_log(&mut self, graph: &mut PoolGraph, log: &Log) -> Option<usize> {
        let topics = log.data.topics();
        let t0 = *topics.first()?;
        let data: &[u8] = &log.data.data;
        let t = &self.topics;
        let pidx;
        if t0 == t.v2_sync {
            if data.len() < 64 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let (r0, r1) = (word_u128(word(data, 0))?, word_u128(word(data, 1))?);
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::UniV2(s) => {
                    s.reserve0 = r0;
                    s.reserve1 = r1;
                }
                PoolData::RingV2(s) => {
                    s.v2.reserve0 = r0;
                    s.v2.reserve1 = r1;
                }
                _ => return None,
            }
        } else if t0 == t.v3_swap || t0 == t.pancake_v3_swap {
            if data.len() < 160 || topics.len() != 3 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let sqrt = U256::from_be_slice(word(data, 2));
            let liq = word_u128(word(data, 3))?;
            let tick = word_tick(word(data, 4))?;
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::UniV3(s) => {
                    s.sqrt_price_x96 = sqrt;
                    s.liquidity = liq;
                    s.tick = tick;
                }
                _ => return None,
            }
        } else if t0 == t.v4_swap {
            if data.len() < 192 || topics.len() != 3 {
                return None;
            }
            pidx = self.find_id(graph, &topics[1])?;
            let sqrt = U256::from_be_slice(word(data, 2));
            let liq = word_u128(word(data, 3))?;
            let tick = word_tick(word(data, 4))?;
            let fee = word_u128(word(data, 5))? as u32;
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::UniV4(s) => {
                    s.sqrt_price_x96 = sqrt;
                    s.liquidity = liq;
                    s.tick = tick;
                    // Preserve immutable PoolKey.fee in s.fee_ppm; Swap.fee is the effective (lp + protocol) fee.
                    s.swap_fee_ppm = fee;
                }
                _ => return None,
            }
        } else if t0 == t.curve_stable || t0 == t.curve_crypto || t0 == t.curve_tri {
            if data.len() < 128 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let sold = word_small(word(data, 0))?;
            let bought = word_small(word(data, 2))?;
            let amt_in = U256::from_be_slice(word(data, 1));
            let amt_out = U256::from_be_slice(word(data, 3));
            let packed = (t0 == t.curve_tri && data.len() >= 192).then(|| U256::from_be_slice(word(data, 5)));
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::CurveStable(c) => {
                    let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
                    if sold >= n || bought >= n {
                        return None;
                    }
                    c.balances[sold] = c.balances[sold].saturating_add(amt_in);
                    c.balances[bought] = c.balances[bought].saturating_sub(amt_out);
                }
                PoolData::CurveCrypto(c) => {
                    let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
                    if sold >= n || bought >= n {
                        return None;
                    }
                    let can_recompute = crate::venues::curve::crypto_d_matches(c);
                    c.balances[sold] = c.balances[sold].saturating_add(amt_in);
                    c.balances[bought] = c.balances[bought].saturating_sub(amt_out);
                    // Tricrypto-NG packs price_scale[0] | price_scale[1] << 128 into the event.
                    if let Some(p) = packed
                        && n == 3
                    {
                        let mask = (U256::from(1u8) << 128) - U256::from(1u8);
                        c.price_scales[1] = p & mask;
                        c.price_scales[2] = p >> 128;
                    }
                    if can_recompute {
                        crate::venues::curve::crypto_recompute_d(c);
                    }
                }
                _ => return None,
            }
        } else if t0 == t.vault_deposit {
            if data.len() < 64 || topics.len() != 3 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let (assets, shares) = (U256::from_be_slice(word(data, 0)), U256::from_be_slice(word(data, 1)));
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::Erc4626(v) => {
                    v.total_assets = v.total_assets.saturating_add(assets);
                    v.total_supply = v.total_supply.saturating_add(shares);
                }
                _ => return None,
            }
        } else if t0 == t.vault_withdraw {
            if data.len() < 64 || topics.len() != 4 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let (assets, shares) = (U256::from_be_slice(word(data, 0)), U256::from_be_slice(word(data, 1)));
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::Erc4626(v) => {
                    v.total_assets = v.total_assets.saturating_sub(assets);
                    v.total_supply = v.total_supply.saturating_sub(shares);
                }
                _ => return None,
            }
        } else if t0 == t.balancer_swap {
            if data.len() < 64 || topics.len() != 4 {
                return None;
            }
            pidx = self.find_id(graph, &topics[1])?;
            let (token_in, token_out) = (Address::from_word(topics[2]), Address::from_word(topics[3]));
            let (amt_in, amt_out) = (U256::from_be_slice(word(data, 0)), U256::from_be_slice(word(data, 1)));
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::BalancerV2(b) => {
                    let n = (b.n_tokens as usize).min(MAX_CURVE_COINS);
                    let i = (0..n).find(|&k| b.token_addrs[k] == token_in)?;
                    let j = (0..n).find(|&k| b.token_addrs[k] == token_out)?;
                    b.balances[i] = b.balances[i].saturating_add(amt_in);
                    b.balances[j] = b.balances[j].saturating_sub(amt_out);
                }
                _ => return None,
            }
        } else if t0 == t.v3_mint || t0 == t.v3_burn {
            let mint = t0 == t.v3_mint;
            if topics.len() != 4 {
                return None;
            }
            let amount_word = if mint { 1 } else { 0 };
            if data.len() < (amount_word + 1) * 32 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let (lower, upper) = (word_tick(topics[2].as_slice())?, word_tick(topics[3].as_slice())?);
            let amount = word_u128(word(data, amount_word))?;
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::UniV3(s) => {
                    let delta = if mint { amount as i128 } else { -(amount as i128) };
                    apply_liquidity_delta(&mut s.liquidity, s.tick, &mut s.tick_count, &mut s.ticks, lower, upper, delta);
                }
                _ => return None,
            }
        } else if t0 == t.v4_modify {
            if data.len() < 128 || topics.len() != 3 {
                return None;
            }
            pidx = self.find_id(graph, &topics[1])?;
            let (lower, upper) = (word_tick(word(data, 0))?, word_tick(word(data, 1))?);
            let delta = word_i128(word(data, 2))?;
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::UniV4(s) => apply_liquidity_delta(&mut s.liquidity, s.tick, &mut s.tick_count, &mut s.ticks, lower, upper, delta),
                _ => return None,
            }
        } else if t0 == t.psm_file {
            // File(bytes32 indexed what, uint256 data) on the PSM: tin / tout changed.
            if data.len() < 32 || topics.len() != 2 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let value = U256::from_be_slice(word(data, 0)).saturating_to::<u128>();
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::LitePsm(s) => {
                    if topics[1] == psm_what(b"tin") {
                        s.tin = value;
                    } else if topics[1] == psm_what(b"tout") {
                        s.tout = value;
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        } else if t0 == t.erc20_transfer {
            // Gem moving in/out of the pocket and DAI moving in/out of the PSM are the PSM's liquidity.
            if data.len() < 32 || topics.len() != 3 {
                return None;
            }
            let value = U256::from_be_slice(word(data, 0)).saturating_to::<u128>();
            let psm = self.apply_psm_transfer(graph, log, topics[1], topics[2], value);
            let ring = self.apply_ring_transfer(graph, log, topics[1], topics[2], value);
            pidx = psm.or(ring)?;
        } else if t0 == t.fluid_swap {
            if data.len() < 128 {
                return None;
            }
            pidx = self.find_addr(graph, &log.address)?;
            let zfo = !U256::from_be_slice(word(data, 0)).is_zero();
            let amt_in = U256::from_be_slice(word(data, 1));
            let amt_out = U256::from_be_slice(word(data, 2));
            match &mut graph.pool_mut(PoolId(pidx as u16)).data {
                PoolData::FluidDex(s) => crate::venues::fluid::apply(s, zfo, amt_in, amt_out),
                _ => return None,
            }
        } else {
            return None;
        }
        self.refresh_edges(graph, pidx);
        Some(pidx)
    }

    /// Applies one token Transfer to the LitePSM balances it moves; returns the pool index it changed.
    #[inline]
    fn apply_psm_transfer(&self, graph: &mut PoolGraph, log: &Log, from: B256, to: B256, value: u128) -> Option<usize> {
        let (from, to) = (Address::from_word(from), Address::from_word(to));
        for k in 0..MAX_LITE_PSMS {
            let pidx = self.psm_pools[k] as usize;
            if pidx == EMPTY as usize {
                return None;
            }
            let Some(p) = graph.pools[pidx].as_ref() else { continue };
            let PoolData::LitePsm(s) = &p.data else { continue };
            let (psm, pocket) = (p.address, s.pocket);
            let gem_move = log.address == p.token0_addr && (from == pocket || to == pocket);
            let dai_move = log.address == p.token1_addr && (from == psm || to == psm);
            if !gem_move && !dai_move {
                continue;
            }
            let PoolData::LitePsm(s) = &mut graph.pool_mut(PoolId(pidx as u16)).data else { unreachable!() };
            // Gem and DAI are different tokens, so a log moves at most one of the two balances.
            let (bal, holder) = if gem_move { (&mut s.gem_balance, pocket) } else { (&mut s.dai_balance, psm) };
            if to == holder {
                *bal = bal.saturating_add(value);
            }
            if from == holder {
                *bal = bal.saturating_sub(value);
            }
            return Some(pidx);
        }
        None
    }

    /// Applies one underlying-token Transfer to the fwToken backing it moves (a wrap pays the fwToken, an unwrap
    /// is paid by it). A fwToken is shared by many pairs: every pair holding it is updated and refreshed; the
    /// last one is returned as the touched pool.
    #[inline]
    fn apply_ring_transfer(&self, graph: &mut PoolGraph, log: &Log, from: B256, to: B256, value: u128) -> Option<usize> {
        let (from, to) = (Address::from_word(from), Address::from_word(to));
        let mut last = None;
        for k in 0..MAX_RING_PAIRS {
            let pidx = self.ring_pools[k] as usize;
            if pidx == EMPTY as usize {
                break;
            }
            let Some(p) = graph.pools[pidx].as_ref() else { continue };
            let PoolData::RingV2(s) = &p.data else { continue };
            let side0 = log.address == p.token0_addr && (from == s.fw0 || to == s.fw0);
            let side1 = log.address == p.token1_addr && (from == s.fw1 || to == s.fw1);
            if !side0 && !side1 {
                continue;
            }
            let PoolData::RingV2(s) = &mut graph.pool_mut(PoolId(pidx as u16)).data else { unreachable!() };
            // The two underlyings are distinct tokens, so a log moves at most one backing.
            let (bal, holder) = if side0 { (&mut s.backing0, s.fw0) } else { (&mut s.backing1, s.fw1) };
            if to == holder {
                *bal = bal.saturating_add(value);
            }
            if from == holder {
                *bal = bal.saturating_sub(value);
            }
            self.refresh_edges(graph, pidx);
            last = Some(pidx);
        }
        last
    }

    #[inline]
    fn refresh_edges(&self, graph: &mut PoolGraph, pidx: usize) {
        let (start, len) = (self.edge_start[pidx] as usize, self.edge_len[pidx] as usize);
        refresh_edge_range(graph, pidx, start, len);
    }
}

/// Propagates fwToken backing overlays from a source Ring V2 pool to all sibling Ring V2 pools
/// sharing the same fwToken, then marks them in the UpdateResult. ZERO heap allocations: iterates
/// the fixed ring_pools table and uses the existing marks bitmap.
fn propagate_ring_siblings(
    ring_pools: &[u16; MAX_RING_PAIRS],
    edge_start: &[u32; MAX_POOLS],
    edge_len: &[u16; MAX_POOLS],
    graph: &mut PoolGraph,
    source_pidx: usize,
    out: &mut UpdateResult,
    marks: &mut [u64; MARK_WORDS],
) {
    let Some(source) = graph.pools[source_pidx].as_ref() else { return };
    let PoolData::RingV2(source_state) = &source.data else { return };
    let fw0 = source_state.fw0;
    let fw1 = source_state.fw1;
    let backing0 = source_state.backing0;
    let backing1 = source_state.backing1;
    let token0_addr = source.token0_addr;
    let token1_addr = source.token1_addr;

    for k in 0..MAX_RING_PAIRS {
        let pidx = ring_pools[k] as usize;
        if pidx == EMPTY as usize {
            break;
        }
        if pidx == source_pidx {
            continue;
        }
        let Some(p) = graph.pools[pidx].as_ref() else { continue };
        let PoolData::RingV2(s) = &p.data else { continue };
        // Check if this sibling shares an fwToken with the source pool.
        // An fwToken wraps one specific underlying, so we match (fwToken address, underlying address).
        let shares_fw0_as_0 = s.fw0 == fw0 && p.token0_addr == token0_addr;
        let shares_fw1_as_1 = s.fw1 == fw1 && p.token1_addr == token1_addr;
        let shares_fw0_as_1 = s.fw1 == fw0 && p.token1_addr == token0_addr;
        let shares_fw1_as_0 = s.fw0 == fw1 && p.token0_addr == token1_addr;
        let any_shared = shares_fw0_as_0 || shares_fw1_as_1 || shares_fw0_as_1 || shares_fw1_as_0;
        if !any_shared {
            continue;
        }
        let PoolData::RingV2(ms) = &mut graph.pool_mut(PoolId(pidx as u16)).data else { unreachable!() };
        if shares_fw0_as_0 {
            ms.backing0 = backing0;
        }
        if shares_fw1_as_1 {
            ms.backing1 = backing1;
        }
        if shares_fw0_as_1 {
            ms.backing1 = backing0;
        }
        if shares_fw1_as_0 {
            ms.backing0 = backing1;
        }
        let (start, len) = (edge_start[pidx] as usize, edge_len[pidx] as usize);
        refresh_edge_range(graph, pidx, start, len);
        // Mark this sibling as touched
        let (w, b) = (pidx / 64, 1u64 << (pidx % 64));
        if marks[w] & b == 0 {
            marks[w] |= b;
            if out.count < MAX_TOUCHED_POOLS {
                out.touched[out.count] = PoolId(pidx as u16);
                out.count += 1;
            } else {
                out.overflowed = true;
            }
        }
    }
}

/// Recomputes the cached log-rates of a pool's edges (scans all edges; startup use).
pub fn refresh_pool_edges(graph: &mut PoolGraph, pid: PoolId) {
    let pidx = pid.0 as usize;
    assert!(pidx < graph.pool_count);
    let mut start = None;
    let mut len = 0usize;
    for e in 0..graph.edge_count {
        if graph.edges[e].pool_id == pid {
            start.get_or_insert(e);
            len += 1;
        }
    }
    if let Some(s) = start {
        refresh_edge_range(graph, pidx, s, len);
    }
}

fn refresh_edge_range(graph: &mut PoolGraph, pidx: usize, start: usize, len: usize) {
    assert!(start + len <= graph.edge_count);
    let Some(pool) = graph.pools[pidx].as_ref() else { return };
    for e in start..start + len {
        let edge = graph.edges[e];
        debug_assert_eq!(edge.pool_id.0 as usize, pidx);
        let ln_rate = edge_ln_rate(pool, &edge);
        let ed = &mut graph.edges[e];
        match ln_rate {
            Some(r) if r.is_finite() => {
                ed.neg_log_rate = -r;
                ed.active = pool.active;
            }
            _ => {
                ed.neg_log_rate = 1e9;
            }
        }
    }
}

#[inline]
fn ln_u256(x: U256) -> f64 {
    f64::from(x).ln()
}

#[inline]
fn ln_ppm_fee(fee_ppm: u32) -> f64 {
    (1.0 - f64::from(fee_ppm) / 1e6).ln()
}

#[inline]
fn ln_sqrt_price(sqrt: U256, zero_for_one: bool, fee_ppm: u32) -> Option<f64> {
    if sqrt.is_zero() {
        return None;
    }
    // ln(price) = 2 ln(sqrtP) - 192 ln 2 (price = token1 per token0, raw units).
    let ln_price = 2.0 * ln_u256(sqrt) - 192.0 * LN_2;
    Some(if zero_for_one { ln_price } else { -ln_price } + ln_ppm_fee(fee_ppm))
}

/// ln of the marginal output per input of one edge after fees, or None for a degenerate pool.
/// V2/V3/V4/ERC-4626 are exact spot rates; Curve and Balancer-stable use the peg-anchored rate
/// (their exact marginal price needs the invariant solver of the venue math); Balancer-weighted
/// and Curve-crypto use the weight / price-scale spot ratio.
pub fn edge_ln_rate(p: &PoolEntry, e: &Edge) -> Option<f64> {
    let (i, j) = (e.coin_i as usize, e.coin_j as usize);
    match &p.data {
        PoolData::LitePsm(s) => {
            let r = crate::venues::psm::spot_rate(s, e.zero_for_one);
            (r > 0.0 && r.is_finite()).then(|| r.ln())
        }
        PoolData::UniV2(s) => {
            if s.reserve0 == 0 || s.reserve1 == 0 {
                return None;
            }
            let (rin, rout) = if e.zero_for_one { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
            Some((rout as f64).ln() - (rin as f64).ln() + ln_ppm_fee(s.fee_ppm))
        }
        PoolData::RingV2(r) => {
            let s = &r.v2;
            if s.reserve0 == 0 || s.reserve1 == 0 || !crate::venues::ring::tradable(r, e.zero_for_one) {
                return None;
            }
            let (rin, rout) = if e.zero_for_one { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
            Some((rout as f64).ln() - (rin as f64).ln() + ln_ppm_fee(s.fee_ppm))
        }
        PoolData::UniV3(s) => {
            if s.liquidity == 0 {
                return None;
            }
            ln_sqrt_price(s.sqrt_price_x96, e.zero_for_one, s.fee_ppm)
        }
        PoolData::UniV4(s) => {
            if s.liquidity == 0 {
                return None;
            }
            ln_sqrt_price(s.sqrt_price_x96, e.zero_for_one, s.effective_fee_ppm())
        }
        PoolData::Erc4626(v) => {
            if v.total_supply.is_zero() || v.total_assets.is_zero() {
                return None;
            }
            if (e.zero_for_one && !v.can_deposit()) || (!e.zero_for_one && !v.can_redeem()) {
                return None;
            }
            let off = 10f64.powi(i32::from(v.decimals_offset()));
            // shares per asset = (supply + 10^off) / (assets + 1)
            let ln_spa = (f64::from(v.total_supply) + off).ln() - (f64::from(v.total_assets) + 1.0).ln();
            Some(if e.zero_for_one { ln_spa } else { -ln_spa })
        }
        PoolData::CurveStable(c) => {
            let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
            if i >= n || j >= n || c.rates[i].is_zero() || c.rates[j].is_zero() || c.balances[i].is_zero() || c.balances[j].is_zero() {
                return None;
            }
            Some(ln_u256(c.rates[i]) - ln_u256(c.rates[j]) + (1.0 - c.fee_1e10 as f64 / 1e10).ln())
        }
        PoolData::CurveCrypto(c) => {
            let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
            if i >= n || j >= n || c.balances[i].is_zero() || c.balances[j].is_zero() || c.price_scales[i].is_zero() || c.price_scales[j].is_zero() || c.precisions[i].is_zero() || c.precisions[j].is_zero() {
                return None;
            }
            Some(ln_u256(c.price_scales[i]) - ln_u256(c.price_scales[j]) + ln_u256(c.precisions[i]) - ln_u256(c.precisions[j]) + (1.0 - c.fee_1e10 as f64 / 1e10).ln())
        }
        PoolData::BalancerV2(b) => {
            let n = (b.n_tokens as usize).min(MAX_CURVE_COINS);
            if i >= n || j >= n || b.balances[i].is_zero() || b.balances[j].is_zero() {
                return None;
            }
            let fee = (1.0 - f64::from(b.swap_fee) / 1e18).ln();
            if b.is_stable {
                if b.scaling_factors[i].is_zero() || b.scaling_factors[j].is_zero() {
                    return None;
                }
                Some(ln_u256(b.scaling_factors[i]) - ln_u256(b.scaling_factors[j]) + fee)
            } else {
                if b.weights[i].is_zero() || b.weights[j].is_zero() {
                    return None;
                }
                Some(ln_u256(b.balances[j]) - ln_u256(b.weights[j]) - ln_u256(b.balances[i]) + ln_u256(b.weights[i]) + fee)
            }
        }
        PoolData::FluidDex(f) => {
            let r = crate::venues::fluid::spot_rate(f, e.zero_for_one);
            (r > 0.0 && r.is_finite()).then(|| r.ln())
        }
        PoolData::Ekubo(ek) => {
            let r = crate::venues::ekubo::spot_rate(ek, e.zero_for_one);
            (r > 0.0 && r.is_finite()).then(|| r.ln())
        }
        PoolData::BalancerV3(b) => {
            let r = crate::venues::balancer_v3::spot_rate(b, i, j);
            (r > 0.0 && r.is_finite()).then(|| r.ln())
        }
        PoolData::MaverickV2(m) => {
            let r = crate::venues::maverick_v2::spot_rate(m, e.zero_for_one);
            (r > 0.0 && r.is_finite()).then(|| r.ln())
        }
    }
}

/// Applies a liquidity delta (mint > 0, burn < 0) over [lower, upper): in-range liquidity and the
/// sorted tick table. Ticks outside the stored window are not tracked.
fn apply_liquidity_delta(liquidity: &mut u128, current_tick: i32, tick_count: &mut u16, ticks: &mut [TickEntry; MAX_TICKS_PER_POOL], lower: i32, upper: i32, delta: i128) {
    if lower >= upper || !(MIN_TICK..=MAX_TICK).contains(&lower) || !(MIN_TICK..=MAX_TICK).contains(&upper) {
        return;
    }
    if lower <= current_tick && current_tick < upper {
        *liquidity = if delta >= 0 { liquidity.saturating_add(delta as u128) } else { liquidity.saturating_sub(delta.unsigned_abs()) };
    }
    patch_tick(current_tick, tick_count, ticks, lower, delta);
    patch_tick(current_tick, tick_count, ticks, upper, -delta);
}

fn patch_tick(current_tick: i32, tick_count: &mut u16, ticks: &mut [TickEntry; MAX_TICKS_PER_POOL], tick: i32, delta_net: i128) {
    let n = (*tick_count as usize).min(MAX_TICKS_PER_POOL);
    if n == 0 {
        return;
    }
    // Sorted ascending: bounded binary search.
    match ticks[..n].binary_search_by_key(&tick, |t| t.tick) {
        Ok(k) => ticks[k].liquidity_net = ticks[k].liquidity_net.saturating_add(delta_net),
        Err(k) => {
            // A new initialized tick inside the tracked window; outside it the table is silent.
            if k == 0 || k == n {
                return;
            }
            if n < MAX_TICKS_PER_POOL {
                ticks.copy_within(k..n, k + 1);
                ticks[k] = TickEntry { tick, liquidity_net: delta_net };
                *tick_count = (n + 1) as u16;
            } else {
                // Table is full: evict the boundary tick farthest from current_tick so near-spot
                // JIT liquidity Mints/Burns never get silently dropped.
                let d_lo = (ticks[0].tick - current_tick).unsigned_abs();
                let d_hi = (ticks[n - 1].tick - current_tick).unsigned_abs();
                if d_lo >= d_hi {
                    ticks.copy_within(1..k, 0);
                    ticks[k - 1] = TickEntry { tick, liquidity_net: delta_net };
                } else {
                    ticks.copy_within(k..(n - 1), k + 1);
                    ticks[k] = TickEntry { tick, liquidity_net: delta_net };
                }
            }
        }
    }
}

/// The bytes32 `what` argument of a PSM `file` call: the ASCII name, right padded with zeros.
#[inline]
fn psm_what(name: &[u8]) -> B256 {
    assert!(name.len() <= 32);
    let mut w = [0u8; 32];
    w[..name.len()].copy_from_slice(name);
    B256::new(w)
}

#[inline]
fn word(data: &[u8], i: usize) -> &[u8] {
    &data[i * 32..i * 32 + 32]
}

#[inline]
fn word_u128(w: &[u8]) -> Option<u128> {
    if w[..16].iter().any(|&b| b != 0) {
        return None;
    }
    Some(u128::from_be_bytes(w[16..32].try_into().expect("16 bytes")))
}

/// A sign-extended int128 word that is non-negative (curve indices).
#[inline]
fn word_small(w: &[u8]) -> Option<usize> {
    let v = word_u128(w)?;
    (v < 256).then_some(v as usize)
}

#[inline]
fn word_i128(w: &[u8]) -> Option<i128> {
    let v = i128::from_be_bytes(w[16..32].try_into().expect("16 bytes"));
    let ext = if v < 0 { 0xff } else { 0x00 };
    w[..16].iter().all(|&b| b == ext).then_some(v)
}

/// A sign-extended int24 tick word, range checked.
#[inline]
fn word_tick(w: &[u8]) -> Option<i32> {
    let v = word_i128(w)?;
    (MIN_TICK as i128..=MAX_TICK as i128).contains(&v).then_some(v as i32)
}
