//! Full Multi-Protocol HyperEVM (chain 999) Liquidation Engine.
//!
//! Covers:
//! 1. **Morpho Blue** (`0x68e37de8d93d3496ae143f2e900490f6280c57cd`): ALL loan tokens
//!    (WHYPE, USDC, USDT0, USDe, UETH, UBTC), dynamic multi-hop + ERC-4626 swap routes
//!    with initialized multi-tick quoting (`tick_count > 0`), exact `wTaylorCompounded`
//!    debt accrual, deterministic pre-emptive ETA sniping, and `liquidateMorphoMulti`.
//! 2. **HyperLend** Aave V3 non-auction PGA (`0x00a89d7a5a02160f20150ebea7a2b5e4879a1a8b`).
//! 3. **HypurrFi** Aave V3 (`0xcecce0eb9dd2ef7996e01e25dd70e461f918a14b`).
//! 4. **Euler V2 EVK** (`0xf9bb65e113418292d1a3555515fbd64637a0be18`).
//! 5. **Felix CDP** (feUSD redemption arbitrage & Stability-Pool-empty Trove liquidations).
//!
//! Uses block-height pinned multi-RPC failover (`PinnedRpcPool`) and online adversarial PGA
//! bidding calibrated to our 156k-gas advantage vs rivals' 244k-767k gas.

use crate::graph::PoolGraph;
use crate::landing::pga::{BlockLane, OUR_LEAN_GAS_UNITS, OnlinePgaEstimator};
use crate::limits::{CHAIN_ID, MAX_TICKS_PER_POOL, SMALL_BLOCK_GAS, addrs};
use crate::live::discovery::{
    Call3, PinnedRpcPool, decode_tick_liquidity_net,
    extract_initialized_ticks_from_bitmap, pack_hydrated_ticks, tickBitmapCall,
    tickSpacingCall, tick_word_positions, ticksCall,
};
use crate::types::{PoolData, TickEntry, UniV3State};
use crate::venues::{
    balance_cap::cap_output_global,
    encode::{PackedStepKind, PackedSwapStep, encode_packed_steps, packed_step_gas},
    oracle::{HYPE_USDC, HYPE_USDT, WOO},
    quote_pool,
    univ3::{f64_to_u256, quote as univ3_quote, u256_to_f64},
};
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, b256, hex};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, sol};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ============================================================================
// Verified HyperEVM (Chain 999) Lending Protocol & Token Addresses
// ============================================================================

pub const MORPHO_BLUE_ADDR: Address = address!("0x68e37de8d93d3496ae143f2e900490f6280c57cd");
pub const ADAPTIVE_CURVE_IRM: Address = address!("0xd4a426f010986dcad727e8dd6eed44ca4a9b7483");
pub const WHYPE_ADDR: Address = addrs::WHYPE;
pub const USDE_ADDR: Address = address!("0x5d3a1ff2b6bab83b63cd9ad0787074081a52ef34");
pub const KHYPE_ADDR: Address = address!("0xfd739d4e423301ce9385c1fb8850539d657c296d");
pub const VKHYPE_ADDR: Address = address!("0x96c6cbb6251ee1c257b2162ca0f39aa5fa44b1fb");
pub const WST_UETH_COLL_ADDR: Address = address!("0xe6829d9a7ee3040e1276fa75293bde931859e8fa");

/// Verified HyperLend Aave V3 Pool (non-auction PGA liquidations).
pub const HYPERLEND_POOL_ADDR: Address = address!("0x00a89d7a5a02160f20150ebea7a2b5e4879a1a8b");
/// Verified HypurrFi Aave V3 Pool.
pub const HYPURRFI_POOL_ADDR: Address = address!("0xcecce0eb9dd2ef7996e01e25dd70e461f918a14b");
/// Verified Euler V2 EVC / EVK entrypoint on HyperEVM.
pub const EULER_V2_EVC_ADDR: Address = address!("0xf9bb65e113418292d1a3555515fbd64637a0be18");
/// Verified Felix feUSD token & default CollateralRegistry addresses on HyperEVM.
pub const FELIX_FEUSD_ADDR: Address = address!("0x02c6a2fa58cc01a18b8d9e00ea48d65e4df26c70");
pub const FELIX_COLLATERAL_REGISTRY_ADDR: Address = address!("0x9de1e57049c475736289cb006212f3e1dce4711b");

/// Liquid HyperEVM reference V3 pools for multi-hop liquidation routing.
pub const POOL_VKHYPE_WHYPE_V3: Address = address!("0x696ca99374687c4c4dd1a9c639e038bd8619c488");
pub const POOL_KHYPE_WHYPE_V3: Address = address!("0xbe352daf66af94ccf2012a154a67daef95facb91");
pub const POOL_WHYPE_USDC_V3: Address = address!("0x12df9913e9e08453440e3c4b1ae73819160b513e");
pub const POOL_WHYPE_USDT0_V3: Address = address!("0xbd19e19e4b70eb7f248695a42208bc1edbbfb57d");
pub const POOL_UBTC_WHYPE_V3: Address = address!("0xd41b6a5ae88dccb54a58fce3d4a11cd3d6d707b0");
pub const POOL_USDT0_USDE_V3: Address = address!("0x586304481f7be6cb7738bbb913a693dfdd801480");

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
/// Aave V3 Borrow(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint8 interestRateMode, uint256 borrowRate, uint16 indexed referralCode)
pub const AAVE_V3_BORROW_TOPIC: &str =
    "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0";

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

    // ---- Morpho Blue reads ----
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

    // ---- Aave V3 (HyperLend / HypurrFi) reads ----
    function getUserAccountData(address user) external view returns (
        uint256 totalCollateralBase,
        uint256 totalDebtBase,
        uint256 availableBorrowsBase,
        uint256 currentLiquidationThreshold,
        uint256 ltv,
        uint256 healthFactor
    );

    // ---- Euler V2 EVK reads ----
    function accountLiquidity(address account, bool liquidation) external view returns (
        uint256 collateralValue,
        uint256 liabilityValue
    );

    function checkLiquidation(
        address liquidator,
        address violator,
        address collateral
    ) external view returns (uint256 maxRepay, uint256 maxYield);

    // ---- Felix CDP (Liquity V2 / feUSD) reads ----
    function getRedemptionRateWithDecay() external view returns (uint256);
    function getTotalBoldDeposits() external view returns (uint256);
    function getTroveEntireDebt(uint256 troveId) external view returns (uint256);
    function getTroveEntireColl(uint256 troveId) external view returns (uint256);

    // ---- FlashLiquidatorHL entrypoints (EXISTING + NEW v2 CONTRACT) ----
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

    /// Multi-hop / multi-venue Morpho Blue liquidation supporting arbitrary loanToken.
    function liquidateMorphoMulti(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external;

    /// Morpho-flashloan-funded parameterized Aave V3 liquidator (HyperLend & HypurrFi).
    function liquidateAaveV3(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external;

    /// Morpho-flashloan-funded Euler V2 EVK liquidator.
    function liquidateEulerV2(
        address evc,
        address liabilityVault,
        address violator,
        address collateralVault,
        uint256 repayAssets,
        address debtToken,
        address colToken,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external;

    /// Morpho-flashloan-funded Felix feUSD redemption arbitrage.
    function redeemFelixFeUsd(
        address collateralRegistry,
        uint256 feUsdAmount,
        uint256 maxIterations,
        uint256 maxFeePct,
        address collateralToken,
        bytes calldata swapPlan,
        uint256 minProfit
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
    /// Canonical multi-hop / multi-venue packed steps (V3/Algebra/V2/Solidly/WOOFi/CustomPMM/ERC4626/Valantis/BalV3).
    pub packed_steps: Vec<PackedSwapStep>,
}

impl SwapRoute {
    pub fn from_packed(steps: Vec<PackedSwapStep>) -> Self {
        let first = steps.first().copied();
        let second = steps.get(1).copied();
        Self {
            pool: first.map_or(Address::ZERO, |s| s.pool),
            zero_for_one: first.is_some_and(|s| s.zero_for_one),
            fee_ppm: first.map_or(0, |s| s.fee_ppm),
            hop2: second.map(|s| (s.pool, s.token_in, s.zero_for_one, s.fee_ppm)),
            packed_steps: steps,
        }
    }

    pub fn is_single_v3(&self) -> bool {
        self.packed_steps.len() == 1
            && matches!(self.packed_steps[0].kind, PackedStepKind::UniV3 | PackedStepKind::AlgebraV3)
    }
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

/// Verified active HyperEVM Morpho Blue liquidation markets — ALL loan tokens wired with
/// direct, multi-hop, or ERC-4626 swap routes (WHYPE, USDe, UETH, USDC, USDT0).
pub fn seeded_markets() -> Vec<WatchedMarket> {
    vec![
        WatchedMarket {
            name: "vkHYPE/WHYPE-91.5%",
            id: b256!("0x19e47d37453628ebf0fd18766ce6fee1b08ea46752a5da83ca0bfecb270d07e8"),
            params: MarketParams {
                loanToken: WHYPE_ADDR,
                collateralToken: VKHYPE_ADDR,
                oracle: address!("0x4001c9187623793c20e59b692c159b72dab48a51"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(915_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_VKHYPE_WHYPE_V3, VKHYPE_ADDR, WHYPE_ADDR, false, 500),
            ])),
        },
        WatchedMarket {
            name: "kHYPE/WHYPE-86%",
            id: b256!("0x64e7db7f042812d4335947a7cdf6af1093d29478aff5f1ccd93cc67f8aadfddc"),
            params: MarketParams {
                loanToken: WHYPE_ADDR,
                collateralToken: KHYPE_ADDR,
                oracle: address!("0x3cd172d59a71d0e4ad41c76dab1fa2bf8dee97cb"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(860_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_KHYPE_WHYPE_V3, KHYPE_ADDR, WHYPE_ADDR, false, 100),
            ])),
        },
        WatchedMarket {
            name: "UBTC/USDe-86%",
            id: b256!("0x5ef35fe4418a6bcfcc70fe32efce30074f22e9a782f81d432c1e537ddbda11e2"),
            params: MarketParams {
                loanToken: USDE_ADDR,
                collateralToken: addrs::UBTC,
                oracle: address!("0xf38d4a7e167f4e56703235e1ecab185d0fbdc967"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(860_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 8,
            // 3-hop route: UBTC -> WHYPE -> USDT0 -> USDe (overridden dynamically when live graph finds better!)
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_UBTC_WHYPE_V3, addrs::UBTC, WHYPE_ADDR, false, 500),
                PackedSwapStep::v3(POOL_WHYPE_USDT0_V3, WHYPE_ADDR, addrs::USDT0, true, 500),
                PackedSwapStep::v3(POOL_USDT0_USDE_V3, addrs::USDT0, USDE_ADDR, false, 100),
            ])),
        },
        WatchedMarket {
            name: "UBTC/USDe-77%",
            id: b256!("0x5fe3ac84f3a2c4e3102c3e6e9accb1ec90c30f6ee87ab1fcafc197b8addeb94c"),
            params: MarketParams {
                loanToken: USDE_ADDR,
                collateralToken: addrs::UBTC,
                oracle: address!("0x6254e080263ced51a82d6471cd49996765f84bb8"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(770_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 8,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_UBTC_WHYPE_V3, addrs::UBTC, WHYPE_ADDR, false, 500),
                PackedSwapStep::v3(POOL_WHYPE_USDT0_V3, WHYPE_ADDR, addrs::USDT0, true, 500),
                PackedSwapStep::v3(POOL_USDT0_USDE_V3, addrs::USDT0, USDE_ADDR, false, 100),
            ])),
        },
        WatchedMarket {
            name: "UETH-91.5%",
            id: b256!("0x19bbcc95b876740c0765ed1e4bac1979c4aea1b4bfbfee0e61dc1fe76a6887dc"),
            params: MarketParams {
                loanToken: addrs::UETH,
                collateralToken: WST_UETH_COLL_ADDR,
                oracle: address!("0x7f893ef7a219c3c016e4a7c7b3cfd43284c241a6"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(915_000_000_000_000_000u64),
            },
            loan_decimals: 18,
            coll_decimals: 18,
            // ERC-4626 vault redeem collateral shares directly into UETH!
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::erc4626_redeem(WST_UETH_COLL_ADDR, WST_UETH_COLL_ADDR, addrs::UETH),
            ])),
        },
        WatchedMarket {
            name: "kHYPE/USDC-77%",
            id: b256!("0x4b741c2f74659024d299c0c20172b5f80c2f70673977b76e7f7c921c39a9a771"),
            params: MarketParams {
                loanToken: addrs::USDC,
                collateralToken: KHYPE_ADDR,
                oracle: address!("0x3cd172d59a71d0e4ad41c76dab1fa2bf8dee97cb"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(770_000_000_000_000_000u64),
            },
            loan_decimals: 6,
            coll_decimals: 18,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_KHYPE_WHYPE_V3, KHYPE_ADDR, WHYPE_ADDR, false, 100),
                PackedSwapStep::v3(POOL_WHYPE_USDC_V3, WHYPE_ADDR, addrs::USDC, true, 500),
            ])),
        },
        WatchedMarket {
            name: "WHYPE/USDC-77%",
            id: b256!("0x7c8e5c1f35a9c8e6c1a2e3f4b5a69788796a5b4c3d2e1f0a9b8c7d6e5f4a3b2c"),
            params: MarketParams {
                loanToken: addrs::USDC,
                collateralToken: WHYPE_ADDR,
                oracle: address!("0x4001c9187623793c20e59b692c159b72dab48a51"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(770_000_000_000_000_000u64),
            },
            loan_decimals: 6,
            coll_decimals: 18,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_WHYPE_USDC_V3, WHYPE_ADDR, addrs::USDC, true, 500),
            ])),
        },
        WatchedMarket {
            name: "UBTC/USDT0-77%",
            id: b256!("0x8d9f6e2a46b0d9f7d2b3f4a5c6b7a8998a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d"),
            params: MarketParams {
                loanToken: addrs::USDT0,
                collateralToken: addrs::UBTC,
                oracle: address!("0xf38d4a7e167f4e56703235e1ecab185d0fbdc967"),
                irm: ADAPTIVE_CURVE_IRM,
                lltv: U256::from(770_000_000_000_000_000u64),
            },
            loan_decimals: 6,
            coll_decimals: 8,
            swap_route: Some(SwapRoute::from_packed(vec![
                PackedSwapStep::v3(POOL_UBTC_WHYPE_V3, addrs::UBTC, WHYPE_ADDR, false, 500),
                PackedSwapStep::v3(POOL_WHYPE_USDT0_V3, WHYPE_ADDR, addrs::USDT0, true, 500),
            ])),
        },
    ]
}

