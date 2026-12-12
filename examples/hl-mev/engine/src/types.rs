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
    Hip2Hyperliquidity = 7,
    Hip3Perp = 8,
    Hip4Outcome = 9,
    Quoted = 10,
}

/// Known Hyperliquid HIP-3 builder-deployed perpetual DEXs on mainnet.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Hip3DexId {
    #[default]
    Native = 0,
    Xyz = 1,
    Flx = 2,
    Vntl = 3,
    Hyna = 4,
    Km = 5,
    Abcd = 6,
    Cash = 7,
    Para = 8,
    Mkts = 9,
    Io = 10,
}

impl Hip3DexId {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "" | "native" => Some(Self::Native),
            "xyz" => Some(Self::Xyz),
            "flx" => Some(Self::Flx),
            "vntl" => Some(Self::Vntl),
            "hyna" => Some(Self::Hyna),
            "km" => Some(Self::Km),
            "abcd" => Some(Self::Abcd),
            "cash" => Some(Self::Cash),
            "para" => Some(Self::Para),
            "mkts" => Some(Self::Mkts),
            "io" => Some(Self::Io),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Xyz => "xyz",
            Self::Flx => "flx",
            Self::Vntl => "vntl",
            Self::Hyna => "hyna",
            Self::Km => "km",
            Self::Abcd => "abcd",
            Self::Cash => "cash",
            Self::Para => "para",
            Self::Mkts => "mkts",
            Self::Io => "io",
        }
    }

    pub const fn dex_index(self) -> u32 {
        self as u32
    }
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

/// HIP-2 Hyperliquidity deterministic protocol range MM state.
/// 0.3% (30 bps) geometric grid spacing, 3-second tick updates, deterministic bid/ask inventory.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Hip2HyperliquidityState {
    pub spot_pair_index: u32,
    pub token_index: u32,
    /// Reference price in 1e-6 USD per base token.
    pub ref_px_raw: u64,
    /// Geometric grid step in bps (default 30 = 0.3%).
    pub grid_spacing_bps: u16,
    /// Deterministic rebalance cadence in seconds (default 3s).
    pub tick_interval_secs: u16,
    /// Timestamp of last 3-second grid tick update.
    pub last_tick_unix: u64,
    /// Number of active grid levels per side (<= MAX_HIP2_LEVELS).
    pub n_orders: u16,
    /// Base token size per grid level in 1e-6 human base units.
    pub order_sz_raw: u64,
    /// Remaining base token inventory available on ask ladder (1e-6 human base).
    pub base_inventory_raw: u64,
    /// Remaining quote (USDC) inventory available on bid ladder (1e-6 human quote).
    pub quote_inventory_raw: u64,
    /// Taker fee in bps.
    pub taker_fee_bps: u16,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    pub active: bool,
}

impl Default for Hip2HyperliquidityState {
    fn default() -> Self {
        Self {
            spot_pair_index: 0,
            token_index: 0,
            ref_px_raw: 0,
            grid_spacing_bps: HIP2_DEFAULT_GRID_BPS,
            tick_interval_secs: HIP2_DEFAULT_TICK_SECS,
            last_tick_unix: 0,
            n_orders: 16,
            order_sz_raw: 1_000_000,
            base_inventory_raw: 0,
            quote_inventory_raw: 0,
            taker_fee_bps: 4,
            base_decimals: 18,
            quote_decimals: 6,
            active: true,
        }
    }
}

/// HIP-3 Builder-Deployed Perpetual market state (zero-alloc flat L2 book + oracle/funding/OI cap).
#[derive(Clone, Copy, Debug)]
pub struct Hip3PerpState {
    pub dex_id: Hip3DexId,
    /// Global HIP-3 asset index (100_000 + dex_idx * 10_000 + local_idx).
    pub asset_idx: u32,
    /// Canonical underlying symbol ID so xyz:AAPL / km:AAPL / io:AAPL and xyz:SP500 / flx:USA500 / mkts:US500 link automatically.
    pub canonical_id: u32,
    pub symbol: [u8; 16],
    pub symbol_len: u8,
    pub bid_count: u16,
    pub ask_count: u16,
    pub bids: [BookLevel; MAX_BOOK_LEVELS],
    pub asks: [BookLevel; MAX_BOOK_LEVELS],
    pub taker_fee_bps: u16,
    /// Mark price in 1e-6 USD.
    pub mark_px_raw: u64,
    /// Oracle price in 1e-6 USD.
    pub oracle_px_raw: u64,
    /// Hourly funding rate scaled by 1e8 (e.g. 0.00000625 -> 625).
    pub funding_rate_e8: i32,
    /// Current open interest in 1e-6 base units.
    pub oi_raw: u64,
    /// Streaming OI cap in 1e-6 base units (0 = uncapped).
    pub oi_cap_raw: u64,
    /// 24h notional volume in USD cents (1e-2 USD).
    pub day_ntl_vlm_usd_e2: u64,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    /// Builder-DEX halt / oracle freeze flag.
    pub halted: bool,
}

