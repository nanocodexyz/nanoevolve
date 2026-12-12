//! Read-only, retrospective lending auctions. No API keys, bids or sends.
//! The mined event supplies the account and one oracle update. Sizing uses
//! a reverted liquidation on the parent, not the competitor's trade details.
mod archive;
mod replay;
pub mod route;

use crate::limits::addrs::WHYPE;
use alloy_primitives::{Address, B256, Bytes, U256, address, hex};
use alloy_sol_types::{SolCall, sol};
use archive::{Case, Rpc, narrow, raw};
use route::{Curve, PPM_PER_SLICE, Point, SLICES, Solver};
use serde_json::{Value, json};

const MARKET: Address = address!("00a89d7a5a02160f20150ebea7a2b5e4879a1a8b");
const MORPHO: Address = address!("68e37de8d93d3496ae143f2e900490f6280c57cd");
const EXECUTOR: Address = address!("7a0ea1f770eef7e6e4d1233a76db16f797c872b5");
const ORACLE: Address = address!("e4ae88743c3834d0c492eabc47384c84bcadc6a6");
const PROBE: Address = address!("000000000000000000000000000000000000f1ae");
const BLUE_HEX: &str = include_str!("../../../contracts/out/BlueProbeHL.hex");
const PROBE_HEX: &str = include_str!("../../../contracts/out/LendingProbeHL.hex");
const CURVE_HEX: &str = include_str!("../../../contracts/out/LendingCurveHL.hex");
const GAS_LIMIT: u64 = 3_000_000;
const BODY_GAS: u64 = 2_600_000;
const PRICE_CAP: u128 = 30_000_000_000;
const GAS_RESERVE: u128 = GAS_LIMIT as u128 * PRICE_CAP;

sol! {
    struct Leg { address pool; uint32 share; }
    struct ResultWords { uint256 health; uint256 borrowed; uint256 repaid; uint256 seized; uint256 spent; uint256 surplus; uint256 gasSpent; }
    struct Plan { address account; address collateral; address debt; Leg[] sales; Leg[] repayments; }
    function probe(Plan plan, uint256 bid,uint256 reserve) returns(ResultWords r,uint256 convertedWhype);
    function probeBlue(Plan plan,bytes32 id,uint8 parts,uint256 bid,uint256 reserve) returns(ResultWords r,uint256 convertedWhype);
    function idToMarketParams(bytes32 id) view returns(address debt,address collateral,address oracle,address irm,uint256 lltv);
    function curve(address pool,bool forward,bool exactIn,uint256[] quantities) returns(uint256[2][]);
}

fn request(input: Vec<u8>, gas: u64) -> Value {
    json!({"from":Address::ZERO,"to":PROBE,"gas":format!("0x{gas:x}"),"gasPrice":format!("0x{PRICE_CAP:x}"),"data":hex::encode_prefixed(input)})
}

async fn simulate(rpc: &Rpc<'_>, case: &Case, req: &Value, code: &str) -> Result<Bytes, String> {
    raw(rpc.read("eth_call", json!([req, case.parent_tag(), case.overrides(code), case.block()])).await?)
}

fn loan(case: &Case, parts: u8, bid: u128, sales: Vec<Leg>, repayments: Vec<Leg>) -> Value {
    let reserve = if repayments.is_empty() && sales.is_empty() { 0 } else { GAS_RESERVE };
    let plan = Plan { account: case.user, collateral: case.collateral, debt: case.debt, sales, repayments };
    let (bid, reserve) = (U256::from(bid), U256::from(reserve));
    let data = match case.blue_id {
        Some(id) => probeBlueCall { plan, id, parts, bid, reserve }.abi_encode(),
        None => probeCall { plan, bid, reserve }.abi_encode(),
    };
    request(data, BODY_GAS)
}

