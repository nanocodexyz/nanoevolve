//! Small-block WHYPE cycles with multi-tick exact quoting, ERC-20 balance-cap enforcement,
//! and shock-threshold filtering so pure-EVM arb skips $0.01 PGA wars and snipes $20-$1,000+ shock blocks.

use crate::graph::PoolGraph;
use crate::limits::{MAX_EDGES, MAX_HOPS, SMALL_BLOCK_GAS, addrs};
use crate::strategy::sizing::estimate_gas;
use crate::types::{PlannedRoute, PoolData, TokenId};
use crate::venues::{
    balance_cap::{PoolBalanceRegistry, cap_output_global, is_global_pool_quarantined},
    encode::{FlashSource, flash_gas_overhead},
    quote_pool,
    univ3::{f64_to_u256, u256_to_f64},
};
use alloy_primitives::U256;
use std::collections::BTreeMap;

const DEPTH: usize = 4;
/// Return up to 16 ranked candidates so path cooldowns never starve the 4 FlashProbeHL verification slots.
pub const MAX_SHORTLIST: usize = 16;
const MAX_PATHS: usize = 8192;
const MAX_VISITS: usize = 250_000;
const MAX_INPUT: f64 = 5_000.0 * 1e18;
const TIP_BPS: u128 = 1500;
const MAX_TIP: u64 = 10_000_000; // 0.01 gwei per unit of gas
const Q96: f64 = (1u128 << 96) as f64;

/// Shock-threshold filter configuration for pure-EVM arbitrage.
/// Prevents burning revert gas in $0.01 PGA wars; targets $20-$1,000+ shock dislocations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShockFilterConfig {
    pub enabled: bool,
    /// Minimum gross profit in WHYPE wei (e.g. $20 / $50 HYPE = 0.40 HYPE = 4e17 wei).
    pub min_gross_profit_wei: u128,
    /// Minimum net surplus above full fee envelope in WHYPE wei.
    pub min_net_profit_wei: u128,
    /// Minimum route return in basis points (e.g. 15 bps).
    pub min_edge_bps: f64,
}

impl Default for ShockFilterConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ShockFilterConfig {
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            min_gross_profit_wei: 0,
            min_net_profit_wei: 0,
            min_edge_bps: 0.0,
        }
    }

    /// Standard shock-snipe filter calibrated for HyperEVM ($20+ gross profit, $10+ net, >=15 bps edge).
    pub fn shock_snipe(hype_usd: f64, min_gross_usd: f64) -> Self {
        let px = if hype_usd > 1.0 && hype_usd.is_finite() { hype_usd } else { 50.0 };
        let min_gross_wei = ((min_gross_usd.max(0.0) / px) * 1e18) as u128;
        let min_net_wei = min_gross_wei / 2;
        Self {
            enabled: true,
            min_gross_profit_wei: min_gross_wei,
            min_net_profit_wei: min_net_wei,
            min_edge_bps: 15.0,
        }
    }

    /// Check whether a candidate route passes the shock threshold.
    #[inline]
    pub fn passes(&self, amount_in: U256, gross: u128, net_surplus: u128) -> bool {
        if !self.enabled {
            return true;
        }
        if gross < self.min_gross_profit_wei || net_surplus < self.min_net_profit_wei {
            return false;
        }
        let inp_f = u256_to_f64(amount_in);
        if !(inp_f > 0.0 && inp_f.is_finite()) {
            return false;
        }
        let edge_bps = (gross as f64 / inp_f) * 10_000.0;
        edge_bps >= self.min_edge_bps
    }
}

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

