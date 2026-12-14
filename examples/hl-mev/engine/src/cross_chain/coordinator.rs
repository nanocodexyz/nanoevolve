//! Dual-leg non-atomic HyperCore <-> Ethereum CEX-DEX execution coordinator + CrossSafetyGuard.
//!
//! Supports:
//! - Both direct stable/base pools AND multi-hop `token -> WETH -> USDC` Ethereum routing via SwapRouter02
//! - Live HyperCore WebSocket L2 book & clearinghouse streaming (eliminating REST polling & `stale_book` skips)
//! - HyperCore ALO passive maker hedge legs (1.5 bps) with IOC taker fallback (4.5 bps)
//! - Zero-alloc bounded inventory planning & strictly exposure-reducing `plan_inventory_unwind` guarantees.

use super::eth_exec::{FLASHBOTS_PROTECT_RPC, encode_swap_router_for_request, submit_eth_swap_private};
use super::hl_exec::{HlOrderSpec, cancel_order, fetch_account_state, normalize_wire_decimal, place_ioc_order};
use super::hl_ws::{HyperCoreWsCache, HyperCoreWsConfig, HyperCoreWsHandle, fresh_book_ws_or_rest};
use super::planner;
use super::quote::{self, Basis, QUOTE_NOTIONALS_USD, Request, StableQuote, now_ms};
use super::shadow::{HL_PERP_COINS, PoolQuarantine, SHADOW_POOLS, fetch_live_cross_state, parse_l2_levels};
use super::types::*;
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    time::Duration,
};

pub const DEFAULT_ALO_WAIT_MS: u64 = 1_200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegOrder {
    EthFirst,
    HlFirst,
}

/// Execution mode for the HyperCore hedge leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlHedgeLegKind {
    /// Post-only Add-Liquidity-Only maker leg (1.5 bps base fee) with IOC fallback if unfilled.
    AloMaker,
    /// Immediate-Or-Cancel taker leg (4.5 bps base fee).
    IocTaker,
}

/// Parsed outcome of a HyperCore `/exchange` order response.
#[derive(Clone, Debug, PartialEq)]
pub enum HlOrderOutcome {
    Filled { lots: u64, avg_px: f64 },
    Resting { oid: u64 },
    Rejected(String),
}

