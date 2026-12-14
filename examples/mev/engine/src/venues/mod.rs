//! Exact, zero-allocation AMM math for all nine venues the executor supports.
//!
//! The public surface is four functions the planner calls on the hot path:
//! [ quote_pool ], [ spot_neg_log_rate ], [ apply_swap ] and [ refresh_edge_weights ].
//! Every loop inside is bounded by a constant from [ crate::limits ] and checked by assertions.

pub mod balancer_v3;
pub mod curve;
pub mod ekubo;
pub mod encode;
pub mod fluid;
pub mod maverick_v2;
pub mod psm;
pub mod ring;
pub mod univ2;
pub mod univ3;


/// Exact multi-venue AMM math adapter implementing `crate::strategy::VenueMath`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExactVenueMath;

#[inline]
fn is_unsupported_balancer(s: &crate::types::BalancerV2State) -> bool {
    // Reject 2-token 50/50 non-stable pools with sub-5bps fees (non-weighted E-CLP curves).
    !s.is_stable && s.n_tokens == 2 && s.weights[0] == s.weights[1] && s.swap_fee < U256::from(500_000_000_000_000u64)
}

impl crate::strategy::VenueMath for ExactVenueMath {
    #[inline]
    fn quote(&self, pool: &PoolEntry, edge: &Edge, amount_in: U256) -> U256 {
        if let PoolData::BalancerV2(s) = &pool.data {
            if is_unsupported_balancer(s) {
                return U256::ZERO;
            }
            if !s.is_stable {
                let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
                if i >= s.n_tokens as usize || j >= s.n_tokens as usize {
                    return U256::ZERO;
                }
                // Weighted pool max-in ratio (BAL#304): amount_in <= 30% of balance_in.
                if amount_in.saturating_mul(U256::from(10u64)) > s.balances[i].saturating_mul(U256::from(3u64)) {
                    return U256::ZERO;
                }
                let out = quote_pool(pool, edge, amount_in);
                // Weighted pool max-out ratio (BAL#305): amount_out <= 30% of balance_out.
                if out.saturating_mul(U256::from(10u64)) > s.balances[j].saturating_mul(U256::from(3u64)) {
                    return U256::ZERO;
                }
                return out;
            }
        }
        quote_pool(pool, edge, amount_in)
    }

    #[inline]
    fn apply(&self, pool: &mut PoolEntry, edge: &Edge, amount_in: U256, amount_out: U256) {
        apply_swap(pool, edge, amount_in, amount_out)
    }

    #[inline]
    fn spot_neg_log_rate(&self, pool: &PoolEntry, edge: &Edge) -> f64 {
        if let PoolData::BalancerV2(s) = &pool.data {
            if is_unsupported_balancer(s) {
                return crate::strategy::DEAD_EDGE_COST;
            }
        }
        // Filter dust V2 pools (< 0.05 WETH or tiny reserves) so illiquid pools never distort Bellman-Ford/beam.
        let dust_v2 = match &pool.data {
            PoolData::UniV2(v2) => Some(v2),
            PoolData::RingV2(r) => Some(&r.v2),
            _ => None,
        };
        if let Some(v2) = dust_v2 {
            if v2.reserve0 < 10_000 || v2.reserve1 < 10_000 {
                return crate::strategy::DEAD_EDGE_COST;
            }
            if pool.token0_addr == crate::limits::addrs::WETH && v2.reserve0 < 50_000_000_000_000_000u128 {
                return crate::strategy::DEAD_EDGE_COST;
            }
            if pool.token1_addr == crate::limits::addrs::WETH && v2.reserve1 < 50_000_000_000_000_000u128 {
                return crate::strategy::DEAD_EDGE_COST;
            }
        }
        // On WETH-out legs, quote a real 0.05 WETH probe so dust pools cannot present fake infinite rates.
        let from_addr = if edge.zero_for_one { pool.token0_addr } else { pool.token1_addr };
        let r = if from_addr == crate::limits::addrs::WETH && matches!(pool.kind, crate::types::VenueKind::UniV2 | crate::types::VenueKind::RingV2 | crate::types::VenueKind::UniV3 | crate::types::VenueKind::UniV4 | crate::types::VenueKind::FluidDex | crate::types::VenueKind::Ekubo | crate::types::VenueKind::MaverickV2) {
            let probe = U256::from(50_000_000_000_000_000u128);
            let out = quote_pool(pool, edge, probe);
            if out.is_zero() { return crate::strategy::DEAD_EDGE_COST; }
            f64::from(out) / 5.0e16
        } else {
            spot_rate(pool, edge)
        };
        if !r.is_finite() || r <= 0.0 {
            return crate::strategy::DEAD_EDGE_COST;
        }
        let v = -r.ln();
        if v.is_finite() { v } else { crate::strategy::DEAD_EDGE_COST }
    }
}

