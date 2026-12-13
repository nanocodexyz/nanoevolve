//! Zero-allocation cross-chain planner: HyperCore L2 book depth vs Ethereum UniV3 AMM math.
//! All functions operate on fixed-capacity arrays. ZERO heap allocation on the hot path.

use super::types::*;

// ---- L2 Book Walking (zero-alloc) ----

/// Walk bid levels computing VWAP fill for selling `q_base` units.
/// Returns (vwap_price, filled_qty). Both in human units.
#[inline]
pub fn l2_vwap_sell(levels: &[XLevel; MAX_L2_LEVELS], count: u8, q_base: f64) -> (f64, f64) {
    if q_base <= 0.0 || count == 0 {
        return (0.0, 0.0);
    }
    let n = (count as usize).min(MAX_L2_LEVELS);
    let mut remaining = q_base;
    let mut total_quote = 0.0f64;
    let mut total_filled = 0.0f64;
    for i in 0..n {
        if remaining <= 1e-12 {
            break;
        }
        let lvl = &levels[i];
        if lvl.px <= 0.0 || lvl.sz <= 0.0 {
            continue;
        }
        let fill = if remaining < lvl.sz { remaining } else { lvl.sz };
        total_quote += fill * lvl.px;
        total_filled += fill;
        remaining -= fill;
    }
    if total_filled <= 1e-12 {
        return (0.0, 0.0);
    }
    (total_quote / total_filled, total_filled)
}

/// Walk ask levels computing VWAP fill for buying `q_base` units.
/// Returns (vwap_price, filled_qty). Both in human units.
#[inline]
pub fn l2_vwap_buy(levels: &[XLevel; MAX_L2_LEVELS], count: u8, q_base: f64) -> (f64, f64) {
    if q_base <= 0.0 || count == 0 {
        return (0.0, 0.0);
    }
    let n = (count as usize).min(MAX_L2_LEVELS);
    let mut remaining = q_base;
    let mut total_quote = 0.0f64;
    let mut total_filled = 0.0f64;
    for i in 0..n {
        if remaining <= 1e-12 {
            break;
        }
        let lvl = &levels[i];
        if lvl.px <= 0.0 || lvl.sz <= 0.0 {
            continue;
        }
        let fill = if remaining < lvl.sz { remaining } else { lvl.sz };
        total_quote += fill * lvl.px;
        total_filled += fill;
        remaining -= fill;
    }
    if total_filled <= 1e-12 {
        return (0.0, 0.0);
    }
    (total_quote / total_filled, total_filled)
}

// ---- Ethereum UniV3 AMM Math (zero-alloc, f64) ----

/// Compute output of buying base token on Ethereum UniV3 pool.
/// `quote_in_human`: amount of quote token to spend (human units).
/// Returns base token output in human units.
#[inline]
pub fn eth_amm_buy_base(pool: &EthPool, quote_in_human: f64) -> f64 {
    if pool.liquidity <= 0.0 || pool.sqrt_price_x96_f64 <= 0.0 || quote_in_human <= 0.0 || !pool.active {
        return 0.0;
    }
    let fee_factor = (PPM - pool.fee_ppm as f64) / PPM;
    let sqrt_p = pool.sqrt_price_x96_f64;
    let liq = pool.liquidity;

    // Convert human quote to raw amount
    let quote_raw = quote_in_human * 10f64.powi(pool.quote_decimals as i32);
    let amt = quote_raw * fee_factor;

    let base_raw = if pool.is_base_token0 {
        // Base is token0, quote is token1. Buy token0 by spending token1: zero_for_one = false.
        // token1 -> token0: dx = L * Q96 * (1/sqrt_p - 1/sqrt_p_new)
        let sqrt_p_new = sqrt_p + amt * P96_F64 / liq;
        liq * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_p_new)
    } else {
        // Base is token1, quote is token0. Buy token1 by spending token0: zero_for_one = true.
        // token0 -> token1: dy = L * (sqrt_p - sqrt_p_new) / Q96
        let sqrt_p_new = liq * sqrt_p / (liq + amt * sqrt_p / P96_F64);
        if sqrt_p_new <= 0.0 {
            return 0.0;
        }
        liq * (sqrt_p - sqrt_p_new) / P96_F64
    };

    if base_raw <= 0.0 {
        return 0.0;
    }
    base_raw / 10f64.powi(pool.base_decimals as i32)
}