/// Exact multi-tick cycle quote respecting initialized ticks AND real ERC-20 balance caps.
/// Returns `U256::ZERO` if any leg hits a quarantined pool, exhausts hydrated ticks,
/// or exceeds the pool's real ERC-20 output balance.
pub fn exact_cycle_quote_capped(
    g: &PoolGraph,
    caps: Option<&PoolBalanceRegistry>,
    edges: &[u16],
    amount_in: U256,
) -> U256 {
    if amount_in.is_zero() || edges.is_empty() {
        return U256::ZERO;
    }
    let mut amt = amount_in;
    for &eidx in edges {
        let e = &g.edges[eidx as usize];
        if !e.active {
            return U256::ZERO;
        }
        let pool = g.pool(e.pool_id);
        let out = quote_pool(&pool.data, e.zero_for_one, amt);
        if out.is_zero() {
            return U256::ZERO;
        }
        let cap_res = match caps {
            Some(reg) => reg.cap_output(pool.address, e.zero_for_one, out),
            None => cap_output_global(pool.address, e.zero_for_one, out),
        };
        match cap_res {
            Some(capped) if capped >= out => amt = out,
            _ => return U256::ZERO,
        }
    }
    amt
}

/// Multi-tick exact cycle sizer using log-spaced grid + golden-section refinement over
/// `exact_cycle_quote_capped`. Replaces the 1-tick hyperbolic approximation `(sqrt(r)-1)/c`
/// whenever any leg has hydrated ticks (`tick_count > 0`) or is a Quoted/PMM/Valantis/BalV3 pool!
pub fn size_cycle_multi_tick(
    g: &PoolGraph,
    caps: Option<&PoolBalanceRegistry>,
    edges: &[u16],
    max_input_f64: f64,
    hint_opt_f64: f64,
) -> (U256, U256) {
    let hi_f = max_input_f64.clamp(0.0, MAX_INPUT);
    if !(hi_f >= 1e12 && hi_f.is_finite()) {
        return (U256::ZERO, U256::ZERO);
    }
    let lo_f = (hi_f * 1e-5).max(1e12).min(hi_f);

    let eval_profit = |x_f: f64| -> (U256, U256, u128) {
        let amt = f64_to_u256(x_f);
        if amt.is_zero() {
            return (U256::ZERO, U256::ZERO, 0);
        }
        let out = exact_cycle_quote_capped(g, caps, edges, amt);
        let profit = out.saturating_sub(amt).try_into().unwrap_or(0u128);
        (amt, out, profit)
    };

    // Phase 1: 12-point log grid + hyperbolic hint to locate the true multi-tick optimum bracket.
    let mut best_x = 0.0f64;
    let mut best_amt = U256::ZERO;
    let mut best_out = U256::ZERO;
    let mut best_profit = 0u128;

    let ratio = (hi_f / lo_f).max(1.0);
    let mut grid = [0.0f64; 13];
    for i in 0..12 {
        grid[i] = lo_f * ratio.powf(i as f64 / 11.0);
    }
    grid[12] = hint_opt_f64.clamp(lo_f, hi_f);

    let mut best_idx = 0usize;
    for (idx, &x) in grid.iter().enumerate() {
        let (a, o, p) = eval_profit(x);
        if p > best_profit {
            best_profit = p;
            best_x = x;
            best_amt = a;
            best_out = o;
            best_idx = idx;
        }
    }

    if best_profit == 0 {
        return (U256::ZERO, U256::ZERO);
    }

    // Phase 2: Golden-section refinement around best_x (8 iterations, zero heap alloc).
    let mut a = if best_idx > 0 && best_idx < 12 {
        grid[best_idx - 1]
    } else {
        (best_x * 0.35).max(lo_f)
    };
    let mut b = if best_idx < 11 {
        grid[best_idx + 1]
    } else {
        (best_x * 2.5).min(hi_f)
    };
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    const PHI: f64 = 0.618_033_988_749_894_9;
    let mut c = b - PHI * (b - a);
    let mut d = a + PHI * (b - a);
    let (mut ac, mut oc, mut pc) = eval_profit(c);
    let (mut ad, mut od, mut pd) = eval_profit(d);

    for _ in 0..8 {
        if pc > best_profit {
            best_profit = pc;
            best_amt = ac;
            best_out = oc;
        }
        if pd > best_profit {
            best_profit = pd;
            best_amt = ad;
            best_out = od;
        }
        if pc >= pd {
            b = d;
            d = c;
            ad = ac;
            od = oc;
            pd = pc;
            c = b - PHI * (b - a);
            let r = eval_profit(c);
            ac = r.0;
            oc = r.1;
            pc = r.2;
        } else {
            a = c;
            c = d;
            ac = ad;
            oc = od;
            pc = pd;
            d = a + PHI * (b - a);
            let r = eval_profit(d);
            ad = r.0;
            od = r.1;
            pd = r.2;
        }
    }
    (best_amt, best_out)
}