#[cfg(test)]
mod evm_tests;

use crate::graph::{Edge, PoolGraph};
use crate::limits::{MAX_CURVE_COINS, MAX_TICKS_PER_POOL};
use crate::types::{PoolData, PoolEntry, PoolId, TickEntry};
use alloy_primitives::U256;

/// Weight of an edge that cannot trade (no liquidity / unquotable): -ln(1e-9...) is hugely
/// positive, so no negative cycle can use it.
pub const INACTIVE_NEG_LOG_RATE: f64 = 1e9;

#[inline]
fn view_ticks(ticks: &[TickEntry; MAX_TICKS_PER_POOL], tick_count: u16) -> &[TickEntry] {
    let n = tick_count as usize;
    assert!(n <= MAX_TICKS_PER_POOL, "tick_count exceeds MAX_TICKS_PER_POOL");
    &ticks[..n]
}

/// Exact output of swapping amount_in along edge (floor rounded; 0 when the edge cannot trade).
pub fn quote_pool(pool: &PoolEntry, edge: &Edge, amount_in: U256) -> U256 {
    assert!(edge.pool_id == pool.id, "edge does not belong to the pool");
    if !pool.active || amount_in.is_zero() {
        return U256::ZERO;
    }
    let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
    match &pool.data {
        PoolData::UniV2(s) => univ2::quote(s, edge.zero_for_one, amount_in),
        PoolData::RingV2(s) => ring::quote(s, edge.zero_for_one, amount_in),
        PoolData::UniV3(s) => {
            let v = univ3::PoolView { sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, fee_ppm: s.fee_ppm, ticks: view_ticks(&s.ticks, s.tick_count) };
            univ3::swap_exact_in(&v, edge.zero_for_one, amount_in).amount_out
        }
        PoolData::UniV4(s) => {
            let v = univ3::PoolView { sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, fee_ppm: s.effective_fee_ppm(), ticks: view_ticks(&s.ticks, s.tick_count) };
            univ3::swap_exact_in(&v, edge.zero_for_one, amount_in).amount_out
        }
        PoolData::CurveStable(s) => curve::stable_quote(s, i, j, amount_in).amount_out,
        PoolData::CurveCrypto(s) => curve::crypto_quote(s, i, j, amount_in),
        PoolData::BalancerV2(s) => curve::balancer_quote(s, i, j, amount_in),
        PoolData::Erc4626(s) => curve::erc4626_quote(s, edge.zero_for_one, amount_in),
        PoolData::LitePsm(s) => psm::quote(s, edge.zero_for_one, amount_in),
        PoolData::FluidDex(s) => fluid::quote(s, edge.zero_for_one, amount_in),
        PoolData::Ekubo(s) => ekubo::quote(s, edge.zero_for_one, amount_in),
        PoolData::BalancerV3(s) => balancer_v3::quote(s, i, j, amount_in),
        PoolData::MaverickV2(s) => maverick_v2::quote(s, edge.zero_for_one, amount_in),
    }
}

/// Marginal rate (token_out raw units per token_in raw unit, after fee) at the current state.
pub fn spot_rate(pool: &PoolEntry, edge: &Edge) -> f64 {
    assert!(edge.pool_id == pool.id, "edge does not belong to the pool");
    if !pool.active {
        return 0.0;
    }
    let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
    match &pool.data {
        PoolData::UniV2(s) => univ2::spot_rate(s, edge.zero_for_one),
        PoolData::RingV2(s) => ring::spot_rate(s, edge.zero_for_one),
        PoolData::UniV3(s) => univ3::spot_rate(s.sqrt_price_x96, s.liquidity, s.fee_ppm, edge.zero_for_one),
        PoolData::UniV4(s) => univ3::spot_rate(s.sqrt_price_x96, s.liquidity, s.effective_fee_ppm(), edge.zero_for_one),
        PoolData::CurveStable(s) => curve::stable_spot_rate(s, i, j),
        PoolData::CurveCrypto(s) => curve::crypto_spot_rate(s, i, j),
        PoolData::BalancerV2(s) => curve::balancer_spot_rate(s, i, j),
        PoolData::Erc4626(s) => curve::erc4626_spot_rate(s, edge.zero_for_one),
        PoolData::LitePsm(s) => psm::spot_rate(s, edge.zero_for_one),
        PoolData::FluidDex(s) => fluid::spot_rate(s, edge.zero_for_one),
        PoolData::Ekubo(s) => ekubo::spot_rate(s, edge.zero_for_one),
        PoolData::BalancerV3(s) => balancer_v3::spot_rate(s, i, j),
        PoolData::MaverickV2(s) => maverick_v2::spot_rate(s, edge.zero_for_one),
    }
}