/// Compute output of selling base token on Ethereum UniV3 pool.
/// `base_in_human`: amount of base token to sell (human units).
/// Returns quote token output in human units.
#[inline]
pub fn eth_amm_sell_base(pool: &EthPool, base_in_human: f64) -> f64 {
    if pool.liquidity <= 0.0 || pool.sqrt_price_x96_f64 <= 0.0 || base_in_human <= 0.0 || !pool.active {
        return 0.0;
    }
    let fee_factor = (PPM - pool.fee_ppm as f64) / PPM;
    let sqrt_p = pool.sqrt_price_x96_f64;
    let liq = pool.liquidity;

    let base_raw = base_in_human * 10f64.powi(pool.base_decimals as i32);
    let amt = base_raw * fee_factor;

    let quote_raw = if pool.is_base_token0 {
        // Sell token0, get token1: zero_for_one = true.
        let sqrt_p_new = liq * sqrt_p / (liq + amt * sqrt_p / P96_F64);
        if sqrt_p_new <= 0.0 {
            return 0.0;
        }
        liq * (sqrt_p - sqrt_p_new) / P96_F64
    } else {
        // Sell token1, get token0: zero_for_one = false.
        let sqrt_p_new = sqrt_p + amt * P96_F64 / liq;
        liq * P96_F64 * (1.0 / sqrt_p - 1.0 / sqrt_p_new)
    };

    if quote_raw <= 0.0 {
        return 0.0;
    }
    quote_raw / 10f64.powi(pool.quote_decimals as i32)
}

/// Compute the mid price of an ETH pool in USD per base unit.
#[inline]
pub fn eth_pool_mid_price(pool: &EthPool) -> f64 {
    if pool.sqrt_price_x96_f64 <= 0.0 || !pool.active {
        return 0.0;
    }
    let sqrt_p = pool.sqrt_price_x96_f64 / P96_F64;
    let p_raw = sqrt_p * sqrt_p; // token1_per_token0 in raw
    let p_human = if pool.is_base_token0 {
        // price = raw_price * 10^(base_dec - quote_dec) [gives quote_human / base_human]
        p_raw * 10f64.powi(pool.base_decimals as i32 - pool.quote_decimals as i32)
    } else {
        // base is token1, so price in token0 per token1 = 1/p_raw
        // adjusted for decimals
        (1.0 / p_raw) * 10f64.powi(pool.base_decimals as i32 - pool.quote_decimals as i32)
    };
    // This gives quote_token per base_token; convert to USD
    p_human * pool.quote_usd_price
}

// ---- Delta-Neutral CEX-DEX Planner (zero-alloc) ----