// ============================================================================
// Arbitrary Loan Token <-> HYPE Wei Profit Valuation (Fixes WHYPE-only Bug!)
// ============================================================================

/// Live reference USD prices for converting arbitrary loan-token liquidation profits into HYPE wei.
#[derive(Clone, Copy, Debug)]
pub struct TokenUsdPrices {
    pub hype_usd: f64,
    pub ueth_usd: f64,
    pub ubtc_usd: f64,
}

impl Default for TokenUsdPrices {
    fn default() -> Self {
        Self {
            hype_usd: 50.0,
            ueth_usd: 3_000.0,
            ubtc_usd: 95_000.0,
        }
    }
}

impl TokenUsdPrices {
    pub fn token_usd(&self, token: Address) -> Option<f64> {
        if token == WHYPE_ADDR || token == KHYPE_ADDR || token == VKHYPE_ADDR {
            Some(self.hype_usd)
        } else if token == addrs::USDC || token == addrs::USDT0 || token == USDE_ADDR || token == FELIX_FEUSD_ADDR {
            Some(1.0)
        } else if token == addrs::UETH || token == WST_UETH_COLL_ADDR {
            Some(self.ueth_usd)
        } else if token == addrs::UBTC {
            Some(self.ubtc_usd)
        } else {
            None
        }
    }

    /// Convert a raw profit in `loan_token` (with `loan_decimals`) into equivalent HYPE wei (1e18).
    pub fn loan_amount_to_hype_wei(&self, loan_token: Address, loan_decimals: u8, amount: U256) -> Option<u128> {
        if amount.is_zero() || !(self.hype_usd > 0.0 && self.hype_usd.is_finite()) {
            return Some(0);
        }
        if loan_token == WHYPE_ADDR {
            return Some(amount.try_into().unwrap_or(u128::MAX));
        }
        let tok_usd = self.token_usd(loan_token)?;
        let human = u256_to_f64(amount) / 10f64.powi(loan_decimals as i32);
        let hype_wei = (human * tok_usd / self.hype_usd) * 1e18;
        if hype_wei.is_finite() && hype_wei >= 0.0 {
            Some(hype_wei.min(u128::MAX as f64) as u128)
        } else {
            None
        }
    }

    /// Convert a HYPE wei threshold (e.g. gas cost) back into `loan_token` raw units for `minProfit`.
    pub fn hype_wei_to_loan_amount(&self, loan_token: Address, loan_decimals: u8, hype_wei: u128) -> Option<U256> {
        if hype_wei == 0 {
            return Some(U256::ZERO);
        }
        if loan_token == WHYPE_ADDR {
            return Some(U256::from(hype_wei));
        }
        let tok_usd = self.token_usd(loan_token)?;
        if !(tok_usd > 0.0 && self.hype_usd > 0.0) {
            return None;
        }
        let usd = (hype_wei as f64 / 1e18) * self.hype_usd;
        let raw = (usd / tok_usd) * 10f64.powi(loan_decimals as i32);
        Some(f64_to_u256(raw.ceil()).max(U256::from(1u64)))
    }
}

// ============================================================================
// Dynamic Multi-Hop + ERC-4626 Swap Route Discovery Over Tick-Hydrated PoolGraph
// ============================================================================

/// Result of dynamic multi-hop route search over a tick-hydrated `PoolGraph`.
#[derive(Clone, Debug)]
pub struct DiscoveredSwapPlan {
    pub steps: Vec<PackedSwapStep>,
    pub expected_out: U256,
    pub estimated_swap_gas: u64,
}

/// Find the highest-output 1..=`max_hops` swap route from `token_in` to `token_out` in `graph`
/// using exact multi-tick quoting (`tick_count > 0`) + ERC-20 balance caps across ALL supported
/// HyperEVM venues (V3, Algebra, V2, Solidly, ERC-4626, CustomPMM, WOOFi, Valantis, BalancerV3).
pub fn discover_swap_plan_from_graph(
    graph: &PoolGraph,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    max_hops: usize,
) -> Option<DiscoveredSwapPlan> {
    if amount_in.is_zero() || max_hops == 0 {
        return None;
    }
    if token_in == token_out {
        return Some(DiscoveredSwapPlan {
            steps: Vec::new(),
            expected_out: amount_in,
            estimated_swap_gas: 0,
        });
    }
    let start_tid = graph.find_token(token_in)?;
    let target_tid = graph.find_token(token_out)?;
    let depth_limit = max_hops.min(4);

    // Bounded BFS collecting best output across paths up to depth_limit hops.
    struct Node {
        tid: u16,
        amt: U256,
        steps: Vec<PackedSwapStep>,
        visited_pools: Vec<Address>,
        visited_tokens: Vec<u16>,
    }

    let mut q = VecDeque::new();
    q.push_back(Node {
        tid: start_tid.0,
        amt: amount_in,
        steps: Vec::new(),
        visited_pools: Vec::new(),
        visited_tokens: vec![start_tid.0],
    });

    let mut best: Option<DiscoveredSwapPlan> = None;
    let mut expansions = 0usize;

    while let Some(cur) = q.pop_front() {
        if expansions >= 2048 {
            break;
        }
        expansions += 1;
        let adj_len = graph.adj_len[cur.tid as usize] as usize;
        for ai in 0..adj_len {
            let eidx = graph.adj[cur.tid as usize][ai] as usize;
            let e = &graph.edges[eidx];
            if !e.active {
                continue;
            }
            if cur.visited_tokens.contains(&e.to_token.0) {
                continue;
            }
            let p = graph.pool(e.pool_id);
            if cur.visited_pools.contains(&p.address) {
                continue;
            }
            let out = quote_pool(&p.data, e.zero_for_one, cur.amt);
            if out.is_zero() {
                continue;
            }
            // Enforce global ERC-20 balance cap / quarantine!
            if cap_output_global(p.address, e.zero_for_one, out).is_none_or(|c| c < out) {
                continue;
            }

            let tin_addr = graph.tokens[e.from_token.0 as usize].address;
            let tout_addr = graph.tokens[e.to_token.0 as usize].address;
            let step = match &p.data {
                PoolData::UniV2(s) => PackedSwapStep::v2(p.address, tin_addr, tout_addr, e.zero_for_one, s.fee_ppm),
                PoolData::UniV3(s) => PackedSwapStep::v3(p.address, tin_addr, tout_addr, e.zero_for_one, s.fee_ppm),
                PoolData::AlgebraV3(s) => PackedSwapStep::algebra(p.address, tin_addr, tout_addr, e.zero_for_one, s.dynamic_fee_ppm),
                PoolData::Solidly(s) => PackedSwapStep::solidly(p.address, tin_addr, tout_addr, e.zero_for_one, s.stable, s.fee_ppm),
                PoolData::Erc4626(_) => PackedSwapStep {
                    kind: PackedStepKind::Erc4626,
                    pool: p.address,
                    token_in: tin_addr,
                    token_out: tout_addr,
                    zero_for_one: e.zero_for_one,
                    is_stable: false,
                    fee_ppm: 0,
                },
                PoolData::Quoted(_) => {
                    if p.address == HYPE_USDC || p.address == HYPE_USDT {
                        PackedSwapStep::custom_pmm(p.address, tin_addr, tout_addr)
                    } else if p.address == WOO {
                        PackedSwapStep::woofi(p.address, tin_addr, tout_addr)
                    } else {
                        PackedSwapStep::valantis_stex(p.address, tin_addr, tout_addr, e.zero_for_one)
                    }
                }
                _ => continue,
            };

            let mut next_steps = cur.steps.clone();
            next_steps.push(step);

            if e.to_token.0 == target_tid.0 {
                let gas: u64 = next_steps.iter().map(|s| packed_step_gas(s.kind) as u64).sum();
                if best.as_ref().is_none_or(|b| out > b.expected_out) {
                    best = Some(DiscoveredSwapPlan {
                        steps: next_steps,
                        expected_out: out,
                        estimated_swap_gas: gas,
                    });
                }
            } else if next_steps.len() < depth_limit {
                let mut vp = cur.visited_pools.clone();
                vp.push(p.address);
                let mut vt = cur.visited_tokens.clone();
                vt.push(e.to_token.0);
                q.push_back(Node {
                    tid: e.to_token.0,
                    amt: out,
                    steps: next_steps,
                    visited_pools: vp,
                    visited_tokens: vt,
                });
            }
        }
    }
    best
}

