//! Static-allocation flat-array PoolGraph for HyperLiquid MEV.
//! Allocated ONCE at startup, zero heap alloc on hot path.

use crate::limits::*;
use crate::types::*;
use alloy_primitives::Address;

#[derive(Clone, Copy, Debug, Default)]
pub struct Edge {
    pub pool_id: PoolId,
    pub from_token: TokenId,
    pub to_token: TokenId,
    pub zero_for_one: bool,
    /// Cached negative log marginal spot rate for Bellman-Ford / SPFA.
    pub neg_log_rate: f64,
    pub active: bool,
    /// Raw input until the first unmodelled liquidity change.
    pub input_limit: f64,
}

/// Fixed-capacity pool graph. Allocate on the heap ONCE at startup.
pub struct PoolGraph {
    pub token_count: usize,
    pub tokens: [TokenEntry; MAX_TOKENS],
    pub pool_count: usize,
    pub pools: [Option<PoolEntry>; MAX_POOLS],
    pub edge_count: usize,
    pub edges: [Edge; MAX_EDGES],
    /// Per-token outgoing edge indices.
    pub adj_len: [u16; MAX_TOKENS],
    pub adj: [[u16; MAX_ADJ_PER_TOKEN]; MAX_TOKENS],
    /// Monotonic state version.
    pub state_version: u64,
}

impl PoolGraph {
    pub fn new_boxed() -> Box<Self> {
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

    pub fn add_token(&mut self, addr: Address, decimals: u8, symbol: &[u8]) -> TokenId {
        assert!(self.token_count < MAX_TOKENS, "too many tokens");
        if let Some(id) = self.find_token(addr) { return id; }
        let idx = self.token_count;
        let mut sym = [0u8; 8];
        let len = symbol.len().min(8);
        sym[..len].copy_from_slice(&symbol[..len]);
        self.tokens[idx] = TokenEntry { address: addr, decimals, symbol: sym, symbol_len: len as u8 };
        self.token_count += 1;
        TokenId(idx as u16)
    }

    pub fn add_pool(&mut self, entry: PoolEntry) -> PoolId {
        assert!(self.pool_count < MAX_POOLS, "too many pools");
        let idx = self.pool_count;
        self.pools[idx] = Some(entry);
        self.pool_count += 1;
        let pid = PoolId(idx as u16);

        // Add edges in both directions
        let t0 = entry.token0;
        let t1 = entry.token1;
        self.add_edge(pid, t0, t1, true);
        self.add_edge(pid, t1, t0, false);

        pid
    }

    fn add_edge(&mut self, pool_id: PoolId, from: TokenId, to: TokenId, zfo: bool) {
        assert!(self.edge_count < MAX_EDGES, "too many edges");
        let eidx = self.edge_count;
        self.edges[eidx] = Edge {
            pool_id,
            from_token: from,
            to_token: to,
            zero_for_one: zfo,
            neg_log_rate: 0.0,
            active: true,
            input_limit: f64::INFINITY,
        };
        self.edge_count += 1;

        let ti = from.0 as usize;
        assert!(ti < MAX_TOKENS);
        let al = self.adj_len[ti] as usize;
        assert!(al < MAX_ADJ_PER_TOKEN, "too many adj edges");
        self.adj[ti][al] = eidx as u16;
        self.adj_len[ti] = (al + 1) as u16;
    }

    pub fn pool(&self, pid: PoolId) -> &PoolEntry {
        let idx = pid.0 as usize;
        assert!(idx < MAX_POOLS);
        self.pools[idx].as_ref().expect("pool not found")
    }

    pub fn pool_mut(&mut self, pid: PoolId) -> &mut PoolEntry {
        let idx = pid.0 as usize;
        assert!(idx < MAX_POOLS);
        self.pools[idx].as_mut().expect("pool not found")
    }

    pub fn update_state(&mut self, pid: PoolId, data: PoolData) {
        self.pool_mut(pid).data = data;
        self.state_version += 1;
    }
}