/// Compute net USD profit for a delta-neutral trade at size `q_base`.
/// Direction: BuyEthSellHl => buy base on ETH AMM, sell (short) on HL Perp.
/// Direction: SellEthBuyHl => sell base on ETH AMM, buy (long) on HL Perp.
#[inline]
pub fn delta_neutral_profit(
    asset: &CrossAsset,
    eth_pool: &EthPool,
    params: &CrossChainParams,
    q_base: f64,
    direction: CrossDirection,
) -> f64 {
    if q_base <= 0.0 {
        return 0.0;
    }
    let mid_px = if asset.perp_mark_px > 0.0 { asset.perp_mark_px } else { return 0.0 };

    match direction {
        CrossDirection::BuyEthSellHl => {
            // Buy on ETH AMM: spend USDC to get base
            let q_usd = q_base * mid_px;
            // Convert USD amount to pool's quote token
            let quote_in = if eth_pool.quote_usd_price > 0.0 {
                q_usd / eth_pool.quote_usd_price
            } else {
                return 0.0;
            };
            let base_got = eth_amm_buy_base(eth_pool, quote_in);
            if base_got <= 1e-12 {
                return 0.0;
            }
            let _eth_effective_px = q_usd / base_got;

            // Sell (short) on HyperCore Perp: hit bids
            let (hl_vwap, hl_filled) = l2_vwap_sell(
                &asset.perp_bids,
                asset.perp_bid_count,
                base_got,
            );
            if hl_filled < base_got * 0.999_999 {
                return -1.0; // Must fill 100% delta-neutral hedge
            }
            let hl_revenue = hl_filled * hl_vwap;

            // Gross spread
            let gross = hl_revenue - q_usd;

            // Costs
            let eth_gas = params.eth_swap_gas as f64 * params.eth_gas_price_gwei * 1e-9 * params.eth_price_usd;
            let hl_fee = hl_revenue * (asset.perp_taker_fee_bps / BPS_DENOM);
            let titan_bid = if gross > 0.0 { gross * (params.max_bid_bps as f64 / BPS_DENOM) } else { 0.0 };
            let adverse = q_usd * (params.adverse_bps / BPS_DENOM);
            let funding = q_usd * (asset.perp_funding_rate_8h_bps.abs() / BPS_DENOM / 8.0);

            gross - eth_gas - hl_fee - titan_bid - adverse - funding
        }
        CrossDirection::SellEthBuyHl => {
            // Sell on ETH AMM: sell base to get USDC
            let quote_got_pool = eth_amm_sell_base(eth_pool, q_base);
            let quote_got_usd = quote_got_pool * eth_pool.quote_usd_price;
            if quote_got_usd <= 0.0 {
                return 0.0;
            }

            // Buy (long) on HyperCore Perp: lift asks
            let (hl_vwap, hl_filled) = l2_vwap_buy(
                &asset.perp_asks,
                asset.perp_ask_count,
                q_base,
            );
            if hl_filled < q_base * 0.999_999 {
                return -1.0; // Must fill 100% delta-neutral hedge
            }
            let hl_cost = hl_filled * hl_vwap;

            // Gross spread
            let gross = quote_got_usd - hl_cost;

            // Costs
            let eth_gas = params.eth_swap_gas as f64 * params.eth_gas_price_gwei * 1e-9 * params.eth_price_usd;
            let hl_fee = hl_cost * (asset.perp_taker_fee_bps / BPS_DENOM);
            let titan_bid = if gross > 0.0 { gross * (params.max_bid_bps as f64 / BPS_DENOM) } else { 0.0 };
            let adverse = hl_cost * (params.adverse_bps / BPS_DENOM);
            let funding = hl_cost * (asset.perp_funding_rate_8h_bps.abs() / BPS_DENOM / 8.0);

            gross - eth_gas - hl_fee - titan_bid - adverse - funding
        }
    }
}

// ---- Cross-chain Spot/Bridge Planner (zero-alloc) ----

/// Compute net USD profit for a cross-chain spot/bridge trade.
#[inline]
pub fn bridge_spot_profit(
    asset: &CrossAsset,
    eth_pool: &EthPool,
    params: &CrossChainParams,
    q_base: f64,
    direction: CrossDirection,
) -> f64 {
    if q_base <= 0.0 || !asset.has_spot {
        return 0.0;
    }

    match direction {
        CrossDirection::BuyEthSellHl => {
            // Buy on ETH, bridge to HL, sell on HL Spot
            let mid_px = if asset.spot_mid_px > 0.0 { asset.spot_mid_px } else { return 0.0 };
            let q_usd = q_base * mid_px;
            let quote_in = if eth_pool.quote_usd_price > 0.0 { q_usd / eth_pool.quote_usd_price } else { return 0.0 };
            let base_got = eth_amm_buy_base(eth_pool, quote_in);
            if base_got <= 1e-12 { return 0.0; }

            // Bridge fee
            let bridge_fee_base = base_got * (asset.bridge_fee_bps / BPS_DENOM);
            let bridged = base_got - bridge_fee_base;

            // Sell on HL Spot
            let (hl_vwap, hl_filled) = l2_vwap_sell(&asset.spot_bids, asset.spot_bid_count, bridged);
            if hl_filled < bridged * 0.999_999 { return -1.0; }
            let hl_revenue = hl_filled * hl_vwap * (1.0 - asset.spot_taker_fee_bps / BPS_DENOM);

            let eth_gas = params.eth_swap_gas as f64 * params.eth_gas_price_gwei * 1e-9 * params.eth_price_usd;
            hl_revenue - q_usd - eth_gas
        }
        CrossDirection::SellEthBuyHl => {
            // Buy on HL Spot, bridge to ETH, sell on ETH AMM
            let (hl_vwap, hl_filled) = l2_vwap_buy(&asset.spot_asks, asset.spot_ask_count, q_base);
            if hl_filled < q_base * 0.999_999 { return -1.0; }
            let hl_cost = hl_filled * hl_vwap * (1.0 + asset.spot_taker_fee_bps / BPS_DENOM);

            let bridge_fee_base = hl_filled * (asset.bridge_fee_bps / BPS_DENOM);
            let bridged = hl_filled - bridge_fee_base;

            let quote_got = eth_amm_sell_base(eth_pool, bridged);
            let revenue_usd = quote_got * eth_pool.quote_usd_price;

            let eth_gas = params.eth_swap_gas as f64 * params.eth_gas_price_gwei * 1e-9 * params.eth_price_usd;
            revenue_usd - hl_cost - eth_gas
        }
    }
}

