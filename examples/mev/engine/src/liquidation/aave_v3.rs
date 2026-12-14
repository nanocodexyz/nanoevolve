//! Multi-pool Aave V3 (Core, Spark, Prime/Lido) + Aave V2 liquidation math and calldata encoding.
//!
//! Close-factor rules:
//! - Aave V3 Core / Spark / Aave V3 Prime:
//!   - `HF >= 1.0`: healthy (not liquidatable).
//!   - `0.95 <= HF < 1.0` and debt >= $2,000: 50% max close factor.
//!   - `HF < 0.95` or debt < $2,000: 100% max close factor.
//! - Aave V2:
//!   - `HF < 1.0`: fixed 50% max close factor (`LIQUIDATION_CLOSE_FACTOR_PERCENT = 5000`).

use super::LiquidationProtocol;
use super::abi::{FlashKind, executeAaveV2LiquidationCall, executeAaveV3PoolLiquidationCall, to_liq_abi_step};
use crate::types::{FlashSource, SwapStep};
use crate::venues::encode::{MAX_BID_BPS, Step, executeAaveV3LiquidationCall, to_abi_step};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

// ── Canonical Ethereum Mainnet Aave V3 Core ─────────────────────────────────────────────────
pub const AAVE_V3_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
pub const AAVE_V3_ORACLE: Address = address!("54586bE62E3c3580375aE3723C145253060Ca0C2");
pub const AAVE_V3_PROTOCOL_DATA_PROVIDER: Address = address!("7B4EB56E7CD4b454BA8ff71E4518426369a138a3");

// ── Canonical Ethereum Mainnet SparkLend (Aave V3 fork) ─────────────────────────────────────
pub const SPARK_POOL: Address = address!("C13e21B648A5Ee794902342038FF3aDAB66BE987");
pub const SPARK_ORACLE: Address = address!("8105f69D9C41644c6A0803fDA7D03Aa70996cFD9");
pub const SPARK_PROTOCOL_DATA_PROVIDER: Address = address!("Fc21d6d146E6086B8359705C8b28512a983db0cb");

// ── Canonical Ethereum Mainnet Aave V3 Prime / Lido Instance ────────────────────────────────
// Verified against aave-dao/aave-address-book src/AaveV3EthereumLido.sol.
pub const AAVE_V3_PRIME_POOL: Address = address!("4e033931ad43597d96D6bcc25c280717730B58B1");
pub const AAVE_V3_PRIME_ORACLE: Address = address!("E3C061981870C0C7b1f3C4F4bB36B95f1F260BE6");
pub const AAVE_V3_PRIME_DATA_PROVIDER: Address = address!("B85B2bFEbeC4F5f401dbf92ac147A3076391fCD5");

// ── Canonical Ethereum Mainnet Aave V2 ──────────────────────────────────────────────────────
pub const AAVE_V2_POOL: Address = address!("7d2768dE32b0b80b7a3454c06BdAc94A69DDc7A9");
pub const AAVE_V2_ORACLE: Address = address!("A50ba011c48153De246E5192C8f9258A2ba79Ca9");
pub const AAVE_V2_PROTOCOL_DATA_PROVIDER: Address = address!("057835Ad21a177dbdd3090bB1CAE03EaCF78Fc6d");

/// Parameterized configuration for any Aave V3-compatible pool (Core, Spark, Prime) or Aave V2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveV3PoolConfig {
    pub protocol: LiquidationProtocol,
    pub name: &'static str,
    pub pool: Address,
    pub oracle: Address,
    pub data_provider: Address,
    /// True for Aave V2 LendingPool (fixed 50% close factor, ETH-denominated 18-dec oracle).
    pub is_v2: bool,
    /// Oracle base currency decimals (8 for V3/Spark/Prime USD oracle; 18 for V2 ETH oracle).
    pub price_decimals: u8,
    /// HF threshold below which close factor jumps from 50% to 100% (0 disables jump for V2).
    pub close_factor_full_hf_wad: u128,
}

