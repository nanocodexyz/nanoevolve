//! Static-allocation flat-array PoolGraph (TigerStyle: allocated ONCE at startup, zero heap alloc on hot path).

use crate::limits::*;
use crate::types::*;
use alloy_primitives::{Address, B256};

#[derive(Clone, Copy, Debug, Default)]
pub struct Edge {
    pub pool_id: PoolId,
    pub from_token: TokenId,
    pub to_token: TokenId,
    /// For V2/V3/V4/ERC4626: direction flag. For Curve/Balancer: (curve_i, curve_j).
    pub zero_for_one: bool,
    pub coin_i: u8,
    pub coin_j: u8,
    /// Cached negative log marginal spot rate (-ln(dy/dx) after fee) for Bellman-Ford / SPFA.
    /// Updated in-place whenever the pool state mutates.
    pub neg_log_rate: f64,
    pub active: bool,
}

/// Fixed-capacity pool graph. Allocate on the heap ONCE at startup (`Box::new(PoolGraph::new())`)
/// and mutate in-place on the hot path with zero allocations.
#[derive(Clone)]
pub struct PoolGraph {
    pub token_count: usize,
    pub tokens: [TokenEntry; MAX_TOKENS],
    pub pool_count: usize,
    pub pools: [Option<PoolEntry>; MAX_POOLS],
    pub edge_count: usize,
    pub edges: [Edge; MAX_EDGES],
    /// Per-token outgoing edge indices (bounded by MAX_ADJ_PER_TOKEN).
    pub adj_len: [u16; MAX_TOKENS],
    pub adj: [[u16; MAX_ADJ_PER_TOKEN]; MAX_TOKENS],
    /// Monotonic state version incremented on every block/tx update.
    pub state_version: u64,
}

impl PoolGraph {
    pub fn new_boxed() -> Box<Self> {
        // Allocate directly on the heap via Box::new_uninit (zero 10 MB stack frame!).
        let mut uninit = Box::<Self>::new_uninit();
        let ptr = uninit.as_mut_ptr();
        unsafe {
            std::ptr::addr_of_mut!((*ptr).token_count).write(0);
            let tok_ptr = std::ptr::addr_of_mut!((*ptr).tokens) as *mut TokenEntry;
            for i in 0..MAX_TOKENS { tok_ptr.add(i).write(TokenEntry::default()); }
            std::ptr::addr_of_mut!((*ptr).pool_count).write(0);
            let pool_ptr = std::ptr::addr_of_mut!((*ptr).pools) as *mut Option<PoolEntry>;
            for i in 0..MAX_POOLS { pool_ptr.add(i).write(None); }
            std::ptr::addr_of_mut!((*ptr).edge_count).write(0);
            let edge_ptr = std::ptr::addr_of_mut!((*ptr).edges) as *mut Edge;
            for i in 0..MAX_EDGES { edge_ptr.add(i).write(Edge::default()); }
            std::ptr::addr_of_mut!((*ptr).adj_len).write([0u16; MAX_TOKENS]);
            let adj_ptr = std::ptr::addr_of_mut!((*ptr).adj) as *mut [u16; MAX_ADJ_PER_TOKEN];
            for i in 0..MAX_TOKENS { adj_ptr.add(i).write([0u16; MAX_ADJ_PER_TOKEN]); }
            std::ptr::addr_of_mut!((*ptr).state_version).write(0);
            uninit.assume_init()
        }
    }

    pub fn clear(&mut self) {
        self.token_count = 0;
        self.pool_count = 0;
        self.edge_count = 0;
        for i in 0..MAX_POOLS { self.pools[i] = None; }
        for i in 0..MAX_TOKENS { self.adj_len[i] = 0; }
        self.state_version = 0;
    }

    pub fn find_token(&self, addr: Address) -> Option<TokenId> {
        assert!(self.token_count <= MAX_TOKENS);
        for i in 0..self.token_count {
            if self.tokens[i].address == addr {
                return Some(TokenId(i as u16));
            }
        }
        None
    }

    pub fn register_token(&mut self, addr: Address, decimals: u8) -> TokenId {
        if let Some(id) = self.find_token(addr) {
            return id;
        }
        assert!(self.token_count < MAX_TOKENS, "MAX_TOKENS exceeded");
        let id = TokenId(self.token_count as u16);
        self.tokens[self.token_count] = TokenEntry { id, address: addr, decimals };
        self.token_count += 1;
        id
    }

    pub fn find_pool_by_addr(&self, addr: Address) -> Option<PoolId> {
        assert!(self.pool_count <= MAX_POOLS);
        for i in 0..self.pool_count {
            if let Some(p) = &self.pools[i] && p.address == addr {
                return Some(p.id);
            }
        }
        None
    }

    pub fn find_v4_pool(&self, pool_id: B256) -> Option<PoolId> {
        assert!(self.pool_count <= MAX_POOLS);
        for i in 0..self.pool_count {
            if let Some(p) = &self.pools[i]
                && let PoolData::UniV4(v4) = &p.data
                && v4.pool_id == pool_id
            {
                return Some(p.id);
            }
        }
        None
    }