// ---- Optimal Size Search (zero-alloc, golden section) ----

/// Size grid for coarse search (in multiples of base_unit).
const SIZE_GRID: [f64; 12] = [0.01, 0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0];
const GOLDEN_RATIO: f64 = 0.618_033_988_749_895;
const GOLDEN_ITERS: usize = 12;

// A bridge, a private tx submission and an IOC hedge are not atomic.
// The first leg can be the only fill. Neither a paper gain nor a proposed
// offsetting leg restores capacity. Reserve the larger of the two legs.
#[inline]
fn risk_room(params: &CrossChainParams) -> f64 {
    if !params.max_inventory_usd.is_finite() || !params.daily_loss_cap_usd.is_finite()
        || !params.current_inventory_usd.is_finite() || !params.current_daily_pnl_usd.is_finite()
    { return 0.0; }
    // An unsigned aggregate cannot prove a new trade reduces exposure. Do
    // not add risk while another trade awaits inventory reconciliation.
    if params.current_inventory_usd != 0.0 { return 0.0; }
    let remaining = params.daily_loss_cap_usd + params.current_daily_pnl_usd.min(0.0);
    // Fully collateralized pilot: two independently funded venues and one
    // reserve to reverse each leg. Don't assume cross-venue margin offsets.
    let per_leg = remaining / (2.0 * 2.0);
    per_leg.min(params.max_inventory_usd).max(0.0)
}

#[inline]
fn exposure_per_unit(asset: &CrossAsset, pool: &EthPool, direction: CrossDirection, mode: CrossMode) -> f64 {
    let reference = match mode {
        CrossMode::DeltaNeutral => asset.perp_mark_px,
        CrossMode::BridgeSpot => asset.spot_mid_px,
    };
    let mark = reference.max(asset.perp_mark_px).max(asset.perp_oracle_px);
    let mid = eth_pool_mid_price(pool);
    if !mid.is_finite() || mid <= 0.0 || !reference.is_finite() || reference <= 0.0 {
        return f64::INFINITY;
    }
    // An exact-input buy can receive more base than q at a discount.
    match direction {
        CrossDirection::BuyEthSellHl => mark * (reference / mid).max(1.0),
        CrossDirection::SellEthBuyHl => mark.max(mid),
    }
}

#[inline]
fn estimated_gas_usd(params: &CrossChainParams) -> f64 {
    params.eth_swap_gas as f64 * params.eth_gas_price_gwei * 1e-9 * params.eth_price_usd
}

/// Find optimal trade size maximizing net profit. Returns (optimal_q, max_profit).
#[inline]
pub fn find_optimal_size(
    asset: &CrossAsset,
    eth_pool: &EthPool,
    params: &CrossChainParams,
    mode: CrossMode,
    direction: CrossDirection,
) -> (f64, f64) {
    let gas = estimated_gas_usd(params);
    let cap = (risk_room(params) - gas) / exposure_per_unit(asset, eth_pool, direction, mode);
    if !cap.is_finite() || cap <= 0.0 || gas < 0.0 { return (0.0, 0.0); }
    let profit_fn = |q: f64| -> f64 {
        match mode {
            CrossMode::DeltaNeutral => delta_neutral_profit(asset, eth_pool, params, q, direction),
            CrossMode::BridgeSpot => bridge_spot_profit(asset, eth_pool, params, q, direction),
        }
    };

    // Phase 1: Coarse grid search
    let mut best_q = 0.0f64;
    let mut best_profit = f64::NEG_INFINITY;
    let mut best_idx = 0usize;

    for (idx, &mult) in SIZE_GRID.iter().enumerate() {
        let q = mult.min(cap);
        let p = profit_fn(q);
        if p > best_profit {
            best_profit = p;
            best_q = q;
            best_idx = idx;
        }
        if mult >= cap { break; }
    }

    if best_profit <= 0.0 {
        return (0.0, 0.0);
    }

    // Phase 2: Golden section refinement around best grid point
    let lo_bound = if best_idx > 0 { SIZE_GRID[best_idx - 1] } else { SIZE_GRID[0] * 0.1 };
    let hi_bound = if best_idx + 1 < SIZE_GRID.len() { SIZE_GRID[best_idx + 1] } else { SIZE_GRID[best_idx] * 2.0 };

    let mut a = lo_bound.min(cap);
    let mut b = hi_bound.min(cap);

    for _ in 0..GOLDEN_ITERS {
        let x1 = b - GOLDEN_RATIO * (b - a);
        let x2 = a + GOLDEN_RATIO * (b - a);
        let f1 = profit_fn(x1);
        let f2 = profit_fn(x2);
        if f1 > f2 {
            b = x2;
        } else {
            a = x1;
        }
    }

    let opt_q = (a + b) / 2.0;
    let opt_profit = profit_fn(opt_q);
    if opt_profit > best_profit {
        (opt_q, opt_profit)
    } else {
        (best_q, best_profit)
    }
}