pub const AAVE_V3_CORE_CONFIG: AaveV3PoolConfig = AaveV3PoolConfig {
    protocol: LiquidationProtocol::AaveV3,
    name: "AaveV3Core",
    pool: AAVE_V3_POOL,
    oracle: AAVE_V3_ORACLE,
    data_provider: AAVE_V3_PROTOCOL_DATA_PROVIDER,
    is_v2: false,
    price_decimals: 8,
    close_factor_full_hf_wad: CLOSE_FACTOR_HF_THRESHOLD_WAD,
};

pub const SPARK_CONFIG: AaveV3PoolConfig = AaveV3PoolConfig {
    protocol: LiquidationProtocol::Spark,
    name: "SparkLend",
    pool: SPARK_POOL,
    oracle: SPARK_ORACLE,
    data_provider: SPARK_PROTOCOL_DATA_PROVIDER,
    is_v2: false,
    price_decimals: 8,
    close_factor_full_hf_wad: CLOSE_FACTOR_HF_THRESHOLD_WAD,
};

pub const AAVE_V3_PRIME_CONFIG: AaveV3PoolConfig = AaveV3PoolConfig {
    protocol: LiquidationProtocol::AaveV3Prime,
    name: "AaveV3Prime",
    pool: AAVE_V3_PRIME_POOL,
    oracle: AAVE_V3_PRIME_ORACLE,
    data_provider: AAVE_V3_PRIME_DATA_PROVIDER,
    is_v2: false,
    price_decimals: 8,
    close_factor_full_hf_wad: CLOSE_FACTOR_HF_THRESHOLD_WAD,
};

pub const AAVE_V2_CONFIG: AaveV3PoolConfig = AaveV3PoolConfig {
    protocol: LiquidationProtocol::AaveV2,
    name: "AaveV2",
    pool: AAVE_V2_POOL,
    oracle: AAVE_V2_ORACLE,
    data_provider: AAVE_V2_PROTOCOL_DATA_PROVIDER,
    is_v2: true,
    price_decimals: 18,
    close_factor_full_hf_wad: 0,
};

/// All 4 monitored Ethereum mainnet Aave-family pools (Aave V3 Core, Spark, Aave V3 Prime, Aave V2).
pub const AAVE_POOL_CONFIGS: [AaveV3PoolConfig; 4] = [
    AAVE_V3_CORE_CONFIG,
    SPARK_CONFIG,
    AAVE_V3_PRIME_CONFIG,
    AAVE_V2_CONFIG,
];

/// Resolves a pool address to its `AaveV3PoolConfig`.
#[inline]
pub fn pool_config_by_address(pool: Address) -> Option<&'static AaveV3PoolConfig> {
    AAVE_POOL_CONFIGS.iter().find(|c| c.pool == pool)
}

/// IPool.getUserAccountData(address) selector.
pub const SEL_GET_USER_ACCOUNT_DATA: [u8; 4] = [0xbf, 0x92, 0x85, 0x7c];
/// IPool.getReservesList() -> address[] selector (works on Aave V3 Core, Spark, Prime, and Aave V2).
pub const SEL_GET_RESERVES_LIST: [u8; 4] = [0xd1, 0x94, 0x6d, 0xbc];
/// IProtocolDataProvider.getUserReserveData(address,address) selector.
pub const SEL_GET_USER_RESERVE_DATA: [u8; 4] = [0x28, 0xdd, 0x2d, 0x01];
/// IProtocolDataProvider.getReserveConfigurationData(address) selector.
pub const SEL_GET_RESERVE_CONFIG_DATA: [u8; 4] = [0x3e, 0x15, 0x01, 0x41];
/// IAaveOracle.getAssetPrice(address) selector.
pub const SEL_GET_ASSET_PRICE: [u8; 4] = [0xb3, 0x59, 0x6f, 0x07];

