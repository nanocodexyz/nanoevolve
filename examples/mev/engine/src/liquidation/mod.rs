//! Multi-protocol Ethereum liquidation, auction, and Firepit engine + mempool/MEV-Share oracle watcher.
//!
//! Covers 100% of Ethereum permissionless lending & fee-auction verticals:
//! - Morpho Blue (native flash-liquidation, dynamic discovery up to 64 markets / 2048 positions)
//! - Aave V3 Core, SparkLend, Aave V3 Prime/Lido, and Aave V2 (all reserves via `getReservesList()`)
//! - Compound V3 / Comet (7-tranche fractional cascade `[100%, 50%, 25%, 15%, 5%, 2%, 1%]` with wallet gas budget)
//! - Fluid Vaults (tick/branch liquidation & bad-debt absorption)
//! - Curve Llamalend / crvUSD Controllers (soft-liquidation health drift active even in quiet markets)
//! - Euler V2 EVK (reverse-Dutch-auction dynamic discount via EVC)
//! - Sky / MakerDAO Clipper Dutch auctions (Linear / StairstepExponential / Exponential price decay)
//! - Uniswap Protocol Fee Jar / Firepit (4,000 UNI threshold vs TokenJar + uncollected V2/V3/V4 fees)
//! - Chainlink OCR2/OCR1, Chainlink SVR DualAggregator (`version() == 6`), Pyth, and Chronicle backruns
//!
//! All hot-path scanning (`scan_tob`, `scan_oracle_backrun`, `find_best_swap_route`, `apply_block_logs`)
//! is fixed-capacity and zero-allocation.

pub mod aave_v3;
pub mod abi;
pub mod compound_v3;
pub mod euler_v2;
pub mod firepit;
pub mod fluid;
pub mod llamalend;
pub mod morpho;
pub mod oracle;
pub mod sky_clipper;

use crate::graph::PoolGraph;
use crate::limits::addrs;
use crate::state::discovery::{self, ChainRpc};
use crate::strategy::VenueMath;
use crate::types::{FlashSource, SwapStep, TokenId};
use crate::venues::encode::make_step;
use alloy_primitives::{Address, B256, Bytes, U256};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use aave_v3::{
    AAVE_POOL_CONFIGS, AAVE_V2_ORACLE, AAVE_V2_POOL, AAVE_V3_ORACLE, AAVE_V3_POOL, AAVE_V3_PRIME_ORACLE,
    AAVE_V3_PRIME_POOL, AaveLiqPlan, AavePosition, AaveV3PoolConfig, SPARK_ORACLE, SPARK_POOL,
};
pub use abi::FlashKind;
pub use compound_v3::{
    COMET_USDC, COMET_USDS, COMET_USDT, COMET_WBTC, COMET_WETH, COMET_WSTETH, CometCollateralSlot, CometGasBudget,
    CometLiqPlan,
};
pub use euler_v2::{EULER_V2_EVC, EulerV2LiqPlan, EulerV2Position};
pub use firepit::{
    FIREPIT_UNI_THRESHOLD_WAD, FirepitAssetBalance, FirepitMonitor, FirepitValuation, UNISWAP_FIREPIT, UNISWAP_TOKEN_JAR,
};
pub use fluid::{FLUID_LIQUIDITY, FluidLiqPlan, FluidTickBranch, FluidVaultSlot};
pub use llamalend::{LlamalendController, LlamalendLiqPlan, LlamalendPosition};
pub use morpho::{MORPHO_BLUE, MorphoLiqPlan, MorphoMarket, MorphoPosition};
pub use oracle::{MAINNET_SVR_FEEDS, OracleFeed, OracleProtocol, OracleUpdate, OracleWatcher, SvrDualAggregatorEntry};
pub use sky_clipper::{AbacusKind, ClipperLiqPlan, ClipperMarket, ClipperSale, SKY_DAI_JOIN, SKY_VAT};

/// Dynamic Morpho Blue market cap (raised from 16 to 64).
pub const MAX_MORPHO_MARKETS: usize = 64;
/// Heap-backed Morpho Blue borrower capacity (raised from 512 to 2048).
pub const MAX_MORPHO_POSITIONS: usize = 2048;
/// Heap-backed multi-pool Aave (Core, Spark, Prime, V2) borrower capacity.
pub const MAX_AAVE_POSITIONS: usize = 1024;
pub const MAX_COMET_SLOTS: usize = 128;
pub const MAX_FLUID_VAULTS: usize = 64;
pub const MAX_LLAMALEND_CONTROLLERS: usize = 32;
pub const MAX_LLAMALEND_POSITIONS: usize = 512;
pub const MAX_EULER_POSITIONS: usize = 512;
pub const MAX_CLIPPER_MARKETS: usize = 16;
pub const MAX_CLIPPER_SALES: usize = 128;
pub const MAX_LIQ_CANDIDATES: usize = 32;
/// Maximum swap steps per liquidation leg (raised from 2 to 4 for multi-hop exotic collateral routing).
pub const MAX_LIQ_SWAP_STEPS: usize = 4;

/// Which lending / auction / fee-jar protocol generated a liquidation candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LiquidationProtocol {
    MorphoBlue,
    AaveV3,
    Spark,
    AaveV3Prime,
    AaveV2,
    CompoundV3,
    FluidVault,
    Llamalend,
    EulerV2,
    SkyClipper,
    UniswapFirepit,
}

/// Canonical short alias matching cross-worker specification.
pub type LiqProtocol = LiquidationProtocol;

/// Protocol-specific payload for a scored liquidation or Firepit opportunity.
#[derive(Clone, Copy, Debug)]
pub enum LiquidationPayload {
    Morpho {
        market: MorphoMarket,
        borrower: Address,
        seized_assets: U256,
        repaid_shares: U256,
    },
    /// Legacy Aave V3 Core payload (encodes `executeAaveV3Liquidation`).
    AaveV3 {
        flash_source: FlashSource,
        collateral_asset: Address,
        debt_asset: Address,
        borrower: Address,
        debt_to_cover: U256,
    },
    /// Parameterized Aave V3 pool payload for Core, Spark, or Prime/Lido (`executeAaveV3PoolLiquidation`).
    AaveV3Pool {
        pool: Address,
        flash_kind: FlashKind,
        collateral_asset: Address,
        debt_asset: Address,
        user: Address,
        debt_to_cover: U256,
    },
    /// Aave V2 LendingPool payload (`executeAaveV2Liquidation`).
    AaveV2 {
        pool: Address,
        flash_kind: FlashKind,
        collateral_asset: Address,
        debt_asset: Address,
        user: Address,
        debt_to_cover: U256,
    },
    CompoundV3 {
        flash_source: FlashSource,
        comet: Address,
        collateral_asset: Address,
        base_asset: Address,
        absorb_borrower: Option<Address>,
        base_amount: U256,
        min_collateral_amount: U256,
    },
    FluidVault {
        vault: Address,
        debt_amt: U256,
        debt_per_col_min: U256,
        debt_token: Address,
        col_token: Address,
        absorb: bool,
        flash_kind: FlashKind,
    },
    Llamalend {
        controller: Address,
        user: Address,
        min_x: U256,
        debt_token: Address,
        col_token: Address,
        debt_amt: U256,
        flash_kind: FlashKind,
    },
    EulerV2 {
        evc: Address,
        liability_vault: Address,
        violator: Address,
        collateral_vault: Address,
        max_repay_shares: U256,
        min_yield_balance: U256,
        debt_token: Address,
        col_token: Address,
        debt_amt: U256,
        flash_kind: FlashKind,
    },
    SkyClipper {
        clipper: Address,
        auction_id: U256,
        amt: U256,
        max_price: U256,
        gem_join: Address,
        dai_join: Address,
        col_token: Address,
        debt_token: Address,
        debt_amt: U256,
        flash_kind: FlashKind,
    },
    UniswapFirepit {
        firepit: Address,
        token_jar: Address,
        uni_token: Address,
        uni_threshold: U256,
        release_assets: [Address; firepit::MAX_FIREPIT_ASSETS],
        release_count: usize,
        flash_kind: FlashKind,
    },
}

/// A fully routed and priced liquidation candidate ready for `FlashLiquidator` execution.
#[derive(Clone, Copy, Debug)]
pub struct LiquidationCandidate {
    pub protocol: LiquidationProtocol,
    pub primary_pool: Address,
    pub collateral_token: Address,
    pub debt_token: Address,
    pub estimated_gross_weth: u128,
    pub estimated_gas: u64,
    pub swap_steps: [SwapStep; MAX_LIQ_SWAP_STEPS],
    pub swap_len: usize,
    pub profit_steps: [SwapStep; MAX_LIQ_SWAP_STEPS],
    pub profit_len: usize,
    pub payload: LiquidationPayload,
    pub triggered_by_oracle: Option<B256>,
}

impl LiquidationCandidate {
    /// Converts a bps bid into an exact WETH wei `coinbaseBid` for the 7 V2 FlashLiquidator entrypoints,
    /// guaranteeing `estimated_gross_weth - coinbase_bid >= min_profit`.
    #[inline]
    fn coinbase_bid_wei(&self, min_profit: U256, bid_bps: u16) -> U256 {
        let min_p = min_profit.saturating_to::<u128>();
        let surplus = self.estimated_gross_weth.saturating_sub(min_p);
        let bps = bid_bps.min(10_000) as u128;
        U256::from(surplus.saturating_mul(bps) / 10_000)
    }

    /// Encodes final `FlashLiquidator` calldata for the chosen `bid_bps` and `min_profit`.
    pub fn encode_calldata(&self, min_profit: U256, bid_bps: u16) -> Bytes {
        let swap = &self.swap_steps[..self.swap_len];
        let profit = &self.profit_steps[..self.profit_len];
        let cb_wei = self.coinbase_bid_wei(min_profit, bid_bps);
        match self.payload {
            LiquidationPayload::Morpho { market, borrower, seized_assets, repaid_shares } => {
                let (s_amt, r_sh) = if !repaid_shares.is_zero() { (U256::ZERO, repaid_shares) } else { (seized_assets, U256::ZERO) };
                morpho::encode_execute_morpho_liquidation(&market, borrower, s_amt, r_sh, min_profit, bid_bps, swap, profit)
            }
            LiquidationPayload::AaveV3 { flash_source, collateral_asset, debt_asset, borrower, debt_to_cover } => aave_v3::encode_execute_aave_v3_liquidation(
                flash_source,
                collateral_asset,
                debt_asset,
                borrower,
                debt_to_cover,
                min_profit,
                bid_bps,
                swap,
                profit,
            ),
            LiquidationPayload::AaveV3Pool { pool, flash_kind, collateral_asset, debt_asset, user, debt_to_cover } => {
                aave_v3::encode_execute_aave_v3_pool_liquidation(
                    pool,
                    collateral_asset,
                    debt_asset,
                    user,
                    debt_to_cover,
                    flash_kind,
                    swap,
                    profit,
                    min_profit,
                    cb_wei,
                )
            }
            LiquidationPayload::AaveV2 { pool, flash_kind, collateral_asset, debt_asset, user, debt_to_cover } => {
                aave_v3::encode_execute_aave_v2_liquidation(
                    pool,
                    collateral_asset,
                    debt_asset,
                    user,
                    debt_to_cover,
                    flash_kind,
                    swap,
                    profit,
                    min_profit,
                    cb_wei,
                )
            }
            LiquidationPayload::CompoundV3 { flash_source, comet, collateral_asset, base_asset, absorb_borrower, base_amount, min_collateral_amount } => {
                let mut accs = [Address::ZERO; 1];
                let slice: &[Address] = if let Some(b) = absorb_borrower {
                    accs[0] = b;
                    &accs[..1]
                } else {
                    &[]
                };
                compound_v3::encode_execute_comet_liquidation(
                    flash_source,
                    comet,
                    collateral_asset,
                    base_asset,
                    slice,
                    base_amount,
                    min_collateral_amount,
                    min_profit,
                    bid_bps,
                    swap,
                    profit,
                )
            }
            LiquidationPayload::FluidVault { vault, debt_amt, debt_per_col_min, debt_token, col_token, absorb, flash_kind } => {
                fluid::encode_execute_fluid_liquidation(
                    vault,
                    debt_amt,
                    debt_per_col_min,
                    debt_token,
                    col_token,
                    absorb,
                    flash_kind,
                    swap,
                    profit,
                    min_profit,
                    cb_wei,
                )
            }
            LiquidationPayload::Llamalend { controller, user, min_x, debt_token, col_token, debt_amt, flash_kind } => {
                llamalend::encode_execute_llamalend_liquidation(
                    controller,
                    user,
                    min_x,
                    debt_token,
                    col_token,
                    debt_amt,
                    flash_kind,
                    swap,
                    profit,
                    min_profit,
                    cb_wei,
                )
            }
            LiquidationPayload::EulerV2 {
                evc,
                liability_vault,
                violator,
                collateral_vault,
                max_repay_shares,
                min_yield_balance,
                debt_token,
                col_token,
                debt_amt,
                flash_kind,
            } => euler_v2::encode_execute_euler_v2_liquidation(
                evc,
                liability_vault,
                violator,
                collateral_vault,
                max_repay_shares,
                min_yield_balance,
                debt_token,
                col_token,
                debt_amt,
                flash_kind,
                swap,
                profit,
                min_profit,
                cb_wei,
            ),
            LiquidationPayload::SkyClipper {
                clipper,
                auction_id,
                amt,
                max_price,
                gem_join,
                dai_join,
                col_token,
                debt_token,
                debt_amt,
                flash_kind,
            } => sky_clipper::encode_execute_sky_clipper_liquidation(
                clipper,
                auction_id,
                amt,
                max_price,
                gem_join,
                dai_join,
                col_token,
                debt_token,
                debt_amt,
                flash_kind,
                swap,
                profit,
                min_profit,
                cb_wei,
            ),
            LiquidationPayload::UniswapFirepit {
                firepit,
                token_jar,
                uni_token,
                uni_threshold,
                release_assets,
                release_count,
                flash_kind,
            } => firepit::encode_execute_firepit_release(
                firepit,
                token_jar,
                uni_token,
                uni_threshold,
                &release_assets[..release_count],
                flash_kind,
                swap,
                min_profit,
                cb_wei,
            ),
        }
    }
}

/// Unified multi-protocol liquidation + Firepit scanner and mempool/MEV-Share oracle watcher.
///
/// All large fixed-capacity tables are heap-backed (`Box<[T]>`) to avoid stack overflow while
/// preserving ZERO heap allocations on every hot-path `scan_tob` / `scan_oracle_backrun` call.
pub struct LiquidationEngine {
    pub oracle: OracleWatcher,
    pub firepit: FirepitMonitor,
    /// Optional searcher EOA ETH balance in wei for wallet-gas-budget-aware cascade sizing (0 = unconstrained).
    pub wallet_eth_wei: u128,
    /// Optional block timestamp override for deterministic time-decay evaluation (0 = wall-clock UTC).
    pub current_timestamp: u64,
    morpho_markets: Box<[MorphoMarket]>,
    morpho_market_count: usize,
    morpho_positions: Box<[MorphoPosition]>,
    morpho_pos_count: usize,
    aave_positions: Box<[AavePosition]>,
    aave_pos_count: usize,
    comet_slots: Box<[CometCollateralSlot]>,
    comet_slot_count: usize,
    fluid_vaults: Box<[FluidVaultSlot]>,
    fluid_vault_count: usize,
    llamalend_controllers: Box<[LlamalendController]>,
    llamalend_controller_count: usize,
    llamalend_positions: Box<[LlamalendPosition]>,
    llamalend_pos_count: usize,
    euler_positions: Box<[EulerV2Position]>,
    euler_pos_count: usize,
    clipper_markets: Box<[ClipperMarket]>,
    clipper_market_count: usize,
    clipper_sales: Box<[ClipperSale]>,
    clipper_sale_count: usize,
}

impl Default for LiquidationEngine {
    fn default() -> Self {
        Self::mainnet_default()
    }
}

impl LiquidationEngine {
    pub fn empty() -> Self {
        Self {
            oracle: OracleWatcher::empty(),
            firepit: FirepitMonitor::empty(),
            wallet_eth_wei: 0,
            current_timestamp: 0,
            morpho_markets: vec![MorphoMarket::default(); MAX_MORPHO_MARKETS].into_boxed_slice(),
            morpho_market_count: 0,
            morpho_positions: vec![MorphoPosition::default(); MAX_MORPHO_POSITIONS].into_boxed_slice(),
            morpho_pos_count: 0,
            aave_positions: vec![AavePosition::default(); MAX_AAVE_POSITIONS].into_boxed_slice(),
            aave_pos_count: 0,
            comet_slots: vec![CometCollateralSlot::default(); MAX_COMET_SLOTS].into_boxed_slice(),
            comet_slot_count: 0,
            fluid_vaults: vec![FluidVaultSlot::default(); MAX_FLUID_VAULTS].into_boxed_slice(),
            fluid_vault_count: 0,
            llamalend_controllers: vec![LlamalendController::default(); MAX_LLAMALEND_CONTROLLERS].into_boxed_slice(),
            llamalend_controller_count: 0,
            llamalend_positions: vec![LlamalendPosition::default(); MAX_LLAMALEND_POSITIONS].into_boxed_slice(),
            llamalend_pos_count: 0,
            euler_positions: vec![EulerV2Position::default(); MAX_EULER_POSITIONS].into_boxed_slice(),
            euler_pos_count: 0,
            clipper_markets: vec![ClipperMarket::default(); MAX_CLIPPER_MARKETS].into_boxed_slice(),
            clipper_market_count: 0,
            clipper_sales: vec![ClipperSale::default(); MAX_CLIPPER_SALES].into_boxed_slice(),
            clipper_sale_count: 0,
        }
    }