async fn sample(rpc: &Rpc<'_>, case: &Case, pool: Address, debt: u128, sale: bool) -> Result<Curve, String> {
    let forward = !sale || case.collateral < WHYPE;
    let quantities = (1..=SLICES).map(|n| U256::from(debt) * U256::from(n) / U256::from(SLICES)).collect();
    let req = request(curveCall { pool, forward, exactIn: sale, quantities }.abi_encode(), 49_000_000);
    let b = simulate(rpc, case, &req, CURVE_HEX).await?;
    let pairs = curveCall::abi_decode_returns(&b).map_err(|_| "invalid quote response")?;
    if pairs.len() != SLICES {
        return Err("incomplete quote response".into());
    }
    let mut result = Curve { pool, ..Default::default() };
    for (point, [input, gas]) in result.points.iter_mut().zip(pairs) {
        *point = Point { cost: narrow(input)?, gas: gas.try_into().map_err(|_| "invalid quoted gas")? };
    }
    Ok(result)
}

fn unpack(bytes: &Bytes) -> Result<probeReturn, String> {
    if bytes.len() != 8 * 32 {
        return Err("invalid loan result length".into());
    }
    probeCall::abi_decode_returns(bytes).map_err(|_| "invalid loan result".into())
}

fn legs(curves: &[Curve], shares: [u8; route::POOLS], parts: u8) -> Result<Vec<Leg>, String> {
    if curves.is_empty() {
        return Ok(Vec::new());
    }
    let mut run = 0u32;
    let mut accounted = 0u32;
    let mut legs = Vec::new();
    for (c, n) in curves.iter().zip(shares) {
        if n == 0 {
            continue;
        }
        run += u32::from(n);
        let total = run * 1_000_000 / u32::from(parts);
        legs.push(Leg { pool: c.pool, share: total - accounted });
        accounted = total;
    }
    if accounted != 1_000_000 {
        return Err("incomplete liquidation route".into());
    }
    Ok(legs)
}

