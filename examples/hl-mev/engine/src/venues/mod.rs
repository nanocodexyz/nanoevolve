//! Venue math implementations for HyperLiquid MEV: EVM + HyperCore + HIP-1/2/3/4 + CustomPMM/Valantis/BalancerV3 + calldata encoding.
pub mod univ2;
pub mod univ3;
pub mod algebra;
pub mod solidly;
pub mod erc4626;
pub mod hypercore_spot;
pub mod hypercore_perp;
pub mod hip1;
pub mod hip2;
pub mod hip3;
pub mod hip4;
pub mod encode;
pub mod oracle;
pub mod balance_cap;
pub mod custom_pmm;
pub mod valantis_stex;
pub mod balancer_v3;

use crate::types::*;
use alloy_primitives::U256;

/// Venue math trait: quote and apply, zero allocation.
pub trait VenueMath {
    fn quote(&self, pool: &PoolData, zero_for_one: bool, amount_in: U256) -> U256;
    fn spot_rate(&self, pool: &PoolData, zero_for_one: bool) -> f64;
}

/// Dispatch to concrete venue math.
pub fn quote_pool(data: &PoolData, zero_for_one: bool, amount_in: U256) -> U256 {
    match data {
        PoolData::Quoted(s) => s.side(zero_for_one).quote(amount_in),
        PoolData::UniV2(s) => univ2::quote(s, zero_for_one, amount_in),
        PoolData::UniV3(s) => univ3::quote(s, zero_for_one, amount_in),
        PoolData::AlgebraV3(s) => algebra::quote(s, zero_for_one, amount_in),
        PoolData::Solidly(s) => solidly::quote(s, zero_for_one, amount_in),
        PoolData::Erc4626(s) => erc4626::quote(s, zero_for_one, amount_in),
        PoolData::HyperCoreSpot(s) => hypercore_spot::quote(s, zero_for_one, amount_in),
        PoolData::HyperCorePerp(s) => hypercore_perp::quote(s, zero_for_one, amount_in),
        PoolData::Hip2Hyperliquidity(s) => hip2::quote(s, zero_for_one, amount_in),
        PoolData::Hip3Perp(s) => hip3::quote(s, zero_for_one, amount_in),
        PoolData::Hip4Outcome(s) => hip4::quote(s, zero_for_one, amount_in),
    }
}

/// Dispatch to concrete venue math AND apply the pool's real ERC-20 balance cap / quarantine.
pub fn quote_pool_capped(
    pool_addr: alloy_primitives::Address,
    data: &PoolData,
    zero_for_one: bool,
    amount_in: U256,
) -> U256 {
    if balance_cap::is_global_pool_quarantined(pool_addr) {
        return U256::ZERO;
    }
    let out = quote_pool(data, zero_for_one, amount_in);
    if out.is_zero() {
        return U256::ZERO;
    }
    match balance_cap::cap_output_global(pool_addr, zero_for_one, out) {
        Some(capped) if capped >= out => out,
        _ => U256::ZERO,
    }
}

pub fn spot_rate(data: &PoolData, zero_for_one: bool) -> f64 {
    match data {
        PoolData::Quoted(s) => s.side(zero_for_one).rate(),
        PoolData::UniV2(s) => univ2::spot_rate(s, zero_for_one),
        PoolData::UniV3(s) => univ3::spot_rate(s, zero_for_one),
        PoolData::AlgebraV3(s) => algebra::spot_rate(s, zero_for_one),
        PoolData::Solidly(s) => solidly::spot_rate(s, zero_for_one),
        PoolData::Erc4626(s) => erc4626::spot_rate(s, zero_for_one),
        PoolData::HyperCoreSpot(s) => hypercore_spot::spot_rate(s, zero_for_one),
        PoolData::HyperCorePerp(s) => hypercore_perp::spot_rate(s, zero_for_one),
        PoolData::Hip2Hyperliquidity(s) => hip2::spot_rate(s, zero_for_one),
        PoolData::Hip3Perp(s) => hip3::spot_rate(s, zero_for_one),
        PoolData::Hip4Outcome(s) => hip4::spot_rate(s, zero_for_one),
    }
}