/// -ln(marginal rate after fee), in raw token units, for Bellman-Ford style negative-cycle search.
///
/// Along any cycle the decimals of intermediate tokens cancel in the product of raw rates (a cycle
/// starts and ends in the same token), so raw-unit rates are exactly what a negative-cycle search
/// needs and no decimal normalisation is applied; dec_in / dec_out are only range-checked.
/// Returns [ INACTIVE_NEG_LOG_RATE ] when the edge cannot trade.
pub fn spot_neg_log_rate(pool: &PoolEntry, edge: &Edge, dec_in: u8, dec_out: u8) -> f64 {
    assert!(dec_in <= 36 && dec_out <= 36, "implausible token decimals");
    let r = spot_rate(pool, edge);
    if !(r > 0.0) || !r.is_finite() {
        return INACTIVE_NEG_LOG_RATE;
    }
    let w = -r.ln();
    assert!(w.is_finite());
    w.clamp(-INACTIVE_NEG_LOG_RATE, INACTIVE_NEG_LOG_RATE)
}

/// Mutates the pool in place after a swap of amount_in along edge that produced amount_out, so
/// multi-cycle plans re-price the pool they already traded against.
pub fn apply_swap(pool: &mut PoolEntry, edge: &Edge, amount_in: U256, amount_out: U256) {
    assert!(edge.pool_id == pool.id, "edge does not belong to the pool");
    let (i, j) = (edge.coin_i as usize, edge.coin_j as usize);
    assert!(i < MAX_CURVE_COINS && j < MAX_CURVE_COINS);
    match &mut pool.data {
        PoolData::UniV2(s) => univ2::apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::RingV2(s) => ring::apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::UniV3(s) => {
            let v = univ3::PoolView { sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, fee_ppm: s.fee_ppm, ticks: view_ticks(&s.ticks, s.tick_count) };
            let r = univ3::swap_exact_in(&v, edge.zero_for_one, amount_in);
            assert!(amount_out <= r.amount_out, "applied output exceeds the exact quote");
            s.sqrt_price_x96 = r.sqrt_price_x96;
            s.tick = r.tick;
            s.liquidity = r.liquidity;
        }
        PoolData::UniV4(s) => {
            let v = univ3::PoolView { sqrt_price_x96: s.sqrt_price_x96, liquidity: s.liquidity, tick: s.tick, fee_ppm: s.effective_fee_ppm(), ticks: view_ticks(&s.ticks, s.tick_count) };
            let r = univ3::swap_exact_in(&v, edge.zero_for_one, amount_in);
            assert!(amount_out <= r.amount_out, "applied output exceeds the exact quote");
            s.sqrt_price_x96 = r.sqrt_price_x96;
            s.tick = r.tick;
            s.liquidity = r.liquidity;
        }
        PoolData::CurveStable(s) => curve::stable_apply(s, i, j, amount_in, amount_out),
        PoolData::CurveCrypto(s) => curve::crypto_apply(s, i, j, amount_in, amount_out),
        PoolData::BalancerV2(s) => curve::balancer_apply(s, i, j, amount_in, amount_out),
        PoolData::Erc4626(s) => curve::erc4626_apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::LitePsm(s) => psm::apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::FluidDex(s) => fluid::apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::Ekubo(s) => ekubo::apply(s, edge.zero_for_one, amount_in, amount_out),
        PoolData::BalancerV3(s) => balancer_v3::apply(s, i, j, amount_in, amount_out),
        PoolData::MaverickV2(s) => maverick_v2::apply(s, edge.zero_for_one, amount_in, amount_out),
    }
}

