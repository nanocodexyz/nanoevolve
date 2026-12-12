//! Small-block WHYPE cycles. Precompute paths once, then rank by absolute edge
//! after the whole gas budget, not by the largest (often illiquid) spot spread.
//! The local model only proposes sizes. The EVM, not this model, judges the route.

use crate::graph::PoolGraph;
use crate::limits::{MAX_EDGES, MAX_EVM_VERIFY, MAX_HOPS, SMALL_BLOCK_GAS, addrs};
use crate::strategy::{fast_math::HybridMath, sizing::estimate_gas};
use crate::types::{PlannedRoute, PoolData, TokenId};
use crate::venues::{
    encode::{FlashSource, flash_gas_overhead},
    univ3::{f64_to_u256, u256_to_f64},
};
use std::collections::BTreeMap;

const DEPTH: usize = 4;
const MAX_PATHS: usize = 8192;
const MAX_VISITS: usize = 250_000;
const MAX_INPUT: f64 = 5_000.0 * 1e18;
const TIP_BPS: u128 = 1500;
const MAX_TIP: u64 = 10_000_000; // 0.01 gwei per unit of gas
const Q96: f64 = (1u128 << 96) as f64;

/// All prices are wei/gas. Neither the wallet's balance nor a fill is implied.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FeeEnvelope {
    pub gas_limit: u64,
    pub tip: u64,
    pub max_fee: u64,
    pub min_profit: u128,
}

impl FeeEnvelope {
    pub fn for_route(gross: u128, gas_limit: u64, base: u64) -> Option<Self> {
        if base == 0 || !(21_000..=SMALL_BLOCK_GAS).contains(&gas_limit) {
            return None;
        }
        let max_base = base.checked_add(base.div_ceil(8))?;
        let gas = u128::from(gas_limit);
        let residual = gross.checked_sub(gas * u128::from(max_base))?;
        // Floor the *total* tip budget to a per-gas price. Reserve one wei of
        // surplus even at the full gas limit and fee cap.
        let budget = residual.checked_mul(TIP_BPS)? / 10_000;
        let tip = (budget / gas).min(u128::from(MAX_TIP)) as u64;
        let max_fee = max_base.checked_add(tip)?;
        let min_profit = gas * u128::from(max_fee) + 1;
        (gross >= min_profit).then_some(Self { gas_limit, tip, max_fee, min_profit })
    }
}

/// The local constant-liquidity curve is r*x/(1+c*x). These curves compose
/// exactly between initialized ticks, so we can size every path in one pass.
#[derive(Clone, Copy, Default)]
struct Curve {
    r: f64,
    c: f64,
}

