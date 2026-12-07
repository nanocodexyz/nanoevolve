//! Fixed-capacity, Copy/flat-array core types for zero-allocation hot-path planning.

use crate::limits::*;
use alloy_primitives::{Address, U256};
use serde::{Deserialize, Serialize};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VenueKind {
    UniV2 = 0,
    UniV3 = 1,
    AlgebraV3 = 2,
    Solidly = 3,
    Erc4626 = 4,
    HyperCoreSpot = 5,
    HyperCorePerp = 6,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenId(pub u16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolId(pub u16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickEntry {
    pub tick: i32,
    pub liquidity_net: i128,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct UniV2State {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee_ppm: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct UniV3State {
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    pub tick_spacing: i32,
    pub tick_count: u16,
    pub ticks: [TickEntry; MAX_TICKS_PER_POOL],
}

impl Default for UniV3State {
    fn default() -> Self {
        Self {
            sqrt_price_x96: U256::ZERO,
            liquidity: 0,
            tick: 0,
            fee_ppm: 3000,
            tick_spacing: 60,
            tick_count: 0,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        }
    }
}

/// AlgebraV3 state: like UniV3 but with dynamic fee from globalState.
#[derive(Clone, Copy, Debug)]
pub struct AlgebraV3State {
    pub v3: UniV3State,
    /// Dynamic fee in ppm, read from globalState().
    pub dynamic_fee_ppm: u32,
}

impl Default for AlgebraV3State {
    fn default() -> Self {
        Self { v3: UniV3State::default(), dynamic_fee_ppm: 3000 }
    }
}

/// Solidly pair state.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct SolidlyState {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee_ppm: u32,
    pub stable: bool,
    pub decimals0: u8,
    pub decimals1: u8,
}

/// ERC-4626 vault state.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Erc4626State {
    pub total_assets: u128,
    pub total_supply: u128,
    pub deposit_enabled: bool,
    pub redeem_enabled: bool,
}

impl Erc4626State {
    pub fn can_deposit(&self) -> bool { self.deposit_enabled && self.total_supply > 0 }
    pub fn can_redeem(&self) -> bool { self.redeem_enabled && self.total_supply > 0 && self.total_assets > 0 }
}

/// HyperCore L2 order book level.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct BookLevel {
    pub px_raw: u64,
    pub sz_raw: u64,
}

/// HyperCore spot market state.
#[derive(Clone, Copy, Debug)]
pub struct HyperCoreSpotState {
    pub pair_index: u32,
    pub bid_count: u16,
    pub ask_count: u16,
    pub bids: [BookLevel; MAX_BOOK_LEVELS],
    pub asks: [BookLevel; MAX_BOOK_LEVELS],
    pub taker_fee_bps: u16,
    pub l1_block_number: u64,
    pub mid_px_raw: u64,
    pub base_decimals: u8,
    pub quote_decimals: u8,
}

impl Default for HyperCoreSpotState {
    fn default() -> Self {
        Self {
            pair_index: 0,
            bid_count: 0,
            ask_count: 0,
            bids: [BookLevel::default(); MAX_BOOK_LEVELS],
            asks: [BookLevel::default(); MAX_BOOK_LEVELS],
            taker_fee_bps: 10,
            l1_block_number: 0,
            mid_px_raw: 0,
            base_decimals: 18,
            quote_decimals: 6,
        }
    }
}

/// HyperCore perp market state.
#[derive(Clone, Copy, Debug)]
pub struct HyperCorePerpState {
    pub pair_index: u32,
    pub bid_count: u16,
    pub ask_count: u16,
    pub bids: [BookLevel; MAX_BOOK_LEVELS],
    pub asks: [BookLevel; MAX_BOOK_LEVELS],
    pub taker_fee_bps: u16,
    pub mark_px_raw: u64,
    pub oracle_px_raw: u64,
    pub funding_rate_bps: i32,
    pub base_decimals: u8,
    pub quote_decimals: u8,
}

impl Default for HyperCorePerpState {
    fn default() -> Self {
        Self {
            pair_index: 0,
            bid_count: 0,
            ask_count: 0,
            bids: [BookLevel::default(); MAX_BOOK_LEVELS],
            asks: [BookLevel::default(); MAX_BOOK_LEVELS],
            taker_fee_bps: 35,
            mark_px_raw: 0,
            oracle_px_raw: 0,
            funding_rate_bps: 0,
            base_decimals: 18,
            quote_decimals: 6,
        }
    }
}

/// Pool state: tagged union of all venue types.
#[derive(Clone, Copy, Debug)]
pub enum PoolData {
    UniV2(UniV2State),
    UniV3(UniV3State),
    AlgebraV3(AlgebraV3State),
    Solidly(SolidlyState),
    Erc4626(Erc4626State),
    HyperCoreSpot(HyperCoreSpotState),
    HyperCorePerp(HyperCorePerpState),
}

impl Default for PoolData {
    fn default() -> Self {
        Self::UniV2(UniV2State::default())
    }
}

impl PoolData {
    pub fn kind(&self) -> VenueKind {
        match self {
            Self::UniV2(_) => VenueKind::UniV2,
            Self::UniV3(_) => VenueKind::UniV3,
            Self::AlgebraV3(_) => VenueKind::AlgebraV3,
            Self::Solidly(_) => VenueKind::Solidly,
            Self::Erc4626(_) => VenueKind::Erc4626,
            Self::HyperCoreSpot(_) => VenueKind::HyperCoreSpot,
            Self::HyperCorePerp(_) => VenueKind::HyperCorePerp,
        }
    }
}

/// Per-pool entry in the graph.
#[derive(Clone, Copy, Debug, Default)]
pub struct PoolEntry {
    pub address: Address,
    pub token0: TokenId,
    pub token1: TokenId,
    pub data: PoolData,
}

/// Per-token entry.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokenEntry {
    pub address: Address,
    pub decimals: u8,
    pub symbol: [u8; 8],
    pub symbol_len: u8,
}

/// L1 state from L1Read precompiles.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct L1State {
    pub block_number: u64,
    pub spot_107_px_raw: u64,
    pub bbo_10107_bid_raw: u64,
    pub bbo_10107_ask_raw: u64,
}

/// Block context for the planner.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlockContext {
    pub number: u64,
    pub timestamp: u64,
    pub base_fee_wei: u64,
    pub gas_limit: u64,
    pub is_big_block: bool,
    pub l1: L1State,
}

/// A planned route for execution.
#[derive(Clone, Debug, Default)]
pub struct PlannedRoute {
    pub edges: [u16; MAX_HOPS],
    pub hop_count: usize,
    pub amount_in: U256,
    pub expected_out: U256,
    pub gas_estimate: u64,
    pub is_cross_domain: bool,
}

/// Plan output from the search.
#[derive(Clone, Debug, Default)]
pub struct PlanOutput {
    pub route_count: usize,
    pub routes: [PlannedRoute; MAX_CYCLES_PER_PLAN],
    pub total_profit_wei: i128,
    pub plan_time_us: u64,
}
