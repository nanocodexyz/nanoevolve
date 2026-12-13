//! Live, permissionless, adversarially pre-emptive HyperEVM Morpho Blue liquidator.
//!
//! Monitors seeded Morpho Blue markets on HyperEVM (chain 999) via Multicall3, discovers
//! borrowers from on-chain Borrow/SupplyCollateral/Liquidate logs with persistent caching,
//! computes exact Morpho interest accrual (`wTaylorCompounded`) and deterministic
//! interest-accrual ETA to liquidation, and executes reactive (HF < 1.0) or pre-emptive
//! (0 < eta <= 1.5s) atomic liquidations through `FlashLiquidatorHL`.

use crate::limits::{CHAIN_ID, SMALL_BLOCK_GAS};
use crate::live::discovery::{Call3, MULTICALL3_ADDR, Result3, aggregate3Call, build_rpc_client};
use crate::types::{TickEntry, UniV3State};
use crate::venues::univ3::{quote as univ3_quote, u256_to_f64};
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, b256, hex};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, sol};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MORPHO_BLUE_ADDR: Address = address!("0x68e37de8d93d3496ae143f2e900490f6280c57cd");
pub const ADAPTIVE_CURVE_IRM: Address = address!("0xd4a426f010986dcad727e8dd6eed44ca4a9b7483");
pub const WHYPE_ADDR: Address = address!("0x5555555555555555555555555555555555555555");

pub const WAD_U128: u128 = 1_000_000_000_000_000_000;
pub const VIRTUAL_SHARES: u128 = 1_000_000;
pub const VIRTUAL_ASSETS: u128 = 1;
pub const PREEMPTIVE_ETA_SECS: f64 = 1.5;
pub const PREEMPTIVE_GAS_BOUND: u64 = 230_000;
pub const DEFAULT_MIN_GAS_USED: u64 = 120_000;
pub const DEFAULT_POLL_MS: u64 = 1000;
pub const DEFAULT_LOOKBACK_BLOCKS: u64 = 500_000;
pub const DEFAULT_MAX_GAS_GWEI: f64 = 250.0;
pub const DEFAULT_BID_SHARE_BPS: u64 = 7500;
const BORROWER_COOLDOWN_SECS: u64 = 3;

/// keccak256("Borrow(bytes32,address,address,address,uint256,uint256)")
pub const BORROW_TOPIC: &str =
    "0x570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43";
/// keccak256("SupplyCollateral(bytes32,address,address,uint256)")
pub const SUPPLY_COLLATERAL_TOPIC: &str =
    "0xa3b9472a1399e17e123f3c2e6586c23e504184d504de59cdaa2b375e880c6184";
/// keccak256("Liquidate(bytes32,address,address,uint256,uint256,uint256,uint256,uint256)")
pub const LIQUIDATE_TOPIC: &str =
    "0xa4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41";

const FLASH_LIQUIDATOR_JSON: &str =
    include_str!("../../../contracts/out/FlashLiquidatorHL.json");