    /// Creates a production Ethereum mainnet engine pre-seeded with canonical Chainlink/SVR/Pyth feeds,
    /// Morpho Blue markets, Compound V3 slots, Fluid Vaults, Curve Llamalend controllers,
    /// Sky Clipper markets, and Uniswap Firepit fee monitor.
    pub fn mainnet_default() -> Self {
        let mut eng = Self::empty();
        eng.oracle = OracleWatcher::mainnet_default();
        eng.firepit = FirepitMonitor::mainnet_default();
        for m in morpho::mainnet_seed_markets() {
            let _ = eng.add_morpho_market(m);
        }
        for s in compound_v3::mainnet_seed_slots() {
            let _ = eng.add_comet_slot(s);
        }
        for v in fluid::mainnet_seed_vaults() {
            let _ = eng.upsert_fluid_vault(v);
        }
        for c in llamalend::mainnet_seed_controllers() {
            let _ = eng.add_llamalend_controller(c);
        }
        for cm in sky_clipper::mainnet_seed_clippers() {
            let _ = eng.add_clipper_market(cm);
        }
        eng
    }

    /// Updates the searcher EOA ETH balance used by wallet-gas-budget-aware fractional cascade sizing.
    pub fn set_wallet_eth_balance(&mut self, wei: u128) {
        self.wallet_eth_wei = wei;
    }

    /// Sets an explicit block timestamp (seconds) for deterministic Dutch-auction & cool-off evaluation.
    pub fn set_timestamp(&mut self, ts: u64) {
        self.current_timestamp = ts;
    }

    #[inline]
    fn now_ts(&self) -> u64 {
        if self.current_timestamp > 0 {
            self.current_timestamp
        } else {
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
        }
    }

    /// Adds or updates a Morpho Blue market (up to `MAX_MORPHO_MARKETS = 64`).
    /// When full, evicts the lowest-priority (smallest-debt) market if the incoming market ranks higher.
    pub fn add_morpho_market(&mut self, market: MorphoMarket) -> Option<u16> {
        for i in 0..self.morpho_market_count {
            if self.morpho_markets[i].id == market.id {
                self.morpho_markets[i] = market;
                return Some(i as u16);
            }
        }
        if self.morpho_market_count < MAX_MORPHO_MARKETS {
            let idx = self.morpho_market_count;
            self.morpho_markets[idx] = market;
            self.morpho_market_count += 1;
            return Some(idx as u16);
        }
        // Full: evict lowest-priority market if new market has strictly higher priority score.
        let new_score = morpho::market_priority_score(&market);
        let mut worst_idx = usize::MAX;
        let mut worst_score = new_score;
        for i in 0..self.morpho_market_count {
            let sc = morpho::market_priority_score(&self.morpho_markets[i]);
            if sc < worst_score {
                worst_score = sc;
                worst_idx = i;
            }
        }
        if worst_idx < MAX_MORPHO_MARKETS {
            // Deactivate stale positions referencing the evicted market index.
            for p in &mut self.morpho_positions[..self.morpho_pos_count] {
                if p.market_idx as usize == worst_idx {
                    p.active = false;
                }
            }
            self.morpho_markets[worst_idx] = market;
            return Some(worst_idx as u16);
        }
        None
    }

