//! Bounded exact-output repayment. A pool can only be used once. Dynamic
//! programming keeps the cheapest combination for each (debt units, gas bin).
//! Measured curve gas is for ranking only; replay the full loan afterwards.
use alloy_primitives::Address;

pub const POOLS: usize = 6;
pub const SLICES: usize = 20;
pub const PPM_PER_SLICE: u32 = 1_000_000 / SLICES as u32;
pub const GAS_TIERS: [u32; 4] = [1_240_000, 1_000_000, 740_000, 400_000];
const GAS_STEP: u32 = 20_000;
const CALLBACK_ESTIMATE: u32 = 23_000;
const BINS: usize = GAS_TIERS[0] as usize / GAS_STEP as usize + 1;
const WIDTH: usize = BINS * (SLICES + 1);

#[derive(Clone, Copy, Debug, Default)]
pub struct Point {
    pub cost: u128,
    pub gas: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Curve {
    pub pool: Address,
    /// Entry i buys floor((i+1) * actual_debt / SLICES). A zero is unavailable.
    pub points: [Point; SLICES],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Split {
    pub cost: u128,
    pub slices: [u8; POOLS],
}

impl Split {
    const NONE: Self = Self { cost: u128::MAX, slices: [0; POOLS] };

    /// Diagnostic offer only. Never read a rival bid to choose an offer.
    pub fn offer(&self, seized: u128, gas_reserve: u128) -> Option<u128> {
        let edge = seized.checked_sub(self.cost)?.checked_sub(gas_reserve)?;
        let bid = edge - edge.div_ceil(10);
        (bid != 0).then_some(bid)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allocation {
    pub sale: [u8; POOLS],
    pub repayment: Split,
    pub wrapped: u128,
}

impl Allocation {
    pub fn edge(&self) -> u128 {
        self.wrapped.saturating_sub(self.repayment.cost)
    }
}

pub struct Solver {
    // Allocate once at setup, not on the execution stack.
    table: Box<[Split]>,
    second: Box<[Split]>,
}

impl Default for Solver {
    fn default() -> Self {
        Self { table: vec![Split::NONE; WIDTH].into_boxed_slice(), second: vec![Split::NONE; WIDTH].into_boxed_slice() }
    }
}

impl Solver {
    fn fill(table: &mut [Split], curves: &[Curve]) -> bool {
        if curves.is_empty() || curves.len() > POOLS {
            return false;
        }
        table.fill(Split::NONE);
        table[0].cost = 0;
        for (p, curve) in curves.iter().enumerate() {
            if curve.pool.is_zero() || curves[..p].iter().any(|c| c.pool == curve.pool) {
                return false;
            }
            // Descending source amount prevents a second take from this pool.
            for used in (0..SLICES).rev() {
                for bin in 0..BINS {
                    let prev = table[used * BINS + bin];
                    if prev.cost == u128::MAX {
                        continue;
                    }
                    for (j, q) in curve.points[..SLICES - used].iter().enumerate() {
                        if q.cost == 0 || q.gas == 0 {
                            continue;
                        }
                        let gas = q.gas.saturating_add(CALLBACK_ESTIMATE).div_ceil(GAS_STEP);
                        let next = bin + gas as usize;
                        if next >= BINS {
                            continue;
                        }
                        let dest = &mut table[(used + j + 1) * BINS + next];
                        let cost = prev.cost.saturating_add(q.cost);
                        if cost < dest.cost {
                            *dest = prev;
                            dest.cost = cost;
                            dest.slices[p] = (j + 1) as u8;
                        }
                    }
                }
            }
        }

        for row in table.chunks_exact_mut(BINS).skip(1) {
            let mut best = Split::NONE;
            for candidate in row {
                if candidate.cost < best.cost {
                    best = *candidate;
                }
                *candidate = best;
            }
        }
        true
    }

    pub fn solve(&mut self, curves: &[Curve]) -> [Option<Split>; GAS_TIERS.len()] {
        if !Self::fill(&mut self.table, curves) {
            return [None; GAS_TIERS.len()];
        }
        let costs = &self.table[SLICES * BINS..];
        let mut out = [None; GAS_TIERS.len()];
        for (i, cap) in GAS_TIERS.iter().enumerate() {
            let best = costs[(cap / GAS_STEP) as usize];
            if best.cost != u128::MAX && !out.contains(&Some(best)) {
                out[i] = Some(best);
            }
        }
        out
    }

    /// Join the exact-input sale and exact-output repayment under one gas
    /// budget. Unlike borrowing WHYPE, this never nets two different tokens.
    /// Sale points are WHYPE outputs. Convert maximization to a cost problem
    /// by subtracting each output from a constant per slice.
    pub fn allocate(&mut self, sales: &[Curve], repayments: &[Curve], seized: u128) -> [Option<Allocation>; GAS_TIERS.len()] {
        if sales.is_empty() {
            return self.solve(repayments).map(|s| s.map(|repayment| Allocation { sale: [0; POOLS], repayment, wrapped: seized }));
        }
        self.join(sales, repayments, 0, None, SLICES)
    }

    /// With WHYPE-denominated debt, the loan itself takes the repayment
    /// amount. No extra swap or invented pool is needed.
    pub fn repay_wrapped(&mut self, sales: &[Curve], paid: u128) -> [Option<Allocation>; GAS_TIERS.len()] {
        if paid == 0 || sales.is_empty() {
            return [None; GAS_TIERS.len()];
        }
        self.join(sales, &[], 0, Some(paid), SLICES)
    }

    /// Native liquidation callbacks accept a chosen number of borrow
    /// shares. Jointly select the fraction, sale and repayment. No observed
    /// transaction amount is used; 'paid' and 'seized' are protocol previews.
    pub fn partial(&mut self, sales: &[Curve], repayments: &[Curve], seized: u128, direct_debt: Option<u128>) -> [Option<Allocation>; GAS_TIERS.len()] {
        if (sales.is_empty() && repayments.is_empty()) || direct_debt.is_some() != repayments.is_empty() {
            return [None; GAS_TIERS.len()];
        }
        self.join(sales, repayments, seized, direct_debt, 1)
    }

    fn join(&mut self, sales: &[Curve], repayments: &[Curve], seized: u128, direct: Option<u128>, first: usize) -> [Option<Allocation>; GAS_TIERS.len()] {
        let mut out = [None; GAS_TIERS.len()];
        if sales.len() > POOLS || repayments.len() > POOLS || sales.iter().any(|a| repayments.iter().any(|b| b.pool == a.pool)) {
            return out;
        }
        let mut unit = 0;
        for c in sales {
            for (j, q) in c.points.iter().enumerate() {
                unit = unit.max(q.cost / (j as u128 + 1));
            }
        }
        let Some(_) = unit.checked_add(1).and_then(|u| u.checked_mul(SLICES as u128)) else {
            return out;
        };
        unit += 1;
        let mut inverse: [Curve; POOLS] = Default::default();
        for (curve, source) in inverse.iter_mut().zip(sales) {
            curve.pool = source.pool;
            for (j, q) in source.points.iter().enumerate() {
                if q.cost > 0 {
                    curve.points[j] = Point { cost: (j as u128 + 1) * unit - q.cost, gas: q.gas };
                }
            }
        }
        if !sales.is_empty() && !Self::fill(&mut self.second, &inverse[..sales.len()]) {
            return out;
        }
        if direct.is_none() && !Self::fill(&mut self.table, repayments) {
            return out;
        }
        for (i, cap) in GAS_TIERS.iter().enumerate() {
            let budget = (cap / GAS_STEP) as usize;
            let mut best = None;
            let mut edge = 0;
            for n in first..=SLICES {
                let base = n * BINS;
                for gas in 0..=budget {
                    let (wrapped, sale) = if sales.is_empty() {
                        if gas != 0 {
                            break;
                        }
                        let Some(v) = scaled(seized, n) else {
                            continue;
                        };
                        (v, [0; POOLS])
                    } else {
                        let s = self.second[base + gas];
                        let Some(v) = (unit * n as u128).checked_sub(s.cost) else {
                            continue;
                        };
                        (v, s.slices)
                    };
                    let repayment = if let Some(principal) = direct {
                        let Some(cost) = scaled(principal, n) else {
                            continue;
                        };
                        if cost == 0 {
                            continue;
                        }
                        Split { cost, slices: [0; POOLS] }
                    } else {
                        self.table[base + budget - gas]
                    };
                    let candidate = Allocation { sale, repayment, wrapped };
                    if candidate.edge() > edge {
                        edge = candidate.edge();
                        best = Some(candidate);
                    }
                }
            }
            if !out.contains(&best) {
                out[i] = best;
            }
        }
        out
    }
}

fn scaled(total: u128, n: usize) -> Option<u128> {
    let d = SLICES as u128;
    let k = n as u128;
    (total / d).checked_mul(k)?.checked_add((total % d) * k / d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_repayment_maximizes_whole_trade_not_the_largest_size() {
        let mut sell = Curve { pool: Address::with_last_byte(7), ..Default::default() };
        let mut pay = Curve { pool: Address::with_last_byte(8), ..Default::default() };
        for n in 1..=SLICES {
            sell.points[n - 1] = Point { cost: 100 * n as u128, gas: 100_000 };
            pay.points[n - 1] = Point { cost: (n as u128).pow(2) * 5, gas: 100_000 };
        }
        let mut s = Solver::default();
        let p = s.partial(&[sell], std::slice::from_ref(&pay), 2000, None)[0].unwrap();
        assert_eq!(p.edge(), 500);
        assert_eq!(p.sale[0], 10);
        assert_eq!(p.repayment.slices[0], 10);
        assert_eq!(s.partial(&[], &[pay], 2000, None)[0].unwrap().edge(), 500);
        assert_eq!(scaled(u128::MAX, SLICES), Some(u128::MAX));
    }

    #[test]
    fn multi_asset_routes_use_one_shared_budget() {
        let mut thin = Curve { pool: Address::with_last_byte(1), ..Default::default() };
        let mut deep = Curve { pool: Address::with_last_byte(2), ..Default::default() };
        let mut stable = Curve { pool: Address::with_last_byte(3), ..Default::default() };
        thin.points[9] = Point { cost: 300, gas: 450_000 };
        deep.points[9] = Point { cost: 240, gas: 250_000 };
        deep.points[19] = Point { cost: 450, gas: 280_000 };
        stable.points[19] = Point { cost: 400, gas: 320_000 };
        let mut s = Solver::default();
        let x = s.allocate(&[thin.clone(), deep.clone()], &[stable.clone()], 900_000);
        assert_eq!(x[0].unwrap().edge(), 140);
        let wh = s.repay_wrapped(&[thin.clone(), deep.clone()], 390)[0].unwrap();
        assert_eq!(wh.edge(), 150);
        assert_eq!(wh.repayment.slices, [0; POOLS]);
        assert_eq!(s.repay_wrapped(&[deep.clone()], 451), [None; 4]);
        assert_eq!(x[0].unwrap().sale, [10, 10, 0, 0, 0, 0]);
        assert_eq!(x[1].unwrap().edge(), 50);
        assert_eq!(x[1].unwrap().sale, [0, 20, 0, 0, 0, 0]);
        assert_eq!(x[3], None);
        assert_eq!(s.allocate(&[thin.clone(), deep], &[thin], 0), [None; 4]);
        stable.points[0].cost = u128::MAX;
        assert_eq!(s.allocate(&[stable], &[], 0), [None; 4]);
    }

    #[test]
    fn no_duplicate_pools_or_partially_covered_debt() {
        let mut c = Curve { pool: Address::with_last_byte(1), ..Default::default() };
        c.points[9] = Point { cost: 10, gas: 80_000 };
        let mut solver = Solver::default();
        let mut other = c.clone();
        assert_eq!(solver.solve(&[c.clone(), other.clone()]), [None; 4]);
        other.pool = Address::with_last_byte(2);
        let p = solver.solve(&[c.clone(), other.clone()])[0].unwrap();
        assert_eq!(p.cost, 20);
        assert_eq!(p.offer(35, 5), Some(9));
        assert_eq!(p.offer(25, 5), None);
        other.points[9].gas = u32::MAX;
        assert_eq!(solver.solve(&[c.clone(), other.clone()]), [None; 4]);
        other.points[9] = Point { cost: u128::MAX - 3, gas: 123 };
        assert_eq!(solver.solve(&[c, other]), [None; 4]);
    }

    #[test]
    fn compare_every_gas_tier_with_exhaustive_splits() {
        let mut solver = Solver::default();
        let mut seed = 0x3737u64;
        let mut roll = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as u32
        };
        for _ in 0..256 {
            let mut c: [Curve; 3] = Default::default();
            for (i, curve) in c.iter_mut().enumerate() {
                curve.pool = Address::with_last_byte(i as u8 + 1);
                for q in &mut curve.points {
                    q.cost = u128::from(roll() % 900);
                    q.gas = 1 + roll() % 900_000;
                }
            }
            let output = solver.solve(&c);
            for (idx, cap) in GAS_TIERS.iter().enumerate() {
                let mut best = u128::MAX;
                for i in 0..=SLICES {
                    for j in 0..=SLICES - i {
                        let mut gas = 0;
                        let mut cost = 0;
                        for (k, slices) in [i, j, SLICES - i - j].iter().copied().enumerate() {
                            if slices == 0 {
                                continue;
                            }
                            let q = c[k].points[slices - 1];
                            if q.cost == 0 {
                                gas = u32::MAX;
                                break;
                            }
                            gas += (q.gas + CALLBACK_ESTIMATE).div_ceil(GAS_STEP) * GAS_STEP;
                            cost += q.cost;
                        }
                        if gas <= *cap {
                            best = best.min(cost);
                        }
                    }
                }
                let observed = output[..=idx]
                    .iter()
                    .flatten()
                    .filter(|s| {
                        let mut gas = 0;
                        for (p, n) in s.slices[..3].iter().enumerate() {
                            if *n > 0 {
                                let q = c[p].points[*n as usize - 1];
                                gas += (q.gas + CALLBACK_ESTIMATE).div_ceil(GAS_STEP) * GAS_STEP;
                            }
                        }
                        gas <= *cap
                    })
                    .map(|x| x.cost)
                    .min()
                    .unwrap_or(u128::MAX);
                assert_eq!(observed, best);
            }
        }
    }
}