impl Curve {
    fn of(pool: &PoolData, forward: bool) -> Self {
        let (p, fee) = match pool {
            PoolData::Quoted(q) => return Self { r: q.side(forward).rate(), c: 0.0 },
            PoolData::UniV3(s) => (s, s.fee_ppm),
            PoolData::AlgebraV3(s) => (&s.v3, s.dynamic_fee_ppm),
            PoolData::Solidly(s) if !s.stable && s.fee_ppm < 1_000_000 => {
                let (x, y) = if forward { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                if x == 0 || y == 0 {
                    return Self::default();
                }
                let c = (1.0 - s.fee_ppm as f64 / 1e6) / x as f64;
                return Self { r: c * y as f64, c };
            }
            PoolData::UniV2(s) if s.fee_ppm < 1_000_000 => {
                let (x, y) = if forward { (s.reserve0, s.reserve1) } else { (s.reserve1, s.reserve0) };
                if x == 0 || y == 0 {
                    return Self::default();
                }
                let c = (1.0 - s.fee_ppm as f64 / 1e6) / x as f64;
                return Self { r: c * y as f64, c };
            }
            _ => return Self::default(),
        };
        if fee >= 1_000_000 || p.sqrt_price_x96.is_zero() || p.liquidity == 0 {
            return Self::default();
        }
        let sqrt = u256_to_f64(p.sqrt_price_x96) / Q96;
        let q = if forward { sqrt } else { sqrt.recip() };
        let f = 1.0 - fee as f64 / 1e6;
        Self { r: q * q * f, c: q * f / p.liquidity as f64 }
    }
    fn then(self, next: Self) -> Self {
        Self { r: self.r * next.r, c: self.c + self.r * next.c }
    }
}

#[derive(Clone, Copy, Default)]
struct Path {
    groups: [u16; DEPTH],
    n: usize,
}

struct Group {
    to: TokenId,
    lo: usize,
    hi: usize,
}

/// Group parallel edges by token pair. A token loop can stand for thousands
/// of pool combinations. A suffix upper bound prunes those combinations at
/// their first unprofitable hop; no per-block graph construction is needed.
pub struct Cycles {
    paths: Vec<Path>,
    order: [u16; MAX_EDGES],
    groups: Vec<Group>,
    combinations: usize,
    pub truncated: bool,
}

#[derive(Default)]
pub struct Shortlist {
    pub routes: [PlannedRoute; MAX_EVM_VERIFY],
    pub fees: [FeeEnvelope; MAX_EVM_VERIFY],
    pub count: usize,
    pub viable: usize,
    pub visits: usize,
    pub truncated: bool,
}

impl Cycles {
    pub fn new(g: &PoolGraph) -> Result<Self, String> {
        let root = g.find_token(addrs::WHYPE).ok_or("WHYPE missing")?;
        let mut grouped = BTreeMap::new();
        for (id, e) in g.edges[..g.edge_count].iter().enumerate() {
            grouped.entry((e.from_token.0, e.to_token.0)).or_insert_with(Vec::new).push(id as u16);
        }
        let mut out = Self { paths: Vec::new(), order: [0; MAX_EDGES], groups: Vec::new(), combinations: 0, truncated: false };
        let mut adj = vec![Vec::new(); g.token_count];
        let mut lo = 0;
        for ((from, to), ids) in grouped {
            let hi = lo + ids.len();
            out.order[lo..hi].copy_from_slice(&ids);
            adj[from as usize].push(out.groups.len() as u16);
            out.groups.push(Group { to: TokenId(to), lo, hi });
            lo = hi;
        }
        let mut visits = 0;
        out.extend(&adj, root, root, Path::default(), &mut visits);
        Ok(out)
    }
    pub fn len(&self) -> usize {
        self.combinations
    }
    pub fn is_empty(&self) -> bool {
        self.combinations == 0
    }

    fn extend(&mut self, adj: &[Vec<u16>], root: TokenId, at: TokenId, path: Path, visits: &mut usize) {
        for &idx in &adj[at.0 as usize] {
            if self.paths.len() == MAX_PATHS || *visits >= MAX_VISITS {
                self.truncated = true;
                return;
            }
            *visits += 1;
            let to = self.groups[idx as usize].to;
            if path.groups[..path.n].iter().any(|&k| self.groups[k as usize].to == to) {
                continue;
            }
            let mut next = path;
            next.groups[next.n] = idx;
            next.n += 1;
            if to == root && next.n >= 2 {
                let mut count = 1;
                for (j, &k) in next.groups[..next.n].iter().enumerate() {
                    let group = &self.groups[k as usize];
                    count *= group.hi - group.lo - usize::from(next.n == 2 && j == 1);
                }
                if count > 0 {
                    self.combinations += count;
                    self.paths.push(next);
                }
            } else if to != root && next.n < DEPTH {
                self.extend(adj, root, to, next, visits);
            }
        }
    }

