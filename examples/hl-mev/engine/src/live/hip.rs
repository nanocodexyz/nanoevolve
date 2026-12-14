//! HyperCore Native On-Chain Engine (Zero CEX!):
//! 1. Live WebSocket L2 Orderbook & Clearinghouse Stream integration (`wss://api.hyperliquid.xyz/ws`)
//!    eliminating REST polling and `stale_book` skips.
//! 2. HIP-3 Cross-DEX Funding & Basis Engine across active builder DEXs (`xyz`, `io`, `para`, `mkts`),
//!    skipping delisted DEXs, enforcing canonical underlying-asset & unit-scale matching (blocking
//!    `para:STX` vs `Main:STX` and `para:ANTH` vs `io:ANTH` mismatches), and modeling exact
//!    HIP-3 deployer fee shares + growth-mode 90% discounts.
//! 3. Main Spot <-> Perp Carry (joining `spotMetaAndAssetCtxs` strictly by `coin`, NEVER array index!).
//! 4. HyperCore CLOB Liquidation-Cascade Passive ALO Bidding.

use crate::cross_chain::hl_ws::{
    HyperCoreWsCache, HyperCoreWsConfig, HyperCoreWsHandle, fresh_book_ws_or_rest,
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FRESH_MS: u64 = 500;
const PAIRS_PER_SAMPLE: usize = 2;
const MAX_OUTCOMES: usize = 12;
const INFO: &str = "https://api.hyperliquid.xyz/info";

/// Primary active HIP-3 perp DEXs on HyperCore mainnet.
pub const ACTIVE_HIP3_DEXS: &[&str] = &["xyz", "io", "para", "mkts"];

/// HyperCore base fee tiers in basis points.
pub const HYPERCORE_MAKER_ALO_BPS: f64 = 1.5;
pub const HYPERCORE_TAKER_BPS: f64 = 4.5;
/// HIP-3 Growth Mode grants a 90% discount on both protocol and deployer fees (10% payable).
pub const HIP3_GROWTH_MODE_DISCOUNT: f64 = 0.90;
/// Hours per year for funding APR annualization.
pub const HOURS_PER_YEAR: f64 = 8_760.0;
/// Target equity carry APR floor / ceiling (%) for HIP-3 cross-DEX spreads.
pub const TARGET_EQUITY_APR_MIN_PCT: f64 = 17.0;
#[allow(dead_code)]
pub const TARGET_EQUITY_APR_MAX_PCT: f64 = 50.0;
/// Maximum allowed oracle divergence (2%) for two perp markets to represent the same unit & asset.
pub const MAX_ORACLE_PARITY_DIFF: f64 = 0.02;
/// Oracle ratio divergence (>5%) explicitly classified as a unit-scale mismatch (e.g. para:ANTH vs io:ANTH).
pub const UNIT_SCALE_DIFF_THRESHOLD: f64 = 0.05;
/// Maximum allowed spot-vs-perp oracle divergence (20%) to guard against mis-mapped spot coins.
pub const MAX_SPOT_PERP_ORACLE_DIFF: f64 = 0.20;

type Books = BTreeMap<String, Book>;

fn decimal(v: &Value) -> Option<f64> {
    let n = v.as_str()?.parse::<f64>().ok()?;
    (n.is_finite() && n > 0.).then_some(n)
}

fn signed_decimal(v: &Value) -> Option<f64> {
    let n = v
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| v.as_f64())?;
    n.is_finite().then_some(n)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssetClass {
    Crypto,
    EquityOrPreIpo,
    IndexOrMacro,
    Commodity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchRejectReason {
    SameDex,
    DelistedOrHalted,
    CollateralMismatch,
    InvalidOracle,
    DifferentUnderlying,
    AssetClassCollision,
    UnitScaleMismatch,
}

/// Exact HIP-3 deployer fee share + growth-mode discount model.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hip3FeeModel {
    pub is_hip3: bool,
    /// Deployer fee scale from `meta["deployerFeeScale"]` (typically 1.0 = 50/50 split -> 2x base).
    pub deployer_fee_scale: f64,
    /// `meta["growthMode"] == "enabled"`: 90% discount on both protocol and deployer fees.
    pub growth_mode: bool,
}

impl Default for Hip3FeeModel {
    fn default() -> Self {
        Self {
            is_hip3: false,
            deployer_fee_scale: 0.0,
            growth_mode: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeeBreakdown {
    pub protocol_bps: f64,
    pub deployer_bps: f64,
    pub total_bps: f64,
    pub growth_mode_discount: bool,
}

impl Hip3FeeModel {
    pub fn main_perp() -> Self {
        Self {
            is_hip3: false,
            deployer_fee_scale: 0.0,
            growth_mode: false,
        }
    }

    pub fn hip3(deployer_fee_scale: f64, growth_mode: bool) -> Self {
        Self {
            is_hip3: true,
            deployer_fee_scale: if deployer_fee_scale.is_finite() {
                deployer_fee_scale.clamp(0.0, 3.0)
            } else {
                1.0
            },
            growth_mode,
        }
    }

    pub fn breakdown(&self, is_maker_alo: bool) -> FeeBreakdown {
        let base = if is_maker_alo {
            HYPERCORE_MAKER_ALO_BPS
        } else {
            HYPERCORE_TAKER_BPS
        };
        if !self.is_hip3 {
            return FeeBreakdown {
                protocol_bps: base,
                deployer_bps: 0.0,
                total_bps: base,
                growth_mode_discount: false,
            };
        }
        let mult = if self.growth_mode {
            1.0 - HIP3_GROWTH_MODE_DISCOUNT
        } else {
            1.0
        };
        let protocol_bps = base * mult;
        let deployer_bps = base * self.deployer_fee_scale.clamp(0.0, 3.0) * mult;
        FeeBreakdown {
            protocol_bps,
            deployer_bps,
            total_bps: protocol_bps + deployer_bps,
            growth_mode_discount: self.growth_mode,
        }
    }

    pub fn maker_alo_bps(&self) -> f64 {
        self.breakdown(true).total_bps
    }

    pub fn taker_bps(&self) -> f64 {
        self.breakdown(false).total_bps
    }
}

/// Active HIP-3 DEX metadata from `perpDexs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hip3DexMeta {
    pub name: String,
    pub deployer: String,
    pub oi_caps_usd: BTreeMap<String, f64>,
    pub funding_multipliers: BTreeMap<String, f64>,
}

/// Full HIP-3 or Main Perp market snapshot parsed from `metaAndAssetCtxs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hip3Market {
    pub name: String,
    pub dex: String,
    pub raw_symbol: String,
    pub canonical_symbol: String,
    pub asset_class: AssetClass,
    pub collateral_token: u64,
    pub sz_decimals: u8,
    pub max_leverage: u32,
    pub oracle_px: f64,
    pub mark_px: f64,
    pub mid_px: f64,
    /// Hourly funding rate as decimal (e.g. 0.00005 = 0.5 bps/hr = 43.8% APR).
    pub funding_hourly: f64,
    pub open_interest: f64,
    pub oi_cap_usd: Option<f64>,
    pub day_ntl_vlm_usd: f64,
    pub fee_model: Hip3FeeModel,
    pub halted: bool,
}

/// Spot market context joined strictly by `coin` from `spotMetaAndAssetCtxs` (NEVER array index).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpotMarketCtx {
    pub coin: String,
    pub pair_index: u64,
    pub base_token: String,
    pub quote_token: String,
    pub canonical_perp_coin: String,
    pub mark_px: f64,
    pub mid_px: f64,
    pub day_ntl_vlm_usd: f64,
}

/// Parsed L2 book summary (top-of-book + depth for carry & cascade scanning).
#[derive(Clone, Copy, Debug)]
pub struct Book {
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub bid_depth_usd: f64,
    pub ask_depth_usd: f64,
}

/// HIP-3 Cross-DEX funding & basis carry opportunity.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hip3CarryOpportunity {
    pub canonical_symbol: String,
    pub asset_class: AssetClass,
    pub long_market: String,
    pub short_market: String,
    pub long_dex: String,
    pub short_dex: String,
    pub long_px: f64,
    pub short_px: f64,
    pub entry_basis_bps: f64,
    pub hourly_funding_diff_bps: f64,
    pub gross_funding_apr_pct: f64,
    pub long_maker_bps: f64,
    pub short_maker_bps: f64,
    pub roundtrip_maker_alo_bps: f64,
    pub roundtrip_taker_bps: f64,
    pub net_carry_maker_bps: f64,
    pub net_carry_taker_bps: f64,
    pub net_apr_maker_pct: f64,
    pub net_apr_taker_pct: f64,
    pub breakeven_hours_maker: f64,
    pub breakeven_hours_taker: f64,
    pub in_target_equity_band: bool,
}