/// Fast upper-bound spot-rate curve used ONLY for branch-and-bound pruning.
/// Actual sizing and profit evaluation ALWAYS use exact multi-tick quoting!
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

/// Precomputed WHYPE token cycles with suffix upper-bound pruning and exact multi-tick sizing.
pub struct Cycles {
    paths: Vec<Path>,
    order: [u16; MAX_EDGES],
    groups: Vec<Group>,
    combinations: usize,
    pub truncated: bool,
}

#[derive(Default)]
pub struct Shortlist {
    pub routes: [PlannedRoute; MAX_SHORTLIST],
    pub fees: [FeeEnvelope; MAX_SHORTLIST],
    pub count: usize,
    pub viable: usize,
    pub shock_filtered: usize,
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

    /// Backwards-compatible rank using multi-tick exact quoting & global ERC-20 balance caps.
    pub fn rank(&self, g: &PoolGraph, base_fee: u64) -> Shortlist {
        self.rank_with_filter(g, base_fee, &ShockFilterConfig::disabled(), None)
    }

    /// Full v2 rank with exact multi-tick sizing, explicit ERC-20 balance caps, and shock-threshold filter.
    pub fn rank_with_filter(
        &self,
        g: &PoolGraph,
        base_fee: u64,
        shock_filter: &ShockFilterConfig,
        caps: Option<&PoolBalanceRegistry>,
    ) -> Shortlist {
        self.rank_with_min_hops(g, base_fee, shock_filter, caps, 2)
    }