/// Aave V3 / Spark / Prime Borrow(address,address,address,uint256,uint8,uint256,uint16) topic0.
pub const TOPIC_BORROW: B256 = b256!("b3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0");
/// Aave V2 Borrow(address,address,address,uint256,uint256,uint256,uint16) topic0.
pub const TOPIC_V2_BORROW: B256 = b256!("c6a898309e823ee50bac64e45ca8adba6690e99e7841c45d754e2a38e9019d9b");
/// Aave V3 / Spark / Prime Repay(address,address,address,uint256,bool) topic0.
pub const TOPIC_REPAY: B256 = b256!("a534c8dbe71f871f9f3530e97a74601fea17b426cae02e1c5aee42c96c784051");
/// Aave V2 Repay(address,address,address,uint256) topic0.
pub const TOPIC_V2_REPAY: B256 = b256!("4cdde6e09bb755c9a5589ebaec640bbfedff1362d4b255ebf8339782b9942faa");
/// LiquidationCall(address,address,address,uint256,uint256,address,bool) topic0 (identical in V2 & V3).
pub const TOPIC_LIQUIDATION_CALL: B256 = b256!("e413a321e8681d831f4dbccbca790d2952b56f977908e45be37335533e005286");

/// Expanded default Ethereum mainnet reserves across Aave V3 Core, Spark, Prime, and Aave V2.
/// Dynamic discovery also calls `IPool.getReservesList()` so 100% of live reserves are monitored.
pub const AAVE_TOP_RESERVES: &[(Address, u8, u16, u16)] = &[
    (super::oracle::TOKEN_WBTC, 8, 8500, 10500),
    (super::oracle::TOKEN_WETH, 18, 8400, 10500),
    (super::oracle::TOKEN_CBBTC, 8, 8500, 10750),
    (super::oracle::TOKEN_TBTC, 18, 8000, 10750),
    (super::oracle::TOKEN_LBTC, 8, 8000, 10750),
    (super::oracle::TOKEN_WSTETH, 18, 8200, 10600),
    (super::oracle::TOKEN_RETH, 18, 7850, 10800),
    (super::oracle::TOKEN_WEETH, 18, 8100, 10700),
    (super::oracle::TOKEN_CBETH, 18, 7900, 10750),
    (super::oracle::TOKEN_OSETH, 18, 7800, 10750),
    (super::oracle::TOKEN_RSETH, 18, 7800, 10750),
    (super::oracle::TOKEN_EZETH, 18, 7800, 10750),
    (super::oracle::TOKEN_USDC, 6, 7800, 10450),
    (super::oracle::TOKEN_USDT, 6, 7800, 10450),
    (super::oracle::TOKEN_DAI, 18, 7700, 10500),
    (super::oracle::TOKEN_USDS, 18, 7800, 10500),
    (super::oracle::TOKEN_USDE, 18, 7500, 10600),
    (super::oracle::TOKEN_SUSDE, 18, 7500, 10600),
    (super::oracle::TOKEN_CRVUSD, 18, 7500, 10600),
    (super::oracle::TOKEN_GHO, 18, 7500, 10600),
    (super::oracle::TOKEN_RLUSD, 18, 7500, 10500),
    (super::oracle::TOKEN_LINK, 18, 7100, 10700),
    (super::oracle::TOKEN_AAVE, 18, 7300, 10750),
    (super::oracle::TOKEN_UNI, 18, 7400, 10850),
    (super::oracle::TOKEN_LDO, 18, 5000, 10850),
];

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Aave V3 close factor jumps from 50% to 100% below HF = 0.95.
pub const CLOSE_FACTOR_HF_THRESHOLD_WAD: u128 = 950_000_000_000_000_000;
/// Dust debt threshold ($2,000 in 8-decimal USD base currency) allowing 100% close factor in V3.
pub const FULL_LIQ_DEBT_USD_E8: u128 = 2_000 * 100_000_000;