// ---- Full Scanner (zero-alloc) ----

/// Scan all cross-chain assets for profitable opportunities.
/// Writes results into `output`. ZERO heap allocations.
pub(super) fn candidates(state: &CrossChainState, output: &mut CrossChainOutput) {
    let start = std::time::Instant::now();
    output.plan_count = 0;
    output.assets_scanned = 0;
    output.total_spread_opportunities = 0;

    let n = (state.asset_count as usize).min(MAX_CROSS_ASSETS);
    for ai in 0..n {
        let asset = &state.assets[ai];
        if !asset.active {
            continue;
        }
        output.assets_scanned += 1;

        // Check circuit breakers
        if state.params.current_daily_pnl_usd <= -state.params.daily_loss_cap_usd {
            continue;
        }
        if state.params.current_inventory_usd.abs() >= state.params.max_inventory_usd {
            continue;
        }

        let ep_count = (asset.eth_pool_count as usize).min(MAX_ETH_POOLS_PER_ASSET);
        for epi in 0..ep_count {
            let eth_pool = &asset.eth_pools[epi];
            if !eth_pool.active {
                continue;
            }

            // Check both directions for delta-neutral
            if asset.has_perp {
                for &dir in &[CrossDirection::BuyEthSellHl, CrossDirection::SellEthBuyHl] {
                    let (opt_q, opt_profit) = find_optimal_size(
                        asset,
                        eth_pool,
                        &state.params,
                        CrossMode::DeltaNeutral,
                        dir,
                    );
                    if opt_profit > 0.0 && opt_q > 0.0 {
                        output.total_spread_opportunities += 1;

                        if output.plan_count < MAX_CROSS_PLANS {
                            let mid_px = asset.perp_mark_px;
                            let eth_mid = eth_pool_mid_price(eth_pool);
                            let gross_bps = if eth_mid > 0.0 {
                                (mid_px - eth_mid).abs() / eth_mid * BPS_DENOM
                            } else {
                                0.0
                            };
                            let q_usd = opt_q * mid_px;
                            let eth_gas = state.params.eth_swap_gas as f64
                                * state.params.eth_gas_price_gwei * 1e-9
                                * state.params.eth_price_usd;
                            let hl_fee = q_usd * (asset.perp_taker_fee_bps / BPS_DENOM);
                            let titan_bid = if opt_profit > 0.0 {
                                opt_profit * (state.params.max_bid_bps as f64 / BPS_DENOM)
                                    / (1.0 - state.params.max_bid_bps as f64 / BPS_DENOM)
                            } else { 0.0 };
                            let adverse = q_usd * (state.params.adverse_bps / BPS_DENOM);
                            let funding = q_usd * (asset.perp_funding_rate_8h_bps.abs() / BPS_DENOM / 8.0);

                            output.plans[output.plan_count] = CrossPlan {
                                asset_idx: ai as u8,
                                mode: CrossMode::DeltaNeutral,
                                direction: dir,
                                eth_pool_idx: epi as u8,
                                optimal_size_base: opt_q,
                                optimal_size_usd: q_usd,
                                gross_spread_bps: gross_bps,
                                net_profit_usd: opt_profit,
                                eth_gas_usd: eth_gas,
                                hl_fee_usd: hl_fee,
                                titan_bid_usd: titan_bid,
                                adverse_usd: adverse,
                                funding_carry_usd: funding,
                            };
                            output.plan_count += 1;
                        }
                    }
                }
            }

            // Check bridge spot mode
            if asset.has_spot {
                for &dir in &[CrossDirection::BuyEthSellHl, CrossDirection::SellEthBuyHl] {
                    let (opt_q, opt_profit) = find_optimal_size(
                        asset,
                        eth_pool,
                        &state.params,
                        CrossMode::BridgeSpot,
                        dir,
                    );
                    if opt_profit > 0.0 && opt_q > 0.0 && output.plan_count < MAX_CROSS_PLANS {
                        output.total_spread_opportunities += 1;
                        let q_usd = opt_q * asset.spot_mid_px;
                        output.plans[output.plan_count] = CrossPlan {
                            asset_idx: ai as u8,
                            mode: CrossMode::BridgeSpot,
                            direction: dir,
                            eth_pool_idx: epi as u8,
                            optimal_size_base: opt_q,
                            optimal_size_usd: q_usd,
                            gross_spread_bps: 0.0,
                            net_profit_usd: opt_profit,
                            eth_gas_usd: 0.0,
                            hl_fee_usd: 0.0,
                            titan_bid_usd: 0.0,
                            adverse_usd: 0.0,
                            funding_carry_usd: 0.0,
                        };
                        output.plan_count += 1;
                    }
                }
            }
        }
    }

    output.scan_time_us = start.elapsed().as_micros() as u64;
}

