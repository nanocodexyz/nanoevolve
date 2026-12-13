//! Denominated, round-trip-reserved basis quotes. A quote is not a fill.
//! Ask for exactly the same number of base lots on the AMM and the perp.
//! Never value a WETH output at a perp mark: actually quote the stable hop.
use super::{
    eth_exec::{ETH_USDC, ETH_USDT, ETH_WETH, UNIV3_QUOTER_V2, eth_token_address},
    shadow::{PoolConfig, parse_l2_levels},
    types::*,
};
use alloy_primitives::{Address, Bytes, U256, hex};
use alloy_sol_types::{SolCall, sol};
use serde_json::{Value, json};

pub const LIVE_TAKER_BPS: f64 = 4.5;
pub const LIVE_MAKER_ALO_BPS: f64 = 1.5;
pub const QUOTE_NOTIONALS_USD: [f64; 3] = [100.0, 500.0, 2_000.0];
pub const PRIORITY_WEI: u64 = 100_000_000;
sol! {
    function quoteExactInput(bytes path,uint256 amountIn) external returns(uint256 amountOut,uint160[] pxs,uint32[] ticks,uint256 gasEstimate);
    function quoteExactOutput(bytes path,uint256 amountOut) external returns(uint256 amountIn,uint160[] pxs,uint32[] ticks,uint256 gasEstimate);
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Clone, Debug)]
pub struct Request {
    pub base: Address,
    pub stable: Address,
    pub units: U256,
    pub lots: u64,
    pub precision: u8,
    pub direction: CrossDirection,
    pub path: Bytes,
}

