//! Same-Chain HyperEVM AMM <-> HyperCore L1 BBO Spread Scanner & SwapAndSpotSend Planner (chain 999).
//!
//! Compares live HyperCore L1 spot order books (via public /info l2Book)
//! against live HyperEVM chain 999 DEX pools (V3 / Algebra / Solidly / V2 / CustomPMM / Valantis / BalV3
//! sampled via block-pinned Multicall3 with initialized ticks + real ERC-20 balance caps).
//!
//! Fixes:
//! - Walks real initialized V3/Algebra ticks (`tick_count > 0`) instead of single-tick virtual liquidity.
//! - Caps every pool quote by actual ERC-20 `balanceOf(pool)`, permanently auto-quarantining
//!   stuck/empty pools like `0xe4919984...` (phantom +315 bps bug).
//! - Adds `SwapAndSpotSend` atomic planner: HyperEVM DEX swap + CoreWriter action=6 (SpotSend) via
//!   `FlashArbHL.executeSwapAndSpotSend` + direct HyperCore L1 ALO/IOC hedge order.

use super::discovery::{
    Call3, balanceOfCall, discover_with_seeds, multicall3_at, rpc_call,
};
use crate::{
    cross_chain::{
        planner::{l2_vwap_buy, l2_vwap_sell},
        quote::{LIVE_MAKER_ALO_BPS, LIVE_TAKER_BPS, QUOTE_NOTIONALS_USD},
        shadow::parse_l2_levels,
    },
    graph::PoolGraph,
    limits::addrs,
    types::{PoolData, PoolId},
    venues::{
        algebra,
        balance_cap::{
            PoolBalanceRegistry, cap_output_global, is_global_pool_quarantined,
            is_known_stuck_pool, quarantine_global_pool, record_global_pool_balance,
        },
        encode::{
            PackedStepKind, PackedSwapStep, encode_execute_swap_and_spot_send,
        },
        oracle::{HYPE_USDC, HYPE_USDT, WOO},
        solidly,
        univ2,
        univ3::{self, f64_to_u256, u256_to_f64},
    },
};
use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::SolCall;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Write,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HL_INFO_URL: &str = "https://api.hyperliquid.xyz/info";
const DEFAULT_EVM_GAS_UNITS: u64 = 220_000;
const BPS_DENOM: f64 = 10_000.0;

const USOL_ADDR: Address = address!("0x068f321fa8fb9f0d135f290ef6a3e2813e1c8a29");
const PURR_ADDR: Address = address!("0x9b498c3c8a0b8cd8ba1d9851d40d186f1872b44e");
const KHYPE_ADDR: Address = address!("0xfd739d4e423301ce9385c1fb8850539d657c296d");
const USDH_ADDR: Address = address!("0x111111a1a0667d36bd57c0a9f569b98057111111");

#[derive(Clone, Copy, Debug)]
pub struct CoreEvmAsset {
    pub symbol: &'static str,
    /// HyperCore spot coin identifier for l2Book (e.g. "@107" for HYPE/USDC).
    pub core_coin: &'static str,
    pub evm_token: Address,
    pub decimals: u8,
    /// HyperCore L1 spot token index for CoreWriter action=6 (SpotSend).
    pub hl_token_id: u64,
    /// HyperCore L1 spot wei decimals (e.g. 8 for HYPE/UBTC/UETH/USDC spot wei).
    pub hl_wei_decimals: u8,
}

pub const CORE_EVM_ASSETS: &[CoreEvmAsset] = &[
    CoreEvmAsset { symbol: "WHYPE", core_coin: "@107", evm_token: addrs::WHYPE, decimals: 18, hl_token_id: 150, hl_wei_decimals: 8 },
    CoreEvmAsset { symbol: "UBTC", core_coin: "@142", evm_token: addrs::UBTC, decimals: 8, hl_token_id: 197, hl_wei_decimals: 8 },
    CoreEvmAsset { symbol: "UETH", core_coin: "@151", evm_token: addrs::UETH, decimals: 18, hl_token_id: 221, hl_wei_decimals: 8 },
    CoreEvmAsset { symbol: "USOL", core_coin: "@156", evm_token: USOL_ADDR, decimals: 9, hl_token_id: 254, hl_wei_decimals: 8 },
    CoreEvmAsset { symbol: "PURR", core_coin: "PURR/USDC", evm_token: PURR_ADDR, decimals: 18, hl_token_id: 1, hl_wei_decimals: 5 },
    CoreEvmAsset { symbol: "kHYPE", core_coin: "@336", evm_token: KHYPE_ADDR, decimals: 18, hl_token_id: 336, hl_wei_decimals: 8 },
];

/// Map an EVM token address to its HyperCore L1 spot token ID & L1 wei decimals.
pub fn hl_spot_token_meta(token: Address) -> Option<(u64, u8)> {
    if token == addrs::USDC {
        return Some((0, 8));
    }
    CORE_EVM_ASSETS
        .iter()
        .find(|a| a.evm_token == token)
        .map(|a| (a.hl_token_id, a.hl_wei_decimals))
}

#[derive(Clone, Debug, Serialize)]
pub struct CoreEvmSpreadObs {
    pub tick: usize,
    pub time_ms: u64,
    pub evm_block: u64,
    pub symbol: String,
    pub core_coin: String,
    pub pool: String,
    pub pool_kind: &'static str,
    pub quote_token: &'static str,
    pub pool_fee_bps: f64,
    pub direction: &'static str,
    pub target_notional_usd: f64,
    pub core_bid: f64,
    pub core_ask: f64,
    pub core_exec_vwap: f64,
    pub evm_spot_usd: f64,
    pub evm_exec_usd: f64,
    pub gross_spread_bps: f64,
    pub evm_gas_usd: f64,
    pub net_taker_bps: f64,
    pub net_taker_usd: f64,
    pub net_maker_alo_bps: f64,
    pub net_maker_alo_usd: f64,
    pub settlement_note: &'static str,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CoreEvmSummary {
    pub ticks: usize,
    pub observations: usize,
    pub positive_taker_obs: usize,
    pub positive_maker_obs: usize,
    pub best_taker_bps: f64,
    pub best_maker_bps: f64,
    pub best_taker_usd: f64,
    pub best_maker_usd: f64,
    pub best_asset: String,
    pub quarantined_pools: usize,
    pub per_asset_best_maker_bps: HashMap<String, f64>,
    pub per_asset_best_taker_bps: HashMap<String, f64>,
}