pub async fn replay_auction(url: &str, tx: B256, local: bool, catalog: &[Address]) -> Result<Value, String> {
    let rpc = Rpc::open(url)?;
    let case = Case::fetch(&rpc, tx).await?;
    let (pools, wrap_pools) = case.pools(&rpc, catalog).await?;
    let mut report = json!({"market_id":case.blue_id,"mode":"historical_parent_plus_oracle","tx":tx,"block":case.height,"hash":case.hash,
        "parent":case.parent,"debt":case.debt,"pools":pools,"sale_pools":wrap_pools,"collateral":case.collateral,"gas_cap":GAS_LIMIT,"body_cap":BODY_GAS,
        "reserve_wei":GAS_RESERVE.to_string(),"price_cap_wei":PRICE_CAP.to_string(),
        "observed_price_wei":case.gas_price.to_string(),"observed_bid_wei":case.winning_bid.to_string(),
        "observed_debt_raw":case.paid.to_string(),"observed_collateral_raw":case.seized.to_string(),
        "verdict":"no_split","preflights":0});
    if case.collateral != WHYPE && wrap_pools.is_empty() {
        report["verdict"] = json!("no_conversion_pool");
        return Ok(report);
    }
    let pre = match simulate(&rpc, &case, &loan(&case, SLICES as u8, 0, Vec::new(), Vec::new()), case.code()).await {
        Err(e) if e == "revert" => {
            report["verdict"] = json!("preview_reverted");
            return Ok(report);
        }
        x => unpack(&x?)?.r,
    };
    let paid = narrow(pre.repaid)?;
    let seized = narrow(pre.seized)?;
    if pre.health >= U256::from(1_000_000_000_000_000_000u64) || paid < SLICES as u128 || seized == 0 {
        report["verdict"] = json!("not_eligible_or_dust");
        return Ok(report);
    }
    report["health_raw"] = json!(pre.health.to_string());
    report["paid_raw"] = json!(paid.to_string());
    report["seized_raw"] = json!(seized.to_string());
    let mut curves = Vec::with_capacity(pools.len());
    for p in pools {
        curves.push(sample(&rpc, &case, p, paid, false).await?);
    }
    let mut sales = Vec::with_capacity(wrap_pools.len());
    for p in wrap_pools {
        sales.push(sample(&rpc, &case, p, seized, true).await?);
    }
    sales.sort_by_key(|c| c.pool);
    curves.sort_by_key(|c| c.pool);
    let mut solver = Solver::default();
    let start = std::time::Instant::now();
    let candidates = if case.blue_id.is_some() {
        solver.partial(&sales, &curves, seized, (case.debt == WHYPE).then_some(paid))
    } else if case.debt == WHYPE {
        solver.repay_wrapped(&sales, paid)
    } else {
        solver.allocate(&sales, &curves, seized)
    };
    report["solve_us"] = json!(start.elapsed().as_micros());
    for split in candidates.into_iter().flatten() {
        let Some(bid) = split.repayment.offer(split.wrapped, GAS_RESERVE) else {
            if report["preflights"] == 0 {
                report["verdict"] = json!("below_floor");
            }
            break;
        };
        let parts = split.sale.iter().sum::<u8>().max(split.repayment.slices.iter().sum());
        if !(1..=SLICES as u8).contains(&parts) {
            return Err("invalid liquidation quantity".into());
        }
        let conversions = legs(&sales, split.sale, parts)?;
        let repayments = legs(&curves, split.repayment.slices, parts)?;
        let conflict = case.conflict(&conversions) || case.conflict(&repayments);
        let route = |legs: &[Leg]| -> Vec<Value> { legs.iter().map(|l| json!({"pool":l.pool,"ppm":l.share})).collect() };
        let route = json!({"sale":route(&conversions),"repayment":route(&repayments)});
        let req = loan(&case, parts, bid, conversions, repayments);
        report["preflights"] = json!(report["preflights"].as_u64().unwrap_or(0) + 1);
        let bytes = match simulate(&rpc, &case, &req, case.code()).await {
            Err(e) if e == "revert" => {
                report["verdict"] = json!("preflight_reverted");
                continue;
            }
            x => x?,
        };
        let verified = unpack(&bytes)?;
        let r = verified.r;
        // Cross-check the chosen fraction with a separate reverted preview,
        // never with an amount read from the historical winner.
        let fraction = if parts as usize == SLICES {
            None
        } else {
            let preview = loan(&case, parts, 0, Vec::new(), Vec::new());
            Some(unpack(&simulate(&rpc, &case, &preview, case.code()).await?)?.r)
        };
        let expected = fraction.as_ref().unwrap_or(&pre);
        let paid = narrow(r.repaid)?;
        let seized = narrow(r.seized)?;
        report["fraction_ppm"] = json!(u32::from(parts) * PPM_PER_SLICE);
        report["paid_raw"] = json!(paid.to_string());
        report["seized_raw"] = json!(seized.to_string());
        report["wrapped_wei"] = json!(verified.convertedWhype.to_string());
        let after = narrow(r.surplus)?.checked_sub(GAS_RESERVE).ok_or("missing reserve")?;
        if r.repaid != expected.repaid
            || r.seized != expected.seized
            || r.borrowed != expected.borrowed
            || r.health != pre.health
            || r.surplus.checked_add(U256::from(bid)).and_then(|v| v.checked_add(r.spent)) != Some(verified.convertedWhype)
            || (case.collateral == WHYPE && verified.convertedWhype != r.seized)
            || (case.debt == WHYPE && r.spent != r.repaid)
            || r.gasSpent >= U256::from(BODY_GAS)
            || after == 0
        {
            return Err("repayment did not reconcile".into());
        }
        if local {
            report["evm2"] = replay::check(&rpc, &case, &req, &bytes).await?;
        }
        report["route"] = json!(route);
        report["borrowed_raw"] = json!(r.borrowed.to_string());
        report["spent_wei"] = json!(r.spent.to_string());
        report["body_gas_before_refunds"] = json!(narrow(r.gasSpent)?);
        report["offer_wei"] = json!(bid.to_string());
        report["conditional_remainder_wei"] = json!(after.to_string());
        report["verdict"] = json!(if paid != case.paid || seized != case.seized {
            "receipt_differs"
        } else if conflict {
            "earlier_state_change"
        } else if case.gas_price > PRICE_CAP {
            "gas_price_over_cap"
        } else if bid <= case.winning_bid {
            "bid_too_low"
        } else {
            "above_observed_bid"
        });
        break;
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
