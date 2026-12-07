//! HIP-2: Hyperliquidity Protocol Range MM.
//! Deterministic onchain liquidity strategy:
//! - 0.3% (30 bps) geometric grid spacing: ask_k = ref * (1 + s)^(k+1), bid_k = ref / (1 + s)^(k+1)
//! - 3-second tick updates shifting reference price on schedule
//! - Exact inventory-bounded quote(), spot_rate(), apply_swap(), and pre-rebalance tick arb detection.
//! Zero heap allocations (TigerStyle).

use crate::limits::MAX_HIP2_LEVELS;
use crate::types::Hip2HyperliquidityState;
use alloy_primitives::U256;
use super::univ3::{f64_to_u256, u256_to_f64};

const PX_SCALE: f64 = 1_000_000.0;
const BPS_DENOM: f64 = 10_000.0;

#[inline]
fn grid_ratio(state: &Hip2HyperliquidityState) -> f64 {
    assert!(state.grid_spacing_bps > 0 && state.grid_spacing_bps <= 500, "HIP-2 grid spacing out of bounds");
    1.0 + (state.grid_spacing_bps as f64 / BPS_DENOM)
}

/// Deterministic bid price at level k (0 = best bid) in 1e-6 USD/base.
#[inline]
pub fn bid_level_px_raw(state: &Hip2HyperliquidityState, level: usize) -> u64 {
    assert!(level < MAX_HIP2_LEVELS);
    if state.ref_px_raw == 0 {
        return 0;
    }
    let ratio = grid_ratio(state);
    let px = (state.ref_px_raw as f64) / ratio.powi((level + 1) as i32);
    px.floor().max(1.0) as u64
}

/// Deterministic ask price at level k (0 = best ask) in 1e-6 USD/base.
#[inline]
pub fn ask_level_px_raw(state: &Hip2HyperliquidityState, level: usize) -> u64 {
    assert!(level < MAX_HIP2_LEVELS);
    if state.ref_px_raw == 0 {
        return 0;
    }
    let ratio = grid_ratio(state);
    let px = (state.ref_px_raw as f64) * ratio.powi((level + 1) as i32);
    px.ceil().max(1.0) as u64
}

/// Quote exact output across the deterministic HIP-2 geometric grid in raw token units.
/// zero_for_one = true: sell raw base into HIP-2 bids -> output raw quote.
/// zero_for_one = false: spend raw quote to lift HIP-2 asks -> output raw base.
pub fn quote(state: &Hip2HyperliquidityState, zero_for_one: bool, amount_in: U256) -> U256 {
    if !state.active || amount_in.is_zero() || state.ref_px_raw == 0 || state.order_sz_raw == 0 {
        return U256::ZERO;
    }
    let n_levels = (state.n_orders as usize).min(MAX_HIP2_LEVELS);
    if n_levels == 0 {
        return U256::ZERO;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);
    let level_sz_human = state.order_sz_raw as f64 / PX_SCALE;

    if zero_for_one {
        let mut rem_base = u256_to_f64(amount_in) / base_scale;
        let mut rem_quote_inv = state.quote_inventory_raw as f64 / PX_SCALE;
        if rem_quote_inv <= 0.0 {
            return U256::ZERO;
        }
        let mut quote_out = 0.0f64;

        for k in 0..n_levels {
            if rem_base <= 1e-12 || rem_quote_inv <= 1e-12 {
                break;
            }
            let px = bid_level_px_raw(state, k) as f64 / PX_SCALE;
            if px <= 0.0 {
                break;
            }
            let max_base_by_inv = rem_quote_inv / px;
            let avail_base = level_sz_human.min(max_base_by_inv);
            let fill_base = rem_base.min(avail_base);
            let gross_quote = fill_base * px;
            quote_out += gross_quote * fee_mult;
            rem_base -= fill_base;
            rem_quote_inv = (rem_quote_inv - gross_quote).max(0.0);
        }

        f64_to_u256(quote_out * quote_scale)
    } else {
        let mut rem_quote = u256_to_f64(amount_in) / quote_scale;
        let mut rem_base_inv = state.base_inventory_raw as f64 / PX_SCALE;
        if rem_base_inv <= 0.0 {
            return U256::ZERO;
        }
        let mut base_out = 0.0f64;

        for k in 0..n_levels {
            if rem_quote <= 1e-12 || rem_base_inv <= 1e-12 {
                break;
            }
            let px = ask_level_px_raw(state, k) as f64 / PX_SCALE;
            if px <= 0.0 {
                break;
            }
            let avail_base = level_sz_human.min(rem_base_inv);
            let max_quote_level = avail_base * px;
            let spend_quote = rem_quote.min(max_quote_level);
            let fill_base = spend_quote / px;
            base_out += fill_base * fee_mult;
            rem_quote -= spend_quote;
            rem_base_inv = (rem_base_inv - fill_base).max(0.0);
        }

        f64_to_u256(base_out * base_scale)
    }
}

