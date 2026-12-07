//! Fixed-capacity, zero-allocation types for cross-chain HyperCore <-> Ethereum Mainnet arb.
//! All structs are Copy + stack-friendly; the full CrossChainState lives behind Box (allocated once).

/// Maximum cross-chain paired assets (ETH, BTC, AAVE, UNI, LINK, ENA, LDO, PENDLE, CRV + spot bridges).
pub const MAX_CROSS_ASSETS: usize = 32;
/// L2 orderbook depth per side.
pub const MAX_L2_LEVELS: usize = 10;
/// Ethereum AMM pools per cross-chain asset.
pub const MAX_ETH_POOLS_PER_ASSET: usize = 8;
/// Maximum output plans per scan.
pub const MAX_CROSS_PLANS: usize = 32;
/// Grid + refinement iterations for optimal size search.
pub const MAX_SIZE_STEPS: usize = 20;

// ---- Cost constants ----
/// HyperCore perp taker fee in bps (0.035%).
pub const HYPERCORE_TAKER_FEE_BPS: f64 = 3.5;
/// Default Ethereum swap gas (UniV3 single-hop).
pub const DEFAULT_ETH_SWAP_GAS: u64 = 180_000;
/// Default Titan builder bid cap in bps of gross profit (15%).
pub const DEFAULT_MAX_BID_BPS: u16 = 1500;
/// Default adverse selection haircut in bps.
pub const DEFAULT_ADVERSE_BPS: f64 = 2.0;
/// Default bridge fee in bps (OFT / Unit / Relay).
pub const DEFAULT_BRIDGE_FEE_BPS: f64 = 10.0;
/// Bridge finality latency in seconds.
pub const DEFAULT_BRIDGE_LATENCY_SECS: u32 = 900;
/// Stale quote threshold in milliseconds.
pub const STALE_QUOTE_MS: u64 = 500;

// ---- P96 constant for UniV3 math ----
pub const P96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0;
pub const PPM: f64 = 1_000_000.0;
pub const BPS_DENOM: f64 = 10_000.0;

/// Single L2 orderbook level (human-readable units).
#[derive(Clone, Copy, Debug, Default)]
pub struct XLevel {
    /// Price in USD per base unit.
    pub px: f64,
    /// Size in base units.
    pub sz: f64,
}

/// Ethereum Mainnet UniV3 pool state snapshot (all f64 for zero-alloc fast math).
#[derive(Clone, Copy, Debug, Default)]
pub struct EthPool {
    /// sqrtPriceX96 as f64 (from slot0).
    pub sqrt_price_x96_f64: f64,
    /// Current in-range liquidity as f64.
    pub liquidity: f64,
    /// Fee tier in parts per million (500 = 0.05%, 3000 = 0.3%, 10000 = 1%).
    pub fee_ppm: u32,
    /// Base token decimals.
    pub base_decimals: u8,
    /// Quote token decimals (pool quote, not necessarily USD).
    pub quote_decimals: u8,
    /// True if the cross-chain base token is UniV3 token0.
    pub is_base_token0: bool,
    /// Price of the pool's quote token in USD (1.0 for USDC/USDT, ETH price for WETH-quoted).
    pub quote_usd_price: f64,
    /// Is this pool active / successfully fetched.
    pub active: bool,
}

/// Cross-chain asset entry pairing HyperCore venues with Ethereum Mainnet AMMs.
#[derive(Clone, Copy, Debug)]
pub struct CrossAsset {
    pub symbol: [u8; 8],
    pub symbol_len: u8,
    pub active: bool,

    // ---- HyperCore Perp ----
    pub has_perp: bool,
    pub perp_bid_count: u8,
    pub perp_ask_count: u8,
    pub perp_bids: [XLevel; MAX_L2_LEVELS],
    pub perp_asks: [XLevel; MAX_L2_LEVELS],
    pub perp_taker_fee_bps: f64,
    pub perp_mark_px: f64,
    pub perp_oracle_px: f64,
    /// 8-hour funding rate in bps.
    pub perp_funding_rate_8h_bps: f64,
    /// Timestamp of last perp book update (unix ms).
    pub perp_update_ms: u64,

    // ---- HyperCore Spot ----
    pub has_spot: bool,
    pub spot_bid_count: u8,
    pub spot_ask_count: u8,
    pub spot_bids: [XLevel; MAX_L2_LEVELS],
    pub spot_asks: [XLevel; MAX_L2_LEVELS],
    pub spot_taker_fee_bps: f64,
    pub spot_mid_px: f64,

    // ---- Ethereum Mainnet AMM ----
    pub eth_pool_count: u8,
    pub eth_pools: [EthPool; MAX_ETH_POOLS_PER_ASSET],