    pub fn rank(&self, g: &PoolGraph, base_fee: u64) -> Shortlist {
        let mut curves = [Curve::default(); MAX_EDGES];
        for (c, e) in curves.iter_mut().zip(&g.edges[..g.edge_count]) {
            if e.active && e.input_limit > 0.0 {
                *c = Curve::of(&g.pool(e.pool_id).data, e.zero_for_one);
            }
        }
        let mut order = self.order;
        for group in &self.groups {
            order[group.lo..group.hi].sort_unstable_by(|&a, &b| curves[b as usize].r.total_cmp(&curves[a as usize].r).then(a.cmp(&b)));
        }
        let mut list = Shortlist::default();
        let mut scan = Scan { g, cycles: self, curves: &curves, order: &order, base_fee, list: &mut list, scores: [0; MAX_EVM_VERIFY] };
        for path in &self.paths {
            let mut suffix = [1.0; DEPTH + 1];
            for i in (0..path.n).rev() {
                let group = &self.groups[path.groups[i] as usize];
                suffix[i] = suffix[i + 1] * curves[order[group.lo] as usize].r;
            }
            if suffix[0] <= 1.0 || !suffix[0].is_finite() {
                continue;
            }
            scan.visit(path, &suffix, Branch::default());
            if scan.list.truncated {
                break;
            }
        }
        list
    }
}

#[derive(Clone, Copy)]
struct Branch {
    n: usize,
    edges: [u16; MAX_HOPS],
    curve: Curve,
    limit: f64,
    quoted: bool,
}

impl Default for Branch {
    fn default() -> Self {
        Self { n: 0, edges: [0; MAX_HOPS], curve: Curve { r: 1., c: 0. }, limit: MAX_INPUT, quoted: false }
    }
}

struct Scan<'a> {
    g: &'a PoolGraph,
    cycles: &'a Cycles,
    curves: &'a [Curve; MAX_EDGES],
    order: &'a [u16; MAX_EDGES],
    base_fee: u64,
    list: &'a mut Shortlist,
    scores: [u128; MAX_EVM_VERIFY],
}

