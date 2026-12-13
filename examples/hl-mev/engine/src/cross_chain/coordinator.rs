//! Dual-leg non-atomic HyperCore <-> Ethereum CEX-DEX execution coordinator + CrossSafetyGuard.

use super::eth_exec::{FLASHBOTS_PROTECT_RPC, encode_swap_router_single, submit_eth_swap_private};
use super::hl_exec::{HlOrderSpec, fetch_account_state, normalize_wire_decimal, place_ioc_order};
use super::planner;
use super::quote::{self, Basis, QUOTE_NOTIONALS_USD, Request, StableQuote, now_ms};
use super::shadow::{PoolQuarantine, SHADOW_POOLS, fetch_live_cross_state};
use super::types::*;
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegOrder {
    EthFirst,
    HlFirst,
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

/// Top-level "ok" can contain an error, a resting order or a partial fill.
fn filled_lots(response: &Value, precision: u8) -> Result<u64, String> {
    let statuses = response["response"]["data"]["statuses"].as_array().ok_or("missing order status")?;
    if response["status"] != "ok" || statuses.len() != 1 {
        return Err("unknown order response".into());
    }
    let filled = &statuses[0]["filled"];
    let amount = filled["totalSz"].as_str().ok_or("IOC did not fill")?;
    let price: f64 = filled["avgPx"].as_str().ok_or("missing fill price")?.parse().map_err(|_| "invalid fill price")?;
    let lots = amount.parse::<f64>().map_err(|_| "invalid fill size")? * 10f64.powi(precision.into());
    if !price.is_finite() || price <= 0.0 || !lots.is_finite() || lots < 1.0 || lots > 9_007_199_254_740_991.0 || (lots - lots.round()).abs() > 1e-6 {
        return Err("invalid IOC fill".into());
    }
    Ok(lots.round() as u64)
}

/// Require the actual spot leg before any hedge. No IOC on an ACK, reorg,
/// reverted swap, unknown output or receipt for a different account.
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
    if base < req.units || cash.is_zero() || (req.sell_base() && (cash < q.amount || base != req.units)) || (!req.sell_base() && cash != q.amount) {
        return Err("spot amounts did not match quote".into());
    }
    // An exact-input buy can deliver extra base; never leave a hedgeable lot
    // unaccounted for or round up into a short position.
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
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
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
}

