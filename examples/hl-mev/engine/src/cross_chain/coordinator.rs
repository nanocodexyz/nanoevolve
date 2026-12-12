//! Dual-leg non-atomic HyperCore <-> Ethereum CEX-DEX execution coordinator + CrossSafetyGuard.

use crate::cross_chain::eth_exec::{ETH_USDC, ETH_USDT, ETH_WETH, FLASHBOTS_PROTECT_RPC, encode_swap_router_single, eth_token_address, quote_eth_univ3_exact, submit_eth_swap_private};
use crate::cross_chain::hl_exec::{HlOrderSpec, normalize_wire_decimal, place_ioc_order};
use crate::cross_chain::shadow::SHADOW_POOLS;
use alloy_primitives::U256;
use crate::cross_chain::planner;
use crate::cross_chain::shadow::fetch_live_cross_state;
use crate::cross_chain::types::*;
use alloy_signer_local::PrivateKeySigner;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegOrder { EthFirst, HlFirst }

#[derive(Clone, Debug)]
pub struct CrossLiveConfig {
    pub eth_rpc: String,
    pub hl_key_hex: Option<String>,
    pub data_dir: String,
    pub ticks: usize,
    pub poll_ms: u64,
    pub send: bool,
    pub leg_order: LegOrder,
    pub max_notional_usd: f64,
    pub max_net_delta_usd: f64,
    pub max_daily_loss_usd: f64,
    pub min_net_profit_usd: f64,
}

#[derive(Clone, Debug)]
pub struct CrossSafetyGuard {
    pub max_notional_usd: f64,
    pub max_net_delta_usd: f64,
    pub max_daily_loss_usd: f64,
    pub min_net_profit_usd: f64,
    pub net_delta_usd: f64,
    pub daily_pnl_usd: f64,
    pub consecutive_failures: u32,
    pub max_consecutive_failures: u32,
    pub killed: bool,
}

impl CrossSafetyGuard {
    pub fn new(max_notional_usd: f64, max_net_delta_usd: f64, max_daily_loss_usd: f64, min_net_profit_usd: f64) -> Self {
        Self { max_notional_usd, max_net_delta_usd, max_daily_loss_usd, min_net_profit_usd, net_delta_usd: 0.0, daily_pnl_usd: 0.0, consecutive_failures: 0, max_consecutive_failures: 3, killed: false }
    }
    pub fn check(&self, send_enabled: bool, notional_usd: f64, net_profit_usd: f64, quote_age_ms: u64) -> Option<&'static str> {
        if !send_enabled { return Some("dry_run"); }
        if self.killed { return Some("kill_switch_active"); }
        if self.consecutive_failures >= self.max_consecutive_failures { return Some("consecutive_failures_halt"); }
        if self.daily_pnl_usd <= -self.max_daily_loss_usd { return Some("daily_loss_cap_exceeded"); }
        if quote_age_ms > STALE_QUOTE_MS { return Some("stale_quote"); }
        if notional_usd <= 0.0 || notional_usd > self.max_notional_usd { return Some("notional_exceeds_cap"); }
        if net_profit_usd < self.min_net_profit_usd { return Some("below_min_profit"); }
        if self.net_delta_usd.abs() + notional_usd > self.max_net_delta_usd { return Some("delta_cap_exceeded"); }
        None
    }
    pub fn record_fill(&mut self, delta_change_usd: f64, realized_pnl_usd: f64) {
        self.net_delta_usd += delta_change_usd;
        self.daily_pnl_usd += realized_pnl_usd;
        self.consecutive_failures = 0;
        if self.daily_pnl_usd <= -self.max_daily_loss_usd || self.net_delta_usd.abs() > self.max_net_delta_usd { self.killed = true; }
    }
    pub fn record_failure(&mut self, unhedged_delta_usd: f64) {
        self.net_delta_usd += unhedged_delta_usd;
        self.consecutive_failures += 1;
        if self.consecutive_failures >= self.max_consecutive_failures || self.net_delta_usd.abs() > self.max_net_delta_usd { self.killed = true; }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CrossLiveSummary {
    pub ticks: usize,
    pub opportunities: usize,
    pub hl_orders_sent: usize,
    pub best_net_profit_usd: f64,
}

#[derive(Serialize)]
struct CrossLedgerRow {
    ts_ms: u64, coin: String, direction: String, notional_usd: f64, spread_bps: f64, est_net_usd: f64, mode: String, status: String,
}

fn append_cross_ledger(path: &str, row: &CrossLedgerRow) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = serde_json::to_writer(&mut f, row);
        let _ = f.write_all(b"\n");
    }
}