    pub fn upsert_morpho_position(&mut self, pos: MorphoPosition) -> bool {
        for i in 0..self.morpho_pos_count {
            if self.morpho_positions[i].market_idx == pos.market_idx && self.morpho_positions[i].borrower == pos.borrower {
                self.morpho_positions[i] = pos;
                return true;
            }
        }
        if self.morpho_pos_count < MAX_MORPHO_POSITIONS {
            self.morpho_positions[self.morpho_pos_count] = pos;
            self.morpho_pos_count += 1;
            return true;
        }
        let new_hf = self.morpho_position_hf(&pos);
        let mut evict_idx = usize::MAX;
        let mut worst_hf = new_hf;
        for i in 0..self.morpho_pos_count {
            if !self.morpho_positions[i].active {
                evict_idx = i;
                break;
            }
            let hf = self.morpho_position_hf(&self.morpho_positions[i]);
            if hf > worst_hf {
                worst_hf = hf;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_MORPHO_POSITIONS {
            self.morpho_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    fn morpho_position_hf(&self, pos: &MorphoPosition) -> u128 {
        let midx = pos.market_idx as usize;
        if midx >= self.morpho_market_count || pos.borrow_shares == 0 {
            return u128::MAX;
        }
        let m = &self.morpho_markets[midx];
        if m.oracle_price_e36.is_zero() || m.lltv_wad == 0 {
            return u128::MAX;
        }
        let borrow_assets = morpho::borrow_shares_to_assets_up(pos.borrow_shares, m.total_borrow_assets, m.total_borrow_shares);
        morpho::compute_health_factor_wad(pos.collateral, borrow_assets, m.oracle_price_e36, m.lltv_wad)
    }

    pub fn upsert_aave_position(&mut self, pos: AavePosition) -> bool {
        let target_pool = pos.effective_pool();
        for i in 0..self.aave_pos_count {
            let cur = &self.aave_positions[i];
            if cur.effective_pool() == target_pool
                && cur.borrower == pos.borrower
                && cur.collateral_asset == pos.collateral_asset
                && cur.debt_asset == pos.debt_asset
            {
                self.aave_positions[i] = pos;
                return true;
            }
        }
        if self.aave_pos_count < MAX_AAVE_POSITIONS {
            self.aave_positions[self.aave_pos_count] = pos;
            self.aave_pos_count += 1;
            return true;
        }
        let new_hf = aave_v3::position_health_factor_wad(&pos);
        let mut evict_idx = usize::MAX;
        let mut worst_hf = new_hf;
        for i in 0..self.aave_pos_count {
            if !self.aave_positions[i].active {
                evict_idx = i;
                break;
            }
            let hf = aave_v3::position_health_factor_wad(&self.aave_positions[i]);
            if hf > worst_hf {
                worst_hf = hf;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_AAVE_POSITIONS {
            self.aave_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    pub fn add_comet_slot(&mut self, slot: CometCollateralSlot) -> bool {
        for i in 0..self.comet_slot_count {
            if self.comet_slots[i].comet == slot.comet && self.comet_slots[i].collateral_asset == slot.collateral_asset {
                self.comet_slots[i] = slot;
                return true;
            }
        }
        if self.comet_slot_count >= MAX_COMET_SLOTS {
            return false;
        }
        self.comet_slots[self.comet_slot_count] = slot;
        self.comet_slot_count += 1;
        true
    }

    pub fn upsert_fluid_vault(&mut self, vault: FluidVaultSlot) -> bool {
        for i in 0..self.fluid_vault_count {
            if self.fluid_vaults[i].vault == vault.vault {
                self.fluid_vaults[i] = vault;
                return true;
            }
        }
        if self.fluid_vault_count >= MAX_FLUID_VAULTS {
            return false;
        }
        self.fluid_vaults[self.fluid_vault_count] = vault;
        self.fluid_vault_count += 1;
        true
    }

    pub fn add_llamalend_controller(&mut self, ctrl: LlamalendController) -> Option<u16> {
        for i in 0..self.llamalend_controller_count {
            if self.llamalend_controllers[i].controller == ctrl.controller {
                self.llamalend_controllers[i] = ctrl;
                return Some(i as u16);
            }
        }
        if self.llamalend_controller_count >= MAX_LLAMALEND_CONTROLLERS {
            return None;
        }
        let idx = self.llamalend_controller_count;
        self.llamalend_controllers[idx] = ctrl;
        self.llamalend_controller_count += 1;
        Some(idx as u16)
    }

    pub fn upsert_llamalend_position(&mut self, pos: LlamalendPosition) -> bool {
        for i in 0..self.llamalend_pos_count {
            if self.llamalend_positions[i].controller_idx == pos.controller_idx && self.llamalend_positions[i].user == pos.user {
                self.llamalend_positions[i] = pos;
                return true;
            }
        }
        if self.llamalend_pos_count < MAX_LLAMALEND_POSITIONS {
            self.llamalend_positions[self.llamalend_pos_count] = pos;
            self.llamalend_pos_count += 1;
            return true;
        }
        // Evict healthiest (highest signed health_wad) position.
        let mut evict_idx = usize::MAX;
        let mut worst_h = pos.health_wad;
        for i in 0..self.llamalend_pos_count {
            if !self.llamalend_positions[i].active {
                evict_idx = i;
                break;
            }
            if self.llamalend_positions[i].health_wad > worst_h {
                worst_h = self.llamalend_positions[i].health_wad;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_LLAMALEND_POSITIONS {
            self.llamalend_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    pub fn upsert_euler_position(&mut self, pos: EulerV2Position) -> bool {
        for i in 0..self.euler_pos_count {
            let cur = &self.euler_positions[i];
            if cur.liability_vault == pos.liability_vault
                && cur.collateral_vault == pos.collateral_vault
                && cur.violator == pos.violator
            {
                self.euler_positions[i] = pos;
                return true;
            }
        }
        if self.euler_pos_count < MAX_EULER_POSITIONS {
            self.euler_positions[self.euler_pos_count] = pos;
            self.euler_pos_count += 1;
            return true;
        }
        let new_hs = euler_v2::compute_health_score_wad(
            pos.col_assets, pos.debt_assets, pos.col_decimals, pos.debt_decimals, pos.col_price_e18, pos.debt_price_e18, pos.liq_ltv_bps,
        );
        let mut evict_idx = usize::MAX;
        let mut worst_hs = new_hs;
        for i in 0..self.euler_pos_count {
            let p = &self.euler_positions[i];
            if !p.active {
                evict_idx = i;
                break;
            }
            let hs = euler_v2::compute_health_score_wad(
                p.col_assets, p.debt_assets, p.col_decimals, p.debt_decimals, p.col_price_e18, p.debt_price_e18, p.liq_ltv_bps,
            );
            if hs > worst_hs {
                worst_hs = hs;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_EULER_POSITIONS {
            self.euler_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    pub fn add_clipper_market(&mut self, market: ClipperMarket) -> Option<u16> {
        for i in 0..self.clipper_market_count {
            if self.clipper_markets[i].clipper == market.clipper {
                self.clipper_markets[i] = market;
                return Some(i as u16);
            }
        }
        if self.clipper_market_count >= MAX_CLIPPER_MARKETS {
            return None;
        }
        let idx = self.clipper_market_count;
        self.clipper_markets[idx] = market;
        self.clipper_market_count += 1;
        Some(idx as u16)
    }

    pub fn upsert_clipper_sale(&mut self, sale: ClipperSale) -> bool {
        for i in 0..self.clipper_sale_count {
            if self.clipper_sales[i].market_idx == sale.market_idx && self.clipper_sales[i].auction_id == sale.auction_id {
                self.clipper_sales[i] = sale;
                return true;
            }
        }
        if self.clipper_sale_count < MAX_CLIPPER_SALES {
            self.clipper_sales[self.clipper_sale_count] = sale;
            self.clipper_sale_count += 1;
            return true;
        }
        for i in 0..self.clipper_sale_count {
            if !self.clipper_sales[i].active {
                self.clipper_sales[i] = sale;
                return true;
            }
        }
        false
    }

    /// Preserved backward-compatible 5-tuple summary used by main.rs.
    pub fn stats_summary(&self) -> (usize, usize, usize, usize, usize) {
        (self.oracle.feed_count(), self.morpho_market_count, self.morpho_pos_count, self.aave_pos_count, self.comet_slot_count)
    }

    pub fn morpho_markets(&self) -> &[MorphoMarket] { &self.morpho_markets[..self.morpho_market_count] }
    pub fn morpho_positions(&self) -> &[MorphoPosition] { &self.morpho_positions[..self.morpho_pos_count] }
    pub fn aave_positions(&self) -> &[AavePosition] { &self.aave_positions[..self.aave_pos_count] }
    pub fn comet_slots(&self) -> &[CometCollateralSlot] { &self.comet_slots[..self.comet_slot_count] }
    pub fn fluid_vaults(&self) -> &[FluidVaultSlot] { &self.fluid_vaults[..self.fluid_vault_count] }
    pub fn llamalend_controllers(&self) -> &[LlamalendController] { &self.llamalend_controllers[..self.llamalend_controller_count] }
    pub fn llamalend_positions(&self) -> &[LlamalendPosition] { &self.llamalend_positions[..self.llamalend_pos_count] }
    pub fn euler_positions(&self) -> &[EulerV2Position] { &self.euler_positions[..self.euler_pos_count] }
    pub fn clipper_markets(&self) -> &[ClipperMarket] { &self.clipper_markets[..self.clipper_market_count] }
    pub fn clipper_sales(&self) -> &[ClipperSale] { &self.clipper_sales[..self.clipper_sale_count] }

    /// Fast (<10ms) per-block refresh of all Compound V3 Comet buy-eligibility, collateral reserves,
    /// and exact `quoteCollateral`.
    pub fn refresh_comet_live(&mut self, rpc: &ChainRpc, block: u64) {
        let tag = format!("0x{block:x}");
        let mut comets: Vec<Address> = Vec::with_capacity(6);
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if s.active && s.comet != Address::ZERO && !comets.contains(&s.comet) {
                comets.push(s.comet);
            }
        }
        if comets.is_empty() {
            return;
        }
        let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::with_capacity(comets.len() * 3 + self.comet_slot_count);
        let mut map: Vec<(u8, usize)> = Vec::with_capacity(reqs.capacity());
        for (ci, &c) in comets.iter().enumerate() {
            reqs.push(("eth_call", json!([{ "to": c, "data": "0x0902f1ac" }, tag])));
            map.push((0, ci));
            reqs.push(("eth_call", json!([{ "to": c, "data": "0x32176c49" }, tag])));
            map.push((1, ci));
            reqs.push(("eth_call", json!([{ "to": c, "data": "0xd8e5f611" }, tag])));
            map.push((2, ci));
        }
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO {
                continue;
            }
            let mut cd = [0u8; 36];
            cd[..4].copy_from_slice(&compound_v3::SEL_GET_COLLATERAL_RESERVES);
            cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
            reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
            map.push((3, i));
            if s.absorb_borrower != Address::ZERO {
                let mut lcd = [0u8; 36];
                lcd[..4].copy_from_slice(&compound_v3::SEL_IS_LIQUIDATABLE);
                lcd[16..36].copy_from_slice(s.absorb_borrower.as_slice());
                reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(lcd)) }, tag])));
                map.push((4, i));
            }
        }
        let resps = rpc.batch(reqs);
        let mut reserves_i = vec![0i128; comets.len()];
        let mut targets_i = vec![0i128; comets.len()];
        let mut paused_b = vec![true; comets.len()];
        for ((kind, idx), resp_opt) in map.into_iter().zip(resps) {
            let Some(val) = resp_opt else { continue };
            let Some(raw) = discovery::hex_value(&val) else { continue };
            if raw.len() < 32 { continue; }
            match kind {
                0 => {
                    let neg = (raw[0] & 0x80) != 0;
                    let v = i128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                    reserves_i[idx] = if neg && v > 0 { i128::MIN } else { v };
                }
                1 => {
                    let u = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                    targets_i[idx] = u.min(i128::MAX as u128) as i128;
                }
                2 => paused_b[idx] = raw[31] != 0,
                3 => self.comet_slots[idx].protocol_reserves = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16])),
                4 => {
                    if raw[31] == 0 {
                        self.comet_slots[idx].absorb_borrower = Address::ZERO;
                        self.comet_slots[idx].absorb_collateral = 0;
                    }
                }
                _ => {}
            }
        }
        let mut q_reqs: Vec<(&'static str, serde_json::Value)> = Vec::new();
        let mut q_map: Vec<(usize, u128)> = Vec::new();
        for i in 0..self.comet_slot_count {
            let s = &mut self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO { continue; }
            let open = comets.iter().position(|&c| c == s.comet)
                .map(|ci| !paused_b[ci] && reserves_i[ci] < targets_i[ci])
                .unwrap_or(false);
            s.buy_open = open;
            if open && s.protocol_reserves > 0 {
                let probe: u128 = if s.base_decimals <= 6 {
                    1_000u128 * 10u128.pow(s.base_decimals as u32)
                } else if s.base_decimals == 8 {
                    10_000_000u128
                } else {
                    1_000_000_000_000_000_000u128
                };
                let mut cd = [0u8; 68];
                cd[..4].copy_from_slice(&compound_v3::SEL_QUOTE_COLLATERAL);
                cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
                cd[52..68].copy_from_slice(&probe.to_be_bytes());
                q_reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
                q_map.push((i, probe));
            } else {
                s.exact_quote_base_unit = 0;
                s.exact_quote_col_out = 0;
            }
        }
        if !q_reqs.is_empty() {
            let q_resps = rpc.batch(q_reqs);
            for ((sidx, probe), resp_opt) in q_map.into_iter().zip(q_resps) {
                if let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) {
                    if raw.len() >= 32 {
                        let col_out = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                        if col_out > 0 {
                            self.comet_slots[sidx].exact_quote_base_unit = probe;
                            self.comet_slots[sidx].exact_quote_col_out = col_out;
                        }
                    }
                }
            }
        }
    }

    /// Batched single-RTT on-chain refresh of Chainlink/SVR prices, Comet reserves, Morpho markets,
    /// multi-pool Aave borrowers, Sky Clipper `list()`, and Uniswap Firepit `TokenJar` balances.
    pub fn refresh_from_rpc(&mut self, rpc: &ChainRpc, block: u64) {
        let tag = format!("0x{block:x}");
        let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::new();
        // (kind, idx):
        // 0 = oracle latestRoundData, 1 = comet reserves, 2 = morpho oracle.price, 3 = morpho market,
        // 4 = morpho pos, 5 = aave getUserAccountData, 6 = firepit TokenJar balanceOf, 7 = clipper list
        let mut map: Vec<(u8, usize)> = Vec::new();

        for i in 0..self.oracle.feed_count() {
            let f = self.oracle.feeds()[i];
            if matches!(f.protocol, OracleProtocol::ChainlinkOcr2 | OracleProtocol::ChainlinkOcr1 | OracleProtocol::ChainlinkSvr)
                && f.proxy != Address::ZERO
            {
                reqs.push(("eth_call", json!([{ "to": f.proxy, "data": "0xfeaf968c" }, tag])));
                map.push((0, i));
            }
        }

        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO { continue; }
            let cd = hex_call_addr(compound_v3::SEL_GET_COLLATERAL_RESERVES, s.collateral_asset);
            reqs.push(("eth_call", json!([{ "to": s.comet, "data": cd }, tag])));
            map.push((1, i));
        }

        for i in 0..self.morpho_market_count {
            let m = &self.morpho_markets[i];
            if !m.id.is_zero() {
                let cd = hex_call_b32(morpho::SEL_MARKET, m.id);
                reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
                map.push((3, i));
            }
            if m.oracle != Address::ZERO {
                reqs.push(("eth_call", json!([{ "to": m.oracle, "data": "0xa035b1fe" }, tag])));
                map.push((2, i));
            }
        }

        // Top-32 riskiest Morpho positions
        {
            let mut scored: Vec<(usize, u128)> = (0..self.morpho_pos_count)
                .filter_map(|i| {
                    let p = &self.morpho_positions[i];
                    (p.active && p.borrow_shares > 0).then(|| (i, self.morpho_position_hf(p)))
                })
                .collect();
            scored.sort_unstable_by_key(|&(_, hf)| hf);
            for &(idx, _) in scored.iter().take(32) {
                let p = &self.morpho_positions[idx];
                let midx = p.market_idx as usize;
                if midx >= self.morpho_market_count { continue; }
                let cd = hex_call_b32_addr(morpho::SEL_POSITION, self.morpho_markets[midx].id, p.borrower);
                reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
                map.push((4, idx));
            }
        }

        // Top-32 riskiest multi-pool Aave positions (queries each position's own pool: Core, Spark, Prime, V2)
        {
            let mut scored: Vec<(usize, u128)> = (0..self.aave_pos_count)
                .filter_map(|i| {
                    let p = &self.aave_positions[i];
                    p.active.then(|| (i, if p.account_hf_wad > 0 { p.account_hf_wad } else { u128::MAX }))
                })
                .collect();
            scored.sort_unstable_by_key(|&(_, hf)| hf);
            for &(idx, _) in scored.iter().take(32) {
                let pos = &self.aave_positions[idx];
                let cd = hex_call_addr(aave_v3::SEL_GET_USER_ACCOUNT_DATA, pos.borrower);
                reqs.push(("eth_call", json!([{ "to": pos.effective_pool(), "data": cd }, tag])));
                map.push((5, idx));
            }
        }

        // Uniswap Firepit TokenJar ERC-20 balances
        if self.firepit.token_jar != Address::ZERO {
            let bal_cd = hex_call_addr(firepit::SEL_ERC20_BALANCE_OF, self.firepit.token_jar);
            for (i, a) in self.firepit.assets().iter().enumerate() {
                if a.active && a.token != Address::ZERO {
                    reqs.push(("eth_call", json!([{ "to": a.token, "data": bal_cd }, tag])));
                    map.push((6, i));
                }
            }
        }

        // Sky Clipper active auction list()
        for i in 0..self.clipper_market_count {
            let cm = &self.clipper_markets[i];
            if cm.active && cm.clipper != Address::ZERO {
                reqs.push(("eth_call", json!([{ "to": cm.clipper, "data": "0x0474f06f" }, tag])));
                map.push((7, i));
            }
        }

        if reqs.is_empty() {
            return;
        }
        let resps = rpc.batch(reqs);
        let mut eth_usd_e8 = 0u128;
        let mut btc_usd_e8 = 0u128;
        let mut wsteth_usd_e8 = 0u128;
        let mut clipper_sale_fetches: Vec<(usize, u64)> = Vec::new();

        for ((kind, idx), resp_opt) in map.into_iter().zip(resps) {
            let Some(val) = resp_opt else { continue };
            let Some(raw) = discovery::hex_value(&val) else { continue };
            match kind {
                0 => {
                    if raw.len() >= 64 && (raw[32] & 0x80) == 0 {
                        let ans = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                        if ans > 0 {
                            let f = self.oracle.feeds()[idx];
                            self.oracle.update_cached_price(f.aggregator, ans);
                            if f.asset == oracle::TOKEN_WETH && f.decimals == 8 { eth_usd_e8 = ans; }
                            else if f.asset == oracle::TOKEN_WBTC && f.decimals == 8 { btc_usd_e8 = ans; }
                            else if f.asset == oracle::TOKEN_WSTETH && f.decimals == 8 { wsteth_usd_e8 = ans; }
                        }
                    }
                }
                1 => if raw.len() >= 32 {
                    self.comet_slots[idx].protocol_reserves = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                },
                2 => if raw.len() >= 32 {
                    self.morpho_markets[idx].oracle_price_e36 = U256::from_be_slice(&raw[..32]);
                },
                3 => if raw.len() >= 128 {
                    self.morpho_markets[idx].total_borrow_assets = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                    self.morpho_markets[idx].total_borrow_shares = u128::from_be_bytes(raw[112..128].try_into().unwrap_or([0u8; 16]));
                },
                4 => if raw.len() >= 96 {
                    let bs = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                    let col = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                    self.morpho_positions[idx].borrow_shares = bs;
                    self.morpho_positions[idx].collateral = col;
                    self.morpho_positions[idx].active = bs > 0 && col > 0;
                },
                5 => if raw.len() >= 192 {
                    let hf = U256::from_be_slice(&raw[160..192]).saturating_to::<u128>();
                    let total_debt = U256::from_be_slice(&raw[32..64]);
                    self.aave_positions[idx].account_hf_wad = hf;
                    self.aave_positions[idx].active = hf > 0 && !total_debt.is_zero();
                },
                6 => if raw.len() >= 32 && idx < self.firepit.assets().len() {
                    let bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                    self.firepit.assets_mut()[idx].jar_balance = bal;
                },
                7 => {
                    for aid in sky_clipper::decode_clipper_list(&raw).into_iter().take(8) {
                        clipper_sale_fetches.push((idx, aid));
                    }
                }
                _ => {}
            }
        }

        // Fetch any live Sky Clipper sales discovered via list().
        if !clipper_sale_fetches.is_empty() {
            let mut s_reqs = Vec::with_capacity(clipper_sale_fetches.len());
            for &(midx, aid) in &clipper_sale_fetches {
                let mut cd = [0u8; 36];
                cd[..4].copy_from_slice(&sky_clipper::SEL_CLIPPER_SALES);
                cd[28..36].copy_from_slice(&aid.to_be_bytes());
                s_reqs.push(("eth_call", json!([{ "to": self.clipper_markets[midx].clipper, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
            }
            let s_resps = rpc.batch(s_reqs);
            for ((midx, aid), resp_opt) in clipper_sale_fetches.into_iter().zip(s_resps) {
                if let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) {
                    if let Some(sale) = sky_clipper::decode_clipper_sale(midx as u16, aid, &raw) {
                        let _ = self.upsert_clipper_sale(sale);
                    }
                }
            }
        }

        self.propagate_oracle_prices_to_positions(eth_usd_e8, btc_usd_e8, wsteth_usd_e8);
    }

    fn propagate_oracle_prices_to_positions(&mut self, eth_usd_e8: u128, btc_usd_e8: u128, wsteth_usd_e8: u128) {
        let mut cbbtc_usd_e8 = 0u128;
        let mut usdc_usd_e8 = 0u128;
        let mut usdt_usd_e8 = 0u128;
        let mut dai_usd_e8 = 0u128;
        let mut uni_usd_e8 = 0u128;
        let mut link_usd_e8 = 0u128;
        for f in self.oracle.feeds() {
            if f.decimals != 8 || f.last_answer == 0 { continue; }
            if f.asset == oracle::TOKEN_CBBTC { cbbtc_usd_e8 = f.last_answer; }
            else if f.asset == oracle::TOKEN_USDC { usdc_usd_e8 = f.last_answer; }
            else if f.asset == oracle::TOKEN_USDT { usdt_usd_e8 = f.last_answer; }
            else if f.asset == oracle::TOKEN_DAI { dai_usd_e8 = f.last_answer; }
            else if f.asset == oracle::TOKEN_UNI { uni_usd_e8 = f.last_answer; }
            else if f.asset == oracle::TOKEN_LINK { link_usd_e8 = f.last_answer; }
        }
        let lookup_usd = |asset: Address| -> u128 {
            if asset == oracle::TOKEN_WETH { eth_usd_e8 }
            else if asset == oracle::TOKEN_WBTC { btc_usd_e8 }
            else if asset == oracle::TOKEN_CBBTC { if cbbtc_usd_e8 > 0 { cbbtc_usd_e8 } else { btc_usd_e8 } }
            else if asset == oracle::TOKEN_WSTETH { wsteth_usd_e8 }
            else if asset == oracle::TOKEN_USDC { usdc_usd_e8 }
            else if asset == oracle::TOKEN_USDT { usdt_usd_e8 }
            else if asset == oracle::TOKEN_DAI { dai_usd_e8 }
            else if asset == oracle::TOKEN_UNI { uni_usd_e8 }
            else if asset == oracle::TOKEN_LINK { link_usd_e8 }
            else { 0 }
        };

        for i in 0..self.comet_slot_count {
            let s = &mut self.comet_slots[i];
            let bp = lookup_usd(s.base_asset);
            if bp > 0 { s.base_price_e8 = bp; }
            let cp = lookup_usd(s.collateral_asset);
            if cp > 0 { s.collateral_price_e8 = cp; }
        }
        for i in 0..self.aave_pos_count {
            let p = &mut self.aave_positions[i];
            if !p.active || p.is_v2 { continue; }
            let cp = lookup_usd(p.collateral_asset);
            if cp > 0 { p.collateral_price_e8 = cp; }
            let dp = lookup_usd(p.debt_asset);
            if dp > 0 { p.debt_price_e8 = dp; }
        }
        // Propagate WETH-denominated spot prices into FirepitMonitor when ETH/USD is known.
        if eth_usd_e8 > 0 {
            let wad = firepit::WAD;
            for tok in [oracle::TOKEN_USDC, oracle::TOKEN_USDT, oracle::TOKEN_DAI, oracle::TOKEN_WBTC, oracle::TOKEN_CBBTC, oracle::TOKEN_WSTETH, oracle::TOKEN_LINK, oracle::TOKEN_UNI] {
                let usd = lookup_usd(tok);
                if usd > 0 {
                    let px_weth = (U256::from(usd).saturating_mul(U256::from(wad)) / U256::from(eth_usd_e8)).saturating_to::<u128>();
                    self.firepit.update_price_weth(tok, px_weth);
                }
            }
            self.firepit.update_price_weth(oracle::TOKEN_WETH, wad);
        }
    }

    /// Cold-path boot discovery of live multi-pool Aave (V3 Core, Spark, Prime, V2), Morpho Blue
    /// (including dynamic market discovery up to 64 markets / 2048 positions), and Compound V3 borrowers.
    pub fn discover_borrowers_from_rpc(&mut self, rpc_url: &str, head_block: u64, lookback_blocks: u64) -> DiscoveryReport {
        let mut report = DiscoveryReport { head_block, lookback_blocks, ..DiscoveryReport::default() };
        if rpc_url.trim().is_empty() || head_block == 0 {
            report.errors.push("empty rpc_url or zero head_block".to_string());
            return report;
        }

        let url = rpc_url.trim().to_string();
        let oracle_feeds: Vec<OracleFeed> = self.oracle.feeds().to_vec();
        let morpho_markets: Vec<MorphoMarket> = self.morpho_markets().to_vec();
        let comet_slots: Vec<CometCollateralSlot> = self.comet_slots().to_vec();

        let fetched = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(discover_borrowers_async(url, head_block, lookback_blocks, oracle_feeds, morpho_markets, comet_slots)),
                Err(e) => Err(format!("tokio runtime init failed: {e}")),
            })
            .join()
            .unwrap_or_else(|_| Err("discovery worker thread panicked".to_string()))
        } else {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(discover_borrowers_async(url, head_block, lookback_blocks, oracle_feeds, morpho_markets, comet_slots)),
                Err(e) => Err(format!("tokio runtime init failed: {e}")),
            }
        };

        let data = match fetched {
            Ok(d) => d,
            Err(e) => {
                report.errors.push(e);
                return report;
            }
        };

        report.errors.extend(data.errors);
        report.aave_logs_scanned = data.aave_logs_scanned;
        report.aave_borrowers_checked = data.aave_borrowers_checked;
        report.morpho_logs_scanned = data.morpho_logs_scanned;
        report.morpho_borrowers_checked = data.morpho_borrowers_checked;
        report.comet_logs_scanned = data.comet_logs_scanned;
        report.comet_borrowers_checked = data.comet_borrowers_checked;
        report.comet_active_borrowers = data.comet_active_borrowers;

        let mut eth_usd_e8 = 0u128;
        let mut btc_usd_e8 = 0u128;
        let mut wsteth_usd_e8 = 0u128;
        for (feed_idx, ans) in data.oracle_answers {
            if feed_idx < self.oracle.feed_count() && ans > 0 {
                let f = self.oracle.feeds()[feed_idx];
                self.oracle.update_cached_price(f.aggregator, ans);
                report.oracle_feeds_refreshed += 1;
                if f.asset == oracle::TOKEN_WETH && f.decimals == 8 { eth_usd_e8 = ans; }
                else if f.asset == oracle::TOKEN_WBTC && f.decimals == 8 { btc_usd_e8 = ans; }
                else if f.asset == oracle::TOKEN_WSTETH && f.decimals == 8 { wsteth_usd_e8 = ans; }
            }
        }

        // Apply dynamically discovered Morpho markets (beyond the 16 seeds, up to 64).
        for m in data.discovered_morpho_markets {
            let _ = self.add_morpho_market(m);
        }

        for (midx, tba, tbs, price_e36) in data.morpho_market_updates {
            if midx < self.morpho_market_count {
                if tba > 0 || tbs > 0 {
                    self.morpho_markets[midx].total_borrow_assets = tba;
                    self.morpho_markets[midx].total_borrow_shares = tbs;
                }
                if !price_e36.is_zero() {
                    self.morpho_markets[midx].oracle_price_e36 = price_e36;
                }
                if tba > 0 || tbs > 0 || !price_e36.is_zero() {
                    report.morpho_markets_refreshed += 1;
                }
            }
        }

        for (sidx, reserves, absorb_borrower, absorb_collateral) in data.comet_slot_updates {
            if sidx < self.comet_slot_count {
                self.comet_slots[sidx].protocol_reserves = reserves;
                if absorb_borrower != Address::ZERO && absorb_collateral > 0 {
                    self.comet_slots[sidx].absorb_borrower = absorb_borrower;
                    self.comet_slots[sidx].absorb_collateral = absorb_collateral;
                    report.comet_absorbable_found += 1;
                }
                report.comet_reserves_refreshed += 1;
            }
        }
        self.propagate_oracle_prices_to_positions(eth_usd_e8, btc_usd_e8, wsteth_usd_e8);

        for pos in data.aave_positions {
            let hf = aave_v3::position_health_factor_wad(&pos);
            if self.upsert_aave_position(pos) {
                report.aave_positions_loaded += 1;
                report.min_aave_hf_wad = Some(match report.min_aave_hf_wad {
                    Some(cur) => cur.min(hf),
                    None => hf,
                });
            }
        }

        for pos in data.morpho_positions {
            let hf = self.morpho_position_hf(&pos);
            if self.upsert_morpho_position(pos) {
                report.morpho_positions_loaded += 1;
                if hf < u128::MAX {
                    report.min_morpho_hf_wad = Some(match report.min_morpho_hf_wad {
                        Some(cur) => cur.min(hf),
                        None => hf,
                    });
                }
            }
        }

        report
    }

    /// Incrementally applies intra-block logs across Morpho Blue (incl. CreateMarket),
    /// Aave V3 Core / Spark / Prime / Aave V2, Compound V3, Fluid Vaults, and Sky Clipper.
    pub fn apply_block_logs(&mut self, logs: &[(Address, [u8; 32], Vec<[u8; 32]>, Vec<u8>)]) -> usize {
        let mut applied = 0usize;

        for (emitter, topic0_arr, topics, data) in logs {
            let emitter = *emitter;
            let topic0 = B256::from(*topic0_arr);

            if emitter == MORPHO_BLUE {
                if topic0 == morpho::TOPIC_CREATE_MARKET {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    if let Some(m) = morpho::decode_id_to_market_params(B256::from(id_bytes), data) {
                        if self.add_morpho_market(m).is_some() {
                            applied += 1;
                        }
                    }
                } else if topic0 == morpho::TOPIC_BORROW {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(shares) = read_u128_word(data, 2) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    self.morpho_markets[midx].total_borrow_assets = self.morpho_markets[midx].total_borrow_assets.saturating_add(assets);
                    self.morpho_markets[midx].total_borrow_shares = self.morpho_markets[midx].total_borrow_shares.saturating_add(shares);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares = self.morpho_positions[pidx].borrow_shares.saturating_add(shares);
                        self.morpho_positions[pidx].active = self.morpho_positions[pidx].borrow_shares > 0 && self.morpho_positions[pidx].collateral > 0;
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_REPAY {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(shares) = read_u128_word(data, 2) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    self.morpho_markets[midx].total_borrow_assets = self.morpho_markets[midx].total_borrow_assets.saturating_sub(assets);
                    self.morpho_markets[midx].total_borrow_shares = self.morpho_markets[midx].total_borrow_shares.saturating_sub(shares);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares = self.morpho_positions[pidx].borrow_shares.saturating_sub(shares);
                        if self.morpho_positions[pidx].borrow_shares == 0 {
                            self.morpho_positions[pidx].active = false;
                        }
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_LIQUIDATE {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(borrower_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(repaid_assets) = read_u128_word(data, 1) else { continue };
                    let Some(repaid_shares) = read_u128_word(data, 2) else { continue };
                    let Some(seized_assets) = read_u128_word(data, 3) else { continue };
                    let bad_debt_assets = read_u128_word(data, 4).unwrap_or(0);
                    let bad_debt_shares = read_u128_word(data, 5).unwrap_or(0);
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    self.morpho_markets[midx].total_borrow_assets =
                        self.morpho_markets[midx].total_borrow_assets.saturating_sub(repaid_assets.saturating_add(bad_debt_assets));
                    self.morpho_markets[midx].total_borrow_shares =
                        self.morpho_markets[midx].total_borrow_shares.saturating_sub(repaid_shares.saturating_add(bad_debt_shares));
                    let borrower = Address::from_slice(&borrower_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares =
                            self.morpho_positions[pidx].borrow_shares.saturating_sub(repaid_shares.saturating_add(bad_debt_shares));
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_sub(seized_assets);
                        if self.morpho_positions[pidx].borrow_shares == 0 || self.morpho_positions[pidx].collateral == 0 {
                            self.morpho_positions[pidx].active = false;
                        }
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_SUPPLY_COLLATERAL {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_add(assets);
                        applied += 1;
                    } else if self.morpho_pos_count < MAX_MORPHO_POSITIONS {
                        let _ = self.upsert_morpho_position(MorphoPosition {
                            market_idx: midx as u16,
                            borrower,
                            collateral: assets,
                            borrow_shares: 0,
                            active: false,
                        });
                        applied += 1;
                    }
                } else if topic0 == morpho::TOPIC_WITHDRAW_COLLATERAL {
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_sub(assets);
                        applied += 1;
                    }
                }
            } else if aave_v3::pool_config_by_address(emitter).is_some() {
                if topic0 == aave_v3::TOPIC_BORROW || topic0 == aave_v3::TOPIC_V2_BORROW {
                    let Some(reserve_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(amount) = read_u128_word(data, 1) else { continue };
                    let reserve = Address::from_slice(&reserve_bytes[12..32]);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.effective_pool() == emitter && p.borrower == borrower && p.debt_asset == reserve {
                            p.debt_balance = p.debt_balance.saturating_add(amount);
                            p.account_hf_wad = 0;
                            p.active = p.collateral_balance > 0 && p.debt_balance > 0;
                            applied += 1;
                        }
                    }
                } else if topic0 == aave_v3::TOPIC_REPAY || topic0 == aave_v3::TOPIC_V2_REPAY {
                    let Some(reserve_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(user_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(amount) = read_u128_word(data, 0) else { continue };
                    let reserve = Address::from_slice(&reserve_bytes[12..32]);
                    let borrower = Address::from_slice(&user_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.effective_pool() == emitter && p.borrower == borrower && p.debt_asset == reserve {
                            p.debt_balance = p.debt_balance.saturating_sub(amount);
                            p.account_hf_wad = 0;
                            if p.debt_balance == 0 {
                                p.active = false;
                            }
                            applied += 1;
                        }
                    }
                } else if topic0 == aave_v3::TOPIC_LIQUIDATION_CALL {
                    let Some(coll_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(debt_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(user_bytes) = indexed_topic(*topic0_arr, topics, 3) else { continue };
                    let Some(debt_cover) = read_u128_word(data, 0) else { continue };
                    let Some(coll_seized) = read_u128_word(data, 1) else { continue };
                    let coll_asset = Address::from_slice(&coll_bytes[12..32]);
                    let debt_asset = Address::from_slice(&debt_bytes[12..32]);
                    let borrower = Address::from_slice(&user_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.effective_pool() == emitter && p.borrower == borrower && p.collateral_asset == coll_asset && p.debt_asset == debt_asset {
                            p.debt_balance = p.debt_balance.saturating_sub(debt_cover);
                            p.collateral_balance = p.collateral_balance.saturating_sub(coll_seized);
                            p.account_hf_wad = 0;
                            if p.debt_balance == 0 || p.collateral_balance == 0 {
                                p.active = false;
                            }
                            applied += 1;
                        }
                    }
                }
            } else if emitter == COMET_USDC || emitter == COMET_WETH || emitter == COMET_USDT || emitter == COMET_USDS || emitter == COMET_WBTC || emitter == COMET_WSTETH {
                if topic0 == compound_v3::TOPIC_ABSORB_COLLATERAL {
                    let Some(borrower_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(asset_bytes) = indexed_topic(*topic0_arr, topics, 3) else { continue };
                    let Some(absorbed) = read_u128_word(data, 0) else { continue };
                    let borrower = Address::from_slice(&borrower_bytes[12..32]);
                    let asset = Address::from_slice(&asset_bytes[12..32]);
                    for i in 0..self.comet_slot_count {
                        let s = &mut self.comet_slots[i];
                        if s.comet == emitter && s.collateral_asset == asset {
                            s.protocol_reserves = s.protocol_reserves.saturating_add(absorbed);
                            if s.absorb_borrower == borrower {
                                s.absorb_borrower = Address::ZERO;
                                s.absorb_collateral = 0;
                            }
                            applied += 1;
                        }
                    }
                } else if topic0 == compound_v3::TOPIC_BUY_COLLATERAL {
                    let Some(asset_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(coll_bought) = read_u128_word(data, 1) else { continue };
                    let asset = Address::from_slice(&asset_bytes[12..32]);
                    for i in 0..self.comet_slot_count {
                        let s = &mut self.comet_slots[i];
                        if s.comet == emitter && s.collateral_asset == asset {
                            s.protocol_reserves = s.protocol_reserves.saturating_sub(coll_bought);
                            applied += 1;
                        }
                    }
                }
            } else if let Some(vidx) = self.find_fluid_vault_idx(emitter) {
                if topic0 == fluid::TOPIC_LOG_LIQUIDATE {
                    let Some(col_amt) = read_u128_word(data, 0) else { continue };
                    let Some(debt_amt) = read_u128_word(data, 1) else { continue };
                    let b = &mut self.fluid_vaults[vidx].branch;
                    b.liquidatable_col = b.liquidatable_col.saturating_sub(col_amt);
                    b.liquidatable_debt = b.liquidatable_debt.saturating_sub(debt_amt);
                    b.branch_col = b.branch_col.saturating_sub(col_amt);
                    b.branch_debt = b.branch_debt.saturating_sub(debt_amt);
                    applied += 1;
                }
            } else if let Some(cmidx) = self.find_clipper_market_idx(emitter) {
                if topic0 == sky_clipper::TOPIC_KICK {
                    // Kick(uint256 indexed id, uint256 top, uint256 tab, uint256 lot, address indexed usr, ...)
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(usr_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    if data.len() >= 96 {
                        let auction_id = U256::from_be_slice(&id_bytes).saturating_to::<u64>();
                        let top_ray = U256::from_be_slice(&data[0..32]);
                        let tab_rad = U256::from_be_slice(&data[32..64]);
                        let lot_wad = U256::from_be_slice(&data[64..96]);
                        let usr = Address::from_slice(&usr_bytes[12..32]);
                        let sale = ClipperSale {
                            market_idx: cmidx as u16,
                            auction_id,
                            tab_rad,
                            lot_wad,
                            usr,
                            tic: self.now_ts(),
                            top_ray,
                            active: !tab_rad.is_zero() && !lot_wad.is_zero(),
                        };
                        if self.upsert_clipper_sale(sale) {
                            applied += 1;
                        }
                    }
                } else if topic0 == sky_clipper::TOPIC_TAKE {
                    // Take(uint256 indexed id, uint256 max, uint256 price, uint256 owe, uint256 tab, uint256 lot, address indexed usr)
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    if data.len() >= 160 {
                        let auction_id = U256::from_be_slice(&id_bytes).saturating_to::<u64>();
                        let rem_tab = U256::from_be_slice(&data[96..128]);
                        let rem_lot = U256::from_be_slice(&data[128..160]);
                        for s in &mut self.clipper_sales[..self.clipper_sale_count] {
                            if s.market_idx as usize == cmidx && s.auction_id == auction_id {
                                s.tab_rad = rem_tab;
                                s.lot_wad = rem_lot;
                                s.active = !rem_tab.is_zero() && !rem_lot.is_zero();
                                applied += 1;
                                break;
                            }
                        }
                    }
                }
            }
        }

        applied
    }

    #[inline]
    fn find_morpho_market_idx(&self, id: B256) -> Option<usize> {
        (0..self.morpho_market_count).find(|&i| self.morpho_markets[i].id == id)
    }

    #[inline]
    fn find_morpho_pos_idx(&self, market_idx: u16, borrower: Address) -> Option<usize> {
        (0..self.morpho_pos_count).find(|&i| self.morpho_positions[i].market_idx == market_idx && self.morpho_positions[i].borrower == borrower)
    }

    #[inline]
    fn find_fluid_vault_idx(&self, vault: Address) -> Option<usize> {
        (0..self.fluid_vault_count).find(|&i| self.fluid_vaults[i].vault == vault)
    }

    #[inline]
    fn find_clipper_market_idx(&self, clipper: Address) -> Option<usize> {
        (0..self.clipper_market_count).find(|&i| self.clipper_markets[i].clipper == clipper)
    }

    /// Scans all 11 liquidation & Firepit verticals at current state (Top-Of-Block).
    pub fn scan_tob<M: VenueMath>(&self, graph: &PoolGraph, math: &M, base_fee_wei: u128, out: &mut Vec<LiquidationCandidate>) -> usize {
        out.clear();
        self.scan_inner(graph, math, base_fee_wei, None, out);
        out.sort_by(|a, b| b.estimated_gross_weth.cmp(&a.estimated_gross_weth));
        if out.len() > MAX_LIQ_CANDIDATES {
            out.truncate(MAX_LIQ_CANDIDATES);
        }
        out.len()
    }

    /// Evaluates a pending mempool or MEV-Share oracle update BEFORE block inclusion.
    pub fn scan_oracle_backrun<M: VenueMath>(
        &self,
        update: &OracleUpdate,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        out: &mut Vec<LiquidationCandidate>,
    ) -> usize {
        out.clear();
        self.scan_inner(graph, math, base_fee_wei, Some(update), out);
        out.sort_by(|a, b| b.estimated_gross_weth.cmp(&a.estimated_gross_weth));
        if out.len() > MAX_LIQ_CANDIDATES {
            out.truncate(MAX_LIQ_CANDIDATES);
        }
        out.len()
    }

    fn scan_inner<M: VenueMath>(
        &self,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        oracle_upd: Option<&OracleUpdate>,
        out: &mut Vec<LiquidationCandidate>,
    ) {
        let trig_hash = oracle_upd.map(|u| u.tx_hash);
        let now_ts = self.now_ts();

        // 1. Morpho Blue positions
        for i in 0..self.morpho_pos_count {
            let pos = &self.morpho_positions[i];
            let midx = pos.market_idx as usize;
            if !pos.active || midx >= self.morpho_market_count { continue; }
            let market = &self.morpho_markets[midx];
            let price_override = oracle_upd.and_then(|u| {
                if u.new_answer > 0 && u.old_answer > 0 && !market.oracle_price_e36.is_zero() {
                    if u.asset == market.collateral_token {
                        Some(market.oracle_price_e36.saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer))
                    } else if u.asset == market.loan_token {
                        Some(market.oracle_price_e36.saturating_mul(U256::from(u.old_answer)) / U256::from(u.new_answer))
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            if oracle_upd.is_some() && price_override.is_none() { continue; }
            let Some(plan) = morpho::evaluate_position(pos.market_idx, market, pos, price_override) else { continue };
            if let Some(cand) = self.route_and_price(
                graph, math, base_fee_wei, LiquidationProtocol::MorphoBlue,
                plan.collateral_token, plan.loan_token, plan.seized_assets, plan.repaid_assets, 380_000,
                LiquidationPayload::Morpho { market: *market, borrower: plan.borrower, seized_assets: plan.seized_assets, repaid_shares: plan.repaid_shares },
                trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 2. Multi-pool Aave positions (Aave V3 Core, Spark, Aave V3 Prime/Lido, Aave V2)
        for i in 0..self.aave_pos_count {
            let pos = &self.aave_positions[i];
            if !pos.active { continue; }
            let (c_ov, d_ov) = match oracle_upd {
                Some(u) if u.new_answer > 0 && u.decimals == 8 && !pos.is_v2 => {
                    if u.asset == pos.collateral_asset { (Some(u.new_answer), None) }
                    else if u.asset == pos.debt_asset { (None, Some(u.new_answer)) }
                    else { continue; }
                }
                Some(u) if u.new_answer > 0 && u.old_answer > 0 && pos.is_v2 => {
                    if u.asset == pos.collateral_asset {
                        let scaled = (U256::from(pos.collateral_price_e8).saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer)).saturating_to::<u128>();
                        (Some(scaled), None)
                    } else if u.asset == pos.debt_asset {
                        let scaled = (U256::from(pos.debt_price_e8).saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer)).saturating_to::<u128>();
                        (None, Some(scaled))
                    } else {
                        continue;
                    }
                }
                Some(_) => continue,
                None => (None, None),
            };
            let Some(plan) = aave_v3::evaluate_position(pos, c_ov, d_ov) else { continue };
            let payload = if plan.is_v2 {
                LiquidationPayload::AaveV2 {
                    pool: plan.pool,
                    flash_kind: FlashKind::FlashAuto,
                    collateral_asset: plan.collateral_asset,
                    debt_asset: plan.debt_asset,
                    user: plan.borrower,
                    debt_to_cover: plan.debt_to_cover,
                }
            } else if plan.pool == AAVE_V3_POOL {
                // Keep legacy executeAaveV3Liquidation for Aave V3 Core for 100% backward compat.
                LiquidationPayload::AaveV3 {
                    flash_source: FlashSource::MorphoBlue,
                    collateral_asset: plan.collateral_asset,
                    debt_asset: plan.debt_asset,
                    borrower: plan.borrower,
                    debt_to_cover: plan.debt_to_cover,
                }
            } else {
                // Spark & Aave V3 Prime route through parameterized executeAaveV3PoolLiquidation.
                LiquidationPayload::AaveV3Pool {
                    pool: plan.pool,
                    flash_kind: FlashKind::FlashAuto,
                    collateral_asset: plan.collateral_asset,
                    debt_asset: plan.debt_asset,
                    user: plan.borrower,
                    debt_to_cover: plan.debt_to_cover,
                }
            };
            if let Some(cand) = self.route_and_price(
                graph, math, base_fee_wei, plan.protocol,
                plan.collateral_asset, plan.debt_asset, plan.expected_seized_collateral, plan.debt_to_cover, 520_000,
                payload, trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 3. Compound V3 (Comet) 7-tranche fractional cascade with wallet-gas-budget awareness
        let comet_budget = CometGasBudget::new(self.wallet_eth_wei, base_fee_wei, 0);
        for i in 0..self.comet_slot_count {
            let slot = &self.comet_slots[i];
            if !slot.active { continue; }
            let (c_ov, b_ov) = match oracle_upd {
                Some(u) if u.new_answer > 0 && u.decimals == 8 => {
                    if u.asset == slot.collateral_asset { (Some(u.new_answer), None) }
                    else if u.asset == slot.base_asset { (None, Some(u.new_answer)) }
                    else { continue; }
                }
                Some(_) => continue,
                None => (None, None),
            };
            let mut best_comet: Option<LiquidationCandidate> = None;
            let mut best_compact_comet: Option<LiquidationCandidate> = None;
            for &frac_bps in &compound_v3::COMET_FRACTION_BPS {
                let Some(plan) = compound_v3::evaluate_slot_scaled(slot, c_ov, b_ov, frac_bps) else { continue };
                let has_absorb = plan.absorb_borrower.is_some();
                let est_gas = compound_v3::estimate_comet_gas(has_absorb, 1, usize::from(plan.base_asset != addrs::WETH), frac_bps);
                if !comet_budget.fits(est_gas) {
                    continue;
                }
                let min_coll = plan.expected_collateral_out.saturating_mul(U256::from(995u64)) / U256::from(1000u64);
                if let Some(cand) = self.route_and_price(
                    graph, math, base_fee_wei, LiquidationProtocol::CompoundV3,
                    plan.collateral_asset, plan.base_asset, plan.expected_collateral_out, plan.base_amount, est_gas,
                    LiquidationPayload::CompoundV3 {
                        flash_source: FlashSource::MorphoBlue,
                        comet: plan.comet,
                        collateral_asset: plan.collateral_asset,
                        base_asset: plan.base_asset,
                        absorb_borrower: plan.absorb_borrower,
                        base_amount: plan.base_amount,
                        min_collateral_amount: min_coll,
                    },
                    trig_hash,
                ) {
                    if best_comet.map_or(true, |b| cand.estimated_gross_weth > b.estimated_gross_weth) {
                        best_comet = Some(cand);
                    }
                    if frac_bps <= 500 && best_compact_comet.map_or(true, |b| cand.estimated_gross_weth > b.estimated_gross_weth) {
                        best_compact_comet = Some(cand);
                    }
                }
            }
            if let Some(cand) = best_comet {
                out.push(cand);
                // Also surface compact <=5% fallback if distinct so main.rs falls back smoothly under gas spikes.
                if let Some(compact) = best_compact_comet {
                    if compact.estimated_gas < cand.estimated_gas {
                        out.push(compact);
                    }
                }
            }
        }

        // 4. Fluid Vaults tick/branch liquidations
        for i in 0..self.fluid_vault_count {
            let slot = &self.fluid_vaults[i];
            if !slot.active { continue; }
            let price_override = oracle_upd.and_then(|u| {
                if u.new_answer > 0 && u.old_answer > 0 && !slot.oracle_price_e27.is_zero() {
                    if u.asset == slot.col_token {
                        Some(slot.oracle_price_e27.saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer))
                    } else if u.asset == slot.debt_token {
                        Some(slot.oracle_price_e27.saturating_mul(U256::from(u.old_answer)) / U256::from(u.new_answer))
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            if oracle_upd.is_some() && price_override.is_none() { continue; }
            let mut best_fluid: Option<LiquidationCandidate> = None;
            for &frac_bps in &fluid::FLUID_FRACTION_BPS {
                let Some(plan) = fluid::evaluate_vault_scaled(slot, price_override, frac_bps) else { continue };
                if let Some(cand) = self.route_and_price(
                    graph, math, base_fee_wei, LiquidationProtocol::FluidVault,
                    plan.col_token, plan.debt_token, plan.expected_col_out, plan.debt_amt, 460_000,
                    LiquidationPayload::FluidVault {
                        vault: plan.vault,
                        debt_amt: plan.debt_amt,
                        debt_per_col_min: plan.debt_per_col_min,
                        debt_token: plan.debt_token,
                        col_token: plan.col_token,
                        absorb: plan.absorb,
                        flash_kind: FlashKind::FlashAuto,
                    },
                    trig_hash,
                ) {
                    if best_fluid.map_or(true, |b| cand.estimated_gross_weth > b.estimated_gross_weth) {
                        best_fluid = Some(cand);
                    }
                }
            }
            if let Some(cand) = best_fluid {
                out.push(cand);
            }
        }

        // 5. Curve Llamalend / crvUSD controllers (active even in quiet markets!)
        for i in 0..self.llamalend_pos_count {
            let pos = &self.llamalend_positions[i];
            let cidx = pos.controller_idx as usize;
            if !pos.active || cidx >= self.llamalend_controller_count { continue; }
            let ctrl = &self.llamalend_controllers[cidx];
            let price_override = oracle_upd.and_then(|u| {
                if u.new_answer > 0 && u.old_answer > 0 && ctrl.oracle_price_e18 > 0 {
                    if u.asset == ctrl.col_token {
                        Some((U256::from(ctrl.oracle_price_e18).saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer)).saturating_to::<u128>())
                    } else if u.asset == ctrl.debt_token {
                        Some((U256::from(ctrl.oracle_price_e18).saturating_mul(U256::from(u.old_answer)) / U256::from(u.new_answer)).saturating_to::<u128>())
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            if oracle_upd.is_some() && price_override.is_none() { continue; }
            let Some(plan) = llamalend::evaluate_position(ctrl, pos, price_override) else { continue };
            if let Some(cand) = self.route_and_price(
                graph, math, base_fee_wei, LiquidationProtocol::Llamalend,
                plan.col_token, plan.debt_token, plan.expected_col_out, plan.debt_amt, 550_000,
                LiquidationPayload::Llamalend {
                    controller: plan.controller,
                    user: plan.user,
                    min_x: plan.min_x,
                    debt_token: plan.debt_token,
                    col_token: plan.col_token,
                    debt_amt: plan.debt_amt,
                    flash_kind: FlashKind::FlashAuto,
                },
                trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 6. Euler V2 EVK reverse-Dutch-auction liquidations
        for i in 0..self.euler_pos_count {
            let pos = &self.euler_positions[i];
            if !pos.active { continue; }
            let (c_ov, d_ov) = match oracle_upd {
                Some(u) if u.new_answer > 0 && u.old_answer > 0 => {
                    if u.asset == pos.col_token {
                        let s = (U256::from(pos.col_price_e18).saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer)).saturating_to::<u128>();
                        (Some(s), None)
                    } else if u.asset == pos.debt_token {
                        let s = (U256::from(pos.debt_price_e18).saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer)).saturating_to::<u128>();
                        (None, Some(s))
                    } else {
                        continue;
                    }
                }
                Some(_) => continue,
                None => (None, None),
            };
            let Some(plan) = euler_v2::evaluate_position(pos, now_ts, c_ov, d_ov) else { continue };
            if let Some(cand) = self.route_and_price(
                graph, math, base_fee_wei, LiquidationProtocol::EulerV2,
                plan.col_token, plan.debt_token, plan.expected_col_out, plan.debt_amt, 580_000,
                LiquidationPayload::EulerV2 {
                    evc: plan.evc,
                    liability_vault: plan.liability_vault,
                    violator: plan.violator,
                    collateral_vault: plan.collateral_vault,
                    max_repay_shares: plan.max_repay_shares,
                    min_yield_balance: plan.min_yield_balance,
                    debt_token: plan.debt_token,
                    col_token: plan.col_token,
                    debt_amt: plan.debt_amt,
                    flash_kind: FlashKind::FlashAuto,
                },
                trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 7. Sky / MakerDAO Clipper Dutch auctions (TOB scan against live DEX spot price)
        if oracle_upd.is_none() {
            for i in 0..self.clipper_sale_count {
                let sale = &self.clipper_sales[i];
                let midx = sale.market_idx as usize;
                if !sale.active || midx >= self.clipper_market_count { continue; }
                let mkt = &self.clipper_markets[midx];
                // Probe DEX spot price for 1 unit of collateral in DAI (scaled to RAY = 1e27).
                let probe_col = pow10_u256_local(mkt.col_decimals);
                let Some((_, _, spot_dai_wad)) = find_best_swap_route(graph, math, mkt.col_token, mkt.debt_token, probe_col) else { continue };
                // spot_dai_wad is DAI (18 dec) per 1 full collateral -> * 1e9 = RAY (1e27)
                let dex_spot_ray = spot_dai_wad.saturating_mul(U256::from(1_000_000_000u64));
                let mut best_clip: Option<LiquidationCandidate> = None;
                for &frac_bps in &sky_clipper::CLIPPER_FRACTION_BPS {
                    let Some(plan) = sky_clipper::evaluate_sale_scaled(mkt, sale, now_ts, dex_spot_ray, frac_bps) else { continue };
                    if let Some(cand) = self.route_and_price(
                        graph, math, base_fee_wei, LiquidationProtocol::SkyClipper,
                        plan.col_token, plan.debt_token, plan.expected_col_out, plan.debt_amt, 540_000,
                        LiquidationPayload::SkyClipper {
                            clipper: plan.clipper,
                            auction_id: plan.auction_id,
                            amt: plan.amt,
                            max_price: plan.max_price,
                            gem_join: plan.gem_join,
                            dai_join: plan.dai_join,
                            col_token: plan.col_token,
                            debt_token: plan.debt_token,
                            debt_amt: plan.debt_amt,
                            flash_kind: FlashKind::FlashAuto,
                        },
                        None,
                    ) {
                        if best_clip.map_or(true, |b| cand.estimated_gross_weth > b.estimated_gross_weth) {
                            best_clip = Some(cand);
                        }
                    }
                }
                if let Some(cand) = best_clip {
                    out.push(cand);
                }
            }
        }

        // 8. Uniswap Protocol Fee Jar / Firepit release arbitrage (TOB scan or UNI oracle drop)
        if oracle_upd.is_none() || oracle_upd.is_some_and(|u| u.asset == self.firepit.uni_token) {
            let val = self.firepit.evaluate(base_fee_wei, None);
            if val.is_profitable && val.selected_count > 0 {
                // Find primary WETH->UNI or first non-WETH asset->UNI swap route for FlashLiquidator execution.
                let mut swap_steps = [SwapStep::default(); MAX_LIQ_SWAP_STEPS];
                let mut swap_len = 0usize;
                let primary_in = val.selected_assets[0];
                if let Some((steps, len, _)) = find_best_swap_route(graph, math, primary_in, self.firepit.uni_token, U256::from(val.releasable_weth.max(1))) {
                    swap_steps = steps;
                    swap_len = len;
                } else if let Some((steps, len, _)) = find_best_swap_route(graph, math, addrs::WETH, self.firepit.uni_token, U256::from(val.uni_cost_weth.max(1))) {
                    swap_steps = steps;
                    swap_len = len;
                }
                if swap_len > 0 {
                    let gross_weth = val.releasable_weth.saturating_sub(val.uni_cost_weth);
                    if gross_weth > val.gas_reserve_weth {
                        out.push(LiquidationCandidate {
                            protocol: LiquidationProtocol::UniswapFirepit,
                            primary_pool: swap_steps[0].pool,
                            collateral_token: primary_in,
                            debt_token: self.firepit.uni_token,
                            estimated_gross_weth: gross_weth,
                            estimated_gas: val.estimated_gas,
                            swap_steps,
                            swap_len,
                            profit_steps: [SwapStep::default(); MAX_LIQ_SWAP_STEPS],
                            profit_len: 0,
                            payload: LiquidationPayload::UniswapFirepit {
                                firepit: self.firepit.firepit,
                                token_jar: self.firepit.token_jar,
                                uni_token: self.firepit.uni_token,
                                uni_threshold: U256::from(self.firepit.uni_threshold),
                                release_assets: val.selected_assets,
                                release_count: val.selected_count,
                                flash_kind: FlashKind::FlashAuto,
                            },
                            triggered_by_oracle: trig_hash,
                        });
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_and_price<M: VenueMath>(
        &self,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        protocol: LiquidationProtocol,
        collateral_token: Address,
        debt_token: Address,
        seized_amount: U256,
        debt_owed: U256,
        est_gas: u64,
        payload: LiquidationPayload,
        triggered_by_oracle: Option<B256>,
    ) -> Option<LiquidationCandidate> {
        let (swap_steps, swap_len, debt_out) = find_best_swap_route(graph, math, collateral_token, debt_token, seized_amount)?;
        if debt_out <= debt_owed {
            return None;
        }
        let surplus_debt = debt_out - debt_owed;
        let (profit_steps, profit_len, gross_weth) = if debt_token == addrs::WETH {
            ([SwapStep::default(); MAX_LIQ_SWAP_STEPS], 0usize, surplus_debt)
        } else {
            let (ps, pl, wout) = find_best_swap_route(graph, math, debt_token, addrs::WETH, surplus_debt)?;
            (ps, pl, wout)
        };
        let gross_weth_u128 = u128::try_from(gross_weth).unwrap_or(u128::MAX);
        let extra_hop_gas = (swap_len.saturating_sub(1) + profit_len) as u64 * 65_000;
        let total_est_gas = est_gas.saturating_add(extra_hop_gas);
        let gas_cost = base_fee_wei.saturating_mul(total_est_gas as u128);
        if gross_weth_u128 <= gas_cost {
            return None;
        }
        Some(LiquidationCandidate {
            protocol,
            primary_pool: swap_steps[0].pool,
            collateral_token,
            debt_token,
            estimated_gross_weth: gross_weth_u128,
            estimated_gas: total_est_gas,
            swap_steps,
            swap_len,
            profit_steps,
            profit_len,
            payload,
            triggered_by_oracle,
        })
    }
}

/// Finds the highest-output 1-, 2-, 3-, or 4-hop swap path from `token_in` to `token_out` in `PoolGraph`.
/// Uses fixed-capacity stack frontiers with ZERO heap allocation.
pub fn find_best_swap_route<M: VenueMath>(
    graph: &PoolGraph,
    math: &M,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Option<([SwapStep; MAX_LIQ_SWAP_STEPS], usize, U256)> {
    if amount_in.is_zero() || token_in == token_out {
        return None;
    }
    let tid_in = graph.find_token(token_in)?;
    let tid_out = graph.find_token(token_out)?;

    let mut best_out = U256::ZERO;
    let mut best_steps = [SwapStep::default(); MAX_LIQ_SWAP_STEPS];
    let mut best_len = 0usize;

    // 1-hop direct edges
    for &ei in graph.outgoing_edges(tid_in) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token != tid_out { continue; }
        let pool = graph.pool(e.pool_id);
        if !pool.active { continue; }
        let out = math.quote(pool, e, amount_in);
        if out > best_out {
            best_out = out;
            best_steps[0] = make_step(graph, e);
            best_len = 1;
        }
    }

    // Frontier 1: best 1-hop edge per distinct intermediate token (up to 32 tokens).
    // Comparing strictly within each distinct intermediate token avoids cross-decimal eviction.
    let mut hop1: [(TokenId, u16, U256); 32] = [(TokenId(0), 0, U256::ZERO); 32];
    let mut hop1_len = 0usize;
    for &ei in graph.outgoing_edges(tid_in) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token == tid_out || e.to_token == tid_in { continue; }
        let pool = graph.pool(e.pool_id);
        if !pool.active { continue; }
        let mid_out = math.quote(pool, e, amount_in);
        if mid_out.is_zero() { continue; }
        let mut slot = None;
        for k in 0..hop1_len {
            if hop1[k].0 == e.to_token {
                slot = Some(k);
                break;
            }
        }
        if let Some(k) = slot {
            if mid_out > hop1[k].2 {
                hop1[k] = (e.to_token, ei, mid_out);
            }
        } else if hop1_len < hop1.len() {
            hop1[hop1_len] = (e.to_token, ei, mid_out);
            hop1_len += 1;
        }
    }

    // 2-hop evaluation + Frontier 2 collection (up to 24 distinct 2nd-hop intermediate tokens for 3/4-hop)
    let mut hop2: [(TokenId, u16, u16, U256); 24] = [(TokenId(0), 0, 0, U256::ZERO); 24];
    let mut hop2_len = 0usize;
    for &(mid1, ei1, out1) in &hop1[..hop1_len] {
        let e1 = &graph.edges[ei1 as usize];
        for &ei2 in graph.outgoing_edges(mid1) {
            let e2 = &graph.edges[ei2 as usize];
            if !e2.active || e2.pool_id == e1.pool_id || e2.to_token == tid_in { continue; }
            let pool2 = graph.pool(e2.pool_id);
            if !pool2.active { continue; }
            let out2 = math.quote(pool2, e2, out1);
            if out2.is_zero() { continue; }
            if e2.to_token == tid_out {
                if out2 > best_out {
                    best_out = out2;
                    best_steps[0] = make_step(graph, e1);
                    best_steps[1] = make_step(graph, e2);
                    best_len = 2;
                }
            } else if e2.to_token != mid1 {
                let mut slot = None;
                for k in 0..hop2_len {
                    if hop2[k].0 == e2.to_token {
                        slot = Some(k);
                        break;
                    }
                }
                if let Some(k) = slot {
                    if out2 > hop2[k].3 {
                        hop2[k] = (e2.to_token, ei1, ei2, out2);
                    }
                } else if hop2_len < hop2.len() {
                    hop2[hop2_len] = (e2.to_token, ei1, ei2, out2);
                    hop2_len += 1;
                }
            }
        }
    }

    // 3-hop evaluation + Frontier 3 collection (up to 16 distinct 3rd-hop tokens for 4-hop fallback)
    let mut hop3: [(TokenId, u16, u16, u16, U256); 16] = [(TokenId(0), 0, 0, 0, U256::ZERO); 16];
    let mut hop3_len = 0usize;
    for &(mid2, ei1, ei2, out2) in &hop2[..hop2_len] {
        let e1 = &graph.edges[ei1 as usize];
        let e2 = &graph.edges[ei2 as usize];
        for &ei3 in graph.outgoing_edges(mid2) {
            let e3 = &graph.edges[ei3 as usize];
            if !e3.active || e3.pool_id == e1.pool_id || e3.pool_id == e2.pool_id || e3.to_token == tid_in || e3.to_token == e1.to_token {
                continue;
            }
            let pool3 = graph.pool(e3.pool_id);
            if !pool3.active { continue; }
            let out3 = math.quote(pool3, e3, out2);
            if out3.is_zero() { continue; }
            if e3.to_token == tid_out {
                if out3 > best_out {
                    best_out = out3;
                    best_steps[0] = make_step(graph, e1);
                    best_steps[1] = make_step(graph, e2);
                    best_steps[2] = make_step(graph, e3);
                    best_len = 3;
                }
            } else if best_len == 0 && e3.to_token != mid2 {
                // Collect 3-hop frontier for 4-hop routing whenever no shorter route exists yet.
                let mut slot = None;
                for k in 0..hop3_len {
                    if hop3[k].0 == e3.to_token {
                        slot = Some(k);
                        break;
                    }
                }
                if let Some(k) = slot {
                    if out3 > hop3[k].4 {
                        hop3[k] = (e3.to_token, ei1, ei2, ei3, out3);
                    }
                } else if hop3_len < hop3.len() {
                    hop3[hop3_len] = (e3.to_token, ei1, ei2, ei3, out3);
                    hop3_len += 1;
                }
            }
        }
    }

    // 4-hop completion when exotic collateral/debt requires 4 steps (e.g. dCOMP -> COMP -> WETH -> USDC -> crvUSD).
    if best_len == 0 && MAX_LIQ_SWAP_STEPS >= 4 {
        for &(mid3, ei1, ei2, ei3, out3) in &hop3[..hop3_len] {
            let e1 = &graph.edges[ei1 as usize];
            let e2 = &graph.edges[ei2 as usize];
            let e3 = &graph.edges[ei3 as usize];
            for &ei4 in graph.outgoing_edges(mid3) {
                let e4 = &graph.edges[ei4 as usize];
                if !e4.active || e4.to_token != tid_out || e4.pool_id == e1.pool_id || e4.pool_id == e2.pool_id || e4.pool_id == e3.pool_id {
                    continue;
                }
                let pool4 = graph.pool(e4.pool_id);
                if !pool4.active { continue; }
                let out4 = math.quote(pool4, e4, out3);
                if out4 > best_out {
                    best_out = out4;
                    best_steps[0] = make_step(graph, e1);
                    best_steps[1] = make_step(graph, e2);
                    best_steps[2] = make_step(graph, e3);
                    best_steps[3] = make_step(graph, e4);
                    best_len = 4;
                }
            }
        }
    }

    (best_len > 0 && !best_out.is_zero()).then_some((best_steps, best_len, best_out))
}

/// Summary returned by cold-path RPC borrower & market discovery.
#[derive(Clone, Debug, Default)]
pub struct DiscoveryReport {
    pub head_block: u64,
    pub lookback_blocks: u64,
    pub oracle_feeds_refreshed: usize,
    pub aave_logs_scanned: usize,
    pub aave_borrowers_checked: usize,
    pub aave_positions_loaded: usize,
    pub morpho_markets_refreshed: usize,
    pub morpho_logs_scanned: usize,
    pub morpho_borrowers_checked: usize,
    pub morpho_positions_loaded: usize,
    pub comet_logs_scanned: usize,
    pub comet_borrowers_checked: usize,
    pub comet_active_borrowers: usize,
    pub comet_absorbable_found: usize,
    pub comet_reserves_refreshed: usize,
    pub min_aave_hf_wad: Option<u128>,
    pub min_morpho_hf_wad: Option<u128>,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct FetchedDiscovery {
    oracle_answers: Vec<(usize, u128)>,
    discovered_morpho_markets: Vec<MorphoMarket>,
    morpho_market_updates: Vec<(usize, u128, u128, U256)>,
    comet_slot_updates: Vec<(usize, u128, Address, u128)>,
    aave_positions: Vec<AavePosition>,
    morpho_positions: Vec<MorphoPosition>,
    aave_logs_scanned: usize,
    aave_borrowers_checked: usize,
    morpho_logs_scanned: usize,
    morpho_borrowers_checked: usize,
    comet_logs_scanned: usize,
    comet_borrowers_checked: usize,
    comet_active_borrowers: usize,
    errors: Vec<String>,
}

const DISCOVERY_LOG_CHUNK_BLOCKS: u64 = 5_000;
const DISCOVERY_RPC_BATCH_SIZE: usize = 128;
const DISCOVERY_RPC_CONCURRENCY: usize = 4;
const DISCOVERY_AAVE_MAX_HF_WAD: u128 = 1_350_000_000_000_000_000;
const DISCOVERY_MAX_USERS_CHECKED: usize = 2_000;

#[inline]
fn indexed_topic(topic0: [u8; 32], topics: &[[u8; 32]], idx_from_1: usize) -> Option<[u8; 32]> {
    if topics.first().copied() == Some(topic0) { topics.get(idx_from_1).copied() } else { topics.get(idx_from_1.checked_sub(1)?).copied() }
}

#[inline]
fn read_u128_word(data: &[u8], word_idx: usize) -> Option<u128> {
    let start = word_idx.checked_mul(32)?;
    let slice = data.get(start..start.checked_add(32)?)?;
    if slice[..16].iter().any(|&b| b != 0) {
        return Some(u128::MAX);
    }
    Some(u128::from_be_bytes(slice[16..32].try_into().ok()?))
}

fn hex_call_addr(sel: [u8; 4], addr: Address) -> String {
    let mut cd = [0u8; 36];
    cd[..4].copy_from_slice(&sel);
    cd[16..36].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_two_addr(sel: [u8; 4], a: Address, b: Address) -> String {
    let mut cd = [0u8; 68];
    cd[..4].copy_from_slice(&sel);
    cd[16..36].copy_from_slice(a.as_slice());
    cd[48..68].copy_from_slice(b.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_b32(sel: [u8; 4], id: B256) -> String {
    let mut cd = [0u8; 36];
    cd[..4].copy_from_slice(&sel);
    cd[4..36].copy_from_slice(id.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_b32_addr(sel: [u8; 4], id: B256, addr: Address) -> String {
    let mut cd = [0u8; 68];
    cd[..4].copy_from_slice(&sel);
    cd[4..36].copy_from_slice(id.as_slice());
    cd[48..68].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn parse_topic_b256(val: &Value) -> Option<B256> {
    let raw = discovery::hex_value(val)?;
    if raw.len() == 32 { Some(B256::from_slice(&raw)) } else { None }
}

fn parse_topic_addr(val: &Value) -> Option<Address> {
    let raw = discovery::hex_value(val)?;
    if raw.len() >= 20 { Some(Address::from_slice(&raw[raw.len() - 20..])) } else { None }
}

fn pow10_u256_local(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

async fn rpc_batch_http(client: &reqwest::Client, url: &str, reqs: Vec<(&'static str, Value)>, errors: &mut Vec<String>) -> Vec<Option<Value>> {
    let total = reqs.len();
    if total == 0 { return Vec::new(); }
    let mut chunks: Vec<(usize, Vec<(&'static str, Value)>)> = Vec::with_capacity(total / DISCOVERY_RPC_BATCH_SIZE + 1);
    let mut it = reqs.into_iter();
    let mut start = 0usize;
    loop {
        let chunk: Vec<_> = it.by_ref().take(DISCOVERY_RPC_BATCH_SIZE).collect();
        if chunk.is_empty() { break; }
        let len = chunk.len();
        chunks.push((start, chunk));
        start += len;
    }

    let results = stream::iter(chunks)
        .map(|(offset, chunk)| {
            let client = client.clone();
            let url = url.to_string();
            async move {
                let len = chunk.len();
                let payload: Vec<Value> = chunk
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (method, params))| json!({ "jsonrpc": "2.0", "id": idx, "method": method, "params": params }))
                    .collect();

                let resp = match client.post(&url).json(&payload).send().await {
                    Ok(r) => r,
                    Err(e) => return (offset, vec![None; len], Some(format!("http batch failed: {e}"))),
                };
                if !resp.status().is_success() {
                    let st = resp.status();
                    return (offset, vec![None; len], Some(format!("http status {st}")));
                }
                let body: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => return (offset, vec![None; len], Some(format!("json decode failed: {e}"))),
                };
                let mut out = vec![None; len];
                if let Some(arr) = body.as_array() {
                    for item in arr {
                        let Some(id) = item.get("id").and_then(Value::as_u64) else { continue };
                        let id = id as usize;
                        if id < len && item.get("error").is_none() {
                            out[id] = item.get("result").cloned();
                        }
                    }
                }
                (offset, out, None)
            }
        })
        .buffer_unordered(DISCOVERY_RPC_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let mut out = vec![None; total];
    for (offset, vals, err) in results {
        if let Some(e) = err {
            if errors.len() < 16 { errors.push(e); }
        }
        for (k, v) in vals.into_iter().enumerate() {
            if offset + k < total { out[offset + k] = v; }
        }
    }
    out
}

async fn discover_borrowers_async(
    url: String,
    head_block: u64,
    lookback_blocks: u64,
    oracle_feeds: Vec<OracleFeed>,
    mut morpho_markets: Vec<MorphoMarket>,
    comet_slots: Vec<CometCollateralSlot>,
) -> Result<FetchedDiscovery, String> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(30)).build().map_err(|e| format!("reqwest client build failed: {e}"))?;

    let mut out = FetchedDiscovery::default();
    let tag = format!("0x{head_block:x}");

    // ── Phase 1: Batch oracle + Comet + Morpho + dynamic Aave getReservesList() across all 4 pools ──
    let mut init_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, idx): 0=oracle, 1=comet, 2=morpho_market, 3=morpho_price, 6=aave_reserves_list
    let mut init_map: Vec<(u8, usize)> = Vec::new();

    for (i, f) in oracle_feeds.iter().enumerate() {
        if matches!(f.protocol, OracleProtocol::ChainlinkOcr2 | OracleProtocol::ChainlinkOcr1 | OracleProtocol::ChainlinkSvr) && f.proxy != Address::ZERO {
            init_reqs.push(("eth_call", json!([{ "to": f.proxy, "data": "0xfeaf968c" }, tag])));
            init_map.push((0, i));
        }
    }
    for (i, s) in comet_slots.iter().enumerate() {
        if s.active && s.comet != Address::ZERO {
            let cd = hex_call_addr(compound_v3::SEL_GET_COLLATERAL_RESERVES, s.collateral_asset);
            init_reqs.push(("eth_call", json!([{ "to": s.comet, "data": cd }, tag])));
            init_map.push((1, i));
        }
    }
    for (i, m) in morpho_markets.iter().enumerate() {
        if !m.id.is_zero() {
            let cd = hex_call_b32(morpho::SEL_MARKET, m.id);
            init_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
            init_map.push((2, i));
        }
        if m.oracle != Address::ZERO {
            init_reqs.push(("eth_call", json!([{ "to": m.oracle, "data": "0xa035b1fe" }, tag])));
            init_map.push((3, i));
        }
    }
    for (pi, cfg) in AAVE_POOL_CONFIGS.iter().enumerate() {
        init_reqs.push(("eth_call", json!([{ "to": cfg.pool, "data": "0xd1946dbc" }, tag])));
        init_map.push((6, pi));
    }

    let init_resps = rpc_batch_http(&client, &url, init_reqs, &mut out.errors).await;

    let mut morpho_tba = vec![0u128; morpho_markets.len()];
    let mut morpho_tbs = vec![0u128; morpho_markets.len()];
    let mut morpho_px = vec![U256::ZERO; morpho_markets.len()];
    let mut comet_reserves = vec![0u128; comet_slots.len()];
    let mut pool_reserve_addrs: Vec<Vec<Address>> = AAVE_POOL_CONFIGS
        .iter()
        .map(|_| aave_v3::AAVE_TOP_RESERVES.iter().map(|&(a, _, _, _)| a).collect())
        .collect();

    for ((kind, idx), resp_opt) in init_map.into_iter().zip(init_resps) {
        let Some(val) = resp_opt else { continue };
        let Some(raw) = discovery::hex_value(&val) else { continue };
        match kind {
            0 => if raw.len() >= 64 && (raw[32] & 0x80) == 0 {
                let ans = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                if ans > 0 { out.oracle_answers.push((idx, ans)); }
            },
            1 => if raw.len() >= 32 { comet_reserves[idx] = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16])); },
            2 => if raw.len() >= 128 {
                morpho_tba[idx] = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                morpho_tbs[idx] = u128::from_be_bytes(raw[112..128].try_into().unwrap_or([0u8; 16]));
            },
            3 => if raw.len() >= 32 { morpho_px[idx] = U256::from_be_slice(&raw[..32]); },
            6 => {
                let live = aave_v3::decode_reserves_list(&raw);
                if !live.is_empty() {
                    pool_reserve_addrs[idx] = live;
                }
            }
            _ => {}
        }
    }

    // Fetch reserve configs & oracle prices for ALL reserves discovered across Aave V3 Core, Spark, Prime, V2.
    let mut cfg_reqs: Vec<(&'static str, Value)> = Vec::new();
    let mut cfg_map: Vec<(u8, usize, usize)> = Vec::new();
    let mut pool_reserves: Vec<Vec<(Address, u8, u16, u16, u128)>> = Vec::with_capacity(AAVE_POOL_CONFIGS.len());
    for (pi, cfg) in AAVE_POOL_CONFIGS.iter().enumerate() {
        let mut rlist = Vec::with_capacity(pool_reserve_addrs[pi].len());
        for (ri, &asset) in pool_reserve_addrs[pi].iter().enumerate() {
            rlist.push((asset, 18u8, 8000u16, 10500u16, 0u128));
            cfg_reqs.push(("eth_call", json!([{ "to": cfg.data_provider, "data": hex_call_addr(aave_v3::SEL_GET_RESERVE_CONFIG_DATA, asset) }, tag])));
            cfg_map.push((0, pi, ri));
            cfg_reqs.push(("eth_call", json!([{ "to": cfg.oracle, "data": hex_call_addr(aave_v3::SEL_GET_ASSET_PRICE, asset) }, tag])));
            cfg_map.push((1, pi, ri));
        }
        pool_reserves.push(rlist);
    }
    let cfg_resps = rpc_batch_http(&client, &url, cfg_reqs, &mut out.errors).await;
    for ((kind, pi, ri), resp_opt) in cfg_map.into_iter().zip(cfg_resps) {
        let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) else { continue };
        match kind {
            0 if raw.len() >= 128 => {
                let dec = U256::from_be_slice(&raw[..32]).saturating_to::<u8>();
                let lt = U256::from_be_slice(&raw[64..96]).saturating_to::<u16>();
                let lb = U256::from_be_slice(&raw[96..128]).saturating_to::<u16>();
                if dec > 0 { pool_reserves[pi][ri].1 = dec; }
                if lt > 0 { pool_reserves[pi][ri].2 = lt; }
                if lb > 10_000 { pool_reserves[pi][ri].3 = lb; }
            }
            1 if raw.len() >= 32 => {
                pool_reserves[pi][ri].4 = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
            }
            _ => {}
        }
    }

    for i in 0..morpho_markets.len() {
        morpho_markets[i].total_borrow_assets = morpho_tba[i];
        morpho_markets[i].total_borrow_shares = morpho_tbs[i];
        morpho_markets[i].oracle_price_e36 = morpho_px[i];
        out.morpho_market_updates.push((i, morpho_tba[i], morpho_tbs[i], morpho_px[i]));
    }

    // ── Phase 2: Chunked eth_getLogs across ALL 4 Aave pools + ALL Morpho markets + Comets ──
    let from_block = head_block.saturating_sub(lookback_blocks);
    let mut watched_comets: Vec<Address> = Vec::new();
    for s in &comet_slots {
        if s.active && s.comet != Address::ZERO && !watched_comets.contains(&s.comet) {
            watched_comets.push(s.comet);
        }
    }
    if !watched_comets.contains(&COMET_USDC) { watched_comets.push(COMET_USDC); }
    if !watched_comets.contains(&COMET_WETH) { watched_comets.push(COMET_WETH); }

    let mut morpho_id_to_idx: HashMap<B256, u16> = HashMap::new();
    for (i, m) in morpho_markets.iter().enumerate() {
        if !m.id.is_zero() {
            morpho_id_to_idx.insert(m.id, i as u16);
        }
    }

    let aave_v3_topic = format!("{:#x}", aave_v3::TOPIC_BORROW);
    let aave_v2_topic = format!("{:#x}", aave_v3::TOPIC_V2_BORROW);
    let morpho_topic = format!("{:#x}", morpho::TOPIC_BORROW);
    let comet_topic = format!("{:#x}", compound_v3::TOPIC_WITHDRAW);

    let mut log_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, sub_idx): 0 = Aave pool index, 1 = Morpho (unfiltered for dynamic market discovery!), 2 = Comet index
    let mut log_map: Vec<(u8, usize)> = Vec::new();

    let mut cur = from_block;
    while cur <= head_block {
        let end = cur.saturating_add(DISCOVERY_LOG_CHUNK_BLOCKS.saturating_sub(1)).min(head_block);
        let fb = format!("0x{cur:x}");
        let tb = format!("0x{end:x}");

        for (pi, cfg) in AAVE_POOL_CONFIGS.iter().enumerate() {
            let topic = if cfg.is_v2 { &aave_v2_topic } else { &aave_v3_topic };
            log_reqs.push(("eth_getLogs", json!([{ "address": cfg.pool, "fromBlock": fb, "toBlock": tb, "topics": [topic] }])));
            log_map.push((0, pi));
        }

        // Unfiltered Morpho Borrow scan discovers active markets dynamically beyond the 16 seeds!
        log_reqs.push(("eth_getLogs", json!([{ "address": MORPHO_BLUE, "fromBlock": fb, "toBlock": tb, "topics": [morpho_topic] }])));
        log_map.push((1, 0));

        for (ci, &comet_addr) in watched_comets.iter().enumerate() {
            log_reqs.push(("eth_getLogs", json!([{ "address": comet_addr, "fromBlock": fb, "toBlock": tb, "topics": [comet_topic] }])));
            log_map.push((2, ci));
        }

        if end == head_block { break; }
        cur = end.saturating_add(1);
    }

    let log_resps = rpc_batch_http(&client, &url, log_reqs, &mut out.errors).await;

    let mut aave_users: Vec<(usize, Address)> = Vec::new();
    let mut aave_seen: HashSet<(usize, Address)> = HashSet::new();
    let mut morpho_raw_pairs: Vec<(B256, Address)> = Vec::new();
    let mut morpho_unknown_ids: Vec<B256> = Vec::new();
    let mut morpho_unknown_seen: HashSet<B256> = HashSet::new();
    let mut comet_users: Vec<Vec<Address>> = vec![Vec::new(); watched_comets.len()];
    let mut comet_seen: Vec<HashSet<Address>> = vec![HashSet::new(); watched_comets.len()];

    for ((kind, sub_idx), resp_opt) in log_map.into_iter().zip(log_resps).rev() {
        let Some(logs) = resp_opt.and_then(|v| v.as_array().cloned()) else { continue };
        match kind {
            0 => {
                out.aave_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    if topics.len() >= 3 {
                        if let Some(user) = parse_topic_addr(&topics[2]) {
                            if user != Address::ZERO && aave_seen.insert((sub_idx, user)) && aave_users.len() < DISCOVERY_MAX_USERS_CHECKED {
                                aave_users.push((sub_idx, user));
                            }
                        }
                    }
                }
            }
            1 => {
                out.morpho_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    if topics.len() >= 3 {
                        let Some(mid) = parse_topic_b256(&topics[1]) else { continue };
                        let Some(user) = parse_topic_addr(&topics[2]) else { continue };
                        if !morpho_id_to_idx.contains_key(&mid) && morpho_unknown_seen.insert(mid) && morpho_unknown_ids.len() < MAX_MORPHO_MARKETS {
                            morpho_unknown_ids.push(mid);
                        }
                        if user != Address::ZERO && morpho_raw_pairs.len() < DISCOVERY_MAX_USERS_CHECKED * 2 {
                            morpho_raw_pairs.push((mid, user));
                        }
                    }
                }
            }
            2 => {
                out.comet_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    if topics.len() >= 2 {
                        if let Some(src) = parse_topic_addr(&topics[1]) {
                            if src != Address::ZERO && comet_seen[sub_idx].insert(src) && comet_users[sub_idx].len() < 512 {
                                comet_users[sub_idx].push(src);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Hydrate dynamically discovered Morpho markets via idToMarketParams(id) + market(id) up to 64 markets.
    if !morpho_unknown_ids.is_empty() && morpho_markets.len() < MAX_MORPHO_MARKETS {
        let mut dm_reqs = Vec::with_capacity(morpho_unknown_ids.len() * 2);
        for &mid in &morpho_unknown_ids {
            dm_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": hex_call_b32(morpho::SEL_ID_TO_MARKET_PARAMS, mid) }, tag])));
            dm_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": hex_call_b32(morpho::SEL_MARKET, mid) }, tag])));
        }
        let dm_resps = rpc_batch_http(&client, &url, dm_reqs, &mut out.errors).await;
        let mut candidates: Vec<MorphoMarket> = Vec::new();
        for (k, &mid) in morpho_unknown_ids.iter().enumerate() {
            let p_raw = dm_resps.get(k * 2).and_then(|o| o.as_ref()).and_then(discovery::hex_value);
            let m_raw = dm_resps.get(k * 2 + 1).and_then(|o| o.as_ref()).and_then(discovery::hex_value);
            if let (Some(pr), Some(mr)) = (p_raw, m_raw) {
                if let Some(mut m) = morpho::decode_id_to_market_params(mid, &pr) {
                    if mr.len() >= 128 {
                        m.total_borrow_assets = u128::from_be_bytes(mr[80..96].try_into().unwrap_or([0u8; 16]));
                        m.total_borrow_shares = u128::from_be_bytes(mr[112..128].try_into().unwrap_or([0u8; 16]));
                    }
                    if m.total_borrow_assets > 0 {
                        candidates.push(m);
                    }
                }
            }
        }
        candidates.sort_by(|a, b| morpho::market_priority_score(b).cmp(&morpho::market_priority_score(a)));
        for m in candidates {
            if morpho_markets.len() >= MAX_MORPHO_MARKETS { break; }
            let idx = morpho_markets.len() as u16;
            morpho_id_to_idx.insert(m.id, idx);
            morpho_markets.push(m);
            out.discovered_morpho_markets.push(m);
        }
    }

    let mut morpho_pairs_ordered: Vec<(u16, Address)> = Vec::new();
    let mut morpho_seen: HashSet<(u16, Address)> = HashSet::new();
    for (mid, user) in morpho_raw_pairs {
        if let Some(&midx) = morpho_id_to_idx.get(&mid) {
            if morpho_seen.insert((midx, user)) && morpho_pairs_ordered.len() < DISCOVERY_MAX_USERS_CHECKED {
                morpho_pairs_ordered.push((midx, user));
            }
        }
    }

    // ── Phase 3: Batch-check multi-pool Aave accountData + Morpho position + Comet ──
    out.aave_borrowers_checked = aave_users.len();
    out.morpho_borrowers_checked = morpho_pairs_ordered.len();
    out.comet_borrowers_checked = comet_users.iter().map(Vec::len).sum();

    let mut check_reqs: Vec<(&'static str, Value)> = Vec::new();
    let mut check_map: Vec<(u8, usize, usize)> = Vec::new();

    for (i, &(pi, user)) in aave_users.iter().enumerate() {
        let cd = hex_call_addr(aave_v3::SEL_GET_USER_ACCOUNT_DATA, user);
        check_reqs.push(("eth_call", json!([{ "to": AAVE_POOL_CONFIGS[pi].pool, "data": cd }, tag])));
        check_map.push((0, i, pi));
    }
    for (i, &(midx, user)) in morpho_pairs_ordered.iter().enumerate() {
        let cd = hex_call_b32_addr(morpho::SEL_POSITION, morpho_markets[midx as usize].id, user);
        check_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
        check_map.push((1, i, 0));
    }
    for (ci, users) in comet_users.iter().enumerate() {
        let comet_addr = watched_comets[ci];
        for (ui, &user) in users.iter().enumerate() {
            check_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": hex_call_addr(compound_v3::SEL_IS_LIQUIDATABLE, user) }, tag])));
            check_map.push((2, ci, ui));
            check_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": hex_call_addr(compound_v3::SEL_BORROW_BALANCE_OF, user) }, tag])));
            check_map.push((3, ci, ui));
        }
    }

    let check_resps = rpc_batch_http(&client, &url, check_reqs, &mut out.errors).await;

    let mut aave_risky: Vec<(u128, u16, usize, Address)> = Vec::new();
    let mut morpho_scored: Vec<(u128, MorphoPosition)> = Vec::new();
    let mut comet_state: Vec<Vec<(Address, bool, u128)>> = comet_users.iter().map(|u| u.iter().map(|&addr| (addr, false, 0u128)).collect()).collect();

    for ((kind, i1, i2), resp_opt) in check_map.into_iter().zip(check_resps) {
        let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) else { continue };
        match kind {
            0 if raw.len() >= 192 => {
                let total_debt = U256::from_be_slice(&raw[32..64]);
                let liq_thresh = U256::from_be_slice(&raw[96..128]).saturating_to::<u16>();
                let hf = U256::from_be_slice(&raw[160..192]).saturating_to::<u128>();
                if !total_debt.is_zero() && hf > 0 && hf < DISCOVERY_AAVE_MAX_HF_WAD {
                    aave_risky.push((hf, liq_thresh, i2, aave_users[i1].1));
                }
            }
            1 if raw.len() >= 96 => {
                let borrow_shares = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                let collateral = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                if borrow_shares > 0 && collateral > 0 {
                    let (midx, borrower) = morpho_pairs_ordered[i1];
                    let pos = MorphoPosition { market_idx: midx, borrower, collateral, borrow_shares, active: true };
                    let hf = morpho::position_health_factor_wad(&morpho_markets[midx as usize], &pos);
                    morpho_scored.push((hf, pos));
                }
            }
            2 if raw.len() >= 32 && raw[31] != 0 => comet_state[i1][i2].1 = true,
            3 if raw.len() >= 32 => comet_state[i1][i2].2 = U256::from_be_slice(&raw[..32]).saturating_to::<u128>(),
            _ => {}
        }
    }

    morpho_scored.sort_unstable_by_key(|&(hf, _)| hf);
    out.morpho_positions = morpho_scored.into_iter().take(MAX_MORPHO_POSITIONS).map(|(_, p)| p).collect();

    aave_risky.sort_unstable_by_key(|&(hf, _, _, _)| hf);
    aave_risky.truncate(MAX_AAVE_POSITIONS);

    let mut comet_liq_users: Vec<(usize, Address)> = Vec::new();
    for (ci, entries) in comet_state.iter().enumerate() {
        for &(user, is_liq, borrow_bal) in entries {
            if borrow_bal > 0 { out.comet_active_borrowers += 1; }
            if is_liq { comet_liq_users.push((ci, user)); }
        }
    }

    // ── Phase 4: Hydrate Aave reserve balances across each pool's full reserve list + Comet ──
    let mut hyd_reqs: Vec<(&'static str, Value)> = Vec::new();
    let mut hyd_map: Vec<(u8, usize, usize)> = Vec::new();

    for (ri, &(_, _, pi, user)) in aave_risky.iter().enumerate() {
        let dp = AAVE_POOL_CONFIGS[pi].data_provider;
        for (ai, &(asset, _, _, _, _)) in pool_reserves[pi].iter().enumerate() {
            hyd_reqs.push(("eth_call", json!([{ "to": dp, "data": hex_call_two_addr(aave_v3::SEL_GET_USER_RESERVE_DATA, asset, user) }, tag])));
            hyd_map.push((0, ri, ai));
        }
    }
    for (lui, &(ci, user)) in comet_liq_users.iter().enumerate() {
        let comet_addr = watched_comets[ci];
        for (si, s) in comet_slots.iter().enumerate() {
            if s.active && s.comet == comet_addr {
                hyd_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": hex_call_two_addr(compound_v3::SEL_COLLATERAL_BALANCE_OF, user, s.collateral_asset) }, tag])));
                hyd_map.push((1, si, lui));
            }
        }
    }

    let hyd_resps = rpc_batch_http(&client, &url, hyd_reqs, &mut out.errors).await;
    let mut aave_best_coll: Vec<(U256, usize, u128)> = vec![(U256::ZERO, 0, 0); aave_risky.len()];
    let mut aave_best_debt: Vec<(U256, usize, u128)> = vec![(U256::ZERO, 0, 0); aave_risky.len()];
    let mut comet_best_absorb: Vec<(Address, u128)> = vec![(Address::ZERO, 0); comet_slots.len()];

    for ((kind, i1, i2), resp_opt) in hyd_map.into_iter().zip(hyd_resps) {
        let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) else { continue };
        match kind {
            0 if raw.len() >= 288 => {
                let pi = aave_risky[i1].2;
                let (_, dec, _, _, price) = pool_reserves[pi][i2];
                let scale = pow10_u256_local(dec);
                let atoken_bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                let stable_debt = U256::from_be_slice(&raw[32..64]).saturating_to::<u128>();
                let var_debt = U256::from_be_slice(&raw[64..96]).saturating_to::<u128>();
                let usage_as_coll = raw[287] != 0;
                if usage_as_coll && atoken_bal > 0 {
                    let v = U256::from(atoken_bal).saturating_mul(U256::from(price.max(1))) / scale;
                    if v > aave_best_coll[i1].0 { aave_best_coll[i1] = (v, i2, atoken_bal); }
                }
                let total_debt = stable_debt.saturating_add(var_debt);
                if total_debt > 0 {
                    let v = U256::from(total_debt).saturating_mul(U256::from(price.max(1))) / scale;
                    if v > aave_best_debt[i1].0 { aave_best_debt[i1] = (v, i2, total_debt); }
                }
            }
            1 if raw.len() >= 32 => {
                let coll_bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                if coll_bal > comet_best_absorb[i1].1 {
                    comet_best_absorb[i1] = (comet_liq_users[i2].1, coll_bal);
                }
            }
            _ => {}
        }
    }

    for (ri, &(hf_wad, acct_lt, pi, borrower)) in aave_risky.iter().enumerate() {
        let (_, ci, coll_bal) = aave_best_coll[ri];
        let (_, di, debt_bal) = aave_best_debt[ri];
        if coll_bal == 0 || debt_bal == 0 { continue; }
        let cfg = AAVE_POOL_CONFIGS[pi];
        let (coll_asset, coll_dec, coll_lt, coll_bonus, coll_px) = pool_reserves[pi][ci];
        let (debt_asset, debt_dec, _, _, debt_px) = pool_reserves[pi][di];
        out.aave_positions.push(AavePosition {
            pool: cfg.pool,
            is_v2: cfg.is_v2,
            borrower,
            collateral_asset: coll_asset,
            debt_asset,
            collateral_decimals: coll_dec,
            debt_decimals: debt_dec,
            collateral_balance: coll_bal,
            debt_balance: debt_bal,
            collateral_price_e8: coll_px,
            debt_price_e8: debt_px,
            liq_threshold_bps: if coll_lt > 0 { coll_lt } else { acct_lt },
            liq_bonus_bps: coll_bonus,
            account_hf_wad: hf_wad,
            active: true,
        });
    }

    for i in 0..comet_slots.len() {
        out.comet_slot_updates.push((i, comet_reserves[i], comet_best_absorb[i].0, comet_best_absorb[i].1));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PoolData, PoolEntry, PoolId, UniV2State, VenueKind};
    use crate::venues::ExactVenueMath;
    use alloy_primitives::address;
    use alloy_sol_types::SolCall;

    fn mock_v2_graph(token_a: Address, token_b: Address, res_a: u128, res_b: u128) -> Box<PoolGraph> {
        let mut g = PoolGraph::new_boxed();
        let ta = g.register_token(token_a, 18);
        let tb = g.register_token(token_b, 18);
        g.add_pool(PoolEntry {
            id: PoolId(0),
            kind: VenueKind::UniV2,
            address: address!("2222222222222222222222222222222222222222"),
            token0: ta,
            token1: tb,
            token0_addr: token_a,
            token1_addr: token_b,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: res_a, reserve1: res_b, fee_ppm: 3_000 }),
        });
        g
    }

    #[test]
    fn engine_scans_and_encodes_profitable_morpho_oracle_backrun() {
        let math = ExactVenueMath;
        let g = mock_v2_graph(oracle::TOKEN_WSTETH, addrs::WETH, 10_000 * morpho::WAD, 11_500 * morpho::WAD);
        let mut eng = LiquidationEngine::mainnet_default();
        let scale_e36 = U256::from(morpho::WAD) * U256::from(morpho::WAD);
        eng.morpho_markets[0].oracle_price_e36 = scale_e36 * U256::from(115u64) / U256::from(100u64);
        eng.morpho_markets[0].total_borrow_assets = 1_000 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 1_000 * morpho::WAD;
        eng.upsert_morpho_position(MorphoPosition {
            market_idx: 0,
            borrower: address!("abcdefabcdefabcdefabcdefabcdefabcdefabcd"),
            collateral: 10 * morpho::WAD,
            borrow_shares: 10_600_000_000_000_000_000,
            active: true,
        });

        let mut cands = Vec::new();
        assert_eq!(eng.scan_tob(&g, &math, 1_000_000_000, &mut cands), 0);

        let upd = OracleUpdate {
            protocol: OracleProtocol::ChainlinkOcr2,
            feed_addr: address!("716BB759A5f6faCdfF9190197799F0996D569037"),
            proxy_addr: address!("86392dC19c0b719886221c78AB11eb8Cf5c52812"),
            asset: oracle::TOKEN_WSTETH,
            decimals: 18,
            tx_hash: B256::repeat_byte(0x77),
            old_answer: 115 * morpho::WAD / 100,
            new_answer: 110 * morpho::WAD / 100,
            price_delta_bps: -434,
        };
        let n = eng.scan_oracle_backrun(&upd, &g, &math, 1_000_000_000, &mut cands);
        assert_eq!(n, 1);
        assert_eq!(cands[0].protocol, LiqProtocol::MorphoBlue);
        assert_eq!(cands[0].triggered_by_oracle, Some(B256::repeat_byte(0x77)));
        let cd = cands[0].encode_calldata(U256::from(1u64), 8500);
        assert!(cd.len() > 200);
    }

    #[test]
    fn morpho_scales_to_64_markets_and_2048_positions_with_hf_eviction() {
        let mut eng = LiquidationEngine::mainnet_default();
        assert_eq!(MAX_MORPHO_MARKETS, 64);
        assert_eq!(MAX_MORPHO_POSITIONS, 2048);
        assert_eq!(MAX_LIQ_SWAP_STEPS, 4);

        // Add 50 dynamic markets (16 seeds + 48 fit = 64 cap; higher-debt dynamic market evicts lowest-priority)
        for i in 0..50u64 {
            let mut ob = [0u8; 20];
            ob[12..20].copy_from_slice(&(i + 1).to_be_bytes());
            let oracle_addr = Address::from(ob);
            let m = MorphoMarket {
                id: MorphoMarket::compute_id(oracle::TOKEN_USDC, oracle::TOKEN_WETH, oracle_addr, morpho::MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000),
                loan_token: oracle::TOKEN_USDC,
                collateral_token: oracle::TOKEN_WETH,
                oracle: oracle_addr,
                irm: morpho::MORPHO_ADAPTIVE_IRM,
                lltv_wad: 860_000_000_000_000_000,
                oracle_price_e36: U256::ZERO,
                total_borrow_assets: ((i + 1) as u128) * 1_000_000_000_000, // $1M..$50M
                total_borrow_shares: ((i + 1) as u128) * 1_000_000_000_000,
            };
            let _ = eng.add_morpho_market(m);
        }
        assert_eq!(eng.morpho_markets().len(), 64);

        let scale_e36 = U256::from(morpho::WAD) * U256::from(morpho::WAD);
        eng.morpho_markets[0].oracle_price_e36 = scale_e36;
        eng.morpho_markets[0].total_borrow_assets = 10_000 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 10_000 * morpho::WAD;

        // Insert 2,100 Morpho positions; verify cap=2048 retains the 2048 lowest-HF positions.
        for i in 0..2_100u64 {
            let mut ab = [0u8; 20];
            ab[12..20].copy_from_slice(&(i + 1).to_be_bytes());
            let coll = ((2_111 - i) as u128) * morpho::WAD;
            eng.upsert_morpho_position(MorphoPosition {
                market_idx: 0,
                borrower: Address::from(ab),
                collateral: coll,
                borrow_shares: 10 * morpho::WAD,
                active: true,
            });
        }
        assert_eq!(eng.morpho_positions().len(), 2048);
        let max_kept_coll = eng.morpho_positions().iter().map(|p| p.collateral).max().unwrap();
        assert_eq!(max_kept_coll, (12 + 2047) * morpho::WAD);
    }

    #[test]
    fn four_hop_swap_route_finds_exotic_collateral_path() {
        let math = ExactVenueMath;
        let mut g = PoolGraph::new_boxed();
        let t0 = Address::repeat_byte(0x01);
        let t1 = Address::repeat_byte(0x02);
        let t2 = Address::repeat_byte(0x03);
        let t3 = Address::repeat_byte(0x04);
        let t4 = Address::repeat_byte(0x05);
        let tids = [
            g.register_token(t0, 18),
            g.register_token(t1, 18),
            g.register_token(t2, 18),
            g.register_token(t3, 18),
            g.register_token(t4, 18),
        ];
        let addrs_arr = [t0, t1, t2, t3, t4];
        for i in 0..4usize {
            g.add_pool(PoolEntry {
                id: PoolId(i as u16),
                kind: VenueKind::UniV2,
                address: Address::repeat_byte(0x40 + i as u8),
                token0: tids[i],
                token1: tids[i + 1],
                token0_addr: addrs_arr[i],
                token1_addr: addrs_arr[i + 1],
                active: true,
                data: PoolData::UniV2(UniV2State {
                    reserve0: 10_000 * morpho::WAD,
                    reserve1: 10_000 * morpho::WAD,
                    fee_ppm: 3_000,
                }),
            });
        }
        let (steps, len, out) = find_best_swap_route(&g, &math, t0, t4, U256::from(morpho::WAD))
            .expect("must find 4-hop route");
        assert_eq!(len, 4);
        assert_eq!(steps[0].token_in, t0);
        assert_eq!(steps[3].token_out, t4);
        assert!(out > U256::from(900_000_000_000_000_000u128));
    }

    #[test]
    fn engine_end_to_end_scans_spark_v2_fluid_llamalend_euler_clipper_and_firepit() {
        let math = ExactVenueMath;
        // Build multi-token graph: WETH <-> USDC (3000), WETH <-> DAI (3000), WETH <-> crvUSD (3000), WETH <-> UNI (400 UNI/WETH)
        let mut g = PoolGraph::new_boxed();
        let weth = g.register_token(oracle::TOKEN_WETH, 18);
        let usdc = g.register_token(oracle::TOKEN_USDC, 6);
        let dai = g.register_token(oracle::TOKEN_DAI, 18);
        let crvusd = g.register_token(oracle::TOKEN_CRVUSD, 18);
        let uni = g.register_token(oracle::TOKEN_UNI, 18);

        g.add_pool(PoolEntry {
            id: PoolId(0), kind: VenueKind::UniV2, address: Address::repeat_byte(0x51),
            token0: weth, token1: usdc, token0_addr: oracle::TOKEN_WETH, token1_addr: oracle::TOKEN_USDC, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000 * morpho::WAD, reserve1: 30_000_000_000_000, fee_ppm: 500 }),
        });
        g.add_pool(PoolEntry {
            id: PoolId(1), kind: VenueKind::UniV2, address: Address::repeat_byte(0x52),
            token0: weth, token1: dai, token0_addr: oracle::TOKEN_WETH, token1_addr: oracle::TOKEN_DAI, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000 * morpho::WAD, reserve1: 30_000_000 * morpho::WAD, fee_ppm: 500 }),
        });
        g.add_pool(PoolEntry {
            id: PoolId(2), kind: VenueKind::UniV2, address: Address::repeat_byte(0x53),
            token0: weth, token1: crvusd, token0_addr: oracle::TOKEN_WETH, token1_addr: oracle::TOKEN_CRVUSD, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000 * morpho::WAD, reserve1: 30_000_000 * morpho::WAD, fee_ppm: 500 }),
        });
        g.add_pool(PoolEntry {
            id: PoolId(3), kind: VenueKind::UniV2, address: Address::repeat_byte(0x54),
            token0: weth, token1: uni, token0_addr: oracle::TOKEN_WETH, token1_addr: oracle::TOKEN_UNI, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000 * morpho::WAD, reserve1: 4_000_000 * morpho::WAD, fee_ppm: 3_000 }),
        });

        let mut eng = LiquidationEngine::mainnet_default();
        eng.set_timestamp(1_700_001_500);

        // 1) Spark position (underwater)
        eng.upsert_aave_position(AavePosition {
            pool: SPARK_POOL, is_v2: false, borrower: Address::repeat_byte(0xA1),
            collateral_asset: oracle::TOKEN_WETH, debt_asset: oracle::TOKEN_DAI,
            collateral_decimals: 18, debt_decimals: 18,
            collateral_balance: 10 * aave_v3::WAD, debt_balance: 26_000 * aave_v3::WAD,
            collateral_price_e8: 3_000_0000_0000, debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8250, liq_bonus_bps: 10500, account_hf_wad: 0, active: true,
        });

        // 2) Aave V2 position (underwater)
        eng.upsert_aave_position(AavePosition {
            pool: AAVE_V2_POOL, is_v2: true, borrower: Address::repeat_byte(0xA2),
            collateral_asset: oracle::TOKEN_WETH, debt_asset: oracle::TOKEN_USDC,
            collateral_decimals: 18, debt_decimals: 6,
            collateral_balance: 10 * aave_v3::WAD, debt_balance: 26_000_000_000,
            collateral_price_e8: 3_000_0000_0000, debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8250, liq_bonus_bps: 10500, account_hf_wad: 0, active: true,
        });

        // 3) Fluid ETH/USDC vault (underwater branch)
        eng.fluid_vaults[0].oracle_price_e27 = U256::from(3_000_000_000_000_000_000u128);
        eng.fluid_vaults[0].branch.branch_col = 10 * fluid::WAD;
        eng.fluid_vaults[0].branch.branch_debt = 26_000_000_000;

        // 4) Curve Llamalend WETH/crvUSD position (health < 0)
        eng.llamalend_controllers[2].oracle_price_e18 = 3_000 * llamalend::WAD;
        eng.upsert_llamalend_position(LlamalendPosition {
            controller_idx: 2, user: Address::repeat_byte(0xA3),
            collateral_y: 5 * llamalend::WAD, stablecoin_x: 6_000 * llamalend::WAD, debt: 20_500 * llamalend::WAD,
            health_wad: 0, has_cached_health: false, tokens_to_liquidate: 0, active: true,
        });

        // 5) Euler V2 position (reverse-Dutch discount ~5.19%)
        eng.upsert_euler_position(EulerV2Position {
            evc: EULER_V2_EVC,
            liability_vault: Address::repeat_byte(0xE1), collateral_vault: Address::repeat_byte(0xE2),
            violator: Address::repeat_byte(0xA4),
            debt_token: oracle::TOKEN_USDC, col_token: oracle::TOKEN_WETH,
            debt_decimals: 6, col_decimals: 18,
            debt_assets: 26_000_000_000, debt_shares: 26_000_000_000,
            total_borrows: 260_000_000_000, total_borrow_shares: 260_000_000_000,
            col_shares: 10 * euler_v2::WAD, col_assets: 10 * euler_v2::WAD,
            debt_price_e18: euler_v2::WAD, col_price_e18: 2_900 * euler_v2::WAD,
            liq_ltv_bps: 8500, max_discount_bps: 1500, cool_off_secs: 1, last_status_check_ts: 1_700_000_000, active: true,
        });

        // 6) Sky Clipper ETH-A sale crossed below $3,000 spot
        eng.upsert_clipper_sale(ClipperSale {
            market_idx: 0, auction_id: 77,
            tab_rad: U256::from(45_000u64) * U256::from(sky_clipper::WAD) * U256::from(sky_clipper::RAY),
            lot_wad: U256::from(20 * sky_clipper::WAD),
            usr: Address::repeat_byte(0xA5), tic: 1_700_000_000,
            top_ray: U256::from(3_300u64) * U256::from(sky_clipper::RAY), active: true,
        });

        // 7) Uniswap Firepit with 12 WETH in TokenJar vs 4,000 UNI = 10 WETH
        eng.firepit.update_price_weth(oracle::TOKEN_UNI, 2_500_000_000_000_000);
        eng.firepit.update_jar_balance(oracle::TOKEN_WETH, 12 * firepit::WAD);

        let mut cands = Vec::new();
        let n = eng.scan_tob(&g, &math, 1_000_000_000, &mut cands);
        assert!(n >= 7, "expected all 7 new verticals to emit candidates, got {n}");

        let protos: HashSet<LiqProtocol> = cands.iter().map(|c| c.protocol).collect();
        for expected in [
            LiqProtocol::Spark,
            LiqProtocol::AaveV2,
            LiqProtocol::FluidVault,
            LiqProtocol::Llamalend,
            LiqProtocol::EulerV2,
            LiqProtocol::SkyClipper,
            LiqProtocol::UniswapFirepit,
        ] {
            assert!(protos.contains(&expected), "missing candidate for {expected:?}");
        }

        // Verify every single candidate encodes valid FlashLiquidator V2 calldata matching exact selectors!
        for c in &cands {
            let cd = c.encode_calldata(U256::from(1_000_000_000_000u64), 8_500);
            let expected_sel = match c.protocol {
                LiqProtocol::Spark | LiqProtocol::AaveV3Prime => abi::executeAaveV3PoolLiquidationCall::SELECTOR,
                LiqProtocol::AaveV2 => abi::executeAaveV2LiquidationCall::SELECTOR,
                LiqProtocol::FluidVault => abi::executeFluidLiquidationCall::SELECTOR,
                LiqProtocol::Llamalend => abi::executeLlamalendLiquidationCall::SELECTOR,
                LiqProtocol::EulerV2 => abi::executeEulerV2LiquidationCall::SELECTOR,
                LiqProtocol::SkyClipper => abi::executeSkyClipperLiquidationCall::SELECTOR,
                LiqProtocol::UniswapFirepit => abi::executeFirepitReleaseCall::SELECTOR,
                _ => continue,
            };
            assert_eq!(&cd[..4], &expected_sel, "selector mismatch for {:?}", c.protocol);
        }
    }

    #[test]
    fn apply_block_logs_tracks_morpho_aave_and_comet_incrementally() {
        let mut eng = LiquidationEngine::mainnet_default();
        let market_id = eng.morpho_markets[0].id;
        eng.morpho_markets[0].total_borrow_assets = 100 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 100 * morpho::WAD;

        let borrower = address!("1111111111111111111111111111111111111111");
        eng.upsert_morpho_position(MorphoPosition { market_idx: 0, borrower, collateral: 10 * morpho::WAD, borrow_shares: 5 * morpho::WAD, active: true });
        eng.upsert_aave_position(AavePosition {
            pool: AAVE_V3_POOL, is_v2: false, borrower,
            collateral_asset: oracle::TOKEN_WETH, debt_asset: oracle::TOKEN_USDC,
            collateral_decimals: 18, debt_decimals: 6,
            collateral_balance: 10 * aave_v3::WAD, debt_balance: 10_000_000_000,
            collateral_price_e8: 2000_0000_0000, debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8400, liq_bonus_bps: 10500, account_hf_wad: 1_500_000_000_000_000_000, active: true,
        });

        let mut borrower_topic = [0u8; 32];
        borrower_topic[12..32].copy_from_slice(borrower.as_slice());
        let mut usdc_topic = [0u8; 32];
        usdc_topic[12..32].copy_from_slice(oracle::TOKEN_USDC.as_slice());
        let mut weth_topic = [0u8; 32];
        weth_topic[12..32].copy_from_slice(oracle::TOKEN_WETH.as_slice());

        let mut m_data = vec![0u8; 96];
        m_data[48..64].copy_from_slice(&(2 * morpho::WAD).to_be_bytes());
        m_data[80..96].copy_from_slice(&(2 * morpho::WAD).to_be_bytes());
        let mut a_data = vec![0u8; 64];
        a_data[48..64].copy_from_slice(&5_000_000_000u128.to_be_bytes());
        let mut c_data = vec![0u8; 64];
        c_data[16..32].copy_from_slice(&(3 * compound_v3::WAD).to_be_bytes());

        let logs = vec![
            (MORPHO_BLUE, morpho::TOPIC_BORROW.0, vec![morpho::TOPIC_BORROW.0, market_id.0, borrower_topic, borrower_topic], m_data),
            (AAVE_V3_POOL, aave_v3::TOPIC_BORROW.0, vec![aave_v3::TOPIC_BORROW.0, usdc_topic, borrower_topic], a_data),
            (COMET_USDC, compound_v3::TOPIC_ABSORB_COLLATERAL.0, vec![compound_v3::TOPIC_ABSORB_COLLATERAL.0, borrower_topic, borrower_topic, weth_topic], c_data),
        ];

        assert_eq!(eng.apply_block_logs(&logs), 3);
        assert_eq!(eng.morpho_markets()[0].total_borrow_assets, 102 * morpho::WAD);
        assert_eq!(eng.morpho_positions()[0].borrow_shares, 7 * morpho::WAD);
        assert_eq!(eng.aave_positions()[0].debt_balance, 15_000_000_000);
        assert_eq!(eng.aave_positions()[0].account_hf_wad, 0);
        assert_eq!(eng.comet_slots()[0].protocol_reserves, 3 * compound_v3::WAD);
    }

    #[test]
    fn two_hop_route_does_not_evict_low_decimal_hub() {
        let math = ExactVenueMath;
        let mut g = PoolGraph::new_boxed();
        let tok_in = Address::repeat_byte(0xA1);
        let tok_out = Address::repeat_byte(0xA2);
        let low_dec_hub = Address::repeat_byte(0xB0);
        let tid_in = g.register_token(tok_in, 18);
        let tid_out = g.register_token(tok_out, 18);
        let tid_low = g.register_token(low_dec_hub, 6);
        let mut next_id = 0u16;
        for i in 0u8..10 {
            let decoy = Address::repeat_byte(0xC0 + i);
            let tid_d = g.register_token(decoy, 18);
            g.add_pool(PoolEntry {
                id: PoolId(next_id), kind: VenueKind::UniV2, address: Address::repeat_byte(0x10 + i),
                token0: tid_in, token1: tid_d, token0_addr: tok_in, token1_addr: decoy, active: true,
                data: PoolData::UniV2(UniV2State { reserve0: 10_000 * 10u128.pow(18), reserve1: 10_000_000_000 * 10u128.pow(18), fee_ppm: 3_000 }),
            });
            next_id += 1;
            g.add_pool(PoolEntry {
                id: PoolId(next_id), kind: VenueKind::UniV2, address: Address::repeat_byte(0x20 + i),
                token0: tid_d, token1: tid_out, token0_addr: decoy, token1_addr: tok_out, active: true,
                data: PoolData::UniV2(UniV2State { reserve0: 10_000_000_000 * 10u128.pow(18), reserve1: 1_000 * 10u128.pow(18), fee_ppm: 3_000 }),
            });
            next_id += 1;
        }
        g.add_pool(PoolEntry {
            id: PoolId(next_id), kind: VenueKind::UniV2, address: Address::repeat_byte(0x31),
            token0: tid_in, token1: tid_low, token0_addr: tok_in, token1_addr: low_dec_hub, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000 * 10u128.pow(18), reserve1: 10_000_000 * 10u128.pow(6), fee_ppm: 3_000 }),
        });
        next_id += 1;
        g.add_pool(PoolEntry {
            id: PoolId(next_id), kind: VenueKind::UniV2, address: Address::repeat_byte(0x32),
            token0: tid_low, token1: tid_out, token0_addr: low_dec_hub, token1_addr: tok_out, active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 10_000_000 * 10u128.pow(6), reserve1: 50_000 * 10u128.pow(18), fee_ppm: 3_000 }),
        });
        let (steps, len, out) = find_best_swap_route(&g, &math, tok_in, tok_out, U256::from(10u128.pow(18)))
            .expect("expected 2-hop route via 6-dec hub");
        assert_eq!(len, 2);
        assert_eq!(steps[0].token_out, low_dec_hub);
        assert!(out > U256::from(4u128 * 10u128.pow(18)), "expected ~4.97e18 out, got {out}");
    }
}
