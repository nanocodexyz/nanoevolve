//! HyperCore Perp L2 orderbook walking + mark/oracle basis + funding-adjusted edge + taker fee.
//! Decimal-aware: works in exact raw token units (matching UniV2/UniV3/Algebra raw units).

use crate::limits::MAX_BOOK_LEVELS;
use crate::types::HyperCorePerpState;
use alloy_primitives::U256;
use super::univ3::{f64_to_u256, u256_to_f64};

const PX_SCALE: f64 = 1_000_000.0;
const BPS_DENOM: f64 = 10_000.0;

/// Walk the perp L2 book in EXACT RAW TOKEN UNITS.
/// zero_for_one = true: sell raw base -> output raw quote (hit bids).
/// zero_for_one = false: spend raw quote -> output raw base (lift asks).
pub fn quote(state: &HyperCorePerpState, zero_for_one: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() { return U256::ZERO; }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        // Sell raw base -> output raw quote: walk bids
        let base_human = u256_to_f64(amount_in) / base_scale;
        let count = (state.bid_count as usize).min(MAX_BOOK_LEVELS);
        let mut remaining = base_human;
        let mut quote_human = 0.0f64;

        for i in 0..count {
            if remaining <= 0.0 { break; }
            let lvl = &state.bids[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || sz <= 0.0 { continue; }

            let fill = if remaining < sz { remaining } else { sz };
            quote_human += fill * px * fee_mult;
            remaining -= fill;
        }

        f64_to_u256(quote_human * quote_scale)
    } else {
        // Spend raw quote -> output raw base: walk asks
        let quote_rem_init = u256_to_f64(amount_in) / quote_scale;
        let count = (state.ask_count as usize).min(MAX_BOOK_LEVELS);
        let mut quote_rem = quote_rem_init;
        let mut base_human = 0.0f64;

        for i in 0..count {
            if quote_rem <= 0.0 { break; }
            let lvl = &state.asks[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || sz <= 0.0 { continue; }

            let max_quote_at_level = sz * px;
            let spend = if quote_rem < max_quote_at_level { quote_rem } else { max_quote_at_level };
            base_human += (spend / px) * fee_mult;
            quote_rem -= spend;
        }

        f64_to_u256(base_human * base_scale)
    }
}

/// Mark-oracle basis in bps. Positive means mark > oracle (longs pay funding).
pub fn basis_bps(state: &HyperCorePerpState) -> f64 {
    if state.oracle_px_raw == 0 { return 0.0; }
    let mark = state.mark_px_raw as f64;
    let oracle = state.oracle_px_raw as f64;
    (mark - oracle) / oracle * BPS_DENOM
}

/// Funding-adjusted effective edge: the spread between EVM spot and perp,
/// adjusted for 1-block funding accrual.
pub fn funding_adjusted_edge(evm_spot_px: f64, perp_state: &HyperCorePerpState) -> f64 {
    if perp_state.mark_px_raw == 0 { return 0.0; }
    let mark = perp_state.mark_px_raw as f64 / PX_SCALE;
    let funding_1block = perp_state.funding_rate_bps as f64 / BPS_DENOM;
    let raw_edge = (mark - evm_spot_px) / evm_spot_px;
    let taker_fee = perp_state.taker_fee_bps as f64 / BPS_DENOM;
    raw_edge - funding_1block.abs() - taker_fee
}

pub fn spot_rate(state: &HyperCorePerpState, zero_for_one: bool) -> f64 {
    let fee = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        let bid_px = if state.bid_count > 0 {
            state.bids[0].px_raw as f64 / PX_SCALE
        } else if state.mark_px_raw > 0 {
            state.mark_px_raw as f64 / PX_SCALE
        } else {
            return 0.0;
        };
        bid_px * fee * quote_scale / base_scale
    } else {
        let ask_px = if state.ask_count > 0 {
            state.asks[0].px_raw as f64 / PX_SCALE
        } else if state.mark_px_raw > 0 {
            state.mark_px_raw as f64 / PX_SCALE
        } else {
            return 0.0;
        };
        (fee / ask_px) * base_scale / quote_scale
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BookLevel;

    #[test]
    fn perp_book_walk() {
        let mut state = HyperCorePerpState::default();
        state.base_decimals = 18;
        state.quote_decimals = 6;
        state.taker_fee_bps = 35;
        state.bid_count = 2;
        state.bids[0] = BookLevel { px_raw: 62_000_000, sz_raw: 100_000_000 };
        state.bids[1] = BookLevel { px_raw: 61_950_000, sz_raw: 200_000_000 };
        // Sell 50 HYPE (raw 18 dec)
        let out = quote(&state, true, U256::from(50_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO);
    }

    #[test]
    fn perp_buy_base() {
        let mut state = HyperCorePerpState::default();
        state.base_decimals = 18;
        state.quote_decimals = 6;
        state.taker_fee_bps = 35;
        state.ask_count = 2;
        state.asks[0] = BookLevel { px_raw: 62_010_000, sz_raw: 100_000_000 };
        state.asks[1] = BookLevel { px_raw: 62_020_000, sz_raw: 200_000_000 };
        // Spend 3100 USDC (raw 6 dec)
        let out = quote(&state, false, U256::from(3_100_000_000u64));
        assert!(out > U256::ZERO, "buying base should produce output");
    }

    #[test]
    fn basis_calculation() {
        let state = HyperCorePerpState {
            mark_px_raw: 62_100_000,
            oracle_px_raw: 62_000_000,
            ..HyperCorePerpState::default()
        };
        let b = basis_bps(&state);
        assert!(b > 0.0, "mark > oracle should give positive basis");
    }
}