    // ---- Bridge parameters ----
    pub bridge_fee_bps: f64,
    pub bridge_latency_secs: u32,
}

impl Default for CrossAsset {
    fn default() -> Self {
        Self {
            symbol: [0; 8],
            symbol_len: 0,
            active: false,
            has_perp: false,
            perp_bid_count: 0,
            perp_ask_count: 0,
            perp_bids: [XLevel::default(); MAX_L2_LEVELS],
            perp_asks: [XLevel::default(); MAX_L2_LEVELS],
            perp_taker_fee_bps: HYPERCORE_TAKER_FEE_BPS,
            perp_mark_px: 0.0,
            perp_oracle_px: 0.0,
            perp_funding_rate_8h_bps: 0.0,
            perp_update_ms: 0,
            has_spot: false,
            spot_bid_count: 0,
            spot_ask_count: 0,
            spot_bids: [XLevel::default(); MAX_L2_LEVELS],
            spot_asks: [XLevel::default(); MAX_L2_LEVELS],
            spot_taker_fee_bps: HYPERCORE_TAKER_FEE_BPS,
            spot_mid_px: 0.0,
            eth_pool_count: 0,
            eth_pools: [EthPool::default(); MAX_ETH_POOLS_PER_ASSET],
            bridge_fee_bps: DEFAULT_BRIDGE_FEE_BPS,
            bridge_latency_secs: DEFAULT_BRIDGE_LATENCY_SECS,
        }
    }
}

impl CrossAsset {
    /// Set the symbol from a byte slice.
    pub fn set_symbol(&mut self, s: &[u8]) {
        let len = s.len().min(8);
        self.symbol[..len].copy_from_slice(&s[..len]);
        self.symbol_len = len as u8;
    }

    /// Get symbol as &str.
    pub fn symbol_str(&self) -> &str {
        core::str::from_utf8(&self.symbol[..self.symbol_len as usize]).unwrap_or("?")
    }
}

/// Planner configuration (zero-alloc, Copy).
#[derive(Clone, Copy, Debug)]
pub struct CrossChainParams {
    /// Ethereum gas price in gwei.
    pub eth_gas_price_gwei: f64,
    /// Gas units for a single UniV3 swap on Ethereum.
    pub eth_swap_gas: u64,
    /// ETH/USD price (for gas cost conversion + WETH-quoted pools).
    pub eth_price_usd: f64,
    /// Maximum Titan builder bid as bps of gross profit.
    pub max_bid_bps: u16,
    /// Adverse selection haircut in bps.
    pub adverse_bps: f64,
    /// Maximum absolute inventory in USD per asset.
    pub max_inventory_usd: f64,
    /// Daily loss cap in USD.
    pub daily_loss_cap_usd: f64,
    /// Current cumulative daily PnL in USD.
    pub current_daily_pnl_usd: f64,
    /// Current total inventory in USD.
    pub current_inventory_usd: f64,
    /// Current timestamp in unix ms.
    pub now_ms: u64,
}

impl Default for CrossChainParams {
    fn default() -> Self {
        Self {
            eth_gas_price_gwei: 20.0,
            eth_swap_gas: DEFAULT_ETH_SWAP_GAS,
            eth_price_usd: 3500.0,
            max_bid_bps: DEFAULT_MAX_BID_BPS,
            adverse_bps: DEFAULT_ADVERSE_BPS,
            max_inventory_usd: 100_000.0,
            daily_loss_cap_usd: 5_000.0,
            current_daily_pnl_usd: 0.0,
            current_inventory_usd: 0.0,
            now_ms: 0,
        }
    }
}

/// Direction of the cross-chain trade.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CrossDirection {
    /// Buy on Ethereum AMM, short on HyperCore Perp (HL mark > ETH spot).
    #[default]
    BuyEthSellHl = 0,
    /// Sell on Ethereum AMM, long on HyperCore Perp (HL mark < ETH spot).
    SellEthBuyHl = 1,
}

/// Mode of the cross-chain trade.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CrossMode {
    /// Delta-neutral CEX-DEX: ETH AMM leg + instant HyperCore Perp IOC hedge.
    #[default]
    DeltaNeutral = 0,
    /// Cross-chain Spot/Bridge: Ethereum <-> HyperCore Spot via OFT/Unit/Relay bridge.
    BridgeSpot = 1,
}