impl Scan<'_> {
    fn visit(&mut self, path: &Path, suffix: &[f64; DEPTH + 1], b: Branch) {
        let group = &self.cycles.groups[path.groups[b.n] as usize];
        for &idx in &self.order[group.lo..group.hi] {
            if self.list.visits >= MAX_VISITS {
                self.list.truncated = true;
                return;
            }
            self.list.visits += 1;
            let curve = self.curves[idx as usize];
            let composed = b.curve.then(curve);
            let bound = composed.r * suffix[b.n + 1];
            if bound <= 1.0 {
                break;
            }
            let edge = &self.g.edges[idx as usize];
            let pool = self.g.pool(edge.pool_id);
            if b.edges[..b.n].iter().any(|&k| self.g.pool(self.g.edges[k as usize].pool_id).address == pool.address) {
                continue;
            }
            let mut next = b;
            // Pull the next hop's raw-input limit back through the entire
            // composed prefix: y = r*x/(1+c*x) => x = y/(r-c*y).
            let y = edge.input_limit;
            let denom = b.curve.r - b.curve.c * y;
            if y.is_finite() && denom > 0.0 {
                next.limit = next.limit.min(y / denom);
            }
            if next.limit * (bound - 1.) <= self.base_fee as f64 * 100_000.0 {
                continue;
            }
            next.curve = composed;
            next.edges[b.n] = idx;
            next.n += 1;
            next.quoted |= matches!(pool.data, PoolData::Quoted(_));
            if next.n < path.n {
                self.visit(path, suffix, next);
            } else {
                self.size(next);
            }
        }
    }

    fn size(&mut self, b: Branch) {
        let edges = &b.edges[..b.n];
        let m = b.curve;
        let source = match self.g.pool(self.g.edges[edges[0] as usize].pool_id).data {
            PoolData::UniV2(_) => FlashSource::CallbackV2,
            PoolData::UniV3(_) | PoolData::AlgebraV3(_) => FlashSource::CallbackV3,
            PoolData::Solidly(_) | PoolData::Quoted(_) => FlashSource::MorphoBlue,
            _ => return,
        };
        let gas_limit = (estimate_gas(self.g, edges) + u64::from(flash_gas_overhead(source))) * 13 / 10;
        let opt = if m.c > 0.0 { ((m.r.sqrt() - 1.) / m.c).min(b.limit) } else { b.limit };
        let upper = opt * (m.r / (1. + m.c * opt) - 1.);
        if upper <= gas_limit as f64 * self.base_fee as f64 || !upper.is_finite() {
            return;
        }
        let amount_in = if b.quoted {
            let ctx = crate::types::BlockContext { base_fee_wei: self.base_fee, ..Default::default() };
            let (amount, _) = crate::strategy::sizing::size_cycle(self.g, edges, &crate::strategy::StrategyParams::default(), &ctx);
            amount.min(f64_to_u256(b.limit))
        } else {
            f64_to_u256(opt)
        };
        if amount_in.is_zero() {
            return;
        }
        let expected_out = HybridMath::exact_cycle_quote(self.g, edges, amount_in);
        let Ok(gross) = u128::try_from(expected_out.saturating_sub(amount_in)) else {
            return;
        };
        let Some(fees) = FeeEnvelope::for_route(gross, gas_limit, self.base_fee) else {
            return;
        };
        self.list.viable += 1;
        let score = gross - fees.min_profit + 1;
        let mut pos = self.list.count;
        while pos > 0 && self.scores[pos - 1] < score {
            pos -= 1;
        }
        if pos == MAX_EVM_VERIFY {
            return;
        }
        for j in (pos + 1..(self.list.count + 1).min(MAX_EVM_VERIFY)).rev() {
            self.scores[j] = self.scores[j - 1];
            self.list.fees[j] = self.list.fees[j - 1];
            self.list.routes[j] = self.list.routes[j - 1].clone();
        }
        self.scores[pos] = score;
        self.list.fees[pos] = fees;
        self.list.routes[pos] = PlannedRoute { edges: b.edges, hop_count: b.n, amount_in, expected_out, gas_estimate: gas_limit, is_cross_domain: false };
        self.list.count = (self.list.count + 1).min(MAX_EVM_VERIFY);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PoolEntry, UniV2State};
    use alloy_primitives::{Address, U256};
    #[test]
    fn tip_is_per_gas_and_floor_covers_the_envelope() {
        for gas in [21_000, 375_000, 500_000, SMALL_BLOCK_GAS] {
            let base = 100_000_000;
            let floor = gas as u128 * 112_500_000;
            assert_eq!(FeeEnvelope::for_route(floor, gas, base), None);
            for plus in [1, 1_000_000, 100_000_000_000, 753_000_000_000_000] {
                let f = FeeEnvelope::for_route(floor + plus, gas, base).unwrap();
                assert!(f.tip <= MAX_TIP);
                assert!(f.tip as u128 * gas as u128 <= plus * 15 / 100);
                assert_eq!(f.min_profit, f.max_fee as u128 * gas as u128 + 1);
                assert!(f.min_profit <= floor + plus);
            }
        }
        assert!(FeeEnvelope::for_route(1, 0, 1).is_none());
        assert!(FeeEnvelope::for_route(u128::MAX, 21_000, u64::MAX).is_none());
    }

    #[test]
    fn no_round_trip_through_same_pool_and_no_inactive_legs() {
        let mut g = PoolGraph::new_boxed();
        let a = g.add_token(addrs::WHYPE, 18, b"W");
        let b = g.add_token(addrs::USDC, 6, b"U");
        for i in 1..=2 {
            g.add_pool(PoolEntry {
                address: Address::with_last_byte(i),
                token0: a,
                token1: b,
                data: PoolData::UniV2(UniV2State { reserve0: 1000 * 10u128.pow(18), reserve1: (60 + i as u128) * 1_000_000_000, fee_ppm: 500 }),
            });
        }
        let paths = Cycles::new(&g).unwrap();
        assert_eq!(paths.len(), 2);
        let result = paths.rank(&g, 100_000_000);
        assert_eq!(result.count, 1);
        let r = &result.routes[0];
        assert_eq!(&r.edges[..r.hop_count], &[2, 1]);
        assert!(r.expected_out - r.amount_in > U256::from(result.fees[0].min_profit));
        g.edges[1].active = false;
        assert_eq!(paths.rank(&g, 100_000_000).count, 0);
    }
}