/// Main Spot <-> Perp carry opportunity.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpotPerpCarryOpportunity {
    pub symbol: String,
    pub spot_coin: String,
    pub perp_coin: String,
    pub spot_px: f64,
    pub perp_px: f64,
    pub basis_bps: f64,
    pub perp_funding_apr_pct: f64,
    pub roundtrip_maker_alo_bps: f64,
    pub roundtrip_taker_bps: f64,
    pub net_apr_maker_pct: f64,
    pub net_apr_taker_pct: f64,
    pub direction: &'static str,
}

/// Configuration for HyperCore CLOB liquidation-cascade passive ALO bidding.
#[derive(Clone, Copy, Debug)]
pub struct CascadeBidConfig {
    /// Minimum downward mark-vs-oracle dislocation (bps) to trigger cascade bidding.
    pub min_dislocation_bps: f64,
    /// Maximum bid-side depth share (0..1) indicating ask-heavy liquidation flush.
    pub max_bid_depth_share: f64,
    /// Passive ALO bid ladder offsets below reference price in bps.
    pub ladder_offsets_bps: [f64; 3],
    /// Weights across the 3 ladder tiers (must sum to 1.0).
    pub ladder_weights: [f64; 3],
    /// Maximum notional per cascade event in USD.
    pub max_notional_usd: f64,
    /// Hard inventory cap in USD.
    pub max_inventory_usd: f64,
}