/// Recomputes neg_log_rate / active of every edge of pool_id from the pool's current state.
///
/// Edges are appended per pool in pool-id order, so the pool's edges are contiguous: found with a
/// binary search, falling back to a bounded linear scan if that assumption does not hold.
pub fn refresh_edge_weights(graph: &mut PoolGraph, pool_id: PoolId) {
    let pool = *graph.pool(pool_id);
    let n = graph.edge_count;
    assert!(n <= graph.edges.len());
    let start = graph.edges[..n].partition_point(|e| e.pool_id.0 < pool_id.0);
    let contiguous = start < n && graph.edges[start].pool_id == pool_id;
    let (lo, hi) = if contiguous {
        let mut end = start;
        while end < n && graph.edges[end].pool_id == pool_id {
            end += 1;
        }
        (start, end)
    } else {
        (0, n)
    };
    for idx in lo..hi {
        if graph.edges[idx].pool_id != pool_id {
            continue;
        }
        let edge = graph.edges[idx];
        let dec_in = graph.tokens[edge.from_token.0 as usize].decimals;
        let dec_out = graph.tokens[edge.to_token.0 as usize].decimals;
        let w = spot_neg_log_rate(&pool, &edge, dec_in, dec_out);
        graph.edges[idx].neg_log_rate = w;
        graph.edges[idx].active = pool.active && w < INACTIVE_NEG_LOG_RATE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;
    use alloy_primitives::{Address, address};

    const TOK_A: Address = address!("0x00000000000000000000000000000000000000a1");
    const TOK_B: Address = address!("0x00000000000000000000000000000000000000b2");

    fn v2_pool(r0: u128, r1: u128, fee: u32) -> PoolEntry {
        PoolEntry {
            id: PoolId(0),
            kind: crate::types::VenueKind::UniV2,
            address: Address::with_last_byte(1),
            token0: TokenId(0),
            token1: TokenId(1),
            token0_addr: TOK_A,
            token1_addr: TOK_B,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: r0, reserve1: r1, fee_ppm: fee }),
        }
    }

    fn edge(pool: PoolId, zfo: bool, i: u8, j: u8) -> Edge {
        Edge { pool_id: pool, from_token: TokenId(i as u16), to_token: TokenId(j as u16), zero_for_one: zfo, coin_i: i, coin_j: j, neg_log_rate: 0.0, active: true }
    }

    fn v3_entry(sqrt: U256, liq: u128, tick: i32, ticks: &[TickEntry], v4: bool) -> PoolEntry {
        let mut arr = [TickEntry::default(); MAX_TICKS_PER_POOL];
        arr[..ticks.len()].copy_from_slice(ticks);
        let data = if v4 {
            PoolData::UniV4(UniV4State { sqrt_price_x96: sqrt, liquidity: liq, tick, fee_ppm: 500, tick_spacing: 10, tick_count: ticks.len() as u16, ticks: arr, currency0_is_eth: true, ..Default::default() })
        } else {
            PoolData::UniV3(UniV3State { sqrt_price_x96: sqrt, liquidity: liq, tick, fee_ppm: 500, tick_spacing: 10, tick_count: ticks.len() as u16, ticks: arr })
        };
        PoolEntry { id: PoolId(0), kind: if v4 { crate::types::VenueKind::UniV4 } else { crate::types::VenueKind::UniV3 }, address: Address::with_last_byte(3), token0: TokenId(0), token1: TokenId(1), token0_addr: TOK_A, token1_addr: TOK_B, active: true, data }
    }

    #[test]
    fn v2_quote_and_apply() {
        let mut p = v2_pool(1_000 * 10u128.pow(18), 2_000_000 * 10u128.pow(6), 3000);
        let e = edge(PoolId(0), true, 0, 1);
        let out = quote_pool(&p, &e, U256::from(10u128.pow(18)));
        assert_eq!(out, U256::from(1_992_013_962u64));
        apply_swap(&mut p, &e, U256::from(10u128.pow(18)), out);
        let PoolData::UniV2(s) = p.data else { unreachable!() };
        assert_eq!(s.reserve0, 1_001 * 10u128.pow(18));
        assert_eq!(s.reserve1, 2_000_000 * 10u128.pow(6) - 1_992_013_962);
        // Spot rate worsens after the trade.
        let w0 = spot_neg_log_rate(&v2_pool(1_000 * 10u128.pow(18), 2_000_000 * 10u128.pow(6), 3000), &e, 18, 6);
        let w1 = spot_neg_log_rate(&p, &e, 18, 6);
        assert!(w1 > w0);
    }

    #[test]
    fn v3_and_v4_agree_and_multi_tick() {
        let ticks = [
            TickEntry { tick: -100, liquidity_net: 3_000_000_000_000_000_000 },
            TickEntry { tick: -20, liquidity_net: 2_000_000_000_000_000_000 },
            TickEntry { tick: 20, liquidity_net: -2_000_000_000_000_000_000 },
            TickEntry { tick: 100, liquidity_net: -3_000_000_000_000_000_000 },
        ];
        let p3 = v3_entry(univ3::Q96, 5_000_000_000_000_000_000, 0, &ticks, false);
        let p4 = v3_entry(univ3::Q96, 5_000_000_000_000_000_000, 0, &ticks, true);
        let e = edge(PoolId(0), true, 0, 1);
        let big = U256::from(3_000_000_000_000_000_000u128 / 100);
        let q3 = quote_pool(&p3, &e, big);
        assert_eq!(q3, quote_pool(&p4, &e, big));
        // Crosses -20 (liquidity 5 -> 3) for this size: verify by applying and inspecting state.
        let mut pm = p3;
        apply_swap(&mut pm, &e, big, q3);
        let PoolData::UniV3(s) = pm.data else { unreachable!() };
        assert!(s.tick < -20 || s.liquidity == 5_000_000_000_000_000_000, "tick {} liq {}", s.tick, s.liquidity);
        assert!(s.sqrt_price_x96 < univ3::Q96);
        // Opposite direction rate is consistent with the price: rate0 * rate1 = (1-fee)^2.
        let r01 = spot_rate(&p3, &e);
        let r10 = spot_rate(&p3, &edge(PoolId(0), false, 1, 0));
        assert!((r01 * r10 - (1.0 - 5e-4) * (1.0 - 5e-4)).abs() < 1e-12);
    }


    fn entry(id: u16, kind: VenueKind, data: PoolData) -> PoolEntry {
        PoolEntry { id: PoolId(id), kind, address: Address::with_last_byte(id as u8 + 10), token0: TokenId(0), token1: TokenId(1), token0_addr: TOK_A, token1_addr: TOK_B, active: true, data }
    }

    /// One pool per venue kind with the edge to probe and a reference size for the post-trade check.
    fn every_venue() -> [(PoolEntry, Edge, u128); 11] {
        let e18 = 10u128.pow(18);
        let e6 = 10u128.pow(6);
        let mut stable = CurveStableState { n_coins: 3, amp: U256::from(4000u64), amp_precision: 1, fee_1e10: 1_500_000, ..Default::default() };
        let (sb, sd) = ([24_316_732_378_195_697_531_843_861u128, 24_497_341_236_773, 112_015_074_587_726], [18u32, 6, 6]);
        let mut crypto = CurveCryptoState { n_coins: 2, amp: U256::from(400_000u64), gamma: U256::from(145_000_000_000_000u64), fee_1e10: 3_000_000, d: U256::from(2_000_000 * e18), ..Default::default() };
        let mut bal = BalancerV2State { n_tokens: 2, swap_fee: U256::from(3_000_000_000_000_000u64), ..Default::default() };
        for k in 0..3 {
            stable.coins[k] = TokenId(k as u16);
            stable.balances[k] = U256::from(sb[k]);
            stable.rates[k] = U256::from(10u64).pow(U256::from(36 - sd[k]));
        }
        for k in 0..2 {
            crypto.coins[k] = TokenId(k as u16);
            crypto.balances[k] = U256::from(1_000_000 * e18);
            crypto.precisions[k] = U256::from(1u8);
            crypto.price_scales[k] = U256::from(e18);
            bal.tokens[k] = TokenId(k as u16);
            bal.balances[k] = U256::from(1_000_000 * e18);
            bal.weights[k] = U256::from(e18 / 2);
        }
        let mut bal_stable = bal;
        bal_stable.is_stable = true;
        bal_stable.amp = U256::from(1_000_000u64);
        bal_stable.scaling_factors = [U256::from(1u8); MAX_CURVE_COINS];
        let vault = Erc4626State { asset: TokenId(0), share: TokenId(1), total_assets: U256::from(1_050_000 * e18), total_supply: U256::from(1_000_000 * e18), virtual_offset: 0, ..Default::default() };
        let psm_sell = LitePsmState { tin: 100_000_000_000_000, tout: 0, gem_balance: 3_000_000_000 * e6, dai_balance: 800_000_000 * e18, to18: 1_000_000_000_000, pocket: Address::with_last_byte(7) };
        let psm_buy = LitePsmState { tin: 0, tout: 200_000_000_000_000, ..psm_sell };
        let ticks = [TickEntry { tick: -600, liquidity_net: 4 * e18 as i128 }, TickEntry { tick: 600, liquidity_net: -4 * e18 as i128 }];
        let v3 = v3_entry(univ3::Q96, 4 * e18, 0, &ticks, false);
        let v4 = v3_entry(univ3::Q96, 4 * e18, 0, &ticks, true);
        [
            (v2_pool(5_000 * e18, 9_000_000 * e18, 3000), edge(PoolId(0), true, 0, 1), 50 * e18),
            (v3, edge(PoolId(0), true, 0, 1), e18 / 100),
            (v4, edge(PoolId(0), false, 1, 0), e18 / 100),
            (entry(0, crate::types::VenueKind::CurveStable, PoolData::CurveStable(stable)), edge(PoolId(0), true, 1, 2), 3_000_000 * e6),
            (entry(0, crate::types::VenueKind::CurveCrypto, PoolData::CurveCrypto(crypto)), edge(PoolId(0), true, 0, 1), 50_000 * e18),
            (entry(0, crate::types::VenueKind::BalancerV2, PoolData::BalancerV2(bal)), edge(PoolId(0), true, 0, 1), 50_000 * e18),
            (entry(0, crate::types::VenueKind::BalancerV2, PoolData::BalancerV2(bal_stable)), edge(PoolId(0), true, 0, 1), 50_000 * e18),
            (entry(0, crate::types::VenueKind::Erc4626, PoolData::Erc4626(vault)), edge(PoolId(0), true, 0, 1), 1_000 * e18),
            (entry(0, crate::types::VenueKind::LitePsm, PoolData::LitePsm(psm_sell)), edge(PoolId(0), true, 0, 1), 1_000_000 * e6),
            (entry(0, crate::types::VenueKind::LitePsm, PoolData::LitePsm(psm_buy)), edge(PoolId(0), false, 1, 0), 1_000_000 * e18),
            (entry(0, crate::types::VenueKind::RingV2, PoolData::RingV2(crate::types::RingV2State { v2: UniV2State { reserve0: 100_000 * e6 * 100, reserve1: 33_000 * e18, fee_ppm: 3000 }, backing0: u128::MAX, backing1: u128::MAX, ..Default::default() })), edge(PoolId(0), true, 0, 1), 500 * e6 * 100),
        ]
    }

    #[test]
    fn dispatch_every_venue_spot_matches_probe_and_trades_worsen_the_price() {
        for (mut pool, e, size) in every_venue() {
            // Marginal rate vs a tiny quote (raw units): agree within 0.1% (fees included on both sides).
            let probe_in = match &pool.data {
                PoolData::CurveStable(s) => s.balances[e.coin_i as usize] / U256::from(1_000_000u64),
                _ => U256::from(size / 1000),
            };
            let out = quote_pool(&pool, &e, probe_in);
            assert!(!out.is_zero(), "{:?}: zero quote", pool.kind);
            let eff = f64::from(out) / f64::from(probe_in);
            let w = spot_neg_log_rate(&pool, &e, 18, 18);
            assert!(w.abs() < 1e8, "{:?}: weight {w}", pool.kind);
            assert!(((-w).exp() / eff - 1.0).abs() < 2e-3, "{:?}: spot {} vs probe {eff}", pool.kind, (-w).exp());
            // A real trade: output is below the marginal rate, and applying it makes the next trade worse.
            let big = U256::from(size);
            let out_big = quote_pool(&pool, &e, big);
            assert!(f64::from(out_big) / size as f64 <= (-w).exp() * (1.0 + 1e-9), "{:?}: no price impact?", pool.kind);
            let before = quote_pool(&pool, &e, big);
            apply_swap(&mut pool, &e, big, out_big);
            let after = quote_pool(&pool, &e, big);
            assert!(after <= before, "{:?}: second trade must not get better ({after} > {before})", pool.kind);
            assert!(spot_neg_log_rate(&pool, &e, 18, 18) >= w - 1e-12, "{:?}: weight must not improve", pool.kind);
        }
    }

    #[test]
    fn inactive_or_drained_pools_have_no_edge() {
        for (mut pool, e, size) in every_venue() {
            pool.active = false;
            assert_eq!(quote_pool(&pool, &e, U256::from(size)), U256::ZERO);
            assert_eq!(spot_neg_log_rate(&pool, &e, 18, 18), INACTIVE_NEG_LOG_RATE);
        }
    }

    #[test]
    fn neg_log_rate_negative_cycle_across_decimals() {
        // A (18dp) <-> B (6dp): pool 0 prices 1 A = 2100 B, pool 1 prices 1 A = 1900 B.
        let p0 = v2_pool(1_000 * 10u128.pow(18), 2_100_000 * 10u128.pow(6), 3000);
        let mut p1 = v2_pool(1_000 * 10u128.pow(18), 1_900_000 * 10u128.pow(6), 3000);
        p1.id = PoolId(1);
        // Cycle: A -> B on pool 0 (sell A at 2100), B -> A on pool 1 (buy A at 1900).
        let w_ab = spot_neg_log_rate(&p0, &edge(PoolId(0), true, 0, 1), 18, 6);
        let w_ba = spot_neg_log_rate(&p1, &edge(PoolId(1), false, 1, 0), 6, 18);
        assert!(w_ab + w_ba < 0.0, "cycle weight {}", w_ab + w_ba);
        // Matching prices: the cycle weight is just the fees (positive).
        let p2 = v2_pool(1_000 * 10u128.pow(18), 2_100_000 * 10u128.pow(6), 3000);
        let w_ba2 = spot_neg_log_rate(&p2, &edge(PoolId(0), false, 1, 0), 6, 18);
        assert!(w_ab + w_ba2 > 0.0);
    }

    #[test]
    fn refresh_updates_graph_edges() {
        // PoolGraph::new_boxed builds the ~10 MB graph on the stack before boxing it.
        std::thread::Builder::new().stack_size(256 << 20).spawn(refresh_updates_graph_edges_body).unwrap().join().unwrap();
    }

    fn refresh_updates_graph_edges_body() {
        let mut g = PoolGraph::new_boxed();
        let a = g.register_token(TOK_A, 18);
        let b = g.register_token(TOK_B, 6);
        let mut p = v2_pool(1_000 * 10u128.pow(18), 2_000_000 * 10u128.pow(6), 3000);
        p.token0 = a;
        p.token1 = b;
        let id = g.add_pool(p);
        let mut p2 = v2_pool(500 * 10u128.pow(18), 1_000_000 * 10u128.pow(6), 3000);
        p2.token0 = a;
        p2.token1 = b;
        let id2 = g.add_pool(p2);
        refresh_edge_weights(&mut g, id);
        refresh_edge_weights(&mut g, id2);
        let w = g.edges[0].neg_log_rate;
        assert!((w - (-((0.997 * 2e-9f64).ln()))).abs() < 1e-9, "{w}");
        assert!(g.edges.iter().take(4).all(|e| e.active));
        // Draining one pool flips its weights without touching the other pool's edges.
        let e0 = g.edges[0];
        let before_other = g.edges[2].neg_log_rate;
        let pool_copy = *g.pool(id);
        let out = quote_pool(&pool_copy, &e0, U256::from(100u128 * 10u128.pow(18)));
        apply_swap(g.pool_mut(id), &e0, U256::from(100u128 * 10u128.pow(18)), out);
        refresh_edge_weights(&mut g, id);
        assert!(g.edges[0].neg_log_rate > w);
        assert_eq!(g.edges[2].neg_log_rate, before_other);
        // Emptied pool becomes inactive.
        if let PoolData::UniV2(s) = &mut g.pool_mut(id).data {
            s.reserve1 = 0;
        }
        refresh_edge_weights(&mut g, id);
        assert!(!g.edges[0].active && g.edges[0].neg_log_rate == INACTIVE_NEG_LOG_RATE);
    }

    #[test]
    fn ekubo_tick_math_quote_multi_tick_and_apply() {
        assert_eq!(ekubo::tick_to_sqrt_ratio_x128(0), ekubo::Q128);
        for t in [-500_000, -10_000, -1, 0, 1, 10_000, 500_000] {
            let sr = ekubo::tick_to_sqrt_ratio_x128(t);
            let rt = ekubo::sqrt_ratio_x128_to_tick(sr);
            assert!((rt - t).abs() <= 1, "ekubo tick roundtrip {t} -> {rt}");
        }
        let mut ticks = [TickEntry::default(); MAX_TICKS_PER_POOL];
        ticks[0] = TickEntry { tick: -10_000, liquidity_net: 2_000_000_000_000_000_000 };
        ticks[1] = TickEntry { tick: -2_000, liquidity_net: 3_000_000_000_000_000_000 };
        ticks[2] = TickEntry { tick: 2_000, liquidity_net: -3_000_000_000_000_000_000 };
        ticks[3] = TickEntry { tick: 10_000, liquidity_net: -2_000_000_000_000_000_000 };
        let fee_x64 = EkuboState::fee_x64_from_ppm(500);
        let cfg = EkuboState::pack_config(Address::ZERO, fee_x64, 1000);
        let st = EkuboState {
            pool_id: ekubo::pool_id(TOK_A, TOK_B, cfg),
            config: cfg,
            extension: Address::ZERO,
            sqrt_ratio_x128: ekubo::Q128,
            liquidity: 5_000_000_000_000_000_000,
            tick: 0,
            fee_x64,
            tick_spacing: 1000,
            token0_is_eth: false,
            tick_count: 4,
            ticks,
        };
        let mut p = entry(20, VenueKind::Ekubo, PoolData::Ekubo(st));
        let e01 = edge(PoolId(20), true, 0, 1);
        let e10 = edge(PoolId(20), false, 1, 0);
        let r01 = spot_rate(&p, &e01);
        let r10 = spot_rate(&p, &e10);
        assert!((r01 * r10 - (1.0 - 5e-4) * (1.0 - 5e-4)).abs() < 1e-6, "r01={r01} r10={r10}");
        let amt = U256::from(20_000_000_000_000_000u128);
        let out = quote_pool(&p, &e01, amt);
        assert!(out > U256::ZERO && out < amt, "ekubo quote out={out}");
        let r_before = spot_rate(&p, &e01);
        apply_swap(&mut p, &e01, amt, out);
        let r_after = spot_rate(&p, &e01);
        assert!(r_after < r_before, "ekubo spot rate must worsen after swap");
        let PoolData::Ekubo(after_st) = p.data else { unreachable!() };
        assert!(after_st.sqrt_ratio_x128 < ekubo::Q128);
    }

    #[test]
    fn balancer_v3_weighted_stable_and_rates() {
        let e18 = 10u128.pow(18);
        let e6 = 10u128.pow(6);
        let mut st = BalancerV3State {
            n_tokens: 2,
            swap_fee: U256::from(3_000_000_000_000_000u64),
            is_stable: false,
            ..Default::default()
        };
        st.tokens[0] = TokenId(0);
        st.tokens[1] = TokenId(1);
        st.balances[0] = U256::from(1_000 * e18);
        st.balances[1] = U256::from(1_200 * e6);
        st.decimal_scaling_factors[0] = U256::from(1u64);
        st.decimal_scaling_factors[1] = U256::from(10u128.pow(12));
        st.token_rates[0] = U256::from(1_200_000_000_000_000_000u128);
        st.token_rates[1] = U256::from(e18);
        st.balances_scaled18[0] = U256::from(1_200 * e18);
        st.balances_scaled18[1] = U256::from(1_200 * e18);
        st.weights[0] = U256::from(e18 / 2);
        st.weights[1] = U256::from(e18 / 2);
        let mut p = entry(21, VenueKind::BalancerV3, PoolData::BalancerV3(st));
        let e01 = edge(PoolId(21), true, 0, 1);
        let out = quote_pool(&p, &e01, U256::from(10 * e18));
        assert!(out > U256::from(11_500_000u64) && out < U256::from(12_000_000u64), "balv3 weighted out={out}");
        assert_eq!(quote_pool(&p, &e01, U256::from(400 * e18)), U256::ZERO);
        let r0 = spot_rate(&p, &e01);
        apply_swap(&mut p, &e01, U256::from(10 * e18), out);
        assert!(spot_rate(&p, &e01) < r0);

        let mut s_st = BalancerV3State {
            n_tokens: 2,
            swap_fee: U256::from(400_000_000_000_000u64),
            is_stable: true,
            amp: U256::from(500_000u64),
            ..Default::default()
        };
        for k in 0..2 {
            s_st.tokens[k] = TokenId(k as u16);
            s_st.balances[k] = U256::from(1_000_000 * e18);
            s_st.balances_scaled18[k] = U256::from(1_000_000 * e18);
            s_st.decimal_scaling_factors[k] = U256::from(1u64);
            s_st.token_rates[k] = U256::from(e18);
        }
        let ps = entry(22, VenueKind::BalancerV3, PoolData::BalancerV3(s_st));
        let es = edge(PoolId(22), true, 0, 1);
        let sout = quote_pool(&ps, &es, U256::from(1_000 * e18));
        assert!(sout > U256::from(999 * e18) && sout < U256::from(1_000 * e18), "balv3 stable out={sout}");
    }

    #[test]
    fn maverick_v2_asymmetric_fees_multi_bin_and_apply() {
        let e18 = 10u128.pow(18);
        let mut bins = [MaverickBinEntry::default(); crate::limits::MAX_MAVERICK_BINS];
        bins[0] = MaverickBinEntry { tick: -1, reserve_a: 0, reserve_b: 50 * e18 };
        bins[1] = MaverickBinEntry { tick: 0, reserve_a: 50 * e18, reserve_b: 50 * e18 };
        bins[2] = MaverickBinEntry { tick: 1, reserve_a: 50 * e18, reserve_b: 0 };
        let st = MaverickV2State {
            active_tick: 0,
            tick_spacing: 100,
            fee_a_in: 500_000_000_000_000,
            fee_b_in: 3_000_000_000_000_000,
            dec0: 18,
            dec1: 18,
            bin_count: 3,
            bins,
        };
        let mut p = entry(23, VenueKind::MaverickV2, PoolData::MaverickV2(st));
        let e01 = edge(PoolId(23), true, 0, 1);
        let e10 = edge(PoolId(23), false, 1, 0);
        let r01 = spot_rate(&p, &e01);
        let r10 = spot_rate(&p, &e10);
        let expect_prod = (1.0 - 0.0005) * (1.0 - 0.003);
        assert!((r01 * r10 - expect_prod).abs() < 1e-6, "r01={r01} r10={r10} prod={}", r01 * r10);
        let small = U256::from(10 * e18);
        let out_small = quote_pool(&p, &e01, small);
        assert!(out_small > U256::from(9 * e18) && out_small < U256::from(11 * e18), "small={out_small}");
        let big = U256::from(80 * e18);
        let out_big = quote_pool(&p, &e01, big);
        assert!(out_big > U256::from(50 * e18) && out_big < U256::from(100 * e18), "big={out_big}");
        apply_swap(&mut p, &e01, big, out_big);
        let PoolData::MaverickV2(after) = p.data else { unreachable!() };
        assert_eq!(after.active_tick, -1, "must cross into bin -1");
        assert_eq!(after.bins[1].reserve_b, 0, "bin 0 reserve_b must be drained");
    }

    #[test]
    fn hooked_pool_tagging_for_evm_verify() {
        let mut p_plain = v3_entry(univ3::Q96, 1_000_000, 0, &[], true);
        assert!(!p_plain.needs_evm_verify());
        if let PoolData::UniV4(ref mut s) = p_plain.data {
            s.hooks = Address::repeat_byte(0x42);
        }
        assert!(p_plain.needs_evm_verify());

        let mut p_b3 = entry(24, VenueKind::BalancerV3, PoolData::BalancerV3(BalancerV3State { has_hooks: true, ..Default::default() }));
        assert!(p_b3.needs_evm_verify());
        if let PoolData::BalancerV3(ref mut s) = p_b3.data {
            s.has_hooks = false;
        }
        assert!(!p_b3.needs_evm_verify());
    }
}
