//! HIP-3: Builder-Deployed Perpetuals (10 live DEXs: xyz, flx, vntl, hyna, km, abcd, cash, para, mkts, io).
//! - Canonical underlying linking (xyz:AAPL / km:AAPL / io:AAPL -> AAPL, xyz:SP500 / flx:USA500 / mkts:US500 -> SP500,
//!   hyna:XRP/ADA/BCH vs native HyperCore perps).
//! - Zero-alloc L2 quote/apply respecting builder-DEX halts & OI caps.
//! - Zero-alloc cross-HIP-3-DEX arb, HIP-3-vs-native-perp basis arb, mark-vs-oracle & funding dislocation scanners.
//! - Zero-alloc CoreWriter v1 (0x3333...3333) perp order & USD class transfer encoders.

use crate::dst::prng::Fnv64;
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::{Address, U256};
use super::univ3::{f64_to_u256, u256_to_f64};

const PX_SCALE: f64 = 1_000_000.0;
const BPS_DENOM: f64 = 10_000.0;
const CORE_WRITER_V1: u8 = 0x01;
pub const ACTION_LIMIT_ORDER: u8 = 1;
pub const ACTION_USD_CLASS_TRANSFER: u8 = 7;

/// Compute HyperCore HIP-3 global asset index: 100_000 + dex_index * 10_000 + local_idx.
#[inline]
pub const fn hip3_asset_id(dex: Hip3DexId, local_idx: u32) -> u32 {
    assert!(local_idx < HIP3_DEX_STRIDE);
    match dex {
        Hip3DexId::Native => local_idx,
        _ => HIP3_ASSET_BASE_IDX + (dex.dex_index() * HIP3_DEX_STRIDE) + local_idx,
    }
}

/// Canonicalize a HIP-3 or native perp market name (e.g. "xyz:AAPL", "flx:USA500", "hyna:XRP", "XRP")
/// into (canonical_symbol, deterministic_canonical_id).
pub fn canonicalize_symbol(raw_name: &str) -> (&str, u32) {
    let stripped = match raw_name.split_once(':') {
        Some((_, sym)) => sym,
        None => raw_name,
    };
    let canonical = match stripped {
        "SP500" | "USA500" | "US500" => "SP500",
        "XYZ100" | "NDX" | "NAS100" | "USTECH" => "NDX100",
        "GOLD" | "XAU" => "GOLD",
        "SILVER" | "XAG" => "SILVER",
        "CRUDE" | "WTI" | "CL" => "OIL",
        other => other,
    };
    (canonical, canonical_symbol_id(canonical))
}

/// Deterministic 32-bit FNV-1a ID for a canonical underlying symbol.
#[inline]
pub fn canonical_symbol_id(canonical: &str) -> u32 {
    let mut h = Fnv64::new();
    for &b in canonical.as_bytes() {
        h.write_u8(b.to_ascii_uppercase());
    }
    let full = h.finish();
    ((full ^ (full >> 32)) as u32).max(1)
}

/// Deterministic graph token address for a canonical underlying so all HIP-3 DEXs and native perps
/// automatically link to the same TokenId in PoolGraph (reusing HyperEVM addresses for HYPE/BTC/ETH).
#[inline]
pub fn canonical_underlying_address(canonical_sym: &str) -> Address {
    match canonical_sym {
        "HYPE" | "WHYPE" => addrs::WHYPE,
        "BTC" | "UBTC" => addrs::UBTC,
        "ETH" | "UETH" => addrs::UETH,
        _ => {
            let cid = canonical_symbol_id(canonical_sym);
            let mut bytes = [0u8; 20];
            bytes[0] = 0x33;
            bytes[1] = 0x01;
            bytes[16..20].copy_from_slice(&cid.to_be_bytes());
            Address::from(bytes)
        }
    }
}