// ============================================================================
// Atomic SwapAndSpotSend + HyperCore L1 ALO/IOC Hedge Planner
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum HyperCoreTif {
    /// Add-Liquidity-Only maker post-only order (1.5 bps fee).
    Alo,
    /// Immediate-Or-Cancel taker hedge order (4.5 bps fee).
    Ioc,
}

#[derive(Clone, Debug, Serialize)]
pub struct HyperCoreHedgeOrder {
    pub coin: String,
    pub is_buy: bool,
    pub limit_px_usd: f64,
    pub size_base: f64,
    pub tif: HyperCoreTif,
    pub reduce_only: bool,
    pub expected_fee_bps: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SwapAndSpotSendPlan {
    pub symbol: String,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub expected_evm_out: U256,
    pub l1_destination: Address,
    pub hl_token_id: u64,
    pub spot_send_wei: u64,
    /// ABI-encoded `FlashArbHL.executeSwapAndSpotSend(...)` calldata.
    pub evm_calldata: Bytes,
    /// Paired direct HyperCore L1 hedge order (ALO or IOC).
    pub core_hedge: HyperCoreHedgeOrder,
    pub gross_spread_bps: f64,
    pub net_profit_bps: f64,
    pub net_profit_usd: f64,
}

/// Convert an EVM ERC-20 amount (with `evm_decimals`) to HyperCore L1 `spotSendWei`
/// (u64 scaled by `10^hl_wei_decimals`), rounding down so SpotSend never reverts on dust.
pub fn evm_amount_to_spot_send_wei(amount: U256, evm_decimals: u8, hl_wei_decimals: u8) -> Option<u64> {
    if amount.is_zero() {
        return None;
    }
    let scaled = if evm_decimals >= hl_wei_decimals {
        let diff = (evm_decimals - hl_wei_decimals) as u32;
        amount / U256::from(10u128.pow(diff))
    } else {
        let diff = (hl_wei_decimals - evm_decimals) as u32;
        amount.checked_mul(U256::from(10u128.pow(diff)))?
    };
    let v: u64 = scaled.try_into().ok()?;
    (v > 0).then_some(v)
}

/// Map a `PoolGraph` pool entry into a canonical `PackedSwapStep`.
pub fn pool_to_packed_step(
    g: &PoolGraph,
    pool_idx: usize,
    zero_for_one: bool,
) -> Option<PackedSwapStep> {
    let p = g.pool(PoolId(pool_idx as u16));
    let t0 = g.tokens[p.token0.0 as usize].address;
    let t1 = g.tokens[p.token1.0 as usize].address;
    let (tin, tout) = if zero_for_one { (t0, t1) } else { (t1, t0) };
    match p.data {
        PoolData::UniV2(s) => Some(PackedSwapStep::v2(p.address, tin, tout, zero_for_one, s.fee_ppm)),
        PoolData::UniV3(s) => Some(PackedSwapStep::v3(p.address, tin, tout, zero_for_one, s.fee_ppm)),
        PoolData::AlgebraV3(s) => Some(PackedSwapStep::algebra(p.address, tin, tout, zero_for_one, s.dynamic_fee_ppm)),
        PoolData::Solidly(s) => Some(PackedSwapStep::solidly(p.address, tin, tout, zero_for_one, s.stable, s.fee_ppm)),
        PoolData::Erc4626(_) => Some(PackedSwapStep {
            kind: PackedStepKind::Erc4626,
            pool: p.address,
            token_in: tin,
            token_out: tout,
            zero_for_one,
            is_stable: false,
            fee_ppm: 0,
        }),
        PoolData::Quoted(_) => {
            if p.address == HYPE_USDC || p.address == HYPE_USDT {
                Some(PackedSwapStep::custom_pmm(p.address, tin, tout))
            } else if p.address == WOO {
                Some(PackedSwapStep::woofi(p.address, tin, tout))
            } else {
                Some(PackedSwapStep::valantis_stex(p.address, tin, tout, zero_for_one))
            }
        }
        _ => None,
    }
}

/// Plan an atomic HyperEVM DEX swap + CoreWriter action=6 (SpotSend) + direct HyperCore L1 ALO/IOC hedge.
#[allow(clippy::too_many_arguments)]
pub fn plan_swap_and_spot_send(
    g: &PoolGraph,
    caps: Option<&PoolBalanceRegistry>,
    pool_idx: usize,
    asset: &CoreEvmAsset,
    notional_usd: f64,
    buy_on_evm: bool,
    core_exec_vwap: f64,
    hype_usd: f64,
    evm_gas_usd: f64,
    l1_destination: Address,
    tif: HyperCoreTif,
) -> Option<SwapAndSpotSendPlan> {
    if l1_destination.is_zero() || !(notional_usd > 0.0 && core_exec_vwap > 0.0) {
        return None;
    }
    let (_spot_usd, evm_exec_usd, _fee_bps, _kind, _q_lbl) =
        quote_evm_pool_usd_with_caps(g, caps, pool_idx, asset.evm_token, notional_usd, buy_on_evm, hype_usd)?;

    let gross_bps = if buy_on_evm {
        (core_exec_vwap / evm_exec_usd - 1.0) * BPS_DENOM
    } else {
        (evm_exec_usd / core_exec_vwap - 1.0) * BPS_DENOM
    };
    let core_fee_bps = match tif {
        HyperCoreTif::Alo => LIVE_MAKER_ALO_BPS,
        HyperCoreTif::Ioc => LIVE_TAKER_BPS,
    };
    let gas_bps = evm_gas_usd / notional_usd * BPS_DENOM;
    let net_bps = gross_bps - core_fee_bps - gas_bps;
    if net_bps <= 0.0 {
        return None;
    }

    let p = g.pool(PoolId(pool_idx as u16));
    let t0 = g.tokens[p.token0.0 as usize];
    let t1 = g.tokens[p.token1.0 as usize];
    let base_is_t0 = t0.address == asset.evm_token;
    if !base_is_t0 && t1.address != asset.evm_token {
        return None;
    }
    // If buy_on_evm: we pay quote token on EVM to receive base token (asset), then SpotSend base to L1 & sell on L1.
    // If !buy_on_evm: we sell base token on EVM to receive quote token (USDC), then SpotSend USDC to L1 & buy base on L1.
    let zero_for_one = if buy_on_evm { !base_is_t0 } else { base_is_t0 };
    let step = pool_to_packed_step(g, pool_idx, zero_for_one)?;

    let (in_dec, out_dec, in_usd_px) = if zero_for_one {
        let px = if base_is_t0 { evm_exec_usd } else if t0.address == addrs::WHYPE { hype_usd } else { 1.0 };
        (t0.decimals, t1.decimals, px)
    } else {
        let px = if !base_is_t0 { evm_exec_usd } else if t1.address == addrs::WHYPE { hype_usd } else { 1.0 };
        (t1.decimals, t0.decimals, px)
    };
    if !(in_usd_px > 0.0 && in_usd_px.is_finite()) {
        return None;
    }
    let amount_in = f64_to_u256((notional_usd / in_usd_px) * 10f64.powi(in_dec as i32));
    if amount_in.is_zero() {
        return None;
    }

    let expected_evm_out = quote_pool_exact_capped(g, caps, pool_idx, zero_for_one, amount_in)?;
    let (hl_token_id, hl_wei_dec) = hl_spot_token_meta(step.token_out)?;
    // Apply 20 bps slippage buffer on SpotSend amount so slight block-time output drift never reverts SpotSend.
    let safe_send_amt = expected_evm_out.saturating_mul(U256::from(9980u64)) / U256::from(10_000u64);
    let spot_send_wei = evm_amount_to_spot_send_wei(safe_send_amt, out_dec, hl_wei_dec)?;

    let evm_calldata = encode_execute_swap_and_spot_send(
        &[step],
        step.token_in,
        amount_in,
        l1_destination,
        hl_token_id,
        spot_send_wei,
    )
    .ok()?;

    let size_base = notional_usd / core_exec_vwap;
    let limit_px_usd = match (buy_on_evm, tif) {
        (true, HyperCoreTif::Alo) => core_exec_vwap * 1.0001,  // post passive ask at/above VWAP
        (true, HyperCoreTif::Ioc) => core_exec_vwap * 0.9990,  // cross bid aggressively within 10 bps
        (false, HyperCoreTif::Alo) => core_exec_vwap * 0.9999, // post passive bid at/below VWAP
        (false, HyperCoreTif::Ioc) => core_exec_vwap * 1.0010, // cross ask aggressively within 10 bps
    };

    Some(SwapAndSpotSendPlan {
        symbol: asset.symbol.to_string(),
        pool: p.address,
        token_in: step.token_in,
        token_out: step.token_out,
        amount_in,
        expected_evm_out,
        l1_destination,
        hl_token_id,
        spot_send_wei,
        evm_calldata,
        core_hedge: HyperCoreHedgeOrder {
            coin: asset.core_coin.to_string(),
            is_buy: !buy_on_evm,
            limit_px_usd,
            size_base,
            tif,
            reduce_only: false,
            expected_fee_bps: core_fee_bps,
        },
        gross_spread_bps: gross_bps,
        net_profit_bps: net_bps,
        net_profit_usd: notional_usd * net_bps / BPS_DENOM,
    })
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn is_usd_stable(addr: Address) -> Option<&'static str> {
    if addr == addrs::USDC {
        Some("USDC")
    } else if addr == addrs::USDT0 {
        Some("USDT0")
    } else if addr == USDH_ADDR {
        Some("USDH")
    } else {
        None
    }
}

/// Exact pool output quote with real initialized tick walk AND real ERC-20 balance cap check.
/// Returns `None` if the pool is quarantined, exhausts hydrated ticks, or exceeds real ERC-20 balance.
fn quote_pool_exact_capped(
    g: &PoolGraph,
    caps: Option<&PoolBalanceRegistry>,
    pool_idx: usize,
    zero_for_one: bool,
    amount_in: U256,
) -> Option<U256> {
    let p = g.pool(PoolId(pool_idx as u16));
    if is_known_stuck_pool(p.address) {
        return None;
    }
    if let Some(reg) = caps {
        if reg.is_quarantined(p.address) {
            return None;
        }
    } else if is_global_pool_quarantined(p.address) {
        return None;
    }

    let raw_out = match &p.data {
        PoolData::UniV3(s) => univ3::quote(s, zero_for_one, amount_in),
        PoolData::AlgebraV3(s) => algebra::quote(s, zero_for_one, amount_in),
        PoolData::UniV2(s) => univ2::quote(s, zero_for_one, amount_in),
        PoolData::Solidly(s) => solidly::quote(s, zero_for_one, amount_in),
        PoolData::Quoted(q) => q.side(zero_for_one).quote(amount_in),
        _ => return None,
    };
    if raw_out.is_zero() {
        return None;
    }

    let capped = match caps {
        Some(reg) => reg.cap_output(p.address, zero_for_one, raw_out)?,
        None => cap_output_global(p.address, zero_for_one, raw_out)?,
    };
    // Reject if the real ERC-20 balance is strictly less than the quoted output!
    if capped < raw_out {
        return None;
    }
    Some(raw_out)
}

/// Compute executable HyperEVM USD price using exact multi-tick walking and real ERC-20 balance caps.
/// Backwards-compatible entrypoint that checks the global balance-cap & quarantine registry.
pub fn quote_evm_pool_usd(
    g: &PoolGraph,
    pool_idx: usize,
    base_token: Address,
    notional_usd: f64,
    buy_on_evm: bool,
    hype_usd: f64,
) -> Option<(f64, f64, f64, &'static str, &'static str)> {
    quote_evm_pool_usd_with_caps(g, None, pool_idx, base_token, notional_usd, buy_on_evm, hype_usd)
}

/// Deterministic version of `quote_evm_pool_usd` taking an explicit `PoolBalanceRegistry`.
/// Walks real initialized ticks when `tick_count > 0`, enforces actual ERC-20 token balance caps,
/// and rejects/quarantines stuck or empty pools like `0xe4919984...`.
pub fn quote_evm_pool_usd_with_caps(
    g: &PoolGraph,
    caps: Option<&PoolBalanceRegistry>,
    pool_idx: usize,
    base_token: Address,
    notional_usd: f64,
    buy_on_evm: bool,
    hype_usd: f64,
) -> Option<(f64, f64, f64, &'static str, &'static str)> {
    if !(notional_usd > 0.0 && notional_usd.is_finite()) {
        return None;
    }
    let p = g.pool(PoolId(pool_idx as u16));
    if is_known_stuck_pool(p.address) {
        return None;
    }
    if let Some(reg) = caps {
        if reg.is_quarantined(p.address) {
            return None;
        }
    } else if is_global_pool_quarantined(p.address) {
        return None;
    }

    let t0 = g.tokens[p.token0.0 as usize];
    let t1 = g.tokens[p.token1.0 as usize];

    let (base_is_t0, quote_addr, base_dec, quote_dec) = if t0.address == base_token {
        (true, t1.address, t0.decimals, t1.decimals)
    } else if t1.address == base_token {
        (false, t0.address, t1.decimals, t0.decimals)
    } else {
        return None;
    };

    let (quote_usd, quote_label, extra_hop_bps) = if let Some(lbl) = is_usd_stable(quote_addr) {
        (1.0, lbl, 0.0)
    } else if quote_addr == addrs::WHYPE && base_token != addrs::WHYPE && hype_usd > 0.0 {
        (hype_usd, "WHYPE", 5.0)
    } else {
        return None;
    };

    let scale = 10f64.powi(base_dec as i32 - quote_dec as i32);
    let base_scale = 10f64.powi(base_dec as i32);
    let quote_scale = 10f64.powi(quote_dec as i32);
    let zero_for_one = if buy_on_evm { !base_is_t0 } else { base_is_t0 };

    let (spot_quote_per_base, fee_ppm, kind) = match &p.data {
        PoolData::UniV3(s) => {
            if s.sqrt_price_x96.is_zero() || s.liquidity == 0 || s.fee_ppm >= 1_000_000 {
                return None;
            }
            let sqrt_p = u256_to_f64(s.sqrt_price_x96) / (1u128 << 96) as f64;
            let raw_t1_per_t0 = sqrt_p * sqrt_p;
            let spot_q = if base_is_t0 { raw_t1_per_t0 * scale } else { (1.0 / raw_t1_per_t0) * scale };
            // For unhydrated pools (tick_count == 0), keep minimum virtual depth sanity guard
            if s.tick_count == 0 {
                let liq_f = s.liquidity as f64;
                let v_quote_raw = if base_is_t0 { liq_f * sqrt_p } else { liq_f / sqrt_p };
                let v_quote_usd = (v_quote_raw / quote_scale) * quote_usd;
                if !v_quote_usd.is_finite() || v_quote_usd < notional_usd * 2.0 {
                    return None;
                }
            }
            (spot_q, s.fee_ppm, "V3")
        }
        PoolData::AlgebraV3(s) => {
            if s.v3.sqrt_price_x96.is_zero() || s.v3.liquidity == 0 || s.dynamic_fee_ppm >= 1_000_000 {
                return None;
            }
            let sqrt_p = u256_to_f64(s.v3.sqrt_price_x96) / (1u128 << 96) as f64;
            let raw_t1_per_t0 = sqrt_p * sqrt_p;
            let spot_q = if base_is_t0 { raw_t1_per_t0 * scale } else { (1.0 / raw_t1_per_t0) * scale };
            if s.v3.tick_count == 0 {
                let liq_f = s.v3.liquidity as f64;
                let v_quote_raw = if base_is_t0 { liq_f * sqrt_p } else { liq_f / sqrt_p };
                let v_quote_usd = (v_quote_raw / quote_scale) * quote_usd;
                if !v_quote_usd.is_finite() || v_quote_usd < notional_usd * 2.0 {
                    return None;
                }
            }
            (spot_q, s.dynamic_fee_ppm, "Algebra")
        }
        PoolData::UniV2(s) => {
            if s.reserve0 == 0 || s.reserve1 == 0 || s.fee_ppm >= 1_000_000 {
                return None;
            }
            let (r_base, r_quote) = if base_is_t0 {
                (s.reserve0 as f64 / base_scale, s.reserve1 as f64 / quote_scale)
            } else {
                (s.reserve1 as f64 / base_scale, s.reserve0 as f64 / quote_scale)
            };
            if r_quote * quote_usd < notional_usd * 2.0 || r_base <= 0.0 {
                return None;
            }
            (r_quote / r_base, s.fee_ppm, "V2")
        }
        PoolData::Solidly(s) if !s.stable => {
            if s.reserve0 == 0 || s.reserve1 == 0 || s.fee_ppm >= 1_000_000 {
                return None;
            }
            let (r_base, r_quote) = if base_is_t0 {
                (s.reserve0 as f64 / base_scale, s.reserve1 as f64 / quote_scale)
            } else {
                (s.reserve1 as f64 / base_scale, s.reserve0 as f64 / quote_scale)
            };
            if r_quote * quote_usd < notional_usd * 2.0 || r_base <= 0.0 {
                return None;
            }
            (r_quote / r_base, s.fee_ppm, "Solidly")
        }
        PoolData::Quoted(q) => {
            let rate_raw = q.side(zero_for_one).rate();
            if !(rate_raw > 0.0 && rate_raw.is_finite()) {
                return None;
            }
            // Convert raw token_out/token_in spot rate into quote_per_base human units.
            let spot_q = if buy_on_evm {
                // input = quote, output = base => rate_raw = base_raw / quote_raw
                // quote_per_base = 1 / (rate_raw * quote_scale / base_scale)
                (base_scale / quote_scale) / rate_raw
            } else {
                // input = base, output = quote => rate_raw = quote_raw / base_raw
                rate_raw * (base_scale / quote_scale)
            };
            let lbl = if p.address == HYPE_USDC || p.address == HYPE_USDT {
                "CustomPMM"
            } else if p.address == WOO {
                "WOOFi"
            } else {
                "Quoted"
            };
            (spot_q, 0, lbl)
        }
        _ => return None,
    };

    if !spot_quote_per_base.is_finite() || spot_quote_per_base <= 0.0 {
        return None;
    }
    let spot_usd = spot_quote_per_base * quote_usd;
    if !spot_usd.is_finite() || spot_usd <= 0.0 {
        return None;
    }

    // Exact multi-tick + ERC-20 balance-capped execution quote!
    let exec_usd_raw = if buy_on_evm {
        // Pay quote token worth notional_usd -> receive base tokens
        let quote_in_human = notional_usd / quote_usd;
        let amount_in = f64_to_u256(quote_in_human * quote_scale);
        if amount_in.is_zero() {
            return None;
        }
        let base_out_raw = quote_pool_exact_capped(g, caps, pool_idx, zero_for_one, amount_in)?;
        let base_out_human = u256_to_f64(base_out_raw) / base_scale;
        if !(base_out_human > 0.0 && base_out_human.is_finite()) {
            return None;
        }
        (notional_usd / base_out_human) * (1.0 + extra_hop_bps / BPS_DENOM)
    } else {
        // Sell base tokens worth notional_usd at spot -> receive quote tokens
        let base_in_human = notional_usd / spot_usd;
        let amount_in = f64_to_u256(base_in_human * base_scale);
        if amount_in.is_zero() {
            return None;
        }
        let quote_out_raw = quote_pool_exact_capped(g, caps, pool_idx, zero_for_one, amount_in)?;
        let quote_out_human = u256_to_f64(quote_out_raw) / quote_scale;
        if !(quote_out_human > 0.0 && quote_out_human.is_finite()) {
            return None;
        }
        ((quote_out_human * quote_usd) / base_in_human) * (1.0 - extra_hop_bps / BPS_DENOM).max(1e-9)
    };

    if !exec_usd_raw.is_finite() || exec_usd_raw <= 0.0 {
        return None;
    }
    Some((spot_usd, exec_usd_raw, fee_ppm as f64 / 100.0 + extra_hop_bps, kind, quote_label))
}

async fn fetch_core_books(client: &reqwest::Client) -> Result<(HashMap<&'static str, Value>, f64), String> {
    let mut js = tokio::task::JoinSet::new();
    for &a in CORE_EVM_ASSETS {
        let c = client.clone();
        js.spawn(async move {
            let r = c.post(HL_INFO_URL).json(&json!({"type": "l2Book", "coin": a.core_coin})).send().await;
            let b = match r {
                Ok(resp) => resp.json::<Value>().await.ok(),
                Err(_) => None,
            };
            (a.symbol, b)
        });
    }
    let mut map = HashMap::new();
    while let Some(res) = js.join_next().await {
        if let Ok((sym, Some(b))) = res {
            map.insert(sym, b);
        }
    }
    let hype_usd = map
        .get("WHYPE")
        .and_then(|b| {
            let bid = b["levels"][0][0]["px"].as_str()?.parse::<f64>().ok()?;
            let ask = b["levels"][1][0]["px"].as_str()?.parse::<f64>().ok()?;
            Some((bid + ask) * 0.5)
        })
        .unwrap_or(50.0);
    Ok((map, hype_usd))
}

async fn refresh_graph_prices(
    client: &reqwest::Client,
    rpc_url: &str,
    g: &mut PoolGraph,
    relevant_indices: &[usize],
) -> Result<(u64, f64), String> {
    use super::discovery::{feeCall, getReservesCall, globalStateCall, liquidityCall, slot0Call};

    let (blk_res, gp_res) = tokio::join!(
        rpc_call(client, rpc_url, "eth_blockNumber", json!([])),
        rpc_call(client, rpc_url, "eth_gasPrice", json!([]))
    );
    let block = blk_res
        .ok()
        .and_then(|v| v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()))
        .unwrap_or(0);
    let gas_price_wei = gp_res
        .ok()
        .and_then(|v| v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()))
        .unwrap_or(100_000_000);
    let block_tag = if block > 0 { format!("0x{block:x}") } else { "latest".to_string() };

    let mut calls = Vec::new();
    let mut plan: Vec<(usize, u8)> = Vec::new();
    for &i in relevant_indices {
        let p = *g.pool(PoolId(i as u16));
        let t0 = g.tokens[p.token0.0 as usize].address;
        let t1 = g.tokens[p.token1.0 as usize].address;
        // Always refresh real ERC-20 balances alongside pool state so newly-drained pools auto-quarantine!
        match p.data {
            PoolData::UniV3(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: slot0Call {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: liquidityCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: feeCall {}.abi_encode().into() });
                calls.push(Call3 { target: t0, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                calls.push(Call3 { target: t1, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                plan.push((i, 1));
            }
            PoolData::AlgebraV3(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: globalStateCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: liquidityCall {}.abi_encode().into() });
                calls.push(Call3 { target: p.address, allowFailure: true, callData: feeCall {}.abi_encode().into() });
                calls.push(Call3 { target: t0, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                calls.push(Call3 { target: t1, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                plan.push((i, 2));
            }
            PoolData::UniV2(_) | PoolData::Solidly(_) => {
                calls.push(Call3 { target: p.address, allowFailure: true, callData: getReservesCall {}.abi_encode().into() });
                calls.push(Call3 { target: t0, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                calls.push(Call3 { target: t1, allowFailure: true, callData: balanceOfCall { who: p.address }.abi_encode().into() });
                plan.push((i, 3));
            }
            _ => {}
        }
    }

    let all_res = multicall3_at(client, rpc_url, calls, &block_tag).await?;

    let mut cursor = 0usize;
    for (idx, kind) in plan {
        let p_addr = g.pool(PoolId(idx as u16)).address;
        match kind {
            1 | 2 => {
                if cursor + 5 > all_res.len() { break; }
                let (r0, r1, r2, rb0, rb1) = (
                    &all_res[cursor], &all_res[cursor + 1], &all_res[cursor + 2],
                    &all_res[cursor + 3], &all_res[cursor + 4],
                );
                cursor += 5;
                if rb0.success || rb1.success {
                    let b0 = if rb0.success && rb0.returnData.len() >= 32 { U256::from_be_slice(&rb0.returnData[..32]) } else { U256::ZERO };
                    let b1 = if rb1.success && rb1.returnData.len() >= 32 { U256::from_be_slice(&rb1.returnData[..32]) } else { U256::ZERO };
                    record_global_pool_balance(p_addr, b0, b1, block);
                }
                if r0.success && r0.returnData.len() >= 64 && r1.success && r1.returnData.len() >= 32 {
                    let sqrt = U256::from_be_slice(&r0.returnData[0..32]);
                    let tick = U256::from_be_slice(&r0.returnData[32..64]).as_limbs()[0] as i32;
                    let liq: u128 = U256::from_be_slice(&r1.returnData[0..32]).try_into().unwrap_or(0);
                    if !sqrt.is_zero() && liq > 0 {
                        match &mut g.pool_mut(PoolId(idx as u16)).data {
                            PoolData::UniV3(s) => {
                                s.sqrt_price_x96 = sqrt;
                                s.tick = tick;
                                s.liquidity = liq;
                                if let Some(f) = super::discovery::decode_onchain_fee_ppm(r2, false) {
                                    s.fee_ppm = f;
                                }
                            }
                            PoolData::AlgebraV3(s) => {
                                s.v3.sqrt_price_x96 = sqrt;
                                s.v3.tick = tick;
                                s.v3.liquidity = liq;
                                if let Some(f) = super::discovery::resolve_algebra_fee_ppm(r2, r0) {
                                    s.v3.fee_ppm = f;
                                    s.dynamic_fee_ppm = f;
                                }
                            }
                            _ => {}
                        }
                    } else if liq == 0 {
                        quarantine_global_pool(p_addr, "zero_liquidity_on_refresh", block);
                    }
                }
            }
            3 => {
                if cursor + 3 > all_res.len() { break; }
                let (r0, rb0, rb1) = (&all_res[cursor], &all_res[cursor + 1], &all_res[cursor + 2]);
                cursor += 3;
                if rb0.success || rb1.success {
                    let b0 = if rb0.success && rb0.returnData.len() >= 32 { U256::from_be_slice(&rb0.returnData[..32]) } else { U256::ZERO };
                    let b1 = if rb1.success && rb1.returnData.len() >= 32 { U256::from_be_slice(&rb1.returnData[..32]) } else { U256::ZERO };
                    record_global_pool_balance(p_addr, b0, b1, block);
                }
                if r0.success && r0.returnData.len() >= 64 {
                    let a: u128 = U256::from_be_slice(&r0.returnData[0..32]).try_into().unwrap_or(0);
                    let b: u128 = U256::from_be_slice(&r0.returnData[32..64]).try_into().unwrap_or(0);
                    if a > 0 && b > 0 {
                        match &mut g.pool_mut(PoolId(idx as u16)).data {
                            PoolData::UniV2(s) => { s.reserve0 = a; s.reserve1 = b; }
                            PoolData::Solidly(s) => { s.reserve0 = a; s.reserve1 = b; }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok((block, gas_price_wei as f64 / 1e18))
}

/// Run the live read-only Same-Chain HyperEVM AMM <-> HyperCore L1 BBO spread scanner.
pub async fn run_core_evm_shadow(
    rpc_url: &str,
    catalog_path: Option<&str>,
    ticks: usize,
    interval_ms: u64,
    log_path: Option<&str>,
) -> Result<CoreEvmSummary, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("hl-mev/0.2")
        .build()
        .map_err(|e| e.to_string())?;

    let extra: Vec<Address> = if let Some(path) = catalog_path {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read catalog: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("parse catalog: {e}"))?
    } else {
        Vec::new()
    };

    let (mut g, _, stats) = discover_with_seeds(&client, rpc_url, 20, 256, &extra).await?;
    let target_tokens: Vec<Address> = CORE_EVM_ASSETS.iter().map(|a| a.evm_token).collect();
    let mut relevant = Vec::new();
    for i in 0..g.pool_count {
        let p = g.pool(PoolId(i as u16));
        if is_global_pool_quarantined(p.address) {
            continue;
        }
        let t0 = g.tokens[p.token0.0 as usize].address;
        let t1 = g.tokens[p.token1.0 as usize].address;
        let touches_target = target_tokens.contains(&t0) || target_tokens.contains(&t1);
        let touches_quote = is_usd_stable(t0).is_some()
            || is_usd_stable(t1).is_some()
            || t0 == addrs::WHYPE
            || t1 == addrs::WHYPE;
        if touches_target && touches_quote {
            relevant.push(i);
        }
    }

    let mut log_file = match log_path {
        Some(p) => Some(OpenOptions::new().create(true).append(true).open(p).map_err(|e| e.to_string())?),
        None => None,
    };

    println!("=== HyperEVM AMM <-> HyperCore L1 BBO Scanner v2 (tick-hydrated + ERC-20 balance-capped) ===");
    println!(
        "rpc={} head={} total_pools={} relevant_pools={} hydrated_ticks={}/{} quarantined={} assets={} sizes={:?}",
        rpc_url,
        stats.head_block,
        g.pool_count,
        relevant.len(),
        stats.hydrated_tick_pools,
        stats.total_hydrated_ticks,
        stats.quarantined_pools,
        CORE_EVM_ASSETS.len(),
        QUOTE_NOTIONALS_USD,
    );

    let mut summary = CoreEvmSummary {
        best_taker_bps: f64::NEG_INFINITY,
        best_maker_bps: f64::NEG_INFINITY,
        best_taker_usd: f64::NEG_INFINITY,
        best_maker_usd: f64::NEG_INFINITY,
        quarantined_pools: stats.quarantined_pools,
        ..Default::default()
    };

    for tick in 1..=ticks {
        let (books_res, evm_res) = tokio::join!(
            fetch_core_books(&client),
            refresh_graph_prices(&client, rpc_url, &mut g, &relevant)
        );
        let (books, hype_usd) = books_res?;
        let (evm_block, gas_price_hype) = evm_res?;
        let evm_gas_usd = gas_price_hype * DEFAULT_EVM_GAS_UNITS as f64 * hype_usd;
        let t_ms = now_ms();
        summary.ticks += 1;

        let mut tick_best: Vec<CoreEvmSpreadObs> = Vec::new();
        for asset in CORE_EVM_ASSETS {
            let Some(book) = books.get(asset.symbol) else { continue };
            let (bids, bid_n) = parse_l2_levels(book, 0);
            let (asks, ask_n) = parse_l2_levels(book, 1);
            if bid_n == 0 || ask_n == 0 { continue; }
            let core_bid = bids[0].px;
            let core_ask = asks[0].px;
            let core_mid = (core_bid + core_ask) * 0.5;
            if !core_mid.is_finite() || core_mid <= 0.0 { continue; }

            for &target_usd in &QUOTE_NOTIONALS_USD {
                let qty = target_usd / core_mid;
                let (vwap_sell_core, filled_sell) = l2_vwap_sell(&bids, bid_n, qty);
                let (vwap_buy_core, filled_buy) = l2_vwap_buy(&asks, ask_n, qty);

                let mut best_obs: Option<CoreEvmSpreadObs> = None;
                for &pi in &relevant {
                    for buy_on_evm in [true, false] {
                        let (core_vwap, filled) = if buy_on_evm {
                            (vwap_sell_core, filled_sell)
                        } else {
                            (vwap_buy_core, filled_buy)
                        };
                        if filled < qty * 0.99 || core_vwap <= 0.0 { continue; }
                        let Some((spot_usd, exec_usd, fee_bps, kind, q_lbl)) =
                            quote_evm_pool_usd(&g, pi, asset.evm_token, target_usd, buy_on_evm, hype_usd)
                        else {
                            continue;
                        };
                        if spot_usd < core_mid * 0.65 || spot_usd > core_mid * 1.35 {
                            continue;
                        }
                        let gross_bps = if buy_on_evm {
                            (core_vwap / exec_usd - 1.0) * BPS_DENOM
                        } else {
                            (exec_usd / core_vwap - 1.0) * BPS_DENOM
                        };
                        let gas_bps = evm_gas_usd / target_usd * BPS_DENOM;
                        let net_taker_bps = gross_bps - LIVE_TAKER_BPS - gas_bps;
                        let net_maker_bps = gross_bps - LIVE_MAKER_ALO_BPS - gas_bps;
                        let net_taker_usd = target_usd * net_taker_bps / BPS_DENOM;
                        let net_maker_usd = target_usd * net_maker_bps / BPS_DENOM;

                        let obs = CoreEvmSpreadObs {
                            tick,
                            time_ms: t_ms,
                            evm_block,
                            symbol: asset.symbol.to_string(),
                            core_coin: asset.core_coin.to_string(),
                            pool: format!("{:#x}", g.pool(PoolId(pi as u16)).address),
                            pool_kind: kind,
                            quote_token: q_lbl,
                            pool_fee_bps: fee_bps,
                            direction: if buy_on_evm { "buy_evm_sell_core" } else { "buy_core_sell_evm" },
                            target_notional_usd: target_usd,
                            core_bid,
                            core_ask,
                            core_exec_vwap: core_vwap,
                            evm_spot_usd: spot_usd,
                            evm_exec_usd: exec_usd,
                            gross_spread_bps: gross_bps,
                            evm_gas_usd,
                            net_taker_bps,
                            net_taker_usd,
                            net_maker_alo_bps: net_maker_bps,
                            net_maker_alo_usd: net_maker_usd,
                            settlement_note: "atomic_swap_and_spot_send_plus_l1_hedge",
                        };
                        if best_obs.as_ref().is_none_or(|b| obs.net_maker_alo_bps > b.net_maker_alo_bps) {
                            best_obs = Some(obs);
                        }
                    }
                }
                if let Some(obs) = best_obs {
                    summary.observations += 1;
                    if obs.net_taker_bps > 0.0 { summary.positive_taker_obs += 1; }
                    if obs.net_maker_alo_bps > 0.0 { summary.positive_maker_obs += 1; }
                    if obs.net_taker_bps > summary.best_taker_bps {
                        summary.best_taker_bps = obs.net_taker_bps;
                        summary.best_taker_usd = obs.net_taker_usd;
                        summary.best_asset = obs.symbol.clone();
                    }
                    if obs.net_maker_alo_bps > summary.best_maker_bps {
                        summary.best_maker_bps = obs.net_maker_alo_bps;
                        summary.best_maker_usd = obs.net_maker_alo_usd;
                    }
                    summary
                        .per_asset_best_taker_bps
                        .entry(obs.symbol.clone())
                        .and_modify(|v| *v = v.max(obs.net_taker_bps))
                        .or_insert(obs.net_taker_bps);
                    summary
                        .per_asset_best_maker_bps
                        .entry(obs.symbol.clone())
                        .and_modify(|v| *v = v.max(obs.net_maker_alo_bps))
                        .or_insert(obs.net_maker_alo_bps);
                    if let Some(f) = &mut log_file {
                        let _ = writeln!(f, "{}", serde_json::to_string(&obs).unwrap_or_default());
                    }
                    tick_best.push(obs);
                }
            }
        }

        tick_best.sort_by(|a, b| b.net_maker_alo_bps.partial_cmp(&a.net_maker_alo_bps).unwrap_or(std::cmp::Ordering::Equal));
        println!(
            "tick={tick:2}/{ticks} blk={evm_block} hype_usd={hype_usd:.2} evm_gas_usd={evm_gas_usd:.4} obs={}",
            tick_best.len()
        );
        for o in tick_best.iter().take(4) {
            println!(
                "  {:5} {:17} sz={:<4.0}usd {:9}/{:<5} fee={:4.1}bps gross={:+6.2}bps taker={:+6.2}bps ({:+.3}usd) maker_alo={:+6.2}bps ({:+.3}usd)",
                o.symbol, o.direction, o.target_notional_usd, o.pool_kind, o.quote_token,
                o.pool_fee_bps, o.gross_spread_bps, o.net_taker_bps, o.net_taker_usd,
                o.net_maker_alo_bps, o.net_maker_alo_usd
            );
        }
        if tick < ticks && interval_ms > 0 {
            tokio::time::sleep(Duration::from_millis(interval_ms)).await;
        }
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_TICKS_PER_POOL;
    use crate::types::{PoolEntry, TickEntry, UniV3State};

    #[test]
    fn quote_evm_pool_usd_computes_exact_fee_and_impact() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let sqrt_p = (60.0_f64 / 1e12).sqrt() * (1u128 << 96) as f64;
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(7),
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: U256::from(sqrt_p as u128),
                liquidity: 10_000_000_000_000_000_000u128,
                tick: 0,
                fee_ppm: 500,
                tick_spacing: 10,
                ..Default::default()
            }),
        });
        let (spot, buy_exec, fee_bps, kind, lbl) = quote_evm_pool_usd(&g, 0, addrs::WHYPE, 500.0, true, 60.0).unwrap();
        assert!((spot - 60.0).abs() < 0.05, "spot={spot}");
        assert!((fee_bps - 5.0).abs() < 1e-6);
        assert_eq!(kind, "V3");
        assert_eq!(lbl, "USDC");
        assert!(buy_exec > spot * 1.00049);
        let (_, sell_exec, _, _, _) = quote_evm_pool_usd(&g, 0, addrs::WHYPE, 500.0, false, 60.0).unwrap();
        assert!(sell_exec < spot * 0.99951);
    }

    #[test]
    fn quote_evm_pool_usd_kills_e4919984_stuck_pool_and_respects_erc20_cap_and_ticks() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let sp = univ3::tick_to_sqrt_price_x96(-235_000); // ~62 USDC/WHYPE

        // Pool 0: stuck pool 0xe4919984... claiming massive virtual liquidity -> MUST return None!
        let stuck = address!("0xe4919984deadbeefdeadbeefdeadbeefdeadbeef");
        g.add_pool(PoolEntry {
            address: stuck,
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: sp,
                liquidity: 10_000_000_000_000_000_000u128,
                tick: -235_000,
                fee_ppm: 500,
                tick_spacing: 10,
                ..Default::default()
            }),
        });
        let mut caps = PoolBalanceRegistry::new();
        caps.record(stuck, U256::from(100u128 * 10u128.pow(18)), U256::from(100_000_000_000u64), 1);
        assert!(quote_evm_pool_usd_with_caps(&g, Some(&caps), 0, addrs::WHYPE, 500.0, true, 60.0).is_none());

        // Pool 1: healthy V3 pool with initialized ticks & real ERC-20 cap of only 200 USDC
        let good = address!("0x12df9913e9e08453440e3c4b1ae73819160b513e");
        let mut ticks = [TickEntry::default(); MAX_TICKS_PER_POOL];
        ticks[0] = TickEntry { tick: -236_000, liquidity_net: 5_000_000_000_000_000u128 as i128 };
        ticks[1] = TickEntry { tick: -234_000, liquidity_net: -(5_000_000_000_000_000u128 as i128) };
        g.add_pool(PoolEntry {
            address: good,
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: sp,
                liquidity: 5_000_000_000_000_000u128,
                tick: -235_000,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 2,
                ticks,
            }),
        });
        caps.record(good, U256::from(50u128 * 10u128.pow(18)), U256::from(200_000_000u64), 1); // only $200 USDC!

        // Selling $100 of WHYPE for USDC succeeds (<= $200 cap)
        assert!(quote_evm_pool_usd_with_caps(&g, Some(&caps), 1, addrs::WHYPE, 100.0, false, 60.0).is_some());
        // Selling $500 of WHYPE for USDC fails (> $200 real ERC-20 balance!)
        assert!(quote_evm_pool_usd_with_caps(&g, Some(&caps), 1, addrs::WHYPE, 500.0, false, 60.0).is_none());
    }

    #[test]
    fn swap_and_spot_send_planner_builds_valid_calldata_and_hedge() {
        let mut g = PoolGraph::new_boxed();
        let w = g.add_token(addrs::WHYPE, 18, b"WHYPE");
        let u = g.add_token(addrs::USDC, 6, b"USDC");
        let sqrt_p = (59.0_f64 / 1e12).sqrt() * (1u128 << 96) as f64;
        let pool_addr = Address::with_last_byte(0x42);
        g.add_pool(PoolEntry {
            address: pool_addr,
            token0: w,
            token1: u,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: U256::from(sqrt_p as u128),
                liquidity: 50_000_000_000_000_000_000u128,
                tick: -235_500,
                fee_ppm: 500,
                tick_spacing: 10,
                ..Default::default()
            }),
        });
        let mut caps = PoolBalanceRegistry::new();
        caps.record(pool_addr, U256::from(1000u128 * 10u128.pow(18)), U256::from(100_000u128 * 1_000_000), 1);

        // Buy WHYPE on EVM at $59, sell on HyperCore L1 at $60.20 (+200 bps gross!)
        let plan = plan_swap_and_spot_send(
            &g,
            Some(&caps),
            0,
            &CORE_EVM_ASSETS[0],
            500.0,
            true,
            60.20,
            60.0,
            0.05,
            Address::with_last_byte(0xAA),
            HyperCoreTif::Alo,
        )
        .expect("must produce profitable SwapAndSpotSendPlan");

        assert_eq!(plan.hl_token_id, 150);
        assert!(plan.spot_send_wei > 0);
        assert!(plan.net_profit_bps > 150.0);
        assert!(!plan.core_hedge.is_buy); // bought EVM -> sell HyperCore L1
        assert_eq!(plan.core_hedge.tif, HyperCoreTif::Alo);
        assert_eq!(
            &plan.evm_calldata[..4],
            &crate::venues::encode::executeSwapAndSpotSendCall::SELECTOR
        );
    }
}