sol! {
    #[derive(Debug, PartialEq, Eq)]
    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    #[derive(Debug, PartialEq, Eq)]
    struct MarketState {
        uint128 totalSupplyAssets;
        uint128 totalSupplyShares;
        uint128 totalBorrowAssets;
        uint128 totalBorrowShares;
        uint128 lastUpdate;
        uint128 fee;
    }

    function market(bytes32 id) external view returns (
        uint128 totalSupplyAssets,
        uint128 totalSupplyShares,
        uint128 totalBorrowAssets,
        uint128 totalBorrowShares,
        uint128 lastUpdate,
        uint128 fee
    );

    function position(bytes32 id, address user) external view returns (
        uint256 supplyShares,
        uint128 borrowShares,
        uint128 collateral
    );

    function price() external view returns (uint256);

    function borrowRateView(
        MarketParams memory marketParams,
        MarketState memory marketState
    ) external view returns (uint256);

    function slot0() external view returns (
        uint160 sqrtPriceX96,
        int24 tick,
        uint16 observationIndex,
        uint16 observationCardinality,
        uint16 observationCardinalityNext,
        uint8 feeProtocol,
        bool unlocked
    );

    function liquidity() external view returns (uint128);

    function approveMorpho(address token) external;

    function liquidateMorpho(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapPool,
        bool zeroForOne,
        uint256 minProfit,
        bool unwrapWhypeToOwner
    ) external;

    function liquidateMorpho2Hop(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapPool,
        bool zeroForOne,
        address swapPool2,
        address midToken,
        bool zeroForOne2,
        uint256 minProfit,
        bool unwrapWhypeToOwner
    ) external;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiqMode {
    Dry,
    Send,
}

#[derive(Clone, Debug)]
pub struct MorphoLiqConfig {
    pub rpc: String,
    pub liquidator: Option<Address>,
    pub mode: LiqMode,
    pub data_dir: String,
    pub poll_ms: u64,
    pub lookback_blocks: u64,
    pub max_gas_gwei: f64,
    pub bid_share_bps: u64,
    /// Number of polling ticks to run (0 = run indefinitely).
    pub ticks: usize,
}

impl Default for MorphoLiqConfig {
    fn default() -> Self {
        Self {
            rpc: "https://rpc.purroofgroup.com,https://rpc.hyperliquid.xyz/evm".to_string(),
            liquidator: None,
            mode: LiqMode::Dry,
            data_dir: "/tmp/hl_morpho_liq".to_string(),
            poll_ms: DEFAULT_POLL_MS,
            lookback_blocks: DEFAULT_LOOKBACK_BLOCKS,
            max_gas_gwei: DEFAULT_MAX_GAS_GWEI,
            bid_share_bps: DEFAULT_BID_SHARE_BPS,
            ticks: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SwapRoute {
    pub pool: Address,
    pub zero_for_one: bool,
    pub fee_ppm: u32,
    pub hop2: Option<(Address, Address, bool, u32)>,
}

#[derive(Clone, Debug)]
pub struct WatchedMarket {
    pub name: &'static str,
    pub id: B256,
    pub params: MarketParams,
    pub loan_decimals: u8,
    pub coll_decimals: u8,
    pub swap_route: Option<SwapRoute>,
}

/// Top 5 verified live active HyperEVM Morpho Blue liquidation markets.
pub fn seeded_markets() -> Vec<WatchedMarket> {
    vec![
        WatchedMarket {
            name: "vkHYPE/WHYPE-91.5%",
            id: b256!("0x19e47d37453628ebf0fd18766ce6fee1b08ea46752a5da83ca0bfecb270d07e8"),
            params: MarketParams {
                loanToken: WHYPE_ADDR,
                collateralToken: address!("0x96c6cbb6251ee1c257b2162ca0f39aa5fa44b1fb"),
                oracle: address!("0x4001c9187623793c20e59b692c159b72dab48a51"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(915_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            swap_route: Some(SwapRoute {
                pool: address!("0x696ca99374687c4c4dd1a9c639e038bd8619c488"),
                zero_for_one: false, // t0=WHYPE, t1=vkHYPE -> sell vkHYPE for WHYPE
                fee_ppm: 500,
                hop2: None,
            }),
        },
        WatchedMarket {
            name: "kHYPE/WHYPE-86%",
            id: b256!("0x64e7db7f042812d4335947a7cdf6af1093d29478aff5f1ccd93cc67f8aadfddc"),
            params: MarketParams {
                loanToken: WHYPE_ADDR,
                collateralToken: address!("0xfd739d4e423301ce9385c1fb8850539d657c296d"),
                oracle: address!("0x3cd172d59a71d0e4ad41c76dab1fa2bf8dee97cb"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(860_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            swap_route: Some(SwapRoute {
                pool: address!("0xbe352daf66af94ccf2012a154a67daef95facb91"),
                zero_for_one: false, // t0=WHYPE, t1=kHYPE -> sell kHYPE for WHYPE
                fee_ppm: 100,
                hop2: None,
            }),
        },
        WatchedMarket {
            name: "UBTC/USDe-86%",
            id: b256!("0x5ef35fe4418a6bcfcc70fe32efce30074f22e9a782f81d432c1e537ddbda11e2"),
            params: MarketParams {
                loanToken: address!("0x5d3a1ff2b6bab83b63cd9ad0787074081a52ef34"),
                collateralToken: address!("0x9fdbda0a5e284c32744d2f17ee5c74b284993463"),
                oracle: address!("0xf38d4a7e167f4e56703235e1ecab185d0fbdc967"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(860_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 8,
            swap_route: None,
        },
        WatchedMarket {
            name: "UBTC/USDe-77%",
            id: b256!("0x5fe3ac84f3a2c4e3102c3e6e9accb1ec90c30f6ee87ab1fcafc197b8addeb94c"),
            params: MarketParams {
                loanToken: address!("0x5d3a1ff2b6bab83b63cd9ad0787074081a52ef34"),
                collateralToken: address!("0x9fdbda0a5e284c32744d2f17ee5c74b284993463"),
                oracle: address!("0x6254e080263ced51a82d6471cd49996765f84bb8"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(770_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 8,
            swap_route: None,
        },
        WatchedMarket {
            name: "UETH-91.5%",
            id: b256!("0x19bbcc95b876740c0765ed1e4bac1979c4aea1b4bfbfee0e61dc1fe76a6887dc"),
            params: MarketParams {
                loanToken: address!("0xbe6727b535545c67d5caa73dea54865b92cf7907"),
                collateralToken: address!("0xe6829d9a7ee3040e1276fa75293bde931859e8fa"),
                oracle: address!("0x7f893ef7a219c3c016e4a7c7b3cfd43284c241a6"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(915_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            swap_route: None,
        },
    ]
}

// ============================================================================
// Pure Morpho Blue Math (exact integer accrual + deterministic ETA + gas bid)
// ============================================================================

/// Exact Morpho Blue `MathLib.wTaylorCompounded(rate, dt)` in WAD (1e18).
/// `first = x * n`, `second = first * first / (2 * WAD)`, `third = second * first / (3 * WAD)`.
pub fn w_taylor_compounded(rate_wad: U256, dt_secs: u64) -> U256 {
    if rate_wad.is_zero() || dt_secs == 0 {
        return U256::ZERO;
    }
    let wad = U256::from(WAD_U128);
    let first = rate_wad.saturating_mul(U256::from(dt_secs));
    let second = first.saturating_mul(first) / (wad * U256::from(2u64));
    let third = second.saturating_mul(first) / (wad * U256::from(3u64));
    first.saturating_add(second).saturating_add(third)
}

/// Computes accrued `totalBorrowAssets` after `dt_secs` at `rate_wad`.
pub fn accrue_borrow_assets(total_borrow_assets: u128, rate_wad: U256, dt_secs: u64) -> U256 {
    let base = U256::from(total_borrow_assets);
    if base.is_zero() || rate_wad.is_zero() || dt_secs == 0 {
        return base;
    }
    let factor = w_taylor_compounded(rate_wad, dt_secs);
    let interest = base.saturating_mul(factor) / U256::from(WAD_U128);
    base.saturating_add(interest)
}

/// Morpho Blue `SharesMathLib.toAssetsUp(borrowShares, totalBorrowAssets, totalBorrowShares)`.
pub fn borrow_shares_to_assets_up(
    borrow_shares: u128,
    total_borrow_assets: U256,
    total_borrow_shares: u128,
) -> U256 {
    if borrow_shares == 0 {
        return U256::ZERO;
    }
    let num = U256::from(borrow_shares)
        .saturating_mul(total_borrow_assets.saturating_add(U256::from(VIRTUAL_ASSETS)));
    let den = U256::from(total_borrow_shares).saturating_add(U256::from(VIRTUAL_SHARES));
    num.saturating_add(den - U256::from(1u64)) / den
}

/// Morpho Blue maximum borrow capacity: `(collateral * oraclePrice / 1e36) * lltv / 1e18`.
pub fn max_borrow_assets(collateral: u128, oracle_price: U256, lltv: U256) -> U256 {
    if collateral == 0 || oracle_price.is_zero() || lltv.is_zero() {
        return U256::ZERO;
    }
    let scale_36 = U256::from(WAD_U128) * U256::from(WAD_U128);
    let coll_in_loan = U256::from(collateral).saturating_mul(oracle_price) / scale_36;
    coll_in_loan.saturating_mul(lltv) / U256::from(WAD_U128)
}

/// Morpho Blue Liquidation Incentive Factor (LIF) in WAD (1e18), capped at 1.15e18.
pub fn liquidation_incentive_factor(lltv: U256) -> U256 {
    let wad = U256::from(WAD_U128);
    let beta = U256::from(300_000_000_000_000_000u64); // 0.3e18
    let max_lif = U256::from(1_150_000_000_000_000_000u64); // 1.15e18
    if lltv >= wad {
        return wad;
    }
    let denom = wad - (beta * (wad - lltv) / wad);
    if denom.is_zero() {
        return max_lif;
    }
    let lif = (wad * wad) / denom;
    if lif > max_lif { max_lif } else { lif }
}

/// Health factor as f64: `max_borrow / borrowed`. Strictly `< 1.0` means liquidatable.
pub fn health_factor(max_borrow: U256, borrowed: U256) -> f64 {
    if borrowed.is_zero() {
        return f64::INFINITY;
    }
    if max_borrow < borrowed {
        let ratio = u256_to_f64(max_borrow) / u256_to_f64(borrowed);
        // Preserve strict < 1.0 when integer max_borrow < borrowed despite f64 rounding.
        if ratio >= 1.0 { 1.0 - 1e-12 } else { ratio }
    } else {
        u256_to_f64(max_borrow) / u256_to_f64(borrowed)
    }
}

/// Deterministic seconds until interest accrual pushes `borrowed > max_borrow` (`HF < 1.0`).
/// Returns `0.0` if already unhealthy, `f64::INFINITY` if `rate_wad == 0`.
pub fn eta_to_liquidation_secs(hf: f64, borrow_rate_wad: U256) -> f64 {
    if !hf.is_finite() {
        return f64::INFINITY;
    }
    if hf < 1.0 {
        return 0.0;
    }
    let rate_per_sec = u256_to_f64(borrow_rate_wad) / (WAD_U128 as f64);
    if rate_per_sec <= 0.0 {
        return f64::INFINITY;
    }
    let eta = hf.ln() / rate_per_sec;
    if eta.is_finite() && eta >= 0.0 { eta } else { f64::INFINITY }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiquidationSizing {
    pub seized_assets_arg: U256,
    pub repaid_shares_arg: U256,
    pub est_seized_coll: U256,
    pub est_repaid_loan: U256,
}

/// Choose safe Morpho Blue liquidation arguments (XOR: either `repaidShares` or `seizedAssets`).
/// Uses full `repaidShares` when collateral comfortably covers seizure (>0.5% margin),
/// otherwise caps at `seizedAssets = collateral` to avoid collateral underflow.
pub fn compute_liquidation_sizing(
    borrowed_assets: U256,
    borrow_shares: u128,
    collateral: u128,
    oracle_price: U256,
    lltv: U256,
) -> Option<LiquidationSizing> {
    if borrowed_assets.is_zero() || borrow_shares == 0 || collateral == 0 || oracle_price.is_zero() {
        return None;
    }
    let wad = U256::from(WAD_U128);
    let scale_36 = wad * wad;
    let lif = liquidation_incentive_factor(lltv);
    let coll_u256 = U256::from(collateral);

    // Collateral needed to seize for repaying 100% of borrowed_assets:
    // seized = borrowed_assets * LIF / WAD * 1e36 / oracle_price
    let seized_for_full = (borrowed_assets.saturating_mul(lif) / wad)
        .saturating_mul(scale_36)
        / oracle_price;

    // Leave 0.5% margin against 1-2s interest accrual pushing seizure above collateral.
    let safe_margin_seized = seized_for_full.saturating_mul(U256::from(1005u64)) / U256::from(1000u64);
    if safe_margin_seized <= coll_u256 && !seized_for_full.is_zero() {
        Some(LiquidationSizing {
            seized_assets_arg: U256::ZERO,
            repaid_shares_arg: U256::from(borrow_shares),
            est_seized_coll: seized_for_full,
            est_repaid_loan: borrowed_assets,
        })
    } else {
        // Seize 100% of collateral; Morpho computes repaid_assets = coll * price / 1e36 * WAD / LIF.
        let est_repaid = (coll_u256.saturating_mul(oracle_price) / scale_36)
            .saturating_mul(wad)
            / lif;
        Some(LiquidationSizing {
            seized_assets_arg: coll_u256,
            repaid_shares_arg: U256::ZERO,
            est_seized_coll: coll_u256,
            est_repaid_loan: est_repaid.min(borrowed_assets),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GasBid {
    pub gas_used: u64,
    pub gas_limit: u64,
    pub max_priority_fee_per_gas: u128,
    pub max_fee_per_gas: u128,
    pub expected_gas_cost_wei: u128,
    pub expected_net_profit_wei: u128,
    pub min_profit_wei: u128,
}

/// Computes an adversarial EIP-1559 gas bid that:
/// 1. Caps total gas spend (base + priority) at `gross_hype_wei * bid_share_bps / 10_000`
///    so expected net profit is ALWAYS strictly positive (>= `(10000 - bid_share_bps)` bps of gross).
/// 2. Caps `max_priority_fee_per_gas` at `max_gas_gwei`.
/// 3. Strictly respects `gas_limit * max_fee_per_gas <= live_hype_bal`.
pub fn compute_adversarial_gas_bid(
    gross_hype_wei: u128,
    gas_used: u64,
    base_fee_wei: u128,
    max_gas_gwei: f64,
    bid_share_bps: u64,
    live_hype_bal_wei: u128,
) -> Option<GasBid> {
    if gross_hype_wei == 0 || gas_used == 0 || !max_gas_gwei.is_finite() || max_gas_gwei < 0.0 {
        return None;
    }
    let share_bps = bid_share_bps.min(9_999);
    let max_total_gas_spend = gross_hype_wei.saturating_mul(share_bps as u128) / 10_000;
    let base_cost = base_fee_wei.saturating_mul(gas_used as u128);
    if max_total_gas_spend <= base_cost {
        return None;
    }

    let gas_limit = gas_used
        .saturating_mul(130)
        .saturating_div(100)
        .max(gas_used.saturating_add(50_000))
        .min(SMALL_BLOCK_GAS);

    // Priority budget from bid_share_bps, also bounded by gross * share / gas_used and max_gas_gwei.
    let available_priority_wei = max_total_gas_spend - base_cost;
    let raw_priority = available_priority_wei / (gas_used as u128);
    let cap_priority = (max_gas_gwei * 1e9) as u128;
    let mut priority = raw_priority.min(cap_priority);

    // Ensure wallet balance can cover gas_limit * max_fee_per_gas.
    let max_affordable_fee = live_hype_bal_wei / (gas_limit as u128);
    if max_affordable_fee < base_fee_wei {
        return None;
    }
    let max_affordable_priority = max_affordable_fee - base_fee_wei;
    if priority > max_affordable_priority {
        priority = max_affordable_priority;
    }

    let max_fee = base_fee_wei.saturating_add(priority);
    let expected_gas_cost = (gas_used as u128).saturating_mul(max_fee);
    if expected_gas_cost >= gross_hype_wei {
        return None;
    }
    let expected_net = gross_hype_wei - expected_gas_cost;
    if expected_net == 0 {
        return None;
    }

    // Set on-chain minProfit > expected_gas_cost so any winning tx is strictly net-HYPE-positive.
    let min_profit_wei = expected_gas_cost.saturating_add(1);
    if min_profit_wei > gross_hype_wei {
        return None;
    }

    Some(GasBid {
        gas_used,
        gas_limit,
        max_priority_fee_per_gas: priority,
        max_fee_per_gas: max_fee,
        expected_gas_cost_wei: expected_gas_cost,
        expected_net_profit_wei: expected_net,
        min_profit_wei,
    })
}

/// ABI-encode `FlashLiquidatorHL.liquidateMorpho(...)` (1-hop).
pub fn encode_liquidate_morpho(
    mp: MarketParams,
    borrower: Address,
    seized_assets: U256,
    repaid_shares: U256,
    swap_pool: Address,
    zero_for_one: bool,
    min_profit: U256,
    unwrap_whype_to_owner: bool,
) -> Bytes {
    Bytes::from(
        liquidateMorphoCall {
            mp,
            borrower,
            seizedAssets: seized_assets,
            repaidShares: repaid_shares,
            swapPool: swap_pool,
            zeroForOne: zero_for_one,
            minProfit: min_profit,
            unwrapWhypeToOwner: unwrap_whype_to_owner,
        }
        .abi_encode(),
    )
}

/// ABI-encode `FlashLiquidatorHL.liquidateMorpho2Hop(...)` (2-hop).
#[allow(clippy::too_many_arguments)]
pub fn encode_liquidate_morpho_2hop(
    mp: MarketParams,
    borrower: Address,
    seized_assets: U256,
    repaid_shares: U256,
    swap_pool: Address,
    zero_for_one: bool,
    swap_pool2: Address,
    mid_token: Address,
    zero_for_one2: bool,
    min_profit: U256,
    unwrap_whype_to_owner: bool,
) -> Bytes {
    Bytes::from(
        liquidateMorpho2HopCall {
            mp,
            borrower,
            seizedAssets: seized_assets,
            repaidShares: repaid_shares,
            swapPool: swap_pool,
            zeroForOne: zero_for_one,
            swapPool2: swap_pool2,
            midToken: mid_token,
            zeroForOne2: zero_for_one2,
            minProfit: min_profit,
            unwrapWhypeToOwner: unwrap_whype_to_owner,
        }
        .abi_encode(),
    )
}

// ============================================================================
// Resilient Multi-RPC Pool with 429 Backoff & Fallback Rotation
// ============================================================================

struct RpcPool {
    client: reqwest::Client,
    urls: Vec<String>,
    primary_idx: usize,
}

impl RpcPool {
    fn new(rpc_csv: &str) -> Result<Self, String> {
        let urls: Vec<String> = rpc_csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if urls.is_empty() {
            return Err("no RPC URLs configured".into());
        }
        let client = build_rpc_client()?;
        Ok(Self { client, urls, primary_idx: 0 })
    }

    fn current_url(&self) -> &str {
        &self.urls[self.primary_idx % self.urls.len()]
    }

    fn rotate(&mut self) {
        if self.urls.len() > 1 {
            self.primary_idx = (self.primary_idx + 1) % self.urls.len();
        }
    }

    async fn call(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": 1
        });
        let is_send = method.starts_with("eth_send");
        let max_attempts = if is_send { 1 } else { (self.urls.len() * 3).max(4) };
        let mut last_err = String::new();

        for attempt in 0..max_attempts {
            let url = self.current_url().to_string();
            let resp = match self.client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("{method} net: {}", e.without_url());
                    if is_send {
                        return Err(last_err);
                    }
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
                    continue;
                }
            };

            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = format!("{method} http {status}");
                if is_send {
                    return Err(last_err);
                }
                self.rotate();
                tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                continue;
            }

            let val: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("{method} json: {}", e.without_url());
                    if is_send {
                        return Err(last_err);
                    }
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };

            if let Some(err) = val.get("error") {
                let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("");
                let rate_limited = code == -32005
                    || msg.contains("rate")
                    || msg.contains("429")
                    || msg.contains("limit");
                last_err = format!("{method} rpc error: {err}");
                if !is_send && rate_limited && attempt + 1 < max_attempts {
                    self.rotate();
                    tokio::time::sleep(Duration::from_millis(400 * (attempt as u64 + 1))).await;
                    continue;
                }
                return Err(last_err);
            }

            if let Some(res) = val.get("result") {
                return Ok(res.clone());
            }
            return Err(format!("{method}: missing result"));
        }

        Err(last_err)
    }

    async fn multicall3(&mut self, calls: Vec<Call3>) -> Result<Vec<Result3>, String> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(250) {
            let cd = aggregate3Call { calls: chunk.to_vec() }.abi_encode();
            let res = self
                .call(
                    "eth_call",
                    serde_json::json!([{
                        "to": format!("{MULTICALL3_ADDR:#x}"),
                        "data": format!("0x{}", hex::encode(&cd))
                    }, "latest"]),
                )
                .await?;
            let hex_str = res.as_str().ok_or("multicall3: non-string result")?;
            let raw = hex::decode(hex_str.trim_start_matches("0x"))
                .map_err(|e| format!("multicall3 hex: {e}"))?;
            let decoded = aggregate3Call::abi_decode_returns(&raw)
                .map_err(|e| format!("multicall3 decode: {e}"))?;
            all.extend(decoded);
        }
        Ok(all)
    }
}

// ============================================================================
// Persistent Borrower Discovery Cache & Incremental Log Scanner
// ============================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BorrowerCache {
    last_scanned_block: u64,
    /// market_id (0x...) -> sorted list of borrower addresses
    markets: HashMap<String, Vec<Address>>,
}

impl BorrowerCache {
    fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("serialize cache: {e}"))?;
        fs::write(&tmp, json).map_err(|e| format!("write cache: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("rename cache: {e}"))
    }
}

fn parse_hex_u64(s: &str) -> u64 {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

fn parse_hex_u128(s: &str) -> u128 {
    u128::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

fn parse_hex_u256(s: &str) -> U256 {
    U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(U256::ZERO)
}

fn extract_borrower_from_log(log: &serde_json::Value) -> Option<(B256, Address)> {
    let topics = log.get("topics")?.as_array()?;
    if topics.len() < 3 {
        return None;
    }
    let t0 = topics[0].as_str()?.to_ascii_lowercase();
    let market_id: B256 = topics[1].as_str()?.parse().ok()?;
    let borrower_topic = if t0 == LIQUIDATE_TOPIC {
        topics.get(3)?.as_str()?
    } else if t0 == BORROW_TOPIC || t0 == SUPPLY_COLLATERAL_TOPIC {
        topics[2].as_str()?
    } else {
        return None;
    };
    let raw = hex::decode(borrower_topic.trim_start_matches("0x")).ok()?;
    if raw.len() != 32 {
        return None;
    }
    let addr = Address::from_slice(&raw[12..32]);
    if addr.is_zero() {
        return None;
    }
    Some((market_id, addr))
}

async fn scan_borrower_logs(
    rpc: &mut RpcPool,
    from_block: u64,
    to_block: u64,
    markets: &[WatchedMarket],
    sets: &mut HashMap<B256, BTreeSet<Address>>,
) -> Result<(usize, u64), String> {
    if from_block > to_block {
        return Ok((0, to_block));
    }
    let market_topics: Vec<String> = markets.iter().map(|m| format!("{:#x}", m.id)).collect();
    let mut chunk_size: u64 = if rpc.current_url().contains("hyperliquid.xyz") {
        1_000
    } else {
        25_000
    };
    let mut cur = from_block;
    let mut added = 0usize;
    let mut last_ok = from_block.saturating_sub(1);

    while cur <= to_block {
        let end = cur.saturating_add(chunk_size.saturating_sub(1)).min(to_block);
        let filter = serde_json::json!([{
            "address": format!("{MORPHO_BLUE_ADDR:#x}"),
            "fromBlock": format!("0x{cur:x}"),
            "toBlock": format!("0x{end:x}"),
            "topics": [
                [BORROW_TOPIC, SUPPLY_COLLATERAL_TOPIC, LIQUIDATE_TOPIC],
                market_topics
            ]
        }]);

        match rpc.call("eth_getLogs", filter).await {
            Ok(val) => {
                if let Some(arr) = val.as_array() {
                    for log in arr {
                        if let Some((mid, borrower)) = extract_borrower_from_log(log) {
                            if sets.entry(mid).or_default().insert(borrower) {
                                added += 1;
                            }
                        }
                    }
                }
                last_ok = end;
                cur = end.saturating_add(1);
                // Polite pacing during large historical backfills to keep public RPCs happy.
                if cur <= to_block && (to_block - from_block) > 5_000 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
            Err(e) => {
                let lower = e.to_ascii_lowercase();
                if (lower.contains("max block range")
                    || lower.contains("exceeds")
                    || lower.contains("too large")
                    || lower.contains("-32602"))
                    && chunk_size > 1_000
                {
                    chunk_size = (chunk_size / 2).max(1_000);
                    continue;
                }
                // Rotate endpoint and retry with smaller chunk once if possible.
                if chunk_size > 1_000 {
                    rpc.rotate();
                    chunk_size = 1_000;
                    continue;
                }
                return Err(format!("eth_getLogs [{cur}..={end}]: {e}"));
            }
        }
    }
    Ok((added, last_ok))
}

// ============================================================================
// Live State Snapshot, Simulation, Submission & Ledger
// ============================================================================

#[derive(Clone, Debug)]
struct LiveMarketSnapshot {
    state: MarketState,
    oracle_price: U256,
    borrow_rate_wad: U256,
    pool_sqrt_price_x96: U256,
    pool_liquidity: u128,
}

#[derive(Clone, Debug)]
struct CandidatePosition {
    market_idx: usize,
    borrower: Address,
    borrow_shares: u128,
    collateral: u128,
    borrowed_assets: U256,
    max_borrow: U256,
    hf: f64,
    eta_s: f64,
}

#[derive(Clone, Debug, Serialize)]
struct LiqLedgerEntry {
    ts_unix: u64,
    block_number: u64,
    trigger: String,
    market: String,
    market_id: String,
    borrower: String,
    hf: f64,
    eta_s: f64,
    tx_hash: String,
    status: String,
    gas_used: u64,
    effective_gas_price_wei: u128,
    pre_hype_wei: String,
    post_hype_wei: String,
    hype_delta_wei: String,
}

#[derive(Clone, Debug, Default)]
pub struct MorphoLiqSummary {
    pub ticks: usize,
    pub total_borrowers: usize,
    pub active_borrowers_last_tick: usize,
    pub closest_hf: Option<f64>,
    pub opportunities_seen: usize,
    pub txs_sent: usize,
    pub txs_succeeded: usize,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sign_eip1559_raw(
    signer: &PrivateKeySigner,
    nonce: u64,
    to: Address,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    input: Bytes,
) -> Result<Vec<u8>, String> {
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input,
    };
    let hash = tx.signature_hash();
    let sig = signer.sign_hash_sync(&hash).map_err(|e| format!("sign: {e}"))?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
    signed.eip2718_encode(&mut raw);
    Ok(raw)
}

async fn fetch_head_header(rpc: &mut RpcPool) -> Result<(u64, u64, u128), String> {
    let blk = rpc
        .call("eth_getBlockByNumber", serde_json::json!(["latest", false]))
        .await?;
    let num = blk.get("number").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(0);
    let ts = blk.get("timestamp").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or_else(now_unix_secs);
    let base_fee = blk
        .get("baseFeePerGas")
        .and_then(|v| v.as_str())
        .map(parse_hex_u128)
        .unwrap_or(100_000_000);
    if num == 0 {
        return Err("eth_getBlockByNumber returned block 0".into());
    }
    Ok((num, ts, base_fee))
}

async fn simulate_liquidation(
    rpc: &mut RpcPool,
    from: Address,
    liquidator: Option<Address>,
    calldata: &[u8],
) -> Result<u64, String> {
    let data_hex = format!("0x{}", hex::encode(calldata));
    if let Some(target) = liquidator {
        let call_obj = serde_json::json!({
            "from": format!("{from:#x}"),
            "to": format!("{target:#x}"),
            "data": data_hex
        });
        let _ = rpc.call("eth_call", serde_json::json!([call_obj.clone(), "latest"])).await?;
        let gas_val = rpc.call("eth_estimateGas", serde_json::json!([call_obj])).await?;
        let gas = gas_val.as_str().map(parse_hex_u64).unwrap_or(PREEMPTIVE_GAS_BOUND);
        Ok(gas.max(DEFAULT_MIN_GAS_USED))
    } else {
        // Dry-run state-override verification against compiled FlashLiquidatorHL runtime bytecode.
        let v: serde_json::Value =
            serde_json::from_str(FLASH_LIQUIDATOR_JSON).map_err(|e| format!("artifact json: {e}"))?;
        let rt_hex = v["deployedBytecode"].as_str().ok_or("missing deployedBytecode")?;
        let sim_addr = "0x000000000000000000000000000000000000f119";
        let call_obj = serde_json::json!({
            "from": "0x0000000000000000000000000000000000000000",
            "to": sim_addr,
            "data": data_hex
        });
        let overrides = serde_json::json!({ sim_addr: { "code": rt_hex } });
        let _ = rpc
            .call("eth_call", serde_json::json!([call_obj, "latest", overrides]))
            .await?;
        Ok(PREEMPTIVE_GAS_BOUND)
    }
}

fn append_ledger(path: &Path, entry: &LiqLedgerEntry) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = serde_json::to_writer(&mut f, entry);
        let _ = f.write_all(b"
");
    }
}

/// Main live Morpho Blue liquidator loop.
pub async fn run_morpho_liq_live(cfg: &MorphoLiqConfig) -> Result<MorphoLiqSummary, String> {
    if !cfg.max_gas_gwei.is_finite() || cfg.max_gas_gwei < 0.0 {
        return Err("invalid --max-gas-gwei".into());
    }
    if cfg.bid_share_bps == 0 || cfg.bid_share_bps >= 10_000 {
        return Err("--bid-share-bps must be in 1..10000".into());
    }

    let signer: Option<PrivateKeySigner> = match cfg.mode {
        LiqMode::Dry => None,
        LiqMode::Send => {
            if cfg.liquidator.is_none_or(|a| a.is_zero()) {
                return Err("--mode send requires a non-zero --liquidator <addr>".into());
            }
            let key_hex = std::env::var("MEV_KEY")
                .map_err(|_| "--mode send requires MEV_KEY environment variable")?;
            let s = key_hex
                .trim()
                .parse::<PrivateKeySigner>()
                .map_err(|_| "invalid MEV_KEY private key")?;
            Some(s)
        }
    };
    let sender_addr = signer.as_ref().map(|s| s.address()).unwrap_or(Address::ZERO);

    fs::create_dir_all(&cfg.data_dir).map_err(|e| format!("create data-dir: {e}"))?;
    let cache_path = Path::new(&cfg.data_dir).join("hl_morpho_borrowers.json");
    let ledger_path = Path::new(&cfg.data_dir).join("hl_liq_ledger.jsonl");
    let kill_path_a = Path::new(&cfg.data_dir).join("KILL_SWITCH");
    let kill_path_b = Path::new(&cfg.data_dir).join("KILL");

    let mut rpc = RpcPool::new(&cfg.rpc)?;
    let chain_hex = rpc.call("eth_chainId", serde_json::json!([])).await?;
    let chain_id = chain_hex.as_str().map(parse_hex_u64).unwrap_or(0);
    if chain_id != CHAIN_ID {
        return Err(format!("expected HyperEVM chain {CHAIN_ID}, got {chain_id}"));
    }

    let markets = seeded_markets();
    let (head_block, _, _) = fetch_head_header(&mut rpc).await?;

    // Load cached borrowers and backfill up to head_block.
    let mut cache = BorrowerCache::load(&cache_path);
    let mut borrower_sets: HashMap<B256, BTreeSet<Address>> = HashMap::new();
    for m in &markets {
        let key = format!("{:#x}", m.id);
        let set = borrower_sets.entry(m.id).or_default();
        if let Some(list) = cache.markets.get(&key) {
            for &addr in list {
                if !addr.is_zero() {
                    set.insert(addr);
                }
            }
        }
    }

    let min_from = head_block.saturating_sub(cfg.lookback_blocks);
    let scan_from = if cache.last_scanned_block >= min_from && cache.last_scanned_block <= head_block {
        cache.last_scanned_block.saturating_add(1)
    } else {
        min_from
    };

    if scan_from <= head_block {
        match scan_borrower_logs(&mut rpc, scan_from, head_block, &markets, &mut borrower_sets).await {
            Ok((added, last_ok)) => {
                cache.last_scanned_block = last_ok;
                for m in &markets {
                    let key = format!("{:#x}", m.id);
                    let list: Vec<Address> = borrower_sets
                        .get(&m.id)
                        .map(|s| s.iter().copied().collect())
                        .unwrap_or_default();
                    cache.markets.insert(key, list);
                }
                let _ = cache.save(&cache_path);
                let total_b: usize = borrower_sets.values().map(|s| s.len()).sum();
                println!(
                    "[morpho-liq] startup scan blocks {scan_from}..={last_ok}: +{added} new borrowers ({total_b} total cached)"
                );
            }
            Err(e) => {
                eprintln!("[morpho-liq] startup log scan partial/error (continuing with cached borrowers): {e}");
            }
        }
    }

    let mut summary = MorphoLiqSummary {
        total_borrowers: borrower_sets.values().map(|s| s.len()).sum(),
        ..Default::default()
    };
    let mut cooldowns: HashMap<(B256, Address), Instant> = HashMap::new();
    let mode_label = match cfg.mode {
        LiqMode::Dry => "DRY",
        LiqMode::Send => "SEND",
    };
    println!(
        "[morpho-liq] started mode={mode_label} markets={} borrowers={} liquidator={:?} max_gas={:.1}gwei bid_share={}bps poll={}ms",
        markets.len(),
        summary.total_borrowers,
        cfg.liquidator,
        cfg.max_gas_gwei,
        cfg.bid_share_bps,
        cfg.poll_ms
    );

    let mut tick_idx = 0usize;
    while cfg.ticks == 0 || tick_idx < cfg.ticks {
        if kill_path_a.exists() || kill_path_b.exists() {
            println!("[morpho-liq] kill switch detected — stopping cleanly.");
            break;
        }
        let tick_start = Instant::now();
        tick_idx += 1;
        summary.ticks = tick_idx;

        let (block_num, block_ts, base_fee_wei) = match fetch_head_header(&mut rpc).await {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[morpho-liq] tick {tick_idx} header error: {e}");
                tokio::time::sleep(Duration::from_millis(cfg.poll_ms)).await;
                continue;
            }
        };

        // Incrementally watch new blocks for fresh Borrow/SupplyCollateral/Liquidate events.
        if block_num > cache.last_scanned_block {
            let inc_from = cache.last_scanned_block.saturating_add(1);
            if let Ok((added, last_ok)) =
                scan_borrower_logs(&mut rpc, inc_from, block_num, &markets, &mut borrower_sets).await
            {
                cache.last_scanned_block = last_ok;
                if added > 0 {
                    for m in &markets {
                        let key = format!("{:#x}", m.id);
                        let list: Vec<Address> = borrower_sets
                            .get(&m.id)
                            .map(|s| s.iter().copied().collect())
                            .unwrap_or_default();
                        cache.markets.insert(key, list);
                    }
                    let _ = cache.save(&cache_path);
                    summary.total_borrowers = borrower_sets.values().map(|s| s.len()).sum();
                }
            }
        }

        // Batch 1: market(id), oracle.price(), optional swapPool slot0()+liquidity(), and position(id, borrower).
        let mut calls: Vec<Call3> = Vec::new();
        let mut market_call_offsets: Vec<(usize, usize, Option<(usize, usize)>)> =
            Vec::with_capacity(markets.len());
        for m in &markets {
            let m_idx = calls.len();
            calls.push(Call3 {
                target: MORPHO_BLUE_ADDR,
                allowFailure: true,
                callData: Bytes::from(marketCall { id: m.id }.abi_encode()),
            });
            let p_idx = calls.len();
            calls.push(Call3 {
                target: m.params.oracle,
                allowFailure: true,
                callData: Bytes::from(priceCall {}.abi_encode()),
            });
            let pool_offs = if let Some(ref route) = m.swap_route {
                let s0_idx = calls.len();
                calls.push(Call3 {
                    target: route.pool,
                    allowFailure: true,
                    callData: Bytes::from(slot0Call {}.abi_encode()),
                });
                let liq_idx = calls.len();
                calls.push(Call3 {
                    target: route.pool,
                    allowFailure: true,
                    callData: Bytes::from(liquidityCall {}.abi_encode()),
                });
                Some((s0_idx, liq_idx))
            } else {
                None
            };
            market_call_offsets.push((m_idx, p_idx, pool_offs));
        }

        let mut pos_keys: Vec<(usize, Address, usize)> = Vec::new();
        for (mi, m) in markets.iter().enumerate() {
            if let Some(set) = borrower_sets.get(&m.id) {
                for &borrower in set {
                    let c_idx = calls.len();
                    calls.push(Call3 {
                        target: MORPHO_BLUE_ADDR,
                        allowFailure: true,
                        callData: Bytes::from(positionCall { id: m.id, user: borrower }.abi_encode()),
                    });
                    pos_keys.push((mi, borrower, c_idx));
                }
            }
        }

        let batch1 = match rpc.multicall3(calls).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[morpho-liq] tick {tick_idx} multicall3 batch1 error: {e}");
                tokio::time::sleep(Duration::from_millis(cfg.poll_ms)).await;
                continue;
            }
        };

        // Decode market snapshots and prepare Batch 2: irm.borrowRateView(params, market).
        let mut snapshots: Vec<Option<LiveMarketSnapshot>> = vec![None; markets.len()];
        let mut rate_calls: Vec<Call3> = Vec::with_capacity(markets.len());
        let mut rate_map: Vec<usize> = Vec::with_capacity(markets.len());

        for (mi, &(m_idx, p_idx, pool_offs)) in market_call_offsets.iter().enumerate() {
            let m_res = batch1.get(m_idx).filter(|r| r.success && r.returnData.len() >= 192);
            let p_res = batch1.get(p_idx).filter(|r| r.success && r.returnData.len() >= 32);
            let (Some(mr), Some(pr)) = (m_res, p_res) else {
                continue;
            };
            let Ok(md) = marketCall::abi_decode_returns(&mr.returnData) else {
                continue;
            };
            let Ok(px) = priceCall::abi_decode_returns(&pr.returnData) else {
                continue;
            };
            let (sqrt_px, pool_liq) = if let Some((s0_idx, liq_idx)) = pool_offs {
                let s0 = batch1
                    .get(s0_idx)
                    .filter(|r| r.success && r.returnData.len() >= 32)
                    .and_then(|r| slot0Call::abi_decode_returns(&r.returnData).ok())
                    .map(|d| U256::from(d.sqrtPriceX96))
                    .unwrap_or(U256::ZERO);
                let lq = batch1
                    .get(liq_idx)
                    .filter(|r| r.success && r.returnData.len() >= 32)
                    .and_then(|r| liquidityCall::abi_decode_returns(&r.returnData).ok())
                    .unwrap_or(0u128);
                (s0, lq)
            } else {
                (U256::ZERO, 0u128)
            };

            let state = MarketState {
                totalSupplyAssets: md.totalSupplyAssets,
                totalSupplyShares: md.totalSupplyShares,
                totalBorrowAssets: md.totalBorrowAssets,
                totalBorrowShares: md.totalBorrowShares,
                lastUpdate: md.lastUpdate,
                fee: md.fee,
            };
            rate_calls.push(Call3 {
                target: markets[mi].params.irm,
                allowFailure: true,
                callData: Bytes::from(
                    borrowRateViewCall {
                        marketParams: markets[mi].params.clone(),
                        marketState: state.clone(),
                    }
                    .abi_encode(),
                ),
            });
            rate_map.push(mi);
            snapshots[mi] = Some(LiveMarketSnapshot {
                state,
                oracle_price: px,
                borrow_rate_wad: U256::ZERO,
                pool_sqrt_price_x96: sqrt_px,
                pool_liquidity: pool_liq,
            });
        }

        if let Ok(rate_res) = rpc.multicall3(rate_calls).await {
            for (ri, &mi) in rate_map.iter().enumerate() {
                if let Some(r) = rate_res.get(ri).filter(|r| r.success && r.returnData.len() >= 32) {
                    if let Ok(rate) = borrowRateViewCall::abi_decode_returns(&r.returnData) {
                        if let Some(snap) = snapshots[mi].as_mut() {
                            snap.borrow_rate_wad = rate;
                        }
                    }
                }
            }
        }

        // Evaluate all active borrowers using exact wTaylorCompounded debt accrual.
        let mut active_count = 0usize;
        let mut watch_list: Vec<CandidatePosition> = Vec::new();
        let mut closest_overall: Option<CandidatePosition> = None;

        for &(mi, borrower, c_idx) in &pos_keys {
            let Some(snap) = snapshots[mi].as_ref() else {
                continue;
            };
            let Some(r) = batch1.get(c_idx).filter(|r| r.success && r.returnData.len() >= 96) else {
                continue;
            };
            let Ok(pos) = positionCall::abi_decode_returns(&r.returnData) else {
                continue;
            };
            if pos.borrowShares == 0 || pos.collateral == 0 {
                continue;
            }
            active_count += 1;

            let dt = block_ts.saturating_sub(snap.state.lastUpdate as u64);
            let accrued_total_borrow =
                accrue_borrow_assets(snap.state.totalBorrowAssets, snap.borrow_rate_wad, dt);
            let borrowed_assets = borrow_shares_to_assets_up(
                pos.borrowShares,
                accrued_total_borrow,
                snap.state.totalBorrowShares,
            );
            let max_borrow =
                max_borrow_assets(pos.collateral, snap.oracle_price, markets[mi].params.lltv);
            let hf = health_factor(max_borrow, borrowed_assets);
            let eta_s = eta_to_liquidation_secs(hf, snap.borrow_rate_wad);

            let cand = CandidatePosition {
                market_idx: mi,
                borrower,
                borrow_shares: pos.borrowShares,
                collateral: pos.collateral,
                borrowed_assets,
                max_borrow,
                hf,
                eta_s,
            };

            if closest_overall.as_ref().is_none_or(|best| cand.hf < best.hf) {
                closest_overall = Some(cand.clone());
            }
            if cand.hf < 1.05 {
                watch_list.push(cand);
            }
        }

        watch_list.sort_by(|a, b| a.hf.total_cmp(&b.hf));
        summary.active_borrowers_last_tick = active_count;
        summary.closest_hf = closest_overall.as_ref().map(|c| c.hf);

        let elapsed_ms = tick_start.elapsed().as_millis();
        println!(
            "[morpho-liq] tick={tick_idx} blk={block_num} ts={block_ts} base_fee={:.3}gwei active_borrowers={active_count}/{} watch(<1.05)={} scan={}ms",
            base_fee_wei as f64 / 1e9,
            summary.total_borrowers,
            watch_list.len(),
            elapsed_ms
        );

        let to_log: Vec<&CandidatePosition> = if !watch_list.is_empty() {
            watch_list.iter().take(5).collect()
        } else {
            closest_overall.iter().collect()
        };
        for c in to_log {
            let m = &markets[c.market_idx];
            let debt_human = u256_to_f64(c.borrowed_assets) / 10f64.powi(m.loan_decimals as i32);
            let eta_str = if c.eta_s == 0.0 {
                "NOW".to_string()
            } else if c.eta_s.is_finite() && c.eta_s < 1e8 {
                format!("{:.1}s", c.eta_s)
            } else {
                "inf".to_string()
            };
            println!(
                "  closest: market={} borrower={:#x} HF={:.6} debt={:.4} eta={eta_str}",
                m.name, c.borrower, c.hf, debt_human
            );
        }

        // Check live HYPE balance once per tick only if we have an actionable trigger.
        let actionable: Vec<&CandidatePosition> = watch_list
            .iter()
            .filter(|c| c.max_borrow < c.borrowed_assets || (c.eta_s > 0.0 && c.eta_s <= PREEMPTIVE_ETA_SECS))
            .collect();

        if !actionable.is_empty() {
            let live_hype_bal: u128 = if cfg.mode == LiqMode::Send {
                rpc.call(
                    "eth_getBalance",
                    serde_json::json!([format!("{sender_addr:#x}"), "latest"]),
                )
                .await
                .ok()
                .and_then(|v| v.as_str().map(parse_hex_u128))
                .unwrap_or(0)
            } else {
                // Virtual 10 HYPE gas balance for dry-run gas-bid modeling.
                10 * WAD_U128
            };

            for cand in actionable {
                summary.opportunities_seen += 1;
                let m = &markets[cand.market_idx];
                let Some(snap) = snapshots[cand.market_idx].as_ref() else {
                    continue;
                };
                let Some(ref route) = m.swap_route else {
                    println!(
                        "  [SKIP] market={} borrower={:#x} HF={:.6} (no configured swap route)",
                        m.name, cand.borrower, cand.hf
                    );
                    continue;
                };
                if snap.pool_liquidity == 0 || snap.pool_sqrt_price_x96.is_zero() {
                    continue;
                }

                // Cooldown check per (market, borrower).
                let key = (m.id, cand.borrower);
                if let Some(prev) = cooldowns.get(&key) {
                    if prev.elapsed() < Duration::from_secs(BORROWER_COOLDOWN_SECS) {
                        continue;
                    }
                }

                let Some(sizing) = compute_liquidation_sizing(
                    cand.borrowed_assets,
                    cand.borrow_shares,
                    cand.collateral,
                    snap.oracle_price,
                    m.params.lltv,
                ) else {
                    continue;
                };

                // Quote exact-in V3 swap of seized collateral -> loan token.
                let v3_state = UniV3State {
                    sqrt_price_x96: snap.pool_sqrt_price_x96,
                    liquidity: snap.pool_liquidity,
                    tick: 0,
                    fee_ppm: route.fee_ppm,
                    tick_spacing: 10,
                    tick_count: 0,
                    ticks: [TickEntry::default(); crate::limits::MAX_TICKS_PER_POOL],
                };
                let est_loan_out = univ3_quote(&v3_state, route.zero_for_one, sizing.est_seized_coll);
                if est_loan_out <= sizing.est_repaid_loan {
                    println!(
                        "  [SKIP] market={} borrower={:#x} quote_out={} <= repaid={}",
                        m.name, cand.borrower, est_loan_out, sizing.est_repaid_loan
                    );
                    continue;
                }
                let gross_profit_loan = est_loan_out - sizing.est_repaid_loan;
                if m.params.loanToken != WHYPE_ADDR {
                    continue;
                }
                let gross_hype_wei = gross_profit_loan.try_into().unwrap_or(u128::MAX);
                let is_reactive = cand.max_borrow < cand.borrowed_assets;
                let trigger = if is_reactive { "REACTIVE" } else { "PREEMPTIVE" };

                // Determine gas_used: simulate reactive (HF < 1.0) via eth_call + eth_estimateGas;
                // use verified swap quote + 230k gas bound for deterministic pre-emptive snipe.
                let gas_used = if is_reactive {
                    let probe_cd = encode_liquidate_morpho(
                        m.params.clone(),
                        cand.borrower,
                        sizing.seized_assets_arg,
                        sizing.repaid_shares_arg,
                        route.pool,
                        route.zero_for_one,
                        U256::from(1u64),
                        true,
                    );
                    match simulate_liquidation(&mut rpc, sender_addr, cfg.liquidator, &probe_cd).await {
                        Ok(g) => g,
                        Err(e) => {
                            println!(
                                "  [SIM-REVERT] {trigger} market={} borrower={:#x} HF={:.6}: {e}",
                                m.name, cand.borrower, cand.hf
                            );
                            continue;
                        }
                    }
                } else {
                    PREEMPTIVE_GAS_BOUND
                };

                let Some(bid) = compute_adversarial_gas_bid(
                    gross_hype_wei,
                    gas_used,
                    base_fee_wei,
                    cfg.max_gas_gwei,
                    cfg.bid_share_bps,
                    live_hype_bal,
                ) else {
                    println!(
                        "  [UNPROFITABLE] {trigger} market={} borrower={:#x} gross={:.6} HYPE base_fee={:.3}gwei",
                        m.name,
                        cand.borrower,
                        gross_hype_wei as f64 / 1e18,
                        base_fee_wei as f64 / 1e9
                    );
                    continue;
                };

                let final_cd = encode_liquidate_morpho(
                    m.params.clone(),
                    cand.borrower,
                    sizing.seized_assets_arg,
                    sizing.repaid_shares_arg,
                    route.pool,
                    route.zero_for_one,
                    U256::from(bid.min_profit_wei),
                    true,
                );

                match cfg.mode {
                    LiqMode::Dry => {
                        println!(
                            "  [DRY-ACTION] {trigger} market={} borrower={:#x} HF={:.6} eta={:.2}s gross={:.6}HYPE prio={:.2}gwei maxFee={:.2}gwei est_net={:.6}HYPE gas={}",
                            m.name,
                            cand.borrower,
                            cand.hf,
                            cand.eta_s,
                            gross_hype_wei as f64 / 1e18,
                            bid.max_priority_fee_per_gas as f64 / 1e9,
                            bid.max_fee_per_gas as f64 / 1e9,
                            bid.expected_net_profit_wei as f64 / 1e18,
                            bid.gas_used
                        );
                    }
                    LiqMode::Send => {
                        let (Some(s), Some(liq_addr)) = (&signer, cfg.liquidator) else {
                            continue;
                        };
                        let nonce_val = match rpc
                            .call(
                                "eth_getTransactionCount",
                                serde_json::json!([format!("{sender_addr:#x}"), "pending"]),
                            )
                            .await
                        {
                            Ok(v) => v,
                            Err(e) => {
                                eprintln!("  [SEND-ERR] nonce fetch: {e}");
                                continue;
                            }
                        };
                        let nonce = nonce_val.as_str().map(parse_hex_u64).unwrap_or(0);
                        let raw = match sign_eip1559_raw(
                            s,
                            nonce,
                            liq_addr,
                            bid.gas_limit,
                            bid.max_fee_per_gas,
                            bid.max_priority_fee_per_gas,
                            final_cd,
                        ) {
                            Ok(r) => r,
                            Err(e) => {
                                eprintln!("  [SEND-ERR] sign: {e}");
                                continue;
                            }
                        };
                        cooldowns.insert(key, Instant::now());
                        let send_res = rpc
                            .call(
                                "eth_sendRawTransaction",
                                serde_json::json!([format!("0x{}", hex::encode(&raw))]),
                            )
                            .await;
                        match send_res {
                            Ok(hash_val) => {
                                summary.txs_sent += 1;
                                let tx_hash = hash_val.as_str().unwrap_or("").to_string();
                                println!(
                                    "  [SENT] {trigger} tx={tx_hash} market={} borrower={:#x} prio={:.2}gwei maxFee={:.2}gwei",
                                    m.name,
                                    cand.borrower,
                                    bid.max_priority_fee_per_gas as f64 / 1e9,
                                    bid.max_fee_per_gas as f64 / 1e9
                                );
                                // Wait for receipt (up to 15s) and append ledger entry.
                                let mut receipt_opt = None;
                                for _ in 0..15 {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                    if let Ok(rc) = rpc
                                        .call(
                                            "eth_getTransactionReceipt",
                                            serde_json::json!([tx_hash]),
                                        )
                                        .await
                                    {
                                        if !rc.is_null() {
                                            receipt_opt = Some(rc);
                                            break;
                                        }
                                    }
                                }
                                let post_bal: u128 = rpc
                                    .call(
                                        "eth_getBalance",
                                        serde_json::json!([format!("{sender_addr:#x}"), "latest"]),
                                    )
                                    .await
                                    .ok()
                                    .and_then(|v| v.as_str().map(parse_hex_u128))
                                    .unwrap_or(live_hype_bal);
                                let delta_wei = (post_bal as i128) - (live_hype_bal as i128);
                                let (status_str, rc_gas, rc_eff_price) = match receipt_opt {
                                    Some(ref rc) => {
                                        let st = rc
                                            .get("status")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("0x0");
                                        if st == "0x1" {
                                            summary.txs_succeeded += 1;
                                        }
                                        let gu = rc
                                            .get("gasUsed")
                                            .and_then(|v| v.as_str())
                                            .map(parse_hex_u64)
                                            .unwrap_or(0);
                                        let ep = rc
                                            .get("effectiveGasPrice")
                                            .and_then(|v| v.as_str())
                                            .map(parse_hex_u128)
                                            .unwrap_or(0);
                                        (st.to_string(), gu, ep)
                                    }
                                    None => ("pending_timeout".to_string(), 0, 0),
                                };
                                append_ledger(
                                    &ledger_path,
                                    &LiqLedgerEntry {
                                        ts_unix: now_unix_secs(),
                                        block_number: block_num,
                                        trigger: trigger.to_string(),
                                        market: m.name.to_string(),
                                        market_id: format!("{:#x}", m.id),
                                        borrower: format!("{:#x}", cand.borrower),
                                        hf: cand.hf,
                                        eta_s: cand.eta_s,
                                        tx_hash: tx_hash.clone(),
                                        status: status_str.clone(),
                                        gas_used: rc_gas,
                                        effective_gas_price_wei: rc_eff_price,
                                        pre_hype_wei: live_hype_bal.to_string(),
                                        post_hype_wei: post_bal.to_string(),
                                        hype_delta_wei: delta_wei.to_string(),
                                    },
                                );
                                println!(
                                    "  [RECEIPT] tx={tx_hash} status={status_str} gas={rc_gas} hype_delta={:.6} HYPE",
                                    delta_wei as f64 / 1e18
                                );
                            }
                            Err(e) => {
                                eprintln!("  [SEND-ERR] eth_sendRawTransaction: {e}");
                            }
                        }
                    }
                }
            }
        }

        if cfg.ticks == 0 || tick_idx < cfg.ticks {
            let spent = tick_start.elapsed();
            let target = Duration::from_millis(cfg.poll_ms);
            if spent < target {
                tokio::time::sleep(target - spent).await;
            }
        }
    }

    // Silence unused helper warning if only used in tests/extensions.
    let _ = parse_hex_u256;

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w_taylor_compounded_and_eta_to_liquidation_math() {
        // Zero dt or zero rate => 0.
        assert_eq!(w_taylor_compounded(U256::from(1_000_000u64), 0), U256::ZERO);
        assert_eq!(w_taylor_compounded(U256::ZERO, 100), U256::ZERO);

        // 10% APR continuous rate => rate_per_sec = 0.10 / 31_536_000 * 1e18 ≈ 3_170_979_198.
        let rate_10pct = U256::from(3_170_979_198u64);
        let one_year = w_taylor_compounded(rate_10pct, 31_536_000);
        // exp(0.1) - 1 ≈ 0.1051667...e18 (3rd order Taylor: 0.1 + 0.005 + 0.00016666 = 0.10516666)
        let one_year_f = u256_to_f64(one_year) / (WAD_U128 as f64);
        assert!((one_year_f - 0.1051666).abs() < 1e-4, "expected ~0.105167, got {one_year_f}");

        // Already unhealthy position -> eta == 0.0.
        assert_eq!(eta_to_liquidation_secs(0.9999, rate_10pct), 0.0);
        // Zero rate -> infinity.
        assert!(eta_to_liquidation_secs(1.001, U256::ZERO).is_infinite());

        // Position very close to liquidation: HF = 1.00000005 at 30% APR (~9.5129e-9 / s) -> eta ≈ 5.256s.
        let rate_30pct = U256::from(9_512_937_595u64);
        let total_borrow_assets = 100_000 * WAD_U128;
        let total_borrow_shares = 100_000 * WAD_U128 * 1_000_000;
        let user_shares = 10_000 * WAD_U128 * 1_000_000;
        let borrowed_now = borrow_shares_to_assets_up(
            user_shares,
            U256::from(total_borrow_assets),
            total_borrow_shares,
        );
        // Set max_borrow = borrowed_now * 1.00000005
        let max_borrow = borrowed_now + (borrowed_now / U256::from(20_000_000u64));
        let hf = health_factor(max_borrow, borrowed_now);
        assert!(hf > 1.0 && hf < 1.000001, "hf={hf}");

        let eta = eta_to_liquidation_secs(hf, rate_30pct);
        assert!(eta > 4.0 && eta < 7.0, "expected ~5.26s eta, got {eta}");

        // Verify that advancing dt = ceil(eta) + 1 pushes accrued debt strictly above max_borrow!
        let dt_after = (eta.ceil() as u64) + 1;
        let accrued_after = accrue_borrow_assets(total_borrow_assets, rate_30pct, dt_after);
        let borrowed_after =
            borrow_shares_to_assets_up(user_shares, accrued_after, total_borrow_shares);
        assert!(
            borrowed_after > max_borrow,
            "accrued debt after ceil(eta)+1s ({borrowed_after}) must exceed max_borrow ({max_borrow})"
        );
        assert!(health_factor(max_borrow, borrowed_after) < 1.0);
    }

    #[test]
    fn adversarial_gas_bid_strictly_net_positive_and_capped() {
        let gross = WAD_U128 / 10; // 0.10 HYPE gross profit
        let gas_used = 200_000u64;
        let base_fee = 100_000_000u128; // 0.1 gwei
        let bal = 5 * WAD_U128; // 5 HYPE

        // Standard 75% bid share, 250 gwei cap -> hits 250 gwei cap (250 gwei * 200k = 0.05 HYPE < 0.075 HYPE).
        let bid = compute_adversarial_gas_bid(gross, gas_used, base_fee, 250.0, 7500, bal)
            .expect("must produce profitable bid");
        assert_eq!(bid.max_priority_fee_per_gas, 250_000_000_000);
        assert!(bid.expected_net_profit_wei > gross / 4, "net must exceed 25% of gross");
        assert!(bid.min_profit_wei > bid.expected_gas_cost_wei);
        assert!((bid.gas_limit as u128) * bid.max_fee_per_gas <= bal);

        // High gwei cap (1000 gwei) -> strictly capped by 75% bid_share_bps so net >= 25% gross!
        let bid_share = compute_adversarial_gas_bid(gross, gas_used, base_fee, 1000.0, 7500, bal)
            .expect("must produce share-capped bid");
        assert!(
            bid_share.expected_gas_cost_wei <= gross * 7500 / 10_000,
            "gas spend must never exceed bid_share_bps"
        );
        assert!(
            bid_share.expected_net_profit_wei >= gross * 2500 / 10_000,
            "net profit must always be >= 25% of gross"
        );

        // Tight wallet balance caps max_fee * gas_limit <= live_hype_bal.
        let tiny_bal = WAD_U128 / 100; // 0.01 HYPE
        let bid_bal = compute_adversarial_gas_bid(gross, gas_used, base_fee, 250.0, 7500, tiny_bal)
            .expect("should scale down to wallet balance");
        assert!((bid_bal.gas_limit as u128) * bid_bal.max_fee_per_gas <= tiny_bal);
        assert!(bid_bal.expected_net_profit_wei > 0);

        // Unprofitable when base_fee * gas_used >= gross * bid_share_bps / 10_000.
        let tiny_gross = 1_000_000_000_000u128; // 0.000001 HYPE
        assert!(
            compute_adversarial_gas_bid(tiny_gross, gas_used, base_fee, 250.0, 7500, bal).is_none(),
            "must reject unprofitable liquidation"
        );
    }

    #[test]
    fn liquidate_morpho_calldata_roundtrip_and_selector() {
        let markets = seeded_markets();
        let m = &markets[0];
        let route = m.swap_route.as_ref().unwrap();
        let borrower = address!("0x1111111111111111111111111111111111111111");
        let repaid_shares = U256::from(123_456_789_000_000u128);
        let min_profit = U256::from(5_000_000_000_000_000u128);

        let cd = encode_liquidate_morpho(
            m.params.clone(),
            borrower,
            U256::ZERO,
            repaid_shares,
            route.pool,
            route.zero_for_one,
            min_profit,
            true,
        );
        assert_eq!(&cd[..4], &liquidateMorphoCall::SELECTOR);
        let decoded = liquidateMorphoCall::abi_decode(&cd).expect("decode liquidateMorpho");
        assert_eq!(decoded.mp, m.params);
        assert_eq!(decoded.borrower, borrower);
        assert_eq!(decoded.seizedAssets, U256::ZERO);
        assert_eq!(decoded.repaidShares, repaid_shares);
        assert_eq!(decoded.swapPool, route.pool);
        assert_eq!(decoded.zeroForOne, route.zero_for_one);
        assert_eq!(decoded.minProfit, min_profit);
        assert!(decoded.unwrapWhypeToOwner);

        // Also test 2-hop encoding roundtrip.
        let pool2 = address!("0x2222222222222222222222222222222222222222");
        let cd2 = encode_liquidate_morpho_2hop(
            markets[2].params.clone(),
            borrower,
            U256::from(100_000_000u64),
            U256::ZERO,
            route.pool,
            true,
            pool2,
            WHYPE_ADDR,
            false,
            min_profit,
            false,
        );
        assert_eq!(&cd2[..4], &liquidateMorpho2HopCall::SELECTOR);
        let d2 = liquidateMorpho2HopCall::abi_decode(&cd2).expect("decode liquidateMorpho2Hop");
        assert_eq!(d2.swapPool2, pool2);
        assert_eq!(d2.midToken, WHYPE_ADDR);
        assert!(!d2.unwrapWhypeToOwner);
    }
}