pub fn scan_all(state: &CrossChainState, output: &mut CrossChainOutput) {
    let start = std::time::Instant::now();
    candidates(state, output);
    // One non-atomic pair in flight. Multiple fee tiers or alternative
    // directions are competing quotes, not simultaneously fillable orders.
    let room = risk_room(&state.params);
    let mut best = None;
    for p in &output.plans[..output.plan_count] {
        let asset = &state.assets[p.asset_idx as usize];
        let pool = &asset.eth_pools[p.eth_pool_idx as usize];
        let exposure = p.optimal_size_base * exposure_per_unit(asset, pool, p.direction, p.mode)
            + estimated_gas_usd(&state.params);
        if !exposure.is_finite() || exposure <= 0.0 || exposure > room || !p.net_profit_usd.is_finite() { continue; }
        if best.is_none_or(|other: CrossPlan| p.net_profit_usd > other.net_profit_usd) {
            best = Some(*p);
        }
    }
    output.plan_count = usize::from(best.is_some());
    if let Some(p) = best { output.plans[0] = p; }
    output.scan_time_us = start.elapsed().as_micros() as u64;
}


/// Strictly exposure-reducing HyperCore L2 unwind action for open residual inventory.
/// Zero heap allocations; never flips sign or increases exposure.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnwindAction {
    pub asset_idx: usize,
    /// Signed change applied to inventory[asset_idx] (opposite sign of current inventory).
    pub delta_base: f64,
    /// Absolute base units unwound on HyperCore L2.
    pub filled_base: f64,
    /// Achieved L2 execution VWAP in USD.
    pub exec_vwap: f64,
    /// Realized execution cost (adverse slippage vs mark + HyperCore taker fee) in USD.
    pub unwind_cost_usd: f64,
}