impl Default for Hip3PerpState {
    fn default() -> Self {
        Self {
            dex_id: Hip3DexId::Xyz,
            asset_idx: HIP3_ASSET_BASE_IDX,
            canonical_id: 0,
            symbol: [0u8; 16],
            symbol_len: 0,
            bid_count: 0,
            ask_count: 0,
            bids: [BookLevel::default(); MAX_BOOK_LEVELS],
            asks: [BookLevel::default(); MAX_BOOK_LEVELS],
            taker_fee_bps: 5,
            mark_px_raw: 0,
            oracle_px_raw: 0,
            funding_rate_e8: 0,
            oi_raw: 0,
            oi_cap_raw: 0,
            day_ntl_vlm_usd_e2: 0,
            base_decimals: 8,
            quote_decimals: 6,
            halted: false,
        }
    }
}

/// HIP-4 Outcome / Event market state (Yes L2 book + No L2 book + optional perp barrier).
#[derive(Clone, Copy, Debug)]
pub struct Hip4OutcomeState {
    pub outcome_id: u32,
    pub expiry_unix: u64,
    pub quote_decimals: u8,
    pub taker_fee_bps: u16,
    pub settled: bool,
    pub yes_bid_count: u16,
    pub yes_ask_count: u16,
    pub yes_bids: [BookLevel; MAX_BOOK_LEVELS],
    pub yes_asks: [BookLevel; MAX_BOOK_LEVELS],
    pub no_bid_count: u16,
    pub no_ask_count: u16,
    pub no_bids: [BookLevel; MAX_BOOK_LEVELS],
    pub no_asks: [BookLevel; MAX_BOOK_LEVELS],
    /// Optional perp barrier linkage (priceTouch, binaryPrice, scalarPrice).
    pub has_barrier: bool,
    pub barrier_canonical_id: u32,
    pub barrier_low_px_raw: u64,
    pub barrier_high_px_raw: u64,
    pub is_above_barrier: bool,
}

impl Default for Hip4OutcomeState {
    fn default() -> Self {
        Self {
            outcome_id: 0,
            expiry_unix: 0,
            quote_decimals: 6,
            taker_fee_bps: 10,
            settled: false,
            yes_bid_count: 0,
            yes_ask_count: 0,
            yes_bids: [BookLevel::default(); MAX_BOOK_LEVELS],
            yes_asks: [BookLevel::default(); MAX_BOOK_LEVELS],
            no_bid_count: 0,
            no_ask_count: 0,
            no_bids: [BookLevel::default(); MAX_BOOK_LEVELS],
            no_asks: [BookLevel::default(); MAX_BOOK_LEVELS],
            has_barrier: false,
            barrier_canonical_id: 0,
            barrier_low_px_raw: 0,
            barrier_high_px_raw: 0,
            is_above_barrier: true,
        }
    }
}

/// Pool state for all supported venues.
#[derive(Clone, Copy, Debug)]
pub enum PoolData {
    UniV2(UniV2State),
    UniV3(UniV3State),
    AlgebraV3(AlgebraV3State),
    Solidly(SolidlyState),
    Erc4626(Erc4626State),
    HyperCoreSpot(HyperCoreSpotState),
    HyperCorePerp(HyperCorePerpState),
    Hip2Hyperliquidity(Hip2HyperliquidityState),
    Hip3Perp(Hip3PerpState),
    Hip4Outcome(Hip4OutcomeState),
    Quoted(crate::venues::oracle::QuotedPool),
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
            Self::Hip2Hyperliquidity(_) => VenueKind::Hip2Hyperliquidity,
            Self::Hip3Perp(_) => VenueKind::Hip3Perp,
            Self::Hip4Outcome(_) => VenueKind::Hip4Outcome,
            Self::Quoted(_) => VenueKind::Quoted,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_data_size_stays_bounded() {
        // UniV3State dominates (~4160 bytes); new HIP states must not bloat PoolData.
        let sz = core::mem::size_of::<PoolData>();
        assert!(sz <= 4608, "PoolData grew too large: {sz} bytes");
        assert!(core::mem::size_of::<Hip2HyperliquidityState>() <= 256);
        assert!(core::mem::size_of::<Hip3PerpState>() <= 2048);
        assert!(core::mem::size_of::<Hip4OutcomeState>() <= 2560);
    }
}