/// Consume liquidity / update pool state after executing a swap leg. Zero-alloc.
pub fn apply_swap_pool(data: &mut PoolData, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    if amount_in.is_zero() || amount_out.is_zero() {
        return;
    }
    let in_u128 = amount_in.min(U256::from(u128::MAX)).to::<u128>();
    let out_u128 = amount_out.min(U256::from(u128::MAX)).to::<u128>();
    match data {
        PoolData::UniV2(s) => {
            if zero_for_one {
                s.reserve0 = s.reserve0.saturating_add(in_u128);
                s.reserve1 = s.reserve1.saturating_sub(out_u128);
            } else {
                s.reserve1 = s.reserve1.saturating_add(in_u128);
                s.reserve0 = s.reserve0.saturating_sub(out_u128);
            }
        }
        PoolData::Solidly(s) => {
            if zero_for_one {
                s.reserve0 = s.reserve0.saturating_add(in_u128);
                s.reserve1 = s.reserve1.saturating_sub(out_u128);
            } else {
                s.reserve1 = s.reserve1.saturating_add(in_u128);
                s.reserve0 = s.reserve0.saturating_sub(out_u128);
            }
        }
        PoolData::UniV3(s) => {
            apply_v3_price_move(s, s.fee_ppm, zero_for_one, amount_in);
        }
        PoolData::AlgebraV3(s) => {
            let fee = s.dynamic_fee_ppm;
            apply_v3_price_move(&mut s.v3, fee, zero_for_one, amount_in);
        }
        PoolData::HyperCoreSpot(s) => {
            consume_book_levels_pub(
                &mut s.bids,
                &mut s.bid_count,
                &mut s.asks,
                &mut s.ask_count,
                s.base_decimals,
                s.quote_decimals,
                zero_for_one,
                amount_in,
            );
            if s.bid_count > 0 && s.ask_count > 0 {
                s.mid_px_raw = (s.bids[0].px_raw + s.asks[0].px_raw) / 2;
            }
        }
        PoolData::HyperCorePerp(s) => {
            consume_book_levels_pub(
                &mut s.bids,
                &mut s.bid_count,
                &mut s.asks,
                &mut s.ask_count,
                s.base_decimals,
                s.quote_decimals,
                zero_for_one,
                amount_in,
            );
            if s.bid_count > 0 && s.ask_count > 0 {
                s.mark_px_raw = (s.bids[0].px_raw + s.asks[0].px_raw) / 2;
            }
        }
        PoolData::Hip2Hyperliquidity(s) => {
            hip2::apply_swap(s, zero_for_one, amount_in, amount_out);
        }
        PoolData::Hip3Perp(s) => {
            hip3::apply_swap(s, zero_for_one, amount_in, amount_out);
        }
        PoolData::Hip4Outcome(s) => {
            hip4::apply_swap(s, zero_for_one, amount_in, amount_out);
        }
        // Never reuse a pre-trade oracle ladder on an overlay.
        PoolData::Quoted(s) => *s = oracle::QuotedPool::default(),
        PoolData::Erc4626(_) => {}
    }
}

fn apply_v3_price_move(s: &mut UniV3State, fee_ppm: u32, zero_for_one: bool, amount_in: U256) {
    if s.liquidity == 0 || s.sqrt_price_x96.is_zero() {
        return;
    }
    if s.tick_count > 0 {
        let mut eff = *s;
        eff.fee_ppm = fee_ppm;
        let res = univ3::quote_multi_tick(&eff, zero_for_one, amount_in);
        if !res.end_sqrt_price_x96.is_zero() {
            s.sqrt_price_x96 = res.end_sqrt_price_x96;
            s.liquidity = res.end_liquidity;
            s.tick = res.end_tick;
        }
        return;
    }
    const P96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0;
    let sqrt_p = univ3::u256_to_f64(s.sqrt_price_x96);
    let liq = s.liquidity as f64;
    let fee_factor = (1_000_000u64.saturating_sub(fee_ppm as u64)) as f64 / 1_000_000.0;
    let amt = univ3::u256_to_f64(amount_in) * fee_factor;
    let sqrt_p_new = if zero_for_one {
        liq * sqrt_p / (liq + amt * sqrt_p / P96_F64)
    } else {
        sqrt_p + amt * P96_F64 / liq
    };
    if sqrt_p_new.is_finite() && sqrt_p_new > 1.0 {
        s.sqrt_price_x96 = univ3::f64_to_u256(sqrt_p_new);
    }
}

pub(crate) fn consume_book_levels_pub(
    bids: &mut [BookLevel; crate::limits::MAX_BOOK_LEVELS],
    bid_count: &mut u16,
    asks: &mut [BookLevel; crate::limits::MAX_BOOK_LEVELS],
    ask_count: &mut u16,
    base_decimals: u8,
    quote_decimals: u8,
    zero_for_one: bool,
    amount_in: U256,
) {
    const PX_SCALE: f64 = 1_000_000.0;
    let base_scale = 10f64.powi(base_decimals as i32);
    let quote_scale = 10f64.powi(quote_decimals as i32);
    if zero_for_one {
        let mut rem_base = univ3::u256_to_f64(amount_in) / base_scale;
        let n = (*bid_count as usize).min(crate::limits::MAX_BOOK_LEVELS);
        let mut consumed = 0usize;
        for i in 0..n {
            if rem_base <= 1e-12 {
                break;
            }
            let sz = bids[i].sz_raw as f64 / PX_SCALE;
            if rem_base >= sz {
                rem_base -= sz;
                consumed = i + 1;
            } else {
                bids[i].sz_raw = ((sz - rem_base) * PX_SCALE).max(0.0) as u64;
                break;
            }
        }
        if consumed > 0 {
            let keep = n.saturating_sub(consumed);
            for j in 0..keep {
                bids[j] = bids[j + consumed];
            }
            for j in keep..n {
                bids[j] = BookLevel::default();
            }
            *bid_count = keep as u16;
        }
    } else {
        let mut rem_quote = univ3::u256_to_f64(amount_in) / quote_scale;
        let n = (*ask_count as usize).min(crate::limits::MAX_BOOK_LEVELS);
        let mut consumed = 0usize;
        for i in 0..n {
            if rem_quote <= 1e-12 {
                break;
            }
            let px = asks[i].px_raw as f64 / PX_SCALE;
            let sz = asks[i].sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || sz <= 0.0 {
                consumed = i + 1;
                continue;
            }
            let max_quote = px * sz;
            if rem_quote >= max_quote {
                rem_quote -= max_quote;
                consumed = i + 1;
            } else {
                let fill_base = rem_quote / px;
                asks[i].sz_raw = ((sz - fill_base) * PX_SCALE).max(0.0) as u64;
                break;
            }
        }
        if consumed > 0 {
            let keep = n.saturating_sub(consumed);
            for j in 0..keep {
                asks[j] = asks[j + consumed];
            }
            for j in keep..n {
                asks[j] = BookLevel::default();
            }
            *ask_count = keep as u16;
        }
    }
}
