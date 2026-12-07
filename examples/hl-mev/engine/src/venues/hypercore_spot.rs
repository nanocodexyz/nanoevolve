//! HyperCore Spot L2 orderbook level walking + taker fee + L1Read staleness check + CoreWriter IOC encoding.
//! Decimal-aware: works in exact raw token units (matching UniV2/UniV3/Algebra raw units).

use crate::limits::MAX_BOOK_LEVELS;
use crate::types::HyperCoreSpotState;
use alloy_primitives::U256;
use super::univ3::{f64_to_u256, u256_to_f64};

/// Price raw is in units of 1e-6 (6 decimal fixed point).
const PX_SCALE: f64 = 1_000_000.0;
const BPS_DENOM: f64 = 10_000.0;

/// Walk the L2 orderbook levels in EXACT RAW TOKEN UNITS.
/// zero_for_one = true: sell raw base -> output raw quote (hit bids).
/// zero_for_one = false: spend raw quote -> output raw base (lift asks).
pub fn quote(state: &HyperCoreSpotState, zero_for_one: bool, amount_in: U256) -> U256 {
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
            let px = lvl.px_raw as f64 / PX_SCALE; // USD per base
            let sz = lvl.sz_raw as f64 / PX_SCALE; // human base
            if px <= 0.0 || sz <= 0.0 { continue; }

            let fill_base = if remaining < sz { remaining } else { sz };
            quote_human += fill_base * px * fee_mult;
            remaining -= fill_base;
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
            let px = lvl.px_raw as f64 / PX_SCALE; // USD per base
            let sz = lvl.sz_raw as f64 / PX_SCALE; // human base
            if px <= 0.0 || sz <= 0.0 { continue; }

            let max_quote_at_level = sz * px;
            let spend = if quote_rem < max_quote_at_level { quote_rem } else { max_quote_at_level };
            base_human += (spend / px) * fee_mult;
            quote_rem -= spend;
        }

        f64_to_u256(base_human * base_scale)
    }
}

pub fn spot_rate(state: &HyperCoreSpotState, zero_for_one: bool) -> f64 {
    let fee = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    // Decimal scaling factor for rate: how many raw quote per raw base
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        // Sell base: use best bid price
        let bid_px = if state.bid_count > 0 {
            state.bids[0].px_raw as f64 / PX_SCALE
        } else if state.mid_px_raw > 0 {
            state.mid_px_raw as f64 / PX_SCALE
        } else {
            return 0.0;
        };
        // Rate in raw units: (bid_px USD/base) * (quote_scale raw/USD) / (base_scale raw/base)
        bid_px * fee * quote_scale / base_scale
    } else {
        // Buy base: use best ask price
        let ask_px = if state.ask_count > 0 {
            state.asks[0].px_raw as f64 / PX_SCALE
        } else if state.mid_px_raw > 0 {
            state.mid_px_raw as f64 / PX_SCALE
        } else {
            return 0.0;
        };
        // Rate: (1/ask_px) base/USD * base_scale / quote_scale
        (fee / ask_px) * base_scale / quote_scale
    }
}

/// Check if the L1 state is fresh enough for trading.
pub fn is_l1_fresh(state: &HyperCoreSpotState, current_l1_block: u64, max_staleness: u64) -> bool {
    if state.l1_block_number == 0 { return false; }
    current_l1_block.saturating_sub(state.l1_block_number) <= max_staleness
}

/// Encode a CoreWriter IOC limit order action.
pub fn encode_ioc_order(pair_index: u32, is_buy: bool, limit_px_raw: u64, sz_raw: u64) -> [u8; 64] {
    let mut buf = [0u8; 64];
    buf[0] = 1; // ACTION_LIMIT_ORDER_IOC
    buf[1..5].copy_from_slice(&pair_index.to_be_bytes());
    buf[5] = if is_buy { 1 } else { 0 };
    buf[6..14].copy_from_slice(&limit_px_raw.to_be_bytes());
    buf[14..22].copy_from_slice(&sz_raw.to_be_bytes());
    // TIF = IOC
    buf[22] = 1;
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BookLevel;

    #[test]
    fn spot_book_walk() {
        let mut state = HyperCoreSpotState::default();
        state.base_decimals = 18;
        state.quote_decimals = 6;
        state.taker_fee_bps = 10;
        state.bid_count = 3;
        // px_raw in 1e-6: 62.0 USD = 62_000_000, sz_raw in 1e-6 human base: 10.0 = 10_000_000
        state.bids[0] = BookLevel { px_raw: 62_000_000, sz_raw: 10_000_000 };
        state.bids[1] = BookLevel { px_raw: 61_900_000, sz_raw: 20_000_000 };
        state.bids[2] = BookLevel { px_raw: 61_800_000, sz_raw: 30_000_000 };
        // Sell 5 raw base tokens (5e18 wei = 5 HYPE)
        let out = quote(&state, true, U256::from(5_000_000_000_000_000_000u128));
        assert!(out > U256::ZERO, "selling base should produce quote");
        // 5 HYPE at ~$62 = ~$310, in USDC raw (6 dec) = ~310_000_000
        assert!(out > U256::from(300_000_000u64), "output should be ~$310 worth of USDC");
    }

    #[test]
    fn spot_buy_base() {
        let mut state = HyperCoreSpotState::default();
        state.base_decimals = 18;
        state.quote_decimals = 6;
        state.taker_fee_bps = 10;
        state.ask_count = 2;
        state.asks[0] = BookLevel { px_raw: 62_010_000, sz_raw: 10_000_000 };
        state.asks[1] = BookLevel { px_raw: 62_020_000, sz_raw: 20_000_000 };
        // Spend 620 USDC (620_000_000 raw) to buy base
        let out = quote(&state, false, U256::from(620_000_000u64));
        assert!(out > U256::ZERO, "buying base should produce output");
        // ~620 / 62 = ~10 HYPE = ~10e18
        assert!(out > U256::from(9_000_000_000_000_000_000u128), "should get ~10 HYPE");
    }

    #[test]
    fn spot_rate_decimal_aware() {
        let mut state = HyperCoreSpotState::default();
        state.base_decimals = 18;
        state.quote_decimals = 6;
        state.taker_fee_bps = 0;
        state.bid_count = 1;
        state.bids[0] = BookLevel { px_raw: 62_000_000, sz_raw: 10_000_000 };
        state.ask_count = 1;
        state.asks[0] = BookLevel { px_raw: 62_010_000, sz_raw: 10_000_000 };
        state.mid_px_raw = 62_005_000;
        // spot_rate zero_for_one=true: sell base -> get quote in raw units
        // For 18 dec base, 6 dec quote, $62/HYPE: rate = 62 * 1e6 / 1e18 = 62e-12
        let rate = spot_rate(&state, true);
        assert!(rate > 0.0 && rate < 1.0, "rate for 18->6 decimals should be tiny: {rate}");
    }

    #[test]
    fn staleness_check() {
        let mut state = HyperCoreSpotState::default();
        state.l1_block_number = 100;
        assert!(is_l1_fresh(&state, 105, 10));
        assert!(!is_l1_fresh(&state, 115, 10));
    }
}
