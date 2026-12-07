//! HIP-4: Outcome / Event Markets (live outcomeMeta on Hyperliquid mainnet).
//! - Binary / multi-side outcome pairs (outcome_id, expiry_unix, quote_token, Yes L2 + No L2 books).
//! - Exact synthetic complete-set parity arbitrage:
//!     * ask_yes + ask_no < 1.00 - fees => buy complete set (lockstep L2 walk)
//!     * bid_yes + bid_no > 1.00 + fees => sell complete set (lockstep L2 walk)
//! - Outcome-vs-perp barrier dislocation checks (priceTouch, binaryPrice, scalarPrice).
//! Zero heap allocations on hot path (TigerStyle).

use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::{Address, U256};
use super::hip3::canonicalize_symbol;
use super::univ3::{f64_to_u256, u256_to_f64};

const PX_SCALE: f64 = 1_000_000.0;
const BPS_DENOM: f64 = 10_000.0;

/// Deterministic synthetic token address for a HIP-4 Yes outcome token.
#[inline]
pub fn hip4_outcome_address(outcome_id: u32) -> Address {
    let mut bytes = [0u8; 20];
    bytes[0] = 0x44;
    bytes[1] = 0x04;
    bytes[16..20].copy_from_slice(&outcome_id.to_be_bytes());
    Address::from(bytes)
}