#[derive(Clone)]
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
        Self {
            max_notional_usd,
            max_net_delta_usd,
            max_daily_loss_usd,
            min_net_profit_usd,
            net_delta_usd: 0.0,
            daily_pnl_usd: 0.0,
            consecutive_failures: 0,
            max_consecutive_failures: 3,
            killed: false,
        }
    }
    pub fn check(&self, send_enabled: bool, notional_usd: f64, net_profit_usd: f64, quote_age_ms: u64) -> Option<&'static str> {
        if !send_enabled {
            return Some("dry_run");
        }
        if ![
            notional_usd,
            net_profit_usd,
            self.net_delta_usd,
            self.daily_pnl_usd,
            self.max_notional_usd,
            self.max_net_delta_usd,
            self.max_daily_loss_usd,
            self.min_net_profit_usd,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return Some("invalid_amount");
        }
        if self.killed {
            return Some("kill_switch_active");
        }
        if self.consecutive_failures >= self.max_consecutive_failures {
            return Some("consecutive_failures_halt");
        }
        if self.daily_pnl_usd <= -self.max_daily_loss_usd {
            return Some("daily_loss_cap_exceeded");
        }
        if quote_age_ms > STALE_QUOTE_MS {
            return Some("stale_quote");
        }
        if notional_usd <= 0.0 || notional_usd > self.max_notional_usd {
            return Some("notional_exceeds_cap");
        }
        if net_profit_usd < self.min_net_profit_usd {
            return Some("below_min_profit");
        }
        if self.net_delta_usd.abs() + notional_usd > self.max_net_delta_usd {
            return Some("delta_cap_exceeded");
        }
        None
    }
    pub fn record_fill(&mut self, delta_change_usd: f64, realized_pnl_usd: f64) {
        self.net_delta_usd += delta_change_usd;
        self.daily_pnl_usd += realized_pnl_usd;
        self.consecutive_failures = 0;
        if self.daily_pnl_usd <= -self.max_daily_loss_usd || self.net_delta_usd.abs() > self.max_net_delta_usd {
            self.killed = true;
        }
    }
    pub fn record_failure(&mut self, unhedged_delta_usd: f64) {
        self.net_delta_usd += unhedged_delta_usd;
        self.consecutive_failures += 1;
        if self.consecutive_failures >= self.max_consecutive_failures || self.net_delta_usd.abs() > self.max_net_delta_usd {
            self.killed = true;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CrossLiveSummary {
    pub ticks: usize,
    pub opportunities: usize,
    pub hl_orders_sent: usize,
    pub best_net_profit_usd: f64,
}

fn record(f: &mut File, row: Value) -> Result<(), String> {
    writeln!(f, "{row}").and_then(|()| f.sync_data()).map_err(|e| e.to_string())
}

/// Select the optimal HyperCore hedge leg (ALO maker 1.5 bps vs IOC taker 4.5 bps).
/// Returns `Some((leg_kind, expected_net_usd))` when at least one mode clears `min_net_profit_usd`.
pub fn select_hl_hedge_leg(basis: &Basis, min_net_profit_usd: f64) -> Option<(HlHedgeLegKind, f64)> {
    let maker_ok = basis.entry_net_maker.is_finite()
        && basis.entry_net_maker > 0.0
        && basis.entry_net_maker >= min_net_profit_usd;
    let taker_ok = basis.entry_net.is_finite()
        && basis.entry_net > 0.0
        && basis.entry_net >= min_net_profit_usd;
    if maker_ok && (!taker_ok || basis.entry_net_maker >= basis.entry_net) {
        Some((HlHedgeLegKind::AloMaker, basis.entry_net_maker))
    } else if taker_ok {
        Some((HlHedgeLegKind::IocTaker, basis.entry_net))
    } else {
        None
    }
}

/// Choose a strictly passive post-only ALO price (never crossing the top of book).
pub fn compute_alo_limit_px(is_buy: bool, best_bid: f64, best_ask: f64, fallback_limit: f64) -> f64 {
    if best_bid.is_finite() && best_ask.is_finite() && best_bid > 0.0 && best_ask > best_bid {
        if is_buy { best_bid } else { best_ask }
    } else {
        fallback_limit
    }
}

/// Parse a HyperCore `/exchange` single-order response into Filled / Resting / Rejected.
pub fn parse_hl_order_status(response: &Value, precision: u8) -> Result<HlOrderOutcome, String> {
    let statuses = response["response"]["data"]["statuses"]
        .as_array()
        .ok_or("missing order status")?;
    if response["status"] != "ok" || statuses.len() != 1 {
        return Err("unknown order response".into());
    }
    let st = &statuses[0];
    if let Some(err) = st.get("error").and_then(|v| v.as_str()) {
        return Ok(HlOrderOutcome::Rejected(err.to_string()));
    }
    if let Some(resting) = st.get("resting")
        && let Some(oid) = resting.get("oid").and_then(|v| v.as_u64())
    {
        return Ok(HlOrderOutcome::Resting { oid });
    }
    if let Some(filled) = st.get("filled") {
        let amount = filled["totalSz"].as_str().ok_or("missing filled totalSz")?;
        let price: f64 = filled["avgPx"]
            .as_str()
            .ok_or("missing fill price")?
            .parse()
            .map_err(|_| "invalid fill price")?;
        let lots = amount
            .parse::<f64>()
            .map_err(|_| "invalid fill size")?
            * 10f64.powi(precision.into());
        if !price.is_finite()
            || price <= 0.0
            || !lots.is_finite()
            || lots < 1.0
            || lots > 9_007_199_254_740_991.0
            || (lots - lots.round()).abs() > 1e-6
        {
            return Err("invalid fill lots".into());
        }
        return Ok(HlOrderOutcome::Filled {
            lots: lots.round() as u64,
            avg_px: price,
        });
    }
    Err("unrecognized order status".into())
}

/// Top-level "ok" can contain an error, a resting order or a partial fill.
fn filled_lots(response: &Value, precision: u8) -> Result<u64, String> {
    match parse_hl_order_status(response, precision)? {
        HlOrderOutcome::Filled { lots, .. } => Ok(lots),
        HlOrderOutcome::Resting { .. } => Err("IOC did not fill".into()),
        HlOrderOutcome::Rejected(_) => Err("IOC did not fill".into()),
    }
}

/// Require the actual spot leg before any hedge. No hedge on an ACK, reorg,
/// reverted swap, unknown output or receipt for a different account.
/// Supports both direct stable/base swaps and multi-hop `token -> WETH -> USDC` swaps:
/// intermediate WETH transfers inside the router do not involve `sender` and are ignored.
fn check_swap(receipt: &Value, canonical: &Value, hash: B256, sender: Address, req: &Request, q: StableQuote) -> Result<(), String> {
    use super::eth_exec::UNIV3_SWAP_ROUTER_02;
    use crate::landing::settle::quantity;
    if receipt["transactionHash"] != json!(hash)
        || receipt["from"] != json!(sender)
        || receipt["to"] != json!(UNIV3_SWAP_ROUTER_02)
        || quantity(&receipt["status"])? != 1
        || receipt["blockHash"].as_str().is_none_or(|h| canonical["hash"] != h)
        || quantity(&canonical["number"])? != quantity(&receipt["blockNumber"])?
    {
        return Err("unconfirmed spot leg".into());
    }
    let owner = sender.into_word();
    let transfer = keccak256("Transfer(address,address,uint256)");
    let (mut base, mut cash) = (U256::ZERO, U256::ZERO);
    for l in receipt["logs"].as_array().ok_or("missing swap logs")? {
        if l["topics"][0] != json!(transfer) {
            continue;
        }
        let token: Address = serde_json::from_value(l["address"].clone()).map_err(|_| "bad transfer token")?;
        if token != req.base && token != req.stable {
            continue;
        }
        let incoming = l["topics"][2] == json!(owner);
        let outgoing = l["topics"][1] == json!(owner);
        if !incoming && !outgoing {
            continue;
        }
        if incoming == outgoing || incoming != ((token == req.base) != req.sell_base()) || l["removed"] == true {
            return Err("unexpected token movement".into());
        }
        let raw: B256 = serde_json::from_value(l["data"].clone()).map_err(|_| "invalid transfer")?;
        let sum = if token == req.base { &mut base } else { &mut cash };
        *sum = sum.checked_add(U256::from_be_slice(raw.as_slice())).ok_or("transfer overflow")?;
    }
    // For exactOutput buys (!sell_base), spending <= q.amount stable for exact req.units base is valid & strictly favorable.
    if base < req.units
        || cash.is_zero()
        || (req.sell_base() && (cash < q.amount || base != req.units))
        || (!req.sell_base() && cash > q.amount)
    {
        return Err("spot amounts did not match quote".into());
    }
    // Never leave an extra hedgeable lot unaccounted for or round up into a short position.
    if base - req.units >= req.units / U256::from(req.lots) {
        return Err("unexpected extra base lots".into());
    }
    Ok(())
}

async fn confirm_swap(client: &reqwest::Client, rpc: &str, hash: B256, sender: Address, req: &Request, q: StableQuote) -> Result<Value, String> {
    use crate::{landing::settle::quantity, live::discovery::rpc_call};
    for _ in 0..30 {
        let receipt = rpc_call(client, rpc, "eth_getTransactionReceipt", json!([hash])).await?;
        if !receipt.is_null() {
            let height = quantity(&receipt["blockNumber"])?;
            let head = quantity(&rpc_call(client, rpc, "eth_blockNumber", json!([])).await?)?;
            if head > height {
                let header = rpc_call(client, rpc, "eth_getBlockByNumber", json!([receipt["blockNumber"], false])).await?;
                check_swap(&receipt, &header, hash, sender, req, q)?;
                return Ok(receipt);
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(format!("unconfirmed ETH leg {hash}; do not resubmit"))
}

fn killed(dir: &Path) -> bool {
    ["KILL", "KILL_SWITCH"].iter().any(|name| dir.join(name).try_exists().unwrap_or(true))
}

struct Candidate {
    symbol: String,
    asset_idx: u32,
    request: Request,
    price: Basis,
    quote: StableQuote,
    fee: u32,
    hedge_leg: HlHedgeLegKind,
    expected_net_usd: f64,
    best_bid: f64,
    best_ask: f64,
}

/// Execute the HyperCore hedge leg: attempts ALO maker (1.5 bps) when selected,
/// monitoring fill via WS/REST clearinghouse and cancelling + falling back to IOC
/// for any unhedged remainder so exposure never lingers.
#[allow(clippy::too_many_arguments)]
async fn execute_hl_hedge_leg(
    client: &reqwest::Client,
    signer: &PrivateKeySigner,
    ws: Option<&HyperCoreWsCache>,
    pending: &mut File,
    c: &Candidate,
    alo_wait_ms: u64,
    orders_sent: &mut usize,
) -> Result<u64, String> {
    let req = &c.request;
    let b = c.price;
    let is_buy = req.sell_base();

    if c.hedge_leg == HlHedgeLegKind::AloMaker {
        let alo_px = compute_alo_limit_px(is_buy, c.best_bid, c.best_ask, b.hedge_limit);
        let alo_order = HlOrderSpec {
            asset_idx: c.asset_idx,
            is_buy,
            limit_px: normalize_wire_decimal(alo_px, 8),
            sz: normalize_wire_decimal(b.size, usize::from(req.precision)),
            reduce_only: false,
            tif: "Alo".into(),
        };
        let nonce = now_ms();
        let resp = place_ioc_order(client, signer, &alo_order, nonce, true).await?;
        *orders_sent += 1;
        record(pending, json!({"event":"alo_response","nonce":nonce,"limit_px":alo_order.limit_px,"response":resp}))?;

        match parse_hl_order_status(&resp, req.precision)? {
            HlOrderOutcome::Filled { lots, .. } if lots == req.lots => return Ok(lots),
            HlOrderOutcome::Resting { oid } => {
                // Wait boundedly for passive ALO fill before cancelling & sweeping remainder via IOC.
                let deadline = tokio::time::Instant::now() + Duration::from_millis(alo_wait_ms);
                while tokio::time::Instant::now() < deadline {
                    let acct = match ws.and_then(|w| w.clearinghouse_state(now_ms(), 2_000)) {
                        Some(st) => st,
                        None => fetch_account_state(client, signer.address()).await?,
                    };
                    let pos_sz = acct
                        .open_positions
                        .iter()
                        .find(|(coin, _, _)| coin == &c.symbol)
                        .map(|(_, szi, _)| szi.abs())
                        .unwrap_or(0.0);
                    let filled_so_far = (pos_sz * 10f64.powi(req.precision.into())).round() as u64;
                    if filled_so_far >= req.lots {
                        return Ok(req.lots);
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let cancel_nonce = now_ms().max(nonce + 1);
                let cancel_resp = cancel_order(client, signer, c.asset_idx, oid, cancel_nonce, true).await?;
                record(pending, json!({"event":"alo_cancel","nonce":cancel_nonce,"oid":oid,"response":cancel_resp}))?;

                // Reconcile actual filled position before sending IOC fallback for the exact remaining lots.
                let acct = fetch_account_state(client, signer.address()).await?;
                let pos_sz = acct
                    .open_positions
                    .iter()
                    .find(|(coin, _, _)| coin == &c.symbol)
                    .map(|(_, szi, _)| szi.abs())
                    .unwrap_or(0.0);
                let filled_alo = (pos_sz * 10f64.powi(req.precision.into())).round() as u64;
                if filled_alo >= req.lots {
                    return Ok(req.lots);
                }
                let rem_lots = req.lots - filled_alo;
                let rem_sz = rem_lots as f64 / 10f64.powi(req.precision.into());
                let ioc_fallback = HlOrderSpec {
                    asset_idx: c.asset_idx,
                    is_buy,
                    limit_px: normalize_wire_decimal(b.hedge_limit, 8),
                    sz: normalize_wire_decimal(rem_sz, usize::from(req.precision)),
                    reduce_only: false,
                    tif: "Ioc".into(),
                };
                let ioc_nonce = now_ms().max(cancel_nonce + 1);
                let ioc_resp = place_ioc_order(client, signer, &ioc_fallback, ioc_nonce, true).await?;
                *orders_sent += 1;
                record(pending, json!({"event":"ioc_fallback_response","nonce":ioc_nonce,"rem_lots":rem_lots,"response":ioc_resp}))?;
                let ioc_filled = filled_lots(&ioc_resp, req.precision)?;
                return Ok(filled_alo.saturating_add(ioc_filled));
            }
            HlOrderOutcome::Filled { lots, .. } => {
                return Err(format!("partial ALO fill: {lots}/{} lots; stopped", req.lots));
            }
            HlOrderOutcome::Rejected(_) => {
                // ALO rejected (e.g. post-only would cross): fall through to IOC taker if taker is still profitable.
                if b.entry_net <= 0.0 {
                    return Err("ALO post-only rejected and IOC taker unprofitable; reconcile ETH leg".into());
                }
            }
        }
    }

    // IOC taker leg (primary or fallback when ALO rejected on post-only cross).
    let order = HlOrderSpec {
        asset_idx: c.asset_idx,
        is_buy,
        limit_px: normalize_wire_decimal(b.hedge_limit, 8),
        sz: normalize_wire_decimal(b.size, usize::from(req.precision)),
        reduce_only: false,
        tif: "Ioc".into(),
    };
    let nonce = now_ms();
    let response = place_ioc_order(client, signer, &order, nonce, true).await?;
    *orders_sent += 1;
    record(pending, json!({"event":"ioc_response","nonce":nonce,"response":response}))?;
    filled_lots(&response, req.precision)
}

pub async fn run_hl_eth_live(cfg: &CrossLiveConfig) -> Result<CrossLiveSummary, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("hl-mev/0.2")
        .build()
        .map_err(|e| e.to_string())?;
    let dir = Path::new(&cfg.data_dir);
    let mut out = OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("basis_observations.jsonl"))
        .map_err(|e| e.to_string())?;
    let lock = dir.join("cross_unreconciled.jsonl");
    let signer = if cfg.send {
        if cfg.leg_order != LegOrder::EthFirst || lock.try_exists().unwrap_or(true) || killed(dir) {
            return Err("unsupported order, kill switch or unresolved pair".into());
        }
        let key = cfg.hl_key_hex.as_deref().ok_or("missing cross-chain signer")?;
        let s = key.trim().parse::<PrivateKeySigner>().map_err(|_| "invalid cross-chain signer")?;
        let acct = fetch_account_state(&client, s.address()).await?;
        if !acct.open_positions.is_empty() || acct.total_ntl_pos_usd != 0.0 || !acct.withdrawable_usd.is_finite() || acct.withdrawable_usd <= 0.0 {
            return Err("non-flat or unfunded HyperCore account".into());
        }
        Some(s)
    } else {
        None
    };

    // Start persistent HyperCore WebSocket L2 + allMids + activeAssetCtx (+ clearinghouse) stream
    // so live books arrive continuously with zero REST polling and zero stale_book skips.
    let ws_cfg = HyperCoreWsConfig::for_coins(
        HL_PERP_COINS.iter().copied(),
        signer.as_ref().map(|s| s.address()),
    );
    let ws_handle = HyperCoreWsHandle::spawn(ws_cfg);
    let _ = ws_handle.wait_ready(1, Duration::from_secs(2)).await;

    let guard = CrossSafetyGuard::new(cfg.max_notional_usd, cfg.max_net_delta_usd, cfg.max_daily_loss_usd, cfg.min_net_profit_usd);
    let mut quarantine = PoolQuarantine::default();
    let mut summary = CrossLiveSummary::default();

    let run_result: Result<CrossLiveSummary, String> = async {
        while cfg.ticks == 0 || summary.ticks < cfg.ticks {
            if killed(dir) {
                break;
            }
            let mut snap = fetch_live_cross_state(&client, &cfg.eth_rpc).await?;
            snap.state.params.max_inventory_usd = cfg.max_notional_usd.min(cfg.max_net_delta_usd);
            snap.state.params.daily_loss_cap_usd = cfg.max_daily_loss_usd;
            let mut output = CrossChainOutput::default();
            planner::candidates(&snap.state, &mut output);
            summary.ticks += 1;
            let mut best: Option<Candidate> = None;

            for plan in &output.plans[..output.plan_count] {
                let asset = &snap.state.assets[plan.asset_idx as usize];
                let coin = asset.symbol_str();
                let direction = if plan.direction == CrossDirection::BuyEthSellHl { "buy_base" } else { "sell_base" };
                let Some(pool) = SHADOW_POOLS.iter().filter(|c| c.asset_symbol == coin).nth(plan.eth_pool_idx as usize) else {
                    continue;
                };
                if quarantine.is_quarantined(coin, pool.address, now_ms()) {
                    continue;
                }
                let Some(&precision) = snap.lot_decimals.get(coin) else { continue };
                let Some(&asset_idx) = snap.hl_asset_indices.get(coin) else { continue };

                let mut reqs: Vec<(f64, Request)> = Vec::new();
                if signer.is_some() {
                    if let Ok(req) = Request::new(pool, plan, precision) {
                        reqs.push((req.quantity() * asset.perp_mark_px, req));
                    }
                } else {
                    for &target_usd in &QUOTE_NOTIONALS_USD {
                        if let Ok(req) = Request::for_notional(pool, plan.direction, target_usd, asset.perp_mark_px, precision) {
                            reqs.push((target_usd, req));
                        }
                    }
                    if reqs.is_empty() && let Ok(req) = Request::new(pool, plan, precision) {
                        reqs.push((req.quantity() * asset.perp_mark_px, req));
                    }
                }
                if reqs.is_empty() { continue; }

                let mut pool_failed = false;
                for (target_usd, req) in reqs {
                    // Read ETH QuoterV2 and HyperCore WS-cached (or REST fallback) L2 book concurrently.
                    let (eth_res, book_res) = tokio::join!(
                        quote::stable_quote(&client, &cfg.eth_rpc, &req),
                        fresh_book_ws_or_rest(Some(&ws_handle.cache), &client, coin)
                    );
                    let check: Result<Candidate, (String, bool)> = (|| {
                        let q = eth_res.map_err(|e| (e, true))?;
                        let book = book_res.map_err(|e| (e, false))?;
                        let basis = quote::price(&req, q, &book, asset, &snap.state.params, now_ms())
                            .map_err(|e| (e.to_string(), false))?;
                        let (bids, nb) = parse_l2_levels(&book, 0);
                        let (asks, na) = parse_l2_levels(&book, 1);
                        let best_bid = if nb > 0 { bids[0].px } else { basis.hedge_limit };
                        let best_ask = if na > 0 { asks[0].px } else { basis.hedge_limit };
                        let (hedge_leg, expected_net_usd) = select_hl_hedge_leg(&basis, cfg.min_net_profit_usd)
                            .unwrap_or((HlHedgeLegKind::AloMaker, basis.entry_net_maker.max(basis.entry_net)));
                        Ok(Candidate {
                            symbol: coin.into(),
                            asset_idx,
                            request: req,
                            price: basis,
                            quote: q,
                            fee: pool.fee_ppm,
                            hedge_leg,
                            expected_net_usd,
                            best_bid,
                            best_ask,
                        })
                    })();
                    let c = match check {
                        Ok(c) => {
                            quarantine.record_success(coin, pool.address);
                            c
                        }
                        Err((e, is_pool_err)) => {
                            let backoff_ms = if is_pool_err {
                                pool_failed = true;
                                quarantine.record_failure(coin, pool.address, &e, now_ms())
                            } else {
                                0
                            };
                            record(
                                &mut out,
                                json!({
                                    "time_ms":now_ms(),"event":"quote_skip","symbol":coin,"direction":direction,
                                    "pool":format!("0x{}", pool.address),"target_notional_usd":target_usd,
                                    "reason":e.chars().take(100).collect::<String>(),"quarantined_ms":backoff_ms
                                }),
                            )?;
                            if pool_failed { break; }
                            continue;
                        }
                    };
                    let b = c.price;
                    let status = guard.check(true, b.notional, c.expected_net_usd, now_ms().saturating_sub(b.book_ms));
                    record(
                        &mut out,
                        json!({
                            "time_ms":now_ms(),"event":"basis_quote","symbol":coin,"direction":direction,
                            "pool":format!("0x{}", pool.address),"target_notional_usd":target_usd,
                            "stable":c.request.stable,"direct":c.request.direct(),
                            "hedge_leg": format!("{:?}", c.hedge_leg),
                            "price":b,"status":status.unwrap_or("paper_only")
                        }),
                    )?;
                    if b.entry_net > 0.0 || b.entry_net_maker > 0.0 {
                        println!(
                            "BASIS_QUOTE {coin} {direction} direct={} leg={:?} sz=${:.0} block={} taker_net=${:.4} ({:+.1}bps) maker_alo_net=${:.4} ({:+.1}bps)",
                            c.request.direct(), c.hedge_leg, b.notional, b.eth_block, b.entry_net, b.entry_net_bps, b.entry_net_maker, b.entry_net_maker_bps
                        );
                    }
                    if status.is_some() || select_hl_hedge_leg(&b, cfg.min_net_profit_usd).is_none() {
                        continue;
                    }
                    summary.opportunities += 1;
                    summary.best_net_profit_usd = summary.best_net_profit_usd.max(c.expected_net_usd);
                    // Both direct stable pools AND multi-hop token -> WETH -> USDC pools are supported!
                    if best.as_ref().is_none_or(|prev| c.expected_net_usd > prev.expected_net_usd) {
                        best = Some(c);
                    }
                }
            }
            let ws_st = ws_handle.cache.stats();
            println!(
                "hl-eth tick={} candidates={} fee_and_age_passes={} ws_connected={} ws_l2={} read_only={}",
                summary.ticks, output.plan_count, summary.opportunities, ws_st.connected, ws_st.l2_updates, !cfg.send
            );

            if let (Some(s), Some(c)) = (&signer, best) {
                let b = c.price;
                let req = &c.request;
                let acct = fetch_account_state(&client, s.address()).await?;
                if !acct.open_positions.is_empty()
                    || acct.total_ntl_pos_usd != 0.0
                    || !acct.withdrawable_usd.is_finite()
                    || acct.withdrawable_usd < 2.0 * b.notional
                {
                    return Err("insufficient free margin or existing exposure".into());
                }
                if killed(dir) || guard.check(true, b.notional, c.expected_net_usd, now_ms().saturating_sub(b.book_ms)).is_some() {
                    return Err("quote expired or stopped ahead of ETH leg".into());
                }
                let mut pending = OpenOptions::new().create_new(true).write(true).open(&lock).map_err(|e| e.to_string())?;
                record(
                    &mut pending,
                    json!({"event":"intent","time_ms":now_ms(),"address":s.address(),"coin":c.symbol,"lots":req.lots,
                    "precision":req.precision,"buy_perp":req.sell_base(),"direct":req.direct(),
                    "hedge_leg":format!("{:?}", c.hedge_leg),"quote":b}),
                )?;
                let eth_cd = encode_swap_router_for_request(req, c.fee, s.address(), c.quote.amount);
                let hash = submit_eth_swap_private(&client, &cfg.eth_rpc, FLASHBOTS_PROTECT_RPC, s, eth_cd, b.gas_limit, &b).await?;
                let hash: B256 = hash.parse().map_err(|_| "unrecognized ETH submission; check positions")?;
                record(&mut pending, json!({"event":"eth_submitted","time_ms":now_ms(),"hash":hash}))?;
                let receipt = confirm_swap(&client, &cfg.eth_rpc, hash, s.address(), req, c.quote).await?;
                record(&mut pending, json!({"event":"eth_confirmed","time_ms":now_ms(),"receipt":receipt}))?;
                if killed(dir) {
                    return Err("stop active with spot exposure; reconcile ETH transaction".into());
                }
                let filled = execute_hl_hedge_leg(
                    &client,
                    s,
                    Some(&ws_handle.cache),
                    &mut pending,
                    &c,
                    DEFAULT_ALO_WAIT_MS,
                    &mut summary.hl_orders_sent,
                )
                .await?;
                if filled != req.lots {
                    return Err(format!("unhedged exposure: {filled}/{} lots; stopped", req.lots));
                }
                record(&mut pending, json!({"event":"paired_open","time_ms":now_ms(),"lots":filled,"hedge_leg":format!("{:?}", c.hedge_leg)}))?;
                return Ok(summary);
            }
            if cfg.ticks == 0 || summary.ticks < cfg.ticks {
                tokio::time::sleep(Duration::from_millis(cfg.poll_ms.max(1000))).await;
            }
        }
        Ok(summary)
    }
    .await;

    ws_handle.shutdown();
    run_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_and_partial_fill_are_not_full_fills() {
        for r in [json!({"status":"ok"}), json!({"status":"ok","response":{"data":{"statuses":[{"error":"no match"}]}}})] {
            assert!(filled_lots(&r, 2).is_err());
        }
        let r = json!({"status":"ok","response":{"data":{"statuses":[{"filled":{"totalSz":"0.31","avgPx":"87.23"}}]}}});
        assert_eq!(filled_lots(&r, 2).unwrap(), 31);
        assert!(filled_lots(&r, 1).is_err());
    }

    #[test]
    fn alo_order_status_and_passive_limit_selection() {
        let resting = json!({"status":"ok","response":{"data":{"statuses":[{"resting":{"oid":9912345}}]}}});
        assert_eq!(parse_hl_order_status(&resting, 2).unwrap(), HlOrderOutcome::Resting { oid: 9912345 });

        let rejected = json!({"status":"ok","response":{"data":{"statuses":[{"error":"Post only order would have immediately matched"}]}}});
        assert!(matches!(parse_hl_order_status(&rejected, 2).unwrap(), HlOrderOutcome::Rejected(_)));

        // Passive ALO buys rest at best bid; passive ALO sells rest at best ask.
        assert_eq!(compute_alo_limit_px(true, 100.0, 100.2, 100.3), 100.0);
        assert_eq!(compute_alo_limit_px(false, 100.0, 100.2, 99.9), 100.2);

        // Maker ALO unlocks trades where taker net < 0 but maker ALO net > min_profit.
        let mut b = Basis {
            eth_block: 1,
            book_ms: 1,
            size: 10.0,
            notional: 2000.0,
            entry_spread: 2.0,
            hedge_limit: 200.0,
            gas_limit: 220_000,
            gas_usd: 0.20,
            taker_usd: 0.90,
            adverse_usd: 0.20,
            funding_usd: 0.05,
            exit_reserve: 1.30,
            entry_net: -0.65,
            entry_net_bps: -3.25,
            maker_usd: 0.30,
            maker_exit_reserve: 0.70,
            entry_net_maker: 0.55,
            entry_net_maker_bps: 2.75,
        };
        assert_eq!(select_hl_hedge_leg(&b, 0.50), Some((HlHedgeLegKind::AloMaker, 0.55)));
        b.entry_net_maker = 0.20;
        assert_eq!(select_hl_hedge_leg(&b, 0.50), None);
    }

    #[test]
    fn receipt_must_match_the_sender_direction_and_canonical_block() {
        let sender = Address::with_last_byte(11);
        let hash = B256::with_last_byte(12);
        let plan = CrossPlan { direction: CrossDirection::SellEthBuyHl, optimal_size_base: 1.0, ..Default::default() };
        let req = Request::new(&SHADOW_POOLS[0], &plan, 4).unwrap();
        let q = StableQuote { amount: U256::from(1_500_000_000), gas: 120000, block: 100, block_time: 10, base_fee: 1 };
        let log = |asset: Address, from: Address, to: Address, qty: U256| json!({"address":asset,"topics":[keccak256("Transfer(address,address,uint256)"),from.into_word(),to.into_word()],"data":B256::from(qty.to_be_bytes::<32>())});
        let header = json!({"number":"0x65","hash":B256::with_last_byte(18)});
        let mut receipt = json!({"to":super::super::eth_exec::UNIV3_SWAP_ROUTER_02,"from":sender,"status":"0x1","transactionHash":hash,
            "blockNumber":"0x65","blockHash":header["hash"],"logs":[log(req.base,sender,Address::ZERO,req.units),log(req.stable,Address::ZERO,sender,q.amount)]});
        assert!(check_swap(&receipt, &header, hash, sender, &req, q).is_ok());
        assert!(check_swap(&receipt, &header, hash, Address::ZERO, &req, q).is_err());
        assert!(check_swap(&receipt, &Value::Null, hash, sender, &req, q).is_err());
        receipt["status"] = json!("0x0");
        assert!(check_swap(&receipt, &header, hash, sender, &req, q).is_err());
    }

    #[test]
    fn multihop_weth_route_receipt_verifies_end_tokens_and_allows_price_improvement() {
        let sender = Address::with_last_byte(21);
        let router = super::super::eth_exec::UNIV3_SWAP_ROUTER_02;
        let pool1 = Address::with_last_byte(31);
        let pool2 = Address::with_last_byte(32);
        let hash = B256::with_last_byte(22);
        let plan = CrossPlan { direction: CrossDirection::BuyEthSellHl, optimal_size_base: 2.0, ..Default::default() };
        let req = Request::new(&SHADOW_POOLS[7], &plan, 2).unwrap(); // AAVE -> WETH -> USDC
        assert!(!req.direct());
        let q = StableQuote { amount: U256::from(700_000_000u64), gas: 210_000, block: 100, block_time: 10, base_fee: 1 };
        let log = |asset: Address, from: Address, to: Address, qty: U256| {
            json!({"address":asset,"topics":[keccak256("Transfer(address,address,uint256)"),from.into_word(),to.into_word()],"data":B256::from(qty.to_be_bytes::<32>())})
        };
        let header = json!({"number":"0x66","hash":B256::with_last_byte(28)});
        // ExactOutput spent 699 USDC (<= 700 max), routed intermediate WETH between pools, delivered exact 2.0 AAVE
        let receipt = json!({
            "to": router, "from": sender, "status": "0x1", "transactionHash": hash,
            "blockNumber": "0x66", "blockHash": header["hash"],
            "logs": [
                log(req.stable, sender, pool2, U256::from(699_000_000u64)),
                log(super::super::eth_exec::ETH_WETH, pool2, pool1, U256::from(200_000_000_000_000_000u128)),
                log(req.base, pool1, sender, req.units)
            ]
        });
        assert!(check_swap(&receipt, &header, hash, sender, &req, q).is_ok());

        // Overspending beyond exactOutput max (701 > 700) must fail
        let bad_receipt = json!({
            "to": router, "from": sender, "status": "0x1", "transactionHash": hash,
            "blockNumber": "0x66", "blockHash": header["hash"],
            "logs": [
                log(req.stable, sender, pool2, U256::from(701_000_000u64)),
                log(req.base, pool1, sender, req.units)
            ]
        });
        assert!(check_swap(&bad_receipt, &header, hash, sender, &req, q).is_err());
    }

    #[test]
    fn cross_safety_guard_enforces_all_invariants() {
        let mut g = CrossSafetyGuard::new(10_000.0, 15_000.0, 500.0, 5.0);
        assert_eq!(g.check(false, 1000.0, 10.0, 100), Some("dry_run"));
        assert_eq!(g.check(true, 1000.0, 10.0, 100), None);
        assert_eq!(g.check(true, 1000.0, 10.0, STALE_QUOTE_MS + 1), Some("stale_quote"));
        assert_eq!(g.check(true, 12_000.0, 10.0, 100), Some("notional_exceeds_cap"));
        assert_eq!(g.check(true, 1000.0, 2.0, 100), Some("below_min_profit"));
        assert_eq!(g.check(true, f64::NAN, 10.0, 100), Some("invalid_amount"));
        g.record_fill(10_000.0, 25.0);
        assert_eq!(g.check(true, 6_000.0, 10.0, 100), Some("delta_cap_exceeded"));
        g.record_failure(0.0);
        g.record_failure(0.0);
        g.record_failure(0.0);
        assert_eq!(g.check(true, 1000.0, 10.0, 100), Some("kill_switch_active"));
    }
}