/// One watched Aave-family borrower position (Aave V3 Core, Spark, Aave V3 Prime, or Aave V2).
#[derive(Clone, Copy, Debug, Default)]
pub struct AavePosition {
    /// Target Pool / LendingPool address (Address::ZERO defaults to AAVE_V3_POOL for backward compat).
    pub pool: Address,
    /// True when this position belongs to Aave V2 LendingPool (fixed 50% close factor).
    pub is_v2: bool,
    pub borrower: Address,
    pub collateral_asset: Address,
    pub debt_asset: Address,
    pub collateral_decimals: u8,
    pub debt_decimals: u8,
    /// Collateral balance in native token units.
    pub collateral_balance: u128,
    /// Debt balance in native token units.
    pub debt_balance: u128,
    /// Asset prices in pool oracle base currency (USD * 1e8 for V3/Spark/Prime, ETH * 1e18 for V2).
    pub collateral_price_e8: u128,
    pub debt_price_e8: u128,
    /// Weighted liquidation threshold in bps (e.g. 8250 = 82.5%).
    pub liq_threshold_bps: u16,
    /// Liquidation bonus in bps (e.g. 10500 = 5% bonus).
    pub liq_bonus_bps: u16,
    /// Optional total account HF from `getUserAccountData` (WAD) when borrower holds multi-asset basket.
    pub account_hf_wad: u128,
    pub active: bool,
}

impl AavePosition {
    #[inline]
    pub fn effective_pool(&self) -> Address {
        if self.pool == Address::ZERO { AAVE_V3_POOL } else { self.pool }
    }

    #[inline]
    pub fn protocol(&self) -> LiquidationProtocol {
        if self.is_v2 || self.pool == AAVE_V2_POOL {
            LiquidationProtocol::AaveV2
        } else if self.pool == SPARK_POOL {
            LiquidationProtocol::Spark
        } else if self.pool == AAVE_V3_PRIME_POOL {
            LiquidationProtocol::AaveV3Prime
        } else {
            LiquidationProtocol::AaveV3
        }
    }
}

/// Evaluated Aave-family liquidation plan.
#[derive(Clone, Copy, Debug)]
pub struct AaveLiqPlan {
    pub pool: Address,
    pub is_v2: bool,
    pub protocol: LiquidationProtocol,
    pub borrower: Address,
    pub collateral_asset: Address,
    pub debt_asset: Address,
    pub debt_to_cover: U256,
    pub expected_seized_collateral: U256,
    pub health_factor_wad: u128,
    pub close_factor_bps: u16,
}

/// Decodes ABI-encoded `IPool.getReservesList() -> address[]` response.
pub fn decode_reserves_list(raw: &[u8]) -> Vec<Address> {
    if raw.len() < 64 {
        return Vec::new();
    }
    let off = U256::from_be_slice(&raw[..32]).saturating_to::<usize>();
    if off.saturating_add(32) > raw.len() {
        return Vec::new();
    }
    let len = U256::from_be_slice(&raw[off..off + 32]).saturating_to::<usize>().min(128);
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let pos = off + 32 + i * 32;
        if pos + 32 > raw.len() {
            break;
        }
        let addr = Address::from_slice(&raw[pos + 12..pos + 32]);
        if addr != Address::ZERO {
            out.push(addr);
        }
    }
    out
}

