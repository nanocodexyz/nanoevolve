//! Fixed-capacity, Copy/flat-array core types for zero-allocation hot-path planning.

use crate::limits::*;
use alloy_primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VenueKind {
    UniV2 = 0,
    UniV3 = 1,
    UniV4 = 2,
    CurveStable = 3,
    CurveCrypto = 4,
    BalancerV2 = 5,
    Erc4626 = 6,
    /// Maker LitePSM (USDC <-> DAI at a fixed 1:1 rate plus tin/tout fees).
    LitePsm = 7,
    /// Ring V2 (Few-wrapped Uniswap V2 fork): constant product over `fwToken` reserves, traded in the underlying.
    RingV2 = 8,
    /// Fluid DexT1: dual collateral + debt constant-product reserves at 1e12 internal precision.
    FluidDex = 9,
    /// Ekubo Core singleton: Q64.128 concentrated liquidity with 1.000001 tick base.
    Ekubo = 10,
    /// Balancer V3 Vault: weighted & stable pools with live token rates and scaled18 balances.
    BalancerV3 = 11,
    /// Maverick V2: discrete price-bin AMM with asymmetric directional fees.
    MaverickV2 = 12,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FlashSource {
    MorphoBlue = 0,
    BalancerV2 = 1,
    UniV4 = 2,
    Auto = 3,
    BalancerV3 = 4,
}

/// Alias matching the shared ABI contract naming.
pub type FlashLoanProvider = FlashSource;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenId(pub u16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolId(pub u16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickEntry {
    pub tick: i32,
    pub liquidity_net: i128,
}

/// Ring V2: a Uniswap V2 pair over Few Wrapped Tokens (fwTokens, 1:1 wrappers of an underlying token).
/// The entry's tokens are the underlyings, in pair order. The pair's reserves are fwToken balances, but a
/// fwToken only redeems against the underlying it holds, and most of a fwToken's supply is unbacked: a swap
/// can only pay out up to the backing of the token it unwraps, so the backing caps each direction.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct RingV2State {
    /// fwToken reserves and fee (a plain V2 pair).
    pub v2: UniV2State,
    /// Underlying held by fwToken0 / fwToken1: what an unwrap can pay out.
    pub backing0: u128,
    pub backing1: u128,
    pub fw0: Address,
    pub fw1: Address,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct UniV2State {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee_ppm: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct UniV3State {
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    pub tick_spacing: i32,
    pub tick_count: u16,
    #[serde(with = "ticks_serde")]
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

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct UniV4State {
    pub pool_id: B256,
    pub hooks: Address,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// Immutable PoolKey.fee (needed to hash PoolKey on-chain in PoolManager).
    pub fee_ppm: u32,
    /// Effective swap fee in ppm (lpFee + protocolFee from slot0 / Swap event); 0 falls back to fee_ppm.
    #[serde(default)]
    pub swap_fee_ppm: u32,
    pub tick_spacing: i32,
    pub currency0_is_eth: bool,
    pub tick_count: u16,
    #[serde(with = "ticks_serde")]
    pub ticks: [TickEntry; MAX_TICKS_PER_POOL],
}

impl UniV4State {
    #[inline]
    pub fn effective_fee_ppm(&self) -> u32 {
        let f = if self.swap_fee_ppm > 0 { self.swap_fee_ppm } else { self.fee_ppm };
        if f < 1_000_000 { f } else { 0 }
    }

    /// True when this UniV4 pool attaches a non-zero hooks contract (requires evm2 verification).
    #[inline]
    pub fn is_hooked(&self) -> bool {
        self.hooks != Address::ZERO
    }
}

impl Default for UniV4State {
    fn default() -> Self {
        Self {
            pool_id: B256::ZERO,
            hooks: Address::ZERO,
            sqrt_price_x96: U256::ZERO,
            liquidity: 0,
            tick: 0,
            fee_ppm: 3000,
            swap_fee_ppm: 0,
            tick_spacing: 60,
            currency0_is_eth: false,
            tick_count: 0,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct CurveStableState {
    pub n_coins: u8,
    pub coins: [TokenId; MAX_CURVE_COINS],
    pub coin_addrs: [Address; MAX_CURVE_COINS],
    pub balances: [U256; MAX_CURVE_COINS],
    /// Precision + stored rate multipliers scaled to 1e18 (10^(36-dec) for plain coins).
    pub rates: [U256; MAX_CURVE_COINS],
    /// Amplification coefficient A (already multiplied by A_PRECISION=100 if `amp_precise`, else plain A).
    pub amp: U256,
    pub amp_precision: u64,
    /// Fee in 1e10 units (e.g. 4_000_000 = 4 bps).
    pub fee_1e10: u64,
    /// Bitflags: bit0 = use_underlying, bit1 = uint256 indices (instead of int128), bit2 = eth_coin.
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct CurveCryptoState {
    pub n_coins: u8,
    pub coins: [TokenId; MAX_CURVE_COINS],
    pub coin_addrs: [Address; MAX_CURVE_COINS],
    pub balances: [U256; MAX_CURVE_COINS],
    pub price_scales: [U256; MAX_CURVE_COINS],
    pub precisions: [U256; MAX_CURVE_COINS],
    pub amp: U256,
    pub gamma: U256,
    pub fee_1e10: u64,
    #[serde(default)]
    pub mid_fee_1e10: u64,
    #[serde(default)]
    pub out_fee_1e10: u64,
    #[serde(default)]
    pub fee_gamma: U256,
    pub d: U256,
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct BalancerV2State {
    pub pool_id: B256,
    pub n_tokens: u8,
    pub tokens: [TokenId; MAX_CURVE_COINS],
    pub token_addrs: [Address; MAX_CURVE_COINS],
    pub balances: [U256; MAX_CURVE_COINS],
    /// Normalized weights scaled by 1e18 (sum = 1e18) for weighted pools.
    pub weights: [U256; MAX_CURVE_COINS],
    /// Scaling factors (10^(18-decimals)) for stable pools.
    pub scaling_factors: [U256; MAX_CURVE_COINS],
    pub swap_fee: U256,
    pub is_stable: bool,
    pub amp: U256,
}

#[inline]
fn u256_max() -> U256 {
    U256::MAX
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Erc4626State {
    pub asset: TokenId,
    pub share: TokenId,
    pub asset_addr: Address,
    pub share_addr: Address,
    pub total_assets: U256,
    pub total_supply: U256,
    /// Lower 6 bits: decimal offset (0..=18). Bit 7 (0x80): redeem disabled (cooldown / cap). Bit 6 (0x40): deposit disabled (maxDeposit == 0).
    pub virtual_offset: u8,
    /// Maximum depositable asset amount (U256::MAX when uncapped).
    #[serde(default = "u256_max")]
    pub max_deposit: U256,
    /// Maximum redeemable share amount (U256::MAX when uncapped).
    #[serde(default = "u256_max")]
    pub max_redeem: U256,
}

impl Default for Erc4626State {
    fn default() -> Self {
        Self {
            asset: TokenId(0),
            share: TokenId(0),
            asset_addr: Address::ZERO,
            share_addr: Address::ZERO,
            total_assets: U256::ZERO,
            total_supply: U256::ZERO,
            virtual_offset: 0,
            max_deposit: U256::MAX,
            max_redeem: U256::MAX,
        }
    }
}

impl Erc4626State {
    pub const FLAG_NO_REDEEM: u8 = 0x80;
    pub const FLAG_NO_DEPOSIT: u8 = 0x40;

    #[inline]
    pub fn decimals_offset(&self) -> u8 {
        self.virtual_offset & 0x3f
    }

    #[inline]
    pub fn can_deposit(&self) -> bool {
        (self.virtual_offset & Self::FLAG_NO_DEPOSIT) == 0 && !self.max_deposit.is_zero()
    }

    #[inline]
    pub fn can_redeem(&self) -> bool {
        (self.virtual_offset & Self::FLAG_NO_REDEEM) == 0 && !self.max_redeem.is_zero()
    }
}

/// Fluid DexT1 pool state: collateral + debt real/imaginary reserves normalized to 1e12 decimals.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct FluidDexState {
    pub col_r0: u128,
    pub col_r1: u128,
    pub col_i0: u128,
    pub col_i1: u128,
    pub debt_r0: u128,
    pub debt_r1: u128,
    pub debt_i0: u128,
    pub debt_i1: u128,
    pub fee_ppm: u32,
    pub dec0: u8,
    pub dec1: u8,
    pub native_eth: bool,
}

/// Maker LitePSM: sells gem (USDC) for DAI at `tin` and buys it back at `tout`, both fees in 1e18 units.
///
/// The pool's tokens are token0 = gem (USDC), token1 = DAI; edge `zero_for_one` is gem -> DAI (sellGem).
/// Liquidity is two balances held outside the contract: DAI in the PSM itself and gem in the `pocket`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct LitePsmState {
    /// sellGem fee (gem -> DAI), 1e18 = 100%. [`LitePsmState::HALTED`] disables the direction.
    pub tin: u128,
    /// buyGem fee (DAI -> gem), 1e18 = 100%. [`LitePsmState::HALTED`] disables the direction.
    pub tout: u128,
    /// Gem (USDC) balance of the pocket: the cap on a DAI -> gem trade.
    pub gem_balance: u128,
    /// DAI balance of the PSM: the cap on a gem -> DAI trade.
    pub dai_balance: u128,
    /// 10^(18 - gem decimals).
    pub to18: u64,
    /// Account holding the gem (USDC for LitePSM USDC-A).
    pub pocket: Address,
}

impl LitePsmState {
    /// Sentinel `tin` / `tout` value: the PSM stores type(uint256).max, saturated to u128 here.
    pub const HALTED: u128 = u128::MAX;
    pub const WAD: u128 = 1_000_000_000_000_000_000;

    #[inline]
    pub fn can_sell_gem(&self) -> bool {
        self.tin < Self::WAD
    }

    #[inline]
    pub fn can_buy_gem(&self) -> bool {
        self.tout != Self::HALTED
    }
}

/// Ekubo Core pool state: Q64.128 sqrt ratio, 1.000001 tick base, Q0.64 swap fee.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct EkuboState {
    pub pool_id: B256,
    /// Packed PoolKey.config = extension (20B) | fee_x64 (8B) | tick_spacing (4B).
    pub config: B256,
    pub extension: Address,
    /// Current sqrt(token1 / token0) * 2^128 (Q64.128).
    pub sqrt_ratio_x128: U256,
    pub liquidity: u128,
    pub tick: i32,
    /// Swap fee in Q0.64 (2^64 = 100%).
    pub fee_x64: u64,
    pub tick_spacing: u32,
    pub token0_is_eth: bool,
    pub tick_count: u16,
    #[serde(with = "ticks_serde")]
    pub ticks: [TickEntry; MAX_TICKS_PER_POOL],
}

impl EkuboState {
    #[inline]
    pub fn fee_ppm(&self) -> u32 {
        (((self.fee_x64 as u128).saturating_mul(1_000_000)) >> 64) as u32
    }

    #[inline]
    pub fn fee_x64_from_ppm(fee_ppm: u32) -> u64 {
        (((fee_ppm as u128) << 64) / 1_000_000) as u64
    }

    /// Pack PoolKey.config = extension (20B) || fee_x64 (8B) || tick_spacing (4B).
    #[inline]
    pub fn pack_config(extension: Address, fee_x64: u64, tick_spacing: u32) -> B256 {
        let mut b = [0u8; 32];
        b[0..20].copy_from_slice(extension.as_slice());
        b[20..28].copy_from_slice(&fee_x64.to_be_bytes());
        b[28..32].copy_from_slice(&tick_spacing.to_be_bytes());
        B256::from(b)
    }
}

impl Default for EkuboState {
    fn default() -> Self {
        Self {
            pool_id: B256::ZERO,
            config: B256::ZERO,
            extension: Address::ZERO,
            sqrt_ratio_x128: U256::ZERO,
            liquidity: 0,
            tick: 0,
            fee_x64: 0,
            tick_spacing: 0,
            token0_is_eth: false,
            tick_count: 0,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        }
    }
}

/// Balancer V3 Vault pool state: weighted or stable invariant with live token rates and scaled18 balances.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct BalancerV3State {
    pub n_tokens: u8,
    pub tokens: [TokenId; MAX_CURVE_COINS],
    pub token_addrs: [Address; MAX_CURVE_COINS],
    /// Raw token balances in native decimals.
    pub balances: [U256; MAX_CURVE_COINS],
    /// Live 18-decimal scaled balances = raw * decimal_scaling_factors * token_rates / 1e18.
    pub balances_scaled18: [U256; MAX_CURVE_COINS],
    /// Decimal scaling factors (10^(18 - decimals)).
    pub decimal_scaling_factors: [U256; MAX_CURVE_COINS],
    /// Live yield-bearing token rates (1e18 = 1.0).
    pub token_rates: [U256; MAX_CURVE_COINS],
    /// Normalized weights scaled by 1e18 (sum = 1e18) for weighted pools.
    pub weights: [U256; MAX_CURVE_COINS],
    /// Static swap fee percentage scaled by 1e18.
    pub swap_fee: U256,
    pub is_stable: bool,
    /// Amplification parameter * 1000 (AMP_PRECISION = 1000) for stable pools.
    pub amp: U256,
    /// True if the pool attaches Balancer V3 hooks (requires evm2 verification).
    #[serde(default)]
    pub has_hooks: bool,
}

/// One populated Maverick V2 price tick/bin holding (reserve_a, reserve_b) over [tick*spacing, (tick+1)*spacing].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaverickBinEntry {
    pub tick: i32,
    pub reserve_a: u128,
    pub reserve_b: u128,
}

/// Maverick V2 pool state: discrete concentrated-liquidity bins with directional fees.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct MaverickV2State {
    pub active_tick: i32,
    pub tick_spacing: i32,
    /// Directional swap fee for tokenA -> tokenB in 1e18 WAD.
    pub fee_a_in: u64,
    /// Directional swap fee for tokenB -> tokenA in 1e18 WAD.
    pub fee_b_in: u64,
    pub dec0: u8,
    pub dec1: u8,
    pub bin_count: u16,
    #[serde(with = "mav_bins_serde")]
    pub bins: [MaverickBinEntry; MAX_MAVERICK_BINS],
}

impl Default for MaverickV2State {
    fn default() -> Self {
        Self {
            active_tick: 0,
            tick_spacing: 10,
            fee_a_in: 500_000_000_000_000,
            fee_b_in: 500_000_000_000_000,
            dec0: 18,
            dec1: 18,
            bin_count: 0,
            bins: [MaverickBinEntry::default(); MAX_MAVERICK_BINS],
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum PoolData {
    UniV2(UniV2State),
    UniV3(UniV3State),
    UniV4(UniV4State),
    CurveStable(CurveStableState),
    CurveCrypto(CurveCryptoState),
    BalancerV2(BalancerV2State),
    Erc4626(Erc4626State),
    LitePsm(LitePsmState),
    RingV2(RingV2State),
    FluidDex(FluidDexState),
    Ekubo(EkuboState),
    BalancerV3(BalancerV3State),
    MaverickV2(MaverickV2State),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PoolEntry {
    pub id: PoolId,
    pub kind: VenueKind,
    pub address: Address,
    pub token0: TokenId,
    pub token1: TokenId,
    pub token0_addr: Address,
    pub token1_addr: Address,
    pub active: bool,
    pub data: PoolData,
}

impl PoolEntry {
    /// True when this pool attaches custom hooks/extensions whose swap math must be verified on evm2.
    #[inline]
    pub fn needs_evm_verify(&self) -> bool {
        match &self.data {
            PoolData::UniV4(s) => s.is_hooked(),
            PoolData::Ekubo(s) => s.extension != Address::ZERO,
            PoolData::BalancerV3(s) => s.has_hooks,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct TokenEntry {
    pub id: TokenId,
    pub address: Address,
    pub decimals: u8,
}

/// One concrete swap leg encoded for FlashArb.sol.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SwapStep {
    pub kind: VenueKind,
    pub pool: Address,
    pub pool_id: B256,
    pub token_in: Address,
    pub token_out: Address,
    pub zero_for_one: bool,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
    pub curve_i: u8,
    pub curve_j: u8,
    pub flags: u8,
    /// Non-zero starts a new sub-cycle from the executor held balance (same semantics as FlashArb).
    pub amount_override: U256,
}

impl Default for SwapStep {
    fn default() -> Self {
        Self {
            kind: VenueKind::UniV2,
            pool: Address::ZERO,
            pool_id: B256::ZERO,
            token_in: Address::ZERO,
            token_out: Address::ZERO,
            zero_for_one: true,
            fee: 3000,
            tick_spacing: 60,
            hooks: Address::ZERO,
            curve_i: 0,
            curve_j: 1,
            flags: 0,
            amount_override: U256::ZERO,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlannedRoute {
    pub step_count: usize,
    pub steps: [SwapStep; MAX_STEPS_PER_TX],
    pub flash_source: FlashSource,
    pub flash_token: Address,
    pub amount_in: U256,
    pub expected_out: U256,
    pub expected_gross_profit: U256,
    pub bid_bps: u16,
    pub min_profit: U256,
    pub estimated_gas: u64,
}

impl Default for PlannedRoute {
    fn default() -> Self {
        Self {
            step_count: 0,
            steps: [SwapStep::default(); MAX_STEPS_PER_TX],
            flash_source: FlashSource::MorphoBlue,
            flash_token: addrs::WETH,
            amount_in: U256::ZERO,
            expected_out: U256::ZERO,
            expected_gross_profit: U256::ZERO,
            bid_bps: 8500,
            min_profit: U256::ZERO,
            estimated_gas: 350_000,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlanContext {
    pub block_number: u64,
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
    pub max_flash_weth: U256,
    pub touched_count: usize,
    pub touched_pools: [PoolId; MAX_TOUCHED_POOLS],
}

impl Default for PlanContext {
    fn default() -> Self {
        Self {
            block_number: 0,
            base_fee_wei: 0,
            priority_fee_wei: 1_000_000_000,
            max_flash_weth: U256::ZERO,
            touched_count: 0,
            touched_pools: [PoolId(0); MAX_TOUCHED_POOLS],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlanOutput {
    pub route_count: usize,
    pub routes: [PlannedRoute; MAX_CALLS_PER_PLAN],
    pub plan_us: u64,
    pub pools_scanned: u32,
    pub cycles_evaluated: u32,
}

impl Default for PlanOutput {
    fn default() -> Self {
        Self {
            route_count: 0,
            routes: [PlannedRoute::default(); MAX_CALLS_PER_PLAN],
            plan_us: 0,
            pools_scanned: 0,
            cycles_evaluated: 0,
        }
    }
}

mod ticks_serde {
    use super::{MAX_TICKS_PER_POOL, TickEntry};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(arr: &[TickEntry; MAX_TICKS_PER_POOL], s: S) -> Result<S::Ok, S::Error> {
        arr.as_slice().serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[TickEntry; MAX_TICKS_PER_POOL], D::Error> {
        let v = Vec::<TickEntry>::deserialize(d)?;
        let mut out = [TickEntry::default(); MAX_TICKS_PER_POOL];
        let n = v.len().min(MAX_TICKS_PER_POOL);
        out[..n].copy_from_slice(&v[..n]);
        Ok(out)
    }
}

mod mav_bins_serde {
    use super::{MAX_MAVERICK_BINS, MaverickBinEntry};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(arr: &[MaverickBinEntry; MAX_MAVERICK_BINS], s: S) -> Result<S::Ok, S::Error> {
        arr.as_slice().serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[MaverickBinEntry; MAX_MAVERICK_BINS], D::Error> {
        let v = Vec::<MaverickBinEntry>::deserialize(d)?;
        let mut out = [MaverickBinEntry::default(); MAX_MAVERICK_BINS];
        let n = v.len().min(MAX_MAVERICK_BINS);
        out[..n].copy_from_slice(&v[..n]);
        Ok(out)
    }
}