/// Plan a strictly exposure-reducing unwind for a single asset holding open inventory.
/// Walks the opposing HyperCore L2 order book and charges real slippage + taker fees.
pub fn plan_inventory_unwind(
    asset: &CrossAsset,
    asset_idx: usize,
    inventory_base: f64,
    _params: &CrossChainParams,
) -> Option<UnwindAction> {
    if !asset.active || !asset.has_perp || !inventory_base.is_finite() || inventory_base.abs() <= 1e-12 {
        return None;
    }
    let mark = asset.perp_mark_px;
    if !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let qty = inventory_base.abs();
    let (vwap, filled) = if inventory_base > 0.0 {
        l2_vwap_sell(&asset.perp_bids, asset.perp_bid_count, qty)
    } else {
        l2_vwap_buy(&asset.perp_asks, asset.perp_ask_count, qty)
    };
    if !vwap.is_finite() || vwap <= 0.0 || !filled.is_finite() || filled <= 0.0 {
        return None;
    }
    let filled_clamped = filled.min(qty);
    let adverse_px = if inventory_base > 0.0 {
        (mark - vwap).max(0.0)
    } else {
        (vwap - mark).max(0.0)
    };
    let notional = filled_clamped * vwap;
    let taker_fee = notional * asset.perp_taker_fee_bps.max(0.0) / BPS_DENOM;
    let unwind_cost_usd = adverse_px * filled_clamped + taker_fee;
    let delta_base = if inventory_base > 0.0 { -filled_clamped } else { filled_clamped };
    Some(UnwindAction {
        asset_idx,
        delta_base,
        filled_base: filled_clamped,
        exec_vwap: vwap,
        unwind_cost_usd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_asset() -> CrossAsset {
        let mut asset = CrossAsset::default();
        asset.set_symbol(b"ETH");
        asset.active = true;
        asset.has_perp = true;
        asset.perp_taker_fee_bps = 3.5;
        asset.perp_mark_px = 3500.0;
        asset.perp_oracle_px = 3500.0;
        asset.perp_funding_rate_8h_bps = 0.5;
        // Bids (HL perp): descending prices
        asset.perp_bid_count = 5;
        asset.perp_bids[0] = XLevel { px: 3499.0, sz: 10.0 };
        asset.perp_bids[1] = XLevel { px: 3498.0, sz: 15.0 };
        asset.perp_bids[2] = XLevel { px: 3497.0, sz: 20.0 };
        asset.perp_bids[3] = XLevel { px: 3496.0, sz: 25.0 };
        asset.perp_bids[4] = XLevel { px: 3495.0, sz: 30.0 };
        // Asks (HL perp): ascending prices
        asset.perp_ask_count = 5;
        asset.perp_asks[0] = XLevel { px: 3501.0, sz: 10.0 };
        asset.perp_asks[1] = XLevel { px: 3502.0, sz: 15.0 };
        asset.perp_asks[2] = XLevel { px: 3503.0, sz: 20.0 };
        asset.perp_asks[3] = XLevel { px: 3504.0, sz: 25.0 };
        asset.perp_asks[4] = XLevel { px: 3505.0, sz: 30.0 };
        asset
    }

    fn make_test_pool() -> EthPool {
        // WETH/USDC pool: token0=USDC(6dec), token1=WETH(18dec), is_base_token0=false
        // sqrtPriceX96 for price ~3400 USDC/ETH (ETH cheaper on AMM than HL perp @ 3500)
        // price in raw = token1/token0 = WETH_raw/USDC_raw
        // 3400 USD/ETH in human => raw price = 3400 * 10^6 / 10^18 = 3400e-12
        // sqrt(3400e-12) * 2^96 ≈ 1.844e-6 * 7.922e28 ≈ 1.461e23
        // Actually: price of token0 in terms of token1 = sqrtP^2 / 2^192
        // For USDC(token0)/WETH(token1): price = WETH_per_USDC = 1/3400 in human
        // raw price = (1/3400) * 10^18 / 10^6 = 2.941e8
        // sqrtPriceX96 = sqrt(2.941e8) * 2^96 = 17149 * 7.922e28 = 1.359e33
        // Let's just pick a reasonable sqrtPriceX96 that gives ~3400 USDC/ETH
        // For the pool math, what matters is relative price between venues
        EthPool {
            sqrt_price_x96_f64: 1.359e33,
            liquidity: 2.0e19,
            fee_ppm: 500,
            base_decimals: 18,
            quote_decimals: 6,
            is_base_token0: false,
            quote_usd_price: 1.0,
            active: true,
        }
    }

    #[test]
    fn l2_vwap_basic() {
        let levels = [
            XLevel { px: 100.0, sz: 10.0 },
            XLevel { px: 99.0, sz: 20.0 },
            XLevel::default(), XLevel::default(), XLevel::default(),
            XLevel::default(), XLevel::default(), XLevel::default(),
            XLevel::default(), XLevel::default(),
        ];
        let (vwap, filled) = l2_vwap_sell(&levels, 2, 15.0);
        assert!((filled - 15.0).abs() < 0.01, "should fill 15, got {filled}");
        // 10 @ 100 + 5 @ 99 = 1495 / 15 = 99.667
        assert!((vwap - 99.667).abs() < 0.01, "vwap should be ~99.667, got {vwap}");
    }

    #[test]
    fn l2_vwap_empty() {
        let levels = [XLevel::default(); MAX_L2_LEVELS];
        let (vwap, filled) = l2_vwap_sell(&levels, 0, 10.0);
        assert_eq!(filled, 0.0);
        assert_eq!(vwap, 0.0);
    }

    #[test]
    fn eth_amm_basic() {
        let pool = make_test_pool();
        let out = eth_amm_buy_base(&pool, 10000.0);
        assert!(out > 0.0, "should get some base, got {out}");
        // With 10000 USDC we should get some fraction of ETH
        // At ~3400 USD/ETH, ~2.9 ETH
        assert!(out > 1.0 && out < 10.0, "reasonable ETH output: {out}");
    }

    #[test]
    fn delta_neutral_basic() {
        let asset = make_test_asset();
        let pool = make_test_pool();
        let params = CrossChainParams::default();

        // HL perp mid = 3500, ETH AMM mid ≈ 3400 => buying on ETH and selling on HL should be profitable
        let profit = delta_neutral_profit(
            &asset, &pool, &params, 1.0, CrossDirection::BuyEthSellHl,
        );
        // We buy 1 ETH for ~3400 on ETH, sell at ~3499 on HL = ~99 gross - costs
        // This should be positive given the large spread
        assert!(profit > 0.0, "should be profitable, got {profit}");
    }

    #[test]
    fn optimal_size_finds_positive() {
        let asset = make_test_asset();
        let pool = make_test_pool();
        let params = CrossChainParams::default();
        let (opt_q, opt_profit) = find_optimal_size(
            &asset, &pool, &params, CrossMode::DeltaNeutral, CrossDirection::BuyEthSellHl,
        );
        assert!(opt_q > 0.0, "optimal size > 0");
        assert!(opt_profit > 0.0, "optimal profit > 0");
    }

    #[test]
    fn batch_reserves_the_unhedged_leg_and_gas_across_assets() {
        let mut state = CrossChainState::new_boxed();
        for symbol in [b"ETH", b"BTC"] {
            let mut asset = make_test_asset();
            asset.set_symbol(symbol);
            asset.eth_pool_count = 2;
            asset.eth_pools[..2].fill(make_test_pool());
            state.add_asset(asset);
        }
        state.params.current_daily_pnl_usd = -500.0;
        let mut output = CrossChainOutput::default();
        scan_all(&state, &mut output);
        assert!(output.plan_count > 0);
        let mut exposure = 0.0;
        for plan in &output.plans[..output.plan_count] {
            let a = &state.assets[plan.asset_idx as usize];
            let p = &a.eth_pools[plan.eth_pool_idx as usize];
            let bought = eth_amm_buy_base(p, plan.optimal_size_usd);
            exposure += bought.max(plan.optimal_size_base) * a.perp_mark_px + plan.eth_gas_usd;
        }
        assert_eq!(output.plan_count, 1);
        assert!(exposure > 0.0 && exposure * 4.0 <= 4_500.0);
        state.params.current_inventory_usd = 1_000.0;
        scan_all(&state, &mut output);
        assert_eq!(output.plan_count, 0);
        state.params.current_inventory_usd = f64::NAN;
        scan_all(&state, &mut output);
        assert_eq!(output.plan_count, 0);
    }

    #[test]
    fn incomplete_spot_buy_does_not_fund_a_full_bridge() {
        let mut asset = make_test_asset();
        asset.has_spot = true;
        asset.spot_ask_count = 1;
        asset.spot_asks[0] = XLevel { px: 1.0, sz: 0.25 };
        let p = bridge_spot_profit(&asset, &make_test_pool(), &CrossChainParams::default(), 2.0, CrossDirection::SellEthBuyHl);
        assert!(p <= 0.0);
    }

    #[test]
    fn scan_all_basic() {
        let mut state = CrossChainState::new_boxed();
        let mut asset = make_test_asset();
        asset.eth_pool_count = 1;
        asset.eth_pools[0] = make_test_pool();
        state.add_asset(asset);
        state.params = CrossChainParams::default();

        let mut output = CrossChainOutput::default();
        scan_all(&state, &mut output);
        assert!(output.plan_count > 0, "should find opportunities");
        assert!(output.assets_scanned == 1);
    }

    #[test]
    fn eth_pool_mid_price_handles_token1_base_different_decimals() {
        // Real USDC(token0, 6 dec) / WETH(token1, 18 dec) pool at ETH=$2000:
        // raw token1/token0 = 1e18 / (2000 * 1e6) = 5e8 => sqrt_p = sqrt(5e8)
        let sqrt_p = (5e8_f64).sqrt();
        let pool = EthPool {
            sqrt_price_x96_f64: sqrt_p * P96_F64,
            liquidity: 1e18,
            fee_ppm: 500,
            base_decimals: 18,
            quote_decimals: 6,
            is_base_token0: false,
            quote_usd_price: 1.0,
            active: true,
        };
        let mid = eth_pool_mid_price(&pool);
        assert!((mid - 2000.0).abs() < 1e-6, "expected $2000, got {mid}");
    }

}