    pub fn find_ekubo_pool(&self, pool_id: B256) -> Option<PoolId> {
        assert!(self.pool_count <= MAX_POOLS);
        for i in 0..self.pool_count {
            if let Some(p) = &self.pools[i]
                && let PoolData::Ekubo(ek) = &p.data
                && ek.pool_id == pool_id
            {
                return Some(p.id);
            }
        }
        None
    }

    pub fn add_pool(&mut self, mut entry: PoolEntry) -> PoolId {
        assert!(self.pool_count < MAX_POOLS, "MAX_POOLS exceeded");
        let id = PoolId(self.pool_count as u16);
        entry.id = id;
        self.pools[self.pool_count] = Some(entry);
        self.pool_count += 1;
        self.register_pool_edges(id);
        self.state_version += 1;
        id
    }

    fn push_edge(&mut self, edge: Edge) {
        assert!(self.edge_count < MAX_EDGES, "MAX_EDGES exceeded");
        let from = edge.from_token.0 as usize;
        assert!(from < self.token_count, "edge from_token out of range");
        let len = self.adj_len[from] as usize;
        if len >= MAX_ADJ_PER_TOKEN {
            return;
        }
        let idx = self.edge_count as u16;
        self.edges[self.edge_count] = edge;
        self.edge_count += 1;
        self.adj[from][len] = idx;
        self.adj_len[from] = (len + 1) as u16;
    }

    fn register_pool_edges(&mut self, pid: PoolId) {
        let entry = self.pools[pid.0 as usize].expect("pool present");
        match entry.data {
            PoolData::UniV2(_)
            | PoolData::UniV3(_)
            | PoolData::UniV4(_)
            | PoolData::LitePsm(_)
            | PoolData::RingV2(_)
            | PoolData::FluidDex(_)
            | PoolData::Ekubo(_)
            | PoolData::MaverickV2(_) => {
                self.push_edge(Edge { pool_id: pid, from_token: entry.token0, to_token: entry.token1, zero_for_one: true, coin_i: 0, coin_j: 1, neg_log_rate: 1e9, active: entry.active });
                self.push_edge(Edge { pool_id: pid, from_token: entry.token1, to_token: entry.token0, zero_for_one: false, coin_i: 1, coin_j: 0, neg_log_rate: 1e9, active: entry.active });
            }
            PoolData::Erc4626(v) => {
                self.push_edge(Edge { pool_id: pid, from_token: v.asset, to_token: v.share, zero_for_one: true, coin_i: 0, coin_j: 1, neg_log_rate: 1e9, active: entry.active });
                self.push_edge(Edge { pool_id: pid, from_token: v.share, to_token: v.asset, zero_for_one: false, coin_i: 1, coin_j: 0, neg_log_rate: 1e9, active: entry.active });
            }
            PoolData::CurveStable(c) => {
                let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
                for i in 0..n {
                    for j in 0..n {
                        if i == j { continue; }
                        self.push_edge(Edge { pool_id: pid, from_token: c.coins[i], to_token: c.coins[j], zero_for_one: i < j, coin_i: i as u8, coin_j: j as u8, neg_log_rate: 1e9, active: entry.active });
                    }
                }
            }
            PoolData::CurveCrypto(c) => {
                let n = (c.n_coins as usize).min(MAX_CURVE_COINS);
                for i in 0..n {
                    for j in 0..n {
                        if i == j { continue; }
                        self.push_edge(Edge { pool_id: pid, from_token: c.coins[i], to_token: c.coins[j], zero_for_one: i < j, coin_i: i as u8, coin_j: j as u8, neg_log_rate: 1e9, active: entry.active });
                    }
                }
            }
            PoolData::BalancerV2(b) => {
                let n = (b.n_tokens as usize).min(MAX_CURVE_COINS);
                for i in 0..n {
                    for j in 0..n {
                        if i == j { continue; }
                        self.push_edge(Edge { pool_id: pid, from_token: b.tokens[i], to_token: b.tokens[j], zero_for_one: i < j, coin_i: i as u8, coin_j: j as u8, neg_log_rate: 1e9, active: entry.active });
                    }
                }
            }
            PoolData::BalancerV3(b) => {
                let n = (b.n_tokens as usize).min(MAX_CURVE_COINS);
                for i in 0..n {
                    for j in 0..n {
                        if i == j { continue; }
                        self.push_edge(Edge { pool_id: pid, from_token: b.tokens[i], to_token: b.tokens[j], zero_for_one: i < j, coin_i: i as u8, coin_j: j as u8, neg_log_rate: 1e9, active: entry.active });
                    }
                }
            }
        }
    }

    #[inline]
    pub fn pool(&self, id: PoolId) -> &PoolEntry {
        let idx = id.0 as usize;
        assert!(idx < self.pool_count, "PoolId out of bounds");
        self.pools[idx].as_ref().expect("pool slot occupied")
    }

    #[inline]
    pub fn pool_mut(&mut self, id: PoolId) -> &mut PoolEntry {
        let idx = id.0 as usize;
        assert!(idx < self.pool_count, "PoolId out of bounds");
        self.state_version += 1;
        self.pools[idx].as_mut().expect("pool slot occupied")
    }

    #[inline]
    pub fn outgoing_edges(&self, token: TokenId) -> &[u16] {
        let idx = token.0 as usize;
        assert!(idx < self.token_count, "TokenId out of bounds");
        let len = self.adj_len[idx] as usize;
        &self.adj[idx][..len]
    }
}