/// Quote Yes outcome token vs quote USDC in exact raw units (6 decimals on both sides).
pub fn quote(state: &Hip4OutcomeState, zero_for_one: bool, amount_in: U256) -> U256 {
    if state.settled || amount_in.is_zero() {
        return U256::ZERO;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        let mut rem_yes = u256_to_f64(amount_in) / scale;
        let count = (state.yes_bid_count as usize).min(MAX_BOOK_LEVELS);
        let mut quote_out = 0.0f64;
        for i in 0..count {
            if rem_yes <= 1e-12 {
                break;
            }
            let lvl = &state.yes_bids[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || px > 1.0 || sz <= 0.0 {
                continue;
            }
            let fill = rem_yes.min(sz);
            quote_out += fill * px * fee_mult;
            rem_yes -= fill;
        }
        f64_to_u256(quote_out * scale)
    } else {
        let mut rem_quote = u256_to_f64(amount_in) / scale;
        let count = (state.yes_ask_count as usize).min(MAX_BOOK_LEVELS);
        let mut yes_out = 0.0f64;
        for i in 0..count {
            if rem_quote <= 1e-12 {
                break;
            }
            let lvl = &state.yes_asks[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || px > 1.0 || sz <= 0.0 {
                continue;
            }
            let max_q = px * sz;
            let spend = rem_quote.min(max_q);
            yes_out += (spend / px) * fee_mult;
            rem_quote -= spend;
        }
        f64_to_u256(yes_out * scale)
    }
}

/// Marginal top-of-book spot rate for Yes token vs USDC (0.0 if settled or empty).
pub fn spot_rate(state: &Hip4OutcomeState, zero_for_one: bool) -> f64 {
    if state.settled {
        return 0.0;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    if zero_for_one {
        if state.yes_bid_count == 0 {
            return 0.0;
        }
        let px = state.yes_bids[0].px_raw as f64 / PX_SCALE;
        if px <= 0.0 || px > 1.0 { 0.0 } else { px * fee_mult }
    } else {
        if state.yes_ask_count == 0 {
            return 0.0;
        }
        let px = state.yes_asks[0].px_raw as f64 / PX_SCALE;
        if px <= 0.0 || px > 1.0 { 0.0 } else { fee_mult / px }
    }
}

/// Consume Yes book levels after swap execution. Zero alloc.
pub fn apply_swap(state: &mut Hip4OutcomeState, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    if state.settled || amount_in.is_zero() || amount_out.is_zero() {
        return;
    }
    super::consume_book_levels_pub(
        &mut state.yes_bids,
        &mut state.yes_bid_count,
        &mut state.yes_asks,
        &mut state.yes_ask_count,
        state.quote_decimals,
        state.quote_decimals,
        zero_for_one,
        amount_in,
    );
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hip4ParitySide {
    #[default]
    BuyCompleteSet = 0,
    SellCompleteSet = 1,
}

/// Result of an exact lockstep L2 complete-set parity check.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hip4ParityArb {
    pub outcome_id: u32,
    pub side: Hip4ParitySide,
    pub max_sets_e6: u64,
    pub net_profit_usd_e6: u64,
    pub edge_bps: f64,
    pub top_sum_raw: u64,
}

/// Exact synthetic complete-set parity arbitrage check (zero heap allocations).
pub fn check_complete_set_parity(state: &Hip4OutcomeState, now_unix: u64) -> Option<Hip4ParityArb> {
    if state.settled || (state.expiry_unix > 0 && now_unix >= state.expiry_unix) {
        return None;
    }
    let fee_rate = state.taker_fee_bps as f64 / BPS_DENOM;

    let mut buy_arb: Option<Hip4ParityArb> = None;
    if state.yes_ask_count > 0 && state.no_ask_count > 0 {
        let ny = (state.yes_ask_count as usize).min(MAX_BOOK_LEVELS);
        let nn = (state.no_ask_count as usize).min(MAX_BOOK_LEVELS);
        let top_sum = state.yes_asks[0].px_raw.saturating_add(state.no_asks[0].px_raw);
        let mut iy = 0usize;
        let mut in_ = 0usize;
        let mut rem_y = state.yes_asks[0].sz_raw as f64 / PX_SCALE;
        let mut rem_n = state.no_asks[0].sz_raw as f64 / PX_SCALE;
        let mut total_sets = 0.0f64;
        let mut total_profit = 0.0f64;

        let mut steps = 0usize;
        while iy < ny && in_ < nn && steps < MAX_BOOK_LEVELS * 2 {
            steps += 1;
            let py = state.yes_asks[iy].px_raw as f64 / PX_SCALE;
            let pn = state.no_asks[in_].px_raw as f64 / PX_SCALE;
            if py <= 0.0 || pn <= 0.0 {
                break;
            }
            let cost_per_set = (py + pn) * (1.0 + fee_rate);
            if cost_per_set >= 1.0 {
                break;
            }
            let slice = rem_y.min(rem_n);
            if slice > 1e-12 {
                total_sets += slice;
                total_profit += slice * (1.0 - cost_per_set);
                rem_y -= slice;
                rem_n -= slice;
            }
            if rem_y <= 1e-12 {
                iy += 1;
                if iy < ny {
                    rem_y = state.yes_asks[iy].sz_raw as f64 / PX_SCALE;
                }
            }
            if rem_n <= 1e-12 {
                in_ += 1;
                if in_ < nn {
                    rem_n = state.no_asks[in_].sz_raw as f64 / PX_SCALE;
                }
            }
        }

        if total_sets > 1e-9 && total_profit > 1e-9 {
            let edge_bps = (total_profit / total_sets) * BPS_DENOM;
            buy_arb = Some(Hip4ParityArb {
                outcome_id: state.outcome_id,
                side: Hip4ParitySide::BuyCompleteSet,
                max_sets_e6: (total_sets * PX_SCALE) as u64,
                net_profit_usd_e6: (total_profit * PX_SCALE) as u64,
                edge_bps,
                top_sum_raw: top_sum,
            });
        }
    }

    let mut sell_arb: Option<Hip4ParityArb> = None;
    if state.yes_bid_count > 0 && state.no_bid_count > 0 {
        let ny = (state.yes_bid_count as usize).min(MAX_BOOK_LEVELS);
        let nn = (state.no_bid_count as usize).min(MAX_BOOK_LEVELS);
        let top_sum = state.yes_bids[0].px_raw.saturating_add(state.no_bids[0].px_raw);
        let mut iy = 0usize;
        let mut in_ = 0usize;
        let mut rem_y = state.yes_bids[0].sz_raw as f64 / PX_SCALE;
        let mut rem_n = state.no_bids[0].sz_raw as f64 / PX_SCALE;
        let mut total_sets = 0.0f64;
        let mut total_profit = 0.0f64;

        let mut steps = 0usize;
        while iy < ny && in_ < nn && steps < MAX_BOOK_LEVELS * 2 {
            steps += 1;
            let py = state.yes_bids[iy].px_raw as f64 / PX_SCALE;
            let pn = state.no_bids[in_].px_raw as f64 / PX_SCALE;
            if py <= 0.0 || pn <= 0.0 {
                break;
            }
            let proceeds_per_set = (py + pn) * (1.0 - fee_rate);
            if proceeds_per_set <= 1.0 {
                break;
            }
            let slice = rem_y.min(rem_n);
            if slice > 1e-12 {
                total_sets += slice;
                total_profit += slice * (proceeds_per_set - 1.0);
                rem_y -= slice;
                rem_n -= slice;
            }
            if rem_y <= 1e-12 {
                iy += 1;
                if iy < ny {
                    rem_y = state.yes_bids[iy].sz_raw as f64 / PX_SCALE;
                }
            }
            if rem_n <= 1e-12 {
                in_ += 1;
                if in_ < nn {
                    rem_n = state.no_bids[in_].sz_raw as f64 / PX_SCALE;
                }
            }
        }

        if total_sets > 1e-9 && total_profit > 1e-9 {
            let edge_bps = (total_profit / total_sets) * BPS_DENOM;
            sell_arb = Some(Hip4ParityArb {
                outcome_id: state.outcome_id,
                side: Hip4ParitySide::SellCompleteSet,
                max_sets_e6: (total_sets * PX_SCALE) as u64,
                net_profit_usd_e6: (total_profit * PX_SCALE) as u64,
                edge_bps,
                top_sum_raw: top_sum,
            });
        }
    }

    match (buy_arb, sell_arb) {
        (Some(b), Some(s)) => if b.net_profit_usd_e6 >= s.net_profit_usd_e6 { Some(b) } else { Some(s) },
        (Some(b), None) => Some(b),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Outcome-vs-perp barrier dislocation signal.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hip4BarrierSignal {
    pub outcome_id: u32,
    pub barrier_canonical_id: u32,
    pub perp_mark_px_raw: u64,
    pub barrier_low_px_raw: u64,
    pub barrier_high_px_raw: u64,
    pub yes_mid_px_raw: u64,
    pub intrinsic_px_raw: u64,
    pub dislocation_bps: f64,
}

/// Check outcome-vs-perp barrier dislocation (priceTouch, binaryPrice near expiry, scalarPrice).
/// Zero heap allocations.
pub fn check_barrier_dislocation(
    state: &Hip4OutcomeState,
    perp_mark_px_raw: u64,
    now_unix: u64,
    min_dislocation_bps: f64,
) -> Option<Hip4BarrierSignal> {
    if state.settled || !state.has_barrier || perp_mark_px_raw == 0 || state.barrier_low_px_raw == 0 {
        return None;
    }
    if state.expiry_unix > 0 && now_unix >= state.expiry_unix {
        return None;
    }
    if state.yes_bid_count == 0 || state.yes_ask_count == 0 {
        return None;
    }
    let yes_bid = state.yes_bids[0].px_raw;
    let yes_ask = state.yes_asks[0].px_raw;
    let yes_mid = (yes_bid + yes_ask) / 2;
    let fee_bps = state.taker_fee_bps as f64;

    if state.barrier_high_px_raw > state.barrier_low_px_raw {
        let low = state.barrier_low_px_raw as f64;
        let high = state.barrier_high_px_raw as f64;
        let mark = perp_mark_px_raw as f64;
        let intrinsic = ((mark - low) / (high - low)).clamp(0.0, 1.0);
        let intrinsic_raw = (intrinsic * PX_SCALE) as u64;
        let (diff_bps, active) = if intrinsic > (yes_ask as f64 / PX_SCALE) {
            ((intrinsic - yes_ask as f64 / PX_SCALE) * BPS_DENOM - fee_bps, true)
        } else if intrinsic < (yes_bid as f64 / PX_SCALE) {
            ((yes_bid as f64 / PX_SCALE - intrinsic) * BPS_DENOM - fee_bps, true)
        } else {
            (0.0, false)
        };
        if active && diff_bps >= min_dislocation_bps {
            return Some(Hip4BarrierSignal {
                outcome_id: state.outcome_id,
                barrier_canonical_id: state.barrier_canonical_id,
                perp_mark_px_raw,
                barrier_low_px_raw: state.barrier_low_px_raw,
                barrier_high_px_raw: state.barrier_high_px_raw,
                yes_mid_px_raw: yes_mid,
                intrinsic_px_raw: intrinsic_raw,
                dislocation_bps: diff_bps,
            });
        }
        return None;
    }

    let mark = perp_mark_px_raw as f64;
    let barrier = state.barrier_low_px_raw as f64;
    let near_expiry = state.expiry_unix == 0 || state.expiry_unix.saturating_sub(now_unix) <= 4 * 3600;

    if state.is_above_barrier && mark >= barrier {
        let edge_bps = ((1.0 - yes_ask as f64 / PX_SCALE) * BPS_DENOM) - fee_bps;
        if near_expiry && edge_bps >= min_dislocation_bps {
            return Some(Hip4BarrierSignal {
                outcome_id: state.outcome_id,
                barrier_canonical_id: state.barrier_canonical_id,
                perp_mark_px_raw,
                barrier_low_px_raw: state.barrier_low_px_raw,
                barrier_high_px_raw: 0,
                yes_mid_px_raw: yes_mid,
                intrinsic_px_raw: HIP4_PARITY_ONE_RAW,
                dislocation_bps: edge_bps,
            });
        }
    } else if state.is_above_barrier && near_expiry && mark < barrier * 0.90 {
        let edge_bps = ((yes_bid as f64 / PX_SCALE) * BPS_DENOM) - fee_bps;
        if edge_bps >= min_dislocation_bps {
            return Some(Hip4BarrierSignal {
                outcome_id: state.outcome_id,
                barrier_canonical_id: state.barrier_canonical_id,
                perp_mark_px_raw,
                barrier_low_px_raw: state.barrier_low_px_raw,
                barrier_high_px_raw: 0,
                yes_mid_px_raw: yes_mid,
                intrinsic_px_raw: 0,
                dislocation_bps: edge_bps,
            });
        }
    }
    None
}

/// Fixed-capacity zero-alloc output container for HIP-4 scans.
pub struct Hip4SignalSet {
    pub parity_count: usize,
    pub parity: [Hip4ParityArb; MAX_HIP_SIGNALS],
    pub barrier_count: usize,
    pub barrier: [Hip4BarrierSignal; MAX_HIP_SIGNALS],
}

impl Default for Hip4SignalSet {
    fn default() -> Self {
        Self::new()
    }
}

impl Hip4SignalSet {
    pub const fn new() -> Self {
        Self {
            parity_count: 0,
            parity: [Hip4ParityArb {
                outcome_id: 0,
                side: Hip4ParitySide::BuyCompleteSet,
                max_sets_e6: 0,
                net_profit_usd_e6: 0,
                edge_bps: 0.0,
                top_sum_raw: 0,
            }; MAX_HIP_SIGNALS],
            barrier_count: 0,
            barrier: [Hip4BarrierSignal {
                outcome_id: 0,
                barrier_canonical_id: 0,
                perp_mark_px_raw: 0,
                barrier_low_px_raw: 0,
                barrier_high_px_raw: 0,
                yes_mid_px_raw: 0,
                intrinsic_px_raw: 0,
                dislocation_bps: 0.0,
            }; MAX_HIP_SIGNALS],
        }
    }

    pub fn clear(&mut self) {
        self.parity_count = 0;
        self.barrier_count = 0;
    }
}

/// Scan all HIP-4 outcome pools in PoolGraph for complete-set parity arbs AND perp barrier dislocations.
/// Zero heap allocations.
pub fn scan_hip4_opportunities(
    graph: &PoolGraph,
    now_unix: u64,
    min_barrier_bps: f64,
    out: &mut Hip4SignalSet,
) {
    out.clear();
    let n = graph.pool_count.min(MAX_POOLS);
    for i in 0..n {
        let Some(p) = &graph.pools[i] else { continue };
        let PoolData::Hip4Outcome(s) = &p.data else { continue };
        if let Some(arb) = check_complete_set_parity(s, now_unix) {
            if out.parity_count < MAX_HIP_SIGNALS {
                out.parity[out.parity_count] = arb;
                out.parity_count += 1;
            }
        }
        if s.has_barrier && s.barrier_canonical_id != 0 {
            if let Some(mark_px) = find_perp_mark_px(graph, s.barrier_canonical_id) {
                if let Some(sig) = check_barrier_dislocation(s, mark_px, now_unix, min_barrier_bps) {
                    if out.barrier_count < MAX_HIP_SIGNALS {
                        out.barrier[out.barrier_count] = sig;
                        out.barrier_count += 1;
                    }
                }
            }
        }
    }
}

#[inline]
fn find_perp_mark_px(graph: &PoolGraph, canonical_id: u32) -> Option<u64> {
    let n = graph.pool_count.min(MAX_POOLS);
    for i in 0..n {
        let Some(p) = &graph.pools[i] else { continue };
        match &p.data {
            PoolData::Hip3Perp(s) if !s.halted && s.canonical_id == canonical_id && s.mark_px_raw > 0 => {
                return Some(s.mark_px_raw);
            }
            PoolData::HyperCorePerp(s) if s.mark_px_raw > 0 => {
                let tok = &graph.tokens[p.token0.0 as usize];
                let sym = core::str::from_utf8(&tok.symbol[..(tok.symbol_len as usize).min(8)]).unwrap_or("");
                let (_, cid) = canonicalize_symbol(sym);
                if cid == canonical_id {
                    return Some(s.mark_px_raw);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse Hyperliquid outcomeMeta description for expiry timestamp (time:YYYYMMDD-HHMM) -> unix seconds.
pub fn parse_outcome_expiry_unix(desc: &str) -> u64 {
    for part in desc.split('|') {
        if let Some(val) = part.strip_prefix("time:").or_else(|| part.strip_prefix("resolutionDeadline:")) {
            if val.len() >= 13 {
                let y: i64 = val[0..4].parse().unwrap_or(0);
                let m: i64 = val[4..6].parse().unwrap_or(0);
                let d: i64 = val[6..8].parse().unwrap_or(0);
                let hh: i64 = val[9..11].parse().unwrap_or(0);
                let mm: i64 = val[11..13].parse().unwrap_or(0);
                if (2024..=2050).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                    let yr = if m <= 2 { y - 1 } else { y };
                    let era = yr.div_euclid(400);
                    let yoe = yr.rem_euclid(400);
                    let mp = if m > 2 { m - 3 } else { m + 9 };
                    let doy = (153 * mp + 2) / 5 + d - 1;
                    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
                    let days = era * 146097 + doe - 719468;
                    if days >= 0 {
                        return (days as u64) * 86400 + (hh as u64) * 3600 + (mm as u64) * 60;
                    }
                }
            }
        }
    }
    0
}

/// Parse Hyperliquid outcomeMeta description for perp barrier parameters:
/// returns (has_barrier, barrier_canonical_id, low_px_raw, high_px_raw, is_above_barrier).
pub fn parse_outcome_barrier(desc: &str) -> (bool, u32, u64, u64, bool) {
    let mut perp_sym: Option<&str> = None;
    let mut low_px = 0.0f64;
    let mut high_px = 0.0f64;
    for part in desc.split('|') {
        if let Some(v) = part.strip_prefix("perp:") {
            perp_sym = Some(v);
        } else if let Some(v) = part.strip_prefix("target:").or_else(|| part.strip_prefix("threshold:")).or_else(|| part.strip_prefix("low:")) {
            if let Ok(x) = v.parse::<f64>() {
                low_px = x;
            }
        } else if let Some(v) = part.strip_prefix("high:") {
            if let Ok(x) = v.parse::<f64>() {
                high_px = x;
            }
        }
    }
    if let Some(sym) = perp_sym {
        if low_px > 0.0 {
            let (_, cid) = canonicalize_symbol(sym);
            return (true, cid, (low_px * PX_SCALE) as u64, (high_px * PX_SCALE) as u64, true);
        }
    }
    (false, 0, 0, 0, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buy_and_sell_complete_set_parity_exact() {
        let mut s = Hip4OutcomeState::default();
        s.outcome_id = 53892;
        s.expiry_unix = 2_000_000_000;
        s.taker_fee_bps = 10;
        s.yes_ask_count = 2;
        s.yes_asks[0] = BookLevel { px_raw: 450_000, sz_raw: 100_000_000 };
        s.yes_asks[1] = BookLevel { px_raw: 480_000, sz_raw: 50_000_000 };
        s.no_ask_count = 2;
        s.no_asks[0] = BookLevel { px_raw: 500_000, sz_raw: 60_000_000 };
        s.no_asks[1] = BookLevel { px_raw: 510_000, sz_raw: 80_000_000 };

        let arb = check_complete_set_parity(&s, 1_800_000_000).expect("must find BuyCompleteSet");
        assert_eq!(arb.side, Hip4ParitySide::BuyCompleteSet);
        assert!(arb.max_sets_e6 >= 140_000_000, "must walk multiple levels: {}", arb.max_sets_e6);
        assert!(arb.net_profit_usd_e6 > 4_000_000, "must earn >$4 net profit: {}", arb.net_profit_usd_e6);
        assert!(arb.edge_bps > 200.0);

        let mut s2 = Hip4OutcomeState::default();
        s2.outcome_id = 53893;
        s2.expiry_unix = 2_000_000_000;
        s2.taker_fee_bps = 10;
        s2.yes_bid_count = 1;
        s2.yes_bids[0] = BookLevel { px_raw: 540_000, sz_raw: 100_000_000 };
        s2.no_bid_count = 1;
        s2.no_bids[0] = BookLevel { px_raw: 520_000, sz_raw: 100_000_000 };
        let arb2 = check_complete_set_parity(&s2, 1_800_000_000).expect("must find SellCompleteSet");
        assert_eq!(arb2.side, Hip4ParitySide::SellCompleteSet);
        assert!(arb2.net_profit_usd_e6 > 5_000_000);

        assert!(check_complete_set_parity(&s2, 2_000_000_001).is_none());
        s2.settled = true;
        assert_eq!(quote(&s2, true, U256::from(10_000_000u64)), U256::ZERO);
    }

    #[test]
    fn outcome_meta_parser_and_scalar_barrier_dislocation() {
        let desc = "high:49000|low:48000|perp:BTC|priceDescription:the Hyperliquid BTC perp trade (4h)|seconds:90|time:20261207-0800";
        let exp = parse_outcome_expiry_unix(desc);
        assert!(exp > 1_790_000_000 && exp < 1_810_000_000, "bad unix expiry: {exp}");
        let (has_b, cid, low, high, above) = parse_outcome_barrier(desc);
        assert!(has_b && cid > 0 && above);
        assert_eq!(low, 48_000_000_000);
        assert_eq!(high, 49_000_000_000);

        let mut s = Hip4OutcomeState::default();
        s.outcome_id = 61950;
        s.expiry_unix = exp;
        s.has_barrier = true;
        s.barrier_canonical_id = cid;
        s.barrier_low_px_raw = low;
        s.barrier_high_px_raw = high;
        s.yes_bid_count = 1;
        s.yes_bids[0] = BookLevel { px_raw: 400_000, sz_raw: 50_000_000 };
        s.yes_ask_count = 1;
        s.yes_asks[0] = BookLevel { px_raw: 420_000, sz_raw: 50_000_000 };

        let sig = check_barrier_dislocation(&s, 48_800_000_000, exp - 600, 500.0).expect("must detect scalar dislocation");
        assert!(sig.dislocation_bps > 3500.0);
    }
}