impl Default for CascadeBidConfig {
    fn default() -> Self {
        Self {
            min_dislocation_bps: 25.0,
            max_bid_depth_share: 0.35,
            ladder_offsets_bps: [15.0, 35.0, 65.0],
            ladder_weights: [0.25, 0.35, 0.40],
            max_notional_usd: 10_000.0,
            max_inventory_usd: 50_000.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct CascadeBidLevel {
    pub limit_px: f64,
    pub notional_usd: f64,
    pub size_base: f64,
    pub expected_net_edge_bps: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CascadeBidPlan {
    pub coin: String,
    pub oracle_px: f64,
    pub mark_px: f64,
    pub dislocation_bps: f64,
    pub bid_depth_share: f64,
    pub maker_alo_bps: f64,
    pub total_notional_usd: f64,
    pub levels: [CascadeBidLevel; 3],
}

fn top_and_depth(side: &Value) -> (Option<f64>, f64) {
    let Some(arr) = side.as_array() else {
        return (None, 0.0);
    };
    let mut best = None;
    let mut depth = 0.0;
    for (i, x) in arr.iter().take(10).enumerate() {
        let Some(sz) = decimal(&x["sz"]) else {
            continue;
        };
        let Some(px) = decimal(&x["px"]) else {
            continue;
        };
        if i == 0 {
            best = Some(px);
        }
        depth += px * sz;
    }
    (best, depth)
}

fn read_book(coin: &str, book: &Value, now: u64) -> Result<Book, &'static str> {
    if book["coin"].as_str() != Some(coin) || book["levels"].as_array().map(Vec::len) != Some(2) {
        return Err("invalid");
    }
    let t = book["time"].as_u64().ok_or("invalid")?;
    if now.checked_sub(t).is_none_or(|age| age > FRESH_MS) {
        return Err("stale");
    }
    let (bid, bid_depth_usd) = top_and_depth(&book["levels"][0]);
    let (ask, ask_depth_usd) = top_and_depth(&book["levels"][1]);
    if bid.zip(ask).is_some_and(|(b, a)| b >= a) {
        return Err("crossed");
    }
    if bid.is_none() && ask.is_none() {
        return Err("empty");
    }
    Ok(Book {
        bid,
        ask,
        bid_depth_usd,
        ask_depth_usd,
    })
}

async fn info(c: &reqwest::Client, body: Value) -> Option<Value> {
    c.post(INFO)
        .json(&body)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()
}

/// Extract active HIP-3 perp DEX names from `perpDexs`, skipping `null`, delisted DEXs,
/// and DEXs with zero streaming OI caps (when `assetToStreamingOiCap` is present).
pub fn parse_active_perp_dexs(v: &Value) -> Vec<Hip3DexMeta> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in v.as_array().into_iter().flatten() {
        if item.is_null() || item["isDelisted"] == true {
            continue;
        }
        let Some(name) = item["name"].as_str().or_else(|| item.as_str()) else {
            continue;
        };
        if name.is_empty() || name.len() > 32 || !seen.insert(name.to_string()) {
            continue;
        }
        let mut oi_caps_usd = BTreeMap::new();
        let has_cap_field = item.get("assetToStreamingOiCap").and_then(|x| x.as_array()).is_some();
        if let Some(caps) = item["assetToStreamingOiCap"].as_array() {
            for pair in caps {
                if let (Some(coin), Some(cap)) = (
                    pair.get(0).and_then(|x| x.as_str()),
                    pair.get(1).and_then(decimal),
                ) {
                    oi_caps_usd.insert(coin.to_string(), cap);
                }
            }
        }
        // Skip delisted/empty DEXs such as `abcd` that have an empty OI cap list on mainnet.
        if has_cap_field && oi_caps_usd.is_empty() {
            continue;
        }
        let mut funding_multipliers = BTreeMap::new();
        if let Some(mults) = item["assetToFundingMultiplier"].as_array() {
            for pair in mults {
                if let (Some(coin), Some(m)) = (
                    pair.get(0).and_then(|x| x.as_str()),
                    pair.get(1).and_then(decimal),
                ) {
                    funding_multipliers.insert(coin.to_string(), m);
                }
            }
        }
        out.push(Hip3DexMeta {
            name: name.to_string(),
            deployer: item["deployer"].as_str().unwrap_or("").to_string(),
            oi_caps_usd,
            funding_multipliers,
        });
        if out.len() >= 32 {
            break;
        }
    }
    out
}

#[cfg(test)]
fn dex_names(v: &Value) -> BTreeSet<&str> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter(|x| {
            if x.is_null() || x["isDelisted"] == true {
                return false;
            }
            if let Some(caps) = x.get("assetToStreamingOiCap").and_then(|c| c.as_array()) {
                return !caps.is_empty();
            }
            true
        })
        .filter_map(|x| x["name"].as_str().or_else(|| x.as_str()))
        .filter(|s| !s.is_empty() && s.len() <= 32)
        .take(32)
        .collect()
}

/// Canonicalize a HyperCore market symbol and classify its asset class so cross-asset ticker
/// collisions (such as `para:STX` / `xyz:STX` Seagate equity vs `Main:STX` Stacks crypto)
/// are structurally blocked before any price comparison.
pub fn canonicalize_underlying(dex: &str, raw_symbol: &str) -> (AssetClass, String) {
    let upper = raw_symbol.trim().to_ascii_uppercase();
    let is_main = dex.is_empty() || dex.eq_ignore_ascii_case("main") || dex.eq_ignore_ascii_case("native");

    // Strip common HyperCore unit/spot wrapper prefixes on Main (e.g. UBTC -> BTC, UETH -> ETH)
    if is_main {
        let crypto_sym = match upper.as_str() {
            "UBTC" => "BTC",
            "UETH" => "ETH",
            "USOL" => "SOL",
            "UXRP" => "XRP",
            other => other,
        };
        return (AssetClass::Crypto, crypto_sym.to_string());
    }

    // Known equity / pre-IPO tickers on HIP-3 DEXs that collide with Main crypto tickers or
    // represent equities/pre-IPO shares.
    match upper.as_str() {
        // Explicit collision guard: STX on HIP-3 (xyz:STX, para:STX) is Seagate Technology equity,
        // NOT Stacks crypto (Main:STX)!
        "STX" => return (AssetClass::EquityOrPreIpo, "EQ:STX".to_string()),
        // Pre-IPO / private company markets (still subject to strict unit-scale check!)
        "ANTH" | "ANTHROPIC" => return (AssetClass::EquityOrPreIpo, "PREIPO:ANTH".to_string()),
        "OAI" | "OPENAI" => return (AssetClass::EquityOrPreIpo, "PREIPO:OPENAI".to_string()),
        "SPACEX" => return (AssetClass::EquityOrPreIpo, "PREIPO:SPACEX".to_string()),
        // Equity indices
        "SP500" | "USA500" | "US500" | "SPX500" => {
            return (AssetClass::IndexOrMacro, "IDX:SP500".to_string());
        }
        "NDX" | "NAS100" | "USTECH100" | "XYZ100" => {
            return (AssetClass::IndexOrMacro, "IDX:NDX100".to_string());
        }
        "TOTAL2" | "TOTAL3" | "BVIV" | "DXY" | "VIX" => {
            return (AssetClass::IndexOrMacro, format!("IDX:{upper}"));
        }
        // Commodities
        "GOLD" | "XAU" | "PAXG" => return (AssetClass::Commodity, "CMDTY:XAU".to_string()),
        "SILVER" | "XAG" => return (AssetClass::Commodity, "CMDTY:XAG".to_string()),
        "OIL" | "CL" | "WTI" => return (AssetClass::Commodity, "CMDTY:WTI".to_string()),
        "BRENTOIL" | "BRENT" => return (AssetClass::Commodity, "CMDTY:BRENT".to_string()),
        "COPPER" | "ALUMINIUM" | "CORN" => {
            return (AssetClass::Commodity, format!("CMDTY:{upper}"));
        }
        // Pure crypto perps listed on HIP-3 DEXs (e.g. hyna:BTC, hyna:XRP, xyz:BTC)
        "BTC" | "ETH" | "SOL" | "HYPE" | "XRP" | "DOGE" | "SUI" | "AVAX" | "LINK" | "AAVE"
        | "UNI" | "ARB" | "OP" | "PURR" => return (AssetClass::Crypto, upper),
        // Default on HIP-3 DEXs: equity ticker (AAPL, NVDA, TSLA, MSFT, AMZN, META, COIN, ...)
        _ => (AssetClass::EquityOrPreIpo, format!("EQ:{upper}")),
    }
}

/// Parse active markets for a HIP-3 DEX (or `"main"` when `dex == "main"`) from `metaAndAssetCtxs`,
/// capturing deployer fee shares, growth-mode discounts, funding rates, OI caps, and skipping delisted assets.
pub fn parse_hip3_markets(
    dex: &str,
    v: &Value,
    dex_meta: Option<&Hip3DexMeta>,
) -> Option<Vec<Hip3Market>> {
    let is_main = dex.is_empty() || dex == "main";
    let quote = v[0]["collateralToken"].as_u64().unwrap_or(0);
    let u = v[0]["universe"].as_array()?;
    let a = v[1].as_array()?;
    if u.len() != a.len() || u.len() > 4096 {
        return None;
    }
    let mut out = Vec::with_capacity(u.len());
    for (m, q) in u.iter().zip(a) {
        let Some(id) = m["name"].as_str() else {
            continue;
        };
        if m["isDelisted"] == true {
            continue;
        }
        let raw_symbol = if is_main {
            if id.contains(':') {
                continue;
            }
            id
        } else {
            let Some((prefix, suffix)) = id.split_once(':') else {
                continue;
            };
            if prefix != dex {
                continue;
            }
            suffix
        };
        let Some(oracle_px) = decimal(&q["oraclePx"]) else {
            continue;
        };
        let mark_px = decimal(&q["markPx"]).unwrap_or(oracle_px);
        let mid_px = decimal(&q["midPx"]).unwrap_or(mark_px);
        let funding_hourly = signed_decimal(&q["funding"]).unwrap_or(0.0);
        let open_interest = signed_decimal(&q["openInterest"]).unwrap_or(0.0).max(0.0);
        let day_ntl_vlm_usd = signed_decimal(&q["dayNtlVlm"]).unwrap_or(0.0).max(0.0);
        let sz_decimals = m["szDecimals"].as_u64().unwrap_or(2).min(8) as u8;
        let max_leverage = m["maxLeverage"].as_u64().unwrap_or(10) as u32;

        let fee_model = if is_main {
            Hip3FeeModel::main_perp()
        } else {
            let scale = signed_decimal(&m["deployerFeeScale"]).unwrap_or(1.0);
            let growth = m["growthMode"].as_str() == Some("enabled")
                || m["growthMode"].as_bool() == Some(true);
            Hip3FeeModel::hip3(scale, growth)
        };
        let (asset_class, canonical_symbol) = canonicalize_underlying(dex, raw_symbol);
        let oi_cap_usd = dex_meta.and_then(|dm| dm.oi_caps_usd.get(id).copied());

        out.push(Hip3Market {
            name: id.to_string(),
            dex: if is_main { "main".to_string() } else { dex.to_string() },
            raw_symbol: raw_symbol.to_string(),
            canonical_symbol,
            asset_class,
            collateral_token: quote,
            sz_decimals,
            max_leverage,
            oracle_px,
            mark_px,
            mid_px,
            funding_hourly,
            open_interest,
            oi_cap_usd,
            day_ntl_vlm_usd,
            fee_model,
            halted: false,
        });
    }
    Some(out)
}

/// Strictly validate whether two perpetual markets represent the SAME canonical underlying asset,
/// SAME asset class, SAME quote collateral, and SAME unit scale.
/// Blocks `para:STX` vs `Main:STX` (`AssetClassCollision` / `DifferentUnderlying`) and
/// `para:ANTH` (~$120) vs `io:ANTH` (~$2120) (`UnitScaleMismatch`).
pub fn validate_comparable(a: &Hip3Market, b: &Hip3Market) -> Result<(), MatchRejectReason> {
    if a.halted || b.halted {
        return Err(MatchRejectReason::DelistedOrHalted);
    }
    if a.dex == b.dex {
        return Err(MatchRejectReason::SameDex);
    }
    if a.collateral_token != b.collateral_token {
        return Err(MatchRejectReason::CollateralMismatch);
    }
    if !a.oracle_px.is_finite() || !b.oracle_px.is_finite() || a.oracle_px <= 0.0 || b.oracle_px <= 0.0 {
        return Err(MatchRejectReason::InvalidOracle);
    }
    if a.asset_class != b.asset_class {
        return Err(MatchRejectReason::AssetClassCollision);
    }
    if a.canonical_symbol != b.canonical_symbol {
        return Err(MatchRejectReason::DifferentUnderlying);
    }
    let ratio = a.oracle_px / b.oracle_px;
    let diff = (ratio - 1.0).abs();
    if diff > UNIT_SCALE_DIFF_THRESHOLD {
        return Err(MatchRejectReason::UnitScaleMismatch);
    }
    if diff > MAX_ORACLE_PARITY_DIFF {
        return Err(MatchRejectReason::UnitScaleMismatch);
    }
    Ok(())
}

/// Join `spotMetaAndAssetCtxs` strictly by `ctx["coin"] == universe_entry["name"]` (NEVER array index!).
/// Also resolves `tokens` strictly by `token["index"]`, not array offset.
pub fn parse_spot_meta_and_ctxs(v: &Value) -> BTreeMap<String, SpotMarketCtx> {
    let mut out = BTreeMap::new();
    let Some(meta) = v.get(0) else {
        return out;
    };
    let Some(ctxs) = v.get(1).and_then(|x| x.as_array()) else {
        return out;
    };
    let Some(tokens_arr) = meta.get("tokens").and_then(|x| x.as_array()) else {
        return out;
    };
    let Some(universe) = meta.get("universe").and_then(|x| x.as_array()) else {
        return out;
    };

    // Index tokens by explicit token["index"]
    let mut token_by_index: BTreeMap<u64, String> = BTreeMap::new();
    for t in tokens_arr {
        if let (Some(idx), Some(name)) = (t["index"].as_u64(), t["name"].as_str()) {
            token_by_index.insert(idx, name.to_string());
        }
    }

    // Index assetCtxs strictly by ctx["coin"] — NEVER by array position!
    let mut ctx_by_coin: BTreeMap<&str, &Value> = BTreeMap::new();
    for ctx in ctxs {
        if let Some(coin) = ctx["coin"].as_str() {
            ctx_by_coin.insert(coin, ctx);
        }
    }

    for u in universe {
        let Some(coin) = u["name"].as_str() else {
            continue;
        };
        let Some(pair_index) = u["index"].as_u64() else {
            continue;
        };
        let Some(tok_pair) = u["tokens"].as_array() else {
            continue;
        };
        if tok_pair.len() != 2 {
            continue;
        }
        let (Some(base_idx), Some(quote_idx)) = (tok_pair[0].as_u64(), tok_pair[1].as_u64()) else {
            continue;
        };
        let (Some(base_token), Some(quote_token)) =
            (token_by_index.get(&base_idx), token_by_index.get(&quote_idx))
        else {
            continue;
        };
        let Some(ctx) = ctx_by_coin.get(coin) else {
            continue;
        };
        let Some(mark_px) = decimal(&ctx["markPx"]).or_else(|| decimal(&ctx["midPx"])) else {
            continue;
        };
        let mid_px = decimal(&ctx["midPx"]).unwrap_or(mark_px);
        let day_ntl_vlm_usd = signed_decimal(&ctx["dayNtlVlm"]).unwrap_or(0.0).max(0.0);
        let (_, canonical_perp_coin) = canonicalize_underlying("main", base_token);

        out.insert(
            coin.to_string(),
            SpotMarketCtx {
                coin: coin.to_string(),
                pair_index,
                base_token: base_token.clone(),
                quote_token: quote_token.clone(),
                canonical_perp_coin,
                mark_px,
                mid_px,
                day_ntl_vlm_usd,
            },
        );
    }
    out
}

/// Scan all verified comparable HIP-3 cross-DEX pairs for funding + basis carry opportunities.
/// Computes exact net carry for both Maker ALO (1.5 bps base) and Taker (4.5 bps base) legs
/// including HIP-3 deployer fee shares and growth-mode discounts.
pub fn scan_hip3_cross_dex_carry(
    markets: &[Hip3Market],
    books: &Books,
    horizon_hours: f64,
) -> Vec<Hip3CarryOpportunity> {
    let horizon = horizon_hours.max(1.0);
    let mut opps = Vec::new();

    for (i, a) in markets.iter().enumerate() {
        for b in &markets[i + 1..] {
            if validate_comparable(a, b).is_err() {
                continue;
            }
            // Choose direction that maximizes funding carry (short higher-funding leg, long lower-funding leg).
            let (long_m, short_m) = if b.funding_hourly >= a.funding_hourly {
                (a, b)
            } else {
                (b, a)
            };

            let long_px = books
                .get(&long_m.name)
                .and_then(|bk| bk.ask)
                .unwrap_or(long_m.mark_px);
            let short_px = books
                .get(&short_m.name)
                .and_then(|bk| bk.bid)
                .unwrap_or(short_m.mark_px);
            if long_px <= 0.0 || short_px <= 0.0 {
                continue;
            }

            let entry_basis_bps = ((short_px - long_px) / long_px) * 10_000.0;
            let hourly_diff = short_m.funding_hourly - long_m.funding_hourly;
            let hourly_funding_diff_bps = hourly_diff * 10_000.0;
            let gross_funding_apr_pct = hourly_diff * HOURS_PER_YEAR * 100.0;

            let long_maker_bps = long_m.fee_model.maker_alo_bps();
            let short_maker_bps = short_m.fee_model.maker_alo_bps();
            let long_taker_bps = long_m.fee_model.taker_bps();
            let short_taker_bps = short_m.fee_model.taker_bps();

            // Round-trip (open + close both legs) fees
            let roundtrip_maker_alo_bps = 2.0 * (long_maker_bps + short_maker_bps);
            let roundtrip_taker_bps = 2.0 * (long_taker_bps + short_taker_bps);

            let carry_gross_bps = entry_basis_bps + hourly_funding_diff_bps * horizon;
            let net_carry_maker_bps = carry_gross_bps - roundtrip_maker_alo_bps;
            let net_carry_taker_bps = carry_gross_bps - roundtrip_taker_bps;

            // Annualized net APR (%) over the holding horizon
            let ann_scale = (HOURS_PER_YEAR / horizon) / 100.0; // bps -> % annualized
            let net_apr_maker_pct = net_carry_maker_bps * ann_scale;
            let net_apr_taker_pct = net_carry_taker_bps * ann_scale;

            let breakeven_hours_maker = if hourly_funding_diff_bps > 1e-9 {
                ((roundtrip_maker_alo_bps - entry_basis_bps).max(0.0)) / hourly_funding_diff_bps
            } else {
                f64::INFINITY
            };
            let breakeven_hours_taker = if hourly_funding_diff_bps > 1e-9 {
                ((roundtrip_taker_bps - entry_basis_bps).max(0.0)) / hourly_funding_diff_bps
            } else {
                f64::INFINITY
            };

            let in_target_equity_band = long_m.asset_class == AssetClass::EquityOrPreIpo
                && net_apr_maker_pct >= TARGET_EQUITY_APR_MIN_PCT;

            opps.push(Hip3CarryOpportunity {
                canonical_symbol: long_m.canonical_symbol.clone(),
                asset_class: long_m.asset_class,
                long_market: long_m.name.clone(),
                short_market: short_m.name.clone(),
                long_dex: long_m.dex.clone(),
                short_dex: short_m.dex.clone(),
                long_px,
                short_px,
                entry_basis_bps,
                hourly_funding_diff_bps,
                gross_funding_apr_pct,
                long_maker_bps,
                short_maker_bps,
                roundtrip_maker_alo_bps,
                roundtrip_taker_bps,
                net_carry_maker_bps,
                net_carry_taker_bps,
                net_apr_maker_pct,
                net_apr_taker_pct,
                breakeven_hours_maker,
                breakeven_hours_taker,
                in_target_equity_band,
            });
        }
    }

    opps.sort_by(|a, b| {
        b.net_apr_maker_pct
            .partial_cmp(&a.net_apr_maker_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    opps
}

/// Scan Main Spot <-> Main Perp carry opportunities (cash-and-carry: long spot + short perp).
pub fn scan_main_spot_perp_carry(
    spot_markets: &BTreeMap<String, SpotMarketCtx>,
    main_perps: &[Hip3Market],
    books: &Books,
    horizon_hours: f64,
) -> Vec<SpotPerpCarryOpportunity> {
    let horizon = horizon_hours.max(1.0);
    let mut perp_by_sym: BTreeMap<&str, &Hip3Market> = BTreeMap::new();
    for p in main_perps {
        if p.dex == "main" && !p.halted {
            perp_by_sym.insert(p.canonical_symbol.as_str(), p);
        }
    }

    let mut opps = Vec::new();
    for spot in spot_markets.values() {
        if spot.quote_token != "USDC" {
            continue;
        }
        let Some(perp) = perp_by_sym.get(spot.canonical_perp_coin.as_str()) else {
            continue;
        };
        // Reject mis-mapped spot coins (>20% off perp oracle)
        let oracle_ratio = (spot.mark_px / perp.oracle_px - 1.0).abs();
        if !oracle_ratio.is_finite() || oracle_ratio > MAX_SPOT_PERP_ORACLE_DIFF {
            continue;
        }

        let spot_ask = books
            .get(&spot.coin)
            .and_then(|b| b.ask)
            .unwrap_or(spot.mid_px);
        let perp_bid = books
            .get(&perp.name)
            .and_then(|b| b.bid)
            .unwrap_or(perp.mark_px);
        if spot_ask <= 0.0 || perp_bid <= 0.0 {
            continue;
        }

        let basis_bps = ((perp_bid - spot_ask) / spot_ask) * 10_000.0;
        let perp_funding_apr_pct = perp.funding_hourly * HOURS_PER_YEAR * 100.0;

        // Round-trip fees (open + close on both Spot and Main Perp)
        let roundtrip_maker_alo_bps = 4.0 * HYPERCORE_MAKER_ALO_BPS; // 6.0 bps RT
        let roundtrip_taker_bps = 4.0 * HYPERCORE_TAKER_BPS; // 18.0 bps RT

        let funding_horizon_bps = perp.funding_hourly * 10_000.0 * horizon;
        let gross_bps = basis_bps + funding_horizon_bps;
        let ann_scale = (HOURS_PER_YEAR / horizon) / 100.0;
        let net_apr_maker_pct = (gross_bps - roundtrip_maker_alo_bps) * ann_scale;
        let net_apr_taker_pct = (gross_bps - roundtrip_taker_bps) * ann_scale;

        opps.push(SpotPerpCarryOpportunity {
            symbol: perp.canonical_symbol.clone(),
            spot_coin: spot.coin.clone(),
            perp_coin: perp.name.clone(),
            spot_px: spot_ask,
            perp_px: perp_bid,
            basis_bps,
            perp_funding_apr_pct,
            roundtrip_maker_alo_bps,
            roundtrip_taker_bps,
            net_apr_maker_pct,
            net_apr_taker_pct,
            direction: "long_spot_short_perp",
        });
    }

    opps.sort_by(|a, b| {
        b.net_apr_maker_pct
            .partial_cmp(&a.net_apr_maker_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    opps
}

/// Detect HyperCore CLOB liquidation-cascade flushes (mark trading significantly below oracle
/// and/or thinned bid book under ask-side liquidation pressure) and emit passive ALO bid ladders
/// bounded strictly by `cfg.max_notional_usd` and remaining `cfg.max_inventory_usd`.
pub fn scan_liquidation_cascade_bids(
    markets: &[Hip3Market],
    books: &Books,
    cfg: &CascadeBidConfig,
    current_inventory_usd: f64,
) -> Vec<CascadeBidPlan> {
    let remaining_cap = (cfg.max_inventory_usd - current_inventory_usd.abs()).max(0.0);
    if remaining_cap < 10.0 {
        return Vec::new();
    }

    let mut plans = Vec::new();
    for m in markets {
        if m.halted || m.oracle_px <= 0.0 || m.mark_px <= 0.0 {
            continue;
        }
        let Some(bk) = books.get(&m.name) else {
            continue;
        };
        let (Some(best_bid), Some(best_ask)) = (bk.bid, bk.ask) else {
            continue;
        };
        if best_bid >= best_ask {
            continue;
        }

        // Positive dislocation_bps means mark is flushing BELOW oracle (long liquidation cascade).
        let dislocation_bps = ((m.oracle_px - m.mark_px) / m.oracle_px) * 10_000.0;
        let total_depth = bk.bid_depth_usd + bk.ask_depth_usd;
        let bid_depth_share = if total_depth > 0.0 {
            bk.bid_depth_usd / total_depth
        } else {
            0.5
        };

        if dislocation_bps < cfg.min_dislocation_bps && bid_depth_share > cfg.max_bid_depth_share {
            continue;
        }
        if dislocation_bps < cfg.min_dislocation_bps * 0.5 {
            continue;
        }

        let maker_alo_bps = m.fee_model.maker_alo_bps();
        let total_notional = cfg.max_notional_usd.min(remaining_cap);
        let ref_px = best_bid.min(m.mark_px);
        let mut levels = [CascadeBidLevel {
            limit_px: 0.0,
            notional_usd: 0.0,
            size_base: 0.0,
            expected_net_edge_bps: 0.0,
        }; 3];
        let mut any_positive = false;
        for i in 0..3 {
            let offset_bps = cfg.ladder_offsets_bps[i];
            let limit_px = ref_px * (1.0 - offset_bps / 10_000.0);
            let notional_usd = total_notional * cfg.ladder_weights[i];
            let size_base = if limit_px > 0.0 { notional_usd / limit_px } else { 0.0 };
            // Mean-reversion target = oracle_px; deduct entry + exit ALO maker fees.
            let gross_rev_bps = ((m.oracle_px - limit_px) / limit_px) * 10_000.0;
            let expected_net_edge_bps = gross_rev_bps - 2.0 * maker_alo_bps;
            if expected_net_edge_bps > 0.0 {
                any_positive = true;
            }
            levels[i] = CascadeBidLevel {
                limit_px,
                notional_usd,
                size_base,
                expected_net_edge_bps,
            };
        }
        if any_positive {
            plans.push(CascadeBidPlan {
                coin: m.name.clone(),
                oracle_px: m.oracle_px,
                mark_px: m.mark_px,
                dislocation_bps,
                bid_depth_share,
                maker_alo_bps,
                total_notional_usd: total_notional,
                levels,
            });
        }
    }

    plans.sort_by(|a, b| {
        b.dislocation_bps
            .partial_cmp(&a.dislocation_bps)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    plans
}

fn spot_pair(m: &Value) -> Option<String> {
    let tokens = m["tokens"].as_array()?;
    let find = |s: &str| tokens.iter().find(|x| x["name"] == s)?["index"].as_u64();
    let pair = json!([find("HYPE")?, find("USDC")?]);
    m["universe"]
        .as_array()?
        .iter()
        .find(|v| v["tokens"] == pair)?["name"]
        .as_str()
        .map(str::to_string)
}

fn outcome_set(q: &Value) -> Option<Vec<String>> {
    if !q["settledNamedOutcomes"].as_array()?.is_empty() {
        return None;
    }
    let named = q["namedOutcomes"].as_array()?;
    if named.is_empty() || named.len() >= MAX_OUTCOMES {
        return None;
    }
    let names: BTreeSet<_> = std::iter::once(&q["fallbackOutcome"])
        .chain(named)
        .map(|v| Some(format!("#{}", v.as_u64()?.checked_mul(10)?)))
        .collect::<Option<_>>()?;
    (names.len() == named.len() + 1).then(|| names.into_iter().collect())
}

fn pair(a: &str, b: &str, books: &Books) -> Option<Value> {
    let x = books.get(a)?;
    let y = books.get(b)?;
    let ab = 10000. * (y.bid? / x.ask? - 1.);
    let ba = 10000. * (x.bid? / y.ask? - 1.);
    let (buy, sell) = if ab >= ba { (a, b) } else { (b, a) };
    Some(json!({"buy":buy,"sell":sell,"gross_top_bps":ab.max(ba)}))
}

// YES and NO sides of one outcome use the same liquidity. Only compare
// different outcomes of one question. A complete YES basket needs the
// fallback. A subset of k different NOs pays at least k-1 on resolution.
fn basket(names: &[String], books: &Books) -> Value {
    let asks: Option<f64> = names.iter().map(|k| books.get(k)?.ask).sum();
    let bids: Vec<f64> = names.iter().filter_map(|k| books.get(k)?.bid).collect();
    let no = (bids.len() >= 2).then(|| bids.iter().sum::<f64>() - 1.);
    json!({"outcomes":names,"yes_complete_gross":asks.map(|v|1.-v),"no_subset_size":bids.len(),"no_subset_gross":no})
}

/// Live HyperCore Native On-Chain Shadow & HIP-3 Carry Runner (Zero CEX!).
/// Uses the persistent HyperCore WebSocket L2 stream (`wss://api.hyperliquid.xyz/ws`)
/// for sub-second fresh books (with REST fallback on initial warmup), computes HIP-3
/// cross-DEX funding/basis carry, Main Spot<->Perp carry (joined by `coin`), and
/// CLOB liquidation-cascade passive ALO bids.
pub async fn run_hip_shadow(rpc: &str, count: usize) -> Result<Vec<Value>, String> {
    if !(1..=128).contains(&count) {
        return Err("hip-shadow expects 1..=128 samples".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "http client")?;

    let (d, s, main_raw, o) = tokio::join!(
        info(&client, json!({"type":"perpDexs"})),
        info(&client, json!({"type":"spotMetaAndAssetCtxs"})),
        info(&client, json!({"type":"metaAndAssetCtxs"})),
        info(&client, json!({"type":"outcomeMeta"}))
    );
    let dexs_val = d.ok_or("perpDexs unavailable")?;
    let spot_full = s.ok_or("spotMetaAndAssetCtxs unavailable")?;
    let main_perps_val = main_raw.ok_or("main metaAndAssetCtxs unavailable")?;
    let outcomes = o.ok_or("outcomeMeta unavailable")?;

    let active_dexs = parse_active_perp_dexs(&dexs_val);
    let spot_ctxs = parse_spot_meta_and_ctxs(&spot_full);
    let spot_hype = spot_pair(&spot_full[0]).ok_or("HYPE spot pair unavailable")?;
    let main_perps = parse_hip3_markets("main", &main_perps_val, None).unwrap_or_default();

    let mut hip3_markets = Vec::new();
    let mut missing = Vec::new();
    for dm in &active_dexs {
        let raw = info(&client, json!({"type":"metaAndAssetCtxs","dex":&dm.name})).await;
        if let Some(v) = raw.as_ref().and_then(|v| parse_hip3_markets(&dm.name, v, Some(dm))) {
            hip3_markets.extend(v);
        } else {
            missing.push(dm.name.clone());
        }
    }

    let mut pairs = Vec::new();
    for (i, a) in hip3_markets.iter().enumerate() {
        for b in &hip3_markets[i + 1..] {
            if validate_comparable(a, b).is_ok() {
                pairs.push((a.name.clone(), b.name.clone()));
            }
        }
    }

    // Subscribe to WebSocket stream for HYPE, spot_hype, and active HIP-3 pair coins
    let mut ws_coins: BTreeSet<String> = BTreeSet::from(["HYPE".to_string(), spot_hype.clone()]);
    for (a, b) in pairs.iter().take(16) {
        ws_coins.insert(a.clone());
        ws_coins.insert(b.clone());
    }
    let ws_cfg = HyperCoreWsConfig::for_coins(ws_coins, None)
        .with_hip3_dexs(ACTIVE_HIP3_DEXS.iter().copied());
    let ws_handle = HyperCoreWsHandle::spawn(ws_cfg);
    let _ = ws_handle.wait_ready(1, Duration::from_secs(2)).await;

    let qs: Vec<_> = outcomes["questions"]
        .as_array()
        .ok_or("missing questions")?
        .iter()
        .filter_map(outcome_set)
        .collect();
    let meta = json!({
        "hip3_active_dexs": active_dexs.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
        "hip3_dexs": active_dexs.len(),
        "hip3_missing": missing,
        "hip3_markets": hip3_markets.len(),
        "hip3_symbol_matches": pairs.len(),
        "hip4_outcomes": outcomes["outcomes"].as_array().map(Vec::len),
        "hip4_question_sets": qs.len(),
        "spot_pairs_joined_by_coin": spot_ctxs.len(),
        "main_perps": main_perps.len(),
    });

    let mut samples = Vec::with_capacity(count);
    let ws_cache: &HyperCoreWsCache = &ws_handle.cache;

    for round in 0..count {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
        }
        let height = tokio::time::timeout(Duration::from_secs(4), super::fetch_block(rpc, None)).await;
        let start = Instant::now();
        let selects: Vec<_> = if pairs.is_empty() {
            Vec::new()
        } else {
            (0..PAIRS_PER_SAMPLE.min(pairs.len()))
                .map(|j| &pairs[(PAIRS_PER_SAMPLE * round + j) % pairs.len()])
                .collect()
        };
        let group = qs.get(round % qs.len().max(1));
        let mut names: BTreeSet<&str> = BTreeSet::from(["HYPE", spot_hype.as_str()]);
        for (a, b) in &selects {
            names.insert(a.as_str());
            names.insert(b.as_str());
        }
        if let Some(nameset) = group {
            for k in nameset {
                names.insert(k.as_str());
            }
        }
        let requests = names
            .iter()
            .map(|&name| fresh_book_ws_or_rest(Some(ws_cache), &client, name));
        let replies = join_all(requests).await;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "clock")?
            .as_millis() as u64;
        let block = height.ok().and_then(Result::ok).and_then(|v| {
            u64::from_str_radix(v["number"].as_str()?.trim_start_matches("0x"), 16).ok()
        });
        let mut books = Books::new();
        let mut rejected = BTreeMap::new();
        for (&k, r) in names.iter().zip(replies) {
            match r.ok().as_ref().ok_or("request").and_then(|v| read_book(k, v, now)) {
                Ok(b) => {
                    books.insert(k.to_string(), b);
                }
                Err(reason) => {
                    rejected.insert(k, reason);
                }
            }
        }

        let hip3_carry = scan_hip3_cross_dex_carry(&hip3_markets, &books, 168.0);
        let spot_perp_carry = scan_main_spot_perp_carry(&spot_ctxs, &main_perps, &books, 168.0);
        let cascade_bids =
            scan_liquidation_cascade_bids(&main_perps, &books, &CascadeBidConfig::default(), 0.0);
        let comparisons: Vec<_> = selects
            .iter()
            .map(|(a, b)| json!({"symbols":[a,b],"spread":pair(a,b,&books)}))
            .collect();
        let ws_st = ws_cache.stats();

        samples.push(json!({
            "mode": "hypercore_native_ws_carry",
            "metadata": meta,
            "ws": {"connected": ws_st.connected, "l2_updates": ws_st.l2_updates, "mids_updates": ws_st.mids_updates, "ctx_updates": ws_st.ctx_updates},
            "block_context": block,
            "asof_ms": now,
            "fetch_ms": start.elapsed().as_millis(),
            "requested": names.len(),
            "fresh": books.len(),
            "rejected": rejected,
            "spot_perp": pair(&spot_hype, "HYPE", &books),
            "hip3": comparisons,
            "hip3_top_carry": hip3_carry.into_iter().take(5).collect::<Vec<_>>(),
            "main_spot_perp_top_carry": spot_perp_carry.into_iter().take(5).collect::<Vec<_>>(),
            "cascade_bids": cascade_bids.into_iter().take(3).collect::<Vec<_>>(),
            "hip4": group.map(|n| basket(n, &books))
        }));
    }

    ws_handle.shutdown();
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_market(
        name: &str,
        dex: &str,
        raw: &str,
        quote: u64,
        oracle: f64,
        funding_hourly: f64,
        fee_model: Hip3FeeModel,
    ) -> Hip3Market {
        let (asset_class, canonical_symbol) = canonicalize_underlying(dex, raw);
        Hip3Market {
            name: name.into(),
            dex: dex.into(),
            raw_symbol: raw.into(),
            canonical_symbol,
            asset_class,
            collateral_token: quote,
            sz_decimals: 2,
            max_leverage: 10,
            oracle_px: oracle,
            mark_px: oracle,
            mid_px: oracle,
            funding_hourly,
            open_interest: 1_000.0,
            oi_cap_usd: Some(50_000_000.0),
            day_ntl_vlm_usd: 5_000_000.0,
            fee_model,
            halted: false,
        }
    }

    #[test]
    fn active_perp_dex_parser_skips_delisted_and_empty_oi_dexs() {
        let v = json!([
            null,
            {"name":"xyz","deployer":"0x1","assetToStreamingOiCap":[["xyz:AAPL","200000000.0"]]},
            {"name":"xyz","deployer":"0x1","assetToStreamingOiCap":[["xyz:AAPL","200000000.0"]]},
            {"name":"io","deployer":"0x2","assetToStreamingOiCap":[["io:AAPL","50000000.0"]]},
            {"name":"para","deployer":"0x3","assetToStreamingOiCap":[["para:STX","10000000.0"]]},
            {"name":"mkts","deployer":"0x4","assetToStreamingOiCap":[["mkts:BVIV","5000000.0"]]},
            {"name":"abcd","deployer":"0x5","assetToStreamingOiCap":[]},
            {"name":"dead","isDelisted":true,"assetToStreamingOiCap":[["dead:FOO","100.0"]]}
        ]);
        let dexs = parse_active_perp_dexs(&v);
        let names: Vec<&str> = dexs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["xyz", "io", "para", "mkts"]);
        assert_eq!(dex_names(&v).len(), 4);
    }

    #[test]
    fn canonical_and_unit_scale_blocks_stx_and_anth_mismatches() {
        let fee = Hip3FeeModel::hip3(1.0, true);
        let para_stx = mk_market("para:STX", "para", "STX", 0, 513.66, -0.00002, fee);
        let xyz_stx = mk_market("xyz:STX", "xyz", "STX", 0, 510.79, -0.00009, fee);
        let main_stx = mk_market("STX", "main", "STX", 0, 0.85, 0.00001, Hip3FeeModel::main_perp());

        // para:STX vs Main:STX MUST be blocked (equity Seagate vs crypto Stacks!)
        assert_eq!(
            validate_comparable(&para_stx, &main_stx),
            Err(MatchRejectReason::AssetClassCollision)
        );
        // para:STX vs xyz:STX (both Seagate equity within ~0.56%) MUST match!
        assert!(validate_comparable(&para_stx, &xyz_stx).is_ok());

        // para:ANTH ($120.09) vs io:ANTH ($2119.70) MUST be blocked as UnitScaleMismatch!
        let para_anth = mk_market("para:ANTH", "para", "ANTH", 0, 120.09, -0.000008, fee);
        let io_anth = mk_market("io:ANTH", "io", "ANTH", 0, 2119.70, -0.000005, fee);
        assert_eq!(
            validate_comparable(&para_anth, &io_anth),
            Err(MatchRejectReason::UnitScaleMismatch)
        );

        // Collateral mismatch & same DEX blocked
        let diff_quote = mk_market("io:STX", "io", "STX", 5, 513.0, 0.0, fee);
        assert_eq!(
            validate_comparable(&para_stx, &diff_quote),
            Err(MatchRejectReason::CollateralMismatch)
        );
        assert_eq!(
            validate_comparable(&para_stx, &para_stx),
            Err(MatchRejectReason::SameDex)
        );
    }

    #[test]
    fn hip3_deployer_fee_share_and_growth_mode_discount_exact() {
        let main = Hip3FeeModel::main_perp();
        assert!((main.maker_alo_bps() - 1.5).abs() < 1e-12);
        assert!((main.taker_bps() - 4.5).abs() < 1e-12);

        // Standard HIP-3 (deployerFeeScale=1.0, no growth mode): 1x protocol + 1x deployer = 2x base
        let std_hip3 = Hip3FeeModel::hip3(1.0, false);
        let m_std = std_hip3.breakdown(true);
        let t_std = std_hip3.breakdown(false);
        assert!((m_std.protocol_bps - 1.5).abs() < 1e-12);
        assert!((m_std.deployer_bps - 1.5).abs() < 1e-12);
        assert!((m_std.total_bps - 3.0).abs() < 1e-12);
        assert!((t_std.total_bps - 9.0).abs() < 1e-12);

        // Growth mode HIP-3 (90% discount): 0.30 bps maker ALO, 0.90 bps taker
        let gm_hip3 = Hip3FeeModel::hip3(1.0, true);
        let m_gm = gm_hip3.breakdown(true);
        let t_gm = gm_hip3.breakdown(false);
        assert!((m_gm.total_bps - 0.30).abs() < 1e-12);
        assert!((t_gm.total_bps - 0.90).abs() < 1e-12);
        assert!(m_gm.growth_mode_discount);
    }

    #[test]
    fn spot_meta_joins_strictly_by_coin_never_by_array_index() {
        // Deliberately mismatched array lengths & shuffled ctx order (just like live mainnet 361 vs 1201!)
        let raw = json!([
            {
                "tokens": [
                    {"name": "USDC", "index": 0},
                    {"name": "PURR", "index": 1},
                    {"name": "HYPE", "index": 150}
                ],
                "universe": [
                    {"name": "PURR/USDC", "index": 0, "tokens": [1, 0]},
                    {"name": "@107", "index": 107, "tokens": [150, 0]}
                ]
            },
            [
                {"coin": "@999", "markPx": "999999.0", "midPx": "999999.0", "dayNtlVlm": "1.0"},
                {"coin": "@107", "markPx": "61.50", "midPx": "61.49", "dayNtlVlm": "25000000.0"},
                {"coin": "PURR/USDC", "markPx": "0.058", "midPx": "0.0581", "dayNtlVlm": "300000.0"}
            ]
        ]);
        let joined = parse_spot_meta_and_ctxs(&raw);
        assert_eq!(joined.len(), 2);
        let hype = joined.get("@107").expect("@107 joined by coin");
        assert_eq!(hype.base_token, "HYPE");
        assert_eq!(hype.quote_token, "USDC");
        assert_eq!(hype.canonical_perp_coin, "HYPE");
        assert!((hype.mark_px - 61.50).abs() < 1e-9, "must NOT read index 107 or index 1 blindly");
        let purr = joined.get("PURR/USDC").expect("PURR/USDC joined by coin");
        assert!((purr.mark_px - 0.058).abs() < 1e-9, "index 0 in ctxs was @999, coin join gets 0.058");
    }

    #[test]
    fn hip3_equity_carry_main_spot_perp_carry_and_cascade_bids() {
        let gm = Hip3FeeModel::hip3(1.0, true);
        // Equity spread: xyz:STX funding = -0.00009/hr vs para:STX funding = -0.00002/hr
        // Diff = 0.00007/hr = 61.32% gross APR!
        let xyz_stx = mk_market("xyz:STX", "xyz", "STX", 0, 511.0, -0.00009, gm);
        let para_stx = mk_market("para:STX", "para", "STX", 0, 511.2, -0.00002, gm);
        let main_stx = mk_market("STX", "main", "STX", 0, 0.85, 0.00001, Hip3FeeModel::main_perp());

        let mut books = Books::new();
        books.insert("xyz:STX".into(), Book { bid: Some(510.9), ask: Some(511.0), bid_depth_usd: 50_000.0, ask_depth_usd: 50_000.0 });
        books.insert("para:STX".into(), Book { bid: Some(511.2), ask: Some(511.3), bid_depth_usd: 50_000.0, ask_depth_usd: 50_000.0 });

        let opps = scan_hip3_cross_dex_carry(&[xyz_stx, para_stx, main_stx], &books, 168.0);
        assert_eq!(opps.len(), 1, "Main:STX must be excluded; only xyz:STX vs para:STX pairs");
        assert_eq!(opps[0].long_market, "xyz:STX");
        assert_eq!(opps[0].short_market, "para:STX");
        assert!(opps[0].in_target_equity_band, "must flag 17-50%+ APR equity spread");
        assert!(opps[0].net_apr_maker_pct > opps[0].net_apr_taker_pct);
        assert!(opps[0].net_apr_maker_pct > 50.0);

        // Main Spot<->Perp carry (HYPE @107 vs HYPE perp)
        let mut spot_map = BTreeMap::new();
        spot_map.insert(
            "@107".into(),
            SpotMarketCtx {
                coin: "@107".into(),
                pair_index: 107,
                base_token: "HYPE".into(),
                quote_token: "USDC".into(),
                canonical_perp_coin: "HYPE".into(),
                mark_px: 61.40,
                mid_px: 61.40,
                day_ntl_vlm_usd: 25_000_000.0,
            },
        );
        let mut hype_perp = mk_market("HYPE", "main", "HYPE", 0, 61.50, 0.00003, Hip3FeeModel::main_perp());
        hype_perp.mark_px = 61.55;
        let sp = scan_main_spot_perp_carry(&spot_map, &[hype_perp.clone()], &books, 168.0);
        assert_eq!(sp.len(), 1);
        assert!(sp[0].net_apr_maker_pct > 25.0);

        // Liquidation-cascade passive ALO bidding (mark flushing 60 bps below oracle + thin bids)
        hype_perp.oracle_px = 62.00;
        hype_perp.mark_px = 61.60; // ~64.5 bps below oracle
        books.insert(
            "HYPE".into(),
            Book {
                bid: Some(61.58),
                ask: Some(61.64),
                bid_depth_usd: 8_000.0,
                ask_depth_usd: 92_000.0, // 8% bid share = heavy liquidation flush
            },
        );
        let cfg = CascadeBidConfig::default();
        let bids = scan_liquidation_cascade_bids(&[hype_perp], &books, &cfg, 0.0);
        assert_eq!(bids.len(), 1);
        assert!(bids[0].total_notional_usd <= cfg.max_notional_usd);
        assert!(bids[0].levels[0].limit_px < 61.58, "ALO ladder must rest strictly below best bid");
        assert!(bids[0].levels[0].expected_net_edge_bps > 50.0);
    }

    #[test]
    fn outcome_baskets_include_fallback_and_exclude_partial_asks() {
        let q = json!({"fallbackOutcome":3,"namedOutcomes":[1,2],"settledNamedOutcomes":[]});
        let names = outcome_set(&q).unwrap();
        let mut books = Books::new();
        for k in &names[..2] {
            books.insert(k.clone(), Book { bid: Some(0.3), ask: Some(0.32), bid_depth_usd: 100.0, ask_depth_usd: 100.0 });
        }
        assert!(basket(&names, &books)["yes_complete_gross"].is_null());
        books.insert("#30".into(), Book { bid: Some(0.29), ask: Some(0.33), bid_depth_usd: 100.0, ask_depth_usd: 100.0 });
        assert!(basket(&names, &books)["yes_complete_gross"].as_f64().unwrap() > 0.);
        assert!(outcome_set(&json!({"fallbackOutcome":1,"namedOutcomes":[1,2],"settledNamedOutcomes":[]})).is_none());
    }

    #[test]
    fn stale_empty_crossed_and_future_are_not_spreads() {
        let mut v = json!({"coin":"X","time":100,"levels":[[{"px":"2","sz":"1"}],[{"px":"3","sz":"2"}]]});
        assert!(read_book("X", &v, 601).is_err());
        assert!(read_book("X", &v, 99).is_err());
        assert!(read_book("X", &v, 310).is_ok());
        v["levels"][1][0]["px"] = json!("1");
        assert!(read_book("X", &v, 120).is_err());
        v["levels"] = json!([[], []]);
        assert!(read_book("X", &v, 120).is_err());
    }
}