impl Request {
    pub fn new(cfg: &PoolConfig, plan: &CrossPlan, precision: u8) -> Result<Self, String> {
        if precision > 6 || precision > cfg.base_decimals || plan.mode != CrossMode::DeltaNeutral {
            return Err("unsupported lot or mode".into());
        }
        let base = eth_token_address(cfg.asset_symbol).ok_or("unknown token")?;
        let stable = match cfg.address {
            "c7bbec68d12a0d1830360f8ec58fa599ba1b0e9b" | "11b815efb8f581194ae79006d24e0d814b7697f6" => ETH_USDT,
            _ => ETH_USDC,
        };
        // Exact-output paths run in reverse, so both sides encode base first.
        let mut path = base.to_vec();
        path.extend_from_slice(&cfg.fee_ppm.to_be_bytes()[1..]);
        if cfg.quote_is_weth {
            path.extend_from_slice(ETH_WETH.as_slice());
            path.extend_from_slice(&[0, 0, 100]); // WETH/USDC 1 bp
        }
        path.extend_from_slice(stable.as_slice());
        let scaled = plan.optimal_size_base * 10f64.powi(precision.into());
        if !scaled.is_finite() || !(1.0..=9_007_199_254_740_991.0).contains(&scaled) {
            return Err("below lot or invalid quantity".into());
        }
        let lots = scaled.floor() as u64;
        let unit = 10u128.checked_pow((cfg.base_decimals - precision) as u32).ok_or("invalid decimals")?;
        let units = U256::from(lots) * U256::from(unit);
        Ok(Self { base, stable, units, lots, precision, direction: plan.direction, path: path.into() })
    }
    pub fn quantity(&self) -> f64 {
        self.lots as f64 / 10f64.powi(self.precision.into())
    }
    pub fn sell_base(&self) -> bool {
        self.direction == CrossDirection::SellEthBuyHl
    }
    /// Build a verified quote request for a specific target USD notional ($100, $500, $2,000).
    pub fn for_notional(
        cfg: &PoolConfig,
        direction: CrossDirection,
        target_notional_usd: f64,
        ref_px: f64,
        precision: u8,
    ) -> Result<Self, String> {
        if !target_notional_usd.is_finite() || target_notional_usd <= 0.0 || !ref_px.is_finite() || ref_px <= 0.0 {
            return Err("invalid notional or price".into());
        }
        let synth = CrossPlan {
            mode: CrossMode::DeltaNeutral,
            direction,
            optimal_size_base: target_notional_usd / ref_px,
            optimal_size_usd: target_notional_usd,
            ..CrossPlan::default()
        };
        Self::new(cfg, &synth, precision)
    }
    pub fn direct(&self) -> bool {
        self.path.len() == 43
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StableQuote {
    pub amount: U256,
    pub gas: u64,
    pub block: u64,
    pub block_time: u64,
    pub base_fee: u64,
}

pub async fn stable_quote(client: &reqwest::Client, rpc: &str, req: &Request) -> Result<StableQuote, String> {
    use crate::landing::settle::quantity;
    use crate::live::discovery::rpc_call;
    let head = rpc_call(client, rpc, "eth_getBlockByNumber", json!(["latest", false])).await?;
    let hash = head["hash"].as_str().ok_or("missing ETH block hash")?;
    let data = if req.sell_base() {
        quoteExactInputCall { path: req.path.clone(), amountIn: req.units }.abi_encode()
    } else {
        quoteExactOutputCall { path: req.path.clone(), amountOut: req.units }.abi_encode()
    };
    let v =
        rpc_call(client, rpc, "eth_call", json!([{"to":UNIV3_QUOTER_V2,"data":hex::encode_prefixed(data)},{"blockHash":hash,"requireCanonical":true}])).await?;
    let raw = hex::decode(v.as_str().ok_or("quoter response")?).map_err(|e| e.to_string())?;
    // Both functions have the same output ABI.
    let q = quoteExactInputCall::abi_decode_returns(&raw).map_err(|e| e.to_string())?;
    let legs = if req.direct() { 1 } else { 2 };
    if q.amountOut.is_zero() || q.gasEstimate.is_zero() || q.ticks.len() != legs || q.pxs.len() != legs {
        return Err("incomplete stable quote".into());
    }
    Ok(StableQuote {
        amount: q.amountOut,
        gas: q.gasEstimate.try_into().map_err(|_| "quote gas overflow")?,
        block: quantity(&head["number"])?,
        block_time: quantity(&head["timestamp"])?,
        base_fee: quantity(&head["baseFeePerGas"])?,
    })
}

pub async fn fresh_book(client: &reqwest::Client, coin: &str) -> Result<Value, String> {
    let v: Value = client
        .post(super::hl_exec::HL_INFO_URL)
        .json(&json!({"type":"l2Book","coin":coin}))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    if v["coin"] != coin {
        return Err("book symbol mismatch".into());
    }
    Ok(v)
}

#[derive(Debug, Copy, Clone, serde::Serialize)]
pub struct Basis {
    pub eth_block: u64,
    pub book_ms: u64,
    pub size: f64,
    pub notional: f64,
    pub entry_spread: f64,
    pub hedge_limit: f64,
    pub gas_limit: u64,
    pub gas_usd: f64,
    pub taker_usd: f64,
    pub adverse_usd: f64,
    pub funding_usd: f64,
    pub exit_reserve: f64,
    pub entry_net: f64,
    pub entry_net_bps: f64,
    pub maker_usd: f64,
    pub maker_exit_reserve: f64,
    pub entry_net_maker: f64,
    pub entry_net_maker_bps: f64,
}

/// Deduct both taker fees and gas envelopes. Exit price, funding beyond an
/// hour and favorable fills are not promised; never post this to realized PnL.
pub fn price(req: &Request, q: StableQuote, book: &Value, asset: &CrossAsset, params: &CrossChainParams, now: u64) -> Result<Basis, &'static str> {
    let book_ms = book["time"].as_u64().ok_or("missing_time")?;
    if book["coin"] != asset.symbol_str() || now.checked_sub(book_ms).is_none_or(|age| age > STALE_QUOTE_MS) {
        return Err("stale_book");
    }
    if (now / 1000).checked_sub(q.block_time).is_none_or(|age| age >= 12) {
        return Err("stale_eth");
    }
    let (bids, nb) = parse_l2_levels(book, 0);
    let (asks, na) = parse_l2_levels(book, 1);
    if nb == 0 || na == 0 || bids[0].px >= asks[0].px {
        return Err("bad_book");
    }
    let (side, count) = if req.sell_base() { (&asks, na) } else { (&bids, nb) };
    let size = req.quantity();
    let mut left = size;
    let mut notional = 0.;
    let mut hedge_limit = 0.;
    for l in &side[..count as usize] {
        if l.px <= 0. || !l.px.is_finite() || !l.sz.is_finite() || l.sz <= 0. {
            return Err("bad_level");
        }
        if hedge_limit != 0. && (if req.sell_base() { l.px < hedge_limit } else { l.px > hedge_limit }) {
            return Err("unordered_book");
        }
        let n = l.sz.min(left);
        notional += n * l.px;
        left -= n;
        hedge_limit = l.px;
        if left <= 1e-12 * size {
            break;
        }
    }
    if left > 1e-12 * size {
        return Err("partial_depth");
    }
    if notional < 10.0 {
        return Err("below_order_minimum");
    }
    let cash = crate::venues::univ3::u256_to_f64(q.amount) / 1e6;
    let entry_spread = if req.sell_base() { cash - notional } else { notional - cash };
    let gas_limit = q.gas.saturating_add(if req.direct() { 65_000 } else { 90_000 }).max(180_000).saturating_mul(13) / 10;
    let gas_price = q.base_fee as f64 * 1.125 + PRIORITY_WEI as f64;
    let gas_usd = gas_limit as f64 * gas_price / 1e18 * params.eth_price_usd;
    let taker_usd = notional * asset.perp_taker_fee_bps.max(LIVE_TAKER_BPS) / BPS_DENOM;
    let maker_usd = notional * LIVE_MAKER_ALO_BPS / BPS_DENOM;
    let adverse_usd = notional * params.adverse_bps / BPS_DENOM;
    let funding_usd = notional * asset.perp_funding_rate_8h_bps.abs() / (8. * BPS_DENOM);
    let exit_reserve = gas_usd + taker_usd + adverse_usd;
    let maker_exit_reserve = gas_usd + maker_usd + adverse_usd;
    let entry_net = entry_spread - gas_usd - taker_usd - adverse_usd - funding_usd - exit_reserve;
    let entry_net_maker = entry_spread - gas_usd - maker_usd - adverse_usd - funding_usd - maker_exit_reserve;
    let entry_net_bps = if notional > 0.0 { entry_net / notional * BPS_DENOM } else { 0.0 };
    let entry_net_maker_bps = if notional > 0.0 { entry_net_maker / notional * BPS_DENOM } else { 0.0 };
    if !entry_net.is_finite() || !entry_net_maker.is_finite() || gas_usd <= 0. || adverse_usd < 0. || q.amount.is_zero() {
        return Err("bad_costs");
    }
    Ok(Basis {
        eth_block: q.block,
        book_ms,
        size,
        notional,
        entry_spread,
        hedge_limit,
        gas_limit,
        gas_usd,
        taker_usd,
        adverse_usd,
        funding_usd,
        exit_reserve,
        entry_net,
        entry_net_bps,
        maker_usd,
        maker_exit_reserve,
        entry_net_maker,
        entry_net_maker_bps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cross_chain::shadow::SHADOW_POOLS;
    fn plan() -> CrossPlan {
        CrossPlan { optimal_size_base: 1.239, direction: CrossDirection::SellEthBuyHl, ..Default::default() }
    }
    #[test]
    fn fixed_lots_and_actual_stable_path() {
        let a = Request::new(&SHADOW_POOLS[7], &plan(), 2).unwrap();
        assert_eq!(a.quantity(), 1.23);
        assert_eq!(a.units, U256::from(1_230_000_000_000_000_000u128));
        assert_eq!(a.path.len(), 66);
        assert_eq!(&a.path[23..43], ETH_WETH.as_slice());
        assert_eq!(&a.path[46..], ETH_USDC.as_slice());
        let b = Request::new(&SHADOW_POOLS[2], &plan(), 4).unwrap();
        assert_eq!(b.stable, ETH_USDT);
        assert!(b.direct());
    }
    #[test]
    fn full_hedge_and_real_timestamps_are_mandatory() {
        let req = Request::new(&SHADOW_POOLS[7], &plan(), 2).unwrap();
        let q = StableQuote { amount: U256::from(130_000_000), gas: 150000, block: 80, block_time: 9, base_fee: 10_000_000 };
        let mut a = CrossAsset::default();
        a.set_symbol(b"AAVE");
        let params = CrossChainParams::default();
        let mut book = json!({"coin":"AAVE","time":9800,"levels":[[{"px":"99","sz":"12"}],[{"px":"100","sz":"1.22"}]]});
        assert_eq!(price(&req, q, &book, &a, &params, 10000).unwrap_err(), "partial_depth");
        book["levels"][1][0]["sz"] = json!("1.23");
        let quote = price(&req, q, &book, &a, &params, 10000).unwrap();
        assert_eq!(quote.notional, 123.);
        assert!((quote.taker_usd - 0.05535).abs() < 1e-10);
        assert!(quote.entry_net < quote.entry_spread - quote.taker_usd - quote.gas_usd);
        for bad in [0, 9_499, 10_001] {
            book["time"] = json!(bad);
            assert_eq!(price(&req, q, &book, &a, &params, 10000).unwrap_err(), "stale_book");
        }
    }

    #[test]
    fn multi_size_quoting_and_maker_vs_taker_pnl() {
        let mut a = CrossAsset::default();
        a.set_symbol(b"UNI");
        a.perp_taker_fee_bps = LIVE_TAKER_BPS;
        let p = CrossChainParams { eth_price_usd: 2000., eth_gas_price_gwei: 1., adverse_bps: 3., ..CrossChainParams::default() };
        let b = json!({"coin":"UNI","time":100_000,"levels":[[{"px":"5.10","sz":"5000"}],[{"px":"5.11","sz":"5000"}]]});
        for &sz in &QUOTE_NOTIONALS_USD {
            let req = Request::for_notional(&SHADOW_POOLS[3], CrossDirection::SellEthBuyHl, sz, 5.10, 2).unwrap();
            assert!((req.quantity() * 5.10 - sz).abs() < 1.0, "size={sz}");
            let out_usdc = ((req.quantity() * 5.15) * 1e6) as u128;
            let q = StableQuote { block: 9, block_time: 100, base_fee: 100_000_000, amount: U256::from(out_usdc), gas: 160_000 };
            let basis = price(&req, q, &b, &a, &p, 100_100).unwrap();
            let diff = basis.entry_net_maker - basis.entry_net;
            let expected = basis.notional * 6.0 / BPS_DENOM;
            assert!((diff - expected).abs() < 1e-6, "diff={diff} expected={expected}");
            assert!((basis.entry_net_maker_bps - basis.entry_net_bps - 6.0).abs() < 1e-4);
        }
    }
}