/// Helper to construct a populated Hip3PerpState symbol buffer without heap allocation.
pub fn set_hip3_symbol(state: &mut Hip3PerpState, full_name: &str) {
    let bytes = full_name.as_bytes();
    let len = bytes.len().min(state.symbol.len());
    state.symbol = [0u8; 16];
    state.symbol[..len].copy_from_slice(&bytes[..len]);
    state.symbol_len = len as u8;
    let (_, cid) = canonicalize_symbol(full_name);
    state.canonical_id = cid;
}

pub fn hip3_symbol_str(state: &Hip3PerpState) -> &str {
    let len = (state.symbol_len as usize).min(state.symbol.len());
    core::str::from_utf8(&state.symbol[..len]).unwrap_or("?")
}

/// Remaining base OI headroom in human base units (f64::INFINITY if uncapped).
#[inline]
pub fn remaining_oi_base_human(state: &Hip3PerpState) -> f64 {
    if state.oi_cap_raw == 0 {
        return f64::INFINITY;
    }
    state.oi_cap_raw.saturating_sub(state.oi_raw) as f64 / PX_SCALE
}

/// Quote exact output across the HIP-3 perp L2 book in raw token units.
/// Respects builder-DEX halt flag and OI cap. Zero heap allocations.
pub fn quote(state: &Hip3PerpState, zero_for_one: bool, amount_in: U256) -> U256 {
    if state.halted || amount_in.is_zero() {
        return U256::ZERO;
    }
    let oi_rem = remaining_oi_base_human(state);
    if oi_rem <= 1e-12 {
        return U256::ZERO;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let quote_scale = 10f64.powi(state.quote_decimals as i32);

    if zero_for_one {
        let mut rem_base = (u256_to_f64(amount_in) / base_scale).min(oi_rem);
        let count = (state.bid_count as usize).min(MAX_BOOK_LEVELS);
        let mut quote_human = 0.0f64;

        for i in 0..count {
            if rem_base <= 1e-12 {
                break;
            }
            let lvl = &state.bids[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || sz <= 0.0 {
                continue;
            }
            let fill = rem_base.min(sz);
            quote_human += fill * px * fee_mult;
            rem_base -= fill;
        }
        f64_to_u256(quote_human * quote_scale)
    } else {
        let mut rem_quote = u256_to_f64(amount_in) / quote_scale;
        let mut rem_oi = oi_rem;
        let count = (state.ask_count as usize).min(MAX_BOOK_LEVELS);
        let mut base_human = 0.0f64;

        for i in 0..count {
            if rem_quote <= 1e-12 || rem_oi <= 1e-12 {
                break;
            }
            let lvl = &state.asks[i];
            let px = lvl.px_raw as f64 / PX_SCALE;
            let sz = lvl.sz_raw as f64 / PX_SCALE;
            if px <= 0.0 || sz <= 0.0 {
                continue;
            }
            let avail_base = sz.min(rem_oi);
            let max_quote = avail_base * px;
            let spend = rem_quote.min(max_quote);
            let fill_base = spend / px;
            base_human += fill_base * fee_mult;
            rem_quote -= spend;
            rem_oi = (rem_oi - fill_base).max(0.0);
        }
        f64_to_u256(base_human * base_scale)
    }
}

/// Top-of-book marginal spot rate in raw token units (0.0 if halted, OI-capped, or empty).
pub fn spot_rate(state: &Hip3PerpState, zero_for_one: bool) -> f64 {
    if state.halted || remaining_oi_base_human(state) <= 1e-12 {
        return 0.0;
    }
    let fee_mult = 1.0 - (state.taker_fee_bps as f64 / BPS_DENOM);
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
        bid_px * fee_mult * quote_scale / base_scale
    } else {
        let ask_px = if state.ask_count > 0 {
            state.asks[0].px_raw as f64 / PX_SCALE
        } else if state.mark_px_raw > 0 {
            state.mark_px_raw as f64 / PX_SCALE
        } else {
            return 0.0;
        };
        if ask_px <= 0.0 {
            return 0.0;
        }
        (fee_mult / ask_px) * base_scale / quote_scale
    }
}

/// Consume L2 book levels and update mark price & OI after swap execution. Zero alloc.
pub fn apply_swap(state: &mut Hip3PerpState, zero_for_one: bool, amount_in: U256, amount_out: U256) {
    if state.halted || amount_in.is_zero() || amount_out.is_zero() {
        return;
    }
    let base_scale = 10f64.powi(state.base_decimals as i32);
    let base_delta_e6 = if zero_for_one {
        ((u256_to_f64(amount_in) / base_scale) * PX_SCALE).max(0.0) as u64
    } else {
        ((u256_to_f64(amount_out) / base_scale) * PX_SCALE).max(0.0) as u64
    };
    super::consume_book_levels_pub(
        &mut state.bids,
        &mut state.bid_count,
        &mut state.asks,
        &mut state.ask_count,
        state.base_decimals,
        state.quote_decimals,
        zero_for_one,
        amount_in,
    );
    if state.bid_count > 0 && state.ask_count > 0 {
        state.mark_px_raw = (state.bids[0].px_raw + state.asks[0].px_raw) / 2;
    }
    let next_oi = state.oi_raw.saturating_add(base_delta_e6);
    state.oi_raw = if state.oi_cap_raw > 0 {
        next_oi.min(state.oi_cap_raw)
    } else {
        next_oi
    };
}

/// Mark-vs-oracle dislocation in bps. Positive = mark trading above oracle.
#[inline]
pub fn mark_oracle_dislocation_bps(state: &Hip3PerpState) -> f64 {
    if state.halted || state.oracle_px_raw == 0 || state.mark_px_raw == 0 {
        return 0.0;
    }
    let mark = state.mark_px_raw as f64;
    let oracle = state.oracle_px_raw as f64;
    ((mark - oracle) / oracle) * BPS_DENOM
}

/// Annualized funding rate in bps (hourly funding_rate_e8 * 8760 hours / 1e8 * 10_000).
#[inline]
pub fn annualized_funding_bps(state: &Hip3PerpState) -> f64 {
    (state.funding_rate_e8 as f64 / 1e8) * 8760.0 * BPS_DENOM
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hip3SignalKind {
    #[default]
    CrossDexArb = 0,
    NativeBasisArb = 1,
    MarkOracleDislocation = 2,
    FundingDislocation = 3,
}

/// Fixed-size zero-alloc HIP-3 arbitrage / dislocation signal.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hip3Signal {
    pub kind: Hip3SignalKind,
    pub buy_pool: PoolId,
    pub sell_pool: PoolId,
    pub buy_dex: Hip3DexId,
    pub sell_dex: Hip3DexId,
    pub canonical_id: u32,
    pub edge_bps: f64,
    pub buy_px_raw: u64,
    pub sell_px_raw: u64,
    pub max_size_base_e6: u64,
}

/// Pre-allocated fixed-capacity signal buffer. Zero heap allocations.
pub struct Hip3SignalSet {
    pub count: usize,
    pub entries: [Hip3Signal; MAX_HIP_SIGNALS],
}

impl Default for Hip3SignalSet {
    fn default() -> Self {
        Self::new()
    }
}

impl Hip3SignalSet {
    pub const fn new() -> Self {
        Self {
            count: 0,
            entries: [Hip3Signal {
                kind: Hip3SignalKind::CrossDexArb,
                buy_pool: PoolId(0),
                sell_pool: PoolId(0),
                buy_dex: Hip3DexId::Native,
                sell_dex: Hip3DexId::Native,
                canonical_id: 0,
                edge_bps: 0.0,
                buy_px_raw: 0,
                sell_px_raw: 0,
                max_size_base_e6: 0,
            }; MAX_HIP_SIGNALS],
        }
    }

    pub fn clear(&mut self) {
        self.count = 0;
    }

    #[inline]
    pub fn push(&mut self, sig: Hip3Signal) {
        if self.count < MAX_HIP_SIGNALS {
            self.entries[self.count] = sig;
            self.count += 1;
        }
    }
}

/// Scan the PoolGraph for ALL HIP-3 opportunities in a single zero-allocation pass:
/// 1. Cross-HIP-3-DEX arbitrage (same canonical_id, different dex_id)
/// 2. HIP-3 vs native HyperCorePerp basis arbitrage (same token0)
/// 3. Mark-vs-oracle dislocation (|mark - oracle| / oracle >= min_oracle_bps)
/// 4. Extreme funding dislocation (|annualized_funding| >= min_funding_apr_bps)
pub fn scan_hip3_opportunities(
    graph: &PoolGraph,
    min_arb_bps: f64,
    min_oracle_bps: f64,
    min_funding_apr_bps: f64,
    out: &mut Hip3SignalSet,
) {
    out.clear();
    let n = graph.pool_count.min(MAX_POOLS);

    let mut hip3_pools = [0u16; MAX_POOLS];
    let mut hip3_count = 0usize;
    let mut native_pools = [0u16; MAX_POOLS];
    let mut native_count = 0usize;

    for i in 0..n {
        if let Some(p) = &graph.pools[i] {
            match &p.data {
                PoolData::Hip3Perp(s) if !s.halted => {
                    hip3_pools[hip3_count] = i as u16;
                    hip3_count += 1;
                }
                PoolData::HyperCorePerp(_) => {
                    native_pools[native_count] = i as u16;
                    native_count += 1;
                }
                _ => {}
            }
        }
    }

    // 1. Single-pool mark-vs-oracle & funding dislocation checks
    for idx_a in 0..hip3_count {
        let pa = hip3_pools[idx_a] as usize;
        let PoolData::Hip3Perp(sa) = &graph.pools[pa].as_ref().unwrap().data else { continue };

        let mo_bps = mark_oracle_dislocation_bps(sa);
        if mo_bps.abs() >= min_oracle_bps {
            out.push(Hip3Signal {
                kind: Hip3SignalKind::MarkOracleDislocation,
                buy_pool: PoolId(pa as u16),
                sell_pool: PoolId(pa as u16),
                buy_dex: sa.dex_id,
                sell_dex: sa.dex_id,
                canonical_id: sa.canonical_id,
                edge_bps: mo_bps,
                buy_px_raw: sa.oracle_px_raw,
                sell_px_raw: sa.mark_px_raw,
                max_size_base_e6: if sa.bid_count > 0 { sa.bids[0].sz_raw } else { 0 },
            });
        }

        let fund_apr = annualized_funding_bps(sa);
        if fund_apr.abs() >= min_funding_apr_bps {
            out.push(Hip3Signal {
                kind: Hip3SignalKind::FundingDislocation,
                buy_pool: PoolId(pa as u16),
                sell_pool: PoolId(pa as u16),
                buy_dex: sa.dex_id,
                sell_dex: sa.dex_id,
                canonical_id: sa.canonical_id,
                edge_bps: fund_apr,
                buy_px_raw: sa.mark_px_raw,
                sell_px_raw: sa.oracle_px_raw,
                max_size_base_e6: if sa.bid_count > 0 { sa.bids[0].sz_raw } else { 0 },
            });
        }
    }

    // 2. Cross-HIP-3-DEX arb (same canonical_id, different dex_id)
    for ia in 0..hip3_count {
        let pa = hip3_pools[ia] as usize;
        let entry_a = graph.pools[pa].as_ref().unwrap();
        let PoolData::Hip3Perp(sa) = &entry_a.data else { continue };
        if sa.bid_count == 0 || sa.ask_count == 0 || remaining_oi_base_human(sa) <= 1e-12 {
            continue;
        }
        for ib in (ia + 1)..hip3_count {
            let pb = hip3_pools[ib] as usize;
            let entry_b = graph.pools[pb].as_ref().unwrap();
            let PoolData::Hip3Perp(sb) = &entry_b.data else { continue };
            if sa.canonical_id == 0 || sa.canonical_id != sb.canonical_id || sa.dex_id == sb.dex_id {
                continue;
            }
            if sb.bid_count == 0 || sb.ask_count == 0 || remaining_oi_base_human(sb) <= 1e-12 {
                continue;
            }
            let mid_a = (sa.bids[0].px_raw as f64 + sa.asks[0].px_raw as f64) * 0.5;
            let mid_b = (sb.bids[0].px_raw as f64 + sb.asks[0].px_raw as f64) * 0.5;
            if mid_a <= 0.0 || mid_b <= 0.0 {
                continue;
            }
            let ratio = mid_a / mid_b;
            if !(0.5..=2.0).contains(&ratio) {
                continue;
            }

            let total_fee = (sa.taker_fee_bps + sb.taker_fee_bps) as f64;
            let ask_a = sa.asks[0].px_raw as f64;
            let bid_b = sb.bids[0].px_raw as f64;
            let edge_ab = ((bid_b - ask_a) / ask_a) * BPS_DENOM - total_fee;
            if edge_ab >= min_arb_bps {
                out.push(Hip3Signal {
                    kind: Hip3SignalKind::CrossDexArb,
                    buy_pool: PoolId(pa as u16),
                    sell_pool: PoolId(pb as u16),
                    buy_dex: sa.dex_id,
                    sell_dex: sb.dex_id,
                    canonical_id: sa.canonical_id,
                    edge_bps: edge_ab,
                    buy_px_raw: sa.asks[0].px_raw,
                    sell_px_raw: sb.bids[0].px_raw,
                    max_size_base_e6: sa.asks[0].sz_raw.min(sb.bids[0].sz_raw),
                });
            }

            let ask_b = sb.asks[0].px_raw as f64;
            let bid_a = sa.bids[0].px_raw as f64;
            let edge_ba = ((bid_a - ask_b) / ask_b) * BPS_DENOM - total_fee;
            if edge_ba >= min_arb_bps {
                out.push(Hip3Signal {
                    kind: Hip3SignalKind::CrossDexArb,
                    buy_pool: PoolId(pb as u16),
                    sell_pool: PoolId(pa as u16),
                    buy_dex: sb.dex_id,
                    sell_dex: sa.dex_id,
                    canonical_id: sa.canonical_id,
                    edge_bps: edge_ba,
                    buy_px_raw: sb.asks[0].px_raw,
                    sell_px_raw: sa.bids[0].px_raw,
                    max_size_base_e6: sb.asks[0].sz_raw.min(sa.bids[0].sz_raw),
                });
            }
        }
    }

    // 3. HIP-3 vs Native HyperCorePerp basis arb (linked by shared token0)
    for ia in 0..hip3_count {
        let pa = hip3_pools[ia] as usize;
        let entry_a = graph.pools[pa].as_ref().unwrap();
        let PoolData::Hip3Perp(sa) = &entry_a.data else { continue };
        if sa.bid_count == 0 || sa.ask_count == 0 || remaining_oi_base_human(sa) <= 1e-12 {
            continue;
        }
        for inat in 0..native_count {
            let pn = native_pools[inat] as usize;
            let entry_n = graph.pools[pn].as_ref().unwrap();
            if entry_a.token0 != entry_n.token0 {
                continue;
            }
            let PoolData::HyperCorePerp(sn) = &entry_n.data else { continue };
            if sn.bid_count == 0 || sn.ask_count == 0 {
                continue;
            }
            let total_fee = (sa.taker_fee_bps + sn.taker_fee_bps) as f64;

            let ask_a = sa.asks[0].px_raw as f64;
            let bid_n = sn.bids[0].px_raw as f64;
            let edge_an = ((bid_n - ask_a) / ask_a) * BPS_DENOM - total_fee;
            if edge_an >= min_arb_bps {
                out.push(Hip3Signal {
                    kind: Hip3SignalKind::NativeBasisArb,
                    buy_pool: PoolId(pa as u16),
                    sell_pool: PoolId(pn as u16),
                    buy_dex: sa.dex_id,
                    sell_dex: Hip3DexId::Native,
                    canonical_id: sa.canonical_id,
                    edge_bps: edge_an,
                    buy_px_raw: sa.asks[0].px_raw,
                    sell_px_raw: sn.bids[0].px_raw,
                    max_size_base_e6: sa.asks[0].sz_raw.min(sn.bids[0].sz_raw),
                });
            }

            let ask_n = sn.asks[0].px_raw as f64;
            let bid_a = sa.bids[0].px_raw as f64;
            let edge_na = ((bid_a - ask_n) / ask_n) * BPS_DENOM - total_fee;
            if edge_na >= min_arb_bps {
                out.push(Hip3Signal {
                    kind: Hip3SignalKind::NativeBasisArb,
                    buy_pool: PoolId(pn as u16),
                    sell_pool: PoolId(pa as u16),
                    buy_dex: Hip3DexId::Native,
                    sell_dex: sa.dex_id,
                    canonical_id: sa.canonical_id,
                    edge_bps: edge_na,
                    buy_px_raw: sn.asks[0].px_raw,
                    sell_px_raw: sa.bids[0].px_raw,
                    max_size_base_e6: sn.asks[0].sz_raw.min(sa.bids[0].sz_raw),
                });
            }
        }
    }
}

/// Encode CoreWriter v1 LimitOrder raw action for HIP-3 perp (or spot/native perp/HIP-4).
/// Total = 4 + 7*32 = 228 bytes. Zero heap allocations.
pub fn encode_corewriter_limit_order(
    asset_idx: u32,
    is_buy: bool,
    limit_px_raw: u64,
    sz_raw: u64,
    reduce_only: bool,
    tif: u8,
    cloid: u128,
) -> [u8; 228] {
    let mut buf = [0u8; 228];
    buf[0] = CORE_WRITER_V1;
    buf[3] = ACTION_LIMIT_ORDER;
    write_limit_order_abi(&mut buf[4..228], asset_idx, is_buy, limit_px_raw, sz_raw, reduce_only, tif, cloid);
    buf
}

/// Encode FlashArbHL Step.extra for CoreWriter LimitOrder: [ACTION_LIMIT_ORDER (1B)][7*32 ABI words] = 225 bytes.
pub fn encode_step_extra_limit_order(
    asset_idx: u32,
    is_buy: bool,
    limit_px_raw: u64,
    sz_raw: u64,
    reduce_only: bool,
    tif: u8,
    cloid: u128,
) -> [u8; 225] {
    let mut buf = [0u8; 225];
    buf[0] = ACTION_LIMIT_ORDER;
    write_limit_order_abi(&mut buf[1..225], asset_idx, is_buy, limit_px_raw, sz_raw, reduce_only, tif, cloid);
    buf
}

#[inline]
fn write_limit_order_abi(
    out: &mut [u8],
    asset_idx: u32,
    is_buy: bool,
    limit_px_raw: u64,
    sz_raw: u64,
    reduce_only: bool,
    tif: u8,
    cloid: u128,
) {
    assert_eq!(out.len(), 224);
    out[28..32].copy_from_slice(&asset_idx.to_be_bytes());
    out[63] = if is_buy { 1 } else { 0 };
    out[88..96].copy_from_slice(&limit_px_raw.to_be_bytes());
    out[120..128].copy_from_slice(&sz_raw.to_be_bytes());
    out[159] = if reduce_only { 1 } else { 0 };
    out[191] = tif;
    out[208..224].copy_from_slice(&cloid.to_be_bytes());
}

/// Encode CoreWriter v1 UsdClassTransfer raw action (Spot <-> Perp / HIP-3 DEX margin).
/// Total = 4 + 2*32 = 68 bytes. Zero heap allocations.
pub fn encode_corewriter_usd_class_transfer(ntl_raw: u64, to_perp: bool) -> [u8; 68] {
    let mut buf = [0u8; 68];
    buf[0] = CORE_WRITER_V1;
    buf[3] = ACTION_USD_CLASS_TRANSFER;
    buf[28..36].copy_from_slice(&ntl_raw.to_be_bytes());
    buf[67] = if to_perp { 1 } else { 0 };
    buf
}

/// Encode FlashArbHL Step.extra for CoreWriter UsdClassTransfer: [ACTION_USD_CLASS_TRANSFER (1B)][2*32 ABI words] = 65 bytes.
pub fn encode_step_extra_usd_class_transfer(ntl_raw: u64, to_perp: bool) -> [u8; 65] {
    let mut buf = [0u8; 65];
    buf[0] = ACTION_USD_CLASS_TRANSFER;
    buf[25..33].copy_from_slice(&ntl_raw.to_be_bytes());
    buf[64] = if to_perp { 1 } else { 0 };
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_linking_across_hip3_dexs_and_native() {
        let (s1, id1) = canonicalize_symbol("xyz:AAPL");
        let (s2, id2) = canonicalize_symbol("km:AAPL");
        let (s3, id3) = canonicalize_symbol("io:AAPL");
        assert_eq!(s1, "AAPL");
        assert_eq!(s2, "AAPL");
        assert_eq!(s3, "AAPL");
        assert_eq!(id1, id2);
        assert_eq!(id2, id3);

        let (sp1, spid1) = canonicalize_symbol("xyz:SP500");
        let (sp2, spid2) = canonicalize_symbol("flx:USA500");
        let (sp3, spid3) = canonicalize_symbol("mkts:US500");
        assert_eq!(sp1, "SP500");
        assert_eq!(sp2, "SP500");
        assert_eq!(sp3, "SP500");
        assert_eq!(spid1, spid2);
        assert_eq!(spid2, spid3);

        let (x1, xid1) = canonicalize_symbol("hyna:XRP");
        let (x2, xid2) = canonicalize_symbol("XRP");
        assert_eq!(x1, "XRP");
        assert_eq!(x2, "XRP");
        assert_eq!(xid1, xid2);
    }

    #[test]
    fn halted_and_oi_capped_hip3_respect_bounds() {
        let mut s = Hip3PerpState::default();
        s.dex_id = Hip3DexId::Xyz;
        s.asset_idx = hip3_asset_id(Hip3DexId::Xyz, 1);
        s.base_decimals = 8;
        s.quote_decimals = 6;
        s.taker_fee_bps = 5;
        s.bid_count = 1;
        s.bids[0] = BookLevel { px_raw: 200_000_000, sz_raw: 10_000_000 };
        s.ask_count = 1;
        s.asks[0] = BookLevel { px_raw: 200_100_000, sz_raw: 10_000_000 };
        s.oi_raw = 9_000_000;
        s.oi_cap_raw = 10_000_000;

        let out = quote(&s, true, U256::from(500_000_000u64));
        assert!(out > U256::from(199_000_000u64) && out <= U256::from(200_000_000u64), "OI cap must bound quote: {out}");

        s.halted = true;
        assert_eq!(quote(&s, true, U256::from(100_000_000u64)), U256::ZERO);
        assert_eq!(spot_rate(&s, true), 0.0);
    }

    #[test]
    fn cross_dex_and_native_basis_scanner() {
        let mut g = PoolGraph::new_boxed();
        let usdc = g.add_token(addrs::USDC, 6, b"USDC");
        let aapl = g.add_token(canonical_underlying_address("AAPL"), 8, b"AAPL");
        let xrp = g.add_token(canonical_underlying_address("XRP"), 8, b"XRP");

        let mut xyz_aapl = Hip3PerpState::default();
        xyz_aapl.dex_id = Hip3DexId::Xyz;
        set_hip3_symbol(&mut xyz_aapl, "xyz:AAPL");
        xyz_aapl.taker_fee_bps = 5;
        xyz_aapl.mark_px_raw = 230_000_000;
        xyz_aapl.oracle_px_raw = 229_000_000;
        xyz_aapl.bid_count = 1;
        xyz_aapl.bids[0] = BookLevel { px_raw: 229_900_000, sz_raw: 10_000_000 };
        xyz_aapl.ask_count = 1;
        xyz_aapl.asks[0] = BookLevel { px_raw: 230_000_000, sz_raw: 10_000_000 };

        let mut io_aapl = Hip3PerpState::default();
        io_aapl.dex_id = Hip3DexId::Io;
        set_hip3_symbol(&mut io_aapl, "io:AAPL");
        io_aapl.taker_fee_bps = 5;
        io_aapl.mark_px_raw = 231_500_000;
        io_aapl.oracle_px_raw = 231_500_000;
        io_aapl.bid_count = 1;
        io_aapl.bids[0] = BookLevel { px_raw: 231_500_000, sz_raw: 8_000_000 };
        io_aapl.ask_count = 1;
        io_aapl.asks[0] = BookLevel { px_raw: 231_600_000, sz_raw: 8_000_000 };

        let mut hyna_xrp = Hip3PerpState::default();
        hyna_xrp.dex_id = Hip3DexId::Hyna;
        set_hip3_symbol(&mut hyna_xrp, "hyna:XRP");
        hyna_xrp.taker_fee_bps = 5;
        hyna_xrp.mark_px_raw = 1_400_000;
        hyna_xrp.oracle_px_raw = 1_400_000;
        hyna_xrp.bid_count = 1;
        hyna_xrp.bids[0] = BookLevel { px_raw: 1_405_000, sz_raw: 1_000_000_000 };
        hyna_xrp.ask_count = 1;
        hyna_xrp.asks[0] = BookLevel { px_raw: 1_410_000, sz_raw: 1_000_000_000 };

        let mut native_xrp = HyperCorePerpState::default();
        native_xrp.base_decimals = 8;
        native_xrp.quote_decimals = 6;
        native_xrp.taker_fee_bps = 4;
        native_xrp.mark_px_raw = 1_360_000;
        native_xrp.oracle_px_raw = 1_360_000;
        native_xrp.bid_count = 1;
        native_xrp.bids[0] = BookLevel { px_raw: 1_359_000, sz_raw: 1_000_000_000 };
        native_xrp.ask_count = 1;
        native_xrp.asks[0] = BookLevel { px_raw: 1_361_000, sz_raw: 1_000_000_000 };

        g.add_pool(PoolEntry { address: Address::with_last_byte(0xE1), token0: aapl, token1: usdc, data: PoolData::Hip3Perp(xyz_aapl) });
        g.add_pool(PoolEntry { address: Address::with_last_byte(0xE2), token0: aapl, token1: usdc, data: PoolData::Hip3Perp(io_aapl) });
        g.add_pool(PoolEntry { address: Address::with_last_byte(0xE3), token0: xrp, token1: usdc, data: PoolData::Hip3Perp(hyna_xrp) });
        g.add_pool(PoolEntry { address: Address::with_last_byte(0xE4), token0: xrp, token1: usdc, data: PoolData::HyperCorePerp(native_xrp) });

        let mut signals = Hip3SignalSet::new();
        scan_hip3_opportunities(&g, 5.0, 20.0, 2500.0, &mut signals);

        let has_cross = (0..signals.count).any(|i| signals.entries[i].kind == Hip3SignalKind::CrossDexArb);
        let has_native = (0..signals.count).any(|i| signals.entries[i].kind == Hip3SignalKind::NativeBasisArb);
        let has_oracle = (0..signals.count).any(|i| signals.entries[i].kind == Hip3SignalKind::MarkOracleDislocation);
        assert!(has_cross, "must detect xyz:AAPL vs io:AAPL cross-DEX arb");
        assert!(has_native, "must detect hyna:XRP vs native XRP basis arb");
        assert!(has_oracle, "must detect xyz:AAPL mark-vs-oracle dislocation");
    }
}