pub async fn run_hl_eth_live(cfg: &CrossLiveConfig) -> Result<CrossLiveSummary, String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).user_agent("hl-mev/0.1").build().map_err(|e| format!("http: {e}"))?;
    let signer = match cfg.hl_key_hex.as_deref() {
        Some(k) if !k.is_empty() => Some(k.trim().parse::<PrivateKeySigner>().map_err(|e| format!("hl key: {e}"))?),
        _ => None,
    };
    let mut guard = CrossSafetyGuard::new(cfg.max_notional_usd, cfg.max_net_delta_usd, cfg.max_daily_loss_usd, cfg.min_net_profit_usd);
    let ledger_path = format!("{}/hl_eth_cross_ledger.jsonl", cfg.data_dir);
    let mut summary = CrossLiveSummary::default();

    let mut tick: usize = 0;
    while cfg.ticks == 0 || tick < cfg.ticks {
        let snap = fetch_live_cross_state(&client, &cfg.eth_rpc).await?;
        let mut output = CrossChainOutput::default();
        planner::scan_all(&snap.state, &mut output);
        summary.ticks += 1;
        summary.opportunities += output.plan_count;

        println!("[hl-eth-live] tick={}/{} pools={} perps={} opps={} gas={:.2}gwei fetch={}ms scan={}us",
            tick + 1, cfg.ticks, snap.eth_pools_live, snap.hl_perps_live, output.plan_count,
            snap.state.params.eth_gas_price_gwei, snap.fetch_ms, output.scan_time_us);

        for pi in 0..output.plan_count {
            let p = &output.plans[pi];
            let asset = &snap.state.assets[p.asset_idx as usize];
            let coin = asset.symbol_str().to_string();
            let notional = p.optimal_size_base * asset.perp_mark_px;
            let dir = match p.direction { CrossDirection::BuyEthSellHl => "buy_eth->sell_hl", CrossDirection::SellEthBuyHl => "sell_eth->buy_hl" };
            // Mandatory multi-tick QuoterV2 verification on Ethereum mainnet (eliminates thin-tick phantoms!)
            let Some(base_tok) = eth_token_address(&coin) else { continue };
            let eth_pool = &asset.eth_pools[p.eth_pool_idx as usize];
            let pool_cfg = SHADOW_POOLS.iter().filter(|c| c.asset_symbol == coin).nth(p.eth_pool_idx as usize);
            let quote_tok = match pool_cfg {
                Some(c) if c.quote_is_weth => ETH_WETH,
                Some(c) if c.address == "c7bbec68d12a0d1830360f8ec58fa599ba1b0e9b" || c.address == "11b815efb8f581194ae79006d24e0d814b7697f6" => ETH_USDT,
                _ => ETH_USDC,
            };
            let (tin, tout, amt_in_raw, quote_dec, base_dec) = match p.direction {
                CrossDirection::SellEthBuyHl => (base_tok, quote_tok, U256::from((p.optimal_size_base * 10f64.powi(eth_pool.base_decimals as i32)).max(1.0) as u128), eth_pool.quote_decimals, eth_pool.base_decimals),
                CrossDirection::BuyEthSellHl => {
                    let q_human = (p.optimal_size_base * asset.perp_mark_px) / eth_pool.quote_usd_price.max(1e-9);
                    (quote_tok, base_tok, U256::from((q_human * 10f64.powi(eth_pool.quote_decimals as i32)).max(1.0) as u128), eth_pool.quote_decimals, eth_pool.base_decimals)
                }
            };
            let qv = match quote_eth_univ3_exact(&client, &cfg.eth_rpc, tin, tout, eth_pool.fee_ppm, amt_in_raw).await {
                Ok(q) if !q.amount_out_raw.is_zero() => q,
                Ok(_) => { println!("[hl-eth-live] QUOTER_ZERO_SKIP {coin} {dir} est_net=${:.2} (thin single-tick phantom)", p.net_profit_usd); continue; }
                Err(e) => { println!("[hl-eth-live] QUOTER_REVERT_SKIP {coin} {dir} err={}", &e[..e.len().min(90)]); continue; }
            };
            let out_f = crate::venues::univ3::u256_to_f64(qv.amount_out_raw);
            let verified_net_usd = match p.direction {
                CrossDirection::SellEthBuyHl => {
                    let eth_usd_received = (out_f / 10f64.powi(quote_dec as i32)) * eth_pool.quote_usd_price;
                    let (hl_buy_vwap, filled) = planner::l2_vwap_sell(&asset.perp_asks, asset.perp_ask_count, p.optimal_size_base);
                    if filled < p.optimal_size_base * 0.99 { continue; }
                    eth_usd_received - (p.optimal_size_base * hl_buy_vwap) - p.hl_fee_usd - p.eth_gas_usd
                }
                CrossDirection::BuyEthSellHl => {
                    let base_received = out_f / 10f64.powi(base_dec as i32);
                    let eth_usd_spent = p.optimal_size_base * asset.perp_mark_px;
                    let (hl_sell_vwap, filled) = planner::l2_vwap_sell(&asset.perp_bids, asset.perp_bid_count, base_received);
                    if filled < base_received * 0.99 { continue; }
                    (base_received * hl_sell_vwap) - eth_usd_spent - p.hl_fee_usd - p.eth_gas_usd
                }
            };
            if verified_net_usd <= 0.0 {
                println!("[hl-eth-live] QUOTER_NEG_SKIP {coin} {dir} est=${:.2} -> real_quoter_net=${:.2} (ticks_crossed={})", p.net_profit_usd, verified_net_usd, qv.ticks_crossed);
                continue;
            }
            println!("[hl-eth-live] VERIFIED_OPP {coin} {dir} size={:.4} real_net=${:.2} ticks={} gas={}", p.optimal_size_base, verified_net_usd, qv.ticks_crossed, qv.gas_estimate);
            if verified_net_usd > summary.best_net_profit_usd { summary.best_net_profit_usd = verified_net_usd; }
            let min_out = qv.amount_out_raw.saturating_mul(U256::from(995u64)) / U256::from(1000u64);

            if let Some(reason) = guard.check(cfg.send, notional, verified_net_usd, 0) {
                append_cross_ledger(&ledger_path, &CrossLedgerRow { ts_ms: snap.state.params.now_ms, coin, direction: dir.into(), notional_usd: notional, spread_bps: p.gross_spread_bps, est_net_usd: verified_net_usd, mode: if cfg.send { "live".into() } else { "dry_run".into() }, status: reason.into() });
                continue;
            }

            if let (Some(s), Some(&hl_idx)) = (signer.as_ref(), snap.hl_asset_indices.get(&coin)) {
                // Leg 1 (EthFirst): execute verified Ethereum SwapRouter02 tx via Flashbots Protect first!
                if cfg.leg_order == LegOrder::EthFirst {
                    let eth_cd = encode_swap_router_single(tin, tout, eth_pool.fee_ppm, s.address(), amt_in_raw, min_out);
                    let gas_lim = qv.gas_estimate.max(180_000).saturating_mul(130) / 100;
                    if let Err(e) = submit_eth_swap_private(&client, &cfg.eth_rpc, FLASHBOTS_PROTECT_RPC, s, eth_cd, gas_lim, 100_000_000).await {
                        println!("[hl-eth-live] ETH_LEG_ABORT {coin}: {e}");
                        guard.record_failure(0.0);
                        continue;
                    }
                }
                let is_buy_hl = matches!(p.direction, CrossDirection::SellEthBuyHl);
                let base_px = if is_buy_hl { asset.perp_asks[0].px } else { asset.perp_bids[0].px };
                for (attempt, slip_bps) in [5.0f64, 15.0, 30.0].iter().enumerate() {
                    let px = if is_buy_hl { base_px * (1.0 + slip_bps / 10_000.0) } else { base_px * (1.0 - slip_bps / 10_000.0) };
                    let order = HlOrderSpec { asset_idx: hl_idx, is_buy: is_buy_hl, limit_px: normalize_wire_decimal(px, 4), sz: normalize_wire_decimal(p.optimal_size_base, 4), reduce_only: false, tif: "Ioc".into() };
                    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                    match place_ioc_order(&client, s, &order, nonce, true).await {
                        Ok(resp) => {
                            summary.hl_orders_sent += 1;
                            if resp.get("status").and_then(|v| v.as_str()) == Some("ok") {
                                guard.record_fill(0.0, p.net_profit_usd);
                                append_cross_ledger(&ledger_path, &CrossLedgerRow { ts_ms: nonce, coin: coin.clone(), direction: dir.into(), notional_usd: notional, spread_bps: p.gross_spread_bps, est_net_usd: verified_net_usd, mode: "live".into(), status: format!("hl_ioc_ok_try{}", attempt + 1) });
                                break;
                            }
                        }
                        Err(_) if attempt == 2 => { guard.record_failure(if is_buy_hl { -notional } else { notional }); }
                        Err(_) => {}
                    }
                }
            }
        }
        tick += 1;
        if cfg.ticks == 0 || tick < cfg.ticks { tokio::time::sleep(std::time::Duration::from_millis(cfg.poll_ms)).await; }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cross_safety_guard_enforces_all_invariants() {
        let mut g = CrossSafetyGuard::new(10_000.0, 15_000.0, 500.0, 5.0);
        assert_eq!(g.check(false, 1000.0, 20.0, 0), Some("dry_run"));
        assert_eq!(g.check(true, 1000.0, 20.0, STALE_QUOTE_MS + 1), Some("stale_quote"));
        assert_eq!(g.check(true, 12_000.0, 20.0, 0), Some("notional_exceeds_cap"));
        assert_eq!(g.check(true, 1000.0, 2.0, 0), Some("below_min_profit"));
        assert_eq!(g.check(true, 5000.0, 25.0, 0), None);
        g.record_fill(12_000.0, 25.0);
        assert_eq!(g.check(true, 5000.0, 25.0, 0), Some("delta_cap_exceeded"));
        g.record_fill(-12_000.0, -600.0);
        assert!(g.killed);
        assert_eq!(g.check(true, 100.0, 50.0, 0), Some("kill_switch_active"));
    }
    #[test]
    fn consecutive_failures_arm_kill_switch() {
        let mut g = CrossSafetyGuard::new(5000.0, 20_000.0, 500.0, 1.0);
        g.record_failure(1000.0);
        g.record_failure(1000.0);
        assert!(!g.killed);
        g.record_failure(1000.0);
        assert!(g.killed);
        assert_eq!(g.check(true, 500.0, 10.0, 0), Some("kill_switch_active"));
    }
}