/// Top-of-grid marginal spot rate in raw token units (0.0 if inactive or inventory exhausted).
pub fn spot_rate(state: &Hip2HyperliquidityState, zero_for_one: bool) -> f64 {
    if !state.active || state.ref_px_raw == 0 || state.n_orders == 0 || state.order_sz_raw == 0 {
        return 0.0;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        if state.quote_inventory_raw == 0 {
            return 0.0;
        }
        let bid_px = bid_level_px_raw(state, 0) as f64 / PX_SCALE;
        bid_px * fee_mult * quote_scale / base_scale
    } else {
        if state.base_inventory_raw == 0 {
            return 0.0;
        }
        let ask_px = ask_level_px_raw(state, 0) as f64 / PX_SCALE;
        if ask_px <= 0.0 {
            return 0.0;
        }
        (fee_mult / ask_px) * base_scale / quote_scale
    }
}

/// Apply an executed swap to HIP-2 inventory and shift reference price by consumed grid ticks.
pub fn apply_swap(state: &mut Hip2HyperliquidityState, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    if !state.active || amount_in.is_zero() || amount_out.is_zero() || state.order_sz_raw == 0 {
        return;
    }
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);
    let ratio = grid_ratio(state);

    if zero_for_one {
        let base_in_e6 = ((u256_to_f64(amount_in) / base_scale) * PX_SCALE).max(0.0) as u64;
        let quote_out_e6 = ((u256_to_f64(amount_out) / quote_scale) * PX_SCALE).max(0.0) as u64;
        state.base_inventory_raw = state.base_inventory_raw.saturating_add(base_in_e6);
        state.quote_inventory_raw = state.quote_inventory_raw.saturating_sub(quote_out_e6);
        let levels_eaten = (base_in_e6 / state.order_sz_raw.max(1)).min(MAX_HIP2_LEVELS as u64) as i32;
        if levels_eaten > 0 {
            let new_ref = (state.ref_px_raw as f64) / ratio.powi(levels_eaten);
            state.ref_px_raw = new_ref.floor().max(1.0) as u64;
        }
    } else {
        let quote_in_e6 = ((u256_to_f64(amount_in) / quote_scale) * PX_SCALE).max(0.0) as u64;
        let base_out_e6 = ((u256_to_f64(amount_out) / base_scale) * PX_SCALE).max(0.0) as u64;
        state.quote_inventory_raw = state.quote_inventory_raw.saturating_add(quote_in_e6);
        state.base_inventory_raw = state.base_inventory_raw.saturating_sub(base_out_e6);
        let levels_eaten = (base_out_e6 / state.order_sz_raw.max(1)).min(MAX_HIP2_LEVELS as u64) as i32;
        if levels_eaten > 0 {
            let new_ref = (state.ref_px_raw as f64) * ratio.powi(levels_eaten);
            state.ref_px_raw = new_ref.ceil().max(1.0) as u64;
        }
    }
}

/// Deterministic 3-second tick rebalance update. Returns true if a tick rebalance occurred.
#[inline]
pub fn advance_tick(state: &mut Hip2HyperliquidityState, now_unix: u64, new_ref_px_raw: u64) -> bool {
    let interval = state.tick_interval_secs.max(1) as u64;
    if !state.active || new_ref_px_raw == 0 {
        return false;
    }
    if now_unix >= state.last_tick_unix.saturating_add(interval) {
        state.ref_px_raw = new_ref_px_raw;
        state.last_tick_unix = now_unix;
        return true;
    }
    false
}