    /// Rank cycles with an explicit minimum hop count (e.g. min_hops=4 so rival-sniped 2-3 hop cycles
    /// never evict uncontested 4-hop long-tail routes from the shortlist).
    pub fn rank_with_min_hops(
        &self,
        g: &PoolGraph,
        base_fee: u64,
        shock_filter: &ShockFilterConfig,
        caps: Option<&PoolBalanceRegistry>,
        min_hops: usize,
    ) -> Shortlist {
        let mut curves = [Curve::default(); MAX_EDGES];
        for (c, e) in curves.iter_mut().zip(&g.edges[..g.edge_count]) {
            let p = g.pool(e.pool_id);
            let quar = match caps {
                Some(reg) => reg.is_quarantined(p.address),
                None => is_global_pool_quarantined(p.address),
            };
            if e.active && e.input_limit > 0.0 && !quar {
                *c = Curve::of(&p.data, e.zero_for_one);
            }
        }
        let mut order = self.order;
        for group in &self.groups {
            order[group.lo..group.hi].sort_unstable_by(|&a, &b| curves[b as usize].r.total_cmp(&curves[a as usize].r).then(a.cmp(&b)));
        }
        let mut list = Shortlist::default();
        let mut scan = Scan {
            g,
            cycles: self,
            curves: &curves,
            order: &order,
            base_fee,
            shock_filter,
            caps,
            list: &mut list,
            scores: [0; MAX_SHORTLIST],
        };
        for path in &self.paths {
            if path.n < min_hops {
                continue;
            }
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
    needs_multi_tick_sizing: bool,
}

impl Default for Branch {
    fn default() -> Self {
        Self {
            n: 0,
            edges: [0; MAX_HOPS],
            curve: Curve { r: 1., c: 0. },
            limit: MAX_INPUT,
            needs_multi_tick_sizing: false,
        }
    }
}

struct Scan<'a> {
    g: &'a PoolGraph,
    cycles: &'a Cycles,
    curves: &'a [Curve; MAX_EDGES],
    order: &'a [u16; MAX_EDGES],
    base_fee: u64,
    shock_filter: &'a ShockFilterConfig,
    caps: Option<&'a PoolBalanceRegistry>,
    list: &'a mut Shortlist,
    scores: [u128; MAX_SHORTLIST],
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
            let y = edge.input_limit;
            let denom = b.curve.r - b.curve.c * y;
            if y.is_finite() && denom > 0.0 {
                next.limit = next.limit.min(y / denom);
            }
            let min_gross_bound = (self.base_fee as f64 * 100_000.0)
                .max(if self.shock_filter.enabled { self.shock_filter.min_gross_profit_wei as f64 * 0.25 } else { 0.0 });
            if next.limit * (bound - 1.) <= min_gross_bound {
                continue;
            }
            next.curve = composed;
            next.edges[b.n] = idx;
            next.n += 1;
            next.needs_multi_tick_sizing |= match &pool.data {
                PoolData::Quoted(_) => true,
                PoolData::UniV3(s) => s.tick_count > 0,
                PoolData::AlgebraV3(s) => s.v3.tick_count > 0,
                _ => false,
            };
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
        let opt_hint = if m.c > 0.0 { ((m.r.sqrt() - 1.) / m.c).min(b.limit) } else { b.limit };
        let upper = opt_hint * (m.r / (1. + m.c * opt_hint) - 1.);
        if upper <= gas_limit as f64 * self.base_fee as f64 || !upper.is_finite() {
            return;
        }

        // Exact multi-tick + balance-capped sizing (replaces 1-tick hyperbolic approximation!).
        let (amount_in, expected_out) = if b.needs_multi_tick_sizing {
            size_cycle_multi_tick(self.g, self.caps, edges, b.limit, opt_hint)
        } else {
            let amt = f64_to_u256(opt_hint);
            if amt.is_zero() {
                return;
            }
            let out = exact_cycle_quote_capped(self.g, self.caps, edges, amt);
            if out > amt {
                (amt, out)
            } else {
                // Fallback to multi-tick grid search in case balance cap sits below opt_hint!
                size_cycle_multi_tick(self.g, self.caps, edges, b.limit, opt_hint)
            }
        };

        if amount_in.is_zero() || expected_out <= amount_in {
            return;
        }
        let Ok(gross) = u128::try_from(expected_out - amount_in) else {
            return;
        };
        let Some(fees) = FeeEnvelope::for_route(gross, gas_limit, self.base_fee) else {
            return;
        };
        let score = gross - fees.min_profit + 1;
        if !self.shock_filter.passes(amount_in, gross, score) {
            self.list.shock_filtered += 1;
            return;
        }
        self.list.viable += 1;
        let mut pos = self.list.count;
        while pos > 0 && self.scores[pos - 1] < score {
            pos -= 1;
        }
        if pos == MAX_SHORTLIST {
            return;
        }
        for j in (pos + 1..(self.list.count + 1).min(MAX_SHORTLIST)).rev() {
            self.scores[j] = self.scores[j - 1];
            self.list.fees[j] = self.list.fees[j - 1];
            self.list.routes[j] = self.list.routes[j - 1].clone();
        }
        self.scores[pos] = score;
        self.list.fees[pos] = fees;
        self.list.routes[pos] = PlannedRoute {
            edges: b.edges,
            hop_count: b.n,
            amount_in,
            expected_out,
            gas_estimate: gas_limit,
            is_cross_domain: false,
        };
        self.list.count = (self.list.count + 1).min(MAX_SHORTLIST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_TICKS_PER_POOL;
    use crate::types::{PoolEntry, TickEntry, UniV2State, UniV3State};
    use crate::venues::univ3::tick_to_sqrt_price_x96;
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

    #[test]
    fn shock_threshold_skips_penny_pga_wars_and_keeps_shock_blocks() {
        let mut g = PoolGraph::new_boxed();
        let a = g.add_token(addrs::WHYPE, 18, b"W");
        let b = g.add_token(addrs::USDC, 6, b"U");
        // Tiny $0.05 spread on small reserves -> skipped by $20 shock threshold!
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x11),
            token0: a,
            token1: b,
            data: PoolData::UniV2(UniV2State { reserve0: 20 * 10u128.pow(18), reserve1: 1_000_000_000, fee_ppm: 500 }),
        });
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x12),
            token0: a,
            token1: b,
            data: PoolData::UniV2(UniV2State { reserve0: 20 * 10u128.pow(18), reserve1: 1_020_000_000, fee_ppm: 500 }),
        });
        let paths = Cycles::new(&g).unwrap();
        let unfiltered = paths.rank(&g, 100_000_000);
        assert_eq!(unfiltered.count, 1, "penny arb appears without shock filter");

        let shock = ShockFilterConfig::shock_snipe(50.0, 20.0);
        let filtered = paths.rank_with_filter(&g, 100_000_000, &shock, None);
        assert_eq!(filtered.count, 0, "shock filter must skip penny PGA war");
        assert_eq!(filtered.shock_filtered, 1);

        // Now simulate a real $200+ shock block (+4% dislocation on deep reserves) -> MUST snipe!
        let mut g_shock = PoolGraph::new_boxed();
        let a2 = g_shock.add_token(addrs::WHYPE, 18, b"W");
        let b2 = g_shock.add_token(addrs::USDC, 6, b"U");
        g_shock.add_pool(PoolEntry {
            address: Address::with_last_byte(0x21),
            token0: a2,
            token1: b2,
            data: PoolData::UniV2(UniV2State { reserve0: 5_000 * 10u128.pow(18), reserve1: 250_000_000_000, fee_ppm: 500 }),
        });
        g_shock.add_pool(PoolEntry {
            address: Address::with_last_byte(0x22),
            token0: a2,
            token1: b2,
            data: PoolData::UniV2(UniV2State { reserve0: 5_000 * 10u128.pow(18), reserve1: 265_000_000_000, fee_ppm: 500 }),
        });
        let p2 = Cycles::new(&g_shock).unwrap();
        let res2 = p2.rank_with_filter(&g_shock, 100_000_000, &shock, None);
        assert_eq!(res2.count, 1, "shock filter must capture large shock arb");
        let gross = res2.routes[0].expected_out - res2.routes[0].amount_in;
        assert!(gross >= U256::from(shock.min_gross_profit_wei));
    }

    #[test]
    fn multi_tick_sizing_sizes_below_liquidity_cliff_instead_of_reverting() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");

        // Pool 0: V3 pool with a tight initialized tick cliff (shallow depth!)
        let mut ticks0 = [TickEntry::default(); MAX_TICKS_PER_POOL];
        ticks0[0] = TickEntry { tick: -235_100, liquidity_net: 5_000_000_000_000_000i128 };
        ticks0[1] = TickEntry { tick: -234_900, liquidity_net: -5_000_000_000_000_000i128 };
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x31),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: tick_to_sqrt_price_x96(-235_000),
                liquidity: 5_000_000_000_000_000u128,
                tick: -235_000,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 2,
                ticks: ticks0,
            }),
        });
        // Pool 1: Deep V3 pool priced 3% higher
        let mut ticks1 = [TickEntry::default(); MAX_TICKS_PER_POOL];
        ticks1[0] = TickEntry { tick: -236_000, liquidity_net: 50_000_000_000_000_000i128 };
        ticks1[1] = TickEntry { tick: -233_000, liquidity_net: -50_000_000_000_000_000i128 };
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x32),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: tick_to_sqrt_price_x96(-234_700),
                liquidity: 50_000_000_000_000_000u128,
                tick: -234_700,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 2,
                ticks: ticks1,
            }),
        });

        let cycles = Cycles::new(&g).unwrap();
        let res = cycles.rank(&g, 100_000_000);
        assert_eq!(res.count, 1, "multi-tick sizer must find executable size inside tick cliff");
        let r = &res.routes[0];
        let verify_out = exact_cycle_quote_capped(&g, None, &r.edges[..r.hop_count], r.amount_in);
        assert_eq!(verify_out, r.expected_out);
        assert!(verify_out > r.amount_in);
    }
}