#[inline]
fn pow10_u256(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Computes the effective Aave health factor in WAD (u128::MAX for inactive or zero-debt positions).
#[inline]
pub fn position_health_factor_wad(pos: &AavePosition) -> u128 {
    if !pos.active || pos.debt_balance == 0 {
        return u128::MAX;
    }
    if pos.account_hf_wad > 0 {
        return pos.account_hf_wad;
    }
    if pos.collateral_balance == 0 || pos.collateral_price_e8 == 0 || pos.debt_price_e8 == 0 {
        return u128::MAX;
    }
    let c_scale = pow10_u256(pos.collateral_decimals);
    let d_scale = pow10_u256(pos.debt_decimals);
    let coll_val = U256::from(pos.collateral_balance).saturating_mul(U256::from(pos.collateral_price_e8)) / c_scale;
    let debt_val = U256::from(pos.debt_balance).saturating_mul(U256::from(pos.debt_price_e8)) / d_scale;
    if debt_val.is_zero() {
        return u128::MAX;
    }
    let weighted_coll = coll_val.saturating_mul(U256::from(pos.liq_threshold_bps)) / U256::from(10_000u64);
    (weighted_coll.saturating_mul(U256::from(WAD)) / debt_val).saturating_to::<u128>()
}

/// Evaluates whether an Aave V3 / Spark / Prime / Aave V2 borrower is liquidatable under optional price overrides.
pub fn evaluate_position(pos: &AavePosition, coll_price_override_e8: Option<u128>, debt_price_override_e8: Option<u128>) -> Option<AaveLiqPlan> {
    if !pos.active || pos.collateral_balance == 0 || pos.debt_balance == 0 {
        return None;
    }
    let c_price = coll_price_override_e8.unwrap_or(pos.collateral_price_e8);
    let d_price = debt_price_override_e8.unwrap_or(pos.debt_price_e8);
    if c_price == 0 || d_price == 0 || pos.liq_bonus_bps <= 10_000 {
        return None;
    }

    let c_scale = pow10_u256(pos.collateral_decimals);
    let d_scale = pow10_u256(pos.debt_decimals);

    let coll_val = U256::from(pos.collateral_balance).saturating_mul(U256::from(c_price)) / c_scale;
    let debt_val = U256::from(pos.debt_balance).saturating_mul(U256::from(d_price)) / d_scale;
    if debt_val.is_zero() {
        return None;
    }

    let hf_wad = if coll_price_override_e8.is_some() || debt_price_override_e8.is_some() || pos.account_hf_wad == 0 {
        let weighted_coll = coll_val.saturating_mul(U256::from(pos.liq_threshold_bps)) / U256::from(10_000u64);
        (weighted_coll.saturating_mul(U256::from(WAD)) / debt_val).saturating_to::<u128>()
    } else {
        pos.account_hf_wad
    };

    if hf_wad >= WAD {
        return None;
    }

    let is_v2 = pos.is_v2 || pos.pool == AAVE_V2_POOL;
    // Aave V2 enforces a fixed 50% close factor; V3 / Spark / Prime jump to 100% below HF 0.95 or <$2,000 debt.
    let close_factor_bps: u16 = if is_v2 {
        5_000
    } else if hf_wad < CLOSE_FACTOR_HF_THRESHOLD_WAD || debt_val < U256::from(FULL_LIQ_DEBT_USD_E8) {
        10_000
    } else {
        5_000
    };

    let max_debt_cover = U256::from(pos.debt_balance).saturating_mul(U256::from(close_factor_bps)) / U256::from(10_000u64);
    if max_debt_cover.is_zero() {
        return None;
    }

    let raw_seized = max_debt_cover.saturating_mul(U256::from(d_price)).saturating_mul(c_scale).saturating_mul(U256::from(pos.liq_bonus_bps))
        / (d_scale.saturating_mul(U256::from(c_price)).saturating_mul(U256::from(10_000u64)));

    let coll_cap = U256::from(pos.collateral_balance);
    let (debt_to_cover, expected_seized_collateral) = if raw_seized <= coll_cap {
        (max_debt_cover, raw_seized)
    } else {
        let capped_debt = coll_cap.saturating_mul(U256::from(c_price)).saturating_mul(d_scale).saturating_mul(U256::from(10_000u64))
            / (c_scale.saturating_mul(U256::from(d_price)).saturating_mul(U256::from(pos.liq_bonus_bps)));
        (capped_debt, coll_cap)
    };
    if debt_to_cover.is_zero() || expected_seized_collateral.is_zero() {
        return None;
    }

    Some(AaveLiqPlan {
        pool: pos.effective_pool(),
        is_v2,
        protocol: pos.protocol(),
        borrower: pos.borrower,
        collateral_asset: pos.collateral_asset,
        debt_asset: pos.debt_asset,
        debt_to_cover,
        expected_seized_collateral,
        health_factor_wad: hf_wad,
        close_factor_bps,
    })
}

/// Legacy Aave V3 Core encoder kept intact for backward compatibility.
pub fn encode_execute_aave_v3_liquidation(
    flash_source: FlashSource,
    collateral_asset: Address,
    debt_asset: Address,
    borrower: Address,
    debt_to_cover: U256,
    min_profit: U256,
    bid_bps: u16,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
) -> Bytes {
    assert!(bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(!debt_to_cover.is_zero(), "debt_to_cover must be > 0");
    assert!(!swap_steps.is_empty(), "Aave liquidation requires swap steps");
    let abi_swap: Vec<Step> = swap_steps.iter().map(to_abi_step).collect();
    let abi_profit: Vec<Step> = profit_steps.iter().map(to_abi_step).collect();
    let call = executeAaveV3LiquidationCall {
        flashSource: flash_source as u8,
        collateralAsset: collateral_asset,
        debtAsset: debt_asset,
        borrower,
        debtToCover: debt_to_cover,
        minProfit: min_profit,
        bidBps: U256::from(bid_bps),
        swapSteps: abi_swap,
        profitSteps: abi_profit,
    };
    Bytes::from(call.abi_encode())
}

/// Encodes parameterized `FlashLiquidator.executeAaveV3PoolLiquidation(...)` for Aave V3 Core, Spark, or Prime/Lido.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_aave_v3_pool_liquidation(
    pool: Address,
    collateral_asset: Address,
    debt_asset: Address,
    user: Address,
    debt_to_cover: U256,
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(pool != Address::ZERO, "pool must be non-zero");
    assert!(!debt_to_cover.is_zero(), "debt_to_cover must be > 0");
    assert!(!swap_steps.is_empty(), "Aave V3 pool liquidation requires swap steps");
    let call = executeAaveV3PoolLiquidationCall {
        pool,
        collateralAsset: collateral_asset,
        debtAsset: debt_asset,
        user,
        debtToCover: debt_to_cover,
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        profitSteps: profit_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

/// Encodes `FlashLiquidator.executeAaveV2Liquidation(...)` for Aave V2 LendingPool.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_aave_v2_liquidation(
    pool: Address,
    collateral_asset: Address,
    debt_asset: Address,
    user: Address,
    debt_to_cover: U256,
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(pool != Address::ZERO, "pool must be non-zero");
    assert!(!debt_to_cover.is_zero(), "debt_to_cover must be > 0");
    assert!(!swap_steps.is_empty(), "Aave V2 liquidation requires swap steps");
    let call = executeAaveV2LiquidationCall {
        pool,
        collateralAsset: collateral_asset,
        debtAsset: debt_asset,
        user,
        debtToCover: debt_to_cover,
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        profitSteps: profit_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {
    use super::super::oracle::{TOKEN_DAI, TOKEN_USDC, TOKEN_WETH};
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn aave_v3_close_factor_50_vs_100_percent() {
        let base_pos = AavePosition {
            pool: AAVE_V3_POOL,
            is_v2: false,
            borrower: address!("1111111111111111111111111111111111111111"),
            collateral_asset: TOKEN_WETH,
            debt_asset: TOKEN_USDC,
            collateral_decimals: 18,
            debt_decimals: 6,
            collateral_balance: 10 * WAD,
            debt_balance: 25_000_000_000,
            collateral_price_e8: 3000_0000_0000,
            debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8250,
            liq_bonus_bps: 10500,
            account_hf_wad: 0,
            active: true,
        };
        let p50 = evaluate_position(&base_pos, None, None).expect("liquidatable at HF 0.99");
        assert_eq!(p50.close_factor_bps, 5_000);
        assert_eq!(p50.debt_to_cover, U256::from(12_500_000_000u128));
        assert_eq!(p50.protocol, LiquidationProtocol::AaveV3);

        let p100 = evaluate_position(&base_pos, Some(2700_0000_0000), None).expect("liquidatable at HF 0.89");
        assert_eq!(p100.close_factor_bps, 10_000);
        assert!(p100.debt_to_cover > p50.debt_to_cover);
    }

    #[test]
    fn aave_v2_enforces_50_percent_close_factor_and_spark_prime_pools_encode() {
        // Aave V2 at HF 0.89 still caps close factor at 50%!
        let v2_pos = AavePosition {
            pool: AAVE_V2_POOL,
            is_v2: true,
            borrower: address!("2222222222222222222222222222222222222222"),
            collateral_asset: TOKEN_WETH,
            debt_asset: TOKEN_USDC,
            collateral_decimals: 18,
            debt_decimals: 6,
            collateral_balance: 10 * WAD,
            debt_balance: 25_000_000_000,
            collateral_price_e8: 2700_0000_0000,
            debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8250,
            liq_bonus_bps: 10500,
            account_hf_wad: 0,
            active: true,
        };
        let p_v2 = evaluate_position(&v2_pos, None, None).expect("V2 liquidatable");
        assert_eq!(p_v2.close_factor_bps, 5_000);
        assert_eq!(p_v2.protocol, LiquidationProtocol::AaveV2);
        assert!(p_v2.is_v2);

        // Verify all 4 pool configs exist and resolve cleanly.
        assert_eq!(pool_config_by_address(AAVE_V3_POOL).unwrap().protocol, LiquidationProtocol::AaveV3);
        assert_eq!(pool_config_by_address(SPARK_POOL).unwrap().protocol, LiquidationProtocol::Spark);
        assert_eq!(pool_config_by_address(AAVE_V3_PRIME_POOL).unwrap().protocol, LiquidationProtocol::AaveV3Prime);
        assert_eq!(pool_config_by_address(AAVE_V2_POOL).unwrap().protocol, LiquidationProtocol::AaveV2);

        // Verify calldata roundtrips for executeAaveV3PoolLiquidation (Spark) and executeAaveV2Liquidation.
        let step = SwapStep {
            kind: VenueKind::UniV3,
            pool: address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_DAI,
            fee: 500,
            tick_spacing: 10,
            ..SwapStep::default()
        };
        let cd_spark = encode_execute_aave_v3_pool_liquidation(
            SPARK_POOL,
            TOKEN_WETH,
            TOKEN_DAI,
            v2_pos.borrower,
            U256::from(10_000 * WAD),
            FlashKind::FlashAuto,
            &[step],
            &[],
            U256::from(1_000_000_000_000_000u128),
            U256::from(8_500u64),
        );
        assert_eq!(&cd_spark[..4], &executeAaveV3PoolLiquidationCall::SELECTOR);
        let dec_s = executeAaveV3PoolLiquidationCall::abi_decode(&cd_spark).expect("spark decodes");
        assert_eq!(dec_s.pool, SPARK_POOL);

        let cd_v2 = encode_execute_aave_v2_liquidation(
            AAVE_V2_POOL,
            TOKEN_WETH,
            TOKEN_USDC,
            v2_pos.borrower,
            p_v2.debt_to_cover,
            FlashKind::MorphoBlue,
            &[step],
            &[],
            U256::from(1_000_000_000_000_000u128),
            U256::from(8_500u64),
        );
        assert_eq!(&cd_v2[..4], &executeAaveV2LiquidationCall::SELECTOR);
        let dec_v2 = executeAaveV2LiquidationCall::abi_decode(&cd_v2).expect("v2 decodes");
        assert_eq!(dec_v2.pool, AAVE_V2_POOL);
    }

    #[test]
    fn decode_reserves_list_parses_dynamic_address_array() {
        let mut raw = Vec::new();
        // offset = 32
        raw.extend_from_slice(&[0u8; 31]);
        raw.push(32);
        // length = 2
        raw.extend_from_slice(&[0u8; 31]);
        raw.push(2);
        // [0] = WETH, [1] = USDC
        raw.extend_from_slice(&[0u8; 12]);
        raw.extend_from_slice(TOKEN_WETH.as_slice());
        raw.extend_from_slice(&[0u8; 12]);
        raw.extend_from_slice(TOKEN_USDC.as_slice());
        let list = decode_reserves_list(&raw);
        assert_eq!(list, vec![TOKEN_WETH, TOKEN_USDC]);
    }
}