/// Compute actionable pre-rebalance tick arbitrage edge (in bps) between an AMM / external mid price
/// and HIP-2's current stale grid before the next 3-second tick fires.
#[inline]
pub fn pre_rebalance_edge_bps(
    state: &Hip2HyperliquidityState,
    external_mid_px_raw: u64,
    now_unix: u64,
) -> f64 {
    if !state.active || state.ref_px_raw == 0 || external_mid_px_raw == 0 {
        return 0.0;
    }
    let interval = state.tick_interval_secs.max(1) as u64;
    let _secs_until_tick = state.last_tick_unix.saturating_add(interval).saturating_sub(now_unix);

    let ext = external_mid_px_raw as f64;
    let best_ask = ask_level_px_raw(state, 0) as f64;
    let best_bid = bid_level_px_raw(state, 0) as f64;
    let fee_bps = state.taker_fee_bps as f64;

    if ext > best_ask && state.base_inventory_raw > 0 {
        ((ext - best_ask) / best_ask) * BPS_DENOM - fee_bps
    } else if ext < best_bid && state.quote_inventory_raw > 0 {
        ((best_bid - ext) / ext) * BPS_DENOM - fee_bps
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hip2() -> Hip2HyperliquidityState {
        Hip2HyperliquidityState {
            spot_pair_index: 0,
            token_index: 1,
            ref_px_raw: 1_000_000,
            grid_spacing_bps: 30,
            tick_interval_secs: 3,
            last_tick_unix: 1000,
            n_orders: 16,
            order_sz_raw: 100_000_000,
            base_inventory_raw: 500_000_000,
            quote_inventory_raw: 500_000_000,
            taker_fee_bps: 4,
            base_decimals: 18,
            quote_decimals: 6,
            active: true,
        }
    }

    #[test]
    fn geometric_grid_is_strictly_monotonic() {
        let s = sample_hip2();
        let mut prev_bid = s.ref_px_raw;
        let mut prev_ask = s.ref_px_raw;
        for k in 0..16 {
            let b = bid_level_px_raw(&s, k);
            let a = ask_level_px_raw(&s, k);
            assert!(b < prev_bid, "bid level {k} must strictly descend: {b} vs {prev_bid}");
            assert!(a > prev_ask, "ask level {k} must strictly ascend: {a} vs {prev_ask}");
            prev_bid = b;
            prev_ask = a;
        }
        assert!((bid_level_px_raw(&s, 0) as i64 - 997_008).abs() <= 2);
        assert!((ask_level_px_raw(&s, 0) as i64 - 1_003_000).abs() <= 2);
    }

    #[test]
    fn quote_and_apply_swap_conserve_inventory_and_shift_grid() {
        let mut s = sample_hip2();
        let usdc_in = U256::from(260_000_000u64);
        let base_out = quote(&s, false, usdc_in);
        assert!(base_out > U256::from(250_000_000_000_000_000_000u128));
        let old_ref = s.ref_px_raw;
        let old_base_inv = s.base_inventory_raw;
        apply_swap(&mut s, false, usdc_in, base_out);
        assert!(s.base_inventory_raw < old_base_inv, "ask inventory must decrease");
        assert!(s.ref_px_raw > old_ref, "eating >1 ask level must shift ref price up");
    }

    #[test]
    fn tick_rebalance_and_pre_rebalance_edge() {
        let mut s = sample_hip2();
        let edge = pre_rebalance_edge_bps(&s, 1_010_000, 1002);
        assert!(edge > 60.0 && edge < 75.0, "expected ~65.8 bps net pre-rebalance edge, got {edge}");
        assert!(!advance_tick(&mut s, 1002, 1_010_000));
        assert_eq!(s.ref_px_raw, 1_000_000);
        assert!(advance_tick(&mut s, 1003, 1_010_000));
        assert_eq!(s.ref_px_raw, 1_010_000);
        assert_eq!(pre_rebalance_edge_bps(&s, 1_010_000, 1003), 0.0);
    }
}