/// Single cross-chain opportunity plan.
#[derive(Clone, Copy, Debug, Default)]
pub struct CrossPlan {
    pub asset_idx: u8,
    pub mode: CrossMode,
    pub direction: CrossDirection,
    pub eth_pool_idx: u8,
    /// Optimal trade size in base units.
    pub optimal_size_base: f64,
    /// Optimal trade size in USD.
    pub optimal_size_usd: f64,
    /// Gross spread in bps (before costs).
    pub gross_spread_bps: f64,
    /// Net profit in USD (after all costs).
    pub net_profit_usd: f64,
    /// Ethereum gas cost in USD.
    pub eth_gas_usd: f64,
    /// HyperCore taker fee in USD.
    pub hl_fee_usd: f64,
    /// Titan builder bid in USD.
    pub titan_bid_usd: f64,
    /// Adverse selection cost in USD.
    pub adverse_usd: f64,
    /// Funding carry cost in USD (1-hour).
    pub funding_carry_usd: f64,
}

/// Output of a full cross-chain scan. Fixed capacity, zero alloc.
#[derive(Clone, Debug)]
pub struct CrossChainOutput {
    pub plan_count: usize,
    pub plans: [CrossPlan; MAX_CROSS_PLANS],
    pub scan_time_us: u64,
    pub assets_scanned: u16,
    pub total_spread_opportunities: u16,
}

impl Default for CrossChainOutput {
    fn default() -> Self {
        Self {
            plan_count: 0,
            plans: [CrossPlan::default(); MAX_CROSS_PLANS],
            scan_time_us: 0,
            assets_scanned: 0,
            total_spread_opportunities: 0,
        }
    }
}

/// Full cross-chain state. Allocated ONCE via Box.
pub struct CrossChainState {
    pub asset_count: u16,
    pub assets: [CrossAsset; MAX_CROSS_ASSETS],
    pub params: CrossChainParams,
}

impl CrossChainState {
    /// Heap-allocate once at startup. Zero hot-path allocation.
    pub fn new_boxed() -> Box<Self> {
        let mut uninit = Box::<Self>::new_uninit();
        let ptr = uninit.as_mut_ptr();
        unsafe {
            core::ptr::addr_of_mut!((*ptr).asset_count).write(0);
            let arr = core::ptr::addr_of_mut!((*ptr).assets) as *mut CrossAsset;
            for i in 0..MAX_CROSS_ASSETS {
                arr.add(i).write(CrossAsset::default());
            }
            core::ptr::addr_of_mut!((*ptr).params).write(CrossChainParams::default());
            uninit.assume_init()
        }
    }

    /// Add a cross-chain asset. Returns index.
    pub fn add_asset(&mut self, asset: CrossAsset) -> u8 {
        assert!((self.asset_count as usize) < MAX_CROSS_ASSETS, "too many cross assets");
        let idx = self.asset_count as usize;
        self.assets[idx] = asset;
        self.asset_count += 1;
        idx as u8
    }

    /// Clear all assets for reuse.
    pub fn clear(&mut self) {
        self.asset_count = 0;
        for a in self.assets.iter_mut() {
            *a = CrossAsset::default();
        }
    }
}

// ---- DST types ----

/// DST configuration for cross-chain simulation.
#[derive(Clone, Copy, Debug)]
pub struct CrossDstConfig {
    pub seeds: usize,
    pub ticks: usize,
    /// Ethereum reorg after HL fill (bps probability per tick).
    pub eth_reorg_bps: u32,
    /// HyperCore IOC partial fill rate.
    pub hl_partial_fill_bps: u32,
    /// HyperCore latency spike (>500ms) rate.
    pub hl_latency_spike_bps: u32,
    /// Stale L2 quote rate.
    pub stale_quote_bps: u32,
    /// Bridge fee spike rate.
    pub bridge_fee_spike_bps: u32,
    /// Inventory circuit breaker trip rate.
    pub inventory_breach_bps: u32,
    /// Daily loss circuit breaker trip rate.
    pub daily_loss_breach_bps: u32,
    /// Market move volatility (bps per tick).
    pub market_move_bps: u32,
}

impl Default for CrossDstConfig {
    fn default() -> Self {
        Self {
            seeds: 25,
            ticks: 500,
            eth_reorg_bps: 100,
            hl_partial_fill_bps: 300,
            hl_latency_spike_bps: 200,
            stale_quote_bps: 250,
            bridge_fee_spike_bps: 150,
            inventory_breach_bps: 100,
            daily_loss_breach_bps: 80,
            market_move_bps: 500,
        }
    }
}

/// DST report for one seed run.
#[derive(Clone, Debug, Default)]
pub struct CrossDstReport {
    pub seed: u64,
    pub ticks: usize,
    pub opportunities_found: u64,
    pub plans_executed: u64,
    pub eth_reorgs: u64,
    pub partial_fills: u64,
    pub latency_spikes: u64,
    pub stale_skips: u64,
    pub bridge_fee_spikes: u64,
    pub inventory_breaches: u64,
    pub daily_loss_breaches: u64,
    pub unwind_losses_usd: f64,
    pub invariant_violations: u64,
    pub digest: u64,
}