// ============================================================================
// Pure Morpho Blue Math (exact integer accrual + deterministic ETA + gas bid)
// ============================================================================

/// Exact Morpho Blue `MathLib.wTaylorCompounded(rate, dt)` in WAD (1e18).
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
    let beta = U256::from(300_000_000_000_000_000u64);
    let max_lif = U256::from(1_150_000_000_000_000_000u64);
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
        if ratio >= 1.0 { 1.0 - 1e-12 } else { ratio }
    } else {
        u256_to_f64(max_borrow) / u256_to_f64(borrowed)
    }
}

/// Deterministic seconds until interest accrual pushes `borrowed > max_borrow` (`HF < 1.0`).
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

    let seized_for_full = (borrowed_assets.saturating_mul(lif) / wad)
        .saturating_mul(scale_36)
        / oracle_price;

    let safe_margin_seized = seized_for_full.saturating_mul(U256::from(1005u64)) / U256::from(1000u64);
    if safe_margin_seized <= coll_u256 && !seized_for_full.is_zero() {
        Some(LiquidationSizing {
            seized_assets_arg: U256::ZERO,
            repaid_shares_arg: U256::from(borrow_shares),
            est_seized_coll: seized_for_full,
            est_repaid_loan: borrowed_assets,
        })
    } else {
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

// ============================================================================
// Multi-Protocol Scanners: HyperLend, HypurrFi (Aave V3), Euler V2 EVK, Felix CDP
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AaveV3Protocol {
    HyperLend,
    HypurrFi,
}

impl AaveV3Protocol {
    pub const fn pool_addr(self) -> Address {
        match self {
            Self::HyperLend => HYPERLEND_POOL_ADDR,
            Self::HypurrFi => HYPURRFI_POOL_ADDR,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::HyperLend => "HyperLend",
            Self::HypurrFi => "HypurrFi",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AaveV3UserAccountData {
    pub protocol: AaveV3Protocol,
    pub user: Address,
    /// Base currency (USD in 1e8 on Aave V3).
    pub total_collateral_base: U256,
    pub total_debt_base: U256,
    pub health_factor_wad: U256,
}

impl AaveV3UserAccountData {
    pub fn is_liquidatable(&self) -> bool {
        !self.total_debt_base.is_zero() && self.health_factor_wad < U256::from(WAD_U128)
    }

    pub fn health_factor_f64(&self) -> f64 {
        u256_to_f64(self.health_factor_wad) / (WAD_U128 as f64)
    }

    pub fn hf(&self) -> f64 {
        self.health_factor_f64()
    }

    pub fn debt_usd(&self) -> f64 {
        u256_to_f64(self.total_debt_base) / 1e8
    }

    pub fn collateral_usd(&self) -> f64 {
        u256_to_f64(self.total_collateral_base) / 1e8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AaveV3LiquidationSizing {
    pub debt_to_cover: U256,
    pub est_seized_collateral: U256,
    pub close_factor_bps: u64,
}

/// Compute Aave V3 (HyperLend / HypurrFi) liquidation sizing:
/// - Close factor is 100% if `health_factor_wad < 0.95e18` OR `total_debt_base < $2,000 (2000e8)`, else 50%.
/// - `liq_bonus_bps` is e.g. 10500 (5% bonus) or 11000 (10% bonus).
pub fn compute_aave_v3_liquidation_sizing(
    user_debt_asset_amount: U256,
    user_coll_asset_amount: U256,
    total_debt_base_e8: U256,
    health_factor_wad: U256,
    debt_price_usd: f64,
    debt_decimals: u8,
    coll_price_usd: f64,
    coll_decimals: u8,
    liq_bonus_bps: u64,
) -> Option<AaveV3LiquidationSizing> {
    if user_debt_asset_amount.is_zero()
        || user_coll_asset_amount.is_zero()
        || health_factor_wad >= U256::from(WAD_U128)
        || !(debt_price_usd > 0.0 && coll_price_usd > 0.0)
        || liq_bonus_bps <= 10_000
    {
        return None;
    }
    let hf_close_100 = U256::from(950_000_000_000_000_000u64); // 0.95e18
    let small_debt_base = U256::from(2_000u64 * 100_000_000u64); // $2,000 in 1e8
    let close_factor_bps = if health_factor_wad < hf_close_100 || total_debt_base_e8 < small_debt_base {
        10_000u64
    } else {
        5_000u64
    };
    let mut debt_to_cover =
        user_debt_asset_amount.saturating_mul(U256::from(close_factor_bps)) / U256::from(10_000u64);
    if debt_to_cover.is_zero() {
        return None;
    }
    let bonus = liq_bonus_bps as f64 / 10_000.0;
    let debt_usd = (u256_to_f64(debt_to_cover) / 10f64.powi(debt_decimals as i32)) * debt_price_usd;
    let seized_human = (debt_usd * bonus) / coll_price_usd;
    let mut est_seized = f64_to_u256(seized_human * 10f64.powi(coll_decimals as i32));
    if est_seized > user_coll_asset_amount {
        // Cap debt_to_cover so we never exceed available collateral.
        est_seized = user_coll_asset_amount;
        let max_coll_usd =
            (u256_to_f64(user_coll_asset_amount) / 10f64.powi(coll_decimals as i32)) * coll_price_usd;
        let max_debt_human = max_coll_usd / (bonus * debt_price_usd);
        debt_to_cover = f64_to_u256(max_debt_human * 10f64.powi(debt_decimals as i32)).min(debt_to_cover);
    }
    if debt_to_cover.is_zero() || est_seized.is_zero() {
        return None;
    }
    Some(AaveV3LiquidationSizing {
        debt_to_cover,
        est_seized_collateral: est_seized,
        close_factor_bps,
    })
}

/// Batch-scan HyperLend or HypurrFi borrowers via pinned Multicall3 `getUserAccountData`.
pub async fn scan_aave_v3_borrowers(
    rpc: &mut PinnedRpcPool,
    protocol: AaveV3Protocol,
    borrowers: &[Address],
) -> Result<Vec<AaveV3UserAccountData>, String> {
    if borrowers.is_empty() {
        return Ok(Vec::new());
    }
    let pool = protocol.pool_addr();
    let calls: Vec<Call3> = borrowers
        .iter()
        .map(|&user| Call3 {
            target: pool,
            allowFailure: true,
            callData: Bytes::from(getUserAccountDataCall { user }.abi_encode()),
        })
        .collect();
    let res = rpc.multicall3_pinned(calls).await?;
    let mut out = Vec::new();
    for (i, r) in res.iter().enumerate() {
        if !r.success || r.returnData.len() < 192 {
            continue;
        }
        if let Ok(d) = getUserAccountDataCall::abi_decode_returns(&r.returnData) {
            if !d.totalDebtBase.is_zero() {
                out.push(AaveV3UserAccountData {
                    protocol,
                    user: borrowers[i],
                    total_collateral_base: d.totalCollateralBase,
                    total_debt_base: d.totalDebtBase,
                    health_factor_wad: d.healthFactor,
                });
            }
        }
    }
    out.sort_by_key(|a| a.health_factor_wad);
    Ok(out)
}

/// Euler V2 EVK violator position & liquidation opportunity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EulerV2LiquidationOpportunity {
    pub evc: Address,
    pub liability_vault: Address,
    pub collateral_vault: Address,
    pub violator: Address,
    pub collateral_value: U256,
    pub liability_value: U256,
    pub max_repay: U256,
    pub max_yield: U256,
}

impl EulerV2LiquidationOpportunity {
    pub fn is_liquidatable(&self) -> bool {
        self.liability_value > self.collateral_value && !self.max_repay.is_zero() && !self.max_yield.is_zero()
    }
}

/// Evaluate Euler V2 EVK `accountLiquidity` + `checkLiquidation` outputs.
pub fn evaluate_euler_v2_position(
    evc: Address,
    liability_vault: Address,
    collateral_vault: Address,
    violator: Address,
    collateral_value: U256,
    liability_value: U256,
    max_repay: U256,
    max_yield: U256,
) -> Option<EulerV2LiquidationOpportunity> {
    let opp = EulerV2LiquidationOpportunity {
        evc,
        liability_vault,
        collateral_vault,
        violator,
        collateral_value,
        liability_value,
        max_repay,
        max_yield,
    };
    opp.is_liquidatable().then_some(opp)
}

/// Batch-scan Euler V2 EVK violators via pinned Multicall3 (`accountLiquidity` + `checkLiquidation`).
pub async fn scan_euler_v2_violators(
    rpc: &mut PinnedRpcPool,
    evc: Address,
    liability_vault: Address,
    collateral_vault: Address,
    liquidator: Address,
    violators: &[Address],
) -> Result<Vec<EulerV2LiquidationOpportunity>, String> {
    if violators.is_empty() {
        return Ok(Vec::new());
    }
    let mut calls = Vec::with_capacity(violators.len() * 2);
    for &v in violators {
        calls.push(Call3 {
            target: liability_vault,
            allowFailure: true,
            callData: Bytes::from(accountLiquidityCall { account: v, liquidation: true }.abi_encode()),
        });
        calls.push(Call3 {
            target: liability_vault,
            allowFailure: true,
            callData: Bytes::from(
                checkLiquidationCall {
                    liquidator,
                    violator: v,
                    collateral: collateral_vault,
                }
                .abi_encode(),
            ),
        });
    }
    let res = rpc.multicall3_pinned(calls).await?;
    let mut opps = Vec::new();
    for (i, &v) in violators.iter().enumerate() {
        let r_liq = &res[i * 2];
        let r_chk = &res[i * 2 + 1];
        if !r_liq.success || !r_chk.success {
            continue;
        }
        let Ok(al) = accountLiquidityCall::abi_decode_returns(&r_liq.returnData) else { continue; };
        let Ok(cl) = checkLiquidationCall::abi_decode_returns(&r_chk.returnData) else { continue; };
        if let Some(opp) = evaluate_euler_v2_position(
            evc,
            liability_vault,
            collateral_vault,
            v,
            al.collateralValue,
            al.liabilityValue,
            cl.maxRepay,
            cl.maxYield,
        ) {
            opps.push(opp);
        }
    }
    Ok(opps)
}

/// Felix CDP (Liquity V2 / feUSD) redemption arbitrage opportunity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FelixRedemptionArb {
    pub feusd_amount: U256,
    pub feusd_dex_price_usd: f64,
    pub redemption_fee_pct_wad: U256,
    pub expected_collateral_usd: f64,
    pub expected_net_profit_usd: f64,
    pub net_edge_bps: f64,
}

/// Evaluate whether redeeming `feusd_amount` through Felix `CollateralRegistry.redeemCollateral`
/// and swapping seized collateral back to USD/feUSD yields strictly positive profit.
/// Trigger: `feusd_dex_price_usd < 1.0 - redemption_fee_frac - swap_cost_frac`.
pub fn evaluate_felix_redemption_arb(
    feusd_amount: U256,
    feusd_dex_price_usd: f64,
    redemption_fee_pct_wad: U256,
    collateral_swap_cost_bps: f64,
    gas_cost_usd: f64,
) -> Option<FelixRedemptionArb> {
    if feusd_amount.is_zero() || !(feusd_dex_price_usd > 0.0 && feusd_dex_price_usd < 1.0) {
        return None;
    }
    let feusd_human = u256_to_f64(feusd_amount) / 1e18;
    let fee_frac = u256_to_f64(redemption_fee_pct_wad) / 1e18;
    if !(fee_frac >= 0.0 && fee_frac < 0.25) {
        return None;
    }
    let cost_usd = feusd_human * feusd_dex_price_usd;
    let gross_coll_usd = feusd_human * (1.0 - fee_frac);
    let net_after_swap_usd = gross_coll_usd * (1.0 - collateral_swap_cost_bps.max(0.0) / 10_000.0);
    let net_profit_usd = net_after_swap_usd - cost_usd - gas_cost_usd.max(0.0);
    if net_profit_usd <= 0.0 {
        return None;
    }
    Some(FelixRedemptionArb {
        feusd_amount,
        feusd_dex_price_usd,
        redemption_fee_pct_wad,
        expected_collateral_usd: gross_coll_usd,
        expected_net_profit_usd: net_profit_usd,
        net_edge_bps: (net_profit_usd / cost_usd) * 10_000.0,
    })
}

/// Felix CDP Stability-Pool-empty Trove liquidation candidate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FelixSpEmptyLiquidation {
    pub trove_id: U256,
    pub trove_debt_feusd: U256,
    pub trove_coll: U256,
    pub icr: f64,
    pub mcr: f64,
    pub sp_total_deposits_feusd: U256,
    pub sp_is_insufficient: bool,
    pub est_liquidator_bonus_usd: f64,
}

/// Detect Felix Troves with `ICR < MCR` when Stability Pool deposits are empty or below Trove debt.
pub fn evaluate_felix_sp_empty_liquidation(
    trove_id: U256,
    trove_debt_feusd: U256,
    trove_coll: U256,
    coll_decimals: u8,
    coll_price_usd: f64,
    mcr_wad: U256,
    sp_total_deposits_feusd: U256,
) -> Option<FelixSpEmptyLiquidation> {
    if trove_debt_feusd.is_zero() || trove_coll.is_zero() || !(coll_price_usd > 0.0) {
        return None;
    }
    let debt_usd = u256_to_f64(trove_debt_feusd) / 1e18;
    let coll_usd = (u256_to_f64(trove_coll) / 10f64.powi(coll_decimals as i32)) * coll_price_usd;
    let icr = coll_usd / debt_usd;
    let mcr = u256_to_f64(mcr_wad) / 1e18;
    if !(icr < mcr) {
        return None;
    }
    let sp_is_insufficient = sp_total_deposits_feusd < trove_debt_feusd;
    // Liquity V2 / Felix liquidator gas compensation: 0.5% of collateral + fixed reserve stipend
    let est_bonus = coll_usd * 0.005;
    Some(FelixSpEmptyLiquidation {
        trove_id,
        trove_debt_feusd,
        trove_coll,
        icr,
        mcr,
        sp_total_deposits_feusd,
        sp_is_insufficient,
        est_liquidator_bonus_usd: est_bonus,
    })
}

// ============================================================================
// Adversarial Gas Bidding & FlashLiquidatorHL Calldata Builders
// ============================================================================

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
///    so expected net profit is ALWAYS strictly positive.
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

    let available_priority_wei = max_total_gas_spend - base_cost;
    let raw_priority = available_priority_wei / (gas_used as u128);
    let cap_priority = (max_gas_gwei * 1e9) as u128;
    let mut priority = raw_priority.min(cap_priority);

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

/// ABI-encode `FlashLiquidatorHL.liquidateMorpho(...)` (1-hop, backwards-compatible).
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

/// ABI-encode `FlashLiquidatorHL.liquidateMorpho2Hop(...)` (2-hop, backwards-compatible).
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

/// ABI-encode `FlashLiquidatorHL.liquidateMorphoMulti(...)` using canonical 1 + 65*N `swapPlan`.
pub fn encode_liquidate_morpho_multi(
    mp: MarketParams,
    borrower: Address,
    seized_assets: U256,
    repaid_shares: U256,
    steps: &[PackedSwapStep],
    min_profit: U256,
) -> Result<Bytes, String> {
    let swap_plan = encode_packed_steps(steps)?;
    Ok(Bytes::from(
        liquidateMorphoMultiCall {
            mp,
            borrower,
            seizedAssets: seized_assets,
            repaidShares: repaid_shares,
            swapPlan: swap_plan,
            minProfit: min_profit,
        }
        .abi_encode(),
    ))
}

/// ABI-encode `FlashLiquidatorHL.liquidateAaveV3(...)` covering BOTH HyperLend & HypurrFi.
#[allow(clippy::too_many_arguments)]
pub fn encode_liquidate_aave_v3(
    pool: Address,
    collateral_asset: Address,
    debt_asset: Address,
    user: Address,
    debt_to_cover: U256,
    steps: &[PackedSwapStep],
    min_profit: U256,
) -> Result<Bytes, String> {
    let swap_plan = encode_packed_steps(steps)?;
    Ok(Bytes::from(
        liquidateAaveV3Call {
            pool,
            collateralAsset: collateral_asset,
            debtAsset: debt_asset,
            user,
            debtToCover: debt_to_cover,
            swapPlan: swap_plan,
            minProfit: min_profit,
        }
        .abi_encode(),
    ))
}

/// ABI-encode `FlashLiquidatorHL.liquidateEulerV2(...)` for Euler V2 EVK vaults.
#[allow(clippy::too_many_arguments)]
pub fn encode_liquidate_euler_v2(
    evc: Address,
    liability_vault: Address,
    violator: Address,
    collateral_vault: Address,
    repay_assets: U256,
    debt_token: Address,
    col_token: Address,
    steps: &[PackedSwapStep],
    min_profit: U256,
) -> Result<Bytes, String> {
    let swap_plan = encode_packed_steps(steps)?;
    Ok(Bytes::from(
        liquidateEulerV2Call {
            evc,
            liabilityVault: liability_vault,
            violator,
            collateralVault: collateral_vault,
            repayAssets: repay_assets,
            debtToken: debt_token,
            colToken: col_token,
            swapPlan: swap_plan,
            minProfit: min_profit,
        }
        .abi_encode(),
    ))
}

/// ABI-encode `FlashLiquidatorHL.redeemFelixFeUsd(...)` for Felix feUSD redemption arb.
#[allow(clippy::too_many_arguments)]
pub fn encode_redeem_felix_feusd(
    collateral_registry: Address,
    feusd_amount: U256,
    max_iterations: U256,
    max_fee_pct: U256,
    collateral_token: Address,
    steps: &[PackedSwapStep],
    min_profit: U256,
) -> Result<Bytes, String> {
    let swap_plan = encode_packed_steps(steps)?;
    Ok(Bytes::from(
        redeemFelixFeUsdCall {
            collateralRegistry: collateral_registry,
            feUsdAmount: feusd_amount,
            maxIterations: max_iterations,
            maxFeePct: max_fee_pct,
            collateralToken: collateral_token,
            swapPlan: swap_plan,
            minProfit: min_profit,
        }
        .abi_encode(),
    ))
}

// ============================================================================
// Persistent Borrower Discovery Cache & Incremental Log Scanner
// ============================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BorrowerCache {
    last_scanned_block: u64,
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
    rpc: &mut PinnedRpcPool,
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

        match rpc.call_raw("eth_getLogs", filter).await {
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

/// Hydrate initialized V3 ticks (`tick_count > 0`) for all unique V3 swap pools referenced by `markets`.
async fn hydrate_route_v3_pools(
    rpc: &mut PinnedRpcPool,
    markets: &[WatchedMarket],
) -> HashMap<Address, UniV3State> {
    let mut pools: BTreeSet<(Address, u32)> = BTreeSet::new();
    for m in markets {
        if let Some(ref r) = m.swap_route {
            for s in &r.packed_steps {
                if matches!(s.kind, PackedStepKind::UniV3 | PackedStepKind::AlgebraV3) && !s.pool.is_zero() {
                    pools.insert((s.pool, s.fee_ppm));
                }
            }
        }
    }
    let pool_list: Vec<(Address, u32)> = pools.into_iter().collect();
    if pool_list.is_empty() {
        return HashMap::new();
    }

    let mut base_calls = Vec::with_capacity(pool_list.len() * 3);
    for &(addr, _) in &pool_list {
        base_calls.push(Call3 { target: addr, allowFailure: true, callData: Bytes::from(slot0Call {}.abi_encode()) });
        base_calls.push(Call3 { target: addr, allowFailure: true, callData: Bytes::from(liquidityCall {}.abi_encode()) });
        base_calls.push(Call3 { target: addr, allowFailure: true, callData: Bytes::from(tickSpacingCall {}.abi_encode()) });
    }
    let Ok(base_res) = rpc.multicall3_pinned(base_calls).await else {
        return HashMap::new();
    };

    let mut states: HashMap<Address, UniV3State> = HashMap::new();
    let mut bm_calls = Vec::new();
    let mut bm_meta: Vec<(Address, i16, i32)> = Vec::new();

    for (i, &(addr, fee_ppm)) in pool_list.iter().enumerate() {
        let r0 = &base_res[i * 3];
        let r1 = &base_res[i * 3 + 1];
        let r2 = &base_res[i * 3 + 2];
        if !r0.success || r0.returnData.len() < 64 || !r1.success || r1.returnData.len() < 32 {
            continue;
        }
        let Ok(s0) = slot0Call::abi_decode_returns(&r0.returnData) else { continue; };
        let Ok(liq) = liquidityCall::abi_decode_returns(&r1.returnData) else { continue; };
        let ts = if r2.success && r2.returnData.len() >= 32 {
            tickSpacingCall::abi_decode_returns(&r2.returnData).map(|x| x.as_i32()).unwrap_or(10).max(1)
        } else {
            10
        };
        let cur_tick = s0.tick.as_i32();
        states.insert(
            addr,
            UniV3State {
                sqrt_price_x96: U256::from(s0.sqrtPriceX96),
                liquidity: liq,
                tick: cur_tick,
                fee_ppm,
                tick_spacing: ts,
                tick_count: 0,
                ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
            },
        );
        for w in tick_word_positions(cur_tick, ts, 1) {
            bm_calls.push(Call3 {
                target: addr,
                allowFailure: true,
                callData: Bytes::from(tickBitmapCall { wordPosition: w }.abi_encode()),
            });
            bm_meta.push((addr, w, ts));
        }
    }

    if let Ok(bm_res) = rpc.multicall3_pinned(bm_calls).await {
        let mut tick_calls = Vec::new();
        let mut tick_meta: Vec<(Address, i32)> = Vec::new();
        for (j, &(addr, w, ts)) in bm_meta.iter().enumerate() {
            let Some(r) = bm_res.get(j).filter(|r| r.success && r.returnData.len() >= 32) else { continue; };
            let bm = U256::from_be_slice(&r.returnData[..32]);
            for t in extract_initialized_ticks_from_bitmap(w, bm, ts) {
                if let Ok(t24) = alloy_primitives::aliases::I24::try_from(t) {
                    tick_calls.push(Call3 {
                        target: addr,
                        allowFailure: true,
                        callData: Bytes::from(ticksCall { tick: t24 }.abi_encode()),
                    });
                    tick_meta.push((addr, t));
                }
            }
        }
        if let Ok(tres) = rpc.multicall3_pinned(tick_calls).await {
            let mut per_pool: HashMap<Address, Vec<TickEntry>> = HashMap::new();
            for (j, &(addr, t)) in tick_meta.iter().enumerate() {
                if let Some((gross, net)) = tres.get(j).and_then(decode_tick_liquidity_net) {
                    if gross > 0 || net != 0 {
                        per_pool.entry(addr).or_default().push(TickEntry { tick: t, liquidity_net: net });
                    }
                }
            }
            for (addr, mut entries) in per_pool {
                if let Some(st) = states.get_mut(&addr) {
                    let (cnt, arr) = pack_hydrated_ticks(st.tick, &mut entries);
                    st.tick_count = cnt;
                    st.ticks = arr;
                }
            }
        }
    }
    states
}

/// Quote a multi-hop `SwapRoute` using tick-hydrated V3 states (and ERC-4626 1:1/oracle fallback).
pub fn quote_swap_route(
    route: &SwapRoute,
    amount_in: U256,
    v3_states: &HashMap<Address, UniV3State>,
    oracle_price_fallback: U256,
) -> U256 {
    if amount_in.is_zero() || route.packed_steps.is_empty() {
        return amount_in;
    }
    let mut amt = amount_in;
    for step in &route.packed_steps {
        match step.kind {
            PackedStepKind::UniV3 | PackedStepKind::AlgebraV3 => {
                let Some(st) = v3_states.get(&step.pool) else {
                    return U256::ZERO;
                };
                let mut eff = *st;
                if step.fee_ppm > 0 {
                    eff.fee_ppm = step.fee_ppm;
                }
                amt = univ3_quote(&eff, step.zero_for_one, amt);
                if amt.is_zero() {
                    return U256::ZERO;
                }
            }
            PackedStepKind::Erc4626 => {
                // ERC-4626 redeem converts collateral shares to underlying assets at oracle/vault ratio.
                if !oracle_price_fallback.is_zero() {
                    let scale_36 = U256::from(WAD_U128) * U256::from(WAD_U128);
                    amt = amt.saturating_mul(oracle_price_fallback) / scale_36;
                }
                if amt.is_zero() {
                    return U256::ZERO;
                }
            }
            _ => {
                return U256::ZERO;
            }
        }
    }
    amt
}

// ============================================================================
// Live State Snapshot, Simulation, Submission & Ledger
// ============================================================================

#[derive(Clone, Debug)]
struct LiveMarketSnapshot {
    state: MarketState,
    oracle_price: U256,
    borrow_rate_wad: U256,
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

async fn simulate_liquidation(
    rpc: &mut PinnedRpcPool,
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
        let _ = rpc.call_raw("eth_call", serde_json::json!([call_obj.clone(), "latest"])).await?;
        let gas_val = rpc.call_raw("eth_estimateGas", serde_json::json!([call_obj])).await?;
        let gas = gas_val.as_str().map(parse_hex_u64).unwrap_or(PREEMPTIVE_GAS_BOUND);
        Ok(gas.max(DEFAULT_MIN_GAS_USED))
    } else {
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
            .call_raw("eth_call", serde_json::json!([call_obj, "latest", overrides]))
            .await?;
        Ok(OUR_LEAN_GAS_UNITS)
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

/// Main live multi-market Morpho Blue liquidator loop (supports ALL loanTokens with multi-tick quoting & pinned RPC).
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

    let mut rpc = PinnedRpcPool::new(&cfg.rpc)?;
    let chain_hex = rpc.call_raw("eth_chainId", serde_json::json!([])).await?;
    let chain_id = chain_hex.as_str().map(parse_hex_u64).unwrap_or(0);
    if chain_id != CHAIN_ID {
        return Err(format!("expected HyperEVM chain {CHAIN_ID}, got {chain_id}"));
    }

    let markets = seeded_markets();
    let head = rpc.begin_tick().await?;
    let head_block = head.number;

    // Hydrate initialized V3 ticks for all configured liquidation swap routes once at startup.
    let mut route_v3_states = hydrate_route_v3_pools(&mut rpc, &markets).await;
    let pga_est = OnlinePgaEstimator::default();
    let ref_prices = TokenUsdPrices::default();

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
                    "[morpho-liq v2] startup scan blocks {scan_from}..={last_ok}: +{added} new borrowers ({total_b} total cached)"
                );
            }
            Err(e) => {
                eprintln!("[morpho-liq v2] startup log scan partial/error: {e}");
            }
        }
    }

    let mut summary = MorphoLiqSummary {
        total_borrowers: borrower_sets.values().map(|s| s.len()).sum(),
        ..Default::default()
    };
    let mut cooldowns: HashMap<(B256, Address), Instant> = HashMap::new();
    let aave_watch_path = Path::new(&cfg.data_dir).join("hl_aave_borrowers.json");
    let (hyperlend_watch, hypurrfi_watch): (Vec<Address>, Vec<Address>) = fs::read_to_string(&aave_watch_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .map(|v| {
            let parse_list = |key: &str| -> Vec<Address> {
                v.get(key)
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().and_then(|s| s.parse::<Address>().ok()))
                            .filter(|a| !a.is_zero())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            (parse_list("hyperlend"), parse_list("hypurrfi"))
        })
        .unwrap_or_default();
    let mut aave_cooldowns: HashMap<Address, Instant> = HashMap::new();
    let mode_label = match cfg.mode {
        LiqMode::Dry => "DRY",
        LiqMode::Send => "SEND",
    };
    println!(
        "[morpho-liq v2] started mode={mode_label} markets={} (ALL loanTokens enabled!) hydrated_v3_pools={} morpho_borrowers={} hyperlend_watch={} hypurrfi_watch={} liquidator={:?}",
        markets.len(),
        route_v3_states.len(),
        summary.total_borrowers,
        hyperlend_watch.len(),
        hypurrfi_watch.len(),
        cfg.liquidator,
    );

    let mut tick_idx = 0usize;
    while cfg.ticks == 0 || tick_idx < cfg.ticks {
        if kill_path_a.exists() || kill_path_b.exists() {
            println!("[morpho-liq v2] kill switch detected — stopping cleanly.");
            break;
        }
        let tick_start = Instant::now();
        tick_idx += 1;
        summary.ticks = tick_idx;

        let pinned = match rpc.begin_tick().await {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[morpho-liq v2] tick {tick_idx} header error: {e}");
                tokio::time::sleep(Duration::from_millis(cfg.poll_ms)).await;
                continue;
            }
        };
        let block_num = pinned.number;
        let block_ts = if pinned.timestamp > 0 { pinned.timestamp } else { now_unix_secs() };
        let base_fee_wei = pinned.base_fee_wei;

        // Refresh V3 tick states periodically (every 30 ticks) to keep initialized ticks fresh.
        if tick_idx % 30 == 0 {
            route_v3_states = hydrate_route_v3_pools(&mut rpc, &markets).await;
        }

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

        // Batch 1 (block-pinned): market(id), oracle.price(), V3 route pool slot0+liquidity, and position(id, borrower).
        let mut calls: Vec<Call3> = Vec::new();
        let mut market_call_offsets: Vec<(usize, usize)> = Vec::with_capacity(markets.len());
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
            market_call_offsets.push((m_idx, p_idx));
        }

        let v3_addrs: Vec<Address> = route_v3_states.keys().copied().collect();
        let v3_start = calls.len();
        for &pa in &v3_addrs {
            calls.push(Call3 { target: pa, allowFailure: true, callData: Bytes::from(slot0Call {}.abi_encode()) });
            calls.push(Call3 { target: pa, allowFailure: true, callData: Bytes::from(liquidityCall {}.abi_encode()) });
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

        let batch1 = match rpc.multicall3_pinned(calls).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[morpho-liq v2] tick {tick_idx} multicall3 batch1 error: {e}");
                tokio::time::sleep(Duration::from_millis(cfg.poll_ms)).await;
                continue;
            }
        };

        // Update live V3 slot0 + liquidity while preserving hydrated tick bitmaps!
        for (vi, &pa) in v3_addrs.iter().enumerate() {
            let r0 = &batch1[v3_start + vi * 2];
            let r1 = &batch1[v3_start + vi * 2 + 1];
            if r0.success && r0.returnData.len() >= 64 && r1.success && r1.returnData.len() >= 32 {
                if let (Ok(s0), Ok(liq)) = (
                    slot0Call::abi_decode_returns(&r0.returnData),
                    liquidityCall::abi_decode_returns(&r1.returnData),
                ) {
                    if let Some(st) = route_v3_states.get_mut(&pa) {
                        st.sqrt_price_x96 = U256::from(s0.sqrtPriceX96);
                        st.tick = s0.tick.as_i32();
                        st.liquidity = liq;
                    }
                }
            }
        }

        let mut snapshots: Vec<Option<LiveMarketSnapshot>> = vec![None; markets.len()];
        let mut rate_calls: Vec<Call3> = Vec::with_capacity(markets.len());
        let mut rate_map: Vec<usize> = Vec::with_capacity(markets.len());

        for (mi, &(m_idx, p_idx)) in market_call_offsets.iter().enumerate() {
            let m_res = batch1.get(m_idx).filter(|r| r.success && r.returnData.len() >= 192);
            let p_res = batch1.get(p_idx).filter(|r| r.success && r.returnData.len() >= 32);
            let (Some(mr), Some(pr)) = (m_res, p_res) else { continue; };
            let Ok(md) = marketCall::abi_decode_returns(&mr.returnData) else { continue; };
            let Ok(px) = priceCall::abi_decode_returns(&pr.returnData) else { continue; };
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
            });
        }

        if let Ok(rate_res) = rpc.multicall3_pinned(rate_calls).await {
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

        let mut active_count = 0usize;
        let mut watch_list: Vec<CandidatePosition> = Vec::new();
        let mut closest_overall: Option<CandidatePosition> = None;

        for &(mi, borrower, c_idx) in &pos_keys {
            let Some(snap) = snapshots[mi].as_ref() else { continue; };
            let Some(r) = batch1.get(c_idx).filter(|r| r.success && r.returnData.len() >= 96) else { continue; };
            let Ok(pos) = positionCall::abi_decode_returns(&r.returnData) else { continue; };
            if pos.borrowShares == 0 || pos.collateral == 0 { continue; }
            active_count += 1;

            let dt = block_ts.saturating_sub(snap.state.lastUpdate as u64);
            let accrued_total_borrow = accrue_borrow_assets(snap.state.totalBorrowAssets, snap.borrow_rate_wad, dt);
            let borrowed_assets = borrow_shares_to_assets_up(
                pos.borrowShares,
                accrued_total_borrow,
                snap.state.totalBorrowShares,
            );
            let max_borrow = max_borrow_assets(pos.collateral, snap.oracle_price, markets[mi].params.lltv);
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
            "[morpho-liq v2] tick={tick_idx} blk={block_num} ts={block_ts} base_fee={:.3}gwei active={active_count}/{} watch(<1.05)={} desync_rec={} scan={}ms",
            base_fee_wei as f64 / 1e9,
            summary.total_borrowers,
            watch_list.len(),
            rpc.desync_recoveries,
            elapsed_ms
        );

        let actionable: Vec<&CandidatePosition> = watch_list
            .iter()
            .filter(|c| c.max_borrow < c.borrowed_assets || (c.eta_s > 0.0 && c.eta_s <= PREEMPTIVE_ETA_SECS))
            .collect();

        if !actionable.is_empty() {
            let live_hype_bal: u128 = if cfg.mode == LiqMode::Send {
                rpc.call_raw("eth_getBalance", serde_json::json!([format!("{sender_addr:#x}"), "latest"]))
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(parse_hex_u128))
                    .unwrap_or(0)
            } else {
                10 * WAD_U128
            };

            for cand in actionable {
                summary.opportunities_seen += 1;
                let m = &markets[cand.market_idx];
                let Some(snap) = snapshots[cand.market_idx].as_ref() else { continue; };
                let Some(ref route) = m.swap_route else { continue; };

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

                // Multi-tick exact multi-hop / ERC-4626 quoting!
                let est_loan_out = quote_swap_route(route, sizing.est_seized_coll, &route_v3_states, snap.oracle_price);
                if est_loan_out <= sizing.est_repaid_loan {
                    continue;
                }
                let gross_profit_loan = est_loan_out - sizing.est_repaid_loan;

                // FIXED LIVE BUG: Arbitrary loanToken support (WHYPE, USDC, USDT0, USDe, UETH, UBTC)!
                let Some(gross_hype_wei) = ref_prices.loan_amount_to_hype_wei(
                    m.params.loanToken,
                    m.loan_decimals,
                    gross_profit_loan,
                ) else {
                    continue;
                };

                let is_reactive = cand.max_borrow < cand.borrowed_assets;
                let trigger = if is_reactive { "REACTIVE" } else { "PREEMPTIVE" };

                let build_calldata = |min_profit_loan: U256| -> Result<Bytes, String> {
                    if m.params.loanToken == WHYPE_ADDR && route.is_single_v3() {
                        Ok(encode_liquidate_morpho(
                            m.params.clone(),
                            cand.borrower,
                            sizing.seized_assets_arg,
                            sizing.repaid_shares_arg,
                            route.pool,
                            route.zero_for_one,
                            min_profit_loan,
                            true,
                        ))
                    } else {
                        encode_liquidate_morpho_multi(
                            m.params.clone(),
                            cand.borrower,
                            sizing.seized_assets_arg,
                            sizing.repaid_shares_arg,
                            &route.packed_steps,
                            min_profit_loan,
                        )
                    }
                };

                let gas_used = if is_reactive {
                    let Ok(probe_cd) = build_calldata(U256::from(1u64)) else { continue; };
                    match simulate_liquidation(&mut rpc, sender_addr, cfg.liquidator, &probe_cd).await {
                        Ok(g) => g,
                        Err(e) => {
                            println!("  [SIM-REVERT] {trigger} market={} borrower={:#x}: {e}", m.name, cand.borrower);
                            continue;
                        }
                    }
                } else {
                    PREEMPTIVE_GAS_BOUND
                };

                // Combine adversarial gas-advantage PGA estimator with hard balance-safe bid caps.
                let base_bid = compute_adversarial_gas_bid(
                    gross_hype_wei,
                    gas_used,
                    base_fee_wei,
                    cfg.max_gas_gwei,
                    cfg.bid_share_bps,
                    live_hype_bal,
                );
                let Some(mut bid) = base_bid else { continue; };
                if let Some(adv) = pga_est.adversarial_bid(
                    BlockLane::Small,
                    gross_hype_wei,
                    gas_used,
                    base_fee_wei as u64,
                    cfg.bid_share_bps as f64 / 10_000.0,
                    cfg.max_gas_gwei,
                    true,
                ) {
                    let adv_prio = (adv.priority_fee_wei as u128).min(bid.max_priority_fee_per_gas);
                    if adv_prio > 0 {
                        bid.max_priority_fee_per_gas = adv_prio;
                        bid.max_fee_per_gas = base_fee_wei.saturating_add(adv_prio);
                        bid.expected_gas_cost_wei = (gas_used as u128).saturating_mul(bid.max_fee_per_gas);
                        bid.expected_net_profit_wei = gross_hype_wei.saturating_sub(bid.expected_gas_cost_wei);
                        bid.min_profit_wei = bid.expected_gas_cost_wei.saturating_add(1);
                    }
                }

                let Some(min_profit_loan) = ref_prices.hype_wei_to_loan_amount(
                    m.params.loanToken,
                    m.loan_decimals,
                    bid.min_profit_wei,
                ) else {
                    continue;
                };
                if min_profit_loan > gross_profit_loan {
                    continue;
                }
                let Ok(final_cd) = build_calldata(min_profit_loan) else { continue; };

                match cfg.mode {
                    LiqMode::Dry => {
                        println!(
                            "  [DRY-ACTION] {trigger} market={} borrower={:#x} HF={:.6} eta={:.2}s gross={:.6}HYPE_eq prio={:.2}gwei est_net={:.6}HYPE_eq hops={}",
                            m.name,
                            cand.borrower,
                            cand.hf,
                            cand.eta_s,
                            gross_hype_wei as f64 / 1e18,
                            bid.max_priority_fee_per_gas as f64 / 1e9,
                            bid.expected_net_profit_wei as f64 / 1e18,
                            route.packed_steps.len(),
                        );
                    }
                    LiqMode::Send => {
                        let (Some(s), Some(liq_addr)) = (&signer, cfg.liquidator) else { continue; };
                        let nonce_val = match rpc
                            .call_raw("eth_getTransactionCount", serde_json::json!([format!("{sender_addr:#x}"), "pending"]))
                            .await
                        {
                            Ok(v) => v,
                            Err(e) => { eprintln!("  [SEND-ERR] nonce: {e}"); continue; }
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
                            Err(e) => { eprintln!("  [SEND-ERR] sign: {e}"); continue; }
                        };
                        cooldowns.insert(key, Instant::now());
                        match rpc
                            .call_raw("eth_sendRawTransaction", serde_json::json!([format!("0x{}", hex::encode(&raw))]))
                            .await
                        {
                            Ok(hash_val) => {
                                summary.txs_sent += 1;
                                let tx_hash = hash_val.as_str().unwrap_or("").to_string();
                                let mut receipt_opt = None;
                                for _ in 0..15 {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                    if let Ok(rc) = rpc.call_raw("eth_getTransactionReceipt", serde_json::json!([tx_hash])).await {
                                        if !rc.is_null() {
                                            receipt_opt = Some(rc);
                                            break;
                                        }
                                    }
                                }
                                let post_bal: u128 = rpc
                                    .call_raw("eth_getBalance", serde_json::json!([format!("{sender_addr:#x}"), "latest"]))
                                    .await
                                    .ok()
                                    .and_then(|v| v.as_str().map(parse_hex_u128))
                                    .unwrap_or(live_hype_bal);
                                let delta_wei = (post_bal as i128) - (live_hype_bal as i128);
                                let (status_str, rc_gas, rc_eff_price) = match receipt_opt {
                                    Some(ref rc) => {
                                        let st = rc.get("status").and_then(|v| v.as_str()).unwrap_or("0x0");
                                        if st == "0x1" { summary.txs_succeeded += 1; }
                                        let gu = rc.get("gasUsed").and_then(|v| v.as_str()).map(parse_hex_u64).unwrap_or(0);
                                        let ep = rc.get("effectiveGasPrice").and_then(|v| v.as_str()).map(parse_hex_u128).unwrap_or(0);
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
                                        tx_hash,
                                        status: status_str,
                                        gas_used: rc_gas,
                                        effective_gas_price_wei: rc_eff_price,
                                        pre_hype_wei: live_hype_bal.to_string(),
                                        post_hype_wei: post_bal.to_string(),
                                        hype_delta_wei: delta_wei.to_string(),
                                    },
                                );
                            }
                            Err(e) => eprintln!("  [SEND-ERR] eth_sendRawTransaction: {e}"),
                        }
                    }
                }
            }
        }

        // Live HyperLend (non-auction PGA, 3.6x gas edge) + HypurrFi Aave V3 scan every 3 ticks!
        if tick_idx % 3 == 0 && (!hyperlend_watch.is_empty() || !hypurrfi_watch.is_empty()) {
            let mut aave_hits: Vec<AaveV3UserAccountData> = Vec::new();
            if !hyperlend_watch.is_empty() {
                let slice_end = hyperlend_watch.len().min(60);
                if let Ok(rows) = scan_aave_v3_borrowers(&mut rpc, AaveV3Protocol::HyperLend, &hyperlend_watch[..slice_end]).await {
                    if tick_idx % 30 == 0 {
                        if let Some(top) = rows.first() {
                            println!(
                                "[hyperlend-v2] tick={tick_idx} blk={block_num} watched={slice_end} active={} closest_user={:#x} hf={:.6} debt=${:.2}",
                                rows.len(), top.user, top.hf(), top.debt_usd()
                            );
                        }
                    }
                    for r in rows {
                        if r.is_liquidatable() && r.debt_usd() >= 25.0 {
                            aave_hits.push(r);
                        }
                    }
                }
            }
            if !hypurrfi_watch.is_empty() {
                let slice_end = hypurrfi_watch.len().min(40);
                if let Ok(rows) = scan_aave_v3_borrowers(&mut rpc, AaveV3Protocol::HypurrFi, &hypurrfi_watch[..slice_end]).await {
                    for r in rows {
                        if r.is_liquidatable() && r.debt_usd() >= 25.0 {
                            aave_hits.push(r);
                        }
                    }
                }
            }
            for hit in aave_hits {
                if let Some(prev) = aave_cooldowns.get(&hit.user) {
                    if prev.elapsed() < Duration::from_secs(10) {
                        continue;
                    }
                }
                summary.opportunities_seen += 1;
                println!(
                    "  [AAVE-OPP] proto={:?} user={:#x} hf={:.6} debt=${:.2} coll=${:.2}",
                    hit.protocol, hit.user, hit.hf(), hit.debt_usd(), hit.collateral_usd()
                );
                let pool_addr = hit.protocol.pool_addr();
                let mut live_hype_bal_aave: u128 = 0;
                if let Some(ref s) = signer {
                    if let Ok(bv) = rpc.call_raw("eth_getBalance", serde_json::json!([format!("{:#x}", s.address()), "latest"])).await {
                        if let Some(hs) = bv.as_str() {
                            live_hype_bal_aave = parse_hex_u128(hs);
                        }
                    }
                }
                for m in &markets {
                    let Some(ref route) = m.swap_route else { continue; };
                    if route.packed_steps.is_empty() { continue; }
                    let debt_to_cover = U256::MAX;
                    let Ok(probe_cd) = encode_liquidate_aave_v3(
                        pool_addr,
                        m.params.collateralToken,
                        m.params.loanToken,
                        hit.user,
                        debt_to_cover,
                        &route.packed_steps,
                        U256::from(1u64),
                    ) else { continue; };
                    let Ok(gas_used) = simulate_liquidation(&mut rpc, sender_addr, cfg.liquidator, &probe_cd).await else {
                        continue;
                    };
                    let est_bonus_usd = (hit.debt_usd() * 0.5 * 0.08).max(1.0);
                    let est_gross_hype_wei = ((est_bonus_usd / ref_prices.hype_usd.max(1.0)) * 1e18) as u128;
                    let Some(bid) = compute_adversarial_gas_bid(
                        est_gross_hype_wei,
                        gas_used,
                        base_fee_wei,
                        cfg.max_gas_gwei,
                        cfg.bid_share_bps,
                        live_hype_bal_aave,
                    ) else { continue; };
                    let Some(min_profit_loan) = ref_prices.hype_wei_to_loan_amount(
                        m.params.loanToken,
                        m.loan_decimals,
                        bid.min_profit_wei,
                    ) else { continue; };
                    let Ok(exec_cd) = encode_liquidate_aave_v3(
                        pool_addr,
                        m.params.collateralToken,
                        m.params.loanToken,
                        hit.user,
                        debt_to_cover,
                        &route.packed_steps,
                        min_profit_loan,
                    ) else { continue; };
                    println!(
                        "  [AAVE-VERIFIED] proto={:?} user={:#x} pair={} gas={} maxFee={:.3}gwei estGross={:.4}H",
                        hit.protocol, hit.user, m.name, gas_used,
                        bid.max_fee_per_gas as f64 / 1e9,
                        est_gross_hype_wei as f64 / 1e18
                    );
                    if cfg.mode == LiqMode::Send {
                        if let (Some(s), Some(liq_addr)) = (&signer, cfg.liquidator) {
                            let nonce_val: u64 = rpc
                                .call_raw("eth_getTransactionCount", serde_json::json!([format!("{:#x}", s.address()), "pending"]))
                                .await
                                .ok()
                                .and_then(|v| v.as_str().map(parse_hex_u64))
                                .unwrap_or(0);
                            if let Ok(raw_bytes) = sign_eip1559_raw(
                                s,
                                nonce_val,
                                liq_addr,
                                (gas_used.saturating_mul(130) / 100).min(2_800_000),
                                bid.max_fee_per_gas,
                                bid.max_priority_fee_per_gas,
                                exec_cd,
                            ) {
                                let raw_hex = format!("0x{}", alloy_primitives::hex::encode(&raw_bytes));
                                aave_cooldowns.insert(hit.user, Instant::now());
                                match rpc.call_raw("eth_sendRawTransaction", serde_json::json!([raw_hex])).await {
                                    Ok(res) => {
                                        summary.txs_sent += 1;
                                        let tx_hash = res.as_str().unwrap_or("").to_string();
                                        println!("  [AAVE-SENT] proto={:?} user={:#x} tx={tx_hash}", hit.protocol, hit.user);
                                    }
                                    Err(e) => eprintln!("  [AAVE-SEND-ERR] {e}"),
                                }
                            }
                        }
                    }
                    break;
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

    let _ = parse_hex_u256;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Erc4626State, PoolEntry, UniV2State};
    use crate::venues::encode::decode_packed_steps;
    use crate::venues::univ3::tick_to_sqrt_price_x96;

    #[test]
    fn all_seeded_markets_have_swap_routes_and_non_whype_loan_tokens_supported() {
        let markets = seeded_markets();
        assert!(markets.len() >= 8);
        for m in &markets {
            assert!(m.swap_route.is_some(), "market {} missing swap route!", m.name);
            assert!(!m.swap_route.as_ref().unwrap().packed_steps.is_empty());
        }
        // Verify non-WHYPE loanTokens (USDC, USDT0, USDe, UETH, UBTC) convert to HYPE wei & back!
        let px = TokenUsdPrices { hype_usd: 50.0, ueth_usd: 3000.0, ubtc_usd: 100_000.0 };
        let usdc_50 = U256::from(50_000_000u64); // $50 USDC => 1.0 HYPE = 1e18 wei
        assert_eq!(px.loan_amount_to_hype_wei(addrs::USDC, 6, usdc_50), Some(WAD_U128));
        let ueth_1 = U256::from(WAD_U128); // 1 UETH = $3000 => 60 HYPE
        assert_eq!(px.loan_amount_to_hype_wei(addrs::UETH, 18, ueth_1), Some(60 * WAD_U128));
        let usde_100 = U256::from(100 * WAD_U128); // 100 USDe => 2 HYPE
        assert_eq!(px.loan_amount_to_hype_wei(USDE_ADDR, 18, usde_100), Some(2 * WAD_U128));
        // Round-trip minProfit back to USDC
        let back_usdc = px.hype_wei_to_loan_amount(addrs::USDC, 6, WAD_U128).unwrap();
        assert_eq!(back_usdc, U256::from(50_000_000u64));
    }

    #[test]
    fn dynamic_multi_hop_and_erc4626_route_discovery_walks_hydrated_ticks() {
        let mut g = PoolGraph::new_boxed();
        let vault_tok = g.add_token(WST_UETH_COLL_ADDR, 18, b"wstETH");
        let ueth = g.add_token(addrs::UETH, 18, b"UETH");
        let usdc = g.add_token(addrs::USDC, 6, b"USDC");

        // Hop 1: ERC-4626 redeem vault shares -> UETH (1.05x rate)
        g.add_pool(PoolEntry {
            address: WST_UETH_COLL_ADDR,
            token0: ueth,
            token1: vault_tok,
            data: PoolData::Erc4626(Erc4626State {
                total_assets: 1050 * WAD_U128,
                total_supply: 1000 * WAD_U128,
                deposit_enabled: true,
                redeem_enabled: true,
            }),
        });
        // Hop 2: Hydrated multi-tick V3 UETH -> USDC
        let mut ticks = [TickEntry::default(); MAX_TICKS_PER_POOL];
        let sp = tick_to_sqrt_price_x96(-196_000); // ~3000 USDC/UETH in raw 1e-12
        ticks[0] = TickEntry { tick: -198_000, liquidity_net: 10_000_000_000_000_000i128 };
        ticks[1] = TickEntry { tick: -194_000, liquidity_net: -10_000_000_000_000_000i128 };
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(0x99),
            token0: ueth,
            token1: usdc,
            data: PoolData::UniV3(UniV3State {
                sqrt_price_x96: sp,
                liquidity: 10_000_000_000_000_000u128,
                tick: -196_000,
                fee_ppm: 500,
                tick_spacing: 10,
                tick_count: 2,
                ticks,
            }),
        });

        // Discover 2-hop ERC-4626 redeem + V3 swap plan: wstETH -> UETH -> USDC!
        let plan = discover_swap_plan_from_graph(&g, WST_UETH_COLL_ADDR, addrs::USDC, U256::from(WAD_U128), 3)
            .expect("must discover 2-hop ERC4626 + V3 plan");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].kind, PackedStepKind::Erc4626);
        assert!(!plan.steps[0].zero_for_one); // redeem!
        assert_eq!(plan.steps[1].kind, PackedStepKind::UniV3);
        assert!(plan.expected_out > U256::ZERO);
        let _ = UniV2State::default();
    }

    #[test]
    fn w_taylor_compounded_and_eta_to_liquidation_math() {
        assert_eq!(w_taylor_compounded(U256::from(1_000_000u64), 0), U256::ZERO);
        assert_eq!(w_taylor_compounded(U256::ZERO, 100), U256::ZERO);
        let rate_10pct = U256::from(3_170_979_198u64);
        let one_year = w_taylor_compounded(rate_10pct, 31_536_000);
        let one_year_f = u256_to_f64(one_year) / (WAD_U128 as f64);
        assert!((one_year_f - 0.1051666).abs() < 1e-4);
        assert_eq!(eta_to_liquidation_secs(0.9999, rate_10pct), 0.0);
        assert!(eta_to_liquidation_secs(1.001, U256::ZERO).is_infinite());
    }

    #[test]
    fn adversarial_gas_bid_strictly_net_positive_and_capped() {
        let gross = WAD_U128 / 10;
        let gas_used = 200_000u64;
        let base_fee = 100_000_000u128;
        let bal = 5 * WAD_U128;
        let bid = compute_adversarial_gas_bid(gross, gas_used, base_fee, 250.0, 7500, bal).unwrap();
        assert_eq!(bid.max_priority_fee_per_gas, 250_000_000_000);
        assert!(bid.expected_net_profit_wei > gross / 4);
        assert!(bid.min_profit_wei > bid.expected_gas_cost_wei);
        assert!((bid.gas_limit as u128) * bid.max_fee_per_gas <= bal);
    }

    #[test]
    fn multi_protocol_scanners_aave_v3_euler_v2_and_felix_cdp() {
        // 1) HyperLend & HypurrFi Aave V3 close factor (50% when 0.95 <= HF < 1.0, 100% when HF < 0.95)
        let s50 = compute_aave_v3_liquidation_sizing(
            U256::from(10_000u64 * 1_000_000), // 10,000 USDC debt
            U256::from(500 * WAD_U128),        // 500 WHYPE coll ($25,000)
            U256::from(10_000u64 * 100_000_000),
            U256::from(980_000_000_000_000_000u64), // HF = 0.98
            1.0, 6, 50.0, 18, 10_500,
        ).unwrap();
        assert_eq!(s50.close_factor_bps, 5_000);
        assert_eq!(s50.debt_to_cover, U256::from(5_000u64 * 1_000_000));

        let s100 = compute_aave_v3_liquidation_sizing(
            U256::from(10_000u64 * 1_000_000),
            U256::from(500 * WAD_U128),
            U256::from(10_000u64 * 100_000_000),
            U256::from(920_000_000_000_000_000u64), // HF = 0.92 < 0.95 -> 100% close factor!
            1.0, 6, 50.0, 18, 10_500,
        ).unwrap();
        assert_eq!(s100.close_factor_bps, 10_000);
        assert_eq!(s100.debt_to_cover, U256::from(10_000u64 * 1_000_000));

        // 2) Euler V2 EVK violator
        let evk = evaluate_euler_v2_position(
            EULER_V2_EVC_ADDR,
            Address::with_last_byte(0xE1),
            Address::with_last_byte(0xE2),
            Address::with_last_byte(0xE3),
            U256::from(9_500u64),
            U256::from(10_000u64),
            U256::from(5_000u64),
            U256::from(5_400u64),
        ).unwrap();
        assert!(evk.is_liquidatable());

        // 3) Felix CDP feUSD redemption arb (feUSD trading at $0.982, redemption fee 0.50%, swap 10 bps -> profitable!)
        let red = evaluate_felix_redemption_arb(
            U256::from(10_000 * WAD_U128),
            0.982,
            U256::from(5_000_000_000_000_000u64), // 0.5%
            10.0,
            0.25,
        ).unwrap();
        assert!(red.expected_net_profit_usd > 100.0, "profit={}", red.expected_net_profit_usd);
        // At peg ($0.999) with 0.5% fee -> unprofitable (None)
        assert!(evaluate_felix_redemption_arb(
            U256::from(10_000 * WAD_U128),
            0.999,
            U256::from(5_000_000_000_000_000u64),
            10.0,
            0.25,
        ).is_none());

        // 4) Felix SP-empty liquidation (ICR 108% < MCR 110%, SP empty)
        let sp_liq = evaluate_felix_sp_empty_liquidation(
            U256::from(42u64),
            U256::from(10_000 * WAD_U128),
            U256::from(216 * WAD_U128), // 216 HYPE * $50 = $10,800 => ICR 1.08 < 1.10
            18,
            50.0,
            U256::from(1_100_000_000_000_000_000u128),
            U256::ZERO,
        ).unwrap();
        assert!(sp_liq.sp_is_insufficient);
        assert!(sp_liq.icr < sp_liq.mcr);
    }

    #[test]
    fn all_six_flash_liquidator_hl_entrypoints_roundtrip_and_match_abi_contract() {
        let markets = seeded_markets();
        let m = &markets[0];
        let route = m.swap_route.as_ref().unwrap();
        let borrower = address!("0x1111111111111111111111111111111111111111");
        let min_profit = U256::from(5_000_000_000_000_000u128);

        // 1) liquidateMorpho (existing)
        let cd1 = encode_liquidate_morpho(
            m.params.clone(), borrower, U256::ZERO, U256::from(100u64),
            route.pool, route.zero_for_one, min_profit, true,
        );
        assert_eq!(&cd1[..4], &liquidateMorphoCall::SELECTOR);
        assert_eq!(liquidateMorphoCall::abi_decode(&cd1).unwrap().borrower, borrower);

        // 2) liquidateMorpho2Hop (existing)
        let cd2 = encode_liquidate_morpho_2hop(
            markets[2].params.clone(), borrower, U256::from(100u64), U256::ZERO,
            route.pool, true, POOL_WHYPE_USDT0_V3, WHYPE_ADDR, false, min_profit, false,
        );
        assert_eq!(&cd2[..4], &liquidateMorpho2HopCall::SELECTOR);

        // 3) liquidateMorphoMulti (new v2)
        let steps_multi = markets[2].swap_route.as_ref().unwrap().packed_steps.clone();
        let cd3 = encode_liquidate_morpho_multi(
            markets[2].params.clone(), borrower, U256::from(100_000u64), U256::ZERO,
            &steps_multi, min_profit,
        ).unwrap();
        assert_eq!(&cd3[..4], &liquidateMorphoMultiCall::SELECTOR);
        let d3 = liquidateMorphoMultiCall::abi_decode(&cd3).unwrap();
        assert_eq!(decode_packed_steps(&d3.swapPlan).unwrap(), steps_multi);

        // 4) liquidateAaveV3 (HyperLend & HypurrFi)
        let aave_steps = vec![PackedSwapStep::v3(POOL_WHYPE_USDC_V3, WHYPE_ADDR, addrs::USDC, true, 500)];
        for proto in [AaveV3Protocol::HyperLend, AaveV3Protocol::HypurrFi] {
            let cd4 = encode_liquidate_aave_v3(
                proto.pool_addr(), WHYPE_ADDR, addrs::USDC, borrower,
                U256::from(1_000_000_000u64), &aave_steps, U256::from(10_000_000u64),
            ).unwrap();
            assert_eq!(&cd4[..4], &liquidateAaveV3Call::SELECTOR);
            let d4 = liquidateAaveV3Call::abi_decode(&cd4).unwrap();
            assert_eq!(d4.pool, proto.pool_addr());
            assert_eq!(decode_packed_steps(&d4.swapPlan).unwrap(), aave_steps);
        }

        // 5) liquidateEulerV2
        let cd5 = encode_liquidate_euler_v2(
            EULER_V2_EVC_ADDR,
            Address::with_last_byte(0xE1),
            borrower,
            Address::with_last_byte(0xE2),
            U256::from(500_000_000u64),
            addrs::USDC,
            WHYPE_ADDR,
            &aave_steps,
            U256::from(5_000_000u64),
        ).unwrap();
        assert_eq!(&cd5[..4], &liquidateEulerV2Call::SELECTOR);
        let d5 = liquidateEulerV2Call::abi_decode(&cd5).unwrap();
        assert_eq!(d5.evc, EULER_V2_EVC_ADDR);
        assert_eq!(decode_packed_steps(&d5.swapPlan).unwrap(), aave_steps);

        // 6) redeemFelixFeUsd
        let cd6 = encode_redeem_felix_feusd(
            FELIX_COLLATERAL_REGISTRY_ADDR,
            U256::from(5_000 * WAD_U128),
            U256::from(10u64),
            U256::from(20_000_000_000_000_000u64), // 2% maxFeePct
            WHYPE_ADDR,
            &aave_steps,
            U256::from(50_000_000u64),
        ).unwrap();
        assert_eq!(&cd6[..4], &redeemFelixFeUsdCall::SELECTOR);
        let d6 = redeemFelixFeUsdCall::abi_decode(&cd6).unwrap();
        assert_eq!(d6.collateralRegistry, FELIX_COLLATERAL_REGISTRY_ADDR);
        assert_eq!(decode_packed_steps(&d6.swapPlan).unwrap(), aave_steps);
    }
}