pub async fn run_hl_eth_live(cfg: &CrossLiveConfig) -> Result<CrossLiveSummary, String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).user_agent("hl-mev/0.1").build().map_err(|e| e.to_string())?;
    let dir = Path::new(&cfg.data_dir);
    let mut out = OpenOptions::new().append(true).create(true).open(dir.join("basis_observations.jsonl")).map_err(|e| e.to_string())?;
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
    let guard = CrossSafetyGuard::new(cfg.max_notional_usd, cfg.max_net_delta_usd, cfg.max_daily_loss_usd, cfg.min_net_profit_usd);
    let mut quarantine = PoolQuarantine::default();
    let mut summary = CrossLiveSummary::default();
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

            // Live mode quotes the risk-budgeted plan size; shadow/read-only mode
            // quotes multi-size tiers ($100, $500, $2,000) to unlock gas-amortized spreads.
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
                // Query ETH QuoterV2 and HyperCore fresh L2 book CONCURRENTLY so
                // slow ETH RPC calls never starve healthy symbols into stale_book.
                let (eth_res, book_res) = tokio::join!(
                    quote::stable_quote(&client, &cfg.eth_rpc, &req),
                    quote::fresh_book(&client, coin)
                );
                let check: Result<Candidate, (String, bool)> = (|| {
                    let q = eth_res.map_err(|e| (e, true))?;
                    let book = book_res.map_err(|e| (e, false))?;
                    let basis = quote::price(&req, q, &book, asset, &snap.state.params, now_ms())
                        .map_err(|e| (e.to_string(), false))?;
                    Ok(Candidate { symbol: coin.into(), asset_idx, request: req, price: basis, quote: q, fee: pool.fee_ppm })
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
                let status = guard.check(true, b.notional, b.entry_net, now_ms().saturating_sub(b.book_ms));
                record(
                    &mut out,
                    json!({
                        "time_ms":now_ms(),"event":"basis_quote","symbol":coin,"direction":direction,
                        "pool":format!("0x{}", pool.address),"target_notional_usd":target_usd,
                        "stable":c.request.stable,"direct":c.request.direct(),"price":b,"status":status.unwrap_or("paper_only")
                    }),
                )?;
                if b.entry_net > 0.0 || b.entry_net_maker > 0.0 {
                    println!(
                        "BASIS_QUOTE {coin} {direction} sz=${:.0} block={} taker_net=${:.4} ({:+.1}bps) maker_alo_net=${:.4} ({:+.1}bps)",
                        b.notional, b.eth_block, b.entry_net, b.entry_net_bps, b.entry_net_maker, b.entry_net_maker_bps
                    );
                }
                if status.is_some() || b.entry_net <= 0.0 {
                    continue;
                }
                summary.opportunities += 1;
                summary.best_net_profit_usd = summary.best_net_profit_usd.max(b.entry_net);
                if c.request.direct() && best.as_ref().is_none_or(|prev| b.entry_net > prev.price.entry_net) {
                    best = Some(c);
                }
            }
        }
        println!("hl-eth tick={} candidates={} fee_and_age_passes={} read_only={}", summary.ticks, output.plan_count, summary.opportunities, !cfg.send);
        if let (Some(s), Some(c)) = (&signer, best) {
            let b = c.price;
            let req = &c.request;
            // This adapter can only execute a direct stable/base pool. It
            // cannot settle a synthetic WETH mark or an unquoted second hop.
            let acct = fetch_account_state(&client, s.address()).await?;
            if !acct.open_positions.is_empty()
                || acct.total_ntl_pos_usd != 0.0
                || !acct.withdrawable_usd.is_finite()
                || acct.withdrawable_usd < 2.0 * b.notional
            {
                return Err("insufficient free margin or existing exposure".into());
            }
            if killed(dir) || guard.check(true, b.notional, b.entry_net, now_ms().saturating_sub(b.book_ms)).is_some() {
                return Err("quote expired or stopped ahead of ETH leg".into());
            }
            // Single invocation, no automatic replacement. The lock stays
            // until a human reconciles both positions, including after restart.
            let mut pending = OpenOptions::new().create_new(true).write(true).open(&lock).map_err(|e| e.to_string())?;
            record(
                &mut pending,
                json!({"event":"intent","time_ms":now_ms(),"address":s.address(),"coin":c.symbol,"lots":req.lots,
                "precision":req.precision,"buy_perp":req.sell_base(),"quote":b}),
            )?;
            let (tin, tout, amount_in, min_out) =
                if req.sell_base() { (req.base, req.stable, req.units, c.quote.amount) } else { (req.stable, req.base, c.quote.amount, req.units) };
            let eth_cd = encode_swap_router_single(tin, tout, c.fee, s.address(), amount_in, min_out);
            let hash = submit_eth_swap_private(&client, &cfg.eth_rpc, FLASHBOTS_PROTECT_RPC, s, eth_cd, b.gas_limit, &b).await?;
            let hash: B256 = hash.parse().map_err(|_| "unrecognized ETH submission; check positions")?;
            record(&mut pending, json!({"event":"eth_submitted","time_ms":now_ms(),"hash":hash}))?;
            let receipt = confirm_swap(&client, &cfg.eth_rpc, hash, s.address(), req, c.quote).await?;
            record(&mut pending, json!({"event":"eth_confirmed","time_ms":now_ms(),"receipt":receipt}))?;
            if killed(dir) {
                return Err("stop active with spot exposure; reconcile ETH transaction".into());
            }
            // Use an actual price level, not a fixed-decimal synthetic limit.
            let order = HlOrderSpec {
                asset_idx: c.asset_idx,
                is_buy: req.sell_base(),
                limit_px: normalize_wire_decimal(b.hedge_limit, 8),
                sz: normalize_wire_decimal(b.size, usize::from(req.precision)),
                reduce_only: false,
                tif: "Ioc".into(),
            };
            let nonce = now_ms();
            let response = place_ioc_order(&client, s, &order, nonce, true).await?;
            summary.hl_orders_sent += 1;
            record(&mut pending, json!({"event":"ioc_response","nonce":nonce,"response":response}))?;
            let filled = filled_lots(&response, req.precision)?;
            if filled != req.lots {
                return Err(format!("unhedged exposure: {filled}/{} lots; stopped", req.lots));
            }
            record(&mut pending, json!({"event":"paired_open","time_ms":now_ms(),"lots":filled}))?;
            // Opening a trade, even with both fills, realizes no round-trip profit.
            return Ok(summary);
        }
        if cfg.ticks == 0 || summary.ticks < cfg.ticks {
            tokio::time::sleep(std::time::Duration::from_millis(cfg.poll_ms.max(3000))).await;
        }
    }
    Ok(summary)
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
